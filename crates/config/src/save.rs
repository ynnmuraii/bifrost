//! Atomic file writing, as required by `docs/03-architecture.md`, «Правила
//! записи»:
//!
//! «Атомарно: временный файл → fsync → rename; прежняя версия → `.bak`.»
//!
//! The sequence is: write `<path>.tmp` and `fsync` it, copy and sync the old
//! primary into a temporary backup, publish that backup, then atomically rename
//! the new file onto `<path>`. The primary is never moved aside: a concurrent
//! reader sees the old or new file even when publishing the replacement fails.
//!
//! Directory permissions (0700 / owner-only ACL) are *not* handled here: the
//! documents assign that to the platform setup layer. File modes are: a caller that
//! asks for one gets it applied through `std`'s Unix permission API, before any byte of
//! a secret-bearing temporary or backup is written.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::ConfigError;

/// How [`save_atomic_with`] treats an existing primary and the files it writes.
///
/// [`save_atomic`] uses the default: arbitrary text has no validator, so the previous
/// primary is always rotated into `<path>.bak`.
#[derive(Clone, Copy, Default)]
pub struct SaveOptions<'a> {
    /// Whether the text currently at `path` may become `<path>.bak`.
    ///
    /// A structured document (configuration, portal tokens) supplies its own
    /// parse-and-validate predicate. An existing primary that is missing, not text, or
    /// rejected by the predicate is then **not** copied over the backup: `.bak` stays the
    /// version that was last known to be usable, which is what a load-time fallback needs.
    /// A real read error is not treated as "nothing worth keeping": it fails the save. `None`
    /// keeps the unconditional rotation of [`save_atomic`].
    pub previous_is_usable: Option<&'a dyn Fn(&str) -> bool>,
    /// Permission bits for the temporary file and the rotated backup (Unix only), so a
    /// secrets-bearing document is never briefly group/other-readable and its backup keeps
    /// the same mode. `None` keeps the process umask.
    pub mode: Option<u32>,
}

/// Write `contents` to `path` atomically, keeping the previous version as
/// `<path>.bak`.
///
/// The parent directory is created when missing. On any failure the temporary
/// file is removed and the primary is left untouched.
pub fn save_atomic(path: &Path, contents: &str) -> Result<(), ConfigError> {
    save_atomic_with(path, contents, SaveOptions::default())
}

/// [`save_atomic`] with a validator for the existing primary and optional Unix mode.
pub fn save_atomic_with(
    path: &Path,
    contents: &str,
    options: SaveOptions<'_>,
) -> Result<(), ConfigError> {
    save_atomic_before_replace(path, contents, options, |_| {})
}

fn save_atomic_before_replace(
    path: &Path,
    contents: &str,
    options: SaveOptions<'_>,
    before_replace: impl FnOnce(&Path),
) -> Result<(), ConfigError> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    fs::create_dir_all(&directory).map_err(|source| io_error(&directory, source))?;

    let temporary = suffixed(path, ".tmp");
    let backup = suffixed(path, ".bak");

    write_synced(&temporary, contents, options.mode)?;

    let rotate = match options.previous_is_usable {
        // No validator: keep the old byte-for-byte copy of whatever is there.
        None => path.exists(),
        Some(usable) => match fs::read_to_string(path) {
            Ok(previous) => usable(&previous),
            // Missing, or not text: it cannot satisfy a text validator, so the backup stays.
            Err(source)
                if matches!(
                    source.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
                ) =>
            {
                false
            }
            // A real I/O problem must not be mistaken for "nothing worth keeping".
            Err(source) => {
                let _ = fs::remove_file(&temporary);
                return Err(io_error(path, source));
            }
        },
    };
    if rotate {
        let backup_temporary = suffixed(path, ".bak.tmp");
        // With a requested mode the backup is streamed into an already-restricted file, so
        // the previous version is never readable by group/other, not even briefly; the
        // generic writer keeps the byte-for-byte `fs::copy`.
        let copied = copy_previous(path, &backup_temporary, options.mode)
            .and_then(|()| fs::rename(&backup_temporary, &backup));
        if let Err(source) = copied {
            let _ = fs::remove_file(&backup_temporary);
            let _ = fs::remove_file(&temporary);
            return Err(io_error(path, source));
        }
    } else if let Some(mode) = options.mode {
        // Rotation was skipped but a backup from an older, permissive run may remain: a
        // caller asking for owner-only state must not keep advertising a 0644 `.bak`.
        tighten_retained_backup(&backup, mode, path, &temporary)?;
    }

    before_replace(&temporary);

    if let Err(source) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(io_error(path, source));
    }

    sync_directory(&directory);
    Ok(())
}

/// Apply `mode` to a backup kept from an older run (Unix only); a missing backup is fine.
#[cfg(unix)]
fn tighten_retained_backup(
    backup: &Path,
    mode: u32,
    primary: &Path,
    temporary: &Path,
) -> Result<(), ConfigError> {
    use std::os::unix::fs::PermissionsExt;

    match fs::set_permissions(backup, fs::Permissions::from_mode(mode)) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => {
            let _ = fs::remove_file(temporary);
            Err(io_error(primary, source))
        }
    }
}

#[cfg(not(unix))]
fn tighten_retained_backup(
    _backup: &Path,
    _mode: u32,
    _primary: &Path,
    _temporary: &Path,
) -> Result<(), ConfigError> {
    Ok(())
}

fn write_synced(path: &Path, contents: &str, mode: Option<u32>) -> Result<(), ConfigError> {
    let result = create_file(path, mode).and_then(|mut file| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    });
    match result {
        Ok(()) => Ok(()),
        Err(source) => {
            // The temporary may already exist (a previous failure) and, when the caller
            // asked for a restricted mode, may hold secret-bearing bytes: never leave it.
            let _ = fs::remove_file(path);
            Err(io_error(path, source))
        }
    }
}

/// Create or truncate the temporary/backup file, enforcing `mode` on the handle **before**
/// any byte is written. `OpenOptions::mode` only decides the permissions of a *newly
/// created* file, so a `.tmp`/`.bak.tmp` left by an earlier run could otherwise stay
/// group/other-readable while secrets are written into it.
fn create_file(path: &Path, mode: Option<u32>) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode.unwrap_or(0o666))
            .open(path)?;
        if let Some(mode) = mode {
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        fs::File::create(path)
    }
}

/// Copy the previous primary into `destination`.
///
/// With a requested mode the bytes are streamed into an already-restricted file, so the
/// copy never appears with the source's (possibly permissive) mode; without one the
/// generic byte-for-byte `fs::copy` is kept, which also preserves the old file's mode.
fn copy_previous(source: &Path, destination: &Path, mode: Option<u32>) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(mode) = mode {
        let mut input = fs::File::open(source)?;
        let mut output = create_file(destination, Some(mode))?;
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        return Ok(());
    }
    #[cfg(not(unix))]
    let _ = mode; // restricted modes are a Unix concern
    fs::copy(source, destination)?;
    fs::File::options()
        .write(true)
        .open(destination)?
        .sync_all()?;
    Ok(())
}

/// Preserve only an actual pre-audio document, never an already audio-bearing file.
pub(crate) fn preserve_pre_audio(path: &Path) -> Result<(), ConfigError> {
    let backup = suffixed(path, ".pre-audio");
    if backup.exists() || !path.exists() {
        return Ok(());
    }
    let contents = fs::read_to_string(path).map_err(|source| io_error(path, source))?;
    let document: toml::Value =
        toml::from_str(&contents).map_err(|source| ConfigError::Parse { source })?;
    if document.get("audio").is_some() {
        return Ok(());
    }
    let temporary = suffixed(path, ".pre-audio.tmp");
    let result = (|| {
        fs::copy(path, &temporary)?;
        fs::File::options()
            .write(true)
            .open(&temporary)?
            .sync_all()?;
        // hard_link is an atomic create-if-absent publication on both platforms.
        match fs::hard_link(&temporary, &backup) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    })();
    let _ = fs::remove_file(&temporary);
    result.map_err(|source| io_error(&backup, source))?;
    if let Some(directory) = path.parent() {
        sync_directory(directory);
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(directory: &Path) {
    // Best effort: making the rename durable needs a directory fsync, which is
    // only meaningful on Unix.
    if let Ok(handle) = fs::File::open(directory) {
        let _ = handle.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_directory(_directory: &Path) {}

/// `path` with `suffix` appended to its name (`config.toml` → `config.toml.bak`).
pub(crate) fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// The backup a [`save_atomic_with`] rotation writes beside `path`.
#[must_use]
pub fn backup_path(path: &Path) -> PathBuf {
    suffixed(path, ".bak")
}

fn io_error(path: &Path, source: std::io::Error) -> ConfigError {
    ConfigError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_failure_preserves_primary_for_concurrent_reader() {
        let directory =
            std::env::temp_dir().join(format!("bifrost-config-replacement-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.toml");
        fs::write(&path, "previous").unwrap();
        let mut observed = None;
        let result =
            save_atomic_before_replace(&path, "next", SaveOptions::default(), |temporary| {
                // Pause at the publication boundary; a different thread reads the
                // primary while the writer is still in its critical section.
                observed = Some(std::thread::scope(|scope| {
                    scope.spawn(|| fs::read_to_string(&path)).join().unwrap()
                }));
                // Inject a failure of the pending rename without OS-specific timing.
                fs::remove_file(temporary).unwrap();
            });
        assert!(
            result.is_err(),
            "the injected publication failure must surface"
        );
        assert_eq!(observed.unwrap().unwrap(), "previous");
        assert_eq!(fs::read_to_string(&path).unwrap(), "previous");
        fs::remove_dir_all(directory).unwrap();
    }

    fn temp_dir(label: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "bifrost-config-save-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn an_invalid_primary_never_replaces_the_usable_backup() {
        let directory = temp_dir("invalid-primary");
        let path = directory.join("config.toml");
        let backup = backup_path(&path);
        fs::write(&path, "damaged").unwrap();
        fs::write(&backup, "usable").unwrap();
        let accepts_usable = |text: &str| text == "usable";

        save_atomic_with(
            &path,
            "next",
            SaveOptions {
                previous_is_usable: Some(&accepts_usable),
                mode: None,
            },
        )
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "next");
        assert_eq!(
            fs::read_to_string(&backup).unwrap(),
            "usable",
            "an invalid primary must not be promoted into the backup"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_missing_primary_keeps_the_existing_backup() {
        let directory = temp_dir("missing-primary");
        let path = directory.join("config.toml");
        let backup = backup_path(&path);
        fs::write(&backup, "usable").unwrap();

        save_atomic_with(
            &path,
            "next",
            SaveOptions {
                previous_is_usable: Some(&|text: &str| text == "usable"),
                mode: None,
            },
        )
        .unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "next");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "usable");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_valid_primary_still_rotates_and_the_generic_writer_is_unchanged() {
        let directory = temp_dir("valid-primary");
        let path = directory.join("config.toml");
        let backup = backup_path(&path);
        fs::write(&path, "usable").unwrap();

        save_atomic_with(
            &path,
            "next",
            SaveOptions {
                previous_is_usable: Some(&|text: &str| text == "usable"),
                mode: None,
            },
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), "usable");

        // `save_atomic` has no validator: arbitrary text is rotated byte for byte.
        save_atomic(&path, "arbitrary").unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), "next");
        fs::remove_dir_all(directory).unwrap();
    }

    /// SP-12: a permissive backup retained across a skipped rotation must be tightened when
    /// the caller asks for owner-only state, without changing its contents.
    #[cfg(unix)]
    #[test]
    fn a_retained_backup_is_tightened_to_the_requested_mode() {
        use std::os::unix::fs::PermissionsExt;

        let directory = temp_dir("retained-backup");
        let path = directory.join("secrets.toml");
        let backup = backup_path(&path);
        fs::write(&path, "not valid TOML [").unwrap();
        fs::write(&backup, "previous usable").unwrap();
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o644)).unwrap();

        save_atomic_with(
            &path,
            "next",
            SaveOptions {
                previous_is_usable: Some(&|previous: &str| previous == "previous usable"),
                mode: Some(0o600),
            },
        )
        .unwrap();

        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600,
            "a retained backup must not stay group/other-readable"
        );
        assert_eq!(fs::read_to_string(&backup).unwrap(), "previous usable");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_permissive_temporary_is_restricted_before_secrets_are_written() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let directory = temp_dir("stale-temp");
        let path = directory.join("secrets.toml");
        // An earlier failed run may have left temp files with a permissive mode.
        for name in [".tmp", ".bak.tmp"] {
            let stale = suffixed(&path, name);
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o644)
                .open(&stale)
                .unwrap();
            fs::set_permissions(&stale, fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::write(&path, "previous").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        save_atomic_with(
            &path,
            "secret-bearing document",
            SaveOptions {
                previous_is_usable: None,
                mode: Some(0o600),
            },
        )
        .unwrap();

        for file in [path.clone(), backup_path(&path)] {
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600,
                "{} must be owner-only",
                file.display()
            );
        }
        assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), "previous");
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_publication_with_a_mode_leaves_valid_copies_and_no_temporary() {
        use std::os::unix::fs::PermissionsExt;

        let directory = temp_dir("mode-fault");
        let path = directory.join("secrets.toml");
        fs::write(&path, "previous").unwrap();
        // The fixture starts from the state the contract promises: an owner-only document
        // written by this helper. A failed publication must leave exactly that untouched.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let result = save_atomic_before_replace(
            &path,
            "next",
            SaveOptions {
                previous_is_usable: None,
                mode: Some(0o600),
            },
            |temporary| fs::remove_file(temporary).unwrap(),
        );
        assert!(result.is_err(), "the injected failure must surface");

        assert_eq!(fs::read_to_string(&path).unwrap(), "previous");
        assert_eq!(fs::read_to_string(backup_path(&path)).unwrap(), "previous");
        assert!(
            !suffixed(&path, ".tmp").exists(),
            "no secret temp may remain"
        );
        for file in [path.clone(), backup_path(&path)] {
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600,
                "{} keeps the owner-only mode",
                file.display()
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_requested_mode_covers_the_primary_and_the_rotated_backup() {
        use std::os::unix::fs::PermissionsExt;

        let directory = temp_dir("mode");
        let path = directory.join("secrets.toml");

        save_atomic_with(
            &path,
            "first",
            SaveOptions {
                previous_is_usable: None,
                mode: Some(0o600),
            },
        )
        .unwrap();
        save_atomic_with(
            &path,
            "second",
            SaveOptions {
                previous_is_usable: None,
                mode: Some(0o600),
            },
        )
        .unwrap();

        for file in [path.clone(), backup_path(&path)] {
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} must stay owner-only", file.display());
        }
        fs::remove_dir_all(directory).unwrap();
    }
}
