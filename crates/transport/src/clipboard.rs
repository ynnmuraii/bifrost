//! The clipboard channel: port `47902`, ALPN `bifrost/clipboard/1`.
//!
//! `docs/05-protocol.md` («Clipboard канал») gives the clipboard its own TLS session,
//! separate from the input/control link, so a 1 MiB transfer cannot delay a key-up
//! (`KVM-042`). The relation between the two is a **grant**: the input link hands out a
//! `ClipboardGrant { channel_id, binding_token, ttl_ms }`, the peer dials `47902` — reusing
//! the parent input connection's `connection_id` — and its first frame is a `ClipboardBind`
//! that the grant is checked against.
//!
//! This module is deliberately split in three:
//!
//! * [`ClipboardMessage`] is the pure wire vocabulary: `Envelope` ↔ message, plus the
//!   post-decode limit checks ([`ClipboardMessage::validate`]).
//! * [`Grants`] is the pure bookkeeping: issue, accept exactly once, expire, close with the
//!   parent link.
//! * [`Outgoing`] is the pure sender: `clipboard::CHUNK_BYTES` chunks paced by
//!   `clipboard::Rate`.
//!
//! [`ClipboardConnection`], [`dial_clipboard`] and [`ClipboardListener`] add the sockets. The
//! listener stays policy-free: it accepts a connection whose first frame is a `Bind` and
//! returns both, leaving the `Grants` check to core.
//!
//! Content is never logged: only sizes and ids.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use geometry::NodeId;
use protocol::frame::{decode_message, encode_message, Channel};
use protocol::seq::SeqValidator;
use protocol::{limits, wire};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::convert::ConvertError;
use crate::link::Stream;
use crate::TransportError;

/// One unpredictable epoch per core process, shared by Hello and clipboard offers.
pub fn process_epoch() -> [u8; 16] {
    static EPOCH: std::sync::LazyLock<[u8; 16]> =
        std::sync::LazyLock::new(|| identity::random16().expect("system entropy source"));
    *EPOCH
}

/// One message of the clipboard channel (docs/protocol.proto `Clipboard*`).
#[derive(Debug, Clone, PartialEq)]
pub enum ClipboardMessage {
    /// `ClipboardGrant`: the input link telling the peer to open a clipboard channel.
    Grant {
        /// The channel this grant is for.
        channel_id: [u8; 16],
        /// The one-use secret the `Bind` must carry.
        binding_token: [u8; 32],
        /// Lifetime of the grant in milliseconds.
        ttl_ms: u32,
        /// The port this node's clipboard listener is bound to; `0` means the default
        /// 47902. `network.port_clipboard` is configurable, so the dialer may not assume
        /// the default: it dials the address the input link comes from, at this port.
        clipboard_port: u32,
    },
    /// `ClipboardBind`: the clipboard channel's first frame.
    Bind {
        /// The parent input connection's `connection_id`.
        parent_connection_id: [u8; 16],
        /// The channel the grant named.
        channel_id: [u8; 16],
        /// The grant's binding token.
        binding_token: [u8; 32],
    },
    /// `ClipboardOffer`: the source announcing a payload.
    Offer {
        /// Identifies the transfer.
        offer_id: [u8; 16],
        /// The node that copied the content.
        origin_node_id: [u8; 32],
        /// The origin's version counter, for echo suppression.
        origin_version: u64,
        /// The MIME type; exactly `clipboard::MIME`.
        mime: String,
        /// Payload size in bytes, ≤ 1 MiB.
        size_bytes: u64,
        /// Whether platform secret markers were present, independently of transfer policy.
        secret_marked: bool,
        /// Must match the sender's authenticated Hello epoch; empty for a legacy link.
        sender_epoch: Vec<u8>,
        /// Explicitly attributes a carried payload to a different origin.
        relayed: bool,
        /// Requests a separate local confirmation. It is not approval to open.
        review_link: bool,
    },
    /// `ClipboardRequest`: the sink asking for the payload.
    Request {
        /// Identifies the transfer.
        offer_id: [u8; 16],
    },
    /// `ClipboardData`: one chunk.
    Data {
        /// Identifies the transfer.
        offer_id: [u8; 16],
        /// Zero-based chunk index.
        chunk_index: u32,
        /// Number of chunks in the transfer, 1..=64.
        chunk_count: u32,
        /// The chunk, ≤ 16 KiB.
        data: Vec<u8>,
    },
    /// `ClipboardComplete`: the last frame of a transfer.
    Complete {
        /// Identifies the transfer.
        offer_id: [u8; 16],
        /// SHA-256 of the whole payload, exactly 32 bytes.
        sha256: Vec<u8>,
    },
    /// `ClipboardCancel`: either side ending a transfer.
    Cancel {
        /// Identifies the transfer.
        offer_id: [u8; 16],
        /// Why it was cancelled.
        reason: wire::ErrorCode,
    },
}

impl ClipboardMessage {
    /// Builds the `Envelope` for this message.
    ///
    /// `seq`/`connection_id` are the envelope's (the dialer's `connection_id` is reused from
    /// the parent input connection, per `docs/05-protocol.md`).
    pub fn to_envelope(
        &self,
        seq: u64,
        connection_id: &[u8; 16],
    ) -> Result<wire::Envelope, ConvertError> {
        use wire::envelope::Payload;

        let payload = match self {
            ClipboardMessage::Grant {
                channel_id,
                binding_token,
                ttl_ms,
                clipboard_port,
            } => Payload::ClipboardGrant(wire::ClipboardGrant {
                channel_id: channel_id.to_vec(),
                binding_token: binding_token.to_vec(),
                ttl_ms: *ttl_ms,
                clipboard_port: *clipboard_port,
            }),
            ClipboardMessage::Bind {
                parent_connection_id,
                channel_id,
                binding_token,
            } => Payload::ClipboardBind(wire::ClipboardBind {
                parent_connection_id: parent_connection_id.to_vec(),
                channel_id: channel_id.to_vec(),
                binding_token: binding_token.to_vec(),
            }),
            ClipboardMessage::Offer {
                offer_id,
                origin_node_id,
                origin_version,
                mime,
                size_bytes,
                secret_marked,
                sender_epoch,
                relayed,
                review_link,
            } => Payload::ClipboardOffer(wire::ClipboardOffer {
                offer_id: offer_id.to_vec(),
                origin_node_id: origin_node_id.to_vec(),
                origin_version: *origin_version,
                mime: mime.clone(),
                size_bytes: *size_bytes,
                secret_marked: *secret_marked,
                sender_epoch: sender_epoch.clone(),
                relayed: *relayed,
                review_link: *review_link,
            }),
            ClipboardMessage::Request { offer_id } => {
                Payload::ClipboardRequest(wire::ClipboardRequest {
                    offer_id: offer_id.to_vec(),
                })
            }
            ClipboardMessage::Data {
                offer_id,
                chunk_index,
                chunk_count,
                data,
            } => Payload::ClipboardData(wire::ClipboardData {
                offer_id: offer_id.to_vec(),
                chunk_index: *chunk_index,
                chunk_count: *chunk_count,
                data: data.clone(),
            }),
            ClipboardMessage::Complete { offer_id, sha256 } => {
                Payload::ClipboardComplete(wire::ClipboardComplete {
                    offer_id: offer_id.to_vec(),
                    sha256: sha256.clone(),
                })
            }
            ClipboardMessage::Cancel { offer_id, reason } => {
                Payload::ClipboardCancel(wire::ClipboardCancel {
                    offer_id: offer_id.to_vec(),
                    reason: *reason as i32,
                })
            }
        };
        Ok(wire::Envelope {
            major: limits::PROTOCOL_MAJOR,
            minor: limits::PROTOCOL_MINOR,
            connection_id: connection_id.to_vec(),
            seq,
            lease_id: Vec::new(),
            payload: Some(payload),
        })
    }

    /// Reads a message out of an `Envelope`.
    ///
    /// Any payload arm outside the seven clipboard messages (and an envelope with no
    /// payload at all) is [`ConvertError::Unsupported`]; use [`Self::validate`] for the
    /// post-decode limits.
    pub fn from_envelope(envelope: &wire::Envelope) -> Result<Self, ConvertError> {
        match classify(envelope) {
            Ok(message) => Ok(message),
            Err(DecodeError::Violation(violation)) => Err(violation.into()),
            Err(DecodeError::UnknownEnum { field, value }) => {
                Err(ConvertError::UnknownEnum { field, value })
            }
        }
    }

    /// The protocol limits, checked after decode.
    ///
    /// Offer size ≤ 1 MiB, data chunk ≤ 16 KiB, `chunk_count` 1..=64 with
    /// `chunk_index < chunk_count`, ids of the documented length, `sha256` exactly 32 bytes
    /// and the MIME exactly `clipboard::MIME`.
    pub fn validate(&self) -> Result<(), ClipboardViolation> {
        match self {
            ClipboardMessage::Grant {
                channel_id,
                binding_token,
                ..
            } => {
                arr16(channel_id)?;
                arr32(binding_token)?;
            }
            ClipboardMessage::Bind {
                parent_connection_id,
                channel_id,
                binding_token,
            } => {
                arr16(parent_connection_id)?;
                arr16(channel_id)?;
                arr32(binding_token)?;
            }
            ClipboardMessage::Offer {
                offer_id,
                origin_node_id,
                mime,
                size_bytes,
                secret_marked,
                relayed,
                sender_epoch,
                review_link,
                ..
            } => {
                if *review_link
                    && !protocol::validate::review_offer_allowed(
                        mime,
                        *size_bytes,
                        *secret_marked,
                        *relayed,
                        sender_epoch,
                    )
                {
                    return Err(ClipboardViolation::InvalidLinkReview);
                }
                arr16(offer_id)?;
                arr32(origin_node_id)?;
                let kind = clipboard::ContentKind::from_mime(mime)
                    .map_err(|_| ClipboardViolation::BadMime)?;
                if *size_bytes > kind.hard_max_bytes() {
                    return Err(ClipboardViolation::TooLarge);
                }
            }
            ClipboardMessage::Request { offer_id } => {
                arr16(offer_id)?;
            }
            ClipboardMessage::Data {
                offer_id,
                chunk_index,
                chunk_count,
                data,
            } => {
                arr16(offer_id)?;
                if !(limits::MIN_CLIPBOARD_CHUNK_COUNT..=limits::MAX_CLIPBOARD_CHUNK_COUNT)
                    .contains(chunk_count)
                {
                    return Err(ClipboardViolation::BadCount);
                }
                if chunk_index >= chunk_count {
                    return Err(ClipboardViolation::BadCount);
                }
                if data.len() > limits::MAX_CLIPBOARD_CHUNK_BYTES {
                    return Err(ClipboardViolation::BadChunk);
                }
            }
            ClipboardMessage::Complete { offer_id, sha256 } => {
                arr16(offer_id)?;
                if sha256.len() != 32 {
                    return Err(ClipboardViolation::BadHash);
                }
            }
            ClipboardMessage::Cancel { offer_id, .. } => {
                arr16(offer_id)?;
            }
        }
        Ok(())
    }
}

/// Why a decoded clipboard message was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClipboardViolation {
    /// `ClipboardOffer.size_bytes` exceeds its kind's hard cap.
    #[error("clipboard offer exceeds its payload limit")]
    TooLarge,
    /// `ClipboardData.data` exceeds 16 KiB.
    #[error("clipboard chunk exceeds 16 KiB")]
    BadChunk,
    /// Stateless count is outside 1..=2048, or `chunk_index >= chunk_count`.
    #[error("clipboard chunk count/index is out of range")]
    BadCount,
    /// A clipboard identifier has the wrong length.
    #[error("a clipboard identifier has the wrong length")]
    BadId,
    /// `ClipboardOffer.mime` is not an exact supported wire MIME.
    #[error("clipboard mime is unsupported")]
    BadMime,
    #[error("invalid link review offer")]
    InvalidLinkReview,
    /// `ClipboardComplete.sha256` is not exactly 32 bytes.
    #[error("clipboard sha256 is not 32 bytes")]
    BadHash,
    /// The envelope carries a payload arm that is not a clipboard message.
    #[error("the envelope is not a clipboard message")]
    NotClipboard,
    /// The envelope carries no payload arm at all.
    #[error("the envelope has no payload")]
    Empty,
}

impl From<ClipboardViolation> for ConvertError {
    fn from(violation: ClipboardViolation) -> Self {
        ConvertError::Unsupported(match violation {
            ClipboardViolation::TooLarge => "clipboard offer exceeds its payload limit",
            ClipboardViolation::BadChunk => "clipboard chunk exceeds 16 KiB",
            ClipboardViolation::BadCount => "clipboard chunk count/index is out of range",
            ClipboardViolation::BadId => "a clipboard identifier has the wrong length",
            ClipboardViolation::BadMime => "clipboard mime is unsupported",
            ClipboardViolation::InvalidLinkReview => "invalid link review offer",
            ClipboardViolation::BadHash => "clipboard sha256 is not 32 bytes",
            ClipboardViolation::NotClipboard => "the envelope is not a clipboard message",
            ClipboardViolation::Empty => "the envelope has no payload",
        })
    }
}

/// Why an `Envelope` did not become a [`ClipboardMessage`].
#[derive(Debug)]
enum DecodeError {
    /// A framing-level refusal.
    Violation(ClipboardViolation),
    /// An enum field carried a number the wire contract does not define.
    UnknownEnum { field: &'static str, value: i32 },
}

/// `Envelope` → the clipboard message it carries, or why not.
fn classify(envelope: &wire::Envelope) -> Result<ClipboardMessage, DecodeError> {
    use wire::envelope::Payload;

    let violation = DecodeError::Violation;
    match envelope.payload.as_ref() {
        Some(Payload::ClipboardGrant(grant)) => Ok(ClipboardMessage::Grant {
            channel_id: arr16(&grant.channel_id).map_err(violation)?,
            binding_token: arr32(&grant.binding_token).map_err(violation)?,
            ttl_ms: grant.ttl_ms,
            clipboard_port: grant.clipboard_port,
        }),
        Some(Payload::ClipboardBind(bind)) => Ok(ClipboardMessage::Bind {
            parent_connection_id: arr16(&bind.parent_connection_id).map_err(violation)?,
            channel_id: arr16(&bind.channel_id).map_err(violation)?,
            binding_token: arr32(&bind.binding_token).map_err(violation)?,
        }),
        Some(Payload::ClipboardOffer(offer)) => Ok(ClipboardMessage::Offer {
            offer_id: arr16(&offer.offer_id).map_err(violation)?,
            origin_node_id: arr32(&offer.origin_node_id).map_err(violation)?,
            origin_version: offer.origin_version,
            mime: offer.mime.clone(),
            size_bytes: offer.size_bytes,
            secret_marked: offer.secret_marked,
            sender_epoch: offer.sender_epoch.clone(),
            relayed: offer.relayed,
            review_link: offer.review_link,
        }),
        Some(Payload::ClipboardRequest(request)) => Ok(ClipboardMessage::Request {
            offer_id: arr16(&request.offer_id).map_err(violation)?,
        }),
        Some(Payload::ClipboardData(data)) => Ok(ClipboardMessage::Data {
            offer_id: arr16(&data.offer_id).map_err(violation)?,
            chunk_index: data.chunk_index,
            chunk_count: data.chunk_count,
            data: data.data.clone(),
        }),
        Some(Payload::ClipboardComplete(complete)) => Ok(ClipboardMessage::Complete {
            offer_id: arr16(&complete.offer_id).map_err(violation)?,
            sha256: complete.sha256.clone(),
        }),
        Some(Payload::ClipboardCancel(cancel)) => Ok(ClipboardMessage::Cancel {
            offer_id: arr16(&cancel.offer_id).map_err(violation)?,
            reason: wire::ErrorCode::try_from(cancel.reason).map_err(|_| {
                DecodeError::UnknownEnum {
                    field: "ClipboardCancel.reason",
                    value: cancel.reason,
                }
            })?,
        }),
        Some(_) => Err(violation(ClipboardViolation::NotClipboard)),
        None => Err(violation(ClipboardViolation::Empty)),
    }
}

fn arr16(bytes: &[u8]) -> Result<[u8; 16], ClipboardViolation> {
    <[u8; 16]>::try_from(bytes).map_err(|_| ClipboardViolation::BadId)
}

fn arr32(bytes: &[u8]) -> Result<[u8; 32], ClipboardViolation> {
    <[u8; 32]>::try_from(bytes).map_err(|_| ClipboardViolation::BadId)
}

/// One issued grant, waiting for its `ClipboardBind`.
#[derive(Debug)]
struct Grant {
    peer: NodeId,
    parent: [u8; 16],
    version: (u32, u32),
    token: [u8; 32],
    expires_ms: u64,
}

/// Unused grants are bounded independently of traffic and are never persisted.
pub const MAX_OPEN_GRANTS: usize = 64;

/// The pure grant bookkeeping: `ClipboardGrant` issuance and one-use `ClipboardBind`
/// acceptance with the 60 s ttl (`clipboard::CHANNEL_TTL_MS`).
#[derive(Debug, Default)]
pub struct Grants {
    open: std::collections::BTreeMap<[u8; 16], Grant>,
}

impl Grants {
    /// Mints a fresh `(channel_id, binding_token)` bound to the peer, parent and negotiated version.
    ///
    /// The identifiers come from the OS entropy source; the API is infallible, so a failed
    /// entropy source is unrecoverable here and panics rather than issuing a guessable token.
    pub fn issue(
        &mut self,
        peer: NodeId,
        parent_connection_id: [u8; 16],
        version: (u32, u32),
        now_ms: u64,
    ) -> ([u8; 16], [u8; 32]) {
        self.prune(now_ms);
        if let Some((channel, grant)) = self.open.iter().find(|(_, grant)| {
            grant.peer == peer && grant.parent == parent_connection_id && grant.version == version
        }) {
            return (*channel, grant.token);
        }
        // Only the current parent may retain an unused grant for a peer.
        self.open.retain(|_, grant| grant.peer != peer);
        if self.open.len() == MAX_OPEN_GRANTS {
            let oldest = self
                .open
                .iter()
                .min_by_key(|(_, grant)| grant.expires_ms)
                .map(|(channel, _)| *channel)
                .expect("full grant registry");
            self.open.remove(&oldest);
        }
        let channel_id = identity::random16().expect("system entropy source");
        let mut binding_token = [0u8; 32];
        binding_token[..16].copy_from_slice(&identity::random16().expect("system entropy source"));
        binding_token[16..].copy_from_slice(&identity::random16().expect("system entropy source"));
        self.open.insert(
            channel_id,
            Grant {
                peer,
                parent: parent_connection_id,
                version,
                token: binding_token,
                expires_ms: now_ms.saturating_add(clipboard::CHANNEL_TTL_MS),
            },
        );
        (channel_id, binding_token)
    }

    /// Accepts a bind exactly once and returns its parent's negotiated version: the channel
    /// must be known and unexpired, and the authenticated peer, parent and token must match.
    /// A second bind with the same token fails with [`ClipboardViolation::BadId`].
    pub fn accept(
        &mut self,
        peer: NodeId,
        parent: &[u8; 16],
        channel_id: &[u8; 16],
        token: &[u8; 32],
        now_ms: u64,
    ) -> Result<(u32, u32), ClipboardViolation> {
        self.prune(now_ms);
        let Some(grant) = self.open.get(channel_id) else {
            return Err(ClipboardViolation::BadId);
        };
        if grant.peer != peer || grant.parent != *parent || grant.token != *token {
            return Err(ClipboardViolation::BadId);
        }
        let version = grant.version;
        self.open.remove(channel_id);
        Ok(version)
    }

    /// Removes unused grants once their issuer-clock deadline has passed.
    pub fn prune(&mut self, now_ms: u64) {
        self.open.retain(|_, grant| now_ms <= grant.expires_ms);
    }

    /// Drops every grant of a parent link: closing the input link closes its clipboard
    /// channel.
    pub fn close_parent(&mut self, parent: &[u8; 16]) {
        self.open.retain(|_, grant| grant.parent != *parent);
    }

    /// Invalidates superseded parents even when their channels were never bound.
    pub fn retain_parent(&mut self, peer: NodeId, parent: &[u8; 16]) {
        self.open
            .retain(|_, grant| grant.peer != peer || grant.parent == *parent);
    }

    /// Grants still open (diagnostics/tests).
    pub fn open(&self) -> usize {
        self.open.len()
    }

    /// When the grant for `channel_id` expires, on the clock the issuer stamped it from
    /// (diagnostics/tests).
    ///
    /// One clock matters: [`Grants::accept`] compares this value, so the issuer and the
    /// acceptor must share it (audit F5).
    #[must_use]
    pub fn expires_ms(&self, channel_id: &[u8; 16]) -> Option<u64> {
        self.open.get(channel_id).map(|grant| grant.expires_ms)
    }
}

/// One dialed or accepted clipboard connection: TLS, ALPN clipboard/1,
/// `Channel::Clipboard` framing.
pub struct ClipboardConnection {
    /// The peer's `node_id`, taken from its certificate.
    pub peer: NodeId,
    /// The channel from the `Bind`.
    pub channel_id: [u8; 16],
    stream: Stream,
    /// The parent input connection's id, learned from the first frame.
    connection_id: Option<[u8; 16]>,
    version: Option<(u32, u32)>,
    /// The last outbound `seq`; the dialer's `Bind` is `1`.
    out_seq: u64,
    inbound: SeqValidator,
}

impl ClipboardConnection {
    /// Authenticated parent binding established before this connection is served.
    pub fn parent_connection_id(&self) -> Option<[u8; 16]> {
        self.connection_id
    }

    /// Checks the first Bind's claimed version against its authenticated parent grant.
    pub fn validate_parent_version(&self, version: (u32, u32)) -> Result<(), TransportError> {
        if self.version != Some(version) {
            return Err(TransportError::Protocol(
                "clipboard version does not match its parent input connection".into(),
            ));
        }
        Ok(())
    }

    /// Sends one message, stamping the envelope `seq` and `connection_id`.
    pub async fn send(&mut self, message: ClipboardMessage) -> Result<(), TransportError> {
        send_message(
            &mut self.stream,
            &self.connection_id,
            self.version,
            &mut self.out_seq,
            message,
        )
        .await
    }

    /// Receives one message, checking the version, the parent `connection_id`, the strictly
    /// increasing `seq` and the post-decode limits.
    pub async fn recv(&mut self) -> Result<ClipboardMessage, TransportError> {
        recv_message(
            &mut self.stream,
            &mut self.connection_id,
            &mut self.version,
            &mut self.inbound,
        )
        .await
    }

    /// Splits into the read half and the write half; the peer id and channel id stay on both.
    ///
    /// The halves share the TLS stream (`tokio::io::split`), so a reader blocked in
    /// [`ClipboardReader::recv`] never blocks a [`ClipboardWriter::send`] and vice versa.
    pub fn into_split(self) -> (ClipboardReader, ClipboardWriter) {
        let (read, write) = tokio::io::split(self.stream);
        let reader = ClipboardReader {
            peer: self.peer,
            channel_id: self.channel_id,
            stream: read,
            connection_id: self.connection_id,
            version: self.version,
            inbound: self.inbound,
        };
        let writer = ClipboardWriter {
            peer: self.peer,
            channel_id: self.channel_id,
            stream: write,
            connection_id: self.connection_id,
            version: self.version,
            out_seq: self.out_seq,
            progress: tokio::sync::watch::channel(tokio::time::Instant::now()).0,
        };
        (reader, writer)
    }

    /// Closes the TLS stream.
    pub async fn close(mut self) {
        let _ = self.stream.shutdown().await;
    }
}

/// The read half of a [`ClipboardConnection`].
pub struct ClipboardReader {
    /// The peer's `node_id`.
    pub peer: NodeId,
    /// The channel from the `Bind`.
    pub channel_id: [u8; 16],
    stream: tokio::io::ReadHalf<Stream>,
    connection_id: Option<[u8; 16]>,
    version: Option<(u32, u32)>,
    inbound: SeqValidator,
}

impl ClipboardReader {
    /// Receives one message; see [`ClipboardConnection::recv`].
    pub async fn recv(&mut self) -> Result<ClipboardMessage, TransportError> {
        recv_message(
            &mut self.stream,
            &mut self.connection_id,
            &mut self.version,
            &mut self.inbound,
        )
        .await
    }
}

/// The write half of a [`ClipboardConnection`].
pub struct ClipboardWriter {
    /// The peer's `node_id`.
    pub peer: NodeId,
    /// The channel from the `Bind`.
    pub channel_id: [u8; 16],
    stream: tokio::io::WriteHalf<Stream>,
    connection_id: Option<[u8; 16]>,
    version: Option<(u32, u32)>,
    out_seq: u64,
    progress: tokio::sync::watch::Sender<tokio::time::Instant>,
}

impl ClipboardWriter {
    /// Observes actual write/flush progress for bounded queue and confirmation waits.
    pub fn subscribe_progress(&self) -> tokio::sync::watch::Receiver<tokio::time::Instant> {
        self.progress.subscribe()
    }

    /// Sends one message; see [`ClipboardConnection::send`].
    pub async fn send(&mut self, message: ClipboardMessage) -> Result<(), TransportError> {
        send_message(
            &mut ProgressWriter {
                writer: &mut self.stream,
                progress: &self.progress,
            },
            &self.connection_id,
            self.version,
            &mut self.out_seq,
            message,
        )
        .await
    }
}

struct ProgressWriter<'a, W> {
    writer: &'a mut W,
    progress: &'a tokio::sync::watch::Sender<tokio::time::Instant>,
}

impl<W: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for ProgressWriter<'_, W> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let result = std::pin::Pin::new(&mut *self.writer).poll_write(cx, bytes);
        if matches!(result, std::task::Poll::Ready(Ok(size)) if size > 0) {
            self.progress.send_replace(tokio::time::Instant::now());
        }
        result
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let result = std::pin::Pin::new(&mut *self.writer).poll_flush(cx);
        if matches!(result, std::task::Poll::Ready(Ok(()))) {
            self.progress.send_replace(tokio::time::Instant::now());
        }
        result
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.writer).poll_shutdown(cx)
    }
}

async fn send_message<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    connection_id: &Option<[u8; 16]>,
    version: Option<(u32, u32)>,
    out_seq: &mut u64,
    message: ClipboardMessage,
) -> Result<(), TransportError> {
    message
        .validate()
        .map_err(|violation| TransportError::Protocol(format!("{violation}")))?;
    let Some(connection_id) = connection_id else {
        return Err(TransportError::Protocol(
            "the clipboard connection_id is not established yet".into(),
        ));
    };
    let Some((major, minor)) = version else {
        return Err(TransportError::Protocol(
            "clipboard parent version is not established yet".into(),
        ));
    };
    let seq = *out_seq + 1;
    let mut envelope = message
        .to_envelope(seq, connection_id)
        .map_err(|error| TransportError::Protocol(format!("{error}")))?;
    envelope.major = major;
    envelope.minor = minor;
    let bytes = encode_message(Channel::Clipboard, &envelope)
        .map_err(|error| TransportError::Protocol(format!("{error:?}")))?;
    write_frame_progress(writer, &bytes, CLIPBOARD_WRITE_IDLE_TIMEOUT).await?;
    *out_seq = seq;
    Ok(())
}

/// Maximum time a clipboard frame may make no socket progress.
pub const CLIPBOARD_WRITE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn write_frame_progress<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    mut bytes: &[u8],
    idle: std::time::Duration,
) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let written = tokio::time::timeout(idle, writer.write(bytes))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "clipboard write stalled")
            })??;
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[written..];
    }
    tokio::time::timeout(idle, writer.flush())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "clipboard flush stalled"))?
}

async fn recv_message<R: AsyncRead + Unpin>(
    reader: &mut R,
    connection_id: &mut Option<[u8; 16]>,
    version: &mut Option<(u32, u32)>,
    inbound: &mut SeqValidator,
) -> Result<ClipboardMessage, TransportError> {
    let envelope = read_frame(reader).await?;
    match *version {
        Some((major, minor)) if (envelope.major, envelope.minor) != (major, minor) => {
            return Err(TransportError::Protocol(format!(
                "clipboard envelope version {}.{} is not {major}.{minor}",
                envelope.major, envelope.minor
            )));
        }
        // Provisional until core checks the authenticated parent grant, before serving.
        None => *version = Some((envelope.major, envelope.minor)),
        Some(_) => {}
    }
    let seen = arr16(&envelope.connection_id)
        .map_err(|violation| TransportError::Protocol(format!("{violation}")))?;
    match *connection_id {
        Some(expected) if seen != expected => {
            return Err(TransportError::Protocol(
                "clipboard envelope connection_id does not match the parent input connection"
                    .into(),
            ));
        }
        // The first frame defines the connection: its envelope carries the parent's id.
        None => *connection_id = Some(seen),
        Some(_) => {}
    }
    inbound
        .accept(envelope.seq)
        .map_err(|error| TransportError::Protocol(format!("clipboard seq: {error:?}")))?;
    let message = match classify(&envelope) {
        Ok(message) => message,
        Err(error) => {
            return Err(TransportError::Protocol(format!(
                "clipboard envelope: {error:?}"
            )))
        }
    };
    message
        .validate()
        .map_err(|violation| TransportError::Protocol(format!("clipboard: {violation}")))?;
    Ok(message)
}

/// Reads one `Channel::Clipboard` frame, refusing a length outside the channel limit before
/// allocating the body.
async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<wire::Envelope, TransportError> {
    let mut prefix = [0u8; 4];
    reader.read_exact(&mut prefix).await?;
    let length = u32::from_be_bytes(prefix) as usize;
    let limit = Channel::Clipboard.max_frame_len();
    if length == 0 || length > limit {
        return Err(TransportError::Protocol(format!(
            "clipboard frame length {length} outside 1..={limit}"
        )));
    }
    let mut framed = vec![0u8; 4 + length];
    framed[..4].copy_from_slice(&prefix);
    reader.read_exact(&mut framed[4..]).await?;
    decode_message::<wire::Envelope>(Channel::Clipboard, &framed)
        .map_err(|error| TransportError::Protocol(format!("{error:?}")))?
        .ok_or_else(|| TransportError::Protocol("incomplete clipboard frame".into()))
}

/// Dialer: TLS to `address` with ALPN clipboard/1, then the first frame is `Bind`.
pub async fn dial_clipboard(
    identity: &identity::NodeIdentity,
    trust: impl Into<identity::TrustPolicy>,
    peer: NodeId,
    address: SocketAddr,
    parent: protocol::hello::Negotiated,
    channel_id: [u8; 16],
    binding_token: [u8; 32],
) -> Result<ClipboardConnection, TransportError> {
    let parent_connection_id = parent.connection_id;
    let version = (parent.major, parent.minor);
    let config = identity::clipboard_client_config(identity, trust)?;
    let connector = TlsConnector::from(Arc::new(config));
    let tcp = TcpStream::connect(address).await?;
    tcp.set_nodelay(true)?;
    let stream = connector
        .connect(identity::server_name(address.ip()), tcp)
        .await?;
    if stream.get_ref().1.alpn_protocol() != Some(limits::ALPN_CLIPBOARD.as_bytes()) {
        return Err(TransportError::Protocol(
            "the peer did not negotiate bifrost/clipboard/1".into(),
        ));
    }
    // The pin already refused anyone else; this makes the expected identity explicit, so a
    // caller that dials one of several addresses learns that the certificate was not the
    // peer it meant to reach.
    let pinned = stream
        .get_ref()
        .1
        .peer_certificates()
        .map(identity::peer_node_id)
        .transpose()
        .map_err(|error| TransportError::Protocol(format!("clipboard peer certificate: {error}")))?
        .ok_or_else(|| {
            TransportError::Protocol("the clipboard peer presented no certificate".into())
        })?;
    if pinned != peer {
        return Err(TransportError::Protocol(format!(
            "the clipboard peer pinned {pinned}, not the expected {peer}"
        )));
    }
    let mut connection = ClipboardConnection {
        peer,
        channel_id,
        stream: Stream::Client(Box::new(stream)),
        connection_id: Some(parent_connection_id),
        version: Some(version),
        out_seq: 0,
        inbound: SeqValidator::new(),
    };
    // «Первый Envelope отправляет дозванивающийся узел с seq=1 и ClipboardBind».
    connection
        .send(ClipboardMessage::Bind {
            parent_connection_id,
            channel_id,
            binding_token,
        })
        .await?;
    Ok(connection)
}

/// Listener on `port_clipboard`: binds, TLS-accepts with ALPN clipboard/1, reads the first
/// frame (which MUST be a `Bind`, else the connection is dropped and `accept()` keeps
/// waiting), and returns the connection together with that `Bind`. Validation against
/// [`Grants`] belongs to the caller (core), so the listener stays policy-free.
///
/// At most 32 accepted sockets are handshaked concurrently, each with a deadline
/// ([`ACCEPT_TIMEOUT`]); excess connections wait in the OS backlog. Resource errors retry
/// with capped backoff while pending handshakes continue to complete.
pub struct ClipboardListener {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    /// The connections currently being handshaked, one task each.
    pending: JoinSet<Option<(ClipboardConnection, ClipboardMessage)>>,
    accept_backoff: crate::manager::AcceptBackoff,
}

/// How long one clipboard TLS handshake (or its first `Bind`) may take.
///
/// A remote peer that opens the socket and then says nothing must not pin the listener: past
/// this window the connection is dropped and the loop keeps serving.
pub const ACCEPT_TIMEOUT: Duration = Duration::from_secs(5);

impl ClipboardListener {
    /// Binds `listen` and builds the pinned clipboard TLS acceptor.
    pub async fn bind(
        identity: Arc<identity::NodeIdentity>,
        trust: impl Into<identity::TrustPolicy>,
        listen: SocketAddr,
    ) -> Result<Self, TransportError> {
        let config = identity::clipboard_server_config(&identity, trust)?;
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = crate::manager::bind_listener(listen).await?;
        Ok(Self {
            listener,
            acceptor,
            pending: JoinSet::new(),
            accept_backoff: crate::manager::AcceptBackoff::default(),
        })
    }

    /// The address the listener is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.listener
            .local_addr()
            .expect("a bound listener has a local address")
    }

    /// Closes the listening socket, then aborts and joins every pending TLS/bind handshake.
    pub async fn shutdown(self) {
        let Self {
            listener,
            acceptor: _,
            mut pending,
            accept_backoff: _,
        } = self;
        drop(listener);
        pending.shutdown().await;
    }

    /// Accepts the next clipboard connection whose first frame is a `Bind`.
    ///
    /// A handshake on another ALPN, an unpinned peer, a `Bind`-less first frame, a frame that
    /// fails validation, or a peer that misses [`ACCEPT_TIMEOUT`] drops that connection; the
    /// loop keeps waiting. The handshakes run concurrently, so a stalled peer never delays a
    /// valid one.
    pub async fn accept(
        &mut self,
    ) -> Result<(ClipboardConnection, ClipboardMessage), TransportError> {
        loop {
            tokio::select! {
                (tcp, _address) = crate::manager::accept_with_backoff(
                    || self.listener.accept(),
                    &mut self.accept_backoff,
                ), if self.pending.len() < crate::manager::MAX_PENDING_HANDSHAKES => {
                    if let Err(error) = tcp.set_nodelay(true) {
                        tracing::warn!(kind = ?error.kind(), "could not configure clipboard socket");
                        continue;
                    }
                    let acceptor = self.acceptor.clone();
                    self.pending
                        .spawn(async move { handshake_clipboard(acceptor, tcp).await });
                }
                joined = self.pending.join_next(), if !self.pending.is_empty() => {
                    match joined {
                        Some(Ok(Some(pair))) => return Ok(pair),
                        // A refused handshake, a missing `Bind`, a timeout, or a panic: the
                        // connection is gone, the loop keeps serving.
                        Some(Ok(None)) | Some(Err(_)) | None => continue,
                    }
                }
            }
        }
    }
}

/// TLS-accepts one clipboard connection and reads its first `Bind`, with a deadline on both.
///
/// `None` is any refusal: the handshake failed or timed out, another ALPN was negotiated, the
/// certificate was unpinned, or the first frame was not a `Bind`.
async fn handshake_clipboard(
    acceptor: TlsAcceptor,
    tcp: TcpStream,
) -> Option<(ClipboardConnection, ClipboardMessage)> {
    let stream = match tokio::time::timeout(ACCEPT_TIMEOUT, acceptor.accept(tcp)).await {
        Ok(Ok(stream)) => stream,
        _ => return None,
    };
    if stream.get_ref().1.alpn_protocol() != Some(limits::ALPN_CLIPBOARD.as_bytes()) {
        return None;
    }
    let certificate = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certificates| certificates.first().cloned())?;
    let peer = identity::peer_node_id(std::slice::from_ref(&certificate)).ok()?;
    let mut connection = ClipboardConnection {
        peer,
        channel_id: [0u8; 16],
        stream: Stream::Server(Box::new(stream)),
        connection_id: None,
        version: None,
        out_seq: 0,
        inbound: SeqValidator::new(),
    };
    match tokio::time::timeout(ACCEPT_TIMEOUT, connection.recv()).await {
        Ok(Ok(bind @ ClipboardMessage::Bind { channel_id, .. })) => {
            connection.channel_id = channel_id;
            Some((connection, bind))
        }
        // Not a `Bind` (or a malformed frame), or no first frame in time: drop it.
        _ => None,
    }
}

/// The sender's side of one transfer: splits the payload into `clipboard::CHUNK_BYTES`
/// chunks and paces them with `clipboard::Rate`.
pub struct Outgoing {
    offer_id: [u8; 16],
    payload: Arc<Vec<u8>>,
    chunk_count: u32,
    next_index: u32,
    rate: clipboard::Rate,
    sha256: Vec<u8>,
    complete_sent: bool,
}

impl Outgoing {
    /// Plans a transfer.
    ///
    /// Fails with [`ClipboardViolation::TooLarge`] when `payload` exceeds `max_bytes` or the
    /// per-kind hard cap.
    pub fn new(
        offer_id: [u8; 16],
        payload: Vec<u8>,
        kind: clipboard::ContentKind,
        rate_bytes_per_s: u64,
        max_bytes: u64,
        now_ms: u64,
    ) -> Result<Self, ClipboardViolation> {
        if payload.len() as u64 > max_bytes || payload.len() as u64 > kind.hard_max_bytes() {
            return Err(ClipboardViolation::TooLarge);
        }
        let digest = clipboard::sha256(&payload)
            .try_into()
            .expect("SHA-256 length");
        Self::prepared(
            offer_id,
            payload.into(),
            digest,
            kind,
            rate_bytes_per_s,
            max_bytes,
            now_ms,
        )
    }

    /// Plans a transfer using an already verified immutable payload and digest.
    pub fn prepared(
        offer_id: [u8; 16],
        payload: Arc<Vec<u8>>,
        digest: [u8; 32],
        kind: clipboard::ContentKind,
        rate_bytes_per_s: u64,
        max_bytes: u64,
        now_ms: u64,
    ) -> Result<Self, ClipboardViolation> {
        let size = payload.len() as u64;
        if size > max_bytes || size > kind.hard_max_bytes() {
            return Err(ClipboardViolation::TooLarge);
        }
        // Empty text is one empty chunk; zero chunks is never a network transfer.
        let chunk_count = if payload.is_empty() {
            1
        } else {
            payload.len().div_ceil(clipboard::CHUNK_BYTES)
        };
        if chunk_count > kind.max_network_chunks() {
            return Err(ClipboardViolation::BadCount);
        }
        let chunk_count = u32::try_from(chunk_count).map_err(|_| ClipboardViolation::BadCount)?;
        let sha256 = digest.to_vec();
        Ok(Outgoing {
            offer_id,
            payload,
            chunk_count,
            next_index: 0,
            rate: clipboard::Rate::new(rate_bytes_per_s, now_ms),
            sha256,
            complete_sent: false,
        })
    }

    /// The next message to send plus how long to wait first (`0` = now). `None` once the
    /// `Complete` has been handed out.
    pub fn next(&mut self, now_ms: u64) -> Option<(ClipboardMessage, u64)> {
        if self.next_index < self.chunk_count {
            let start = self.next_index as usize * clipboard::CHUNK_BYTES;
            let end = (start + clipboard::CHUNK_BYTES).min(self.payload.len());
            let data = self.payload[start..end].to_vec();
            let delay = self.rate.delay_ms(data.len() as u64, now_ms);
            let message = ClipboardMessage::Data {
                offer_id: self.offer_id,
                chunk_index: self.next_index,
                chunk_count: self.chunk_count,
                data,
            };
            self.next_index += 1;
            return Some((message, delay));
        }
        if !self.complete_sent {
            self.complete_sent = true;
            return Some((
                ClipboardMessage::Complete {
                    offer_id: self.offer_id,
                    sha256: self.sha256.clone(),
                },
                0,
            ));
        }
        None
    }

    /// The payload size in bytes.
    pub fn size_bytes(&self) -> u64 {
        self.payload.len() as u64
    }

    /// Returns the shared payload after the sender finishes.
    pub fn into_payload(self) -> Arc<Vec<u8>> {
        self.payload
    }

    /// SHA-256 of the whole payload.
    pub fn sha256(&self) -> &[u8] {
        &self.sha256
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use identity::{IdentityPaths, NodeIdentity, TrustStore, TrustedPeer};

    struct StalledWriter {
        allowance: usize,
        flush_pending: bool,
        written: usize,
    }

    impl tokio::io::AsyncWrite for StalledWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            bytes: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.allowance == 0 {
                return std::task::Poll::Pending;
            }
            let size = self.allowance.min(bytes.len());
            self.allowance -= size;
            self.written += size;
            std::task::Poll::Ready(Ok(size))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.flush_pending {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(Ok(()))
            }
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    #[tokio::test]
    async fn no_progress_bounds_pending_partial_and_flush_writes() {
        for (allowance, flush_pending, expected) in [(0, false, 0), (1, false, 1), (4, true, 4)] {
            let mut writer = StalledWriter {
                allowance,
                flush_pending,
                written: 0,
            };
            let error =
                write_frame_progress(&mut writer, b"test", std::time::Duration::from_millis(10))
                    .await
                    .expect_err("a stalled frame must fail");
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            assert_eq!(writer.written, expected);
        }
    }

    #[tokio::test]
    async fn positive_progress_resets_idle_deadline() {
        let (mut writer, mut reader) = tokio::io::duplex(1);
        let reading = tokio::spawn(async move {
            let mut result = Vec::new();
            let mut byte = [0];
            while result.len() < 16 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                reader.read_exact(&mut byte).await.expect("read");
                result.push(byte[0]);
            }
            result
        });
        let started = tokio::time::Instant::now();
        write_frame_progress(&mut writer, &[7; 16], std::time::Duration::from_millis(100))
            .await
            .expect("progress must keep the frame alive");
        assert!(started.elapsed() > std::time::Duration::from_millis(100));
        assert_eq!(reading.await.expect("reader"), vec![7; 16]);
    }

    #[test]
    fn prepared_outgoing_reuses_payload_and_digest() {
        let payload = Arc::new(b"prepared".to_vec());
        let digest = [42; 32];
        let outgoing = Outgoing::prepared(
            [1; 16],
            Arc::clone(&payload),
            digest,
            clipboard::ContentKind::Text,
            100,
            100,
            0,
        )
        .expect("prepared transfer");
        assert_eq!(outgoing.sha256(), digest);
        assert!(Arc::ptr_eq(&payload, &outgoing.into_payload()));
    }

    #[test]
    fn image_prepared_shares_bytes_and_keeps_digest_without_rehashing() {
        let payload = Arc::new(b"\x89PNG\r\n\x1a\npayload".to_vec());
        let digest = [42; 32];
        let mut outgoing = Outgoing::prepared(
            [1; 16],
            Arc::clone(&payload),
            digest,
            clipboard::ContentKind::Png,
            clipboard::DEFAULT_IMAGE_RATE_BYTES_PER_S,
            clipboard::MAX_IMAGE_BYTES,
            0,
        )
        .expect("prepared PNG");
        let (chunk, _) = outgoing.next(0).expect("data");
        match chunk {
            ClipboardMessage::Data { data, .. } => assert_eq!(data.as_slice(), &*payload),
            _ => panic!("data must precede complete"),
        }
        let (complete, _) = outgoing.next(0).expect("complete");
        match complete {
            ClipboardMessage::Complete { sha256, .. } => assert_eq!(sha256, digest),
            _ => panic!("complete"),
        }
        assert!(Arc::ptr_eq(&payload, &outgoing.into_payload()));
        assert!(Outgoing::prepared(
            [1; 16],
            Arc::clone(&payload),
            digest,
            clipboard::ContentKind::Png,
            1,
            payload.len() as u64 - 1,
            0,
        )
        .is_err());
    }

    struct BufferedWriter {
        pending: Vec<u8>,
        delivered: Vec<u8>,
    }

    impl tokio::io::AsyncWrite for BufferedWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.pending.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let pending = std::mem::take(&mut self.pending);
            self.delivered.extend_from_slice(&pending);
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.poll_flush(cx)
        }
    }

    #[tokio::test]
    async fn clipboard_frames_require_the_parent_version() {
        let parent = [1; 16];
        let message = ClipboardMessage::Request { offer_id: [2; 16] };
        for version in [(1, 1), (1, 2), (2, 1)] {
            let mut bytes = Vec::new();
            send_message(
                &mut bytes,
                &Some(parent),
                Some(version),
                &mut 0,
                message.clone(),
            )
            .await
            .expect("frame");
            let mut reader = bytes.as_slice();
            let result = recv_message(
                &mut reader,
                &mut Some(parent),
                &mut Some((1, 1)),
                &mut SeqValidator::new(),
            )
            .await;
            if version == (1, 1) {
                assert_eq!(result.unwrap(), message);
            } else {
                assert!(matches!(result, Err(TransportError::Protocol(_))));
            }
        }
    }

    /// A frame must be on the wire when `send` returns, not left in the transport's buffer.
    ///
    /// `tokio-rustls` reports a short-but-ready write when the socket would block, and it leaves
    /// the unsent TLS records in the session; a sender that waits for an answer after sending
    /// (`Bind`, `Offer`, `Request`, the last `Data`) then deadlocks against a peer that never
    /// sees the frame. This is the exact shape that hung `a_transfer_round_trips_in_chunks` on
    /// CI: the frame was written but never flushed, and both sides waited in `recv`.
    #[tokio::test]
    async fn send_flushes_buffered_output() {
        let mut writer = BufferedWriter {
            pending: Vec::new(),
            delivered: Vec::new(),
        };
        let parent = [1u8; 16];
        let message = ClipboardMessage::Bind {
            parent_connection_id: parent,
            channel_id: [2u8; 16],
            binding_token: [3u8; 32],
        };
        let expected = encode_message(
            Channel::Clipboard,
            &message.to_envelope(1, &parent).expect("envelope"),
        )
        .expect("frame");

        send_message(&mut writer, &Some(parent), Some((1, 0)), &mut 0, message)
            .await
            .expect("send");

        assert_eq!(
            writer.delivered, expected,
            "the frame must be flushed before send returns"
        );
        assert!(writer.pending.is_empty());
    }

    /// `true` when the dialer's TLS session still holds records waiting for a `write_tls`.
    fn dialer_session_has_queued_records(connection: &ClipboardConnection) -> bool {
        let Stream::Client(stream) = &connection.stream else {
            panic!("the dialed side");
        };
        stream.get_ref().1.wants_write()
    }

    /// `send` must leave nothing queued in the TLS session: a queued record is a frame the peer
    /// cannot see yet, and the sender's next step is usually a `recv`.
    ///
    /// The integration round trip below passed 50/50 even without the flush, because a short
    /// write needs the socket to refuse one; this asserts the property on the real stack
    /// instead of relying on that race.
    #[tokio::test]
    async fn send_leaves_no_unsent_records_in_the_tls_session() {
        let root = std::env::temp_dir().join(format!(
            "bifrost-clipboard-flush-{}-{:x}",
            std::process::id(),
            u128::from_le_bytes(identity::random16().expect("entropy"))
        ));
        let server = Arc::new(
            NodeIdentity::load_or_create(&IdentityPaths::rooted_at(root.join("server")))
                .expect("server identity")
                .0,
        );
        let client = NodeIdentity::load_or_create(&IdentityPaths::rooted_at(root.join("client")))
            .expect("client identity")
            .0;
        let mut server_trust = TrustStore::new();
        server_trust.trust(TrustedPeer::paired(client.node_id(), "client", None, 0));
        let mut client_trust = TrustStore::new();
        client_trust.trust(TrustedPeer::paired(server.node_id(), "server", None, 0));
        let mut listener = ClipboardListener::bind(
            Arc::clone(&server),
            server_trust,
            "127.0.0.1:0".parse().expect("address"),
        )
        .await
        .expect("listener");
        let address = listener.local_addr();
        let (accepted, dialed) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                listener.accept(),
                dial_clipboard(
                    &client,
                    &client_trust,
                    server.node_id(),
                    address,
                    protocol::hello::Negotiated {
                        connection_id: [1; 16],
                        major: 1,
                        minor: 0
                    },
                    [2; 16],
                    [3; 32],
                )
            )
        })
        .await
        .expect("TLS link deadline");
        let _accepted = accepted.expect("accepted TLS link");
        let mut dialed = dialed.expect("dialed TLS link");
        assert!(
            !dialer_session_has_queued_records(&dialed),
            "the dialer's Bind must have reached the socket, not the session"
        );

        dialed
            .send(ClipboardMessage::Request {
                offer_id: [5u8; 16],
            })
            .await
            .expect("request");
        assert!(
            !dialer_session_has_queued_records(&dialed),
            "a sent frame must not stay queued in the TLS session"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn admission_caps_stalled_handshakes() {
        let root = std::env::temp_dir().join(format!(
            "bifrost-clipboard-cap-{:x}",
            u128::from_le_bytes(identity::random16().expect("entropy"))
        ));
        let identity = Arc::new(
            NodeIdentity::load_or_create(&IdentityPaths::rooted_at(&root))
                .expect("identity")
                .0,
        );
        let mut listener =
            ClipboardListener::bind(identity, TrustStore::new(), "127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
        let mut clients = Vec::new();
        for _ in 0..40 {
            clients.push(TcpStream::connect(listener.local_addr()).await.unwrap());
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        assert_eq!(
            listener.pending.len(),
            32,
            "stalled handshakes must be bounded"
        );
        listener.shutdown().await;
        drop(clients);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn shutdown_joins_a_silent_handshake_and_releases_the_port() {
        use tokio::io::AsyncReadExt;
        let root = std::env::temp_dir().join(format!(
            "bifrost-clipboard-shutdown-{}-{:x}",
            std::process::id(),
            u128::from_le_bytes(identity::random16().expect("entropy"))
        ));
        let identity = Arc::new(
            NodeIdentity::load_or_create(&IdentityPaths::rooted_at(&root))
                .expect("identity")
                .0,
        );
        let mut listener = ClipboardListener::bind(
            Arc::clone(&identity),
            TrustStore::new(),
            "127.0.0.1:0".parse().expect("address"),
        )
        .await
        .expect("listener");
        let address = listener.local_addr();
        let mut silent = TcpStream::connect(address).await.expect("connect");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "silent peer cannot complete TLS"
        );
        assert_eq!(
            listener.pending.len(),
            1,
            "handshake task must actually be active"
        );
        // A socket eventually closing is not enough: shutdown must join pending work
        // before returning, rather than merely scheduling its cancellation.
        struct Finished(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Finished {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completion = Finished(Arc::clone(&finished));
        let (started, ready) = tokio::sync::oneshot::channel();
        listener.pending.spawn(async move {
            let _completion = completion;
            let _ = started.send(());
            std::future::pending().await
        });
        ready.await.expect("pending task started");
        tokio::time::timeout(std::time::Duration::from_secs(1), listener.shutdown())
            .await
            .expect("shutdown must not wait for the handshake deadline");
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
        let mut byte = [0];
        let read = tokio::time::timeout(std::time::Duration::from_secs(1), silent.read(&mut byte))
            .await
            .expect("silent socket closes");
        assert!(matches!(read, Ok(0) | Err(_)));
        let replacement = ClipboardListener::bind(identity, TrustStore::new(), address)
            .await
            .expect("exact port is released");
        replacement.shutdown().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn established_clipboard_links_disable_nagle_on_both_ends() {
        let root = std::env::temp_dir().join(format!(
            "bifrost-nodelay-{}-{:x}",
            std::process::id(),
            u128::from_le_bytes(identity::random16().expect("entropy"))
        ));
        let server = Arc::new(
            NodeIdentity::load_or_create(&IdentityPaths::rooted_at(root.join("server")))
                .expect("server identity")
                .0,
        );
        let client = NodeIdentity::load_or_create(&IdentityPaths::rooted_at(root.join("client")))
            .expect("client identity")
            .0;
        let mut server_trust = TrustStore::new();
        server_trust.trust(TrustedPeer::paired(client.node_id(), "client", None, 0));
        let mut client_trust = TrustStore::new();
        client_trust.trust(TrustedPeer::paired(server.node_id(), "server", None, 0));
        let mut listener = ClipboardListener::bind(
            Arc::clone(&server),
            server_trust,
            "127.0.0.1:0".parse().expect("address"),
        )
        .await
        .expect("listener");
        let address = listener.local_addr();
        let (accepted, dialed) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(
                listener.accept(),
                dial_clipboard(
                    &client,
                    &client_trust,
                    server.node_id(),
                    address,
                    protocol::hello::Negotiated {
                        connection_id: [1; 16],
                        major: 1,
                        minor: 0
                    },
                    [2; 16],
                    [3; 32],
                )
            )
        })
        .await
        .expect("TLS link deadline");
        let (accepted, _) = accepted.expect("accepted TLS link");
        let dialed = dialed.expect("dialed TLS link");
        let Stream::Server(accepted_stream) = &accepted.stream else {
            panic!("accepted stream");
        };
        let Stream::Client(dialed_stream) = &dialed.stream else {
            panic!("dialed stream");
        };
        assert!(accepted_stream
            .get_ref()
            .0
            .nodelay()
            .expect("accepted option"));
        assert!(dialed_stream.get_ref().0.nodelay().expect("dialed option"));
        drop((accepted, dialed, listener, server, client));
        std::fs::remove_dir_all(root).expect("remove identities");
    }
}
