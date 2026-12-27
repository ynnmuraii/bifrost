// The crate is unsafe-free except for the platform-enumeration half of
// `first_run`, which must call Win32 (`GetAdaptersAddresses`) and `getifaddrs` to
// learn this host's interfaces. As in `identity`, the `#[allow(unsafe_code)]` is
// granted on exactly those modules and every unsafe block carries its own SAFETY
// comment; a `forbid` cannot be relaxed by an inner attribute, hence `deny` here.
#![deny(unsafe_code)]
//! Typed loader, validator and writer for `config.toml` (`config_version = 2`).
//!
//! # What is here
//!
//! * [`schema::Config`] — the whole document as typed structs. Unknown keys are
//!   rejected at every depth, every field has the documented default, and
//!   `config_version` is checked before anything else so a v1 file is reported as
//!   an unsupported version instead of as an unknown v1 key.
//! * [`Config::validate`] — every rule of the «Валидация при загрузке» table of
//!   `docs/03-architecture.md`, plus the timeout bounds of «Что параметризуется,
//!   а что нет». Each failure lists the key, the value and what was allowed, and
//!   carries its `CONFIG_*` code ([`ErrorCode`]).
//! * [`save_atomic`] — temp file, `fsync`, rename, `.bak`, as required by
//!   «Правила записи».
//!   [`Config::save`] preserves a one-time `.pre-audio` copy before adding audio
//!   preferences to an existing audio-free config; generic byte writes do not.
//! * [`audio`] — native-free typed audio preferences and locked persistence;
//!   activation authorization always belongs to the runtime caller.
//! * [`first_run`] — the `config.toml` the first `bifrost-core run` writes when there
//!   is none, and the LAN-address chooser `bifrost-gui` drives from its settings
//!   screen.
//! * [`paths::Paths`] / [`default_paths`] — the per-OS locations of «Файлы и
//!   пути».
//! * [`hotkey`] — the `Ctrl+Alt+Shift+F12` parser the hotkey rules need.
//! * [`migrate`] — the once-per-file rewrite of a pre-`[input.hotkeys]` document,
//!   driven by the core; the loader itself accepts the legacy keys, so a
//!   read-only role never writes. The untouched original is copied to
//!   `config.toml.pre-hotkeys` before the rewrite, because the core's next
//!   persistence write replaces the `.bak` that would otherwise hold it.
//! * [`topology`] — `[topology]` links converted into [`geometry::TransitionLink`]
//!   with `"self"` / `"peer:<hex>"` node references resolved against a local
//!   node id.
//!
//! The loadable shipped example is
//! `crates/config/examples-data/config.example.toml`, including audio consent
//! defaults and the pre-audio backup/downgrade policy.
//!
//! # Deliberate boundaries
//!
//! * A bad *enum value* (`platform.backend = "foo"`) is a parse error
//!   ([`ConfigError::Parse`]) whose message lists the accepted values; the
//!   `CONFIG_BACKEND` code of the table belongs to the *session* check ("a
//!   manually chosen backend must match the session"), which only the platform
//!   layer can make.
//! * `CONFIG_TAKEOVER` (`input.takeover_detection = "evdev"` needs membership in
//!   the `input` group) is likewise an environment check, not a document check.
//! * Peer `node_id` text is not policed by [`Config::validate`] — the validation
//!   table states no format rule — but [`schema::PeerConfig::node_id_bytes`] and
//!   [`parse_node_ref`] reject anything that is not 64 hexadecimal digits.
//! * `[[topology.displays]]` is a GUI snapshot, so it is not converted into
//!   [`geometry::Display`] values; see [`topology`].
//! * Directory permissions (0700 / owner-only ACL) belong to the platform setup
//!   layer; this crate makes no platform calls — with the one exception of
//!   `first_run`, which enumerates interfaces (Win32 `GetAdaptersAddresses` /
//!   Unix `getifaddrs`) to choose a `listen_address`, and creates the
//!   configuration directory itself, `0700` on Unix.

pub mod audio;
pub mod cli;
pub mod edge;
pub mod error;
pub mod first_run;
pub mod game_guard;
pub mod hotkey;
mod legacy;
pub mod lock;
pub mod migrate;
pub mod paths;
pub mod relocate;
pub mod save;
pub mod schema;
pub mod shortcuts;
pub mod topology;

pub use audio::{
    save_audio_locked, AudioConfig, AudioDeviceSelector, AudioGroupId, AudioMicrophoneConfig,
    AudioMode, AudioNodeId, AudioPeerConfig, AudioProfile, AudioRole, DefaultDeviceRole, HexId,
    SystemCaptureSelector,
};
pub use cli::{CliPaths, Taken, PATH_FLAGS};
pub use error::{ConfigError, ErrorCode};
pub use first_run::{
    choose, discoverable_interfaces, ensure_config, heal_listen_address, lan_addresses,
    lan_interfaces, set_listen_address, Candidate, ListenHeal,
};
pub use hotkey::{Hotkey, HotkeyAction, HotkeyBindings, HotkeyError, Modifier};
pub use lock::{update_locked, FileLock};
pub use migrate::migrate_legacy_hotkeys;
pub use paths::{default_paths, Paths};
pub use save::{backup_path, save_atomic, save_atomic_with, SaveOptions};
pub use schema::{
    AppearanceConfig, Backend, BridgeDecision, BridgeEndpointConfig, BridgeRuleConfig,
    ClipboardConfig, ClipboardRoutingPolicy, ClipboardTransfer, Config, DiscoveryConfig,
    DisplayConfig, DisplayMapConfig, Edge, EndpointConfig, FileConfig, InputConfig, KeyboardMode,
    Language, LinkConfig, LogConfig, LogLevel, MapConfig, NetworkConfig, NodeConfig, PairingConfig,
    PeerConfig, PlatformConfig, PointerProfile, RepeatMode, SizeMode, TakeoverDetection,
    TimingConfig, TopologyConfig, UiConfig, WorkspaceConfig,
};
pub use topology::{node_id_from_hex, parse_node_ref, peer_reference};

/// The `[[topology.links]] … display` value that anchors a link at a node's whole desktop
/// instead of at one monitor (`Endpoint::is_auto`, `geometry::resolve_auto_links`).
///
/// One definition, re-exported from `geometry`, so the configuration, the wire and the
/// resolver cannot drift apart on the spelling.
pub const AUTO_DISPLAY: &str = geometry::AUTO_DISPLAY_ID;

/// The only accepted `config_version`.
///
/// `docs/03-architecture.md`: «Текущая схема — `config_version = 2` (см. раздел
/// «Доменная модель»); загрузка v1 запускает миграцию.» — the v1→v2 migration is
/// not implemented here, so a v1 file is rejected with a message saying so.
pub const SUPPORTED_CONFIG_VERSION: u32 = 2;

/// Hard membership cap, re-exported from the `protocol` crate so the number has
/// one definition: `N_max = 4`.
pub use protocol::N_MAX;

/// Serde default for the boolean fields the example enables.
pub(crate) fn truthy() -> bool {
    true
}
