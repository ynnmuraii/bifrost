//! The agent's session loop: attach, the IPC command set, the watchdog and the
//! deadline of rule 4.
//!
//! One `select!` over two cancellation-safe futures — the framed IPC link
//! (`ipc::Framed` keeps partial reads in its own buffer, so cancelling `recv` never
//! loses a byte) and the backend's event poll, which always returns inside one
//! [`backend::POLL_TICK`]. Everything the agent owes core is on the frame path:
//!
//! | IPC (core → agent) | IPC (agent → core) | reference |
//! |---|---|---|
//! | `AgentAttach` | `AgentReady` | rule 7, `RECOVERY` allow-list |
//! | `BeginCapture` | `CaptureReady` | rules 2, 5 |
//! | `EndCapture` | `Released` | |
//! | `PrepareInject` | `Ready` | `AgentEvent::Ready` = «agent answered `PrepareInject`» |
//! | `Inject` | `InjectResult` | |
//! | `ArmDeadline` | `DeadlineExpired` | rule 4, ≤ 1000 ms on the agent's clock |
//! | `ReleaseSession` | `Released` | |
//! | `ReleaseKeys` | `Released` | rule 7 (only in `RECOVERY`) |
//! | `Ping` | `Pong` | rule 11 |
//! | — | `CapturedBatch`, `EmergencyFired`, `LocalInputDetected`, `SessionEvent` | rules 2, 3, 9 |

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::ipc::{AgentLink, AgentSender, AgentSplit, Watchdog};
use protocol::ipc::agent_frame::Msg;
use protocol::ipc::{
    self, AgentError, AgentFrame, AgentMode, CaptureReady, CapturedBatch, DeadlineExpired,
    EmergencyFired, InjectResult, LocalEvent, Pong, PortalGrantChanged, Released,
};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::backend::{self, Backend, ClipboardChange, Event, Injected};
use crate::clipboard_wire;
use crate::launch;
use crate::{Args, FRAME_MAJOR, FRAME_MINOR};

/// How often the session asks the backend whether the local clipboard changed.
///
/// The backend poll never blocks, so this interval is the only pacing there is: 20 ms is short
/// enough that a copy reaches core well inside the input path's own budget (the prepare window
/// is 200 ms) and long enough that the clipboard's notification queue, its `stat` and its
/// framing are not serviced on the 5 ms input tick.
const CLIPBOARD_POLL: Duration = Duration::from_millis(20);
// Bound hotkey release admission by the protocol's maximum prepare budget.
const SWITCH_RELEASE_WINDOW: Duration = Duration::from_millis(400);

/// One local epoch. A terminal watermark rejects even a Prepare queued before release.
#[derive(Debug, Default)]
struct HeldLease {
    current: Option<Vec<u8>>,
    receiver: bool,
    source_kind: Option<input_model::CaptureKind>,
    switch_pending: Option<(Instant, config::HotkeyAction)>,
    switch_cancelled_at: Option<Instant>,
    last_seq: u64,
    terminal_us: u64,
    // Match the router's bounded recent-ID fence; issuance still rejects older queued epochs.
    retired_ids: VecDeque<[u8; 16]>,
    physical: input_model::PressedState,
    activity: Option<crate::activity::Watch>,
    keyboard: crate::keyboard::Operation,
}

impl HeldLease {
    fn is_none(&self) -> bool {
        self.current.is_none()
    }
    #[cfg(test)]
    fn is_some(&self) -> bool {
        self.current.is_some()
    }
    fn matches(&self, id: &[u8]) -> bool {
        id.len() == 16 && self.current.as_deref() == Some(id)
    }
    fn take(&mut self) -> Option<Vec<u8>> {
        self.cancel_switch();
        self.activity = None;
        self.keyboard = Default::default();
        self.source_kind = None;
        self.receiver = false;
        self.last_seq = 0;
        self.terminal_us = ::ipc::clock::host_monotonic_us().unwrap_or(u64::MAX);
        if let Some(id) = self
            .current
            .as_deref()
            .and_then(|id| <[u8; 16]>::try_from(id).ok())
        {
            if !self.retired_ids.contains(&id) {
                if self.retired_ids.len() == 1024 {
                    let _ = self.retired_ids.pop_front();
                }
                self.retired_ids.push_back(id);
            }
        }
        self.current.take()
    }
    fn capture(&mut self, id: Vec<u8>, kind: input_model::CaptureKind) {
        self.current = Some(id);
        self.receiver = false;
        self.last_seq = 0;
        self.source_kind = Some(kind);
        self.cancel_switch();
    }
    fn prepare(&mut self, id: &[u8], issued_at_us: u64) -> bool {
        let Some(now) = ::ipc::clock::host_monotonic_us() else {
            return false;
        };
        if id.len() != 16
            || self.current.is_some()
            || self.is_retired(id)
            || issued_at_us <= self.terminal_us
            || issued_at_us > now
        {
            return false;
        }
        self.current = Some(id.to_vec());
        self.receiver = true;
        self.last_seq = 0;
        self.source_kind = None;
        self.cancel_switch();
        true
    }

    fn is_retired(&self, id: &[u8]) -> bool {
        <[u8; 16]>::try_from(id).is_ok_and(|id| self.retired_ids.contains(&id))
    }

    fn can_switch(&self) -> bool {
        !self.receiver
            && (self.current.is_none()
                || self.source_kind == Some(input_model::CaptureKind::Remote))
    }

    fn cancel_switch(&mut self) {
        self.switch_pending = None;
        self.switch_cancelled_at = Some(Instant::now());
    }
}

#[cfg(test)]
impl PartialEq<Option<Vec<u8>>> for HeldLease {
    fn eq(&self, other: &Option<Vec<u8>>) -> bool {
        &self.current == other
    }
}

/// How the loop ended.
enum Stop {
    /// `AgentShutdown` from core.
    Shutdown,
    /// Core's channel closed (EOF) or broke; capture and ledger are released.
    LostCore,
}

/// Connects, verifies the launch, and runs until core says stop or disappears.
pub async fn run(args: &Args) -> anyhow::Result<()> {
    let endpoint = launch::endpoint_from_spec(&args.ipc_endpoint);
    let stream = ::ipc::transport::connect(&endpoint).await?;
    let mut link = AgentLink::new(stream, FRAME_MAJOR, FRAME_MINOR);

    let frame: AgentFrame = link.recv().await?;
    let attach = match frame.msg.as_ref() {
        Some(message) => ::ipc::agent::expect_attach(message)?.clone(),
        None => return Err(anyhow::anyhow!("first AgentFrame carried no message")),
    };
    ::ipc::agent::check_frame_version(frame.major, FRAME_MAJOR)?;
    let token = launch::take_launch_token(&args.token_file)?;
    ::ipc::agent::verify_launch_token(&token, &attach.launch_token)?;

    let mode = attach.mode;
    tracing::info!(
        mode = AgentMode::try_from(mode)
            .unwrap_or(AgentMode::Unspecified)
            .as_str_name(),
        core_silence_ms = attach.core_silence_ms,
        backend_override = attach.backend_override,
        restore_tokens = attach.restore_tokens.len(),
        "attached"
    );

    let started = Instant::now();
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let backend_selection = Backend::select(
        backend::BackendKindArg(attach.backend_override),
        args.dry_inject,
        args.dry_input_events,
        args.dry_displays,
        args.dry_motion,
        args.dry_clipboard_dir.clone(),
        attach.emergency_hotkey.as_str(),
        attach.restore_tokens.as_slice(),
        attach.allow_portal_sessions && mode != AgentMode::Recovery as i32,
        progress_tx,
        ipc::TakeoverDetection::try_from(attach.takeover_detection)
            .unwrap_or(ipc::TakeoverDetection::Unspecified),
        attach.takeover_threshold_px,
    );
    let backend_selection = async {
        let selected = backend_selection.await;
        // A dry harness can hold AgentReady until its real input link is established.
        // Startup still answers heartbeats through complete_backend_startup below.
        if args.dry_inject {
            if let Some(gate) = std::env::var_os("BIFROST_DRY_READY_GATE") {
                while std::path::Path::new(&gate).exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
        selected
    };
    let selected = complete_backend_startup(&mut link, &mut progress_rx, backend_selection).await?;
    let Some((mut backend, mut ready, refusals)) = selected else {
        return Ok(());
    };
    let result: anyhow::Result<()> = async {
        ready.set_image_clipboard(backend.image_clipboard_available());
        backend.set_effects(attach.edge_effects, attach.hide_cursor);
        if mode == AgentMode::Normal as i32 && attach.accept_edge_pressure {
            backend.enable_edge_pressure();
        }
        if args.dry_inject {
            tracing::warn!("dry mode: no capture hooks, no injection; Inject is only logged");
        }
        if !backend.has_capabilities() {
            tracing::warn!(
                reason = ready.backend.degraded_reason.as_str(),
                "no capability advertised: this node stays local"
            );
        }
        if mode != AgentMode::Recovery as i32 {
            ready
                .capabilities
                .push(::ipc::agent::DISPLAY_MARK.to_owned());
            if backend.file_clipboard_available() {
                ready.capabilities.push(::ipc::agent::FILE_CLIPBOARD.into());
            }
            if let Some(driver) = crate::keyboard::Driver::select(&backend, &ready) {
                driver.advertise(&mut ready);
            }
            if mode == AgentMode::Normal as i32
                && attach.takeover_detection != ipc::TakeoverDetection::Off as i32
                && (args.dry_inject
                    || (ready.backend.has_receiver_takeover
                        && matches!(ready.platform.as_str(), "platform-win" | "platform-x11")))
            {
                ready
                    .capabilities
                    .push(::ipc::agent::WATCH_ACTIVITY.to_owned());
            }
        }
        link.send(Msg::Ready(ready.to_ipc())).await?;
        if mode == AgentMode::Recovery as i32 {
            // Recovery has no hotkey/clipboard/guard traffic before the native release ACK.
            let mut link = link.into_split();
            recovery_loop(&mut link, &mut backend).await?;
            return Ok(());
        }
        let mut bindings = attach.hotkeys;
        bindings.extend(attach.extra_hotkeys);
        if !bindings.is_empty() {
            if let Some(result) = install_hotkeys(&mut backend, &bindings).await {
                link.send(Msg::HotkeysResult(result)).await?;
            }
        }
        // A backend that is usable but incomplete (a missing portal, a dismissed dialog)
        // says so explicitly: `AgentError` is how `docs/ipc.proto` carries
        // `PORTAL_DENIED`/`PORTAL_UNAVAILABLE` and the interface they name.
        for refusal in &refusals {
            tracing::warn!(
                code = refusal.code,
                detail = refusal.detail.as_str(),
                "backend degraded"
            );
            link.send(Msg::Error(AgentError {
                lease_id: Vec::new(),
                code: refusal.code.to_owned(),
                detail: refusal.detail.clone(),
            }))
            .await?;
        }

        // Rule 6's clock starts when the agent is ready. Before `AgentReady` the agent has
        // no capture or injection capability, and `complete_backend_startup` continues to
        // answer core heartbeats while the user responds to portal prompts.
        let mut watchdog = watchdog_at_ready(attach.core_silence_ms, now_ms(started));

        let mut link = link.into_split();
        loop_forever(
            &mut link,
            &mut backend,
            &ready,
            attach.repeat_mode,
            &mut watchdog,
            started,
            args.dev_capture_injected,
            ClipboardState::new(),
        )
        .await?;
        Ok(())
    }
    .await;

    // Also covers failures while sending startup/ready frames after hooks were created.
    finish_session(&mut backend, result).await?;
    tracing::info!("agent exiting");
    Ok(())
}

async fn finish_session(backend: &mut Backend, result: anyhow::Result<()>) -> anyhow::Result<()> {
    let cleanup = release_everything(
        backend,
        &mut None,
        &mut None,
        &mut None,
        &mut HeldLease::default(),
    )
    .await;
    if let Err(error) = &cleanup {
        tracing::warn!(%error, "final native input cleanup failed");
    }
    result.and(cleanup.map(|_| ()))
}

fn deadline_at(
    received_at: Instant,
    host_now_us: Option<u64>,
    deadline_us: u64,
) -> Option<Instant> {
    let remaining_us = deadline_us.checked_sub(host_now_us?)?;
    (1..=1_000_000)
        .contains(&remaining_us)
        .then(|| received_at + Duration::from_micros(remaining_us))
}

/// Keeps the IPC heartbeat responsive while portal sessions are opening or restoring.
async fn complete_backend_startup<S, F, T>(
    link: &mut AgentLink<S>,
    progress_rx: &mut tokio::sync::mpsc::UnboundedReceiver<Msg>,
    backend: F,
) -> anyhow::Result<Option<T>>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = T>,
{
    enum Startup<T> {
        Backend(T),
        Progress(Option<Msg>),
        Frame(Result<AgentFrame, ::ipc::IpcError>),
    }
    tokio::pin!(backend);
    loop {
        let startup = tokio::select! {
            selected = &mut backend => Startup::Backend(selected),
            progress = progress_rx.recv() => Startup::Progress(progress),
            frame = link.recv() => Startup::Frame(frame),
        };
        match startup {
            Startup::Backend(selected) => return Ok(Some(selected)),
            Startup::Progress(Some(progress)) => {
                link.send(progress).await?;
            }
            Startup::Progress(None) => continue,
            Startup::Frame(Ok(AgentFrame {
                msg: Some(Msg::Ping(ping)),
                ..
            })) => link.send(Msg::Pong(Pong { nonce: ping.nonce })).await?,
            Startup::Frame(Ok(AgentFrame {
                msg: Some(Msg::Shutdown(_)),
                ..
            })) => return Ok(None),
            Startup::Frame(Ok(_)) => {
                link.send(Msg::Error(AgentError {
                    lease_id: Vec::new(),
                    code: "STARTUP_ONLY".to_owned(),
                    detail: "agent is initializing its backend".to_owned(),
                }))
                .await?;
            }
            Startup::Frame(Err(error)) => {
                tracing::warn!(%error, "core IPC ended during backend initialization");
                return Ok(None);
            }
        }
    }
}

/// Recovery owns no normal lease: only explicitly named native ups may reach the backend.
async fn recovery_loop<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
) -> anyhow::Result<Stop> {
    loop {
        let frame = match link.recv().await {
            Ok(frame) => frame,
            Err(error) => {
                tracing::warn!(%error, "recovery IPC ended");
                return Ok(Stop::LostCore);
            }
        };
        match frame.msg {
            Some(Msg::ReleaseKeys(release)) => {
                let keys: Vec<input_model::HidKey> = release
                    .keys
                    .iter()
                    .map(|key| input_model::HidKey {
                        page: u16::try_from(key.usage_page).unwrap_or(0),
                        usage: u16::try_from(key.usage).unwrap_or(0),
                    })
                    .collect();
                let buttons: Vec<input_model::MouseButton> = release
                    .buttons
                    .iter()
                    .filter_map(|button| match button {
                        1 => Some(input_model::MouseButton::Left),
                        2 => Some(input_model::MouseButton::Right),
                        3 => Some(input_model::MouseButton::Middle),
                        4 => Some(input_model::MouseButton::Back),
                        5 => Some(input_model::MouseButton::Forward),
                        _ => None,
                    })
                    .collect();
                let released = match backend.release_keys(&keys, &buttons).await {
                    Ok(released) => released,
                    Err(detail) => {
                        send_error(link, "RECOVERY_FAILED", &detail).await?;
                        continue;
                    }
                };
                tracing::info!(
                    keys = released.keys,
                    buttons = released.buttons,
                    "recovery release"
                );
                link.send(Msg::Released(Released {
                    lease_id: Vec::new(),
                    keys_released: released.keys,
                    buttons_released: released.buttons,
                }))
                .await?;
            }
            Some(Msg::Shutdown(_)) => return Ok(Stop::Shutdown),
            _ => {
                send_error(
                    link,
                    "RECOVERY_ONLY_RELEASEKEYS",
                    "agent is in RECOVERY mode",
                )
                .await?;
            }
        }
    }
}

/// Releases capture when the loop does not exit through a clean shutdown, and
/// surfaces a stored IPC write failure. Tests drive this directly; `run` uses
/// [`finish_session`] for the same cleanup after `loop_forever`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_session<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    ready: &backend::Ready,
    repeat_mode: i32,
    watchdog: &mut Watchdog,
    started: Instant,
    dev_capture_injected: bool,
    clipboard: ClipboardState,
) -> anyhow::Result<Stop> {
    let result = loop_forever(
        link,
        backend,
        ready,
        repeat_mode,
        watchdog,
        started,
        dev_capture_injected,
        clipboard,
    )
    .await;
    if !matches!(result, Ok(Stop::Shutdown)) {
        if let Err(error) = release_everything(
            backend,
            &mut None,
            &mut None,
            &mut None,
            &mut HeldLease::default(),
        )
        .await
        {
            tracing::warn!(%error, "final native input cleanup failed");
        }
    }
    if let Some(error) = link.writer_failure() {
        return Err(anyhow::anyhow!(error));
    }
    result
}

// Select the next operation first: a machine can suspend inside `select!`.
// Retire native input before dispatching even a ready IPC frame or a repeat.
enum Wake {
    Frame(Result<AgentFrame, ::ipc::IpcError>),
    File(Option<String>),
    Keyboard(Option<crate::keyboard::Result>),
    Clipboard(ClipboardFinished),
    Guard,
    PollClipboard,
    Input(Option<Event>),
}

/// The normal loop in one place so every exit path releases through the same code.
#[allow(clippy::too_many_arguments)]
async fn loop_forever<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    ready: &backend::Ready,
    repeat_mode: i32,
    watchdog: &mut Watchdog,
    started: Instant,
    dev_capture_injected: bool,
    mut clipboard: ClipboardState,
) -> anyhow::Result<Stop> {
    backend
        .start_dry_clipboard_worker()
        .map_err(anyhow::Error::msg)?;
    // `ArmDeadline` arms this; rule 4 fixes the bound at 1000 ms.
    let mut deadline: Option<(Instant, Vec<u8>)> = None;
    // `BeginCapture(TEMPORARY)` self-timeout (rule 5).
    let mut self_timeout: Option<(Instant, Vec<u8>)> = None;
    // A lease the backend is currently holding state for.
    let mut held_lease = HeldLease::default();
    // Captured events waiting for the next tick, so one tick is one batch.
    let mut batch: Vec<LocalEvent> = Vec::new();
    // KVM-036: with `ReceiverSoftware` this agent repeats a held key itself, at the OS rate
    // (Windows cannot do it natively for injected keys — measured); with `ReceiverNative` the
    // platform repeats it and the guard below releases the keys instead. `None` means the
    // software engine is not running, which is exactly the native case.
    let repeat_mode =
        ipc::RepeatMode::try_from(repeat_mode).unwrap_or(ipc::RepeatMode::ReceiverSoftware);
    let mut repeat = match repeat_mode {
        ipc::RepeatMode::ReceiverNative => None,
        _ => {
            let timing = backend.repeat_timing();
            tracing::info!(
                repeat_mode = repeat_mode.as_str_name(),
                delay_ms = timing.delay_ms,
                interval_ms = timing.interval_ms,
                "software autorepeat engine armed"
            );
            Some(crate::repeat::SoftwareRepeat::new(timing))
        }
    };
    // `CapturedBatch.at_edge`: set when the backend reports an edge crossing, cleared
    // once core has been told. The batch is sent even when it carries no events,
    // because the crossing itself is the news.
    let mut at_edge = false;
    let mut activation = None;
    let mut injection_metrics = InjectionMetrics::default();
    let mut last_capture_batch_log = None;
    let mut released_after_silence = false;
    // The node's own display set and its revision (`Hello.displays_revision`).
    let mut displays = crate::displays::DisplaysState::default();
    let mut marks = crate::cues::Marks::default();
    let mut file_job: Option<(u64, backend::FileJob)> = None;
    let mut clipboard_tick = tokio::time::interval(CLIPBOARD_POLL);
    // A slow tick must not queue up: the clipboard is polled, not scheduled.
    clipboard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let guard_detector =
        crate::game_guard::Detector::new(&ready.platform, matches!(backend, Backend::Dry(_)));
    let mut guard_tick = tokio::time::interval(Duration::from_millis(350));
    guard_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_guard = None;
    let poll_ms = backend::POLL_TICK.as_millis() as u64;
    let mut planned_wake_ms = now_ms(started).saturating_add(poll_ms);
    let mut sleep = ::ipc::clock::ResumeWatch::default();

    loop {
        // Timer service and batch flushing in the preceding turn can stall too.
        let now = now_ms(started);
        rearm_after_loop_stall(watchdog, planned_wake_ms, now);
        planned_wake_ms = now.saturating_add(poll_ms);
        let wake = tokio::select! {
            // The IPC arm first: a `Ping` that is already in the link's buffer is
            // answered before this turn services any deadline, and a turn that woke on
            // a frame services the time-services with the clock that frame just reset.
            // Biased for liveness — the heartbeat rides this arm (rule 11: the agent
            // «отвечает `Pong`»), and a busy poll loop must not delay it. The tick
            // services below run once per turn whatever arm won, so the bias cannot
            // starve the deadline (rule 4) either.
            biased;
            frame = link.recv() => Wake::Frame(frame),
            path = async { file_job.as_mut().expect("guarded file operation").1.as_mut().await },
                if file_job.is_some() => Wake::File(path),
            result = held_lease.keyboard.finished(), if held_lease.keyboard.running() => Wake::Keyboard(result),
            result = clipboard.finished(), if clipboard.active.is_some() => Wake::Clipboard(result),
            _ = guard_tick.tick() => Wake::Guard,
            _ = clipboard_tick.tick() => Wake::PollClipboard,
            event = backend.next_event() => Wake::Input(event),
        };
        if sleep.observe().is_some() || matches!(wake, Wake::Input(Some(Event::Resumed))) {
            if let Wake::Input(Some(Event::Input(input))) = &wake {
                // Preserve a physical key-up even when discarding the captured batch.
                held_lease.physical.apply(input);
            }
            handle_backend_event(
                link,
                backend,
                &mut repeat,
                &mut deadline,
                &mut self_timeout,
                Event::Resumed,
                &mut held_lease,
                &mut batch,
                &mut at_edge,
                &mut activation,
            )
            .await?;
            watchdog.on_frame(now_ms(started));
            if matches!(
                wake,
                Wake::Keyboard(_)
                    | Wake::Input(Some(
                        Event::Input(_)
                            | Event::AtEdge { .. }
                            | Event::EdgePressure { .. }
                            | Event::HotkeyPressed { .. }
                            | Event::LocalTakeover { .. }
                            | Event::Resumed
                    ))
            ) {
                continue;
            }
        }
        match wake {
            Wake::Frame(received) => {
                let frame = match received {
                    Ok(frame) => frame,
                    Err(error) => {
                        if let Some(writer_error) = link.writer_failure() {
                            return Err(anyhow::anyhow!(writer_error));
                        }
                        tracing::warn!(%error, "IPC ended; releasing capture and ledger");
                        return Ok(Stop::LostCore);
                    }
                };
                let now = now_ms(started);
                watchdog.on_frame(now);
                released_after_silence = false;
                let Some(message) = frame.msg else {
                    send_error(link, "EMPTY_FRAME", "AgentFrame with no message").await?;
                    continue;
                };
                if let Msg::DisplayMark(ref mark) = message {
                    marks.submit(mark, backend, &displays, link.sender());
                } else if let Msg::FileClipboard(command) = message {
                    let id = command.id;
                    let work = (id != 0
                        && !clipboard.native_active
                        && clipboard.active.is_none()
                        && clipboard.inbound.is_none()
                        && clipboard.pending.is_none())
                    .then(|| backend.file_clipboard(command.write_path))
                    .flatten();
                    if let Some(work) = work {
                        clipboard.native_active = true;
                        file_job = Some((id, work));
                    } else {
                        link.send(Msg::FileClipboardResult(ipc::FileClipboardResult {
                            id,
                            path: None,
                        }))
                        .await?;
                    }
                } else if let Msg::KeyboardCommand(command) = message {
                    let receiving = held_lease.receiver
                        && deadline
                            .as_ref()
                            .is_some_and(|(due, _)| *due > Instant::now());
                    if held_lease.matches(&command.lease_id)
                        && (receiving
                            || held_lease.source_kind == Some(input_model::CaptureKind::Remote))
                    {
                        if let Some(driver) = crate::keyboard::Driver::select(backend, ready) {
                            held_lease.keyboard.start(driver, command, receiving);
                        }
                    }
                } else if let Some(stop) = handle_message(
                    link,
                    backend,
                    ready,
                    &message,
                    &mut deadline,
                    &mut self_timeout,
                    &mut held_lease,
                    &mut batch,
                    &mut displays,
                    &mut repeat,
                    &mut clipboard,
                    dev_capture_injected,
                    &mut injection_metrics,
                    now,
                )
                .await?
                {
                    return Ok(stop);
                }
            }
            Wake::File(path) => {
                let (id, _) = file_job.take().expect("completed file operation");
                clipboard.native_active = false;
                link.send(Msg::FileClipboardResult(ipc::FileClipboardResult {
                    id,
                    path,
                }))
                .await?;
                start_clipboard_work(backend, &mut clipboard);
            }
            Wake::Keyboard(completed) => {
                if let Some(result) = completed {
                    if let Some(display) = result.different_on {
                        marks.language(
                            backend,
                            &displays,
                            &display,
                            result.reading.language == "ru",
                            link.sender(),
                        );
                    }
                    link.sender()
                        .try_cosmetic(Msg::KeyboardReading(result.reading));
                }
            }
            Wake::Clipboard(finished) => {
                complete_clipboard_work(link, backend, &mut clipboard, finished).await?;
            }
            Wake::Guard => {
                let signals = guard_detector.observe();
                if last_guard.as_ref() != Some(&signals) {
                    link.send(Msg::GameGuardSignals(signals.clone())).await?;
                    last_guard = Some(signals);
                }
            }
            // ADR-008, agent side: a local copy is *polled*, never waited for, so the
            // deadline and the core-silence watchdog keep running on their own tick
            // while this branch asks the platform whether the user copied something.
            Wake::PollClipboard => {
                if !clipboard.native_active {
                    let change = match backend.poll_dry_clipboard() {
                        Some(change) => Ok(change.map_err(anyhow::Error::msg)?),
                        None => backend.clipboard_change().await,
                    };
                    report_clipboard_change(link, &mut clipboard, change).await?;
                    backend
                        .publish_dry_clipboard()
                        .map_err(anyhow::Error::msg)?;
                }
            }
            Wake::Input(event) => {
                let now = now_ms(started);
                // KVM-036: one repeat per interval, injected like any other key event, so it
                // travels the same ledger and the same cleanup as the original press.
                if let Some(engine) = repeat.as_mut().filter(|_| {
                    held_lease.receiver
                        && deadline.as_ref().is_some_and(|(due, id)| {
                            Instant::now() < *due && held_lease.matches(id)
                        })
                }) {
                    if let Some(key) = engine.due(now) {
                        let events = [input_model::InputEvent::Key {
                            key,
                            state: input_model::KeyState::Down,
                        }];
                        let injected = backend.inject(&events).await;
                        tracing::debug!(
                            applied = injected.applied,
                            repeats = engine.repeats(),
                            "software repeat"
                        );
                        finish_repeat(
                            link,
                            backend,
                            &mut repeat,
                            &mut deadline,
                            &mut self_timeout,
                            &mut held_lease,
                            injected,
                        )
                        .await?;
                    }
                }
                let event = if held_lease.source_kind == Some(input_model::CaptureKind::Remote) {
                    drain_ready_motion(event, &mut batch, || backend.try_source_event())
                } else {
                    event
                };
                if let Some(event) = event {
                    if !batch.is_empty() && matches!(event, Event::HotkeyPressed { .. }) {
                        flush_captured(
                            link,
                            &mut batch,
                            &mut at_edge,
                            &mut activation,
                            &mut last_capture_batch_log,
                            now,
                            backend.hook_edges(),
                        )
                        .await?;
                    }
                    handle_backend_event(
                        link,
                        backend,
                        &mut repeat,
                        &mut deadline,
                        &mut self_timeout,
                        event,
                        &mut held_lease,
                        &mut batch,
                        &mut at_edge,
                        &mut activation,
                    )
                    .await?;
                }
            }
        }
        // Every select arm is bounded by next_event's POLL_TICK. Include slow
        // arm handling, but only rearm peer silence: lease deadlines still run.
        let now = now_ms(started);
        rearm_after_loop_stall(watchdog, planned_wake_ms, now);
        planned_wake_ms = now.saturating_add(poll_ms);

        service_timers(
            link,
            backend,
            &mut repeat,
            &mut deadline,
            &mut self_timeout,
            &mut held_lease,
            &mut released_after_silence,
            watchdog,
            now,
        )
        .await?;

        // One tick, one batch: keeps the frame rate bounded and lets the transport
        // coalesce motion on the far side. A tick that only learned about an edge
        // crossing still goes out, with no events.
        flush_captured(
            link,
            &mut batch,
            &mut at_edge,
            &mut activation,
            &mut last_capture_batch_log,
            now_ms(started),
            backend.hook_edges(),
        )
        .await?;
        injection_metrics.publish(false);
    }
}

/// A late local turn cannot distinguish core silence from its own inability to poll.
fn rearm_after_loop_stall(watchdog: &mut Watchdog, planned_ms: u64, now: u64) {
    if let Some(lateness_ms) = ::ipc::clock::SuspendDetector::wake_lateness(
        planned_ms,
        now,
        watchdog.silence_limit_ms() / 2,
    ) {
        watchdog.on_frame(now);
        tracing::debug!("agent loop stalled {lateness_ms} ms; not blaming the core");
    }
}

/// The time-services of one turn: the deadline of rule 4, the `TEMPORARY` self-timeout of
/// rule 5, and the core-silence watchdog of rule 6.
///
/// They live here, once per turn, rather than inside the poll arm: a turn that woke on an
/// IPC frame must service the deadline as surely as a turn that woke on the 5 ms tick,
/// and rule 6 must only judge a clock its own turn just reset.
#[allow(clippy::too_many_arguments)]
async fn service_timers<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    repeat: &mut Option<crate::repeat::SoftwareRepeat>,
    deadline: &mut Option<(Instant, Vec<u8>)>,
    self_timeout: &mut Option<(Instant, Vec<u8>)>,
    held_lease: &mut HeldLease,
    released_after_silence: &mut bool,
    watchdog: &mut Watchdog,
    now: u64,
) -> anyhow::Result<()> {
    // Rule 4: the deadline is the agent's own monotonic clock.
    if let Some((due, lease_id)) = deadline.as_ref() {
        if Instant::now() >= *due {
            let lease_id = lease_id.clone();
            *deadline = None;
            tracing::warn!("deadline expired; releasing the session");
            // The lease is over: the repeat engine, the deadlines and the held lease all go
            // with it, or the engine keeps injecting a key that was just released (batch-3
            // audit, F12).
            forget_lease_state(repeat, deadline, self_timeout, held_lease);
            let released = backend
                .release_session()
                .await
                .map_err(anyhow::Error::msg)?;
            link.send(Msg::DeadlineExpired(DeadlineExpired { lease_id }))
                .await?;
            tracing::info!(keys = released.keys, buttons = released.buttons, "released");
        }
    }
    // Rule 5: a TEMPORARY capture ends by itself and the buffered edge
    // is played locally rather than reaching the wire.
    expire_temporary_capture(link, backend, repeat, self_timeout, held_lease).await?;
    // Rule 6: core went quiet. No frame, not even a Ping.
    if watchdog.silence_exceeded(now) && !*released_after_silence {
        *released_after_silence = true;
        tracing::warn!(
            silence_ms = watchdog.silence_ms(now),
            "core silent past the limit; releasing locally"
        );
        release_everything(backend, repeat, deadline, self_timeout, held_lease).await?;
    }
    service_pending_switch(link, backend, held_lease).await?;
    Ok(())
}

async fn stop_activity(backend: &mut Backend, held: &mut HeldLease) -> anyhow::Result<()> {
    if held.activity.take().is_some() {
        backend
            .end_capture(false, false)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

async fn expire_temporary_capture<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    repeat: &mut Option<crate::repeat::SoftwareRepeat>,
    self_timeout: &mut Option<(Instant, Vec<u8>)>,
    held_lease: &mut HeldLease,
) -> anyhow::Result<bool> {
    let Some((due, lease_id)) = self_timeout.as_ref() else {
        return Ok(false);
    };
    if Instant::now() < *due {
        return Ok(false);
    }
    let lease_id = lease_id.clone();
    forget_capture_state(repeat, self_timeout);
    held_lease.take();
    backend
        .end_capture(true, true)
        .await
        .map_err(anyhow::Error::msg)?;
    send_lease_error(
        link,
        "CAPTURE_FAILED",
        "temporary capture self-timeout expired",
        lease_id,
    )
    .await?;
    Ok(true)
}

async fn finish_repeat<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    repeat: &mut Option<crate::repeat::SoftwareRepeat>,
    deadline: &mut Option<(Instant, Vec<u8>)>,
    self_timeout: &mut Option<(Instant, Vec<u8>)>,
    held_lease: &mut HeldLease,
    injected: Injected,
) -> anyhow::Result<()> {
    if injected.applied == 1 && injected.os_error.is_empty() {
        return Ok(());
    }
    let lease_id = release_everything(backend, repeat, deadline, self_timeout, held_lease)
        .await?
        .unwrap_or_default();
    let detail = if injected.os_error.is_empty() {
        "incomplete software-repeat injection"
    } else {
        &injected.os_error
    };
    send_lease_error(link, "INJECTION_FAILED", detail, lease_id).await
}

async fn install_hotkeys(
    backend: &mut Backend,
    bindings: &[ipc::HotkeyBinding],
) -> Option<ipc::HotkeysResult> {
    match backend::hotkeys_from_wire(bindings) {
        Ok(parsed) => backend.request_hotkeys(parsed).await,
        Err(detail) => Some(ipc::HotkeysResult {
            success: false,
            detail,
            bindings: Vec::new(),
        }),
    }
}

/// Handles one core → agent frame. `Some(stop)` ends the loop.
#[allow(clippy::too_many_arguments)]
async fn handle_message<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    ready: &backend::Ready,
    message: &Msg,
    deadline: &mut Option<(Instant, Vec<u8>)>,
    self_timeout: &mut Option<(Instant, Vec<u8>)>,
    held_lease: &mut HeldLease,
    batch: &mut Vec<LocalEvent>,
    displays: &mut crate::displays::DisplaysState,
    repeat: &mut Option<crate::repeat::SoftwareRepeat>,
    clipboard: &mut ClipboardState,
    dev_capture_injected: bool,
    injection_metrics: &mut InjectionMetrics,
    now: u64,
) -> anyhow::Result<Option<Stop>> {
    // Native admission cannot rearm past an already-due local deadline.
    if deadline
        .as_ref()
        .is_some_and(|(due, _)| Instant::now() >= *due)
    {
        let lease_id = release_everything(backend, repeat, deadline, self_timeout, held_lease)
            .await?
            .unwrap_or_default();
        link.send(Msg::DeadlineExpired(DeadlineExpired { lease_id }))
            .await?;
    }
    if expire_temporary_capture(link, backend, repeat, self_timeout, held_lease).await? {
        batch.clear();
    }
    match message {
        Msg::Attach(_) => {
            send_error(link, "PROTOCOL", "a second AgentAttach is not allowed").await?;
        }
        Msg::Ping(ping) => {
            link.send(Msg::Pong(Pong { nonce: ping.nonce })).await?;
        }
        Msg::WatchActivity(request) => {
            if request.generation == 0 {
                stop_activity(backend, held_lease).await?;
            } else if held_lease.is_none()
                && ready
                    .capabilities
                    .iter()
                    .any(|c| c == ::ipc::agent::WATCH_ACTIVITY)
                && backend
                    .begin_capture(input_model::CaptureKind::Observe, false)
                    .await
                    .is_ok()
            {
                // The previous owner's queued position cannot seed a follower's gesture.
                batch.clear();
                held_lease.activity = Some(crate::activity::Watch::new(
                    request.generation,
                    request.threshold_px,
                ));
            } else {
                link.send(Msg::LocalActivity(ipc::LocalActivity {
                    generation: request.generation,
                    observed_us: 0,
                }))
                .await?;
            }
        }
        Msg::SetHotkeys(set) => {
            held_lease.cancel_switch();
            if let Some(result) = install_hotkeys(backend, &set.bindings).await {
                link.send(Msg::HotkeysResult(result)).await?;
            }
        }
        Msg::BeginCapture(begin) => {
            let kind = match backend::capture_kind_from_i32(begin.kind) {
                Ok(kind) => kind,
                Err(detail) => {
                    send_error(link, "PROTOCOL", &detail).await?;
                    return Ok(None);
                }
            };
            // Sample Instant first: time spent reading the host clock must not
            // extend a deadline that was already running in the core.
            let received_at = Instant::now();
            let received_us = ::ipc::clock::host_monotonic_us();
            let delivery_us = received_us.and_then(|now| now.checked_sub(begin.issued_at_us));
            if kind != input_model::CaptureKind::Observe {
                let fresh = received_us.is_some_and(|now| {
                    begin.issued_at_us > held_lease.terminal_us && begin.issued_at_us <= now
                });
                let allowed = match kind {
                    input_model::CaptureKind::Temporary => {
                        held_lease.is_none() && !held_lease.is_retired(&begin.lease_id) && fresh
                    }
                    input_model::CaptureKind::Remote => {
                        held_lease.matches(&begin.lease_id) && fresh
                    }
                    _ => false,
                };
                if !allowed {
                    send_lease_error(
                        link,
                        "CAPTURE_FAILED",
                        "stale capture epoch",
                        begin.lease_id.clone(),
                    )
                    .await?;
                    return Ok(None);
                }
            }
            if kind != input_model::CaptureKind::Observe
                && (begin.lease_id.len() != 16 || held_lease.receiver)
            {
                return Ok(None);
            }
            if kind == input_model::CaptureKind::Remote
                && backend
                    .physical_pressed(&held_lease.physical)
                    .is_none_or(|pressed| !pressed.is_empty())
            {
                let lease_id = begin.lease_id.clone();
                release_everything(backend, repeat, deadline, self_timeout, held_lease).await?;
                batch.clear();
                send_lease_error(
                    link,
                    "CAPTURE_FAILED",
                    "physical pressed state is held or unavailable",
                    lease_id,
                )
                .await?;
                return Ok(None);
            }
            let promotion_due = if kind == input_model::CaptureKind::Remote {
                self_timeout.as_ref().map(|(due, _)| *due)
            } else {
                None
            };
            let self_due = if kind == input_model::CaptureKind::Temporary {
                match deadline_at(received_at, received_us, begin.self_deadline_us) {
                    Some(due) => Some(due),
                    None => {
                        release_everything(backend, repeat, deadline, self_timeout, held_lease)
                            .await?;
                        tracing::warn!(
                            ?delivery_us,
                            "temporary capture deadline expired or invalid at delivery"
                        );
                        send_lease_error(
                            link,
                            "CAPTURE_FAILED",
                            "temporary capture deadline is expired or invalid",
                            begin.lease_id.clone(),
                        )
                        .await?;
                        return Ok(None);
                    }
                }
            } else {
                None
            };
            held_lease.activity = None;
            let startup = Instant::now();
            match backend
                .begin_capture(kind, dev_capture_injected && begin.dev_capture_injected)
                .await
            {
                Ok(()) => {
                    let completed = Instant::now();
                    #[cfg(test)]
                    let completed = match backend {
                        Backend::Dry(dry) => dry.capture_completed_at.take().unwrap_or(completed),
                        _ => completed,
                    };
                    if let Some(due) = self_due.or(promotion_due).filter(|due| completed >= *due) {
                        release_everything(backend, repeat, deadline, self_timeout, held_lease)
                            .await?;
                        tracing::warn!(
                            ?kind,
                            ?delivery_us,
                            remaining_us = due.saturating_duration_since(startup).as_micros(),
                            backend_us = completed.duration_since(startup).as_micros(),
                            "capture deadline expired during startup"
                        );
                        send_lease_error(
                            link,
                            "CAPTURE_FAILED",
                            "temporary capture deadline expired during startup",
                            begin.lease_id.clone(),
                        )
                        .await?;
                        return Ok(None);
                    }
                    if kind != input_model::CaptureKind::Observe {
                        held_lease.capture(begin.lease_id.clone(), kind);
                    }
                    if kind == input_model::CaptureKind::Observe {
                        report_physical(link, backend, held_lease).await?;
                    }
                    *self_timeout = self_due.map(|due| (due, begin.lease_id.clone()));
                    link.send(Msg::CaptureReady(CaptureReady {
                        lease_id: begin.lease_id.clone(),
                        kind: begin.kind,
                    }))
                    .await?;
                    if let Some(due) = self_due {
                        tracing::debug!(
                            ?delivery_us,
                            remaining_us = due.saturating_duration_since(startup).as_micros(),
                            backend_us = completed.duration_since(startup).as_micros(),
                            "temporary capture ready"
                        );
                    }
                }
                Err(detail) => {
                    tracing::error!(detail = detail.as_str(), "BeginCapture failed");
                    release_everything(backend, repeat, deadline, self_timeout, held_lease).await?;
                    batch.clear();
                    send_lease_error(link, "CAPTURE_FAILED", &detail, begin.lease_id.clone())
                        .await?;
                }
            }
        }
        Msg::EndCapture(end) => {
            // An empty lease rejects only a portal activation on a receiver;
            // its injection lease and repeat engine must continue unchanged.
            let capture_only = end.lease_id.is_empty();
            if !capture_only && !held_lease.matches(&end.lease_id) {
                return Ok(None);
            }
            held_lease.cancel_switch();
            if !capture_only {
                forget_capture_state(repeat, self_timeout);
            }
            match backend
                .end_capture(end.replay_buffered_locally, !capture_only)
                .await
            {
                Ok(released) => {
                    if !capture_only {
                        held_lease.take();
                    }
                    link.send(Msg::Released(Released {
                        lease_id: end.lease_id.clone(),
                        keys_released: released.keys,
                        buttons_released: released.buttons,
                    }))
                    .await?;
                }
                Err(detail) => {
                    if !capture_only {
                        release_everything(backend, repeat, deadline, self_timeout, held_lease)
                            .await?;
                    }
                    send_lease_error(link, "CAPTURE_FAILED", &detail, end.lease_id.clone()).await?;
                }
            }
        }
        Msg::PrepareInject(prepare) => {
            if !held_lease.prepare(&prepare.lease_id, prepare.issued_at_us) {
                send_lease_error(
                    link,
                    "CAPTURE_FAILED",
                    "stale or conflicting injection prepare",
                    prepare.lease_id.clone(),
                )
                .await?;
                return Ok(None);
            }
            stop_activity(backend, held_lease).await?;
            match backend.prepare_inject().await {
                // `ipc.proto` has no dedicated "ready to receive" reply, and the FSM's
                // `AgentEvent::Ready` is documented as «агент ответил `PrepareInject`»,
                // so the acknowledgement is `AgentReady`.
                Ok(()) => {
                    *deadline = None;
                    link.send(Msg::Ready(ready.to_ipc())).await?;
                }
                Err(detail) => {
                    release_everything(backend, repeat, deadline, self_timeout, held_lease).await?;
                    send_lease_error(link, "CAPTURE_FAILED", &detail, prepare.lease_id.clone())
                        .await?;
                }
            }
        }
        Msg::Inject(inject) => {
            if !held_lease.receiver
                || !held_lease.matches(&inject.lease_id)
                || deadline.is_none()
                || inject.input_batch_seq <= held_lease.last_seq
                || inject.events.is_empty()
                || inject.events.len() > 128
            {
                link.send(Msg::InjectResult(InjectResult {
                    lease_id: inject.lease_id.clone(),
                    input_batch_seq: inject.input_batch_seq,
                    os_error: "inactive, expired or stale input lease".to_owned(),
                    ..Default::default()
                }))
                .await?;
                return Ok(None);
            }
            let events: Vec<input_model::InputEvent> = inject
                .events
                .iter()
                .filter_map(backend::to_input_event)
                .collect();
            if events.len() != inject.events.len() {
                release_everything(backend, repeat, deadline, self_timeout, held_lease).await?;
                send_lease_error(
                    link,
                    "INJECTION_FAILED",
                    "invalid normalized input",
                    inject.lease_id.clone(),
                )
                .await?;
                return Ok(None);
            }
            if events.iter().any(|e| {
                matches!(
                    e,
                    input_model::InputEvent::Key { .. } | input_model::InputEvent::Button { .. }
                )
            }) {
                held_lease.keyboard.stop();
            }
            held_lease.last_seq = inject.input_batch_seq;
            let inject_started = Instant::now();
            let injected: Injected = backend.inject(&events).await;
            // Measure only the adapter call, before bookkeeping or IPC acknowledgement.
            let inject_completed = Instant::now();
            injection_metrics.record(
                inject_completed
                    .checked_duration_since(inject_started)
                    .and_then(|elapsed| u64::try_from(elapsed.as_micros()).ok()),
                events.len(),
                injected.applied,
                !injected.os_error.is_empty(),
            );
            // The engine follows what actually went to the OS: the most recent held key is
            // the one the OS would repeat.
            if injected.applied == events.len() && injected.os_error.is_empty() {
                if let Some(engine) = repeat.as_mut() {
                    engine.applied(&events, now);
                }
            } else {
                release_everything(backend, repeat, deadline, self_timeout, held_lease).await?;
            }
            batch.clear();
            injection_metrics.publish(false);
            link.send(Msg::InjectResult(InjectResult {
                lease_id: inject.lease_id.clone(),
                input_batch_seq: inject.input_batch_seq,
                applied_count: injected.applied as u32,
                os_error: injected.os_error,
                actual: injected.actual.map(|position| ipc::PointerAbs {
                    // The receiver resolves the display from its own zones/geometry;
                    // the normalised event carries no display id.
                    display_id: String::new(),
                    x: position.x,
                    y: position.y,
                }),
                applied_edges: backend.applied_edges(),
            }))
            .await?;
        }
        Msg::ArmDeadline(arm) => {
            if !held_lease.receiver || !held_lease.matches(&arm.lease_id) {
                return Ok(None);
            }
            let received_at = Instant::now();
            let due = deadline_at(
                received_at,
                ::ipc::clock::host_monotonic_us(),
                arm.deadline_us,
            );
            match due {
                Some(due) => {
                    *deadline = Some((due, arm.lease_id.clone()));
                }
                None => {
                    release_everything(backend, repeat, deadline, self_timeout, held_lease).await?;
                    link.send(Msg::DeadlineExpired(DeadlineExpired {
                        lease_id: arm.lease_id.clone(),
                    }))
                    .await?;
                }
            }
        }
        Msg::StopRepeat(stop) => {
            if !held_lease.receiver || !held_lease.matches(&stop.lease_id) {
                return Ok(None);
            }
            // AC-14 (`docs/03-architecture.md`, «Autorepeat при обрыве связи»): no input and
            // no renew for `repeat_guard_ms`. Software repeat stops its engine; native repeat
            // lets the held keys up, because the OS or the application owns that repeat and
            // releasing is the only way to stop it. The lease itself stays alive: a late
            // `LeaseRenew` may still arrive.
            // The branch is the *mode*, not whether a key happened to be repeating: with
            // software repeat there is no OS repeat to release, and with native repeat there
            // is nothing else that could stop it.
            match repeat.as_mut() {
                Some(engine) => {
                    engine.stop();
                    tracing::warn!(
                        repeats = engine.repeats(),
                        "repeat guard: software repeat stopped"
                    );
                }
                None => {
                    let released = backend
                        .release_session()
                        .await
                        .map_err(anyhow::Error::msg)?;
                    tracing::warn!(
                        keys = released.keys,
                        buttons = released.buttons,
                        lease = stop.lease_id.len(),
                        "repeat guard: held keys released (native repeat)"
                    );
                }
            }
        }
        Msg::ReleaseSession(release) => {
            if !held_lease.matches(&release.lease_id) {
                return Ok(None);
            }
            forget_lease_state(repeat, deadline, self_timeout, held_lease);
            let released = release_native(backend, false).await?;
            link.send(Msg::Released(Released {
                lease_id: release.lease_id.clone(),
                keys_released: released.keys,
                buttons_released: released.buttons,
            }))
            .await?;
        }
        Msg::QueryDisplays(_) => {
            // KVM-040: the backend enumerates its monitors; the revision only moves
            // when the set does, so core can tell a re-query from a hot-plug.
            let current = backend.displays().await;
            let report = displays.observe(&current);
            tracing::info!(
                displays = report.displays.len(),
                revision = report.local_revision,
                "display report"
            );
            link.send(Msg::Displays(report)).await?;
        }
        Msg::ForgetPortalGrants(_) => {
            backend.forget_portal_grants().await;
        }
        // ADR-008: the local selection is this agent's to own, and core hands over a payload
        // a peer sent (or the release of one). It is applied only once every chunk arrived and
        // the whole payload passed its sha256 and content-kind validation.
        Msg::SetClipboardText(set) => {
            handle_set_clipboard(link, backend, clipboard, set).await?;
        }
        #[cfg(target_os = "linux")]
        Msg::PortalClipboardPolicy(policy) => {
            if let Backend::Wayland(adapter) = backend {
                retire_local_copy(link, clipboard);
                clipboard.portal_generation = policy.generation;
                adapter.set_portal_read_policy(policy.enabled, policy.allow_unclassified_text);
            }
        }
        Msg::SetEffects(settings) => {
            backend.set_effects(settings.edge_effects, settings.hide_cursor);
        }
        Msg::EdgeFx(frame) => {
            if let Some(update) = decode_edge_fx(frame) {
                backend.edge_fx(&frame.display_id, update);
            }
        }
        Msg::Shutdown(_) => {
            retire_local_copy(link, clipboard);
            tracing::info!("shutdown requested by core");
            release_everything(backend, repeat, deadline, self_timeout, held_lease).await?;
            return Ok(Some(Stop::Shutdown));
        }
        // Commands unavailable in NORMAL and agent → core messages are protocol errors.
        _ => {
            send_error(link, "PROTOCOL", "unexpected message in NORMAL mode").await?;
        }
    }
    Ok(None)
}

/// Reject malformed cosmetic geometry before it can size an OS window.
fn decode_edge_fx(frame: &ipc::EdgeFx) -> Option<edgefx::Update> {
    use edgefx::{Edge, Target, Update};
    use ipc::EdgeFxKind;
    let kind = EdgeFxKind::try_from(frame.kind).ok()?;
    match kind {
        EdgeFxKind::EdgeFxClear => return Some(Update::Clear),
        EdgeFxKind::EdgeFxLeft => return Some(Update::Left),
        EdgeFxKind::EdgeFxCrossed if frame.display_id.is_empty() => {
            return Some(Update::Crossed(None));
        }
        _ => {}
    }
    let edge = match ipc::PortalEdge::try_from(frame.edge).ok()? {
        ipc::PortalEdge::Left => Edge::Left,
        ipc::PortalEdge::Right => Edge::Right,
        ipc::PortalEdge::Top => Edge::Top,
        ipc::PortalEdge::Bottom => Edge::Bottom,
        _ => return None,
    };
    if frame.display_id.is_empty()
        || ![frame.seg_start, frame.seg_end, frame.along, frame.distance]
            .iter()
            .all(|value| value.is_finite() && value.abs() <= 1_000_000.0)
        || frame.seg_start < 0.0
        || frame.seg_end <= frame.seg_start
        || !(frame.seg_start..=frame.seg_end).contains(&frame.along)
    {
        return None;
    }
    let target = Target {
        edge,
        start: frame.seg_start as f32,
        end: frame.seg_end as f32,
        along: frame.along as f32,
    };
    match kind {
        EdgeFxKind::EdgeFxProximity if frame.distance >= 0.0 => Some(Update::Proximity {
            target,
            distance: frame.distance as f32,
        }),
        EdgeFxKind::EdgeFxCrossed => Some(Update::Crossed(Some(target))),
        EdgeFxKind::EdgeFxEntered => Some(Update::Entered(target)),
        _ => None,
    }
}

/// The agent's clipboard state: the versions it speaks, and the transfer it is assembling.
///
/// ADR-008 asks for origin/version/hash so that an echo cannot become a loop. Core owns the
/// fan-out and its own echo history; this is the agent's half of the rule, one hop earlier:
/// what core sent is applied with core's `origin_version` remembered, and the *next* change
/// this node reports is numbered strictly above it.
struct ClipboardState {
    /// The `origin_version` the next `ClipboardChanged` carries.
    own_version: u64,
    /// Zero on backends without a negotiated portal read policy.
    portal_generation: u64,
    /// The `origin_version` core last asked this node to apply.
    applied_version: u64,
    /// The inbound transfer being assembled, if any. Only one at a time, per channel.
    inbound: Option<clipboard_wire::Inbound>,
    generation: u64,
    active: Option<ClipboardTask>,
    native_active: bool,
    pending: Option<ClipboardWork>,
    outbound: Option<LocalCopyProducer>,
    retired_through: Option<u64>,
    png_retired_through: Option<u64>,
}

impl ClipboardState {
    fn new() -> Self {
        ClipboardState {
            own_version: 0,
            portal_generation: 0,
            applied_version: 0,
            inbound: None,
            generation: 0,
            active: None,
            native_active: false,
            pending: None,
            outbound: None,
            retired_through: None,
            png_retired_through: None,
        }
    }

    async fn finished(&mut self) -> ClipboardFinished {
        let task = self.active.as_mut().expect("guarded active work");
        match (&mut task.handle).await {
            Ok(finished) => finished,
            Err(_) => ClipboardFinished::Applied {
                generation: task.generation,
                version: task.version,
                digest: task.digest.clone(),
                release: task.release,
                result: Err("CLIPBOARD_APPLY_FAILED: clipboard worker failed".to_owned()),
            },
        }
    }

    fn supersede(&mut self, version: u64) {
        self.generation = self.generation.wrapping_add(1);
        self.own_version = self.own_version.max(version);
        self.pending = None;
        self.inbound = None;
    }

    /// Records a version this node applied, so a later local change is numbered above it.
    fn applied(&mut self, origin_version: u64) {
        self.applied_version = origin_version;
        self.own_version = self.own_version.max(origin_version);
    }

    /// The version for the next change this node reports: strictly greater than every version
    /// applied here, so core can never mistake it for the payload it just sent.
    fn next_version(&mut self) -> u64 {
        self.own_version = self.own_version.max(self.applied_version) + 1;
        self.own_version
    }
}

/// One blocking preparation and one latest-value mailbox, never a task per copy.
struct LocalCopyProducer {
    latest: tokio::sync::watch::Sender<Option<Arc<LocalCopy>>>,
    task: tokio::task::JoinHandle<()>,
    kind: Option<clipboard::ContentKind>,
}

struct LocalCopy {
    generation: u64,
    portal_generation: u64,
    version: u64,
    content: Arc<clipboard::ClipboardContent>,
    markers: Vec<clipboard::Marker>,
}

impl LocalCopyProducer {
    fn new(sender: AgentSender) -> Self {
        let (latest, mut changes) = tokio::sync::watch::channel::<Option<Arc<LocalCopy>>>(None);
        let completed = latest.clone();
        let task = tokio::spawn(async move {
            'latest: loop {
                let copy = changes.borrow_and_update().clone();
                if let Some(copy) = copy {
                    let preparing = Arc::clone(&copy);
                    // The owned snapshot is immutable; hashing never runs on the input loop.
                    let prepared = tokio::task::spawn_blocking(move || {
                        clipboard_wire::frames(
                            Arc::clone(&preparing.content),
                            preparing.version,
                            &preparing.markers,
                        )
                    })
                    .await;
                    if changes.has_changed().unwrap_or(true) {
                        continue;
                    }
                    match prepared {
                        Ok(frames) => {
                            for mut frame in frames {
                                frame.portal_generation = copy.portal_generation;
                                tokio::select! {
                                    biased;
                                    changed = changes.changed() => {
                                        if changed.is_err() {
                                            return;
                                        }
                                        continue 'latest;
                                    }
                                    sent = sender.send_bulk(copy.generation, Msg::ClipboardChanged(frame)) => {
                                        if sent.is_err() {
                                            // The generation changes just before its mailbox;
                                            // wait for that update rather than losing the worker.
                                            if changes.changed().await.is_err() {
                                                return;
                                            }
                                            continue 'latest;
                                        }
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            let _ = sender
                                .send(Msg::Error(AgentError {
                                    lease_id: Vec::new(),
                                    code: "CLIPBOARD_INVALID".to_owned(),
                                    detail: "local clipboard preparation failed".to_owned(),
                                }))
                                .await;
                        }
                    }
                    // Retain only kind metadata after queueing the last bounded chunk.
                    completed.send_if_modified(|latest| {
                        if latest
                            .as_ref()
                            .is_some_and(|latest| latest.generation == copy.generation)
                        {
                            *latest = None;
                            true
                        } else {
                            false
                        }
                    });
                }
                if changes.changed().await.is_err() {
                    return;
                }
            }
        });
        Self {
            latest,
            task,
            kind: None,
        }
    }
}

impl Drop for LocalCopyProducer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn retire_local_copy<S: AsyncRead + AsyncWrite + Unpin>(
    link: &AgentSplit<S>,
    state: &mut ClipboardState,
) -> u64 {
    let generation = link.sender().replace_bulk();
    if let Some(producer) = &mut state.outbound {
        producer.latest.send_replace(None);
        producer.kind = None;
    }
    generation
}

// Keep failure identity outside the worker: a panic cannot return its own metadata.
struct ClipboardTask {
    handle: tokio::task::JoinHandle<ClipboardFinished>,
    generation: u64,
    version: u64,
    digest: Vec<u8>,
    release: bool,
    kind: Option<clipboard::ContentKind>,
    retired: bool,
}

enum ClipboardWork {
    Verify {
        generation: u64,
        inbound: clipboard_wire::Inbound,
        last: ipc::SetClipboardText,
    },
    Release {
        generation: u64,
        version: u64,
    },
}

enum ClipboardFinished {
    Verified {
        generation: u64,
        version: u64,
        digest: Vec<u8>,
        result: Result<clipboard::ClipboardContent, clipboard_wire::InboundError>,
    },
    Applied {
        generation: u64,
        version: u64,
        digest: Vec<u8>,
        release: bool,
        result: Result<backend::ClipboardApplyReceipt, String>,
    },
}

fn begin_native_clipboard(
    backend: &mut Backend,
    state: &mut ClipboardState,
    generation: u64,
    version: u64,
    digest: Vec<u8>,
    content: Option<clipboard::ClipboardContent>,
) {
    let kind = content.as_ref().map(clipboard::ClipboardContent::kind);
    let operation = backend.begin_set_clipboard(content);
    begin_native_clipboard_job(state, generation, version, digest, kind, operation);
}

fn begin_native_clipboard_job(
    state: &mut ClipboardState,
    generation: u64,
    version: u64,
    digest: Vec<u8>,
    kind: Option<clipboard::ContentKind>,
    operation: Result<backend::ClipboardApplyJob, String>,
) {
    let release = kind.is_none();
    state.native_active = true;
    state.active = Some(ClipboardTask {
        generation,
        version,
        digest: digest.clone(),
        release,
        kind,
        retired: false,
        handle: tokio::spawn(async move {
            let result = match operation {
                Ok(operation) => operation.await,
                Err(error) => Err(error),
            };
            ClipboardFinished::Applied {
                generation,
                version,
                digest,
                release,
                result,
            }
        }),
    });
}

fn start_clipboard_work(backend: &mut Backend, state: &mut ClipboardState) {
    if state.active.is_some() || state.native_active {
        return;
    }
    match state.pending.take() {
        Some(ClipboardWork::Verify {
            generation,
            inbound,
            last,
        }) => {
            state.active = Some(ClipboardTask {
                generation,
                version: last.origin_version,
                digest: last.sha256.clone(),
                release: false,
                kind: Some(inbound.kind()),
                retired: false,
                handle: tokio::task::spawn_blocking(move || {
                    let result = inbound.finish(&last);
                    ClipboardFinished::Verified {
                        generation,
                        version: last.origin_version,
                        digest: last.sha256,
                        result,
                    }
                }),
            });
        }
        Some(ClipboardWork::Release {
            generation,
            version,
        }) => {
            begin_native_clipboard(backend, state, generation, version, Vec::new(), None);
        }
        None => {}
    }
}

async fn complete_clipboard_work<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    state: &mut ClipboardState,
    finished: ClipboardFinished,
) -> anyhow::Result<()> {
    let retired = state.active.take().is_some_and(|task| task.retired);
    let current_generation = state.generation;
    let is_current = |generation| generation == current_generation && !retired;
    state.native_active = false;
    match finished {
        ClipboardFinished::Verified {
            generation,
            version,
            digest,
            result,
        } if is_current(generation) => match result {
            Ok(content) => {
                begin_native_clipboard(backend, state, generation, version, digest, Some(content))
            }
            Err(error) => send_error(link, error.code(), error.detail()).await?,
        },
        ClipboardFinished::Applied {
            generation,
            version,
            digest,
            release,
            result,
        } => {
            let (ok, detail) = match result {
                Ok(receipt) => {
                    backend.complete_clipboard_apply(receipt);
                    (true, String::new())
                }
                Err(detail) => (false, detail),
            };
            if is_current(generation) {
                if ok {
                    state.applied(version);
                }
                if release {
                    if !ok {
                        send_error(link, "CLIPBOARD_APPLY_FAILED", "clipboard release failed")
                            .await?;
                    }
                } else {
                    state.retired_through = Some(state.retired_through.unwrap_or(0).max(version));
                    link.send(Msg::ClipboardApplied(ipc::ClipboardApplied {
                        origin_version: version,
                        sha256: digest,
                        ok,
                        detail,
                    }))
                    .await?;
                }
            }
        }
        ClipboardFinished::Verified { .. } => {}
    }
    start_clipboard_work(backend, state);
    Ok(())
}

async fn cancel_clipboard_identity<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    version: u64,
    digest: Vec<u8>,
) -> anyhow::Result<()> {
    link.send(Msg::ClipboardApplied(ipc::ClipboardApplied {
        origin_version: version,
        sha256: digest,
        ok: false,
        detail: "CLIPBOARD_SUPERSEDED".to_owned(),
    }))
    .await?;
    Ok(())
}

/// Retire before dropping payloads; the two monotonic floors bound discarded IPC tails.
async fn cancel_clipboard_work<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    state: &mut ClipboardState,
    png_only: bool,
) -> anyhow::Result<()> {
    let matches_kind = |kind| !png_only || kind == Some(clipboard::ContentKind::Png);
    let mut identities = [None, None, None];
    if state
        .inbound
        .as_ref()
        .is_some_and(|inbound| matches_kind(Some(inbound.kind())))
    {
        let inbound = state.inbound.take().expect("matched inbound");
        identities[0] = Some((inbound.origin_version(), Vec::new()));
    }
    if matches!(&state.pending, Some(ClipboardWork::Verify { inbound, .. }) if matches_kind(Some(inbound.kind())))
    {
        if let Some(ClipboardWork::Verify { last, .. }) = state.pending.take() {
            identities[1] = Some((last.origin_version, last.sha256));
        }
    }
    if let Some(task) = &mut state.active {
        if !task.release
            && !task.retired
            && matches_kind(task.kind)
            && !(png_only && state.native_active)
        {
            task.retired = true;
            identities[2] = Some((task.version, task.digest.clone()));
        }
    }
    for (version, digest) in identities.into_iter().flatten() {
        let floor = if png_only {
            &mut state.png_retired_through
        } else {
            &mut state.retired_through
        };
        *floor = Some(floor.unwrap_or(0).max(version));
        cancel_clipboard_identity(link, version, digest).await?;
    }
    Ok(())
}

async fn supersede_clipboard<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    state: &mut ClipboardState,
    version: u64,
) -> anyhow::Result<()> {
    cancel_clipboard_work(link, state, false).await?;
    state.supersede(version);
    Ok(())
}

async fn revoke_png<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    state: &mut ClipboardState,
    version: u64,
) -> anyhow::Result<()> {
    let local_png = state
        .outbound
        .as_ref()
        .is_some_and(|producer| producer.kind == Some(clipboard::ContentKind::Png));
    if local_png {
        retire_local_copy(link, state);
    }
    let known = state
        .inbound
        .as_ref()
        .is_some_and(|inbound| inbound.origin_version() == version)
        || matches!(&state.pending, Some(ClipboardWork::Verify { last, .. }) if last.origin_version == version)
        || state
            .active
            .as_ref()
            .is_some_and(|task| task.version == version)
        || state.retired_through.is_some_and(|floor| version <= floor)
        || state
            .png_retired_through
            .is_some_and(|floor| version <= floor);
    cancel_clipboard_work(link, state, true).await?;
    if version > 0 && !known {
        state.png_retired_through = Some(state.png_retired_through.unwrap_or(0).max(version));
        cancel_clipboard_identity(link, version, Vec::new()).await?;
    }
    Ok(())
}

/// Applies one `SetClipboardText` frame from core.
///
/// Chunks fix version, MIME and size; completion verifies size, digest and content bytes.
/// Invalid input returns `AgentError` without touching the selection. The backend then
/// reports native success or failure through `ClipboardApplied` with the same version/hash.
/// `chunk_count == 0` releases the selection, without an apply ACK, except `image/png`:
/// that command cancels only pre-native PNG work and never changes the native selection.
async fn handle_set_clipboard<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    state: &mut ClipboardState,
    set: &ipc::SetClipboardText,
) -> anyhow::Result<()> {
    let png_only_release = set.chunk_count == 0 && set.mime == clipboard::IMAGE_MIME;
    if set.chunk_count > 0
        && (state
            .retired_through
            .is_some_and(|floor| set.origin_version <= floor)
            || (set.mime == clipboard::IMAGE_MIME
                && state
                    .png_retired_through
                    .is_some_and(|floor| set.origin_version <= floor)))
    {
        return Ok(());
    }
    if !png_only_release && (set.chunk_count == 0 || set.chunk_index == 0) {
        retire_local_copy(link, state);
    }
    if set.chunk_count == 0 {
        if !png_only_release {
            supersede_clipboard(link, state, set.origin_version).await?;
        }
        if !set.data.is_empty() || !set.sha256.is_empty() {
            send_error(
                link,
                "CLIPBOARD_INVALID",
                "clipboard release must not carry a payload",
            )
            .await?;
            return Ok(());
        }
        if !backend.clipboard_available() {
            send_error(
                link,
                "CLIPBOARD_DISABLED",
                "this session has no local clipboard",
            )
            .await?;
            return Ok(());
        }
        if png_only_release {
            revoke_png(link, state, set.origin_version).await?;
            return Ok(());
        }
        state.pending = Some(ClipboardWork::Release {
            generation: state.generation,
            version: set.origin_version,
        });
        start_clipboard_work(backend, state);
        return Ok(());
    }
    if set.chunk_index == 0 {
        supersede_clipboard(link, state, set.origin_version).await?;
    }
    if state.inbound.is_none() {
        match clipboard_wire::Inbound::start(set) {
            Ok(inbound) => state.inbound = Some(inbound),
            Err(error) => {
                send_error(link, error.code(), error.detail()).await?;
                return Ok(());
            }
        }
    }
    match state.inbound.as_mut().expect("opened above").push(set) {
        Err(error) => {
            state.inbound = None;
            send_error(link, error.code(), error.detail()).await?;
        }
        Ok(clipboard_wire::Progress::NeedMore) => {}
        Ok(clipboard_wire::Progress::Ready) => {
            state.pending = Some(ClipboardWork::Verify {
                generation: state.generation,
                inbound: state.inbound.take().expect("checked above"),
                last: set.clone(),
            });
            start_clipboard_work(backend, state);
        }
    }
    Ok(())
}

async fn report_clipboard_change<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    state: &mut ClipboardState,
    change: Result<Option<ClipboardChange>, clipboard::ClipboardError>,
) -> anyhow::Result<()> {
    match change {
        Ok(Some(change)) => send_clipboard_change(link, state, change).await,
        Ok(None) => Ok(()),
        // A native file-list selection supersedes text without offering its
        // fallback path and without labelling the user's file a secret.
        Err(clipboard::ClipboardError::Superseded) => invalidate_clipboard_carry(link, state).await,
        Err(error) => {
            invalidate_clipboard_carry(link, state).await?;
            send_error(link, error.code(), "the local clipboard text was refused").await
        }
    }
}

/// A refused local copy still supersedes the old carry, without disclosing its payload.
async fn invalidate_clipboard_carry<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    state: &mut ClipboardState,
) -> anyhow::Result<()> {
    retire_local_copy(link, state);
    supersede_clipboard(link, state, 0).await?;
    link.send(Msg::ClipboardChanged(ipc::ClipboardChanged {
        origin_version: state.next_version(),
        portal_generation: state.portal_generation,
        // Core rejects this non-payload frame and clears the previous carry.
        chunk_count: 0,
        ..Default::default()
    }))
    .await?;
    Ok(())
}

/// Reports one local clipboard change to core, in frames that fit an IPC frame.
///
/// `size_bytes` and the markers travel on every chunk and the `sha256` on the last one, which
/// is what core's assembly verifies before it offers anything to a peer. The text is never
/// logged — only its size, the chunk count and how many markers came with it.
async fn send_clipboard_change<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    state: &mut ClipboardState,
    change: ClipboardChange,
) -> anyhow::Result<()> {
    let bytes = change.content.len();
    // The 1 MiB limit is *core's* policy — it is the side that can answer `CLIPBOARD_TOO_LARGE`
    // and that knows `[clipboard].max_bytes` — so a copy over it is still reported. What the
    // agent owns is the framing: beyond `MAX_CHUNKS` frames of `CHUNK_BYTES` each,
    // only a payload-free invalidation reaches core.
    let ceiling =
        clipboard_wire::max_chunks(change.content.kind()) as usize * clipboard_wire::CHUNK_BYTES;
    if bytes > ceiling {
        tracing::warn!(
            bytes,
            limit = ceiling,
            "clipboard payload beyond the IPC framing ceiling; not offering it"
        );
        return invalidate_clipboard_carry(link, state).await;
    }
    supersede_clipboard(link, state, 0).await?;
    let version = state.next_version();
    let generation = retire_local_copy(link, state);
    tracing::info!(
        version,
        bytes,
        chunks = clipboard_wire::chunk_count(bytes),
        markers = change.markers.len(),
        "offering a local clipboard change"
    );
    let producer = state
        .outbound
        .get_or_insert_with(|| LocalCopyProducer::new(link.sender()));
    producer.kind = Some(change.content.kind());
    producer.latest.send_replace(Some(Arc::new(LocalCopy {
        generation,
        portal_generation: state.portal_generation,
        version,
        content: Arc::new(change.content),
        markers: change.markers,
    })));
    Ok(())
}

async fn flush_captured<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    batch: &mut Vec<LocalEvent>,
    at_edge: &mut bool,
    activation: &mut Option<ipc::PortalActivation>,
    last_log: &mut Option<u64>,
    now: u64,
    hook_edges: Option<ipc::EdgeCounters>,
) -> anyhow::Result<()> {
    if batch.is_empty() && !*at_edge {
        return Ok(());
    }
    let events = std::mem::take(batch);
    let edge = std::mem::take(at_edge);
    if last_log.is_none_or(|last| now.saturating_sub(last) >= 1_000) {
        *last_log = Some(now);
        let mut keys = 0;
        let mut pointers = 0;
        let mut buttons = 0;
        let mut scrolls = 0;
        for event in &events {
            match backend::to_input_event(event) {
                Some(input_model::InputEvent::Key { .. }) => keys += 1,
                Some(
                    input_model::InputEvent::PointerAbsolute(_)
                    | input_model::InputEvent::PointerRelative { .. },
                ) => pointers += 1,
                Some(input_model::InputEvent::Button { .. }) => buttons += 1,
                Some(input_model::InputEvent::Scroll { .. }) => scrolls += 1,
                None => {}
            }
        }
        tracing::info!(
            events = events.len(),
            keys,
            pointers,
            buttons,
            scrolls,
            at_edge = edge,
            "agent CapturedBatch"
        );
    }
    link.send(Msg::Captured(CapturedBatch {
        events,
        at_edge: edge,
        activation: activation.take(),
        hook_edges,
    }))
    .await?;
    Ok(())
}

/// A burst never waits for another sample. Preserve intermediate positions for
/// edge detection, stop at the first discrete event and yield to IPC every 32.
fn drain_ready_motion(
    mut event: Option<Event>,
    batch: &mut Vec<LocalEvent>,
    mut next: impl FnMut() -> Option<Event>,
) -> Option<Event> {
    while let Some(Event::Input(input @ input_model::InputEvent::PointerAbsolute(_))) = event {
        if let Some(sample) = crate::events::to_local_event(&input, monotonic_us()) {
            batch.push(sample);
        }
        if batch.len() >= 32 {
            return None;
        }
        event = next();
    }
    event
}

/// Handles one backend event.
#[allow(clippy::too_many_arguments)]
async fn handle_backend_event<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &mut Backend,
    repeat: &mut Option<crate::repeat::SoftwareRepeat>,
    deadline: &mut Option<(Instant, Vec<u8>)>,
    self_timeout: &mut Option<(Instant, Vec<u8>)>,
    event: Event,
    held_lease: &mut HeldLease,
    batch: &mut Vec<LocalEvent>,
    at_edge: &mut bool,
    pending_activation: &mut Option<ipc::PortalActivation>,
) -> anyhow::Result<()> {
    match event {
        Event::Input(input) => {
            held_lease.physical.apply(&input);
            if let Some(watch) = &mut held_lease.activity {
                if watch.generation != 0
                    && watch.observe(input, Instant::now())
                    && backend
                        .physical_pressed(&held_lease.physical)
                        .is_some_and(|p| p.is_empty())
                {
                    // A generation emits once. Keep consuming locally until core
                    // replaces this watch or explicitly stops it.
                    let generation = std::mem::take(&mut watch.generation);
                    link.send(Msg::LocalActivity(ipc::LocalActivity {
                        generation,
                        observed_us: monotonic_us(),
                    }))
                    .await?;
                }
                return Ok(());
            }
            if matches!(
                input,
                input_model::InputEvent::Key { .. } | input_model::InputEvent::Button { .. }
            ) {
                report_physical(link, backend, held_lease).await?;
            }
            match crate::events::to_local_event(&input, monotonic_us()) {
                Some(event) => batch.push(event),
                None => tracing::trace!("event has no wire form and was dropped"),
            }
        }
        Event::EdgePressure { dx, dy } => {
            // Observe is intentionally outside a lease. Neither a preparing
            // nor a committed source may replay an old boundary hint.
            if held_lease.is_none() && !held_lease.receiver && held_lease.activity.is_none() {
                batch.push(ipc::LocalEvent {
                    monotonic_us: monotonic_us(),
                    ev: Some(ipc::local_event::Ev::Pressure(ipc::EdgePressure { dx, dy })),
                });
            }
        }
        Event::AtEdge {
            barrier_id,
            activation,
        } => {
            // `docs/05-protocol.md`: the source's `CapturedBatch` with `at_edge` is what
            // opens a transition. On a Wayland source this is the only edge signal
            // there is, because the compositor diverts the pointer at the barrier.
            *at_edge = true;
            // Seed before any subsequent integrated remote motion, even if the
            // preparing buffer is later cleared by BeginCapture.
            if let Some(position) = activation.position.as_ref() {
                if let Some(seed) = crate::events::to_local_event(
                    &input_model::InputEvent::PointerAbsolute(input_model::Position::new(
                        position.x, position.y,
                    )),
                    monotonic_us(),
                ) {
                    batch.push(seed);
                }
            }
            *pending_activation = Some(activation);
            tracing::info!(barrier_id, "the pointer reached the edge; telling core");
        }
        Event::PortalGrant(grant) => {
            // Core owns `portal-restore.toml`; the agent only hands the token over.
            tracing::info!(
                interface = grant.portal_interface.as_str(),
                "reporting a fresh portal restore token to core"
            );
            link.send(Msg::PortalGrant(PortalGrantChanged {
                grant: Some(grant),
                revoked: false,
            }))
            .await?;
        }
        #[cfg(target_os = "linux")]
        Event::HotkeysResult(result) => {
            held_lease.cancel_switch();
            link.send(Msg::HotkeysResult(result)).await?;
        }
        Event::HotkeyPressed {
            action: action @ (config::HotkeyAction::SwitchNext | config::HotkeyAction::ArmEdge),
            issued_at,
        } => {
            let due = issued_at + SWITCH_RELEASE_WINDOW;
            let now = Instant::now();
            if held_lease.can_switch()
                && issued_at <= now
                && now < due
                && held_lease
                    .switch_cancelled_at
                    .is_none_or(|cancelled| issued_at > cancelled)
                && held_lease.switch_pending.is_none()
            {
                held_lease.switch_pending = Some((due, action));
            }
        }
        Event::HotkeyPressed { action, .. } => {
            link.send(Msg::HotkeyPressed(ipc::HotkeyPressed {
                action: action.ipc() as i32,
            }))
            .await?;
        }
        Event::Resumed => {
            // The terminal watermark also fences a Prepare issued before sleep
            // when no lease had reached this process yet. Never replay that input.
            batch.clear();
            *at_edge = false;
            *pending_activation = None;
            let lease_id = forget_lease_state(repeat, deadline, self_timeout, held_lease);
            let released = release_native(backend, false).await?;
            tracing::info!(
                keys = released.keys,
                buttons = released.buttons,
                "input released after system sleep"
            );
            let event = |kind: ipc::SessionEventKind| {
                Msg::SessionEvent(ipc::SessionEvent { kind: kind as i32 })
            };
            link.send(event(ipc::SessionEventKind::SessionEventSuspend))
                .await?;
            if let Some(lease_id) = lease_id {
                link.send(Msg::Released(Released {
                    lease_id,
                    keys_released: released.keys,
                    buttons_released: released.buttons,
                }))
                .await?;
            }
            link.send(event(ipc::SessionEventKind::SessionEventResume))
                .await?;
        }
        Event::Emergency => {
            // Never flush pre-emergency input after returning control locally.
            batch.clear();
            *at_edge = false;
            *pending_activation = None;
            // Rule 3: agent restores local control itself, then tells core.
            tracing::warn!("emergency combination: releasing local capture");
            let lease_id = release_everything(backend, repeat, deadline, self_timeout, held_lease)
                .await?
                .unwrap_or_default();
            link.send(Msg::Emergency(EmergencyFired { lease_id }))
                .await?;
        }
        Event::LocalTakeover {
            reason,
            distance_px,
        } => {
            // Rule 9 (KVM-035): «физическое … событие при активном inject →
            // `LocalInputDetected`. Agent сам освобождает ledger». The order matters: this
            // machine's keys and buttons are released *before* core hears about it, so the
            // user who just reached for the keyboard finds it working.
            tracing::warn!(
                reason,
                distance_px = ?distance_px,
                "physical input on the receiver: releasing the lease locally"
            );
            let lease_id = release_everything(backend, repeat, deadline, self_timeout, held_lease)
                .await?
                .unwrap_or_default();
            link.send(Msg::LocalInput(ipc::LocalInputDetected { lease_id }))
                .await?;
        }
        Event::QueueOverflow => {
            // Rule 2: the agent ends capture itself and reports the overflow.
            tracing::error!("capture queue overflow; ending capture");
            batch.clear();
            *at_edge = false;
            *pending_activation = None;
            let lease_id = release_everything(backend, repeat, deadline, self_timeout, held_lease)
                .await?
                .unwrap_or_default();
            send_lease_error(link, "QUEUE_OVERFLOW", "capture queue overflowed", lease_id).await?;
        }
        Event::Failed { code, detail } => {
            tracing::error!(
                code,
                detail = detail.as_str(),
                "input backend failed; ending the lease"
            );
            batch.clear();
            *at_edge = false;
            *pending_activation = None;
            let lease_id =
                forget_lease_state(repeat, deadline, self_timeout, held_lease).unwrap_or_default();
            // The loss must reach core even if the closed device cannot confirm cleanup.
            let cleanup = release_native(backend, true).await;
            send_lease_error(link, code, &detail, lease_id).await?;
            cleanup?;
        }
    }
    Ok(())
}

/// Forgets the capture-side state a release ends: the repeat engine's slot and the
/// `TEMPORARY` self-timeout (batch-3 audit, F12).
///
/// The engine is the piece every release path has to clear: it holds the key the OS is
/// repeating for us, so a release that leaves it armed injects a fresh down for a key it has
/// just released — and, with no core left to send `StopRepeat`, keeps doing it for ever. The
/// injection deadline and the held lease belong to the *lease*, not to the capture, and an
/// `EndCapture` must not touch them.
fn forget_capture_state(
    repeat: &mut Option<crate::repeat::SoftwareRepeat>,
    self_timeout: &mut Option<(Instant, Vec<u8>)>,
) {
    if let Some(engine) = repeat.as_mut() {
        engine.resume();
    }
    *self_timeout = None;
}

/// Forgets the state a *lease* release ends: everything [`forget_capture_state`] clears, plus
/// the injection deadline and the held lease (batch-3 audit, F12).
///
/// Returns the lease that was held, for the frame that reports the release.
fn forget_lease_state(
    repeat: &mut Option<crate::repeat::SoftwareRepeat>,
    deadline: &mut Option<(Instant, Vec<u8>)>,
    self_timeout: &mut Option<(Instant, Vec<u8>)>,
    held_lease: &mut HeldLease,
) -> Option<Vec<u8>> {
    forget_capture_state(repeat, self_timeout);
    *deadline = None;
    held_lease.take()
}

/// Capture and ledger both go, in that order (rule 8 for lock/suspend, rule 10 for
/// portal sessions), and so does every piece of session state that goes with them.
///
/// The single release entry point for the paths that end a *session* (core silence, the
/// shutdown frame, an emergency, a receiver takeover) — see [`forget_lease_state`] for why one
/// place matters (batch-3 audit, F12).
async fn release_everything(
    backend: &mut Backend,
    repeat: &mut Option<crate::repeat::SoftwareRepeat>,
    deadline: &mut Option<(Instant, Vec<u8>)>,
    self_timeout: &mut Option<(Instant, Vec<u8>)>,
    held_lease: &mut HeldLease,
) -> anyhow::Result<Option<Vec<u8>>> {
    let lease = forget_lease_state(repeat, deadline, self_timeout, held_lease);
    let released = release_native(backend, true).await?;
    tracing::info!(
        keys = released.keys,
        buttons = released.buttons,
        "session-owned state released"
    );
    Ok(lease)
}

async fn release_native(
    backend: &mut Backend,
    replay_buffered_locally: bool,
) -> anyhow::Result<backend::Released> {
    let capture = backend.end_capture(replay_buffered_locally, false).await;
    let released = backend.release_session().await;
    if let Err(error) = &capture {
        tracing::warn!(%error, "capture teardown failed");
    }
    if let Err(error) = &released {
        tracing::warn!(%error, "synthetic input release failed");
    }
    capture.map_err(anyhow::Error::msg)?;
    released.map_err(anyhow::Error::msg)
}

async fn send_error<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    code: &str,
    detail: &str,
) -> anyhow::Result<()> {
    send_lease_error(link, code, detail, Vec::new()).await
}

async fn send_lease_error<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    code: &str,
    detail: &str,
    lease_id: Vec<u8>,
) -> anyhow::Result<()> {
    link.send(Msg::Error(AgentError {
        lease_id,
        code: code.to_owned(),
        detail: detail.to_owned(),
    }))
    .await?;
    Ok(())
}

async fn report_physical<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &Backend,
    held: &HeldLease,
) -> anyhow::Result<()> {
    let pressed = backend.physical_pressed(&held.physical);
    let known = pressed.is_some();
    let pressed = pressed.unwrap_or_default();
    link.send(Msg::PhysicalPressed(ipc::PhysicalPressed {
        keys: pressed
            .keys
            .into_iter()
            .map(|key| ipc::HidKey {
                usage_page: u32::from(key.page),
                usage: u32::from(key.usage),
                down: true,
            })
            .collect(),
        buttons: pressed
            .buttons
            .into_iter()
            .map(|button| button as u32)
            .collect(),
        known,
    }))
    .await?;
    Ok(())
}

async fn service_pending_switch<S: AsyncRead + AsyncWrite + Unpin>(
    link: &mut AgentSplit<S>,
    backend: &Backend,
    held: &mut HeldLease,
) -> anyhow::Result<()> {
    let Some((due, action)) = held.switch_pending else {
        return Ok(());
    };
    if Instant::now() >= due || !held.can_switch() {
        held.cancel_switch();
        return Ok(());
    }
    match backend.physical_pressed(&held.physical) {
        None => {
            held.cancel_switch();
            send_error(
                link,
                "PHYSICAL_STATE_UNAVAILABLE",
                "Outgoing input disabled: complete physical pressed state is unavailable",
            )
            .await?;
        }
        Some(pressed) if pressed.is_empty() => {
            held.cancel_switch();
            report_physical(link, backend, held).await?;
            link.send(Msg::HotkeyPressed(ipc::HotkeyPressed {
                action: action.ipc() as i32,
            }))
            .await?;
        }
        Some(_) => {}
    }
    Ok(())
}

fn now_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// Rule 6's watchdog, clocked from `now_ms` — the moment the agent became ready.
///
/// The attach, the token check and the platform probe all happen before the agent's
/// first frame can be expected, and on a loaded machine they outlast the whole silence
/// limit (measured on CI: over 300 ms between the attach and `AgentReady`). Counting
/// that as core silence is the false release of CI-38220074904 — the bootstrap worker
/// saw «core silent past the limit; releasing locally silence_ms=305» on the agent side
/// of the same failure. Rule 6 is scoped to `REMOTE` («Core молчит в REMOTE дольше
/// `core_silence_ms` … → agent выполняет release и Local»): before `AgentReady` the
/// agent holds no capture, so the clock starts here and the frames core already sent
/// reset it as the loop begins.
///
/// `now_ms` is the elapsed value of the session's own `started` at this point, so the
/// watchdog and the loop share one clock.
fn watchdog_at_ready(core_silence_ms: u32, now_ms: u64) -> Watchdog {
    match Watchdog::for_core_silence_ms(core_silence_ms, now_ms) {
        Ok(watchdog) => watchdog,
        Err(error) => {
            tracing::warn!(
                %error,
                "AgentAttach.core_silence_ms outside 200..=500; using the default"
            );
            Watchdog::for_core_silence_ms(::ipc::DEFAULT_CORE_SILENCE_MS, now_ms)
                .expect("the default core_silence_ms is in range")
        }
    }
}

#[cfg(test)]
mod watchdog_start_tests {
    use super::{rearm_after_loop_stall, watchdog_at_ready};

    /// The CI-38220074904 failure, in integers: the backend probe takes longer than the
    /// whole silence limit, and that must not read as core silence.
    #[test]
    fn the_silence_clock_starts_when_the_agent_is_ready_not_at_the_attach() {
        // The attach is t = 0; the probe (a `spawn_blocking` snapshot plus the backend's
        // own setup) finishes at t = 700, past the 300 ms limit.
        let watchdog = watchdog_at_ready(300, 700);

        assert_eq!(watchdog.silence_ms(700), 0, "the clock starts at ready");
        assert!(
            !watchdog.silence_exceeded(700),
            "a slow start is not silence"
        );
        // Rule 6 from ready onwards: the limit is the limit.
        assert!(
            !watchdog.silence_exceeded(1_000),
            "300 ms of silence is the limit"
        );
        assert!(
            watchdog.silence_exceeded(1_001),
            "and one more millisecond is not"
        );
    }

    /// A config value the schema rejects falls back to the default rather than to a
    /// watchdog that would release on every loop iteration.
    #[test]
    fn an_out_of_range_limit_falls_back_to_the_default() {
        let watchdog = watchdog_at_ready(1_000, 500);
        assert_eq!(watchdog.silence_limit_ms(), 300, "the documented default");
        assert_eq!(watchdog.silence_ms(500), 0);
        assert!(!watchdog.silence_exceeded(800));
        assert!(watchdog.silence_exceeded(801));
    }

    #[test]
    fn a_late_local_turn_rearms_only_at_half_the_silence_window() {
        let mut watchdog = watchdog_at_ready(300, 0);
        rearm_after_loop_stall(&mut watchdog, 5, 154);
        assert_eq!(watchdog.silence_ms(154), 154);
        rearm_after_loop_stall(&mut watchdog, 5, 155);
        assert_eq!(watchdog.silence_ms(155), 0);
        assert!(!watchdog.silence_exceeded(455));
        assert!(watchdog.silence_exceeded(456));
    }

    #[test]
    fn timely_turns_do_not_excuse_a_silent_core() {
        let mut watchdog = watchdog_at_ready(300, 0);
        for now in (5..=305).step_by(5) {
            rearm_after_loop_stall(&mut watchdog, now, now);
        }
        assert!(watchdog.silence_exceeded(305));
    }
}

/// Same-host diagnostic epoch; zero retains the IPC contract's unknown sentinel.
fn monotonic_us() -> u64 {
    ::ipc::clock::host_monotonic_us().unwrap_or(0)
}

// Kept local: the input agent must not depend on the network transport crate.
#[derive(Clone)]
struct InjectDurations {
    bins: [u64; 193],
    count: u64,
    unknown: u64,
    sum_us: u64,
    max_us: u64,
    stalls: u64,
    stall_total_us: u64,
    successful: u64,
    partial: u64,
    failed: u64,
}

impl Default for InjectDurations {
    fn default() -> Self {
        Self {
            bins: [0; 193],
            count: 0,
            unknown: 0,
            sum_us: 0,
            max_us: 0,
            stalls: 0,
            stall_total_us: 0,
            successful: 0,
            partial: 0,
            failed: 0,
        }
    }
}

impl InjectDurations {
    fn record(&mut self, duration: Option<u64>, offered: usize, applied: usize, error: bool) {
        let outcome = if applied > 0 && applied < offered {
            &mut self.partial
        } else if error || applied < offered {
            &mut self.failed
        } else {
            &mut self.successful
        };
        *outcome = outcome.saturating_add(1);
        let Some(value) = duration else {
            self.unknown = self.unknown.saturating_add(1);
            return;
        };
        let index = if value == 0 {
            0
        } else {
            let power = 63 - value.leading_zeros() as usize;
            let base = 1u64 << power;
            let sub = (u128::from(value - base) * 8 / u128::from(base)) as usize;
            (1 + power * 8 + sub).min(192)
        };
        self.bins[index] = self.bins[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.sum_us = self.sum_us.saturating_add(value);
        self.max_us = self.max_us.max(value);
        if value > 50_000 {
            self.stalls = self.stalls.saturating_add(1);
            self.stall_total_us = self.stall_total_us.saturating_add(value);
        }
    }

    fn quantile(&self, percentile: u64) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        let rank = (u128::from(self.count) * u128::from(percentile)).div_ceil(100);
        let mut seen = 0u128;
        for (index, count) in self.bins.iter().enumerate() {
            seen += u128::from(*count);
            if seen >= rank {
                return Some(if index == 0 {
                    0
                } else if index == 192 {
                    self.max_us
                } else {
                    let base = 1u64 << ((index - 1) / 8);
                    let sub = ((index - 1) % 8) as u64;
                    (base + (base * (sub + 1)).div_ceil(8) - 1).min(self.max_us)
                });
            }
        }
        Some(self.max_us)
    }

    fn publish(&self, scope: &'static str, final_snapshot: bool) {
        tracing::info!(
            stage = "inject_local_us", scope, final_snapshot,
            count = self.count, unknown_count = self.unknown, sum_us = self.sum_us,
            p50_us = ?self.quantile(50), p95_us = ?self.quantile(95),
            p99_us = ?self.quantile(99),
            max_us = ?(self.count != 0).then_some(self.max_us),
            over_50ms = self.stalls, stall_total_us = self.stall_total_us,
            successful = self.successful, partial = self.partial, failed = self.failed,
            "input duration metrics"
        );
    }
}

struct InjectionMetrics {
    window: InjectDurations,
    lifetime: InjectDurations,
    started: Instant,
}

impl Default for InjectionMetrics {
    fn default() -> Self {
        Self {
            window: InjectDurations::default(),
            lifetime: InjectDurations::default(),
            started: Instant::now(),
        }
    }
}

impl InjectionMetrics {
    fn record(&mut self, duration: Option<u64>, offered: usize, applied: usize, error: bool) {
        self.window.record(duration, offered, applied, error);
        self.lifetime.record(duration, offered, applied, error);
    }

    fn publish(&mut self, final_snapshot: bool) {
        if !final_snapshot && self.started.elapsed() < Duration::from_secs(10) {
            return;
        }
        self.window.publish("window", final_snapshot);
        self.lifetime.publish("lifetime", final_snapshot);
        self.window = InjectDurations::default();
        self.started = Instant::now();
    }
}

impl Drop for InjectionMetrics {
    fn drop(&mut self) {
        self.publish(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injection_duration_histogram_tracks_completion_outcomes_and_unknown() {
        let mut metrics = InjectionMetrics::default();
        metrics.record(None, 1, 0, true);
        metrics.record(Some(0), 1, 1, false);
        metrics.record(Some(50_000), 2, 1, true);
        metrics.record(Some(50_001), 1, 1, false);
        assert_eq!(metrics.window.bins.len(), 193);
        assert_eq!(metrics.window.count, 3);
        assert_eq!(metrics.window.unknown, 1);
        assert_eq!(metrics.window.successful, 2);
        assert_eq!(metrics.window.partial, 1);
        assert_eq!(metrics.window.failed, 1);
        assert_eq!(metrics.window.stalls, 1);
        assert_eq!(metrics.window.stall_total_us, 50_001);
        assert!(metrics.window.quantile(95).unwrap() >= 50_001);
        metrics.publish(true);
        assert_eq!(metrics.window.quantile(50), None);
        assert_eq!(metrics.lifetime.count, 3);
    }

    #[test]
    fn cosmetic_frames_reject_invalid_geometry_but_allow_clear_and_targetless_crossing() {
        let mut frame = ipc::EdgeFx {
            kind: ipc::EdgeFxKind::EdgeFxEntered as i32,
            display_id: "display".to_owned(),
            edge: ipc::PortalEdge::Left as i32,
            seg_start: 0.0,
            seg_end: 1080.0,
            along: 500.0,
            ..Default::default()
        };
        assert!(matches!(
            decode_edge_fx(&frame),
            Some(edgefx::Update::Entered(_))
        ));
        frame.seg_end = f64::INFINITY;
        assert!(decode_edge_fx(&frame).is_none());
        frame.kind = ipc::EdgeFxKind::EdgeFxClear as i32;
        assert_eq!(decode_edge_fx(&frame), Some(edgefx::Update::Clear));
        frame.kind = ipc::EdgeFxKind::EdgeFxCrossed as i32;
        frame.display_id.clear();
        assert_eq!(decode_edge_fx(&frame), Some(edgefx::Update::Crossed(None)));
    }
    use crate::backend::BackendKindArg;
    use clipboard::Marker;
    use std::path::PathBuf;
    use tokio::io::duplex;

    const HOTKEY: &str = "Ctrl+Alt+Shift+F12";

    struct FailWrites(tokio::io::DuplexStream);

    impl AsyncRead for FailWrites {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for FailWrites {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::other("forced IPC write failure")))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn session_write_failure_releases_capture_and_returns_error() {
        let harness = Harness::new().await;
        let mut backend = harness.backend;
        let ready = harness.ready;
        let (agent_io, core_io) = duplex(4096);
        let mut agent = AgentLink::new(FailWrites(agent_io), FRAME_MAJOR, FRAME_MINOR).into_split();
        let mut core = AgentLink::new(core_io, FRAME_MAJOR, FRAME_MINOR);
        core.send(Msg::BeginCapture(ipc::BeginCapture {
            kind: ipc::CaptureKind::Temporary as i32,
            lease_id: lease(1),
            self_deadline_us: host_after_ms(400),
            dev_capture_injected: false,
            issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
        }))
        .await
        .unwrap();
        let mut watchdog = watchdog_at_ready(500, 0);
        let result = run_session(
            &mut agent,
            &mut backend,
            &ready,
            ipc::RepeatMode::ReceiverSoftware as i32,
            &mut watchdog,
            Instant::now(),
            false,
            ClipboardState::new(),
        )
        .await;
        let Backend::Dry(dry) = &backend else {
            panic!("dry backend required")
        };
        assert!(
            dry.capture_started,
            "fixture must actually arm capture before failure"
        );
        assert!(
            !backend.dry_capture_armed(),
            "failed IPC must release capture"
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("write error must propagate"),
        };
        assert!(format!("{error:#}").contains("forced IPC write failure"));
    }

    #[tokio::test]
    async fn session_eof_releases_capture() {
        let harness = Harness::new().await;
        let mut backend = harness.backend;
        let ready = harness.ready;
        backend
            .begin_capture(input_model::CaptureKind::Remote, false)
            .await
            .unwrap();
        assert!(backend.dry_capture_armed());
        let (agent_io, core_io) = duplex(4096);
        let mut agent = AgentLink::new(agent_io, FRAME_MAJOR, FRAME_MINOR).into_split();
        drop(core_io);
        let mut watchdog = watchdog_at_ready(500, 0);
        let result = run_session(
            &mut agent,
            &mut backend,
            &ready,
            ipc::RepeatMode::ReceiverSoftware as i32,
            &mut watchdog,
            Instant::now(),
            false,
            ClipboardState::new(),
        )
        .await;
        assert!(matches!(result, Ok(Stop::LostCore)));
        assert!(!backend.dry_capture_armed());
    }

    #[tokio::test]
    async fn failed_changed_selection_invalidates_reported_a_for_size_and_read_errors() {
        for error in [
            clipboard::ClipboardError::TooLarge,
            clipboard::ClipboardError::Invalid,
        ] {
            let mut harness = Harness::new().await;
            report_clipboard_change(
                &mut harness.agent,
                &mut harness.clipboard,
                Ok(Some(ClipboardChange {
                    content: clipboard::ClipboardContent::Text("A".to_owned()),
                    markers: Vec::new(),
                })),
            )
            .await
            .expect("A is reported");
            let Msg::ClipboardChanged(first) = harness.recv().await else {
                panic!("expected A");
            };
            assert_eq!(first.origin_version, 1);
            assert_eq!(first.data, b"A");
            report_clipboard_change(&mut harness.agent, &mut harness.clipboard, Err(error))
                .await
                .expect("B refusal is reported");
            match harness.recv().await {
                Msg::ClipboardChanged(changed) => {
                    assert_eq!(changed.origin_version, 2);
                    assert_eq!(changed.chunk_count, 0);
                    assert!(changed.data.is_empty());
                    assert!(changed.sha256.is_empty());
                }
                other => panic!("expected carry invalidation, got {other:?}"),
            }
            match harness.recv().await {
                Msg::Error(refusal) => assert_eq!(refusal.code, error.code()),
                other => panic!("expected clipboard refusal, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn activation_metadata_and_seed_precede_remote_motion_on_wire() {
        let mut harness = Harness::new().await;
        let activation = ipc::PortalActivation {
            position: Some(ipc::PointerAbs {
                display_id: String::new(),
                x: 120.0,
                y: 210.0,
            }),
            edge: ipc::PortalEdge::Right as i32,
        };
        harness
            .event(Event::AtEdge {
                barrier_id: Some(7),
                activation: activation.clone(),
            })
            .await;
        harness
            .event(Event::Input(input_model::InputEvent::PointerAbsolute(
                input_model::Position::new(123.0, 208.0),
            )))
            .await;
        let mut last_log = None;
        flush_captured(
            &mut harness.agent,
            &mut harness.batch,
            &mut harness.at_edge,
            &mut harness.activation,
            &mut last_log,
            0,
            None,
        )
        .await
        .unwrap();
        let Msg::Captured(batch) = harness.recv().await else {
            panic!("expected captured batch")
        };
        assert!(batch.at_edge);
        assert_eq!(batch.activation, Some(activation));
        let positions: Vec<_> = batch
            .events
            .iter()
            .filter_map(|event| match &event.ev {
                Some(ipc::local_event::Ev::Pointer(position)) => Some((position.x, position.y)),
                _ => None,
            })
            .collect();
        assert_eq!(positions, [(120.0, 210.0), (123.0, 208.0)]);
        assert!(harness.activation.is_none());
        assert!(!harness.at_edge);
    }

    #[tokio::test]
    async fn backend_startup_answers_pings_while_portal_permission_is_pending() {
        let (agent_io, core_io) = duplex(4096);
        let mut agent = AgentLink::new(agent_io, FRAME_MAJOR, FRAME_MINOR);
        let mut core = AgentLink::new(core_io, FRAME_MAJOR, FRAME_MINOR);
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        progress_tx
            .send(Msg::PortalPermission(ipc::PortalPermissionRequired {
                portal_interface: "org.freedesktop.portal.RemoteDesktop".to_owned(),
                purpose: "inject".to_owned(),
            }))
            .expect("progress receiver is open");
        let (opened, portal_opened) = tokio::sync::oneshot::channel();
        let startup = tokio::spawn(async move {
            complete_backend_startup(&mut agent, &mut progress_rx, async move {
                portal_opened.await.expect("portal approval signal");
                42
            })
            .await
            .expect("startup IPC")
        });
        assert!(matches!(
            core.recv().await.unwrap().msg,
            Some(Msg::PortalPermission(permission))
                if permission.portal_interface == "org.freedesktop.portal.RemoteDesktop"
        ));
        for nonce in 1..=3 {
            core.send(Msg::Ping(ipc::Ping { nonce })).await.unwrap();
            assert!(matches!(
                core.recv().await.unwrap().msg,
                Some(Msg::Pong(Pong { nonce: actual })) if actual == nonce
            ));
        }
        opened.send(()).unwrap();
        assert_eq!(startup.await.unwrap(), Some(42));
    }

    fn lease(byte: u8) -> Vec<u8> {
        vec![byte; 16]
    }

    /// One agent session over an in-memory link and the dry backend.
    struct Harness {
        agent: AgentSplit<tokio::io::DuplexStream>,
        core: AgentLink<tokio::io::DuplexStream>,
        backend: Backend,
        ready: backend::Ready,
        deadline: Option<(Instant, Vec<u8>)>,
        self_timeout: Option<(Instant, Vec<u8>)>,
        held: HeldLease,
        batch: Vec<LocalEvent>,
        at_edge: bool,
        activation: Option<ipc::PortalActivation>,
        displays: crate::displays::DisplaysState,
        /// The software repeat engine, or `None` for native repeat (KVM-036).
        repeat: Option<crate::repeat::SoftwareRepeat>,
        /// The clipboard versions and the transfer being assembled (KVM-041).
        clipboard: ClipboardState,
        /// The harness's monotonic clock, advanced by the tests that need one.
        clock: u64,
        injection_metrics: InjectionMetrics,
    }

    impl Harness {
        async fn receiver(&mut self, byte: u8) {
            self.send(Msg::PrepareInject(ipc::PrepareInject {
                lease_id: lease(byte),
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
            assert!(matches!(self.recv().await, Msg::Ready(_)));
            self.send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(byte),
                deadline_us: host_after_ms(900),
            }))
            .await;
        }

        async fn new() -> Self {
            Harness::dry(None).await
        }

        /// The same, with a dry session that has a clipboard (`--dry-clipboard-dir`).
        async fn dry(clipboard_dir: Option<PathBuf>) -> Self {
            // Room for a whole chunked clipboard payload on the wire. A test that writes the
            // frames before reading any of them blocks on the pipe as soon as it is full, so
            // the pipe has to hold the largest payload any of these tests sends — 1 MiB + 1
            // is 33 frames of 32 KiB — and not merely one frame.
            let (agent_io, core_io) = duplex(4 * 1024 * 1024);
            let (backend, ready, _refusals) = Backend::select(
                BackendKindArg(::protocol::ipc::BackendKind::Auto as i32),
                true,
                0,
                false,
                false,
                clipboard_dir,
                HOTKEY,
                &[],
                false,
                tokio::sync::mpsc::unbounded_channel().0,
                ::protocol::ipc::TakeoverDetection::Auto,
                12,
            )
            .await;
            Self {
                agent: AgentLink::new(agent_io, FRAME_MAJOR, FRAME_MINOR).into_split(),
                core: AgentLink::new(core_io, FRAME_MAJOR, FRAME_MINOR),
                backend,
                ready,
                deadline: None,
                self_timeout: None,
                held: HeldLease::default(),
                batch: Vec::new(),
                at_edge: false,
                activation: None,
                displays: crate::displays::DisplaysState::default(),
                // The harness drives the engine on an injected clock, so a repeat schedule
                // is asserted exactly instead of waited for (KVM-036).
                repeat: Some(crate::repeat::SoftwareRepeat::new(
                    crate::repeat::RepeatTiming::default(),
                )),
                clipboard: ClipboardState::new(),
                clock: 0,
                injection_metrics: InjectionMetrics::default(),
            }
        }

        async fn prepare(&mut self, id: u8) {
            // Same admission as `receiver`: PrepareInject is fenced by issuance and
            // Inject is refused until a live deadline exists.
            self.receiver(id).await;
        }

        async fn send(&mut self, message: Msg) {
            handle_message(
                &mut self.agent,
                &mut self.backend,
                &self.ready,
                &message,
                &mut self.deadline,
                &mut self.self_timeout,
                &mut self.held,
                &mut self.batch,
                &mut self.displays,
                &mut self.repeat,
                &mut self.clipboard,
                false,
                &mut self.injection_metrics,
                self.clock,
            )
            .await
            .expect("a valid frame must not fail the handler");
        }

        async fn recv(&mut self) -> Msg {
            loop {
                tokio::select! {
                    frame = self.core.recv() => {
                        let message = frame.expect("the agent must answer").msg.expect("payload");
                        if matches!(message, Msg::PhysicalPressed(_)) { continue; }
                        return message;
                    }
                    finished = self.clipboard.finished(), if self.clipboard.active.is_some() => {
                        complete_clipboard_work(
                            &mut self.agent, &mut self.backend, &mut self.clipboard, finished,
                        ).await.expect("clipboard completion");
                    }
                }
            }
        }

        async fn event(&mut self, event: Event) {
            self.try_event(event)
                .await
                .expect("a backend event must not fail the handler");
        }

        async fn try_event(&mut self, event: Event) -> anyhow::Result<()> {
            handle_backend_event(
                &mut self.agent,
                &mut self.backend,
                &mut self.repeat,
                &mut self.deadline,
                &mut self.self_timeout,
                event,
                &mut self.held,
                &mut self.batch,
                &mut self.at_edge,
                &mut self.activation,
            )
            .await
        }

        /// Asserts that the handler answered nothing at all.
        async fn quiet(&mut self) {
            while self.clipboard.active.is_some() {
                let finished = self.clipboard.finished().await;
                complete_clipboard_work(
                    &mut self.agent,
                    &mut self.backend,
                    &mut self.clipboard,
                    finished,
                )
                .await
                .expect("clipboard completion");
            }
            match tokio::time::timeout(Duration::from_millis(50), self.core.recv()).await {
                Err(_) => {}
                Ok(Ok(frame)) => panic!("expected no frame, got {:?}", frame.msg),
                Ok(Err(error)) => panic!("the link ended instead of staying quiet: {error}"),
            }
        }
    }

    async fn finish_one(harness: &mut Harness) {
        let finished = harness.clipboard.finished().await;
        complete_clipboard_work(
            &mut harness.agent,
            &mut harness.backend,
            &mut harness.clipboard,
            finished,
        )
        .await
        .unwrap();
    }
    async fn assert_cancelled(harness: &mut Harness, version: u64, digest: Vec<u8>) {
        match harness.core.recv().await.unwrap().msg.unwrap() {
            Msg::ClipboardApplied(applied) => {
                assert_eq!(applied.origin_version, version);
                assert_eq!(applied.sha256, digest);
                assert!(!applied.ok);
                assert_eq!(applied.detail, "CLIPBOARD_SUPERSEDED");
            }
            other => panic!("expected terminal cancellation ACK, got {other:?}"),
        }
    }

    fn panicking_clipboard_task(state: &mut ClipboardState, version: u64) {
        state.supersede(version);
        state.active = Some(ClipboardTask {
            generation: state.generation,
            version,
            digest: clipboard::sha256(b"worker payload"),
            release: false,
            kind: Some(clipboard::ContentKind::Text),
            retired: false,
            handle: tokio::spawn(async { panic!("fake clipboard worker panicked") }),
        });
    }

    #[tokio::test]
    async fn a_panicking_worker_fails_current_apply_without_ending_the_session() {
        let mut harness = Harness::new().await;
        panicking_clipboard_task(&mut harness.clipboard, 51);
        finish_one(&mut harness).await;
        match harness.recv().await {
            Msg::ClipboardApplied(applied) => {
                assert_eq!(applied.origin_version, 51);
                assert_eq!(applied.sha256, clipboard::sha256(b"worker payload"));
                assert!(!applied.ok);
                assert_eq!(
                    applied.detail,
                    "CLIPBOARD_APPLY_FAILED: clipboard worker failed"
                );
            }
            other => panic!("expected failure ACK, got {other:?}"),
        }
        assert_eq!(harness.clipboard.applied_version, 0);
        harness.send(Msg::Ping(ipc::Ping { nonce: 52 })).await;
        assert!(matches!(
            harness.recv().await,
            Msg::Pong(ipc::Pong { nonce: 52 })
        ));
    }

    #[tokio::test]
    async fn a_stale_panicking_worker_is_ignored_and_latest_apply_still_runs() {
        let dir = temp_dir("panic-stale");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        panicking_clipboard_task(&mut harness.clipboard, 53);
        harness.send(set_text(54, "latest")).await;
        assert_cancelled(&mut harness, 53, clipboard::sha256(b"worker payload")).await;
        finish_one(&mut harness).await;
        assert_eq!(harness.clipboard.applied_version, 0);
        assert_applied(&mut harness, 54, b"latest").await;
        assert_eq!(read(&dir.join("out.txt")), "latest");
    }

    #[tokio::test]
    async fn png_apply_is_verified_but_honestly_refused_by_the_dry_backend() {
        let dir = temp_dir("unsupported-png");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        assert!(!harness.backend.image_clipboard_available());
        assert!(!harness
            .ready
            .capabilities
            .iter()
            .any(|name| name == "CLIPBOARD_IMAGE"));
        let png = b"\x89PNG\r\n\x1a\n\xff\0binary".to_vec();
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 55,
                chunk_index: 0,
                chunk_count: 1,
                sha256: clipboard::sha256(&png),
                size_bytes: Some(png.len() as u64),
                mime: "image/png".to_owned(),
                data: png.clone(),
            }))
            .await;
        match harness.recv().await {
            Msg::ClipboardApplied(applied) => {
                assert_eq!(applied.origin_version, 55);
                assert_eq!(applied.sha256, clipboard::sha256(&png));
                assert!(!applied.ok);
                assert!(applied.detail.contains("CLIPBOARD_UNSUPPORTED"));
            }
            other => panic!("expected failure ACK, got {other:?}"),
        }
        assert_eq!(read(&dir.join("out.txt")), "");
        assert_eq!(harness.clipboard.applied_version, 0);
        harness.quiet().await;
    }

    #[tokio::test]
    async fn synthetic_local_png_reports_exact_binary_bytes_mime_size_and_hash() {
        let mut harness = Harness::new().await;
        let png = b"\x89PNG\r\n\x1a\n\xff\0binary".to_vec();
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Image { png: png.clone() },
                markers: Vec::new(),
            },
        )
        .await
        .unwrap();
        match harness.recv().await {
            Msg::ClipboardChanged(changed) => {
                assert_eq!(changed.mime, "image/png");
                assert_eq!(changed.size_bytes, png.len() as u64);
                assert_eq!(changed.sha256, clipboard::sha256(&png));
                assert_eq!(changed.data, png);
            }
            other => panic!("expected PNG change, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn native_writes_are_serialized_and_superseded_applies_get_terminal_failure_acks() {
        let dir = temp_dir("apply-order");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
        let Backend::Dry(dry) = &mut harness.backend else {
            panic!("dry backend")
        };
        dry.clipboard_apply_gate = Some(gate_rx);
        harness.send(set_text(10, "A")).await;
        finish_one(&mut harness).await;
        assert!(harness.clipboard.native_active);
        harness.send(set_text(11, "B")).await;
        harness.send(set_text(12, "C")).await;
        assert_cancelled(&mut harness, 10, clipboard::sha256(b"A")).await;
        assert_cancelled(&mut harness, 11, clipboard::sha256(b"B")).await;
        assert_eq!(harness.clipboard.applied_version, 0);
        harness.send(Msg::Ping(ipc::Ping { nonce: 21 })).await;
        assert!(matches!(
            harness.recv().await,
            Msg::Pong(Pong { nonce: 21 })
        ));
        gate_tx.send(()).unwrap();
        finish_one(&mut harness).await;
        assert_eq!(read(&dir.join("out.txt")), "A");
        assert_eq!(
            harness.clipboard.applied_version, 0,
            "stale success is not applied"
        );
        std::fs::write(dir.join("in.txt"), "A").unwrap();
        assert!(
            harness.backend.clipboard_change().await.unwrap().is_none(),
            "a stale native write still installs its echo receipt"
        );
        assert_applied(&mut harness, 12, b"C").await;
        assert_eq!(read(&dir.join("out.txt")), "C", "B never writes over C");
        assert_eq!(harness.clipboard.next_version(), 13);
    }

    #[tokio::test]
    async fn release_cancels_pending_identity_and_stale_native_success_has_no_second_ack() {
        let dir = temp_dir("apply-release");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
        let Backend::Dry(dry) = &mut harness.backend else {
            panic!("dry backend")
        };
        dry.clipboard_apply_gate = Some(gate_rx);
        harness.send(set_text(20, "A")).await;
        finish_one(&mut harness).await;
        harness.send(set_text(21, "B")).await;
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 22,
                chunk_count: 0,
                ..Default::default()
            }))
            .await;
        gate_tx.send(()).unwrap();
        assert_cancelled(&mut harness, 20, clipboard::sha256(b"A")).await;
        assert_cancelled(&mut harness, 21, clipboard::sha256(b"B")).await;
        finish_one(&mut harness).await;
        assert_eq!(harness.clipboard.applied_version, 0);
        harness.quiet().await;
        assert_eq!(read(&dir.join("out.txt")), "");
        assert_eq!(harness.clipboard.applied_version, 22);
    }

    #[tokio::test]
    async fn image_revoke_preserves_an_outbound_local_text_producer() {
        let dir = temp_dir("revoke-text-producer");
        let mut harness = Harness::dry(Some(dir)).await;
        let text = "t".repeat(3 * clipboard_wire::CHUNK_BYTES);
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Text(text.clone()),
                markers: Vec::new(),
            },
        )
        .await
        .unwrap();
        harness.send(revoke_images(0)).await;
        let mut payload = Vec::new();
        for index in 0..3 {
            let Msg::ClipboardChanged(frame) = harness.recv().await else {
                panic!("text producer must survive image-only release")
            };
            assert_eq!(frame.origin_version, 1);
            assert_eq!(frame.chunk_index, index);
            assert_eq!(frame.chunk_count, 3);
            if index == 2 {
                assert_eq!(frame.sha256, clipboard::sha256(text.as_bytes()));
            }
            payload.extend_from_slice(&frame.data);
        }
        assert_eq!(payload, text.as_bytes());
        harness.quiet().await;
        assert_eq!(harness.clipboard.next_version(), 2);
    }

    fn revoke_images(version: u64) -> Msg {
        Msg::SetClipboardText(ipc::SetClipboardText {
            origin_version: version,
            chunk_count: 0,
            mime: clipboard::IMAGE_MIME.to_owned(),
            ..Default::default()
        })
    }

    fn delayed_native_png(
        harness: &mut Harness,
        path: PathBuf,
        version: u64,
    ) -> tokio::sync::oneshot::Sender<()> {
        let (gate, wait) = tokio::sync::oneshot::channel();
        let png = b"\x89PNG\r\n\x1a\ndelayed native PNG";
        harness.clipboard.supersede(version);
        let generation = harness.clipboard.generation;
        // Fake only the native job: the real task, generation, completion, and release
        // scheduling stay in use. Production Dry still refuses PNG.
        let job: backend::ClipboardApplyJob = Box::pin(async move {
            wait.await.map_err(|_| "test gate closed".to_owned())?;
            std::fs::write(path, png).map_err(|error| error.to_string())?;
            Ok(backend::ClipboardApplyReceipt::Dry(None, String::new()))
        });
        begin_native_clipboard_job(
            &mut harness.clipboard,
            generation,
            version,
            clipboard::sha256(png),
            Some(clipboard::ContentKind::Png),
            Ok(job),
        );
        gate
    }

    #[tokio::test]
    async fn image_revoke_preserves_running_native_png_and_its_normal_ack() {
        let dir = temp_dir("png-native-revoke");
        let out = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;
        let gate = delayed_native_png(&mut harness, out.clone(), 60);
        harness.send(revoke_images(60)).await;
        harness.send(Msg::Ping(ipc::Ping { nonce: 60 })).await;
        assert!(matches!(
            harness.recv().await,
            Msg::Pong(Pong { nonce: 60 })
        ));
        assert_eq!(std::fs::read(&out).unwrap(), b"");
        gate.send(()).unwrap();
        finish_one(&mut harness).await;
        assert!(std::fs::read(&out).unwrap().starts_with(b"\x89PNG"));
        assert_eq!(harness.clipboard.applied_version, 60);
        assert_applied(&mut harness, 60, b"\x89PNG\r\n\x1a\ndelayed native PNG").await;
        harness.quiet().await;
        assert_eq!(
            std::fs::read(out).unwrap(),
            b"\x89PNG\r\n\x1a\ndelayed native PNG"
        );
        assert_eq!(harness.clipboard.applied_version, 60);
    }

    #[tokio::test]
    async fn image_revoke_preserves_newer_pending_text_and_text_assembly() {
        for complete_text in [false, true] {
            let dir = temp_dir(if complete_text {
                "png-pending-text"
            } else {
                "png-text-assembly"
            });
            let out = dir.join("out.txt");
            let mut harness = Harness::dry(Some(dir)).await;
            let gate = delayed_native_png(&mut harness, out.clone(), 70);
            if complete_text {
                harness.send(set_text(71, "newer text")).await;
            } else {
                harness
                    .send(Msg::SetClipboardText(ipc::SetClipboardText {
                        origin_version: 71,
                        chunk_index: 0,
                        chunk_count: 2,
                        data: b"newer ".to_vec(),
                        sha256: Vec::new(),
                        mime: clipboard::MIME.to_owned(),
                        size_bytes: Some(10),
                    }))
                    .await;
            }
            assert_cancelled(
                &mut harness,
                70,
                clipboard::sha256(b"\x89PNG\r\n\x1a\ndelayed native PNG"),
            )
            .await;
            harness.send(revoke_images(71)).await;
            gate.send(()).unwrap();
            finish_one(&mut harness).await;
            if !complete_text {
                assert!(harness.clipboard.inbound.is_some());
                assert_eq!(
                    std::fs::read(&out).unwrap(),
                    b"\x89PNG\r\n\x1a\ndelayed native PNG"
                );
                harness
                    .send(Msg::SetClipboardText(ipc::SetClipboardText {
                        origin_version: 71,
                        chunk_index: 1,
                        chunk_count: 2,
                        data: b"text".to_vec(),
                        sha256: clipboard::sha256(b"newer text"),
                        mime: clipboard::MIME.to_owned(),
                        size_bytes: Some(10),
                    }))
                    .await;
            }
            assert_applied(&mut harness, 71, b"newer text").await;
            harness.quiet().await;
            assert_eq!(
                read(&out),
                "newer text",
                "image revoke must not clear newer text"
            );
            assert_eq!(harness.clipboard.next_version(), 72);
        }
    }

    #[tokio::test]
    async fn image_revoke_does_not_cancel_an_inflight_native_text_job() {
        let dir = temp_dir("revoke-native-text");
        let out = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;
        let (gate, wait) = tokio::sync::oneshot::channel();
        let Backend::Dry(dry) = &mut harness.backend else {
            panic!("dry backend")
        };
        dry.clipboard_apply_gate = Some(wait);
        harness.send(set_text(80, "text remains")).await;
        finish_one(&mut harness).await;
        harness.send(revoke_images(80)).await;
        gate.send(()).unwrap();
        assert_applied(&mut harness, 80, b"text remains").await;
        harness.quiet().await;
        assert_eq!(read(&out), "text remains");
    }

    #[tokio::test]
    async fn release_terminal_cancels_verified_png_before_native_apply() {
        let dir = temp_dir("png-release");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        let png = b"\x89PNG\r\n\x1a\nsuperseded PNG";
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 40,
                chunk_index: 0,
                chunk_count: 1,
                data: png.to_vec(),
                sha256: clipboard::sha256(png),
                mime: clipboard::IMAGE_MIME.to_owned(),
                size_bytes: Some(png.len() as u64),
            }))
            .await;
        let verified = harness.clipboard.finished().await;
        assert!(matches!(
            &verified,
            ClipboardFinished::Verified { result: Ok(_), .. }
        ));
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 41,
                chunk_count: 0,
                ..Default::default()
            }))
            .await;
        assert_cancelled(&mut harness, 40, clipboard::sha256(png)).await;
        complete_clipboard_work(
            &mut harness.agent,
            &mut harness.backend,
            &mut harness.clipboard,
            verified,
        )
        .await
        .unwrap();
        harness.quiet().await;
        assert_eq!(harness.clipboard.applied_version, 41);
        assert_eq!(read(&dir.join("out.txt")), "");
    }

    #[tokio::test]
    async fn stale_verified_result_never_starts_native_apply() {
        let dir = temp_dir("verify-stale");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        harness.send(set_text(30, "old")).await;
        harness.send(set_text(31, "new")).await;
        assert_cancelled(&mut harness, 30, clipboard::sha256(b"old")).await;
        finish_one(&mut harness).await;
        assert_eq!(read(&dir.join("out.txt")), "");
        assert!(!harness.clipboard.native_active);
        assert_applied(&mut harness, 31, b"new").await;
    }

    fn blocked_verify(
        state: &mut ClipboardState,
        version: u64,
        content: clipboard::ClipboardContent,
    ) -> tokio::sync::oneshot::Sender<()> {
        state.supersede(version);
        let generation = state.generation;
        let digest = clipboard::sha256(content.as_bytes());
        let (gate, wait) = tokio::sync::oneshot::channel();
        state.active = Some(ClipboardTask {
            generation,
            version,
            digest: digest.clone(),
            release: false,
            kind: Some(content.kind()),
            retired: false,
            handle: tokio::spawn(async move {
                wait.await.unwrap();
                ClipboardFinished::Verified {
                    generation,
                    version,
                    digest,
                    result: Ok(content),
                }
            }),
        });
        gate
    }

    #[tokio::test]
    async fn local_copy_or_invalid_read_retires_partial_assembly_and_silences_all_tail() {
        for invalid in [false, true] {
            let dir = temp_dir("local-partial-retire");
            let mut harness = Harness::dry(Some(dir)).await;
            let first = ipc::SetClipboardText {
                origin_version: 100,
                chunk_count: 3,
                data: b"a".to_vec(),
                mime: clipboard::MIME.to_owned(),
                size_bytes: Some(3),
                ..Default::default()
            };
            harness.send(Msg::SetClipboardText(first.clone())).await;
            if invalid {
                invalidate_clipboard_carry(&mut harness.agent, &mut harness.clipboard)
                    .await
                    .unwrap();
            } else {
                send_clipboard_change(
                    &mut harness.agent,
                    &mut harness.clipboard,
                    ClipboardChange {
                        content: clipboard::ClipboardContent::Text("local".to_owned()),
                        markers: Vec::new(),
                    },
                )
                .await
                .unwrap();
            }
            assert_cancelled(&mut harness, 100, Vec::new()).await;
            assert!(matches!(harness.recv().await, Msg::ClipboardChanged(_)));
            // Opening replays and the final digest must not restart retired assembly.
            for index in 0..3 {
                let mut tail = first.clone();
                tail.chunk_index = index;
                if index == 2 {
                    tail.sha256 = clipboard::sha256(b"aaa");
                }
                harness.send(Msg::SetClipboardText(tail)).await;
            }
            assert!(harness.clipboard.inbound.is_none());
            harness.quiet().await;
            harness.send(set_text(101, "newer")).await;
            assert_applied(&mut harness, 101, b"newer").await;
        }
    }

    #[tokio::test]
    async fn blocked_remote_verify_then_local_png_and_revoke_never_clears_local_png() {
        let dir = temp_dir("verify-local-png");
        let out = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;
        let remote = b"\x89PNG\r\n\x1a\nremote";
        let local = b"\x89PNG\r\n\x1a\nlocal";
        let gate = blocked_verify(
            &mut harness.clipboard,
            110,
            clipboard::ClipboardContent::Image {
                png: remote.to_vec(),
            },
        );
        std::fs::write(&out, local).unwrap();
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Image {
                    png: local.to_vec(),
                },
                markers: Vec::new(),
            },
        )
        .await
        .unwrap();
        assert_cancelled(&mut harness, 110, clipboard::sha256(remote)).await;
        assert!(matches!(harness.recv().await, Msg::ClipboardChanged(_)));
        harness.send(revoke_images(110)).await;
        gate.send(()).unwrap();
        finish_one(&mut harness).await;
        harness.quiet().await;
        assert_eq!(std::fs::read(out).unwrap(), local);
        assert_eq!(harness.clipboard.applied_version, 0);
    }

    #[tokio::test]
    async fn png_revoke_cancels_blocked_verify_once_and_drops_tail_before_start() {
        let dir = temp_dir("verify-revoke");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        let png = b"\x89PNG\r\n\x1a\nremote";
        let gate = blocked_verify(
            &mut harness.clipboard,
            120,
            clipboard::ClipboardContent::Image { png: png.to_vec() },
        );
        harness.send(revoke_images(120)).await;
        assert_cancelled(&mut harness, 120, clipboard::sha256(png)).await;
        harness.send(revoke_images(120)).await;
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 120,
                chunk_count: 1,
                mime: clipboard::IMAGE_MIME.to_owned(),
                size_bytes: Some(png.len() as u64),
                data: png.to_vec(),
                sha256: clipboard::sha256(png),
                ..Default::default()
            }))
            .await;
        gate.send(()).unwrap();
        finish_one(&mut harness).await;
        harness.quiet().await;
        assert_eq!(read(&dir.join("out.txt")), "");
        assert_eq!(harness.clipboard.applied_version, 0);
    }

    #[tokio::test]
    async fn png_revoke_before_first_chunk_sends_one_hashless_failure_without_touching_text() {
        let dir = temp_dir("revoke-before-start");
        let mut harness = Harness::dry(Some(dir)).await;
        harness.send(set_text(130, "text")).await;
        harness.send(revoke_images(131)).await;
        assert_cancelled(&mut harness, 131, Vec::new()).await;
        harness.send(revoke_images(131)).await;
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 131,
                chunk_count: 1,
                mime: clipboard::IMAGE_MIME.to_owned(),
                size_bytes: Some(8),
                data: b"\x89PNG\r\n\x1a\n".to_vec(),
                sha256: clipboard::sha256(b"\x89PNG\r\n\x1a\n"),
                ..Default::default()
            }))
            .await;
        assert_applied(&mut harness, 130, b"text").await;
        harness.quiet().await;
        assert_eq!(harness.clipboard.next_version(), 131);
    }

    #[tokio::test]
    async fn generic_png_revoke_retires_partial_png_without_a_synthetic_zero_ack() {
        let dir = temp_dir("png-partial-revoke");
        let out = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;
        std::fs::write(&out, b"local selection").unwrap();
        let first = ipc::SetClipboardText {
            origin_version: 135,
            chunk_count: 2,
            mime: clipboard::IMAGE_MIME.to_owned(),
            size_bytes: Some(9),
            data: b"\x89PNG\r\n\x1a\n".to_vec(),
            ..Default::default()
        };
        harness.send(Msg::SetClipboardText(first.clone())).await;
        harness.send(revoke_images(0)).await;
        assert_cancelled(&mut harness, 135, Vec::new()).await;
        harness.send(Msg::SetClipboardText(first.clone())).await;
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                chunk_index: 1,
                data: b"x".to_vec(),
                sha256: clipboard::sha256(b"\x89PNG\r\n\x1a\nx"),
                ..first
            }))
            .await;
        harness.send(revoke_images(0)).await;
        harness.quiet().await;
        assert_eq!(std::fs::read(out).unwrap(), b"local selection");
        assert_eq!(harness.clipboard.applied_version, 0);
    }

    #[tokio::test]
    async fn local_invalid_read_cancels_blocked_verify_once_without_applying_its_result() {
        let dir = temp_dir("invalid-verify");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        let gate = blocked_verify(
            &mut harness.clipboard,
            140,
            clipboard::ClipboardContent::Text("remote".to_owned()),
        );
        invalidate_clipboard_carry(&mut harness.agent, &mut harness.clipboard)
            .await
            .unwrap();
        assert_cancelled(&mut harness, 140, clipboard::sha256(b"remote")).await;
        assert!(matches!(harness.recv().await, Msg::ClipboardChanged(_)));
        harness.send(set_text(140, "remote")).await;
        gate.send(()).unwrap();
        finish_one(&mut harness).await;
        harness.quiet().await;
        assert_eq!(read(&dir.join("out.txt")), "");
        assert_eq!(harness.clipboard.applied_version, 0);
    }

    #[tokio::test]
    async fn local_copy_terminal_cancels_running_native_once_but_keeps_its_echo_receipt() {
        let dir = temp_dir("local-native-retire");
        let mut harness = Harness::dry(Some(dir.clone())).await;
        let (gate, wait) = tokio::sync::oneshot::channel();
        let Backend::Dry(dry) = &mut harness.backend else {
            panic!("dry backend")
        };
        dry.clipboard_apply_gate = Some(wait);
        harness.send(set_text(150, "remote")).await;
        finish_one(&mut harness).await;
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Text("local".to_owned()),
                markers: Vec::new(),
            },
        )
        .await
        .unwrap();
        assert_cancelled(&mut harness, 150, clipboard::sha256(b"remote")).await;
        assert!(matches!(harness.recv().await, Msg::ClipboardChanged(_)));
        harness.send(set_text(150, "remote")).await;
        gate.send(()).unwrap();
        finish_one(&mut harness).await;
        harness.quiet().await;
        assert_eq!(read(&dir.join("out.txt")), "remote");
        assert_eq!(harness.clipboard.applied_version, 0);
        std::fs::write(dir.join("in.txt"), "remote").unwrap();
        assert!(harness.backend.clipboard_change().await.unwrap().is_none());
    }

    #[test]
    fn buffered_motion_is_bounded_and_stops_before_a_click_or_emergency() {
        use input_model::{InputEvent, KeyState, MouseButton, Position};
        let pointer = |x| {
            Event::Input(InputEvent::PointerAbsolute(Position::new(
                f64::from(x),
                100.0,
            )))
        };
        let click = InputEvent::Button {
            button: MouseButton::Left,
            state: KeyState::Down,
        };
        let mut input =
            (0..35)
                .map(pointer)
                .chain([Event::Input(click), pointer(40), Event::Emergency]);
        let mut batch = Vec::new();
        assert!(drain_ready_motion(input.next(), &mut batch, || input.next()).is_none());
        assert_eq!(batch.len(), 32);
        assert!(
            matches!(batch.last().and_then(backend::to_input_event),Some(InputEvent::PointerAbsolute(p)) if p.x==31.0)
        );
        batch.clear();
        let edge = drain_ready_motion(input.next(), &mut batch, || input.next());
        assert!(matches!(edge,Some(Event::Input(e)) if e==click));
        assert_eq!(
            batch
                .iter()
                .filter_map(backend::to_input_event)
                .collect::<Vec<_>>(),
            [32.0, 33.0, 34.0].map(|x| InputEvent::PointerAbsolute(Position::new(x, 100.0)))
        );
        batch.clear();
        assert!(matches!(
            drain_ready_motion(input.next(), &mut batch, || input.next()),
            Some(Event::Emergency)
        ));
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_remote_raw_motion_reaches_captured_batch() {
        use crate::backend::SourceMotion;
        use input_model::{CaptureKind, InputEvent, Position};

        let mut harness = Harness::new().await;
        let mut motion = SourceMotion::new(Some(Position::new(100.0, 200.0)), 1.0);
        for (kind, input) in [
            (
                CaptureKind::Observe,
                InputEvent::PointerRelative { dx: 12, dy: 6 },
            ),
            (
                CaptureKind::Observe,
                InputEvent::PointerAbsolute(Position::new(120.0, 210.0)),
            ),
            (
                CaptureKind::Temporary,
                InputEvent::PointerRelative { dx: 12, dy: 6 },
            ),
            (
                CaptureKind::Remote,
                InputEvent::PointerRelative { dx: 12, dy: 6 },
            ),
        ] {
            if let Some(input) = motion.normalize(kind, input) {
                harness.event(Event::Input(input)).await;
            }
        }
        let mut last_log = None;
        flush_captured(
            &mut harness.agent,
            &mut harness.batch,
            &mut harness.at_edge,
            &mut harness.activation,
            &mut last_log,
            0,
            None,
        )
        .await
        .expect("production capture flush");
        let Msg::Captured(batch) = harness.recv().await else {
            panic!("expected CapturedBatch");
        };
        let positions: Vec<_> = batch
            .events
            .iter()
            .map(|event| {
                let Some(ipc::local_event::Ev::Pointer(pointer)) = &event.ev else {
                    panic!("expected absolute pointer");
                };
                (pointer.x, pointer.y)
            })
            .collect();
        assert_eq!(positions, [(120.0, 210.0), (132.0, 216.0), (144.0, 222.0)]);

        // A fresh capture must use its new OS seed, not the old virtual accumulator.
        let mut motion = SourceMotion::new(Some(Position::new(300.0, 400.0)), 2.0);
        harness
            .event(Event::Input(motion.seed_event().expect("startup baseline")))
            .await;
        let input = motion
            .normalize(
                CaptureKind::Remote,
                InputEvent::PointerRelative { dx: 12, dy: 6 },
            )
            .expect("seeded remote motion");
        harness.event(Event::Input(input)).await;
        flush_captured(
            &mut harness.agent,
            &mut harness.batch,
            &mut harness.at_edge,
            &mut harness.activation,
            &mut last_log,
            1_000,
            None,
        )
        .await
        .expect("production capture flush after new seed");
        let Msg::Captured(batch) = harness.recv().await else {
            panic!("expected restart CapturedBatch");
        };
        assert_eq!(batch.events.len(), 2);
        let Some(ipc::local_event::Ev::Pointer(seed)) = &batch.events[0].ev else {
            panic!("expected restart baseline");
        };
        assert_eq!((seed.x, seed.y), (300.0, 400.0));
        let Some(ipc::local_event::Ev::Pointer(pointer)) = &batch.events[1].ev else {
            panic!("expected restart absolute pointer");
        };
        assert_eq!((pointer.x, pointer.y), (306.0, 403.0));
    }

    static CLIPBOARD_DIRS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    /// A private directory under the system temp root, for the dry clipboard's two files.
    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bifrost-agent-clipboard-{}-{}-{label}",
            std::process::id(),
            CLIPBOARD_DIRS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the temporary directory must be creatable");
        dir
    }

    /// One whole payload in one frame, as core sends it.
    fn set_text(version: u64, text: &str) -> Msg {
        Msg::SetClipboardText(ipc::SetClipboardText {
            origin_version: version,
            chunk_index: 0,
            chunk_count: 1,
            data: text.as_bytes().to_vec(),
            sha256: clipboard::sha256(text.as_bytes()),
            ..Default::default()
        })
    }

    /// Waits out the dry hook's own pacing (`in.txt` is looked at ~20 times a second).
    async fn clipboard_tick() {
        tokio::time::sleep(crate::backend::DRY_CLIPBOARD_POLL + Duration::from_millis(10)).await;
    }

    fn read(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).expect("the dry clipboard file must be readable")
    }

    async fn assert_applied(harness: &mut Harness, version: u64, text: &[u8]) {
        match harness.recv().await {
            Msg::ClipboardApplied(applied) => {
                assert_eq!(applied.origin_version, version);
                assert_eq!(applied.sha256, clipboard::sha256(text));
                assert!(applied.ok, "{}", applied.detail);
                assert!(applied.detail.is_empty());
            }
            other => panic!("expected ClipboardApplied, got {other:?}"),
        }
        harness.quiet().await;
    }

    #[tokio::test]
    async fn correctly_hashed_non_utf8_text_is_never_applied_or_acknowledged() {
        let dir = temp_dir("invalid-utf8");
        let out_path = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;
        let data = vec![0xff, 0xfe];
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 44,
                chunk_index: 0,
                chunk_count: 1,
                sha256: clipboard::sha256(&data),
                data,
                ..Default::default()
            }))
            .await;
        match harness.recv().await {
            Msg::Error(error) => assert_eq!(error.code, "CLIPBOARD_INVALID"),
            other => panic!("expected AgentError, got {other:?}"),
        }
        assert_eq!(read(&out_path), "");
        assert_eq!(harness.clipboard.applied_version, 0);
        harness.quiet().await;
    }

    #[tokio::test]
    async fn a_backend_failure_is_acknowledged_without_advancing_the_applied_version() {
        let dir = temp_dir("apply-failed");
        let out_path = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;
        std::fs::remove_file(&out_path).unwrap();
        std::fs::create_dir(&out_path).unwrap();

        harness.send(set_text(43, "cannot apply")).await;
        match harness.recv().await {
            Msg::ClipboardApplied(applied) => {
                assert_eq!(applied.origin_version, 43);
                assert_eq!(applied.sha256, clipboard::sha256(b"cannot apply"));
                assert!(!applied.ok);
                assert!(!applied.detail.is_empty());
                assert!(!applied.detail.contains("cannot apply"));
            }
            other => panic!("expected ClipboardApplied, got {other:?}"),
        }
        assert_eq!(harness.clipboard.applied_version, 0);
        harness.quiet().await;
    }

    /// A dry session with a clipboard: what core applies lands on the selection, the payload
    /// itself is not reported back as a local copy, and the next user copy is — numbered above
    /// the version core used (ADR-008's echo rule at the agent's edge).
    #[tokio::test]
    async fn a_payload_from_core_is_applied_and_its_own_echo_is_not_a_local_change() {
        let dir = temp_dir("apply");
        let in_path = dir.join("in.txt");
        let out_path = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;
        assert!(harness.backend.clipboard_available());
        assert!(
            harness
                .ready
                .capabilities
                .iter()
                .any(|name| name == "TEXT_CLIPBOARD"),
            "a dry session with a clipboard advertises the capability: {:?}",
            harness.ready.capabilities
        );
        assert_eq!(read(&out_path), "", "a fresh selection is empty");

        harness.send(set_text(41, "from core")).await;
        assert_applied(&mut harness, 41, b"from core").await;
        assert_eq!(read(&out_path), "from core", "the selection holds it");
        assert_eq!(harness.clipboard.applied_version, 41);

        // The outside world reports the item this node caused: "it is what you put there".
        std::fs::write(&in_path, "from core").expect("in.txt is writable");
        clipboard_tick().await;
        assert!(
            harness
                .backend
                .clipboard_change()
                .await
                .expect("clipboard read")
                .is_none(),
            "the payload core applied is not a local change"
        );
        assert_eq!(harness.clipboard.applied_version, 41);

        // A copy the user makes, on the other hand, is exactly what core has to hear about.
        std::fs::write(&in_path, "copied by the user").expect("in.txt is writable");
        clipboard_tick().await;
        let change = harness
            .backend
            .clipboard_change()
            .await
            .expect("clipboard read")
            .expect("a local copy surfaces");
        assert_eq!(change.content.as_bytes(), b"copied by the user");
        assert!(change.markers.is_empty(), "dry mode reports no marker");
        assert_eq!(read(&out_path), "copied by the user");

        send_clipboard_change(&mut harness.agent, &mut harness.clipboard, change)
            .await
            .expect("the frame goes out");
        match harness.recv().await {
            Msg::ClipboardChanged(changed) => {
                assert_eq!(changed.data, b"copied by the user");
                assert_eq!(changed.chunk_index, 0);
                assert_eq!(changed.chunk_count, 1);
                assert_eq!(changed.size_bytes, "copied by the user".len() as u64);
                assert_eq!(changed.markers, Vec::<String>::new());
                assert_eq!(changed.sha256, clipboard::sha256(b"copied by the user"));
                assert_eq!(
                    changed.origin_version, 42,
                    "strictly greater than the 41 core applied"
                );
            }
            other => panic!("expected ClipboardChanged, got {other:?}"),
        }
    }

    /// A release (`chunk_count == 0`) forgets the text, and a local change after it is still
    /// numbered above the version of the release.
    #[tokio::test]
    async fn a_release_empties_the_selection_and_does_not_undo_the_version_order() {
        let dir = temp_dir("release");
        let out_path = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;
        harness.send(set_text(5, "held")).await;
        assert_applied(&mut harness, 5, b"held").await;
        assert_eq!(read(&out_path), "held");

        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 6,
                chunk_index: 0,
                chunk_count: 0,
                data: Vec::new(),
                sha256: Vec::new(),
                ..Default::default()
            }))
            .await;
        harness.quiet().await;
        assert_eq!(read(&out_path), "", "the selection is released");
        assert_eq!(harness.clipboard.applied_version, 6);

        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Text("local".to_owned()),
                markers: Vec::new(),
            },
        )
        .await
        .expect("the frame goes out");
        match harness.recv().await {
            Msg::ClipboardChanged(changed) => assert_eq!(changed.origin_version, 7),
            other => panic!("expected ClipboardChanged, got {other:?}"),
        }
    }

    /// An out-of-sequence chunk and a payload whose hash does not cover it are both refused
    /// with a `CLIPBOARD_*` code, and neither touches the selection.
    #[tokio::test]
    async fn an_unverified_transfer_is_refused_and_never_applied() {
        let dir = temp_dir("verify");
        let out_path = dir.join("out.txt");
        let mut harness = Harness::dry(Some(dir)).await;

        // Index 1 as the first chunk of a two-chunk transfer: out of order.
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 7,
                chunk_index: 1,
                chunk_count: 2,
                data: b"def".to_vec(),
                sha256: clipboard::sha256(b"abcdef"),
                ..Default::default()
            }))
            .await;
        match harness.recv().await {
            Msg::Error(error) => assert_eq!(error.code, "CLIPBOARD_INVALID"),
            other => panic!("expected an AgentError, got {other:?}"),
        }
        harness.quiet().await;
        assert_eq!(read(&out_path), "", "nothing out of order is applied");

        // The right shape, the wrong hash.
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 8,
                chunk_index: 0,
                chunk_count: 1,
                data: "секрет".as_bytes().to_vec(),
                sha256: clipboard::sha256(b"another payload"),
                ..Default::default()
            }))
            .await;
        match harness.recv().await {
            Msg::Error(error) => assert_eq!(error.code, "CLIPBOARD_HASH_MISMATCH"),
            other => panic!("expected an AgentError, got {other:?}"),
        }
        assert_eq!(read(&out_path), "", "unverified text is never applied");
        harness.quiet().await;
        assert_eq!(
            harness.clipboard.applied_version, 0,
            "a refused transfer does not move the version"
        );

        // `chunk_count` outside `1..=64` is refused before anything is buffered.
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 9,
                chunk_index: 0,
                chunk_count: crate::clipboard_wire::MAX_CHUNKS + 1,
                data: b"x".to_vec(),
                sha256: Vec::new(),
                ..Default::default()
            }))
            .await;
        match harness.recv().await {
            Msg::Error(error) => assert_eq!(error.code, "CLIPBOARD_INVALID"),
            other => panic!("expected an AgentError, got {other:?}"),
        }

        // And a valid two-chunk payload still goes through after all that.
        let payload = "abcdef".as_bytes().to_vec();
        let hash = clipboard::sha256(&payload);
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 10,
                chunk_index: 0,
                chunk_count: 2,
                data: b"abc".to_vec(),
                sha256: Vec::new(),
                ..Default::default()
            }))
            .await;
        harness.quiet().await;
        harness
            .send(Msg::SetClipboardText(ipc::SetClipboardText {
                origin_version: 10,
                chunk_index: 1,
                chunk_count: 2,
                data: b"def".to_vec(),
                sha256: hash,
                ..Default::default()
            }))
            .await;
        assert_applied(&mut harness, 10, b"abcdef").await;
        assert_eq!(read(&out_path), "abcdef");
        assert_eq!(harness.clipboard.applied_version, 10);
    }

    /// A session with no clipboard advertises nothing and acknowledges a validated payload
    /// with the backend's `CLIPBOARD_DISABLED` failure.
    #[tokio::test]
    async fn without_a_clipboard_validated_text_receives_a_failure_ack() {
        let mut harness = Harness::new().await;
        assert!(!harness.backend.clipboard_available());
        assert!(
            !harness
                .ready
                .capabilities
                .iter()
                .any(|name| name == "TEXT_CLIPBOARD"),
            "no clipboard, no capability: {:?}",
            harness.ready.capabilities
        );
        assert!(harness
            .backend
            .clipboard_change()
            .await
            .expect("clipboard read")
            .is_none());
        assert!(harness
            .backend
            .begin_set_clipboard(Some(clipboard::ClipboardContent::Text("x".to_owned())))
            .is_err());

        harness.send(set_text(1, "x")).await;
        match harness.recv().await {
            Msg::ClipboardApplied(applied) => {
                assert_eq!(applied.origin_version, 1);
                assert_eq!(applied.sha256, clipboard::sha256(b"x"));
                assert!(!applied.ok);
                assert!(applied.detail.contains("CLIPBOARD_DISABLED"));
            }
            other => panic!("expected ClipboardApplied, got {other:?}"),
        }
        assert_eq!(harness.clipboard.applied_version, 0);
        harness.quiet().await;
    }

    /// Markers travel with every chunk of a multi-chunk payload and the hash only with the
    /// last one — the shape core's own assembly checks.
    #[tokio::test]
    async fn a_large_change_is_chunked_with_the_markers_on_every_frame() {
        let mut harness = Harness::new().await;
        let text = "x".repeat(70 * 1024);
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Text(text.clone()),
                markers: vec![Marker::KdeSecret, Marker::ExcludeFromMonitor],
            },
        )
        .await
        .expect("the frames go out");

        let mut collected = String::new();
        for index in 0..3u32 {
            match harness.recv().await {
                Msg::ClipboardChanged(changed) => {
                    assert_eq!(changed.chunk_index, index);
                    assert_eq!(changed.chunk_count, 3, "70 KiB is three 32 KiB frames");
                    assert_eq!(changed.size_bytes, 70 * 1024);
                    assert_eq!(changed.markers, vec!["kde_secret", "exclude_from_monitor"]);
                    assert_eq!(changed.origin_version, 1);
                    if index < 2 {
                        assert!(changed.sha256.is_empty(), "no hash before the last chunk");
                    } else {
                        assert_eq!(changed.sha256, clipboard::sha256(text.as_bytes()));
                    }
                    collected.push_str(&String::from_utf8(changed.data).expect("UTF-8 text"));
                }
                other => panic!("expected ClipboardChanged, got {other:?}"),
            }
        }
        assert_eq!(collected, text);
        harness.quiet().await;

        // The second change is numbered after the first, so core can order them.
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Text("second".to_owned()),
                markers: Vec::new(),
            },
        )
        .await
        .expect("the frame goes out");
        match harness.recv().await {
            Msg::ClipboardChanged(changed) => assert_eq!(changed.origin_version, 2),
            other => panic!("expected ClipboardChanged, got {other:?}"),
        }
    }

    /// Two different ceilings, deliberately: a payload over the *policy's* 1 MiB is reported
    /// anyway (core is the side that answers `CLIPBOARD_TOO_LARGE`, and it knows
    /// `[clipboard].max_bytes`), while one beyond the *framing* ceiling — `MAX_CHUNKS` frames
    /// of `CHUNK_BYTES` each — invalidates the old carry without sending its payload.
    #[tokio::test]
    async fn the_policy_limit_is_reported_and_the_framing_ceiling_invalidates_carry() {
        let mut harness = Harness::new().await;

        // 1 MiB + 1: over the policy, inside the framing. It goes out whole, so core can name
        // the refusal.
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Text(
                    "x".repeat(clipboard::MAX_BYTES as usize + 1),
                ),
                markers: Vec::new(),
            },
        )
        .await
        .expect("reporting it is not an error");
        // All 33 frames, so nothing is left in the pipe to confuse the next step: the whole
        // copy is reported, in order, with the hash on the last frame only.
        let mut seen = 0u32;
        while let Msg::ClipboardChanged(changed) = harness.recv().await {
            assert_eq!(changed.chunk_count, 33);
            assert_eq!(changed.chunk_index, seen);
            if seen == 0 {
                assert_eq!(changed.origin_version, 1);
                assert_eq!(changed.size_bytes, clipboard::MAX_BYTES + 1);
            }
            if changed.chunk_index + 1 == changed.chunk_count {
                assert!(
                    !changed.sha256.is_empty(),
                    "the last chunk carries the hash"
                );
                break;
            }
            assert!(
                changed.sha256.is_empty(),
                "only the last chunk carries the hash"
            );
            seen += 1;
        }
        assert_eq!(seen, 32, "33 frames, the last one ending the loop");

        // Beyond the framing ceiling: only an invalidation is numbered as version 2.
        let ceiling = clipboard_wire::MAX_CHUNKS as usize * clipboard_wire::CHUNK_BYTES;
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Text("x".repeat(ceiling + 1)),
                markers: Vec::new(),
            },
        )
        .await
        .expect("invalidating it is not an error");
        match harness.recv().await {
            Msg::ClipboardChanged(changed) => {
                assert_eq!(changed.origin_version, 2);
                assert_eq!(changed.chunk_count, 0);
                assert!(changed.data.is_empty());
                assert!(changed.sha256.is_empty());
            }
            other => panic!("expected carry invalidation, got {other:?}"),
        }
        harness.quiet().await;
        send_clipboard_change(
            &mut harness.agent,
            &mut harness.clipboard,
            ClipboardChange {
                content: clipboard::ClipboardContent::Text("small".to_owned()),
                markers: Vec::new(),
            },
        )
        .await
        .expect("the frame goes out");
        match harness.recv().await {
            Msg::ClipboardChanged(changed) => assert_eq!(changed.origin_version, 3),
            other => panic!("expected ClipboardChanged, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn running_loop_interleaves_control_with_backpressured_png_and_replaces_its_tail() {
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::task::LocalSet::new()
                .run_until(async {
                    let dir = temp_dir("local-bulk");
                    let (mut backend, ready, _) = Backend::select(
                        BackendKindArg(ipc::BackendKind::Auto as i32),
                        true,
                        2,
                        false,
                        false,
                        Some(dir.clone()),
                        HOTKEY,
                        &[],
                        false,
                        tokio::sync::mpsc::unbounded_channel().0,
                        ipc::TakeoverDetection::Auto,
                        12,
                    )
                    .await;
                    let mut clipboard = ClipboardState::new();
                    // Less than one chunk: the writer must stop inside each whole frame.
                    let (agent_io, core_io) = duplex(1024);
                    let mut agent = AgentLink::new(agent_io, FRAME_MAJOR, FRAME_MINOR).into_split();
                    let mut core = AgentLink::new(core_io, FRAME_MAJOR, FRAME_MINOR);
                    let running = tokio::task::spawn_local(async move {
                        let mut png = vec![0xa5; clipboard::MAX_IMAGE_BYTES as usize];
                        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
                        send_clipboard_change(
                            &mut agent,
                            &mut clipboard,
                            ClipboardChange {
                                content: clipboard::ClipboardContent::Image { png },
                                markers: Vec::new(),
                            },
                        )
                        .await
                        .unwrap();
                        let mut watchdog = watchdog_at_ready(500, 0);
                        loop_forever(
                            &mut agent,
                            &mut backend,
                            &ready,
                            ipc::RepeatMode::ReceiverSoftware as i32,
                            &mut watchdog,
                            Instant::now(),
                            false,
                            clipboard,
                        )
                        .await
                    });

                    let first = loop {
                        match core.recv().await.unwrap().msg.unwrap() {
                            Msg::ClipboardChanged(changed) => break changed,
                            Msg::GameGuardSignals(_) => {}
                            Msg::PhysicalPressed(_) => {}
                            other => panic!("expected local PNG, got {other:?}"),
                        }
                    };
                    assert_eq!(first.chunk_count, clipboard_wire::MAX_IMAGE_CHUNKS);
                    assert_eq!(first.chunk_index, 0);
                    assert_eq!(first.mime, clipboard::IMAGE_MIME);
                    assert!(first.sha256.is_empty());
                    let old_version = first.origin_version;
                    let mut old_chunks = 1;

                    core.send(Msg::Ping(ipc::Ping { nonce: 101 }))
                        .await
                        .unwrap();
                    core.send(Msg::PrepareInject(ipc::PrepareInject {
                        lease_id: lease(3),
                        issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
                    }))
                    .await
                    .unwrap();
                    core.send(Msg::ArmDeadline(ipc::ArmDeadline {
                        lease_id: lease(3),
                        deadline_us: host_after_ms(900),
                    }))
                    .await
                    .unwrap();
                    core.send(Msg::Inject(ipc::Inject {
                        lease_id: lease(3),
                        input_batch_seq: 17,
                        events: vec![ipc::LocalEvent {
                            monotonic_us: 0,
                            ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                                usage_page: 7,
                                usage: 0x04,
                                down: false,
                            })),
                        }],
                    }))
                    .await
                    .unwrap();
                    core.send(Msg::ReleaseSession(ipc::ReleaseSession {
                        lease_id: lease(3),
                    }))
                    .await
                    .unwrap();
                    // Do not drain bulk while the session receives and dispatches commands.
                    tokio::time::sleep(CLIPBOARD_POLL).await;
                    let (mut pong, mut released, mut injected, mut captured) =
                        (false, false, false, false);
                    while !pong || !released || !injected || !captured {
                        match core.recv().await.unwrap().msg.unwrap() {
                            Msg::ClipboardChanged(changed) => {
                                assert_eq!(changed.origin_version, old_version);
                                assert_eq!(changed.chunk_index, old_chunks);
                                old_chunks += 1;
                            }
                            Msg::Pong(answer) => {
                                assert_eq!(answer.nonce, 101);
                                pong = true;
                            }
                            Msg::Released(answer) => {
                                assert_eq!(answer.lease_id, lease(3));
                                released = true;
                                core.send(Msg::BeginCapture(ipc::BeginCapture {
                                    kind: ipc::CaptureKind::Temporary as i32,
                                    lease_id: lease(5),
                                    self_deadline_us: host_after_ms(500),
                                    dev_capture_injected: false,
                                    issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
                                }))
                                .await
                                .unwrap();
                                core.send(Msg::BeginCapture(ipc::BeginCapture {
                                    kind: ipc::CaptureKind::Remote as i32,
                                    lease_id: lease(5),
                                    self_deadline_us: host_after_ms(0),
                                    dev_capture_injected: false,
                                    issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
                                }))
                                .await
                                .unwrap();
                            }
                            Msg::Ready(_) => {}
                            Msg::InjectResult(answer) => {
                                assert_eq!(answer.input_batch_seq, 17);
                                assert_eq!(answer.applied_count, 1);
                                injected = true;
                            }
                            Msg::CaptureReady(answer) => assert_eq!(answer.lease_id, lease(5)),
                            Msg::Captured(batch) => {
                                assert!(!batch.events.is_empty());
                                captured = true;
                            }
                            Msg::GameGuardSignals(_) => {}
                            Msg::PhysicalPressed(_) => {}
                            other => panic!("unexpected control response: {other:?}"),
                        }
                        assert!(
                            old_chunks < first.chunk_count,
                            "control waited for all PNG chunks"
                        );
                    }

                    // A real dry-backend copy goes through the running poll arm, not a
                    // direct producer call. Keep the pipe full until that poll can run.
                    std::fs::write(dir.join("in.txt"), "newest local copy").unwrap();
                    tokio::time::sleep(backend::DRY_CLIPBOARD_POLL + 2 * CLIPBOARD_POLL).await;
                    let replacement = loop {
                        match core.recv().await.unwrap().msg.unwrap() {
                            Msg::ClipboardChanged(changed)
                                if changed.origin_version == old_version =>
                            {
                                assert_eq!(changed.chunk_index, old_chunks);
                                old_chunks += 1;
                                assert!(changed.sha256.is_empty(), "stale PNG completed");
                            }
                            Msg::ClipboardChanged(changed) => break changed,
                            Msg::Captured(batch) => assert!(!batch.events.is_empty()),
                            Msg::GameGuardSignals(_) => {}
                            Msg::PhysicalPressed(_) => {}
                            other => panic!("expected replacement copy: {other:?}"),
                        }
                    };
                    assert_eq!(replacement.origin_version, old_version + 1);
                    assert_eq!(replacement.data, b"newest local copy");
                    assert_eq!(replacement.chunk_count, 1);
                    assert_eq!(replacement.sha256, clipboard::sha256(b"newest local copy"));
                    assert!(old_chunks < first.chunk_count, "stale tail was not retired");
                    core.send(Msg::Ping(ipc::Ping { nonce: 102 }))
                        .await
                        .unwrap();
                    loop {
                        match core.recv().await.unwrap().msg.unwrap() {
                            Msg::Pong(answer) => {
                                assert_eq!(answer.nonce, 102);
                                break;
                            }
                            Msg::Captured(batch) => assert!(!batch.events.is_empty()),
                            Msg::GameGuardSignals(_) => {}
                            Msg::PhysicalPressed(_) => {}
                            other => panic!("stale payload after replacement: {other:?}"),
                        }
                    }
                    core.send(Msg::Shutdown(ipc::AgentShutdown {}))
                        .await
                        .unwrap();
                    assert!(matches!(running.await.unwrap(), Ok(Stop::Shutdown)));
                })
                .await;
        })
        .await
        .expect("backpressure must not prevent session control or replacement");
    }

    /// The whole loop, on a real link: a copy the user makes reaches core without anyone
    /// asking, and a payload core sends lands on the selection. This covers the poll and
    /// `SetClipboardText` arms behind the same loop that services deadlines and the watchdog.
    #[tokio::test]
    async fn the_running_loop_reports_a_local_copy_and_applies_what_core_sends() {
        // `Backend` holds the portal streams on Linux, which are not `Send`, so the loop is
        // driven on a local set: the same task, no cross-thread bound to satisfy.
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let dir = temp_dir("loop");
                let in_path = dir.join("in.txt");
                let out_path = dir.join("out.txt");
                // Wide enough for the chunked payloads this loop writes before anything
                // reads them (see `Harness::dry`).
                let (agent_io, core_io) = duplex(4 * 1024 * 1024);
                let (mut backend, ready, _refusals) = Backend::select(
                    backend::BackendKindArg(::protocol::ipc::BackendKind::Auto as i32),
                    true,
                    0,
                    false,
                    false,
                    Some(dir),
                    HOTKEY,
                    &[],
                    false,
                    tokio::sync::mpsc::unbounded_channel().0,
                    ::protocol::ipc::TakeoverDetection::Auto,
                    12,
                )
                .await;
                let (apply_tx, apply_rx) = tokio::sync::oneshot::channel();
                let (started_tx, started_rx) = tokio::sync::oneshot::channel();
                let Backend::Dry(dry) = &mut backend else {
                    panic!("dry backend")
                };
                dry.clipboard_apply_gate = Some(apply_rx);
                dry.clipboard_apply_started = Some(started_tx);
                let mut agent = AgentLink::new(agent_io, FRAME_MAJOR, FRAME_MINOR).into_split();
                let mut core = AgentLink::new(core_io, FRAME_MAJOR, FRAME_MINOR);
                // 500 ms is the widest the watchdog accepts; the test stays well inside it.
                let mut watchdog =
                    Watchdog::for_core_silence_ms(500, 0).expect("500 ms is in range");
                let started = Instant::now();
                let running = tokio::task::spawn_local(async move {
                    loop_forever(
                        &mut agent,
                        &mut backend,
                        &ready,
                        ::protocol::ipc::RepeatMode::ReceiverSoftware as i32,
                        &mut watchdog,
                        started,
                        false,
                        ClipboardState::new(),
                    )
                    .await
                });

                // 1. A copy the user makes, with the markers a password manager would set. Nothing has
                //    been applied from core yet, so it is the first version on the wire.
                std::fs::write(&in_path, "typed into the file").expect("in.txt is writable");
                std::fs::write(dir_join(&in_path, "in.markers"), "kde_secret").expect("in.markers");
                let changed = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let frame = core.recv().await.expect("the link remains open");
                        match frame.msg.expect("a payload") {
                            Msg::ClipboardChanged(changed) => break changed,
                            Msg::GameGuardSignals(signals) => assert!(!signals.available),
                            other => panic!("expected ClipboardChanged, got {other:?}"),
                        }
                    }
                })
                .await
                .expect("the local copy reaches core");
                assert_eq!(changed.data, b"typed into the file");
                assert_eq!(changed.markers, vec!["kde_secret"]);
                assert_eq!(changed.origin_version, 1);
                assert_eq!(changed.chunk_count, 1);

                // 2. Core applies a payload of its own: it lands on the selection, and the next local
                //    change is numbered above the version core used.
                core.send(set_text(9, "from core"))
                    .await
                    .expect("the frame goes out");
                tokio::time::timeout(Duration::from_secs(2), started_rx)
                    .await
                    .expect("native operation starts")
                    .unwrap();
                core.send(Msg::Ping(ipc::Ping { nonce: 73 })).await.unwrap();
                core.send(Msg::PrepareInject(ipc::PrepareInject {
                    lease_id: lease(7),
                    issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
                }))
                .await
                .unwrap();
                core.send(Msg::ArmDeadline(ipc::ArmDeadline {
                    lease_id: lease(7),
                    deadline_us: host_after_ms(30),
                }))
                .await
                .unwrap();
                let mut pong = false;
                let mut expired = false;
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !pong || !expired {
                        match core.recv().await.unwrap().msg.unwrap() {
                            Msg::Pong(answer) => {
                                assert_eq!(answer.nonce, 73);
                                pong = true;
                            }
                            Msg::DeadlineExpired(deadline) => {
                                assert_eq!(deadline.lease_id, lease(7));
                                expired = true;
                            }
                            Msg::GameGuardSignals(_) => {}
                            Msg::Ready(_) | Msg::PhysicalPressed(_) => {}
                            other => panic!("clipboard must remain pending: {other:?}"),
                        }
                    }
                })
                .await
                .expect("Ping and deadline serviced during delayed native apply");
                assert_ne!(read(&out_path), "from core");
                apply_tx.send(()).unwrap();
                match tokio::time::timeout(Duration::from_secs(2), core.recv()).await {
                    Ok(Ok(frame)) => match frame.msg.expect("a payload") {
                        Msg::ClipboardApplied(applied) => {
                            assert_eq!(applied.origin_version, 9);
                            assert_eq!(applied.sha256, clipboard::sha256(b"from core"));
                            assert!(applied.ok, "{}", applied.detail);
                            assert_eq!(read(&out_path), "from core");
                        }
                        other => panic!("expected ClipboardApplied, got {other:?}"),
                    },
                    Ok(Err(error)) => panic!("the link ended: {error}"),
                    Err(_) => panic!("the backend application was never acknowledged"),
                }

                std::fs::write(&in_path, "a second copy").expect("in.txt is writable");
                match tokio::time::timeout(Duration::from_secs(2), core.recv()).await {
                    Ok(Ok(frame)) => match frame.msg.expect("a payload") {
                        Msg::ClipboardChanged(changed) => {
                            assert_eq!(changed.data, b"a second copy");
                            assert_eq!(
                                changed.origin_version, 10,
                                "strictly above the 9 core applied"
                            );
                        }
                        other => panic!("expected ClipboardChanged, got {other:?}"),
                    },
                    Ok(Err(error)) => panic!("the link ended: {error}"),
                    Err(_) => panic!("the second copy never reached core"),
                }

                core.send(Msg::Shutdown(ipc::AgentShutdown {}))
                    .await
                    .expect("shutdown goes out");
                let stop = tokio::time::timeout(Duration::from_secs(2), running)
                    .await
                    .expect("the loop ends on Shutdown")
                    .expect("the task does not panic");
                assert!(
                    matches!(stop, Ok(Stop::Shutdown)),
                    "the loop ends on Shutdown, not on a lost core"
                );
            })
            .await;
    }

    /// `dir.join` for the sibling file the test writes, so the intent stays visible.
    fn dir_join(path: &std::path::Path, name: &str) -> PathBuf {
        path.parent()
            .expect("the dry clipboard files live in a directory")
            .join(name)
    }

    fn before(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[tokio::test]
    async fn incomplete_injection_never_generates_software_repeat() {
        fn key(usage: u32, down: bool) -> ipc::LocalEvent {
            ipc::LocalEvent {
                ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                    usage_page: 7,
                    usage,
                    down,
                })),
                ..Default::default()
            }
        }
        for (events, applied, error) in [
            (vec![key(5, true)], 0, "failed"),
            (vec![key(5, true), key(6, true)], 1, ""),
            (vec![key(4, false)], 0, "failed"),
            (vec![ipc::LocalEvent::default()], 0, ""),
        ] {
            let mut harness = Harness::new().await;
            harness.prepare(1).await;
            harness
                .send(Msg::Inject(ipc::Inject {
                    lease_id: lease(1),
                    input_batch_seq: 1,
                    events: vec![key(4, true)],
                }))
                .await;
            assert!(
                matches!(harness.recv().await, Msg::InjectResult(result) if result.applied_count == 1)
            );
            let Backend::Dry(dry) = &mut harness.backend else {
                panic!("dry backend required")
            };
            dry.injected_outcome = Some(Injected {
                applied,
                os_error: error.to_owned(),
                actual: None,
            });
            let unnormalizable = events.iter().any(|event| event.ev.is_none());
            harness
                .send(Msg::Inject(ipc::Inject {
                    lease_id: lease(1),
                    input_batch_seq: 2,
                    events,
                }))
                .await;
            match harness.recv().await {
                Msg::InjectResult(_) => {
                    assert!(!unnormalizable, "unnormalizable input must fail closed");
                }
                Msg::Error(error)
                    if unnormalizable
                        && error.code == "INJECTION_FAILED"
                        && error.lease_id == lease(1) => {}
                other => panic!("incomplete inject must be acknowledged, got {other:?}"),
            }
            let before = match &harness.backend {
                Backend::Dry(dry) => dry.injected_batches.len(),
                _ => panic!("dry backend required"),
            };
            let repeated = harness
                .repeat
                .as_mut()
                .expect("software repeat")
                .due(10_000);
            if let Some(key) = repeated {
                harness
                    .backend
                    .inject(&[input_model::InputEvent::Key {
                        key,
                        state: input_model::KeyState::Down,
                    }])
                    .await;
            }
            let Backend::Dry(dry) = &harness.backend else {
                panic!("dry backend required")
            };
            assert!(
                dry.injected_batches[before..]
                    .iter()
                    .flatten()
                    .all(|event| !matches!(
                        event,
                        input_model::InputEvent::Key {
                            state: input_model::KeyState::Down,
                            ..
                        }
                    )),
                "incomplete input must not produce a later down"
            );
            assert_eq!(
                harness
                    .repeat
                    .as_mut()
                    .expect("software repeat")
                    .due(10_000),
                None,
                "a failed inject must release the repeat slot"
            );
        }
        let mut harness = Harness::new().await;
        harness.prepare(1).await;
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(1),
                input_batch_seq: 1,
                events: vec![key(4, true)],
            }))
            .await;
        assert!(
            matches!(harness.recv().await, Msg::InjectResult(result) if result.applied_count == 1)
        );
        let repeated = harness
            .repeat
            .as_mut()
            .expect("software repeat")
            .due(10_000)
            .expect("successful down must repeat");
        harness
            .backend
            .inject(&[input_model::InputEvent::Key {
                key: repeated,
                state: input_model::KeyState::Down,
            }])
            .await;
        let Backend::Dry(dry) = &harness.backend else {
            panic!("dry backend required")
        };
        assert!(
            matches!(dry.injected_batches.last().map(Vec::as_slice), Some([
            input_model::InputEvent::Key { key, state: input_model::KeyState::Down }
        ]) if *key == input_model::HidKey::keyboard(4)),
            "successful down must repeat"
        );
    }

    #[tokio::test]
    async fn injection_after_emergency_does_not_reopen_the_lease() {
        let mut harness = Harness::new().await;
        harness.receiver(1).await;
        harness.event(Event::Emergency).await;
        assert!(matches!(harness.recv().await, Msg::Emergency(_)));
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(1),
                input_batch_seq: 1,
                events: vec![ipc::LocalEvent {
                    monotonic_us: 0,
                    ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                        usage_page: 7,
                        usage: 4,
                        down: true,
                    })),
                }],
            }))
            .await;
        let Msg::InjectResult(result) = harness.recv().await else {
            panic!("expected correlated injection failure");
        };
        assert_eq!(result.lease_id, lease(1));
        assert_eq!(result.input_batch_seq, 1);
        assert_eq!(result.applied_count, 0);
        assert!(!result.os_error.is_empty());
        harness
            .send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(1),
                deadline_us: host_after_ms(1000),
            }))
            .await;
        assert!(harness.deadline.is_none());
        harness.quiet().await;
        harness.receiver(2).await;
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(2),
                input_batch_seq: 1,
                events: vec![ipc::LocalEvent {
                    monotonic_us: 0,
                    ev: Some(ipc::local_event::Ev::Pointer(ipc::PointerAbs {
                        display_id: String::new(),
                        x: 100.0,
                        y: 100.0,
                    })),
                }],
            }))
            .await;
        let Msg::InjectResult(result) = harness.recv().await else {
            panic!("expected fresh entry warp result");
        };
        assert_eq!(result.lease_id, lease(2));
        assert_eq!(result.input_batch_seq, 1);
        assert_eq!(result.applied_count, 1);
    }

    fn host_after_ms(ms: u64) -> u64 {
        if ms == 0 {
            return 0;
        }
        ::ipc::clock::host_monotonic_us()
            .unwrap()
            .checked_add(ms * 1000)
            .unwrap()
    }

    /// Batch-3 audit (F12): the lease deadline is a release path, and it has to stop the
    /// software repeat engine like `EndCapture`/`ReleaseSession` do.
    ///
    /// The engine keeps the key the OS is repeating for us. A held key whose repeat guard never
    /// fired (core kept renewing) was released on the OS by the deadline path, yet the engine
    /// still held the slot: the next tick injected a fresh down for that key and, with no core
    /// left to send `StopRepeat`, repeated it for ever.
    #[tokio::test]
    async fn the_deadline_release_stops_the_software_repeat() {
        let mut harness = Harness::new().await;
        harness.receiver(1).await;
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(1),
                input_batch_seq: 1,
                events: vec![ipc::LocalEvent {
                    monotonic_us: 0,
                    ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                        usage_page: 7,
                        usage: 0x04,
                        down: true,
                    })),
                }],
            }))
            .await;
        let Msg::InjectResult(applied) = harness.recv().await else {
            panic!("expected the injection report")
        };
        assert!(applied.applied_count > 0, "the down reaches the backend");
        let engine = harness.repeat.as_ref().expect("software repeat");
        assert_eq!(
            engine.holding(),
            Some(input_model::HidKey::keyboard(0x04)),
            "the injected down takes the repeat slot"
        );

        harness.deadline = Some((Instant::now(), lease(1)));
        let mut released_after_silence = false;
        // A watchdog that has just seen a frame: the silence path must not be what ends this
        // session, or the test would pass without the deadline path doing anything.
        let mut watchdog = Watchdog::for_core_silence_ms(300, harness.clock).expect("watchdog");
        service_timers(
            &mut harness.agent,
            &mut harness.backend,
            &mut harness.repeat,
            &mut harness.deadline,
            &mut harness.self_timeout,
            &mut harness.held,
            &mut released_after_silence,
            &mut watchdog,
            harness.clock,
        )
        .await
        .expect("the timers run");
        assert!(
            !released_after_silence,
            "the deadline path ended the session, not the silence watchdog"
        );
        let Msg::DeadlineExpired(expired) = harness.recv().await else {
            panic!("expected the deadline to be reported")
        };
        assert_eq!(expired.lease_id, lease(1));
        let engine = harness.repeat.as_mut().expect("software repeat");
        assert_eq!(
            engine.holding(),
            None,
            "the release must clear the key the engine was repeating"
        );
        assert_eq!(
            engine.due(harness.clock + 60_000),
            None,
            "no tick may produce a down after the release"
        );
    }

    #[tokio::test]
    async fn a_temporary_capture_arms_the_self_timeout_and_a_remote_capture_clears_it() {
        let mut harness = Harness::new().await;

        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ::protocol::ipc::CaptureKind::Temporary as i32,
                lease_id: lease(7),
                self_deadline_us: host_after_ms(500),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        match harness.recv().await {
            Msg::CaptureReady(ready) => {
                assert_eq!(ready.lease_id, lease(7));
                assert_eq!(ready.kind, ::protocol::ipc::CaptureKind::Temporary as i32);
            }
            other => panic!("expected CaptureReady, got {other:?}"),
        }
        assert_eq!(
            harness.held,
            Some(lease(7)),
            "the lease is held while capturing"
        );
        let (due, lease_id) = harness
            .self_timeout
            .clone()
            .expect("rule 5 arms a self-timeout");
        assert_eq!(lease_id, lease(7));
        assert!(
            due <= before(500) && due > before(400),
            "the deadline is ~500 ms away: {due:?}"
        );

        // REMOTE has no self-timeout: it ends only when core says so.
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ipc::CaptureKind::Remote as i32,
                lease_id: lease(7),
                self_deadline_us: host_after_ms(9000),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        harness.recv().await;
        assert!(
            harness.self_timeout.is_none(),
            "a remote capture is not temporary"
        );
        assert_eq!(harness.held, Some(lease(7)));
    }

    #[tokio::test]
    async fn a_backend_startup_that_outlives_the_budget_releases_capture_before_a_fresh_attempt() {
        let mut h = Harness::new().await;
        let Backend::Dry(dry) = &mut h.backend else {
            unreachable!()
        };
        dry.capture_completed_at = Some(Instant::now() + Duration::from_secs(2));
        let begin = |id| {
            Msg::BeginCapture(::protocol::ipc::BeginCapture {
                kind: ::protocol::ipc::CaptureKind::Temporary as i32,
                lease_id: lease(id),
                self_deadline_us: host_after_ms(500),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            })
        };
        h.send(begin(7)).await;
        assert!(matches!(h.recv().await, Msg::Error(err)
            if err.code == "CAPTURE_FAILED" && err.lease_id == lease(7)
                && err.detail.contains("during startup")));
        assert!(h.held.is_none());
        assert!(h.self_timeout.is_none());
        assert!(!h.backend.dry_capture_armed());
        h.send(begin(8)).await;
        assert!(matches!(h.recv().await, Msg::CaptureReady(ready) if ready.lease_id == lease(8)));
        assert_eq!(h.held, Some(lease(8)));
        assert!(h.self_timeout.is_some());
        assert!(h.backend.dry_capture_armed());
    }

    #[tokio::test]
    async fn queued_remote_promotion_cannot_revive_an_expired_temporary_capture() {
        let mut harness = Harness::new().await;
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ipc::CaptureKind::Temporary as i32,
                lease_id: lease(7),
                self_deadline_us: host_after_ms(400),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        assert!(matches!(harness.recv().await, Msg::CaptureReady(_)));
        harness.self_timeout.as_mut().unwrap().0 = Instant::now() - Duration::from_millis(1);
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ipc::CaptureKind::Remote as i32,
                lease_id: lease(7),
                self_deadline_us: 0,
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        assert!(matches!(harness.recv().await, Msg::Error(error)
            if error.code == "CAPTURE_FAILED" && error.lease_id == lease(7)));
        assert!(harness.held.is_none());
        assert!(harness.self_timeout.is_none());
        assert!(!harness.backend.dry_input_state().unwrap().1);
    }

    #[tokio::test]
    async fn failed_software_repeat_retires_its_lease_and_releases_native_holds() {
        let mut harness = Harness::new().await;
        harness.receiver(8).await;
        harness.send(safety_key(8, 1, 4, true)).await;
        assert!(matches!(harness.recv().await, Msg::InjectResult(_)));
        assert!(!harness.backend.dry_input_state().unwrap().0.is_empty());
        finish_repeat(
            &mut harness.agent,
            &mut harness.backend,
            &mut harness.repeat,
            &mut harness.deadline,
            &mut harness.self_timeout,
            &mut harness.held,
            Injected {
                applied: 0,
                os_error: "native repeat failed".into(),
                actual: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(harness.recv().await, Msg::Error(error)
            if error.code == "INJECTION_FAILED" && error.lease_id == lease(8)));
        assert!(harness.backend.dry_input_state().unwrap().0.is_empty());
        assert!(harness.held.is_none());
        assert!(harness.deadline.is_none());
        assert!(harness.repeat.as_ref().unwrap().holding().is_none());
    }

    #[tokio::test]
    async fn normal_agent_refuses_unscoped_recovery_release_without_retiring_receiver() {
        let mut harness = Harness::new().await;
        harness.receiver(9).await;
        harness.send(safety_key(9, 1, 4, true)).await;
        assert!(matches!(harness.recv().await, Msg::InjectResult(result)
            if result.applied_count == 1 && result.os_error.is_empty()));
        let deadline = harness.deadline.clone();

        harness
            .send(Msg::ReleaseKeys(ipc::ReleaseKeys {
                keys: vec![ipc::HidKey {
                    usage_page: 7,
                    usage: 4,
                    down: false,
                }],
                buttons: Vec::new(),
            }))
            .await;
        assert!(matches!(harness.recv().await, Msg::Error(error)
            if error.code == "PROTOCOL"));
        assert_eq!(harness.held, Some(lease(9)));
        assert_eq!(harness.deadline, deadline);
        assert!(harness
            .backend
            .dry_input_state()
            .unwrap()
            .0
            .keys
            .contains(&input_model::HidKey::keyboard(4)));

        harness.send(safety_key(9, 2, 4, false)).await;
        assert!(matches!(harness.recv().await, Msg::InjectResult(result)
            if result.applied_count == 1 && result.os_error.is_empty()));
        assert!(harness.backend.dry_input_state().unwrap().0.is_empty());
    }

    #[tokio::test]
    async fn lost_injection_reports_the_lease_even_when_native_release_fails() {
        let mut h = Harness::new().await;
        h.receiver(9).await;
        h.send(safety_key(9, 1, 4, true)).await;
        assert!(matches!(h.recv().await, Msg::InjectResult(_)));
        h.backend.fail_next_dry_release();
        let event = Event::Failed {
            code: ::ipc::agent::PORTAL_INJECTION_LOST,
            detail: "EIS closed".into(),
        };
        assert!(h.try_event(event).await.is_err());
        assert!(matches!(h.recv().await, Msg::Error(e)
            if e.lease_id == lease(9) && e.code == ::ipc::agent::PORTAL_INJECTION_LOST));
        assert!(h.held.is_none() && h.deadline.is_none());
        assert!(!h.backend.dry_input_state().unwrap().0.is_empty());
        release_native(&mut h.backend, true).await.unwrap();
    }

    #[tokio::test]
    async fn failed_normal_release_never_acknowledges_cleanup_or_forgets_uncertain_holds() {
        let mut harness = Harness::new().await;
        harness.receiver(9).await;
        harness.send(safety_key(9, 1, 4, true)).await;
        assert!(matches!(harness.recv().await, Msg::InjectResult(_)));
        harness.backend.fail_next_dry_release();
        let primary = handle_message(
            &mut harness.agent,
            &mut harness.backend,
            &harness.ready,
            &Msg::ReleaseSession(ipc::ReleaseSession { lease_id: lease(9) }),
            &mut harness.deadline,
            &mut harness.self_timeout,
            &mut harness.held,
            &mut harness.batch,
            &mut harness.displays,
            &mut harness.repeat,
            &mut harness.clipboard,
            false,
            &mut harness.injection_metrics,
            harness.clock,
        )
        .await
        .err()
        .expect("incomplete release must end the agent epoch");
        assert!(harness.held.is_none());
        assert!(harness.deadline.is_none());
        assert!(!harness.backend.dry_input_state().unwrap().0.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), harness.core.recv())
                .await
                .is_err(),
            "failed cleanup must not publish a positive Released"
        );
        let original = primary.to_string();
        harness.backend.fail_next_dry_release();
        let failure = finish_session(&mut harness.backend, Err(primary))
            .await
            .unwrap_err();
        assert_eq!(
            failure.to_string(),
            original,
            "cleanup must preserve the primary failure"
        );
        assert!(!harness.backend.dry_input_state().unwrap().0.is_empty());
        release_native(&mut harness.backend, true).await.unwrap();
        assert!(harness.backend.dry_input_state().unwrap().0.is_empty());
    }

    #[tokio::test]
    async fn source_end_capture_clears_its_timeout_without_arming_receiver_deadline() {
        let mut harness = Harness::new().await;
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ::protocol::ipc::CaptureKind::Temporary as i32,
                lease_id: lease(1),
                self_deadline_us: host_after_ms(500),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        harness.recv().await;
        harness
            .send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(1),
                deadline_us: host_after_ms(900),
            }))
            .await;
        assert!(
            harness.deadline.is_none(),
            "source cannot arm a receiver deadline"
        );

        harness
            .send(Msg::EndCapture(ipc::EndCapture {
                lease_id: lease(1),
                replay_buffered_locally: true,
            }))
            .await;
        match harness.recv().await {
            Msg::Released(released) => assert_eq!(released.lease_id, lease(1)),
            other => panic!("expected Released, got {other:?}"),
        }
        assert!(harness.self_timeout.is_none(), "capture is over");
        assert!(harness.held.is_none(), "the lease is no longer held");
        assert!(harness.deadline.is_none());
    }

    #[tokio::test]
    async fn arm_deadline_preserves_issuance_and_rejects_expired_or_oversized_budget() {
        let mut harness = Harness::new().await;
        harness.receiver(3).await;
        let deadline_us = host_after_ms(750);
        let now_us = ::ipc::clock::host_monotonic_us().unwrap();
        let queued = ipc::ArmDeadline {
            lease_id: lease(3),
            deadline_us: now_us + 500_000,
        };
        harness.send(Msg::ArmDeadline(queued)).await;
        let (due, _) = harness.deadline.clone().unwrap();
        assert!(due <= before(500));
        harness
            .send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(3),
                deadline_us,
            }))
            .await;
        let (due, _) = harness.deadline.clone().unwrap();
        assert!(due <= before(750));
        harness
            .send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(3),
                deadline_us: 1,
            }))
            .await;
        assert!(matches!(harness.recv().await, Msg::DeadlineExpired(_)));
        assert!(harness.held.is_none());
        assert!(harness.deadline.is_none());
        harness.receiver(4).await;
        harness
            .send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(4),
                deadline_us: host_after_ms(60_000),
            }))
            .await;
        assert!(matches!(harness.recv().await, Msg::DeadlineExpired(_)));
        assert!(harness.held.is_none());
    }

    #[tokio::test]
    async fn release_session_clears_both_clocks_and_the_lease() {
        let mut harness = Harness::new().await;
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ::protocol::ipc::CaptureKind::Temporary as i32,
                lease_id: lease(4),
                self_deadline_us: host_after_ms(400),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        harness.recv().await;
        assert!(harness.self_timeout.is_some());

        harness
            .send(Msg::ReleaseSession(ipc::ReleaseSession {
                lease_id: lease(4),
            }))
            .await;
        match harness.recv().await {
            Msg::Released(released) => assert_eq!(released.lease_id, lease(4)),
            other => panic!("expected Released, got {other:?}"),
        }
        assert!(harness.deadline.is_none());
        assert!(harness.self_timeout.is_none());
        assert!(harness.held.is_none());
    }

    #[tokio::test]
    async fn update_shutdown_releases_dry_capture_and_all_lease_clocks() {
        let mut harness = Harness::new().await;
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ipc::CaptureKind::Temporary as i32,
                lease_id: lease(4),
                self_deadline_us: host_after_ms(400),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        harness.recv().await;
        // A source has its own temporary capture clock, not an injection deadline.
        assert!(harness.held.is_some());
        assert!(harness.self_timeout.is_some());
        assert!(harness.deadline.is_none());

        harness.send(Msg::Shutdown(ipc::AgentShutdown {})).await;

        assert!(harness.held.is_none());
        assert!(harness.self_timeout.is_none());
        assert!(harness.deadline.is_none());
        assert_eq!(
            harness.repeat.as_ref().expect("software repeat").holding(),
            None
        );
    }

    #[tokio::test]
    async fn an_emergency_releases_every_capture_mode_and_discards_pending_input() {
        for kind in [
            ipc::CaptureKind::Observe,
            ipc::CaptureKind::Temporary,
            ipc::CaptureKind::Remote,
        ] {
            let mut harness = Harness::new().await;
            if kind == ipc::CaptureKind::Remote {
                harness
                    .send(Msg::BeginCapture(ipc::BeginCapture {
                        kind: ipc::CaptureKind::Temporary as i32,
                        lease_id: lease(5),
                        self_deadline_us: host_after_ms(500),
                        dev_capture_injected: false,
                        issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
                    }))
                    .await;
                harness.recv().await;
            }
            harness
                .send(Msg::BeginCapture(ipc::BeginCapture {
                    kind: kind as i32,
                    lease_id: lease(5),
                    self_deadline_us: host_after_ms(500),
                    dev_capture_injected: false,
                    issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
                }))
                .await;
            harness.recv().await;
            harness
                .event(Event::Input(input_model::InputEvent::Button {
                    button: input_model::MouseButton::Left,
                    state: input_model::KeyState::Down,
                }))
                .await;
            harness.at_edge = true;
            harness.activation = Some(ipc::PortalActivation::default());

            harness.event(Event::Emergency).await;
            match harness.recv().await {
                Msg::Emergency(fired) => assert_eq!(
                    fired.lease_id,
                    if kind == ipc::CaptureKind::Observe {
                        Vec::new()
                    } else {
                        lease(5)
                    }
                ),
                other => panic!("expected EmergencyFired, got {other:?}"),
            }
            assert!(harness.held.is_none(), "local control is restored first");
            assert!(harness.self_timeout.is_none());
            assert!(harness.batch.is_empty());
            assert!(!harness.at_edge);
            assert!(harness.activation.is_none());
        }
    }

    #[tokio::test]
    async fn observing_capture_does_not_replace_the_injection_permit() {
        let mut harness = Harness::new().await;
        harness.prepare(7).await;
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ipc::CaptureKind::Observe as i32,
                lease_id: Vec::new(),
                self_deadline_us: 0,
                dev_capture_injected: false,
                issued_at_us: 0,
            }))
            .await;
        assert!(matches!(harness.recv().await, Msg::CaptureReady(_)));
        harness
            .send(Msg::EndCapture(ipc::EndCapture {
                lease_id: Vec::new(),
                replay_buffered_locally: true,
            }))
            .await;
        assert!(matches!(harness.recv().await, Msg::Released(_)));
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(7),
                input_batch_seq: 1,
                events: vec![ipc::LocalEvent {
                    ev: Some(ipc::local_event::Ev::Pointer(ipc::PointerAbs {
                        display_id: String::new(),
                        x: 10.0,
                        y: 20.0,
                    })),
                    ..Default::default()
                }],
            }))
            .await;
        assert!(
            matches!(harness.recv().await, Msg::InjectResult(result) if result.applied_count == 1)
        );
        harness.event(Event::Emergency).await;
        assert!(
            matches!(harness.recv().await, Msg::Emergency(event) if event.lease_id == lease(7))
        );
    }

    #[tokio::test]
    async fn empty_lease_capture_release_preserves_receiver_state() {
        let mut harness = Harness::new().await;
        harness
            .send(Msg::PrepareInject(ipc::PrepareInject {
                lease_id: lease(7),
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        harness.recv().await;
        harness
            .send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(7),
                deadline_us: host_after_ms(900),
            }))
            .await;
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(7),
                input_batch_seq: 1,
                events: vec![ipc::LocalEvent {
                    ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                        usage_page: 7,
                        usage: 0x04,
                        down: true,
                    })),
                    ..Default::default()
                }],
            }))
            .await;
        harness.recv().await;
        let timeout = (Instant::now() + Duration::from_secs(1), lease(7));
        harness.self_timeout = Some(timeout.clone());
        harness.deadline = Some(timeout.clone());
        harness
            .send(Msg::EndCapture(ipc::EndCapture {
                lease_id: Vec::new(),
                replay_buffered_locally: true,
            }))
            .await;
        let Msg::Released(released) = harness.recv().await else {
            panic!("expected Released")
        };
        assert!(released.lease_id.is_empty());
        assert_eq!(released.keys_released, 0);
        assert_eq!(released.buttons_released, 0);
        assert_eq!(harness.held, Some(lease(7)));
        assert_eq!(harness.self_timeout, Some(timeout.clone()));
        assert_eq!(harness.deadline, Some(timeout));
        assert_eq!(
            harness.repeat.as_ref().unwrap().holding(),
            Some(input_model::HidKey::keyboard(0x04))
        );
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(7),
                input_batch_seq: 2,
                events: vec![ipc::LocalEvent {
                    ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                        usage_page: 7,
                        usage: 4,
                        down: false,
                    })),
                    ..Default::default()
                }],
            }))
            .await;
        assert!(
            matches!(harness.recv().await, Msg::InjectResult(result) if result.applied_count == 1)
        );
        // Dry injection has no native ledger. The assertions above exercise the real
        // session-owned receiver state; native EIS pressed-state needs a compositor.
    }

    #[tokio::test]
    async fn expired_deadline_blocks_input_before_timer_service() {
        let mut harness = Harness::new().await;
        harness.prepare(7).await;
        harness.deadline = Some((Instant::now(), lease(7)));
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(7),
                input_batch_seq: 1,
                events: vec![ipc::LocalEvent {
                    ev: Some(ipc::local_event::Ev::Pointer(ipc::PointerAbs {
                        display_id: String::new(),
                        x: 10.0,
                        y: 20.0,
                    })),
                    ..Default::default()
                }],
            }))
            .await;
        let mut rejected = false;
        let mut expired = false;
        for _ in 0..2 {
            match harness.recv().await {
                Msg::DeadlineExpired(fired) => {
                    assert_eq!(fired.lease_id, lease(7));
                    expired = true;
                }
                Msg::InjectResult(result) => {
                    assert_eq!(result.applied_count, 0);
                    assert!(!result.os_error.is_empty());
                    rejected = true;
                }
                other => panic!("unexpected frame while a due deadline blocks input: {other:?}"),
            }
        }
        assert!(
            expired && rejected,
            "a due deadline blocks input and is reported"
        );
        harness
            .send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(7),
                deadline_us: host_after_ms(1000),
            }))
            .await;
        assert!(
            harness.deadline.is_none(),
            "a retired injection lease cannot rearm"
        );
    }

    #[tokio::test]
    async fn deadline_silence_and_takeover_retire_injection_permit() {
        for path in 0..3 {
            let mut harness = Harness::new().await;
            harness.prepare(7).await;
            if path == 2 {
                harness
                    .event(Event::LocalTakeover {
                        reason: "key",
                        distance_px: None,
                    })
                    .await;
                assert!(matches!(harness.recv().await, Msg::LocalInput(_)));
            } else {
                if path == 0 {
                    harness.deadline = Some((Instant::now(), lease(7)));
                }
                let mut released = false;
                let mut watchdog = Watchdog::for_core_silence_ms(300, 0).unwrap();
                service_timers(
                    &mut harness.agent,
                    &mut harness.backend,
                    &mut harness.repeat,
                    &mut harness.deadline,
                    &mut harness.self_timeout,
                    &mut harness.held,
                    &mut released,
                    &mut watchdog,
                    if path == 1 { 301 } else { 0 },
                )
                .await
                .unwrap();
                if path == 0 {
                    assert!(matches!(harness.recv().await, Msg::DeadlineExpired(_)));
                } else {
                    assert!(released);
                }
            }
            harness
                .send(Msg::ArmDeadline(ipc::ArmDeadline {
                    lease_id: lease(7),
                    deadline_us: host_after_ms(1000),
                }))
                .await;
            assert!(harness.deadline.is_none());
            harness
                .send(Msg::Inject(ipc::Inject {
                    lease_id: lease(7),
                    input_batch_seq: 1,
                    events: vec![ipc::LocalEvent {
                        ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                            usage_page: 7,
                            usage: 4,
                            down: true,
                        })),
                        ..Default::default()
                    }],
                }))
                .await;
            assert!(matches!(harness.recv().await, Msg::InjectResult(result)
                if result.applied_count == 0 && !result.os_error.is_empty()));
        }
    }

    /// Rule 9 (KVM-035): the receiver hands its ledger back *before* core hears about the
    /// takeover, and the frame names the lease that was injecting here.
    #[tokio::test]
    async fn a_receiver_takeover_releases_first_and_reports_the_lease() {
        let mut harness = Harness::new().await;
        harness
            .send(Msg::PrepareInject(ipc::PrepareInject {
                lease_id: lease(7),
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        harness.recv().await;

        harness
            .event(Event::LocalTakeover {
                reason: "key",
                distance_px: None,
            })
            .await;
        match harness.recv().await {
            Msg::LocalInput(detected) => assert_eq!(detected.lease_id, lease(7)),
            other => panic!("expected LocalInputDetected, got {other:?}"),
        }
        assert!(
            harness.held.is_none(),
            "the ledger is released before core is told (rule 9)"
        );
    }

    /// KVM-036 / AC-14: the guard frame is what stops the software engine, and silence after
    /// it never produces another repeat.
    #[tokio::test]
    async fn the_repeat_guard_stops_the_software_engine() {
        let mut harness = Harness::new().await;
        harness.receiver(9).await;
        harness
            .send(Msg::Inject(ipc::Inject {
                lease_id: lease(9),
                input_batch_seq: 1,
                events: vec![ipc::LocalEvent {
                    ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                        usage_page: 7,
                        usage: 0x04,
                        down: true,
                    })),
                    ..Default::default()
                }],
            }))
            .await;
        match harness.recv().await {
            Msg::InjectResult(result) => assert_eq!(result.applied_count, 1),
            other => panic!("expected an InjectResult, got {other:?}"),
        }
        let holding = input_model::HidKey::keyboard(0x04);
        assert_eq!(
            harness.repeat.as_ref().expect("software mode").holding(),
            Some(holding),
            "an injected key-down takes the repeat slot"
        );

        #[derive(Clone, Default)]
        struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for LogBuffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let output = LogBuffer::default();
        let writer = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        use tracing::instrument::WithSubscriber;
        harness
            .send(Msg::StopRepeat(ipc::StopRepeat { lease_id: lease(9) }))
            .with_subscriber(subscriber)
            .await;
        let output = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("repeat guard: software repeat stopped"));
        assert!(output.contains("repeats=0"));
        for private in ["key=", "HidKey", "page", "usage", "evdev"] {
            assert!(
                !output.contains(private),
                "private key diagnostic: {private}"
            );
        }
        let engine = harness.repeat.as_mut().expect("software mode");
        assert_eq!(engine.holding(), None);
        assert_eq!(
            engine.due(u64::MAX / 2),
            None,
            "the guard ends the repeat for good"
        );
    }

    #[tokio::test]
    async fn a_queue_overflow_ends_the_capture_and_is_reported() {
        let mut harness = Harness::new().await;
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ipc::CaptureKind::Temporary as i32,
                lease_id: lease(6),
                self_deadline_us: host_after_ms(500),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        harness.recv().await;
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ::protocol::ipc::CaptureKind::Remote as i32,
                lease_id: lease(6),
                self_deadline_us: host_after_ms(0),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        harness.recv().await;

        harness.event(Event::QueueOverflow).await;
        match harness.recv().await {
            Msg::Error(error) => {
                assert_eq!(error.code, "QUEUE_OVERFLOW", "rule 2 names the overflow");
                assert_eq!(error.lease_id, lease(6));
                assert!(!error.detail.is_empty());
            }
            other => panic!("expected an AgentError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_capture_failure_is_reported_as_capture_failed() {
        let mut harness = Harness::new().await;
        harness
            .event(Event::Failed {
                code: "CAPTURE_FAILED",
                detail: "no X connection".to_owned(),
            })
            .await;
        match harness.recv().await {
            Msg::Error(error) => assert_eq!(error.code, "CAPTURE_FAILED"),
            other => panic!("expected an AgentError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_ping_is_answered_with_the_same_nonce() {
        let mut harness = Harness::new().await;
        harness.send(Msg::Ping(ipc::Ping { nonce: 42 })).await;
        match harness.recv().await {
            Msg::Pong(pong) => assert_eq!(pong.nonce, 42),
            other => panic!("expected Pong, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_second_attach_and_an_unknown_capture_kind_are_protocol_errors() {
        let mut harness = Harness::new().await;
        harness
            .send(Msg::Attach(ipc::AgentAttach {
                takeover_detection: ipc::TakeoverDetection::Auto as i32,
                takeover_threshold_px: 12,
                repeat_mode: ipc::RepeatMode::ReceiverSoftware as i32,
                launch_token: vec![0u8; 32],
                mode: AgentMode::Normal as i32,
                emergency_hotkey: HOTKEY.to_owned(),
                backend_override: ::protocol::ipc::BackendKind::Auto as i32,
                restore_tokens: Vec::new(),
                require_emergency_hotkey: true,
                core_silence_ms: 300,
                allow_portal_sessions: false,
                edge_effects: true,
                hide_cursor: true,
                hotkeys: Vec::new(),
                extra_hotkeys: Vec::new(),
                accept_edge_pressure: false,
            }))
            .await;
        match harness.recv().await {
            Msg::Error(error) => assert_eq!(error.code, "PROTOCOL"),
            other => panic!("expected an AgentError, got {other:?}"),
        }

        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: 0,
                lease_id: lease(1),
                self_deadline_us: host_after_ms(100),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
        match harness.recv().await {
            Msg::Error(error) => assert_eq!(error.code, "PROTOCOL"),
            other => panic!("expected an AgentError, got {other:?}"),
        }
    }

    #[test]
    fn recovery_allows_only_the_release_and_the_shutdown() {
        let recovery = AgentMode::Recovery as i32;
        let normal = AgentMode::Normal as i32;

        for allowed in [
            Msg::ReleaseKeys(ipc::ReleaseKeys {
                keys: Vec::new(),
                buttons: Vec::new(),
            }),
            Msg::Shutdown(ipc::AgentShutdown {}),
        ] {
            assert!(
                ::ipc::agent::mode_allows(recovery, &allowed),
                "{allowed:?} is part of the RECOVERY allow-list (rule 7)"
            );
        }

        let refused = [
            Msg::Attach(ipc::AgentAttach::default()),
            Msg::BeginCapture(ipc::BeginCapture::default()),
            Msg::EndCapture(ipc::EndCapture::default()),
            Msg::PrepareInject(ipc::PrepareInject::default()),
            Msg::Inject(ipc::Inject::default()),
            Msg::ArmDeadline(ipc::ArmDeadline::default()),
            Msg::ReleaseSession(ipc::ReleaseSession::default()),
            Msg::Ping(ipc::Ping::default()),
            Msg::QueryDisplays(ipc::QueryDisplays {}),
            Msg::ForgetPortalGrants(ipc::ForgetPortalGrants {}),
        ];
        for message in refused {
            assert!(
                !::ipc::agent::mode_allows(recovery, &message),
                "{message:?} must be refused in RECOVERY"
            );
            assert!(
                ::ipc::agent::mode_allows(normal, &message),
                "{message:?} is allowed in NORMAL"
            );
        }
    }

    fn safety_key(byte: u8, seq: u64, usage: u32, down: bool) -> Msg {
        Msg::Inject(ipc::Inject {
            lease_id: lease(byte),
            input_batch_seq: seq,
            events: vec![ipc::LocalEvent {
                ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                    usage_page: 7,
                    usage,
                    down,
                })),
                ..Default::default()
            }],
        })
    }

    async fn safety_capture(harness: &mut Harness, byte: u8, kind: ipc::CaptureKind) {
        harness
            .send(Msg::BeginCapture(ipc::BeginCapture {
                kind: kind as i32,
                lease_id: lease(byte),
                self_deadline_us: host_after_ms(500),
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
    }

    #[tokio::test]
    async fn waking_discards_temporary_capture_and_refuses_a_pre_sleep_prepare_even_with_another_id(
    ) {
        let mut h = Harness::new().await;
        safety_capture(&mut h, 5, ipc::CaptureKind::Temporary).await;
        assert!(matches!(h.recv().await, Msg::CaptureReady(_)));
        h.event(Event::AtEdge {
            barrier_id: Some(1),
            activation: ipc::PortalActivation::default(),
        })
        .await;
        h.event(Event::Input(input_model::InputEvent::PointerAbsolute(
            input_model::Position::new(4., 8.),
        )))
        .await;
        assert!(h.at_edge && !h.batch.is_empty() && h.self_timeout.is_some());
        let stale = ::ipc::clock::host_monotonic_us().unwrap();
        h.event(Event::Resumed).await;
        assert!(!h.backend.dry_capture_armed());
        assert!(h.batch.is_empty() && !h.at_edge && h.activation.is_none());
        assert!(h.self_timeout.is_none());
        assert!(
            matches!(h.recv().await, Msg::SessionEvent(e) if e.kind() == ipc::SessionEventKind::SessionEventSuspend)
        );
        assert!(matches!(h.recv().await, Msg::Released(r) if r.lease_id == lease(5)));
        assert!(
            matches!(h.recv().await, Msg::SessionEvent(e) if e.kind() == ipc::SessionEventKind::SessionEventResume)
        );
        h.send(Msg::PrepareInject(ipc::PrepareInject {
            lease_id: lease(6),
            issued_at_us: stale,
        }))
        .await;
        assert!(matches!(h.recv().await, Msg::Error(e) if e.code == "CAPTURE_FAILED"));
        assert!(h.held.is_none());
    }

    #[tokio::test]
    async fn a_failed_wake_release_never_reports_a_safe_resume() {
        let mut h = Harness::new().await;
        h.receiver(4).await;
        h.send(safety_key(4, 1, 4, true)).await;
        assert!(matches!(h.recv().await, Msg::InjectResult(r) if r.applied_count == 1));
        h.backend.fail_next_dry_release();
        assert!(h.try_event(Event::Resumed).await.is_err());
        assert!(h.held.is_none());
        assert_eq!(h.backend.dry_input_state().unwrap().0.keys.len(), 1);
        h.quiet().await;
    }

    #[tokio::test]
    async fn physical_capture_snapshot_precedes_input_and_blocks_suppression() {
        let mut h = Harness::new().await;
        h.event(Event::Input(input_model::InputEvent::Key {
            key: input_model::HidKey::keyboard(4),
            state: input_model::KeyState::Down,
        }))
        .await;
        let frame = h.core.recv().await.unwrap();
        let Some(Msg::PhysicalPressed(pressed)) = frame.msg else {
            panic!("physical snapshot missing")
        };
        assert!(pressed.known);
        assert_eq!(pressed.keys.len(), 1);
        assert_eq!(pressed.keys[0].usage, 4);
        safety_capture(&mut h, 1, ipc::CaptureKind::Temporary).await;
        assert!(matches!(h.recv().await, Msg::CaptureReady(_)));
        safety_capture(&mut h, 1, ipc::CaptureKind::Remote).await;
        let Msg::Error(error) = h.recv().await else {
            panic!("held commit was admitted")
        };
        assert_eq!(error.code, "CAPTURE_FAILED");
        assert_eq!(error.lease_id, lease(1));
        assert!(h.held.is_none());
        assert!(!h.backend.dry_input_state().unwrap().1);
    }

    #[tokio::test]
    async fn every_terminal_release_fences_queued_input_prepare_and_old_controls() {
        for terminal in 0..5 {
            let mut h = Harness::new().await;
            h.receiver(1).await;
            let stale_prepare = Msg::PrepareInject(ipc::PrepareInject {
                lease_id: lease(1),
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            });
            h.send(safety_key(1, 1, 4, true)).await;
            assert!(
                matches!(h.recv().await, Msg::InjectResult(result) if result.applied_count == 1)
            );
            assert_eq!(h.backend.dry_input_state().unwrap().0.keys.len(), 1);
            match terminal {
                0 => {
                    h.event(Event::Emergency).await;
                    h.recv().await;
                }
                1 => {
                    h.event(Event::LocalTakeover {
                        reason: "key",
                        distance_px: None,
                    })
                    .await;
                    h.recv().await;
                }
                4 => {
                    h.event(Event::Resumed).await;
                    assert!(
                        matches!(h.recv().await, Msg::SessionEvent(e) if e.kind() == ipc::SessionEventKind::SessionEventSuspend)
                    );
                    assert!(
                        matches!(h.recv().await, Msg::Released(r) if r.lease_id == lease(1) && r.keys_released == 1)
                    );
                    assert!(
                        matches!(h.recv().await, Msg::SessionEvent(e) if e.kind() == ipc::SessionEventKind::SessionEventResume)
                    );
                    assert_eq!(h.repeat.as_mut().unwrap().due(10_000), None);
                }
                _ => {
                    if terminal == 2 {
                        h.deadline = Some((Instant::now(), lease(1)));
                    }
                    let mut watchdog = Watchdog::for_core_silence_ms(300, 0).unwrap();
                    let mut released = false;
                    service_timers(
                        &mut h.agent,
                        &mut h.backend,
                        &mut h.repeat,
                        &mut h.deadline,
                        &mut h.self_timeout,
                        &mut h.held,
                        &mut released,
                        &mut watchdog,
                        if terminal == 3 { 301 } else { 0 },
                    )
                    .await
                    .unwrap();
                    if terminal == 2 {
                        h.recv().await;
                    }
                }
            }
            assert!(h.held.is_none());
            assert!(h.deadline.is_none());
            assert!(h.backend.dry_input_state().unwrap().0.is_empty());
            h.send(stale_prepare).await;
            assert!(matches!(h.recv().await, Msg::Error(_)));
            h.send(Msg::PrepareInject(ipc::PrepareInject {
                lease_id: lease(1),
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
            assert!(
                matches!(h.recv().await, Msg::Error(_)),
                "completed lease ID was revived with a fresh timestamp"
            );
            h.send(Msg::ArmDeadline(ipc::ArmDeadline {
                lease_id: lease(1),
                deadline_us: host_after_ms(900),
            }))
            .await;
            h.send(safety_key(1, 2, 4, true)).await;
            assert!(
                matches!(h.recv().await, Msg::InjectResult(result) if result.applied_count == 0)
            );
            assert!(h.deadline.is_none());
            assert!(h.backend.dry_input_state().unwrap().0.is_empty());
            h.receiver(2).await;
            h.send(safety_key(2, 1, 5, true)).await;
            assert!(
                matches!(h.recv().await, Msg::InjectResult(result) if result.applied_count == 1)
            );
            let deadline = h.deadline.clone();
            h.send(safety_key(1, 3, 4, true)).await;
            assert!(
                matches!(h.recv().await, Msg::InjectResult(result) if result.applied_count == 0)
            );
            for message in [
                Msg::ArmDeadline(ipc::ArmDeadline {
                    lease_id: lease(1),
                    deadline_us: host_after_ms(800),
                }),
                Msg::StopRepeat(ipc::StopRepeat { lease_id: lease(1) }),
                Msg::ReleaseSession(ipc::ReleaseSession { lease_id: lease(1) }),
                Msg::EndCapture(ipc::EndCapture {
                    lease_id: lease(1),
                    replay_buffered_locally: true,
                }),
            ] {
                h.send(message).await;
            }
            assert_eq!(h.deadline, deadline);
            assert_eq!(h.held, Some(lease(2)));
            assert_eq!(
                h.repeat.as_ref().unwrap().holding(),
                Some(input_model::HidKey::keyboard(5))
            );
            assert_eq!(h.backend.dry_input_state().unwrap().0.keys.len(), 1);
        }
    }

    #[tokio::test]
    async fn idle_prepared_duplicate_and_nonfinite_input_never_reach_native_work() {
        let mut h = Harness::new().await;
        h.send(safety_key(1, 1, 4, true)).await;
        assert!(matches!(h.recv().await, Msg::InjectResult(result) if result.applied_count == 0));
        // Physical source holds do not gate receiver admission.
        h.event(Event::Input(input_model::InputEvent::Key {
            key: input_model::HidKey::keyboard(6),
            state: input_model::KeyState::Down,
        }))
        .await;
        h.send(Msg::PrepareInject(ipc::PrepareInject {
            lease_id: lease(1),
            issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
        }))
        .await;
        assert!(matches!(h.recv().await, Msg::Ready(_)));
        h.send(safety_key(1, 1, 4, true)).await;
        assert!(matches!(h.recv().await, Msg::InjectResult(result) if result.applied_count == 0));
        h.send(Msg::ArmDeadline(ipc::ArmDeadline {
            lease_id: lease(1),
            deadline_us: host_after_ms(900),
        }))
        .await;
        h.send(safety_key(1, 2, 4, true)).await;
        assert!(matches!(h.recv().await, Msg::InjectResult(result) if result.applied_count == 1));
        h.send(safety_key(1, 2, 5, true)).await;
        assert!(matches!(h.recv().await, Msg::InjectResult(result) if result.applied_count == 0));
        h.send(Msg::Inject(ipc::Inject {
            lease_id: lease(1),
            input_batch_seq: 3,
            events: vec![ipc::LocalEvent {
                ev: Some(ipc::local_event::Ev::Pointer(ipc::PointerAbs {
                    x: f64::NAN,
                    ..Default::default()
                })),
                ..Default::default()
            }],
        }))
        .await;
        assert!(matches!(h.recv().await, Msg::Error(error) if error.code == "INJECTION_FAILED"));
        assert!(h.held.is_none());
        assert!(h.backend.dry_input_state().unwrap().0.is_empty());
    }

    #[tokio::test]
    async fn every_capture_failure_reports_its_source_lease_and_releases_locally() {
        for event in [
            Event::QueueOverflow,
            Event::Failed {
                code: "CAPTURE_FAILED",
                detail: "capture disconnected".to_owned(),
            },
            Event::Failed {
                code: "PORTAL_SESSION_LOST",
                detail: "portal disconnected".to_owned(),
            },
        ] {
            let mut h = Harness::new().await;
            safety_capture(&mut h, 1, ipc::CaptureKind::Temporary).await;
            h.recv().await;
            safety_capture(&mut h, 1, ipc::CaptureKind::Remote).await;
            h.recv().await;
            h.event(event).await;
            let Msg::Error(error) = h.recv().await else {
                panic!("capture error missing")
            };
            assert_eq!(error.lease_id, lease(1));
            assert!(h.held.is_none());
            assert!(h.self_timeout.is_none());
            assert!(!h.backend.dry_input_state().unwrap().1);
            assert!(h.batch.is_empty());
        }
    }

    #[tokio::test]
    async fn send_error_cleanup_releases_dry_native_ledger_before_returning_original_error() {
        let mut h = Harness::new().await;
        h.receiver(1).await;
        h.send(safety_key(1, 1, 4, true)).await;
        h.recv().await;
        assert!(!h.backend.dry_input_state().unwrap().0.is_empty());
        drop(h.core);
        let mut failure = None;
        // The real writer must encounter BrokenPipe; saturation makes this deterministic
        // without receiving the independent LostCore notification.
        for _ in 0..34 {
            if let Err(error) = send_error(&mut h.agent, "TEST", "writer closed").await {
                failure = Some(error);
                break;
            }
        }
        let original = failure.expect("real IPC sender must fail after writer closes");
        let expected = original.to_string();
        let error = finish_session(&mut h.backend, Err(original))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), expected);
        let (pressed, armed, releases) = h.backend.dry_input_state().unwrap();
        assert!(pressed.is_empty());
        assert!(!armed);
        assert!(releases > 0);
    }

    #[test]
    fn delayed_deadline_conversion_never_restarts_the_issuance_budget() {
        let issue = Instant::now();
        let original = issue + Duration::from_millis(500);
        assert_eq!(
            deadline_at(issue, Some(10_000_000), 10_500_000),
            Some(original)
        );
        assert_eq!(
            deadline_at(
                issue + Duration::from_millis(250),
                Some(10_250_000),
                10_500_000
            ),
            Some(original)
        );
        assert!(deadline_at(original, Some(10_500_000), 10_500_000).is_none());
        assert!(deadline_at(issue, None, 10_500_000).is_none());
        assert!(deadline_at(issue, Some(10_000_000), u64::MAX).is_none());
    }

    #[tokio::test]
    async fn activity_is_one_bit_after_release_and_no_events_are_forwarded_while_following() {
        use input_model::{
            HidKey, InputEvent,
            KeyState::{Down, Up},
        };
        let mut h = Harness::new().await;
        let arm = |generation| {
            Msg::WatchActivity(ipc::WatchActivity {
                generation,
                threshold_px: 12,
            })
        };
        h.send(arm(1)).await;
        assert!(matches!(h.recv().await,Msg::LocalActivity(r) if r.observed_us==0));
        h.ready
            .capabilities
            .push(::ipc::agent::WATCH_ACTIVITY.into());
        h.send(arm(2)).await;
        let key = |usage, state| {
            Event::Input(InputEvent::Key {
                key: HidKey::keyboard(usage),
                state,
            })
        };
        for (usage, state) in [(0xe0, Down), (4, Down), (4, Up), (0xe0, Up), (4, Down)] {
            h.event(key(usage, state)).await;
        }
        h.event(Event::EdgePressure { dx: 8., dy: 0. }).await;
        h.quiet().await;
        h.event(key(4, Up)).await;
        assert!(
            matches!(h.recv().await,Msg::LocalActivity(r) if r.generation==2 && r.observed_us!=0)
        );
        h.event(key(5, Down)).await;
        h.event(key(5, Up)).await;
        h.quiet().await;
        assert!(h.batch.is_empty());
        h.prepare(9).await;
        assert!(h.held.activity.is_none());
        h.send(arm(3)).await;
        assert!(
            matches!(h.recv().await,Msg::LocalActivity(r) if r.generation==3 && r.observed_us==0)
        );
        h.send(arm(0)).await;
        assert!(h.held.matches(&lease(9)) && h.held.receiver);
    }

    async fn safety_physical_key(h: &mut Harness, usage: u16, state: input_model::KeyState) {
        h.event(Event::Input(input_model::InputEvent::Key {
            key: input_model::HidKey::keyboard(usage),
            state,
        }))
        .await;
        assert!(matches!(
            h.core.recv().await.unwrap().msg,
            Some(Msg::PhysicalPressed(_))
        ));
    }

    #[tokio::test]
    async fn edge_permission_requires_a_fresh_empty_physical_report_and_cannot_turn_into_switch_next(
    ) {
        let mut h = Harness::new().await;
        safety_physical_key(&mut h, 0xe0, input_model::KeyState::Down).await;
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::ArmEdge,
            issued_at: Instant::now(),
        })
        .await;
        service_pending_switch(&mut h.agent, &h.backend, &mut h.held)
            .await
            .unwrap();
        h.quiet().await;
        safety_physical_key(&mut h, 0xe0, input_model::KeyState::Up).await;
        service_pending_switch(&mut h.agent, &h.backend, &mut h.held)
            .await
            .unwrap();
        assert!(
            matches!(h.core.recv().await.unwrap().msg,Some(Msg::PhysicalPressed(s)) if s.known && s.keys.is_empty() && s.buttons.is_empty())
        );
        assert!(
            matches!(h.recv().await,Msg::HotkeyPressed(key) if key.action==ipc::HotkeyAction::ArmEdge as i32)
        );
    }

    #[tokio::test]
    async fn clamped_pressure_can_be_reported_but_not_injected_or_copied_into_a_lease() {
        let mut h = Harness::new().await;
        let event = Event::EdgePressure { dx: -4., dy: 2. };
        h.event(event.clone()).await;
        let sample = h.batch.pop().unwrap();
        assert!(
            matches!(&sample.ev,Some(ipc::local_event::Ev::Pressure(pressure)) if pressure.dx == -4. && pressure.dy == 2.)
        );
        assert!(backend::to_input_event(&sample).is_none());
        h.held
            .capture(vec![1; 16], input_model::CaptureKind::Remote);
        h.event(event).await;
        assert!(h.batch.is_empty());
    }

    #[tokio::test]
    async fn switch_hotkey_waits_for_chord_and_unrelated_key_release_then_emits_once() {
        let mut h = Harness::new().await;
        safety_physical_key(&mut h, 0xe0, input_model::KeyState::Down).await;
        let issued_at = Instant::now();
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at,
        })
        .await;
        let deadline = h.held.switch_pending;
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at: Instant::now(),
        })
        .await;
        assert_eq!(
            h.held.switch_pending, deadline,
            "repeated intent reset the admission budget"
        );
        safety_physical_key(&mut h, 4, input_model::KeyState::Down).await;
        safety_physical_key(&mut h, 0xe0, input_model::KeyState::Up).await;
        service_pending_switch(&mut h.agent, &h.backend, &mut h.held)
            .await
            .unwrap();
        assert!(
            h.held.switch_pending.is_some(),
            "unrelated held key did not gate switching"
        );
        h.quiet().await;
        safety_physical_key(&mut h, 4, input_model::KeyState::Up).await;
        service_pending_switch(&mut h.agent, &h.backend, &mut h.held)
            .await
            .unwrap();
        assert!(
            matches!(h.recv().await, Msg::HotkeyPressed(hotkey) if hotkey.action == ipc::HotkeyAction::SwitchNext as i32)
        );
        assert!(h.held.switch_pending.is_none());
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at,
        })
        .await;
        service_pending_switch(&mut h.agent, &h.backend, &mut h.held)
            .await
            .unwrap();
        h.quiet().await;
    }

    #[tokio::test]
    async fn switch_hotkey_expiry_emergency_and_config_loss_discard_pending_intent() {
        let mut h = Harness::new().await;
        safety_physical_key(&mut h, 0xe0, input_model::KeyState::Down).await;
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at: Instant::now() - SWITCH_RELEASE_WINDOW - Duration::from_millis(1),
        })
        .await;
        assert!(
            h.held.switch_pending.is_none(),
            "queue delivery restarted an expired gesture"
        );
        let issued_at = Instant::now();
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at,
        })
        .await;
        assert!(h.held.switch_pending.is_some());
        h.held.switch_pending = Some((Instant::now(), config::HotkeyAction::SwitchNext));
        service_pending_switch(&mut h.agent, &h.backend, &mut h.held)
            .await
            .unwrap();
        assert!(h.held.switch_pending.is_none());
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at: Instant::now(),
        })
        .await;
        h.event(Event::Emergency).await;
        assert!(matches!(h.recv().await, Msg::Emergency(_)));
        assert!(h.held.switch_pending.is_none());
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at,
        })
        .await;
        assert!(
            h.held.switch_pending.is_none(),
            "pre-emergency queued gesture resurrected"
        );
        safety_physical_key(&mut h, 0xe0, input_model::KeyState::Up).await;
        service_pending_switch(&mut h.agent, &h.backend, &mut h.held)
            .await
            .unwrap();
        h.quiet().await;
        safety_physical_key(&mut h, 0xe0, input_model::KeyState::Down).await;
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at: Instant::now(),
        })
        .await;
        h.send(Msg::SetHotkeys(ipc::SetHotkeys {
            bindings: Vec::new(),
        }))
        .await;
        assert!(h.held.switch_pending.is_none());
        assert!(matches!(h.recv().await, Msg::HotkeysResult(_)));
        h.event(Event::HotkeyPressed {
            action: config::HotkeyAction::SwitchNext,
            issued_at: Instant::now(),
        })
        .await;
        h.event(Event::Failed {
            code: "CAPTURE_FAILED",
            detail: "backend lost".to_owned(),
        })
        .await;
        assert!(matches!(h.recv().await, Msg::Error(_)));
        assert!(h.held.switch_pending.is_none());
    }

    #[tokio::test]
    async fn queued_temporary_capture_never_restarts_an_expired_or_invalid_budget() {
        for self_deadline_us in [1, host_after_ms(60_000)] {
            let mut h = Harness::new().await;
            h.send(Msg::BeginCapture(ipc::BeginCapture {
                kind: ipc::CaptureKind::Temporary as i32,
                lease_id: lease(1),
                self_deadline_us,
                dev_capture_injected: false,
                issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
            }))
            .await;
            assert!(matches!(h.recv().await, Msg::Error(error)
                if error.code == "CAPTURE_FAILED" && error.lease_id == lease(1)));
            assert!(h.held.is_none());
            assert!(h.self_timeout.is_none());
            assert!(!h.backend.dry_input_state().unwrap().1);
        }
    }
}
