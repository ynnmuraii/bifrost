//! Compositor identity and the portal-version signature of a grant (KVM-017).
//!
//! Pure logic: no D-Bus, no I/O beyond reading the session environment when detecting
//! the running compositor.

use std::fmt;

use crate::WaylandError;

/// The compositor a Wayland session runs on.
///
/// The backend speaks the desktop portals, not a compositor-specific protocol, so any
/// compositor that implements them is usable (ADR-002 A1). The two well-known names
/// keep their exact, stable identifiers (`gnome`, `kde`) because they are part of the
/// restore-token signature ([`compositor_signature`]); every other desktop is carried
/// by its own lower-cased name, which is signed exactly the same way, so a token
/// issued on one compositor is never replayed against another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Compositor {
    /// GNOME (mutter, `xdg-desktop-portal-gnome`).
    Gnome,
    /// KDE Plasma (KWin, `xdg-desktop-portal-kde`).
    Kde,
    /// Any other compositor, identified by its own name (`sway`, `hyprland`,
    /// `cosmic`, ...). The name is lower-cased and trimmed; it is signed into the
    /// restore-token signature, never used to accept or refuse a session.
    Other(String),
}

impl Compositor {
    /// Stable identifier used in the grant signature and in [`crate::BackendInfo`].
    pub fn as_str(&self) -> &str {
        match self {
            Self::Gnome => "gnome",
            Self::Kde => "kde",
            Self::Other(name) => name.as_str(),
        }
    }

    /// Classifies a `XDG_CURRENT_DESKTOP`-style colon-separated desktop list.
    ///
    /// Ubuntu and Pop! are GNOME sessions, so their entries count as GNOME. A list that
    /// names no known desktop is not a refusal any more: the first *meaningful* entry
    /// becomes [`Compositor::Other`], because the session is accepted on portal
    /// capabilities and the name is only there to be signed.
    ///
    /// The fallback skips [generic placeholder tokens](is_placeholder_name) such as
    /// `unknown` or `x`. Without that, `unknown:COSMIC` and `unknown:Sway` would both sign
    /// `bifrost;unknown;…`, making their restore tokens interchangeable across
    /// compositors — exactly what the signature exists to prevent. Recognised names
    /// (`gnome`, `kde`, `ubuntu`, `pop`, …) and the first-non-empty rule are untouched.
    ///
    /// `None` means "no name at all" — an empty list, only separators, or only
    /// placeholders — which is the one case that cannot be signed.
    #[must_use]
    pub fn from_desktop_names(names: &str) -> Option<Self> {
        let mut fallback: Option<&str> = None;
        for name in names
            .split(':')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            match name.to_ascii_lowercase().as_str() {
                "gnome" | "gnome-classic" | "gnome-flashback" | "gnome-xorg" | "ubuntu" | "pop" => {
                    return Some(Self::Gnome)
                }
                "kde" | "plasma" | "plasmawayland" => return Some(Self::Kde),
                // A placeholder carries no identity, so it must never become the signed
                // name; keep looking for a real one.
                _ if is_placeholder_name(name) => {}
                _ => fallback = fallback.or(Some(name)),
            }
        }
        fallback.map(|name| Self::Other(name.to_ascii_lowercase()))
    }

    /// Detects the running compositor from the session environment.
    ///
    /// # Errors
    ///
    /// [`WaylandError::UnsupportedCompositor`] when none of `XDG_CURRENT_DESKTOP`,
    /// `XDG_SESSION_DESKTOP` and `DESKTOP_SESSION` names anything at all. A session
    /// whose compositor is merely *unknown* is detected as [`Compositor::Other`]: the
    /// portals, not the name, decide whether the backend can work here.
    pub fn detect() -> Result<Self, WaylandError> {
        const VARS: [&str; 3] = [
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_DESKTOP",
            "DESKTOP_SESSION",
        ];
        for var in VARS {
            if let Ok(value) = std::env::var(var) {
                if let Some(compositor) = Self::from_desktop_names(&value) {
                    return Ok(compositor);
                }
            }
        }
        Err(WaylandError::UnsupportedCompositor {
            xdg_current_desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
        })
    }
}

impl fmt::Display for Compositor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Generic placeholder tokens that a session may report *before* the real desktop name
/// (`XDG_CURRENT_DESKTOP=unknown:COSMIC`).
///
/// Such a token names no endpoint, so signing it would let two different compositors share
/// a restore-token signature: `unknown:COSMIC` and `unknown:Sway` would both produce
/// `bifrost;unknown;…` and their tokens would become interchangeable. The list is
/// deliberately short and explicit, and it is applied **only** to the fallback name in
/// [`Compositor::from_desktop_names`]; recognised names and the first-non-empty rule are
/// unaffected.
#[must_use]
pub fn is_placeholder_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "unknown" | "x" | "none" | "default" | "generic"
    )
}

/// Versions of the four portal interfaces the backend cares about.
///
/// `0` means the interface is absent, which is how the portal signals "not
/// implemented by this compositor" to [`crate::portal_versions`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortalVersions {
    /// `org.freedesktop.portal.InputCapture` version.
    pub input_capture: u32,
    /// `org.freedesktop.portal.RemoteDesktop` version.
    pub remote_desktop: u32,
    /// `org.freedesktop.portal.Clipboard` version; recorded even when the session ends up on
    /// the data-control route, because the version is part of the compositor signature below.
    /// The portal route itself is driven by [`crate::portal_clipboard`].
    pub clipboard: u32,
    /// `org.freedesktop.portal.GlobalShortcuts` version; `0` on GNOME 46.
    pub global_shortcuts: u32,
}

impl PortalVersions {
    /// `true` when every interface answered.
    pub const fn all_present(&self) -> bool {
        self.input_capture > 0
            && self.remote_desktop > 0
            && self.clipboard > 0
            && self.global_shortcuts > 0
    }
}

/// Signature of the portal endpoint that issued a restore token (KVM-017).
///
/// Restore tokens are only valid for the application identity, compositor and portal
/// versions that issued them. Including the app id invalidates pre-Bifrost grants
/// without sending their obsolete bearer tokens to the portal.
///
/// The compositor name is part of the signature for *every* compositor, known or not:
/// [`Compositor::Other`] carries the exact detected name, so a token issued on one
/// compositor can never be replayed against another.
#[must_use]
pub fn compositor_signature(compositor: &Compositor, versions: &PortalVersions) -> String {
    format!(
        "bifrost;{};ic={};rd={};cb={};gs={}",
        compositor.as_str(),
        versions.input_capture,
        versions.remote_desktop,
        versions.clipboard,
        versions.global_shortcuts
    )
}

/// The portal interfaces a compositor exposes at the recorded versions, for
/// [`crate::BackendInfo::portals`].
#[must_use]
pub fn portal_interfaces(versions: &PortalVersions) -> Vec<&'static str> {
    let mut interfaces = Vec::new();
    if versions.input_capture > 0 {
        interfaces.push(crate::INPUT_CAPTURE_INTERFACE);
    }
    if versions.remote_desktop > 0 {
        interfaces.push(crate::REMOTE_DESKTOP_INTERFACE);
    }
    if versions.clipboard > 0 {
        interfaces.push(crate::CLIPBOARD_INTERFACE);
    }
    if versions.global_shortcuts > 0 {
        interfaces.push(crate::GLOBAL_SHORTCUTS_INTERFACE);
    }
    interfaces
}
