//! The Wayland clipboard: what the portal can honestly promise, and what it cannot.
//!
//! ADR-008 puts the clipboard on `org.freedesktop.portal.Clipboard`, attached to the session
//! `InputCapture` or `RemoteDesktop` already opened, and names the constraints that make it
//! best-effort:
//!
//! * the portal gives access **only while the session is `Active`** on an `InputCapture`
//!   session — [`SessionKind`] says which sessions that rule applies to, and a session that
//!   is disabled or not yet activated has no clipboard;
//! * Mutter implements neither `ext-data-control-v1` nor `wlr-data-control`, so on GNOME the
//!   portal is the *only* route, and a compositor without the interface has no clipboard at
//!   all;
//! * `xdg-desktop-portal-gnome` 50 changed the portal's behaviour, which is why the version
//!   matters and why the capability is recorded rather than assumed;
//! * the portal has **no** concealed/transient vocabulary, so a portal reading cannot be
//!   shown to be free of a password manager's mark — [`portal_markers`] resolves that
//!   conservatively.
//!
//! This module is the pure part: the decision, its reasons, the secret classification and
//! the vocabulary the GUI uses for a degradation. The stream itself is driven by
//! [`crate::portal_clipboard`] on the session the backend already opened.

use clipboard::Marker;

/// Why the clipboard is not available.
///
/// Each variant is a distinct, checkable condition, because the GUI has to tell the user
/// which one it is (`AC-13a`'s style: a declared limitation, not a failure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The compositor's portal has no `Clipboard` interface, or one older than the minimum.
    NoPortal,
    /// The portal itself reported the clipboard as off for this session.
    PortalReportsDisabled,
    /// The capture session is not `Active`: the portal grants clipboard access only then.
    SessionNotActive,
}

impl Unavailable {
    /// The sentence the session status and the GUI show.
    pub const fn reason(self) -> &'static str {
        match self {
            Unavailable::NoPortal => {
                "this compositor has no Clipboard portal, and it is the only route on Wayland"
            }
            Unavailable::PortalReportsDisabled => {
                "the desktop portal reports the clipboard as disabled for this session"
            }
            Unavailable::SessionNotActive => {
                "the portal grants clipboard access only while the capture session is active"
            }
        }
    }

    /// The short word for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Unavailable::NoPortal => "no-portal",
            Unavailable::PortalReportsDisabled => "portal-disabled",
            Unavailable::SessionNotActive => "session-not-active",
        }
    }
}

/// Whether this session can carry clipboard text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// All three conditions hold: text may be offered and applied.
    Available,
    /// One of them does not, and the reason is user-visible.
    Unavailable(Unavailable),
}

impl Availability {
    /// Whether the clipboard may be used at all.
    pub const fn is_available(self) -> bool {
        matches!(self, Availability::Available)
    }
}

/// The decision, from the three things the portal layer actually knows.
///
/// The order is the order of discovery: without the interface there is nothing to ask;
/// a portal that answers "disabled" is the next most specific answer; a session that is not
/// active is the reason that changes minute to minute.
pub const fn availability(
    portal_interface: bool,
    portal_enabled: bool,
    session_active: bool,
) -> Availability {
    if !portal_interface {
        return Availability::Unavailable(Unavailable::NoPortal);
    }
    if !portal_enabled {
        return Availability::Unavailable(Unavailable::PortalReportsDisabled);
    }
    if !session_active {
        return Availability::Unavailable(Unavailable::SessionNotActive);
    }
    Availability::Available
}

/// Which portal session the clipboard is attached to.
///
/// The portal does not create a session of its own: it extends one that `InputCapture` or
/// `RemoteDesktop` already made (`org.freedesktop.portal.Clipboard`, version 1). The two are
/// **not** interchangeable, and the difference is a capability, not a preference:
///
/// * a `RemoteDesktop` session is started once and stays up for the whole run, so its
///   clipboard is available whenever the session is — which is the "copy here, paste there"
///   shape a KVM needs;
/// * an `InputCapture` session's clipboard is granted **only while the session is `Active`**
///   ("For input capture sessions, clipboard access is only available while the session is
///   active", <https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Clipboard.html>),
///   i.e. only while the *other* machine has the pointer.
///
/// This enum exists so that limitation is carried in the type instead of being re-derived
/// from the session a caller happens to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// `org.freedesktop.portal.RemoteDesktop`: no activation requirement.
    RemoteDesktop,
    /// `org.freedesktop.portal.InputCapture`: usable only while the session is `Active`.
    InputCapture,
}

impl SessionKind {
    /// Whether the portal gates this session's clipboard on the session being `Active`.
    #[must_use]
    pub const fn requires_active_session(self) -> bool {
        matches!(self, SessionKind::InputCapture)
    }

    /// The D-Bus interface whose session this is; used in refusal text and logs.
    #[must_use]
    pub const fn interface(self) -> &'static str {
        match self {
            SessionKind::RemoteDesktop => "org.freedesktop.portal.RemoteDesktop",
            SessionKind::InputCapture => "org.freedesktop.portal.InputCapture",
        }
    }
}

/// The clipboard decision for one portal session, honouring its own activation rule.
///
/// `session_active` is the *real* answer of the session (`WaylandCapture::is_active`, or
/// `true` for a `RemoteDesktop` session which has no activation state at all). An
/// `InputCapture` session that is not active is [`Unavailable::SessionNotActive`] — the
/// reason the portal documents, not a failure of this adapter.
#[must_use]
pub const fn availability_for(
    portal_interface: bool,
    portal_enabled: bool,
    session_active: bool,
    kind: SessionKind,
) -> Availability {
    availability(
        portal_interface,
        portal_enabled,
        session_active || !kind.requires_active_session(),
    )
}

/// The secret markers a portal clipboard reading carries (KVM-041, decision 4).
///
/// `org.freedesktop.portal.Clipboard` has **no** concealed/transient hint: the selection is
/// described only by its MIME types, and GNOME's implementation adds nothing a password
/// manager can mark. A portal reading therefore cannot establish that the content is *not* a
/// secret, and the one place where precision and safety disagree is resolved conservatively:
///
/// * a selection that offers the KDE hint is classified by that hint's value, exactly as the
///   `ext-data-control-v1` and X11 adapters classify it — [`Marker::KdeSecret`], including
///   the unreadable-value case;
/// * **every other** portal selection is marked [`Marker::PortalSecret`], because nothing in
///   the portal's own vocabulary says it is safe to carry.
///
/// The consequence is deliberate and must be stated wherever this capability is shown: with
/// the default `skip_secret_marked = true` the policy refuses **all** portal clipboard
/// content, so on a compositor whose only route is the portal the feature stays off until the
/// user explicitly turns the secret filter off. `crates/clipboard`'s rejection rules are
/// untouched — this function only supplies the marker the portal never gives.
#[must_use]
pub fn portal_markers(offered_kde_hint: bool, hint_value: Option<&[u8]>) -> Vec<Marker> {
    if offered_kde_hint {
        // The hint is the one documented signal the portal can carry, so it decides.
        return crate::selection::kde_hint_marker(offered_kde_hint, hint_value)
            .into_iter()
            .collect();
    }
    // No hint at all: secret-ness cannot be established, so it is treated as secret.
    vec![Marker::PortalSecret]
}

/// Whether a portal reading may be offered to the policy at all.
///
/// `false` means the portal gave no signal that the content is safe to carry, which is the
/// honest answer for a route with no concealed/transient vocabulary; the caller reports the
/// copy as refused instead of silently sending it.
#[must_use]
pub fn portal_content_is_carriable(markers: &[Marker]) -> bool {
    markers.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_three_conditions_are_needed() {
        assert!(availability(true, true, true).is_available());
        assert!(!availability(false, true, true).is_available());
        assert!(!availability(true, false, true).is_available());
        assert!(!availability(true, true, false).is_available());
        assert!(!availability(false, false, false).is_available());
    }

    #[test]
    fn the_reason_is_the_most_specific_one() {
        assert_eq!(
            availability(false, false, false),
            Availability::Unavailable(Unavailable::NoPortal)
        );
        assert_eq!(
            availability(true, false, false),
            Availability::Unavailable(Unavailable::PortalReportsDisabled)
        );
        assert_eq!(
            availability(true, true, false),
            Availability::Unavailable(Unavailable::SessionNotActive)
        );
    }

    #[test]
    fn every_unavailability_has_a_sentence_and_a_word() {
        for reason in [
            Unavailable::NoPortal,
            Unavailable::PortalReportsDisabled,
            Unavailable::SessionNotActive,
        ] {
            assert!(!reason.reason().is_empty());
            assert!(!reason.as_str().is_empty());
            assert_ne!(reason.as_str(), "available");
        }
        // The three sentences are distinct, so the GUI never shows two causes as one.
        let sentences: Vec<&str> = [
            Unavailable::NoPortal,
            Unavailable::PortalReportsDisabled,
            Unavailable::SessionNotActive,
        ]
        .iter()
        .map(|reason| reason.reason())
        .collect();
        let mut sorted = sentences.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), sentences.len());
    }

    /// The portal's own restriction, and the reason it is not a defect of this adapter: an
    /// `InputCapture` session grants clipboard access only while it is `Active`, a
    /// `RemoteDesktop` session has no activation state at all.
    #[test]
    fn only_an_input_capture_session_needs_to_be_active() {
        assert!(SessionKind::InputCapture.requires_active_session());
        assert!(!SessionKind::RemoteDesktop.requires_active_session());
        assert_eq!(
            SessionKind::InputCapture.interface(),
            "org.freedesktop.portal.InputCapture"
        );
        assert_eq!(
            SessionKind::RemoteDesktop.interface(),
            "org.freedesktop.portal.RemoteDesktop"
        );

        // Inactive capture session: the portal's documented reason, not a failure.
        assert_eq!(
            availability_for(true, true, false, SessionKind::InputCapture),
            Availability::Unavailable(Unavailable::SessionNotActive)
        );
        assert_eq!(
            availability_for(true, true, true, SessionKind::InputCapture),
            Availability::Available
        );
        // The injection session carries no activation requirement.
        assert_eq!(
            availability_for(true, true, false, SessionKind::RemoteDesktop),
            Availability::Available
        );
        // The other two conditions are session-independent and still decide.
        for kind in [SessionKind::InputCapture, SessionKind::RemoteDesktop] {
            assert_eq!(
                availability_for(false, true, true, kind),
                Availability::Unavailable(Unavailable::NoPortal)
            );
            assert_eq!(
                availability_for(true, false, true, kind),
                Availability::Unavailable(Unavailable::PortalReportsDisabled)
            );
        }
    }

    /// Decision 4: the portal has no concealed/transient vocabulary, so secret-ness that
    /// cannot be established is treated as secret. The KDE hint — the one documented signal
    /// the portal can carry — still decides when the selection offers it.
    #[test]
    fn a_portal_reading_without_a_hint_is_marked_secret() {
        // No hint at all: nothing says this is safe to carry, so it is marked.
        assert_eq!(portal_markers(false, None), vec![Marker::PortalSecret]);
        assert_eq!(
            portal_markers(false, Some(b"secret")),
            vec![Marker::PortalSecret],
            "a value that was never offered is not a hint"
        );
        // The hint decides when it was offered, exactly as on data-control and X11.
        assert_eq!(
            portal_markers(true, Some(b"secret")),
            vec![Marker::KdeSecret]
        );
        assert_eq!(portal_markers(true, None), vec![Marker::KdeSecret]);
        assert_eq!(
            portal_markers(true, Some(b"clipboard")),
            Vec::<Marker>::new(),
            "an explicit non-secret hint is the one way a portal copy is carriable"
        );
    }

    /// The marker is what the policy refuses: nothing in `crates/clipboard` changed, so a
    /// marked reading is refused by the existing rule and an unmarked one is not.
    #[test]
    fn the_conservative_marker_is_what_the_existing_policy_refuses() {
        let policy = clipboard::Policy {
            enabled: true,
            skip_secret_marked: true,
            ..clipboard::Policy::default()
        };
        for markers in [
            portal_markers(false, None),
            portal_markers(true, Some(b"secret")),
            portal_markers(true, None),
        ] {
            let content = clipboard::Content {
                kind: clipboard::ContentKind::Text,
                bytes: 11,
                markers,
            };
            assert_eq!(
                policy.decide(&content),
                clipboard::Decision::Refuse(clipboard::ClipboardError::Secret)
            );
            assert!(!portal_content_is_carriable(&content.markers));
        }
        let carriable = portal_markers(true, Some(b"clipboard"));
        assert!(portal_content_is_carriable(&carriable));
        assert_eq!(
            policy.decide(&clipboard::Content {
                kind: clipboard::ContentKind::Text,
                bytes: 11,
                markers: carriable,
            }),
            clipboard::Decision::Send
        );
    }
}
