//! The pairing window and the ceremonies it serves, inside the session loop.
//!
//! `docs/05-protocol.md`, «Сопряжение»: the window is opened by the user for at most 120 s,
//! the listener that serves it is the node's own input/control listener (ALPN
//! `bifrost/pair/1`, see [`transport::PairingGate`]), and both sides must confirm the
//! 6-digit code before a `TrustedPeer` is written. This module is the application half: it
//! owns the window, runs each ceremony in its own task so a peer that never answers cannot
//! stall the loop, and reports prompts and outcomes to whoever asked — the GUI
//! (`GuiFrame`) or the CLI's control line, which both drive the same methods here.
//!
//! # Why the ceremony runs in a task
//!
//! `PairingDriver::approve` waits for the *other* side's `PairDecision`, and a 120 s window
//! is far too long to hold a `select!` arm. The task owns the driver and reports back over
//! [`Event`]; the loop keeps serving input, links and the GUI meanwhile. What the loop
//! holds is only the state the user's two answers need.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use identity::{PairedPeer, PairingDriver};
use tokio::sync::{mpsc, oneshot};

/// The `attempt_id` of one ceremony: random bytes16 from the window opener, the exporter
/// context of the code both users compare.
pub type AttemptId = [u8; 16];

/// The opaque key of one ceremony: unique per `pair/1` connection.
///
/// It is deliberately **not** the window's protocol `attempt_id`: that one is the TLS-exporter
/// context and is shared by every connection the window admits, so keying ceremonies by it
/// made a second concurrent dialer overwrite the first. This key belongs to the loop alone and
/// is what `PairingPrompt`/`PairingAnswer` round-trip.
pub type CeremonyId = [u8; 16];

/// How long a ceremony may wait for the other side once the local user has answered.
///
/// The window is 120 s (`docs/05-protocol.md`: «окно 120 s»), and past it the ceremony is over
/// whatever the peer does. Without this a peer that approves locally and then vanishes would
/// leave the task — and the caller whose answer waits on it — waiting on a socket forever.
const DECISION_TIMEOUT: Duration = Duration::from_secs(120);

/// Why an operation could not even start: the code the GUI acts on and the sentence a human
/// reads.
pub type Refusal = (String, String);

/// The outcome of one operation, as the loop's two front-ends report it.
pub type Verdict = Result<(), Refusal>;

/// What the GUI shows for one ceremony.
#[derive(Debug, Clone)]
pub struct Prompt {
    /// Which ceremony; `PairingAnswer` names it back.
    pub ceremony_id: CeremonyId,
    /// The peer's advertised name (non-authoritative).
    pub peer_name: String,
    /// The 6 digits both users must see the same.
    pub sas_code: String,
    /// Negotiated SAS ceremony: 0 legacy, 1 verified commitment/reveal.
    pub sas_ceremony_version: u32,
    /// This node's own `aa:bb:…` fingerprint.
    pub local_fingerprint: String,
    /// The peer's fingerprint, for the "Подробнее" view (ADR-010).
    pub peer_fingerprint: String,
    /// How to reach the peer, when this side learned it (`network.peers` material).
    pub address: Option<String>,
}

/// How a ceremony ended.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// `TrustedPeer` written on this side and confirmed by the other.
    Paired(Box<PairedPeer>),
    /// The user rejected on either side; nothing is written («Rejected --> [*]: audit only»).
    Rejected,
    /// The ceremony failed before the user decided: TLS, protocol, an expired window.
    Failed(String),
}

/// What a ceremony task reports to the loop.
pub enum Event {
    /// The dial never reached a ceremony (a refused connection, a TLS failure, a timeout):
    /// whoever asked for the dial is told instead of being left waiting.
    DialFailed {
        /// Which ceremony's reserved slot this dial owned.
        ceremony_id: CeremonyId,
        /// The code the caller acts on.
        code: String,
        /// The sentence a human reads.
        detail: String,
    },
    /// The code is known and the user must decide.
    Prompt(Box<Prompt>),
    /// The ceremony is over.
    Finished {
        /// Which ceremony; it names the prompt that led here.
        ceremony_id: CeremonyId,
        /// What happened.
        outcome: Outcome,
    },
}

/// The open window as the loop and the GUI see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// The id every `PairingEnvelope` of this window carries.
    pub attempt_id: AttemptId,
    /// What the other computer's user has to type: this node's listen address and port.
    pub address: String,
    /// When the window closes, on the loop's millisecond scale.
    pub deadline_ms: u64,
    /// The window length the user asked for.
    pub seconds: u32,
}

impl Window {
    /// Seconds left of `seconds` at `now_ms`.
    pub fn remaining_s(&self, now_ms: u64) -> u32 {
        u32::try_from(self.deadline_ms.saturating_sub(now_ms).div_ceil(1000)).unwrap_or(0)
    }
}

/// One ceremony the loop follows between its prompt and its outcome.
struct Ceremony {
    /// The user's decision, once somebody answers; `None` after it was sent.
    answer: Option<oneshot::Sender<bool>>,
    /// The request whose reply waits for the outcome.
    reply: Option<oneshot::Sender<Verdict>>,
    /// Where the peer is reachable, for the trust record's `last_address`.
    address: Option<String>,
    /// The unanswered code, retained so a newly connected GUI can show the real ceremony.
    prompt: Option<Prompt>,
    /// When the unanswered code stops being a code anybody may confirm, on the loop's
    /// millisecond scale: the ceremony deadline, [`DECISION_TIMEOUT`] after the prompt.
    prompt_deadline_ms: u64,
    cancel: Option<oneshot::Sender<()>>,
    superseded: bool,
    window_attempt: Option<AttemptId>,
}

impl Ceremony {
    fn cancel(&mut self, reason: &str) {
        self.superseded = true;
        self.prompt = None;
        self.answer = None;
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Err(("PAIRING_CANCELLED".to_owned(), reason.to_owned())));
        }
    }
}

/// Everything the loop knows about pairing.
pub struct Pairing {
    gate: transport::PairingGate,
    /// The window this node opened, until it closes.
    window: Option<Window>,
    /// One entry per ceremony between its prompt and its outcome, keyed by the ceremony's own
    /// [`CeremonyId`] — unique per connection, not the window's shared `attempt_id`.
    ceremonies: HashMap<CeremonyId, Ceremony>,
    /// A dial that has not produced a prompt yet (`PairWith`).
    dial: Option<(CeremonyId, oneshot::Sender<Verdict>)>,
    /// Who is waiting for the next prompt (the control channel's `pair-prompt`).
    waiting: Vec<oneshot::Sender<Prompt>>,
    /// The next ceremony's counter half, so two ceremonies opened in the same millisecond can
    /// never share a [`CeremonyId`] even if the OS RNG is unavailable.
    ceremony_seq: u64,
}

impl Default for Pairing {
    fn default() -> Self {
        Pairing::new(transport::PairingGate::closed())
    }
}

impl Pairing {
    /// Wraps the gate the listener reads.
    pub fn new(gate: transport::PairingGate) -> Self {
        Pairing {
            gate,
            window: None,
            ceremonies: HashMap::new(),
            dial: None,
            waiting: Vec::new(),
            ceremony_seq: 0,
        }
    }

    /// The window, for the status line and the GUI's pairing screen.
    pub fn window(&self) -> Option<&Window> {
        self.window.as_ref()
    }

    /// An unanswered ceremony a newly connected GUI can confirm; a ceremony past its deadline
    /// is not one, whatever its task is still waiting for.
    pub fn pending_prompt(&self, now_ms: u64) -> Option<&Prompt> {
        self.ceremonies
            .values()
            .filter(|ceremony| ceremony.answer.is_some() && now_ms < ceremony.prompt_deadline_ms)
            .filter_map(|ceremony| ceremony.prompt.as_ref())
            .min_by_key(|prompt| prompt.ceremony_id)
    }

    pub fn is_pending(&self, id: &CeremonyId, now_ms: u64) -> bool {
        self.ceremonies.get(id).is_some_and(|ceremony| {
            !ceremony.superseded
                && ceremony.answer.is_some()
                && now_ms < ceremony.prompt_deadline_ms
        })
    }

    /// Opens the window: a fresh `attempt_id`, the gate opened, the address to type.
    ///
    /// `window_s` is the user's choice, clamped to the documented maximum (`ipc.proto`:
    /// «max 120»); the ceremony's own limits (3 pending, 3 attempts, 120 s) live in
    /// `identity::PairingWindow`.
    pub fn open(
        &mut self,
        now_ms: u64,
        window_s: u32,
        listen: SocketAddr,
    ) -> Result<Window, (String, String)> {
        self.open_for(now_ms, window_s, listen, None)
    }

    pub fn open_for(
        &mut self,
        now_ms: u64,
        window_s: u32,
        listen: SocketAddr,
        requester: Option<geometry::NodeId>,
    ) -> Result<Window, (String, String)> {
        let seconds = window_s.clamp(1, 120);
        if self
            .window
            .as_ref()
            .is_some_and(|window| now_ms < window.deadline_ms)
        {
            // One window at a time: a second `StartPairing` while the first is open would
            // replace an `attempt_id` the other computer may already hold.
            return Err((
                "PAIRING_WINDOW_OPEN".to_owned(),
                "a pairing window is already open".to_owned(),
            ));
        }
        let mut opened = identity::open_window(now_ms)
            .map_err(|error| ("PAIRING_FAILED".to_owned(), error.to_string()))?;
        if let Some(requester) = requester {
            opened.restrict_to(requester);
        }
        let attempt_id = *opened.attempt_id();
        self.gate.open(opened);
        let window = Window {
            attempt_id,
            address: listen.to_string(),
            deadline_ms: now_ms.saturating_add(u64::from(seconds) * 1000),
            seconds,
        };
        self.window = Some(window.clone());
        Ok(window)
    }

    /// Closes the window; returns it when one was open.
    pub fn close(&mut self) -> Option<Window> {
        let window = self.window.take()?;
        self.gate.close();
        // Dropping the prompt senders produces PAIRING_GONE immediately. A
        // pending outgoing dial can still supply its prompt after this close.
        if !self.dial.as_ref().is_some_and(|(id, _)| {
            self.ceremonies
                .get(id)
                .is_some_and(|ceremony| !ceremony.superseded)
        }) {
            self.waiting.clear();
        }
        // A ceremony of the closed window has nobody left to admit: tell each waiting
        // caller instead of leaving it until its own timeout.
        for ceremony in self
            .ceremonies
            .values_mut()
            .filter(|ceremony| ceremony.window_attempt == Some(window.attempt_id))
        {
            ceremony.cancel("the local pairing window was closed");
        }
        Some(window)
    }

    /// After sleep neither an incoming gate nor an outgoing confirmation
    /// may keep the remainder of a clock that stopped while asleep.
    pub(super) fn interrupt(&mut self) -> Option<Window> {
        let closed = self.close();
        self.waiting.clear();
        let reason = "the desktop session was interrupted";
        for ceremony in self.ceremonies.values_mut() {
            ceremony.cancel(reason);
        }
        if let Some((_, dial)) = self.dial.take() {
            let _ = dial.send(Err(("PAIRING_CANCELLED".to_owned(), reason.to_owned())));
        }
        closed
    }

    /// Closes the window if its deadline passed. Returns it when it did.
    pub fn expire(&mut self, now_ms: u64) -> Option<Window> {
        match &self.window {
            Some(window) if now_ms >= window.deadline_ms => self.close(),
            _ => None,
        }
    }

    /// Ends every ceremony whose prompt outlived its deadline: the answer is a refusal, so the
    /// task (a dialer whose peer died never gets a window close to do it) reports `Rejected`
    /// and the prompt is not replayed to every `GetStatus` for ever. Returns how many ended.
    pub fn expire_ceremonies(&mut self, now_ms: u64) -> usize {
        let mut ended = 0;
        for ceremony in self.ceremonies.values_mut() {
            if ceremony.prompt.is_some() && now_ms >= ceremony.prompt_deadline_ms {
                if let Some(answer) = ceremony.answer.take() {
                    let _ = answer.send(false);
                    ended += 1;
                }
            }
        }
        ended
    }

    /// One ceremony is over: the window counts the attempt, and a spent window closes
    /// (`identity::PairingWindow::finish` — «3 попытки на 120 s»).
    pub fn finish(&self, now_ms: u64, attempt_id: AttemptId) {
        self.gate.finish(now_ms, attempt_id);
    }

    /// Registers the newest ceremony and cancels every older pending one.
    ///
    /// The per-connection key fences queued prompts, outcomes and user answers; the
    /// admitted window id is kept separately for handshake-budget accounting.
    pub fn begin(&mut self) -> (CeremonyId, oneshot::Receiver<bool>, oneshot::Receiver<()>) {
        for ceremony in self.ceremonies.values_mut() {
            ceremony.cancel("a newer pairing attempt replaced this ceremony");
        }
        let ceremony_id = self.next_ceremony_id();
        let (answer, receiver) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        self.ceremonies.insert(
            ceremony_id,
            Ceremony {
                answer: Some(answer),
                reply: None,
                address: None,
                prompt: None,
                prompt_deadline_ms: u64::MAX,
                cancel: Some(cancel),
                superseded: false,
                window_attempt: None,
            },
        );
        (ceremony_id, receiver, cancelled)
    }

    /// Binds only accepted ceremonies to their admitted window's accounting.
    pub fn accepted(&mut self, ceremony_id: CeremonyId, attempt_id: AttemptId) {
        if let Some(ceremony) = self.ceremonies.get_mut(&ceremony_id) {
            ceremony.window_attempt = Some(attempt_id);
        }
    }

    /// A [`CeremonyId`] no live ceremony holds: a monotonic counter plus a random tail, so it
    /// stays unique even if the OS RNG is unavailable.
    fn next_ceremony_id(&mut self) -> CeremonyId {
        self.ceremony_seq = self.ceremony_seq.wrapping_add(1);
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&self.ceremony_seq.to_le_bytes());
        if let Ok(random) = identity::random16() {
            id[8..].copy_from_slice(&random[..8]);
        }
        id
    }

    /// The user's decision for one ceremony.
    ///
    /// The answer to the caller comes later — when the other side confirms — so the channel
    /// it arrives on is returned here and resolved in [`Pairing::on_event`]. An error is
    /// final: nobody is waiting for an answer this ceremony can give.
    pub fn answer(
        &mut self,
        ceremony_id: &CeremonyId,
        approve: bool,
    ) -> Result<oneshot::Receiver<Verdict>, Refusal> {
        let Some(ceremony) = self.ceremonies.get_mut(ceremony_id) else {
            return Err((
                "UNKNOWN_ATTEMPT".to_owned(),
                "no ceremony is waiting for an answer with that ceremony id".to_owned(),
            ));
        };
        if ceremony.superseded {
            return Err((
                "PAIRING_CANCELLED".to_owned(),
                "a newer pairing attempt replaced this ceremony".to_owned(),
            ));
        }
        let Some(answer) = ceremony.answer.take() else {
            return Err((
                "ALREADY_ANSWERED".to_owned(),
                "this ceremony was already answered".to_owned(),
            ));
        };
        let (sender, receiver) = oneshot::channel();
        ceremony.reply = Some(sender);
        if answer.send(approve).is_err() {
            // The task is gone (the window closed, the ceremony failed): resolve the caller
            // here so it is never left waiting for an outcome that cannot come.
            if let Some(ceremony) = self.ceremonies.remove(ceremony_id) {
                if let Some(reply) = ceremony.reply {
                    let _ = reply.send(Err((
                        "PAIRING_GONE".to_owned(),
                        "the ceremony ended before the answer".to_owned(),
                    )));
                }
            }
        }
        Ok(receiver)
    }

    /// Waits for the next prompt (the control channel's `pair-prompt`).
    ///
    /// The GUI is told through `PairingPrompt`; this is for the one caller that has no event
    /// stream of its own, and it is resolved by the same [`Event::Prompt`].
    pub fn wait_for_prompt(&mut self) -> oneshot::Receiver<Prompt> {
        let (sender, receiver) = oneshot::channel();
        self.waiting.push(sender);
        receiver
    }

    /// A dial has started: the reply waits for the driver (or the failure).
    pub fn dial_started(&mut self, ceremony_id: CeremonyId) -> oneshot::Receiver<Verdict> {
        let (sender, receiver) = oneshot::channel();
        if let Some((_, previous)) = self.dial.replace((ceremony_id, sender)) {
            let _ = previous.send(Err((
                "PAIRING_CANCELLED".to_owned(),
                "a newer pairing attempt replaced this dial".to_owned(),
            )));
        }
        receiver
    }

    /// The dial did not reach a ceremony: an address that is not `ip:port`, a peer that
    /// refused the connection, a TLS failure. The ceremony registered before the dial goes
    /// with it.
    pub fn dial_failed(&mut self, ceremony_id: &CeremonyId, code: &str, detail: String) {
        self.ceremonies.remove(ceremony_id);
        if let Some((_, dial)) = self.dial.take_if(|(id, _)| id == ceremony_id) {
            if self.window.is_none() {
                self.waiting.clear();
            }
            let _ = dial.send(Err((code.to_owned(), detail)));
        }
    }

    /// Folds one report from a ceremony task into the loop's state.
    ///
    /// The dialer's own reply (`PairWith`) is resolved here, the moment the prompt exists —
    /// that is the answer `PairWith` promises. The ceremony's verdict is **not**: it is handed
    /// to the caller in [`PublishedEvent::Finished`], because a window told "paired" must be
    /// able to rely on the `TRUSTED_PEER` record being on disk, and only the caller writes it.
    pub fn on_event(&mut self, event: Event, now_ms: u64) -> Option<PublishedEvent> {
        match event {
            Event::DialFailed {
                ceremony_id,
                code,
                detail,
            } => {
                self.dial_failed(&ceremony_id, &code, detail);
                None
            }
            Event::Prompt(prompt) => {
                let prompt = *prompt;
                let ceremony = self.ceremonies.get_mut(&prompt.ceremony_id)?;
                if ceremony.superseded {
                    return None;
                }
                {
                    ceremony.address = prompt.address.clone();
                    ceremony.prompt = Some(prompt.clone());
                    ceremony.prompt_deadline_ms = now_ms.saturating_add(
                        u64::try_from(DECISION_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
                    );
                }
                // A waiter whose receiver is gone has nobody to tell; `send` consumes it.
                for waiter in std::mem::take(&mut self.waiting) {
                    let _ = waiter.send(prompt.clone());
                }
                if let Some((_, dial)) = self.dial.take_if(|(id, _)| *id == prompt.ceremony_id) {
                    let _ = dial.send(Ok(()));
                }
                Some(PublishedEvent::Prompt(prompt))
            }
            Event::Finished {
                ceremony_id,
                outcome,
            } => {
                let ceremony = self.ceremonies.remove(&ceremony_id)?;
                let cancelled = ceremony.superseded
                    || ceremony.window_attempt.is_some_and(|attempt| {
                        self.window
                            .as_ref()
                            .is_none_or(|window| window.attempt_id != attempt)
                    });
                let outcome = if cancelled {
                    Outcome::Rejected
                } else {
                    outcome
                };
                // The window counts this ceremony whichever way it ended (`pending -= 1`,
                // `attempts += 1`), and `PairingGate::finish` closes it once the three
                // handshakes are spent. A successful pairing closes it at once
                // (`docs/05-protocol.md`: «Коммит: ... paired-канал закрывается»).
                if let Some(attempt_id) = ceremony.window_attempt {
                    self.finish(now_ms, attempt_id);
                }
                let paired = matches!(outcome, Outcome::Paired(_));
                let window_closed = if !cancelled && (paired || self.gate.window(now_ms).is_none())
                {
                    self.close()
                } else {
                    None
                };
                let status = match &outcome {
                    _ if cancelled => {
                        "pairing cancelled: this attempt is no longer active".to_owned()
                    }
                    Outcome::Paired(peer) => format!("paired with {}", peer.display_name),
                    Outcome::Rejected => "pairing rejected".to_owned(),
                    Outcome::Failed(detail) => format!("pairing failed: {detail}"),
                };
                let address = ceremony.address;
                // Who waits for the verdict, if anybody: the caller resolves it *after* it
                // made the outcome durable (see the method's own comment).
                let reply = ceremony.reply;
                Some(PublishedEvent::Finished {
                    ceremony_id,
                    cancelled,
                    outcome,
                    window_closed,
                    address,
                    status,
                    reply,
                })
            }
        }
    }
}

/// What the loop has to publish after folding one event in.
pub enum PublishedEvent {
    /// A code for the user: push `PairingPrompt`.
    Prompt(Prompt),
    /// A ceremony ended: push the closed window (when it was this node's), report the
    /// outcome in the status line, and let the loop persist a fresh `TrustedPeer`.
    Finished {
        /// The local ceremony this outcome belongs to: unique per connection, and the id the
        /// same GUI saw in `PairingPrompt`/`PairingAnswer`. It is what `PairingResult`
        /// carries back — never the window's shared network `attempt_id`.
        ceremony_id: CeremonyId,
        cancelled: bool,
        /// How it ended.
        outcome: Outcome,
        /// The window that just closed, if this node opened it.
        window_closed: Option<Window>,
        /// The address to remember for the peer.
        address: Option<String>,
        /// One line for `Status`/`status` and the log.
        status: String,
        /// Whoever is waiting for the verdict (`PairingAnswer`, the CLI's `pair-answer`).
        ///
        /// The loop resolves it after persisting the outcome, so an `Ok` here means the
        /// `TRUSTED_PEER` record is on disk, not that it is about to be written.
        reply: Option<oneshot::Sender<Verdict>>,
    },
}

/// The address to remember for a ceremony, from the two sides' points of view.
///
/// The dialer typed the opener's address, so the address it observed *is* the peer's input
/// endpoint and its port is real. The opener only sees the dialer's *source* address, whose
/// port is ephemeral, so it takes the IP from the socket and the port from
/// `PairHello.listen_port` — the port the dialer actually listens on, or the documented
/// default when it sent `0` (`docs/05-protocol.md`). `crate::pair` does the same for the
/// CLI's own ceremony, and this delegates to that one implementation.
pub fn peer_address(opener: bool, observed: Option<&str>, listen_port: u16) -> Option<String> {
    crate::pair::peer_address(opener, observed, listen_port)
}

/// Runs one ceremony from an existing driver and reports through `events`.
///
/// The task owns the driver, so a peer that stalls delays one ceremony and nothing else:
/// not the loop, and not the other candidates the window may admit.
pub async fn run(
    mut driver: PairingDriver,
    ceremony_id: CeremonyId,
    answer: oneshot::Receiver<bool>,
    mut cancelled: oneshot::Receiver<()>,
    opener: bool,
    local_fingerprint: String,
    events: mpsc::Sender<Event>,
) {
    let prompt = Prompt {
        ceremony_id,
        peer_name: driver.peer_display_name().to_owned(),
        sas_code: driver.sas().text(),
        sas_ceremony_version: driver.sas_ceremony_version(),
        local_fingerprint,
        peer_fingerprint: driver.peer_fingerprint(),
        address: peer_address(opener, driver.address(), driver.peer_listen_port()),
    };
    if events.send(Event::Prompt(Box::new(prompt))).await.is_err() {
        return;
    }
    let outcome = tokio::select! {
        biased;
        _ = &mut cancelled => {
            let _ = tokio::time::timeout(DECISION_TIMEOUT, driver.reject()).await;
            Outcome::Rejected
        }
        result = tokio::time::timeout(DECISION_TIMEOUT, driver.decide(answer)) => {
            match result {
                Ok(Ok(peer)) => Outcome::Paired(Box::new(peer)),
                Ok(Err(identity::PairError::Rejected(_))) => Outcome::Rejected,
                Ok(Err(error)) => Outcome::Failed(error.to_string()),
                Err(_) => Outcome::Failed("the other computer did not confirm in time".to_owned()),
            }
        }
    };
    let _ = events
        .send(Event::Finished {
            ceremony_id,
            outcome,
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_pairing() -> Pairing {
        let mut pairing = Pairing::new(transport::PairingGate::closed());
        pairing
            .open(0, 120, "127.0.0.1:47901".parse().expect("an address"))
            .expect("the window opens");
        pairing
    }

    #[test]
    fn newest_dial_cancels_first_and_fences_queued_events() {
        let mut pairing = open_pairing();
        let (first, _answer_first, mut cancelled) = pairing.begin();
        let mut first_dial = pairing.dial_started(first);
        let (second, _answer_second, _cancelled) = pairing.begin();
        let mut second_dial = pairing.dial_started(second);
        assert_ne!(first, second);
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert_eq!(
            first_dial.try_recv().unwrap().unwrap_err().0,
            "PAIRING_CANCELLED"
        );
        assert_eq!(
            pairing.answer(&first, true).unwrap_err().0,
            "PAIRING_CANCELLED"
        );
        assert!(pairing
            .on_event(super::expiry_tests::prompt(first), 1)
            .is_none());
        pairing.on_event(
            Event::DialFailed {
                ceremony_id: first,
                code: "OLD_FAILURE".into(),
                detail: String::new(),
            },
            1,
        );
        assert!(matches!(
            second_dial.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            pairing.on_event(super::expiry_tests::prompt(second), 2),
            Some(PublishedEvent::Prompt(_))
        ));
        assert!(second_dial.try_recv().unwrap().is_ok());
        assert_eq!(pairing.pending_prompt(3).unwrap().ceremony_id, second);
        assert!(pairing.answer(&second, true).is_ok());
    }

    #[test]
    fn stale_success_never_commits_or_closes_the_newest_window() {
        let mut pairing = open_pairing();
        let (first, _answer, _cancelled) = pairing.begin();
        let (second, _answer, _cancelled) = pairing.begin();
        let peer = PairedPeer {
            node_id: geometry::NodeId::new([9; 32]),
            display_name: "LAPTOP".to_owned(),
            sas: identity::SasCode::from_exporter_bytes([0; identity::sas::EXPORTER_BYTES]),
            fingerprint: String::new(),
        };
        assert!(matches!(
            pairing.on_event(
                Event::Finished {
                    ceremony_id: first,
                    outcome: Outcome::Paired(Box::new(peer.clone())),
                },
                1
            ),
            Some(PublishedEvent::Finished {
                outcome: Outcome::Rejected,
                cancelled: true,
                window_closed: None,
                ..
            })
        ));
        assert!(pairing.window().is_some());
        assert!(pairing.answer(&first, true).is_err());
        assert!(matches!(
            pairing.on_event(
                Event::Finished {
                    ceremony_id: second,
                    outcome: Outcome::Paired(Box::new(peer)),
                },
                2
            ),
            Some(PublishedEvent::Finished {
                outcome: Outcome::Paired(_),
                cancelled: false,
                window_closed: Some(_),
                ..
            })
        ));
    }

    /// R4: a rejected attempt is one of the window's three; it must not close it.
    #[test]
    fn a_rejected_attempt_leaves_the_window_open() {
        let mut pairing = open_pairing();
        let (ceremony, _answer, _cancelled) = pairing.begin();
        pairing.on_event(
            Event::Finished {
                ceremony_id: ceremony,
                outcome: Outcome::Rejected,
            },
            1,
        );
        assert!(
            pairing.window().is_some(),
            "one rejected attempt must not close the window"
        );
        assert!(
            pairing.gate.window(1).is_some(),
            "the gate window stays open too"
        );
    }

    #[test]
    fn close_cancels_owned_opener_before_prompt_and_fences_late_events() {
        let mut pairing = open_pairing();
        let attempt = pairing.window().unwrap().attempt_id;
        let (id, _answer, mut cancelled) = pairing.begin();
        pairing.accepted(id, attempt);
        assert!(pairing.close().is_some());
        assert!(pairing.gate.window(1).is_none());
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert!(pairing.pending_prompt(1).is_none());
        assert!(pairing
            .on_event(super::expiry_tests::prompt(id), 1)
            .is_none());
        assert!(matches!(
            pairing.on_event(
                Event::Finished {
                    ceremony_id: id,
                    outcome: Outcome::Rejected,
                },
                2
            ),
            Some(PublishedEvent::Finished {
                cancelled: true,
                outcome: Outcome::Rejected,
                ..
            })
        ));
        assert!(pairing.close().is_none(), "closing twice is safe");
    }

    #[test]
    fn sleep_also_cancels_outgoing_dials_and_displayed_confirmations() {
        let mut pairing = open_pairing();
        let (id, _, mut cancelled) = pairing.begin();
        let mut dial = pairing.dial_started(id);
        assert!(pairing.interrupt().is_some());
        assert!(pairing.gate.window(1).is_none());
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert_eq!(dial.try_recv().unwrap().unwrap_err().0, "PAIRING_CANCELLED");
        assert!(pairing
            .on_event(super::expiry_tests::prompt(id), 1)
            .is_none());
        let (id, _answer, mut cancelled) = pairing.begin();
        pairing.on_event(super::expiry_tests::prompt(id), 2);
        assert!(pairing.pending_prompt(3).is_some());
        pairing.interrupt();
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert!(pairing.pending_prompt(4).is_none());
        assert_eq!(
            pairing.answer(&id, true).unwrap_err().0,
            "PAIRING_CANCELLED"
        );
    }

    #[test]
    fn a_closed_window_resolves_a_stranded_prompt_waiter() {
        use oneshot::error::TryRecvError;
        let mut pairing = open_pairing();
        let mut pending = pairing.wait_for_prompt();
        assert!(pairing.close().is_some());
        assert!(matches!(pending.try_recv(), Err(TryRecvError::Closed)));

        let mut pairing = open_pairing();
        let mut first = pairing.wait_for_prompt();
        let mut second = pairing.wait_for_prompt();
        assert!(pairing.expire(119_999).is_none());
        assert!(matches!(first.try_recv(), Err(TryRecvError::Empty)));
        assert!(pairing.expire(120_000).is_some());
        assert!(matches!(first.try_recv(), Err(TryRecvError::Closed)));
        assert!(matches!(second.try_recv(), Err(TryRecvError::Closed)));
    }

    #[test]
    fn failed_or_interrupted_dials_cannot_leave_the_cli_waiting_for_a_prompt() {
        for interrupt in [false, true] {
            let mut pairing = Pairing::default();
            let (id, _answer, _cancelled) = pairing.begin();
            let _dial = pairing.dial_started(id);
            let mut waiter = pairing.wait_for_prompt();
            if interrupt {
                pairing.interrupt();
            } else {
                pairing.dial_failed(&id, "PAIRING_FAILED", "connection refused".into());
            }
            assert!(matches!(
                waiter.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
        }
    }

    #[test]
    fn closing_local_window_does_not_cancel_an_unrelated_outgoing_dial() {
        let mut pairing = open_pairing();
        let (id, _answer, mut cancelled) = pairing.begin();
        let mut dial = pairing.dial_started(id);
        let mut waiter = pairing.wait_for_prompt();
        pairing.close();
        assert!(matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            pairing.on_event(super::expiry_tests::prompt(id), 1),
            Some(PublishedEvent::Prompt(_))
        ));
        assert_eq!(waiter.try_recv().unwrap().ceremony_id, id);
        assert!(dial.try_recv().unwrap().is_ok());
        assert!(pairing.answer(&id, true).is_ok());
    }
}
#[cfg(test)]
mod expiry_tests {
    use super::*;

    pub(super) fn prompt(ceremony_id: CeremonyId) -> Event {
        Event::Prompt(Box::new(Prompt {
            ceremony_id,
            peer_name: "dead".to_owned(),
            sas_code: "123456".to_owned(),
            sas_ceremony_version: 1,
            local_fingerprint: String::new(),
            peer_fingerprint: String::new(),
            address: None,
        }))
    }

    /// 18a: a dialer whose peer died has no window to close the ceremony, and its code was
    /// replayed to every `GetStatus` for ever.
    #[test]
    fn a_prompt_expires_with_its_ceremony_and_is_not_replayed() {
        let mut pairing = Pairing::default();
        let (id, mut answer, _cancelled) = pairing.begin();
        pairing.on_event(prompt(id), 1_000);
        assert!(pairing.pending_prompt(1_001).is_some());
        let deadline = 1_000 + u64::try_from(DECISION_TIMEOUT.as_millis()).expect("fits");
        assert!(pairing.pending_prompt(deadline - 1).is_some());
        assert!(pairing.pending_prompt(deadline).is_none(), "not replayed");
        assert_eq!(pairing.expire_ceremonies(deadline - 1), 0);
        assert_eq!(pairing.expire_ceremonies(deadline), 1);
        assert_eq!(answer.try_recv(), Ok(false), "the task is told no");
        assert_eq!(pairing.expire_ceremonies(deadline + 1), 0, "once");
    }
}
