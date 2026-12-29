//! Shared preflight for the core, window and headless installer. No network or writes.
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const UNSUPPORTED: &str =
    "No compatible release binary. Update from source or with your package manager.";
const PACKAGE_MANAGED_MARKER: &str = ".package-managed";
const PACKAGE_MANAGED_CODE: &str = "package-managed";

/// Only targets actually published by release.yml may select a binary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReleaseTarget {
    WindowsX64,
    LinuxX64,
}

impl ReleaseTarget {
    pub fn current() -> Result<Self, &'static str> {
        if !cfg!(target_pointer_width = "64") {
            return Err(UNSUPPORTED);
        }
        // Static and musl builds cannot establish the host's dynamic glibc ABI.
        #[cfg(all(
            target_os = "linux",
            target_env = "gnu",
            not(target_feature = "crt-static")
        ))]
        let glibc = {
            // SAFETY: glibc returns a non-null, NUL-terminated static version string.
            unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) }
                .to_str()
                .ok()
        };
        #[cfg(not(all(
            target_os = "linux",
            target_env = "gnu",
            not(target_feature = "crt-static")
        )))]
        let glibc = None;
        Self::for_host(std::env::consts::OS, std::env::consts::ARCH, glibc)
    }

    fn for_host(os: &str, arch: &str, glibc: Option<&str>) -> Result<Self, &'static str> {
        match (os, arch) {
            ("windows", "x86_64") => Ok(Self::WindowsX64),
            ("linux", "x86_64") => {
                let mut parts = glibc.ok_or(UNSUPPORTED)?.split('.');
                let mut next = || {
                    parts
                        .next()
                        .and_then(|s| s.parse::<u32>().ok())
                        .ok_or(UNSUPPORTED)
                };
                if (next()?, next()?) < (2, 35) {
                    return Err(UNSUPPORTED);
                }
                Ok(Self::LinuxX64)
            }
            _ => Err(UNSUPPORTED),
        }
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Self::WindowsX64 => "windows-x86_64.exe",
            Self::LinuxX64 => "linux-x86_64.tar.gz",
        }
    }
}

pub fn package_marker(exe: &Path) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(PACKAGE_MANAGED_MARKER);
    name.into()
}

/// The marker alone decides ownership. A symlink, pipe or unreadable marker still
/// refuses replacement but is never used as a source of text to send to peers.
pub fn package_managed_refusal(exe: &Path) -> Option<String> {
    let marker = package_marker(exe);
    let mut name = String::new();
    match fs::symlink_metadata(&marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Ok(meta) if meta.is_file() => {
            if let Ok(file) = fs::File::open(marker) {
                let _ = file.take(256).read_to_string(&mut name);
            }
        }
        _ => {}
    }
    let manager: String = name
        .lines()
        .next()
        .unwrap_or_default()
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

/// An empty name means the marker is present but does not name a manager.
pub fn package_managed_manager(detail: &str) -> Option<&str> {
    match detail.strip_prefix(PACKAGE_MANAGED_CODE)? {
        "" => Some(""),
        rest => rest.strip_prefix(':').map(str::trim),
    }
}

pub fn install_target(exe: &Path) -> Result<ReleaseTarget, String> {
    if let Some(detail) = package_managed_refusal(exe) {
        return Err(detail);
    }
    ReleaseTarget::current().map_err(str::to_owned)
}

/// Check the real executable, not an unmarked symlink to a managed install.
pub fn installation() -> Result<(PathBuf, ReleaseTarget), String> {
    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| e.to_string())?;
    let target = install_target(&exe)?;
    Ok((exe, target))
}

/// Compare canonical image paths while both processes still run the original file.
/// After replacement the old image can be renamed or unlinked, so do not re-resolve it.
pub fn same_installation(pid: u32, installed: &Path) -> bool {
    process_image(pid)
        .and_then(|path| path.canonicalize().ok())
        .is_some_and(|path| path == installed)
}

#[cfg(target_os = "linux")]
fn process_image(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(windows)]
fn process_image(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };
    let mut image = vec![0_u16; 32768];
    let mut len = image.len() as u32;
    // SAFETY: the limited-query handle is ours, len bounds the writable buffer,
    // and QueryFullProcessImageNameW excludes the trailing NUL from the result.
    let ok = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let ok = QueryFullProcessImageNameW(handle, 0, image.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        ok != 0
    };
    ok.then(|| PathBuf::from(std::ffi::OsString::from_wide(&image[..len as usize])))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn process_image(_: u32) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_binaries_require_a_matching_architecture_and_runtime() {
        for os in ["windows", "linux"] {
            for arch in ["aarch64", "arm", "x86", "riscv64"] {
                assert_eq!(
                    ReleaseTarget::for_host(os, arch, Some("2.39")),
                    Err(UNSUPPORTED)
                );
            }
        }
        assert_eq!(
            ReleaseTarget::for_host("macos", "x86_64", None),
            Err(UNSUPPORTED)
        );
        assert_eq!(
            ReleaseTarget::for_host("windows", "x86_64", None),
            Ok(ReleaseTarget::WindowsX64)
        );
        for glibc in [
            None,
            Some("musl"),
            Some("2"),
            Some("2.9"),
            Some("2.34.9"),
            Some("1.99"),
        ] {
            assert_eq!(
                ReleaseTarget::for_host("linux", "x86_64", glibc),
                Err(UNSUPPORTED)
            );
        }
        for glibc in ["2.35", "2.35.1", "2.100", "3.0"] {
            assert_eq!(
                ReleaseTarget::for_host("linux", "x86_64", Some(glibc)),
                Ok(ReleaseTarget::LinuxX64)
            );
        }
    }

    #[test]
    fn package_tools_and_runtime_agree_on_marker_and_refusal() {
        let contract = include_str!("../../../packaging/package-managed.contract");
        let field = |key| {
            contract
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
        };
        assert_eq!(field("marker="), PACKAGE_MANAGED_MARKER);
        assert_eq!(field("code="), PACKAGE_MANAGED_CODE);
        assert_eq!(package_managed_manager("package-managed-other"), None);
    }
}
