//! The core event loop: one `select!` over link events, agent frames, timers and the
//! control channel, with the sans-IO [`fr::FocusRouter`] in the middle.
//!
//! `docs/03-architecture.md` («Процессы и границы ответственности»): core owns TLS,
//! the protocol, the router, the focus and ownership FSMs, the link manager, the
//! layout coordinator and agent supervision, and it «не исполняется в input hook
//! callback». Everything the FSM decides comes back as [`fr::Output`] and is
//! translated by [`crate::routing`]; this module only performs the side effects and
//! owns the clock.
//!
//! # The clock
//!
//! `focus_router` returns deadlines on this loop's monotonic millisecond scale.
//! [`ipc::clock::SystemClock`] also captures a fixed same-host monotonic origin;
//! IPC carries the resulting absolute deadlines, never a duration restarted by
//! the agent after queueing or delivery.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use focus_router as fr;
use geometry::NodeId;
use input_model::InputEvent;
use protocol::ipc::agent_frame::Msg;
use tokio::sync::{mpsc, oneshot};
use transport::{LinkEvent, LinkManager};

use crate::agent::Supervisor;
use crate::command::PeerRef;
use crate::ctl;
use crate::ownership_store::OwnershipStore;
use crate::persistence::{Completion, CompletionError};
use crate::routing::{self, AgentSignal, Effect};
use ipc::clock::{Clock, ResumeWatch, SuspendDetector, SystemClock};

mod activity;
mod alignment;
#[cfg(feature = "audio")]
mod audio;
mod clipboard_follow;
mod cues;
mod discovery;
mod edges;
mod files;
/// The GUI's half of the session: `GuiFrame` requests and the events pushed to the window.
mod gui;
pub(crate) mod hotkeys;
mod keyboard;
mod link_review;
mod pair_requests;
/// The pairing window and its ceremonies (ALPN `pair/1` on the link listener).
mod pairing;
mod pointer;
mod shortcuts;
#[cfg(test)]
mod test_support;
mod transition_retry;
pub(crate) mod update;
mod workday;
mod workspace;

/// Attribution belongs to the operation, never to mutable "last requester" state.
/// GUI/control edits (including their Auto buttons) retain the requesting connection.
/// Default publication, display-id writeback, and coordinator republishing are automatic.
/// Peer edits carry the identity negotiated by the currently established transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LayoutSource {
    source: &'static str,
    connection_id: Option<[u8; 16]>,
    peer: Option<NodeId>,
}

impl LayoutSource {
    const AUTO: Self = Self {
        source: "auto",
        connection_id: None,
        peer: None,
    };

    fn local(source: &'static str, connection_id: [u8; 16]) -> Self {
        Self {
            source,
            connection_id: Some(connection_id),
            peer: None,
        }
    }

    fn remote(peer: NodeId, connection_id: [u8; 16]) -> Self {
        Self {
            source: "peer",
            connection_id: Some(connection_id),
            peer: Some(peer),
        }
    }
}

/// What `switch --to <peer>` must do with the lease as it is right now.
///
/// The decision is made where the lease lives (the session loop), never by looking at a
/// status from somewhere else: `switch` on its own asks the FSM to reinterpret the same
/// command, so a status that went stale between the two calls turned a "return home" into a
/// fresh crossing to whichever peer the status had named.
#[derive(Debug, PartialEq, Eq)]
enum DirectionalPeerAction {
    /// No lease, and none being prepared: the transition starts.
    Start,
    /// The lease already targets this peer and is past `Preparing`: nothing to do.
    Stay,
    /// Return the active source lease, then enter the requested peer without settling locally.
    Chain,
    /// A transition is already in flight: refuse instead of replacing it.
    Busy,
}

fn directional_peer_action(
    lease: &fr::LeaseSlot,
    target: NodeId,
    pending: bool,
) -> DirectionalPeerAction {
    match lease {
        fr::LeaseSlot::Idle if !pending => DirectionalPeerAction::Start,
        fr::LeaseSlot::Source(lease)
            if lease.peer == target
                && !pending
                && matches!(
                    lease.state,
                    fr::SourceState::Preparing | fr::SourceState::Remote
                ) =>
        {
            DirectionalPeerAction::Stay
        }
        fr::LeaseSlot::Source(lease) if lease.state == fr::SourceState::Remote && !pending => {
            DirectionalPeerAction::Chain
        }
        _ => DirectionalPeerAction::Busy,
    }
}

#[cfg(test)]
mod directional_action_tests {
    use super::{directional_peer_action, DirectionalPeerAction};
    use focus_router as fr;
    use geometry::NodeId;

    fn target() -> NodeId {
        NodeId::new([1; 32])
    }

    fn other() -> NodeId {
        NodeId::new([2; 32])
    }

    /// The source lease is built by the FSM's own constructor, so the test cannot drift
    /// from the states the router really produces.
    fn lease_to(peer: NodeId, state: fr::SourceState) -> fr::LeaseSlot {
        let mut lease = fr::SourceLease::new(
            [7; 16],
            peer,
            0,
            geometry::Position::new("d".to_owned(), 0.0, 0.0),
            0,
        );
        lease.state = state;
        fr::LeaseSlot::Source(Box::new(lease))
    }

    #[test]
    fn an_idle_node_starts_towards_the_named_peer() {
        assert_eq!(
            directional_peer_action(&fr::LeaseSlot::Idle, target(), false),
            DirectionalPeerAction::Start
        );
    }

    #[test]
    fn repeating_the_same_destination_stays_instead_of_toggling() {
        for state in [fr::SourceState::Preparing, fr::SourceState::Remote] {
            assert_eq!(
                directional_peer_action(&lease_to(target(), state), target(), false),
                DirectionalPeerAction::Stay
            );
        }
    }

    #[test]
    fn another_remote_peer_chains_but_a_lease_in_flight_is_busy() {
        assert_eq!(
            directional_peer_action(&lease_to(other(), fr::SourceState::Remote), target(), false),
            DirectionalPeerAction::Chain
        );
        assert_eq!(
            directional_peer_action(
                &lease_to(other(), fr::SourceState::Preparing),
                target(),
                false
            ),
            DirectionalPeerAction::Busy
        );
        assert_eq!(
            directional_peer_action(&lease_to(other(), fr::SourceState::Remote), target(), true),
            DirectionalPeerAction::Busy
        );
        assert_eq!(
            directional_peer_action(
                &lease_to(target(), fr::SourceState::Releasing),
                target(),
                false
            ),
            DirectionalPeerAction::Busy,
            "a lease on its way out is not a lease to stay in"
        );
        assert_eq!(
            directional_peer_action(&fr::LeaseSlot::Idle, target(), true),
            DirectionalPeerAction::Busy,
            "a chained crossing is already on its way to that peer"
        );
    }
}

#[cfg(test)]
mod layout_source_tests {
    use super::LayoutSource;
    use geometry::NodeId;

    #[test]
    fn provenance_is_request_specific_and_connection_stable() {
        let gui = LayoutSource::local("gui", [1; 16]);
        let ctl = LayoutSource::local("ctl", [2; 16]);
        let another_gui_request = LayoutSource::local("gui", [1; 16]);
        assert_eq!(gui.source, "gui");
        assert_eq!(gui.connection_id, Some([1; 16]));
        assert_eq!(gui.peer, None);
        assert_eq!(ctl.source, "ctl");
        assert_eq!(ctl.connection_id, Some([2; 16]));
        assert_eq!(gui, another_gui_request);
        assert_ne!(gui, ctl);
    }

    #[test]
    fn remote_and_automatic_revisions_have_distinct_provenance() {
        let peer = NodeId::new([3; 32]);
        let remote = LayoutSource::remote(peer, [4; 16]);
        assert_eq!(remote.source, "peer");
        assert_eq!(remote.peer, Some(peer));
        assert_eq!(remote.connection_id, Some([4; 16]));
        assert_eq!(LayoutSource::AUTO.source, "auto");
        assert_eq!(LayoutSource::AUTO.peer, None);
        assert_eq!(LayoutSource::AUTO.connection_id, None);
    }
}

/// How long the loop sleeps when nothing else has a deadline.
///
/// It bounds how long a dead agent child can go unnoticed; the IPC heartbeat and the
/// FSM timers are all shorter than this in the default configuration.
const IDLE_TICK: Duration = Duration::from_millis(50);
const RESTART_BACKOFF: Duration = Duration::from_millis(500);
const MAX_RESTART_BACKOFF: Duration = Duration::from_secs(8);
const RESTART_CIRCUIT_FAILURES: usize = 3;
/// Wall-clock window the restart losses are counted in.
const RESTART_FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// How long an open circuit waits before it closes itself and the agent is retried.
///
/// A breaker that only the user can reset leaves the daemon degraded for ever after one
/// bad minute (`target/live-e2e/agent-lost-20261013T1800Z`: the laptop slept, three
/// losses landed inside the window, and the node stayed `Blocked` with no agent and
/// `members = 0` until the process was restarted by hand).
const RESTART_CIRCUIT_COOLDOWN: Duration = Duration::from_secs(120);

/// Core's agent-restart policy: the recent losses, the circuit they open, and whether the
/// machine was just suspended.
///
/// Three losses inside [`RESTART_FAILURE_WINDOW`] of **wall-clock** time stop the
/// automatic restarts; [`RESTART_CIRCUIT_COOLDOWN`] after the circuit opens it closes
/// itself and the agent is retried. The window is wall time and not monotonic time: a
/// laptop that slept between two losses did not suffer two losses «within 60 seconds»,
/// however little `CLOCK_MONOTONIC` advanced while it was suspended. A loss that follows a
/// suspend is not the agent's at all — the machine froze — so it is not counted and cannot
/// trip the breaker.
#[derive(Debug)]
struct RestartWatch {
    /// Wall-clock milliseconds of the recent losses, oldest first.
    losses: VecDeque<u64>,
    /// When the circuit opened, in wall-clock milliseconds; `None` while it is closed.
    opened_at: Option<u64>,
    /// The machine was suspended since the last agent frame (see [`SuspendDetector`]).
    suspend_recent: bool,
}

impl RestartWatch {
    fn new() -> Self {
        Self {
            losses: VecDeque::new(),
            opened_at: None,
            suspend_recent: false,
        }
    }

    /// Whether the circuit is open: automatic restarts are stopped.
    fn is_open(&self) -> bool {
        self.opened_at.is_some()
    }

    /// A suspend was detected: the loss it would produce is the freeze's, not the agent's.
    fn on_suspend(&mut self) {
        self.suspend_recent = true;
    }

    /// The agent answered: whatever happened across a suspend, it is alive again, so a
    /// later loss is its own.
    fn on_frame(&mut self) {
        self.suspend_recent = false;
    }

    /// Consumes the suspend flag: whether the machine was suspended since the last frame.
    fn take_suspend(&mut self) -> bool {
        std::mem::take(&mut self.suspend_recent)
    }

    /// Records a loss; `true` when that opens the circuit and the restarts must stop.
    fn record_loss(&mut self, wall_ms: u64) -> bool {
        self.forget_expired(wall_ms);
        self.losses.push_back(wall_ms);
        if self.losses.len() >= RESTART_CIRCUIT_FAILURES {
            self.opened_at = Some(wall_ms);
            return true;
        }
        false
    }

    /// Closes the circuit once the cool-down has passed; `true` when it just closed.
    fn close_if_cooled(&mut self, wall_ms: u64) -> bool {
        match self.opened_at {
            Some(opened)
                if wall_ms.saturating_sub(opened)
                    >= RESTART_CIRCUIT_COOLDOWN.as_millis() as u64 =>
            {
                self.close();
                true
            }
            _ => false,
        }
    }

    /// The user asked (`RetryAgent`): the circuit and the recorded losses go.
    fn close(&mut self) {
        self.losses.clear();
        self.opened_at = None;
        self.suspend_recent = false;
    }

    /// Drops the losses that are older than the window.
    fn forget_expired(&mut self, wall_ms: u64) {
        let window = RESTART_FAILURE_WINDOW.as_millis() as u64;
        while self
            .losses
            .front()
            .is_some_and(|failed| wall_ms.saturating_sub(*failed) > window)
        {
            self.losses.pop_front();
        }
    }
}

fn next_restart_backoff(current: Duration) -> Duration {
    (current * 2).min(MAX_RESTART_BACKOFF)
}

/// How long a `layout edit`/`layout apply` waits for the coordinator's verdict before its
/// connection is told the verdict has not arrived (`PENDING_VERDICT`).
///
/// The link round trip is milliseconds; two seconds is long enough that only a real partition
/// or a stopped coordinator can exhaust it, and short enough that the CLI (`ctl`) and the GUI
/// do not look hung.
const LAYOUT_VERDICT_TIMEOUT: Duration = Duration::from_secs(2);

/// Pairing waits for a human; layout verdicts only wait for a network round trip.
fn deferred_control_timeout(line: &str) -> Duration {
    if matches!(
        line.split_whitespace().next(),
        Some("pair-prompt" | "pair-answer")
    ) {
        crate::pair::WINDOW + Duration::from_secs(10)
    } else if line.trim_start().starts_with("clipboard-send ") {
        Duration::from_secs(31)
    } else {
        LAYOUT_VERDICT_TIMEOUT
    }
}

#[cfg(test)]
mod pairing_control_timeout_tests {
    use super::*;

    #[test]
    fn pairing_controls_wait_for_the_human_window_not_a_layout_round_trip() {
        for line in [
            "pair-prompt",
            "  pair-prompt ",
            "pair-answer 00112233445566778899aabbccddeeff approve",
        ] {
            assert!(deferred_control_timeout(line) >= Duration::from_secs(120));
            assert!(deferred_control_timeout(line) <= Duration::from_secs(130));
        }
        assert_eq!(
            deferred_control_timeout("layout-apply"),
            Duration::from_secs(2)
        );
        assert_eq!(
            deferred_control_timeout("clipboard-send entry peer"),
            Duration::from_secs(31)
        );
    }
}

fn accept_agent_ready(
    event: &fr::AgentEvent,
    refusal: &mut Option<String>,
    degraded_reason: &mut String,
) -> bool {
    if !matches!(event, fr::AgentEvent::AgentReady) {
        return false;
    }
    *refusal = None;
    degraded_reason.clear();
    true
}

fn record_portal_note(
    state: crate::command::AgentState,
    refusal: &mut Option<String>,
    note: String,
) {
    if state != crate::command::AgentState::Ready {
        *refusal = Some(note);
    }
}

/// The first four bytes of a lease id in hex, for a log line that a human scans.
fn lease_hex(lease_id: &fr::LeaseId) -> String {
    crate::command::hex16(lease_id).chars().take(8).collect()
}

/// Plans a portal activation without granting a follower a source lease.
fn portal_activation_plan(
    topology: Option<&geometry::Topology>,
    node: &NodeId,
    is_owner: bool,
    focus: fr::FocusState,
    activation: Option<&protocol::ipc::PortalActivation>,
) -> Result<(geometry::Position, geometry::Transition), protocol::ipc::EndCapture> {
    let resolved = if is_owner && focus == fr::FocusState::Local {
        topology
            .zip(activation)
            .and_then(|(topology, activation)| {
                crate::topology::portal_transition(topology, node, activation)
            })
            .filter(|(_, transition)| transition.target.node != *node)
    } else {
        None
    };
    if let Some(resolved) = resolved {
        return Ok(resolved);
    }
    Err(protocol::ipc::EndCapture {
        lease_id: Vec::new(),
        replay_buffered_locally: true,
    })
}

#[derive(Default)]
struct InputDiagnostics {
    lease_id: Option<fr::LeaseId>,
    hook: Option<protocol::ipc::EdgeCounters>,
    captured: input_model::EdgeCounters,
    inject: input_model::EdgeCounters,
    applied: Option<protocol::ipc::EdgeCounters>,
}

impl InputDiagnostics {
    fn for_lease(&mut self, lease_id: fr::LeaseId) {
        if self.lease_id != Some(lease_id) {
            *self = Self {
                lease_id: Some(lease_id),
                ..Self::default()
            };
        }
    }
}

/// One agent capture frame, not the independently assigned transport envelope sequence.
#[derive(Clone, Copy, Default)]
struct CaptureMotionDiagnostics {
    batch_seq: u64,
    dx: f64,
    dy: f64,
    max_abs_dx: f64,
    max_abs_dy: f64,
    large: bool,
}

/// Capture metadata stays attached while clipboard ordering holds input.
type TimedInput = (InputEvent, Option<u64>);

fn capture_runs(
    events: &[protocol::ipc::LocalEvent],
) -> impl Iterator<Item = &[protocol::ipc::LocalEvent]> {
    events.split_inclusive(|event| {
        !matches!(event.ev, Some(protocol::ipc::local_event::Ev::Pointer(_)))
    })
}

fn freeze_capture_run(
    events: &[protocol::ipc::LocalEvent],
    position: Option<&geometry::Position>,
) -> Vec<TimedInput> {
    let mut frozen = Vec::with_capacity(events.len());
    for event in events {
        if let Some(input) = routing::input_event_of(event) {
            frozen.push((
                crate::topology::forward_event(input, position),
                (event.monotonic_us != 0).then_some(event.monotonic_us),
            ));
        }
    }
    frozen
}

#[cfg(test)]
#[path = "session/input_pipeline_tests.rs"]
mod input_pipeline_tests;

/// Parent input link/version, text/image support, remote address, and process epoch.
type ClipboardLink = (
    [u8; 16],
    (u32, u32),
    bool,
    bool,
    std::net::IpAddr,
    Option<[u8; 16]>,
);

/// Everything one `bifrost-core` process owns while it runs.
pub struct Session {
    router: crate::ids::Router,
    manager: Arc<LinkManager>,
    #[cfg(feature = "audio")]
    audio: Option<audio::Coordinator>,
    link_events: mpsc::Receiver<LinkEvent>,
    agent: Supervisor,
    ctl: ctl::Server,
    timers: Timers,
    context: routing::AgentContext,
    /// Monotonic milliseconds for FSM deadlines, wall time for the restart circuit.
    clock: SystemClock,
    suspend: ResumeWatch,
    ping_nonce: u64,
    node_id: NodeId,
    local_hello: protocol::wire::Hello,
    peer_displays: BTreeMap<NodeId, (u64, Vec<protocol::wire::Display>)>,
    peer_system_names: BTreeMap<NodeId, String>,
    peer_workspace: BTreeMap<NodeId, protocol::wire::WorkspaceInfo>,
    pending_preference: Option<workspace::Pending>,
    backend: String,
    trust: identity::TrustStore,
    /// Serialized writer for the ownership pair and the layout revision (`config.toml`).
    persistence: crate::persistence::Persistence,
    /// `[appearance]`: saved by `SetAppearance`, pushed live to the agent as `SetEffects`.
    appearance: config::AppearanceConfig,
    appearance_path: Option<std::path::PathBuf>,
    hotkeys: config::HotkeyBindings,
    game_guard: config::game_guard::GameGuardConfig,
    game_guard_signals: protocol::ipc::GameGuardSignals,
    game_guard_last_app: String,
    game_guard_logged: bool,
    hotkey_status: Vec<protocol::ipc::HotkeyBinding>,
    hotkey_pending: Option<hotkeys::Pending>,
    hotkey_queue: std::collections::VecDeque<crate::gui::Request>,
    next_clipboard_panel_ms: u64,
    /// The edge-effect frames for the agent's overlay (rate-limited, ~30 Hz).
    edgefx: crate::edgefx::Emitter,
    /// The layout document's revision discipline (KVM-072): CAS, floor, pending.
    layout_state: crate::layout::Layout,

    /// The document of the *applied* revision: what every send path publishes (KVM-072).
    ///
    /// One field, one source: `publish`, the link-up replication, the `TopologyRequest` reply
    /// and the rejoin all send this, so they cannot disagree about what the revision contains.
    /// The live manifests are folded in when it is built (see [`crate::topology::wire_from_live`]).
    applied_wire: Option<protocol::wire::Topology>,
    /// Set when a higher stored revision is known but its author is unreachable: layout
    /// editing is disabled until that resolves (`docs/05-protocol.md`: «Координатор
    /// недостижим: редактирование layout отключено»).
    layout_editing_disabled: Option<String>,
    /// The last refusal this node saw or sent, as `(code, detail)`, reported by `layout show`
    /// until a revision moves (KVM-072).
    last_layout_error: Option<(String, String)>,
    /// The `layout edit`/`layout apply` requests the coordinator has not answered yet, keyed by
    /// the request id the frame carries (E3.5).
    ///
    /// The key is this node's own nonce and not the peer: the answer travels back with that id,
    /// so two concurrent requests from one node cannot take each other's verdict, and a verdict
    /// for a request whose connection already gave up is recognised as nobody's.
    layout_requests: HashMap<u64, LayoutRequest>,
    pending_resolution_tx: mpsc::Sender<PendingResolution>,
    pending_resolution_rx: mpsc::Receiver<PendingResolution>,
    pending_generation: u64,
    pending_removing: Option<([u8; 16], u64)>,
    /// The next `LayoutEdit.request_nonce`; 0 is reserved for "no request".
    next_layout_nonce: u64,
    /// Negotiated identities of currently established peer connections.
    layout_connections: HashMap<NodeId, [u8; 16]>,
    /// Manager-local generations guarding link-loss cleanup against stale reports.
    link_generations: HashMap<NodeId, [u8; 16]>,
    /// Set by `quit` on the control channel.
    stopping: bool,
    /// Startup policy is evaluated once, after the first authoritative agent capabilities.
    startup_policy_applied: bool,
    /// The agent reported `AgentLost` for the current crash and is being restarted.
    agent_restart_due: Option<Instant>,
    /// Recent losses and the circuit they open, measured in wall-clock time.
    agent_restart_circuit: RestartWatch,
    /// Exponential delay after unsuccessful restart attempts.
    agent_restart_backoff: Duration,
    /// First typed portal/backend error, preserved across automatic restarts.
    agent_degraded_reason: String,
    /// Once a portal fails, automatic launches must not open another portal session.
    portal_failure: bool,
    /// Whether core told the FSM about the current agent loss.
    agent_lost_reported: bool,
    /// The last agent `AgentError`/portal hint, shown by `status`
    /// (`routing::agent_note`). Cleared when a fresh `AgentReady` arrives.
    refusal: Option<String>,
    /// The assembled layout document. `None` means edge-triggered transitions are
    /// disabled: a document that breaks «Правила целостности» is never half-applied.
    topology: Option<geometry::Topology>,
    trial: Option<Box<alignment::Trial>>,
    cues: cues::Cues,
    /// The configured links the last rebuild left out because an endpoint display is not in
    /// any member's manifest. They are not an error: the link comes back on the next rebuild
    /// once the monitor is reported. Only the GUI and the log read this.
    inactive_links: Vec<crate::topology::InactiveLink>,
    /// Why the applied document cannot be built right now (`None` when it can). While set,
    /// no link is active — the GUI must say so instead of drawing the links as working.
    topology_error: Option<String>,
    /// One rebuild's alias correction and its exact CAS base. Never rebase a queued
    /// correction onto a different document or a subsequent display manifest.
    display_id_migration: Option<(crate::layout::Pair, config::TopologyConfig)>,
    /// The initial display reports can precede ownership. Remember the candidate,
    /// not a serialized draft that could outlive a user's edit.
    default_layout_peer: Option<NodeId>,
    /// `[topology]` from `config.toml`: the links and the display snapshot the document
    /// is assembled from.
    layout: config::TopologyConfig,
    /// `input.pointer_gain`, applied to captured deltas while a source lease is remote.
    pointer_gain: f64,
    pointer: pointer::Pointer,
    edges: edges::Edges,
    /// `input.edge_hysteresis_px` in logical units: the retreat that re-arms the edge a
    /// return came back through (`topology::ReturnGuard`).
    edge_hysteresis_px: f64,
    /// The edge a return came back through, until the pointer retreats or stops pushing.
    edge_guard: Option<crate::topology::ReturnGuard>,
    transition_retry: transition_retry::TransitionRetry,
    pending_edge_guard: Option<crate::topology::ReturnGuard>,
    /// The latest agent manifest, including empty reports after discovery.
    agent_displays: Vec<protocol::ipc::DisplayInfo>,
    /// Bootstrap snapshots are allowed only until the first non-empty live manifest.
    agent_displays_known: bool,
    /// The last captured local position: the input of an edge crossing in `Local`.
    local_pointer: Option<geometry::Position>,
    /// While a source lease is remote: the virtual position on the peer's display.
    remote_pointer: Option<geometry::Position>,
    /// The lease whose missing receiver estimate has already been investigated.
    remote_seed_lease: Option<(NodeId, fr::LeaseId)>,
    /// The node that virtual position lives on (the lease peer, or the peer of a chain).
    remote_node: Option<NodeId>,
    /// A link the pointer left through *while remote*; applied once the lease is
    /// released, which is how a chain A→B→C is walked as two leases and no relay.
    pending_target: Option<(NodeId, geometry::Position, fr::SwitchTrigger)>,
    /// Whether the agent currently holds the local observation (`BeginCapture(OBSERVE)`).
    ///
    /// The FSM only asks for capture when a transition starts, but an edge has to be
    /// *noticed* before there is any transition: «OBSERVE: Local: watch edges, no
    /// suppression», so core arms the observation itself for the node that owns input.
    ///
    /// This is never a latch: the observation rides on the agent's capture, so every way
    /// that capture goes away clears it ([`Session::disarm_observation`] — the FSM's
    /// `EndCapture`/`ReleaseSession`, the agent's own `EmergencyFired`/
    /// `LocalInputDetected`/`Error` reports, an agent restart) and it is also cleared
    /// whenever this node stops being the owner or leaves `Local`. `arm_observation`
    /// re-arms it on the next tick while input is still ours, so the next crossing starts
    /// without a core restart.
    observe_armed: bool,
    activity: activity::Activity,
    /// Development-only permission to capture externally injected Windows input.
    dev_capture_injected: bool,
    /// The clipboard endpoint, when `[clipboard].enabled`: the policy, the offers and the
    /// handle to the runtime that listens on `47902` (ADR-008). `None` keeps every clipboard
    /// path closed, which is the default.
    clipboard: Option<crate::clipboard::Clipboard>,
    /// Events from the clipboard runtime: a bound channel, a message, or a lost channel.
    clipboard_events: mpsc::Receiver<crate::clipboard::Inbound>,
    /// Startup policy and bind address, retained while the opt-in runtime is absent.
    clipboard_settings: crate::clipboard::Settings,
    /// Present only on the portal route. Retire queued IPC chunks whenever permission changes.
    portal_policy_generation: Option<u64>,
    clipboard_listen: std::net::SocketAddr,
    /// Preserve per-origin versions and echo history while the network runtime is off.
    clipboard_standby: Option<crate::clipboard::Standby>,
    clipboard_pause: Option<gui::ClipboardPause>,
    /// Live input-link bindings replayed when clipboard sharing is enabled.
    clipboard_links: BTreeMap<NodeId, ClipboardLink>,
    /// Session-only transferred texts; never persisted with configuration or diagnostics.
    clipboard_history: crate::clipboard_history::History,
    reviews: link_review::Reviews,
    workday: workday::Check,
    clipboard_follow: clipboard_follow::State,
    /// The GUI's endpoint and the fan-out of pushed events.
    gui: crate::gui::Server,
    /// Requests from the connected GUIs, one per turn of the loop.
    gui_requests: mpsc::Receiver<crate::gui::Request>,
    /// Keeps `gui_requests` alive when no GUI is connected, so `recv` never returns `None`
    /// and the loop never spins on a closed channel.
    gui_requests_tx: mpsc::Sender<crate::gui::Request>,
    /// Where every pushed event goes ([`crate::gui::Server::publish`]).
    gui_events: tokio::sync::broadcast::Sender<crate::gui::Outgoing>,
    /// The last `Status` published, so an unchanged state is not re-sent every 50 ms.
    gui_status: Option<protocol::ipc::Status>,
    /// The last topology document sent to the GUI, including same-revision display changes.
    gui_topology: Option<protocol::ipc::TopologyDoc>,
    /// Last finished GUI document while a newer applied layout write is pending.
    gui_layout_fence: Option<GuiLayoutFence>,
    /// This node's identity: the pairing ceremony needs the key and the certificate.
    identity: Arc<identity::NodeIdentity>,
    /// The resolved directories: where the trust record a committed pairing is written.
    paths: config::Paths,
    /// The pairing window the link listener serves by ALPN (docs/05-protocol.md).
    pairing: pairing::Pairing,
    pair_requests: pair_requests::Requests,
    /// Reports from the ceremony tasks.
    pairing_events: mpsc::Receiver<pairing::Event>,
    /// A second handle on the same channel, so a spawned ceremony can report back.
    pairing_events_tx: mpsc::Sender<pairing::Event>,
    /// Where this node listens: the address a pairing window shows, and the port it
    /// advertises in `PairHello.listen_port`.
    listen: std::net::SocketAddr,
    /// `node.display_name`: what a pairing peer's prompt and `TRUSTED_PEER` record show for
    /// this node. A label, never an identity.
    display_name: String,
    /// `input.emergency_hotkey`, shown by `Status` and the settings screen.
    emergency_hotkey: String,
    /// This node's declared capabilities: what `Status.capabilities_unavailable` subtracts.
    capabilities: platform_probe::Capabilities,
    /// The last agent portal progress report (`PortalPermissionRequired` or restoring).
    portal_state: String,
    /// The receiver's active keyboard layout while a lease is remote (`ActiveLayout`).
    active_layout: String,
    keyboard: keyboard::Keyboard,
    shortcuts: shortcuts::Shortcuts,
    files: files::Files,
    /// The last pairing refusal, for `Status.last_error_code`.
    pairing_error: Option<String>,
    /// Latest authenticated remote removal, replayed to the GUI with a deduplication id.
    unpair_notice: String,
    unpair_notice_id: u64,
    /// Only an explicit unknown-peer TLS alert starts the conservative fallback timer.
    peer_rejected_since: BTreeMap<NodeId, Instant>,
    /// Last second in which an input batch was logged at the agent boundary.
    last_agent_inject_log: Option<Instant>,
    /// Content-free capture/forward milestones consumed by the dry-input harness.
    last_input_flow_log: Option<Instant>,
    input_diagnostics: InputDiagnostics,
    discovery: discovery::Discovery,
    updates: update::Updates,
}

impl Session {
    /// Builds the loop from its parts.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        router: crate::ids::Router,
        manager: Arc<LinkManager>,
        link_events: mpsc::Receiver<LinkEvent>,
        agent: Supervisor,
        ctl: ctl::Server,
        node_id: NodeId,
        local_hello: protocol::wire::Hello,
        backend: String,
        trust: identity::TrustStore,
        layout: config::TopologyConfig,
        pointer_gain: f64,
        edge_hysteresis_px: f64,
        ownership_store: OwnershipStore,
        mut layout_store: crate::layout_store::LayoutStore,
        clipboard: Option<crate::clipboard::Clipboard>,
        clipboard_events: mpsc::Receiver<crate::clipboard::Inbound>,
        clipboard_settings: crate::clipboard::Settings,
        clipboard_listen: std::net::SocketAddr,
        gui_server: crate::gui::Server,
        identity: Arc<identity::NodeIdentity>,
        paths: config::Paths,
        listen: std::net::SocketAddr,
        display_name: String,
        emergency_hotkey: String,
        capabilities: platform_probe::Capabilities,
        dev_capture_injected: bool,
        pairing_gate: transport::PairingGate,
    ) -> Self {
        let mut layout_state = layout_store.restored();
        // Before any GUI/ctl consumer reads the slot: the persisted edit keeps the base it was
        // written against, so a stale edit cannot pass a CAS with the current revision.
        let pending_restore = layout_store.restore_pending(&mut layout_state);
        if pending_restore != crate::layout_store::PendingRestore::Empty {
            tracing::info!(
                ?pending_restore,
                "the persisted pending layout edit was examined at startup"
            );
        }
        let pending_unresolved = matches!(
            pending_restore,
            crate::layout_store::PendingRestore::Legacy
                | crate::layout_store::PendingRestore::Corrupt
        );
        let persistence = crate::persistence::Persistence::start(
            ownership_store,
            layout_store,
            pending_unresolved,
        );
        let (gui_requests_tx, gui_requests) = mpsc::channel(64);
        let (pairing_events_tx, pairing_events) = mpsc::channel(16);
        let (pending_resolution_tx, pending_resolution_rx) = mpsc::channel(2);
        let gui_events = gui_server.publisher();
        let mut session = Session {
            router,
            manager,
            #[cfg(feature = "audio")]
            audio: None,
            link_events,
            agent,
            ctl,
            timers: Timers::default(),
            refusal: None,
            context: routing::AgentContext::default(),
            clock: SystemClock::new(),
            suspend: ResumeWatch::default(),
            ping_nonce: 0,
            node_id,
            backend,
            trust,
            persistence,
            appearance: config::AppearanceConfig::default(),
            appearance_path: None,
            hotkeys: config::HotkeyBindings::default(),
            game_guard: config::game_guard::GameGuardConfig::default(),
            game_guard_signals: protocol::ipc::GameGuardSignals::default(),
            game_guard_last_app: String::new(),
            game_guard_logged: false,
            hotkey_status: Vec::new(),
            hotkey_pending: None,
            hotkey_queue: std::collections::VecDeque::new(),
            next_clipboard_panel_ms: 0,
            edgefx: crate::edgefx::Emitter::new(true),
            layout_state,
            applied_wire: None,
            layout_editing_disabled: None,
            last_layout_error: None,
            layout_requests: HashMap::new(),
            pending_resolution_tx,
            pending_resolution_rx,
            pending_generation: 0,
            pending_removing: None,
            next_layout_nonce: 0,
            layout_connections: HashMap::new(),
            link_generations: HashMap::new(),
            stopping: false,
            startup_policy_applied: false,
            updates: update::Updates::default(),
            agent_restart_due: None,
            agent_restart_circuit: RestartWatch::new(),
            agent_restart_backoff: RESTART_BACKOFF,
            agent_degraded_reason: String::new(),
            portal_failure: false,
            agent_lost_reported: false,
            topology: None,
            trial: None,
            cues: cues::Cues::default(),
            inactive_links: Vec::new(),
            topology_error: None,
            display_id_migration: None,
            default_layout_peer: None,
            layout,
            pointer_gain,
            pointer: pointer::Pointer::default(),
            edges: edges::Edges::default(),
            edge_hysteresis_px,
            edge_guard: None,
            transition_retry: transition_retry::TransitionRetry::default(),
            pending_edge_guard: None,
            agent_displays: Vec::new(),
            agent_displays_known: false,
            local_hello,
            peer_displays: BTreeMap::new(),
            peer_system_names: BTreeMap::new(),
            peer_workspace: BTreeMap::new(),
            pending_preference: None,
            local_pointer: None,
            remote_pointer: None,
            remote_seed_lease: None,
            remote_node: None,
            pending_target: None,
            observe_armed: false,
            activity: activity::Activity::default(),
            dev_capture_injected,
            clipboard,
            clipboard_events,
            clipboard_settings,
            portal_policy_generation: None,
            clipboard_listen,
            clipboard_standby: None,
            clipboard_pause: None,
            clipboard_links: BTreeMap::new(),
            clipboard_history: crate::clipboard_history::History::default(),
            reviews: link_review::Reviews::default(),
            workday: workday::Check::default(),
            clipboard_follow: clipboard_follow::State::default(),
            gui: gui_server,
            gui_requests,
            gui_requests_tx,
            gui_events,
            gui_status: None,
            gui_topology: None,
            gui_layout_fence: None,
            identity,
            paths,
            pairing: pairing::Pairing::new(pairing_gate),
            pair_requests: pair_requests::Requests::default(),
            pairing_events,
            pairing_events_tx,
            listen,
            display_name,
            emergency_hotkey,
            capabilities,
            portal_state: String::new(),
            active_layout: String::new(),
            keyboard: keyboard::Keyboard::default(),
            shortcuts: shortcuts::Shortcuts::default(),
            files: files::Files::default(),
            last_agent_inject_log: None,
            last_input_flow_log: None,
            pairing_error: None,
            unpair_notice: String::new(),
            unpair_notice_id: 0,
            peer_rejected_since: BTreeMap::new(),
            input_diagnostics: InputDiagnostics::default(),
            discovery: discovery::Discovery::default(),
        };
        session.rebuild_topology();
        session
    }

    /// Installs the independent audio actor without adding native work to the input loop.
    pub fn set_audio_source(&mut self, config: config::AudioConfig, test_dry: bool) {
        #[cfg(feature = "audio")]
        {
            self.audio = Some(audio::Coordinator::spawn(
                config,
                self.node_id,
                Arc::clone(&self.manager),
                self.paths.clone(),
                self.listen,
                test_dry,
                self.gui_events.clone(),
            ));
            if let Some(audio) = &self.audio {
                audio.trusted(&self.trust);
                audio.hotkeys(&self.hotkeys);
                audio.focus(committed_audio_focus(&self.router, self.node_id));
            }
        }
        #[cfg(not(feature = "audio"))]
        let _ = (config, test_dry);
    }

    /// What the coordinator runs on every edit before applying it: the document must parse and
    /// the live manifests must be able to build it. The clone keeps the closure free of `self`,
    /// which `apply_edit` borrows.
    fn layout_checker(&self) -> impl Fn(&str) -> Result<config::TopologyConfig, String> {
        let node = *self.node_id.as_bytes();
        let agent = self.agent_displays.clone();
        let agent_known = self.agent_displays_known;
        let peers = self.peer_displays.clone();
        move |text| {
            let layout = parse_layout_toml(text)?;
            crate::topology::check_layout(
                &layout,
                &node,
                agent_known.then_some(agent.as_slice()),
                &peers,
            )?;
            Ok(layout)
        }
    }

    /// Assembles the layout using the configured snapshot until a non-empty live report
    /// arrives for a member.
    fn rebuild_topology(&mut self) {
        self.display_id_migration = None;
        self.default_layout_peer = None;
        self.pointer.invalidate();
        crate::topology::forget_revoked_nodes(&mut self.layout, &self.trust);
        let (displays, peers) = crate::topology::live_inputs(
            &self.layout,
            self.node_id.as_bytes(),
            self.agent_displays_known
                .then_some(self.agent_displays.as_slice()),
            &self.peer_displays,
        );
        let documents = crate::topology::Documents {
            local_node_id: *self.node_id.as_bytes(),
            topology: &self.layout,
            local_displays: &displays,
            peer_displays: &peers,
        };
        match crate::topology::build(&documents) {
            Ok(built) => {
                let document = built.topology;
                self.router.set_topology_revision(document.revision);
                tracing::info!(
                    revision = document.revision,
                    links = document.links.len(),
                    inactive_links = built.inactive.len(),
                    nodes = document.nodes.len(),
                    "layout document assembled"
                );
                for link in &built.inactive {
                    for missing in &link.missing {
                        // Once per rebuild, never per sample: `rebuild_topology` runs on a
                        // display report or a topology change, so one monitor that is off
                        // produces one line here, not one per pointer event.
                        tracing::warn!(
                            link = %link.id,
                            side = ?missing.side,
                            node = %missing.node,
                            display = %missing.display,
                            "layout link inactive: its endpoint display is not reported"
                        );
                    }
                }
                if self.applied_wire.is_some() {
                    let applied = self.layout_state.applied();
                    self.applied_wire = Some(crate::topology::wire_from_live(
                        &document,
                        &self.layout,
                        applied.revision,
                        applied.author.unwrap_or(self.node_id),
                        self.node_id,
                    ));
                    if let Some(wire) = &mut self.applied_wire {
                        crate::topology::enrich_physical_sizes(
                            wire,
                            self.node_id,
                            &self.local_hello.displays,
                            &self.peer_displays,
                        );
                    }
                }
                if document.links.is_empty()
                    && document.nodes.len() == 2
                    && document.nodes.iter().all(|n| !n.displays.is_empty())
                {
                    self.default_layout_peer = document
                        .nodes
                        .iter()
                        .find(|n| n.node != self.node_id)
                        .map(|n| n.node);
                }
                if self.trial.is_some() && self.topology.as_ref() != Some(&document) {
                    self.interrupt_trial();
                }
                self.topology = Some(document);
                self.inactive_links = built.inactive;
                self.topology_error = None;
                self.display_id_migration = built
                    .migrated
                    .map(|layout| (self.layout_state.applied(), layout));
            }
            Err(error) => {
                tracing::error!(
                    error = %error,
                    "layout document unusable; edge-triggered transitions are disabled"
                );
                self.interrupt_trial();
                self.topology = None;
                self.inactive_links = Vec::new();
                self.topology_error = Some(error.to_string());
            }
        }
        self.edges.rebuild(self.topology.as_ref());
    }

    /// An automatic edit must not consume the base or the pending slot of a user's edit.
    fn automatic_layout_write_allowed(&self) -> bool {
        self.layout_editing_disabled.is_none()
            && self.layout_state.pending().is_none()
            && self.layout_state.max_seen() == self.layout_state.applied()
            && !self.persistence.pending_unresolved()
    }

    /// Hands a pending display-id migration to the ordinary layout CAS path.
    ///
    /// Windows renumbers `\\.\DISPLAYn` when monitors change, so an applied document can name a
    /// display by a name that no longer exists. `rebuild_topology` resolves such a name through
    /// the manifest, so the running document is already correct; this makes the *stored* one
    /// correct too, once, through the same whole-document CAS a GUI edit uses. The coordinator
    /// is the only writer (`layout_store` persists exactly what the CAS applied), so a node that
    /// is not the coordinator leaves the alias in effect and says so.
    async fn sync_display_ids(&mut self) {
        let Some((expected, migrated)) = self.display_id_migration.take() else {
            return;
        };
        if !self.router.ownership().is_owner() {
            tracing::debug!(
                "the layout names displays by renumbered Windows device names; the alias keeps \
                 it working until the coordinator rewrites the document"
            );
            return;
        }
        if expected != self.layout_state.applied() || !self.automatic_layout_write_allowed() {
            return;
        }
        let text = match toml::to_string_pretty(&migrated) {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!(%error, "cannot render the display-id migration for the layout");
                return;
            }
        };
        tracing::info!(
            expected_revision = expected.revision,
            "rewriting the layout's display ids to the ids the agent reports"
        );
        match self
            .layout_edit_document(text, expected, LayoutSource::AUTO)
            .await
        {
            Handled::Reply(ctl::Response::Error { code, detail }) => {
                tracing::warn!(%code, %detail, "the display-id rewrite was refused")
            }
            Handled::Reply(_) => {
                tracing::info!("layout display ids rewritten to the stable ids")
            }
            Handled::Deferred(_) | Handled::Durable(_) => {}
        }
    }

    /// Publishes the workspace's starting layout once: the peer to the right of this desktop.
    ///
    /// Keep a candidate until the claim finishes. Recheck live membership and the
    /// revision at publication, including a newer document delayed in transit.
    async fn publish_default_layout(&mut self) {
        let Some(peer) = self.default_layout_peer else {
            return;
        };
        if !self.router.is_owner() {
            return;
        }
        self.default_layout_peer = None;
        if !self.link_generations.contains_key(&peer)
            || !self.trust.is_trusted(&peer)
            || self.trust.active().count() != 1
            || !self.automatic_layout_write_allowed()
        {
            return;
        }
        let Some(layout) = crate::topology::default_layout(&self.layout, &[peer]) else {
            return;
        };
        let text = match toml::to_string_pretty(&layout) {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!(%error, "cannot render the default layout");
                return;
            }
        };
        tracing::info!(%peer, "publishing initial desktop link to the right");
        let expected = self.layout_state.applied();
        match self
            .layout_edit_document(text, expected, LayoutSource::AUTO)
            .await
        {
            Handled::Reply(ctl::Response::Error { code, detail }) => {
                tracing::warn!(%code, %detail, "the default layout was refused")
            }
            Handled::Reply(_) => tracing::info!("layout follows the peers: default applied"),
            Handled::Deferred(_) | Handled::Durable(_) => {}
        }
    }

    /// The peers the live document knows: every member other than this node.
    fn live_peers(&self) -> Vec<NodeId> {
        self.topology.as_ref().map_or_else(Vec::new, |topology| {
            topology
                .nodes
                .iter()
                .map(|node| node.node)
                .filter(|node| *node != self.node_id)
                .collect()
        })
    }

    /// `layout auto`: replace the applied document with the desktop-anchored default.
    ///
    /// The explicit action the owner takes once: a document whose links name monitors one by
    /// one keeps working as it is, and this replaces it with `self right` → `peer left`, both
    /// `display = "auto"`, through the coordinator's CAS — the same path a GUI edit takes, so
    /// it takes a new revision and reaches every member.
    async fn layout_auto(&mut self, source: LayoutSource) -> Handled {
        let peers = self.live_peers();
        let Some(mut layout) = crate::topology::auto_layout(&peers) else {
            return Handled::Reply(ctl::Response::Error {
                code: "BAD_REQUEST".to_owned(),
                detail: "layout auto needs exactly one peer in the workspace".to_owned(),
            });
        };
        layout.displays = self.layout.displays.clone();
        let text = match toml::to_string_pretty(&layout) {
            Ok(text) => text,
            Err(error) => {
                return Handled::Reply(ctl::Response::Error {
                    code: "BAD_REQUEST".to_owned(),
                    detail: format!("cannot render the default layout: {error}"),
                })
            }
        };
        let expected = self.layout_state.applied();
        self.layout_edit_document(text, expected, source).await
    }

    pub fn set_game_guard_source(&mut self, policy: config::game_guard::GameGuardConfig) {
        self.game_guard = policy;
    }

    fn suppress_guarded_edge(&mut self) -> bool {
        if self.edges.remaining_minutes(self.now_ms()) > 0 {
            return true;
        }
        let Some(reason) = self.game_guard.reason(&self.game_guard_signals) else {
            self.game_guard_logged = false;
            return false;
        };
        tracing::debug!(reason, "game guard suppressed edge push");
        if !self.game_guard_logged {
            tracing::info!(reason, "game guard suppressed edge push");
            self.game_guard_logged = true;
        }
        true
    }

    /// Seeds `[appearance]` and the config path `SetAppearance` saves to (the GUI never
    /// writes the file: this core is its single writer, under the config lock).
    pub fn set_appearance_source(
        &mut self,
        path: std::path::PathBuf,
        appearance: config::AppearanceConfig,
    ) {
        self.edgefx.set_enabled(appearance.edge_effects);
        self.appearance = appearance;
        self.appearance_path = Some(path);
    }

    /// The monotonic millisecond clock shared with the FSM.
    fn now_ms(&self) -> u64 {
        self.clock.monotonic_ms()
    }

    /// Losses separated by a long sleep do not count as a crash loop.
    fn wall_ms(&self) -> u64 {
        self.clock.wall_ms()
    }

    /// The agent also releases autonomously. Do not wait for its report before
    /// retiring an old lease: a buffered renewal may already be readable here.
    async fn observe_clock(&mut self) {
        let Some(slept_ms) = self.suspend.observe() else {
            return;
        };
        tracing::info!(
            slept_ms,
            "system resumed; retiring input and checking the local network"
        );
        self.agent.on_resume();
        self.agent_restart_circuit.on_suspend();
        self.feed(fr::Input::Local(fr::LocalInput::SuspendOrLock))
            .await;
        self.feed(fr::Input::Local(fr::LocalInput::Resume)).await;
    }

    /// Keep peer silence separate from time core could not service its own loop.
    /// Carry the next expected wake across turn work as well as the select wait.
    fn observe_loop_wake(&mut self, planned_wake_ms: &mut u64) {
        let now = self.now_ms();
        if let Some(stalled_ms) =
            SuspendDetector::wake_lateness(*planned_wake_ms, now, self.agent.silence_limit_ms() / 2)
        {
            tracing::debug!("core loop stalled {stalled_ms} ms; not blaming the agent");
            self.agent.on_resume();
        }
        // An already-expired service timer is immediate work, not a late wake.
        *planned_wake_ms = self.next_deadline(now).max(now);
    }

    /// Runs until `quit`, a signal, or a fatal link error.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        // Keep the large input-loop poll frame outside this shutdown wrapper's stack frame.
        let result = Box::pin(self.run_inner()).await;
        #[cfg(feature = "audio")]
        if let Some(mut audio) = self.audio.take() {
            audio.shutdown().await;
        }
        result
    }

    async fn run_inner(&mut self) -> anyhow::Result<()> {
        #[cfg(feature = "audio")]
        if self.audio.is_some() {
            self.publish_local_hello().await;
        }
        tracing::info!(
            node = crate::command::node_id_hex(&self.node_id).as_str(),
            owner = self.router.is_owner(),
            "core running"
        );

        let step_log_rate = logging::LogRateLimit::new();
        let now = self.now_ms();
        let mut planned_wake_ms = self.next_deadline(now).max(now);
        let mut next_input_snapshot = now;
        loop {
            self.observe_clock().await;
            self.observe_loop_wake(&mut planned_wake_ms);
            self.service_clock().await;
            self.service_updates().await;
            self.service_pair_requests();
            if self.stopping {
                self.shutdown_agent().await;
                // Drain what the session decided to persist before it stops serving.
                if let Err(error) = self.persistence.shutdown() {
                    tracing::warn!(%error, "the final persistence write failed");
                }
                return Ok(());
            }

            // Service work can itself stall; observe it before replacing its wake plan.
            self.observe_loop_wake(&mut planned_wake_ms);
            let deadline = self.instant_of(planned_wake_ms);
            let attached = self.agent.is_attached();
            // The clipboard runtime owns the sender of `clipboard_events`; with the clipboard
            // off there is no runtime, and the arm must not fire on a closed channel.
            let clipboard_enabled = self.clipboard.is_some();
            #[cfg(feature = "audio")]
            let audio_enabled = self.audio.is_some();
            #[cfg(not(feature = "audio"))]
            let audio_enabled = false;
            #[cfg(feature = "audio")]
            let audio = &mut self.audio;
            let mut gui_request = None;
            let step = {
                tokio::select! {
                    event = self.link_events.recv() => Step::Link(event),
                    frame = self.agent.recv(), if attached => Step::Agent(frame),
                    event = self.clipboard_events.recv(), if clipboard_enabled => Step::Clipboard(event),
                    changed = async {
                        #[cfg(feature = "audio")]
                        if let Some(audio) = audio {
                            return audio.changed().await.is_ok();
                        }
                        std::future::pending::<bool>().await
                    }, if audio_enabled => Step::Audio(changed),
                    client = self.ctl.accept() => Step::Control(client),
                    client = self.gui.accept() => Step::GuiClient(client),
                    request = self.gui_requests.recv() => {
                        gui_request = request;
                        Step::Gui
                    },
                    edit = workspace::saved(&mut self.pending_preference) => Step::PreferenceSaved(edit),
                    event = self.pairing_events.recv() => Step::Pairing(event),
                    resolution = self.pending_resolution_rx.recv() => Step::PendingResolution(resolution),
                    () = tokio::time::sleep_until(deadline) => Step::Tick,
                }
            };
            // Before the step is acted on: a resume re-arms the agent heartbeat, so the
            // liveness decision below cannot blame the agent for the machine's sleep.
            self.observe_clock().await;
            self.observe_loop_wake(&mut planned_wake_ms);
            let step_started = tracing::enabled!(tracing::Level::DEBUG).then(Instant::now);
            let link_backlog = self.link_events.len();
            let input_only = step.is_input_sample();
            let before_focus = self.router.focus();

            match step {
                Step::Link(None) => {
                    tracing::warn!("the link manager stopped");
                    return Ok(());
                }
                Step::Link(Some(event)) => self.on_link_event(event).await,
                Step::Agent(Ok(frame)) => self.on_agent_frame(frame).await?,
                Step::Agent(Err(error)) => {
                    tracing::warn!(%error, "agent channel ended");
                    self.on_agent_lost().await;
                }
                Step::Control(Ok(stream)) => self.on_control(stream).await,
                Step::Control(Err(error)) => {
                    tracing::warn!(%error, "control channel error");
                }
                Step::GuiClient(Ok(stream)) => {
                    // The connection is served by its own task: core answers requests as they
                    // arrive through `gui_requests`, and events reach the window on the same
                    // `seq`-stamped link.
                    self.gui.spawn(stream, self.gui_requests_tx.clone());
                }
                Step::GuiClient(Err(error)) => {
                    tracing::warn!(%error, "GUI channel error");
                }
                Step::Gui => match gui_request {
                    // Complete GUI replies must not enlarge the input loop's debug poll stack.
                    Some(request) => Box::pin(self.on_gui_request(request)).await,
                    None => {
                        // Unreachable while `gui_requests_tx` lives here; if it ever closes, the
                        // loop must not spin on it.
                        tracing::warn!("the GUI request channel stopped");
                    }
                },
                Step::PreferenceSaved(edit) => self.finish_preference(edit).await,
                Step::Pairing(Some(event)) => self.on_pairing_event(event).await,
                Step::Pairing(None) => {
                    tracing::warn!("the pairing channel stopped");
                }
                Step::PendingResolution(Some(resolution)) => {
                    if self.pending_removing == Some((resolution.edit_id, resolution.generation)) {
                        self.pending_removing = None;
                    }
                    if resolution.result.is_ok()
                        && self.pending_generation == resolution.generation
                        && self.layout_state.pending_id() == Some(resolution.edit_id)
                    {
                        self.layout_state.take_pending();
                    }
                    let _ = resolution.reply.send(resolution.result);
                }
                Step::PendingResolution(None) => {
                    tracing::warn!("the pending resolution channel stopped")
                }
                Step::Clipboard(Some(event)) => self.on_clipboard(event).await,
                Step::Clipboard(None) => {
                    // The runtime never closes its channel while core runs; if it did, every
                    // clipboard feature would silently stop, so say so.
                    tracing::warn!("the clipboard channel stopped");
                }
                Step::Audio(changed) => {
                    #[cfg(feature = "audio")]
                    {
                        if !changed {
                            self.audio = None;
                        }
                        if self.audio.is_none() {
                            merge_audio_capabilities(&mut self.local_hello.capabilities, &[]);
                        }
                        self.publish_local_hello().await;
                    }
                    #[cfg(not(feature = "audio"))]
                    let _ = changed;
                }

                Step::Tick => {
                    self.sync_activity().await;
                    self.arm_observation().await;
                    self.clipboard_on_focus().await;
                    self.service_clipboard_follow(false).await;
                    self.expire_pairing_window();
                    let now = self.now_ms();
                    let expired = prune_layout_requests(&mut self.layout_requests, now);
                    if expired > 0 {
                        tracing::debug!(expired, "layout requests whose verdict cannot arrive");
                    }
                }
            }
            // Include slow step processing, not just a late select wake: a buffered
            // agent response cannot be blamed on core's inability to service it.
            self.observe_loop_wake(&mut planned_wake_ms);
            if self.agent.is_attached()
                && (self.agent.child_exited() || self.agent.silence_exceeded())
            {
                tracing::warn!(
                    silence_ms = self.agent.silence_ms(),
                    "the agent stopped answering"
                );
                self.on_agent_lost().await;
            }
            // A stored layout that names displays by a renumbered Windows device name is
            // rewritten once, through the ordinary CAS path, by this node when it coordinates.
            self.sync_display_ids().await;
            // And a workspace with no layout at all gets its one default link, once.
            self.publish_default_layout().await;
            self.service_trial();
            self.service_cues();
            self.service_pointer();
            self.service_edge().await;
            if self.files.busy() {
                self.service_files().await;
            }
            if self.reviews.deadline().is_some() {
                self.reviews.expire(self.now_ms());
            }
            if self.files.clipboard_pending() {
                self.files.expire_clipboard(self.now_ms());
            }
            if self.clipboard_pause.is_some() {
                self.service_clipboard_pause(self.now_ms()).await;
            }
            self.finish_layout_write().await;
            // A high-rate mouse must not rebuild the whole tray/map snapshot per sample.
            // Focus changes and all control turns bypass the presentation cadence.
            if !input_only
                || before_focus != self.router.focus()
                || self.now_ms() >= next_input_snapshot
            {
                self.publish_gui_state().await;
                next_input_snapshot = self.now_ms().saturating_add(32);
            }
            let elapsed = step_started.map_or(Duration::ZERO, |start| start.elapsed());
            if elapsed >= Duration::from_millis(25)
                && tracing::enabled!(tracing::Level::DEBUG)
                && step_log_rate.allow()
            {
                tracing::debug!(
                    elapsed_ms = elapsed.as_millis(),
                    link_backlog,
                    "core step processing slow"
                );
            }
        }
    }

    /// Stops the agent before this core exits, releasing capture and forwarded input.
    /// The GUI connection can close first; GUI/control listeners remain owned until
    /// session teardown after this await. Restarters must wait for process/listener exit.
    pub(crate) async fn shutdown_agent(&mut self) {
        self.stopping = true;
        self.files.disable();
        #[cfg(feature = "audio")]
        if let Some(mut audio) = self.audio.take() {
            audio.shutdown().await;
        }
        self.agent.shutdown().await;
        self.stop_update_worker();
    }

    /// Timers, the IPC heartbeat, and the agent restart backoff.
    async fn service_clock(&mut self) {
        let now = self.now_ms();
        self.service_discovery().await;
        let expired = self
            .clipboard
            .as_mut()
            .map(|clipboard| clipboard.expire_incoming(Instant::now()))
            .unwrap_or_default();
        self.apply_clipboard(expired).await;

        // The circuit closes itself so a machine that slept through a bad minute is
        // retried: a breaker only the user can reset leaves the daemon degraded for ever
        // after one storm. The check is cheap and the loop wakes at least every
        // `IDLE_TICK`, so no deadline of its own is needed.
        if self.agent_restart_circuit.close_if_cooled(self.wall_ms()) {
            tracing::info!(
                cooldown_ms = RESTART_CIRCUIT_COOLDOWN.as_millis() as u64,
                "agent restart circuit closed after the cool-down; retrying the agent"
            );
            self.refusal = None;
            self.agent_degraded_reason.clear();
            self.agent_restart_backoff = RESTART_BACKOFF;
            self.agent_restart_due = Some(Instant::now());
        }

        if let Some(frame) = self.edgefx.due(now) {
            self.send_edgefx(Some(frame)).await;
        }
        for timer in self.timers.due(now) {
            tracing::debug!(?timer, "timer expired");
            self.feed(fr::Input::TimerExpired(timer)).await;
        }
        if self.pending_target.is_some() && matches!(self.router.lease(), fr::LeaseSlot::Idle) {
            self.track_pointer(&[], CaptureMotionDiagnostics::default())
                .await;
        }

        if self.agent.is_attached() {
            // Rule 11: `Ping` every `core_silence_ms / 4`, on its own clock.
            if self.agent.heartbeat_due() {
                self.ping_nonce = self.ping_nonce.wrapping_add(1);
                let ping = Msg::Ping(protocol::ipc::Ping {
                    nonce: self.ping_nonce,
                });
                if let Err(error) = self.agent.send(ping).await {
                    tracing::warn!(%error, "cannot ping the agent");
                    self.on_agent_lost().await;
                } else {
                    self.agent.on_heartbeat();
                }
            }
        } else if let Some(due) = self.agent_restart_due {
            if Instant::now() >= due {
                self.agent_restart_due = None;
                self.restart_agent().await;
            }
        }
    }

    /// When the loop must wake next, in `now_ms` millis.
    fn next_deadline(&self, now_ms: u64) -> u64 {
        let mut deadline = now_ms.saturating_add(IDLE_TICK.as_millis() as u64);
        if let Some(trial) = &self.trial {
            deadline = deadline.min(trial.until);
        }
        if let Some(until) = self.edges.deadline() {
            deadline = deadline.min(until);
        }
        if let Some(until) = self.pointer.deadline() {
            deadline = deadline.min(until);
        }
        if let Some(until) = self.cues.deadline() {
            deadline = deadline.min(until);
        }
        if let Some(hold) = &self.clipboard_follow.hold {
            deadline = deadline.min(hold.deadline);
        }
        if let Some(gui::ClipboardPause::Until(until)) = self.clipboard_pause {
            deadline = deadline.min(until);
        }
        if let Some(due) = self.reviews.deadline() {
            deadline = deadline.min(due);
        }
        if let Some(due) = self.clipboard_follow.copy_deadline() {
            deadline = deadline.min(due);
        }
        if let Some(due) = self.edgefx.due_at() {
            deadline = deadline.min(due.max(now_ms));
        }
        if let Some((_, timer_deadline)) = self.timers.next() {
            deadline = deadline.min(timer_deadline);
        }
        if self.agent.is_attached() {
            // Rule 11's ping period, and the moment rule 6's limit (or the launch
            // timeout of a starting agent) makes the next liveness decision due.
            let heartbeat = now_ms.saturating_add(self.agent.next_heartbeat_in_ms());
            deadline = deadline.min(heartbeat);
            let silence = now_ms.saturating_add(self.agent.next_silence_check_in_ms());
            deadline = deadline.min(silence);
        }
        if let Some(due) = self.agent_restart_due {
            let millis = due.saturating_duration_since(Instant::now()).as_millis() as u64;
            deadline = deadline.min(now_ms.saturating_add(millis));
        }
        deadline
    }

    /// An `Instant` for a `now_ms`-scale deadline.
    fn instant_of(&self, deadline_ms: u64) -> tokio::time::Instant {
        tokio::time::Instant::from_std(self.clock.origin() + Duration::from_millis(deadline_ms))
    }

    /// Feeds the FSM and performs what it decided.
    async fn feed(&mut self, input: fr::Input) {
        #[cfg(feature = "audio")]
        if let Some(audio) = &self.audio {
            match &input {
                fr::Input::Local(fr::LocalInput::SuspendOrLock) => audio.locked(true),
                fr::Input::Local(fr::LocalInput::Resume) => audio.locked(false),
                _ => {}
            }
        }
        let now = self.now_ms();
        let interrupted = matches!(input, fr::Input::Local(fr::LocalInput::SuspendOrLock));
        if interrupted {
            self.disarm_observation();
            self.pending_edge_guard = None;
            self.activity.reset(now);
            self.local_pointer = None;
            self.keyboard.reset();
            self.pointer.interrupt();
            self.discard_clipboard_input();
            self.reviews.clear();
            self.files.interrupt();
            self.interrupt_pairing();
            self.discovery.rescan();
        }
        let previous_source = self.remote_input_lease();
        let preparing_peer =
            self.router.lease().source().and_then(|lease| {
                (lease.state == fr::SourceState::Preparing).then_some(lease.peer)
            });
        let reason = preparing_peer.map(|_| match &input {
            fr::Input::Net {
                message: fr::Message::ProtocolError { code, .. },
                ..
            }
            | fr::Input::Agent(fr::AgentEvent::Error { code, .. }) => format!("{code:?}"),
            _ => "переход не завершён".to_owned(),
        });
        if self.trial.is_some() {
            self.observe_trial_input(&input, now);
        }
        if self.router.lease().receiver().is_none() {
            self.keyboard.entry(&input);
        }
        let phase = self.router.focus();
        let edge = matches!(
            &input,
            fr::Input::Local(fr::LocalInput::SwitchRequest {
                trigger: fr::SwitchTrigger::Edge,
                ..
            })
        );
        match &input {
            fr::Input::Local(fr::LocalInput::Emergency | fr::LocalInput::SuspendOrLock) => {
                self.pending_target = None;
                self.edges.require_retreat();
            }
            fr::Input::Local(fr::LocalInput::SwitchRequest { .. }) => self.edges.cancel(),
            _ => {}
        }
        let outputs = self.router.handle(now, input);
        if phase != self.router.focus() {
            self.workday.transition(edge, self.router.lease());
        }
        let source = self.remote_input_lease();
        if previous_source != source {
            self.shortcuts.enter(source.map(|(node, _)| node));
        }
        if phase != self.router.focus() || !self.router.is_owner() {
            self.edges.cancel();
        }
        if let Some((peer, lease_id)) = previous_source {
            let normal_leave = outputs.iter().any(|output| {
                matches!(
                    output,
                    fr::Output::Send {
                        message: fr::Message::Leave {
                            lease_id: leaving,
                            reason: fr::LeaveReason::ReturnEdge | fr::LeaveReason::Hotkey,
                        },
                        ..
                    } if *leaving == lease_id
                )
            });
            if previous_source != source && !normal_leave {
                // Restoring a transport is not a request to resume input. Only
                // a fresh approach from inside the screen may open a new lease.
                self.pending_target = None;
                self.remote_node = None;
                self.remote_pointer = None;
                self.edges.require_retreat();
                if let Some(handle) = self.manager.handle(&peer).await {
                    handle.abort_input_lease(lease_id);
                }
                self.discard_clipboard_input();
            }
        }
        if let Some(peer) = preparing_peer.filter(|_| !interrupted) {
            if self.router.focus() == fr::FocusState::Remote {
                self.transition_retry.success(&peer);
                self.pending_edge_guard = None;
            } else if self.router.focus() != fr::FocusState::Preparing {
                self.edge_guard = self.pending_edge_guard.take().or(self.edge_guard.take());
                let reason = reason.unwrap_or_default();
                if let Some(delay_ms) = self.transition_retry.fail(peer, now, reason.clone()) {
                    tracing::warn!(%peer, delay_ms, %reason, "transition retry backoff advanced");
                }
            }
        }
        // Boxed: `apply` reaches `feed` again through the agent-loss path.
        Box::pin(self.apply(outputs)).await;
        if phase != self.router.focus() {
            self.keyboard_crossing().await;
        }
        #[cfg(feature = "audio")]
        if let Some(audio) = &self.audio {
            audio.focus(committed_audio_focus(&self.router, self.node_id));
        }
    }

    fn transition_disabled_reason(&self) -> String {
        self.transition_retry
            .active(self.now_ms())
            .map(|(peer, reason)| {
                let name = self
                    .trust
                    .get(peer)
                    .map_or_else(|| peer.to_string(), |record| record.display_name.clone());
                format!("Переход на {name} временно отключён: {reason}")
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Adds the dev-only capture permission only to a source owner's BeginCapture.
    ///
    /// This ownership check is the boundary that makes the flag inert on receivers.
    fn agent_frame(&self, command: &fr::AgentCommand) -> protocol::ipc::agent_frame::Msg {
        let mut frame = routing::agent_command(command, self.clock.host_origin_us());
        if let Msg::BeginCapture(begin) = &mut frame {
            begin.dev_capture_injected = source_owner_may_capture_injected(
                self.dev_capture_injected,
                self.router.is_owner(),
            );
        }
        frame
    }

    async fn send_admitted_agent(&mut self, command: fr::AgentCommand) {
        self.edgefx_for_command(&command).await;
        if matches!(
            command,
            fr::AgentCommand::EndCapture { .. } | fr::AgentCommand::ReleaseSession { .. }
        ) {
            // The capture the observation rode on is being torn down (a source's
            // `EndCapture`, a receiver's `ReleaseSession`); forget it so the next
            // tick can re-arm while input is still ours.
            self.disarm_observation();
        }
        let frame = self.agent_frame(&command);
        if let fr::AgentCommand::Inject {
            lease_id,
            input_batch_seq,
            events,
        } = &command
        {
            self.input_diagnostics.for_lease(*lease_id);
            for event in events {
                self.input_diagnostics.inject.record(event);
            }
            let report = self
                .last_agent_inject_log
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(1));
            if report {
                self.last_agent_inject_log = Some(Instant::now());
                let mut keys = 0;
                let mut pointers = 0;
                let mut buttons = 0;
                let mut scrolls = 0;
                for event in events {
                    match event {
                        InputEvent::Key { .. } => keys += 1,
                        InputEvent::PointerAbsolute(_) | InputEvent::PointerRelative { .. } => {
                            pointers += 1
                        }
                        InputEvent::Button { .. } => buttons += 1,
                        InputEvent::Scroll { .. } => scrolls += 1,
                    }
                }
                tracing::info!(
                    lease_id = ?lease_id,
                    input_batch_seq,
                    events = events.len(),
                    keys,
                    pointers,
                    buttons,
                    scrolls,
                    "core -> agent Inject"
                );
            }
        }
        if let Err(error) = self.agent.send(frame).await {
            tracing::warn!(%error, "cannot reach the agent");
            Box::pin(self.on_agent_lost()).await;
        }
    }

    /// Performs the side effects of one decision batch, in order.
    async fn apply(&mut self, outputs: Vec<fr::Output>) {
        if self.router.is_owner() && self.pending_target.is_none() {
            let target = self.clipboard_destination();
            let now = self.now_ms();
            self.clipboard_follow.routing.enter(target, now);
        }
        for effect in routing::effects(&outputs) {
            match effect {
                Effect::Send { peer, message } => self.send_to(peer, message).await,
                Effect::Broadcast { message } => {
                    for peer in self.manager.members().await {
                        self.send_to(peer, message.clone()).await;
                    }
                }
                Effect::Agent(command) => match self.context.on_command(command) {
                    Ok(Some(command)) => self.send_admitted_agent(command).await,
                    Ok(None) => {}
                    Err(lease_id) => {
                        tracing::warn!("bounded native input queue overflow");
                        Box::pin(self.feed(fr::Input::Agent(fr::AgentEvent::Error {
                            lease_id: Some(lease_id),
                            code: fr::ErrorCode::InjectionFailed,
                        })))
                        .await;
                    }
                },
                Effect::Arm { timer, deadline_ms } => {
                    self.timers.arm(timer, deadline_ms);
                    if timer == fr::Timer::ReceiverLeaseDeadline {
                        if let Some(lease) = self.router.lease().receiver() {
                            self.send_agent_deadline(lease.lease_id, deadline_ms).await;
                        }
                    }
                }
                Effect::Cancel { timer } => {
                    self.timers.cancel(timer);
                }
                Effect::CloseLink { peer, code } => {
                    tracing::warn!(peer = %peer, code = ?code, "closing a link");
                    if let Some(handle) = self.manager.handle(&peer).await {
                        handle.close();
                    }
                }
                Effect::LeaseDiagnostic(snapshot) => {
                    // FSM totals are per lease; socket totals are per connection. Snapshot
                    // before teardown so the final line retains the live transport counters.
                    let transport = self.manager.lease_diagnostics(&snapshot.peer).await;
                    let transport_challenges = if snapshot.final_snapshot {
                        self.manager
                            .lease_challenge_trace(&snapshot.peer, snapshot.lease_id)
                            .await
                    } else {
                        None
                    };
                    self.input_diagnostics.for_lease(snapshot.lease_id);
                    tracing::info!(
                        peer = %snapshot.peer,
                        lease_id = %lease_hex(&snapshot.lease_id),
                        role = ?snapshot.role,
                        ttl_ms = snapshot.ttl_ms,
                        remaining_ms = snapshot.remaining_ms,
                        final_snapshot = snapshot.final_snapshot,
                        fsm = ?snapshot.counters,
                        inbound_ages_ms = ?snapshot.ages,
                        transport_connection = ?transport,
                        fsm_challenges = ?snapshot.challenge_trace,
                        transport_challenges = ?transport_challenges,
                        hook_edges = ?self.input_diagnostics.hook,
                        captured_edges = ?self.input_diagnostics.captured,
                        inject_edges = ?self.input_diagnostics.inject,
                        eis_applied_edges = ?self.input_diagnostics.applied,
                        "lease liveness diagnostics"
                    );
                }
                Effect::Notice(notice) => {
                    if let fr::Notice::RepeatGuardElapsed { lease_id } = notice {
                        // AC-14 and the IPC table of `docs/03-architecture.md`: this is the
                        // translation step, the agent owns the mechanism (software engine off
                        // or the held keys up).
                        self.send_agent_stop_repeat(lease_id).await;
                    }
                    self.log_notice(&notice)
                }
            }
        }
        // Ownership is a persisted counter, not only FSM state: a restart that forgot the
        // pair would claim serial 1 again and look stale to the survivor (`ownership_store`).
        self.persistence.observe_ownership(self.router.ownership());
        if let Some(error) = self.persistence.take_error() {
            tracing::warn!(%error, "cannot persist the ownership pair; the next change will retry");
        }
    }

    /// Arms (or re-arms) the agent's own lease deadline.
    ///
    /// Forward the receiver's original absolute FSM deadline on the fixed host epoch.
    async fn send_agent_deadline(&mut self, lease_id: fr::LeaseId, deadline_ms: u64) {
        let frame = Msg::ArmDeadline(protocol::ipc::ArmDeadline {
            lease_id: lease_id.to_vec(),
            deadline_us: routing::host_deadline_us(deadline_ms, self.clock.host_origin_us()),
        });
        if let Err(error) = self.agent.send(frame).await {
            tracing::warn!(%error, "cannot reach the agent");
            self.on_agent_lost().await;
        }
    }
    async fn query_agent_displays(&mut self) -> bool {
        // GUI GetTopology can arrive while a portal is still opening. AgentReady
        // always queries again; sending now only produces STARTUP_ONLY, not geometry.
        if self.agent.state() != crate::command::AgentState::Ready {
            return true;
        }
        let frame = Msg::QueryDisplays(protocol::ipc::QueryDisplays {});
        match self.agent.send(frame).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "cannot query the agent's displays");
                self.on_agent_lost().await;
                false
            }
        }
    }

    /// `StopRepeat`: the receiver must stop repeating (`repeat_guard_ms` of silence).
    async fn send_agent_stop_repeat(&mut self, lease_id: fr::LeaseId) {
        let frame = Msg::StopRepeat(protocol::ipc::StopRepeat {
            lease_id: lease_id.to_vec(),
        });
        tracing::warn!(
            frame = routing::agent_frame_name(&frame),
            "repeat guard elapsed; telling the agent to stop repeating"
        );
        if let Err(error) = self.agent.send(frame).await {
            tracing::warn!(%error, "cannot reach the agent");
            self.on_agent_lost().await;
        }
    }

    async fn send_to(&mut self, peer: NodeId, message: fr::Message) {
        let name = routing::message_name(&message);
        match self.manager.handle(&peer).await {
            Some(handle) => {
                static LOG_RATE: logging::LogRateLimit = logging::LogRateLimit::new();
                if tracing::enabled!(tracing::Level::DEBUG)
                    && !matches!(
                        message,
                        fr::Message::LeaseChallenge { .. }
                            | fr::Message::LeaseRenew { .. }
                            | fr::Message::LeaseStatus { .. }
                    )
                    && LOG_RATE.allow()
                {
                    tracing::debug!(peer = %peer, message = name, "core -> peer");
                }
                if let Err(error) = handle.send(message).await {
                    tracing::warn!(peer = %peer, message = name, %error, "send failed");
                }
            }
            None => {
                tracing::warn!(peer = %peer, message = name, "no link to the peer");
            }
        }
    }

    /// Advance the handshake only after local persistence, with or without a
    /// connected GUI. Never present an in-flight edit as a rejoin candidate.
    async fn finish_layout_write(&mut self) {
        let Some(fence) = &self.gui_layout_fence else {
            return;
        };
        if !self.persistence.layout_write_finished(fence.target) {
            return;
        }
        self.gui_layout_fence = None;
        let saved = self.persistence.durable_layout();
        if saved != self.layout_state.applied() {
            return;
        }
        self.local_hello.topology_revision = saved.revision;
        self.local_hello.topology_author.clear();
        if let Some(author) = saved.author {
            self.local_hello
                .topology_author
                .extend_from_slice(author.as_bytes());
        }
        self.publish_local_hello().await;
    }

    fn may_share_layout(&self) -> bool {
        let applied = self.layout_state.applied();
        applied.author == Some(self.node_id) && self.persistence.durable_layout() == applied
    }

    /// The document of the applied revision, rebuilt from live manifests when needed.
    ///
    /// The nodes always come from the live document (`docs/05-protocol.md`: a member's
    /// displays are what its agent reports, not what the configuration snapshot says), so a
    /// node whose configuration has no `[[topology.displays]]` rows still publishes a usable
    /// document.
    fn applied_document(&self) -> protocol::wire::Topology {
        let applied = self.layout_state.applied();
        let mut document = match &self.applied_wire {
            Some(document) => document.clone(),
            None => match &self.topology {
                Some(live) => crate::topology::wire_from_live(
                    live,
                    &self.layout,
                    applied.revision,
                    applied.author.unwrap_or(self.node_id),
                    self.node_id,
                ),
                None => crate::topology::wire_document(
                    &self.layout,
                    applied.revision,
                    applied.author.unwrap_or(self.node_id),
                    self.node_id,
                ),
            },
        };
        document.revision = applied.revision;
        if let Some(author) = applied.author {
            document.author_node_id = author.as_bytes().to_vec();
        }
        crate::topology::enrich_physical_sizes(
            &mut document,
            self.node_id,
            &self.local_hello.displays,
            &self.peer_displays,
        );
        document
    }

    /// One layout-document message from a peer (KVM-072).
    ///
    /// `docs/03-architecture.md`, «Владение вводом и координатор»: the document is published
    /// only by the coordinator and accepted only from its author; a member asks for it with
    /// `TopologyRequest` or sends a whole-document `LayoutEdit`, which only the coordinator
    /// applies.
    async fn on_layout(&mut self, from: NodeId, message: transport::convert::LayoutMessage) {
        use transport::convert::LayoutMessage;
        let Some(connection_id) = self.layout_connections.get(&from).copied() else {
            tracing::warn!(peer = %from, "ignoring layout message without an established connection");
            return;
        };
        let source = LayoutSource::remote(from, connection_id);
        if !self
            .trust
            .get(&from)
            .is_some_and(|record| record.is_active())
        {
            return;
        }

        match message {
            LayoutMessage::DisplaysChanged { revision, displays } => {
                if crate::topology::is_forgotten(&self.layout, &from) {
                    return;
                }
                if !display_report_supersedes(self.peer_displays.get(&from), revision, &displays) {
                    return;
                }
                tracing::info!(
                    peer = %from,
                    displays = displays.len(),
                    revision,
                    "peer display report"
                );
                if displays.is_empty() && !self.peer_displays.contains_key(&from) {
                    return;
                }
                self.peer_displays.insert(from, (revision, displays));
                if self.remote_seed_lease.is_some_and(|(peer, _)| peer == from) {
                    self.remote_seed_lease = None;
                }
                self.rebuild_topology();
            }
            LayoutMessage::Topology(document) => {
                let Some(pair) = crate::topology::wire_pair(&document) else {
                    tracing::warn!(peer = %from, "topology without a readable author id");
                    return;
                };
                let parsed = crate::topology::config_from_wire(&document, self.node_id);
                let validation = crate::topology::validate_wire(&document)
                    .and_then(|()| parsed.as_ref().map(|_| ()).map_err(Clone::clone));
                let previous = self.layout_state.applied();
                let outcome = self
                    .layout_state
                    .accept_topology(from, pair, || validation.clone());
                tracing::info!(
                    peer = %from,
                    revision = pair.revision,
                    outcome = ?outcome,
                    "topology received"
                );
                match outcome {
                    crate::layout::TopologyOutcome::Applied(pair) => {
                        self.layout_editing_disabled = None;
                        self.last_layout_error = None;
                        let layout = parsed.expect("accepted topology was converted");
                        self.install_applied_layout(layout, pair, source, previous)
                            .await;
                        after_layout_ack(
                            Arc::clone(&self.manager),
                            self.persistence.wait_layout(&self.layout_state),
                            from,
                            pair.revision,
                        );
                        if self.router.ownership().is_owner() {
                            // The coordinator takes the winning revision and republishes it
                            // under itself as `max_seen + 1`, keeping its own edit aside.
                            self.republish_layout().await;
                        }
                    }
                    crate::layout::TopologyOutcome::NotNewer(current) => {
                        after_layout_ack(
                            Arc::clone(&self.manager),
                            self.persistence.wait_layout(&self.layout_state),
                            from,
                            current.revision,
                        );
                    }
                    crate::layout::TopologyOutcome::Invalid(detail) => {
                        self.send_layout_error(
                            from,
                            protocol::wire::ErrorCode::InvalidTopology,
                            &detail,
                            0,
                            0,
                        )
                        .await;
                    }
                    crate::layout::TopologyOutcome::NotAuthor => {
                        tracing::warn!(peer = %from, "a topology was relayed by someone who is not its author");
                    }
                }
            }
            LayoutMessage::LayoutEdit(edit) => {
                let base = match <[u8; 32]>::try_from(edit.expected_author.as_slice()) {
                    Ok(bytes) => {
                        crate::layout::Pair::new(edit.expected_revision, NodeId::new(bytes))
                    }
                    Err(_) => crate::layout::Pair::NONE,
                };
                let applied = self.layout_state.applied();
                if !self.router.ownership().is_owner() || self.layout_editing_disabled.is_some() {
                    tracing::warn!(
                        peer = %from,
                        expected_revision = base.revision,
                        expected_author = ?base.author.map(|id| identity::fingerprint(&id)),
                        applied_revision = applied.revision,
                        applied_author = ?applied.author.map(|id| identity::fingerprint(&id)),
                        owner = ?self.router.ownership().owner(),
                        "layout edit refused"
                    );
                    self.send_layout_error(
                        from,
                        protocol::wire::ErrorCode::NoCoordinator,
                        "this node cannot accept layout edits yet",
                        edit.request_nonce,
                        0,
                    )
                    .await;
                    return;
                }
                let editor = NodeId::new(
                    edit.author_node_id
                        .clone()
                        .try_into()
                        .unwrap_or(*from.as_bytes()),
                );
                let layout_toml = String::from_utf8_lossy(&edit.layout_toml).into_owned();
                let checker = self.layout_checker();
                let mut candidate = None;
                let previous = self.layout_state.applied();
                let outcome = self.layout_state.apply_edit(
                    &crate::layout::Edit {
                        expected: base,
                        editor,
                        layout_toml: layout_toml.clone(),
                    },
                    self.node_id,
                    true,
                    |text| {
                        candidate = Some(checker(text)?);
                        Ok(())
                    },
                );
                match outcome {
                    crate::layout::EditOutcome::Applied(pair) => {
                        self.layout_editing_disabled = None;
                        self.last_layout_error = None;
                        let layout = candidate.expect("applied layout was parsed");
                        let document = self
                            .install_applied_layout(layout, pair, source, previous)
                            .await;
                        let completion = self.persistence.wait_layout(&self.layout_state);
                        let _ = after_layout_publication(
                            Arc::clone(&self.manager),
                            completion,
                            None,
                            self.persistence.layout_is_current(&self.layout_state),
                            document,
                            Some((from, edit.request_nonce)),
                            ctl::Response::Status(format!("applied revision={}", pair.revision)),
                        );
                    }
                    crate::layout::EditOutcome::Conflict(current) => {
                        tracing::warn!(
                            peer = %from,
                            expected_revision = base.revision,
                            expected_author = ?base.author.map(|id| identity::fingerprint(&id)),
                            applied_revision = current.revision,
                            applied_author = ?current.author.map(|id| identity::fingerprint(&id)),
                            "layout edit refused"
                        );
                        self.send_layout_error(
                            from,
                            protocol::wire::ErrorCode::LayoutConflict,
                            &format!("expected revision {} is applied", current.revision),
                            edit.request_nonce,
                            current.revision,
                        )
                        .await;
                    }
                    crate::layout::EditOutcome::Invalid(detail) => {
                        self.send_layout_error(
                            from,
                            protocol::wire::ErrorCode::InvalidTopology,
                            &detail,
                            edit.request_nonce,
                            0,
                        )
                        .await;
                    }
                    crate::layout::EditOutcome::NotCoordinator => {
                        self.send_layout_error(
                            from,
                            protocol::wire::ErrorCode::NoCoordinator,
                            "this node is not the coordinator",
                            edit.request_nonce,
                            0,
                        )
                        .await;
                    }
                }
            }
            LayoutMessage::TopologyRequest => {
                // «Принимается она только от своего автора»: only the author answers, and here
                // that is this node when it published what is applied.
                if !self.may_share_layout() {
                    tracing::info!(peer = %from, "no durable layout authored here to send");
                    return;
                }
                let document = self.applied_document();
                self.send_layout_to(from, transport::convert::LayoutMessage::Topology(document))
                    .await;
            }
            LayoutMessage::Error {
                code,
                request_nonce,
                layout_revision,
            } => {
                let expected = self
                    .layout_requests
                    .get(&request_nonce)
                    .map(|request| request.expected);
                let applied = self.layout_state.applied();
                let detail = refusal_detail(code, layout_revision);
                self.last_layout_error = Some((code.as_str_name().to_owned(), detail.clone()));
                tracing::warn!(
                    peer = %from,
                    code = code.as_str_name(),
                    expected_revision = ?expected.map(|pair| pair.revision),
                    expected_author = ?expected
                        .and_then(|pair| pair.author)
                        .map(|id| identity::fingerprint(&id)),
                    local_applied_revision = applied.revision,
                    local_applied_author = ?applied.author.map(|id| identity::fingerprint(&id)),
                    coordinator_applied_revision = layout_revision,
                    detail,
                    "layout edit refused"
                );
                self.deliver_layout_verdict(
                    request_nonce,
                    false,
                    ctl::Response::Error {
                        code: layout_refusal_code(code),
                        detail,
                    },
                );
            }
            LayoutMessage::TopologyApplied {
                revision,
                request_nonce,
            } => {
                tracing::info!(peer = %from, revision, "the peer applied the layout revision");
                // With an id this is the coordinator's verdict on an edit of ours; without one
                // it is a member confirming a document it was sent, which nobody here waits
                // for (`deliver_layout_verdict` ignores 0).
                self.deliver_layout_verdict(
                    request_nonce,
                    true,
                    ctl::Response::Status(format!("applied revision={revision}")),
                );
            }
            LayoutMessage::ActiveLayout(layout) => {
                // Legacy observations can label only their own active receiver.
                // Never use this unscoped label to change a local keyboard.
                if self.router.is_owner()
                    && self
                        .remote_input_lease()
                        .is_some_and(|(peer, _)| peer == from)
                    && (1..=64).contains(&layout.layout_id.len())
                    && layout
                        .layout_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_().".contains(&b))
                {
                    self.active_layout = layout.layout_id;
                }
            }
        }
    }

    /// Makes the accepted document the configuration source for routing, GUI, and persistence.
    async fn install_applied_layout(
        &mut self,
        mut layout: config::TopologyConfig,
        pair: crate::layout::Pair,
        source: LayoutSource,
        previous: crate::layout::Pair,
    ) -> protocol::wire::Topology {
        let max_seen = self.layout_state.max_seen();
        if self
            .gui_layout_fence
            .as_ref()
            .is_none_or(|fence| self.persistence.layout_write_finished(fence.target))
        {
            let document = self.gui_topology_doc_for(previous).await;
            self.gui_layout_fence = Some(GuiLayoutFence {
                pair: previous,
                document,
                target: pair,
            });
        } else if let Some(fence) = &mut self.gui_layout_fence {
            fence.target = pair;
        }
        let author = pair.author.unwrap_or(self.node_id);
        layout.revision = pair.revision;
        layout.author = identity::fingerprint(&author);
        layout.max_seen_revision = max_seen.revision;
        layout.max_seen_author = max_seen
            .author
            .map_or_else(String::new, |id| identity::fingerprint(&id));
        self.layout = layout;
        self.persistence
            .observe_layout(&self.layout_state, &self.layout);
        if let Some(error) = self.persistence.take_error() {
            tracing::warn!(%error, "cannot persist the layout revision; the next change will retry");
        }
        self.router.set_topology_revision(pair.revision);
        self.rebuild_topology();

        let mut document = match &self.topology {
            Some(live) => crate::topology::wire_from_live(
                live,
                &self.layout,
                pair.revision,
                author,
                self.node_id,
            ),
            None => {
                crate::topology::wire_document(&self.layout, pair.revision, author, self.node_id)
            }
        };
        crate::topology::enrich_physical_sizes(
            &mut document,
            self.node_id,
            &self.local_hello.displays,
            &self.peer_displays,
        );
        self.applied_wire = Some(document.clone());
        tracing::info!(
            source = source.source,
            connection_id = ?source.connection_id.map(u128::from_be_bytes),
            peer = ?source.peer,
            revision = pair.revision,
            author = %author,
            "layout applied by the coordinator"
        );
        document
    }

    /// Republishes a document the coordinator has just adopted as `max_seen + 1` under itself.
    ///
    /// A divergent local edit stays pending: it was based on the revision this document
    /// supersedes, so applying it would silently revert the other side's work.
    async fn republish_layout(&mut self) {
        if self.layout_state.pending().is_some() {
            tracing::warn!(
                "a pending layout edit stays aside while the winning revision is republished"
            );
        }
        let previous = self.layout_state.applied();
        let published = self.layout_state.republish(self.node_id);
        let layout = self.layout.clone();
        let wire = self
            .install_applied_layout(layout, published, LayoutSource::AUTO, previous)
            .await;
        tracing::info!(
            source = "auto",
            connection_id = tracing::field::Empty,
            revision = published.revision,
            "republishing the winning layout"
        );
        let _ = after_layout_publication(
            Arc::clone(&self.manager),
            self.persistence.wait_layout(&self.layout_state),
            None,
            self.persistence.layout_is_current(&self.layout_state),
            wire,
            None,
            ctl::Response::Status(format!("applied revision={}", published.revision)),
        );
    }

    /// One layout message to one peer; `false` when there is no usable link.
    ///
    /// The answer is what tells a follower that the coordinator is unreachable: a partition
    /// looks exactly like a send that never lands, and that is when an edit is kept as
    /// pending instead of being lost.
    async fn send_layout_to(
        &mut self,
        peer: NodeId,
        message: transport::convert::LayoutMessage,
    ) -> bool {
        match self.manager.handle(&peer).await {
            Some(handle) => match handle.send_layout(message).await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(peer = %peer, %error, "cannot send a layout message");
                    false
                }
            },
            None => {
                tracing::warn!(peer = %peer, "no link for a layout message");
                false
            }
        }
    }

    /// One layout refusal to a peer: a `ProtocolError` with the code the contract names.
    ///
    /// It travels on the layout arm (`LayoutMessage::Error`), so the editor sees
    /// `LAYOUT_CONFLICT` / `INVALID_TOPOLOGY` / `NO_COORDINATOR` rather than a generic
    /// protocol error, and the focus mirror stays what it is.
    async fn send_layout_error(
        &mut self,
        peer: NodeId,
        code: protocol::wire::ErrorCode,
        detail: &str,
        request_nonce: u64,
        layout_revision: u64,
    ) {
        tracing::warn!(peer = %peer, code = code.as_str_name(), detail, "layout refused for a peer");
        // «The last refusal this node saw *or sent*»: a refusal this node emits is as much a
        // fact about the document as one it received, and `layout show` reports it either way.
        self.last_layout_error = Some((code.as_str_name().to_owned(), detail.to_owned()));
        self.send_layout_to(
            peer,
            transport::convert::LayoutMessage::Error {
                code,
                request_nonce,
                layout_revision,
            },
        )
        .await;
    }

    /// Registers one layout request and returns its id together with where its verdict goes.
    ///
    /// The id is what the coordinator echoes, so two concurrent requests cannot take each
    /// other's verdict. Requests whose connection already gave up are dropped first: their
    /// verdict has nobody to tell.
    fn hold_layout_request(
        &mut self,
        layout_toml: String,
        expected: crate::layout::Pair,
    ) -> (u64, oneshot::Receiver<ctl::Response>) {
        let now = self.now_ms();
        prune_layout_requests(&mut self.layout_requests, now);
        // `.max(1)` keeps 0 out of the wire: it means «this frame is not a request».
        self.next_layout_nonce = self.next_layout_nonce.wrapping_add(1).max(1);
        let nonce = self.next_layout_nonce;
        let (verdict, receiver) = oneshot::channel();
        self.layout_requests.insert(
            nonce,
            LayoutRequest {
                layout_toml,
                pending_generation: self.pending_generation,
                expected,
                verdict,
                at_ms: self.now_ms(),
            },
        );
        (nonce, receiver)
    }

    /// Puts an edit in the pending slot, and the same document in `layout.pending.toml`.
    ///
    /// The slot and sidecar become the same fact once the returned completion succeeds.
    /// Callers must defer any reply promising a saved edit until then.
    ///
    /// `base` is the pair the editor wrote the document against (audit F1): the slot keeps it
    /// for the later `layout apply`, which re-sends the edit through the coordinator's CAS.
    fn hold_layout_pending(
        &mut self,
        base: crate::layout::Pair,
        layout_toml: &str,
    ) -> oneshot::Receiver<Completion> {
        self.pending_generation = self.pending_generation.wrapping_add(1);
        self.layout_state.hold_pending(base, layout_toml.to_owned());
        self.persistence.write_pending(base, layout_toml)
    }

    /// Removes the sidecar first; the loop clears the same in-memory edit on success.
    fn release_layout_pending(&mut self) -> Option<oneshot::Receiver<Completion>> {
        let edit_id = self.layout_state.pending_id()?;
        if self.pending_removing == Some((edit_id, self.pending_generation)) {
            return None;
        }
        self.pending_removing = Some((edit_id, self.pending_generation));
        let completion = self.persistence.clear_pending();
        Some(self.resolve_pending(edit_id, completion))
    }

    fn resolve_pending(
        &self,
        edit_id: [u8; 16],
        completion: oneshot::Receiver<Completion>,
    ) -> oneshot::Receiver<Completion> {
        let (reply, receiver) = oneshot::channel();
        let sender = self.pending_resolution_tx.clone();
        let generation = self.pending_generation;
        tokio::spawn(async move {
            let result = completion.await.unwrap_or_else(|_| {
                Err(CompletionError::Io(
                    "the persistence worker stopped".to_owned(),
                ))
            });
            let _ = sender
                .send(PendingResolution {
                    edit_id,
                    generation,
                    result,
                    reply,
                })
                .await;
        });
        receiver
    }

    /// Hands the coordinator's verdict to the connection that asked, if it is still there.
    ///
    /// `applied` is the verdict's own kind, reported by the coordinator: an *applied* verdict
    /// releases the pending slot, and only when the slot still holds the document that was
    /// applied — a newer edit that arrived while this one was in flight is not thrown away. A
    /// refusal keeps the edit (in the slot and in `layout.pending.toml`), which is what
    /// ADR-013's «перезагрузить и применить своё» needs.
    fn deliver_layout_verdict(
        &mut self,
        request_nonce: u64,
        applied: bool,
        verdict: ctl::Response,
    ) {
        if request_nonce == 0 {
            return;
        }
        let Some(request) = self.layout_requests.remove(&request_nonce) else {
            tracing::debug!(
                request_nonce,
                "a layout verdict for a request nobody waits for"
            );
            return;
        };
        if applied
            && self.pending_generation == request.pending_generation
            && self.layout_state.pending() == Some(request.layout_toml.as_str())
        {
            if let Some(completion) = self.release_layout_pending() {
                tokio::spawn(async move {
                    let response = pending_response(completion, verdict).await;
                    let _ = request.verdict.send(response);
                });
            } else {
                let _ = request.verdict.send(ctl::Response::Error {
                    code: "PENDING_WRITE_FAILED".to_owned(),
                    detail: "the pending edit is already being removed".to_owned(),
                });
            }
            return;
        }
        if request.verdict.send(verdict).is_err() {
            tracing::debug!(
                request_nonce,
                "the layout requester is gone; the verdict is dropped"
            );
        }
    }

    /// `layout apply`: hand the pending edit to the coordinator's CAS.
    ///
    /// On the coordinator the verdict is immediate. A follower sends the edit with the base it
    /// names and answers with the coordinator's verdict, which is why the reply is a
    /// [`Handled`]: this node is not the one that decides.
    async fn layout_apply(&mut self, source: LayoutSource) -> Handled {
        let (base_pair, layout_toml) = match self.layout_state.pending() {
            Some(toml) => (
                self.layout_state
                    .pending_base()
                    .unwrap_or(self.layout_state.applied()),
                toml.to_owned(),
            ),
            None => {
                return Handled::Reply(ctl::Response::Error {
                    code: "BAD_REQUEST".to_owned(),
                    detail: "no pending layout edit".to_owned(),
                })
            }
        };
        if !self.router.ownership().is_owner() {
            // The pending edit belongs to the coordinator's CAS: a follower forwards it with
            // the base the slot keeps and answers with the verdict that comes back. The slot
            // is released by that verdict, not by the send, so a refusal or a lost answer
            // leaves the edit to reload (ADR-013).
            let applied = self.layout_state.applied();
            let Some(owner) = self.router.ownership().owner().copied() else {
                tracing::warn!(
                    expected_revision = base_pair.revision,
                    expected_author = ?base_pair.author.map(|id| identity::fingerprint(&id)),
                    applied_revision = applied.revision,
                    applied_author = ?applied.author.map(|id| identity::fingerprint(&id)),
                    "layout edit refused"
                );
                return Handled::Reply(ctl::Response::Error {
                    code: "NO_COORDINATOR".to_owned(),
                    detail: "no owner is known; the pending edit waits".to_owned(),
                });
            };
            tracing::info!(
                owner = %owner,
                expected_revision = base_pair.revision,
                expected_author = ?base_pair.author.map(|id| identity::fingerprint(&id)),
                applied_revision = applied.revision,
                applied_author = ?applied.author.map(|id| identity::fingerprint(&id)),
                "forwarding layout edit to coordinator"
            );
            let (nonce, verdict) = self.hold_layout_request(layout_toml.clone(), base_pair);
            // The base is the pair the edit was *written against*, never the pair this node
            // has applied now: a pending edit waits across a partition while the document
            // moves, and sending `applied` would turn the coordinator's CAS into a no-op that
            // always succeeds — silently reverting the side that won the rejoin (ADR-013).
            let message =
                transport::convert::LayoutMessage::LayoutEdit(protocol::wire::LayoutEdit {
                    expected_revision: base_pair.revision,
                    expected_author: base_pair
                        .author
                        .map_or_else(Vec::new, |id| id.as_bytes().to_vec()),
                    author_node_id: self.node_id.as_bytes().to_vec(),
                    layout_toml: layout_toml.clone().into_bytes(),
                    request_nonce: nonce,
                });
            if !self.send_layout_to(owner, message).await {
                // Nothing was asked, so nobody will answer; the pending edit stays where it is.
                self.layout_requests.remove(&nonce);
                return Handled::Reply(ctl::Response::Error {
                    code: "NO_COORDINATOR".to_owned(),
                    detail: "the coordinator is unreachable; the pending edit waits".to_owned(),
                });
            }
            return Handled::Deferred(verdict);
        }
        let edit = crate::layout::Edit {
            expected: base_pair,
            editor: self.node_id,
            layout_toml,
        };
        let checker = self.layout_checker();
        let mut candidate = None;
        let previous = self.layout_state.applied();
        let outcome = self
            .layout_state
            .apply_edit(&edit, self.node_id, true, |text| {
                candidate = Some(checker(text)?);
                Ok(())
            });
        if let crate::layout::EditOutcome::Applied(pair) = outcome {
            let layout = candidate.expect("applied pending layout was parsed");
            let document = self
                .install_applied_layout(layout, pair, source, previous)
                .await;
            let layout_completion = self.persistence.wait_layout(&self.layout_state);
            let edit_id = self
                .layout_state
                .pending_id()
                .expect("the applied edit was pending");
            self.pending_removing = Some((edit_id, self.pending_generation));
            let completion = self.persistence.clear_applied_pending(&self.layout_state);
            let completion = self.resolve_pending(edit_id, completion);
            return after_layout_publication(
                Arc::clone(&self.manager),
                layout_completion,
                Some(completion),
                self.persistence.layout_is_current(&self.layout_state),
                document,
                None,
                ctl::Response::Status(format!("applied revision={}", pair.revision)),
            );
        }
        Handled::Reply(match outcome {
            crate::layout::EditOutcome::Applied(_) => unreachable!(),
            crate::layout::EditOutcome::Conflict(current) => {
                tracing::warn!(
                    expected_revision = edit.expected.revision,
                    expected_author = ?edit.expected.author.map(|id| identity::fingerprint(&id)),
                    applied_revision = current.revision,
                    applied_author = ?current.author.map(|id| identity::fingerprint(&id)),
                    "layout edit refused"
                );
                let detail = format!(
                    "the pending edit is based on revision {} but {} is applied",
                    edit.expected.revision, current.revision
                );
                self.last_layout_error =
                    Some(("ERROR_CODE_LAYOUT_CONFLICT".to_owned(), detail.clone()));
                ctl::Response::Error {
                    code: "LAYOUT_CONFLICT".to_owned(),
                    detail,
                }
            }
            crate::layout::EditOutcome::Invalid(detail) => {
                self.last_layout_error =
                    Some(("ERROR_CODE_INVALID_TOPOLOGY".to_owned(), detail.clone()));
                ctl::Response::Error {
                    code: "INVALID_TOPOLOGY".to_owned(),
                    detail,
                }
            }
            crate::layout::EditOutcome::NotCoordinator => ctl::Response::Error {
                code: "NO_COORDINATOR".to_owned(),
                detail: "this node is not the owner".to_owned(),
            },
        })
    }

    /// `layout show`: the pair, the floor, whether an edit is waiting, and the last refusal.
    fn layout_line(&self) -> String {
        let hex = |pair: crate::layout::Pair| {
            pair.author
                .map_or_else(|| "-".to_owned(), |id| identity::fingerprint(&id))
        };
        let applied = self.layout_state.applied();
        let floor = self.layout_state.max_seen();
        let mut line = format!(
            "revision={} author={} max_seen={} max_seen_author={} pending={}",
            applied.revision,
            hex(applied),
            floor.revision,
            hex(floor),
            if self.layout_state.pending().is_some() {
                "yes"
            } else {
                "no"
            },
        );
        // The refusal is appended only when there is one, exactly as `status` does with its
        // `refusal=`: it is what the GUI shows after `LAYOUT_CONFLICT` («layout изменён на
        // другом узле»), and it stays until a revision moves.
        if let Some((code, _detail)) = &self.last_layout_error {
            line.push_str(&format!(" last_error={code}"));
        }
        line
    }

    /// `layout edit <file>`: the whole-document CAS of KVM-072.
    ///
    /// Only the coordinator applies (`docs/03-architecture.md`: «Layout правит любой узел, но
    /// применяет только координатор через CAS по `(revision, author)`»), and the base is the
    /// revision this node has applied — which is why the answer names the current one on a
    /// conflict instead of guessing what the caller meant. A follower's answer is the
    /// coordinator's own verdict: `OK applied revision=N` and `ERR LAYOUT_CONFLICT …` mean the
    /// same thing on both sides of the link.
    async fn layout_edit(&mut self, path: &str, source: LayoutSource) -> Handled {
        let document_text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                return Handled::Reply(ctl::Response::Error {
                    code: "BAD_REQUEST".to_owned(),
                    detail: format!("cannot read {path}: {error}"),
                })
            }
        };
        let applied = self.layout_state.applied();
        self.layout_edit_document(document_text, applied, source)
            .await
    }

    /// The whole-document CAS itself, for both front-ends.
    ///
    /// `expected` is the pair the editor wrote its document against: the applied revision for
    /// `layout edit <file>` (which is where the file came from), and the pair the GUI names in
    /// `UpdateTopology` — a document it may have loaded a revision ago. Whichever it is, it is
    /// what the coordinator's CAS compares, so a stale base is refused `LAYOUT_CONFLICT`
    /// instead of silently reverting the winning side (ADR-013).
    async fn layout_edit_document(
        &mut self,
        document_text: String,
        expected: crate::layout::Pair,
        source: LayoutSource,
    ) -> Handled {
        let is_coordinator = self.router.ownership().is_owner();
        if let Some(reason) = self.layout_editing_disabled.clone() {
            let completion = self.hold_layout_pending(expected, &document_text);
            return after_pending(
                completion,
                ctl::Response::Error {
                    code: "NO_COORDINATOR".to_owned(),
                    detail: format!("{reason}; the edit is kept as pending"),
                },
            );
        }
        if !is_coordinator {
            let document_text = match parse_layout_toml(&document_text).and_then(|mut layout| {
                crate::topology::qualify_self(&mut layout, self.node_id);
                toml::to_string_pretty(&layout).map_err(|error| error.to_string())
            }) {
                Ok(text) => text,
                Err(detail) => {
                    return Handled::Reply(ctl::Response::Error {
                        code: "INVALID_TOPOLOGY".to_owned(),
                        detail,
                    })
                }
            };
            // A follower sends the edit to the coordinator and answers with the verdict that
            // comes back; only a partition keeps it pending (`docs/05-protocol.md`).
            let applied = self.layout_state.applied();
            let Some(owner) = self.router.ownership().owner().copied() else {
                let completion = self.hold_layout_pending(expected, &document_text);
                tracing::warn!(
                    expected_revision = expected.revision,
                    expected_author = ?expected.author.map(|id| identity::fingerprint(&id)),
                    applied_revision = applied.revision,
                    applied_author = ?applied.author.map(|id| identity::fingerprint(&id)),
                    "layout edit refused"
                );
                return after_pending(
                    completion,
                    ctl::Response::Error {
                        code: "NO_COORDINATOR".to_owned(),
                        detail: "no owner is known; the edit is kept as pending".to_owned(),
                    },
                );
            };
            // The edit occupies the pending slot until the verdict says it was applied, so a
            // refusal or a lost answer leaves the edit — slot and file — for the user's reload.
            let completion = self.hold_layout_pending(expected, &document_text);
            tracing::info!(
                owner = %owner,
                expected_revision = expected.revision,
                expected_author = ?expected.author.map(|id| identity::fingerprint(&id)),
                applied_revision = applied.revision,
                applied_author = ?applied.author.map(|id| identity::fingerprint(&id)),
                "forwarding layout edit to coordinator"
            );
            let (nonce, verdict) = self.hold_layout_request(document_text.clone(), expected);
            let message =
                transport::convert::LayoutMessage::LayoutEdit(protocol::wire::LayoutEdit {
                    expected_revision: expected.revision,
                    expected_author: expected
                        .author
                        .map_or_else(Vec::new, |id| id.as_bytes().to_vec()),
                    author_node_id: self.node_id.as_bytes().to_vec(),
                    layout_toml: document_text.clone().into_bytes(),
                    request_nonce: nonce,
                });
            return after_pending_forward(
                Arc::clone(&self.manager),
                owner,
                message,
                completion,
                verdict,
            );
        }
        let edit = crate::layout::Edit {
            expected,
            editor: self.node_id,
            layout_toml: document_text,
        };
        let checker = self.layout_checker();
        let mut candidate = None;
        let previous = self.layout_state.applied();
        let outcome = self
            .layout_state
            .apply_edit(&edit, self.node_id, is_coordinator, |text| {
                candidate = Some(checker(text)?);
                Ok(())
            });
        if let crate::layout::EditOutcome::Applied(pair) = outcome {
            let layout = candidate.expect("applied layout was parsed");
            let document = self
                .install_applied_layout(layout, pair, source, previous)
                .await;
            let completion = self.persistence.wait_layout(&self.layout_state);
            return after_layout_publication(
                Arc::clone(&self.manager),
                completion,
                None,
                self.persistence.layout_is_current(&self.layout_state),
                document,
                None,
                ctl::Response::Status(format!("applied revision={}", pair.revision)),
            );
        }
        Handled::Reply(match outcome {
            crate::layout::EditOutcome::Applied(_) => unreachable!(),
            crate::layout::EditOutcome::Conflict(current) => {
                tracing::warn!(
                    expected_revision = edit.expected.revision,
                    expected_author = ?edit.expected.author.map(|id| identity::fingerprint(&id)),
                    applied_revision = current.revision,
                    applied_author = ?current.author.map(|id| identity::fingerprint(&id)),
                    "layout edit refused"
                );
                let detail = format!(
                    "the edit is based on revision {} but {} is applied",
                    edit.expected.revision, current.revision
                );
                self.last_layout_error =
                    Some(("ERROR_CODE_LAYOUT_CONFLICT".to_owned(), detail.clone()));
                ctl::Response::Error {
                    code: "LAYOUT_CONFLICT".to_owned(),
                    detail,
                }
            }
            crate::layout::EditOutcome::Invalid(detail) => {
                self.last_layout_error =
                    Some(("ERROR_CODE_INVALID_TOPOLOGY".to_owned(), detail.clone()));
                ctl::Response::Error {
                    code: "INVALID_TOPOLOGY".to_owned(),
                    detail,
                }
            }
            crate::layout::EditOutcome::NotCoordinator => ctl::Response::Error {
                code: "NO_COORDINATOR".to_owned(),
                detail: "this node is not the owner".to_owned(),
            },
        })
    }

    /// One line per FSM transition, and the reason when something was refused.
    fn log_notice(&mut self, notice: &fr::Notice) {
        match notice {
            fr::Notice::Focus(state) => tracing::info!(focus = state.as_str(), "focus"),
            fr::Notice::Ownership(state) => {
                tracing::info!(ownership = state.as_str(), "ownership")
            }
            fr::Notice::SwitchRefused { trigger, reason } => {
                self.refusal = Some(reason.as_str().to_owned());
                tracing::warn!(?trigger, reason = reason.as_str(), "switch refused")
            }
            fr::Notice::Rejected { peer, code } => {
                if self
                    .transition_retry
                    .active(self.now_ms())
                    .any(|(failed_peer, _)| {
                        failed_peer == peer
                            || (*peer == self.node_id && *code == fr::ErrorCode::CaptureFailed)
                    })
                {
                    tracing::debug!(peer = %peer, ?code, "peer refused during transition backoff");
                } else {
                    tracing::warn!(peer = %peer, ?code, "peer refused");
                }
            }
            fr::Notice::LeaseMismatch {
                peer,
                received,
                expected,
            } => tracing::warn!(
                peer = %peer,
                received = %lease_hex(received),
                expected = %expected.as_ref().map_or_else(|| "none".to_owned(), lease_hex),
                "lease mismatch"
            ),
            other => tracing::info!(notice = ?other, "notice"),
        }
    }

    async fn on_link_event(&mut self, event: LinkEvent) {
        match event {
            // `pair/1` on the link listener: the listener admitted the dialer through the
            // pairing gate, and the ceremony itself runs in a task of its own so a peer that
            // never answers cannot stall this loop.
            LinkEvent::PairingRequest(connection) => self.receive_pair_request(*connection),
            LinkEvent::Pairing(connection) => {
                tracing::info!(
                    peer = %connection.address,
                    "pairing: an accepted dialer enters the window"
                );
                self.spawn_pair_accept(*connection);
            }
            LinkEvent::Up {
                peer,
                generation,
                hello,
                connection_id,
                version,
                remote,
            } => {
                #[cfg(feature = "audio")]
                if let Some(audio) = &self.audio {
                    audio.link_up(
                        peer,
                        generation,
                        connection_id,
                        &hello,
                        remote,
                        self.trust.is_trusted(&peer),
                    );
                }
                if !self.trust.is_trusted(&peer) {
                    return;
                }
                self.link_generations.insert(peer, generation);
                self.reviews.revoke(peer);
                self.reviews.capability(peer, hello.link_review);
                if let Some(link) = self.manager.handle(&peer).await.filter(|h| {
                    h.auxiliary_secret()
                        .is_some_and(|s| s.binding().generation == generation)
                }) {
                    self.files.link_up(peer, remote.ip(), link);
                }
                self.peer_workspace.remove(&peer);
                self.send_workspace_info(peer).await;
                self.peer_rejected_since.remove(&peer);
                self.updates
                    .peers
                    .insert(peer, (hello.app_version.clone(), hello.remote_update));
                self.update_reconnected(peer, &hello.app_version);
                self.clipboard_follow
                    .peers
                    .insert(peer, hello.clipboard_apply_ack);
                self.layout_connections.insert(peer, connection_id);
                // A peer string is untrusted: bound it before it is stored or forwarded.
                let system_name = protocol::sanitize_system_name(&hello.system_name);
                if !system_name.is_empty() {
                    self.peer_system_names.insert(peer, system_name);
                }
                tracing::info!(
                    peer = %peer,
                    name = hello.display_name.as_str(),
                    can_own = hello.can_own,
                    receiver_ready = hello.capabilities.receiver_ready(),
                    "link up"
                );
                // A positive revision proves discovery completed, even when this is our
                // first connection and the peer currently reports no displays.
                if hello.displays_revision > 0 {
                    self.peer_displays
                        .insert(peer, (hello.displays_revision, hello.displays.clone()));
                }
                self.rebuild_topology();
                // The clipboard channel of this pair is bound to this connection id as its
                // parent: the grant carries it, the bind echoes it, and closing the input link
                // closes the channel (ADR-008, «Clipboard канал»).
                self.on_clipboard_link_up(
                    peer,
                    protocol::hello::Negotiated {
                        connection_id,
                        major: version.0,
                        minor: version.1,
                    },
                    hello.text_clipboard,
                    hello.image_clipboard,
                    remote,
                    hello.clipboard_epoch,
                )
                .await;
                self.feed(fr::Input::Hello {
                    peer,
                    hello: fr::PeerHello {
                        can_own: hello.can_own,
                        capabilities: hello.capabilities,
                        owner_serial: hello.owner_serial,
                        owner: hello.owner,
                    },
                })
                .await;
                // `Hello` carries the ownership pair as it was when this node started, so
                // a peer that joins after a local claim (the normal case: the owner claims
                // at startup, the link forms later) would know no owner and refuse our
                // `EnterPrepare` with `NOT_OWNER`. Every node states its current view
                // on link-up, including a follower that remembers a newer serial for
                // this owner. Only the actual owner marks that state as granted.
                // KVM-072: a peer may hold a *stored* revision newer than ours (it was the
                // author, or it was in the other partition half). `docs/05-protocol.md`: the
                // coordinator asks that author for the document; if the author is
                // unreachable, layout editing is disabled rather than based on a stale
                // revision.
                let peer_pair = crate::layout::Pair {
                    revision: hello.topology_revision,
                    author: hello.topology_author,
                };
                if peer_pair.is_newer_than(self.layout_state.applied()) {
                    if !self.router.ownership().is_owner() {
                        self.layout_editing_disabled = Some(format!(
                            "a newer stored layout revision ({}) is known; editing is disabled \
                             until the coordinator resolves it",
                            peer_pair.revision
                        ));
                        tracing::warn!(
                            peer = %peer,
                            revision = peer_pair.revision,
                            "layout editing disabled: a newer stored revision is known"
                        );
                    } else if peer_pair.author == Some(peer) {
                        self.layout_editing_disabled = Some(format!(
                            "waiting for the author of layout revision {}",
                            peer_pair.revision
                        ));
                        tracing::info!(
                            peer = %peer,
                            revision = peer_pair.revision,
                            "asking the author for the newer stored layout revision"
                        );
                        self.send_layout_to(
                            peer,
                            transport::convert::LayoutMessage::TopologyRequest,
                        )
                        .await;
                    } else {
                        self.layout_editing_disabled = Some(format!(
                            "the author of the newer stored layout revision ({}) is not the peer \
                             that advertised it",
                            peer_pair.revision
                        ));
                    }
                }
                if self.layout_state.applied().is_newer_than(peer_pair) && self.may_share_layout() {
                    // This node published what is applied, so the peer is behind: replicate,
                    // which is how a member that was in the other partition half catches up
                    // without asking (KVM-072).
                    let applied = self.layout_state.applied();
                    let document = self.applied_document();
                    tracing::info!(
                        peer = %peer,
                        revision = applied.revision,
                        "replicating the applied layout to a rejoining peer"
                    );
                    self.send_layout_to(
                        peer,
                        transport::convert::LayoutMessage::Topology(document),
                    )
                    .await;
                }
                let ownership = self.router.ownership();
                if let Some(owner) = ownership.owner().copied() {
                    self.send_to(
                        peer,
                        fr::Message::OwnerState {
                            serial: ownership.serial(),
                            owner: Some(owner),
                            granted: ownership.is_owner(),
                        },
                    )
                    .await;
                }
            }
            LinkEvent::Message { peer, message } => {
                if !self.trust.is_trusted(&peer) {
                    return;
                }
                match message {
                    transport::convert::Inbound::Audio {
                        message,
                        connection_id,
                    } => {
                        #[cfg(feature = "audio")]
                        if let Some(audio) = &self.audio {
                            audio.receive(peer, connection_id, message);
                        }
                        #[cfg(not(feature = "audio"))]
                        let _ = (message, connection_id);
                    }
                    transport::convert::Inbound::AudioRejected {
                        violation,
                        connection_id,
                    } => {
                        #[cfg(feature = "audio")]
                        if let Some(audio) = &self.audio {
                            audio.rejected(peer, connection_id, violation);
                        }
                        #[cfg(not(feature = "audio"))]
                        let _ = (violation, connection_id);
                    }
                    transport::convert::Inbound::Unpaired(notice) => {
                        self.receive_unpaired(peer, notice).await;
                    }
                    transport::convert::Inbound::FileControl {
                        connection_id,
                        control,
                    } => self.file_control(peer, connection_id, control),
                    transport::convert::Inbound::Keyboard { lease, hint } => {
                        self.receive_keyboard(peer, lease, hint)
                    }
                    transport::convert::Inbound::ScreenCue { cue, connection_id } => {
                        self.receive_cue(peer, connection_id, cue).await;
                    }
                    transport::convert::Inbound::WorkspaceInfo(info) => {
                        if info.clipboard_enabled != Some(true) {
                            self.reviews.revoke(peer);
                        }
                        self.peer_workspace.insert(peer, info);
                    }
                    transport::convert::Inbound::UpdateRequest(request) => {
                        self.remote_update(peer, request).await
                    }
                    transport::convert::Inbound::UpdateResult(result) => {
                        self.update_result(peer, result)
                    }
                    transport::convert::Inbound::Focus(message) => {
                        static LOG_RATE: logging::LogRateLimit = logging::LogRateLimit::new();
                        if tracing::enabled!(tracing::Level::DEBUG)
                            && !matches!(
                                message,
                                fr::Message::LeaseChallenge { .. }
                                    | fr::Message::LeaseRenew { .. }
                                    | fr::Message::LeaseStatus { .. }
                            )
                            && LOG_RATE.allow()
                        {
                            tracing::debug!(
                                peer = %peer,
                                message = routing::message_name(&message),
                                "peer -> core"
                            );
                        }
                        // Dry fault injection only: a live link whose receiver refuses
                        // every prepare, without touching desktop input.
                        if self.agent.is_dry()
                            && std::env::var_os("BIFROST_DRY_REFUSE_PREPARE").is_some()
                            && matches!(message, fr::Message::EnterPrepare { .. })
                        {
                            self.send_to(
                                peer,
                                fr::Message::ProtocolError {
                                    code: fr::ErrorCode::CaptureFailed,
                                    related_seq: 0,
                                },
                            )
                            .await;
                            return;
                        }
                        self.feed(fr::Input::Net {
                            from: peer,
                            message,
                        })
                        .await;
                    }
                    transport::convert::Inbound::Layout(message) => {
                        self.on_layout(peer, message).await;
                    }
                    transport::convert::Inbound::CapabilitiesChanged(capabilities) => {
                        self.reviews.capability(
                            peer,
                            [
                                protocol::wire::Capability::LinkReview,
                                protocol::wire::Capability::ClipboardApplyAck,
                                protocol::wire::Capability::TextClipboard,
                                protocol::wire::Capability::ClipboardSession,
                            ]
                            .iter()
                            .all(|cap| capabilities.contains(&(*cap as i32))),
                        );
                        if !capabilities
                            .contains(&(protocol::wire::Capability::FileTransfer as i32))
                        {
                            self.files.lost_permission(peer);
                        }
                        if !capabilities
                            .contains(&(protocol::wire::Capability::WorkspaceInfo as i32))
                        {
                            self.peer_workspace.remove(&peer);
                        }
                        #[cfg(feature = "audio")]
                        if let Some(audio) = &self.audio {
                            audio.capabilities_changed(peer, &capabilities);
                        }
                        self.router.set_peer_capabilities(
                            peer,
                            transport::convert::capabilities_from_wire(&capabilities),
                        );
                        let text_clipboard = capabilities
                            .contains(&(protocol::wire::Capability::TextClipboard as i32));
                        let image_clipboard = capabilities
                            .contains(&(protocol::wire::Capability::ClipboardImage as i32));
                        self.clipboard_follow.peers.insert(
                            peer,
                            capabilities
                                .contains(&(protocol::wire::Capability::ClipboardApplyAck as i32)),
                        );
                        tracing::info!(peer = %peer, text_clipboard, image_clipboard, "peer capabilities updated");
                        if let Some(&(
                            connection_id,
                            version,
                            previous_text,
                            previous_image,
                            remote_ip,
                            epoch,
                        )) = self.clipboard_links.get(&peer)
                        {
                            if previous_text != text_clipboard || previous_image != image_clipboard
                            {
                                self.clipboard_links.insert(
                                    peer,
                                    (
                                        connection_id,
                                        version,
                                        text_clipboard,
                                        image_clipboard,
                                        remote_ip,
                                        epoch,
                                    ),
                                );
                                let out = match self.clipboard.as_mut() {
                                    Some(clipboard) => {
                                        clipboard.set_peer_session(peer, connection_id, epoch);
                                        let mut out = Vec::new();
                                        if previous_text != text_clipboard {
                                            out.extend(
                                                clipboard
                                                    .on_link_up(
                                                        peer,
                                                        connection_id,
                                                        version,
                                                        text_clipboard,
                                                        remote_ip,
                                                    )
                                                    .await,
                                            );
                                        }
                                        out.extend(
                                            clipboard
                                                .set_peer_image_support(peer, image_clipboard)
                                                .await,
                                        );
                                        out
                                    }
                                    None => Vec::new(),
                                };
                                self.apply_clipboard(out).await;
                            }
                        }
                    }
                    transport::convert::Inbound::Clipboard {
                        message,
                        connection_id,
                    } => {
                        // A grant is the only clipboard message the input link carries, and it has
                        // to arrive before the channel it authorises can exist.
                        tracing::info!(peer = %peer, "clipboard grant");
                        let out = match self.clipboard.as_mut() {
                            Some(clipboard) => clipboard.on_grant(peer, connection_id, &message),
                            None => Vec::new(),
                        };
                        self.apply_clipboard(out).await;
                    }
                    transport::convert::Inbound::ClipboardApplied(message) => {
                        self.on_clipboard_applied(peer, message).await;
                    }
                    transport::convert::Inbound::ClipboardRoute(message) => {
                        self.on_clipboard_route(peer, message).await;
                    }
                }
            }
            LinkEvent::PeerRejected { peer } => {
                if self.trust.is_trusted(&peer) {
                    self.peer_rejected_since
                        .entry(peer)
                        .or_insert_with(Instant::now);
                }
            }
            LinkEvent::Down {
                peer,
                generation,
                reason,
            } => {
                if self
                    .link_generations
                    .get(&peer)
                    .is_some_and(|active| *active != generation)
                {
                    return;
                }
                #[cfg(feature = "audio")]
                if let Some(audio) = &self.audio {
                    audio.link_down(peer, generation);
                }
                self.link_generations.remove(&peer);
                self.files.link_down(peer);
                self.reviews.capability(peer, false);
                if let Some(info) = self.peer_workspace.get_mut(&peer) {
                    info.clipboard_enabled = None;
                }
                self.layout_connections.remove(&peer);
                self.clipboard_links.remove(&peer);
                self.clipboard_follow.peers.remove(&peer);
                self.clipboard_peer_down(peer, "peer disconnected").await;
                tracing::warn!(peer = %peer, ?reason, "link down");
                if let Some(clipboard) = self.clipboard.as_mut() {
                    clipboard.on_link_down(peer).await;
                }
                // The manifest of a peer that just went away is the *last known* one, and it
                // stays: the map keeps showing the computer, offline, with the screens it had.
                // Only a revoke forgets it (there the peer itself is gone).
                self.rebuild_topology();
                self.feed(fr::Input::LinkDown { peer }).await;
            }
        }
    }

    /// `[clipboard].transfer = "on_focus_enter"`: while this node is the receiver of an active
    /// lease, ask the peer for the offer it made while focus was elsewhere.
    async fn clipboard_on_focus(&mut self) {
        let receiving = matches!(
            self.router.lease().receiver(),
            Some(lease) if lease.state == fr::ReceiverState::Active
        );
        if !receiving {
            return;
        }
        if let Some(clipboard) = self.clipboard.as_mut() {
            clipboard.on_focus().await;
        }
    }

    /// Only a live portal reader advertises this local command. Do not send an
    /// unknown oneof to older agents, or grant access from sharing alone.
    async fn sync_portal_policy(&mut self) -> Result<(), String> {
        if let Some(generation) = &mut self.portal_policy_generation {
            *generation = generation.wrapping_add(1).max(1);
            let enabled = self.clipboard.is_some();
            self.agent
                .send(Msg::PortalClipboardPolicy(
                    protocol::ipc::PortalClipboardPolicy {
                        enabled,
                        generation: *generation,
                        allow_unclassified_text: enabled
                            && self.clipboard_settings.allow_unclassified_portal_text,
                    },
                ))
                .await?;
        }
        Ok(())
    }

    /// The adapter's answer supersedes the probe, including on already live links.
    async fn adopt_agent_capabilities(&mut self, capabilities: &[String]) {
        let had_clipboard = self.capabilities.text_clipboard;
        routing::adopt_capabilities(&mut self.capabilities, capabilities);
        let out = match self.clipboard.as_mut() {
            Some(clipboard) => {
                clipboard
                    .set_local_image_support(self.capabilities.image_clipboard)
                    .await
            }
            None => Vec::new(),
        };
        self.apply_clipboard(out).await;
        self.publish_input_capabilities().await;
        if had_clipboard != self.capabilities.text_clipboard {
            self.publish_workspace_info().await;
        }
    }

    async fn publish_input_capabilities(&mut self) {
        self.router.set_capabilities(fr::Capabilities {
            capture: self.capabilities.capture,
            inject: self.capabilities.inject,
            absolute_pointer: self.capabilities.absolute_pointer,
            emergency_hotkey: self.capabilities.emergency_hotkey,
        });
        self.local_hello.can_own = self.router.effective_can_own();
        self.local_hello.capabilities = routing::capability_bits(self.capabilities);
        self.local_hello
            .capabilities
            .push(protocol::wire::Capability::RemoteUpdate as i32);
        self.publish_local_hello().await;
    }

    async fn publish_local_hello(&mut self) {
        self.keyboard.publish(&mut self.local_hello.capabilities);
        self.files.publish(&mut self.local_hello.capabilities);
        #[cfg(feature = "audio")]
        if let Some(audio) = &mut self.audio {
            audio
                .publish_capabilities(&self.manager, &mut self.local_hello)
                .await;
            return;
        }
        self.manager
            .update_local_hello(self.local_hello.clone())
            .await;
    }

    /// Tells the clipboard endpoint that a member's input link came up.
    async fn on_clipboard_link_up(
        &mut self,
        peer: NodeId,
        parent: protocol::hello::Negotiated,
        text_clipboard: bool,
        image_clipboard: bool,
        remote: std::net::SocketAddr,
        epoch: Option<[u8; 16]>,
    ) {
        let connection_id = parent.connection_id;
        let version = (parent.major, parent.minor);
        self.clipboard_links.insert(
            peer,
            (
                connection_id,
                version,
                text_clipboard,
                image_clipboard,
                remote.ip(),
                epoch,
            ),
        );
        let out = match self.clipboard.as_mut() {
            Some(clipboard) => {
                clipboard.set_peer_session(peer, connection_id, epoch);
                let mut out = clipboard
                    .on_link_up(peer, connection_id, version, text_clipboard, remote.ip())
                    .await;
                out.extend(
                    clipboard
                        .set_peer_image_support(peer, image_clipboard)
                        .await,
                );
                out
            }
            None => Vec::new(),
        };
        self.apply_clipboard(out).await;
        if let Some(item) = self.clipboard_follow.routing.carried() {
            if item.origin == self.node_id {
                let _ = self
                    .send_clipboard_route(peer, "carry", item, self.node_id)
                    .await;
            }
        }
    }

    /// One event from the clipboard runtime.
    async fn on_clipboard(&mut self, event: crate::clipboard::Inbound) {
        let binding = match &event {
            crate::clipboard::Inbound::Bound { peer, parent, .. }
            | crate::clipboard::Inbound::Message { peer, parent, .. }
            | crate::clipboard::Inbound::Offer { peer, parent, .. }
            | crate::clipboard::Inbound::Down { peer, parent } => Some((peer, parent)),
            crate::clipboard::Inbound::Sent { .. }
            | crate::clipboard::Inbound::Failed { .. }
            | crate::clipboard::Inbound::Verified(_)
            | crate::clipboard::Inbound::LocalPrepared { .. } => None,
        };
        if let Some((peer, parent)) = binding {
            if !self
                .clipboard_links
                .get(peer)
                .is_some_and(|link| link.0 == *parent)
            {
                return;
            }
        }
        match &event {
            crate::clipboard::Inbound::Sent {
                peer,
                version,
                sha256,
                ..
            } if !self
                .clipboard_follow
                .peers
                .get(peer)
                .copied()
                .unwrap_or(false) =>
            {
                self.clipboard_legacy_sent(*peer, *version, *sha256).await;
            }
            crate::clipboard::Inbound::Failed {
                peer,
                version,
                sha256,
                detail,
                ..
            } => {
                self.finish_clipboard_send(*peer, *version, *sha256, false, detail.clone());
                self.clipboard_delivery_failed(*peer, *version, *sha256, detail.clone())
                    .await;
            }
            crate::clipboard::Inbound::Down { peer, .. } => {
                self.clipboard_peer_down(*peer, "clipboard channel disconnected")
                    .await
            }
            _ => {}
        }
        let out = match (self.clipboard.as_mut(), event) {
            (
                _,
                crate::clipboard::Inbound::Sent {
                    peer,
                    history: Some(text),
                    sha256,
                    secret,
                    ..
                },
            ) => {
                vec![crate::clipboard::Out::History {
                    peer,
                    direction: protocol::ipc::ClipboardHistoryDirection::Sent,
                    text,
                    sha256,
                    secret,
                    review_version: None,
                }]
            }
            (_, crate::clipboard::Inbound::Sent { history: None, .. }) => Vec::new(),
            (
                Some(clipboard),
                crate::clipboard::Inbound::Bound {
                    peer, channel_id, ..
                },
            ) => {
                tracing::info!(peer = %peer, "clipboard channel bound");
                clipboard.on_bound(peer, channel_id).await
            }
            (
                Some(clipboard),
                crate::clipboard::Inbound::Message {
                    peer,
                    parent,
                    generation,
                    message,
                },
            ) => {
                clipboard
                    .on_network_message(peer, parent, generation, message)
                    .await
            }
            (
                Some(clipboard),
                crate::clipboard::Inbound::Offer {
                    peer,
                    parent,
                    generation,
                    message,
                    ready,
                },
            ) => {
                clipboard
                    .on_network_offer(peer, parent, generation, message, ready)
                    .await
            }
            (Some(clipboard), crate::clipboard::Inbound::Verified(verified)) => {
                clipboard.on_verified(verified)
            }
            (
                Some(clipboard),
                crate::clipboard::Inbound::LocalPrepared {
                    generation,
                    prepared,
                },
            ) => clipboard.on_local_prepared(generation, prepared).await,
            (Some(clipboard), crate::clipboard::Inbound::Down { peer, .. }) => {
                clipboard.on_channel_down(peer).await;
                Vec::new()
            }
            (_, crate::clipboard::Inbound::Failed { .. }) => Vec::new(),
            (None, _) => Vec::new(),
        };
        self.apply_clipboard(out).await;
    }

    /// Performs what the clipboard endpoint decided.
    async fn apply_clipboard(&mut self, out: Vec<crate::clipboard::Out>) {
        for action in out {
            match action {
                crate::clipboard::Out::Carried {
                    origin,
                    version,
                    sha256,
                } => {
                    self.clipboard_carried(crate::clipboard_routing::Item {
                        origin,
                        version,
                        hash: sha256,
                    })
                    .await;
                }
                crate::clipboard::Out::CarryCleared => self.clipboard_cleared().await,
                crate::clipboard::Out::RevokeImages => {
                    if let Err(error) = self.retire_clipboard_images().await {
                        tracing::warn!(%error, "cannot revoke image clipboard apply");
                        self.on_agent_lost().await;
                    }
                }
                crate::clipboard::Out::Delivery {
                    peer,
                    version,
                    sha256,
                } => {
                    self.clipboard_delivery_started(peer, version, sha256);
                    if let Some(endpoint) = self.clipboard.as_mut() {
                        endpoint.start_delivery(peer, version, sha256).await;
                    }
                }
                crate::clipboard::Out::ApplyPending {
                    peer,
                    version,
                    sha256,
                    kind,
                } => {
                    self.clipboard_apply_pending(peer, version, sha256, kind);
                }
                crate::clipboard::Out::Grant { peer, message } => {
                    // The grant travels on the input link: the channel it authorises does not
                    // exist until the peer has it.
                    match self.manager.handle(&peer).await {
                        Some(handle) => {
                            tracing::info!(peer = %peer, "core -> peer");
                            if let Err(error) = handle.send_clipboard(message).await {
                                tracing::warn!(peer = %peer, %error, "clipboard grant failed");
                            }
                        }
                        None => tracing::warn!(peer = %peer, "no input link for a clipboard grant"),
                    }
                }
                crate::clipboard::Out::Dial {
                    peer,
                    address,
                    parent,
                    channel_id,
                    token,
                } => {
                    if let Some(clipboard) = self.clipboard.as_ref() {
                        clipboard
                            .dial(peer, address, parent, channel_id, token)
                            .await;
                    }
                }
                crate::clipboard::Out::AgentPayload {
                    version,
                    payload,
                    sha256,
                    kind,
                    reservation,
                } => {
                    let sequence = self.clipboard_payload_sequence(version);
                    if let Err(error) =
                        self.agent
                            .send_clipboard(sequence, payload, sha256, kind, reservation)
                    {
                        tracing::warn!(%error, "cannot queue clipboard for the agent");
                        self.on_agent_lost().await;
                    }
                }
                crate::clipboard::Out::History {
                    peer,
                    direction,
                    text,
                    sha256,
                    secret,
                    review_version,
                } => {
                    if !secret {
                        let name = if peer == self.node_id {
                            self.display_name.clone()
                        } else {
                            self.trust
                                .get(&peer)
                                .map(|record| record.display_name.clone())
                                .unwrap_or_else(|| peer.to_string())
                        };
                        let entry = self
                            .clipboard_history
                            .record_prepared(direction, name, text, sha256, false);
                        if let Some((version, id)) = review_version.zip(entry) {
                            self.remember_link(peer, version, sha256, id);
                        }
                        self.publish(protocol::ipc::gui_frame::Msg::ClipboardHistory(
                            self.clipboard_history.entries(),
                        ));
                    }
                }
                crate::clipboard::Out::Cancel {
                    peer,
                    offer_id,
                    reason,
                } => {
                    if let Some(clipboard) = self.clipboard.as_ref() {
                        clipboard.cancel(peer, offer_id, reason).await;
                    }
                }
            }
        }
    }

    async fn on_agent_frame(&mut self, frame: protocol::ipc::AgentFrame) -> anyhow::Result<()> {
        // The frame is liveness wherever it was received: `Supervisor::recv` already
        // marked it on the heartbeat, so nothing to do here but handle it. It also
        // clears the "we just woke up" flag: an agent that answers is alive, and a later
        // loss is its own.
        self.agent_restart_circuit.on_frame();
        let Some(message) = frame.msg else {
            return Ok(());
        };
        match &message {
            Msg::FileClipboardResult(result) => {
                self.files.clipboard_result(result, self.now_ms());
                return Ok(());
            }
            Msg::KeyboardReading(reading) => {
                self.keyboard_reading(reading).await;
                return Ok(());
            }
            Msg::LocalActivity(report) => {
                self.on_activity(report).await;
                return Ok(());
            }
            Msg::MarkResult(result) => {
                self.mark_result(*result);
                return Ok(());
            }
            Msg::HotkeysResult(result) => {
                self.on_hotkeys_result(result.clone()).await;
                return Ok(());
            }
            Msg::HotkeyPressed(pressed) => {
                self.dispatch_hotkey(pressed.action).await;
                return Ok(());
            }
            Msg::GameGuardSignals(signals) => {
                let old_reason = self.game_guard.reason(&self.game_guard_signals);
                let new_reason = self.game_guard.reason(signals);
                if old_reason != new_reason {
                    tracing::info!(
                        active = new_reason.is_some(),
                        reason = new_reason.unwrap_or("none"),
                        "game guard state"
                    );
                    self.game_guard_logged = false;
                }
                if self.game_guard_signals != *signals {
                    self.edges.foreground_changed(self.node_id, signals);
                }
                self.game_guard_signals = signals.clone();
                if !signals.app.is_empty() {
                    self.game_guard_last_app = signals.app.clone();
                }
                return Ok(());
            }
            _ => {}
        }
        match (&message, self.router.lease().receiver()) {
            (Msg::InjectResult(result), Some(lease))
                if result.lease_id.as_slice() == lease.lease_id.as_slice() =>
            {
                self.input_diagnostics.for_lease(lease.lease_id);
                self.input_diagnostics.applied = result.applied_edges;
            }
            _ => {}
        }
        if matches!(&message, Msg::Emergency(_)) {
            // The agent already returned input autonomously; audio cancellation never waits here.
            self.release_source_local_sound();
        }
        // The observation rides on the agent's capture, and these frames are the agent
        // saying that capture is gone: the emergency combination and a receiver takeover
        // release everything before reporting, and a capture failure or overflow ends it.
        // When core is already `Local` the FSM emits no `EndCapture` for any of them, so
        // this is the only place that can forget the observation. The next tick re-arms it
        // while input is still ours, which is what makes the next crossing work.
        if matches!(
            message,
            Msg::Emergency(_) | Msg::LocalInput(_) | Msg::Error(_)
        ) {
            self.disarm_observation();
            if matches!(&message, Msg::Emergency(_) | Msg::LocalInput(_))
                || matches!(&message, Msg::Error(e) if matches!(e.code.as_str(), "CAPTURE_FAILED" | "QUEUE_OVERFLOW"))
            {
                self.activity.reset(self.now_ms());
            }
            if matches!(&message, Msg::Emergency(_) | Msg::LocalInput(_))
                || matches!(&message, Msg::Error(error) if matches!(error.code.as_str(),
                    "CAPTURE_FAILED" | "QUEUE_OVERFLOW" | "PORTAL_SESSION_LOST" | ipc::agent::PORTAL_INJECTION_LOST | "INJECTION_FAILED" | "AGENT_LOST"))
            {
                self.discard_clipboard_input();
            }
        }
        static LOG_RATE: logging::LogRateLimit = logging::LogRateLimit::new();
        if tracing::enabled!(tracing::Level::DEBUG) && LOG_RATE.allow() {
            tracing::debug!(frame = routing::agent_frame_name(&message), "agent -> core");
        }
        if let Msg::Error(error) = &message {
            if error.code.starts_with("PORTAL_") {
                self.portal_failure = true;
                self.agent.set_portal_sessions_allowed(false);
                if error.code == ipc::agent::PORTAL_INJECTION_LOST {
                    self.capabilities.inject = false;
                    self.capabilities.absolute_pointer = false;
                    self.agent_degraded_reason = error.code.clone();
                    self.publish_input_capabilities().await;
                } else if self.agent_degraded_reason.is_empty() {
                    self.agent_degraded_reason = format!("{}: {}", error.code, error.detail.trim());
                }
            }
        }
        // `status` shows the last thing the agent had to report; the note is derived
        // from the frame and never contains a token (`routing::agent_note`).
        if let Some(note) = routing::agent_note(&message) {
            self.refusal = Some(note);
            // `Status.portal_state`: whether the compositor is asking for permission, the
            // user refused it, or this backend has no such portal. The GUI shows it next to
            // the node, which is the only place a Wayland limitation becomes visible
            // (`docs/03-architecture.md`: «GUI обязан сообщить это заранее, чтобы
            // ограничение не выглядело дефектом»).
            if let Some(note) = self.refusal.as_deref() {
                if note.contains("PORTAL_DENIED") {
                    self.portal_state = "denied".to_owned();
                } else if note.contains("PORTAL_UNAVAILABLE") {
                    self.portal_state = "unavailable".to_owned();
                }
            }
        }
        if let Msg::Ready(ready) = &message {
            self.files.clipboard_supported = ready
                .capabilities
                .iter()
                .any(|name| name == ipc::agent::FILE_CLIPBOARD);
            self.keyboard.available = ready
                .capabilities
                .iter()
                .any(|name| name == ipc::agent::KEYBOARD_LANGUAGE);
            self.keyboard.locks_available = ready
                .capabilities
                .iter()
                .any(|name| name == ipc::agent::KEYBOARD_LOCKS);
            self.adopt_agent_capabilities(&ready.capabilities).await;
            self.activity.supported = ready
                .capabilities
                .iter()
                .any(|name| name == ipc::agent::WATCH_ACTIVITY);
            self.cues.agent = ready
                .capabilities
                .iter()
                .any(|name| name == ipc::agent::DISPLAY_MARK);
            let supported = ready
                .capabilities
                .iter()
                .any(|name| name == ipc::agent::PORTAL_CLIPBOARD_POLICY);
            if supported != self.portal_policy_generation.is_some()
                || self.agent.state() != crate::command::AgentState::Ready
            {
                self.portal_policy_generation = supported.then_some(0);
                if let Err(error) = self.sync_portal_policy().await {
                    tracing::warn!(%error, "cannot configure portal clipboard");
                    self.on_agent_lost().await;
                    return Ok(());
                }
            }
        }
        if let Msg::ClipboardChanged(changed) = message {
            if changed.portal_generation != self.portal_policy_generation.unwrap_or_default() {
                return Ok(());
            }
            // The clipboard never drives the focus FSM: a copy is core's own business, so it is
            // handled here and does not reach `routing::agent_signal`.
            let out = match self.clipboard.as_mut() {
                Some(clipboard) => clipboard.on_agent_frame(changed).await,
                None => Vec::new(),
            };
            self.apply_clipboard(out).await;
            return Ok(());
        }
        if let Msg::ClipboardApplied(applied) = &message {
            self.on_agent_clipboard_applied(applied).await;
            return Ok(());
        }
        match routing::agent_signal(&message, &mut self.context) {
            AgentSignal::Fsm(event) => {
                if accept_agent_ready(&event, &mut self.refusal, &mut self.agent_degraded_reason) {
                    self.feed(fr::Input::Agent(fr::AgentEvent::PressedState {
                        keys: Vec::new(),
                        buttons: Vec::new(),
                        known: false,
                    }))
                    .await;
                    self.agent.mark_ready();
                    if !self.startup_policy_applied {
                        self.startup_policy_applied = true;
                        let outputs = self.router.on_start(self.now_ms());
                        self.apply(outputs).await;
                    }
                    self.agent_lost_reported = false;
                    self.agent_restart_due = None;
                    // A new session starts with a clean slate; the previous crash's
                    // error is not this session's state.
                    if !self.portal_failure && !self.agent_restart_circuit.is_open() {
                        self.refusal = None;
                        self.portal_state.clear();
                        self.agent_degraded_reason.clear();
                    }
                    if !self.query_agent_displays().await {
                        return Ok(());
                    }
                }
                self.feed(fr::Input::Agent(event)).await;
            }
            AgentSignal::Local(local) => {
                let resumed = matches!(local, fr::LocalInput::Resume);
                self.feed(fr::Input::Local(local)).await;
                if resumed && !self.query_agent_displays().await {
                    return Ok(());
                }
            }
            AgentSignal::Captured(batch) => {
                let mut diagnostic = CaptureMotionDiagnostics {
                    batch_seq: frame.seq,
                    ..CaptureMotionDiagnostics::default()
                };
                // Observe the unaggregated positions at receive; never feed these values
                // back into routing. The IPC has absolute samples, not device raw deltas.
                if let Some((last, bounds)) = self
                    .local_pointer
                    .as_ref()
                    .filter(|_| {
                        matches!(self.router.lease().source(), Some(lease)
                        if lease.state == fr::SourceState::Remote)
                    })
                    .and_then(|last| {
                        let bounds = self
                            .topology
                            .as_ref()?
                            .display(&self.node_id, &last.display_id)?
                            .logical_bounds;
                        Some((last, bounds))
                    })
                {
                    let mut x = last.x + bounds.x;
                    let mut y = last.y + bounds.y;
                    for event in &batch.events {
                        if let Some(protocol::ipc::local_event::Ev::Pointer(pointer)) = &event.ev {
                            let dx = pointer.x - x;
                            let dy = pointer.y - y;
                            diagnostic.dx += dx;
                            diagnostic.dy += dy;
                            diagnostic.max_abs_dx = diagnostic.max_abs_dx.max(dx.abs());
                            diagnostic.max_abs_dy = diagnostic.max_abs_dy.max(dy.abs());
                            x = pointer.x;
                            y = pointer.y;
                        }
                    }
                    diagnostic.large = diagnostic.max_abs_dx > bounds.width / 2.0
                        || diagnostic.max_abs_dy > bounds.height / 2.0;
                    if diagnostic.large
                        || diagnostic.dx.abs() > bounds.width / 2.0
                        || diagnostic.dy.abs() > bounds.height / 2.0
                    {
                        tracing::warn!(
                            batch_seq = diagnostic.batch_seq,
                            batch_source_dx = diagnostic.dx,
                            batch_source_dy = diagnostic.dy,
                            max_abs_raw_captured_dx = diagnostic.max_abs_dx,
                            max_abs_raw_captured_dy = diagnostic.max_abs_dy,
                            source_display = %last.display_id,
                            source_logical_width = bounds.width,
                            source_logical_height = bounds.height,
                            "captured batch delta exceeds half display dimension; suspected warp"
                        );
                    }
                }
                if let Some(lease) = self
                    .router
                    .lease()
                    .source()
                    .filter(|lease| lease.is_active())
                {
                    self.input_diagnostics.for_lease(lease.lease_id);
                    self.input_diagnostics.hook = batch.hook_edges;
                    // Pointer samples never enter the pressed / wheel edge counters.
                    for event in batch
                        .events
                        .iter()
                        .filter(|event| {
                            !matches!(event.ev, Some(protocol::ipc::local_event::Ev::Pointer(_)))
                        })
                        .filter_map(routing::input_event_of)
                    {
                        self.input_diagnostics.captured.record(&event);
                    }
                }
                if batch.at_edge {
                    self.on_portal_activation(batch.activation.as_ref()).await;
                    // The activation seeds local_pointer itself. Do not treat the same
                    // pointer as a second Windows-style motion sample or forward it.
                    return Ok(());
                }
                self.forward_capture_batch(&batch.events, diagnostic).await;
            }
            AgentSignal::Displays(report) => {
                tracing::info!(
                    displays = report.displays.len(),
                    revision = report.local_revision,
                    "agent display report"
                );
                let displays: Vec<_> = report
                    .displays
                    .iter()
                    .filter_map(crate::topology::display_to_wire)
                    .collect();
                if displays.is_empty() && !self.agent_displays_known {
                    self.rebuild_topology();
                    return Ok(());
                }
                let revision = if report.local_revision > self.local_hello.displays_revision {
                    report.local_revision
                } else if displays != self.local_hello.displays {
                    self.local_hello.displays_revision.saturating_add(1)
                } else {
                    self.local_hello.displays_revision
                };
                self.agent_displays = report.displays;
                self.agent_displays_known = true;
                self.local_hello.displays_revision = revision;
                self.local_hello.displays = displays.clone();
                self.publish_local_hello().await;
                self.rebuild_topology();
                let message =
                    transport::convert::LayoutMessage::DisplaysChanged { revision, displays };
                for peer in self.manager.members().await {
                    self.send_layout_to(peer, message.clone()).await;
                }
            }
            AgentSignal::Portal { interface, detail } => {
                tracing::info!(
                    interface = interface.as_str(),
                    detail = detail.as_str(),
                    "portal"
                );
                self.portal_state = "permission_required".to_owned();
                self.agent_degraded_reason =
                    format!("Ожидание разрешения портала: {interface} ({detail})");
            }
            AgentSignal::PortalRestoring { interface, detail } => {
                tracing::info!(
                    interface = interface.as_str(),
                    detail = detail.as_str(),
                    "portal permission restoring"
                );
                self.portal_state = "restoring".to_owned();
                self.agent_degraded_reason =
                    format!("Восстановление разрешения портала: {interface} ({detail})");
            }
            AgentSignal::Grant(changed) => self.on_portal_grant(changed).await,
            AgentSignal::Ignored => {}
        }
        while let Some(command) = self.context.take_ready() {
            self.send_admitted_agent(command).await;
        }
        Ok(())
    }

    /// Follows the captured pointer and turns a link edge into a transition.
    ///
    /// `docs/03-architecture.md`, «Топология и движение»: «Локально использовать
    /// фактическую позицию курсора ОС», and a transition is resolved by
    /// `geometry::resolve_motion`, which is also what makes the reverse direction of a
    /// bidirectional link the return edge.
    async fn track_pointer(
        &mut self,
        events: &[protocol::ipc::LocalEvent],
        diagnostic: CaptureMotionDiagnostics,
    ) {
        // A link the pointer left through while remote waits for the current lease to be
        // released: a chain is two leases, not a relay.
        if matches!(self.router.lease(), fr::LeaseSlot::Idle) {
            if let Some((target, entry_position, trigger)) = self.pending_target.take() {
                if trigger == fr::SwitchTrigger::Edge && self.suppress_guarded_edge() {
                    return;
                }
                tracing::info!(peer = %target, "walking the chained link");
                let topology_revision = self.router.topology_revision();
                self.remote_pointer = Some(entry_position.clone());
                self.remote_node = Some(target);
                self.feed(fr::Input::Local(fr::LocalInput::SwitchRequest {
                    trigger,
                    target,
                    entry_position,
                    topology_revision,
                }))
                .await;
                return;
            }
        }
        let remote = matches!(
            self.router.lease().source(),
            Some(lease) if lease.state == fr::SourceState::Remote
        );
        for event in events {
            // Only absolute positions are tracked: the wire carries no relative motion
            // (`docs/ipc.proto`: the source integrates deltas into a `PointerAbs`).
            use protocol::ipc::local_event::Ev;
            let pointer = match event.ev.as_ref() {
                Some(Ev::Pointer(p)) => p,
                Some(Ev::Pressure(push)) => {
                    if !remote && self.edges.pressure_wanted() {
                        self.edges
                            .push(geometry::Point::new(push.dx, push.dy), self.now_ms());
                    }
                    continue;
                }
                other => {
                    self.edges.discrete(matches!(other, Some(Ev::Key(_))));
                    continue;
                }
            };
            // The captured position is in the node's logical space, so it is resolved
            // against the manifests before anything geometric happens.
            let position = match self.topology.as_ref().and_then(|topology| {
                crate::topology::capture_position(
                    topology,
                    &self.node_id,
                    pointer.x,
                    pointer.y,
                    self.local_pointer.as_ref(),
                    remote,
                )
            }) {
                Some(position) => position,
                None => {
                    self.edges.cancel();
                    continue;
                }
            };
            if !remote && self.edges.needs_seed() && self.router.focus() == fr::FocusState::Local {
                if let Some(display) = self
                    .topology
                    .as_ref()
                    .and_then(|t| t.display(&self.node_id, &position.display_id))
                {
                    self.edges.observe_return(
                        &position,
                        display.logical_size(),
                        self.edge_hysteresis_px,
                    );
                }
                self.local_pointer = Some(position);
                continue;
            }
            let position = &position;
            let motion = match self
                .local_pointer
                .as_ref()
                .filter(|last| last.display_id == position.display_id)
            {
                Some(last) => geometry::Point::new(position.x - last.x, position.y - last.y),
                None => {
                    // A new display: the first event seeds the position, there is no step.
                    self.edges.cancel();
                    self.local_pointer = Some(position.clone());
                    continue;
                }
            };
            self.local_pointer = Some(position.clone());
            if remote {
                self.track_remote(motion, diagnostic).await;
                // Remaining samples are in the old virtual coordinate system.
                // They cannot replace the local return point or jump to the next peer.
                if self.remote_node.is_none() {
                    break;
                }
            } else {
                self.track_local(position, motion).await;
            }
        }
    }

    async fn release_portal_capture(&mut self, end: protocol::ipc::EndCapture) {
        self.observe_armed = false;
        if let Err(error) = self.agent.send(Msg::EndCapture(end)).await {
            tracing::warn!(%error, "could not return the portal activation to local input");
        }
    }

    async fn on_portal_activation(&mut self, activation: Option<&protocol::ipc::PortalActivation>) {
        // A repeated activation must not replace an owner lease already preparing or
        // forwarding. Followers always release their native capture, even as receivers.
        if self.router.is_owner() && self.router.focus() != fr::FocusState::Local {
            return;
        }
        if self.router.focus() == fr::FocusState::Local && self.suppress_guarded_edge() {
            self.release_portal_capture(protocol::ipc::EndCapture {
                lease_id: Vec::new(),
                replay_buffered_locally: true,
            })
            .await;
            return;
        }
        match portal_activation_plan(
            self.routing_topology(),
            &self.node_id,
            self.router.is_owner(),
            self.router.focus(),
            activation,
        ) {
            Ok((position, transition)) => {
                if !self
                    .routing_topology()
                    .and_then(|t| t.display(&self.node_id, &position.display_id))
                    .is_some_and(|display| {
                        self.edges
                            .portal_allows(&transition, display.logical_size())
                    })
                    || self.manager.handle(&transition.target.node).await.is_none()
                    || self
                        .transition_retry
                        .blocked(&transition.target.node, self.now_ms())
                {
                    self.release_portal_capture(protocol::ipc::EndCapture {
                        lease_id: Vec::new(),
                        replay_buffered_locally: true,
                    })
                    .await;
                    return;
                }
                self.local_pointer = Some(position);
                self.remote_pointer = Some(transition.target_position.clone());
                self.remote_node = Some(transition.target.node);
                self.feed(fr::Input::Local(fr::LocalInput::SwitchRequest {
                    trigger: fr::SwitchTrigger::Edge,
                    target: transition.target.node,
                    entry_position: transition.target_position,
                    topology_revision: self.router.topology_revision(),
                }))
                .await;
                self.trial_departure(transition.link);
                // The FSM can reject a crossing (held buttons, missing capabilities,
                // offline target). Native activation still needs a local return.
                if self.router.lease().source().is_none() {
                    self.remote_pointer = None;
                    self.remote_node = None;
                    tracing::info!("portal crossing refused; returning input locally");
                    self.release_portal_capture(protocol::ipc::EndCapture {
                        lease_id: Vec::new(),
                        replay_buffered_locally: true,
                    })
                    .await;
                }
            }
            Err(end) => {
                tracing::info!(
                    owner = self.router.is_owner(),
                    has_position =
                        activation.is_some_and(|activation| activation.position.is_some()),
                    "portal activation has no owner-local configured link; releasing capture"
                );
                self.release_portal_capture(end).await;
            }
        }
    }

    /// Sends one edge-effect frame. Cosmetic: a failure is the agent loss path's business.
    async fn send_edgefx(&mut self, frame: Option<protocol::ipc::EdgeFx>) {
        if let Some(frame) = frame {
            let _ = self.agent.send(Msg::EdgeFx(frame)).await;
        }
    }

    /// One pointer sample on the owner while `Local`: at most ~30 Hz of frames, and only a
    /// frame when the pointer is within reach of a linked edge. The emitter decides what is
    /// worth resolving; a sample that ends an approach is never dropped by the rate limit.
    async fn sample_edgefx(&mut self, position: &geometry::Position) {
        let now = self.now_ms();
        let topology = self
            .trial
            .as_ref()
            .and_then(|trial| trial.topology.as_ref())
            .or(self.topology.as_ref());
        let frame = self.edgefx.sample(topology, &self.node_id, position, now);
        self.send_edgefx(frame).await;
    }

    /// The edge effects a command to the agent implies: `Crossed` when this node starts
    /// sending input away, `Entered` at the first pointer position of a receiver lease,
    /// `Left` when either lease ends.
    ///
    /// While a lease injects input here, the injected positions are the only pointer this
    /// node has, and the peer samples them on the other machine. Sampling them *here* is what
    /// gives the receiver the approach to its own linked edges (the exit it would be left
    /// through on the way back), which is the one gesture it never sees: it is not capturing.
    async fn edgefx_for_command(&mut self, command: &fr::AgentCommand) {
        let now = self.now_ms();
        let update = match command {
            fr::AgentCommand::BeginCapture {
                kind: input_model::CaptureKind::Remote,
                ..
            } => Some((edgefx::Update::Crossed(None), String::new())),
            fr::AgentCommand::PrepareInject { .. } => {
                self.edgefx.await_entry();
                None
            }
            fr::AgentCommand::Inject { events, .. } => {
                let last = events.iter().rev().find_map(|event| match event {
                    InputEvent::PointerAbsolute(position) => Some(*position),
                    _ => None,
                });
                let Some(last) = last else {
                    return;
                };
                if self.edgefx.take_entry_wanted() {
                    // Input arrived: the bloom plays here while the peer shows the exit on
                    // its side. A later sample of this same position must not cut it short,
                    // which is what `own_*` are for.
                    let entry = self.topology.as_ref().and_then(|topology| {
                        crate::edgefx::entry_in_desktop(topology, &self.node_id, last.x, last.y)
                    });
                    if let Some((update, display)) = entry {
                        let frame = self.edgefx.push(update, &display, now);
                        self.send_edgefx(frame).await;
                    }
                    return;
                }
                let frame = self.edgefx.sample_own(
                    self.topology.as_ref(),
                    &self.node_id,
                    last.x,
                    last.y,
                    now,
                );
                self.send_edgefx(frame).await;
                return;
            }
            fr::AgentCommand::EndCapture { .. } | fr::AgentCommand::ReleaseSession { .. } => {
                self.edgefx.cancel_entry();
                Some((edgefx::Update::Left, String::new()))
            }
            _ => None,
        };
        if let Some((update, display)) = update {
            let frame = self.edgefx.push(update, &display, now);
            self.send_edgefx(frame).await;
        }
    }

    /// Asks the agent to watch the local pointer, once, for the node that owns input.
    ///
    /// An observation has no lease and no suppression, so its `lease_id` is empty — which
    /// is also why the FSM ignores the `CaptureReady` that answers it
    /// (`routing::agent_signal`: an empty lease id is not a transition).
    async fn arm_observation(&mut self) {
        if self.agent.state() != crate::command::AgentState::Ready
            || !self.router.can_be_source()
            || !self.router.is_owner()
            || self.router.focus() != fr::FocusState::Local
        {
            // Somewhere else the observation is not ours to hold: a transition replaces
            // the capture, and losing ownership takes the local pointer away. Forgetting
            // it here is what makes the next return to `Local` (or regaining ownership)
            // arm a fresh one rather than latch a stale `true`.
            self.disarm_observation();
            return;
        }
        if self.observe_armed {
            return;
        }
        let command = fr::AgentCommand::BeginCapture {
            kind: input_model::CaptureKind::Observe,
            // An observation has no lease; `agent_command` sends an empty `lease_id` for
            // it, so its `CaptureReady` answer is ignored by the FSM.
            lease_id: [0u8; 16],
            self_deadline_ms: 0,
        };
        let frame = self.agent_frame(&command);
        match self.agent.send(frame).await {
            Ok(()) => {
                self.observe_armed = true;
                tracing::info!("asked the agent to observe the local pointer");
            }
            Err(error) => tracing::warn!(%error, "cannot arm the local observation"),
        }
    }

    /// Forgets the armed observation: the agent's capture it rode on is gone.
    ///
    /// Called from every path that tears that capture down, so `observe_armed` follows the
    /// agent's actual capture state instead of latching `true` forever (which left the
    /// next crossing unable to start until core was restarted).
    fn disarm_observation(&mut self) {
        if self.observe_armed {
            self.observe_armed = false;
            tracing::debug!("the local observation was torn down; it re-arms while we own input");
        }
    }

    /// Arms the retreat of the edge the pointer just came home through, and places the local
    /// pointer inside it.
    ///
    /// The target endpoint supplies the axis and inward normal, even for diagonal motion.
    fn arm_return_guard(&mut self, edge: geometry::Edge, entry: &geometry::Position) {
        let now = self.now_ms();
        let guard =
            crate::topology::ReturnGuard::after_return(edge, entry, self.edge_hysteresis_px, now);
        self.local_pointer = Some(guard.entry(entry));
        tracing::debug!(
            axis = ?guard.axis(),
            retreat_px = guard.retreat(),
            "the edge re-arms on a short retreat or a pause without pushing into it"
        );
        self.edge_guard = Some(guard);
    }

    /// `Local`: a step that leaves a display through a link endpoint opens the transition.
    async fn track_local(&mut self, position: &geometry::Position, motion: geometry::Point) {
        let now = self.now_ms();
        // A short retreat, or a pause without pushing into the returned edge, re-arms it even
        // when this sample crosses no link (`topology::ReturnGuard`).
        let pushing = self
            .edge_guard
            .as_ref()
            .is_some_and(|guard| guard.pushes_into_edge(motion));
        if self
            .edge_guard
            .as_mut()
            .is_some_and(|guard| !guard.blocks(position, pushing, now))
        {
            self.edge_guard = None;
        }
        // Only the owner opens leases, so only the owner reacts to an edge; a follower
        // watches its own pointer without acting on it.
        if !self.router.is_owner() || self.router.focus() != fr::FocusState::Local {
            return;
        }
        self.sample_edgefx(position).await;
        if motion.x == 0. && motion.y == 0. {
            return;
        }
        let Some((transition, size)) = self.routing_topology().and_then(|topology| {
            let transition = geometry::resolve_motion(topology, &self.node_id, position, motion)?;
            Some((
                transition,
                topology
                    .display(&self.node_id, &position.display_id)?
                    .logical_size(),
            ))
        }) else {
            self.edges.cancel();
            return;
        };
        if self.suppress_guarded_edge()
            || self.edge_guard.as_mut().is_some_and(|guard| {
                guard.blocks_crossing(position, transition.source.edge, pushing, now)
            })
        {
            self.edges.cancel();
            return;
        }
        if let Some(hit) = self.edges.consider(transition, position, size, motion, now) {
            self.open_local_edge(position, hit).await;
        }
    }

    async fn open_local_edge(
        &mut self,
        position: &geometry::Position,
        transition: geometry::Transition,
    ) {
        let now = self.now_ms();
        let target = transition.target.node;
        if target == self.node_id {
            return;
        }
        if self.manager.handle(&target).await.is_none()
            || self.transition_retry.blocked(&target, self.now_ms())
        {
            return;
        }
        self.pending_edge_guard = Some(crate::topology::ReturnGuard::after_return(
            transition.source.edge,
            position,
            self.edge_hysteresis_px,
            now,
        ));
        let entry_position = transition.target_position;
        let topology_revision = self.router.topology_revision();
        tracing::info!(
            peer = %target,
            x = entry_position.x,
            y = entry_position.y,
            "the pointer reached a link edge; asking for a transition"
        );
        self.remote_pointer = Some(entry_position.clone());
        self.remote_node = Some(target);
        self.feed(fr::Input::Local(fr::LocalInput::SwitchRequest {
            trigger: fr::SwitchTrigger::Edge,
            target,
            entry_position,
            topology_revision,
        }))
        .await;
        self.trial_departure(transition.link);
        if self.router.focus() != fr::FocusState::Preparing {
            self.edge_guard = self.pending_edge_guard.take().or(self.edge_guard.take());
        }
    }

    /// Remote: the virtual position follows the captured deltas inside the peer's display
    /// until it leaves through the entry edge (the return) or through another link (a
    /// chain).
    async fn track_remote(
        &mut self,
        motion: geometry::Point,
        diagnostic: CaptureMotionDiagnostics,
    ) {
        let (Some(node), Some(position), Some(topology)) = (
            self.remote_node,
            self.remote_pointer.clone(),
            self.routing_topology(),
        ) else {
            return;
        };
        let step = self.pointer.motion(motion, self.pointer_gain);
        let (advanced, crossing) = crate::topology::remote_step(topology, &node, &position, step);
        let Some(transition) = crossing else {
            if step.x != 0. || step.y != 0. {
                self.edges.cancel();
            }
            self.remote_pointer = Some(advanced);
            return;
        };
        let target = transition.target.node;
        if target != self.node_id {
            let Some(size) = topology
                .display(&node, &position.display_id)
                .map(|d| d.logical_size())
            else {
                return;
            };
            if self.suppress_guarded_edge() || !self.link_generations.contains_key(&target) {
                self.edges.cancel();
                self.remote_pointer = Some(advanced);
                return;
            }
            if let Some(hit) = self
                .edges
                .consider(transition, &advanced, size, step, self.now_ms())
            {
                self.chain_to(target, hit.target_position).await;
            } else {
                self.remote_pointer = Some(advanced);
            }
            return;
        }
        // Safety return to the physical source is never subject to exit policy.
        self.edges.cancel();
        let entry_position = transition.target_position;
        let attempted_x = position.x + step.x;
        let attempted_y = position.y + step.y;
        let bounds = self
            .routing_topology()
            .and_then(|t| t.display(&node, &position.display_id))
            .map(|d| d.logical_bounds);
        tracing::info!(
            batch_seq = diagnostic.batch_seq,
            remote_node = %node,
            remote_display = %position.display_id,
            previous_remote_x = position.x,
            previous_remote_y = position.y,
            new_remote_x = advanced.x,
            new_remote_y = advanced.y,
            attempted_remote_x = attempted_x,
            attempted_remote_y = attempted_y,
            source_sample_dx = motion.x,
            source_sample_dy = motion.y,
            routed_sample_dx = step.x,
            routed_sample_dy = step.y,
            batch_source_dx = diagnostic.dx,
            batch_source_dy = diagnostic.dy,
            max_abs_raw_captured_dx = diagnostic.large.then_some(diagnostic.max_abs_dx),
            max_abs_raw_captured_dy = diagnostic.large.then_some(diagnostic.max_abs_dy),
            source_edge = ?transition.source.edge,
            target_edge = ?transition.target.edge,
            target_display = %entry_position.display_id,
            target_x = entry_position.x,
            target_y = entry_position.y,
            logical_bounds_x = bounds.map(|bounds| bounds.x),
            logical_bounds_y = bounds.map(|bounds| bounds.y),
            logical_bounds_width = bounds.map(|bounds| bounds.width),
            logical_bounds_height = bounds.map(|bounds| bounds.height),
            "the pointer came back over the entry edge; returning to Local"
        );
        self.remote_pointer = None;
        self.remote_node = None;
        // Disarm the edge the pointer came home through until it leaves the band: a
        // pointer that came home sitting on the edge would otherwise resolve a fresh
        // crossing on the next sample (see `arm_return_guard`).
        self.arm_return_guard(transition.target.edge, &entry_position);
        let return_effect = self.routing_topology().and_then(|topology| {
            crate::edgefx::entry(
                topology,
                &self.node_id,
                &entry_position.display_id,
                entry_position.x,
                entry_position.y,
            )
        });
        self.leave_at_edge(entry_position.display_id).await;
        self.trial_return(transition.link);
        if let Some((update, display)) = return_effect {
            let frame = self.edgefx.push(update, &display, self.now_ms());
            self.send_edgefx(frame).await;
        }
    }

    async fn chain_to(&mut self, target: NodeId, entry: geometry::Position) {
        let display = entry.display_id.clone();
        self.pending_target = Some((target, entry, fr::SwitchTrigger::Edge));
        self.remote_pointer = None;
        self.remote_node = None;
        self.leave_at_edge(display).await;
    }

    async fn leave_at_edge(&mut self, display: geometry::DisplayId) {
        let Some((peer, _)) = self.remote_input_lease() else {
            return;
        };
        self.feed(fr::Input::Local(fr::LocalInput::SwitchRequest {
            trigger: fr::SwitchTrigger::Edge,
            target: peer,
            entry_position: geometry::Position::new(display, 0.0, 0.0),
            topology_revision: self.router.topology_revision(),
        }))
        .await;
    }

    /// Freeze each motion run before its discrete edge, not at the end of the IPC batch.
    async fn forward_capture_batch(
        &mut self,
        events: &[protocol::ipc::LocalEvent],
        diagnostic: CaptureMotionDiagnostics,
    ) {
        for segment in capture_runs(events) {
            let before = self.remote_input_lease();
            self.seed_remote_input_position();
            if let Some((peer, lease)) = before {
                self.prepare_pointer(peer, lease);
            }
            self.track_pointer(segment, diagnostic).await;
            // A crossing may end the lease halfway through the capture batch.
            if before != self.remote_input_lease() {
                self.report_input_flow(false, segment.len());
                return;
            }
            if before.is_none() {
                self.report_input_flow(false, segment.len());
                continue;
            }
            let mut frozen = freeze_capture_run(segment, self.remote_pointer.as_ref());
            self.pointer.scroll(&mut frozen);
            self.shortcuts.project(&mut frozen);
            self.forward_captured(frozen).await;
        }
    }

    fn remote_input_lease(&self) -> Option<(NodeId, fr::LeaseId)> {
        self.router
            .lease()
            .source()
            .filter(|lease| lease.state == fr::SourceState::Remote)
            .map(|lease| (lease.peer, lease.lease_id))
    }

    fn seed_remote_input_position(&mut self) {
        let Some(lease @ (peer, _)) = self.remote_input_lease() else {
            return;
        };
        if remote_seed_needed(
            self.remote_pointer.as_ref(),
            &mut self.remote_seed_lease,
            lease,
        ) {
            self.remote_pointer = self.receiver_start_position(peer);
            self.remote_node = Some(peer);
            if self.remote_pointer.is_none() {
                tracing::warn!("a remote lease has no known receiver position");
            }
        }
    }

    /// Input is already projected and timestamped before any clipboard hold.
    async fn forward_captured(&mut self, mut events: Vec<TimedInput>) {
        if events.is_empty() {
            return;
        }
        self.service_clipboard_follow(
            events
                .iter()
                .any(|(event, _)| clipboard_follow::activation(event)),
        )
        .await;
        if self.hold_clipboard_input(&mut events).await {
            return;
        }
        let Some((peer, lease_id)) = self.remote_input_lease() else {
            return;
        };
        if let Some(handle) = self.manager.handle(&peer).await {
            let event_count = events.len();
            let result = handle
                .send_timed_input(lease_id, events, ipc::clock::host_monotonic_us())
                .await;
            if let Err(error) = result {
                tracing::warn!(%error, "InputBatch admission failed");
                // Do not wait for network cleanup to restore local control.
                self.feed(fr::Input::LinkDown { peer }).await;
            } else {
                self.report_input_flow(true, event_count);
            }
        }
    }

    fn report_input_flow(&mut self, forwarded: bool, events: usize) {
        let now = Instant::now();
        if self
            .last_input_flow_log
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return;
        }
        self.last_input_flow_log = Some(now);
        if forwarded {
            tracing::info!(input_kind = "InputBatch", events, "core -> peer");
        } else {
            tracing::debug!(
                events,
                "captured input outside a remote source lease; dropped"
            );
        }
    }

    /// Core's half of scenarios S3/S4: report the loss and restart in `RECOVERY`.
    async fn on_agent_lost(&mut self) {
        self.cues.agent_lost();
        self.activity.supported = false;
        self.activity.reset(self.now_ms());
        self.portal_policy_generation = None;
        if self.agent_lost_reported {
            return;
        }
        self.discard_clipboard_input();
        self.hotkeys_agent_lost().await;
        self.edgefx.set_enabled(self.appearance.edge_effects);
        // The agent process is going away with whatever capture it held: a restarted agent
        // starts with none, so the observation must be armed again once it is back.
        self.disarm_observation();
        // The agent's last frames: the portal grants go where they always did, and nothing
        // else is thrown away (audit F7) — a `Released`/`DeadlineExpired` in the tail is what
        // finishes a release the FSM is waiting for, instead of the release guard.
        let (grants, rest) = split_agent_tail(self.agent.drain_agent_tail().await);
        for changed in grants {
            self.on_portal_grant(changed).await;
        }
        for frame in rest {
            if let Err(error) = Box::pin(self.on_agent_frame(frame)).await {
                tracing::warn!(%error, "an agent frame from the tail could not be handled");
            }
        }
        self.game_guard_signals = protocol::ipc::GameGuardSignals::default();
        self.edges
            .foreground_changed(self.node_id, &self.game_guard_signals);
        self.game_guard_logged = false;
        self.fail_clipboard_applies().await;
        self.agent_lost_reported = true;
        self.files.clipboard_supported = false;
        self.files.end_clipboard(None);
        self.keyboard.reset();
        self.active_layout.clear();
        if self.keyboard.available {
            self.keyboard.available = false;
            self.keyboard.locks_available = false;
            self.publish_local_hello().await;
        }
        if self.capabilities.image_clipboard {
            let capabilities: Vec<String> = self
                .capabilities
                .advertised()
                .into_iter()
                .filter(|name| *name != "CLIPBOARD_IMAGE")
                .map(str::to_owned)
                .collect();
            Box::pin(self.adopt_agent_capabilities(&capabilities)).await;
        }
        self.agent.stop().await;
        self.context.reset();
        self.feed(fr::Input::Agent(fr::AgentEvent::AgentLost)).await;
        if self.agent_restart_circuit.take_suspend() {
            // The machine was suspended: the frozen agent is not a broken one, so this
            // loss is not the agent's and is not counted towards the circuit.
            tracing::warn!("the agent was silent across a suspend; not counting it as a loss");
        } else if self.agent_restart_circuit.record_loss(self.wall_ms()) {
            self.open_restart_circuit("agent lost three times within 60 seconds");
            return;
        }
        tracing::warn!("agent lost; scheduling a RECOVERY restart");
        self.agent_restart_due = Some(Instant::now() + self.agent_restart_backoff);
        self.agent_restart_backoff = next_restart_backoff(self.agent_restart_backoff);
    }

    /// The `RECOVERY` restart from core's conservative ledger.
    async fn restart_agent(&mut self) {
        if self.agent_restart_circuit.is_open() {
            return;
        }
        let keys: Vec<input_model::HidKey> = self.context.recovery().keys.iter().copied().collect();
        let buttons: Vec<input_model::MouseButton> =
            self.context.recovery().buttons.iter().copied().collect();
        tracing::info!(
            keys = keys.len(),
            buttons = buttons.len(),
            "restarting the agent in RECOVERY"
        );
        match self.agent.restart_recovery(&keys, &buttons).await {
            Ok(_) => {
                self.context.recovery_complete();
                self.agent_lost_reported = false;
            }
            Err(error) => {
                tracing::error!(%error, "agent restart failed");
                if self.agent_restart_circuit.record_loss(self.wall_ms()) {
                    self.open_restart_circuit("agent restart failed three times within 60 seconds");
                } else {
                    self.agent_restart_due = Some(Instant::now() + self.agent_restart_backoff);
                    self.agent_restart_backoff = next_restart_backoff(self.agent_restart_backoff);
                }
            }
        }
    }

    fn open_restart_circuit(&mut self, reason: &str) {
        self.agent_restart_due = None;
        self.agent_degraded_reason = format!(
            "Ввод остановлен: {reason}; повтор через {} мин или «Повторить»",
            RESTART_CIRCUIT_COOLDOWN.as_secs() / 60
        );
        tracing::error!(reason, "agent restart circuit breaker opened");
    }
    async fn retry_agent(&mut self) -> protocol::ipc::OpResult {
        self.on_agent_lost().await;
        self.agent_restart_circuit.close();
        self.agent_restart_backoff = RESTART_BACKOFF;
        self.agent_restart_due = None;
        self.portal_failure = false;
        self.agent.set_portal_sessions_allowed(true);
        self.agent_degraded_reason.clear();
        self.refusal = None;
        self.portal_state.clear();
        let keys: Vec<input_model::HidKey> = self.context.recovery().keys.iter().copied().collect();
        let buttons: Vec<input_model::MouseButton> =
            self.context.recovery().buttons.iter().copied().collect();
        match self.agent.restart_recovery(&keys, &buttons).await {
            Ok(_) => {
                self.context.recovery_complete();
                self.agent_lost_reported = false;
                protocol::ipc::OpResult {
                    ok: true,
                    error_code: String::new(),
                }
            }
            Err(error) => {
                self.agent_degraded_reason = format!("manual retry failed: {error}");
                protocol::ipc::OpResult {
                    ok: false,
                    error_code: "AGENT_RETRY_FAILED".to_owned(),
                }
            }
        }
    }

    /// One CLI request.
    ///
    /// One request, one reply, one connection: the daemon reads a single line and writes a
    /// single line, so it never reads again after answering (that second read is what used
    /// to race the client's close and log every answer as a failure).
    async fn on_control(&mut self, mut stream: ctl::ClientStream) {
        let connection_id = match identity::random16() {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(%error, "cannot assign a control connection identity");
                return;
            }
        };
        let line = match ctl::read_line(&mut stream).await {
            Ok(Some(line)) => line,
            Ok(None) => {
                // A client that connected and closed without a line. Core used to drop such
                // connections without saying anything, which hid a cancelled `accept` for a
                // while (`ipc::transport::GuiListener::accept`); the warning is how the next
                // reader of the log sees it.
                tracing::warn!("a control client closed without sending a request");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read a control request");
                return;
            }
        };
        let response = self
            .handle_request(&line, LayoutSource::local("ctl", connection_id))
            .await;
        match response {
            Handled::Reply(response) => {
                let reply = response.render();
                if let Err(error) = ctl::write_line(&mut stream, &reply).await {
                    tracing::warn!(%error, "cannot answer a control request");
                }
            }
            Handled::Durable(verdict) => {
                tokio::spawn(async move {
                    let response = verdict.await.unwrap_or_else(|_| ctl::Response::Error {
                        code: "PENDING_WRITE_FAILED".to_owned(),
                        detail: "the persistence response was lost".to_owned(),
                    });
                    if let Err(error) = ctl::write_line(&mut stream, &response.render()).await {
                        tracing::warn!(%error, "cannot answer a durable control request");
                    }
                });
            }
            Handled::Deferred(verdict) => {
                let clipboard_send = line.trim_start().starts_with("clipboard-send ");
                let timeout = deferred_control_timeout(&line);
                // The loop must not block on a peer: the connection is handed to a writer that
                // waits for the coordinator's verdict and answers either way. A verdict that
                // never comes is not invented — `PENDING_VERDICT` says so, and the edit stays
                // pending on this node.
                tokio::spawn(async move {
                    let mut stream = stream;
                    let reply = match tokio::time::timeout(timeout, verdict).await {
                        Ok(Ok(response)) => response.render(),
                        Ok(Err(_)) | Err(_) if clipboard_send => ctl::Response::Error {
                            code: "CLIPBOARD_SEND_FAILED".to_owned(),
                            detail: "clipboard delivery did not complete".to_owned(),
                        }
                        .render(),
                        // The request was dropped (core is stopping) or the answer never came:
                        // both mean there is no verdict to report.
                        Ok(Err(_)) | Err(_) => ctl::Response::Error {
                            code: "PENDING_VERDICT".to_owned(),
                            detail:
                                "the coordinator verdict or its durable cleanup has not completed"
                                    .to_owned(),
                        }
                        .render(),
                    };
                    if let Err(error) = ctl::write_line(&mut stream, &reply).await {
                        tracing::warn!(%error, "cannot answer a deferred control request");
                    }
                });
            }
        }
    }

    async fn handle_request(&mut self, line: &str, source: LayoutSource) -> Handled {
        let request = match ctl::Request::parse(line) {
            Ok(request) => request,
            Err(detail) => {
                return Handled::Reply(ctl::Response::Error {
                    code: "BAD_REQUEST".to_owned(),
                    detail,
                })
            }
        };
        tracing::info!(?request, "control request");
        match request {
            ctl::Request::Ping => ctl::Response::Pong.into(),
            ctl::Request::Status => ctl::Response::Status(self.status_line().await).into(),
            ctl::Request::ClipboardHistory => {
                let rows = self
                    .clipboard_history
                    .entries()
                    .items
                    .into_iter()
                    .map(|row| {
                        format!(
                            "id={} direction={} peer={}",
                            row.id, row.direction, row.peer_name
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                ctl::Response::Status(rows).into()
            }
            ctl::Request::ClipboardSend { id, peer } => {
                match crate::command::resolve_peer(&self.trust, &peer) {
                    Ok(peer) => self.send_clipboard_history(id, peer, false).await,
                    Err(detail) => ctl::Response::Error {
                        code: "UNKNOWN_PEER".into(),
                        detail,
                    }
                    .into(),
                }
            }
            ctl::Request::UpdateAll(target) => match self.start_update_all(target).await {
                Ok(()) => ctl::Response::Status(self.update_line()),
                Err(detail) => ctl::Response::Error {
                    code: "UPDATE_REFUSED".into(),
                    detail,
                },
            }
            .into(),
            ctl::Request::UpdateStatus => ctl::Response::Status(self.update_line()).into(),
            ctl::Request::ResetPortals => self.reset_portals().await.into(),
            ctl::Request::Quit => {
                self.stopping = true;
                ctl::Response::Stopping.into()
            }
            ctl::Request::Switch(peer) => self.switch_to(&peer).await.into(),
            ctl::Request::SwitchTo(peer) => self.switch_direction(peer.as_ref()).await.into(),
            ctl::Request::Revoke(peer) => self.revoke_peer_ref(&peer).await.into(),
            ctl::Request::Claim => self.claim().await.into(),
            ctl::Request::Abandon => self.abandon().await.into(),
            ctl::Request::LayoutShow => ctl::Response::Status(self.layout_line()).into(),
            ctl::Request::LayoutEdit(path) => self.layout_edit(&path, source).await,
            ctl::Request::LayoutApply => self.layout_apply(source).await,
            ctl::Request::LayoutAuto => self.layout_auto(source).await,
            ctl::Request::PairOpen(seconds) => {
                let window_s = seconds.unwrap_or(120);
                match self.open_pairing_window(window_s) {
                    Ok(window) => ctl::Response::Status(format!(
                        "address={} attempt={} seconds={}",
                        window.address,
                        crate::command::hex16(&window.attempt_id),
                        window.seconds
                    )),
                    Err((code, detail)) => ctl::Response::Error { code, detail },
                }
                .into()
            }
            ctl::Request::PairPrompt => match self.pairing.pending_prompt(self.now_ms()) {
                Some(prompt) => prompt_response(prompt).into(),
                None => Handled::Deferred(prompt_of(self.pairing.wait_for_prompt())),
            },
            ctl::Request::PairState(attempt) => match crate::command::hex16_decode(&attempt) {
                Some(id) if self.pairing.is_pending(&id, self.now_ms()) => {
                    ctl::Response::Status("pending".to_owned()).into()
                }
                _ => ctl::Response::Error {
                    code: "PAIRING_CANCELLED".to_owned(),
                    detail: "this SAS prompt is no longer active".to_owned(),
                }
                .into(),
            },
            ctl::Request::PairAnswer { attempt, approve } => {
                match crate::command::hex16_decode(&attempt) {
                    Some(attempt) => match self.pairing.answer(&attempt, approve) {
                        Ok(verdict) => Handled::Deferred(verdict_of(verdict)),
                        Err((code, detail)) => ctl::Response::Error { code, detail }.into(),
                    },
                    None => ctl::Response::Error {
                        code: "BAD_REQUEST".to_owned(),
                        detail: "the attempt id is 32 hex characters".to_owned(),
                    }
                    .into(),
                }
            }
            ctl::Request::AskToPair { address, node_id } => {
                let result = self.start_pair_request(protocol::ipc::RequestPairing {
                    address,
                    display_name: node_id.clone(),
                    node_id,
                    supports_requests: true,
                });
                request_result(result).into()
            }
            ctl::Request::PairRequestPrompt => ctl::Response::Status(match self.request_prompt() {
                Some(prompt) => format!(
                    "requester={} name={} seconds={}",
                    crate::command::node_id_hex(&NodeId::new(
                        prompt
                            .requester_node_id
                            .as_slice()
                            .try_into()
                            .expect("validated request id")
                    )),
                    prompt.display_name,
                    prompt.seconds_remaining
                ),
                None => "none".into(),
            })
            .into(),
            ctl::Request::PairRequestStatus => ctl::Response::Status(
                self.outgoing_request()
                    .map(|request| request.state)
                    .unwrap_or_else(|| "none".into()),
            )
            .into(),
            ctl::Request::PairRequestAnswer { node_id, accept } => {
                let result = match pair_requests::parse_node(&node_id) {
                    Some(node) => self.answer_pair_request(protocol::ipc::AnswerPairingRequest {
                        requester_node_id: node.as_bytes().to_vec(),
                        accept,
                    }),
                    None => protocol::ipc::OpResult {
                        ok: false,
                        error_code: "BAD_NODE_ID".into(),
                    },
                };
                request_result(result).into()
            }
            ctl::Request::PairRequestCancel => {
                let cancelled = self.cancel_pair_request();
                ctl::Response::Status(
                    if cancelled {
                        "cancelled"
                    } else {
                        "not waiting"
                    }
                    .into(),
                )
                .into()
            }
            ctl::Request::PairWith(address) => {
                let wait = self.spawn_pair_dial(address);
                Handled::Deferred(verdict_of(wait))
            }
            ctl::Request::LayoutDiscard => {
                if let Some(completion) = self.release_layout_pending() {
                    tracing::info!("pending layout edit discarded");
                    after_pending(
                        completion,
                        ctl::Response::Status("pending=discarded".to_owned()),
                    )
                } else {
                    ctl::Response::Status("pending=none".to_owned()).into()
                }
            }
        }
    }

    /// `switch <peer>`: a manual transition out of `Local`, or back to `Local` when a
    /// lease is already active.
    ///
    /// The FSM models the manual trigger as [`fr::SwitchTrigger::Hotkey`] and treats a
    /// trigger while `Remote` as the return edge, which is what makes two invocations
    /// a full there-and-back cycle without a second verb.
    async fn switch_to(&mut self, peer: &PeerRef) -> ctl::Response {
        let target = match crate::command::resolve_peer(&self.trust, peer) {
            Ok(target) => target,
            Err(detail) => {
                return ctl::Response::Error {
                    code: "UNKNOWN_PEER".to_owned(),
                    detail,
                }
            }
        };
        // A manual switch has no edge to cross, so the entry point comes from the receiver's
        // own manifest: the centre of its primary display. This is not cosmetic — the
        // `EnterPrepare` position's `display_id` is what every later `InputBatch` of the lease
        // is stamped with (`transport::convert::batch_display_after`), so the neutral empty
        // position this used to carry blanked the whole pointer stream for the lease, and the
        // receiver refuses (or drops) batches whose display is empty (batch-2 audit).
        let entry_position = match self.receiver_start_position(target) {
            Some(position) => position,
            None => {
                tracing::warn!(
                    peer = %target,
                    "no display is known for the switch target; the transition starts without \
                     a display id"
                );
                geometry::Position::new(String::new(), 0.0, 0.0)
            }
        };
        let missing_display = entry_position.display_id.as_str().is_empty();
        if !missing_display {
            // The captured deltas integrate from here for the whole lease.
            self.remote_pointer = Some(entry_position.clone());
            self.remote_node = Some(target);
        }
        let revision = self.router.topology_revision();
        let explicit_return =
            self.router.lease().source().is_some_and(|lease| {
                lease.state == fr::SourceState::Remote && lease.peer == target
            });
        let now = self.now_ms();
        let outputs = self.router.handle(
            now,
            fr::Input::Local(fr::LocalInput::SwitchRequest {
                trigger: fr::SwitchTrigger::Hotkey,
                target,
                entry_position,
                topology_revision: revision,
            }),
        );
        if missing_display {
            // The manual-switch lookup and warning already covered this lease, including
            // an empty manifest. Do not repeat either operation on every captured batch.
            self.remote_seed_lease = self
                .router
                .lease()
                .source()
                .filter(|lease| lease.peer == target)
                .map(|lease| (lease.peer, lease.lease_id));
        }
        let refusal = outputs.iter().find_map(|output| match output {
            fr::Output::Notice(fr::Notice::SwitchRefused { reason, .. }) => {
                Some(reason.as_str().to_owned())
            }
            _ => None,
        });
        self.edges.cancel();
        self.apply(outputs).await;
        if explicit_return && refusal.is_none() {
            self.edges.require_retreat();
            self.service_clipboard_follow(true).await;
        }
        match refusal {
            Some(reason) => ctl::Response::Error {
                code: "SWITCH_REFUSED".to_owned(),
                detail: reason,
            },
            None => ctl::Response::Switched(peer.clone()),
        }
    }

    /// `switch --to local|<peer>`: make the *destination* the request, not the transition.
    ///
    /// The decision happens here, on the session loop, against the lease this node holds
    /// right now — never by observing a `status` and then issuing the toggling `switch`.
    /// That observation is exactly what turned a "return home" into a fresh crossing when the
    /// lease expired between the two commands (the three-node chain harness reproduced it):
    /// the old verb reinterprets itself from whatever state it finds.
    ///
    /// Repetition is therefore safe: `--to local` while Local, or `--to <peer>` while already
    /// Remote to that peer, leave the lease alone instead of toggling it back.
    fn release_source_local_sound(&self) {
        #[cfg(feature = "audio")]
        if let Some(audio) = &self.audio {
            audio.release_source_local_sound();
        }
    }

    async fn switch_direction(&mut self, peer: Option<&PeerRef>) -> ctl::Response {
        let Some(peer) = peer else {
            self.release_source_local_sound();
            self.pending_target = None;
            self.edges.require_retreat();
            let input = match self.router.lease() {
                fr::LeaseSlot::Idle => None,
                fr::LeaseSlot::Source(lease) if lease.state == fr::SourceState::Releasing => None,
                fr::LeaseSlot::Source(lease) if lease.state == fr::SourceState::Remote => {
                    Some(fr::LocalInput::SwitchRequest {
                        trigger: fr::SwitchTrigger::Hotkey,
                        target: lease.peer,
                        entry_position: lease.entry_position.clone(),
                        topology_revision: self.router.topology_revision(),
                    })
                }
                // `Preparing` has no committed lease to return from, and a `Receiver` slot is
                // the peer's lease: the FSM's cancellation is the one verb that ends both.
                _ => Some(fr::LocalInput::Emergency),
            };
            if let Some(input) = input {
                self.feed(fr::Input::Local(input)).await;
            }
            self.service_clipboard_follow(true).await;
            return ctl::Response::Switched(PeerRef::new("local"));
        };
        let target = match crate::command::resolve_peer(&self.trust, peer) {
            Ok(target) => target,
            Err(detail) => {
                return ctl::Response::Error {
                    code: "UNKNOWN_PEER".to_owned(),
                    detail,
                }
            }
        };
        match directional_peer_action(self.router.lease(), target, self.pending_target.is_some()) {
            DirectionalPeerAction::Stay => ctl::Response::Switched(peer.clone()),
            DirectionalPeerAction::Start => self.switch_to(peer).await,
            DirectionalPeerAction::Chain => {
                let lease = self.router.lease().source().expect("active source lease");
                let returning_peer = lease.peer;
                let return_position = lease.entry_position.clone();
                let entry_position = self
                    .receiver_start_position(target)
                    .unwrap_or_else(|| geometry::Position::new(String::new(), 0.0, 0.0));
                self.pending_target = Some((target, entry_position, fr::SwitchTrigger::Hotkey));
                self.remote_pointer = None;
                self.remote_node = None;
                self.feed(fr::Input::Local(fr::LocalInput::SwitchRequest {
                    trigger: fr::SwitchTrigger::Edge,
                    target: returning_peer,
                    entry_position: return_position,
                    topology_revision: self.router.topology_revision(),
                }))
                .await;
                ctl::Response::Switched(peer.clone())
            }
            DirectionalPeerAction::Busy => ctl::Response::Error {
                code: "SWITCH_BUSY".to_owned(),
                detail: "a destination transition is already in progress".to_owned(),
            },
        }
    }

    /// Where a transition to `peer` starts when there is no edge to cross (batch-2 audit).
    ///
    /// The peer's live manifest first (`Hello`/`DisplaysChanged`), then the configured
    /// snapshot — the same two sources `rebuild_topology` assembles the document from, but
    /// this works even when the document is unusable, which is exactly when a manual switch
    /// has nothing else to go on.
    fn receiver_start_position(&self, peer: NodeId) -> Option<geometry::Position> {
        if let Some((_, displays)) = self.peer_displays.get(&peer) {
            if let Some(position) = crate::topology::start_position(displays) {
                return Some(position);
            }
        }
        let configured = crate::topology::snapshot_peers(&self.layout, self.node_id.as_bytes());
        let displays = configured
            .into_iter()
            .find(|(node, _)| *node == peer)
            .map(|(_, displays)| displays)?;
        crate::topology::start_position(&displays)
    }

    /// `revoke <peer>` over the control channel: the GUI's revoke, with a peer reference
    /// resolved here (audit F16).
    ///
    /// The trust store, the pin set the TLS verifiers read and the live links are all this
    /// core's, so the revoke has to happen here — a CLI that edits `trust.toml` behind a
    /// running core leaves the peer trusted in memory and its link up.
    async fn revoke_peer_ref(&mut self, peer: &crate::command::PeerRef) -> ctl::Response {
        let existing = config::topology::node_id_from_hex(peer.as_str())
            .map(NodeId::new)
            .filter(|node| {
                self.trust.get(node).is_some()
                    || crate::topology::layout_has_node(&self.layout, node)
            });
        let target = match existing
            .map(Ok)
            .unwrap_or_else(|| crate::command::resolve_peer(&self.trust, peer))
        {
            Ok(target) => target,
            Err(detail) => {
                return ctl::Response::Error {
                    code: "UNKNOWN_PEER".to_owned(),
                    detail,
                }
            }
        };
        let removed_trust = self.trust.get(&target).is_some();
        let result = self.revoke_peer(target.as_bytes()).await;
        if result.ok {
            let operation = if removed_trust {
                "revoked"
            } else {
                "removed from layout"
            };
            ctl::Response::Status(format!(
                "{operation} {}",
                crate::command::node_id_hex(&target)
            ))
        } else {
            ctl::Response::Error {
                code: result.error_code,
                detail: "unpair could not complete; inspect the core log and pending layout edit"
                    .to_owned(),
            }
        }
    }

    /// `claim`: the user (GUI button, CLI, or the claim hotkey) asks this node to own
    /// the workspace.
    ///
    /// `docs/05-protocol.md`: «Владение можно заявить с любого узла» — the FSM runs the
    /// whole claim itself (`OwnerClaim`, then self-grant after `claim_grant_timeout_ms`
    /// when the current owner cannot answer). The one gate is the FSM's own
    /// `FocusRouter::effective_can_own`; this method must not repeat that check. It
    /// reports the FSM's *actual* verdict:
    ///
    /// * a local refusal is synchronous and arrives as `Notice::ClaimRefused`, mapped
    ///   to `ERR CLAIM_REFUSED <code>` (`CANNOT_OWN` when the configured policy or the
    ///   current source capability says no) — the CLI exits non-zero and the GUI gets a
    ///   failed `OpResult`;
    /// * `Response::Claimed` means "handed to the FSM": the grant, the self-grant or a
    ///   later refusal from a peer all happen asynchronously, so acceptance is not an
    ///   ownership claim.
    async fn claim(&mut self) -> ctl::Response {
        let now = self.now_ms();
        let outputs = self.router.handle(
            now,
            fr::Input::Local(fr::LocalInput::Claim {
                reason: fr::ClaimReason::User,
            }),
        );
        let refusal = outputs.iter().find_map(|output| match output {
            fr::Output::Notice(fr::Notice::ClaimRefused { code }) => {
                Some(code.map_or("refused".to_owned(), |code| format!("{code:?}")))
            }
            _ => None,
        });
        self.apply(outputs).await;
        match refusal {
            Some(detail) => ctl::Response::Error {
                code: "CLAIM_REFUSED".to_owned(),
                detail,
            },
            None => ctl::Response::Claimed,
        }
    }

    /// `abandon`: the user gives up ownership and stays a follower.
    ///
    /// The FSM releases any lease of ours before it publishes the loss
    /// (`scenarios.rs::s26_release_precedes_ownership_grant`), so the reply means the
    /// abandonment was handed over, not that every peer has seen it yet.
    async fn abandon(&mut self) -> ctl::Response {
        let now = self.now_ms();
        let outputs = self
            .router
            .handle(now, fr::Input::Local(fr::LocalInput::Abandon));
        self.apply(outputs).await;
        ctl::Response::Abandoned
    }

    /// Stores or drops a portal token the agent reported.
    ///
    /// `docs/03-architecture.md`: core owns `portal-restore.toml`, so the token is
    /// written back atomically here and never logged; a revocation drops the interface
    /// it names, and an empty grant drops everything.
    async fn on_portal_grant(&mut self, changed: protocol::ipc::PortalGrantChanged) {
        let (changed_store, note) = match (changed.grant, changed.revoked) {
            (Some(grant), false) => {
                let interface = grant.portal_interface.clone();
                let stored = self.agent.portal().accept(grant);
                (
                    stored,
                    if stored {
                        format!("portal grant received: {interface}")
                    } else {
                        format!("portal grant unchanged: {interface}")
                    },
                )
            }
            (Some(grant), true) => {
                let interface = grant.portal_interface.clone();
                let dropped = self.agent.portal().revoke(&interface);
                (dropped, format!("portal grant revoked: {interface}"))
            }
            (None, _) => {
                self.agent.portal().clear();
                (true, "portal grants cleared".to_owned())
            }
        };
        if changed_store {
            if let Err(error) = self.agent.portal().save() {
                tracing::warn!(error = error.as_str(), "cannot persist the portal tokens");
            }
        }
        let tokens = self.agent.portal().len();
        let interfaces = self.agent.portal().interfaces().join(",");
        tracing::info!(
            note = note.as_str(),
            tokens,
            interfaces = interfaces.as_str(),
            "portal token store updated"
        );
        record_portal_note(self.agent.state(), &mut self.refusal, note);
    }

    /// `reset-portals`: forget every stored token, in core and in the agent.
    ///
    /// This is the `ResetPortalGrants`/`ForgetPortalGrants` path of `docs/ipc.proto`:
    /// the agent drops its in-memory copy and the portal asks again on the next
    /// session, which is what a user wants after changing the compositor or denying a
    /// dialog by mistake.
    async fn reset_portals(&mut self) -> ctl::Response {
        self.agent.portal().clear();
        if let Err(error) = self.agent.portal().save() {
            return ctl::Response::Error {
                code: "PORTAL_STORE".to_owned(),
                detail: error,
            };
        }
        if let Err(error) = self
            .agent
            .send(Msg::ForgetPortalGrants(
                protocol::ipc::ForgetPortalGrants {},
            ))
            .await
        {
            return ctl::Response::Error {
                code: "AGENT_LOST".to_owned(),
                detail: error,
            };
        }
        self.refusal = Some("portal grants cleared".to_owned());
        tracing::info!("portal grants cleared in core and in the agent");
        ctl::Response::Status(self.status_line().await)
    }

    async fn status_line(&mut self) -> String {
        let focus = self.router.focus();
        let lease_peer = self.lease_peer();
        let owner = self.router.owner().copied();
        let node_id = crate::command::node_id_hex(&self.node_id);
        let owner_hex = owner.map(|owner| crate::command::node_id_hex(&owner));
        let peer_hex = lease_peer.map(|peer| crate::command::node_id_hex(&peer));
        let disabled = self.transition_disabled_reason();
        // The same pair the GUI's `Status` carries, so a fault-injection run can read live
        // latency with one control verb instead of a screenshot.
        let rtt = self.link_rtt(&self.manager.members().await).await;
        let status = ctl::status_line(&ctl::StatusInput {
            focus: focus.as_str(),
            role: if self.router.is_owner() {
                "owner"
            } else {
                "follower"
            },
            lease_peer: peer_hex.as_deref(),
            members: self.manager.member_count().await,
            agent: self.agent.state(),
            backend: self.backend.as_str(),
            node_id: node_id.as_str(),
            owner: owner_hex.as_deref().unwrap_or(""),
            serial: self.router.serial(),
            // The mirror of the agent's ledger: what the FSM refuses a normal transition on.
            pressed: self.router.pressed().keys().count() + self.router.pressed().buttons().count(),
            refusal: if disabled.is_empty() {
                self.refusal.as_deref().unwrap_or("")
            } else {
                disabled.as_str()
            },
            rtt: rtt.is_known().then_some((rtt.p95_us, rtt.jitter_us)),
        });
        let reason = if focus == fr::FocusState::Local {
            self.game_guard
                .reason(&self.game_guard_signals)
                .unwrap_or("none")
        } else {
            "none"
        };
        let notices = self.manager.pending_unpairs().await;
        let pending = notices
            .iter()
            .map(|notice| {
                format!(
                    "{}:{}",
                    crate::command::node_id_hex(&notice.peer),
                    notice.created_unix_secs
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{status} game_guard={} game_guard_reason={reason} clipboard_policy={} clipboard_settle_ms={} pending_unpairs={}",
            reason != "none",
            self.clipboard_settings.routing_policy.as_str(),
            self.clipboard_settings.settle_ms,
            if pending.is_empty() { "-" } else { &pending }
        )
    }
}

/// The ctl code of a layout refusal: the contract's enum name without its prefix.
///
/// The proto spells it `ERROR_CODE_LAYOUT_CONFLICT`; the CLI, the GUI and the `last_error=`
/// field of `layout show` all use the code itself, and the coordinator refuses with the same
/// word, so `ERR LAYOUT_CONFLICT …` reads the same on both sides of the link.
fn layout_refusal_code(code: protocol::wire::ErrorCode) -> String {
    code.as_str_name()
        .strip_prefix("ERROR_CODE_")
        .unwrap_or_else(|| code.as_str_name())
        .to_owned()
}

/// The sentence an editor reads when the coordinator refuses its edit.
///
/// A `LAYOUT_CONFLICT` that names the revision the coordinator is on is what «показать текущую
/// ревизию и перезагрузить документ» (`docs/05-protocol.md`, the error table) asks for: the
/// editor reloads *that* revision and writes its edit against it.
fn refusal_detail(code: protocol::wire::ErrorCode, layout_revision: u64) -> String {
    if code == protocol::wire::ErrorCode::LayoutConflict && layout_revision > 0 {
        return format!(
            "the coordinator has revision {layout_revision} applied; reload the document and \
             reapply"
        );
    }
    format!(
        "the coordinator refused the edit ({})",
        layout_refusal_code(code)
    )
}

struct GuiLayoutFence {
    pair: crate::layout::Pair,
    document: protocol::ipc::TopologyDoc,
    target: crate::layout::Pair,
}

struct PendingResolution {
    edit_id: [u8; 16],
    generation: u64,
    result: Completion,
    reply: oneshot::Sender<Completion>,
}

/// Read only settled router state: a third member's Local is not global focus.
#[cfg(feature = "audio")]
fn committed_audio_focus<I: fr::Identifiers>(
    router: &fr::FocusRouter<I>,
    local: NodeId,
) -> audio::CommittedFocus {
    let owner = matches!(
        router.ownership().state(),
        fr::OwnershipState::Owner | fr::OwnershipState::Follower
    )
    .then(|| router.owner().copied())
    .flatten()
    .filter(|_| router.serial() > 0)
    .map(|owner| (owner, router.serial()));
    let target = committed_audio_target(local, owner.map(|p| p.0), router.focus(), router.lease());
    audio::CommittedFocus {
        owner,
        active: target.map(|p| p.0),
        lease: target.and_then(|p| p.1),
        committed: target.is_some(),
    }
}

#[cfg(feature = "audio")]
fn committed_audio_target(
    local: NodeId,
    owner: Option<NodeId>,
    focus: fr::FocusState,
    lease: &fr::LeaseSlot,
) -> Option<(NodeId, Option<fr::LeaseId>)> {
    match (focus, lease) {
        (fr::FocusState::Local, fr::LeaseSlot::Idle) if owner == Some(local) => Some((local, None)),
        (fr::FocusState::Remote, fr::LeaseSlot::Source(lease))
            if owner == Some(local) && lease.state == fr::SourceState::Remote =>
        {
            Some((lease.peer, Some(lease.lease_id)))
        }
        (fr::FocusState::Remote, fr::LeaseSlot::Receiver(lease))
            if owner == Some(lease.source) && lease.state == fr::ReceiverState::Active =>
        {
            Some((local, Some(lease.lease_id)))
        }
        _ => None,
    }
}

#[cfg(all(test, feature = "audio"))]
mod audio_focus_extraction_tests {
    use super::*;

    #[test]
    fn idle_owner_is_primary_but_third_member_local_is_not() {
        let local = NodeId::new([1; 32]);
        let other = NodeId::new([2; 32]);
        for owner in [local, other] {
            let router = fr::FocusRouter::new(
                local,
                fr::Timing::default(),
                fr::SequentialIds::default(),
                fr::Capabilities::default(),
            )
            .with_persisted_ownership(3, Some((3, owner)));
            let focus = committed_audio_focus(&router, local);
            assert_eq!(focus.owner, Some((owner, 3)));
            assert_eq!(focus.active, (owner == local).then_some(local));
            assert_eq!(focus.committed, owner == local);
            assert_eq!(focus.lease, None);
        }
    }

    #[test]
    fn only_committed_remote_source_state_selects_the_receiver() {
        let local = NodeId::new([1; 32]);
        let peer = NodeId::new([2; 32]);
        let mut source = fr::SourceLease::new(
            [7; 16],
            peer,
            1,
            geometry::Position::new("d".to_owned(), 0.0, 0.0),
            0,
        );
        for state in [
            fr::SourceState::Preparing,
            fr::SourceState::Remote,
            fr::SourceState::Releasing,
            fr::SourceState::Done,
        ] {
            source.state = state;
            let lease = fr::LeaseSlot::Source(Box::new(source.clone()));
            let target = committed_audio_target(local, Some(local), lease.focus(), &lease);
            assert_eq!(
                target,
                (state == fr::SourceState::Remote).then_some((peer, Some([7; 16])))
            );
            assert_eq!(
                committed_audio_target(local, Some(local), fr::FocusState::Blocked, &lease),
                None
            );
            assert_eq!(
                committed_audio_target(local, Some(peer), lease.focus(), &lease),
                None
            );
        }
    }

    #[test]
    fn receiver_observation_requires_active_and_the_accepted_owner() {
        let local = NodeId::new([1; 32]);
        let owner = NodeId::new([2; 32]);
        let mut receiver = fr::ReceiverLease::new([8; 16], owner, 1, 0);
        for state in [
            fr::ReceiverState::Prepared,
            fr::ReceiverState::Active,
            fr::ReceiverState::Releasing,
            fr::ReceiverState::Expired,
        ] {
            receiver.state = state;
            let lease = fr::LeaseSlot::Receiver(Box::new(receiver.clone()));
            assert_eq!(
                committed_audio_target(local, Some(owner), lease.focus(), &lease),
                (state == fr::ReceiverState::Active).then_some((local, Some([8; 16])))
            );
            assert_eq!(
                committed_audio_target(local, Some(local), lease.focus(), &lease),
                None
            );
        }
    }
}

#[cfg(any(feature = "audio", test))]
fn merge_audio_capabilities(current: &mut Vec<i32>, audio: &[i32]) {
    current.retain(|bit| !matches!(bit, 16 | 17 | 18 | 19 | 20 | 23 | 24 | 25 | 26));
    for &bit in audio {
        if matches!(bit, 16 | 17 | 18 | 19 | 20 | 23 | 24 | 25 | 26) && !current.contains(&bit) {
            current.push(bit);
        }
    }
}

#[cfg(test)]
mod audio_capability_tests {
    use super::merge_audio_capabilities;

    #[test]
    fn audio_publication_preserves_other_capabilities() {
        let mut current = vec![1, 7, 16, 17, 18, 19, 20, 21, 23, 24, 25, 26];
        merge_audio_capabilities(&mut current, &[16, 18, 19, 20, 23, 24, 25, 26, 20, 99]);
        assert_eq!(current, vec![1, 7, 21, 16, 18, 19, 20, 23, 24, 25, 26]);
        merge_audio_capabilities(&mut current, &[]);
        assert_eq!(current, vec![1, 7, 21]);
    }
}

/// What one turn of the loop produced.
enum Step {
    Link(Option<LinkEvent>),
    Agent(Result<protocol::ipc::AgentFrame, String>),
    Control(Result<ctl::ClientStream, ipc::IpcError>),
    /// A GUI connected; its connection gets its own task.
    GuiClient(Result<ipc::transport::ClientStream, ipc::IpcError>),
    /// One request from a connected GUI.
    Gui,
    PreferenceSaved(Option<workspace::Edit>),
    /// One report from a pairing ceremony.
    Pairing(Option<pairing::Event>),
    /// One event from the clipboard runtime: a bound channel, a message, or a lost channel.
    Clipboard(Option<crate::clipboard::Inbound>),
    PendingResolution(Option<PendingResolution>),
    Audio(bool),
    Tick,
}

impl Step {
    fn is_input_sample(&self) -> bool {
        matches!(
            self,
            Self::Agent(Ok(protocol::ipc::AgentFrame {
                msg: Some(Msg::Captured(_) | Msg::InjectResult(_) | Msg::PhysicalPressed(_)),
                ..
            })) | Self::Link(Some(LinkEvent::Message {
                message: transport::convert::Inbound::Focus(
                    fr::Message::InputBatch { .. } | fr::Message::InjectAck { .. }
                ),
                ..
            }))
        )
    }
}

/// What one control request produced.
///
/// A reply that arrives when a pairing ceremony reaches the step it names.
///
/// The `pair-*` verbs cannot answer at once — the window is opened here and the peer drives it
/// from its own node — so the caller is handed a channel and the loop's `Deferred` writer
/// answers it whenever the ceremony gets there, bounded by the pairing window and
/// control-channel grace period in [`deferred_control_timeout`].
fn verdict_of(verdict: oneshot::Receiver<pairing::Verdict>) -> oneshot::Receiver<ctl::Response> {
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let response = match verdict.await {
            Ok(Ok(())) => ctl::Response::Status("paired".to_owned()),
            Ok(Err((code, detail))) => ctl::Response::Error { code, detail },
            Err(_) => ctl::Response::Error {
                code: "PAIRING_GONE".to_owned(),
                detail: "the ceremony ended before it could answer".to_owned(),
            },
        };
        let _ = sender.send(response);
    });
    receiver
}

/// The `pair-prompt` reply: the six digits, and everything needed to answer them.
fn prompt_of(prompt: oneshot::Receiver<pairing::Prompt>) -> oneshot::Receiver<ctl::Response> {
    let (sender, receiver) = oneshot::channel();
    tokio::spawn(async move {
        let response = match prompt.await {
            Ok(prompt) => prompt_response(&prompt),
            Err(_) => ctl::Response::Error {
                code: "PAIRING_GONE".to_owned(),
                detail: "the window closed before a peer appeared".to_owned(),
            },
        };
        let _ = sender.send(response);
    });
    receiver
}

fn prompt_response(prompt: &pairing::Prompt) -> ctl::Response {
    ctl::Response::Status(format!(
        "sas={} peer={} ceremony={} address={} sas_ceremony_version={}",
        prompt.sas_code,
        prompt.peer_name,
        crate::command::hex16(&prompt.ceremony_id),
        prompt.address.as_deref().unwrap_or_default(),
        prompt.sas_ceremony_version
    ))
}

fn after_layout_ack(
    manager: Arc<LinkManager>,
    completion: oneshot::Receiver<Completion>,
    peer: NodeId,
    revision: u64,
) {
    tokio::spawn(async move {
        if matches!(completion.await, Ok(Ok(()))) {
            if let Some(handle) = manager.handle(&peer).await {
                let _ = handle
                    .send_layout(transport::convert::LayoutMessage::TopologyApplied {
                        revision,
                        request_nonce: 0,
                    })
                    .await;
            }
        }
    });
}

fn after_layout_publication(
    manager: Arc<LinkManager>,
    completion: oneshot::Receiver<Completion>,
    pending: Option<oneshot::Receiver<Completion>>,
    current: impl Fn() -> bool + Send + 'static,
    document: protocol::wire::Topology,
    peer_reply: Option<(NodeId, u64)>,
    response: ctl::Response,
) -> Handled {
    let (send, receive) = oneshot::channel();
    tokio::spawn(async move {
        let outcome = match completion.await {
            Ok(Ok(())) => {
                if let Some(pending) = pending {
                    match pending.await {
                        Ok(Ok(())) | Ok(Err(CompletionError::Superseded)) => {}
                        Ok(Err(CompletionError::Io(detail))) => {
                            let _ = send.send(ctl::Response::Error {
                                code: "PENDING_WRITE_FAILED".to_owned(),
                                detail,
                            });
                            return;
                        }
                        Err(_) => {
                            let _ = send.send(ctl::Response::Error {
                                code: "PENDING_WRITE_FAILED".to_owned(),
                                detail: "the persistence worker stopped".to_owned(),
                            });
                            return;
                        }
                    }
                }
                if let Some((peer, request_nonce)) = peer_reply {
                    if let Some(handle) = manager.handle(&peer).await {
                        let _ = handle
                            .send_layout(transport::convert::LayoutMessage::TopologyApplied {
                                revision: document.revision,
                                request_nonce,
                            })
                            .await;
                    }
                }
                if current() && crate::topology::validate_wire(&document).is_ok() {
                    for peer in manager.members().await {
                        if !current() {
                            break;
                        }
                        if let Some(handle) = manager.handle(&peer).await {
                            if !current() {
                                break;
                            }
                            let _ = handle
                                .send_layout(transport::convert::LayoutMessage::Topology(
                                    document.clone(),
                                ))
                                .await;
                        }
                    }
                }
                response
            }
            Ok(Err(CompletionError::Superseded)) => {
                if let Some((peer, request_nonce)) = peer_reply {
                    if let Some(handle) = manager.handle(&peer).await {
                        let _ = handle
                            .send_layout(transport::convert::LayoutMessage::Error {
                                code: protocol::wire::ErrorCode::LayoutConflict,
                                request_nonce,
                                layout_revision: 0,
                            })
                            .await;
                    }
                }
                ctl::Response::Error {
                    code: "LAYOUT_CONFLICT".to_owned(),
                    detail: "the layout edit was superseded".to_owned(),
                }
            }
            Ok(Err(CompletionError::Io(detail))) => ctl::Response::Error {
                code: "LAYOUT_WRITE_FAILED".to_owned(),
                detail,
            },
            Err(_) => ctl::Response::Error {
                code: "LAYOUT_WRITE_FAILED".to_owned(),
                detail: "the persistence worker stopped".to_owned(),
            },
        };
        let _ = send.send(outcome);
    });
    Handled::Durable(receive)
}

fn after_pending(completion: oneshot::Receiver<Completion>, response: ctl::Response) -> Handled {
    let (send, receive) = oneshot::channel();
    tokio::spawn(async move {
        let _ = send.send(pending_response(completion, response).await);
    });
    Handled::Durable(receive)
}

async fn pending_response(
    completion: oneshot::Receiver<Completion>,
    response: ctl::Response,
) -> ctl::Response {
    match completion.await {
        Ok(Ok(())) => response,
        Ok(Err(CompletionError::Superseded)) => ctl::Response::Error {
            code: "LAYOUT_CONFLICT".to_owned(),
            detail: "the pending layout operation was superseded".to_owned(),
        },
        Ok(Err(CompletionError::Io(detail))) => ctl::Response::Error {
            code: "PENDING_WRITE_FAILED".to_owned(),
            detail,
        },
        Err(_) => ctl::Response::Error {
            code: "PENDING_WRITE_FAILED".to_owned(),
            detail: "the persistence worker stopped".to_owned(),
        },
    }
}

fn after_pending_forward(
    manager: Arc<LinkManager>,
    owner: NodeId,
    message: transport::convert::LayoutMessage,
    completion: oneshot::Receiver<Completion>,
    verdict: oneshot::Receiver<ctl::Response>,
) -> Handled {
    let (send, receive) = oneshot::channel();
    tokio::spawn(async move {
        let saved = pending_response(completion, ctl::Response::Status(String::new())).await;
        if let ctl::Response::Error { .. } = saved {
            let _ = send.send(saved);
            return;
        }
        let sent = match manager.handle(&owner).await {
            Some(handle) => handle.send_layout(message).await.is_ok(),
            None => false,
        };
        let result = if !sent {
            ctl::Response::Error {
                code: "NO_COORDINATOR".to_owned(),
                detail: "the coordinator is unreachable; the edit is kept as pending".to_owned(),
            }
        } else {
            match tokio::time::timeout(Duration::from_secs(2), verdict).await {
                Ok(Ok(response)) => response,
                _ => ctl::Response::Error {
                    code: "PENDING_VERDICT".to_owned(),
                    detail: "the coordinator verdict or its durable cleanup has not completed"
                        .to_owned(),
                },
            }
        };
        let _ = send.send(result);
    });
    Handled::Durable(receive)
}

/// A `layout edit`/`layout apply` on a follower is not answered by the node that read the
/// line: only the coordinator's CAS knows the verdict, so the connection is handed the pair of
/// [`oneshot::Receiver`] and the timeout instead of an invented answer.
enum Handled {
    /// The answer is known here and now.
    Reply(ctl::Response),
    /// The coordinator was asked; the verdict is on its way.
    Deferred(oneshot::Receiver<ctl::Response>),
    /// The sidecar must finish before the reply can claim it is durable.
    Durable(oneshot::Receiver<ctl::Response>),
}

impl From<ctl::Response> for Handled {
    fn from(response: ctl::Response) -> Self {
        Handled::Reply(response)
    }
}

/// One layout request whose verdict has not arrived.
struct LayoutRequest {
    /// The document the request carried.
    ///
    /// An applied verdict releases the pending slot only when the slot still holds *this*
    /// document: a newer edit that arrived while the request was in flight is not thrown away.
    layout_toml: String,
    pending_generation: u64,
    /// The applied pair the editor based the document on.
    expected: crate::layout::Pair,
    /// Where the connection that asked is waiting.
    verdict: oneshot::Sender<ctl::Response>,
    /// When the request was registered, on the loop's `now_ms` clock.
    at_ms: u64,
}

/// How long a layout request may wait for its verdict (batch-2 audit).
///
/// The verdict travels one link round trip; a request whose answer has not arrived in this
/// long is not going to get one (the peer died mid-CAS, or the answer was dropped as
/// nobody's), and the entry — with its copy of the whole document — used to stay in the map
/// for the life of the process.
const LAYOUT_REQUEST_TTL_MS: u64 = 30_000;

/// Keeps the layout requests a verdict can still arrive for (batch-2 audit).
///
/// Age, and only age. A coordinator answers a forwarded edit one hop later, always after the
/// control channel that asked has already given up (`LAYOUT_VERDICT_TIMEOUT` is two seconds,
/// the answer is whatever the peer's CAS takes); that late answer is the *only* thing that
/// releases the pending edit (`deliver_layout_verdict`). Dropping the entry when the waiter
/// closed — the previous rule — left the user holding a `layout.pending.toml` for a document
/// the coordinator had already applied, and the next apply on it was refused with
/// `LAYOUT_CONFLICT`. Returns how many were dropped.
fn prune_layout_requests(requests: &mut HashMap<u64, LayoutRequest>, now_ms: u64) -> usize {
    let before = requests.len();
    requests.retain(|_, request| now_ms.saturating_sub(request.at_ms) <= LAYOUT_REQUEST_TTL_MS);
    before - requests.len()
}

/// The FSM's timers on the loop's millisecond clock.
#[derive(Default)]
struct Timers {
    deadlines: BTreeMap<fr::Timer, u64>,
}

impl Timers {
    fn arm(&mut self, timer: fr::Timer, deadline_ms: u64) {
        self.deadlines.insert(timer, deadline_ms);
    }

    fn cancel(&mut self, timer: fr::Timer) {
        self.deadlines.remove(&timer);
    }

    /// The timer the loop must service first: the earliest deadline, with the timer name
    /// as a deterministic tie-break (`Session::next_deadline` uses this to bound its sleep,
    /// so a name-ordered map must not decide it).
    fn next(&self) -> Option<(fr::Timer, u64)> {
        self.deadlines
            .iter()
            .min_by(|left, right| left.1.cmp(right.1).then_with(|| left.0.cmp(right.0)))
            .map(|(timer, deadline)| (*timer, *deadline))
    }

    /// Every timer whose deadline has passed, removed from the wheel.
    fn due(&mut self, now_ms: u64) -> Vec<fr::Timer> {
        let due: Vec<fr::Timer> = self
            .deadlines
            .iter()
            .filter(|(_, deadline)| **deadline <= now_ms)
            .map(|(timer, _)| *timer)
            .collect();
        for timer in &due {
            self.deadlines.remove(timer);
        }
        due
    }
}

/// Splits the frames a dying agent left behind (audit F7).
///
/// The portal grants are the ones core persists and must be reported before the channel is
/// dropped; **every other frame keeps its normal meaning** and is handed to the session —
/// throwing the tail away left the FSM waiting for a `Released` that had already arrived, so
/// the transition only finished when the release guard expired. An empty frame carries no
/// message and is dropped here, which is what the live loop does with it too.
fn split_agent_tail(
    frames: Vec<protocol::ipc::AgentFrame>,
) -> (
    Vec<protocol::ipc::PortalGrantChanged>,
    Vec<protocol::ipc::AgentFrame>,
) {
    let mut grants = Vec::new();
    let mut rest = Vec::new();
    for frame in frames {
        match frame.msg {
            Some(Msg::PortalGrant(changed)) => grants.push(changed),
            Some(_) => rest.push(frame),
            None => {}
        }
    }
    (grants, rest)
}

/// Whether this batch needs the receiver-manifest fallback and its diagnostic.
fn remote_seed_needed(
    pointer: Option<&geometry::Position>,
    attempted: &mut Option<(NodeId, fr::LeaseId)>,
    lease: (NodeId, fr::LeaseId),
) -> bool {
    if pointer.is_some() || *attempted == Some(lease) {
        return false;
    }
    *attempted = Some(lease);
    true
}

#[cfg(test)]
mod manual_seed_tests {
    use super::*;

    #[test]
    fn a_manual_switchs_failed_lookup_is_not_repeated_by_captured_batches() {
        let lease = (NodeId::new([2; 32]), [3; 16]);
        // switch_to has already queried the manifests and emitted its warning.
        let mut attempted = Some(lease);
        let mut lookups_and_warnings = 1;
        for _ in 0..100 {
            if remote_seed_needed(None, &mut attempted, lease) {
                lookups_and_warnings += 1;
            }
        }
        assert_eq!(lookups_and_warnings, 1);
    }
}

#[cfg(test)]
mod remote_seed_tests {
    use super::*;

    #[test]
    fn an_empty_receiver_manifest_is_looked_up_and_warned_once_per_lease() {
        let peer = NodeId::new([2; 32]);
        let lease = (peer, [3; 16]);
        let mut attempted = None;
        let mut manifest_lookups = 0;
        let mut warnings = 0;
        for _ in 0..100 {
            if remote_seed_needed(None, &mut attempted, lease) {
                // The production branch performs both operations even when lookup fails.
                manifest_lookups += 1;
                warnings += 1;
            }
        }
        assert_eq!(manifest_lookups, 1);
        assert_eq!(warnings, 1);
        assert!(remote_seed_needed(None, &mut attempted, (peer, [4; 16])));
        assert!(!remote_seed_needed(None, &mut attempted, (peer, [4; 16])));
        attempted = None; // A fresh display report permits one more lookup.
        assert!(remote_seed_needed(None, &mut attempted, (peer, [4; 16])));
        let pointer = geometry::Position::new("DP-1", 960.0, 540.0);
        assert!(!remote_seed_needed(Some(&pointer), &mut attempted, lease));
    }
}

/// Revalidates an edited layout document (KVM-072: the coordinator validates the whole
/// document; ADR-013 rejected merging rows for exactly that reason).
///
/// The document is the `[topology]` shape, so it parses as the same struct the configuration
/// uses. An otherwise empty document is meaningful only when it explicitly forgets
/// members: removing the last peer must work before any display has been reported.
pub(crate) fn parse_layout_toml(layout_toml: &str) -> Result<config::TopologyConfig, String> {
    let parsed: config::TopologyConfig =
        toml::from_str(layout_toml).map_err(|error| format!("layout_toml: {error}"))?;
    if parsed
        .forgotten_nodes
        .iter()
        .any(|node| config::topology::node_id_from_hex(node).is_none())
    {
        return Err("layout_toml: invalid forgotten node id".to_owned());
    }
    if parsed.displays.is_empty() && parsed.links.is_empty() && parsed.forgotten_nodes.is_empty() {
        return Err("layout_toml: a document with neither displays nor links".to_owned());
    }
    Ok(parsed)
}

#[cfg(test)]
mod layout_request_tests {
    use super::*;

    fn request(at_ms: u64) -> (LayoutRequest, oneshot::Receiver<ctl::Response>) {
        let (verdict, receiver) = oneshot::channel();
        (
            LayoutRequest {
                layout_toml: "links = []".to_owned(),
                pending_generation: 0,
                expected: crate::layout::Pair::NONE,
                verdict,
                at_ms,
            },
            receiver,
        )
    }

    /// Batch-2 audit: the map (and its copy of the whole document) cannot grow for the life of
    /// the process — the TTL alone bounds it, and a request whose waiter gave up is kept until
    /// then, because a late verdict is still the only thing that releases the pending edit.
    #[test]
    fn a_layout_request_survives_its_waiter_up_to_the_ttl() {
        let now = 100_000u64;
        let mut requests = HashMap::new();
        let (fresh, _alive) = request(now - LAYOUT_REQUEST_TTL_MS);
        let (stale, _alive) = request(now - LAYOUT_REQUEST_TTL_MS - 1);
        let (abandoned, gone) = request(now);
        drop(gone);
        requests.insert(1, fresh);
        requests.insert(2, stale);
        requests.insert(3, abandoned);

        assert_eq!(
            prune_layout_requests(&mut requests, now),
            1,
            "only the expired request is dropped"
        );
        assert!(
            requests.contains_key(&3),
            "the abandoned request still waits for the verdict that releases the edit"
        );
        assert!(
            requests.contains_key(&1),
            "the request at the ttl boundary is still waiting for its verdict"
        );
    }
}

#[cfg(test)]
mod agent_tail_tests {
    use super::*;
    use protocol::ipc::agent_frame::Msg;

    fn frame(msg: Msg) -> protocol::ipc::AgentFrame {
        protocol::ipc::AgentFrame {
            msg: Some(msg),
            ..Default::default()
        }
    }

    /// Audit F7: the frames an agent left behind are never thrown away.
    ///
    /// `drain_portal_grants` kept only the portal grants, so a `Released`/`DeadlineExpired`
    /// that arrived just before the agent died was consumed and dropped: the FSM waited for a
    /// release it had already been sent, and only the release guard finished the transition.
    #[test]
    fn a_dying_agents_tail_keeps_every_non_portal_frame() {
        let (grants, rest) = split_agent_tail(vec![
            frame(Msg::PortalGrant(
                protocol::ipc::PortalGrantChanged::default(),
            )),
            frame(Msg::Released(protocol::ipc::Released::default())),
            frame(Msg::DeadlineExpired(
                protocol::ipc::DeadlineExpired::default(),
            )),
            frame(Msg::Pong(protocol::ipc::Pong { nonce: 7 })),
        ]);
        assert_eq!(grants.len(), 1, "the portal grant is reported");
        assert_eq!(
            rest.len(),
            3,
            "the released, the deadline and the pong keep their meaning: {rest:?}"
        );
        assert!(
            rest.iter()
                .any(|frame| matches!(frame.msg, Some(Msg::Released(_)))),
            "the release the FSM is waiting for survives"
        );
    }
}

#[cfg(test)]
mod timer_tests {
    use super::*;
    use ipc::clock::ManualClock;

    #[test]
    fn losses_spread_over_the_window_in_wall_time_do_not_open_the_circuit() {
        // The three losses of `target/live-e2e/agent-lost-20261013T1800Z`: 137 s and
        // 158 s apart on the wall clock (296 s in all), with the machine asleep in
        // between. `CLOCK_MONOTONIC` — the clock the old window was measured on — barely
        // moved across those sleeps (20 s and 23 s of it, from the logs), which is what
        // made the old code read them as "three losses within 60 seconds". The losses are
        // recorded directly here, so the test is about the window's clock and not about
        // the suspend classification (that is `a_suspend_is_not_a_loss_of_the_agent`).
        let mut clock = ManualClock::new();
        let mut watch = RestartWatch::new();
        assert!(!watch.record_loss(clock.wall_ms()));
        clock.suspend(137_000);
        assert!(!watch.record_loss(clock.wall_ms()));
        clock.suspend(158_000);
        assert!(
            !watch.record_loss(clock.wall_ms()),
            "296 s of wall time passed between the three losses"
        );
        assert!(!watch.is_open());
    }

    #[test]
    fn losses_inside_the_window_open_the_circuit_and_the_cool_down_closes_it() {
        let mut clock = ManualClock::new();
        let mut watch = RestartWatch::new();
        assert!(!watch.record_loss(clock.wall_ms()));
        clock.advance(10_000);
        assert!(!watch.record_loss(clock.wall_ms()));
        clock.advance(10_000);
        assert!(
            watch.record_loss(clock.wall_ms()),
            "three in twenty seconds"
        );
        assert!(watch.is_open());

        // Still inside the cool-down: nothing has closed it yet.
        clock.advance(RESTART_CIRCUIT_COOLDOWN.as_millis() as u64 - 1);
        assert!(!watch.close_if_cooled(clock.wall_ms()));
        assert!(watch.is_open(), "still inside the cool-down");

        // One millisecond later it closes itself, so the agent is retried.
        clock.advance(1);
        assert!(watch.close_if_cooled(clock.wall_ms()));
        assert!(!watch.is_open());
        assert!(
            !watch.close_if_cooled(clock.wall_ms()),
            "closing a closed circuit is a no-op"
        );

        // The losses went with it: a fresh pair does not re-open it.
        assert!(!watch.record_loss(clock.wall_ms()));
        clock.advance(1_000);
        assert!(!watch.record_loss(clock.wall_ms()));
        assert!(!watch.is_open());
    }

    #[test]
    fn a_suspend_is_not_a_loss_of_the_agent() {
        // `Session::observe_clock` samples the two clocks once a turn and calls
        // `on_suspend`; `Session::on_agent_lost` then declines to count the loss. Three
        // such losses must not read as a crash loop.
        let mut clock = ManualClock::new();
        let mut detector = SuspendDetector::new(clock.monotonic_ms(), clock.wall_ms(), 2_000);
        let mut watch = RestartWatch::new();
        for _ in 0..RESTART_CIRCUIT_FAILURES {
            clock.suspend(130_000);
            assert!(
                detector
                    .observe(clock.monotonic_ms(), clock.wall_ms())
                    .is_some_and(|slept| slept >= 130_000),
                "wall time ran while the monotonic clock did not"
            );
            watch.on_suspend();
            let opened = !watch.take_suspend() && watch.record_loss(clock.wall_ms());
            assert!(!opened, "the silence across a suspend is not the agent's");
            // Ordinary time again, and the agent answers.
            clock.advance(1_000);
            assert_eq!(
                detector.observe(clock.monotonic_ms(), clock.wall_ms()),
                None
            );
            watch.on_frame();
        }
        assert!(!watch.is_open(), "three suspends are not three losses");

        // The same three losses *without* a suspend behind them are the agent's.
        let mut clock = ManualClock::new();
        let mut watch = RestartWatch::new();
        for _ in 0..RESTART_CIRCUIT_FAILURES {
            clock.advance(1_000);
            watch.record_loss(clock.wall_ms());
        }
        assert!(watch.is_open());
    }

    #[test]
    fn restart_policy_stops_retries_instead_of_spawning_a_ten_second_storm() {
        let mut clock = ManualClock::new();
        let mut watch = RestartWatch::new();
        let mut backoff = RESTART_BACKOFF;
        let mut automatic_spawns = 0;
        while !watch.record_loss(clock.wall_ms()) && clock.monotonic_ms() < 10_000 {
            clock.advance(backoff.as_millis() as u64);
            automatic_spawns += 1;
            backoff = next_restart_backoff(backoff);
        }
        assert_eq!(automatic_spawns, 2);
        assert!(clock.monotonic_ms() < 10_000);
        assert_eq!(backoff, Duration::from_secs(2));
        assert!(watch.is_open(), "the third loss inside the window stops it");
    }

    #[test]
    fn restart_backoff_doubles_and_caps_at_eight_seconds() {
        let delays = (0..5)
            .scan(RESTART_BACKOFF, |current, _| {
                let next = *current;
                *current = next_restart_backoff(next);
                Some(next)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            delays,
            vec![
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
            ]
        );
        assert_eq!(
            next_restart_backoff(Duration::from_secs(8)),
            Duration::from_secs(8)
        );
    }

    #[test]
    fn a_timer_fires_once_at_its_deadline() {
        let mut timers = Timers::default();
        timers.arm(fr::Timer::PrepareTimeout, 100);

        assert!(timers.due(99).is_empty(), "not yet due");
        assert_eq!(timers.due(100).to_vec(), vec![fr::Timer::PrepareTimeout]);
        assert!(
            timers.due(1_000).is_empty(),
            "a fired timer is removed from the wheel"
        );
        assert_eq!(timers.next(), None);
    }

    #[test]
    fn cancelling_removes_a_timer_and_re_arming_moves_its_deadline() {
        let mut timers = Timers::default();
        timers.arm(fr::Timer::ReleaseGuard, 500);
        assert_eq!(timers.next(), Some((fr::Timer::ReleaseGuard, 500)));

        timers.cancel(fr::Timer::ReleaseGuard);
        assert_eq!(timers.next(), None);
        assert!(timers.due(10_000).is_empty());

        // Cancelling something that was never armed is a no-op.
        timers.cancel(fr::Timer::ClaimGrant);
        assert_eq!(timers.next(), None);

        timers.arm(fr::Timer::ClaimGrant, 600);
        timers.arm(fr::Timer::ClaimGrant, 900);
        assert_eq!(
            timers.next(),
            Some((fr::Timer::ClaimGrant, 900)),
            "re-arming replaces the deadline"
        );
        assert!(timers.due(600).is_empty(), "the old deadline is gone");
        assert_eq!(timers.due(900).to_vec(), vec![fr::Timer::ClaimGrant]);
    }

    #[test]
    fn several_timers_fire_in_one_turn_and_leave_the_future_ones_armed() {
        let mut timers = Timers::default();
        timers.arm(fr::Timer::PrepareTimeout, 100);
        timers.arm(fr::Timer::ReceiverChallenge, 100);
        timers.arm(fr::Timer::ReceiverLeaseDeadline, 900);

        let mut due = timers.due(100);
        due.sort_by_key(|timer| format!("{timer:?}"));
        assert_eq!(
            due,
            vec![fr::Timer::PrepareTimeout, fr::Timer::ReceiverChallenge]
        );
        assert_eq!(
            timers.next(),
            Some((fr::Timer::ReceiverLeaseDeadline, 900)),
            "the future timer stays armed"
        );
    }

    /// `next()` feeds `Session::next_deadline`, whose contract is «When the loop must wake
    /// next»: the earliest deadline, whatever the timer's name is.
    #[test]
    fn the_next_wakeup_is_the_earliest_deadline_not_the_first_timer_name() {
        let mut timers = Timers::default();
        // `PrepareTimeout` sorts first in `fr::Timer`, but its deadline is the later one.
        timers.arm(fr::Timer::PrepareTimeout, 400);
        timers.arm(fr::Timer::ReceiverChallenge, 20);

        assert_eq!(
            timers.next(),
            Some((fr::Timer::ReceiverChallenge, 20)),
            "a wheel keyed by timer name must still report the earliest deadline"
        );
    }
    #[test]
    fn an_agent_ready_event_clears_stale_status_and_triggers_a_display_query() {
        let mut refusal =
            Some("portal grant received: org.freedesktop.portal.RemoteDesktop".to_owned());
        let mut degraded = "previous portal failure".to_owned();
        assert!(!accept_agent_ready(
            &fr::AgentEvent::Ready { lease_id: [0; 16] },
            &mut refusal,
            &mut degraded,
        ));
        assert!(
            refusal.is_some(),
            "a lease acknowledgment is not a fresh agent"
        );
        assert!(accept_agent_ready(
            &fr::AgentEvent::AgentReady,
            &mut refusal,
            &mut degraded,
        ));
        assert!(refusal.is_none());
        assert!(degraded.is_empty());
        for note in ["portal grant received", "portal grant unchanged"] {
            record_portal_note(
                crate::command::AgentState::Ready,
                &mut refusal,
                note.to_owned(),
            );
            assert!(
                refusal.is_none(),
                "a grant after Ready must not restore a refusal"
            );
        }
    }
}

fn source_owner_may_capture_injected(dev_flag: bool, is_owner: bool) -> bool {
    dev_flag && is_owner
}

#[cfg(test)]
mod dev_capture_tests {
    use super::source_owner_may_capture_injected;

    #[test]
    fn external_injection_requires_both_dev_flag_and_source_ownership() {
        assert!(!source_owner_may_capture_injected(false, true));
        assert!(!source_owner_may_capture_injected(true, false));
        assert!(source_owner_may_capture_injected(true, true));
    }

    #[test]
    fn portal_activation_on_a_follower_releases_without_a_source_transition() {
        let node = geometry::NodeId::new([1; 32]);
        let peer = config::peer_reference(&[2; 32]);
        let config = config::Config::from_str(&format!(
            r#"
config_version = 2
[[topology.displays]]
node = "self"
id = "local"
logical = [0, 0, 1920, 1080]
primary = true
[[topology.displays]]
node = "{peer}"
id = "remote"
logical = [0, 0, 1920, 1080]
primary = true
[[topology.links]]
id = "right"
from = {{ node = "self", display = "local", edge = "right", start = 0, end = 1080 }}
to = {{ node = "{peer}", display = "remote", edge = "left", start = 0, end = 1080 }}
bidirectional = true
"#
        ))
        .expect("valid configuration");
        let local = crate::topology::snapshot_displays(&config.topology, node.as_bytes());
        let peers = crate::topology::snapshot_peers(&config.topology, node.as_bytes());
        let topology = crate::topology::build(&crate::topology::Documents {
            local_node_id: *node.as_bytes(),
            topology: &config.topology,
            local_displays: &local,
            peer_displays: &peers,
        })
        .expect("configured link")
        .topology;
        let activation = protocol::ipc::PortalActivation {
            position: Some(protocol::ipc::PointerAbs {
                display_id: String::new(),
                x: 1919.0,
                y: 540.0,
            }),
            edge: protocol::ipc::PortalEdge::Right as i32,
        };
        assert!(super::portal_activation_plan(
            Some(&topology),
            &node,
            true,
            focus_router::FocusState::Local,
            Some(&activation)
        )
        .is_ok());
        let action = super::portal_activation_plan(
            Some(&topology),
            &node,
            false,
            focus_router::FocusState::Local,
            Some(&activation),
        );
        assert_eq!(
            action,
            Err(protocol::ipc::EndCapture {
                lease_id: Vec::new(),
                replay_buffered_locally: true,
            })
        );
    }
}

/// Whether a peer's display report replaces the snapshot the receiver holds.
///
/// The revision is the peer's own counter of its display *set*, and it restarts at 1 whenever the
/// peer restarts — so an *equal* revision carrying a different set is the peer coming back,
/// typically its first report from a build that finally knows its native modes. Refusing it
/// would leave the receiver on the older, poorer snapshot for as long as the peer's set does not
/// change (`≈ 1745×1091` instead of `1920×1200 · 110%`). A strictly older revision is still
/// reordered traffic, and an empty report never wipes a set the receiver already has.
fn display_report_supersedes(
    held: Option<&(u64, Vec<protocol::wire::Display>)>,
    revision: u64,
    displays: &[protocol::wire::Display],
) -> bool {
    let Some((known, known_displays)) = held else {
        return true;
    };
    if displays.is_empty() && !known_displays.is_empty() {
        return false;
    }
    revision > *known || (revision == *known && known_displays.as_slice() != displays)
}

#[cfg(test)]
mod display_report_tests {
    use super::*;

    fn display(id: &str, native_known: bool) -> protocol::wire::Display {
        protocol::wire::Display {
            id: id.to_owned(),
            native_known,
            ..Default::default()
        }
    }

    #[test]
    fn a_restarted_peer_heals_the_snapshot_the_receiver_holds() {
        let stale = (1u64, vec![display("zone-0", false)]);
        let fresh = vec![display("zone-0", true)];
        // The peer is back and counts from one again: its new metadata must win.
        assert!(display_report_supersedes(Some(&stale), 1, &fresh));
        // A repeat, a reordered report and an empty one never replace what is held.
        assert!(!display_report_supersedes(Some(&stale), 1, &stale.1));
        assert!(!display_report_supersedes(Some(&stale), 0, &fresh));
        assert!(!display_report_supersedes(Some(&stale), 2, &[]));
        // A newer revision wins, and the first report of a peer is always taken.
        assert!(display_report_supersedes(Some(&stale), 2, &fresh));
        assert!(display_report_supersedes(None, 1, &fresh));
    }
}

#[cfg(test)]
mod game_guard_tests {
    use super::*;

    #[test]
    fn suppressed_edge_stays_idle_explicit_switch_prepares_and_emergency_releases() {
        let node = NodeId::new([1; 32]);
        let peer = NodeId::new([2; 32]);
        let caps = fr::Capabilities {
            capture: true,
            inject: true,
            absolute_pointer: true,
            emergency_hotkey: true,
        };
        let mut router = fr::FocusRouter::new(
            node,
            fr::Timing::default(),
            fr::SequentialIds::default(),
            caps,
        )
        .with_persisted_ownership(1, Some((1, node)));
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
                peer,
                hello: fr::PeerHello {
                    can_own: true,
                    capabilities: caps,
                    owner_serial: 1,
                    owner: Some(node),
                },
            },
        );
        let policy = config::game_guard::GameGuardConfig::default();
        let signals = protocol::ipc::GameGuardSignals {
            available: true,
            fullscreen: true,
            ..Default::default()
        };
        for trigger in [fr::SwitchTrigger::Edge, fr::SwitchTrigger::Hotkey] {
            if !policy.suppress(&signals, trigger == fr::SwitchTrigger::Edge) {
                router.handle(
                    1,
                    fr::Input::Local(fr::LocalInput::SwitchRequest {
                        trigger,
                        target: peer,
                        entry_position: geometry::Position::new("remote", 2.0, 300.0),
                        topology_revision: 0,
                    }),
                );
            }
            if trigger == fr::SwitchTrigger::Edge {
                assert!(matches!(router.lease(), fr::LeaseSlot::Idle));
                assert_eq!(router.focus(), fr::FocusState::Local);
            } else {
                assert_eq!(router.focus(), fr::FocusState::Preparing);
            }
        }
        router.handle(2, fr::Input::Local(fr::LocalInput::Emergency));
        assert_eq!(router.focus(), fr::FocusState::Local);
        assert!(matches!(router.lease(), fr::LeaseSlot::Idle));
    }
}

#[cfg(all(test, unix))]
mod link_generation_tests {
    use super::*;

    fn session_fixture() -> (Session, NodeId, std::net::SocketAddr, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "bifrost-session-generation-{}-{}",
            std::process::id(),
            lease_hex(&identity::random16().expect("test directory id"))
        ));
        let paths = config::Paths::new(&root, &root, &root, Some(root.clone()));
        let identity = Arc::new(
            identity::NodeIdentity::load_or_create(&identity::IdentityPaths::rooted_at(&root))
                .expect("identity")
                .0,
        );
        let local = identity.node_id();
        let peer = NodeId::new([9; 32]);
        let mut trust = identity::TrustStore::new();
        trust.trust(identity::TrustedPeer::paired(peer, "peer", None, 0));
        let config = config::Config::default();
        let address = "127.0.0.1:0".parse().unwrap();
        let local_hello = protocol::wire::Hello::default();
        let pairing_gate = transport::PairingGate::closed();
        let (manager, events) = LinkManager::new(transport::ManagerConfig {
            identity: Arc::clone(&identity),
            trust: trust.clone(),
            local_hello: local_hello.clone(),
            listen: address,
            peers: Vec::new(),
            max_members: 8,
            queue_capacity: 64,
            liveness: Default::default(),
            backoff: Default::default(),
            pairing: pairing_gate.clone(),
        })
        .expect("manager");
        let router = fr::FocusRouter::new(
            local,
            fr::Timing::default(),
            crate::ids::RandomIds::new().expect("entropy"),
            fr::Capabilities {
                capture: true,
                ..Default::default()
            },
        )
        .with_require_emergency_hotkey(false)
        .with_persisted_ownership(1, Some((1, local)));
        let agent = Supervisor::new(
            root.join("unused-agent"),
            root.clone(),
            root.clone(),
            root.clone(),
            true,
            0,
            false,
            false,
            false,
            String::new(),
            crate::backend_kind(&config),
            false,
            config.timing.agent_core_silence_ms,
            crate::portal::PortalGrants::load(paths.portal_restore_file()),
            crate::agent::TakeoverSettings {
                detection: crate::takeover_detection(&config),
                threshold_px: config.input.takeover_threshold_px,
            },
            crate::repeat_mode(&config),
        );
        let ctl = ctl::Server::bind(&ctl::endpoint(&root).unwrap()).expect("control socket");
        let gui = crate::gui::Server::bind(&ipc::transport::gui_endpoint(&paths).unwrap())
            .expect("GUI socket");
        let (_, clipboard_events) = mpsc::channel(1);
        let mut session = Session::new(
            router,
            Arc::new(manager),
            events,
            agent,
            ctl,
            local,
            local_hello,
            "test".into(),
            trust,
            config.topology.clone(),
            1.0,
            0.0,
            OwnershipStore::new(paths.config_file(), &config),
            crate::layout_store::LayoutStore::new(paths.config_file(), &config, local),
            None,
            clipboard_events,
            crate::clipboard::Settings::from_config(&config.clipboard),
            address,
            gui,
            identity,
            paths,
            address,
            "test".into(),
            String::new(),
            crate::no_capabilities(),
            false,
            pairing_gate,
        );
        session.router.handle(
            0,
            fr::Input::Agent(fr::AgentEvent::PressedState {
                keys: Vec::new(),
                buttons: Vec::new(),
                known: true,
            }),
        );
        (session, peer, address, root)
    }

    #[tokio::test]
    async fn manual_retry_retires_remote_routing_and_preserves_uncertain_recovery() {
        let (mut session, peer, _, root) = session_fixture();
        let caps = fr::Capabilities {
            capture: true,
            inject: true,
            absolute_pointer: true,
            emergency_hotkey: true,
        };
        session.router.handle(
            0,
            fr::Input::Hello {
                peer,
                hello: fr::PeerHello {
                    can_own: true,
                    capabilities: caps,
                    owner_serial: 1,
                    owner: Some(session.node_id),
                },
            },
        );
        session.router.handle(
            1,
            fr::Input::Local(fr::LocalInput::SwitchRequest {
                trigger: fr::SwitchTrigger::Hotkey,
                target: peer,
                entry_position: geometry::Position::new("target", 0.0, 0.0),
                topology_revision: 0,
            }),
        );
        let lease_id = match session.router.lease() {
            fr::LeaseSlot::Source(lease) => lease.lease_id,
            other => panic!("source preparation expected: {other:?}"),
        };
        session.router.handle(
            2,
            fr::Input::Agent(fr::AgentEvent::CaptureReady { lease_id }),
        );
        session.router.handle(
            3,
            fr::Input::Net {
                from: peer,
                message: fr::Message::EnterAck {
                    lease_id,
                    accepted: true,
                    reason: None,
                },
            },
        );
        session.router.handle(
            4,
            fr::Input::Agent(fr::AgentEvent::CaptureReady { lease_id }),
        );
        assert_eq!(session.router.focus(), fr::FocusState::Remote);
        let key = input_model::HidKey::keyboard(4);
        session
            .context
            .on_command(fr::AgentCommand::PrepareInject { lease_id: [3; 16] })
            .unwrap();
        session
            .context
            .on_command(fr::AgentCommand::Inject {
                lease_id: [3; 16],
                input_batch_seq: 1,
                events: vec![input_model::InputEvent::Key {
                    key,
                    state: input_model::KeyState::Down,
                }],
            })
            .unwrap();
        // The fixture's nonexistent agent program forces a genuine restart failure.
        let result = session.retry_agent().await;
        assert!(!result.ok);
        assert_eq!(session.router.focus(), fr::FocusState::Blocked);
        assert!(matches!(session.router.lease(), fr::LeaseSlot::Idle));
        assert!(session.context.recovery().keys.contains(&key));
        assert!(matches!(
            routing::agent_signal(
                &protocol::ipc::agent_frame::Msg::Ready(Default::default()),
                &mut session.context
            ),
            routing::AgentSignal::Fsm(fr::AgentEvent::AgentReady)
        ));
        assert_eq!(session.router.focus(), fr::FocusState::Blocked);
        drop(session);
        std::fs::remove_dir_all(root).expect("remove test state");
    }

    #[tokio::test]
    async fn replaced_links_stale_down_preserves_clipboard_and_input() {
        let (mut session, peer, address, root) = session_fixture();
        let hello = transport::PeerInfo::from_hello(&protocol::wire::Hello {
            node_id: peer.as_bytes().to_vec(),
            capabilities: vec![
                protocol::wire::Capability::Inject as i32,
                protocol::wire::Capability::AbsolutePointer as i32,
            ],
            ..Default::default()
        })
        .expect("peer hello");
        let generation_a = [1; 16];
        let generation_b = [2; 16];
        let connection_a = [3; 16];
        let connection_b = [4; 16];
        for (generation, connection_id) in
            [(generation_a, connection_a), (generation_b, connection_b)]
        {
            session
                .on_link_event(LinkEvent::Up {
                    peer,
                    generation,
                    hello: hello.clone(),
                    connection_id,
                    version: (1, 0),
                    remote: address,
                })
                .await;
        }
        session.router.handle(
            0,
            fr::Input::Local(fr::LocalInput::SwitchRequest {
                trigger: fr::SwitchTrigger::Hotkey,
                target: peer,
                entry_position: geometry::Position::new("target", 0.0, 0.0),
                topology_revision: 0,
            }),
        );
        assert_eq!(session.router.focus(), fr::FocusState::Preparing);
        session
            .on_link_event(LinkEvent::Down {
                peer,
                generation: generation_a,
                reason: transport::LinkDownReason::LocalClosed,
            })
            .await;
        assert_eq!(session.link_generations.get(&peer), Some(&generation_b));
        assert_eq!(session.layout_connections.get(&peer), Some(&connection_b));
        assert_eq!(session.clipboard_links.get(&peer).unwrap().0, connection_b);
        assert!(session.clipboard_follow.peers.contains_key(&peer));
        let support = session.peer_platform_support(&peer).unwrap();
        assert!(support.receive && !support.capture && !support.text_clipboard);
        session
            .on_link_event(LinkEvent::Message {
                peer,
                message: transport::convert::Inbound::CapabilitiesChanged(vec![
                    protocol::wire::Capability::Inject as i32,
                    protocol::wire::Capability::TextClipboard as i32,
                ]),
            })
            .await;
        let support = session.peer_platform_support(&peer).unwrap();
        assert!(!support.receive, "injection alone cannot receive a handoff");
        assert!(support.text_clipboard && !support.image_clipboard);
        assert_eq!(session.router.focus(), fr::FocusState::Preparing);
        assert!(!session.agent_lost_reported);
        session
            .on_link_event(LinkEvent::Down {
                peer,
                generation: generation_b,
                reason: transport::LinkDownReason::LocalClosed,
            })
            .await;
        assert!(!session.link_generations.contains_key(&peer));
        assert!(!session.layout_connections.contains_key(&peer));
        assert!(!session.clipboard_links.contains_key(&peer));
        assert!(!session.clipboard_follow.peers.contains_key(&peer));
        assert!(session.peer_platform_support(&peer).is_none());
        // This fixture has no agent process: releasing capture reports AgentLost,
        // which completes the FSM's release immediately instead of awaiting its guard.
        assert!(session.agent_lost_reported);
        assert!(matches!(session.router.lease(), fr::LeaseSlot::Idle));
        assert_eq!(session.router.focus(), fr::FocusState::Blocked);
        drop(session);
        std::fs::remove_dir_all(root).expect("remove test state");
    }
}

fn request_result(result: protocol::ipc::OpResult) -> ctl::Response {
    if result.ok {
        ctl::Response::Status("ok".into())
    } else {
        ctl::Response::Error {
            code: result.error_code,
            detail: String::new(),
        }
    }
}

#[cfg(test)]
mod persistence_completion_tests {
    use super::*;
    use std::time::Duration;
    use transport::{convert::Inbound, LinkEvent};

    fn document(id: &str) -> String {
        format!("[[displays]]\nnode = \"self\"\nid = \"{id}\"\nlogical = [0.0, 0.0, 1920.0, 1080.0]\nprimary = true\n")
    }

    fn renumbered_display(s: &mut Session) {
        s.layout.displays = vec![config::DisplayConfig {
            node: "self".into(),
            id: r"\\.\DISPLAY1".into(),
            logical: [0., 0., 1920., 1080.],
            primary: true,
        }];
        s.agent_displays_known = true;
        s.agent_displays = vec![protocol::ipc::DisplayInfo {
            name: r"\\.\DISPLAY1".into(),
            id: "stable-panel".into(),
            lw: 1920.,
            lh: 1080.,
            scale: 1.,
            primary: true,
            ..Default::default()
        }];
        s.rebuild_topology();
    }

    #[tokio::test]
    async fn alias_migration_cannot_replace_the_pending_draft_when_editing_is_disabled() {
        let mut fixture = test_support::build_coordinator("alias-draft").await;
        let s = &mut fixture.session;
        let base = s.layout_state.applied();
        let pending = document("manual");
        s.hold_layout_pending(base, &pending)
            .await
            .unwrap()
            .unwrap();
        let draft_id = s.layout_state.pending_id();
        renumbered_display(s);
        s.layout_editing_disabled = Some("newer stored revision".into());
        s.sync_display_ids().await;
        assert_eq!(s.layout_state.pending_id(), draft_id);
        assert_eq!(s.layout_state.pending(), Some(pending.as_str()));
        s.layout_editing_disabled = None;
        s.rebuild_topology();
        s.sync_display_ids().await;
        assert_eq!(
            s.layout_state.applied(),
            base,
            "a pending edit must keep its base"
        );
        fixture.close().await;
    }

    #[tokio::test]
    async fn alias_migration_uses_only_the_latest_live_manifest_and_runs_once() {
        let mut fixture = test_support::build_coordinator("alias-live").await;
        let s = &mut fixture.session;
        let base = s.layout_state.applied();
        renumbered_display(s);
        // A subsequent report no longer ties this name to the same panel.
        s.agent_displays[0].name.clear();
        s.agent_displays[0].id = "replacement".into();
        s.rebuild_topology();
        s.sync_display_ids().await;
        assert_eq!(s.layout_state.applied(), base);
        assert_eq!(s.layout.displays[0].id, r"\\.\DISPLAY1");
        renumbered_display(s);
        s.sync_display_ids().await;
        assert_eq!(s.layout.displays[0].id, "stable-panel");
        s.rebuild_topology();
        s.sync_display_ids().await;
        assert_eq!(s.layout_state.applied().revision, base.revision + 1);
        fixture.close().await;
    }

    #[tokio::test]
    async fn alias_migration_never_publishes_over_a_known_newer_revision() {
        let mut fixture = test_support::build_coordinator("alias-divergent").await;
        let s = &mut fixture.session;
        let base = s.layout_state.applied();
        renumbered_display(s);
        let newer = crate::layout::Pair::new(base.revision + 1, s.node_id);
        s.layout_state = crate::layout::Layout::restore(base, newer);
        s.sync_display_ids().await;
        assert_eq!(s.layout_state.applied(), base);
        assert_eq!(s.layout_state.max_seen(), newer);
        fixture.close().await;
    }

    fn deferred(handled: Handled) -> oneshot::Receiver<ctl::Response> {
        match handled {
            Handled::Durable(reply) => reply,
            _ => panic!("a layout write must defer its response"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inflight_edit_succeeds_without_publishing_over_a_newer_edit() {
        let mut peer = test_support::build_live("layout-peer").await;
        let mut owner = test_support::listening_coordinator("layout-owner", &peer.identity).await;
        let owner_id = owner.identity.node_id();
        let peer_id = peer.identity.node_id();
        let any = "127.0.0.1:0".parse().unwrap();
        let owner_addr = owner.manager.rebind_listener(any).await.unwrap();
        let owner_record =
            identity::TrustedPeer::paired(owner_id, "owner", Some(owner_addr.to_string()), 0);
        peer.session.trust.trust(owner_record.clone());
        peer.manager.add_peer(owner_record).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if owner.manager.handle(&peer_id).await.is_some()
                    && peer.manager.handle(&owner_id).await.is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("authenticated loopback link");

        let config_path = owner.session.paths.config_file();
        let held = config::FileLock::acquire(&config_path).expect("foreign writer");
        let started = owner.session.persistence.watch_layout_start();
        let initial = owner.session.layout_state.applied();
        let initial_gui = owner.session.gui_topology_doc().await;
        let mut first = deferred(
            owner
                .session
                .layout_edit_document(document("first"), initial, LayoutSource::AUTO)
                .await,
        );
        let first_pair = owner.session.layout_state.applied();
        started
            .recv_timeout(Duration::from_secs(2))
            .expect("first edit entered persistence");
        let mut second = deferred(
            owner
                .session
                .layout_edit_document(document("second"), first_pair, LayoutSource::AUTO)
                .await,
        );
        let second_pair = owner.session.layout_state.applied();
        owner.session.finish_layout_write().await;
        assert_eq!(
            owner.session.local_hello.topology_revision,
            initial.revision
        );
        assert!(!owner.session.may_share_layout());
        assert_eq!(owner.session.gui_topology_doc().await, initial_gui);
        assert_eq!(
            owner.session.gui_status().await.layout_revision,
            initial.revision
        );
        assert!(
            first.try_recv().is_err(),
            "first response must wait for disk"
        );
        assert!(
            second.try_recv().is_err(),
            "second response must wait for disk"
        );
        drop(held);

        let first_response = tokio::time::timeout(Duration::from_secs(10), first)
            .await
            .unwrap()
            .unwrap();
        let second_response = tokio::time::timeout(Duration::from_secs(10), second)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(&first_response, ctl::Response::Status(status) if status == &format!("applied revision={}", first_pair.revision)),
            "{first_response:?}"
        );
        assert!(
            matches!(&second_response, ctl::Response::Status(status) if status == &format!("applied revision={}", second_pair.revision)),
            "{second_response:?}"
        );
        assert_eq!(
            owner.session.gui_topology_doc().await.revision,
            second_pair.revision
        );
        assert_eq!(
            owner.session.gui_status().await.layout_revision,
            second_pair.revision
        );
        let published = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(LinkEvent::Message {
                    message: Inbound::Layout(transport::convert::LayoutMessage::Topology(topology)),
                    ..
                }) = peer.session.link_events.recv().await
                {
                    break topology;
                }
            }
        })
        .await
        .expect("latest topology published");
        assert_eq!(
            published.revision, second_pair.revision,
            "stale in-flight edit must not be published"
        );
        let disk = config::Config::load(&config_path).expect("durable latest topology");
        assert_eq!(disk.topology.revision, second_pair.revision);
        let connection_id = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(LinkEvent::Up {
                    peer,
                    connection_id,
                    ..
                }) = owner.session.link_events.recv().await
                {
                    if peer == peer_id {
                        break connection_id;
                    }
                }
            }
        })
        .await
        .expect("authenticated connection event");
        owner
            .session
            .layout_connections
            .insert(peer_id, connection_id);
        let held = config::FileLock::acquire(&config_path).expect("foreign writer");
        let started = owner.session.persistence.watch_layout_start();
        let remote_edit = protocol::wire::LayoutEdit {
            expected_revision: second_pair.revision,
            expected_author: second_pair.author.unwrap().as_bytes().to_vec(),
            author_node_id: peer_id.as_bytes().to_vec(),
            layout_toml: document("remote").into_bytes(),
            request_nonce: 73,
        };
        owner
            .session
            .on_layout(
                peer_id,
                transport::convert::LayoutMessage::LayoutEdit(remote_edit),
            )
            .await;
        let remote_pair = owner.session.layout_state.applied();
        started
            .recv_timeout(Duration::from_secs(2))
            .expect("remote edit entered persistence");
        let latest = deferred(
            owner
                .session
                .layout_edit_document(document("latest"), remote_pair, LayoutSource::AUTO)
                .await,
        );
        let latest_pair = owner.session.layout_state.applied();
        drop(held);
        let latest_response = tokio::time::timeout(Duration::from_secs(10), latest)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(&latest_response, ctl::Response::Status(status) if status == &format!("applied revision={}", latest_pair.revision)),
            "{latest_response:?}"
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut acknowledged, mut published) = (false, false);
            while !acknowledged || !published {
                match peer.session.link_events.recv().await {
                    Some(LinkEvent::Message {
                        message:
                            Inbound::Layout(transport::convert::LayoutMessage::TopologyApplied {
                                revision,
                                request_nonce,
                            }),
                        ..
                    }) => {
                        assert_eq!((revision, request_nonce), (remote_pair.revision, 73));
                        acknowledged = true;
                    }
                    Some(LinkEvent::Message {
                        message:
                            Inbound::Layout(transport::convert::LayoutMessage::Topology(topology)),
                        ..
                    }) => {
                        assert_eq!(
                            topology.revision, latest_pair.revision,
                            "superseded document must not be published"
                        );
                        published = true;
                    }
                    Some(_) => {}
                    None => panic!("link events closed"),
                }
            }
        })
        .await
        .expect("correlated remote acknowledgement and latest topology");
        assert_eq!(
            config::Config::load(&config_path)
                .unwrap()
                .topology
                .revision,
            latest_pair.revision
        );
        owner.close().await;
        peer.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn follower_gui_and_ack_wait_for_durable_topology_without_blocking_ping() {
        use transport::convert::LayoutMessage;

        let mut follower = test_support::build_live("gui-fence-follower").await;
        let mut owner =
            test_support::listening_coordinator("gui-fence-owner", &follower.identity).await;
        let owner_id = owner.identity.node_id();
        let follower_id = follower.identity.node_id();
        let initial = owner.session.layout_state.applied();
        let save = deferred(
            owner
                .session
                .layout_edit_document(document("owner-panel"), initial, LayoutSource::AUTO)
                .await,
        );
        assert!(matches!(save.await.unwrap(), ctl::Response::Status(_)));
        owner.session.finish_layout_write().await;
        let document = owner.session.applied_document();
        let revision = document.revision;
        let any = "127.0.0.1:0".parse().unwrap();
        let owner_addr = owner.manager.rebind_listener(any).await.unwrap();
        let owner_record =
            identity::TrustedPeer::paired(owner_id, "owner", Some(owner_addr.to_string()), 0);
        follower.session.trust.trust(owner_record.clone());
        follower.manager.add_peer(owner_record).await.unwrap();
        let connection_id = tokio::time::timeout(Duration::from_secs(10), async {
            let (mut owner_connection, mut follower_connection) = (None, None);
            loop {
                tokio::select! {
                    event = owner.session.link_events.recv() => match event {
                        Some(LinkEvent::Up { peer, connection_id, .. }) if peer == follower_id => {
                            owner_connection = Some(connection_id);
                        }
                        Some(LinkEvent::Down { peer, .. }) if peer == follower_id => {
                            owner_connection = None;
                        }
                        Some(_) => {}
                        None => panic!("owner link events closed"),
                    },
                    event = follower.session.link_events.recv() => match event {
                        Some(LinkEvent::Up { peer, connection_id, hello, .. }) if peer == owner_id => {
                            assert_eq!(hello.topology_revision, revision);
                            assert_eq!(hello.topology_author, Some(owner_id));
                            follower_connection = Some(connection_id);
                        }
                        Some(LinkEvent::Down { peer, .. }) if peer == owner_id => {
                            follower_connection = None;
                        }
                        Some(_) => {}
                        None => panic!("follower link events closed"),
                    },
                }
                if owner_connection.is_some()
                    && owner_connection == follower_connection
                    && owner.manager.handle(&follower_id).await.is_some()
                    && follower.manager.handle(&owner_id).await.is_some()
                {
                    break follower_connection.expect("matching authenticated connection");
                }
            }
        })
        .await
        .expect("authenticated connection on both peers");
        follower
            .session
            .layout_connections
            .insert(owner_id, connection_id);
        let config_path = follower.session.paths.config_file();
        let before = config::Config::load(&config_path)
            .unwrap()
            .topology
            .revision;
        let held = config::FileLock::acquire(&config_path).expect("foreign follower writer");
        let started = follower.session.persistence.watch_layout_start();
        owner
            .manager
            .handle(&follower_id)
            .await
            .expect("owner link")
            .send_layout(LayoutMessage::Topology(document))
            .await
            .expect("send topology");
        let received = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(LinkEvent::Message {
                    peer,
                    message: Inbound::Layout(LayoutMessage::Topology(doc)),
                }) = follower.session.link_events.recv().await
                {
                    if peer == owner_id {
                        break doc;
                    }
                }
            }
        })
        .await
        .expect("follower received topology on the authenticated link");
        let mut invalid = received.clone();
        invalid.revision = revision + 1;
        invalid.nodes.clear();
        follower
            .session
            .on_layout(owner_id, LayoutMessage::Topology(received))
            .await;
        started
            .recv_timeout(Duration::from_secs(2))
            .expect("follower persistence entered worker");
        owner
            .manager
            .handle(&follower_id)
            .await
            .expect("owner link")
            .send_layout(LayoutMessage::Topology(invalid))
            .await
            .expect("send invalid topology");
        let rejected = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(LinkEvent::Message {
                    peer,
                    message: Inbound::Layout(LayoutMessage::Topology(doc)),
                }) = follower.session.link_events.recv().await
                {
                    if peer == owner_id {
                        break doc;
                    }
                }
            }
        })
        .await
        .expect("follower received invalid higher topology");
        follower
            .session
            .on_layout(owner_id, LayoutMessage::Topology(rejected))
            .await;
        assert_eq!(follower.session.layout_state.applied().revision, revision);
        assert_eq!(
            follower.session.layout_state.max_seen().revision,
            revision + 1
        );
        assert_eq!(
            config::Config::load(&config_path)
                .unwrap()
                .topology
                .revision,
            before
        );
        assert_eq!(follower.session.gui_status().await.layout_revision, before);
        assert_eq!(follower.session.gui_topology_doc().await.revision, before);
        assert!(matches!(
            follower
                .session
                .handle_request("ping", LayoutSource::AUTO)
                .await,
            Handled::Reply(ctl::Response::Pong)
        ));
        let early_ack = tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                if let Some(LinkEvent::Message {
                    message: Inbound::Layout(LayoutMessage::TopologyApplied { revision: seen, .. }),
                    ..
                }) = owner.session.link_events.recv().await
                {
                    if seen == revision {
                        break;
                    }
                }
            }
        })
        .await;
        assert!(early_ack.is_err(), "follower acknowledged before its write");
        drop(held);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(LinkEvent::Message {
                    message: Inbound::Layout(LayoutMessage::TopologyApplied { revision: seen, .. }),
                    ..
                }) = owner.session.link_events.recv().await
                {
                    if seen == revision {
                        break;
                    }
                }
            }
        })
        .await
        .expect("durable follower acknowledgement");
        assert_eq!(
            config::Config::load(&config_path)
                .unwrap()
                .topology
                .revision,
            revision
        );
        assert_eq!(
            follower.session.gui_status().await.layout_revision,
            revision
        );
        assert_eq!(follower.session.gui_topology_doc().await.revision, revision);
        follower.session.finish_layout_write().await;
        let advertised = transport::PeerInfo::from_hello(&follower.session.local_hello).unwrap();
        assert_eq!(advertised.topology_revision, revision);
        assert_eq!(advertised.topology_author, Some(owner_id));
        assert!(
            !follower.session.may_share_layout(),
            "a replica does not become an author"
        );
        owner.close().await;
        follower.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gui_exposes_failed_layout_with_error_after_the_write_finishes() {
        let mut fixture = test_support::build_coordinator("gui-fence-error").await;
        let path = fixture.session.paths.config_file();
        let previous = fixture.session.layout_state.applied();
        std::fs::remove_file(&path).expect("remove primary");
        std::fs::create_dir(&path).expect("block primary write");
        let reply = deferred(
            fixture
                .session
                .layout_edit_document(document("new-panel"), previous, LayoutSource::AUTO)
                .await,
        );
        assert!(
            matches!(&reply.await.unwrap(), ctl::Response::Error { code, .. } if code == "LAYOUT_WRITE_FAILED")
        );
        let failed_pair = fixture.session.layout_state.applied();
        assert_eq!(
            fixture.session.gui_topology_doc().await.revision,
            failed_pair.revision
        );
        let status = fixture.session.gui_status().await;
        assert_eq!(status.layout_revision, failed_pair.revision);
        assert_eq!(status.last_error_code, "LAYOUT_WRITE_FAILED");
        fixture.session.finish_layout_write().await;
        assert_eq!(
            fixture.session.local_hello.topology_revision,
            previous.revision
        );
        assert!(!fixture.session.may_share_layout());
        fixture.session.publish_gui_state().await;
        assert_eq!(
            fixture.session.gui_status().await.last_error_code,
            "LAYOUT_WRITE_FAILED"
        );
        assert_eq!(
            fixture.session.gui_topology_doc().await.revision,
            failed_pair.revision
        );
        fixture.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_layout_does_not_make_a_newer_inflight_edit_look_failed() {
        let mut fixture = test_support::build_coordinator("gui-fence-superseded-error").await;
        let path = fixture.session.paths.config_file();
        let original_config = config::Config::load(&path).expect("fixture configuration");
        let initial = fixture.session.layout_state.applied();
        std::fs::remove_file(&path).expect("remove primary");
        std::fs::create_dir(&path).expect("block primary write");
        let first = deferred(
            fixture
                .session
                .layout_edit_document(document("failed-panel"), initial, LayoutSource::AUTO)
                .await,
        );
        assert!(
            matches!(&first.await.unwrap(), ctl::Response::Error { code, .. } if code == "LAYOUT_WRITE_FAILED")
        );
        let failed_pair = fixture.session.layout_state.applied();
        let failed_doc = fixture.session.gui_topology_doc().await;
        assert_eq!(
            fixture.session.gui_status().await.last_error_code,
            "LAYOUT_WRITE_FAILED"
        );
        std::fs::remove_dir(&path).expect("remove write blocker");
        original_config.save(&path).expect("restore primary");
        let held = config::FileLock::acquire(&path).expect("foreign writer");
        let started = fixture.session.persistence.watch_layout_start();
        let mut second = deferred(
            fixture
                .session
                .layout_edit_document(document("newer-panel"), failed_pair, LayoutSource::AUTO)
                .await,
        );
        let second_pair = fixture.session.layout_state.applied();
        started
            .recv_timeout(Duration::from_secs(2))
            .expect("newer write entered worker");
        assert!(
            second.try_recv().is_err(),
            "newer edit waits for its own write"
        );
        let status = fixture.session.gui_status().await;
        assert_eq!(status.layout_revision, failed_pair.revision);
        assert_ne!(
            status.last_error_code, "LAYOUT_WRITE_FAILED",
            "an older failed intent must not be reported as this one"
        );
        assert_eq!(fixture.session.gui_topology_doc().await, failed_doc);
        drop(held);
        assert!(matches!(second.await.unwrap(), ctl::Response::Status(_)));
        assert_eq!(
            fixture.session.gui_topology_doc().await.revision,
            second_pair.revision
        );
        assert_eq!(
            config::Config::load(&path).unwrap().topology.revision,
            second_pair.revision
        );
        fixture.close().await;
    }
}

#[cfg(test)]
mod startup_ready_tests {
    use super::*;

    fn ready(capture: bool) -> protocol::ipc::AgentFrame {
        let capabilities = if capture {
            vec!["CAPTURE".to_owned(), "EMERGENCY_HOTKEY".to_owned()]
        } else {
            Vec::new()
        };
        protocol::ipc::AgentFrame {
            seq: 1,
            msg: Some(Msg::Ready(protocol::ipc::AgentReady {
                capabilities,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn injection_loss_withdraws_receiver_capabilities_without_disabling_clipboard() {
        let mut fixture = test_support::build_live("eis-lost").await;
        let session = &mut fixture.session;
        assert!(session.gui_status().await.platform_support.is_none());
        session.agent.mark_ready();
        session
            .adopt_agent_capabilities(&[
                "INJECT".into(),
                "ABSOLUTE_POINTER".into(),
                "TEXT_CLIPBOARD".into(),
            ])
            .await;
        let before = session.gui_status().await;
        assert!(before.platform_support.unwrap().receive);
        assert!(!before
            .capabilities_unavailable
            .iter()
            .any(|name| name == "INJECT"));
        session
            .on_agent_frame(protocol::ipc::AgentFrame {
                msg: Some(Msg::Error(protocol::ipc::AgentError {
                    code: ipc::agent::PORTAL_INJECTION_LOST.to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            })
            .await
            .unwrap();
        let status = session.gui_status().await;
        assert_eq!(
            status.agent_degraded_reason,
            ipc::agent::PORTAL_INJECTION_LOST
        );
        let support = status.platform_support.unwrap();
        assert!(!support.receive && support.text_clipboard);
        for name in ["INJECT", "ABSOLUTE_POINTER"] {
            assert!(status
                .capabilities_unavailable
                .iter()
                .any(|absent| absent == name));
        }
        assert!(!status
            .capabilities_unavailable
            .iter()
            .any(|name| name == "TEXT_CLIPBOARD"));
        assert!(!session
            .local_hello
            .capabilities
            .contains(&(protocol::wire::Capability::Inject as i32)));
        fixture.close().await;
    }

    fn startup_router(node: NodeId, enabled: bool) -> crate::ids::Router {
        fr::FocusRouter::new(
            node,
            fr::Timing::default(),
            crate::ids::RandomIds::new().expect("system entropy"),
            fr::Capabilities::default(),
        )
        .with_claim_on_startup(enabled)
    }

    #[tokio::test]
    async fn both_displays_before_the_claim_create_one_bridge_only_after_ownership() {
        let mut fixture = test_support::build_live("first-bridge").await;
        let s = &mut fixture.session;
        s.router = startup_router(s.node_id, true);
        s.on_agent_frame(ready(true)).await.unwrap();
        let peer = NodeId::new([2; 32]);
        s.trust
            .trust(identity::TrustedPeer::paired(peer, "LAPTOP", None, 0));
        s.link_generations.insert(peer, [4; 16]);
        let display = protocol::wire::Display {
            id: "external".into(),
            logical_bounds: Some(protocol::wire::Rect {
                width: 1280.,
                height: 800.,
                ..Default::default()
            }),
            scale_x: 1.,
            scale_y: 1.,
            primary: true,
            ..Default::default()
        };
        s.peer_displays.insert(peer, (1, vec![display]));
        s.rebuild_topology();
        s.publish_default_layout().await;
        assert!(!s.router.is_owner());
        assert!(s.layout.links.is_empty());
        s.router.handle(
            s.now_ms() + 10_000,
            fr::Input::TimerExpired(fr::Timer::ClaimGrant),
        );
        assert!(s.router.is_owner());
        // No new display event or GUI query between the claim and publication.
        s.publish_default_layout().await;
        assert_eq!(s.layout.links.len(), 1);
        assert_eq!(
            s.layout.links[0].to.node,
            config::peer_reference(peer.as_bytes())
        );
        assert!(s.layout.links[0].bidirectional);
        let first = s.layout_state.applied();
        s.rebuild_topology();
        s.publish_default_layout().await;
        assert_eq!(s.layout_state.applied(), first);
        fixture.close().await;
    }

    #[tokio::test]
    async fn a_default_never_turns_an_offline_or_divergent_layout_into_an_edit() {
        let mut fixture = test_support::build_live_coordinator("no-default").await;
        let s = &mut fixture.session;
        let peer = NodeId::new([3; 32]);
        s.trust
            .trust(identity::TrustedPeer::paired(peer, "LAPTOP", None, 0));
        s.layout.displays.push(config::DisplayConfig {
            node: config::peer_reference(peer.as_bytes()),
            id: "screen".into(),
            logical: [0., 0., 1280., 800.],
            primary: true,
        });
        let applied = s.layout_state.applied();
        s.rebuild_topology();
        s.publish_default_layout().await;
        assert_eq!(s.layout_state.applied(), applied);
        s.link_generations.insert(peer, [4; 16]);
        s.layout_editing_disabled = Some("newer stored revision".into());
        s.rebuild_topology();
        s.publish_default_layout().await;
        assert!(s.layout_state.pending().is_none());
        s.layout_editing_disabled = None;
        let pending = toml::to_string(&s.layout).unwrap();
        s.layout_state.hold_pending(applied, pending.clone());
        s.rebuild_topology();
        s.publish_default_layout().await;
        assert_eq!(s.layout_state.pending(), Some(pending.as_str()));
        s.layout_state.take_pending();
        s.trust.trust(identity::TrustedPeer::paired(
            NodeId::new([4; 32]),
            "HTPC",
            None,
            0,
        ));
        s.rebuild_topology();
        s.publish_default_layout().await;
        assert_eq!(s.layout_state.applied(), applied);
        assert!(s.layout.links.is_empty());
        fixture.close().await;
    }

    #[tokio::test]
    async fn startup_waits_for_first_ready_and_never_reclaims_on_restart() {
        let mut fixture = test_support::build("startup-ready").await;
        fixture.session.router = startup_router(fixture.identity.node_id(), true);
        assert!(
            !fixture.session.router.effective_can_own(),
            "the probe starts without capture"
        );
        fixture.session.on_agent_frame(ready(true)).await.unwrap();
        assert!(
            fixture.session.router.ownership().pending_claim().is_some(),
            "first authoritative Ready should start the claim"
        );
        let now = fixture.session.now_ms();
        fixture
            .session
            .router
            .handle(now + 10_000, fr::Input::TimerExpired(fr::Timer::ClaimGrant));
        assert!(fixture.session.router.is_owner(), "claim completes");
        fixture.session.abandon().await;
        assert!(!fixture.session.router.is_owner());
        fixture.session.on_agent_frame(ready(true)).await.unwrap();
        assert!(
            fixture.session.router.ownership().pending_claim().is_none(),
            "a later Ready must not reclaim"
        );
        fixture.close().await;

        let mut disabled = test_support::build("startup-disabled").await;
        disabled.session.router = startup_router(disabled.identity.node_id(), false);
        disabled.session.on_agent_frame(ready(true)).await.unwrap();
        assert!(
            disabled
                .session
                .router
                .ownership()
                .pending_claim()
                .is_none(),
            "disabled startup must not claim"
        );
        disabled.close().await;

        let mut unavailable = test_support::build("startup-unavailable").await;
        unavailable.session.router = startup_router(unavailable.identity.node_id(), true);
        unavailable
            .session
            .on_agent_frame(ready(false))
            .await
            .unwrap();
        assert!(
            unavailable
                .session
                .router
                .ownership()
                .pending_claim()
                .is_none(),
            "first Ready without capture must refuse"
        );
        unavailable
            .session
            .on_agent_frame(ready(true))
            .await
            .unwrap();
        assert!(
            unavailable
                .session
                .router
                .ownership()
                .pending_claim()
                .is_none(),
            "a later Ready must not retry startup"
        );
        unavailable.close().await;

        let mut forbidden = test_support::build("startup-policy").await;
        forbidden.session.router =
            startup_router(forbidden.identity.node_id(), true).with_configured_can_own(false);
        forbidden.session.on_agent_frame(ready(true)).await.unwrap();
        assert!(
            forbidden
                .session
                .router
                .ownership()
                .pending_claim()
                .is_none(),
            "configured ownership refusal remains authoritative"
        );
        forbidden.close().await;
    }
}
