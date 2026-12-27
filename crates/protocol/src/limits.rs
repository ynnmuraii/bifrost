//! Protocol constants in one place: ports, ALPN identifiers, version and the
//! hard limits the wire format is not allowed to exceed.
//!
//! Every value is quoted from the design documents; the crate never invents a
//! limit. `docs/` is not part of the build, so the numbers live here and the
//! `.proto` copies live in `proto/`.
//!
//! * `docs/05-protocol.md`:
//!   * «Все узлы слушают два порта на своём настроенном LAN-интерфейсе — 47901
//!     input/control и 47902 clipboard».
//!   * «ALPN: `bifrost/input/1`, `bifrost/clipboard/1` и `bifrost/pair/1`.»
//!   * «Каждый фрейм: 4-byte unsigned big-endian длина + serialized `Envelope`
//!     Protobuf; для pairing — отдельный `PairingEnvelope` с лимитом 8192 bytes.
//!     Frame length input/control 1..65536 bytes. Не выделять память до проверки
//!     длины.»
//!   * «Payload ≤1 MiB, chunk ≤16 KiB, decoded frame ≤32 KiB».
//!   * «`InputBatch` содержит до 128 событий и только для Active lease.»
//!   * «жёсткий предел `N_max = 4`, `max_members ≤ 4`».
//! * `docs/ipc.proto`: «Framing: 4-byte unsigned big-endian length + serialized
//!   AgentFrame / GuiFrame. Max frame: 65536 bytes. Never sent over the network.»
//! * `docs/protocol.proto` comments: `node_id` exactly 32, `connection_id`
//!   exactly 16, `lease_id` exactly 16 on lease messages, `display_name` UTF-8
//!   ≤ 128 bytes, `Hello.displays` max 16, `ClipboardData.chunk_count` 1..64,
//!   `ClipboardOffer.size_bytes` ≤ 1048576.

/// TCP port for the input/control link. `05-protocol.md`.
pub const PORT_INPUT_CONTROL: u16 = 47901;
/// TCP port for clipboard links. `05-protocol.md`.
pub const PORT_CLIPBOARD: u16 = 47902;

/// ALPN for the input/control link. `05-protocol.md`.
///
/// The name changed in 0.4.0 (`lan-workspace/input/1` → `bifrost/input/1`)
/// together with the major bump, so 0.4.0 and 0.3.x refuse each other at the TLS
/// handshake — before either side can see the other's `Hello`.
pub const ALPN_INPUT: &str = "bifrost/input/1";
/// ALPN for the clipboard link. `05-protocol.md`.
pub const ALPN_CLIPBOARD: &str = "bifrost/clipboard/1";
/// Separate one-file TLS connection. Never offered on the input or clipboard listener.
pub const ALPN_FILES: &str = "bifrost/files/1";
pub const MAX_FRAME_FILES: usize = 65_536;
pub const FILE_CHUNK: usize = 60 * 1024;
pub const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// ALPN for the pairing channel; carries no runtime payload. `05-protocol.md`.
pub const ALPN_PAIR: &str = "bifrost/pair/1";
/// Prompt-only pairing requests; never permits runtime traffic or trust changes.
pub const ALPN_PAIR_REQUEST: &str = "bifrost/pair-request/1";

/// Wire major version ("Сетевой протокол v1", 0.4.0). Both Hello versions must
/// be equal in `major`; the negotiated `minor` is `min` of both sides.
pub const PROTOCOL_MAJOR: u32 = 1;
/// Wire minor version.
///
/// Reset to 0 with the 0.4.0 major bump. Parent-bound clipboard channels stamp
/// and validate the input link's exact major and negotiated minor; optional
/// additions remain capability-gated rather than requiring a minor bump.
pub const PROTOCOL_MINOR: u32 = 0;

/// `Envelope` frame body limit on the input/control channel: 1..=65536 bytes.
pub const MAX_FRAME_INPUT_CONTROL: usize = 65_536;
/// `Envelope` frame body limit on the clipboard channel: decoded frame ≤ 32 KiB.
pub const MAX_FRAME_CLIPBOARD: usize = 32_768;
/// `PairingEnvelope` frame body limit on the pairing channel: 8192 bytes.
pub const MAX_FRAME_PAIRING: usize = 8_192;
/// `AgentFrame`/`GuiFrame` body limit on local IPC: 65536 bytes.
pub const MAX_FRAME_IPC: usize = 65_536;

/// Complete encoded AudioControl ceiling, independent of the input frame ceiling.
pub const MAX_AUDIO_CONTROL_BYTES: usize = 2_048;
pub const MAX_AUDIO_ARTWORK_BYTES: usize = 49_152;
pub const MAX_AUDIO_ARTWORK_CHUNK: usize = 1_024;
pub const MAX_AUDIO_ARTWORK_EDGE: u32 = 192;
pub const MAX_AUDIO_MEDIA_VERSIONS: usize = 4;
pub const AUDIO_CONTROL_VERSION: u32 = 1;
pub const AUDIO_CONTROL_TTL_MS: u32 = 3_000;
pub const AUDIO_DIRECTION_SEND: u32 = 1;
pub const AUDIO_DIRECTION_RECEIVE: u32 = 2;

/// Text payload hard cap, never widened by image support.
pub const MAX_CLIPBOARD_PAYLOAD_BYTES: u64 = 1_048_576;
/// Explicit web-link review, both UTF-8 input and canonical address.
pub const MAX_WEB_LINK_BYTES: usize = 2048;
/// Length of a local-only, literal history search in Unicode scalar values.
pub const MAX_CLIPBOARD_SEARCH_CHARS: usize = 128;
pub const MAX_CLIPBOARD_IMAGE_PAYLOAD_BYTES: u64 = 33_554_432;
/// Clipboard transfer chunk cap: `ClipboardData.data` ≤ 16 KiB.
pub const MAX_CLIPBOARD_CHUNK_BYTES: usize = 16_384;
pub const MIN_CLIPBOARD_CHUNK_COUNT: u32 = 1;
pub const MAX_CLIPBOARD_TEXT_CHUNK_COUNT: u32 = 64;
pub const MAX_CLIPBOARD_IMAGE_CHUNK_COUNT: u32 = 2048;
/// Stateless ceiling; accepted offers enforce the smaller per-kind count.
pub const MAX_CLIPBOARD_CHUNK_COUNT: u32 = MAX_CLIPBOARD_IMAGE_CHUNK_COUNT;

/// `InputBatch.events` lower bound (`1..128`).
pub const MIN_INPUT_BATCH_EVENTS: usize = 1;
/// `InputBatch.events` upper bound (`1..128`).
pub const MAX_INPUT_BATCH_EVENTS: usize = 128;

/// `Hello.node_id` and `OwnerState.owner_node_id` length: SHA-256 of SPKI DER.
pub const NODE_ID_LEN: usize = 32;
/// `Envelope.connection_id` length, chosen by the dialing node.
pub const CONNECTION_ID_LEN: usize = 16;
/// Local GUI IPC ceremony id (`PairingPrompt`/`PairingAnswer.attempt_id` and
/// `PairingResult.ceremony_id`): unique per connection, never the pairing window's shared
/// network `attempt_id`.
pub const CEREMONY_ID_LEN: usize = 16;
/// `Envelope.lease_id` length on lease messages; empty otherwise.
pub const LEASE_ID_LEN: usize = 16;
/// `Hello.display_name` maximum UTF-8 length in bytes.
pub const MAX_DISPLAY_NAME_BYTES: usize = 128;
/// `Hello.displays` maximum length.
pub const MAX_HELLO_DISPLAYS: usize = 16;
/// Maximum advertised capability wire entries, counting unknown values and duplicates.
///
/// The <=22 assigned/planned capabilities leave headroom within this 64-entry bound.
/// Growing the bound requires a major/minor-gated wire contract change.
pub const MAX_HELLO_CAPABILITIES: usize = 64;
/// Maximum Hello requirements; bounds duplicate and offer membership scans.
pub const MAX_REQUIRED_CAPABILITIES: usize = 32;

/// Hard membership cap `N_max = 4`; a fifth node is refused with
/// `ERROR_CODE_MEMBERSHIP_FULL`.
pub const N_MAX: u8 = 4;
/// Membership supported and tested by the MVP.
pub const MAX_MEMBERS_TESTED: u8 = 3;
