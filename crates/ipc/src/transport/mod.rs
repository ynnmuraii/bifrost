//! Local transport endpoints, one module per platform.
//!
//! Both platforms expose the same names, so application code is written once:
//!
//! | item | Windows | Linux |
//! |---|---|---|
//! | [`Endpoint`] | a `\\.\pipe\…` name | a socket path |
//! | [`listen`] | creates the pipe with the current user's DACL | binds the socket 0600 in a 0700 directory |
//! | [`GuiListener::accept`] | the DACL already ran in the kernel | `SO_PEERCRED` uid check after `accept` |
//! | [`connect`] | `CreateFile` on the pipe | `connect(2)` on the socket |
//! | [`agent_pair`] | a private single-instance pipe pair | `socketpair(AF_UNIX)` |
//! | [`gui_endpoint`] | `\\.\pipe\bifrost-<SID>` | `$XDG_RUNTIME_DIR/bifrost/gui.sock` |
//!
//! See the platform module documentation for the exact security properties and
//! for the one documented deviation (the agent pair on Windows).

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{
    agent_pair, connect, gui_socket_path, listen, peer_credentials, Endpoint, GuiListener,
    DIR_MODE, SOCKET_MODE,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{
    agent_pair, connect, current_user_sid_string, gui_pipe_name, gui_sddl, listen, Endpoint,
    GuiListener, PipeOptions, PipeSecurity, PIPE_NAME_PREFIX, PIPE_PATH_PREFIX,
};

#[cfg(not(any(unix, windows)))]
compile_error!(
    "the ipc crate implements the local transport only for Windows (named pipes) and \
     Unix (Unix sockets), which is what docs/03-architecture.md specifies"
);

use crate::IpcError;

/// The stream an accepted local client is served on.
///
/// `bifrost-core` serves two local channels with it — the CLI's control line and the GUI's
/// `GuiFrame` link — and both platforms hand back their own type, so the alias names the
/// one place that difference lives.
#[cfg(unix)]
pub type ClientStream = tokio::net::UnixStream;
/// See [`ClientStream`].
#[cfg(windows)]
pub type ClientStream = tokio::net::windows::named_pipe::NamedPipeServer;

/// The stream a local client *connects* with: what [`connect`] hands back.
///
/// One name for the other end of [`ClientStream`], so a client (`bifrost-core status`, `bifrost-gui`,
/// a test that drives `GuiFrame`) is written once for both platforms.
#[cfg(unix)]
pub type ClientConnection = tokio::net::UnixStream;
/// See [`ClientConnection`].
#[cfg(windows)]
pub type ClientConnection = tokio::net::windows::named_pipe::NamedPipeClient;

/// The directory a per-user endpoint name is derived from.
///
/// Windows has no runtime directory, so `bifrost-core` falls back to the state directory for
/// everything it keeps in one (`apps/bifrost-core/src/main.rs::private_root`); this mirrors
/// that choice so the daemon, the GUI and the CLI agree on one name without a lookup.
///
/// Windows-only: on Unix the two endpoints are paths under the runtime directory, and a
/// function nothing calls is dead code on a Linux build (`-D warnings`).
#[cfg(windows)]
fn endpoint_root(paths: &config::Paths) -> &std::path::Path {
    paths.runtime_dir().unwrap_or_else(|| paths.state_dir())
}

/// The `--root` tag for a per-user endpoint name, or `None` for the default directories.
///
/// A GUI endpoint is per *user* (`\\.\pipe\bifrost-<SID>`, the documented name),
/// because a desktop has one GUI, but `--root` promises to put «config/, data/, state/ and
/// run/ under DIR», and two cores for the same user — the loopback smoke, a test host —
/// must not fight over one name. The tag is an FNV-1a hash of the canonical runtime
/// directory: the daemon, the GUI and the CLI build it from the same [`config::Paths`], so
/// they agree without touching the filesystem, and a pipe name cannot carry the path's `\`
/// itself. Both documented defaults count as "not a `--root`".
#[cfg(windows)]
pub fn root_tag(root: &std::path::Path) -> Option<String> {
    let defaults = config::Config::default_paths().ok()?;
    let canonical = canonical_existing_prefix;
    let ours = canonical(root);
    let is_default = [defaults.runtime_dir(), Some(defaults.state_dir())]
        .into_iter()
        .flatten()
        .any(|default| canonical(default) == ours);
    if is_default {
        return None;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in ours.as_os_str().to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Some(format!("{hash:016x}"))
}

/// Canonicalizes the existing prefix and preserves a missing suffix.
///
/// The GUI computes its endpoint before the core creates `<root>/run`; canonicalizing the
/// raw missing path then hashing it gave the GUI and the started core different pipe names.
#[cfg(windows)]
fn canonical_existing_prefix(path: &std::path::Path) -> std::path::PathBuf {
    let mut suffix = Vec::new();
    let mut ancestor = path;
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent;
    }
    let mut resolved = std::fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
    for name in suffix.into_iter().rev() {
        resolved.push(name);
    }
    resolved
}

/// The documented GUI endpoint of a resolved set of paths.
///
/// `docs/03-architecture.md`, «Транспорт и аутентификация»: `\\.\pipe\bifrost-<SID>`
/// with the DACL of the current user and `PIPE_REJECT_REMOTE_CLIENTS` on Windows, and
/// `<runtime base>/bifrost/gui.sock` (directory 0700, socket 0600) on Linux, where the
/// runtime base is [`config::paths::runtime_base_dir`]. This is the *only* place that name
/// is built: `bifrost-core` binds it, `bifrost-gui` connects to it, and a test that starts
/// a core with `--root` asks for the same endpoint the core did.
///
/// # Errors
///
/// On Linux, [`config::Paths::runtime_dir`] is `None`: no step of the documented chain
/// held (`XDG_RUNTIME_DIR` unset, `/run/user/<uid>` not a private directory of this user,
/// `/tmp/bifrost-<uid>` not creatable and verifiable) — or the caller built a [`config::Paths`]
/// that names no runtime directory at all. Nothing guesses a fourth location. On Windows,
/// failing to read the current user's SID.
#[cfg(unix)]
pub fn gui_endpoint(paths: &config::Paths) -> Result<Endpoint, IpcError> {
    let runtime = paths.runtime_dir().ok_or_else(|| {
        IpcError::config(
            "no usable runtime directory: XDG_RUNTIME_DIR is unset, /run/user/<uid> is not a \
             private directory of this user, and /tmp/bifrost-<uid> could not be created and \
             verified",
        )
    })?;
    Ok(Endpoint::socket(gui_socket_path(runtime)))
}

/// See the Unix variant: the same name, as a named pipe.
#[cfg(windows)]
pub fn gui_endpoint(paths: &config::Paths) -> Result<Endpoint, IpcError> {
    let sid = current_user_sid_string()?;
    Ok(Endpoint::pipe(match root_tag(endpoint_root(paths)) {
        Some(tag) => format!("{PIPE_PATH_PREFIX}{PIPE_NAME_PREFIX}{sid}-{tag}"),
        None => gui_pipe_name(&sid),
    }))
}

/// The local control channel of *one core*: the GUI endpoint's documented rules with a
/// `ctl` name, plus the same `--root` tag.
///
/// The control channel belongs to a core, not to the desktop, so it never shares the GUI
/// name: `<runtime base>/bifrost/ctl.sock` next to `gui.sock` on Linux, and
/// `\\.\pipe\bifrost-ctl-<SID>` next to the GUI pipe on Windows.
#[cfg(unix)]
pub fn ctl_endpoint(paths: &config::Paths) -> Result<Endpoint, IpcError> {
    let runtime = paths.runtime_dir().ok_or_else(|| {
        IpcError::config(
            "no usable runtime directory: XDG_RUNTIME_DIR is unset, /run/user/<uid> is not a \
             private directory of this user, and /tmp/bifrost-<uid> could not be created and \
             verified",
        )
    })?;
    Ok(Endpoint::socket(
        gui_socket_path(runtime).with_file_name("ctl.sock"),
    ))
}

/// See the Unix variant.
#[cfg(windows)]
pub fn ctl_endpoint(paths: &config::Paths) -> Result<Endpoint, IpcError> {
    let sid = current_user_sid_string()?;
    Ok(Endpoint::pipe(format!(
        "{}{}ctl-{sid}{}",
        PIPE_PATH_PREFIX,
        PIPE_NAME_PREFIX,
        root_tag(endpoint_root(paths))
            .map(|tag| format!("-{tag}"))
            .unwrap_or_default()
    )))
}

#[cfg(all(test, windows))]
mod root_tag_tests {
    use super::root_tag;

    #[test]
    fn endpoint_tag_is_stable_when_the_runtime_directory_is_created() {
        let root =
            std::env::temp_dir().join(format!("bifrost-ipc-root-tag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runtime = root.join("run");
        let before = root_tag(&runtime).expect("a tagged non-default path");
        std::fs::create_dir_all(&runtime).expect("runtime directory");
        let after = root_tag(&runtime).expect("same tagged path after creation");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(before, after);
    }
}
