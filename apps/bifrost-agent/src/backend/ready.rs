//! Readiness and capability advertisement: what the agent reports in `AgentReady`.
//!
//! `Ready` is the agent's promise about what this node will actually do, so every bit here
//! comes from the adapter's own answer, never from a constant. Nothing in this module opens
//! a session or a prompt.

use platform_probe::{EnvSnapshot, SessionInfo};
use protocol::ipc;

/// Whether and how this backend watches the machine for physical input while it is a
/// receiver, and the threshold it watches for (KVM-035).
///
/// `None` is `[input].takeover_detection = "off"`: no detector, no `LocalInputDetected`,
/// and the node must not claim `CAPABILITY_RECEIVER_TAKEOVER` (AC-13). The plan exists
/// only on a backend that can tell physical input from synthetic input, which on this
/// build means Windows and X11 — a portal receiver cannot see its own devices (AC-13a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakeoverPlan {
    /// `[input].takeover_threshold_px`.
    pub threshold_px: u32,
}

/// What the agent reports in `AgentReady` right after the attach.
#[derive(Debug, Clone)]
pub struct Ready {
    /// `CAPABILITY_*` names without the prefix (`AgentReady.capabilities`).
    pub capabilities: Vec<String>,
    /// `platform-win` / `platform-x11` / `platform-wayland`.
    pub platform: String,
    /// `windows` / `x11` / `wayland`.
    pub session_kind: String,
    /// The structured detail `AgentReady.backend` carries.
    pub backend: ipc::BackendInfo,
}

/// Something the selected backend wants core to know without ending the session: a
/// portal that is unavailable, a dialog the user dismissed, a capability the
/// compositor refused.
///
/// The session loop turns each one into an `AgentError` frame after `AgentReady`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// `AgentError.code` (`docs/ipc.proto`: `PORTAL_DENIED`, `PORTAL_UNAVAILABLE`, …).
    pub code: &'static str,
    /// Payload-free, actionable text: never a token, a key or clipboard content.
    pub detail: String,
}

#[cfg(any(test, target_os = "linux"))]
/// Selects the startup progress shown for a portal request.
pub(crate) fn portal_progress_message(
    portal_interface: &str,
    purpose: &str,
    restoring: bool,
) -> ipc::agent_frame::Msg {
    let portal_interface = portal_interface.to_owned();
    let purpose = purpose.to_owned();
    if restoring {
        ipc::agent_frame::Msg::PortalPermissionRestoring(ipc::PortalPermissionRestoring {
            portal_interface,
            purpose,
        })
    } else {
        ipc::agent_frame::Msg::PortalPermission(ipc::PortalPermissionRequired {
            portal_interface,
            purpose,
        })
    }
}

impl Ready {
    /// Turns a probe decision into the `AgentReady` payload.
    pub fn from_session(session: &SessionInfo, degraded_reason: String) -> Self {
        let info = session.to_backend_info();
        Ready {
            capabilities: session
                .capabilities
                .advertised()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            platform: info.backend.clone(),
            session_kind: session.session_kind.as_str().to_owned(),
            backend: ipc::BackendInfo {
                backend: info.backend,
                compositor: info.compositor,
                portals: info
                    .portals
                    .into_iter()
                    .map(|portal| ipc::PortalInterface {
                        name: portal.name,
                        version: portal.version,
                    })
                    .collect(),
                has_emergency_hotkey: info.has_emergency_hotkey,
                has_portal_persistence: info.has_portal_persistence,
                has_receiver_takeover: info.has_receiver_takeover,
                has_absolute_injection: info.has_absolute_injection,
                // Declared only once the clipboard portal answers `clipboard_enabled`
                // (ADR-008); the adapter fills it in through `set_portal_clipboard`, from the
                // session's own `Start` response.
                has_portal_clipboard: false,
                degraded_reason,
            },
        }
    }

    /// `BackendInfo.has_portal_clipboard`, from the portal's own answer.
    ///
    /// The field means what `ipc.proto` says it means — «session returned
    /// `clipboard_enabled = true`» — so it is only ever set from the `Start` response of the
    /// session the adapter actually drives, never from a constant or from the mere presence
    /// of the interface.
    #[cfg(target_os = "linux")]
    pub(crate) fn set_portal_clipboard(&mut self, enabled: bool) {
        self.backend.has_portal_clipboard = enabled;
    }

    /// `CAPABILITY_TEXT_CLIPBOARD`, advertised exactly when the backend can own and read the
    /// local CLIPBOARD selection (ADR-008: the clipboard is what the *platform* can do, so the
    /// capability is the adapter's answer, not the probe's).
    pub(crate) fn set_text_clipboard(&mut self, available: bool) {
        self.capabilities.retain(|name| name != "TEXT_CLIPBOARD");
        if available {
            self.capabilities.push("TEXT_CLIPBOARD".to_owned());
        }
    }

    pub(crate) fn set_image_clipboard(&mut self, available: bool) {
        self.capabilities.retain(|name| name != "CLIPBOARD_IMAGE");
        if available {
            self.capabilities.push("CLIPBOARD_IMAGE".to_owned());
        }
    }

    /// The same report with no capability claimed, for a session this build cannot
    /// drive.
    pub(crate) fn degraded(reason: &str, platform: &str, session_kind: &str) -> Self {
        Ready {
            capabilities: Vec::new(),
            platform: platform.to_owned(),
            session_kind: session_kind.to_owned(),
            backend: ipc::BackendInfo {
                backend: platform.to_owned(),
                degraded_reason: reason.to_owned(),
                ..Default::default()
            },
        }
    }

    /// The `AgentReady` frame body.
    ///
    /// `Msg::Ready` is both the attach-time report and the answer to
    /// `PrepareInject` («агент ответил `PrepareInject`»), so the same payload is sent
    /// in both places.
    pub fn to_ipc(&self) -> ipc::AgentReady {
        ipc::AgentReady {
            capabilities: self.capabilities.clone(),
            platform: self.platform.clone(),
            session_kind: self.session_kind.clone(),
            backend: Some(self.backend.clone()),
        }
    }
}

/// Decides whether this session runs a receiver-takeover detector, from `[input]` and the
/// session the probe chose.
///
/// `docs/03-architecture.md`, «Takeover на получателе»: the detector exists where the
/// backend can tell physical input from synthetic input — Windows (low-level hooks drop the
/// OS injected flag and our `dwExtraInfo` tag) and X11 (raw events from an XTEST slave are
/// dropped) — and a portal receiver cannot, which is AC-13a's «автоматический takeover не
/// объявляется». `off` is honoured first, and `evdev` (the opt-in `/dev/input` reader,
/// KVM-028) is *not implemented in this build*: on a portal receiver that is a refusal with
/// `CONFIG_TAKEOVER`, and on Windows/X11 the native detector is used and the setting is
/// reported in the log, because there it answers the same question with fewer privileges.
pub(super) fn takeover_plan(
    session: &SessionInfo,
    detection: ipc::TakeoverDetection,
    threshold_px: u32,
) -> (Option<TakeoverPlan>, Option<Refusal>) {
    // `Unspecified` (a core that spoke before this field existed) is treated like `Auto`,
    // which is the documented default of `[input].takeover_detection`.
    if detection == ipc::TakeoverDetection::Off {
        tracing::info!(
            "takeover_detection = \"off\": a receiver lease will not end on local input"
        );
        return (None, None);
    }
    if !session.capabilities.receiver_takeover {
        // AC-13a: a portal receiver sees only EIS injection, never its own devices.
        if detection == ipc::TakeoverDetection::Evdev {
            return (
                None,
                Some(Refusal {
                    code: "CONFIG_TAKEOVER",
                    detail: "the opt-in evdev detector is not implemented in this build, and a                              portal receiver cannot see physical input: automatic takeover is off                              for this node (docs/03-architecture.md, AC-13a)"
                        .to_owned(),
                }),
            );
        }
        tracing::info!(
            session = session.backend.name(),
            "this session cannot see physical input: a receiver lease will not end on local input"
        );
        return (None, None);
    }
    if detection == ipc::TakeoverDetection::Evdev {
        tracing::warn!(
            session = session.backend.name(),
            "takeover_detection = \"evdev\" asks for the /dev/input reader; on this session the              native detector is used instead (it sees keyboard and pointer events from the              kernel through the platform, without reading the input devices)"
        );
    }
    tracing::info!(
        session = session.backend.name(),
        threshold_px,
        "receiver takeover enabled: physical input above the threshold ends a lease"
    );
    (Some(TakeoverPlan { threshold_px }), None)
}

/// The session probe for this host.
///
/// `platform_probe::read_snapshot` reads the environment and the X11 extensions and
/// is Linux-only; on Windows the host OS *is* the session evidence, so the snapshot
/// only has to say which OS it was taken on.
#[cfg(target_os = "linux")]
pub(super) fn snapshot() -> EnvSnapshot {
    platform_probe::read_snapshot()
}

#[cfg(not(target_os = "linux"))]
pub(super) fn snapshot() -> EnvSnapshot {
    EnvSnapshot::new(platform_probe::HostOs::Windows)
}

/// The platform and session kind to report when the probe refused.
pub(super) fn describe_session(snapshot: &EnvSnapshot) -> (String, String) {
    let wayland = snapshot.xdg_session_type.as_deref() == Some("wayland")
        || snapshot.wayland_display.is_some();
    let x11 = !wayland
        && (snapshot.xdg_session_type.as_deref() == Some("x11") || snapshot.display.is_some());
    let session_kind = if wayland {
        "wayland"
    } else if x11 {
        "x11"
    } else {
        match snapshot.host {
            platform_probe::HostOs::Windows => "windows",
            platform_probe::HostOs::Linux => "tty",
        }
    };
    let platform = match snapshot.host {
        platform_probe::HostOs::Windows => "platform-win",
        platform_probe::HostOs::Linux if session_kind == "wayland" => "platform-wayland",
        platform_probe::HostOs::Linux => "platform-x11",
    };
    (platform.to_owned(), session_kind.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_token_announces_restoration_instead_of_a_permission_dialog() {
        const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
        const INPUT_CAPTURE: &str = "org.freedesktop.portal.InputCapture";
        let restoring = portal_progress_message(REMOTE_DESKTOP, "inject", true);
        assert!(matches!(
            restoring,
            ipc::agent_frame::Msg::PortalPermissionRestoring(progress)
                if progress.portal_interface == REMOTE_DESKTOP
                    && progress.purpose == "inject"
        ));

        let permission = portal_progress_message(INPUT_CAPTURE, "capture", false);
        assert!(matches!(
            permission,
            ipc::agent_frame::Msg::PortalPermission(progress)
                if progress.portal_interface == INPUT_CAPTURE
                    && progress.purpose == "capture"
        ));
    }

    /// The probe's own clipboard bit is never trusted: the capability is added and removed by
    /// the adapter's answer.
    #[test]
    fn the_text_clipboard_capability_follows_the_adapter() {
        let mut ready = Ready::degraded("test", "platform-test", "windows");
        ready.capabilities.push("CAPTURE".to_owned());
        ready.set_text_clipboard(true);
        assert!(ready.capabilities.contains(&"TEXT_CLIPBOARD".to_owned()));
        // The probe may already have claimed it; the adapter's answer is what stands.
        ready.set_text_clipboard(true);
        assert_eq!(
            ready
                .capabilities
                .iter()
                .filter(|name| *name == "TEXT_CLIPBOARD")
                .count(),
            1,
            "the capability is never duplicated: {:?}",
            ready.capabilities
        );
        ready.set_text_clipboard(false);
        assert!(!ready.capabilities.contains(&"TEXT_CLIPBOARD".to_owned()));
        assert!(
            ready.capabilities.contains(&"CAPTURE".to_owned()),
            "no other capability is touched"
        );
    }

    #[test]
    fn a_wayland_session_is_reported_as_wayland() {
        let snapshot = EnvSnapshot::from_vars(
            platform_probe::HostOs::Linux,
            [
                ("XDG_SESSION_TYPE", "wayland"),
                ("WAYLAND_DISPLAY", "wayland-0"),
            ],
        );
        assert_eq!(
            describe_session(&snapshot),
            ("platform-wayland".to_owned(), "wayland".to_owned())
        );
    }
}
