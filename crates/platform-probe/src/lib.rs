//! Bifrost session detection and backend selection (KVM-014 / KVM-025).
//!
//! The decision is a **pure function** over an injectable [`EnvSnapshot`]:
//! [`decide`] never touches the environment, the D-Bus or an X server, which is
//! what makes KVM-025's "unit tests on substituted environment variables" possible.
//! The I/O that *builds* a snapshot (environment variables, the `version`
//! properties of `org.freedesktop.portal.*` over the session bus, the presence of
//! the X11 extensions) lives in [`probe`] and is Linux-only.
//!
//! Rules implemented here are the numbered list in `docs/03-architecture.md`,
//! section "Определение сеанса и выбор платформенного бэкенда":
//!
//! 1. `XDG_SESSION_TYPE=wayland|x11` picks the branch; when it is absent or `tty`,
//!    `WAYLAND_DISPLAY` wins over `DISPLAY`; neither means `UnsupportedSession`.
//! 2. X11 requires XTEST, XInput2 and RandR 1.5 or later.
//! 3. Wayland requires `WAYLAND_DISPLAY` and `RemoteDesktop >= 2`; persistent capture additionally needs `InputCapture >= 2`.
//! 4. The compositor name is reporting data, not a gate: any compositor whose portals
//!    satisfy rule 3 is served by `platform-wayland`. The name is still carried into
//!    `BackendInfo.compositor` and into the backend's restore-token signature, so a
//!    token issued for one compositor is never replayed against another (ADR-002 A1).
//! 5. `DISPLAY` + `WAYLAND_DISPLAY` means Xwayland: the session stays Wayland and
//!    `platform-x11` is NEVER chosen for it.
//! 6. `[platform].backend` overrides auto-detection but never the checks: a
//!    mismatch is an error, never a silent fallback to another backend.
#![forbid(unsafe_code)]

pub mod decision;
pub mod env;

pub use decision::{
    compositor_from_desktop_string, compositor_from_impl_portal, decide, is_placeholder_name,
    Backend, BackendInfo, BackendOverride, Capabilities, Compositor, PortalInterface, ProbeError,
    SessionInfo, SessionKind, UnsupportedSession, MIN_INPUT_CAPTURE_VERSION,
    MIN_REMOTE_DESKTOP_VERSION, MIN_XDP_VERSION,
};
pub use env::{EnvSnapshot, HostOs, PortalVersions, X11Extensions};

pub mod system_name;

#[cfg(target_os = "linux")]
pub mod probe;

#[cfg(target_os = "linux")]
pub use probe::{probe, read_env_snapshot, read_portals, read_snapshot, read_x11_extensions};

/// Only Linux probes X11 or desktop portals. Other targets are identified by OS.
#[cfg(not(target_os = "linux"))]
pub fn read_snapshot() -> EnvSnapshot {
    EnvSnapshot::new(HostOs::current())
}
