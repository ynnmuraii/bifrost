//! GitHub release checks and verified, same-directory binary replacement.
//! Shared by the GUI and headless updater roles; the input agent has no HTTP dependency.
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ring::digest::{digest, SHA256};
use ring::signature::{UnparsedPublicKey, ED25519};
use semver::Version;
use serde::Deserialize;

pub const RELEASES: &str = "https://github.com/ynnmuraii/bifrost/releases";
pub const LATEST: &str = "https://api.github.com/repos/ynnmuraii/bifrost/releases/latest";
const CAP: u64 = 200 * 1024 * 1024;
// Ed25519 raw public key; the matching PEM is shipped in packaging/.
const RELEASE_SIGNING_PUBLIC_KEY: [u8; 32] = [
    0x3c, 0xf6, 0x88, 0xe9, 0xbd, 0xd3, 0x52, 0x36, 0xe2, 0xa5, 0x85, 0xa8, 0xe6, 0xf3, 0x76, 0xf9,
    0x04, 0x80, 0xc7, 0xb3, 0x32, 0x8a, 0x37, 0x26, 0x37, 0x29, 0xf7, 0x51, 0xda, 0x7a, 0x17, 0x7a,
];

#[derive(Debug, Clone, PartialEq, Default)]
pub enum State {
    #[default]
    Idle,
    Checking,
    Current,
    Available(Release),
    Downloading {
        received: u64,
        total: Option<u64>,
    },
    Restarting,
    Error(String),
}
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Check,
    Startup(bool),
    Later,
    Skip,
    Confirm,
    Install,
    ConfirmAll,
    InstallAll,
    RemoteEnabled(bool),
    Cancel,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    pub html_url: String,
    pub assets: Vec<Asset>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
}
impl Release {
    pub fn version(&self) -> Result<Version, String> {
        parse_version(&self.tag_name)
    }
    pub fn asset(&self, platform: &str) -> Result<&Asset, String> {
        let version = self.version()?;
        let suffix = match platform {
            "windows" => "windows-x86_64.exe",
            "linux" => "linux-x86_64.tar.gz",
            _ => return Err("Unsupported update platform".into()),
        };
        let name = format!("bifrost-{version}-{suffix}");
        self.assets
            .iter()
            .find(|a| a.name == name)
            .ok_or_else(|| format!("Missing asset: {name}"))
    }
}
pub fn parse_version(tag: &str) -> Result<Version, String> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag)).map_err(|e| e.to_string())
}
pub fn offer(
    release: &Release,
    current: &str,
    skipped: Option<[u64; 3]>,
    manual: bool,
) -> Result<bool, String> {
    let version = release.version()?;
    Ok(!release.draft
        && !release.prerelease
        && version.pre.is_empty()
        && version.cmp_precedence(&parse_version(current)?).is_gt()
        && (manual || skipped != Some([version.major, version.minor, version.patch])))
}
/// Exact host names, never suffix matching or userinfo tricks.
pub fn allowed_asset_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|u| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.port_or_known_default() == Some(443)
            && matches!(
                u.host_str(),
                Some(
                    "github.com"
                        | "objects.githubusercontent.com"
                        | "release-assets.githubusercontent.com"
                )
            )
    })
}
fn client(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .user_agent(format!("bifrost/{}", env!("CARGO_PKG_VERSION")))
        // Inspect every redirect ourselves, before sending a request to its destination.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(timeout))
        .build()
        .into()
}
pub fn check() -> Result<Release, String> {
    let mut response = client(Duration::from_secs(10))
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("Release metadata is too large".into());
    }
    let release = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    verify_release_manifest(&release, &RELEASE_SIGNING_PUBLIC_KEY, |url, cap| {
        download(url, cap, &mut |_, _| {})
    })?;
    Ok(release)
}

fn verify_release_manifest(
    release: &Release,
    public_key: &[u8],
    fetch: impl FnMut(&str, u64) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    let asset = release.asset(std::env::consts::OS)?;
    let sums = signed_checksums(release, public_key, fetch)?;
    let sums = std::str::from_utf8(&sums).map_err(|e| e.to_string())?;
    expected_hash(sums, &asset.name).map(|_| ())
}
fn download(
    value: &str,
    cap: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut location = value.to_owned();
    for _ in 0..6 {
        if !allowed_asset_url(&location) {
            return Err(format!("Untrusted asset URL: {location}"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Download timed out".into());
        }
        let mut response = client(remaining)
            .get(&location)
            .call()
            .map_err(|e| e.to_string())?;
        if response.status().is_redirection() {
            let next = response
                .headers()
                .get("location")
                .and_then(|s| s.to_str().ok())
                .ok_or("Redirect without Location")?;
            location = url::Url::parse(&location)
                .map_err(|e| e.to_string())?
                .join(next)
                .map_err(|e| e.to_string())?
                .into();
            continue;
        }
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status()));
        }
        let size = response
            .headers()
            .get("content-length")
            .and_then(|s| s.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        if size.is_some_and(|size| size > cap) {
            return Err("Download is too large".into());
        }
        let mut bytes = Vec::new();
        let mut reader = response.body_mut().as_reader();
        let mut buffer = [0; 64 * 1024];
        loop {
            let n = reader.read(&mut buffer).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            if bytes.len() as u64 + n as u64 > cap {
                return Err("Download is too large".into());
            }
            bytes.extend_from_slice(&buffer[..n]);
            progress(bytes.len() as u64, size);
        }
        return Ok(bytes);
    }
    Err("Too many redirects".into())
}
pub fn expected_hash(sums: &str, filename: &str) -> Result<[u8; 32], String> {
    let mut found = None;
    for line in sums.lines() {
        let Some((hash, name)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if name.trim_start().trim_start_matches('*') != filename {
            continue;
        }
        if found.is_some() || hash.len() != 64 || !hash.is_ascii() {
            return Err("Invalid or duplicate SHA256SUMS entry".into());
        }
        let mut digest = [0; 32];
        for (index, byte) in digest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hash[index * 2..index * 2 + 2], 16)
                .map_err(|_| "Invalid SHA256SUMS hash")?;
        }
        found = Some(digest);
    }
    found.ok_or_else(|| format!("Missing SHA256SUMS entry: {filename}"))
}
pub fn verify(bytes: &[u8], sums: &str, filename: &str) -> Result<(), String> {
    let expected = expected_hash(sums, filename)?;
    if digest(&SHA256, bytes).as_ref() != expected {
        return Err("SHA256 mismatch; nothing was replaced".into());
    }
    Ok(())
}
fn signed_checksums(
    release: &Release,
    public_key: &[u8],
    mut fetch: impl FnMut(&str, u64) -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, String> {
    let signature = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt.sig")
        .ok_or("Signature verification failed: missing SHA256SUMS.txt.sig")?;
    let sums = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .ok_or("Signature verification failed: missing SHA256SUMS.txt")?;
    let signature = fetch(&signature.browser_download_url, 64)
        .map_err(|e| format!("Signature verification failed: {e}"))?;
    let sums = fetch(&sums.browser_download_url, 1024 * 1024)?;
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(&sums, &signature)
        .map_err(|_| "Signature verification failed: invalid SHA256SUMS.txt.sig")?;
    Ok(sums)
}
/// Downloads and authenticates the archive before extracting a single bounded regular file.
pub fn prepare(
    release: &Release,
    progress: &mut impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    prepare_with(
        release,
        &RELEASE_SIGNING_PUBLIC_KEY,
        &mut |url, cap| download(url, cap, &mut |_, _| {}),
        &mut |url, cap, progress| download(url, cap, progress),
        progress,
    )
}

/// [`prepare`] with the network reached through its two fetch seams.
///
/// `manifest_fetch` serves `SHA256SUMS.txt.sig` and `SHA256SUMS.txt`; `archive_fetch` serves
/// the archive and reports progress. The order is the security property: the manifest is
/// authenticated before the archive is fetched, the archive's hash is checked before a byte
/// is extracted, and only a verified binary is ever returned for [`replace`]. Production
/// passes the real downloader and the embedded key.
fn prepare_with(
    release: &Release,
    public_key: &[u8],
    manifest_fetch: &mut impl FnMut(&str, u64) -> Result<Vec<u8>, String>,
    archive_fetch: &mut impl FnMut(
        &str,
        u64,
        &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<Vec<u8>, String>,
    progress: &mut impl FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    let asset = release.asset(std::env::consts::OS)?;
    let sums = signed_checksums(release, public_key, |url, cap| manifest_fetch(url, cap))?;
    let sums = std::str::from_utf8(&sums).map_err(|e| e.to_string())?;
    let bytes = archive_fetch(&asset.browser_download_url, CAP, &mut |received, total| {
        progress(received, total)
    })?;
    verify(&bytes, sums, &asset.name)?;
    if cfg!(windows) {
        return Ok(bytes);
    }
    extract_linux(&bytes)
}
fn extract_linux(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let mut binary = None;
    for entry in archive.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path().map_err(|e| e.to_string())?;
        if path.strip_prefix(".").unwrap_or(&path) != Path::new("bifrost") {
            continue;
        }
        if !entry.header().entry_type().is_file() || entry.size() > CAP || binary.is_some() {
            return Err("Invalid bifrost archive entry".into());
        }
        let mut data = Vec::new();
        entry
            .by_ref()
            .take(CAP + 1)
            .read_to_end(&mut data)
            .map_err(|e| e.to_string())?;
        if data.len() as u64 > CAP {
            return Err("Extracted binary is too large".into());
        }
        binary = Some(data);
    }
    binary.ok_or_else(|| "Archive has no bifrost binary".into())
}
pub fn paths(target: &Path) -> (PathBuf, PathBuf) {
    (
        target.with_extension(if cfg!(windows) { "exe.new" } else { "new" }),
        target.with_extension(if cfg!(windows) { "exe.old" } else { "old" }),
    )
}
pub fn clean_old(target: &Path) {
    let _ = fs::remove_file(paths(target).1);
}

/// Suffix of the marker file a package manager installs next to the binary it owns.
///
/// An explicit marker, never a heuristic: an unwritable directory proves nothing (a protected
/// folder is not a package, and a Nix store path is unwritable without being a package), and
/// only the package knows that it owns this file. The marker is named after the binary rather
/// than a fixed directory-wide name, because `/usr/bin` is shared with every other package.
pub const PACKAGE_MANAGED_MARKER: &str = ".package-managed";
/// The stable prefix code every package-managed refusal carries in its `detail`.
///
/// The window localizes by this code instead of by the English remainder, and a new IPC
/// status value is never needed for it.
pub const PACKAGE_MANAGED_CODE: &str = "package-managed";

/// The two literals, as `packaging/package-managed.contract` states them.
///
/// The packages install the marker by that file name and the core recognizes refusals by that
/// code; a test pins both against the file so the three can never drift apart silently.
#[must_use]
pub fn contract() -> (&'static str, &'static str) {
    let mut marker = None;
    let mut code = None;
    for line in include_str!("../../../packaging/package-managed.contract").lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("marker=") {
            marker = Some(value);
        } else if let Some(value) = line.strip_prefix("code=") {
            code = Some(value);
        }
    }
    (
        marker.expect("the contract file names the marker"),
        code.expect("the contract file names the refusal code"),
    )
}

/// The marker a package manager would have placed next to `target`.
pub fn package_marker(target: &Path) -> PathBuf {
    let mut name = target.file_name().map_or_else(
        || std::ffi::OsString::from("bifrost"),
        std::ffi::OsString::from,
    );
    name.push(PACKAGE_MANAGED_MARKER);
    match target.parent() {
        Some(dir) => dir.join(name),
        None => PathBuf::from(name),
    }
}

/// The refusal `detail` when `target` is owned by a package manager, or `None`.
///
/// The first line of the marker may name the manager (`deb`, `rpm`, `aur`, `nix`, `appimage`);
/// it is bounded and sanitized here because a refusal `detail` travels to other computers.
pub fn package_managed_refusal(target: &Path) -> Option<String> {
    let marker = package_marker(target);
    if fs::symlink_metadata(&marker).is_err() {
        return None;
    }
    let mut name = String::new();
    if let Ok(file) = fs::File::open(&marker) {
        let _ = file.take(256).read_to_string(&mut name);
    }
    let manager: String = name
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(32)
        .collect();
    Some(if manager.is_empty() {
        PACKAGE_MANAGED_CODE.to_owned()
    } else {
        format!("{PACKAGE_MANAGED_CODE}:{manager}")
    })
}

/// The manager named by a package-managed refusal `detail`, when the prefix code is present.
///
/// An empty string means the code is there without a manager name; `None` means the `detail`
/// is not a package-managed refusal at all.
pub fn package_managed_manager(detail: &str) -> Option<&str> {
    let rest = detail.strip_prefix(PACKAGE_MANAGED_CODE)?;
    Some(rest.strip_prefix(':').unwrap_or("").trim())
}

/// The installed executable this process updates, resolved the way every write resolves it.
///
/// Canonicalized on purpose: a symlinked install (`/usr/bin/bifrost` → `/usr/lib/bifrost/bifrost`)
/// updates and is checked next to its real file, never next to the link.
pub fn installed_exe() -> Result<PathBuf, String> {
    std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| e.to_string())
}

/// The only way either role takes the install lock.
///
/// A package-managed install is refused before a single file is created next to the binary:
/// no `.update.lock`, no staged `.new`, no `.old`, and no download. Callers hold the returned
/// lock through [`prepare`], [`replace`] and the restart hand-off.
pub fn begin_install(target: &Path) -> Result<fs::File, String> {
    if let Some(detail) = package_managed_refusal(target) {
        return Err(detail);
    }
    install_lock(target)
}

/// One updater owns this executable from preparation through restart. OS locks release on crash.
fn install_lock(target: &Path) -> Result<fs::File, String> {
    let path = PathBuf::from(format!("{}.update.lock", target.display()));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.try_lock()
        .map_err(|e| format!("Another updater is active: {e}"))?;
    Ok(file)
}
/// Canonicalize at the call site: a symlink install updates its target, not the link.
pub fn replace(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let (next, old) = paths(target);
    // Remove only our known staging path; create_new rejects a concurrent/symlink writer.
    match fs::remove_file(&next) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&next)?;
        file.write_all(bytes)?;
        file.set_permissions(fs::metadata(target)?.permissions())?;
        file.sync_all()?;
        drop(file);
        match fs::remove_file(&old) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        publish(&next, target, &old)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&next);
    }
    result
}

/// Puts the staged `next` in place of `target`, keeping the previous binary in `old`.
///
/// Windows has to move the running executable aside first, so a failed final rename is rolled
/// back; elsewhere the previous binary is copied before the rename. Either way the installed
/// binary survives a failure — the caller removes the staging file.
fn publish(next: &Path, target: &Path, old: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        fs::rename(target, old)?;
        if let Err(error) = fs::rename(next, target) {
            let _ = fs::rename(old, target);
            return Err(error);
        }
    }
    #[cfg(not(windows))]
    {
        fs::copy(target, old)?;
        fs::File::open(old)?.sync_all()?;
        fs::rename(next, target)?;
        if let Some(parent) = target.parent() {
            fs::File::open(parent)?.sync_all()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn install_lock_excludes_another_updater_until_owner_drops() {
        let target =
            std::env::temp_dir().join(format!("bifrost-update-lock-test-{}", std::process::id()));
        let first = install_lock(&target).unwrap();
        assert!(install_lock(&target).is_err());
        drop(first);
        let second = install_lock(&target).unwrap();
        drop(second);
        fs::remove_file(format!("{}.update.lock", target.display())).unwrap();
    }

    fn marker_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bifrost-package-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn contract_file_and_implementation_name_the_same_marker_and_code() {
        let (marker, code) = contract();
        assert_eq!(PACKAGE_MANAGED_MARKER, marker);
        assert_eq!(PACKAGE_MANAGED_CODE, code);
    }

    #[test]
    fn a_marker_refuses_the_install_before_the_lock_file_exists() {
        let dir = marker_dir("refusal");
        let target = dir.join("bifrost");
        fs::write(&target, b"the packaged binary").unwrap();
        assert!(
            package_managed_refusal(&target).is_none(),
            "no marker, no refusal"
        );
        fs::write(package_marker(&target), b"deb\n").unwrap();

        let detail = package_managed_refusal(&target).expect("the marker refuses");
        assert_eq!(detail, "package-managed:deb");
        assert_eq!(package_managed_manager(&detail), Some("deb"));

        let error = begin_install(&target).expect_err("a packaged binary is never replaced");
        assert_eq!(error, detail);
        // The whole point: the refusal happens before anything is created next to the binary.
        assert!(!PathBuf::from(format!("{}.update.lock", target.display())).exists());
        assert!(!paths(&target).0.exists());
        assert!(!paths(&target).1.exists());
        assert_eq!(fs::read(&target).unwrap(), b"the packaged binary");

        // Without the marker the same call takes the lock, so the marker alone decides.
        fs::remove_file(package_marker(&target)).unwrap();
        let lock = begin_install(&target).expect("an unmanaged binary updates");
        drop(lock);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_marker_without_a_usable_name_still_carries_the_code() {
        let dir = marker_dir("bare");
        let target = dir.join("bifrost");
        fs::write(&target, b"binary").unwrap();
        // A first line that is not a manager name (blank, or non-ASCII like this Cyrillic
        // word) still refuses; only the code travels.
        fs::write(
            package_marker(&target),
            "  \n\u{43d}\u{435} \u{43c}\u{435}\u{43d}\u{435}\u{434}\u{436}\u{435}\u{440}\n",
        )
        .unwrap();
        // A Cyrillic or empty first line is not a manager name; the code still travels.
        assert_eq!(
            package_managed_refusal(&target).as_deref(),
            Some(PACKAGE_MANAGED_CODE)
        );
        assert_eq!(
            package_managed_manager(PACKAGE_MANAGED_CODE),
            Some(""),
            "the code alone is still a package-managed refusal"
        );
        assert_eq!(
            package_managed_manager("Another updater is active"),
            None,
            "an unrelated refusal is never read as package-managed"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_marker_is_named_after_the_binary_not_the_directory() {
        let dir = marker_dir("shared");
        let target = dir.join("bifrost");
        assert_eq!(
            package_marker(&target),
            dir.join("bifrost.package-managed"),
            "a shared directory such as /usr/bin cannot make another package's binary managed"
        );
        assert_eq!(
            package_managed_refusal(&dir.join("other")),
            None,
            "another executable in the same directory stays updatable"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_symlinked_install_is_checked_next_to_its_real_file() {
        let dir = marker_dir("symlink");
        let real_dir = dir.join("lib");
        fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("bifrost");
        fs::write(&real, b"the packaged binary").unwrap();
        let link = dir.join("bifrost");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(windows)]
        let link = match std::os::windows::fs::symlink_file(&real, &link) {
            Ok(()) => link,
            Err(error) if error.raw_os_error() == Some(1314) => {
                // No SeCreateSymbolicLinkPrivilege: exercise a real directory
                // junction instead. Only the two fixture-relative names reach cmd.
                let result = std::process::Command::new("cmd.exe")
                    .args(["/d", "/c", "mklink", "/J", "alias", "lib"])
                    .current_dir(&dir)
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "cannot create test junction: {result:?}"
                );
                dir.join("alias/bifrost")
            }
            Err(error) => panic!("cannot create test symlink: {error}"),
        };

        fs::write(package_marker(&real), b"rpm").unwrap();
        // A file link has its own unmarked name. A directory alias already
        // exposes the real marker under both paths.
        if fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
        {
            assert!(
                package_managed_refusal(&link).is_none(),
                "the link is not managed"
            );
        } else {
            assert_eq!(
                package_managed_refusal(&link).as_deref(),
                Some("package-managed:rpm")
            );
        }
        let target = fs::canonicalize(&link).unwrap();
        assert_eq!(target, fs::canonicalize(&real).unwrap());
        assert_ne!(target, fs::canonicalize(&dir).unwrap().join("bifrost"));
        assert_eq!(begin_install(&target).unwrap_err(), "package-managed:rpm");
        assert!(!real_dir.join("bifrost.update.lock").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn embedded_release_key_matches_packaged_spki() {
        use spki::der::DecodePem;
        let public = spki::SubjectPublicKeyInfoOwned::from_pem(include_str!(
            "../../../packaging/release-signing-public-key.pem"
        ))
        .expect("the packaged key must be a PEM-encoded SPKI");
        assert_eq!(public.algorithm.oid.to_string(), "1.3.101.112", "Ed25519");
        assert!(
            public.algorithm.parameters.is_none(),
            "Ed25519 has no parameters"
        );
        assert_eq!(
            public
                .subject_public_key
                .as_bytes()
                .expect("a byte-aligned key"),
            RELEASE_SIGNING_PUBLIC_KEY,
            "the binary pin and the key used by release.yml must not drift apart",
        );
    }

    fn release() -> Release {
        serde_json::from_str(include_str!("../tests/fixtures/latest-release.json")).unwrap()
    }
    #[test]
    fn release_decisions() {
        let r = release();
        assert_eq!(r.name.as_deref(), Some("Bifrost 0.1.3"));
        assert!(offer(&r, "0.1.2", None, false).unwrap());
        assert!(!offer(&r, "0.1.3", None, false).unwrap());
        assert!(!offer(&r, "0.1.4", None, false).unwrap());
        assert!(!offer(&r, "0.1.3+dev", None, false).unwrap());
        assert!(offer(&r, "0.1.3-dev", None, false).unwrap());
        assert!(!offer(&r, "0.1.2", Some([0, 1, 3]), false).unwrap());
        assert!(offer(&r, "0.1.2", Some([0, 1, 3]), true).unwrap());
        assert_eq!(
            parse_version("v1.2.3").unwrap(),
            parse_version("1.2.3").unwrap()
        );
        assert!(parse_version("garbage").is_err());
        assert!(r.asset("windows").unwrap().name.ends_with(".exe"));
        assert!(r.asset("linux").unwrap().name.ends_with(".tar.gz"));
        assert!(r.asset("macos").is_err());
    }
    #[test]
    fn extracts_release_tar_layout_without_running_scripts() {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, data) in [
            ("./bifrost", b"binary".as_slice()),
            ("./install.sh", b"do not run".as_slice()),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, name, data).unwrap();
        }
        let tar = tar.into_inner().unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar).unwrap();
        assert_eq!(extract_linux(&gzip.finish().unwrap()).unwrap(), b"binary");
    }
    #[test]
    fn checksum_decisions() {
        let sums =
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  bifrost.exe\n";
        assert!(verify(b"", sums, "bifrost.exe").is_ok());
        assert!(verify(b"modified", sums, "bifrost.exe").is_err());
        assert!(verify(b"", sums, "missing").is_err());
        assert!(expected_hash("not-a-hash  bifrost.exe", "bifrost.exe").is_err());
    }
    fn signing_key() -> ring::signature::Ed25519KeyPair {
        let pkcs8 =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .unwrap();
        ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }
    fn authenticate(
        sums: &[u8],
        signature: Option<&[u8]>,
        public_key: &[u8],
    ) -> Result<Vec<u8>, String> {
        let mut release = release();
        release.assets = vec![Asset {
            name: "SHA256SUMS.txt".into(),
            browser_download_url: "https://github.com/sums".into(),
        }];
        if signature.is_some() {
            release.assets.push(Asset {
                name: "SHA256SUMS.txt.sig".into(),
                browser_download_url: "https://github.com/signature".into(),
            });
        }
        signed_checksums(&release, public_key, |url, cap| {
            assert!(allowed_asset_url(url));
            match url {
                "https://github.com/signature" => {
                    assert_eq!(cap, 64);
                    Ok(signature.unwrap().to_vec())
                }
                "https://github.com/sums" => Ok(sums.to_vec()),
                _ => panic!("Binary must not be downloaded during signature verification"),
            }
        })
    }

    #[test]
    fn offered_release_requires_a_signed_manifest_entry_for_its_exact_version() {
        use ring::signature::KeyPair;
        let key = signing_key();
        let mut release = release();
        release
            .assets
            .retain(|asset| asset.name.starts_with("bifrost-"));
        let filename = release.asset(std::env::consts::OS).unwrap().name.clone();
        release.assets.extend([
            Asset {
                name: "SHA256SUMS.txt".into(),
                browser_download_url: "https://github.com/sums".into(),
            },
            Asset {
                name: "SHA256SUMS.txt.sig".into(),
                browser_download_url: "https://github.com/sums.sig".into(),
            },
        ]);
        let sums = format!(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  {filename}\n"
        );
        let signature = key.sign(sums.as_bytes());
        let fetch = |url: &str, _cap: u64| {
            assert!(allowed_asset_url(url));
            Ok(if url.ends_with(".sig") {
                signature.as_ref().to_vec()
            } else {
                sums.as_bytes().to_vec()
            })
        };
        assert!(verify_release_manifest(&release, key.public_key().as_ref(), fetch).is_ok());

        release.tag_name = "v9.9.9".into();
        release.assets.push(Asset {
            name: filename.replace("0.1.3", "9.9.9"),
            browser_download_url: "https://github.com/binary".into(),
        });
        assert!(verify_release_manifest(&release, key.public_key().as_ref(), fetch).is_err());
    }
    #[test]
    fn release_signature_accepts_valid_exact_bytes() {
        use ring::signature::KeyPair;
        let key = signing_key();
        let sums = b"exact checksums bytes\r\n";
        let signature = key.sign(sums);
        assert_eq!(
            authenticate(sums, Some(signature.as_ref()), key.public_key().as_ref()).unwrap(),
            sums
        );
    }
    #[test]
    fn release_signature_rejects_tampered_checksums() {
        use ring::signature::KeyPair;
        let key = signing_key();
        let signature = key.sign(b"checksums\n");
        let error = authenticate(
            b"checksums\r\n",
            Some(signature.as_ref()),
            key.public_key().as_ref(),
        )
        .unwrap_err();
        assert!(error.starts_with("Signature verification failed:"));
    }
    #[test]
    fn release_signature_rejects_wrong_key() {
        use ring::signature::KeyPair;
        let key = signing_key();
        let other = signing_key();
        let sums = b"checksums\n";
        let signature = key.sign(sums);
        assert!(authenticate(sums, Some(signature.as_ref()), other.public_key().as_ref()).is_err());
    }
    #[test]
    fn release_signature_rejects_missing_asset_before_fetching() {
        let mut release = release();
        release.assets.retain(|a| a.name != "SHA256SUMS.txt.sig");
        let error = signed_checksums(&release, &RELEASE_SIGNING_PUBLIC_KEY, |_, _| {
            panic!("Missing signature must fail before any download")
        })
        .unwrap_err();
        assert_eq!(
            error,
            "Signature verification failed: missing SHA256SUMS.txt.sig"
        );
    }
    #[test]
    fn release_signature_rejects_unavailable_signature_before_checksums() {
        let mut release = release();
        release.assets.push(Asset {
            name: "SHA256SUMS.txt.sig".into(),
            browser_download_url: "https://github.com/signature".into(),
        });
        let error = signed_checksums(&release, &RELEASE_SIGNING_PUBLIC_KEY, |url, cap| {
            assert_eq!(url, "https://github.com/signature");
            assert_eq!(cap, 64);
            Err("HTTP 404".into())
        })
        .unwrap_err();
        assert_eq!(error, "Signature verification failed: HTTP 404");
    }
    #[test]
    fn release_signature_rejects_truncated_and_garbage_signatures() {
        use ring::signature::KeyPair;
        let key = signing_key();
        let sums = b"checksums\n";
        let signature = key.sign(sums);
        for invalid in [
            &[][..],
            &signature.as_ref()[..63],
            &[0u8; 64][..],
            &[0u8; 65][..],
        ] {
            let error = authenticate(sums, Some(invalid), key.public_key().as_ref()).unwrap_err();
            assert!(error.starts_with("Signature verification failed:"));
        }
    }
    #[test]
    fn url_boundary() {
        for good in [
            "https://github.com/a",
            "https://objects.githubusercontent.com/a",
            "https://release-assets.githubusercontent.com/a",
        ] {
            assert!(allowed_asset_url(good));
        }
        for bad in [
            "http://github.com/a",
            "https://github.com.evil/a",
            "https://github.com@evil/a",
            "https://evil@github.com/a",
            "file:///a",
            "https://github.com:444/a",
        ] {
            assert!(!allowed_asset_url(bad));
        }
    }
    #[test]
    fn same_directory_replace_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("bifrost-replace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join(if cfg!(windows) {
            "bifrost.exe"
        } else {
            "bifrost"
        });
        fs::write(&target, b"old").unwrap();
        fs::write(paths(&target).0, b"stale").unwrap();
        replace(&target, b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read(paths(&target).1).unwrap(), b"old");
        assert!(!paths(&target).0.exists());
        clean_old(&target);
        assert!(!paths(&target).1.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    /// The bytes a release archive carries, wrapped the way the current platform ships them.
    fn release_archive(binary: &[u8]) -> Vec<u8> {
        if cfg!(windows) {
            return binary.to_vec();
        }
        gzip(tar_with(&[("./bifrost", binary)]))
    }

    fn gzip(tar: Vec<u8>) -> Vec<u8> {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar).unwrap();
        gzip.finish().unwrap()
    }

    fn tar_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, name, *data).unwrap();
        }
        tar.into_inner().unwrap()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        digest(&SHA256, bytes)
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// One release served entirely through the fetch seams, signed by a key that exists only
    /// in this test; the packaged key and the real downloader are never involved.
    fn seam_release(key: &ring::signature::Ed25519KeyPair, archive: &[u8]) -> (Release, Vec<u8>) {
        let mut release = release();
        let suffix = if cfg!(windows) {
            "windows-x86_64.exe"
        } else {
            "linux-x86_64.tar.gz"
        };
        let name = format!("bifrost-{}-{suffix}", release.version().unwrap());
        let sums = format!("{}  {name}\n", sha256_hex(archive));
        let signature = key.sign(sums.as_bytes());
        release.assets = vec![
            Asset {
                name,
                browser_download_url: "https://github.com/binary".into(),
            },
            Asset {
                name: "SHA256SUMS.txt".into(),
                browser_download_url: "https://github.com/sums".into(),
            },
            Asset {
                name: "SHA256SUMS.txt.sig".into(),
                browser_download_url: "https://github.com/sums.sig".into(),
            },
        ];
        (release, signature.as_ref().to_vec())
    }

    #[test]
    fn preparation_authenticates_the_manifest_before_the_archive_reaches_extraction() {
        use ring::signature::KeyPair;
        let key = signing_key();
        let binary = b"the verified bifrost binary".to_vec();
        let archive = release_archive(&binary);
        let (release, signature) = seam_release(&key, &archive);
        let sums = format!(
            "{}  {}\n",
            sha256_hex(&archive),
            release.asset(std::env::consts::OS).unwrap().name
        );

        let mut manifest_fetch = |url: &str, cap: u64| -> Result<Vec<u8>, String> {
            assert!(allowed_asset_url(url));
            match url {
                "https://github.com/sums.sig" => {
                    assert_eq!(cap, 64);
                    Ok(signature.clone())
                }
                "https://github.com/sums" => {
                    assert_eq!(cap, 1024 * 1024);
                    Ok(sums.as_bytes().to_vec())
                }
                other => panic!("the manifest fetch must not touch {other}"),
            }
        };
        let mut archive_fetch =
            |url: &str, cap: u64, progress: &mut dyn FnMut(u64, Option<u64>)| {
                assert!(allowed_asset_url(url));
                assert_eq!(url, "https://github.com/binary");
                assert_eq!(cap, CAP);
                progress(archive.len() as u64, Some(archive.len() as u64));
                Ok(archive.clone())
            };
        let mut updates = 0;
        let mut progress = |received: u64, total: Option<u64>| {
            updates += 1;
            assert_eq!(received, archive.len() as u64);
            assert_eq!(total, Some(archive.len() as u64));
        };
        let bytes = prepare_with(
            &release,
            key.public_key().as_ref(),
            &mut manifest_fetch,
            &mut archive_fetch,
            &mut progress,
        )
        .expect("a correctly signed manifest prepares the verified binary");
        assert_eq!(bytes, binary);
        assert_eq!(updates, 1, "the download reports its progress");

        // A signature that does not cover the manifest stops the chain before the archive.
        let mut wrong_signature = |url: &str, _cap: u64| -> Result<Vec<u8>, String> {
            Ok(if url.ends_with(".sig") {
                vec![0u8; 64]
            } else {
                sums.as_bytes().to_vec()
            })
        };
        let mut never_fetched =
            |_url: &str, _cap: u64, _progress: &mut dyn FnMut(u64, Option<u64>)| {
                panic!("the archive must not be fetched before the manifest verifies")
            };
        let error = prepare_with(
            &release,
            key.public_key().as_ref(),
            &mut wrong_signature,
            &mut never_fetched,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert!(error.starts_with("Signature verification failed:"));

        // A signed manifest that names another archive stops at the hash, before extraction.
        let other = release_archive(b"a different binary");
        let mut swapped =
            |_url: &str, _cap: u64, _progress: &mut dyn FnMut(u64, Option<u64>)| Ok(other.clone());
        let error = prepare_with(
            &release,
            key.public_key().as_ref(),
            &mut manifest_fetch,
            &mut swapped,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error, "SHA256 mismatch; nothing was replaced");
    }

    #[test]
    fn preparation_refuses_a_release_without_this_platforms_binary_asset() {
        let mut release = release();
        // Releases publish x86_64 archives only: on any other host the updater must
        // hit the honest missing-asset refusal and fetch nothing.
        release
            .assets
            .retain(|asset| !asset.name.starts_with("bifrost-"));
        let suffix = if cfg!(windows) {
            "windows-x86_64.exe"
        } else {
            "linux-x86_64.tar.gz"
        };
        let expected = format!(
            "Missing asset: bifrost-{}-{suffix}",
            release.version().unwrap()
        );
        let mut no_manifest = |_url: &str, _cap: u64| {
            panic!("the manifest must not be fetched without a binary asset")
        };
        let mut no_archive =
            |_url: &str, _cap: u64, _progress: &mut dyn FnMut(u64, Option<u64>)| {
                panic!("the archive must not be fetched without a binary asset")
            };
        let error = prepare_with(
            &release,
            &[0u8; 32],
            &mut no_manifest,
            &mut no_archive,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error, expected);
    }

    #[test]
    fn extraction_refuses_duplicate_symlink_and_oversized_entries() {
        let duplicate = gzip(tar_with(&[
            ("./bifrost", b"first".as_slice()),
            ("./bifrost", b"second".as_slice()),
        ]));
        assert!(extract_linux(&duplicate).is_err(), "one binary at most");

        let mut symlink = tar::Header::new_gnu();
        symlink.set_entry_type(tar::EntryType::Symlink);
        symlink.set_size(0);
        symlink.set_mode(0o777);
        symlink.set_link_name("bifrost").unwrap();
        symlink.set_path("bifrost").unwrap();
        symlink.set_cksum();
        let mut tar = tar::Builder::new(Vec::new());
        tar.append(&symlink, std::io::empty()).unwrap();
        assert!(
            extract_linux(&gzip(tar.into_inner().unwrap())).is_err(),
            "a link is never the binary"
        );

        let mut oversized = tar::Header::new_gnu();
        oversized.set_size(CAP + 1);
        oversized.set_mode(0o755);
        oversized.set_path("bifrost").unwrap();
        oversized.set_cksum();
        let mut raw = oversized.as_bytes().to_vec();
        raw.extend_from_slice(&[0u8; 1024]);
        assert!(
            extract_linux(&gzip(raw)).is_err(),
            "an entry larger than the cap is refused from its header"
        );
    }
}

#[cfg(test)]
mod publish_tests {
    use super::*;

    #[test]
    fn a_failed_publish_keeps_the_installed_binary() {
        let dir = std::env::temp_dir().join(format!("bifrost-publish-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join(if cfg!(windows) {
            "bifrost.exe"
        } else {
            "bifrost"
        });
        fs::write(&target, b"the installed binary").unwrap();
        let (next, old) = paths(&target);
        // Nothing was staged: publishing must fail after the previous binary was moved aside
        // (Windows) or copied (elsewhere), which is the rollback path the tests cannot reach
        // by racing the real rename.
        assert!(!next.exists());
        let error = publish(&next, &target, &old).expect_err("no staged file to publish");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            fs::read(&target).unwrap(),
            b"the installed binary",
            "a failed publish never leaves the installation without its binary"
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
