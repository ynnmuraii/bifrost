#![forbid(unsafe_code)]
//! Wire protocol of Bifrost (KVM-031): generated Protobuf types, the
//! framing codec, its limits, sequence validation and the `Hello` exchange.
//!
//! # What is here
//!
//! * [`wire`] — `bifrost.v1` messages: `Envelope`, `Hello`, leases,
//!   clipboard, `PairingEnvelope`.
//! * [`ipc`] — `bifrost.ipc.v1` messages: `AgentFrame`, `GuiFrame`.
//! * [`frame`] — `4-byte big-endian length || Protobuf body` encode/decode over
//!   byte buffers. Sans-IO: no `tokio`, no sockets, no allocation while
//!   decoding; a decode never allocates before the declared length was checked
//!   against the per-channel limit.
//! * [`seq`] — the strictly increasing per-direction, per-channel `seq`
//!   validator.
//! * [`hello`] — the dialer-first `Hello` ordering and version negotiation.
//! * [`limits`] — ports, ALPN strings, protocol version and every hard limit in
//!   one place.
//! * [`validate`] — post-decode size/identifier limit checks.
//!
//! # Sources
//!
//! The `.proto` files in `proto/` are verbatim copies of the design drafts in
//! `docs/`; `docs/` is git-ignored, so the copies are the in-repo source of
//! truth for code generation and **must be kept in sync with `docs/`**.
//! Everything else comes from `docs/05-protocol.md`, `docs/ipc.proto` and
//! `docs/03-architecture.md`; the constants and rules are quoted where they are
//! used.
//!
//! # Framing in one paragraph
//!
//! Every frame is a 4-byte unsigned big-endian length followed by a serialized
//! message: `Envelope` on the input/control and clipboard channels,
//! `PairingEnvelope` on the pairing channel, `AgentFrame`/`GuiFrame` on local
//! IPC. The declared length must be inside `1..=channel.max_frame_len()` and is
//! checked from the four prefix bytes alone, so a hostile prefix can never make
//! the decoder reserve memory. [`frame::decode_message`] composes framing and
//! Protobuf decoding and reports `Ok(None)` while a frame is incomplete.

pub mod files;
pub mod frame;
pub mod hello;
pub mod limits;
pub mod seq;
pub mod validate;

/// Generated Protobuf modules, laid out as their Protobuf packages.
///
/// The nesting is not cosmetic: prost emits cross-package references relative to
/// the package depth (`bifrost.ipc.v1` names a `bifrost.v1` message as
/// `super::super::v1::…`), so `proto/ipc.proto` may only import
/// `proto/protocol.proto` when the generated files keep this shape. The public
/// paths stay [`wire`] and [`ipc`] (aliases below); nothing outside this module
/// should name `bifrost::…` directly.
#[allow(clippy::all)]
pub mod bifrost {
    /// Private core/audio-child contract, isolated from GUI messages.
    pub mod audio_worker {
        pub mod v1 {
            include!(concat!(env!("OUT_DIR"), "/bifrost.audio_worker.v1.rs"));
        }
    }
    /// `bifrost.v1` (`proto/protocol.proto`): the wire contract.
    pub mod v1 {
        include!(concat!(env!("OUT_DIR"), "/bifrost.v1.rs"));
    }
    /// `bifrost.ipc.v1` (`proto/ipc.proto`): the local IPC contract.
    pub mod ipc {
        #[allow(clippy::all)]
        pub mod v1 {
            include!(concat!(env!("OUT_DIR"), "/bifrost.ipc.v1.rs"));
        }
    }
}

/// The local IPC messages (`bifrost.ipc.v1`).
pub use bifrost::ipc::v1 as ipc;
/// The wire messages (`bifrost.v1`).
pub use bifrost::v1 as wire;

impl ipc::Status {
    /// Keep the service report intact; untrusted discovery hints use only the room
    /// left in a GUI status frame, before the core clones it for each subscriber.
    pub fn set_discovered_peers<'a>(
        &mut self,
        peers: impl ExactSizeIterator<Item = &'a ipc::DiscoveredPeer>,
    ) {
        use prost::{encoding::message, Message};

        self.discovered_peers.clear();
        if peers.len() == 0 {
            return;
        }
        // Two maximal uint64 fields (seq, request_id), tag 40 and a length up to 64 KiB.
        const ENVELOPE: usize = 2 * (1 + 10) + 2 + 3;
        let mut room = MAX_FRAME_IPC.saturating_sub(ENVELOPE + self.encoded_len());
        self.discovered_peers.reserve(peers.len());
        for peer in peers {
            let Some(left) = room.checked_sub(message::encoded_len(29, peer)) else {
                break;
            };
            room = left;
            self.discovered_peers.push(peer.clone());
        }
    }
}

impl std::fmt::Debug for ipc::ClipboardHistoryEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardHistoryEntry")
            .field("id", &self.id)
            .field("size_bytes", &self.size_bytes)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for ipc::ClipboardHistoryItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardHistoryItem")
            .field("id", &self.id)
            .field("chunk_index", &self.chunk_index)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ipc::MediaInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaInfo")
            .field("metadata", &"[REDACTED]")
            .finish()
    }
}

impl std::fmt::Debug for wire::MediaInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaInfo")
            .field("metadata", &"[REDACTED]")
            .finish()
    }
}

pub use frame::{
    decode_message, encode, encode_message, encode_to, Channel, DecodeError, Frame, FrameDecoder,
    FrameError, LENGTH_PREFIX_LEN,
};
pub use hello::{HandshakeError, HandshakeSide, HelloHandshake, Negotiated};
pub use limits::*;
pub use seq::{SeqError, SeqValidator};
pub use validate::Violation;

/// Application release version. The override is reserved for smoke builds.
pub fn app_version() -> &'static str {
    option_env!("BIFROST_SMOKE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

/// Accepts only bounded, canonical SemVer; unknown metadata never refuses a handshake.
pub fn sanitize_app_version(value: &str) -> String {
    if is_valid_app_version(value) {
        value.to_owned()
    } else {
        String::new()
    }
}

/// Checks an update target without allocating a copy of the version string.
pub fn is_valid_app_version(value: &str) -> bool {
    value.len() <= 32 && semver::Version::parse(value).is_ok()
}

/// No arbitrary labels, key data or unassigned lock bits are accepted.
pub fn valid_keyboard_hint(hint: &wire::KeyboardHint) -> bool {
    use wire::KeyboardIntent;
    matches!(hint.language.as_str(), "en" | "ru")
        && match hint.intent() {
            KeyboardIntent::Compare | KeyboardIntent::Actual => hint.locks.is_none(),
            KeyboardIntent::Align => hint.locks.is_none_or(|bits| bits <= 3),
            KeyboardIntent::Unspecified => false,
        }
}

/// Local edits and authenticated live labels must survive discovery and pairing unchanged.
/// Do not silently truncate or strip a hidden character from an entered name.
pub fn valid_display_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= limits::MAX_DISPLAY_NAME_BYTES
        && !name.starts_with(' ')
        && !name.ends_with(' ')
        && !name.contains("  ")
        && name
            .chars()
            .enumerate()
            .all(|(i, ch)| i < 32 && !hidden(ch) && (ch == ' ' || !ch.is_whitespace()))
}

fn hidden(ch: char) -> bool {
    ch.is_control()
        || matches!(ch,
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// Bounds non-authoritative OS labels from local probes and untrusted peers.
pub fn sanitize_system_name(value: &str) -> String {
    let mut name = String::with_capacity(value.len().min(limits::MAX_DISPLAY_NAME_BYTES));
    let mut space = false;
    let mut count = 0;
    for ch in value.chars().filter(|&ch| !hidden(ch)) {
        if ch.is_whitespace() {
            space = count != 0;
            continue;
        }
        if space {
            if count == 31 {
                break;
            }
            name.push(' ');
            space = false;
            count += 1;
        }
        name.push(ch);
        count += 1;
        if count == 32 {
            break;
        }
    }
    name
}

#[cfg(test)]
mod system_name_tests {
    #[test]
    fn network_labels_are_bounded_and_have_no_controls_or_bidi_overrides() {
        assert_eq!(
            super::sanitize_system_name(" Ubuntu\n 24.04\u{202e} "),
            "Ubuntu 24.04"
        );
        assert_eq!(
            super::sanitize_system_name(&"я".repeat(80)).chars().count(),
            32
        );
        assert_eq!(super::sanitize_system_name(""), "");
        let prefix = "A".repeat(31);
        assert_eq!(
            super::sanitize_system_name(&format!("{prefix} display")),
            prefix
        );
        assert_eq!(
            super::sanitize_system_name("\u{feff}Office\u{a0}  PC"),
            "Office PC"
        );
    }
}

#[cfg(test)]
mod metadata_roundtrip_tests {
    use prost::Message;
    #[test]
    fn append_only_system_name_and_native_mode_round_trip_with_old_peer_defaults() {
        let hello = super::wire::Hello {
            system_name: "Ubuntu 24.04".into(),
            ..Default::default()
        };
        assert_eq!(
            super::wire::Hello::decode(hello.encode_to_vec().as_slice())
                .unwrap()
                .system_name,
            "Ubuntu 24.04"
        );
        let encoded = hello.encode_to_vec();
        let mut expected = vec![0x72, 12];
        expected.extend_from_slice(b"Ubuntu 24.04");
        assert_eq!(
            encoded, expected,
            "Hello.system_name stays tag 14, wire type 2, length-prefixed"
        );
        assert!(super::wire::Hello::decode(&[][..])
            .unwrap()
            .system_name
            .is_empty());
        let display = super::ipc::DisplayView {
            logical_w: 2560.0 / 1.5,
            logical_h: 1600.0 / 1.5,
            native_width: 2560,
            native_height: 1600,
            native_known: true,
            scale: 1.5,
            ..Default::default()
        };
        let display_bytes = display.encode_to_vec();
        assert_eq!(
            super::ipc::DisplayView::decode(display_bytes.as_slice()).unwrap(),
            display
        );
        let old = super::ipc::DisplayView::decode(&[][..]).unwrap();
        assert_eq!((old.native_width, old.native_height), (0, 0));
        assert_eq!(
            &display_bytes[display_bytes.len() - 6..],
            &[0x50, 0x80, 0x14, 0x58, 0xC0, 0x0C],
            "native_width/native_height stay tags 10 and 11"
        );
        let member = super::ipc::MemberTopology {
            system_name: "CachyOS".into(),
            ..Default::default()
        };
        assert_eq!(
            super::ipc::MemberTopology::decode(member.encode_to_vec().as_slice()).unwrap(),
            member
        );
        assert_eq!(
            member.encode_to_vec(),
            [0x2a, 0x07, b'C', b'a', b'c', b'h', b'y', b'O', b'S'],
            "MemberTopology.system_name stays tag 5"
        );
        assert!(super::ipc::MemberTopology::decode(&[][..])
            .unwrap()
            .system_name
            .is_empty());
    }
}

/// Private audio-child messages (`bifrost.audio_worker.v1`).
pub use bifrost::audio_worker::v1 as audio_worker;

macro_rules! redacted_audio_debug {
    ($($message:ty),+ $(,)?) => {$(
        impl std::fmt::Debug for $message {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("[REDACTED audio-worker secrets]")
            }
        }
    )+};
}
redacted_audio_debug!(
    audio_worker::Attach,
    audio_worker::DirectionMaterial,
    audio_worker::StartSession,
    audio_worker::RotateSession,
    audio_worker::MediaInfo,
    audio_worker::MediaArtwork,
    audio_worker::MediaSessions,
);

impl std::fmt::Debug for ipc::AudioArtwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AudioArtwork([REDACTED])")
    }
}
impl std::fmt::Debug for wire::MediaArtworkChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MediaArtworkChunk([REDACTED])")
    }
}
impl Drop for audio_worker::Attach {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.launch_token);
    }
}
impl Drop for audio_worker::DirectionMaterial {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.key);
        zeroize::Zeroize::zeroize(&mut self.nonce_prefix);
    }
}
