//! Disk access stays on blocking workers. A received basename is never used
//! to create or open a writable handle. Only a verified private part is linked.
use super::Issue;
use protocol::wire::FileOffer;
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

fn reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

pub(super) fn source_name(path: &Path) -> Result<&str, Issue> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(Issue::Name)?;
    if !path.is_absolute()
        || !protocol::files::valid_name(name)
        || path
            .to_str()
            .is_none_or(|s| s.len() > 4096 || s.contains('\0'))
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err(Issue::Name);
    }
    #[cfg(windows)]
    if !matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_)))
    {
        return Err(Issue::Name);
    }
    Ok(name)
}

pub(super) fn source(path: &Path) -> Result<(fs::File, u64), Issue> {
    source_name(path)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ);
    }
    let file = options.open(path).map_err(|_| Issue::Source)?;
    let meta = file.metadata().map_err(|_| Issue::Source)?;
    if !meta.is_file() || reparse(&meta) {
        return Err(Issue::Source);
    }
    if meta.len() > protocol::MAX_FILE_BYTES {
        return Err(Issue::Limit);
    }
    Ok((file, meta.len()))
}

const MAX_INBOX: u64 = 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 128;

fn private_directory(dir: &Path) -> io::Result<()> {
    let builder = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(e) = builder.create(dir) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || reparse(&meta) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != config::paths::effective_uid() || meta.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

pub(super) struct Part {
    path: PathBuf,
    final_path: PathBuf,
    _slot: config::FileLock,
}
impl Drop for Part {
    fn drop(&mut self) {
        // Never remove the destination, even if a receipt is lost.
        if let Err(e) = fs::remove_file(&self.path) {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!(kind=?e.kind(),"could not remove incomplete transfer");
            }
        }
    }
}

impl Part {
    pub fn reserve(dir: &Path, offer: &FileOffer) -> Result<(Self, fs::File), Issue> {
        if !protocol::files::valid_offer(offer) {
            return Err(Issue::Name);
        }
        private_directory(dir).map_err(|_| Issue::Disk)?;
        // Never sweep the user-facing inbox by name. One private slot per
        // root, locked through publication and Drop, also covers orphaned
        // blocking workers and a second process using the same state dir.
        let staging = dir.with_file_name(".bifrost-incoming");
        private_directory(&staging).map_err(|_| Issue::Disk)?;
        let path = staging.join("payload.part");
        let slot = config::FileLock::acquire_within(&path, std::time::Duration::ZERO)
            .map_err(|_| Issue::Disk)?;
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() && !reparse(&meta) => {
                // A crash between hard_link and Drop can leave two names
                // for a saved file. Unlink only the private name, never truncate.
                fs::remove_file(&path).map_err(|_| Issue::Disk)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(Issue::Disk),
        }
        let final_path = dir.join(&offer.name);
        match final_path.symlink_metadata() {
            Ok(_) => return Err(Issue::Exists),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(Issue::Disk),
        }
        let mut total = offer.size;
        for (i, entry) in fs::read_dir(dir).map_err(|_| Issue::Disk)?.enumerate() {
            if i + 1 >= MAX_ENTRIES {
                return Err(Issue::Limit);
            }
            let item = entry.and_then(|e| e.metadata()).map_err(|_| Issue::Disk)?;
            total = total.saturating_add(item.len());
            if total > MAX_INBOX {
                return Err(Issue::Limit);
            }
        }
        let mut open = fs::OpenOptions::new();
        open.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let file = open.open(&path).map_err(|_| Issue::Disk)?;
        Ok((
            Self {
                path,
                final_path,
                _slot: slot,
            },
            file,
        ))
    }

    pub fn protect(&self) -> Result<(), Issue> {
        #[cfg(windows)]
        {
            use std::io::Write;
            let mut zone = self.path.as_os_str().to_os_string();
            zone.push(":Zone.Identifier");
            let mut stream = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(zone)
                .map_err(|_| Issue::Disk)?;
            stream
                .write_all(b"[ZoneTransfer]\r\nZoneId=3\r\n")
                .and_then(|_| stream.sync_all())
                .map_err(|_| Issue::Disk)?;
        }
        Ok(())
    }

    pub fn publish(self) -> Result<(), Issue> {
        // The private slot and the inbox are siblings. hard_link fails if
        // *anything* has appeared under the destination name since consent.
        fs::hard_link(&self.path, &self.final_path).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                Issue::Exists
            } else {
                Issue::Disk
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    struct Root(PathBuf);
    impl Drop for Root {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn fixture() -> (Root, PathBuf, FileOffer) {
        let root = Root(std::env::temp_dir().join(format!(
            "bifrost-file-{:x}",
            u128::from_be_bytes(identity::random16().unwrap())
        )));
        fs::create_dir(&root.0).unwrap();
        let inbox = root.0.join("received");
        (
            root,
            inbox,
            FileOffer {
                name: "notes.txt".into(),
                size: 3,
                sha256: vec![0; 32],
            },
        )
    }

    #[test]
    fn files_late_collision_cannot_replace_the_users_file_or_leave_a_part() {
        let (_root, inbox, offer) = fixture();
        let (part, mut file) = Part::reserve(&inbox, &offer).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        let target = inbox.join(&offer.name);
        fs::write(&target, b"keep").unwrap();
        assert_eq!(part.publish(), Err(Issue::Exists));
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert!(matches!(Part::reserve(&inbox, &offer), Err(Issue::Exists)));
        assert_eq!(fs::read_dir(&inbox).unwrap().count(), 1);
    }

    #[test]
    fn files_publication_preserves_private_permissions_or_zone_and_never_opens_a_directory() {
        let (_root, inbox, offer) = fixture();
        let (part, mut file) = Part::reserve(&inbox, &offer).unwrap();
        assert!(source(&inbox).is_err());
        file.write_all(b"abc").unwrap();
        drop(file);
        part.protect().unwrap();
        part.publish().unwrap();
        let path = inbox.join(&offer.name);
        assert_eq!(fs::read(&path).unwrap(), b"abc");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        }
        #[cfg(windows)]
        {
            assert!(fs::read_to_string(inbox.join("notes.txt:Zone.Identifier"))
                .unwrap()
                .contains("ZoneId=3"));
        }
    }

    #[test]
    fn files_a_second_reservation_cannot_steal_a_live_part_or_sweep_user_files() {
        let (_root, inbox, offer) = fixture();
        let (part, mut file) = Part::reserve(&inbox, &offer).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        let user = inbox.join(".bifrost-0123456789abcdef0123456789abcdef.part");
        fs::write(&user, b"keep").unwrap();
        let other = Part::reserve(&inbox, &offer);
        assert_eq!(fs::read(&user).unwrap(), b"keep");
        assert!(other.is_err(), "receive slot still in use");
        part.protect().unwrap();
        part.publish().unwrap();
        assert_eq!(fs::read(inbox.join(offer.name)).unwrap(), b"new");
    }

    #[test]
    fn files_an_interrupted_part_does_not_consume_the_last_inbox_slot() {
        let (_root, inbox, offer) = fixture();
        let (part, file) = Part::reserve(&inbox, &offer).unwrap();
        let leftover = part.path.clone();
        drop(file);
        drop(part);
        // Recreate the exact state a process leaves before dropping the part.
        fs::write(&leftover, b"partial").unwrap();
        for i in 1..MAX_ENTRIES {
            fs::File::create(inbox.join(i.to_string())).unwrap();
        }
        let (part, mut file) = Part::reserve(&inbox, &offer).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 0);
        file.write_all(b"abc").unwrap();
        drop(file);
        part.protect().unwrap();
        part.publish().unwrap();
        assert!(!leftover.exists());
        assert_eq!(fs::read(inbox.join(offer.name)).unwrap(), b"abc");
        assert_eq!(fs::read_dir(&inbox).unwrap().count(), MAX_ENTRIES);
    }

    #[test]
    fn files_recovery_unlinks_the_part_without_truncating_the_published_file() {
        let (_root, inbox, offer) = fixture();
        let (part, mut file) = Part::reserve(&inbox, &offer).unwrap();
        let leftover = part.path.clone();
        file.write_all(b"old").unwrap();
        drop(file);
        part.protect().unwrap();
        part.publish().unwrap();
        let saved = inbox.join(&offer.name);
        fs::hard_link(&saved, &leftover).unwrap();
        let next = FileOffer {
            name: "other.txt".into(),
            ..offer
        };
        let (part, mut file) = Part::reserve(&inbox, &next).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);
        part.protect().unwrap();
        part.publish().unwrap();
        assert!(!leftover.exists());
        assert_eq!(fs::read(saved).unwrap(), b"old");
        assert_eq!(fs::read(inbox.join(next.name)).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn files_staging_does_not_follow_links_or_remove_their_targets() {
        use std::os::unix::fs::symlink;
        let (root, inbox, offer) = fixture();
        let (part, file) = Part::reserve(&inbox, &offer).unwrap();
        let pending = part.path.clone();
        drop(file);
        drop(part);
        let regular = root.0.join("keep.txt");
        fs::write(&regular, b"keep").unwrap();
        symlink(&regular, &pending).unwrap();
        assert!(matches!(Part::reserve(&inbox, &offer), Err(Issue::Disk)));
        assert!(pending.is_symlink());
        assert_eq!(fs::read(regular).unwrap(), b"keep");
    }

    #[test]
    fn files_cancel_and_full_inbox_do_not_publish_anything() {
        let (_root, inbox, offer) = fixture();
        let (part, file) = Part::reserve(&inbox, &offer).unwrap();
        drop(file);
        drop(part);
        assert_eq!(fs::read_dir(&inbox).unwrap().count(), 0);
        for i in 1..MAX_ENTRIES {
            fs::File::create(inbox.join(i.to_string())).unwrap();
        }
        let (part, file) = Part::reserve(&inbox, &offer).unwrap();
        drop(file);
        part.protect().unwrap();
        part.publish().unwrap();
        let offer = FileOffer {
            name: "extra.txt".into(),
            ..offer
        };
        assert!(matches!(Part::reserve(&inbox, &offer), Err(Issue::Limit)));
        assert_eq!(fs::read_dir(&inbox).unwrap().count(), MAX_ENTRIES);
    }

    #[cfg(unix)]
    #[test]
    fn files_never_follow_a_source_or_inbox_symlink() {
        use std::os::unix::fs::symlink;
        let (root, inbox, offer) = fixture();
        let regular = root.0.join("source.txt");
        fs::write(&regular, b"abc").unwrap();
        let alias = root.0.join("alias.txt");
        symlink(regular, &alias).unwrap();
        assert!(source(&alias).is_err());
        symlink(&root.0, &inbox).unwrap();
        assert!(matches!(Part::reserve(&inbox, &offer), Err(Issue::Disk)));
        assert!(!root.0.join(offer.name).exists());
    }
}
