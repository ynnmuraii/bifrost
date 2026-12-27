//! `platform-win` backend: `WH_KEYBOARD_LL`/`WH_MOUSE_LL` capture on a dedicated
//! thread plus `SendInput` injection (spike KVM-010/011).
//!
//! The adapter has no `begin_capture`/`end_capture` of its own: capture is
//! `Capture::start` (installs the hooks) and `set_mode` (suppresses or passes
//! through), injection is `Injector::inject`. This module is the thin translation
//! between those and the agent's vocabulary.
//!
//! Edge effects use the addressed monitor's native placement. The Remote cursor veil
//! independently probes capture atomics, so emergency/expiry/stop hide it even if the
//! session task cannot process its release notification.
//!
//! Known gaps of this slice, stated rather than hidden:
//!
//! * `EndCapture` leaves the lifetime hotkey hook in Observe mode, but clears the source
//!   baseline so ordinary input is not forwarded until `BeginCapture`. Temporary capture
//!   passes all input to the local desktop and does not queue keys/buttons/scroll, so
//!   committing cannot duplicate those edges on the peer.
//! * `ReleaseKeys` injects key/button ups for exactly the entries core sends. The
//!   `GetAsyncKeyState` pre-check the documents ask for at spike KVM-011 is not
//!   called here; the injector's own ledger decides what it still holds.

use std::time::{Duration, Instant};

use input_model::{CaptureKind, HidKey, InputEvent, MouseButton};
use platform_win::capture::{Capture, CaptureConfig, CaptureError, CaptureEvent, CaptureStats};
use platform_win::event::EmergencyCombo;
use platform_win::inject::Injector;

use crate::backend::{ClipboardChange, Event, Injected, Ready, Released, TakeoverPlan, POLL_TICK};
use crate::takeover::Detector;
use input_model::RepeatFilter;

/// Source motion state, shared by the capture adapter and deterministic session tests.
pub(crate) struct SourceMotion {
    position: Option<input_model::Position>,
    scale: f64,
    rim: (i8, i8),
}

impl SourceMotion {
    pub(crate) fn new(position: Option<input_model::Position>, scale: f64) -> Self {
        Self {
            position,
            scale,
            rim: (0, 0),
        }
    }

    pub(crate) fn normalize(&mut self, kind: CaptureKind, event: InputEvent) -> Option<InputEvent> {
        match event {
            InputEvent::PointerRelative { .. } if kind == CaptureKind::Observe => None,
            InputEvent::PointerRelative { dx, dy } => {
                let position = self.position.as_mut()?;
                position.x += f64::from(dx) / self.scale;
                position.y += f64::from(dy) / self.scale;
                // This source accumulator deliberately extends beyond its physical screens.
                Some(InputEvent::PointerAbsolute(*position))
            }
            InputEvent::PointerAbsolute(native) => {
                let logical =
                    input_model::Position::new(native.x / self.scale, native.y / self.scale);
                self.position = Some(logical);
                Some(InputEvent::PointerAbsolute(logical))
            }
            event => Some(event),
        }
    }

    fn observe_rim(&mut self, p: input_model::Position, rect: [i32; 4]) {
        let [x, y, w, h] = rect.map(f64::from);
        let axis = |v: f64, origin: f64, length: f64| {
            if v <= origin {
                -1
            } else if v >= origin + length - 1.0 {
                1
            } else {
                0
            }
        };
        self.rim = (axis(p.x, x, w), axis(p.y, y, h));
    }

    fn pressure(&self, dx: i32, dy: i32) -> Option<Event> {
        if dx.signum() * i32::from(self.rim.0) > 0 || dy.signum() * i32::from(self.rim.1) > 0 {
            Some(Event::EdgePressure {
                dx: f64::from(dx) / self.scale,
                dy: f64::from(dy) / self.scale,
            })
        } else {
            None
        }
    }

    pub(crate) fn seed_event(&self) -> Option<InputEvent> {
        self.position.map(InputEvent::PointerAbsolute)
    }
}

/// The Windows input path.
pub struct Win {
    ready: Ready,
    capture: Option<Capture>,
    source_motion: Option<SourceMotion>,
    source_monitors: Vec<platform_win::displays::Monitor>,
    pub(super) edge_pressure: bool,
    pending_source_seed: bool,
    injector: Injector,
    emergency: EmergencyCombo,
    cursor_veil: platform_win::veil::CursorVeil,
    edge_strip: platform_win::strip::EdgeStrip,
    edge_placement: Option<platform_win::strip::Placement>,
    /// The receiver-takeover detector, when `[input].takeover_detection` armed it.
    ///
    /// It is a *second*, observe-only capture: while this node is a receiver its own
    /// keyboard and mouse still work, and the low-level hooks are the only user-mode place
    /// that sees them without suppressing them. Injected events never reach the detector —
    /// the hook drops `LLKHF_INJECTED`/`LLMHF_INJECTED` and our `dwExtraInfo` tag before
    /// anything is queued (`platform-win`, «Injected-event loop prevention»).
    detector: Option<(Detector, Capture)>,
    plan: Option<TakeoverPlan>,
    /// Source-side autorepeat filter: the OS repeats a held key for us, and those repeats
    /// must not reach the wire (`docs/05-protocol.md`: the receiver repeats, not the source).
    repeats: RepeatFilter,
    /// The local clipboard: the notification window of `platform_win::clipboard` plus the
    /// change counter. `None` when the window could not be created, in which case this
    /// backend has no clipboard and says so.
    ///
    /// # Echo suppression (KVM-041)
    ///
    /// A set of the clipboard moves `GetClipboardSequenceNumber`, and the notification the
    /// OS delivers for that set is indistinguishable from a user's copy *except* by the
    /// counter. The committed value after `CloseClipboard` is remembered
    /// in `last_clipboard_write_sequence`, and every read that carries it is swallowed: exactly
    /// this node's write or an already observed notification, never someone else's new copy.
    /// Core separately tracks `(origin_node_id, origin_version)`; this is the same echo
    /// rule at the OS edge, where only the platform's signal exists.
    clipboard: Option<platform_win::clipboard::Clipboard>,
    /// `GetClipboardSequenceNumber` of the last observed item or our own write.
    last_clipboard_sequence: Option<u32>,
    /// Kept separately: an older in-flight read must not erase our write's echo receipt.
    last_clipboard_write_sequence: Option<u32>,
    clipboard_read: ClipboardRead,
    last_capture_report: Option<Instant>,
    last_capture_stats: CaptureStats,
    remote_hook_baseline: input_model::EdgeCounters,
    /// Captured events that arrived with no source-motion baseline (audit F11).
    ///
    /// `next_event` used to `?`-return on a missing baseline, which read exactly like "no
    /// event this tick": the source then forwarded no motion at all with nothing in the log.
    motion_without_baseline: u64,
}

impl Win {
    /// Builds the Windows backend and installs a lifetime observe hook for global actions.
    /// Ordinary local input is forwarded only after `begin_capture` arms a source baseline.
    pub fn new(
        ready: &Ready,
        emergency_hotkey: &str,
        plan: Option<TakeoverPlan>,
    ) -> Result<Self, String> {
        let emergency = parse_emergency_hotkey(emergency_hotkey);
        tracing::info!(
            vk = emergency.vk,
            ctrl = emergency.ctrl,
            alt = emergency.alt,
            shift = emergency.shift,
            "emergency combination armed in the capture hook"
        );
        // The listener is a message-only window on its own thread; a failure here costs the
        // clipboard and nothing else, so it is reported in the capability rather than
        // refused (ADR-008: the clipboard is a separate feature from the KVM).
        let clipboard = match platform_win::clipboard::Clipboard::listen() {
            Ok(clipboard) => Some(clipboard),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "the clipboard listener window could not be created: this session will not \
                     do the clipboard"
                );
                None
            }
        };
        let mut ready = ready.clone();
        ready.set_text_clipboard(clipboard.is_some());
        ready.set_image_clipboard(clipboard.is_some());
        Ok(Win {
            ready,
            capture: Some(
                Capture::start(CaptureConfig {
                    emergency,
                    ..CaptureConfig::default()
                })
                .map_err(|error| capture_error(&error))?,
            ),
            source_motion: None,
            source_monitors: Vec::new(),
            edge_pressure: false,
            pending_source_seed: false,
            injector: Injector::new(),
            emergency,
            cursor_veil: platform_win::veil::CursorVeil::new(true),
            edge_strip: platform_win::strip::EdgeStrip::new(true),
            edge_placement: None,
            detector: None,
            plan,
            repeats: RepeatFilter::new(),
            clipboard,
            last_clipboard_sequence: None,
            last_clipboard_write_sequence: None,
            clipboard_read: ClipboardRead::default(),
            last_capture_report: None,
            last_capture_stats: CaptureStats::default(),
            remote_hook_baseline: input_model::EdgeCounters::default(),
            motion_without_baseline: 0,
        })
    }

    pub fn ready(&self) -> Ready {
        self.ready.clone()
    }

    pub fn set_hotkeys(&mut self, bindings: &config::HotkeyBindings) -> Result<(), String> {
        let mut combinations = [None; config::HotkeyAction::ALL.len()];
        for (index, (_, text)) in bindings.iter().enumerate() {
            if !text.trim().is_empty() {
                combinations[index] = Some(compile_chord(text)?);
            }
        }
        let capture = self
            .capture
            .as_ref()
            .ok_or("Windows hotkey hook is unavailable")?;
        if !capture.set_hotkeys(platform_win::event::Hotkeys::new(combinations)) {
            return Err("Windows hotkey hook is unavailable".into());
        }
        // The emergency combination is already reported by `new` ("armed in the
        // capture hook"); the rest of the applied set is reported here, so the log
        // carries every action the capture hook now watches.
        let applied = bindings
            .iter()
            .filter(|(action, _)| !matches!(action, config::HotkeyAction::EmergencyRelease))
            .map(|(action, chord)| {
                if chord.trim().is_empty() {
                    format!("{}: disabled", action.as_str())
                } else {
                    format!("{}: {chord}", action.as_str())
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        tracing::info!(
            bindings = %applied,
            "non-emergency hotkeys applied to the capture hook"
        );
        Ok(())
    }

    pub fn set_effects(&mut self, edge_effects: bool, hide_cursor: bool) {
        self.edge_strip.set_enabled(edge_effects);
        self.cursor_veil.set_enabled(hide_cursor);
        if hide_cursor {
            if let Some(capture) = &self.capture {
                if capture.mode() == CaptureKind::Remote {
                    self.cursor_veil.engage(capture.cursor_probe());
                }
            }
        }
    }

    pub fn edge_fx(&mut self, display_id: &str, update: edgefx::Update) {
        let placement = if matches!(
            update,
            edgefx::Update::Left | edgefx::Update::Clear | edgefx::Update::Crossed(None)
        ) {
            self.edge_placement
        } else {
            platform_win::displays::enumerate()
                .ok()
                .and_then(|monitors| {
                    monitors
                        .iter()
                        .find(|monitor| {
                            monitor.id == display_id || monitor.device_name == display_id
                        })
                        .map(|monitor| platform_win::strip::Placement {
                            native: monitor.native,
                            scale: monitor.scale as f32,
                        })
                })
        };
        if let Some(placement) = placement {
            self.edge_placement = Some(placement);
            self.edge_strip.send(update, placement);
        }
    }

    /// Whether this backend's clipboard listener is up.
    pub fn clipboard_available(&self) -> bool {
        self.clipboard.is_some()
    }

    /// The next clipboard change the *user* made, if the listener queued one.
    ///
    /// Both the Win32 retry loop and image conversion run on a blocking worker. Only a
    /// finished worker is awaited here: even a busy clipboard cannot hold the session tick.
    /// Notifications during a read coalesce into one more read of the latest selection.
    pub async fn clipboard_change(
        &mut self,
    ) -> Result<Option<ClipboardChange>, clipboard::ClipboardError> {
        let Some(clipboard) = self.clipboard.as_ref() else {
            return Ok(None);
        };
        let current_sequence = clipboard.sequence();
        let notified = clipboard.wait(Duration::ZERO).is_some()
            && needs_clipboard_read(
                current_sequence,
                self.last_clipboard_sequence,
                self.last_clipboard_write_sequence,
            );
        let Some((started_sequence, task)) = self.clipboard_read.poll(
            notified,
            current_sequence,
            platform_win::clipboard::read_clipboard,
        ) else {
            return Ok(None);
        };
        let result = task.await;
        if matches!(&result, Err(_) | Ok(Err(_)))
            && !self
                .clipboard_read
                .accept_sequence(started_sequence, clipboard.sequence())
        {
            return Ok(None);
        }
        let snapshot = match result {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(platform_win::clipboard::ClipboardError::Content(error))) => {
                return Err(error);
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "the clipboard could not be read; ignoring the change");
                return Ok(None);
            }
            Err(_) => {
                tracing::warn!("the clipboard read task failed; ignoring the change");
                return Ok(None);
            }
        };
        if !self
            .clipboard_read
            .accept_sequence(snapshot.sequence, clipboard.sequence())
        {
            return Ok(None);
        }
        Ok(clipboard_snapshot_change(
            &mut self.last_clipboard_sequence,
            self.last_clipboard_write_sequence,
            snapshot,
        ))
    }

    /// Owns the local selection: `Some` puts text or an image on it, `None` empties it.
    ///
    /// The write is Win32 work with the same `OpenClipboard` retry loop as the read, so it
    /// runs on a blocking thread: the session's poll tick and its watchdog must not wait
    /// for another process's clipboard.
    pub fn begin_set_clipboard(
        &mut self,
        content: Option<clipboard::ClipboardContent>,
    ) -> Result<super::ClipboardApplyJob, String> {
        if self.clipboard.is_none() {
            return Err("CLIPBOARD_DISABLED: this session has no clipboard listener".to_owned());
        }
        Ok(Box::pin(async move {
            let sequence = tokio::task::spawn_blocking(move || {
                platform_win::clipboard::write_content_sequence(content.as_ref())
            })
            .await
            .map_err(|_| "CLIPBOARD_APPLY_FAILED: clipboard worker failed".to_owned())?
            .map_err(|error| format!("CLIPBOARD_APPLY_FAILED: clipboard was not taken: {error}"))?;
            Ok(super::ClipboardApplyReceipt::Win(sequence))
        }))
    }

    pub fn complete_clipboard_apply(&mut self, sequence: u32) {
        self.last_clipboard_sequence = Some(sequence);
        self.last_clipboard_write_sequence = Some(sequence);
    }

    pub fn physical_pressed(&self) -> Option<input_model::PressedState> {
        self.capture.as_ref()?.physical_pressed()
    }

    pub fn begin_capture(
        &mut self,
        kind: CaptureKind,
        capture_injected: bool,
    ) -> Result<(), String> {
        if kind == CaptureKind::Remote
            && self
                .capture
                .as_ref()
                .is_none_or(|capture| capture.mode() != CaptureKind::Remote)
        {
            self.remote_hook_baseline = self
                .capture
                .as_ref()
                .map(|capture| capture.stats().edges)
                .unwrap_or_default();
        }
        match &self.capture {
            Some(capture) => {
                if capture.mode() != kind {
                    self.repeats.clear();
                }
                capture.set_capture_injected(capture_injected);
                if !capture.try_set_mode(kind) {
                    return Err("physical input is held/unavailable or an emergency is pending; capture commit refused".to_owned());
                }
                // Idempotent re-arm (audit F11): the FSM asks for the `Remote` capture right
                // after the `Temporary` one, without a trip through `end_capture`, so this is
                // the branch a live transition takes. Skipping the seed here left `next_event`
                // with no accumulator and no baseline: the source silently forwarded no
                // relative motion and never sent the seed position.
                if needs_source_seed(&self.source_motion, &self.source_monitors) {
                    self.seed_source_motion()?;
                    tracing::warn!(
                        ?kind,
                        "a re-armed capture had no source-motion baseline; it was seeded"
                    );
                }
            }
            None => {
                let config = CaptureConfig {
                    mode: CaptureKind::Observe,
                    emergency: self.emergency,
                    capture_injected,
                    ..CaptureConfig::default()
                };
                let capture = Capture::start(config).map_err(|error| capture_error(&error))?;
                self.seed_source_motion()?;
                if !capture.try_set_mode(kind) {
                    return Err("physical input is held/unavailable or an emergency is pending; capture commit refused".to_owned());
                }
                self.capture = Some(capture);
            }
        }
        if kind == CaptureKind::Remote {
            if let Some(capture) = &self.capture {
                self.cursor_veil.engage(capture.cursor_probe());
            }
        } else {
            self.cursor_veil.release();
        }
        self.last_capture_stats = self
            .capture
            .as_ref()
            .map(Capture::stats)
            .unwrap_or_default();
        self.last_capture_report = Some(Instant::now());
        tracing::info!(
            ?kind,
            capture_injected,
            raw_input_ok = self.last_capture_stats.raw_input_ok,
            "Windows keyboard/mouse capture started"
        );
        Ok(())
    }

    pub fn end_capture(&mut self, release_injected: bool) -> Result<Released, String> {
        self.report_capture_stats(true);
        self.cursor_veil.release();
        // Keep the observe hook alive for global actions outside a lease.
        let capture_restored = self
            .capture
            .as_ref()
            .is_none_or(|capture| capture.set_mode(CaptureKind::Observe));
        self.source_motion = None;
        self.source_monitors.clear();
        self.pending_source_seed = false;
        self.last_capture_report = None;
        self.last_capture_stats = CaptureStats::default();
        // The keys held now are released locally; their ups never reach this filter, and a
        // stale pressed set would eat the next real press.
        self.repeats.clear();
        // Attempt synthetic release even if restoring local capture failed.
        let released = if release_injected {
            self.release_session()
        } else {
            Ok(Released::default())
        };
        if !capture_restored {
            return Err(match released {
                Ok(_) => "cannot restore local Windows capture".to_owned(),
                Err(error) => format!("cannot restore local Windows capture; {error}"),
            });
        }
        let released = released?;
        if let Some(capture) = &self.capture {
            capture.acknowledge_terminal();
        }
        Ok(released)
    }

    /// Stops watching for physical input: the lease that made it meaningful is over.
    fn disarm_detector(&mut self) {
        if let Some((detector, capture)) = self.detector.take() {
            tracing::info!(
                triggers = detector.triggers(),
                injected_seen = capture.stats().injected_seen,
                "receiver takeover detector disarmed"
            );
        }
    }

    /// Prepares injection — and arms the receiver-takeover detector.
    ///
    /// `PrepareInject` is the moment a lease makes this node the receiver
    /// (`docs/05-protocol.md`), which is exactly when «physical input on the receiver ends
    /// the lease» starts to mean something (rule 9). The detector is an observe-only
    /// capture: no suppression, no forwarding, one trigger.
    pub fn prepare_inject(&mut self) -> Result<(), String> {
        if let Some(capture) = &self.capture {
            capture.set_capture_injected(false);
        }
        if let Some(plan) = self.plan {
            if self.detector.is_none() {
                let config = CaptureConfig {
                    mode: CaptureKind::Observe,
                    emergency: self.emergency,
                    ..CaptureConfig::default()
                };
                match Capture::start(config) {
                    Ok(capture) => {
                        capture.set_hotkeys(platform_win::event::Hotkeys::default());
                        tracing::info!(
                            threshold_px = plan.threshold_px,
                            "receiver takeover detector armed (observe-only hooks)"
                        );
                        self.detector = Some((Detector::new(plan.threshold_px), capture));
                    }
                    Err(error) => {
                        // Not fatal: the lease still works, the user just keeps the local
                        // pointer until core or the emergency key ends it.
                        tracing::warn!(
                            %error,
                            "cannot arm the receiver takeover detector; a land on this \
                             machine will not end the lease"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn inject(&mut self, events: &[InputEvent]) -> Injected {
        let status = self.injector.inject(events);
        Injected {
            applied: status.applied,
            os_error: status
                .error
                .as_ref()
                .map(|error| error.to_string())
                .unwrap_or_default(),
            // `platform-win` reports the injected count but not the resulting
            // cursor position; the source keeps its own virtual position.
            actual: None,
        }
    }

    pub fn hook_edges(&self) -> Option<input_model::EdgeCounters> {
        self.capture
            .as_ref()
            .map(|capture| capture.stats().edges.since(self.remote_hook_baseline))
    }

    pub fn release_session(&mut self) -> Result<Released, String> {
        self.cursor_veil.release();
        // `ReleaseSession` ends the receiver side of a lease as surely as `EndCapture`.
        self.disarm_detector();
        let keys_before = self.injector.ledger().key_count();
        let buttons_before = self.injector.ledger().button_count();
        let status = self.injector.release_all();
        // The native ledger retains every unapplied release for a later attempt.
        complete_release(
            status,
            keys_before,
            buttons_before,
            self.injector.ledger().key_count(),
            self.injector.ledger().button_count(),
        )
    }

    pub fn release_keys(
        &mut self,
        keys: &[HidKey],
        buttons: &[MouseButton],
    ) -> Result<Released, String> {
        let mut events = Vec::with_capacity(keys.len() + buttons.len());
        events.extend(keys.iter().map(|key| InputEvent::Key {
            key: *key,
            state: input_model::KeyState::Up,
        }));
        events.extend(buttons.iter().map(|button| InputEvent::Button {
            button: *button,
            state: input_model::KeyState::Up,
        }));
        let status = self.injector.inject(&events);
        if !status.is_complete() || status.error.is_some() || status.applied != events.len() {
            return Err("native recovery release was not fully applied".to_owned());
        }
        let (keys, buttons) = status.confirmed_release_counts(keys.len(), buttons.len());
        Ok(Released {
            keys: keys as u32,
            buttons: buttons as u32,
        })
    }

    /// Win32 monitors in logical (DIP) coordinates (KVM-040).
    ///
    /// A failure is reported as an empty set so core can fall back to the
    /// `[[topology.displays]]` snapshot.
    ///
    /// `EnumDisplayMonitors` is a synchronous GDI enumeration — on a loaded machine it
    /// takes long enough to matter, and the session answers `QueryDisplays` on the same
    /// task the heartbeat `Pong` rides, so the enumeration runs on a blocking thread.
    /// The call is per-desktop and every thread of this process shares one desktop, so
    /// the result is the same off the runtime thread.
    pub async fn displays(&mut self) -> Vec<crate::displays::RawDisplay> {
        let enumerated = match tokio::task::spawn_blocking(platform_win::displays::enumerate).await
        {
            Ok(Ok(monitors)) => monitors,
            Ok(Err(error)) => {
                tracing::warn!(%error, "cannot enumerate Win32 monitors");
                return Vec::new();
            }
            Err(error) => {
                tracing::warn!(%error, "the monitor enumeration task failed");
                return Vec::new();
            }
        };
        enumerated
            .into_iter()
            .map(|monitor| crate::displays::RawDisplay {
                id: monitor.id,
                name: monitor.device_name,
                logical: monitor.logical,
                native: Some(monitor.native),
                scale: monitor.scale,
                primary: monitor.primary,
                physical_size: monitor.physical_size,
                physical_size_source: monitor.physical_size_source,
            })
            .collect()
    }

    pub(super) fn try_source_event(&mut self) -> Option<Event> {
        if self.pending_source_seed {
            self.pending_source_seed = false;
            if let Some(event) = self
                .source_motion
                .as_ref()
                .and_then(SourceMotion::seed_event)
            {
                return Some(Event::Input(event));
            }
        }
        if let Some(capture) = &self.capture {
            let mode = capture.mode();
            // One drain, repeats skipped (batch-3 audit F13): returning as soon as one repeat
            // was seen made the session's `select!` call this again immediately, so a held key
            // — which the OS repeats at its own rate — spun the poll loop at full CPU instead
            // of its tick.
            if let Some(event) = drain_capture(
                || next_source_capture(mode, self.source_motion.is_some(), || capture.try_recv()),
                &mut self.repeats,
            ) {
                let Event::Input(event) = event else {
                    return Some(event);
                };
                if self.source_motion.is_none() {
                    // No accumulator and no baseline: the event cannot be normalised, so it is
                    // dropped *visibly* (audit F11) instead of returning a bare `None`, which
                    // was indistinguishable from "no event this tick".
                    self.note_motion_without_baseline();
                    return None;
                }
                let motion = self.source_motion.as_mut().expect("checked just above");
                if let InputEvent::PointerAbsolute(native) = event {
                    if let Some(monitor) = monitor_at(&self.source_monitors, native) {
                        motion.scale = monitor.scale;
                        if self.edge_pressure && mode == CaptureKind::Observe {
                            motion.observe_rim(native, monitor.native);
                        }
                    } else {
                        motion.rim = (0, 0);
                    }
                } else if let InputEvent::PointerRelative { dx, dy } = event {
                    if self.edge_pressure && mode == CaptureKind::Observe {
                        return motion.pressure(dx, dy);
                    }
                }
                return motion.normalize(mode, event).map(Event::Input);
            }
        }
        None
    }

    pub async fn next_event(&mut self) -> Option<Event> {
        self.report_capture_stats(false);
        if let Some(event) = self.try_source_event() {
            return Some(event);
        }
        if let Some((detector, capture)) = &mut self.detector {
            match capture.try_recv() {
                // Physical input on the receiver: the detector decides whether this one
                // crossed the threshold. Its events are never forwarded — this node is
                // injecting here, not capturing for someone else.
                Some(CaptureEvent::Input(event)) => {
                    if let Some(trigger) = detector.observe(&event) {
                        tracing::warn!(
                            reason = trigger.reason(),
                            distance_px = ?distance_of(trigger),
                            "physical input on the receiver; ending the lease"
                        );
                        return Some(Event::LocalTakeover {
                            reason: trigger.reason(),
                            distance_px: distance_of(trigger),
                        });
                    }
                }
                // The emergency combination works on a receiver too (rule 4): this capture
                // is the only place it can be seen while the source capture is not running.
                Some(CaptureEvent::Emergency) => return Some(Event::Emergency),
                Some(CaptureEvent::HotkeyPressed(action, issued_at)) => {
                    return Some(super::hotkey_event(action, issued_at))
                }
                Some(CaptureEvent::QueueOverflow) => return Some(Event::QueueOverflow),
                None => {}
            }
        }
        tokio::time::sleep(POLL_TICK).await;
        None
    }

    /// The detector's own view of injected events, for the KVM-035 test.
    #[cfg(test)]
    fn injected_seen(&self) -> u64 {
        self.detector
            .as_ref()
            .map(|(_, capture)| capture.stats().injected_seen)
            .unwrap_or(0)
    }
    /// Emit changed hook counters at most once a second, including the effective
    /// capture mode and injected-event opt-in. This makes a silent hook/filter/mapping
    /// failure distinguishable from an idle source without logging every key event.
    fn report_capture_stats(&mut self, force: bool) {
        let Some(capture) = self.capture.as_ref() else {
            return;
        };
        let now = Instant::now();
        if !force
            && self
                .last_capture_report
                .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return;
        }
        let stats = capture.stats();
        let previous = self.last_capture_stats;
        if stats != previous {
            tracing::info!(
                mode = ?stats.mode,
                capture_injected = stats.capture_injected,
                hook_calls = stats.hook_calls.saturating_sub(previous.hook_calls),
                keyboard_events = stats
                    .keyboard_hook_events
                    .saturating_sub(previous.keyboard_hook_events),
                injected = stats
                    .keyboard_injected_seen
                    .saturating_sub(previous.keyboard_injected_seen),
                filtered = stats.keyboard_filtered.saturating_sub(previous.keyboard_filtered),
                mapped = stats.keyboard_mapped.saturating_sub(previous.keyboard_mapped),
                mouse_hook_moves = stats
                    .hook_mouse_moves
                    .saturating_sub(previous.hook_mouse_moves),
                raw_mouse_moves = stats
                    .raw_mouse_moves
                    .saturating_sub(previous.raw_mouse_moves),
                raw_absolute = stats.raw_absolute.saturating_sub(previous.raw_absolute),
                raw_synth_suppressed = stats
                    .raw_synth_suppressed
                    .saturating_sub(previous.raw_synth_suppressed),
                recenter_count = stats.recenters.saturating_sub(previous.recenters),
                unmapped = stats.unmapped_keys.saturating_sub(previous.unmapped_keys),
                suppressed = stats
                    .keyboard_suppressed
                    .saturating_sub(previous.keyboard_suppressed),
                pushes = stats.captured.saturating_sub(previous.captured),
                dropped = stats.dropped.saturating_sub(previous.dropped),
                "Windows capture hook counters"
            );
        }
        self.last_capture_report = Some(now);
        self.last_capture_stats = stats;
    }
}

/// Lifetime hotkey observation and an armed local source both use Observe mode.
fn next_source_capture(
    mode: CaptureKind,
    source_armed: bool,
    mut next: impl FnMut() -> Option<CaptureEvent>,
) -> Option<CaptureEvent> {
    loop {
        let event = next()?;
        if mode == CaptureKind::Observe && !source_armed && matches!(event, CaptureEvent::Input(_))
        {
            continue;
        }
        return Some(event);
    }
}

/// The next captured event, skipping the OS autorepeats (batch-3 audit, F13).
///
/// `next` is the capture queue's non-blocking read. A repeat does **not** end the call: the
/// session's `select!` calls `next_event` again the moment it returns, so returning on a repeat
/// spun the poll loop at full CPU for as long as a key was held (the OS repeats it at its own
/// rate, and every repeat was dropped here). The drain runs until it has a real event or the
/// queue is empty — then the caller reaches its tick's sleep.
///
/// `platform_says_repeat` is false: Windows has no per-event repeat flag, so the pressed set in
/// [`RepeatFilter`] is the whole detection rule.
fn drain_capture(
    mut next: impl FnMut() -> Option<CaptureEvent>,
    repeats: &mut RepeatFilter,
) -> Option<Event> {
    loop {
        match next()? {
            CaptureEvent::Input(event) => {
                if repeats.is_repeat(&event, false) {
                    continue;
                }
                return Some(Event::Input(event));
            }
            CaptureEvent::Emergency => return Some(Event::Emergency),
            CaptureEvent::HotkeyPressed(action, issued_at) => {
                return Some(super::hotkey_event(action, issued_at))
            }
            CaptureEvent::QueueOverflow => return Some(Event::QueueOverflow),
        }
    }
}

/// The source-motion state and monitors a capture needs, from the current cursor.
///
/// Seeded on **both** `begin_capture` branches (audit F11) so a re-armed capture always has
/// the accumulator the deltas are integrated into and the baseline `pending_source_seed`
/// sends.
impl Win {
    fn seed_source_motion(&mut self) -> Result<(), String> {
        let monitors = platform_win::displays::enumerate()
            .map_err(|error| format!("cannot seed source motion: {error}"))?;
        let native = Capture::cursor_position()
            .map_err(|error| format!("cannot seed source motion: {error}"))?;
        let scale = monitor_at(&monitors, native)
            .ok_or_else(|| {
                "cannot seed source motion: cursor is outside known monitors".to_owned()
            })?
            .scale;
        self.source_motion = Some(SourceMotion::new(
            Some(input_model::Position::new(
                native.x / scale,
                native.y / scale,
            )),
            scale,
        ));
        self.source_monitors = monitors;
        // Core needs a baseline before the first delta, including manual capture that had no
        // preceding Observe motion.
        self.pending_source_seed = true;
        Ok(())
    }

    /// Counts a captured event that arrived with no baseline, so a silent no-motion capture
    /// is visible in the log instead of looking like an idle one (audit F11).
    fn note_motion_without_baseline(&mut self) {
        self.motion_without_baseline = self.motion_without_baseline.saturating_add(1);
        if self.motion_without_baseline == 1 || self.motion_without_baseline.is_multiple_of(100) {
            tracing::warn!(
                count = self.motion_without_baseline,
                "a captured event arrived with no source-motion baseline; it was dropped"
            );
        }
    }
}

/// Whether a capture still needs its source-motion baseline (audit F11).
fn needs_source_seed(
    motion: &Option<SourceMotion>,
    monitors: &[platform_win::displays::Monitor],
) -> bool {
    motion.is_none() || monitors.is_empty()
}

fn monitor_at(
    monitors: &[platform_win::displays::Monitor],
    point: input_model::Position,
) -> Option<&platform_win::displays::Monitor> {
    monitors.iter().find(|monitor| {
        let [x, y, width, height] = monitor.native.map(f64::from);
        point.x >= x && point.x < x + width && point.y >= y && point.y < y + height
    })
}

fn capture_error(error: &CaptureError) -> String {
    format!("{error}")
}

/// The distance of a motion trigger, for the log and the event.
fn distance_of(trigger: crate::takeover::Trigger) -> Option<f64> {
    match trigger {
        crate::takeover::Trigger::Motion { distance_px } => Some(distance_px),
        crate::takeover::Trigger::Key | crate::takeover::Trigger::Button => None,
    }
}

fn compile_chord(text: &str) -> Result<EmergencyCombo, String> {
    let chord = config::Hotkey::parse(text).map_err(|error| error.to_string())?;
    let vk = virtual_key(&chord.key().to_ascii_lowercase())
        .ok_or_else(|| format!("unsupported Windows hotkey key: {}", chord.key()))?;
    Ok(EmergencyCombo {
        vk,
        ctrl: chord.has(config::Modifier::Ctrl),
        alt: chord.has(config::Modifier::Alt),
        shift: chord.has(config::Modifier::Shift),
        super_key: chord.has(config::Modifier::Super),
    })
}

/// The autonomous release must exist even before the full action table arrives.
fn parse_emergency_hotkey(text: &str) -> EmergencyCombo {
    compile_chord(text).unwrap_or_default()
}

/// Virtual-key codes for the keys the emergency combination can name.
fn virtual_key(name: &str) -> Option<u16> {
    if let Some(rest) = name.strip_prefix('f') {
        if let Ok(index) = rest.parse::<u16>() {
            if (1..=24).contains(&index) {
                // VK_F1 = 0x70.
                return Some(0x70 + index - 1);
            }
        }
    }
    if name.len() == 1 {
        let ch = name.chars().next()?;
        if ch.is_ascii_alphabetic() {
            return Some(u16::from(ch.to_ascii_uppercase() as u8));
        }
        if ch.is_ascii_digit() {
            return Some(u16::from(ch as u8));
        }
    }
    match name {
        "escape" | "esc" => Some(0x1B),
        "space" => Some(0x20),
        "tab" => Some(0x09),
        "enter" | "return" => Some(0x0D),
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" => Some(0x21),
        "pagedown" => Some(0x22),
        "insert" => Some(0x2D),
        "delete" => Some(0x2E),
        "backspace" => Some(0x08),
        _ => None,
    }
}

const _: () = {
    // Documents the tick reuse: the Windows backend never blocks longer than one
    // poll tick, which is what keeps the session loop a single `select!`.
    assert!(POLL_TICK.as_millis() <= Duration::from_millis(10).as_millis());
};

/// Notifications can queue for the same OS item; equality (not ordering) also handles wrap.
fn new_clipboard_sequence(last: &mut Option<u32>, sequence: u32) -> bool {
    last.replace(sequence) != Some(sequence)
}

fn needs_clipboard_read(sequence: u32, observed: Option<u32>, written: Option<u32>) -> bool {
    observed != Some(sequence) && written != Some(sequence)
}

type ClipboardReadResult =
    Result<platform_win::clipboard::Snapshot, platform_win::clipboard::ClipboardError>;
type ClipboardReadTask = tokio::task::JoinHandle<ClipboardReadResult>;

#[derive(Default)]
struct ClipboardRead {
    task: Option<(u32, ClipboardReadTask)>,
    dirty: bool,
}

impl ClipboardRead {
    /// Takes only finished work; the worker owns no backend or session state.
    fn poll(
        &mut self,
        notified: bool,
        sequence: u32,
        read: impl FnOnce() -> ClipboardReadResult + Send + 'static,
    ) -> Option<(u32, ClipboardReadTask)> {
        self.dirty |= notified;
        let finished = if self
            .task
            .as_ref()
            .is_some_and(|(_, task)| task.is_finished())
        {
            self.task.take()
        } else {
            None
        };
        if self.task.is_none() && self.dirty {
            self.dirty = false;
            self.task = Some((sequence, tokio::task::spawn_blocking(read)));
        }
        finished
    }

    fn accept_sequence(&mut self, completed: u32, current: u32) -> bool {
        if completed != current {
            // Image conversion may outlive another local copy or our own apply.
            self.dirty = true;
            return false;
        }
        true
    }
}

impl Drop for ClipboardRead {
    fn drop(&mut self) {
        if let Some((_, task)) = &self.task {
            // Running blocking work finishes independently; queued work can be cancelled.
            task.abort();
        }
    }
}

fn clipboard_snapshot_change(
    last: &mut Option<u32>,
    written: Option<u32>,
    snapshot: platform_win::clipboard::Snapshot,
) -> Option<ClipboardChange> {
    if !new_clipboard_sequence(last, snapshot.sequence) || written == Some(snapshot.sequence) {
        tracing::debug!(
            sequence = snapshot.sequence,
            "swallowing an already observed clipboard sequence"
        );
        return None;
    }
    let content = match snapshot.content {
        Some(content) => content,
        // A secret image was deliberately not read. Report only its markers so core
        // rejects the change and clears carry rather than retaining the previous copy.
        None if !snapshot.markers.is_empty() => clipboard::ClipboardContent::Text(String::new()),
        None => return None,
    };
    tracing::info!(
        sequence = snapshot.sequence,
        bytes = content.as_bytes().len(),
        markers = snapshot.markers.len(),
        "local clipboard change"
    );
    Some(ClipboardChange {
        content,
        markers: snapshot.markers,
    })
}

fn complete_release(
    status: platform_win::inject::InjectStatus,
    keys_before: usize,
    buttons_before: usize,
    keys_after: usize,
    buttons_after: usize,
) -> Result<Released, String> {
    let requested = keys_before + buttons_before;
    if !status.is_complete()
        || status.error.is_some()
        || status.requested != requested
        || status.applied != requested
        || status.accepted_records != status.total_records
        || keys_after != 0
        || buttons_after != 0
    {
        return Err(format!(
            "native Windows session release incomplete: {status}"
        ));
    }
    Ok(Released {
        keys: keys_before as u32,
        buttons: buttons_before as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_release_requires_native_completion_and_empty_ledger() {
        use platform_win::inject::{InjectError, InjectErrorKind, InjectStatus};
        let complete = InjectStatus {
            requested: 2,
            applied: 2,
            not_injected: Vec::new(),
            accepted_records: 2,
            total_records: 2,
            error: None,
        };
        let released = complete_release(complete.clone(), 1, 1, 0, 0).unwrap();
        assert_eq!((released.keys, released.buttons), (1, 1));
        assert!(complete_release(complete.clone(), 1, 1, 1, 0).is_err());
        assert!(complete_release(complete.clone(), 1, 1, 0, 1).is_err());
        let mutations: [fn(&mut InjectStatus); 5] = [
            |status: &mut InjectStatus| status.applied = 1,
            |status: &mut InjectStatus| status.requested = 1,
            |status: &mut InjectStatus| status.accepted_records = 1,
            |status: &mut InjectStatus| {
                status.not_injected.push(InputEvent::Key {
                    key: HidKey::keyboard(0x04),
                    state: input_model::KeyState::Up,
                });
            },
            |status: &mut InjectStatus| {
                status.error = Some(InjectError {
                    kind: InjectErrorKind::AccessDenied,
                    win32: 5,
                    detail: "release refused".to_owned(),
                });
            },
        ];
        for mutate in mutations {
            let mut status = complete.clone();
            mutate(&mut status);
            assert!(complete_release(status, 1, 1, 0, 0).is_err());
        }
    }

    fn snapshot(
        sequence: u32,
        content: Option<clipboard::ClipboardContent>,
        markers: Vec<clipboard::Marker>,
    ) -> platform_win::clipboard::Snapshot {
        platform_win::clipboard::Snapshot {
            content,
            markers,
            sequence,
        }
    }

    #[test]
    fn clipboard_snapshots_preserve_neutral_content_and_secret_markers() {
        let mut last = None;
        for content in [
            clipboard::ClipboardContent::Text("local text".to_owned()),
            clipboard::ClipboardContent::Image {
                png: b"\x89PNG\r\n\x1a\nlocal image".to_vec(),
            },
        ] {
            let sequence = last.unwrap_or(0) + 1;
            let markers = vec![clipboard::Marker::KdeSecret];
            let change = clipboard_snapshot_change(
                &mut last,
                None,
                snapshot(sequence, Some(content.clone()), markers.clone()),
            )
            .expect("supported content");
            assert_eq!(change.content, content);
            assert_eq!(change.markers, markers);
        }
        let change = clipboard_snapshot_change(
            &mut last,
            None,
            snapshot(3, None, vec![clipboard::Marker::KdeSecret]),
        )
        .expect("a secret image must invalidate the previous carry");
        assert_eq!(
            change.content,
            clipboard::ClipboardContent::Text(String::new())
        );
        assert_eq!(change.markers, vec![clipboard::Marker::KdeSecret]);
        assert!(
            clipboard_snapshot_change(&mut last, None, snapshot(4, None, Vec::new())).is_none()
        );
    }

    #[test]
    fn completed_read_uses_the_latest_apply_receipt_for_echo_suppression() {
        let applied = clipboard::ClipboardContent::Image {
            png: b"\x89PNG\r\n\x1a\napplied image".to_vec(),
        };
        // The apply receipt may arrive while this read is still on its worker.
        let mut last = Some(3551);
        let written = Some(3551);
        assert!(clipboard_snapshot_change(
            &mut last,
            written,
            snapshot(3551, Some(applied.clone()), Vec::new()),
        )
        .is_none());
        // An older in-flight read is discarded before it can report stale content.
        let mut read = ClipboardRead::default();
        assert!(!read.accept_sequence(3550, 3551));
        assert!(
            read.dirty,
            "the latest clipboard sequence needs another read"
        );
        assert_eq!(last, Some(3551));
        assert!(clipboard_snapshot_change(
            &mut last,
            written,
            snapshot(3551, Some(applied), Vec::new()),
        )
        .is_none());
        assert!(clipboard_snapshot_change(
            &mut last,
            written,
            snapshot(
                3552,
                Some(clipboard::ClipboardContent::Text("new copy".to_owned())),
                Vec::new(),
            ),
        )
        .is_some());
    }

    #[test]
    fn own_and_duplicate_notifications_do_not_copy_image_payloads() {
        assert!(!needs_clipboard_read(7, Some(7), None));
        assert!(!needs_clipboard_read(8, Some(7), Some(8)));
        assert!(needs_clipboard_read(9, Some(7), Some(8)));
        assert!(needs_clipboard_read(0, Some(u32::MAX), Some(u32::MAX)));
    }

    #[test]
    fn stale_clipboard_read_queues_latest_without_sequence_order_assumptions() {
        let mut read = ClipboardRead::default();
        assert!(!read.accept_sequence(u32::MAX, 0));
        assert!(read.dirty);
        // Accepting a current result must not clear a coalesced reread.
        assert!(read.accept_sequence(0, 0));
        assert!(read.dirty);
        let mut idle = ClipboardRead::default();
        assert!(idle.accept_sequence(42, 42));
        assert!(!idle.dirty);
    }

    async fn wait_for_read(read: &ClipboardRead) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !read.task.as_ref().expect("pending worker").1.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fake clipboard worker finishes");
    }

    #[tokio::test]
    async fn clipboard_read_never_waits_and_coalesces_changes_during_work() {
        let mut read = ClipboardRead::default();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        assert!(read
            .poll(true, 1, move || {
                started_tx.send(()).expect("test observes start");
                release_rx.recv().expect("test releases worker");
                Ok(snapshot(1, None, Vec::new()))
            })
            .is_none());
        started_rx.await.expect("worker started off the session");
        for _ in 0..3 {
            assert!(read
                .poll(true, 2, || panic!("a read is already active"))
                .is_none());
        }
        release_tx.send(()).expect("release fake read");
        wait_for_read(&read).await;
        let first = read
            .poll(false, 2, || Ok(snapshot(2, None, Vec::new())))
            .expect("finished first worker");
        assert_eq!(first.1.await.unwrap().unwrap().sequence, 1);
        assert!(!read.dirty, "notifications coalesce into one more read");
        wait_for_read(&read).await;
        let second = read
            .poll(false, 2, || panic!("no notification requires another read"))
            .expect("latest selection is read even without another notification");
        assert_eq!(second.1.await.unwrap().unwrap().sequence, 2);
        assert!(read.task.is_none());
        assert!(read
            .poll(false, 2, || panic!("idle polling must not read"))
            .is_none());
    }

    #[tokio::test]
    async fn failed_clipboard_read_keeps_notifications_for_the_latest_item() {
        let mut read = ClipboardRead::default();
        assert!(read
            .poll(true, 1, || {
                Err(platform_win::clipboard::ClipboardError::Content(
                    clipboard::ClipboardError::Invalid,
                ))
            })
            .is_none());
        wait_for_read(&read).await;
        let failed = read
            .poll(true, 2, || Ok(snapshot(2, None, Vec::new())))
            .expect("finished failed worker");
        assert!(matches!(
            failed.1.await.unwrap(),
            Err(platform_win::clipboard::ClipboardError::Content(
                clipboard::ClipboardError::Invalid
            ))
        ));
        wait_for_read(&read).await;
        let latest = read
            .poll(false, 2, || panic!("the follow-up read already ran"))
            .expect("follow-up worker");
        assert_eq!(latest.1.await.unwrap().unwrap().sequence, 2);
    }

    #[tokio::test]
    async fn obsolete_read_errors_cannot_invalidate_a_newer_selection() {
        let mut read = ClipboardRead::default();
        read.poll(true, 1, || {
            Err(platform_win::clipboard::ClipboardError::Content(
                clipboard::ClipboardError::TooLarge,
            ))
        });
        wait_for_read(&read).await;
        let (started, task) = read
            .poll(false, 2, || panic!("no newer request yet"))
            .expect("old error completed");
        assert!(task.await.unwrap().is_err());
        assert!(!read.accept_sequence(started, 2));
        assert!(read.dirty, "the current selection still needs reading");
    }

    #[test]
    fn raw_intent_is_only_outward_and_never_moves_the_observed_cursor() {
        let mut m = SourceMotion::new(Some(input_model::Position::new(-0.5, 50.0)), 2.0);
        let seed = m.seed_event();
        m.observe_rim(
            input_model::Position::new(-1., 100.),
            [-1920, 0, 1920, 1080],
        );
        assert_eq!(
            m.pressure(8, -4),
            Some(Event::EdgePressure { dx: 4., dy: -2. })
        );
        assert_eq!(m.pressure(0, 20), None);
        assert_eq!(m.pressure(-1, 0), None);
        m.observe_rim(
            input_model::Position::new(-8., 100.),
            [-1920, 0, 1920, 1080],
        );
        assert_eq!(m.pressure(40, 0), None);
        assert_eq!(m.seed_event(), seed);
    }

    #[test]
    fn armed_observe_keeps_pointer_motion_across_every_drain() {
        let mut repeats = RepeatFilter::new();
        for interval in 0..8 {
            let point = input_model::Position::new(100.0 + f64::from(interval), 200.0);
            let mut queue = std::collections::VecDeque::from([CaptureEvent::Input(
                InputEvent::PointerAbsolute(point),
            )]);
            let event = drain_capture(
                || next_source_capture(CaptureKind::Observe, true, || queue.pop_front()),
                &mut repeats,
            );
            assert!(
                matches!(event, Some(Event::Input(InputEvent::PointerAbsolute(actual))) if actual == point),
                "armed Observe lost pointer motion at flush interval {interval}"
            );
        }
    }

    #[test]
    fn lifetime_observe_discards_input_but_preserves_hotkeys() {
        let mut queue = std::collections::VecDeque::from([
            CaptureEvent::Input(InputEvent::PointerAbsolute(input_model::Position::new(
                1.0, 2.0,
            ))),
            CaptureEvent::HotkeyPressed(1, Instant::now()),
        ]);
        assert!(matches!(
            next_source_capture(CaptureKind::Observe, false, || queue.pop_front()),
            Some(CaptureEvent::HotkeyPressed(1, _))
        ));
        assert!(queue.is_empty());
    }

    #[test]
    fn clipboard_notifications_are_deduplicated_without_swallowing_new_copies() {
        let mut last = None;
        assert!(new_clipboard_sequence(&mut last, 3550));
        assert!(!new_clipboard_sequence(&mut last, 3550));
        assert!(!new_clipboard_sequence(&mut last, 3550));
        // The set path remembers its own sequence before any queued notifications arrive.
        last = Some(3551);
        assert!(!new_clipboard_sequence(&mut last, 3551));
        assert!(!new_clipboard_sequence(&mut last, 3551));
        assert!(new_clipboard_sequence(&mut last, 3552));
        assert!(new_clipboard_sequence(&mut last, u32::MAX));
        assert!(new_clipboard_sequence(&mut last, 0));
    }

    #[test]
    fn the_default_hotkey_maps_to_ctrl_alt_shift_f12() {
        let combo = parse_emergency_hotkey("Ctrl+Alt+Shift+F12");
        assert_eq!(
            combo,
            EmergencyCombo {
                vk: 0x7B,
                ctrl: true,
                alt: true,
                shift: true,
                super_key: false,
            }
        );
    }

    #[test]
    fn other_keys_and_case_are_understood() {
        assert_eq!(parse_emergency_hotkey("ctrl+shift+a").vk, 0x41);
        assert!(parse_emergency_hotkey("Ctrl+Alt+Shift+F1").vk == 0x70);
    }

    #[test]
    fn an_unknown_part_keeps_the_safe_default() {
        let combo = parse_emergency_hotkey("Ctrl+Alt+Shift+Hyper");
        assert_eq!(combo, EmergencyCombo::default());
    }

    /// Does Windows repeat a *held injected* key? (KVM-036 decides the receiver engine on it.)
    ///
    /// `docs/03-architecture.md`: «на X11 и Windows он останавливает собственный repeat engine»,
    /// which assumes the OS repeats a held `SendInput` key. This test answers that with a
    /// measurement instead of an assumption: an observe-only capture with
    /// `capture_injected` on (the one place that flag is legitimate — it is not the agent's
    /// capture path) counts the key-downs the OS itself produces for one injected `F24`
    /// held down for 1.5 s. `F24` types nothing anywhere.
    #[tokio::test]
    #[ignore = "needs an interactive Windows desktop; holds F24 down for 1.5 s"]
    async fn an_injected_key_does_or_does_not_autorepeat() {
        let config = CaptureConfig {
            mode: CaptureKind::Observe,
            capture_injected: true,
            ..CaptureConfig::default()
        };
        let capture = Capture::start(config).expect("a capture");
        let mut injector = Injector::new();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let f24 = HidKey::keyboard(0x04); // 'a': a key the injector and the hook both map
        let status = injector.inject(&[InputEvent::Key {
            key: f24,
            state: input_model::KeyState::Down,
        }]);
        println!("inject status: {status:?}");
        let deadline = std::time::Instant::now() + Duration::from_millis(1000);
        let mut downs = 0u32;
        while std::time::Instant::now() < deadline {
            if let Some(CaptureEvent::Input(InputEvent::Key {
                key,
                state: input_model::KeyState::Down,
            })) = capture.try_recv()
            {
                if key == f24 {
                    downs += 1;
                }
            } else {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        injector.inject(&[InputEvent::Key {
            key: f24,
            state: input_model::KeyState::Up,
        }]);
        println!("F24 downs the OS produced for one injected down: {downs}");
        println!("stats: {:?}", capture.stats());
        drop(capture);
        assert!(downs >= 1, "even the injected down itself must be seen");
    }

    /// Batch-3 audit (F13): a queued run of OS autorepeats must not end the drain.
    ///
    /// Every repeat used to be one `next_event` call, and the session's `select!` called it
    /// again at once, so a held key spun the poll loop. One call now consumes the whole run and
    /// returns the first event that is not a repeat.
    #[test]
    fn a_run_of_os_repeats_is_drained_in_one_call() {
        let down = || {
            CaptureEvent::Input(InputEvent::Key {
                key: HidKey::keyboard(0x04),
                state: input_model::KeyState::Down,
            })
        };
        let up = CaptureEvent::Input(InputEvent::Key {
            key: HidKey::keyboard(0x04),
            state: input_model::KeyState::Up,
        });
        let mut repeats = RepeatFilter::new();
        // The press itself is a real event (its own call); it is what puts the key in the
        // pressed set, which is the whole repeat-detection rule on Windows.
        let mut press: std::collections::VecDeque<CaptureEvent> = vec![down()].into();
        assert!(matches!(
            drain_capture(|| press.pop_front(), &mut repeats),
            Some(Event::Input(_))
        ));
        // Then the OS repeats the key, and the up that ends the hold.
        let mut queue: std::collections::VecDeque<CaptureEvent> = vec![down(), down(), up].into();
        let mut reads = 0usize;
        let drained = drain_capture(
            || {
                reads += 1;
                queue.pop_front()
            },
            &mut repeats,
        );
        assert_eq!(
            reads, 3,
            "one call drained the two repeats and the key-up that followed them"
        );
        assert!(
            matches!(
                drained,
                Some(Event::Input(InputEvent::Key {
                    state: input_model::KeyState::Up,
                    ..
                }))
            ),
            "the first non-repeat event is the one that is returned"
        );
        assert!(queue.is_empty(), "nothing is left behind for the next call");

        // A queue of nothing but repeats drains to `None` in one call, so the caller reaches
        // its sleep instead of spinning on the same repeats (the up above cleared the pressed
        // set, so this case seeds its own press).
        let mut pressed = RepeatFilter::new();
        let mut seed: std::collections::VecDeque<CaptureEvent> = vec![down()].into();
        assert!(drain_capture(|| seed.pop_front(), &mut pressed).is_some());
        let mut only_repeats: std::collections::VecDeque<CaptureEvent> =
            vec![down(), down()].into();
        assert!(
            drain_capture(|| only_repeats.pop_front(), &mut pressed).is_none(),
            "repeats alone yield no event"
        );
        assert!(
            only_repeats.is_empty(),
            "and they are consumed, not re-read"
        );
    }

    /// Audit F11: a capture that is re-armed on the `Some(capture)` branch has to get its
    /// source-motion baseline back, and an event that still arrives without one is counted
    /// rather than dropped in silence.
    ///
    /// The FSM asks for the `Remote` capture right after the `Temporary` one, so that branch
    /// is the one a live transition takes; leaving `source_motion` unset there meant the
    /// source forwarded no motion and sent no seed position, with nothing in the log.
    #[test]
    fn a_rearmed_capture_needs_and_reports_its_baseline() {
        let ready = Ready {
            capabilities: Vec::new(),
            platform: "platform-win".to_owned(),
            session_kind: "windows".to_owned(),
            backend: ::protocol::ipc::BackendInfo::default(),
        };
        let mut win = Win::new(&ready, "Ctrl+Alt+Shift+F12", None).expect("backend");
        assert!(
            win.source_motion.is_none(),
            "nothing is seeded before the first capture"
        );
        assert!(
            needs_source_seed(&win.source_motion, &win.source_monitors),
            "an existing capture with no baseline must be re-seeded"
        );
        let monitor = platform_win::displays::Monitor {
            id: "\\.\\DISPLAY1".to_owned(),
            device_name: "\\.\\DISPLAY1".to_owned(),
            logical: [0.0, 0.0, 1920.0, 1080.0],
            native: [0, 0, 1920, 1080],
            scale: 1.0,
            primary: true,
            physical_size: None,
            physical_size_source: String::new(),
        };
        let seeded = Some(SourceMotion::new(
            Some(input_model::Position::new(10.0, 20.0)),
            1.0,
        ));
        assert!(
            !needs_source_seed(&seeded, std::slice::from_ref(&monitor)),
            "a seeded capture is left alone"
        );
        assert!(
            needs_source_seed(&seeded, &[]),
            "a capture without monitors has no scale to integrate with"
        );
        // The silent `?`-return became a count: a capture that loses its baseline says so.
        assert_eq!(win.motion_without_baseline, 0);
        win.note_motion_without_baseline();
        assert_eq!(
            win.motion_without_baseline, 1,
            "the dropped event is counted"
        );
    }

    #[tokio::test]
    #[ignore = "needs an interactive Windows desktop; bounded mouse motion and Shift tap"]
    async fn rearmed_remote_backend_forwards_motion_and_keyboard() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
            KEYEVENTF_SCANCODE, MOUSEEVENTF_MOVE, MOUSEINPUT,
        };
        let ready = Ready {
            capabilities: Vec::new(),
            platform: "platform-win".to_owned(),
            session_kind: "windows".to_owned(),
            backend: ::protocol::ipc::BackendInfo::default(),
        };
        let mut win = Win::new(&ready, "Ctrl+Alt+Shift+F12", None).expect("backend");
        win.begin_capture(CaptureKind::Observe, true)
            .expect("observe");
        win.begin_capture(CaptureKind::Temporary, true)
            .expect("prepare");
        win.end_capture(true).expect("abort");
        win.begin_capture(CaptureKind::Temporary, true)
            .expect("rearm");
        win.begin_capture(CaptureKind::Remote, true)
            .expect("remote");
        let source = win.source_motion.as_ref().expect("source motion seed");
        let seed = source.position.expect("seeded position");
        let expected_motion =
            input_model::Position::new(seed.x + 3.0 / source.scale, seed.y - 2.0 / source.scale);
        let key = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wScan: 0x2a,
                    dwFlags: flags,
                    ..Default::default()
                },
            },
        };
        let input = [
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 3,
                        dy: -2,
                        dwFlags: MOUSEEVENTF_MOVE,
                        ..Default::default()
                    },
                },
            },
            key(KEYEVENTF_SCANCODE),
            key(KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP),
        ];
        // SAFETY: bounded untagged dev input; Remote suppresses the local tap.
        assert_eq!(
            unsafe { SendInput(&input, std::mem::size_of::<INPUT>() as i32) },
            3
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        let (mut motion, mut down, mut up) = (false, false, false);
        while Instant::now() < deadline && !(motion && down && up) {
            match win.next_event().await {
                Some(Event::Input(InputEvent::PointerAbsolute(position)))
                    if position == expected_motion =>
                {
                    motion = true
                }
                Some(Event::Input(InputEvent::Key { key, state }))
                    if key == HidKey::keyboard(0xe1) =>
                {
                    down |= state == input_model::KeyState::Down;
                    up |= state == input_model::KeyState::Up;
                }
                _ => {}
            }
        }
        win.end_capture(true).expect("cleanup");
        assert!(motion && down && up, "motion={motion} down={down} up={up}");
    }

    /// The dry half of KVM-035's proof: an event this process injected must not end a lease.
    ///
    /// The detector runs exactly as it does on a receiver — an observe-only low-level hook —
    /// and the injection is the production one, which stamps every record with
    /// [`platform_win::INJECT_TAG`]. The assertion that matters is the pair: the hook *saw*
    /// the injected event and dropped it (`injected_seen` grew, so the test is not passing
    /// because nothing arrived), and no `LocalTakeover` was raised. Without the injected
    /// filtering in `platform-win` this test fails on its first poll.
    ///
    /// It injects one Shift tap (harmless anywhere) and therefore needs an interactive
    /// Windows desktop, which is why it is `#[ignore]`d:
    ///
    /// ```text
    /// cargo test -p bifrost-agent an_injected_event_does_not_take_over -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "needs an interactive Windows desktop; injects one Shift tap"]
    async fn an_injected_event_does_not_take_over() {
        let ready = Ready {
            capabilities: Vec::new(),
            platform: "platform-win".to_owned(),
            session_kind: "windows".to_owned(),
            backend: ::protocol::ipc::BackendInfo::default(),
        };
        let mut win = Win::new(
            &ready,
            "Ctrl+Alt+Shift+F12",
            Some(TakeoverPlan { threshold_px: 12 }),
        )
        .expect("the Windows backend");
        win.prepare_inject().expect("arming the detector");
        // The hook thread installs asynchronously; give it a moment before injecting.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let shift = HidKey::keyboard(0xE1);
        let injected = win.inject(&[
            InputEvent::Key {
                key: shift,
                state: input_model::KeyState::Down,
            },
            InputEvent::Key {
                key: shift,
                state: input_model::KeyState::Up,
            },
        ]);
        assert!(
            injected.os_error.is_empty(),
            "the injection must go out: {injected:?}"
        );

        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            if let Some(event) = win.next_event().await {
                panic!(
                    "an injected event raised {event:?}: the takeover detector must ignore \\
                        our own injections"
                );
            }
        }

        let seen = win.injected_seen();
        win.end_capture(true).expect("disarming the detector");
        assert!(
            seen > 0,
            "the hook saw no injected event at all: the test proves nothing"
        );
        println!("injected events seen and dropped: {seen}");
    }
}
