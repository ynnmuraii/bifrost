//! The async driver: tokio + tokio-rustls around the sans-IO ceremony.
//!
//! This module owns everything that touches the world: the TCP socket, the TLS
//! handshake, the exporter query and the `PairingEnvelope` framing. It feeds
//! [`crate::pairing::PairingFsm`] and executes its outputs, so the ceremony rules stay
//! testable without a socket while the demo still exercises the real stack.
//!
//! # Message order (`docs/05-protocol.md`)
//!
//! The opener sends Hello first. Version 1 exchanges commitments in Hello before
//! either side reveals its fresh contribution. Only verified reveals produce a SAS.
//! A peer explicitly advertising version zero uses the legacy ceremony instead.
//!
//! # Framing
//!
//! Every message is `4-byte big-endian length || PairingEnvelope` on
//! [`Channel::Pairing`], whose limit is `MAX_FRAME_PAIRING = 8192` bytes
//! (`crates/protocol`). The driver reads the four prefix bytes first and refuses a length
//! outside `1..=limit` before allocating anything of that size, then delegates the decode
//! to `protocol::frame::decode_message` so the authoritative limit checks live in exactly
//! one place.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use protocol::frame::{decode_message, encode_message, Channel};
use protocol::wire::{pairing_envelope, PairHello, PairingEnvelope};
use rustls::pki_types::CertificateDer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use geometry::NodeId;

use crate::config::{pairing_client_config, pairing_server_config, server_name};
use crate::key::{IdentityError, NodeIdentity};
use crate::pairing::{
    AttemptId, PairingFsm, PairingInput, PairingOutput, PairingState, PairingWindow,
    RejectionReason,
};
use crate::sas::{
    SasCode, SasContext, SasContribution, COMMITMENT_EXPORTER_LABEL, COMMITMENT_VERSION,
    EXPORTER_BYTES, EXPORTER_LABEL,
};
use crate::spki::{fingerprint, fingerprint_grouped};
use crate::trust::TrustedPeer;
use crate::verify::peer_node_id;

/// Failures of the pairing driver.
#[derive(Debug)]
pub enum PairError {
    /// Socket or stream I/O failed.
    Io(std::io::Error),
    /// The TLS handshake failed.
    Tls(rustls::Error),
    /// A peer certificate was unusable (see [`crate::verify::pin_error`] for a pin
    /// refusal inside a handshake error).
    Pin(crate::verify::PinError),
    /// A frame was malformed, oversized, or an unexpected message arrived.
    Protocol(String),
    /// The ceremony rejected the peer.
    Rejected(RejectionReason),
    /// The local identity could not be prepared.
    Identity(IdentityError),
    /// The ceremony did not finish inside the window.
    Timeout,
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PairError::Io(error) => write!(f, "socket error: {error}"),
            PairError::Tls(error) => write!(f, "tls handshake failed: {error}"),
            PairError::Pin(error) => write!(f, "{error}"),
            PairError::Protocol(detail) => write!(f, "pairing protocol error: {detail}"),
            PairError::Rejected(reason) => write!(f, "pairing rejected: {reason:?}"),
            PairError::Identity(error) => write!(f, "{error}"),
            PairError::Timeout => write!(f, "the pairing window ran out"),
        }
    }
}

impl std::error::Error for PairError {}

impl From<std::io::Error> for PairError {
    fn from(error: std::io::Error) -> Self {
        PairError::Io(error)
    }
}

impl From<IdentityError> for PairError {
    fn from(error: IdentityError) -> Self {
        PairError::Identity(error)
    }
}

/// A completed ceremony, from one side's point of view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedPeer {
    /// The peer's `node_id`.
    pub node_id: NodeId,
    /// The peer's `Hello.display_name`.
    pub display_name: String,
    /// The comparison code both users saw.
    pub sas: SasCode,
    /// Plain hex fingerprint of `node_id`, for "Подробнее".
    pub fingerprint: String,
}

impl PairedPeer {
    /// The `TRUSTED_PEER` record to persist (`paired_at` is the caller's wall clock).
    pub fn trusted_peer(
        &self,
        paired_at_unix_ms: i64,
        last_address: Option<String>,
    ) -> TrustedPeer {
        TrustedPeer::paired(
            self.node_id,
            self.display_name.clone(),
            last_address,
            paired_at_unix_ms,
        )
    }
}

/// Either side of a live pairing connection.
enum Stream {
    /// The window opener's side (TLS server).
    Server(Box<tokio_rustls::server::TlsStream<TcpStream>>),
    /// The dialer's side.
    Client(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl Stream {
    fn peer_certificate(&self) -> Option<CertificateDer<'static>> {
        match self {
            Stream::Server(stream) => stream.get_ref().1.peer_certificates()?.first().cloned(),
            Stream::Client(stream) => stream.get_ref().1.peer_certificates()?.first().cloned(),
        }
    }

    /// The RFC 8446 §7.5 exporter, with `attempt_id` as the context.
    fn export_attempt_material(
        &self,
        attempt_id: &AttemptId,
    ) -> Result<[u8; EXPORTER_BYTES], PairError> {
        let output = [0u8; EXPORTER_BYTES];
        let filled =
            match self {
                Stream::Server(stream) => stream.get_ref().1.export_keying_material(
                    output,
                    EXPORTER_LABEL,
                    Some(attempt_id),
                ),
                Stream::Client(stream) => stream.get_ref().1.export_keying_material(
                    output,
                    EXPORTER_LABEL,
                    Some(attempt_id),
                ),
            };
        filled.map_err(|error| PairError::Protocol(format!("export_keying_material: {error}")))
    }

    fn export_commitment_channel(&self) -> Result<[u8; 32], PairError> {
        let output = [0; 32];
        let result = match self {
            Stream::Server(stream) => stream.get_ref().1.export_keying_material(
                output,
                COMMITMENT_EXPORTER_LABEL,
                Some(&[]),
            ),
            Stream::Client(stream) => stream.get_ref().1.export_keying_material(
                output,
                COMMITMENT_EXPORTER_LABEL,
                Some(&[]),
            ),
        };
        result.map_err(|_| PairError::Protocol("SAS channel exporter failed".into()))
    }

    async fn write_frame(&mut self, envelope: &PairingEnvelope) -> Result<(), PairError> {
        let bytes = encode_message(Channel::Pairing, envelope)
            .map_err(|error| PairError::Protocol(format!("{error:?}")))?;
        match self {
            Stream::Server(stream) => stream.write_all(&bytes).await?,
            Stream::Client(stream) => stream.write_all(&bytes).await?,
        }
        Ok(())
    }

    async fn read_frame(&mut self) -> Result<PairingEnvelope, PairError> {
        let mut prefix = [0u8; 4];
        match self {
            Stream::Server(stream) => stream.read_exact(&mut prefix).await?,
            Stream::Client(stream) => stream.read_exact(&mut prefix).await?,
        };
        let length = u32::from_be_bytes(prefix) as usize;
        let limit = Channel::Pairing.max_frame_len();
        if length == 0 || length > limit {
            return Err(PairError::Protocol(format!(
                "pairing frame length {length} outside 1..={limit}"
            )));
        }
        let mut framed = vec![0u8; 4 + length];
        framed[..4].copy_from_slice(&prefix);
        match self {
            Stream::Server(stream) => stream.read_exact(&mut framed[4..]).await?,
            Stream::Client(stream) => stream.read_exact(&mut framed[4..]).await?,
        };
        decode_message::<PairingEnvelope>(Channel::Pairing, &framed)
            .map_err(|error| PairError::Protocol(format!("{error:?}")))?
            .ok_or_else(|| PairError::Protocol("incomplete pairing frame".into()))
    }
}

/// A live ceremony: the code is known, the user decides.
pub struct PairingDriver {
    stream: Stream,
    fsm: PairingFsm,
    peer_node_id: NodeId,
    peer_display_name: String,
    sas: SasCode,
    /// Zero is explicitly legacy; one denotes the verified commitment ceremony.
    sas_ceremony_version: u32,
    address: Option<String>,
    /// This node's own `network.port_input`, advertised in `PairHello.listen_port` so the
    /// opener can record a dialer that does not listen on the documented 47901.
    listen_port: u16,
    /// The raw `PairHello.listen_port` the peer sent (0 = it listens on the default).
    peer_listen_port: u16,
    /// Incremental decision frame retained when a local answer interrupts a socket read.
    decision_frame: Vec<u8>,
    decision_length: usize,
}

impl PairingDriver {
    /// The code both users must compare.
    pub const fn sas(&self) -> SasCode {
        self.sas
    }

    /// The explicitly negotiated SAS ceremony; legacy peers never report version one.
    pub const fn sas_ceremony_version(&self) -> u32 {
        self.sas_ceremony_version
    }

    /// The peer identity the code authenticates.
    pub const fn peer_node_id(&self) -> &NodeId {
        &self.peer_node_id
    }

    /// The peer's advertised name (non-authoritative: «Название устройства/адрес не
    /// являются идентичностью»).
    pub fn peer_display_name(&self) -> &str {
        &self.peer_display_name
    }

    /// `aa:bb:...` fingerprint, for the "Подробнее" view (ADR-010).
    pub fn peer_fingerprint(&self) -> String {
        fingerprint_grouped(&self.peer_node_id)
    }

    /// The ceremony state.
    pub const fn state(&self) -> PairingState {
        self.fsm.state()
    }

    /// The `attempt_id` of this ceremony.
    pub const fn attempt_id(&self) -> &AttemptId {
        self.fsm.attempt_id()
    }

    /// The address this ceremony used, for `TRUSTED_PEER.last_address`.
    pub fn address(&self) -> Option<&str> {
        self.address.as_deref()
    }

    /// The port the peer says it listens on (`PairHello.listen_port`).
    ///
    /// `0` means the peer left it at the documented default, and the caller turns that
    /// into [`protocol::PORT_INPUT_CONTROL`] when it builds the address. The opener needs
    /// this because it only ever sees the dialer's *source* port, which is ephemeral.
    pub const fn peer_listen_port(&self) -> u16 {
        self.peer_listen_port
    }

    /// Watches the peer even while the local SAS prompt is unanswered.
    /// Reads are cancellation-safe: partial framing stays with this driver.
    pub async fn decide(
        &mut self,
        mut answer: tokio::sync::oneshot::Receiver<bool>,
    ) -> Result<PairedPeer, PairError> {
        let mut local_answered = false;
        let mut remote_answered = false;
        loop {
            tokio::select! {
                biased;
                approved = &mut answer, if !local_answered => {
                    local_answered = true;
                    let outputs = self.fsm.handle(PairingInput::LocalDecision {
                        approved: approved.unwrap_or(false),
                    });
                    self.execute(outputs).await?;
                }
                envelope = self.read_decision() => {
                    let envelope = envelope?;
                    let (approved, addressee) =
                        decision_of(&envelope, self.fsm.attempt_id())?;
                    if remote_answered && approved {
                        return Err(PairError::Protocol("duplicate peer approval".into()));
                    }
                    remote_answered = true;
                    let outputs = self.fsm.handle(PairingInput::RemoteDecision {
                        approved,
                        peer_node_id: addressee,
                    });
                    self.execute(outputs).await?;
                }
            }
            if self.fsm.state() == PairingState::Committed {
                return Ok(self.paired());
            }
        }
    }

    async fn read_decision(&mut self) -> Result<PairingEnvelope, PairError> {
        loop {
            let target = if self.decision_length == 0 {
                4
            } else {
                self.decision_length
            };
            if self.decision_frame.len() == target {
                if self.decision_length != 0 {
                    let envelope =
                        decode_message::<PairingEnvelope>(Channel::Pairing, &self.decision_frame)
                            .map_err(|error| PairError::Protocol(format!("{error:?}")))?
                            .ok_or_else(|| {
                                PairError::Protocol("incomplete decision frame".into())
                            })?;
                    self.decision_frame.clear();
                    self.decision_length = 0;
                    return Ok(envelope);
                }
                let length = u32::from_be_bytes(
                    self.decision_frame[..4]
                        .try_into()
                        .expect("four-byte prefix"),
                ) as usize;
                if length == 0 || length > Channel::Pairing.max_frame_len() {
                    return Err(PairError::Protocol("invalid decision frame length".into()));
                }
                self.decision_length = 4 + length;
                continue;
            }
            let mut bytes = [0u8; 1024];
            let count = (target - self.decision_frame.len()).min(bytes.len());
            let read = match &mut self.stream {
                Stream::Server(stream) => stream.read(&mut bytes[..count]).await?,
                Stream::Client(stream) => stream.read(&mut bytes[..count]).await?,
            };
            if read == 0 {
                return Err(PairError::Io(std::io::ErrorKind::UnexpectedEof.into()));
            }
            self.decision_frame.extend_from_slice(&bytes[..read]);
        }
    }

    /// Approves locally and finishes with the peer's decision.
    ///
    /// This is the GUI's "the codes are equal" button: it writes `PairDecision{approved}`
    /// and then waits for the peer's answer. The caller persists the returned record
    /// atomically ([`PairedPeer::trusted_peer`] + [`crate::trust::TrustStore::trust`]).
    pub async fn approve(mut self) -> Result<PairedPeer, PairError> {
        let outputs = self
            .fsm
            .handle(PairingInput::LocalDecision { approved: true });
        self.execute(outputs).await?;
        if self.fsm.state() == PairingState::Committed {
            return Ok(self.paired());
        }
        if self.fsm.state() != PairingState::LocalApproved {
            return Err(self.failure());
        }
        let envelope = self.stream.read_frame().await?;
        let (decision, addressee) = decision_of(&envelope, self.fsm.attempt_id())?;
        let outputs = self.fsm.handle(PairingInput::RemoteDecision {
            approved: decision,
            peer_node_id: addressee,
        });
        self.execute(outputs).await?;
        if self.fsm.state() == PairingState::Committed {
            Ok(self.paired())
        } else {
            Err(self.failure())
        }
    }

    /// Rejects locally, tells the peer, and writes nothing (nothing is ever written on
    /// this side, matching «Rejected --> [*]: audit only»).
    pub async fn reject(mut self) -> Result<(), PairError> {
        let outputs = self
            .fsm
            .handle(PairingInput::LocalDecision { approved: false });
        match self.execute(outputs).await {
            Err(PairError::Rejected(RejectionReason::UserRejected)) => Ok(()),
            result => result,
        }
    }

    fn paired(&self) -> PairedPeer {
        PairedPeer {
            node_id: self.peer_node_id,
            display_name: self.peer_display_name.clone(),
            sas: self.sas,
            fingerprint: fingerprint(&self.peer_node_id),
        }
    }

    fn failure(&self) -> PairError {
        match self.fsm.rejection() {
            Some(reason) => PairError::Rejected(reason),
            None => PairError::Protocol("the ceremony did not reach Committed".into()),
        }
    }

    async fn execute(&mut self, outputs: Vec<PairingOutput>) -> Result<(), PairError> {
        let mut rejection = None;
        for output in outputs {
            match output {
                PairingOutput::SendHello {
                    node_id,
                    display_name,
                    supports_sas,
                } => {
                    let envelope = self.envelope(pairing_envelope::Payload::Hello(PairHello {
                        node_id: node_id.as_bytes().to_vec(),
                        display_name,
                        supports_sas,
                        listen_port: u32::from(self.listen_port),
                        ..Default::default()
                    }));
                    self.stream.write_frame(&envelope).await?;
                }
                PairingOutput::SendDecision {
                    approved,
                    peer_node_id,
                } => {
                    let envelope = self.envelope(pairing_envelope::Payload::Decision(
                        protocol::wire::PairDecision {
                            approved,
                            peer_node_id: peer_node_id.as_bytes().to_vec(),
                        },
                    ));
                    self.stream.write_frame(&envelope).await?;
                }
                // Handled by the caller (GUI) once `approve`/`reject` is called.
                PairingOutput::ShowSas { .. } | PairingOutput::Commit { .. } => {}
                PairingOutput::Rejected { reason } => rejection = Some(reason),
                PairingOutput::Expired => return Err(PairError::Timeout),
            }
        }
        match rejection {
            Some(reason) => Err(PairError::Rejected(reason)),
            None => Ok(()),
        }
    }

    fn envelope(&self, payload: pairing_envelope::Payload) -> PairingEnvelope {
        PairingEnvelope {
            seq: 1,
            attempt_id: self.fsm.attempt_id().to_vec(),
            major: protocol::limits::PROTOCOL_MAJOR,
            minor: protocol::limits::PROTOCOL_MINOR,
            payload: Some(payload),
        }
    }
}

/// Waits for one dialer and runs the opener's half of the ceremony.
///
/// The listener must only be bound while the pairing window is open
/// (`docs/05-protocol.md`: «Пользователь открывает окно сопряжения на узле-сервере на
/// 120 s»), so the caller owns its lifetime; `window` supplies the `attempt_id`, the
/// deadline and the admission limits («не более 3 ожидающих peers»).
///
/// `local_display_name` is this node's `node.display_name`, the name the peer's prompt and
/// `TRUSTED_PEER` record show (`docs/05-protocol.md`: the name is a *label*, «Название
/// устройства/адрес не являются идентичностью» — never the identity, but the only name a
/// human on the other side has).
pub async fn accept_one(
    listener: &TcpListener,
    identity: &NodeIdentity,
    window: &mut PairingWindow,
    now_ms: u64,
    listen_port: u16,
    local_display_name: &str,
) -> Result<PairingDriver, PairError> {
    let mut handshake = AdmittedHandshake::new(window, now_ms)?;
    let config = pairing_server_config(identity)?;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let (tcp, address) = listener.accept().await?;
    let accepted = acceptor.accept(tcp).await.map_err(PairError::Io)?;
    // The TLS handshake concluded, so this is an attempt from here on, even if the caller
    // drops the future before the ceremony's first message.
    handshake.begin_ceremony();
    let result = accept_stream(
        accepted,
        identity,
        handshake.window(),
        Some(address.to_string()),
        listen_port,
        local_display_name,
    )
    .await;
    drop(handshake);
    result
}

/// The window slot one `accept_one` handshake holds from `admit` to the end of its future.
///
/// `PairingWindow::admit` charges `pending + attempts` against a single budget, so the slot
/// must never leak: an abandoned handshake *releases* it (`pending` only — a failed TLS
/// accept is not an attempt), while a ceremony that has begun *spends* it (`finish`), even
/// when the caller drops the future mid-ceremony. Both paths run from [`Drop`], and
/// `PairingWindow::finish` saturates, so the slot is retired exactly once.
struct AdmittedHandshake<'a> {
    window: &'a mut PairingWindow,
    stage: Stage,
}

enum Stage {
    /// Admitted; the TLS handshake has not completed.
    Admitted,
    /// The ceremony is running: the window spends an attempt.
    Ceremony,
}

impl<'a> AdmittedHandshake<'a> {
    fn new(window: &'a mut PairingWindow, now_ms: u64) -> Result<Self, PairError> {
        window.admit(now_ms).map_err(PairError::Rejected)?;
        Ok(Self {
            window,
            stage: Stage::Admitted,
        })
    }

    fn window(&self) -> &PairingWindow {
        self.window
    }

    /// The TLS handshake completed and the ceremony is about to run.
    fn begin_ceremony(&mut self) {
        self.stage = Stage::Ceremony;
    }
}

impl Drop for AdmittedHandshake<'_> {
    fn drop(&mut self) {
        match self.stage {
            Stage::Admitted => self.window.release_pending(),
            Stage::Ceremony => self.window.finish(),
        }
    }
}

/// Runs the opener's half of the ceremony on an already-handshaked `pair/1` stream.
///
/// This is the acceptor side used when the pairing window is served by the shared link
/// listener (`crates/transport`, ALPN `bifrost/pair/1`): the manager admitted the
/// dialer through its own gate before the handshake, so this function does **not** call
/// [`PairingWindow::admit`]/[`PairingWindow::finish`] — it only runs the one
/// [`opener_ceremony`] body on the stream and the window it is handed.
pub async fn accept_stream(
    stream: tokio_rustls::server::TlsStream<TcpStream>,
    identity: &NodeIdentity,
    window: &PairingWindow,
    address: Option<String>,
    listen_port: u16,
    local_display_name: &str,
) -> Result<PairingDriver, PairError> {
    opener_ceremony(
        Stream::Server(Box::new(stream)),
        identity,
        window,
        address,
        listen_port,
        local_display_name,
    )
    .await
}

/// Dials a window opener and runs the dialer's half of the ceremony.
///
/// `window` is one deadline for the whole dial — configuration, TCP, TLS and the
/// ceremony — so a peer that accepts the connection and then says nothing cannot hold the
/// caller past it. A dial that fails for its own reason keeps that error; only running out
/// of time is [`PairError::Timeout`]. Dropping the returned future closes the socket.
pub async fn dial(
    address: SocketAddr,
    identity: &NodeIdentity,
    window: Duration,
    listen_port: u16,
    local_display_name: &str,
) -> Result<PairingDriver, PairError> {
    tokio::time::timeout(
        window,
        dial_within(address, identity, listen_port, local_display_name),
    )
    .await
    .map_err(|_| PairError::Timeout)?
}

async fn dial_within(
    address: SocketAddr,
    identity: &NodeIdentity,
    listen_port: u16,
    local_display_name: &str,
) -> Result<PairingDriver, PairError> {
    let config = pairing_client_config(identity)?;
    let connector = TlsConnector::from(Arc::new(config));
    let tcp = TcpStream::connect(address).await?;
    let connected = connector
        .connect(server_name(address.ip()), tcp)
        .await
        .map_err(PairError::Io)?;
    let stream = Stream::Client(Box::new(connected));
    dialer_ceremony(
        stream,
        identity,
        Some(address.to_string()),
        listen_port,
        local_display_name,
    )
    .await
}

async fn opener_ceremony(
    mut stream: Stream,
    identity: &NodeIdentity,
    window: &PairingWindow,
    address: Option<String>,
    listen_port: u16,
    local_display_name: &str,
) -> Result<PairingDriver, PairError> {
    let attempt_id: AttemptId = *window.attempt_id();
    let mut fsm = PairingFsm::window_opener(identity.node_id(), local_display_name, attempt_id);
    if let Some(address) = address.clone() {
        fsm.set_address(address);
    }
    fsm.handle(PairingInput::WindowOpened { now_ms: 0 });
    fsm.handle(PairingInput::PeerAdmitted);

    let peer_node_id = presented_node_id(&stream)?;
    if window
        .requester()
        .is_some_and(|expected| expected != peer_node_id)
    {
        return Err(PairError::Rejected(RejectionReason::NodeIdMismatch));
    }
    let context = SasContext {
        opener: *identity.node_id().as_bytes(),
        dialer: *peer_node_id.as_bytes(),
        window_attempt: attempt_id,
        channel: stream.export_commitment_channel()?,
    };
    let local = SasContribution::fresh()?;
    let commitment = context.commitment(true, &local);
    let outputs = fsm.handle(PairingInput::HandshakeEstablished { peer_node_id });
    run_outputs(
        &mut stream,
        &mut fsm,
        outputs,
        listen_port,
        Some(&commitment),
    )
    .await?;

    let envelope = stream.read_frame().await?;
    let remote = hello_of(&envelope)?;
    let version = remote.sas_ceremony_version;
    let outputs = fsm.handle(PairingInput::RemoteHello {
        attempt_id: remote.attempt_id,
        node_id: remote.node_id,
        display_name: remote.display_name,
        supports_sas: remote.supports_sas,
    });
    run_outputs(&mut stream, &mut fsm, outputs, listen_port, None).await?;
    let sas = if let Some(remote_commitment) = remote.commitment {
        write_reveal(&mut stream, &fsm, &local).await?;
        let revealed = read_reveal(&mut stream, &context, false, &remote_commitment).await?;
        context.code(&local, &revealed)
    } else {
        SasCode::from_exporter_bytes(stream.export_attempt_material(&attempt_id)?)
    };
    let outputs = fsm.handle(PairingInput::AttemptMaterial { sas });
    run_outputs(&mut stream, &mut fsm, outputs, listen_port, None).await?;

    finish_driver(
        stream,
        fsm,
        peer_node_id,
        sas,
        address,
        listen_port,
        remote.listen_port,
        version,
    )
}

async fn dialer_ceremony(
    mut stream: Stream,
    identity: &NodeIdentity,
    address: Option<String>,
    listen_port: u16,
    local_display_name: &str,
) -> Result<PairingDriver, PairError> {
    let mut fsm = PairingFsm::dialer(identity.node_id(), local_display_name);
    fsm.handle(PairingInput::DialStarted { now_ms: 0 });
    if let Some(address) = address.clone() {
        fsm.set_address(address);
    }
    let peer_node_id = presented_node_id(&stream)?;
    fsm.handle(PairingInput::HandshakeEstablished { peer_node_id });
    let envelope = stream.read_frame().await?;
    let remote = hello_of(&envelope)?;
    let version = remote.sas_ceremony_version;
    let context = SasContext {
        opener: *peer_node_id.as_bytes(),
        dialer: *identity.node_id().as_bytes(),
        window_attempt: remote.attempt_id,
        channel: stream.export_commitment_channel()?,
    };
    let local = SasContribution::fresh()?;
    let commitment = remote.commitment.map(|_| context.commitment(false, &local));
    let outputs = fsm.handle(PairingInput::RemoteHello {
        attempt_id: remote.attempt_id,
        node_id: remote.node_id,
        display_name: remote.display_name,
        supports_sas: remote.supports_sas,
    });
    run_outputs(
        &mut stream,
        &mut fsm,
        outputs,
        listen_port,
        commitment.as_ref(),
    )
    .await?;
    let sas = if let Some(remote_commitment) = remote.commitment {
        let revealed = read_reveal(&mut stream, &context, true, &remote_commitment).await?;
        write_reveal(&mut stream, &fsm, &local).await?;
        context.code(&revealed, &local)
    } else {
        SasCode::from_exporter_bytes(stream.export_attempt_material(&remote.attempt_id)?)
    };
    let outputs = fsm.handle(PairingInput::AttemptMaterial { sas });
    run_outputs(&mut stream, &mut fsm, outputs, listen_port, None).await?;

    finish_driver(
        stream,
        fsm,
        peer_node_id,
        sas,
        address,
        listen_port,
        remote.listen_port,
        version,
    )
}

async fn write_reveal(
    stream: &mut Stream,
    fsm: &PairingFsm,
    contribution: &SasContribution,
) -> Result<(), PairError> {
    let mut envelope = envelope_of(
        fsm,
        pairing_envelope::Payload::Reveal(protocol::wire::PairReveal {
            contribution_id: contribution.attempt_id.to_vec(),
            nonce: contribution.nonce.to_vec(),
        }),
    );
    envelope.seq = 2;
    stream.write_frame(&envelope).await
}

fn reveal_of(
    envelope: &PairingEnvelope,
    context: &SasContext,
    opener: bool,
    commitment: &[u8; 32],
) -> Result<SasContribution, PairError> {
    if envelope.seq != 2
        || envelope.major != protocol::limits::PROTOCOL_MAJOR
        || envelope.attempt_id.as_slice() != context.window_attempt
    {
        return Err(PairError::Protocol(
            "invalid SAS reveal sequence or attempt".into(),
        ));
    }
    let Some(pairing_envelope::Payload::Reveal(reveal)) = &envelope.payload else {
        return Err(PairError::Protocol("expected SAS reveal".into()));
    };
    let contribution = SasContribution {
        attempt_id: reveal
            .contribution_id
            .as_slice()
            .try_into()
            .map_err(|_| PairError::Protocol("invalid SAS contribution length".into()))?,
        nonce: reveal
            .nonce
            .as_slice()
            .try_into()
            .map_err(|_| PairError::Protocol("invalid SAS nonce length".into()))?,
    };
    if !context.verify(opener, commitment, &contribution) {
        return Err(PairError::Protocol(
            "SAS commitment verification failed".into(),
        ));
    }
    Ok(contribution)
}

async fn read_reveal(
    stream: &mut Stream,
    context: &SasContext,
    opener: bool,
    commitment: &[u8; 32],
) -> Result<SasContribution, PairError> {
    reveal_of(&stream.read_frame().await?, context, opener, commitment)
}

#[allow(clippy::too_many_arguments)]
fn finish_driver(
    stream: Stream,
    fsm: PairingFsm,
    peer_node_id: NodeId,
    sas: SasCode,
    address: Option<String>,
    listen_port: u16,
    peer_listen_port: u16,
    sas_ceremony_version: u32,
) -> Result<PairingDriver, PairError> {
    if fsm.state() != PairingState::Comparing {
        return Err(match fsm.rejection() {
            Some(reason) => PairError::Rejected(reason),
            None => PairError::Protocol(format!(
                "ceremony ended in {} instead of Comparing",
                fsm.state().as_str()
            )),
        });
    }
    let peer_display_name = fsm.peer_display_name().unwrap_or_default().to_string();
    Ok(PairingDriver {
        stream,
        fsm,
        peer_node_id,
        peer_display_name,
        sas_ceremony_version,
        sas,
        address,
        listen_port,
        peer_listen_port,
        decision_frame: Vec::new(),
        decision_length: 0,
    })
}

/// The `node_id` of the certificate the verifier just accepted.
fn presented_node_id(stream: &Stream) -> Result<NodeId, PairError> {
    let certificate = stream.peer_certificate().ok_or_else(|| {
        PairError::Protocol("the peer presented no certificate on the pairing channel".into())
    })?;
    peer_node_id(std::slice::from_ref(&certificate)).map_err(PairError::Pin)
}

/// Executes the ceremony's outputs. The envelopes are built from the FSM's own
/// `attempt_id`, so a message can never carry an `attempt_id` the ceremony did not agree
/// on.
async fn run_outputs(
    stream: &mut Stream,
    fsm: &mut PairingFsm,
    outputs: Vec<PairingOutput>,
    listen_port: u16,
    commitment: Option<&[u8; 32]>,
) -> Result<(), PairError> {
    for output in outputs {
        match output {
            PairingOutput::SendHello {
                node_id,
                display_name,
                supports_sas,
            } => {
                let envelope = envelope_of(
                    fsm,
                    pairing_envelope::Payload::Hello(PairHello {
                        node_id: node_id.as_bytes().to_vec(),
                        display_name,
                        supports_sas,
                        listen_port: u32::from(listen_port),
                        sas_ceremony_version: if commitment.is_some() {
                            COMMITMENT_VERSION
                        } else {
                            0
                        },
                        sas_commitment: commitment.map_or_else(Vec::new, |value| value.to_vec()),
                    }),
                );
                stream.write_frame(&envelope).await?;
            }
            PairingOutput::SendDecision {
                approved,
                peer_node_id,
            } => {
                let envelope = envelope_of(
                    fsm,
                    pairing_envelope::Payload::Decision(protocol::wire::PairDecision {
                        approved,
                        peer_node_id: peer_node_id.as_bytes().to_vec(),
                    }),
                );
                stream.write_frame(&envelope).await?;
            }
            PairingOutput::ShowSas { .. } | PairingOutput::Commit { .. } => {}
            PairingOutput::Rejected { reason } => return Err(PairError::Rejected(reason)),
            PairingOutput::Expired => return Err(PairError::Timeout),
        }
    }
    Ok(())
}

fn envelope_of(fsm: &PairingFsm, payload: pairing_envelope::Payload) -> PairingEnvelope {
    PairingEnvelope {
        seq: 1,
        attempt_id: fsm.attempt_id().to_vec(),
        major: protocol::limits::PROTOCOL_MAJOR,
        minor: protocol::limits::PROTOCOL_MINOR,
        payload: Some(payload),
    }
}

/// The `PairHello` fields this implementation acts on.
struct RemoteHello {
    attempt_id: AttemptId,
    node_id: NodeId,
    display_name: String,
    supports_sas: bool,
    sas_ceremony_version: u32,
    commitment: Option<[u8; 32]>,
    /// Raw `PairHello.listen_port`; `0` means the documented default.
    listen_port: u16,
}

fn hello_of(envelope: &PairingEnvelope) -> Result<RemoteHello, PairError> {
    if envelope.seq != 1 || envelope.major != protocol::limits::PROTOCOL_MAJOR {
        return Err(PairError::Protocol(
            "invalid Hello sequence or version".into(),
        ));
    }
    match &envelope.payload {
        Some(pairing_envelope::Payload::Hello(hello)) => {
            let commitment = match hello.sas_ceremony_version {
                0 if hello.sas_commitment.is_empty() => None,
                COMMITMENT_VERSION => {
                    Some(hello.sas_commitment.as_slice().try_into().map_err(|_| {
                        PairError::Protocol("SAS commitment must be 32 bytes".into())
                    })?)
                }
                _ => {
                    return Err(PairError::Protocol(
                        "unsupported SAS ceremony version".into(),
                    ))
                }
            };
            let attempt_id: AttemptId = envelope
                .attempt_id
                .as_slice()
                .try_into()
                .map_err(|_| PairError::Protocol("attempt_id must be 16 bytes".into()))?;
            // A peer built by an older draft sends nothing, which protobuf reads as 0 —
            // exactly the documented default.
            let listen_port =
                u16::try_from(hello.listen_port).unwrap_or(protocol::PORT_INPUT_CONTROL);
            Ok(RemoteHello {
                attempt_id,
                node_id: node_id_from_bytes(&hello.node_id)?,
                display_name: hello.display_name.clone(),
                supports_sas: hello.supports_sas,
                sas_ceremony_version: hello.sas_ceremony_version,
                commitment,
                listen_port,
            })
        }
        _ => Err(PairError::Protocol(
            "expected PairHello on the pairing channel".into(),
        )),
    }
}

/// The `PairingEnvelope.seq` every producer of this protocol writes for a `PairDecision`.
///
/// The field is not a counter: this ceremony writes `1` for both Hello and Decision and `2`
/// only for the Reveal ([`write_reveal`]), and the peers already deployed do the same.
/// Accepting the value the protocol actually sends keeps the guard interoperable — a new
/// value would need a negotiated version that this envelope does not carry.
const DECISION_SEQ: u64 = 1;

/// The answer to this ceremony's prompt.
///
/// `PairDecision` carries no proof of its own, so the envelope is what ties it to the
/// ceremony: the protocol's major version, the `attempt_id` both sides negotiated, and the
/// sequence the protocol writes for a Decision. Only then is the payload read, which must
/// name this node as its addressee.
fn decision_of(
    envelope: &PairingEnvelope,
    attempt_id: &AttemptId,
) -> Result<(bool, NodeId), PairError> {
    if envelope.seq != DECISION_SEQ
        || envelope.major != protocol::limits::PROTOCOL_MAJOR
        || envelope.attempt_id.as_slice() != *attempt_id
    {
        return Err(PairError::Protocol(
            "invalid decision sequence, version or attempt".into(),
        ));
    }
    match &envelope.payload {
        Some(pairing_envelope::Payload::Decision(decision)) => Ok((
            decision.approved,
            // `PairDecision.peer_node_id` is the addressee (see the ambiguity note in
            // [`crate::pairing`]).
            node_id_from_bytes(&decision.peer_node_id)?,
        )),
        _ => Err(PairError::Protocol(
            "expected PairDecision on the pairing channel".into(),
        )),
    }
}

fn node_id_from_bytes(bytes: &[u8]) -> Result<NodeId, PairError> {
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|_| PairError::Protocol("node_id must be exactly 32 bytes".into()))?;
    Ok(NodeId::new(array))
}

/// Binds the pairing listener; bind it only while the window is open.
pub async fn bind(address: SocketAddr) -> Result<TcpListener, PairError> {
    Ok(TcpListener::bind(address).await?)
}

/// Opens a window with a fresh `attempt_id`.
pub fn open_window(now_ms: u64) -> Result<PairingWindow, PairError> {
    Ok(PairingWindow::open(now_ms, crate::key::random16()?))
}

#[cfg(test)]
mod commitment_tests {
    use super::*;

    fn context() -> SasContext {
        SasContext {
            opener: [1; 32],
            dialer: [2; 32],
            window_attempt: [3; 16],
            channel: [4; 32],
        }
    }

    fn reveal(context: &SasContext) -> PairingEnvelope {
        PairingEnvelope {
            seq: 2,
            attempt_id: context.window_attempt.to_vec(),
            major: protocol::limits::PROTOCOL_MAJOR,
            minor: protocol::limits::PROTOCOL_MINOR,
            payload: Some(pairing_envelope::Payload::Reveal(
                protocol::wire::PairReveal {
                    contribution_id: vec![5; 16],
                    nonce: vec![6; 32],
                },
            )),
        }
    }

    #[test]
    fn wrong_reordered_and_replayed_reveals_are_rejected() {
        let context = context();
        let contribution = SasContribution {
            attempt_id: [5; 16],
            nonce: [6; 32],
        };
        let commitment = context.commitment(true, &contribution);
        let original = reveal(&context);
        assert!(reveal_of(&original, &context, true, &commitment).is_ok());
        assert!(reveal_of(&original, &context, false, &commitment).is_err());
        assert!(reveal_of(&original, &context, true, &[0; 32]).is_err());
        let mut wrong = original.clone();
        wrong.seq = 1;
        assert!(reveal_of(&wrong, &context, true, &commitment).is_err());
        let mut wrong = original.clone();
        wrong.attempt_id[0] ^= 1;
        assert!(reveal_of(&wrong, &context, true, &commitment).is_err());
        let mut wrong = original.clone();
        wrong.payload = Some(pairing_envelope::Payload::Hello(PairHello::default()));
        assert!(reveal_of(&wrong, &context, true, &commitment).is_err());
        let mut wrong = original.clone();
        if let Some(pairing_envelope::Payload::Reveal(reveal)) = &mut wrong.payload {
            reveal.nonce.pop();
        }
        assert!(reveal_of(&wrong, &context, true, &commitment).is_err());
        let mut wrong = original.clone();
        if let Some(pairing_envelope::Payload::Reveal(reveal)) = &mut wrong.payload {
            reveal.contribution_id.pop();
        }
        assert!(reveal_of(&wrong, &context, true, &commitment).is_err());
        let mut wrong = original.clone();
        wrong.major = protocol::limits::PROTOCOL_MAJOR + 1;
        assert!(reveal_of(&wrong, &context, true, &commitment).is_err());
        let ceremony_attempt = context.window_attempt;
        let mut next = context;
        next.channel[0] ^= 1;
        assert!(reveal_of(&original, &next, true, &commitment).is_err());
        // Once Comparing begins only a Decision is accepted, never a replayed reveal.
        assert!(decision_of(&original, &ceremony_attempt).is_err());
        assert!(hello_of(&original).is_err());
    }

    /// The sequence/attempt/version the shipped ceremony actually writes for a Decision is
    /// accepted, and every envelope that does not belong to this ceremony is refused before
    /// the FSM sees a payload. `1` is what `PairingDriver::envelope`/`envelope_of` write;
    /// `2` belongs to the Reveal, so it must not pass as a decision.
    #[test]
    fn a_decision_belongs_to_the_ceremony_that_asked_for_it() {
        let attempt = [3u8; 16];
        let decision = |seq: u64, attempt_id: &[u8], major: u32| PairingEnvelope {
            seq,
            attempt_id: attempt_id.to_vec(),
            major,
            minor: protocol::limits::PROTOCOL_MINOR,
            payload: Some(pairing_envelope::Payload::Decision(
                protocol::wire::PairDecision {
                    approved: true,
                    peer_node_id: vec![7; 32],
                },
            )),
        };

        let shipped = decision(1, &attempt, protocol::limits::PROTOCOL_MAJOR);
        let (approved, addressee) =
            decision_of(&shipped, &attempt).expect("the deployed producer's decision");
        assert!(approved);
        assert_eq!(addressee, NodeId::new([7; 32]));

        let mut wrong_attempt = attempt;
        wrong_attempt[0] ^= 1;
        let refused = [
            decision(2, &attempt, protocol::limits::PROTOCOL_MAJOR),
            decision(0, &attempt, protocol::limits::PROTOCOL_MAJOR),
            decision(1, &wrong_attempt, protocol::limits::PROTOCOL_MAJOR),
            decision(1, &[], protocol::limits::PROTOCOL_MAJOR),
            decision(1, &attempt, protocol::limits::PROTOCOL_MAJOR + 1),
        ];
        for envelope in refused {
            assert!(
                decision_of(&envelope, &attempt).is_err(),
                "a decision outside this ceremony must be refused: seq={} len={}",
                envelope.seq,
                envelope.attempt_id.len()
            );
        }
        let mut truncated = shipped.clone();
        truncated.attempt_id.pop();
        assert!(decision_of(&truncated, &attempt).is_err());
        let mut not_a_decision = shipped.clone();
        not_a_decision.payload = Some(pairing_envelope::Payload::Hello(PairHello::default()));
        assert!(decision_of(&not_a_decision, &attempt).is_err());
    }

    #[test]
    fn hello_negotiation_is_explicit_and_rejects_malformed_commitments() {
        let mut envelope = PairingEnvelope {
            seq: 1,
            attempt_id: vec![1; 16],
            major: protocol::limits::PROTOCOL_MAJOR,
            minor: protocol::limits::PROTOCOL_MINOR,
            payload: Some(pairing_envelope::Payload::Hello(PairHello {
                node_id: vec![2; 32],
                supports_sas: true,
                ..Default::default()
            })),
        };
        let old = hello_of(&envelope).expect("legacy Hello");
        assert_eq!(old.sas_ceremony_version, 0);
        assert!(old.commitment.is_none());
        let Some(pairing_envelope::Payload::Hello(hello)) = &mut envelope.payload else {
            panic!("Hello");
        };
        hello.sas_ceremony_version = COMMITMENT_VERSION;
        assert!(hello_of(&envelope).is_err());
        if let Some(pairing_envelope::Payload::Hello(hello)) = &mut envelope.payload {
            hello.sas_commitment = vec![3; 32];
        }
        assert!(hello_of(&envelope).expect("new Hello").commitment.is_some());
        if let Some(pairing_envelope::Payload::Hello(hello)) = &mut envelope.payload {
            hello.sas_ceremony_version = 2;
        }
        assert!(hello_of(&envelope).is_err());
        if let Some(pairing_envelope::Payload::Hello(hello)) = &mut envelope.payload {
            hello.sas_ceremony_version = 0;
        }
        assert!(
            hello_of(&envelope).is_err(),
            "never downgrade a malformed commitment"
        );
    }
}
