//! Per-OS file locations.
//!
//! This module is the **single source** of the documented path and file names
//! (`docs/03-architecture.md`, «Файлы и пути»): `ipc` imports [`APP_DIR`],
//! [`GUI_SOCKET_FILE`] and [`socket_dir`] from here instead of repeating the literals or
//! re-deriving the directory, and `identity` imports [`IDENTITY_DPAPI_FILE`],
//! [`IDENTITY_KEY_FILE`] and [`TRUST_FILE`]. The alternative — an
//! identity-owned `KEY_FILE_NAME` — was rejected because `identity` pulls in `rustls`/`ring`
//! and `config` must keep cross-checking against `x86_64-unknown-linux-gnu` (ring needs a
//! C toolchain there), so the dependency direction is `ipc`/`identity` → `config`, never the
//! other way.
//!
//! `docs/03-architecture.md`, «Файлы и пути»:
//!
//! | Назначение | Windows | Linux |
//! |---|---|---|
//! | Настройки | `%APPDATA%\bifrost\config.toml` | `$XDG_CONFIG_HOME/bifrost/config.toml` |
//! | Доверенные узлы | `%APPDATA%\bifrost\trust.toml` | `$XDG_CONFIG_HOME/bifrost/trust.toml` |
//! | Приватный ключ | `%APPDATA%\bifrost\identity.dpapi` | `Secret Service`; иначе `$XDG_DATA_HOME/bifrost/identity.key` (0600) |
//! | Логи | `%LOCALAPPDATA%\bifrost\logs\` | `$XDG_STATE_HOME/bifrost/logs/` |
//! | IPC GUI | `\\.\pipe\bifrost-<SID>` | `<runtime base>/bifrost/gui.sock` (base: `$XDG_RUNTIME_DIR`, else `/run/user/<uid>`, else a private `/tmp/bifrost-<uid>`) |
//! | Портальные токены | — | `$XDG_STATE_HOME/bifrost/portal-restore.toml` (0600, каталог 0700) |
//!
//! The environment is read directly instead of using the `directories` crate:
//! the documents name XDG variables and `%APPDATA%` explicitly, `directories`
//! appends `\config`, `\data` and `\cache` levels that the table does not have,
//! and reading four variables keeps the crate dependency-free and identical on
//! the Windows host and the Linux target.
//!
//! `layout.pending.toml` (divergent post-partition edits) has no row of its own;
//! it is placed next to `config.toml`, which is where the rest of the persisted
//! document state lives.
//!
//! # The runtime directory on Unix
//!
//! `runtime_dir()` is `<runtime base>/bifrost`, and the base comes from exactly one
//! resolver, `runtime_base_from`:
//!
//! 1. `$XDG_RUNTIME_DIR` when it is set and non-empty — used as the environment names it;
//! 2. else `/run/user/<uid>` when it already exists as a real directory (not a symlink)
//!    owned by the effective uid and not group- or world-writable;
//! 3. else the private `/tmp/bifrost-<uid>`, created `0700` and re-verified on every call
//!    (owner, mode, no symlink);
//! 4. else `None` — every consumer keeps refusing explicitly and nothing guesses a fourth
//!    location.
//!
//! The shape is the one `apps/bifrost-desktop/src/instance.rs::directory_in` already used
//! for the single-instance directory; `ipc::transport::listen` still re-verifies the socket
//! directory itself (real directory, owner == euid, 0700) on every bind.

use core::fmt;
use std::path::{Path, PathBuf};

use crate::error::ConfigError;

/// Application directory name under every root.
///
/// Renamed from `lan-workspace` in 0.4.0; [`crate::relocate`] moves that
/// directory next to the new one once, at startup.
pub const APP_DIR: &str = "bifrost";

/// The file names inside [`Paths`]' directories.
pub const CONFIG_FILE: &str = "config.toml";
/// Trust store file name.
pub const TRUST_FILE: &str = "trust.toml";
/// Windows private key blob file name.
pub const IDENTITY_DPAPI_FILE: &str = "identity.dpapi";
/// Linux private key file name, used when no Secret Service is available.
pub const IDENTITY_KEY_FILE: &str = "identity.key";
/// Wayland portal restore tokens file name.
pub const PORTAL_RESTORE_FILE: &str = "portal-restore.toml";
/// Divergent post-partition layout edits file name.
pub const LAYOUT_PENDING_FILE: &str = "layout.pending.toml";
/// Logs directory name.
pub const LOGS_DIR: &str = "logs";
/// GUI IPC socket file name (Linux).
pub const GUI_SOCKET_FILE: &str = "gui.sock";

/// Resolved directories for one user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    config_dir: PathBuf,
    data_dir: PathBuf,
    state_dir: PathBuf,
    runtime_dir: Option<PathBuf>,
}

impl Paths {
    /// Build a set of roots explicitly; used by tests and by callers that do
    /// not want the environment.
    pub fn new(
        config_dir: impl Into<PathBuf>,
        data_dir: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        runtime_dir: Option<PathBuf>,
    ) -> Paths {
        Paths {
            config_dir: config_dir.into(),
            data_dir: data_dir.into(),
            state_dir: state_dir.into(),
            runtime_dir,
        }
    }

    /// `%APPDATA%\bifrost` on Windows,
    /// `$XDG_CONFIG_HOME/bifrost` (or `~/.config/bifrost`) elsewhere.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Where the identity key lives: `%APPDATA%\bifrost` on Windows,
    /// `$XDG_DATA_HOME/bifrost` elsewhere. Private keys themselves belong
    /// to the identity layer, not to this crate.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Logs and portal tokens: `%LOCALAPPDATA%\bifrost` on Windows,
    /// `$XDG_STATE_HOME/bifrost` elsewhere.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// `<runtime base>/bifrost`; `None` on Windows, which uses a named pipe
    /// instead, and on Unix when no step of the documented chain holds.
    pub fn runtime_dir(&self) -> Option<&Path> {
        self.runtime_dir.as_deref()
    }

    /// `config.toml`.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join(CONFIG_FILE)
    }

    /// `<config.toml>.bak`, the previous version kept by the atomic writer.
    pub fn config_backup_file(&self) -> PathBuf {
        self.config_dir.join(format!("{CONFIG_FILE}.bak"))
    }

    /// `trust.toml` (kept separate so diagnostics can ship settings without it).
    pub fn trust_file(&self) -> PathBuf {
        self.config_dir.join(TRUST_FILE)
    }

    /// The private key reference: a DPAPI blob on Windows, a 0600 file on Linux
    /// when no Secret Service is used.
    pub fn identity_file(&self) -> PathBuf {
        if cfg!(windows) {
            self.config_dir.join(IDENTITY_DPAPI_FILE)
        } else {
            self.data_dir.join(IDENTITY_KEY_FILE)
        }
    }

    /// `logs/`, where rotation happens.
    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join(LOGS_DIR)
    }

    /// `portal-restore.toml`; never written on Windows.
    pub fn portal_restore_file(&self) -> PathBuf {
        self.state_dir.join(PORTAL_RESTORE_FILE)
    }

    /// `layout.pending.toml`, next to the applied document.
    pub fn layout_pending_file(&self) -> PathBuf {
        self.config_dir.join(LAYOUT_PENDING_FILE)
    }

    /// The GUI IPC endpoint: a `gui.sock` path on Unix, `None` on Windows where
    /// the endpoint is the named pipe `\\.\pipe\bifrost-<SID>`.
    ///
    /// Built through [`socket_dir`], so it is the same path `ipc::transport` binds.
    pub fn gui_ipc(&self) -> Option<PathBuf> {
        self.runtime_dir
            .as_ref()
            .map(|dir| socket_dir(dir).join(GUI_SOCKET_FILE))
    }
}

/// The directory the local sockets of one runtime directory are bound in.
///
/// The documented layout is `<runtime base>/bifrost`: `$XDG_RUNTIME_DIR/bifrost/gui.sock`.
/// `resolve_runtime_dir` already appends [`APP_DIR`], so a directory that **ends** in
/// [`APP_DIR`] is that directory and nothing is appended to it again — that is the
/// doubled `…/bifrost/bifrost/gui.sock` this rule removes. An explicit `--runtime-dir` or
/// `--root` `run/` base does not end in [`APP_DIR`] and gets it exactly once, which is what
/// those flags meant before.
///
/// One rule for every consumer: [`Paths::gui_ipc`], `ipc::transport::gui_socket_path`, the
/// control channel and the agent launch endpoint all go through it, so they cannot drift
/// apart on the path.
#[must_use]
pub fn socket_dir(runtime_dir: &Path) -> PathBuf {
    if runtime_dir.file_name() == Some(std::ffi::OsStr::new(APP_DIR)) {
        runtime_dir.to_path_buf()
    } else {
        runtime_dir.join(APP_DIR)
    }
}

impl fmt::Display for Paths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "config={}, data={}, state={}, runtime={}",
            self.config_dir.display(),
            self.data_dir.display(),
            self.state_dir.display(),
            match &self.runtime_dir {
                Some(dir) => dir.display().to_string(),
                None => "<none>".to_owned(),
            }
        )
    }
}

/// Resolve the documented directories for the current user.
///
/// A process that ran [`crate::relocate::adopt`] returns the paths that are
/// effective for this run (the legacy directory when a move had to be
/// deferred), so every role and every `--config-dir` fallback agrees.
pub fn default_paths() -> Result<Paths, ConfigError> {
    if let Some(paths) = crate::relocate::startup_paths() {
        return Ok(paths.clone());
    }
    resolve(RuntimeMode::Prepare)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeMode {
    Prepare,
    Inspect,
}

/// The raw platform defaults, ignoring any startup relocation.
#[cfg(windows)]
pub(crate) fn resolve(_mode: RuntimeMode) -> Result<Paths, ConfigError> {
    let roaming = var("APPDATA", "the roaming application-data directory")?;
    let local = var("LOCALAPPDATA", "the local application-data directory")?;
    let config_dir = PathBuf::from(roaming).join(APP_DIR);
    Ok(Paths {
        data_dir: config_dir.clone(),
        config_dir,
        state_dir: PathBuf::from(local).join(APP_DIR),
        runtime_dir: None,
    })
}

#[cfg(not(windows))]
pub(crate) fn resolve(mode: RuntimeMode) -> Result<Paths, ConfigError> {
    let home = var("HOME", "the user home directory")?;
    let home = PathBuf::from(home);
    let config_dir = xdg("XDG_CONFIG_HOME", home.join(".config")).join(APP_DIR);
    let data_dir = xdg("XDG_DATA_HOME", home.join(".local").join("share")).join(APP_DIR);
    let state_dir = xdg("XDG_STATE_HOME", home.join(".local").join("state")).join(APP_DIR);
    // The documented socket directory is `<runtime base>/bifrost`; the base itself comes
    // from the one resolver, so every consumer of `runtime_dir()` agrees on it.
    let runtime_dir = runtime_base(mode).map(|base| socket_dir(&base));
    Ok(Paths {
        config_dir,
        data_dir,
        state_dir,
        runtime_dir,
    })
}

/// The inputs of [`runtime_base_from`], injected so a test can drive every step of the
/// chain without touching the real `/run/user` or `/tmp`.
#[cfg(not(windows))]
#[derive(Debug, Clone, Copy)]
pub struct RuntimeCandidates<'a> {
    /// `$XDG_RUNTIME_DIR` exactly as the environment names it.
    pub xdg_runtime_dir: Option<&'a Path>,
    /// The parent of the per-user `/run/user/<uid>` directory.
    pub run_user_root: &'a Path,
    /// The parent of the private `/tmp/bifrost-<uid>` fallback.
    pub tmp_root: &'a Path,
    /// The effective uid every candidate must be owned by.
    pub uid: u32,
}

/// Whether `path` is an absolute, real directory (never a symlink) this uid owns and
/// whose mode has none of `mask` set.
#[cfg(not(windows))]
fn trusted_existing_dir(path: &Path, uid: u32, mask: u32) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    path.is_absolute()
        && std::fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.is_dir() && metadata.uid() == uid && metadata.permissions().mode() & mask == 0
        })
}

/// The private `/tmp/bifrost-<uid>` fallback: created `0700` and **re-verified on every
/// call**, so a name another user prepared first — or swapped afterwards — is refused
/// instead of adopted.
///
/// `symlink_metadata` does not follow a final symlink, so a symlink in place of the
/// directory is rejected the way `O_NOFOLLOW` rejects one for a file; the owner and the
/// mode are checked on the same metadata, so a group- or world-writable directory is
/// never used either.
#[cfg(not(windows))]
fn private_tmp_base(tmp_root: &Path, uid: u32, mode: RuntimeMode) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let path = tmp_root.join(format!("{APP_DIR}-{uid}"));
    if mode == RuntimeMode::Prepare {
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    trusted_existing_dir(&path, uid, 0o077).then_some(path)
}

/// The runtime base directory for one user, resolved through the documented chain.
///
/// 1. `$XDG_RUNTIME_DIR` when it is set and non-empty — used exactly as the environment
///    names it, as it always was;
/// 2. otherwise `/run/user/<uid>`, only when it already exists as a real directory this
///    uid owns and that is not group- or world-writable;
/// 3. otherwise the private `/tmp/bifrost-<uid>` of `private_tmp_base`, created `0700`
///    and re-verified on every call;
/// 4. otherwise `None` — every consumer keeps refusing explicitly and nothing guesses a
///    fourth location.
///
/// The same shape as `apps/bifrost-desktop/src/instance.rs::directory_in`, which is the
/// reference this was lifted from; the socket directory itself is `<base>/bifrost` and is
/// still re-verified by `ipc::transport::listen` on every bind.
#[cfg(not(windows))]
#[must_use]
pub fn runtime_base_from(candidates: &RuntimeCandidates<'_>) -> Option<PathBuf> {
    resolve_base(candidates, RuntimeMode::Prepare)
}

#[cfg(not(windows))]
fn resolve_base(candidates: &RuntimeCandidates<'_>, mode: RuntimeMode) -> Option<PathBuf> {
    if let Some(xdg) = candidates
        .xdg_runtime_dir
        .filter(|path| !path.as_os_str().is_empty())
    {
        return Some(xdg.to_path_buf());
    }
    let run_user = candidates.run_user_root.join(candidates.uid.to_string());
    if trusted_existing_dir(&run_user, candidates.uid, 0o022) {
        return Some(run_user);
    }
    private_tmp_base(candidates.tmp_root, candidates.uid, mode)
}

/// The effective uid of this process.
///
/// `/proc/self` is not used on purpose: `SO_PEERCRED` reports the *effective* uid, and a
/// runtime directory owned by the real uid of a setuid process would be refused by the
/// transport's own check.
#[cfg(not(windows))]
#[must_use]
#[allow(unsafe_code)]
pub fn effective_uid() -> u32 {
    // SAFETY: `geteuid` takes no arguments, touches no memory and cannot fail.
    unsafe { libc::geteuid() }
}

/// The runtime base directory of this process, from the environment.
#[cfg(not(windows))]
#[must_use]
pub fn runtime_base_dir() -> Option<PathBuf> {
    runtime_base(RuntimeMode::Prepare)
}

#[cfg(not(windows))]
fn runtime_base(mode: RuntimeMode) -> Option<PathBuf> {
    let xdg_runtime_dir = optional_var("XDG_RUNTIME_DIR").map(PathBuf::from);
    resolve_base(
        &RuntimeCandidates {
            xdg_runtime_dir: xdg_runtime_dir.as_deref(),
            run_user_root: Path::new("/run/user"),
            tmp_root: Path::new("/tmp"),
            uid: effective_uid(),
        },
        mode,
    )
}

#[cfg(all(test, unix))]
#[test]
fn inspection_uses_an_existing_private_fallback_but_never_creates_one() {
    let root = std::env::temp_dir().join(format!("bf-inspect-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let candidates = RuntimeCandidates {
        xdg_runtime_dir: None,
        run_user_root: &root.join("missing"),
        tmp_root: &root,
        uid: effective_uid(),
    };
    assert_eq!(resolve_base(&candidates, RuntimeMode::Inspect), None);
    assert!(std::fs::read_dir(&root).unwrap().next().is_none());
    let path = runtime_base_from(&candidates).unwrap();
    assert_eq!(resolve_base(&candidates, RuntimeMode::Inspect), Some(path));
    std::fs::remove_dir_all(root).unwrap();
}

/// `<runtime base>/bifrost`: the directory every local socket of this user lives in.
///
/// Goes through [`socket_dir`], so a base that already ends in [`APP_DIR`] (a
/// `$XDG_RUNTIME_DIR` somebody pointed at `…/bifrost`) does not gain a second level.
#[cfg(not(windows))]
#[must_use]
pub fn resolve_runtime_dir() -> Option<PathBuf> {
    runtime_base_dir().map(|base| socket_dir(&base))
}

#[cfg(not(windows))]
fn xdg(name: &str, fallback: PathBuf) -> PathBuf {
    optional_var(name).map(PathBuf::from).unwrap_or(fallback)
}

fn var(name: &str, purpose: &str) -> Result<String, ConfigError> {
    optional_var(name).ok_or_else(|| ConfigError::Paths {
        detail: format!("{name} is not set; needed for {purpose}"),
    })
}

fn optional_var(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}
