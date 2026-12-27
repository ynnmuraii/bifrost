//! Backend selection and the agent-side adapter surface.
//!
//! `docs/03-architecture.md` («Определение сеанса и выбор платформенного бэкенда»):
//! `platform-probe` decides the session and the backend, and the agent is the only
//! process that links a platform crate («Платформенные crates подключает только
//! agent»). There is no common `PlatformAdapter` trait in the repository yet, so this
//! module is the small dispatch that turns one decision into one concrete backend and
//! gives the session loop a single vocabulary (`begin_capture`/`inject`/…).
//!
//! The probe runs in this process even when core has already probed: an override has
//! to be checked against the real environment («выбранный вручную бэкенд обязан
//! соответствовать сеансу»).
//!
//! Wayland is selected as a real portal-backed backend when `allow_portal_sessions`
//! is enabled (never in recovery); when suppressed it is refused explicitly.
//! Recovery agents must not open sessions or prompts that outlive the recovery attempt.

use input_model::{CaptureKind, HidKey, InputEvent, MouseButton, Position};
use platform_probe::BackendOverride;
#[cfg(test)]
use platform_probe::EnvSnapshot;
use protocol::ipc;
use std::time::Instant;

#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod win;
#[cfg(all(windows, test))]
pub(crate) use win::SourceMotion;
#[cfg(target_os = "linux")]
mod x11;
// Pure geometry, so its unit tests run on every host; only the Linux backend calls it.
#[cfg(any(test, target_os = "linux"))]
mod wayland_barriers;

mod clipboard;
mod dry;
mod dry_clipboard;
mod file_clipboard;
pub(crate) use file_clipboard::FileJob;
mod ready;
mod select;
mod wire;

use clipboard::text_clipboard_content;
pub use clipboard::{ClipboardApplyJob, ClipboardApplyReceipt, ClipboardChange};
pub use dry::Dry;
pub(crate) use dry::POLL_TICK;
#[cfg(test)]
pub(crate) use dry_clipboard::DRY_CLIPBOARD_POLL;
#[cfg(target_os = "linux")]
pub(crate) use ready::portal_progress_message;
pub use ready::{Ready, Refusal, TakeoverPlan};
pub use wire::{hotkey_result, hotkeys_from_wire};

/// Both native capture adapters return the slot in the submitted table.
#[cfg(any(windows, target_os = "linux"))]
fn hotkey_event(index: u8, issued_at: Instant) -> Event {
    Event::HotkeyPressed {
        action: config::HotkeyAction::ALL[usize::from(index)],
        issued_at,
    }
}

/// The platform input path this agent drives.
///
/// No `Debug`: the OS capture handles inside the platform backends do not implement
/// it, and the events the agent logs never need a backend dump (they must stay
/// payload-free anyway).
pub enum Backend {
    /// No OS input path: `Inject` is logged, capture installs nothing.
    Dry(Box<Dry>),
    #[cfg(windows)]
    Win(Box<win::Win>),
    #[cfg(target_os = "linux")]
    X11(Box<x11::X11>),
    /// Portal capture (`InputCapture`) plus EIS injection (`RemoteDesktop`).
    #[cfg(target_os = "linux")]
    Wayland(Box<wayland::Wayland>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Normalised input to forward (`CapturedBatch`).
    Input(InputEvent),
    /// A physical push while the observed desktop cursor cannot move any farther.
    EdgePressure { dx: f64, dy: f64 },
    /// The emergency combination was recognised; the agent already restored local
    /// control (rule 3).
    Emergency,
    /// A native clock discontinuity, or its isolated dry-backend equivalent.
    Resumed,
    HotkeyPressed {
        action: config::HotkeyAction,
        issued_at: Instant,
    },
    #[cfg(target_os = "linux")]
    HotkeysResult(ipc::HotkeysResult),
    /// The pointer reached the edge of this node and the compositor handed input over.
    ///
    /// `docs/05-protocol.md` opens a transition with «`CapturedBatch`, pointer reaches
    /// link edge», and [`at_edge`](ipc::CapturedBatch::at_edge) is that signal. On
    /// Wayland it is the only one there is: the compositor activates capture at the
    /// barrier, so the pointer never leaves the node on its own.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    AtEdge {
        /// The barrier the compositor named, when it named one.
        barrier_id: Option<u32>,
        /// The current portal activation's actual position and accepted barrier edge.
        activation: ipc::PortalActivation,
    },
    /// The bounded capture queue overflowed; the agent must end capture (rule 2).
    ///
    /// Only the Windows capture has a bounded queue that can report overflow; the
    /// X11 backend reads from the X connection and has no equivalent signal.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    QueueOverflow,
    /// A human touched this machine while a lease was injecting here: the receiver
    /// takeover of rule 9 (`docs/03-architecture.md`: «физическое (не XTest/не injected)
    /// событие при активном inject → `LocalInputDetected`. Agent сам освобождает ledger»).
    ///
    /// Raised by [`crate::takeover::Detector`] from an observe-only capture, which is the
    /// only path that sees the machine's own keyboard and mouse while the agent is a
    /// receiver (KVM-035). `reason` is for the log; the wire frame carries the lease id.
    LocalTakeover {
        /// `key` / `button` / `motion`.
        reason: &'static str,
        /// The distance motion accumulated, when the reason is `motion`.
        distance_px: Option<f64>,
    },
    /// The capture path failed or lost its session; the agent ends capture and reports
    /// it to core with `code` (`AgentError.code`: `CAPTURE_FAILED`, `PORTAL_DENIED`,
    /// `PORTAL_SESSION_LOST`, `PORTAL_FRONTEND_STUCK`, …).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Failed {
        /// The `AgentError.code` core should see.
        code: &'static str,
        /// Payload-free, actionable text.
        detail: String,
    },
    /// A fresh portal restore token the agent received and core has to persist.
    ///
    /// Only a portal backend can produce it, so on other platforms the variant exists
    /// for the session loop's exhaustive match and is never built.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    PortalGrant(ipc::PortalGrant),
}

/// The outcome of one `Inject` batch.
#[derive(Debug, Clone, Default)]
pub struct Injected {
    /// Events the backend accepted.
    pub applied: usize,
    /// Backend error text, empty on success.
    pub os_error: String,
    /// Where the local cursor ended up, when the backend knows.
    pub actual: Option<Position>,
}

/// Release requests confirmed by the native API or connection, not physical state.
#[derive(Debug, Clone, Copy, Default)]
pub struct Released {
    /// Confirmed key releases.
    pub keys: u32,
    /// Confirmed button releases.
    pub buttons: u32,
}

impl Backend {
    /// Applies appearance settings without changing input ownership.
    pub fn set_effects(&mut self, edge_effects: bool, hide_cursor: bool) {
        match self {
            #[cfg(windows)]
            Self::Win(backend) => backend.set_effects(edge_effects, hide_cursor),
            #[cfg(target_os = "linux")]
            Self::Wayland(backend) => backend.set_effects(edge_effects, hide_cursor),
            _ => {}
        }
        let _ = (edge_effects, hide_cursor);
    }

    /// Cosmetic updates never enter the capture hook.
    pub fn edge_fx(&mut self, display: &str, update: edgefx::Update) {
        match self {
            #[cfg(windows)]
            Self::Win(backend) => backend.edge_fx(display, update),
            #[cfg(target_os = "linux")]
            Self::Wayland(backend) => backend.edge_fx(update),
            _ => {}
        }
        let _ = (display, update);
    }
}

impl Backend {
    #[cfg(test)]
    pub(crate) fn dry_input_state(&self) -> Option<(&input_model::PressedState, bool, usize)> {
        match self {
            Backend::Dry(dry) => Some((&dry.synthetic, dry.armed, dry.release_calls)),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn fail_next_dry_release(&mut self) {
        let Backend::Dry(dry) = self else {
            panic!("controlled release failure requires a dry backend");
        };
        dry.fail_next_release = true;
    }

    /// Whether this backend can own and read the local CLIPBOARD selection.
    ///
    /// The answer is the adapter's, not the probe's: a backend whose notification window or
    /// X connection could not be established reports `false` here and therefore advertises no
    /// `TEXT_CLIPBOARD` (ADR-008 — the capability is a promise about what this node will do).
    pub fn clipboard_available(&self) -> bool {
        match self {
            Backend::Dry(dry) => dry.clipboard_available(),
            #[cfg(windows)]
            Backend::Win(backend) => backend.clipboard_available(),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.clipboard_available(),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.clipboard_available(),
        }
    }

    /// Native adapters carry PNG whenever their clipboard backend is live.
    ///
    /// Wayland is the exception: only its `ext-data-control-v1` route may carry PNG
    /// (`AGENTS.md`, «Product invariants»), so the portal-only route answers `false`.
    pub fn image_clipboard_available(&self) -> bool {
        match self {
            #[cfg(windows)]
            Backend::Win(backend) => backend.clipboard_available(),
            Backend::Dry(_) => false,
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.clipboard_available(),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.image_clipboard_available(),
        }
    }

    /// Polls for a clipboard change the *user* made.
    ///
    /// Returns as soon as the platform has nothing to say: the session calls this from its own
    /// tick, so a blocking wait here would stall the deadline and the core-silence watchdog.
    /// A payload this agent itself applied from core (`set_clipboard`) is never reported —
    /// ADR-008's echo rule at the agent's edge, which each backend implements with the
    /// mechanism its platform offers (see `clipboard_change` in `backend/win.rs`,
    /// `backend/x11.rs` and `backend/dry_clipboard.rs`).
    ///
    /// Async because the real backends do Win32/X work: the response rides a blocking
    /// thread (Windows) or the selection's own thread (X11), so the runtime thread — the
    /// poll tick, the IPC frames and the watchdog — never waits for the platform.
    pub async fn clipboard_change(
        &mut self,
    ) -> Result<Option<ClipboardChange>, ::clipboard::ClipboardError> {
        match self {
            Backend::Dry(dry) => Ok(dry.clipboard_change()),
            #[cfg(windows)]
            Backend::Win(backend) => backend.clipboard_change().await,
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.clipboard_change().await,
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.clipboard_change().await,
        }
    }

    /// Start the file-only adapter's worker once the session is ready. Native adapters
    /// keep their existing platform-specific workers and polling behavior.
    pub fn start_dry_clipboard_worker(&mut self) -> Result<(), String> {
        if let Backend::Dry(dry) = self {
            if let Some(clipboard) = &dry.clipboard {
                dry.clipboard_worker =
                    Some(dry_clipboard::DryClipboardWorker::new(clipboard.clone())?);
            }
        }
        Ok(())
    }

    /// `None` selects the existing native polling path; a dry poll never waits for IO.
    pub fn poll_dry_clipboard(&mut self) -> Option<Result<Option<ClipboardChange>, String>> {
        let Backend::Dry(dry) = self else {
            return None;
        };
        let worker = dry.clipboard_worker.as_mut()?;
        Some(worker.poll().inspect(|change| {
            if let (Some(change), Some(clipboard)) = (change, dry.clipboard.as_mut()) {
                let ::clipboard::ClipboardContent::Text(text) = &change.content else {
                    unreachable!("the dry clipboard only produces text");
                };
                clipboard.text.clone_from(text);
            }
        }))
    }

    /// Publish only after the session has reported the copy. A fixture observing
    /// out.txt must not race that copy's still-pending local notification.
    pub fn publish_dry_clipboard(&mut self) -> Result<(), String> {
        if let Backend::Dry(dry) = self {
            if let Some(worker) = dry.clipboard_worker.as_mut() {
                worker.publish()?;
            }
        }
        Ok(())
    }

    /// Owns the local selection and puts verified content on it; `None` releases it.
    ///
    /// The error text is for the `AgentError.detail` of the frame core gets, never a payload.
    pub fn begin_set_clipboard(
        &mut self,
        content: Option<::clipboard::ClipboardContent>,
    ) -> Result<ClipboardApplyJob, String> {
        match self {
            Backend::Dry(dry) => {
                let text = text_clipboard_content(content)?;
                let clipboard = dry.clipboard.as_ref().ok_or_else(|| {
                    "CLIPBOARD_DISABLED: this dry agent has no --dry-clipboard-dir".to_owned()
                })?;
                let path = clipboard.out_path.clone();
                let worker = dry.clipboard_worker.as_mut().map(|worker| {
                    worker.apply_epoch = worker.apply_epoch.wrapping_add(1);
                    worker.commands.clone()
                });
                #[cfg(test)]
                let gate = dry.clipboard_apply_gate.take();
                #[cfg(test)]
                let started = dry.clipboard_apply_started.take();
                Ok(Box::pin(async move {
                    #[cfg(test)]
                    if let Some(started) = started {
                        let _ = started.send(());
                    }
                    #[cfg(test)]
                    if let Some(gate) = gate {
                        let _ = gate.await;
                    }
                    if let Some(worker) = worker {
                        let (reply, finished) = tokio::sync::oneshot::channel();
                        worker
                            .send(dry_clipboard::DryClipboardCommand::Apply { text, reply })
                            .await
                            .map_err(|_| "dry clipboard worker ended before apply".to_owned())?;
                        return finished
                            .await
                            .map_err(|_| "dry clipboard worker ended during apply".to_owned())?;
                    }
                    tokio::task::spawn_blocking(move || {
                        std::fs::write(path, text.as_deref().unwrap_or_default())
                            .map_err(|error| format!("cannot write dry clipboard: {error}"))?;
                        let selection = text.as_deref().unwrap_or_default().to_owned();
                        Ok(ClipboardApplyReceipt::Dry(text, selection))
                    })
                    .await
                    .map_err(|_| "CLIPBOARD_APPLY_FAILED: clipboard worker failed".to_owned())?
                }))
            }
            #[cfg(windows)]
            Backend::Win(backend) => backend.begin_set_clipboard(content),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.begin_set_clipboard(content),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.begin_set_clipboard(content),
        }
    }

    /// Even stale writes need their echo receipt installed before polling local changes.
    pub fn complete_clipboard_apply(&mut self, receipt: ClipboardApplyReceipt) {
        match (self, receipt) {
            (Backend::Dry(dry), ClipboardApplyReceipt::Dry(text, selection)) => {
                if let Some(clipboard) = dry.clipboard.as_mut() {
                    clipboard.text = selection;
                    clipboard.applied = text;
                }
            }
            #[cfg(windows)]
            (Backend::Win(backend), ClipboardApplyReceipt::Win(sequence)) => {
                backend.complete_clipboard_apply(sequence);
            }
            #[cfg(target_os = "linux")]
            (Backend::X11(backend), ClipboardApplyReceipt::X11(hash)) => {
                backend.complete_clipboard_apply(hash);
            }
            #[cfg(target_os = "linux")]
            (Backend::Wayland(_), ClipboardApplyReceipt::Wayland) => {}
            _ => unreachable!("clipboard receipt belongs to its originating backend"),
        }
    }

    /// Installs the complete validated set, preserving the old registration on failure.
    pub async fn set_hotkeys(&mut self, bindings: &config::HotkeyBindings) -> ipc::HotkeysResult {
        let result = match bindings.validate() {
            Err(error) => Err(error.to_string()),
            Ok(()) => match self {
                Backend::Dry(dry) if dry.hotkey_file.is_some() => {
                    dry.hotkeys = bindings.clone();
                    Ok(())
                }
                Backend::Dry(_) => {
                    Err("global hotkeys are unavailable without a desktop backend".to_owned())
                }
                #[cfg(windows)]
                Backend::Win(backend) => backend.set_hotkeys(bindings),
                #[cfg(target_os = "linux")]
                Backend::X11(backend) => backend.set_hotkeys(bindings),
                #[cfg(target_os = "linux")]
                Backend::Wayland(backend) => backend.set_hotkeys(bindings).await,
            },
        };
        let mut detail = "";
        if matches!(self, Backend::Dry(dry) if dry.hotkey_file.is_some()) {
            detail = "Synthetic test binding (no OS registration)";
        }
        #[cfg(target_os = "linux")]
        if matches!(self, Backend::Wayland(_)) {
            detail = "Registered preferred chords with GlobalShortcuts; the compositor may remap them and show an approval dialog";
        }
        hotkey_result(bindings, result, detail)
    }

    /// Queues portal approval without blocking heartbeats, deadlines, or capture polling.
    pub async fn request_hotkeys(
        &mut self,
        bindings: config::HotkeyBindings,
    ) -> Option<ipc::HotkeysResult> {
        if let Err(error) = bindings.validate() {
            return Some(hotkey_result(&bindings, Err(error.to_string()), ""));
        }
        #[cfg(target_os = "linux")]
        if let Backend::Wayland(backend) = self {
            return match backend.request_hotkeys(bindings.clone()) {
                Ok(()) => None,
                Err(error) => Some(hotkey_result(&bindings, Err(error), "")),
            };
        }
        Some(self.set_hotkeys(&bindings).await)
    }

    /// The `AgentReady` body to send after the attach.
    pub fn ready(&self) -> Ready {
        match self {
            Backend::Dry(dry) => dry.ready.clone(),
            #[cfg(windows)]
            Backend::Win(backend) => backend.ready(),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.ready(),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.ready(),
        }
    }

    pub fn hook_edges(&self) -> Option<ipc::EdgeCounters> {
        match self {
            #[cfg(windows)]
            Backend::Win(backend) => backend.hook_edges().map(crate::events::edge_counters),
            _ => None,
        }
    }

    pub fn applied_edges(&self) -> Option<ipc::EdgeCounters> {
        match self {
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => {
                Some(crate::events::edge_counters(backend.applied_edges()))
            }
            _ => None,
        }
    }

    /// `ForgetPortalGrants`: drop in-memory portal tokens so the next session asks
    /// again. Core stays the owner of the persisted file.
    pub async fn forget_portal_grants(&mut self) {
        match self {
            Backend::Dry(_) => {}
            #[cfg(windows)]
            Backend::Win(_) => {}
            #[cfg(target_os = "linux")]
            Backend::X11(_) => {}
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.forget_portal_grants(),
        }
    }

    /// Whether the selected session produced any capability at all.
    pub fn has_capabilities(&self) -> bool {
        !self.ready().capabilities.is_empty()
    }

    /// The OS autorepeat timing the software engine follows (KVM-036).
    ///
    /// Windows answers from `SystemParametersInfo`; X11 would need `XkbGetControls` and
    /// reports the documented defaults (500 ms, 33/s) until that is wired — the guard's
    /// budget is what matters for AC-14 and it does not depend on the rate being exact.
    pub fn repeat_timing(&self) -> crate::repeat::RepeatTiming {
        match self {
            Backend::Dry(_) => crate::repeat::RepeatTiming::default(),
            #[cfg(windows)]
            Backend::Win(_) => {
                let (delay, speed) = platform_win::inject::keyboard_timing();
                crate::repeat::RepeatTiming::from_windows(delay, speed)
            }
            #[cfg(target_os = "linux")]
            Backend::X11(_) => crate::repeat::RepeatTiming::default(),
            #[cfg(target_os = "linux")]
            Backend::Wayland(_) => crate::repeat::RepeatTiming::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn dry_capture_armed(&self) -> bool {
        match self {
            Backend::Dry(dry) => dry.armed,
            #[cfg(windows)]
            Backend::Win(_) => false,
            #[cfg(target_os = "linux")]
            Backend::X11(_) | Backend::Wayland(_) => false,
        }
    }

    /// Complete physical state when the native source can establish it.
    pub fn physical_pressed(
        &self,
        observed: &input_model::PressedState,
    ) -> Option<input_model::PressedState> {
        match self {
            Backend::Dry(dry) => dry.simulated_input.then(|| observed.clone()),
            #[cfg(windows)]
            Backend::Win(backend) => backend.physical_pressed(),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.physical_pressed(),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.physical_pressed(),
        }
    }

    /// Starts (or re-arms) capture.
    pub async fn begin_capture(
        &mut self,
        kind: CaptureKind,
        capture_injected: bool,
    ) -> Result<(), String> {
        let _ = capture_injected;
        match self {
            Backend::Dry(dry) => {
                // `--dry-input-events` is documented as «emit this many synthetic key edges
                // after `BeginCapture(REMOTE)`: the core drops captured input that arrives
                // outside a remote source lease, and `TEMPORARY` is exactly that window, so
                // emitting them there would consume the aid before the lease exists.
                dry.capturing = kind.is_suppressed();
                #[cfg(test)]
                {
                    dry.capture_started = true;
                }
                // Every kind of capture produces events while it is armed.
                // `Observe` included: that is what `--dry-motion` rides on.
                dry.armed = true;
                dry.write_capture_mode(kind);
                tracing::info!(?kind, "dry mode: capture begins (no OS hooks)");
                Ok(())
            }
            #[cfg(windows)]
            Backend::Win(backend) => backend.begin_capture(kind, capture_injected),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.begin_capture(kind),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.begin_capture(kind).await,
        }
    }

    /// Ends capture and releases everything this session-owned state holds.
    pub async fn end_capture(
        &mut self,
        replay_buffered_locally: bool,
        release_injected: bool,
    ) -> Result<Released, String> {
        match self {
            Backend::Dry(dry) => {
                if replay_buffered_locally {
                    tracing::info!("dry mode: buffered events would be replayed locally");
                }
                dry.capturing = false;
                dry.armed = false;
                dry.write_capture_mode(CaptureKind::Observe);
                Ok(Released::default())
            }
            #[cfg(windows)]
            Backend::Win(backend) => backend.end_capture(release_injected),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.end_capture(release_injected),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => {
                backend
                    .end_capture(replay_buffered_locally, release_injected)
                    .await
            }
        }
    }

    /// Prepares the injection path for a lease (`PrepareInject`).
    pub async fn prepare_inject(&mut self) -> Result<(), String> {
        match self {
            Backend::Dry(_) => Ok(()),
            #[cfg(windows)]
            Backend::Win(backend) => backend.prepare_inject(),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.prepare_inject(),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.prepare_inject().await,
        }
    }

    /// Injects one batch.
    pub async fn inject(&mut self, events: &[InputEvent]) -> Injected {
        match self {
            Backend::Dry(dry) => {
                #[cfg(test)]
                {
                    dry.injected_batches.push(events.to_vec());
                    if let Some(outcome) = dry.injected_outcome.take() {
                        return outcome;
                    }
                }
                for event in events {
                    dry.synthetic.apply(event);
                }
                if let Some(dir) = &dry.control_dir {
                    use std::fmt::Write as _;
                    use std::io::Write as _;
                    // What this node actually applied, one line per event, in order: the wheel
                    // is recorded beside the buttons because it is the input whose delivery a
                    // test cannot infer from a balanced pair of edges.
                    let mut buttons = String::new();
                    let mut wheels = String::new();
                    let mut keys = String::new();
                    for event in events {
                        match event {
                            InputEvent::Key { key, state } => {
                                let text =
                                    dry.clipboard.as_ref().map_or("", |clip| clip.text.as_str());
                                let _ = writeln!(
                                    keys,
                                    "{} {state:?} {:?}",
                                    key.usage,
                                    ::clipboard::sha256(text.as_bytes())
                                );
                            }
                            InputEvent::Button { button, state } => {
                                let _ = writeln!(buttons, "{button:?} {state:?}");
                            }
                            InputEvent::Scroll { h120, v120 } => {
                                let _ = writeln!(wheels, "{h120} {v120}");
                            }
                            _ => {}
                        }
                    }
                    for (name, lines) in [
                        ("injected-buttons.txt", buttons),
                        ("injected-wheel.txt", wheels),
                        ("injected-keys.txt", keys),
                    ] {
                        if lines.is_empty() {
                            continue;
                        }
                        if let Err(error) = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(dir.join(name))
                            .and_then(|mut file| file.write_all(lines.as_bytes()))
                        {
                            tracing::warn!(%error, %name, "cannot record dry injected input");
                        }
                    }
                }
                tracing::info!(
                    count = events.len(),
                    "dry mode: Inject logged, not injected"
                );
                Injected {
                    applied: events.len(),
                    os_error: String::new(),
                    actual: events.iter().rev().find_map(|event| match event {
                        InputEvent::PointerAbsolute(position) => Some(*position),
                        _ => None,
                    }),
                }
            }
            #[cfg(windows)]
            Backend::Win(backend) => backend.inject(events),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.inject(events),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.inject(events).await,
        }
    }

    /// Releases the state this session put into the desktop, or preserves uncertain holds.
    pub async fn release_session(&mut self) -> Result<Released, String> {
        match self {
            Backend::Dry(dry) => {
                #[cfg(test)]
                {
                    dry.release_calls += 1;
                    if std::mem::take(&mut dry.fail_next_release) {
                        return Err("controlled native release failure".to_owned());
                    }
                }
                if !dry.simulated_input && !dry.synthetic.is_empty() {
                    return Err("native session release input backend unavailable".to_owned());
                }
                let released = Released {
                    keys: dry.synthetic.keys.len() as u32,
                    buttons: dry.synthetic.buttons.len() as u32,
                };
                dry.synthetic = Default::default();
                dry.record_release(&released);
                Ok(released)
            }
            #[cfg(windows)]
            Backend::Win(backend) => backend.release_session(),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.release_session(),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.release_session(),
        }
    }

    /// The monitors of this node, for `DisplaysReport` (KVM-040).
    ///
    /// Dry mode reports nothing unless `--dry-displays` explicitly opts into the synthetic
    /// monitor used by multi-core tests.
    /// Async because the real backends enumerate synchronously (GDI, X round-trips); the
    /// enumeration runs on a blocking thread so `QueryDisplays` never stalls the poll tick
    /// and the heartbeat on the way to its answer.
    pub async fn displays(&mut self) -> Vec<crate::displays::RawDisplay> {
        match self {
            Backend::Dry(dry) if dry.dry_displays => vec![crate::displays::RawDisplay {
                id: "dry-0".to_owned(),
                name: String::new(),
                logical: [0.0, 0.0, 1920.0, 1080.0],
                native: Some([0, 0, 1920, 1080]),
                scale: 1.0,
                primary: true,
                physical_size: None,
                physical_size_source: String::new(),
            }],
            Backend::Dry(_) => Vec::new(),
            #[cfg(windows)]
            Backend::Win(backend) => backend.displays().await,
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.displays().await,
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.displays().await,
        }
    }

    /// `RECOVERY`: let go of exactly these keys and buttons (rule 7).
    pub async fn release_keys(
        &mut self,
        keys: &[HidKey],
        buttons: &[MouseButton],
    ) -> Result<Released, String> {
        match self {
            Backend::Dry(dry) if dry.simulated_input || (keys.is_empty() && buttons.is_empty()) => {
                for key in keys {
                    dry.synthetic.keys.remove(key);
                }
                for button in buttons {
                    dry.synthetic.buttons.remove(button);
                }
                Ok(Released {
                    keys: keys.len() as u32,
                    buttons: buttons.len() as u32,
                })
            }
            Backend::Dry(dry) => {
                dry.synthetic.keys.extend(keys.iter().copied());
                dry.synthetic.buttons.extend(buttons.iter().copied());
                Err("native recovery input backend unavailable".to_owned())
            }
            #[cfg(windows)]
            Backend::Win(backend) => backend.release_keys(keys, buttons),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.release_keys(keys, buttons),
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.release_keys(keys, buttons).await,
        }
    }

    pub(crate) fn enable_edge_pressure(&mut self) {
        match self {
            #[cfg(windows)]
            Backend::Win(backend) => backend.edge_pressure = true,
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.edge_pressure = true,
            _ => {}
        }
    }

    /// Already-buffered source samples only. Never wait for the next polling tick.
    pub(crate) fn try_source_event(&mut self) -> Option<Event> {
        match self {
            #[cfg(windows)]
            Backend::Win(backend) => backend.try_source_event(),
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.try_source_event(),
            _ => None,
        }
    }

    /// The next captured event, if any.
    ///
    /// Always returns within a few milliseconds so the session loop stays one
    /// `select!`; `None` means "nothing this time".
    pub async fn next_event(&mut self) -> Option<Event> {
        match self {
            Backend::Dry(dry) => {
                if let Some(path) = &dry.hotkey_file {
                    if let Ok(text) = std::fs::read_to_string(path) {
                        if std::fs::remove_file(path).is_ok() {
                            let action = match text.trim() {
                                "1" => {
                                    dry.capturing = false;
                                    dry.write_capture_mode(CaptureKind::Observe);
                                    return Some(Event::Emergency);
                                }
                                value => {
                                    value.parse().ok().and_then(config::HotkeyAction::from_ipc)
                                }
                            };
                            if let Some(action) = action {
                                if !dry.hotkeys.get(action).is_empty() {
                                    return Some(Event::HotkeyPressed {
                                        action,
                                        issued_at: Instant::now(),
                                    });
                                }
                            }
                        }
                    }
                }
                // The no-desktop emergency aid: when the harness drops the marker file,
                // report the combination once (a real agent gets this from its capture
                // hook, which no dry session has).
                if let Some(path) = &dry.emergency_file {
                    if std::fs::remove_file(path).is_ok() {
                        dry.capturing = false;
                        dry.write_capture_mode(CaptureKind::Observe);
                        return Some(Event::Emergency);
                    }
                }
                if dry
                    .control_dir
                    .as_ref()
                    .is_some_and(|dir| std::fs::remove_file(dir.join("resume")).is_ok())
                {
                    return Some(Event::Resumed);
                }
                if dry.armed {
                    if let Some(event) = dry.poll_control().await {
                        return Some(Event::Input(event));
                    }
                }
                if dry.capturing && !dry.scheduled.is_empty() {
                    return Some(Event::Input(dry.scheduled.remove(0)));
                }
                // Motion flows only while a capture is armed, like the real hook: a
                // torn-down (and not re-armed) observation must stop producing events, or
                // core would keep seeing an edge it can no longer act on.
                if dry.armed {
                    if let Some(step) = dry.motion.pop_front() {
                        return match step {
                            Some(event) => Some(Event::Input(event)),
                            // A tick that only passes time (`--dry-motion`'s pauses).
                            None => {
                                tokio::time::sleep(POLL_TICK).await;
                                None
                            }
                        };
                    }
                }
                tokio::time::sleep(POLL_TICK).await;
                None
            }
            #[cfg(windows)]
            Backend::Win(backend) => backend.next_event().await,
            #[cfg(target_os = "linux")]
            Backend::X11(backend) => backend.next_event().await,
            #[cfg(target_os = "linux")]
            Backend::Wayland(backend) => backend.next_event().await,
        }
    }
}

/// `AgentAttach.backend_override`, kept as the enum core sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendKindArg(pub i32);

impl BackendKindArg {
    fn into_backend_override(self) -> BackendOverride {
        match ipc::BackendKind::try_from(self.0).unwrap_or(ipc::BackendKind::Unspecified) {
            ipc::BackendKind::X11 => BackendOverride::X11,
            ipc::BackendKind::Wayland => BackendOverride::Wayland,
            // `AUTO` and an unset value both mean "decide from the environment".
            _ => BackendOverride::Auto,
        }
    }
}

/// `input_model::CaptureKind` from the wire number.
pub fn capture_kind_from_i32(value: i32) -> Result<CaptureKind, String> {
    match ipc::CaptureKind::try_from(value) {
        Ok(ipc::CaptureKind::Observe) => Ok(CaptureKind::Observe),
        Ok(ipc::CaptureKind::Temporary) => Ok(CaptureKind::Temporary),
        Ok(ipc::CaptureKind::Remote) => Ok(CaptureKind::Remote),
        other => Err(format!("unsupported BeginCapture.kind {other:?}")),
    }
}

/// The injected-event vocabulary: wire → normalised.
///
/// The inverse of `bifrost-core`'s `routing::to_local_event`; `input-model` cannot own
/// either direction because `protocol` already depends on it.
pub fn to_input_event(event: &ipc::LocalEvent) -> Option<InputEvent> {
    match event.ev.as_ref()? {
        ipc::local_event::Ev::Pointer(pointer)
            if pointer.x.is_finite() && pointer.y.is_finite() =>
        {
            Some(InputEvent::PointerAbsolute(Position::new(
                pointer.x, pointer.y,
            )))
        }
        ipc::local_event::Ev::Pointer(_) | ipc::local_event::Ev::Pressure(_) => None,
        ipc::local_event::Ev::Key(key) => Some(InputEvent::Key {
            key: HidKey {
                page: u16::try_from(key.usage_page).ok()?,
                usage: u16::try_from(key.usage).ok()?,
            },
            state: if key.down {
                input_model::KeyState::Down
            } else {
                input_model::KeyState::Up
            },
        }),
        ipc::local_event::Ev::Button(button) => Some(InputEvent::Button {
            button: match button.button {
                1 => MouseButton::Left,
                2 => MouseButton::Right,
                3 => MouseButton::Middle,
                4 => MouseButton::Back,
                5 => MouseButton::Forward,
                _ => return None,
            },
            state: if button.down {
                input_model::KeyState::Down
            } else {
                input_model::KeyState::Up
            },
        }),
        ipc::local_event::Ev::Scroll(scroll) => Some(InputEvent::Scroll {
            h120: scroll.h120,
            v120: scroll.v120,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::dry_clipboard::tests::{read, temp_dir};
    use super::select::{refuse, unsupported_dry};
    use super::*;

    #[tokio::test]
    async fn unsupported_recovery_cannot_become_an_empty_normal_release_ack() {
        let snapshot = EnvSnapshot::new(if cfg!(windows) {
            platform_probe::HostOs::Windows
        } else {
            platform_probe::HostOs::Linux
        });
        let (mut backend, _, _) = refuse(&snapshot, "no native input backend");
        let Backend::Dry(dry) = &mut backend else {
            panic!("unsupported backend must remain dry");
        };
        dry.control_dir = None;
        let empty = backend
            .release_session()
            .await
            .expect("no holds to release");
        assert_eq!((empty.keys, empty.buttons), (0, 0));
        let key = HidKey::keyboard(0x04);
        assert!(backend
            .release_keys(&[key], &[MouseButton::Left])
            .await
            .is_err());
        for _ in 0..2 {
            assert!(backend.release_session().await.is_err());
            let (held, _, _) = backend.dry_input_state().unwrap();
            assert_eq!(held.keys, std::collections::BTreeSet::from([key]));
            assert_eq!(
                held.buttons,
                std::collections::BTreeSet::from([MouseButton::Left])
            );
        }
        backend
            .end_capture(false, false)
            .await
            .expect("local teardown");
        assert!(backend.release_session().await.is_err());
        assert_eq!(backend.dry_input_state().unwrap().0.keys.len(), 1);
        assert_eq!(backend.dry_input_state().unwrap().0.buttons.len(), 1);
    }

    #[test]
    fn explicit_dry_clipboard_survives_an_unsupported_session_probe() {
        let dir = temp_dir("unsupported");
        let snapshot = EnvSnapshot::new(if cfg!(windows) {
            platform_probe::HostOs::Windows
        } else {
            platform_probe::HostOs::Linux
        });
        let (backend, ready, _) = unsupported_dry(
            &snapshot,
            "probe could not detect the session",
            0,
            false,
            false,
            Some(dir.clone()),
        );

        assert!(backend.clipboard_available());
        assert!(ready
            .capabilities
            .iter()
            .any(|name| name == "TEXT_CLIPBOARD"));
        let Backend::Dry(mut backend) = backend else {
            panic!("an unsupported probe must remain a dry backend");
        };
        backend
            .set_clipboard(Some("received from peer"))
            .expect("the dry fallback applies a peer payload");
        assert_eq!(read(&dir.join("out.txt")), "received from peer");
    }

    #[test]
    fn image_capability_tracks_support_and_dry_never_claims_it() {
        let mut ready = Ready::degraded("test", "platform-test", "windows");
        ready.capabilities.push("CAPTURE".to_owned());
        ready.set_image_clipboard(true);
        ready.set_image_clipboard(true);
        assert_eq!(
            ready
                .capabilities
                .iter()
                .filter(|name| *name == "CLIPBOARD_IMAGE")
                .count(),
            1
        );
        ready.set_image_clipboard(false);
        assert!(!ready
            .capabilities
            .iter()
            .any(|name| name == "CLIPBOARD_IMAGE"));
        assert!(ready.capabilities.iter().any(|name| name == "CAPTURE"));
        ready.set_image_clipboard(true);
        let dry = Dry::new(ready, 0, false, None, false);
        assert!(!dry
            .ready
            .capabilities
            .iter()
            .any(|name| name == "CLIPBOARD_IMAGE"));
        assert!(!Backend::Dry(Box::new(dry)).image_clipboard_available());
    }

    #[test]
    fn capture_kinds_match_the_proto_numbers() {
        assert_eq!(capture_kind_from_i32(1), Ok(CaptureKind::Observe));
        assert_eq!(capture_kind_from_i32(2), Ok(CaptureKind::Temporary));
        assert_eq!(capture_kind_from_i32(3), Ok(CaptureKind::Remote));
        assert!(
            capture_kind_from_i32(0).is_err(),
            "UNSPECIFIED is not a kind"
        );
        assert!(capture_kind_from_i32(99).is_err());
    }

    #[test]
    fn wire_events_become_normalised_events() {
        let key = ipc::LocalEvent {
            monotonic_us: 7,
            ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                usage_page: 7,
                usage: 4,
                down: true,
            })),
        };
        assert_eq!(
            to_input_event(&key),
            Some(InputEvent::Key {
                key: HidKey::keyboard(4),
                state: input_model::KeyState::Down,
            })
        );

        let pointer = ipc::LocalEvent {
            monotonic_us: 0,
            ev: Some(ipc::local_event::Ev::Pointer(ipc::PointerAbs {
                display_id: String::new(),
                x: 1.5,
                y: 2.5,
            })),
        };
        assert_eq!(
            to_input_event(&pointer),
            Some(InputEvent::PointerAbsolute(Position::new(1.5, 2.5)))
        );

        let empty = ipc::LocalEvent {
            monotonic_us: 0,
            ev: None,
        };
        assert_eq!(to_input_event(&empty), None);
    }

    #[test]
    fn auto_and_unset_override_both_mean_auto() {
        assert_eq!(
            BackendKindArg(ipc::BackendKind::Auto as i32).into_backend_override(),
            BackendOverride::Auto
        );
        assert_eq!(
            BackendKindArg(0).into_backend_override(),
            BackendOverride::Auto
        );
        assert_eq!(
            BackendKindArg(ipc::BackendKind::X11 as i32).into_backend_override(),
            BackendOverride::X11
        );
    }
}
