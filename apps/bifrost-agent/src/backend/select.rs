//! Backend selection: probe the session, honour core's override, build one concrete backend.
//!
//! This module owns no backend and no session of its own — it only decides which one to
//! construct. `allow_portal_sessions` stays a parameter of [`Backend::select`], never a field
//! inside a platform backend: recovery agents must not open sessions or prompts that outlive
//! the recovery attempt, and that rule has to remain checkable in one place.

use platform_probe::EnvSnapshot;
use protocol::ipc;
use std::path::PathBuf;

use super::ready::{describe_session, snapshot, takeover_plan};
use super::{Backend, BackendKindArg, Dry, Ready, Refusal};

#[cfg(target_os = "linux")]
use super::wayland;
#[cfg(windows)]
use super::win;
#[cfg(target_os = "linux")]
use super::x11;

impl Backend {
    /// Probes the session, honours a core-supplied override and builds the backend.
    ///
    /// `dry` selects [`Backend::Dry`] whatever the session is; a session this build
    /// cannot drive also ends up in [`Backend::Dry`], but with no capabilities and
    /// the reason in `AgentReady.backend.degraded_reason`.
    /// `restore_tokens` are the portal tokens core persisted; only the Wayland
    /// backend uses them (`AgentAttach.restore_tokens`), so on other platforms the
    /// parameter is accepted and ignored.
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    #[allow(clippy::too_many_arguments)]
    pub async fn select(
        override_kind: BackendKindArg,
        dry: bool,
        synthetic_events: usize,
        dry_displays: bool,
        dry_motion: bool,
        dry_clipboard_dir: Option<PathBuf>,
        emergency_hotkey: &str,
        restore_tokens: &[ipc::PortalGrant],
        allow_portal_sessions: bool,
        portal_progress: tokio::sync::mpsc::UnboundedSender<ipc::agent_frame::Msg>,
        takeover_detection: ipc::TakeoverDetection,
        takeover_threshold_px: u32,
    ) -> (Self, Ready, Vec<Refusal>) {
        // The probe reads D-Bus and X11 before the session is even known, and its
        // zbus path is the *blocking* API, which builds a tokio runtime of its own:
        // calling it from inside ours panics with «Cannot start a runtime from within a
        // runtime» (measured on Linux). It is blocking work by nature, so it belongs on
        // a blocking thread, where that nested runtime is legal.
        let snapshot = match tokio::task::spawn_blocking(snapshot).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "reading the environment snapshot failed; the session is undetectable"
                );
                EnvSnapshot::new(if cfg!(windows) {
                    platform_probe::HostOs::Windows
                } else {
                    platform_probe::HostOs::Linux
                })
            }
        };
        let requested = override_kind.into_backend_override();
        match platform_probe::decide(&snapshot, requested) {
            Ok(session) => {
                let mut ready = Ready::from_session(&session, String::new());
                let (plan, takeover_refusal) =
                    takeover_plan(&session, takeover_detection, takeover_threshold_px);
                // The capabilities this agent reports must match what it will actually do:
                // with no detector there is no takeover, whatever the probe said.
                if plan.is_none() {
                    ready.backend.has_receiver_takeover = false;
                    ready
                        .capabilities
                        .retain(|name| name != "RECEIVER_TAKEOVER");
                }
                let refusals = takeover_refusal.into_iter().collect::<Vec<_>>();
                if dry {
                    let backend = Dry::new(
                        ready.clone(),
                        synthetic_events,
                        dry_motion,
                        dry_clipboard_dir,
                        dry_displays,
                    );
                    // The adapter is what knows whether it has a clipboard at all, so the
                    // report comes back from it rather than from the probe.
                    let ready = backend.ready.clone();
                    return (Backend::Dry(Box::new(backend)), ready, refusals);
                }
                match session.backend {
                    platform_probe::Backend::Windows => {
                        #[cfg(windows)]
                        {
                            match win::Win::new(&ready, emergency_hotkey, plan) {
                                Ok(backend) => {
                                    let ready = backend.ready();
                                    (Backend::Win(Box::new(backend)), ready, refusals)
                                }
                                Err(reason) => refuse(&snapshot, &reason),
                            }
                        }
                        #[cfg(not(windows))]
                        {
                            refuse(
                                &snapshot,
                                "the probe selected platform-win on a non-Windows host",
                            )
                        }
                    }
                    platform_probe::Backend::X11 => {
                        #[cfg(target_os = "linux")]
                        {
                            match x11::X11::new(&ready, emergency_hotkey, plan) {
                                Ok(backend) => {
                                    let ready = backend.ready();
                                    (Backend::X11(Box::new(backend)), ready, refusals)
                                }
                                Err(reason) => refuse(&snapshot, &reason),
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            refuse(
                                &snapshot,
                                "the probe selected platform-x11 on a non-Linux host",
                            )
                        }
                    }
                    platform_probe::Backend::Wayland { .. } => {
                        #[cfg(target_os = "linux")]
                        {
                            if !allow_portal_sessions {
                                return refuse(
                                    &snapshot,
                                    "PORTAL_SESSION_SUPPRESSED: portal sessions are disabled in RECOVERY or after a portal failure; use manual retry to try again",
                                );
                            }
                            match wayland::Wayland::connect(
                                &session,
                                &config::HotkeyBindings {
                                    emergency_release: emergency_hotkey.to_owned(),
                                    ..config::HotkeyBindings::default()
                                },
                                restore_tokens,
                                &portal_progress,
                            )
                            .await
                            {
                                Ok((backend, ready, _)) => {
                                    (Backend::Wayland(Box::new(backend)), ready, refusals)
                                }
                                Err(refusal) => {
                                    let (backend, ready, _) = refuse(&snapshot, &refusal.detail);
                                    (backend, ready, vec![refusal])
                                }
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            refuse(
                                &snapshot,
                                "platform-wayland is a Linux-only backend (XDG portals and EIS)",
                            )
                        }
                    }
                }
            }
            Err(unsupported) if dry => unsupported_dry(
                &snapshot,
                &unsupported.to_string(),
                synthetic_events,
                dry_displays,
                dry_motion,
                dry_clipboard_dir,
            ),
            Err(unsupported) => refuse(&snapshot, &unsupported.to_string()),
        }
    }
}

/// An explicitly requested dry backend remains useful when session detection fails.
pub(super) fn unsupported_dry(
    snapshot: &EnvSnapshot,
    reason: &str,
    synthetic_events: usize,
    dry_displays: bool,
    dry_motion: bool,
    dry_clipboard_dir: Option<PathBuf>,
) -> (Backend, Ready, Vec<Refusal>) {
    let (platform, session_kind) = describe_session(snapshot);
    tracing::warn!(
        reason,
        platform = platform.as_str(),
        session_kind = session_kind.as_str(),
        "session not supported by this build: staying local"
    );
    let ready = Ready::degraded(reason, &platform, &session_kind);
    let backend = Dry::new(
        ready,
        synthetic_events,
        dry_motion,
        dry_clipboard_dir,
        dry_displays,
    );
    let ready = backend.ready.clone();
    (Backend::Dry(Box::new(backend)), ready, Vec::new())
}

/// The selected backend cannot be driven here: keep the node usable and say why.
pub(super) fn refuse(snapshot: &EnvSnapshot, reason: &str) -> (Backend, Ready, Vec<Refusal>) {
    let (platform, session_kind) = describe_session(snapshot);
    tracing::warn!(
        reason,
        platform = platform.as_str(),
        session_kind = session_kind.as_str(),
        "session not supported by this build: staying local"
    );
    let ready = Ready::degraded(reason, &platform, &session_kind);
    let mut backend = Dry::new(ready.clone(), 0, false, None, false);
    backend.simulated_input = false;
    (Backend::Dry(Box::new(backend)), ready, Vec::new())
}
