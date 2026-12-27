//! The pure mapping between the FSM's vocabulary and everything outside it.
//!
//! `bifrost-core` runs one event loop that has three foreign vocabularies around the
//! sans-IO `focus_router`:
//!
//! * [`fr::Output`] → [`Effect`]: what to do with each decision (network, agent,
//!   timer, notice). The network arm is translated by `transport`; the agent arm is
//!   translated here into `protocol::ipc` frames, which is the part worth testing
//!   without a socket or a child process.
//! * `protocol::ipc::AgentFrame` → [`AgentSignal`]: the events the FSM consumes.
//! * [`wire::Hello`]: what this node tells its peers about itself.
//!
//! A few IPC messages cannot answer the FSM on their own, which is why
//! [`AgentContext`] exists: `AgentReady` is the reply to `PrepareInject` (there is no
//! dedicated "ready" message in `ipc.proto`) and carries no lease id, and the
//! `InjectResult` status has to be derived from the batch that was offered.

use std::collections::VecDeque;

use focus_router as fr;
use geometry::NodeId;
use input_model::{InputEvent, KeyState, MouseButton};
use platform_probe::Capabilities;
use protocol::ipc;
use protocol::wire;

/// One side effect the loop must perform.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// One message to one peer.
    Send { peer: NodeId, message: fr::Message },
    /// A message to every established link (`OwnerClaim`/`OwnerState`).
    Broadcast { message: fr::Message },
    /// One command to the agent; [`agent_command`] turns it into the IPC frame.
    Agent(fr::AgentCommand),
    /// Arm (or re-arm) one timer, on the loop's millisecond clock.
    Arm { timer: fr::Timer, deadline_ms: u64 },
    /// Cancel one timer.
    Cancel { timer: fr::Timer },
    /// Close one link with a reason.
    CloseLink { peer: NodeId, code: fr::ErrorCode },
    /// A state transition or a refusal, for the log and the control channel.
    Notice(fr::Notice),
    /// A bounded lease-liveness snapshot, never a wire or input event.
    LeaseDiagnostic(fr::LeaseDiagnosticSnapshot),
}

/// Classifies every `Output` the FSM produced, in order.
pub fn effects(outputs: &[fr::Output]) -> Vec<Effect> {
    outputs.iter().map(effect).collect()
}

fn effect(output: &fr::Output) -> Effect {
    match output {
        fr::Output::Send { peer, message } => Effect::Send {
            peer: *peer,
            message: message.clone(),
        },
        fr::Output::Broadcast(message) => Effect::Broadcast {
            message: message.clone(),
        },
        fr::Output::Agent(command) => Effect::Agent(command.clone()),
        fr::Output::ArmTimer { timer, deadline_ms } => Effect::Arm {
            timer: *timer,
            deadline_ms: *deadline_ms,
        },
        fr::Output::CancelTimer(timer) => Effect::Cancel { timer: *timer },
        fr::Output::CloseLink { peer, code } => Effect::CloseLink {
            peer: *peer,
            code: *code,
        },
        fr::Output::Notice(notice) => Effect::Notice(notice.clone()),
        fr::Output::LeaseDiagnostic(snapshot) => Effect::LeaseDiagnostic(snapshot.clone()),
    }
}

/// `AgentCommand` → the IPC frame that carries it.
///
/// The mapping is the table in `docs/03-architecture.md` («Соответствие сетевым
/// сообщениям»): `PrepareInject` ← `EnterPrepare`, `ArmDeadline` ←
/// `EnterCommit`/`LeaseRenew`, `Inject` ← `InputBatch`, `ReleaseSession` ← `Leave`.
pub fn agent_command(
    command: &fr::AgentCommand,
    host_origin_us: Option<u64>,
) -> ipc::agent_frame::Msg {
    use ipc::agent_frame::Msg;
    match command {
        fr::AgentCommand::BeginCapture {
            kind,
            lease_id,
            self_deadline_ms,
        } => Msg::BeginCapture(ipc::BeginCapture {
            kind: capture_kind_to_i32(*kind),
            // `ipc.proto`: `lease_id` is «16 bytes for TEMPORARY/REMOTE» — an
            // observation has no lease, and an empty id is what makes its `CaptureReady`
            // answer not look like a transition (`agent_signal` ignores it).
            lease_id: if *kind == input_model::CaptureKind::Observe {
                Vec::new()
            } else {
                lease_id.to_vec()
            },
            self_deadline_us: if *self_deadline_ms == 0 {
                0
            } else {
                host_deadline_us(*self_deadline_ms, host_origin_us)
            },
            dev_capture_injected: false,
            issued_at_us: ::ipc::clock::host_monotonic_us().unwrap_or(0),
        }),
        fr::AgentCommand::EndCapture {
            lease_id,
            replay_buffered_locally,
        } => Msg::EndCapture(ipc::EndCapture {
            lease_id: lease_id.to_vec(),
            replay_buffered_locally: *replay_buffered_locally,
        }),
        fr::AgentCommand::PrepareInject { lease_id } => Msg::PrepareInject(ipc::PrepareInject {
            lease_id: lease_id.to_vec(),
            issued_at_us: ::ipc::clock::host_monotonic_us().unwrap_or(0),
        }),
        fr::AgentCommand::Inject {
            lease_id,
            input_batch_seq,
            events,
        } => Msg::Inject(ipc::Inject {
            lease_id: lease_id.to_vec(),
            input_batch_seq: *input_batch_seq,
            events: events.iter().filter_map(to_local_event).collect(),
        }),
        fr::AgentCommand::ArmDeadline {
            lease_id,
            deadline_ms,
        } => Msg::ArmDeadline(ipc::ArmDeadline {
            lease_id: lease_id.to_vec(),
            deadline_us: host_deadline_us(*deadline_ms, host_origin_us),
        }),
        fr::AgentCommand::ReleaseSession { lease_id } => Msg::ReleaseSession(ipc::ReleaseSession {
            lease_id: lease_id.to_vec(),
        }),
    }
}

/// The `ReleaseKeys` frame core builds from its conservative ledger (`RECOVERY`).
///
/// `docs/03-architecture.md`, scenario S4: core keeps «консервативное множество
/// отправленных down» precisely so a restarted agent can be told what to let go of.
pub fn release_keys(
    keys: &[input_model::HidKey],
    buttons: &[MouseButton],
) -> ipc::agent_frame::Msg {
    ipc::agent_frame::Msg::ReleaseKeys(ipc::ReleaseKeys {
        keys: keys
            .iter()
            .map(|key| ipc::HidKey {
                usage_page: u32::from(key.page),
                usage: u32::from(key.usage),
                // `ReleaseKeys` carries the keys to let go of; `down = false`.
                down: false,
            })
            .collect(),
        buttons: buttons
            .iter()
            .map(|button| button_to_u32(*button))
            .collect(),
    })
}

/// `AgentAttach`: the first frame, and the only place the launch token travels.
// One parameter per `AgentAttach` field: the function is the message, and grouping them
// would only hide which field a caller forgot.
#[allow(clippy::too_many_arguments)]
pub fn attach(
    launch_token: Vec<u8>,
    mode: ipc::AgentMode,
    emergency_hotkey: &str,
    backend_override: ipc::BackendKind,
    core_silence_ms: u32,
    require_emergency_hotkey: bool,
    restore_tokens: Vec<ipc::PortalGrant>,
    takeover_detection: ipc::TakeoverDetection,
    takeover_threshold_px: u32,
    repeat_mode: ipc::RepeatMode,
    allow_portal_sessions: bool,
    appearance: config::AppearanceConfig,
) -> ipc::AgentAttach {
    ipc::AgentAttach {
        launch_token,
        mode: mode as i32,
        emergency_hotkey: emergency_hotkey.to_owned(),
        backend_override: backend_override as i32,
        // Wayland-only tokens, loaded from and persisted to `portal-restore.toml` by
        // [`crate::portal::PortalGrants`].
        restore_tokens,
        require_emergency_hotkey,
        core_silence_ms,
        takeover_detection: takeover_detection as i32,
        takeover_threshold_px,
        repeat_mode: repeat_mode as i32,
        allow_portal_sessions: allow_portal_sessions && mode != ipc::AgentMode::Recovery,
        edge_effects: appearance.edge_effects,
        hide_cursor: appearance.hide_remote_cursor,
        hotkeys: Vec::new(),
        extra_hotkeys: Vec::new(),
        accept_edge_pressure: mode == ipc::AgentMode::Normal,
    }
}

/// The ownership and topology gossip `Hello` carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gossip {
    /// `Hello.owner_serial`.
    pub owner_serial: u64,
    /// `Hello.owner_node_id`.
    pub owner: Option<NodeId>,
    /// `Hello.topology_revision` and `Hello.topology_author` are one durable pair.
    pub topology: crate::layout::Pair,
    /// `Hello.displays_revision`.
    pub displays_revision: u64,
}

/// The `Hello` this node sends on every link.
///
/// `docs/03-architecture.md`: «Core превращает это в `capabilities` для `Hello`;
/// ничего платформенного, кроме capability-бит и `session_kind`, по сети не
/// передаётся.» The capabilities come from the local probe, which both processes
/// run; the agent's own report refreshes them later through `AgentReady`.
pub fn hello(
    node_id: NodeId,
    display_name: &str,
    can_own: bool,
    capabilities: Capabilities,
    session_kind: wire::SessionKind,
    gossip: Gossip,
) -> wire::Hello {
    wire::Hello {
        node_id: node_id.as_bytes().to_vec(),
        display_name: display_name.to_owned(),
        system_name: String::new(),
        capabilities: {
            let mut bits = capability_bits(capabilities);
            bits.push(wire::Capability::RemoteUpdate as i32);
            bits
        },
        displays: Vec::new(),
        required_capabilities: Vec::new(),
        session_kind: session_kind as i32,
        displays_revision: gossip.displays_revision,
        owner_serial: gossip.owner_serial,
        owner_node_id: gossip
            .owner
            .map(|id| id.as_bytes().to_vec())
            .unwrap_or_default(),
        can_own,
        topology_revision: gossip.topology.revision,
        topology_author: gossip
            .topology
            .author
            .map(|id| id.as_bytes().to_vec())
            .unwrap_or_default(),
        app_version: protocol::app_version().to_owned(),
        clipboard_epoch: transport::clipboard::process_epoch().to_vec(),
    }
}

/// Convert once from the fixed core FSM origin, never from queue/delivery time.
pub fn host_deadline_us(deadline_ms: u64, host_origin_us: Option<u64>) -> u64 {
    host_origin_us
        .and_then(|origin| deadline_ms.checked_mul(1000)?.checked_add(origin))
        .unwrap_or(0)
}

/// Replaces capability estimates with the running platform adapter's answer.
pub fn adopt_capabilities(current: &mut Capabilities, names: &[String]) {
    let has = |name: &str| names.iter().any(|value| value == name);
    current.capture = has("CAPTURE");
    current.inject = has("INJECT");
    current.absolute_pointer = has("ABSOLUTE_POINTER");
    current.emergency_hotkey = has("EMERGENCY_HOTKEY");
    current.text_clipboard = has("TEXT_CLIPBOARD");
    current.image_clipboard = has("CLIPBOARD_IMAGE");
}

/// The `Hello.capabilities` numbers for the bits the FSM and the product use.
pub fn capability_bits(capabilities: Capabilities) -> Vec<i32> {
    let mut bits = vec![
        wire::Capability::ClipboardApplyAck as i32,
        wire::Capability::UnpairNotice as i32,
        wire::Capability::ClipboardSession as i32,
        wire::Capability::WorkspaceInfo as i32,
        wire::Capability::ScreenCue as i32,
    ];
    if capabilities.capture {
        bits.push(wire::Capability::Capture as i32);
    }
    if capabilities.inject {
        bits.push(wire::Capability::Inject as i32);
    }
    if capabilities.absolute_pointer {
        bits.push(wire::Capability::AbsolutePointer as i32);
    }
    if capabilities.physical_hid_keys {
        bits.push(wire::Capability::PhysicalHidKeys as i32);
    }
    if capabilities.text_clipboard {
        bits.push(wire::Capability::TextClipboard as i32);
        bits.push(wire::Capability::LinkReview as i32);
    }
    if capabilities.image_clipboard {
        bits.push(wire::Capability::ClipboardImage as i32);
    }
    if capabilities.native_repeat {
        bits.push(wire::Capability::NativeRepeat as i32);
    }
    if capabilities.software_repeat {
        bits.push(wire::Capability::SoftwareRepeat as i32);
    }
    if capabilities.receiver_takeover {
        bits.push(wire::Capability::ReceiverTakeover as i32);
    }
    if capabilities.displays_changed {
        bits.push(wire::Capability::DisplaysChanged as i32);
    }
    if capabilities.emergency_hotkey {
        bits.push(wire::Capability::EmergencyHotkey as i32);
    }
    bits
}

/// Normalised event → `ipc.proto` `LocalEvent`, `None` when it has no wire form.
///
/// The inverse of `bifrost-agent`'s `events::to_local_event`; `input-model` cannot own
/// either direction because `protocol` already depends on it.
pub fn to_local_event(event: &InputEvent) -> Option<ipc::LocalEvent> {
    let ev = match event {
        InputEvent::PointerAbsolute(position) => ipc::local_event::Ev::Pointer(ipc::PointerAbs {
            // The source integrates deltas into an absolute position and the receiver
            // resolves the display from its own zones/geometry
            // (`transport::convert` documents the same for `InputBatch`).
            display_id: String::new(),
            x: position.x,
            y: position.y,
        }),
        InputEvent::PointerRelative { .. } => return None,
        InputEvent::Key { key, state } => ipc::local_event::Ev::Key(ipc::HidKey {
            usage_page: u32::from(key.page),
            usage: u32::from(key.usage),
            down: *state == KeyState::Down,
        }),
        InputEvent::Button { button, state } => ipc::local_event::Ev::Button(ipc::ButtonEv {
            button: button_to_u32(*button),
            down: *state == KeyState::Down,
        }),
        InputEvent::Scroll { h120, v120 } => ipc::local_event::Ev::Scroll(ipc::ScrollEv {
            h120: *h120,
            v120: *v120,
        }),
    };
    Some(ipc::LocalEvent {
        // Diagnostic only: nothing may derive timing from it (`transport::convert`).
        monotonic_us: 0,
        ev: Some(ev),
    })
}

/// `capture_kind` as the wire number.
pub const fn capture_kind_to_i32(kind: input_model::CaptureKind) -> i32 {
    match kind {
        input_model::CaptureKind::Observe => ipc::CaptureKind::Observe as i32,
        input_model::CaptureKind::Temporary => ipc::CaptureKind::Temporary as i32,
        input_model::CaptureKind::Remote => ipc::CaptureKind::Remote as i32,
    }
}

/// `MouseButton` as the wire number (`ipc.proto` `ButtonEv.button`).
pub const fn button_to_u32(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 3,
        MouseButton::Back => 4,
        MouseButton::Forward => 5,
    }
}

/// What an incoming agent frame means for the loop.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentSignal<'a> {
    /// Feed the FSM.
    Fsm(fr::AgentEvent),
    /// A local condition the FSM models as `LocalInput`.
    Local(fr::LocalInput),
    /// Captured input to forward on the active source lease.
    /// Captured input, in its **wire** form.
    ///
    /// The display id matters: a pointer position is display-local, and the edge trigger
    /// has to know which display the step happened on to resolve it against the layout
    /// document. `input_model::InputEvent` carries no display id, so the wire event is
    /// what travels here and the session converts it for the `InputBatch` it forwards.
    Captured(&'a ipc::CapturedBatch),
    /// The agent's display set changed.
    Displays(ipc::DisplaysReport),
    /// A portal dialog is expected because no persisted grant was available.
    Portal { interface: String, detail: String },
    /// A persisted portal grant is being restored; no dialog is expected.
    PortalRestoring { interface: String, detail: String },
    /// A portal restore token the agent received or lost; the session stores it.
    Grant(ipc::PortalGrantChanged),
    /// Nothing for the loop beyond the watchdog having seen the frame.
    Ignored,
}

/// The state an incoming frame needs to answer the FSM completely.
///
/// One field is one gap in `ipc.proto`: `AgentReady` is reused as the reply to
/// `PrepareInject` and carries no lease id, and `InjectResult` reports only how many
/// events were applied, so the batch that was offered has to be remembered to tell
/// `Ok` from `Partial`.
pub struct AgentContext {
    prepared: Option<[u8; 16]>,
    capture: Option<[u8; 16]>,
    /// Conservative synthetic downs admitted to native work, not physical source state.
    recovery: input_model::PressedState,
    /// Admitted native work and an ordered, bounded local backpressure queue.
    offered: VecDeque<OfferedInput>,
    pending: VecDeque<fr::AgentCommand>,
}

impl std::fmt::Debug for AgentContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentContext")
            .field("prepared", &usize::from(self.prepared.is_some()))
            .field("native_offers", &self.offered.len())
            .field("deferred_batches", &self.pending.len())
            .finish()
    }
}

#[derive(Debug)]
struct OfferedInput {
    lease_id: [u8; 16],
    seq: u64,
    events: Vec<InputEvent>,
}

impl Default for AgentContext {
    fn default() -> Self {
        Self {
            prepared: None,
            capture: None,
            recovery: input_model::PressedState::default(),
            offered: VecDeque::with_capacity(crate::QUEUE_CAPACITY),
            pending: VecDeque::with_capacity(crate::QUEUE_CAPACITY),
        }
    }
}

impl AgentContext {
    /// Admit to the local agent, or defer without losing earlier offer metadata.
    /// Control/release bypass deferred input; saturation rejects the new lease work.
    pub fn on_command(
        &mut self,
        command: fr::AgentCommand,
    ) -> Result<Option<fr::AgentCommand>, [u8; 16]> {
        match &command {
            fr::AgentCommand::Inject { lease_id, .. } => {
                if !self.pending.is_empty() || self.offered.len() == crate::QUEUE_CAPACITY {
                    if self.pending.len() == crate::QUEUE_CAPACITY {
                        return Err(*lease_id);
                    }
                    self.pending.push_back(command);
                    return Ok(None);
                }
            }
            fr::AgentCommand::ReleaseSession { lease_id }
            | fr::AgentCommand::EndCapture { lease_id, .. } => {
                self.pending.retain(|pending| !matches!(pending,
                    fr::AgentCommand::Inject { lease_id: pending_lease, .. } if pending_lease == lease_id));
            }
            _ => {}
        }
        self.track(&command);
        Ok(Some(command))
    }

    /// Local InjectResult, not a network round trip, frees native admission.
    pub fn take_ready(&mut self) -> Option<fr::AgentCommand> {
        if self.offered.len() == crate::QUEUE_CAPACITY {
            return None;
        }
        let command = self.pending.pop_front()?;
        self.track(&command);
        Some(command)
    }

    fn track(&mut self, command: &fr::AgentCommand) {
        match command {
            fr::AgentCommand::PrepareInject { lease_id } => self.prepared = Some(*lease_id),
            fr::AgentCommand::BeginCapture { kind, lease_id, .. }
                if *kind != input_model::CaptureKind::Observe =>
            {
                self.capture = Some(*lease_id)
            }
            fr::AgentCommand::Inject {
                lease_id,
                input_batch_seq,
                events,
            } => {
                for event in events {
                    if matches!(
                        event,
                        InputEvent::Key {
                            state: KeyState::Down,
                            ..
                        } | InputEvent::Button {
                            state: KeyState::Down,
                            ..
                        }
                    ) {
                        self.recovery.apply(event);
                    }
                }
                self.offered.push_back(OfferedInput {
                    lease_id: *lease_id,
                    seq: *input_batch_seq,
                    events: events.clone(),
                });
            }
            _ => {}
        }
    }

    /// The old IPC session is gone; retain allocation, not its outstanding identities.
    pub fn reset(&mut self) {
        self.prepared = None;
        self.capture = None;
        self.offered.clear();
        self.pending.clear();
    }

    fn released(&mut self, lease_id: [u8; 16]) {
        self.offered.retain(|offer| offer.lease_id != lease_id);
        if self.capture == Some(lease_id) {
            self.capture = None;
        }
        self.pending.retain(|pending| {
            !matches!(pending,
            fr::AgentCommand::Inject { lease_id: pending_lease, .. } if *pending_lease == lease_id)
        });
        if self.prepared == Some(lease_id) {
            self.prepared = None;
        }
    }

    /// Retained across agent loss; only a verified complete recovery ACK clears it.
    pub fn recovery(&self) -> &input_model::PressedState {
        &self.recovery
    }

    pub fn recovery_complete(&mut self) {
        self.recovery = Default::default();
    }

    fn acknowledge(&mut self, offer: &OfferedInput, applied: u32, os_error: &str) {
        if applied as usize != offer.events.len() || !os_error.is_empty() {
            return;
        }
        for event in &offer.events {
            let superseded = self.offered.iter().any(|later| {
                later.events.iter().any(|next| match (event, next) {
                    (
                        InputEvent::Key { key, .. },
                        InputEvent::Key {
                            key: other,
                            state: KeyState::Down,
                        },
                    ) => key == other,
                    (
                        InputEvent::Button { button, .. },
                        InputEvent::Button {
                            button: other,
                            state: KeyState::Down,
                        },
                    ) => button == other,
                    _ => false,
                })
            });
            if !superseded
                && matches!(
                    event,
                    InputEvent::Key {
                        state: KeyState::Up,
                        ..
                    } | InputEvent::Button {
                        state: KeyState::Up,
                        ..
                    }
                )
            {
                self.recovery.apply(event);
            }
        }
    }

    fn take_offered(&mut self, lease_id: [u8; 16], seq: u64) -> Option<OfferedInput> {
        let index = self
            .offered
            .iter()
            .position(|offer| offer.lease_id == lease_id && offer.seq == seq)?;
        self.offered.remove(index)
    }
}

/// Interprets one agent frame.
pub fn agent_signal<'a>(
    frame: &'a ipc::agent_frame::Msg,
    context: &mut AgentContext,
) -> AgentSignal<'a> {
    use ipc::agent_frame::Msg;
    match frame {
        // `Ready` is the reply to `PrepareInject` when one is outstanding, and the
        // attach-time `AgentReady` otherwise (the first frame of a session).
        Msg::Ready(ready) => match context.prepared.take() {
            Some(lease_id) => AgentSignal::Fsm(fr::AgentEvent::Ready { lease_id }),
            None => {
                tracing::debug!(
                    platform = ready.platform.as_str(),
                    session_kind = ready.session_kind.as_str(),
                    capabilities = ready.capabilities.len(),
                    "agent ready"
                );
                AgentSignal::Fsm(fr::AgentEvent::AgentReady)
            }
        },
        Msg::CaptureReady(ready) => match lease_id(&ready.lease_id) {
            Some(lease_id) => AgentSignal::Fsm(fr::AgentEvent::CaptureReady { lease_id }),
            None => AgentSignal::Ignored,
        },
        Msg::Captured(batch) => AgentSignal::Captured(batch),
        Msg::PhysicalPressed(pressed) => AgentSignal::Fsm(fr::AgentEvent::PressedState {
            keys: pressed
                .keys
                .iter()
                .filter_map(|key| {
                    Some(input_model::HidKey {
                        page: key.usage_page.try_into().ok()?,
                        usage: key.usage.try_into().ok()?,
                    })
                })
                .collect(),
            buttons: pressed
                .buttons
                .iter()
                .filter_map(|button| {
                    u16::try_from(*button)
                        .ok()?
                        .checked_add(0x10f)
                        .and_then(input_model::MouseButton::from_evdev_code)
                })
                .collect(),
            known: pressed.known
                && pressed
                    .keys
                    .iter()
                    .all(|key| key.usage_page <= u16::MAX as u32 && key.usage <= u16::MAX as u32)
                && pressed
                    .buttons
                    .iter()
                    .all(|button| (1..=5).contains(button)),
        }),
        Msg::Released(released) => match lease_id(&released.lease_id) {
            // `ReleaseKeys` answers with an empty lease id: it is a RECOVERY ack and
            // never drives the FSM (the counts are logged by the caller).
            None => AgentSignal::Ignored,
            Some(lease_id) => {
                context.released(lease_id);
                AgentSignal::Fsm(fr::AgentEvent::Released { lease_id })
            }
        },
        Msg::DeadlineExpired(expired) => match lease_id(&expired.lease_id) {
            Some(lease_id) => {
                context.released(lease_id);
                AgentSignal::Fsm(fr::AgentEvent::DeadlineExpired { lease_id })
            }
            None => AgentSignal::Ignored,
        },
        Msg::InjectResult(result) => match lease_id(&result.lease_id) {
            Some(lease_id) => {
                let offered = context.take_offered(lease_id, result.input_batch_seq);
                if let Some(offer) = &offered {
                    context.acknowledge(offer, result.applied_count, &result.os_error);
                }
                AgentSignal::Fsm(fr::AgentEvent::InjectResult {
                    lease_id,
                    input_batch_seq: result.input_batch_seq,
                    applied_count: result.applied_count,
                    actual_position: result.actual.as_ref().map(|pointer| {
                        geometry::Position::new("".to_owned(), pointer.x, pointer.y)
                    }),
                    status: inject_status(
                        result.applied_count,
                        offered.map(|offer| offer.events.len()),
                        &result.os_error,
                    ),
                })
            }
            None => AgentSignal::Ignored,
        },
        Msg::LocalInput(detected) => match lease_id(&detected.lease_id) {
            Some(lease_id) => AgentSignal::Fsm(fr::AgentEvent::LocalInputDetected { lease_id }),
            None => AgentSignal::Ignored,
        },
        Msg::Emergency(_) => {
            // Rule 3: the agent has already restored local control. The FSM's
            // emergency path is what sends `Leave{EMERGENCY}` to the peer.
            AgentSignal::Local(fr::LocalInput::Emergency)
        }
        Msg::SessionEvent(event) => session_signal(event.kind),
        Msg::Displays(report) => AgentSignal::Displays(report.clone()),
        Msg::PortalPermission(permission) => AgentSignal::Portal {
            interface: permission.portal_interface.clone(),
            detail: format!("portal permission required for {}", permission.purpose),
        },
        Msg::PortalPermissionRestoring(progress) => AgentSignal::PortalRestoring {
            interface: progress.portal_interface.clone(),
            detail: format!("restoring portal permission for {}", progress.purpose),
        },
        // The token itself is a secret: it is stored, never logged, so this signal
        // carries the message rather than a description of it.
        Msg::PortalGrant(changed) => AgentSignal::Grant(changed.clone()),
        // A refused clipboard copy (too large, secret, disabled) is the clipboard's business:
        // fed to the FSM it would cancel a prepared lease as an `InvalidFrame`.
        Msg::Error(error) if error.code.starts_with("CLIPBOARD_") => AgentSignal::Ignored,
        Msg::Error(error) => {
            let attributed = lease_id(&error.lease_id)
                .or(context.capture)
                .or(context.prepared);
            let code = error_code(&error.code);
            if matches!(
                code,
                fr::ErrorCode::CaptureFailed
                    | fr::ErrorCode::UnsupportedSession
                    | fr::ErrorCode::InjectionFailed
                    | fr::ErrorCode::AgentLost
            ) && context.capture == attributed
            {
                context.capture = None;
            }
            if context.prepared == attributed {
                context.prepared = None;
            }
            AgentSignal::Fsm(fr::AgentEvent::Error {
                lease_id: attributed,
                code,
            })
        }
        Msg::Pong(_) => AgentSignal::Ignored,
        // The clipboard IPC never drives the focus FSM: `ClipboardChanged` is offered to the
        // peers on the clipboard channel and `SetClipboardText` is addressed to the agent, so
        // both are the session loop's business and arrive here only to be classified.
        Msg::ClipboardChanged(_) | Msg::SetClipboardText(_) | Msg::ClipboardApplied(_) => {
            AgentSignal::Ignored
        }
        // Core → agent frames arriving from the agent are a protocol error; the
        // loop's watchdog still counted the frame as liveness.
        _ => AgentSignal::Fsm(fr::AgentEvent::Error {
            lease_id: None,
            code: fr::ErrorCode::InvalidFrame,
        }),
    }
}

/// The human-facing note an agent frame implies, or `None` when it says nothing new.
///
/// This is what `status` shows next to the node: the last `AgentError` the agent
/// reported (`PORTAL_DENIED`, `CAPTURE_FAILED`, …) and the portal hints
/// (`PortalPermissionRequired`, `PortalPermissionRestoring`, `PortalGrantChanged`). The text is derived
/// here from the frame alone, so it can be unit-tested; the token in `PortalGrantChanged`
/// is never part of it.
pub fn agent_note(message: &ipc::agent_frame::Msg) -> Option<String> {
    use ipc::agent_frame::Msg;

    /// Keep the one-line status one line.
    const LIMIT: usize = 120;

    let shorten = |text: &str| -> String {
        if text.chars().count() <= LIMIT {
            return text.to_owned();
        }
        text.chars().take(LIMIT).collect::<String>() + "…"
    };

    match message {
        Msg::PortalPermission(permission) => Some(shorten(&format!(
            "permission required for {} ({})",
            permission.portal_interface, permission.purpose
        ))),
        Msg::PortalPermissionRestoring(progress) => Some(shorten(&format!(
            "restoring portal grant for {} ({})",
            progress.portal_interface, progress.purpose
        ))),
        Msg::PortalGrant(changed) if changed.revoked => Some("portal grant revoked".to_owned()),
        Msg::Error(error) => Some(shorten(&format!("{}: {}", error.code, error.detail.trim()))),
        _ => None,
    }
}

/// `SessionEvent` → the FSM's local input.
pub fn session_signal(kind: i32) -> AgentSignal<'static> {
    match ipc::SessionEventKind::try_from(kind) {
        Ok(
            ipc::SessionEventKind::SessionEventSuspend | ipc::SessionEventKind::SessionEventLock,
        ) => AgentSignal::Local(fr::LocalInput::SuspendOrLock),
        Ok(
            ipc::SessionEventKind::SessionEventResume | ipc::SessionEventKind::SessionEventUnlock,
        ) => AgentSignal::Local(fr::LocalInput::Resume),
        _ => AgentSignal::Ignored,
    }
}

/// The `InjectAck`/`InjectResult` outcome.
///
/// `Partial`/`Failed` abort the lease, so the classification must not be generous:
/// anything short of the full batch with no error is not `Ok`.
pub fn inject_status(applied: u32, offered: Option<usize>, os_error: &str) -> fr::InjectStatus {
    if !os_error.is_empty() {
        return if applied == 0 {
            fr::InjectStatus::Failed
        } else {
            fr::InjectStatus::Partial
        };
    }
    match offered {
        Some(offered) if applied as usize == offered => fr::InjectStatus::Ok,
        Some(0) if applied == 0 => fr::InjectStatus::Ok,
        Some(_) if applied == 0 => fr::InjectStatus::Failed,
        Some(_) => fr::InjectStatus::Partial,
        // Without the batch that was offered there is nothing to compare against, and
        // claiming `Ok` would hide a partial injection.
        None if applied == 0 => fr::InjectStatus::Failed,
        None => fr::InjectStatus::Partial,
    }
}

/// `AgentError.code` → the FSM's code.
pub fn error_code(code: &str) -> fr::ErrorCode {
    match code {
        "CAPTURE_FAILED" | "QUEUE_OVERFLOW" | "STARTUP_ONLY" | "HOTKEY_UNAVAILABLE" => {
            fr::ErrorCode::CaptureFailed
        }
        "INJECTION_FAILED" | ::ipc::agent::PORTAL_INJECTION_LOST => fr::ErrorCode::InjectionFailed,
        code if code.starts_with("PORTAL_") => fr::ErrorCode::CaptureFailed,
        "UNSUPPORTED_SESSION" => fr::ErrorCode::UnsupportedSession,
        "AGENT_LOST" => fr::ErrorCode::AgentLost,
        _ => fr::ErrorCode::InvalidFrame,
    }
}

/// The 16 bytes every lease-scoped message carries.
pub fn lease_id(bytes: &[u8]) -> Option<[u8; 16]> {
    bytes.try_into().ok()
}

/// `ipc.proto` `LocalEvent` → the normalised vocabulary.
pub fn input_event_of(event: &ipc::LocalEvent) -> Option<InputEvent> {
    match event.ev.as_ref()? {
        ipc::local_event::Ev::Pressure(_) => None,
        ipc::local_event::Ev::Pointer(pointer) => Some(InputEvent::PointerAbsolute(
            input_model::Position::new(pointer.x, pointer.y),
        )),
        ipc::local_event::Ev::Key(key) => Some(InputEvent::Key {
            key: input_model::HidKey {
                page: u16::try_from(key.usage_page).ok()?,
                usage: u16::try_from(key.usage).ok()?,
            },
            state: if key.down {
                KeyState::Down
            } else {
                KeyState::Up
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
                KeyState::Down
            } else {
                KeyState::Up
            },
        }),
        ipc::local_event::Ev::Scroll(scroll) => Some(InputEvent::Scroll {
            h120: scroll.h120,
            v120: scroll.v120,
        }),
    }
}

/// The wire name of a focus/lease message, for logs.
///
/// `docs/03-architecture.md` («Логи и diagnostic export»): «Никогда: нажатия клавиш,
/// содержимое clipboard, имена окон, ключи.» The name never carries a payload, so it
/// is safe at any level.
pub fn message_name(message: &fr::Message) -> &'static str {
    match message {
        fr::Message::EnterPrepare { .. } => "EnterPrepare",
        fr::Message::EnterAck { .. } => "EnterAck",
        fr::Message::EnterCommit { .. } => "EnterCommit",
        fr::Message::Leave { .. } => "Leave",
        fr::Message::LeaveAck { .. } => "LeaveAck",
        fr::Message::InputBatch { .. } => "InputBatch",
        fr::Message::InjectAck { .. } => "InjectAck",
        fr::Message::LeaseChallenge { .. } => "LeaseChallenge",
        fr::Message::LeaseRenew { .. } => "LeaseRenew",
        fr::Message::LeaseStatus { .. } => "LeaseStatus",
        fr::Message::OwnerClaim { .. } => "OwnerClaim",
        fr::Message::OwnerState { .. } => "OwnerState",
        fr::Message::ProtocolError { .. } => "ProtocolError",
        fr::Message::Shutdown { .. } => "Shutdown",
    }
}

/// The name of an IPC frame, for logs. Payload-free for the same reason.
pub fn agent_frame_name(frame: &ipc::agent_frame::Msg) -> &'static str {
    use ipc::agent_frame::Msg;
    match frame {
        Msg::Attach(_) => "AgentAttach",
        Msg::BeginCapture(_) => "BeginCapture",
        Msg::EndCapture(_) => "EndCapture",
        Msg::PrepareInject(_) => "PrepareInject",
        Msg::Inject(_) => "Inject",
        Msg::ArmDeadline(_) => "ArmDeadline",
        Msg::ReleaseSession(_) => "ReleaseSession",
        Msg::ReleaseKeys(_) => "ReleaseKeys",
        Msg::QueryDisplays(_) => "QueryDisplays",
        Msg::Shutdown(_) => "AgentShutdown",
        Msg::Ping(_) => "Ping",
        Msg::ForgetPortalGrants(_) => "ForgetPortalGrants",
        Msg::StopRepeat(_) => "StopRepeat",
        Msg::Ready(_) => "AgentReady",
        Msg::CaptureReady(_) => "CaptureReady",
        Msg::Captured(_) => "CapturedBatch",
        Msg::Emergency(_) => "EmergencyFired",
        Msg::InjectResult(_) => "InjectResult",
        Msg::DeadlineExpired(_) => "DeadlineExpired",
        Msg::Released(_) => "Released",
        Msg::Displays(_) => "DisplaysReport",
        Msg::LocalInput(_) => "LocalInputDetected",
        Msg::SessionEvent(_) => "SessionEvent",
        Msg::Pong(_) => "Pong",
        Msg::Error(_) => "AgentError",
        Msg::PortalPermission(_) => "PortalPermissionRequired",
        Msg::PortalPermissionRestoring(_) => "PortalPermissionRestoring",
        Msg::PortalGrant(_) => "PortalGrantChanged",
        Msg::SetClipboardText(_) => "SetClipboardText",
        Msg::ClipboardChanged(_) => "ClipboardChanged",
        Msg::ClipboardApplied(_) => "ClipboardApplied",
        Msg::EdgeFx(_) => "EdgeFx",
        Msg::DisplayMark(_) => "DisplayMark",
        Msg::MarkResult(_) => "MarkResult",
        Msg::WatchActivity(_) => "WatchActivity",
        Msg::LocalActivity(_) => "LocalActivity",
        Msg::KeyboardCommand(_) => "KeyboardCommand",
        Msg::KeyboardReading(_) => "KeyboardReading",
        Msg::FileClipboard(_) => "FileClipboard",
        Msg::FileClipboardResult(_) => "FileClipboardResult",
        Msg::SetEffects(_) => "SetEffects",
        Msg::SetHotkeys(_) => "SetHotkeys",
        Msg::PortalClipboardPolicy(_) => "PortalClipboardPolicy",
        Msg::HotkeysResult(_) => "HotkeysResult",
        Msg::HotkeyPressed(_) => "HotkeyPressed",
        Msg::GameGuardSignals(_) => "GameGuardSignals",
        Msg::PhysicalPressed(_) => "PhysicalPressed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(byte: u8) -> [u8; 16] {
        [byte; 16]
    }
    #[test]
    fn recovery_attach_never_allows_portal_sessions() {
        let make = |mode| {
            attach(
                vec![0; 32],
                mode,
                "",
                ipc::BackendKind::Auto,
                300,
                false,
                Vec::new(),
                ipc::TakeoverDetection::Auto,
                12,
                ipc::RepeatMode::ReceiverNative,
                true,
                config::AppearanceConfig::default(),
            )
        };
        assert!(!make(ipc::AgentMode::Recovery).allow_portal_sessions);
        assert!(make(ipc::AgentMode::Normal).allow_portal_sessions);
    }

    #[test]
    fn every_agent_command_has_a_frame() {
        let id = lease(1);
        let cases = [
            fr::AgentCommand::BeginCapture {
                kind: input_model::CaptureKind::Temporary,
                lease_id: id,
                self_deadline_ms: 200,
            },
            fr::AgentCommand::EndCapture {
                lease_id: id,
                replay_buffered_locally: true,
            },
            fr::AgentCommand::PrepareInject { lease_id: id },
            fr::AgentCommand::ArmDeadline {
                lease_id: id,
                deadline_ms: 500,
            },
            fr::AgentCommand::ReleaseSession { lease_id: id },
        ];
        for command in cases {
            let frame = agent_command(&command, Some(0));
            assert!(!matches!(
                frame,
                ipc::agent_frame::Msg::Ready(_) | ipc::agent_frame::Msg::Pong(_)
            ));
        }

        match agent_command(
            &fr::AgentCommand::ArmDeadline {
                lease_id: id,
                deadline_ms: 5_000,
            },
            Some(123),
        ) {
            ipc::agent_frame::Msg::ArmDeadline(arm) => assert_eq!(arm.deadline_us, 5_000_123),
            other => panic!("expected ArmDeadline, got {other:?}"),
        }
        assert_eq!(host_deadline_us(1_500, Some(1_000_000)), 2_500_000);
        assert_eq!(host_deadline_us(0, Some(1_000_000)), 1_000_000);
        assert_eq!(host_deadline_us(u64::MAX, Some(1)), 0);
        assert_eq!(host_deadline_us(500, None), 0);

        match agent_command(
            &fr::AgentCommand::BeginCapture {
                kind: input_model::CaptureKind::Remote,
                lease_id: id,
                self_deadline_ms: 9_000,
            },
            Some(0),
        ) {
            ipc::agent_frame::Msg::BeginCapture(begin) => {
                assert_eq!(begin.kind, 3, "REMOTE is 3 in ipc.proto");
                assert_eq!(begin.self_deadline_us, 9_000_000);
                assert_eq!(begin.lease_id, id.to_vec());
            }
            other => panic!("expected BeginCapture, got {other:?}"),
        }
    }

    #[test]
    fn outputs_become_effects_in_order() {
        let peer = NodeId::new([9; 32]);
        let outputs = vec![
            fr::Output::Agent(fr::AgentCommand::PrepareInject { lease_id: lease(2) }),
            fr::Output::Send {
                peer,
                message: fr::Message::EnterAck {
                    lease_id: lease(2),
                    accepted: true,
                    reason: None,
                },
            },
            fr::Output::ArmTimer {
                timer: fr::Timer::PrepareTimeout,
                deadline_ms: 1234,
            },
            fr::Output::CancelTimer(fr::Timer::PrepareTimeout),
            fr::Output::CloseLink {
                peer,
                code: fr::ErrorCode::LeaseMismatch,
            },
            fr::Output::Notice(fr::Notice::Focus(fr::FocusState::Preparing)),
        ];
        let effects = effects(&outputs);
        assert_eq!(effects.len(), outputs.len());
        assert!(matches!(
            effects[0],
            Effect::Agent(fr::AgentCommand::PrepareInject { .. })
        ));
        assert!(matches!(effects[1], Effect::Send { .. }));
        assert!(matches!(
            effects[2],
            Effect::Arm {
                timer: fr::Timer::PrepareTimeout,
                deadline_ms: 1234
            }
        ));
        assert!(matches!(effects[3], Effect::Cancel { .. }));
        assert!(matches!(effects[4], Effect::CloseLink { .. }));
        assert!(matches!(effects[5], Effect::Notice(_)));
    }

    #[test]
    fn a_ready_frame_is_the_prepare_inject_ack_only_while_one_is_outstanding() {
        let mut context = AgentContext::default();
        let ready = ipc::agent_frame::Msg::Ready(ipc::AgentReady {
            capabilities: vec!["CAPTURE".to_owned()],
            platform: "platform-win".to_owned(),
            session_kind: "windows".to_owned(),
            backend: None,
        });
        assert_eq!(
            agent_signal(&ready, &mut context),
            AgentSignal::Fsm(fr::AgentEvent::AgentReady)
        );

        assert!(ready_offer(
            &mut context,
            fr::AgentCommand::PrepareInject { lease_id: lease(3) }
        ));
        assert_eq!(
            agent_signal(&ready, &mut context),
            AgentSignal::Fsm(fr::AgentEvent::Ready { lease_id: lease(3) })
        );
        assert_eq!(
            agent_signal(&ready, &mut context),
            AgentSignal::Fsm(fr::AgentEvent::AgentReady),
            "the lease answer is consumed once"
        );
    }

    #[test]
    fn an_inject_result_is_measured_against_the_batch_that_was_offered() {
        let mut context = AgentContext::default();
        assert!(ready_offer(
            &mut context,
            fr::AgentCommand::Inject {
                lease_id: lease(4),
                input_batch_seq: 7,
                events: vec![
                    InputEvent::Scroll { h120: 0, v120: 120 },
                    InputEvent::Scroll {
                        h120: 0,
                        v120: -120,
                    },
                ],
            }
        ));
        let result = |applied: u32, os_error: &str| {
            ipc::agent_frame::Msg::InjectResult(ipc::InjectResult {
                lease_id: lease(4).to_vec(),
                input_batch_seq: 7,
                applied_count: applied,
                os_error: os_error.to_owned(),
                actual: None,
                applied_edges: None,
            })
        };

        match agent_signal(&result(2, ""), &mut context) {
            AgentSignal::Fsm(fr::AgentEvent::InjectResult { status, .. }) => {
                assert_eq!(status, fr::InjectStatus::Ok);
            }
            other => panic!("expected an InjectResult, got {other:?}"),
        }
        match agent_signal(&result(1, ""), &mut context) {
            AgentSignal::Fsm(fr::AgentEvent::InjectResult { status, .. }) => {
                assert_eq!(status, fr::InjectStatus::Partial);
            }
            other => panic!("expected an InjectResult, got {other:?}"),
        }
        match agent_signal(&result(0, "ACCESS_DENIED"), &mut context) {
            AgentSignal::Fsm(fr::AgentEvent::InjectResult { status, .. }) => {
                assert_eq!(status, fr::InjectStatus::Failed);
            }
            other => panic!("expected an InjectResult, got {other:?}"),
        }
    }

    #[test]
    fn a_result_is_ok_while_an_earlier_batch_is_still_in_flight() {
        let mut context = AgentContext::default();
        for seq in [7u64, 8] {
            assert!(ready_offer(
                &mut context,
                fr::AgentCommand::Inject {
                    lease_id: lease(4),
                    input_batch_seq: seq,
                    events: vec![InputEvent::Scroll { h120: 0, v120: 120 }],
                }
            ));
        }
        let result = |seq: u64| {
            ipc::agent_frame::Msg::InjectResult(ipc::InjectResult {
                lease_id: lease(4).to_vec(),
                input_batch_seq: seq,
                applied_count: 1,
                os_error: String::new(),
                actual: None,
                applied_edges: None,
            })
        };

        // The agent answers the first batch while the second is still in flight. One
        // remembered slot compared this result against batch 8 and reported `Partial`,
        // which aborts the lease (`InjectStatus::aborts_lease`).
        for seq in [7u64, 8] {
            match agent_signal(&result(seq), &mut context) {
                AgentSignal::Fsm(fr::AgentEvent::InjectResult { status, .. }) => {
                    assert_eq!(
                        status,
                        fr::InjectStatus::Ok,
                        "batch {seq} is measured against its own offer"
                    );
                }
                other => panic!("expected an InjectResult, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_burst_cannot_forget_an_already_admitted_injection_offer() {
        let mut context = AgentContext::default();
        for seq in 1..=65 {
            assert_eq!(
                ready_offer(
                    &mut context,
                    fr::AgentCommand::Inject {
                        lease_id: lease(4),
                        input_batch_seq: seq,
                        events: vec![InputEvent::Scroll { h120: 0, v120: 120 }],
                    }
                ),
                seq <= 64,
                "the next offer must be backpressured without evicting an admitted one"
            );
        }
        let result = ipc::agent_frame::Msg::InjectResult(ipc::InjectResult {
            lease_id: lease(4).to_vec(),
            input_batch_seq: 1,
            applied_count: 1,
            ..Default::default()
        });
        assert!(
            matches!(
                agent_signal(&result, &mut context),
                AgentSignal::Fsm(fr::AgentEvent::InjectResult {
                    status: fr::InjectStatus::Ok,
                    ..
                })
            ),
            "a fully applied admitted batch must not become a false Partial after a burst"
        );
        assert!(
            matches!(
                context.take_ready(),
                Some(fr::AgentCommand::Inject {
                    input_batch_seq: 65,
                    ..
                })
            ),
            "a local native result must promote the oldest deferred batch"
        );
    }

    #[test]
    fn offer_completions_and_release_are_scoped_to_lease_as_well_as_sequence() {
        let mut context = AgentContext::default();
        for (lease_id, count) in [(lease(4), 2), (lease(5), 1)] {
            assert!(ready_offer(
                &mut context,
                fr::AgentCommand::Inject {
                    lease_id,
                    input_batch_seq: 7,
                    events: vec![InputEvent::Scroll { h120: 0, v120: 120 }; count],
                }
            ));
        }
        assert!(ready_offer(
            &mut context,
            fr::AgentCommand::ReleaseSession { lease_id: lease(4) }
        ));
        let result = |lease_id, applied_count| {
            ipc::agent_frame::Msg::InjectResult(ipc::InjectResult {
                lease_id,
                input_batch_seq: 7,
                applied_count,
                ..Default::default()
            })
        };
        assert!(matches!(
            agent_signal(&result(lease(4).to_vec(), 2), &mut context),
            AgentSignal::Fsm(fr::AgentEvent::InjectResult {
                status: fr::InjectStatus::Ok,
                ..
            })
        ));
        assert!(
            matches!(
                agent_signal(&result(lease(5).to_vec(), 1), &mut context),
                AgentSignal::Fsm(fr::AgentEvent::InjectResult {
                    status: fr::InjectStatus::Ok,
                    ..
                })
            ),
            "an old lease completion consumed the new lease's same-numbered offer"
        );
    }

    #[test]
    fn the_status_never_calls_a_short_batch_ok() {
        assert_eq!(inject_status(3, Some(3), ""), fr::InjectStatus::Ok);
        assert_eq!(inject_status(2, Some(3), ""), fr::InjectStatus::Partial);
        assert_eq!(inject_status(0, Some(3), ""), fr::InjectStatus::Failed);
        assert_eq!(
            inject_status(1, Some(3), "some error"),
            fr::InjectStatus::Partial
        );
        assert_eq!(
            inject_status(0, Some(3), "some error"),
            fr::InjectStatus::Failed
        );
        assert_eq!(inject_status(1, None, ""), fr::InjectStatus::Partial);
        assert_eq!(inject_status(0, None, ""), fr::InjectStatus::Failed);
    }

    #[test]
    fn release_keys_is_a_recovery_ack_the_fsm_ignores() {
        let mut context = AgentContext::default();
        let released = ipc::agent_frame::Msg::Released(ipc::Released {
            // `ReleaseKeys` answers with an empty lease id.
            lease_id: Vec::new(),
            keys_released: 2,
            buttons_released: 1,
        });
        assert_eq!(agent_signal(&released, &mut context), AgentSignal::Ignored);
    }

    #[test]
    fn an_emergency_is_the_local_emergency_path() {
        let mut context = AgentContext::default();
        let emergency = ipc::agent_frame::Msg::Emergency(ipc::EmergencyFired {
            lease_id: lease(5).to_vec(),
        });
        assert_eq!(
            agent_signal(&emergency, &mut context),
            AgentSignal::Local(fr::LocalInput::Emergency)
        );
    }

    #[test]
    fn session_events_map_to_lock_and_resume() {
        assert_eq!(
            session_signal(ipc::SessionEventKind::SessionEventSuspend as i32),
            AgentSignal::Local(fr::LocalInput::SuspendOrLock)
        );
        assert_eq!(
            session_signal(ipc::SessionEventKind::SessionEventLock as i32),
            AgentSignal::Local(fr::LocalInput::SuspendOrLock)
        );
        assert_eq!(
            session_signal(ipc::SessionEventKind::SessionEventUnlock as i32),
            AgentSignal::Local(fr::LocalInput::Resume)
        );
    }

    #[test]
    fn captured_events_lose_only_their_display_id() {
        let mut context = AgentContext::default();
        let batch = ipc::agent_frame::Msg::Captured(ipc::CapturedBatch {
            events: vec![ipc::LocalEvent {
                monotonic_us: 0,
                ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                    usage_page: 7,
                    usage: 0x04,
                    down: true,
                })),
            }],
            at_edge: true,
            activation: None,
            hook_edges: None,
        });
        match agent_signal(&batch, &mut context) {
            // The wire form is kept on purpose: the display id is what the edge trigger
            // needs and `input_model::InputEvent` has no room for it.
            AgentSignal::Captured(events) => {
                let events = &events.events;
                assert_eq!(events.len(), 1);
                match events[0].ev.as_ref() {
                    Some(ipc::local_event::Ev::Key(key)) => {
                        assert_eq!(key.usage, 0x04);
                        assert!(key.down);
                    }
                    other => panic!("expected a key event, got {other:?}"),
                }
                // The normalised form is still one call away, which is what the
                // `InputBatch` core forwards needs.
                assert_eq!(
                    input_event_of(&events[0]),
                    Some(InputEvent::Key {
                        key: input_model::HidKey::keyboard(0x04),
                        state: KeyState::Down,
                    })
                );
            }
            other => panic!("expected captured events, got {other:?}"),
        }
    }

    #[test]
    fn a_captured_pointer_keeps_its_display_id() {
        // A `Position` is display-local, so the id decides which display's edges the step
        // is resolved against; it survives into the agent signal precisely because the
        // signal carries the wire event.
        let batch = ipc::agent_frame::Msg::Captured(ipc::CapturedBatch {
            events: vec![ipc::LocalEvent {
                monotonic_us: 0,
                ev: Some(ipc::local_event::Ev::Pointer(ipc::PointerAbs {
                    display_id: "edid:7a3f".to_owned(),
                    x: 1919.0,
                    y: 540.0,
                })),
            }],
            at_edge: false,
            activation: None,
            hook_edges: None,
        });
        let mut context = AgentContext::default();
        match agent_signal(&batch, &mut context) {
            AgentSignal::Captured(batch) => match batch.events[0].ev.as_ref() {
                Some(ipc::local_event::Ev::Pointer(pointer)) => {
                    assert_eq!(pointer.display_id, "edid:7a3f");
                    assert_eq!((pointer.x, pointer.y), (1919.0, 540.0));
                }
                other => panic!("expected a pointer event, got {other:?}"),
            },
            other => panic!("expected captured events, got {other:?}"),
        }
    }

    #[test]
    fn portal_edge_activation_survives_routing_without_input_events() {
        let batch = ipc::CapturedBatch {
            at_edge: true,
            activation: Some(ipc::PortalActivation {
                position: Some(ipc::PointerAbs {
                    display_id: String::new(),
                    x: -1280.0,
                    y: 512.0,
                }),
                edge: ipc::PortalEdge::Left as i32,
            }),
            events: Vec::new(),
            hook_edges: None,
        };
        let message = ipc::agent_frame::Msg::Captured(batch.clone());
        match agent_signal(&message, &mut AgentContext::default()) {
            AgentSignal::Captured(captured) => assert_eq!(captured, &batch),
            other => panic!("expected captured activation, got {other:?}"),
        }
    }

    #[test]
    fn the_hello_carries_the_capability_bits() {
        let mut capabilities = crate::no_capabilities();
        capabilities.capture = true;
        capabilities.inject = true;
        capabilities.absolute_pointer = true;
        capabilities.emergency_hotkey = true;
        let hello = hello(
            NodeId::new([7; 32]),
            "Workstation",
            true,
            capabilities,
            wire::SessionKind::Windows,
            Gossip {
                owner_serial: 1,
                topology: crate::layout::Pair::new(7, NodeId::new([2; 32])),
                ..Gossip::default()
            },
        );
        assert_eq!(hello.node_id.len(), 32);
        let decoded = transport::PeerInfo::from_hello(&hello).unwrap();
        assert_eq!(decoded.topology_revision, 7);
        assert_eq!(decoded.topology_author, Some(NodeId::new([2; 32])));
        assert!(hello
            .capabilities
            .contains(&(wire::Capability::WorkspaceInfo as i32)));
        assert!(hello
            .capabilities
            .contains(&(wire::Capability::RemoteUpdate as i32)));
        assert!(transport::convert::capabilities_from_wire(&hello.capabilities).receiver_ready());
        assert_eq!(hello.app_version, protocol::app_version());
        let epoch = transport::clipboard::process_epoch();
        assert_eq!(hello.clipboard_epoch, epoch);
        assert_eq!(
            transport::PeerInfo::from_hello(&hello)
                .expect("advertised Hello negotiates")
                .clipboard_epoch,
            Some(epoch)
        );
        assert!(hello.can_own);
    }

    #[test]
    fn agent_capability_refresh_preserves_authenticated_clipboard_epoch() {
        let mut capabilities = crate::no_capabilities();
        let mut hello = hello(
            NodeId::new([7; 32]),
            "WORKSTATION",
            true,
            capabilities,
            wire::SessionKind::Windows,
            Gossip::default(),
        );
        let epoch = transport::clipboard::process_epoch();
        for text_clipboard in [false, true, false] {
            capabilities.text_clipboard = text_clipboard;
            capabilities.image_clipboard = text_clipboard;
            hello.capabilities = capability_bits(capabilities);
            hello
                .capabilities
                .push(wire::Capability::RemoteUpdate as i32);
            let peer = transport::PeerInfo::from_hello(&hello).expect("refreshed Hello");
            assert_eq!(
                peer.clipboard_epoch,
                Some(epoch),
                "agent readiness must not downgrade the authenticated epoch capability"
            );
            assert_eq!(peer.text_clipboard, text_clipboard);
            assert_eq!(peer.image_clipboard, text_clipboard);
        }
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;
    // Explicit, so `ipc` cannot be ambiguous between the glob import and the crate name.
    use protocol::ipc;

    fn lease(byte: u8) -> [u8; 16] {
        [byte; 16]
    }

    #[test]
    fn every_output_variant_becomes_its_effect() {
        let peer = NodeId::new([1; 32]);
        let outputs = [
            fr::Output::Send {
                peer,
                message: fr::Message::LeaveAck { lease_id: lease(1) },
            },
            // The only output that fans out; it must survive as `Broadcast`, not become
            // a `Send` to a single peer.
            fr::Output::Broadcast(fr::Message::OwnerState {
                serial: 2,
                owner: Some(peer),
                granted: true,
            }),
            fr::Output::Agent(fr::AgentCommand::ReleaseSession { lease_id: lease(1) }),
            fr::Output::ArmTimer {
                timer: fr::Timer::ClaimGrant,
                deadline_ms: 600,
            },
            fr::Output::CancelTimer(fr::Timer::ClaimGrant),
            fr::Output::CloseLink {
                peer,
                code: fr::ErrorCode::CannotOwn,
            },
            fr::Output::Notice(fr::Notice::Focus(fr::FocusState::Local)),
        ];
        let effects = effects(&outputs);
        assert_eq!(effects.len(), outputs.len(), "no output may be swallowed");
        assert!(matches!(effects[0], Effect::Send { peer: p, .. } if p == peer));
        assert!(matches!(effects[1], Effect::Broadcast { .. }));
        assert!(matches!(effects[2], Effect::Agent(_)));
        assert!(matches!(
            effects[3],
            Effect::Arm {
                timer: fr::Timer::ClaimGrant,
                deadline_ms: 600
            }
        ));
        assert!(matches!(
            effects[4],
            Effect::Cancel {
                timer: fr::Timer::ClaimGrant
            }
        ));
        assert!(matches!(
            effects[5],
            Effect::CloseLink {
                code: fr::ErrorCode::CannotOwn,
                ..
            }
        ));
        assert!(matches!(effects[6], Effect::Notice(_)));
    }

    /// Review R6': a refused clipboard copy is not a focus-state-machine failure, and it must
    /// not take the lease id a pending `PrepareInject` is waiting to answer.
    #[test]
    fn a_clipboard_refusal_does_not_reach_the_focus_fsm() {
        let mut context = AgentContext::default();
        assert!(ready_offer(
            &mut context,
            fr::AgentCommand::PrepareInject { lease_id: lease(4) }
        ));
        let refusal = ipc::agent_frame::Msg::Error(ipc::AgentError {
            lease_id: Vec::new(),
            code: "CLIPBOARD_TOO_LARGE".to_owned(),
            detail: "2 MiB".to_owned(),
        });
        assert_eq!(agent_signal(&refusal, &mut context), AgentSignal::Ignored);
        // The prepared lease is still outstanding: its `Ready` is the answer to it.
        assert_eq!(
            agent_signal(
                &ipc::agent_frame::Msg::Ready(ipc::AgentReady::default()),
                &mut context
            ),
            AgentSignal::Fsm(fr::AgentEvent::Ready { lease_id: lease(4) })
        );
    }

    #[test]
    fn an_agent_error_carries_the_outstanding_prepare_lease_once() {
        let mut context = AgentContext::default();
        assert!(ready_offer(
            &mut context,
            fr::AgentCommand::PrepareInject { lease_id: lease(4) }
        ));

        let error = ipc::agent_frame::Msg::Error(ipc::AgentError {
            lease_id: Vec::new(),
            code: "CAPTURE_FAILED".to_owned(),
            detail: "no capture".to_owned(),
        });
        assert_eq!(
            agent_signal(&error, &mut context),
            AgentSignal::Fsm(fr::AgentEvent::Error {
                lease_id: Some(lease(4)),
                code: fr::ErrorCode::CaptureFailed,
            }),
            "the lease the failure belongs to is remembered"
        );
        assert_eq!(
            agent_signal(&error, &mut context),
            AgentSignal::Fsm(fr::AgentEvent::Error {
                lease_id: None,
                code: fr::ErrorCode::CaptureFailed,
            }),
            "and it is consumed, so a later failure cannot claim it"
        );

        // With nothing outstanding, a `Ready` frame is the attach-time `AgentReady`.
        assert_eq!(
            agent_signal(
                &ipc::agent_frame::Msg::Ready(ipc::AgentReady::default()),
                &mut context
            ),
            AgentSignal::Fsm(fr::AgentEvent::AgentReady)
        );
    }

    #[test]
    fn portal_startup_progress_distinguishes_permission_from_restore() {
        let mut context = AgentContext::default();
        let permission = ipc::agent_frame::Msg::PortalPermission(ipc::PortalPermissionRequired {
            portal_interface: "org.freedesktop.portal.RemoteDesktop".to_owned(),
            purpose: "inject".to_owned(),
        });
        assert_eq!(
            agent_signal(&permission, &mut context),
            AgentSignal::Portal {
                interface: "org.freedesktop.portal.RemoteDesktop".to_owned(),
                detail: "portal permission required for inject".to_owned(),
            }
        );

        let restoring =
            ipc::agent_frame::Msg::PortalPermissionRestoring(ipc::PortalPermissionRestoring {
                portal_interface: "org.freedesktop.portal.InputCapture".to_owned(),
                purpose: "capture".to_owned(),
            });
        assert_eq!(
            agent_signal(&restoring, &mut context),
            AgentSignal::PortalRestoring {
                interface: "org.freedesktop.portal.InputCapture".to_owned(),
                detail: "restoring portal permission for capture".to_owned(),
            }
        );
    }

    #[test]
    fn every_wire_message_has_its_own_log_name() {
        let peer = NodeId::new([2; 32]);
        let cases: [(fr::Message, &str); 14] = [
            (
                fr::Message::EnterPrepare {
                    lease_id: lease(1),
                    topology_revision: 1,
                    position: geometry::Position::new("", 0.0, 0.0),
                    owner_serial: 1,
                },
                "EnterPrepare",
            ),
            (
                fr::Message::EnterAck {
                    lease_id: lease(1),
                    accepted: true,
                    reason: None,
                },
                "EnterAck",
            ),
            (
                fr::Message::EnterCommit { lease_id: lease(1) },
                "EnterCommit",
            ),
            (
                fr::Message::Leave {
                    lease_id: lease(1),
                    reason: fr::LeaveReason::Emergency,
                },
                "Leave",
            ),
            (fr::Message::LeaveAck { lease_id: lease(1) }, "LeaveAck"),
            (
                fr::Message::InputBatch {
                    lease_id: lease(1),
                    input_batch_seq: 1,
                    events: Vec::new(),
                },
                "InputBatch",
            ),
            (
                fr::Message::InjectAck {
                    lease_id: lease(1),
                    input_batch_seq: 1,
                    applied_count: 0,
                    actual_position: None,
                    status: fr::InjectStatus::Ok,
                },
                "InjectAck",
            ),
            (
                fr::Message::LeaseChallenge {
                    lease_id: lease(1),
                    nonce: [0; 16],
                    ttl_ms: 500,
                },
                "LeaseChallenge",
            ),
            (
                fr::Message::LeaseRenew {
                    lease_id: lease(1),
                    nonce: [0; 16],
                },
                "LeaseRenew",
            ),
            (
                fr::Message::LeaseStatus {
                    lease_id: lease(1),
                    nonce: [0; 16],
                    accepted: true,
                    last_input_batch_seq: 1,
                },
                "LeaseStatus",
            ),
            (
                fr::Message::OwnerClaim {
                    serial: 1,
                    reason: fr::ClaimReason::Startup,
                },
                "OwnerClaim",
            ),
            (
                fr::Message::OwnerState {
                    serial: 1,
                    owner: Some(peer),
                    granted: true,
                },
                "OwnerState",
            ),
            (
                fr::Message::ProtocolError {
                    code: fr::ErrorCode::NotOwner,
                    related_seq: 1,
                },
                "ProtocolError",
            ),
            (
                fr::Message::Shutdown {
                    reason: fr::LeaveReason::Shutdown,
                },
                "Shutdown",
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(message_name(&message), expected, "{message:?}");
        }
    }

    #[test]
    fn every_agent_frame_has_a_distinct_log_name() {
        use ipc::agent_frame::Msg;
        let frames: Vec<(Msg, &str)> = vec![
            (Msg::Attach(ipc::AgentAttach::default()), "AgentAttach"),
            (
                Msg::BeginCapture(ipc::BeginCapture::default()),
                "BeginCapture",
            ),
            (Msg::EndCapture(ipc::EndCapture::default()), "EndCapture"),
            (
                Msg::PrepareInject(ipc::PrepareInject::default()),
                "PrepareInject",
            ),
            (Msg::Inject(ipc::Inject::default()), "Inject"),
            (Msg::ArmDeadline(ipc::ArmDeadline::default()), "ArmDeadline"),
            (
                Msg::ReleaseSession(ipc::ReleaseSession::default()),
                "ReleaseSession",
            ),
            (Msg::ReleaseKeys(ipc::ReleaseKeys::default()), "ReleaseKeys"),
            (Msg::QueryDisplays(ipc::QueryDisplays {}), "QueryDisplays"),
            (Msg::Shutdown(ipc::AgentShutdown {}), "AgentShutdown"),
            (Msg::Ping(ipc::Ping::default()), "Ping"),
            (
                Msg::ForgetPortalGrants(ipc::ForgetPortalGrants {}),
                "ForgetPortalGrants",
            ),
            (Msg::Ready(ipc::AgentReady::default()), "AgentReady"),
            (
                Msg::CaptureReady(ipc::CaptureReady::default()),
                "CaptureReady",
            ),
            (
                Msg::Captured(ipc::CapturedBatch::default()),
                "CapturedBatch",
            ),
            (
                Msg::Emergency(ipc::EmergencyFired::default()),
                "EmergencyFired",
            ),
            (
                Msg::InjectResult(ipc::InjectResult::default()),
                "InjectResult",
            ),
            (
                Msg::DeadlineExpired(ipc::DeadlineExpired::default()),
                "DeadlineExpired",
            ),
            (Msg::Released(ipc::Released::default()), "Released"),
            (
                Msg::Displays(ipc::DisplaysReport::default()),
                "DisplaysReport",
            ),
            (
                Msg::LocalInput(ipc::LocalInputDetected::default()),
                "LocalInputDetected",
            ),
            (
                Msg::SessionEvent(ipc::SessionEvent::default()),
                "SessionEvent",
            ),
            (Msg::Pong(ipc::Pong::default()), "Pong"),
            (Msg::Error(ipc::AgentError::default()), "AgentError"),
            (
                Msg::PortalPermission(ipc::PortalPermissionRequired::default()),
                "PortalPermissionRequired",
            ),
            (
                Msg::PortalPermissionRestoring(ipc::PortalPermissionRestoring::default()),
                "PortalPermissionRestoring",
            ),
            (
                Msg::PortalGrant(ipc::PortalGrantChanged::default()),
                "PortalGrantChanged",
            ),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for (frame, expected) in frames {
            assert_eq!(agent_frame_name(&frame), expected, "{frame:?}");
            assert!(seen.insert(expected), "`{expected}` is used twice");
        }
    }

    /// Every capability the probe models must reach `Hello.capabilities`, otherwise a peer
    /// cannot learn what this node offers.
    #[test]
    fn capability_bits_cover_every_bit_the_probe_models() {
        let capabilities = platform_probe::Capabilities {
            capture: true,
            inject: true,
            absolute_pointer: true,
            physical_hid_keys: true,
            text_clipboard: true,
            image_clipboard: true,
            native_repeat: true,
            software_repeat: true,
            receiver_takeover: true,
            displays_changed: true,
            emergency_hotkey: true,
        };

        let advertised = capability_bits(capabilities);
        for bit in [12, 13, 14, 27, 1, 2, 3, 4, 5, 15, 6, 7, 8, 9, 10] {
            assert!(advertised.contains(&bit), "missing capability {bit}");
        }
    }

    #[test]
    fn adapter_capabilities_override_probe_without_disabling_injection() {
        let mut capabilities = crate::no_capabilities();
        capabilities.capture = true;
        capabilities.emergency_hotkey = true;
        adopt_capabilities(
            &mut capabilities,
            &["INJECT".into(), "ABSOLUTE_POINTER".into()],
        );
        assert!(!capabilities.capture);
        assert!(!capabilities.emergency_hotkey);
        assert!(capabilities.inject);
        assert!(capabilities.absolute_pointer);
        adopt_capabilities(&mut capabilities, &["TEXT_CLIPBOARD".into()]);
        assert!(capabilities.text_clipboard);
        assert!(!capabilities.image_clipboard);
        adopt_capabilities(&mut capabilities, &["CLIPBOARD_IMAGE".into()]);
        assert!(capabilities.image_clipboard);
        assert!(!capabilities.text_clipboard);
        adopt_capabilities(&mut capabilities, &[]);
        assert!(!capabilities.text_clipboard);
        assert!(!capabilities.image_clipboard);
    }

    #[test]
    fn error_codes_map_or_fall_back_to_invalid_frame() {
        assert_eq!(error_code("CAPTURE_FAILED"), fr::ErrorCode::CaptureFailed);
        assert_eq!(error_code("QUEUE_OVERFLOW"), fr::ErrorCode::CaptureFailed);
        assert_eq!(error_code("STARTUP_ONLY"), fr::ErrorCode::CaptureFailed);
        assert_eq!(
            error_code("UNSUPPORTED_SESSION"),
            fr::ErrorCode::UnsupportedSession
        );
        assert_eq!(
            error_code("INJECTION_FAILED"),
            fr::ErrorCode::InjectionFailed
        );
        assert_eq!(
            error_code(::ipc::agent::PORTAL_INJECTION_LOST),
            fr::ErrorCode::InjectionFailed
        );
        assert_eq!(error_code("AGENT_LOST"), fr::ErrorCode::AgentLost);
        assert_eq!(error_code("ANYTHING_ELSE"), fr::ErrorCode::InvalidFrame);
        assert_eq!(error_code(""), fr::ErrorCode::InvalidFrame);
    }

    #[test]
    fn local_events_round_trip_or_are_refused() {
        let button = |number: u32, down: bool| ipc::LocalEvent {
            monotonic_us: 0,
            ev: Some(ipc::local_event::Ev::Button(ipc::ButtonEv {
                button: number,
                down,
            })),
        };
        assert_eq!(
            input_event_of(&button(5, false)),
            Some(InputEvent::Button {
                button: MouseButton::Forward,
                state: KeyState::Up,
            })
        );
        assert_eq!(
            input_event_of(&button(9, true)),
            None,
            "an unknown button is refused, not relabelled"
        );

        let scroll = ipc::LocalEvent {
            monotonic_us: 0,
            ev: Some(ipc::local_event::Ev::Scroll(ipc::ScrollEv {
                h120: -120,
                v120: 240,
            })),
        };
        assert_eq!(
            input_event_of(&scroll),
            Some(InputEvent::Scroll {
                h120: -120,
                v120: 240
            })
        );

        // Out of range for the normalised model: refused rather than truncated.
        let huge = ipc::LocalEvent {
            monotonic_us: 0,
            ev: Some(ipc::local_event::Ev::Key(ipc::HidKey {
                usage_page: 0x1_0000,
                usage: 0x04,
                down: true,
            })),
        };
        assert_eq!(input_event_of(&huge), None);

        let empty = ipc::LocalEvent {
            monotonic_us: 0,
            ev: None,
        };
        assert_eq!(input_event_of(&empty), None);
    }

    #[test]
    fn relative_motion_is_the_only_event_without_a_wire_form() {
        assert_eq!(
            to_local_event(&InputEvent::PointerRelative { dx: 1, dy: 2 }),
            None,
            "relative motion is integrated before it is sent, never forwarded"
        );
        let absolute = to_local_event(&InputEvent::PointerAbsolute(input_model::Position::new(
            1.0, 2.0,
        )))
        .expect("an absolute position has a wire form");
        match absolute.ev {
            Some(ipc::local_event::Ev::Pointer(pointer)) => {
                assert_eq!(pointer.display_id, "", "the receiver resolves the display");
                assert_eq!((pointer.x, pointer.y), (1.0, 2.0));
            }
            other => panic!("expected a pointer event, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod portal_status_tests {
    use super::*;

    #[test]
    fn a_successful_portal_grant_is_not_a_refusal() {
        let message = ipc::agent_frame::Msg::PortalGrant(ipc::PortalGrantChanged {
            revoked: false,
            ..Default::default()
        });
        assert_eq!(agent_note(&message), None);
        assert_eq!(
            agent_note(&ipc::agent_frame::Msg::Ready(ipc::AgentReady::default())),
            None
        );
    }
}

#[cfg(test)]
mod offer_lifetime_tests {
    use super::*;
    use input_model::InputEvent;

    #[test]
    fn release_ack_retires_offers_but_release_command_does_not() {
        let mut context = AgentContext::default();
        for seq in 1..=64 {
            assert!(ready_offer(
                &mut context,
                fr::AgentCommand::Inject {
                    lease_id: [4; 16],
                    input_batch_seq: seq,
                    events: vec![InputEvent::Scroll { h120: 0, v120: 120 }],
                }
            ));
        }
        assert!(ready_offer(
            &mut context,
            fr::AgentCommand::ReleaseSession { lease_id: [4; 16] }
        ));
        let next = || fr::AgentCommand::Inject {
            lease_id: [5; 16],
            input_batch_seq: 1,
            events: vec![InputEvent::Scroll { h120: 0, v120: 120 }],
        };
        assert!(
            !ready_offer(&mut context, next()),
            "unanswered offers were retired before native release"
        );
        assert!(matches!(
            agent_signal(
                &ipc::agent_frame::Msg::Released(ipc::Released {
                    lease_id: vec![4; 16],
                    ..Default::default()
                }),
                &mut context
            ),
            AgentSignal::Fsm(fr::AgentEvent::Released { .. })
        ));
        assert!(matches!(
            context.take_ready(),
            Some(fr::AgentCommand::Inject {
                lease_id: [5, ..],
                ..
            })
        ));
        context.reset();
        for seq in 1..=64 {
            assert!(
                ready_offer(
                    &mut context,
                    fr::AgentCommand::Inject {
                        lease_id: [6; 16],
                        input_batch_seq: seq,
                        events: vec![InputEvent::Scroll { h120: 0, v120: 120 }],
                    }
                ),
                "old IPC session retained its input identities"
            );
        }
    }
}

#[cfg(test)]
fn ready_offer(context: &mut AgentContext, command: fr::AgentCommand) -> bool {
    context
        .on_command(command)
        .expect("bounded test input queue")
        .is_some()
}

#[cfg(test)]
mod bounded_native_tests {
    use super::*;
    use input_model::InputEvent;

    fn inject(seq: u64) -> fr::AgentCommand {
        fr::AgentCommand::Inject {
            lease_id: [4; 16],
            input_batch_seq: seq,
            events: vec![InputEvent::Scroll { h120: 0, v120: 120 }],
        }
    }

    #[test]
    fn delayed_native_results_replay_a_transport_sized_burst_without_false_partial() {
        let mut context = AgentContext::default();
        let mut sent = VecDeque::new();
        for seq in 1..=128 {
            if let Some(fr::AgentCommand::Inject {
                input_batch_seq, ..
            }) = context.on_command(inject(seq)).unwrap()
            {
                sent.push_back(input_batch_seq);
            }
        }
        assert_eq!(sent.len(), 64, "native offers exceeded their fixed bound");
        assert!(
            context.on_command(inject(129)).is_err(),
            "deferred queue was not bounded"
        );
        assert!(
            matches!(
                context
                    .on_command(fr::AgentCommand::ArmDeadline {
                        lease_id: [4; 16],
                        deadline_ms: 900,
                    })
                    .unwrap(),
                Some(fr::AgentCommand::ArmDeadline { .. })
            ),
            "input backlog blocked lease control"
        );
        for expected in 1..=128 {
            assert_eq!(
                sent.pop_front(),
                Some(expected),
                "native input order changed"
            );
            let result = ipc::agent_frame::Msg::InjectResult(ipc::InjectResult {
                lease_id: vec![4; 16],
                input_batch_seq: expected,
                applied_count: 1,
                ..Default::default()
            });
            assert!(
                matches!(
                    agent_signal(&result, &mut context),
                    AgentSignal::Fsm(fr::AgentEvent::InjectResult {
                        status: fr::InjectStatus::Ok,
                        ..
                    })
                ),
                "successful batch {expected} became a false Partial"
            );
            if let Some(fr::AgentCommand::Inject {
                input_batch_seq, ..
            }) = context.take_ready()
            {
                sent.push_back(input_batch_seq);
            }
        }
        assert!(sent.is_empty());
        assert!(context.take_ready().is_none());
    }

    #[test]
    fn cancellation_drops_only_unsent_input_and_does_not_wait_for_network_ack() {
        let mut context = AgentContext::default();
        for seq in 1..=65 {
            let _ready = context.on_command(inject(seq)).unwrap();
        }
        assert!(matches!(
            context
                .on_command(fr::AgentCommand::ReleaseSession { lease_id: [4; 16] })
                .unwrap(),
            Some(fr::AgentCommand::ReleaseSession { .. })
        ));
        let result = ipc::agent_frame::Msg::InjectResult(ipc::InjectResult {
            lease_id: vec![4; 16],
            input_batch_seq: 1,
            applied_count: 1,
            ..Default::default()
        });
        assert!(matches!(
            agent_signal(&result, &mut context),
            AgentSignal::Fsm(fr::AgentEvent::InjectResult {
                status: fr::InjectStatus::Ok,
                ..
            })
        ));
        assert!(
            context.take_ready().is_none(),
            "cancelled pending input crossed the lease boundary"
        );
    }
}

#[cfg(test)]
mod input_safety_tests {
    use super::*;

    fn nodes() -> [NodeId; 2] {
        [NodeId::new([1; 32]), NodeId::new([2; 32])]
    }

    fn routers() -> [fr::FocusRouter; 2] {
        let nodes = nodes();
        let caps = fr::Capabilities {
            capture: true,
            inject: true,
            absolute_pointer: true,
            emergency_hotkey: true,
        };
        std::array::from_fn(|side| {
            let mut router = fr::FocusRouter::new(
                nodes[side],
                fr::Timing::default(),
                fr::SequentialIds::default(),
                caps,
            )
            .with_persisted_ownership(1, Some((1, nodes[0])));
            router.handle(
                0,
                fr::Input::Agent(fr::AgentEvent::PressedState {
                    keys: vec![],
                    buttons: vec![],
                    known: true,
                }),
            );
            router.handle(
                0,
                fr::Input::Hello {
                    peer: nodes[1 - side],
                    hello: fr::PeerHello {
                        can_own: true,
                        capabilities: caps,
                        owner_serial: 1,
                        owner: Some(nodes[0]),
                    },
                },
            );
            router
        })
    }

    fn switch() -> fr::Input {
        fr::Input::Local(fr::LocalInput::SwitchRequest {
            trigger: fr::SwitchTrigger::Edge,
            target: nodes()[1],
            entry_position: geometry::Position::new("display", 2.0, 3.0),
            topology_revision: 0,
        })
    }

    // Dispatch only real routing/decoder paths. Native application is covered by agent Dry tests.
    fn pump(
        routers: &mut [fr::FocusRouter; 2],
        contexts: &mut [AgentContext; 2],
        side: usize,
        outputs: Vec<fr::Output>,
        now: u64,
    ) -> Vec<(usize, fr::Output)> {
        use protocol::ipc::agent_frame::Msg;
        let mut pending: VecDeque<_> = outputs.into_iter().map(|output| (side, output)).collect();
        let mut seen = Vec::new();
        while let Some((side, output)) = pending.pop_front() {
            assert!(seen.len() < 200, "handshake did not settle");
            seen.push((side, output.clone()));
            let next = match output {
                fr::Output::Send { peer, message } => {
                    assert_eq!(peer, nodes()[1 - side]);
                    Some((
                        1 - side,
                        routers[1 - side].handle(
                            now,
                            fr::Input::Net {
                                from: nodes()[side],
                                message,
                            },
                        ),
                    ))
                }
                fr::Output::Agent(command) => {
                    let command = contexts[side].on_command(command).unwrap().unwrap();
                    let answer = match agent_command(&command, Some(0)) {
                        Msg::BeginCapture(begin) => Some(Msg::CaptureReady(ipc::CaptureReady {
                            lease_id: begin.lease_id,
                            kind: begin.kind,
                        })),
                        Msg::PrepareInject(_) => Some(Msg::Ready(ipc::AgentReady::default())),
                        Msg::EndCapture(end) => Some(Msg::Released(ipc::Released {
                            lease_id: end.lease_id,
                            ..Default::default()
                        })),
                        Msg::ReleaseSession(release) => Some(Msg::Released(ipc::Released {
                            lease_id: release.lease_id,
                            ..Default::default()
                        })),
                        Msg::ArmDeadline(_) => None,
                        other => panic!("unexpected native work in handshake: {other:?}"),
                    };
                    answer.and_then(|answer| match agent_signal(&answer, &mut contexts[side]) {
                        AgentSignal::Fsm(event) => {
                            Some((side, routers[side].handle(now, fr::Input::Agent(event))))
                        }
                        _ => None,
                    })
                }
                _ => None,
            };
            if let Some((side, outputs)) = next {
                pending.extend(outputs.into_iter().map(|output| (side, output)));
            }
        }
        seen
    }

    #[test]
    fn runtime_physical_snapshot_decoder_gates_held_and_unknown_source_state() {
        let [mut router, _] = routers();
        let mut context = AgentContext::default();
        for (keys, known, expected) in [
            (
                vec![ipc::HidKey {
                    usage_page: 7,
                    usage: 4,
                    down: true,
                }],
                true,
                fr::TransitionRefusal::PressedInputHeld,
            ),
            (
                Vec::new(),
                false,
                fr::TransitionRefusal::PhysicalStateUnknown,
            ),
        ] {
            let frame = ipc::agent_frame::Msg::PhysicalPressed(ipc::PhysicalPressed {
                keys,
                buttons: Vec::new(),
                known,
            });
            let AgentSignal::Fsm(event) = agent_signal(&frame, &mut context) else {
                panic!("snapshot was not decoded")
            };
            router.handle(1, fr::Input::Agent(event));
            let outputs = router.handle(2, switch());
            assert!(outputs.iter().any(|out| matches!(out, fr::Output::Notice(fr::Notice::SwitchRefused { reason, .. }) if *reason == expected)));
            assert!(router.lease().is_idle());
            assert!(
                context.recovery().is_empty(),
                "physical holds leaked into synthetic recovery"
            );
        }
        let AgentSignal::Fsm(event) = agent_signal(
            &ipc::agent_frame::Msg::PhysicalPressed(ipc::PhysicalPressed {
                known: true,
                ..Default::default()
            }),
            &mut context,
        ) else {
            panic!("snapshot missing")
        };
        router.handle(3, fr::Input::Agent(event));
        assert!(router.handle(4, switch()).iter().any(|out| matches!(
            out,
            fr::Output::Agent(fr::AgentCommand::BeginCapture { .. })
        )));
    }

    #[test]
    fn source_capture_errors_decode_to_terminal_peer_release_and_stop_renewals() {
        for code in ["QUEUE_OVERFLOW", "CAPTURE_FAILED", "PORTAL_SESSION_LOST"] {
            let mut routers = routers();
            let mut contexts = [AgentContext::default(), AgentContext::default()];
            let start = routers[0].handle(1, switch());
            pump(&mut routers, &mut contexts, 0, start, 2);
            assert_eq!(routers[0].focus(), fr::FocusState::Remote);
            assert_eq!(
                routers[1].lease().receiver().unwrap().state,
                fr::ReceiverState::Active
            );
            let lease_id = routers[0].lease().source().unwrap().lease_id;
            let AgentSignal::Fsm(event) = agent_signal(
                &ipc::agent_frame::Msg::Error(ipc::AgentError {
                    code: code.to_owned(),
                    detail: "capture disconnected".to_owned(),
                    lease_id: lease_id.to_vec(),
                }),
                &mut contexts[0],
            ) else {
                panic!("error was not decoded")
            };
            assert_eq!(
                event,
                fr::AgentEvent::Error {
                    lease_id: Some(lease_id),
                    code: fr::ErrorCode::CaptureFailed
                }
            );
            let outputs = routers[0].handle(3, fr::Input::Agent(event));
            let seen = pump(&mut routers, &mut contexts, 0, outputs, 4);
            assert!(seen.iter().any(|(side, out)| *side == 1 && matches!(out,
                fr::Output::Agent(fr::AgentCommand::ReleaseSession { lease_id: released }) if *released == lease_id)));
            assert!(routers[0].lease().is_idle());
            assert!(routers[1].lease().is_idle());
            for now in (100..=2000).step_by(100) {
                let outputs =
                    routers[1].handle(now, fr::Input::TimerExpired(fr::Timer::ReceiverChallenge));
                let seen = pump(&mut routers, &mut contexts, 1, outputs, now);
                assert!(!seen.iter().any(|(_, out)| matches!(
                    out,
                    fr::Output::Send {
                        message: fr::Message::LeaseRenew { .. },
                        ..
                    }
                )));
            }
        }
    }

    #[test]
    fn recovery_tracks_admitted_synthetic_downs_and_only_confirmed_ups() {
        let mut context = AgentContext::default();
        let key = input_model::HidKey::keyboard(4);
        let command = |seq, state| fr::AgentCommand::Inject {
            lease_id: [1; 16],
            input_batch_seq: seq,
            events: vec![InputEvent::Key { key, state }],
        };
        assert!(context
            .on_command(command(1, KeyState::Down))
            .unwrap()
            .is_some());
        assert!(
            context.recovery().keys.contains(&key),
            "down must be recorded before native admission can fail"
        );
        assert!(context
            .on_command(command(2, KeyState::Up))
            .unwrap()
            .is_some());
        agent_signal(
            &ipc::agent_frame::Msg::InjectResult(ipc::InjectResult {
                lease_id: vec![1; 16],
                input_batch_seq: 2,
                applied_count: 0,
                os_error: "native failure".to_owned(),
                ..Default::default()
            }),
            &mut context,
        );
        assert!(context.recovery().keys.contains(&key));
        context.reset();
        assert!(
            context.recovery().keys.contains(&key),
            "agent loss discarded the recovery ledger"
        );
        assert!(context
            .on_command(command(3, KeyState::Up))
            .unwrap()
            .is_some());
        agent_signal(
            &ipc::agent_frame::Msg::InjectResult(ipc::InjectResult {
                lease_id: vec![1; 16],
                input_batch_seq: 3,
                applied_count: 1,
                ..Default::default()
            }),
            &mut context,
        );
        assert!(context.recovery().is_empty());
        assert!(context
            .on_command(command(4, KeyState::Down))
            .unwrap()
            .is_some());
        context.reset();
        context.recovery_complete();
        assert!(context.recovery().is_empty());
    }
}
