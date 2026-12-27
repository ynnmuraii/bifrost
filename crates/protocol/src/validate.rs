//! Post-decode limit checks.
//!
//! `05-protocol.md`: «После decode проверять численные пределы, oneof, IDs,
//! finite coordinates и capabilities; корректный Protobuf ещё не валидное
//! сообщение приложения. Пустой `payload` (все поля oneof неизвестны
//! отправителю) — это `ERROR_CODE_INVALID_FRAME`.»
//!
//! This module checks only the *sizes and identifier lengths* the wire contract
//! fixes — the part that belongs to the framing/limits layer. Oneof handling is
//! [`Envelope::payload`] being `Some`; coordinate, topology and capability
//! semantics belong to the lease FSM and to `geometry`.

use crate::limits::{
    CEREMONY_ID_LEN, CONNECTION_ID_LEN, LEASE_ID_LEN, MAX_CLIPBOARD_CHUNK_BYTES,
    MAX_CLIPBOARD_CHUNK_COUNT, MAX_CLIPBOARD_IMAGE_PAYLOAD_BYTES, MAX_CLIPBOARD_PAYLOAD_BYTES,
    MAX_DISPLAY_NAME_BYTES, MAX_HELLO_DISPLAYS, MAX_INPUT_BATCH_EVENTS, MIN_CLIPBOARD_CHUNK_COUNT,
    MIN_INPUT_BATCH_EVENTS, NODE_ID_LEN,
};
use crate::wire;

mod audio;
pub use audio::{audio_control, audio_control_wire_size, audio_format, AudioViolation};

/// A decoded message that is structurally valid Protobuf but violates a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Violation {
    /// `Envelope.payload` is `None`: no oneof arm the sender knew about.
    EmptyPayload,
    /// `connection_id` is not exactly 16 bytes.
    ConnectionIdLen { len: usize },
    /// `lease_id` is neither empty nor exactly 16 bytes.
    LeaseIdLen { len: usize },
    /// `node_id`/`owner_node_id` is not exactly 32 bytes.
    NodeIdLen { len: usize },
    /// `Hello.display_name` exceeds 128 UTF-8 bytes.
    DisplayNameTooLong { len: usize },
    /// `Hello.displays` exceeds 16 entries.
    TooManyDisplays { got: usize },
    /// An advertised capability list exceeds its wire entry bound.
    TooManyCapabilities { got: usize },
    /// `Hello.required_capabilities` exceeds its bounded requirement list.
    TooManyRequiredCapabilities { got: usize },
    /// A required capability is unknown or unsupported by the other side.
    UnsupportedRequiredCapability { capability: i32 },
    /// A requirement is UNSPECIFIED, repeated, or absent from the sender's offer.
    InvalidRequiredCapability { capability: i32 },
    /// `InputBatch.events` is outside 1..=128.
    InputBatchSize { got: usize },
    /// `ClipboardOffer.size_bytes` exceeds its MIME's hard cap.
    ClipboardPayloadTooLarge { got: u64 },
    /// Only the two exact, supported MIME strings are valid.
    ClipboardMime,
    /// Review requests can only accompany small direct, unmarked text.
    InvalidLinkReview,
    /// `ClipboardData.data` exceeds 16 KiB.
    ClipboardChunkTooLarge { got: usize },
    /// `ClipboardData.chunk_count` is outside 1..=2048 (stateless ceiling).
    ClipboardChunkCount { got: u32 },
    /// `ClipboardData.chunk_index` is not below `chunk_count`.
    ClipboardChunkIndex { index: u32, count: u32 },
}

impl Violation {
    /// The wire [`wire::ErrorCode`] the receiver answers with.
    pub const fn error_code(self) -> wire::ErrorCode {
        match self {
            Violation::UnsupportedRequiredCapability { .. } => wire::ErrorCode::UnsupportedVersion,
            Violation::ClipboardPayloadTooLarge { .. }
            | Violation::ClipboardChunkTooLarge { .. } => wire::ErrorCode::ClipboardTooLarge,
            Violation::EmptyPayload
            | Violation::ConnectionIdLen { .. }
            | Violation::LeaseIdLen { .. }
            | Violation::NodeIdLen { .. }
            | Violation::DisplayNameTooLong { .. }
            | Violation::TooManyDisplays { .. }
            | Violation::TooManyCapabilities { .. }
            | Violation::TooManyRequiredCapabilities { .. }
            | Violation::InvalidRequiredCapability { .. }
            | Violation::InputBatchSize { .. }
            | Violation::ClipboardMime
            | Violation::InvalidLinkReview
            | Violation::ClipboardChunkCount { .. }
            | Violation::ClipboardChunkIndex { .. } => wire::ErrorCode::InvalidFrame,
        }
    }
}

/// Check the framing-level limits of a decoded [`wire::Envelope`]: a non-empty
/// oneof and the identifier lengths.
///
/// `lease_id` is required to be either empty or exactly 16 bytes; which messages
/// must carry a lease is the lease FSM's rule (KVM-032), not the framing layer's.
pub fn envelope(envelope: &wire::Envelope) -> Result<(), Violation> {
    if envelope.payload.is_none() {
        return Err(Violation::EmptyPayload);
    }
    if envelope.connection_id.len() != CONNECTION_ID_LEN {
        return Err(Violation::ConnectionIdLen {
            len: envelope.connection_id.len(),
        });
    }
    let lease_len = envelope.lease_id.len();
    if lease_len != 0 && lease_len != LEASE_ID_LEN {
        return Err(Violation::LeaseIdLen { len: lease_len });
    }
    Ok(())
}

/// Check `Hello` identifier and length limits.
pub fn hello(hello: &wire::Hello) -> Result<(), Violation> {
    if hello.node_id.len() != NODE_ID_LEN {
        return Err(Violation::NodeIdLen {
            len: hello.node_id.len(),
        });
    }
    let name_len = hello.display_name.len();
    if name_len > MAX_DISPLAY_NAME_BYTES {
        return Err(Violation::DisplayNameTooLong { len: name_len });
    }
    if hello.displays.len() > MAX_HELLO_DISPLAYS {
        return Err(Violation::TooManyDisplays {
            got: hello.displays.len(),
        });
    }
    hello_required_capabilities(hello, &hello.capabilities)
}

/// Bound advertised wire entries, including unknown values and duplicates.
pub fn capabilities(capabilities: &[i32]) -> Result<(), Violation> {
    if capabilities.len() > crate::limits::MAX_HELLO_CAPABILITIES {
        return Err(Violation::TooManyCapabilities {
            got: capabilities.len(),
        });
    }
    Ok(())
}

/// Validate requirements against implementation capabilities, not runtime preferences.
///
/// Unknown optional capabilities are deliberately ignored. Diagnostics retain only one
/// numeric capability, never the peer's unbounded capability lists.
pub fn hello_required_capabilities(
    hello: &wire::Hello,
    local_capabilities: &[i32],
) -> Result<(), Violation> {
    capabilities(&hello.capabilities)?;
    if hello.required_capabilities.len() > crate::limits::MAX_REQUIRED_CAPABILITIES {
        return Err(Violation::TooManyRequiredCapabilities {
            got: hello.required_capabilities.len(),
        });
    }
    for (index, &capability) in hello.required_capabilities.iter().enumerate() {
        if capability == wire::Capability::Unspecified as i32
            || hello.required_capabilities[..index].contains(&capability)
        {
            return Err(Violation::InvalidRequiredCapability { capability });
        }
        if wire::Capability::try_from(capability).is_err() {
            return Err(Violation::UnsupportedRequiredCapability { capability });
        }
        if !hello.capabilities.contains(&capability) {
            return Err(Violation::InvalidRequiredCapability { capability });
        }
        if !local_capabilities.contains(&capability) {
            return Err(Violation::UnsupportedRequiredCapability { capability });
        }
    }
    Ok(())
}

/// Check the `InputBatch` event count (1..=128).
pub fn input_batch(batch: &wire::InputBatch) -> Result<(), Violation> {
    let got = batch.events.len();
    if !(MIN_INPUT_BATCH_EVENTS..=MAX_INPUT_BATCH_EVENTS).contains(&got) {
        return Err(Violation::InputBatchSize { got });
    }
    Ok(())
}

/// Check exact MIME and its hard payload cap before allocating.
pub fn clipboard_offer(offer: &wire::ClipboardOffer) -> Result<(), Violation> {
    if offer.review_link
        && !review_offer_allowed(
            &offer.mime,
            offer.size_bytes,
            offer.secret_marked,
            offer.relayed,
            &offer.sender_epoch,
        )
    {
        return Err(Violation::InvalidLinkReview);
    }
    let max = match offer.mime.as_str() {
        "text/plain;charset=utf-8" => MAX_CLIPBOARD_PAYLOAD_BYTES,
        "image/png" => MAX_CLIPBOARD_IMAGE_PAYLOAD_BYTES,
        _ => return Err(Violation::ClipboardMime),
    };
    if offer.size_bytes > max {
        return Err(Violation::ClipboardPayloadTooLarge {
            got: offer.size_bytes,
        });
    }
    Ok(())
}

/// Metadata checks precede any reservation. The endpoint separately binds
/// the sender epoch and authenticates the origin on its pinned connection.
pub fn review_offer_allowed(
    mime: &str,
    size: u64,
    secret: bool,
    relayed: bool,
    epoch: &[u8],
) -> bool {
    mime == "text/plain;charset=utf-8"
        && (1..=crate::MAX_WEB_LINK_BYTES as u64).contains(&size)
        && !secret
        && !relayed
        && epoch.len() == 16
}

/// Check stateless `ClipboardData` count (1..=2048), index and chunk size.
/// (≤ 16 KiB).
pub fn clipboard_data(data: &wire::ClipboardData) -> Result<(), Violation> {
    if !(MIN_CLIPBOARD_CHUNK_COUNT..=MAX_CLIPBOARD_CHUNK_COUNT).contains(&data.chunk_count) {
        return Err(Violation::ClipboardChunkCount {
            got: data.chunk_count,
        });
    }
    if data.chunk_index >= data.chunk_count {
        return Err(Violation::ClipboardChunkIndex {
            index: data.chunk_index,
            count: data.chunk_count,
        });
    }
    if data.data.len() > MAX_CLIPBOARD_CHUNK_BYTES {
        return Err(Violation::ClipboardChunkTooLarge {
            got: data.data.len(),
        });
    }
    Ok(())
}

/// Why a local IPC ceremony id is unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CeremonyIdViolation {
    /// Neither empty (an older core) nor exactly `CEREMONY_ID_LEN` bytes.
    Length {
        /// The bytes the sender put in `PairingResult.ceremony_id`.
        len: usize,
    },
}

/// Checks the local IPC `PairingResult.ceremony_id` against the ceremony a GUI knows.
///
/// The core sends the 16-byte id this GUI saw in `PairingPrompt.attempt_id`; an older core
/// sends nothing, which protobuf reads as empty and a GUI must accept as "uncorrelated"
/// while still acting on the outcome. Any other length is a broken producer, not an id that
/// can be compared. This is a local-IPC rule: nothing here is sent over the network.
pub fn ceremony_id(value: &[u8]) -> Result<(), CeremonyIdViolation> {
    match value.len() {
        0 | CEREMONY_ID_LEN => Ok(()),
        len => Err(CeremonyIdViolation::Length { len }),
    }
}
