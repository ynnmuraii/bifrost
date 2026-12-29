//! `bifrost doctor` — a read-only self-diagnosis of this node.
//!
//! The command exists because the failure modes a user reports («input does not cross»,
//! «nothing is found on the LAN», «core does not start») have a handful of causes that are
//! all *locally observable*: an unsupported session, a portal that is too old, a missing X11
//! extension, a directory nobody can write, a configuration that does not validate, a trust
//! store that lost its backup, a port another process holds. Doctor reads those facts and
//! prints them; it changes nothing.
//!
//! # Hard rules this module obeys
//!
//! * **No diagnosis in the input agent.** Every check here runs in `bifrost-core`, which is
//!   the process that is allowed to own sockets. The agent keeps owning none
//!   (`apps/bifrost-agent/tests/no_network.rs`, `apps/bifrost-agent/src/netguard.rs`), and
//!   this module adds nothing to `bifrost-agent`.
//! * **No socket is opened while a core is running.** The listeners use
//!   `SO_EXCLUSIVEADDRUSE` on Windows (`transport::manager::bind_listener`) and discovery
//!   holds `0.0.0.0:47902`, so a bind-and-drop probe against a live core is either refused
//!   or — on Linux with `SO_REUSEADDR` — a second socket that distorts the picture. Doctor
//!   asks the control channel first ([`core_running`]) and only probes ports when no core
//!   answered, and even then **without** `SO_REUSEADDR`, so the probe can never stand in
//!   for a real listener.
//! * **No directory is created.** `CliPaths::inspect` reads legacy profiles in place and
//!   only uses an existing trusted runtime fallback. Tray lookup is read-only as well.
//! * **Nothing secret reaches the output.** The report is a support artifact a user pastes
//!   into an issue: no key bytes, no DPAPI blob, no portal restore token, no SAS code, no
//!   keystroke, no clipboard content, no pointer coordinate, no window name, no peer
//!   `node_id`, no peer address and no filesystem path. Counts, modes and booleans only —
//!   [`Fact`] cannot even hold a string, so a check cannot put one into the JSON by
//!   accident, and [`tests::no_secret_shaped_value_can_reach_the_report`] is the test that
//!   keeps the human text honest too.
//! * **Audio is never probed.** `audio-backend`'s capability probe opens native devices and
//!   on Windows starts a capture thread (`crates/platform-audio-win/src/backend.rs`), so
//!   doctor reports the *configured* audio state and nothing else.
//! * **Tray readiness is reported as observed, not guessed.** `bifrost_desktop::tray_is_ready`
//!   reads a published marker; whether a `StatusNotifierWatcher` exists is only knowable
//!   inside the tray process (`apps/bifrost-tray/src/linux.rs`), so the report says so
//!   instead of pretending. Probing a missing marker never creates its directory, and a
//!   marker that refuses inspection is an `unknown`, not "no icon" — an unreadable fact is
//!   not a negative fact.
//!
//! # Output contract
//!
//! Human-readable RU/EN through `ui-text`, or `--json` with an explicit [`SCHEMA_VERSION`].
//! Exit codes: `0` when no check failed, [`EXIT_FAILED`] (`1`) when at least one did, `2`
//! for a usage error — the same `2` `run_core` already uses. `warn`, `skipped` and `unknown`
//! never fail the process: a machine that cannot answer a question is not a machine that is
//! broken.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use ui_text::{fill, text, Key, Lang};

/// The version of the `--json` document. A consumer that does not know this number must
/// refuse the report instead of guessing its shape.
pub const SCHEMA_VERSION: u32 = 1;

/// Exit code of a report with at least one failed check.
pub const EXIT_FAILED: u8 = 1;

/// How long doctor waits for the local control channel before deciding a core is not there.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);

/// The wall-clock instant the first release shipped, in Unix seconds (2024-01-01T00:00:00Z).
///
/// A system clock *before* this makes every timestamped record (logs, `paired_at`,
/// `revoked_at`, the diagnostic file name) meaningless, which is worth a `warn`.
const FIRST_RELEASE_UNIX_S: u64 = 1_704_067_200;

/// The outcome of one check.
///
/// The declaration order **is** the severity order, because [`Status::aggregate`] folds a
/// slice with `max`: `Pass < Skipped < Warn < Unknown < Fail`. A check that did not run
/// must never outrank one that ran and found something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The check ran and the fact it proves holds.
    Pass,
    /// The check did not run, and says why. Never a failure on its own.
    Skipped,
    /// The check ran and found something a human should look at; the node still works.
    Warn,
    /// The check could not decide (an unreadable file, an unreachable bus).
    Unknown,
    /// The check ran and the fact it proves does not hold.
    Fail,
}

impl Status {
    /// The most severe status of `statuses`; `Pass` for an empty slice.
    pub fn aggregate(statuses: impl IntoIterator<Item = Status>) -> Status {
        statuses.into_iter().max().unwrap_or(Status::Pass)
    }

    /// The catalogue key of the status word in the human report.
    pub const fn key(self) -> Key {
        match self {
            Status::Pass => Key::DoctorStatusPass,
            Status::Skipped => Key::DoctorStatusSkipped,
            Status::Warn => Key::DoctorStatusWarn,
            Status::Unknown => Key::DoctorStatusUnknown,
            Status::Fail => Key::DoctorStatusFail,
        }
    }
}

/// The report group a check belongs to; the human report prints them in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    /// What this binary is: version, protocol, signing key.
    Build,
    /// What the session is and which backend the decision picks.
    Session,
    /// Where the files are and whether they are usable.
    Paths,
    /// Whether a core runs and whether its ports are free.
    Core,
    /// Clock, configured audio and the tray icon.
    System,
}

impl Group {
    /// Every group, in report order.
    pub const ALL: [Group; 5] = [
        Group::Build,
        Group::Session,
        Group::Paths,
        Group::Core,
        Group::System,
    ];

    /// The catalogue key of the group heading.
    pub const fn key(self) -> Key {
        match self {
            Group::Build => Key::DoctorGroupBuild,
            Group::Session => Key::DoctorGroupSession,
            Group::Paths => Key::DoctorGroupPaths,
            Group::Core => Key::DoctorGroupCore,
            Group::System => Key::DoctorGroupSystem,
        }
    }
}

/// One machine-readable fact of a [`Check`].
///
/// Deliberately closed: a `Fact` cannot hold a string, so no check can put a path, a name,
/// a key or a token into the JSON document by accident. Counts and booleans are all a
/// support report needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Fact {
    /// A count, a mode or a port.
    Number(u64),
    /// A yes/no fact.
    Boolean(bool),
}

impl From<u64> for Fact {
    fn from(value: u64) -> Self {
        Fact::Number(value)
    }
}

impl From<bool> for Fact {
    fn from(value: bool) -> Self {
        Fact::Boolean(value)
    }
}

/// One reported fact.
///
/// `id` is the stable contract; `title` and `detail` are localized text, already rendered,
/// and `detail` is the only place a value appears. `data` is the machine-readable half of the
/// same fact for `--json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Stable identifier, e.g. `session.backend`.
    pub id: &'static str,
    /// Report group.
    pub group: Group,
    /// Outcome.
    pub status: Status,
    /// Localized name of the check.
    pub title: String,
    /// Localized, publishable explanation.
    pub detail: String,
    /// Machine-readable facts of the same check.
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub data: BTreeMap<&'static str, Fact>,
}

/// The whole report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// [`SCHEMA_VERSION`] of this document.
    pub schema_version: u32,
    /// The version of the binary that produced it.
    pub app_version: &'static str,
    /// Unix milliseconds when the report was produced.
    pub generated_at_unix_ms: u64,
    /// `ru` or `en`.
    pub language: &'static str,
    /// Every check, in group order.
    pub checks: Vec<Check>,
}

impl Report {
    /// The number of checks with `status`.
    pub fn count(&self, status: Status) -> usize {
        self.checks
            .iter()
            .filter(|check| check.status == status)
            .count()
    }

    /// The most severe status of the report.
    pub fn status(&self) -> Status {
        Status::aggregate(self.checks.iter().map(|check| check.status))
    }

    /// The process exit code: `0` when nothing failed, [`EXIT_FAILED`] otherwise.
    pub fn exit_code(&self) -> u8 {
        if self.status() == Status::Fail {
            EXIT_FAILED
        } else {
            0
        }
    }

    /// The JSON document.
    pub fn to_json(&self) -> String {
        // Every field is plain data, so this cannot fail; a report that did not serialize
        // would be a programming error, and saying so beats printing an empty document.
        serde_json::to_string_pretty(self).unwrap_or_else(|error| {
            format!("{{\"schema_version\":{SCHEMA_VERSION},\"error\":\"{error}\"}}")
        })
    }

    /// The human report: one line per check, grouped.
    pub fn to_text(&self, lang: Lang) -> String {
        let mut out = String::new();
        out.push_str(text(lang, Key::DoctorTitle));
        out.push('\n');
        out.push_str(&format!(
            "bifrost {} · schema {} · {} ms\n",
            self.app_version, self.schema_version, self.generated_at_unix_ms
        ));
        for group in Group::ALL {
            let mut rows = self
                .checks
                .iter()
                .filter(|check| check.group == group)
                .peekable();
            if rows.peek().is_none() {
                continue;
            }
            out.push('\n');
            out.push_str(text(lang, group.key()));
            out.push('\n');
            for check in rows {
                out.push_str(&format!(
                    "  [{}] {} — {}\n",
                    text(lang, check.status.key()),
                    check.title,
                    check.detail
                ));
            }
        }
        out.push('\n');
        out.push_str(&fill(
            lang,
            Key::DoctorSummary,
            &[
                &self.checks.len(),
                &self.count(Status::Pass),
                &self.count(Status::Warn),
                &self.count(Status::Fail),
                &self.count(Status::Skipped),
                &self.count(Status::Unknown),
            ],
        ));
        out.push('\n');
        out
    }

    /// Everything the report publishes: both human languages and the JSON document.
    ///
    /// The redaction guard reads the report through here, so a check that printed a secret
    /// into one language and not the other would still be caught.
    #[cfg(test)]
    pub fn published(&self) -> Vec<String> {
        vec![
            self.to_text(Lang::Ru),
            self.to_text(Lang::En),
            self.to_json(),
        ]
    }

    /// Whether any published form contains `needle`.
    #[cfg(test)]
    pub fn leaks(&self, needle: &str) -> bool {
        self.published().iter().any(|form| form.contains(needle))
    }
}

/// A check under construction: the builder keeps `id`, `group` and `title` out of every call
/// site, so a check cannot be reported without them.
struct Builder {
    id: &'static str,
    group: Group,
    title: Key,
}

impl Builder {
    const fn new(id: &'static str, group: Group, title: Key) -> Self {
        Builder { id, group, title }
    }

    fn done(
        &self,
        lang: Lang,
        status: Status,
        detail: String,
        data: impl IntoIterator<Item = (&'static str, Fact)>,
    ) -> Check {
        Check {
            id: self.id,
            group: self.group,
            status,
            title: text(lang, self.title).to_owned(),
            detail,
            data: data.into_iter().collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// The environment the checks read. Every field is injected, so the whole
// catalogue can be exercised without a display, a session bus or a filesystem.
// ---------------------------------------------------------------------------

/// What the session probe observed, already reduced to publishable facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFacts {
    /// The decision succeeded: the session kind and the backend name.
    pub decided: Option<(String, String)>,
    /// Why the decision refused, when it did.
    pub refusal: Option<String>,
    /// `(XTEST, XInput2, RANDR)`, when an X server was reachable.
    pub x11: Option<(bool, bool, bool)>,
    /// `[InputCapture, RemoteDesktop, Clipboard, GlobalShortcuts]` and the implementation
    /// token, when the session bus answered.
    pub portals: Option<([u32; 4], Option<String>)>,
    /// The capability names the session advertises.
    pub advertised: Vec<&'static str>,
    /// The capability names the session does not have.
    pub unavailable: Vec<&'static str>,
    /// The detected session kind (`x11`, `wayland`, `windows`), when decided.
    pub kind: Option<String>,
}

/// What one directory looks like, without its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirMetadata {
    /// The path exists but is not a directory.
    pub is_directory: bool,
    /// The owner can write (`mode & 0o200`; on Windows the ACL mirror already ran beside it).
    pub owner_writable: bool,
    /// Group or other has any access (Linux mode bits; the ACL mirror on Windows).
    pub wider_than_owner: bool,
    /// The permission bits, for the detail line.
    pub mode: u32,
}

/// The state of one directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirState {
    /// The resolver produced no directory at all: the runtime directory on Windows, or a
    /// chain that gave nothing on Unix.
    Unresolved,
    /// The path does not exist.
    Missing,
    /// The path exists.
    Present(DirMetadata),
    /// The path exists but could not be inspected.
    Unreadable(String),
}

/// One directory as the filesystem reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirFacts {
    /// Stable, unique check id. Five directories share the `paths.directory` *shape*, so the
    /// id carries which one it is: a consumer that keyed on a shared id would silently
    /// collapse five facts into one.
    pub id: &'static str,
    /// The directory's role in the report (a catalogue key, never a path).
    pub role: Key,
    /// What was found.
    pub state: DirState,
}

/// What one file looks like, without its path or content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMetadata {
    /// The path exists but is not a regular file.
    pub is_regular: bool,
    /// The file is reachable beyond its owner.
    pub wider_than_owner: bool,
    /// Size in bytes. Content is never read.
    pub size: u64,
}

/// The state of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileState {
    /// The path does not exist.
    Missing,
    /// The path exists.
    Present(FileMetadata),
    /// The path exists but could not be inspected.
    Unreadable(String),
}

/// One file as the filesystem reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFacts {
    /// What was found.
    pub state: FileState,
}

/// What the trust store load found.
///
/// `Corrupt` deliberately carries no reason: `TrustStore::from_toml` names the offending
/// record's fingerprint in its message, and a fingerprint is a node id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustFacts {
    /// No `trust.toml` at all.
    Missing,
    /// The primary file parsed.
    Loaded {
        /// Records, active or revoked.
        total: usize,
        /// Records that may open a session.
        active: usize,
    },
    /// The primary file did not parse and the backup was used.
    Recovered {
        /// Records, active or revoked.
        total: usize,
        /// Records that may open a session.
        active: usize,
    },
    /// Both the file and its backup are unreadable.
    Corrupt,
}

/// Why a configuration document is unusable, classified so the report can localize it.
///
/// The *values* of a parse or validation error are never carried: a TOML parse error quotes
/// the offending line, and that line may hold a display name or an address. The classified
/// shape (which key, what was allowed) is what a support report needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigFault {
    /// Not TOML, an unknown key, or a wrong type.
    Parse,
    /// The file could not be read.
    Io(String),
    /// `config_version` is absent.
    MissingVersion,
    /// `config_version` is not the supported one.
    UnsupportedVersion(String),
    /// A documented validation rule failed: the key and what was allowed.
    Invalid {
        /// Dotted key path.
        key: String,
        /// What was allowed.
        expected: String,
    },
    /// Another writer holds the lock.
    Locked,
    /// Anything else.
    Other,
}

/// What reading `config.toml` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigFacts {
    /// No file.
    Missing,
    /// The document parsed and validated.
    Valid {
        /// `config_version` of the document.
        config_version: u32,
        /// A `.bak` exists beside it.
        backup_present: bool,
        /// The primary did not parse and the backup was used.
        recovered: bool,
        /// Whether the clipboard channel is enabled; without it there is no second listener.
        clipboard_enabled: bool,
        /// Whether discovery receives beacons; without it there is no UDP listener.
        discovery_enabled: bool,
        /// The configured input port.
        port_input: u16,
        /// The configured clipboard port.
        port_clipboard: u16,
        /// Whether audio is enabled.
        audio_enabled: bool,
        /// The configured audio role, as written in the document.
        audio_role: &'static str,
        /// The configured audio media port.
        audio_media_port: u16,
    },
    /// The document is there and unusable; the reason is already classified.
    Invalid(ConfigFault),
}

/// Why the control channel could not answer.
///
/// A closed set on purpose. The natural shape would be `Unknown(String)` carrying the OS
/// error or the reply, and both are unsafe: a control reply is a `status` line, which names
/// node ids and peer display names, and an endpoint error names a socket path in the user's
/// runtime directory. A closed set makes "a reply reached the report" unrepresentable rather
/// than merely unlikely, which is the only way a support artifact stays publishable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreUncertainty {
    /// No runtime directory resolved, so there is no endpoint to ask.
    NoRuntimeDirectory,
    /// The endpoint could not be built for this user.
    NoEndpoint,
    /// The local runtime could not be started.
    NoRuntime,
    /// The control channel accepted the connection and answered something other than `pong`.
    UnexpectedReply,
    /// The control channel accepted the connection and did not answer in time.
    Timeout,
}

impl CoreUncertainty {
    /// The catalogue key of the reason, for the report's detail line.
    pub const fn key(self) -> Key {
        match self {
            CoreUncertainty::NoRuntimeDirectory => Key::DoctorCoreNoRuntimeDirectory,
            CoreUncertainty::NoEndpoint => Key::DoctorCoreNoEndpoint,
            CoreUncertainty::NoRuntime => Key::DoctorCoreNoRuntime,
            CoreUncertainty::UnexpectedReply => Key::DoctorCoreUnexpectedReply,
            CoreUncertainty::Timeout => Key::DoctorCoreTimeout,
        }
    }
}

/// What the control channel said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreFacts {
    /// A core answered.
    Running,
    /// Nothing is listening.
    NotRunning,
    /// The endpoint exists but could not be polled; the reason is one of a closed set.
    Unknown(CoreUncertainty),
}

/// What a bind-and-drop probe of one port found. The number is part of the fact, so a
/// check can never report a port other than the one that was probed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeFacts {
    /// The port could be bound; carries the number that was probed.
    Free(u16),
    /// The port is taken; carries the number and the publishable OS error.
    Busy {
        /// The port that was probed.
        port: u16,
        /// The OS error text.
        reason: String,
    },
    /// The probe could not run.
    Unavailable(String),
}

/// What the clock sources say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockFacts {
    /// The host monotonic clock reads.
    pub monotonic: bool,
    /// Wall-clock seconds since the Unix epoch.
    pub wall_unix_s: u64,
}

/// Everything the checks read. A caller builds it from the real machine ([`collect`]); a
/// test builds it by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Environment {
    /// The version of this binary.
    pub app_version: &'static str,
    /// Session probe facts.
    pub session: SessionFacts,
    /// The directories, in report order.
    pub directories: Vec<DirFacts>,
    /// The identity key file.
    pub identity: FileFacts,
    /// The portal restore-token file.
    pub portal_restore: FileFacts,
    /// The trust store.
    pub trust: TrustFacts,
    /// The configuration.
    pub config: ConfigFacts,
    /// The control channel.
    pub core: CoreFacts,
    /// The TCP probe of the configured input port, when it ran.
    pub input_port: Option<ProbeFacts>,
    /// The TCP probe of the configured clipboard port, when it ran.
    pub clipboard_port: Option<ProbeFacts>,
    /// The UDP probe of the discovery port, when it ran.
    pub discovery_port: Option<ProbeFacts>,
    /// The clock.
    pub clock: ClockFacts,
    /// The release signing key's SPKI DER length, or why it is unusable.
    pub release_key: Result<usize, String>,
    /// The tray marker: `Some(true)` when a tray of this user has its icon on screen,
    /// `Some(false)` when the marker says there is none, `None` when the marker could not be
    /// read — because the instance directory is absent (and doctor must not create it) or
    /// because the marker itself refused inspection. An unreadable marker is not evidence
    /// of a missing icon.
    pub tray: Option<bool>,
}

// ---------------------------------------------------------------------------
// The checks. Each one is a pure function of the facts above.
// ---------------------------------------------------------------------------

/// Runs every check against `environment`.
#[must_use]
pub fn checks(lang: Lang, environment: &Environment) -> Vec<Check> {
    let mut out = Vec::new();
    out.extend(build_checks(lang, environment));
    out.extend(session_checks(lang, environment));
    out.extend(paths_checks(lang, environment));
    out.extend(core_checks(lang, environment));
    out.extend(system_checks(lang, environment));
    out
}

fn build_checks(lang: Lang, environment: &Environment) -> Vec<Check> {
    let limits = protocol::limits::PROTOCOL_MAJOR;
    let minor = protocol::limits::PROTOCOL_MINOR;
    let version = Builder::new("build.version", Group::Build, Key::DoctorBuildVersion).done(
        lang,
        Status::Pass,
        fill(
            lang,
            Key::DoctorBuildVersionDetail,
            &[
                &environment.app_version,
                &limits,
                &minor,
                &protocol::limits::N_MAX,
                &protocol::limits::MAX_FRAME_INPUT_CONTROL,
                &protocol::limits::MAX_FRAME_CLIPBOARD,
                &protocol::limits::MAX_FRAME_IPC,
                &protocol::limits::MAX_FRAME_PAIRING,
            ],
        ),
        [
            ("protocol_major", Fact::Number(u64::from(limits))),
            ("protocol_minor", Fact::Number(u64::from(minor))),
            ("n_max", Fact::Number(u64::from(protocol::limits::N_MAX))),
        ],
    );

    let key = Builder::new("build.release_key", Group::Build, Key::DoctorReleaseKey);
    let key = match &environment.release_key {
        Ok(bytes) => key.done(
            lang,
            Status::Pass,
            fill(lang, Key::DoctorReleaseKeyOk, &[bytes]),
            [("spki_bytes", Fact::Number(*bytes as u64))],
        ),
        Err(reason) => key.done(
            lang,
            Status::Fail,
            fill(lang, Key::DoctorReleaseKeyBad, &[&reason.as_str()]),
            [],
        ),
    };
    vec![version, key]
}

fn session_checks(lang: Lang, environment: &Environment) -> Vec<Check> {
    let session = &environment.session;
    let mut out = Vec::new();

    let session_backend =
        Builder::new("session.backend", Group::Session, Key::DoctorSessionBackend);
    out.push(match (&session.decided, &session.refusal) {
        (Some((kind, backend)), _) => session_backend.done(
            lang,
            Status::Pass,
            fill(
                lang,
                Key::DoctorSessionBackendOk,
                &[&kind.as_str(), &backend.as_str()],
            ),
            [("decided", Fact::Boolean(true))],
        ),
        (None, Some(reason)) => session_backend.done(
            lang,
            Status::Fail,
            fill(
                lang,
                Key::DoctorSessionBackendUnsupported,
                &[&reason.as_str()],
            ),
            [("decided", Fact::Boolean(false))],
        ),
        // A snapshot that decided nothing and refused nothing cannot be reported as a fact:
        // the probe never ran.
        (None, None) => session_backend.done(
            lang,
            Status::Unknown,
            text(lang, Key::DoctorNotApplicable).to_owned(),
            [("decided", Fact::Boolean(false))],
        ),
    });

    let x11 = Builder::new("session.x11", Group::Session, Key::DoctorSessionX11);
    out.push(match (session.kind.as_deref(), session.x11) {
        (Some("x11"), Some((xtest, xi2, randr))) => {
            let missing = x11_missing(xtest, xi2, randr);
            if missing.is_empty() {
                x11.done(
                    lang,
                    Status::Pass,
                    text(lang, Key::DoctorSessionX11Ok).to_owned(),
                    [
                        ("xtest", Fact::Boolean(true)),
                        ("xinput2", Fact::Boolean(true)),
                        ("randr", Fact::Boolean(true)),
                    ],
                )
            } else {
                x11.done(
                    lang,
                    Status::Fail,
                    fill(
                        lang,
                        Key::DoctorSessionX11Missing,
                        &[&missing.join(", ").as_str()],
                    ),
                    [
                        ("xtest", Fact::Boolean(xtest)),
                        ("xinput2", Fact::Boolean(xi2)),
                        ("randr", Fact::Boolean(randr)),
                    ],
                )
            }
        }
        (Some("x11"), None) => x11.done(
            lang,
            Status::Unknown,
            text(lang, Key::DoctorSessionX11Skipped).to_owned(),
            [],
        ),
        _ => x11.done(
            lang,
            Status::Skipped,
            text(lang, Key::DoctorSessionX11NotNeeded).to_owned(),
            [],
        ),
    });

    let portals = Builder::new("session.portals", Group::Session, Key::DoctorSessionPortals);
    out.push(match (session.kind.as_deref(), &session.portals) {
        (Some("wayland"), Some((versions, implementation))) => portals.done(
            lang,
            if versions[1] >= platform_probe::MIN_REMOTE_DESKTOP_VERSION {
                Status::Pass
            } else {
                Status::Fail
            },
            fill(
                lang,
                Key::DoctorSessionPortalsDetail,
                &[
                    &versions[0],
                    &versions[1],
                    &versions[2],
                    &versions[3],
                    &implementation.as_deref().unwrap_or("unknown"),
                ],
            ),
            [
                ("input_capture", Fact::Number(u64::from(versions[0]))),
                ("remote_desktop", Fact::Number(u64::from(versions[1]))),
                ("clipboard", Fact::Number(u64::from(versions[2]))),
                ("global_shortcuts", Fact::Number(u64::from(versions[3]))),
                ("bus_reachable", Fact::Boolean(true)),
            ],
        ),
        (Some("wayland"), None) => portals.done(
            lang,
            Status::Unknown,
            text(lang, Key::DoctorSessionPortalsSkipped).to_owned(),
            [("bus_reachable", Fact::Boolean(false))],
        ),
        _ => portals.done(
            lang,
            Status::Skipped,
            text(lang, Key::DoctorSessionPortalsNotNeeded).to_owned(),
            [],
        ),
    });

    let capabilities = Builder::new(
        "session.capabilities",
        Group::Session,
        Key::DoctorSessionCapabilities,
    );
    out.push(if session.decided.is_none() {
        capabilities.done(
            lang,
            Status::Skipped,
            text(lang, Key::DoctorSkipSessionUnsupported).to_owned(),
            [],
        )
    } else {
        let wayland = session.kind.as_deref() == Some("wayland");
        capabilities.done(
            lang,
            if wayland { Status::Warn } else { Status::Pass },
            fill(
                lang,
                if wayland {
                    Key::DoctorWaylandCapabilities
                } else {
                    Key::DoctorSessionCapabilitiesDetail
                },
                &[
                    &or_none(session.advertised.join(", ")),
                    &or_none(session.unavailable.join(", ")),
                ],
            ),
            [
                ("advertised", Fact::Number(session.advertised.len() as u64)),
                (
                    "unavailable",
                    Fact::Number(session.unavailable.len() as u64),
                ),
            ],
        )
    });
    out
}

fn paths_checks(lang: Lang, environment: &Environment) -> Vec<Check> {
    let mut out: Vec<Check> = environment
        .directories
        .iter()
        .map(|directory| directory_check(lang, directory))
        .collect();
    out.push(file_check(
        lang,
        "paths.identity_key",
        Key::DoctorIdentityKey,
        &environment.identity,
        Key::DoctorIdentityKeyOk,
        Key::DoctorIdentityKeyMissing,
        Key::DoctorIdentityKeyInsecure,
    ));
    out.push(file_check(
        lang,
        "paths.portal_restore",
        Key::DoctorPortalRestore,
        &environment.portal_restore,
        Key::DoctorPortalRestoreOk,
        Key::DoctorPortalRestoreMissing,
        Key::DoctorPortalRestoreInsecure,
    ));
    out.push(trust_check(lang, environment.trust));
    out.push(config_check(lang, &environment.config));
    out
}

fn directory_check(lang: Lang, directory: &DirFacts) -> Check {
    let builder = Builder::new(directory.id, Group::Paths, directory.role);
    let role = text(lang, directory.role);
    match &directory.state {
        DirState::Unresolved => builder.done(
            lang,
            Status::Warn,
            text(lang, Key::DoctorRuntimeMissing).to_owned(),
            [("resolved", Fact::Boolean(false))],
        ),
        DirState::Missing => builder.done(
            lang,
            Status::Warn,
            fill(lang, Key::DoctorDirMissing, &[&role]),
            [("present", Fact::Boolean(false))],
        ),
        DirState::Unreadable(error) => builder.done(
            lang,
            Status::Unknown,
            fill(lang, Key::DoctorUnreadable, &[&role, &error.as_str()]),
            [],
        ),
        DirState::Present(metadata) if !metadata.is_directory => builder.done(
            lang,
            Status::Fail,
            fill(lang, Key::DoctorDirNotADirectory, &[&role]),
            [],
        ),
        DirState::Present(metadata) if !metadata.owner_writable => builder.done(
            lang,
            Status::Fail,
            fill(
                lang,
                Key::DoctorDirNotWritable,
                &[&role, &format_mode(metadata.mode)],
            ),
            [("mode", Fact::Number(u64::from(metadata.mode)))],
        ),
        DirState::Present(metadata) if metadata.wider_than_owner => builder.done(
            lang,
            Status::Warn,
            fill(
                lang,
                Key::DoctorDirWiderThanOwner,
                &[&role, &format_mode(metadata.mode)],
            ),
            [("mode", Fact::Number(u64::from(metadata.mode)))],
        ),
        DirState::Present(metadata) => builder.done(
            lang,
            Status::Pass,
            fill(lang, Key::DoctorDirPresentOwnerOnly, &[&role]),
            [("mode", Fact::Number(u64::from(metadata.mode)))],
        ),
    }
}

fn file_check(
    lang: Lang,
    id: &'static str,
    title: Key,
    file: &FileFacts,
    ok: Key,
    missing: Key,
    insecure: Key,
) -> Check {
    let builder = Builder::new(id, Group::Paths, title);
    match &file.state {
        FileState::Missing => builder.done(
            lang,
            Status::Skipped,
            text(lang, missing).to_owned(),
            [("present", Fact::Boolean(false))],
        ),
        FileState::Unreadable(error) => builder.done(
            lang,
            Status::Unknown,
            fill(
                lang,
                Key::DoctorUnreadable,
                &[&text(lang, title), &error.as_str()],
            ),
            [],
        ),
        FileState::Present(metadata) if !metadata.is_regular => builder.done(
            lang,
            Status::Fail,
            text(lang, Key::DoctorNotARegularFile).to_owned(),
            [],
        ),
        FileState::Present(metadata) if metadata.wider_than_owner => builder.done(
            lang,
            Status::Fail,
            text(lang, insecure).to_owned(),
            [("owner_only", Fact::Boolean(false))],
        ),
        FileState::Present(metadata) => builder.done(
            lang,
            Status::Pass,
            fill(lang, ok, &[&metadata.size]),
            [
                ("owner_only", Fact::Boolean(true)),
                ("size_bytes", Fact::Number(metadata.size)),
            ],
        ),
    }
}

fn trust_check(lang: Lang, trust: TrustFacts) -> Check {
    let builder = Builder::new("paths.trust_store", Group::Paths, Key::DoctorTrustStore);
    let counts = |total: usize, active: usize| {
        [
            ("records", Fact::Number(total as u64)),
            ("active", Fact::Number(active as u64)),
            ("revoked", Fact::Number(total.saturating_sub(active) as u64)),
        ]
    };
    match trust {
        TrustFacts::Missing => builder.done(
            lang,
            Status::Skipped,
            text(lang, Key::DoctorTrustStoreMissing).to_owned(),
            counts(0, 0),
        ),
        TrustFacts::Loaded { total, active } => builder.done(
            lang,
            Status::Pass,
            fill(
                lang,
                Key::DoctorTrustStoreOk,
                &[&total, &active, &total.saturating_sub(active)],
            ),
            counts(total, active),
        ),
        TrustFacts::Recovered { total, active } => builder.done(
            lang,
            Status::Warn,
            fill(
                lang,
                Key::DoctorTrustStoreRecovered,
                &[&total, &active, &total.saturating_sub(active)],
            ),
            counts(total, active)
                .into_iter()
                .chain([("recovered_from_backup", Fact::Boolean(true))]),
        ),
        TrustFacts::Corrupt => builder.done(
            lang,
            Status::Fail,
            text(lang, Key::DoctorTrustStoreCorrupt).to_owned(),
            [("recovered_from_backup", Fact::Boolean(false))],
        ),
    }
}

fn config_check(lang: Lang, config: &ConfigFacts) -> Check {
    let builder = Builder::new("paths.config", Group::Paths, Key::DoctorConfig);
    match config {
        ConfigFacts::Missing => builder.done(
            lang,
            Status::Warn,
            text(lang, Key::DoctorConfigMissing).to_owned(),
            [("present", Fact::Boolean(false))],
        ),
        ConfigFacts::Valid {
            config_version,
            backup_present,
            recovered,
            ..
        } => {
            let backup = text(
                lang,
                if *backup_present {
                    Key::DoctorYes
                } else {
                    Key::DoctorNo
                },
            );
            let mut detail = fill(lang, Key::DoctorConfigOk, &[config_version, &backup]);
            if *recovered {
                detail.push_str(" — ");
                detail.push_str(text(lang, Key::DoctorConfigRecovered));
            }
            builder.done(
                lang,
                if *recovered {
                    Status::Warn
                } else {
                    Status::Pass
                },
                detail,
                [
                    ("config_version", Fact::Number(u64::from(*config_version))),
                    ("backup_present", Fact::Boolean(*backup_present)),
                    ("recovered_from_backup", Fact::Boolean(*recovered)),
                ],
            )
        }
        ConfigFacts::Invalid(fault) => builder.done(
            lang,
            Status::Fail,
            fill(
                lang,
                Key::DoctorConfigInvalid,
                &[&config_fault_text(lang, fault).as_str()],
            ),
            [],
        ),
    }
}

fn config_fault_text(lang: Lang, fault: &ConfigFault) -> String {
    match fault {
        ConfigFault::Parse => text(lang, Key::DoctorConfigErrorParse).to_owned(),
        ConfigFault::Io(reason) => fill(lang, Key::DoctorConfigErrorIo, &[&reason.as_str()]),
        ConfigFault::MissingVersion => text(lang, Key::DoctorConfigErrorMissingVersion).to_owned(),
        ConfigFault::UnsupportedVersion(found) => fill(
            lang,
            Key::DoctorConfigErrorUnsupportedVersion,
            &[&found.as_str()],
        ),
        ConfigFault::Invalid { key, expected } => fill(
            lang,
            Key::DoctorConfigErrorInvalid,
            &[&key.as_str(), &expected.as_str()],
        ),
        ConfigFault::Locked => text(lang, Key::DoctorConfigErrorLocked).to_owned(),
        ConfigFault::Other => text(lang, Key::DoctorConfigErrorOther).to_owned(),
    }
}

fn core_checks(lang: Lang, environment: &Environment) -> Vec<Check> {
    let mut out = Vec::new();
    let running = Builder::new("core.running", Group::Core, Key::DoctorCoreRunning);
    let blocked_by_core = match &environment.core {
        CoreFacts::Running => {
            out.push(running.done(
                lang,
                Status::Pass,
                text(lang, Key::DoctorCoreRunningYes).to_owned(),
                [("running", Fact::Boolean(true))],
            ));
            Some(Key::DoctorSkipCoreRunning)
        }
        CoreFacts::NotRunning => {
            out.push(running.done(
                lang,
                Status::Pass,
                text(lang, Key::DoctorCoreRunningNo).to_owned(),
                [("running", Fact::Boolean(false))],
            ));
            None
        }
        CoreFacts::Unknown(reason) => {
            // A control channel that exists but does not answer must not be reported as
            // "no core": that would authorise the port probe against a live listener.
            out.push(running.done(
                lang,
                Status::Unknown,
                fill(
                    lang,
                    Key::DoctorCoreRunningUnknown,
                    &[&text(lang, reason.key())],
                ),
                [],
            ));
            Some(reason.key())
        }
    };

    let ports = Builder::new("core.ports", Group::Core, Key::DoctorPorts);
    out.push(match &environment.config {
        ConfigFacts::Valid {
            port_input,
            port_clipboard,
            ..
        } => {
            let data = [
                ("port_input", Fact::Number(u64::from(*port_input))),
                ("port_clipboard", Fact::Number(u64::from(*port_clipboard))),
            ];
            if port_input == port_clipboard {
                ports.done(
                    lang,
                    Status::Fail,
                    fill(lang, Key::DoctorPortsCollide, &[port_input]),
                    data,
                )
            } else {
                ports.done(
                    lang,
                    Status::Pass,
                    fill(
                        lang,
                        Key::DoctorPortsOk,
                        &[
                            port_input,
                            port_clipboard,
                            &protocol::limits::PORT_INPUT_CONTROL,
                            &protocol::limits::PORT_CLIPBOARD,
                        ],
                    ),
                    data,
                )
            }
        }
        _ => ports.done(
            lang,
            Status::Skipped,
            fill(
                lang,
                Key::DoctorSkippedBecause,
                &[&text(lang, Key::DoctorSkipNoConfig)],
            ),
            [],
        ),
    });

    let (clipboard_off, discovery_off) = match &environment.config {
        ConfigFacts::Valid {
            clipboard_enabled,
            discovery_enabled,
            ..
        } => (
            (!clipboard_enabled).then_some(Key::DoctorSkipClipboardOff),
            (!discovery_enabled).then_some(Key::DoctorSkipDiscoveryOff),
        ),
        // A missing value does not mean the user switched off the feature.
        _ => (None, None),
    };
    out.push(port_check(
        lang,
        "core.input_listener",
        [
            Key::DoctorInputListener,
            Key::DoctorInputListenerOk,
            Key::DoctorInputListenerBusy,
        ],
        environment.input_port.as_ref(),
        &environment.config,
        blocked_by_core,
    ));
    out.push(port_check(
        lang,
        "core.clipboard_listener",
        [
            Key::DoctorClipboardListener,
            Key::DoctorClipboardListenerOk,
            Key::DoctorClipboardListenerBusy,
        ],
        environment.clipboard_port.as_ref(),
        &environment.config,
        blocked_by_core.or(clipboard_off),
    ));
    out.push(port_check(
        lang,
        "core.discovery",
        [
            Key::DoctorDiscovery,
            Key::DoctorDiscoveryOk,
            Key::DoctorDiscoveryBusy,
        ],
        environment.discovery_port.as_ref(),
        &environment.config,
        blocked_by_core.or(discovery_off),
    ));
    out
}

/// One port, one check: why it was not probed, or what the probe found.
fn port_check(
    lang: Lang,
    id: &'static str,
    [title, ok, busy]: [Key; 3],
    probe: Option<&ProbeFacts>,
    config: &ConfigFacts,
    skipped: Option<Key>,
) -> Check {
    let builder = Builder::new(id, Group::Core, title);
    if let Some(reason) = skipped {
        return builder.done(
            lang,
            Status::Skipped,
            fill(lang, Key::DoctorSkippedBecause, &[&text(lang, reason)]),
            [("probed", Fact::Boolean(false))],
        );
    }
    match probe {
        Some(ProbeFacts::Free(port)) => builder.done(
            lang,
            Status::Pass,
            fill(lang, ok, &[port]),
            [
                ("probed", Fact::Boolean(true)),
                ("port", Fact::Number(u64::from(*port))),
            ],
        ),
        Some(ProbeFacts::Busy { port, reason }) => builder.done(
            lang,
            Status::Fail,
            fill(lang, busy, &[port, &reason.as_str()]),
            [
                ("probed", Fact::Boolean(true)),
                ("port", Fact::Number(u64::from(*port))),
            ],
        ),
        Some(ProbeFacts::Unavailable(reason)) => builder.done(
            lang,
            Status::Unknown,
            fill(lang, Key::DoctorSkippedBecause, &[&reason.as_str()]),
            [("probed", Fact::Boolean(false))],
        ),
        // No core and no probe result: the probe never ran. A configuration that *was*
        // read but collides its two ports is already a `core.ports` failure; saying «could
        // not be read» here would contradict the `paths.config` check that passed.
        None => match config {
            ConfigFacts::Valid {
                port_input,
                port_clipboard,
                ..
            } if port_input == port_clipboard => builder.done(
                lang,
                Status::Skipped,
                fill(lang, Key::DoctorPortsCollide, &[port_input]),
                [("probed", Fact::Boolean(false))],
            ),
            _ => builder.done(
                lang,
                Status::Skipped,
                fill(
                    lang,
                    Key::DoctorSkippedBecause,
                    &[&text(lang, Key::DoctorSkipNoConfig)],
                ),
                [("probed", Fact::Boolean(false))],
            ),
        },
    }
}

/// Whether the configuration was read, valid or recovered. A configuration that was
/// missing or unusable did not say anything about the clipboard or the discovery channel,
/// so no check may quote a reason that depends on their values.
fn system_checks(lang: Lang, environment: &Environment) -> Vec<Check> {
    let mut out = Vec::new();

    let clock = Builder::new("system.clock", Group::System, Key::DoctorClock);
    let wall = environment.clock.wall_unix_s;
    out.push(if !environment.clock.monotonic {
        clock.done(
            lang,
            Status::Fail,
            text(lang, Key::DoctorClockNoMonotonic).to_owned(),
            [("monotonic", Fact::Boolean(false))],
        )
    } else if wall < FIRST_RELEASE_UNIX_S {
        clock.done(
            lang,
            Status::Warn,
            fill(lang, Key::DoctorClockWallBeforeRelease, &[&wall]),
            [
                ("monotonic", Fact::Boolean(true)),
                ("wall_unix_s", Fact::Number(wall)),
            ],
        )
    } else {
        clock.done(
            lang,
            Status::Pass,
            fill(lang, Key::DoctorClockOk, &[&wall]),
            [
                ("monotonic", Fact::Boolean(true)),
                ("wall_unix_s", Fact::Number(wall)),
            ],
        )
    });

    let audio = Builder::new("system.audio", Group::System, Key::DoctorAudio);
    out.push(match &environment.config {
        ConfigFacts::Valid {
            audio_enabled,
            audio_role,
            audio_media_port,
            ..
        } => audio.done(
            lang,
            Status::Pass,
            fill(
                lang,
                Key::DoctorAudioDetail,
                &[
                    &text(
                        lang,
                        if *audio_enabled {
                            Key::DoctorYes
                        } else {
                            Key::DoctorNo
                        },
                    ),
                    audio_role,
                    audio_media_port,
                ],
            ),
            [("enabled", Fact::Boolean(*audio_enabled))],
        ),
        _ => audio.done(
            lang,
            Status::Skipped,
            fill(
                lang,
                Key::DoctorSkippedBecause,
                &[&text(lang, Key::DoctorSkipNoConfig)],
            ),
            [],
        ),
    });

    let tray = Builder::new("system.tray", Group::System, Key::DoctorTray);
    out.push(match environment.tray {
        Some(true) => tray.done(
            lang,
            Status::Pass,
            text(lang, Key::DoctorTrayReady).to_owned(),
            [("icon_on_screen", Fact::Boolean(true))],
        ),
        Some(false) => tray.done(
            lang,
            Status::Warn,
            text(lang, Key::DoctorTrayNotReady).to_owned(),
            [("icon_on_screen", Fact::Boolean(false))],
        ),
        None => tray.done(
            lang,
            Status::Unknown,
            text(lang, Key::DoctorTrayUnprobed).to_owned(),
            [],
        ),
    });
    out
}

fn x11_missing(xtest: bool, xi2: bool, randr: bool) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if !xtest {
        missing.push("XTEST");
    }
    if !xi2 {
        missing.push("XInput2");
    }
    if !randr {
        missing.push("RANDR");
    }
    missing
}

fn or_none(value: String) -> String {
    if value.is_empty() {
        "-".to_owned()
    } else {
        value
    }
}

fn format_mode(mode: u32) -> String {
    format!("{mode:04o}")
}

// ---------------------------------------------------------------------------
// The real machine.
// ---------------------------------------------------------------------------

/// How doctor was asked to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Print the JSON document instead of the human report.
    pub json: bool,
    /// The language of the human report.
    pub lang: Lang,
}

/// Parses `doctor`'s own arguments.
///
/// `--json` and `--lang ru|en` only; anything else is a usage error, because a flag doctor
/// silently ignored would make a report look like it answered a question it did not.
pub fn parse_options(rest: &[String]) -> Result<Options, String> {
    let mut options = Options {
        json: false,
        lang: Lang::from_system(),
    };
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                options.json = true;
                index += 1;
            }
            "--lang" => {
                let value = rest
                    .get(index + 1)
                    .ok_or_else(|| "--lang needs ru or en".to_owned())?;
                options.lang = match value.trim().to_ascii_lowercase().as_str() {
                    "ru" => Lang::Ru,
                    "en" => Lang::En,
                    other => return Err(format!("--lang takes ru or en, not {other:?}")),
                };
                index += 2;
            }
            other => return Err(format!("unknown doctor option {other:?}")),
        }
    }
    Ok(options)
}

/// Gathers the facts, prints the report and returns the exit code.
///
/// Printing goes to stdout; the caller maps the code to the process exit.
pub fn report(paths: &config::Paths, options: Options) -> u8 {
    let environment = collect(paths);
    let report = Report {
        schema_version: SCHEMA_VERSION,
        app_version: protocol::app_version(),
        generated_at_unix_ms: now_unix_ms(),
        language: options.lang.code(),
        checks: checks(options.lang, &environment),
    };
    if options.json {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.to_text(options.lang));
    }
    report.exit_code()
}

/// Reads the facts of the real machine.
///
/// Nothing here creates a path, opens a network socket before [`core_running`] has answered,
/// or reads a file's content beyond `config.toml` and the packaged signing key.
pub fn collect(paths: &config::Paths) -> Environment {
    let (config, backend, address) = config_facts(paths);
    let session = session_facts(backend);
    let core = core_running(paths);
    // Probe only configured, enabled listeners when the control endpoint is absent.
    // The concrete IP stays here; it must never be serialized into the report. The UDP
    // discovery probe is independent of the TCP pair: a collision between the two TCP
    // ports says nothing about the discovery socket.
    let (input_port, clipboard_port, discovery_port) = match (&config, address, core) {
        (
            ConfigFacts::Valid {
                port_input,
                port_clipboard,
                clipboard_enabled,
                discovery_enabled,
                ..
            },
            Some(ip),
            CoreFacts::NotRunning,
        ) => {
            let distinct = port_input != port_clipboard;
            (
                distinct.then(|| probe_tcp(ip, *port_input)),
                (distinct && *clipboard_enabled).then(|| probe_tcp(ip, *port_clipboard)),
                discovery_enabled.then(|| probe_udp(protocol::limits::PORT_CLIPBOARD)),
            )
        }
        _ => (None, None, None),
    };
    Environment {
        app_version: protocol::app_version(),
        session,
        directories: directory_facts(paths),
        identity: file_facts(&paths.identity_file()),
        portal_restore: file_facts(&paths.portal_restore_file()),
        trust: trust_facts(paths),
        config,
        core,
        input_port,
        clipboard_port,
        discovery_port,
        clock: ClockFacts {
            monotonic: ipc::clock::host_monotonic_us().is_some(),
            wall_unix_s: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_secs())
                .unwrap_or(0),
        },
        release_key: release_key_facts(),
        // A marker that cannot be read (an unsafe instance directory, an unreadable file)
        // must not be reported as "no icon": that is an unknown, and `tray_is_ready`
        // returns `Ok(false)` only for a marker it actually read.
        tray: bifrost_desktop::tray_is_ready().ok(),
    }
}

/// Asks the local control channel whether a core is running.
///
/// This is the question that decides whether a port may be probed at all, so it uses the
/// same endpoint, the same one-line protocol and the same timeout shape as `status` — a
/// doctor that invented its own probe would answer a different question. The reply itself is
/// never echoed: only `pong` or "not pong" is decided.
pub fn core_running(paths: &config::Paths) -> CoreFacts {
    // On Unix `private_root` refuses when the documented chain produced nothing; that is an
    // unknown answer, not "no core", because it says nothing about whether one is running.
    let root = match crate::private_root(paths) {
        Ok(root) => root,
        Err(_) => return CoreFacts::Unknown(CoreUncertainty::NoRuntimeDirectory),
    };
    let endpoint = match crate::ctl::endpoint(root) {
        Ok(endpoint) => endpoint,
        Err(_) => return CoreFacts::Unknown(CoreUncertainty::NoEndpoint),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return CoreFacts::Unknown(CoreUncertainty::NoRuntime),
    };
    match runtime.block_on(async {
        tokio::time::timeout(CONTROL_TIMEOUT, crate::ctl::request(&endpoint, "ping")).await
    }) {
        // Nobody is listening: the endpoint is missing or refused the connection.
        Ok(Err(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            CoreFacts::NotRunning
        }
        Ok(Err(_)) => CoreFacts::Unknown(CoreUncertainty::UnexpectedReply),
        Ok(Ok(reply)) if reply.trim() == "OK pong" => CoreFacts::Running,
        // The reply is matched and dropped: it is a `status`-shaped line that names node ids
        // and display names, so it never becomes part of a check's detail.
        Ok(Ok(_)) => CoreFacts::Unknown(CoreUncertainty::UnexpectedReply),
        Err(_) => CoreFacts::Unknown(CoreUncertainty::Timeout),
    }
}

/// Bind the configured IP without listening or enabling address reuse. On
/// Windows a wildcard bind can succeed alongside a busy specific address.
fn probe_tcp(ip: std::net::IpAddr, port: u16) -> ProbeFacts {
    let address = std::net::SocketAddr::new(ip, port);
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    );
    probe_result(socket.and_then(|socket| socket.bind(&address.into())), port)
}

fn probe_udp(port: u16) -> ProbeFacts {
    probe_result(
        std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).map(drop),
        port,
    )
}

fn probe_result(result: std::io::Result<()>, port: u16) -> ProbeFacts {
    match result {
        Ok(()) => ProbeFacts::Free(port),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => ProbeFacts::Busy {
            port,
            reason: error.to_string(),
        },
        Err(error) => ProbeFacts::Unavailable(error.to_string()),
    }
}

fn session_facts(requested: platform_probe::BackendOverride) -> SessionFacts {
    #[cfg(target_os = "linux")]
    let snapshot = platform_probe::read_snapshot();
    #[cfg(not(target_os = "linux"))]
    let snapshot = platform_probe::EnvSnapshot::new(platform_probe::HostOs::Windows);

    session_from_snapshot(snapshot, requested)
}

fn session_from_snapshot(
    mut snapshot: platform_probe::EnvSnapshot,
    requested: platform_probe::BackendOverride,
) -> SessionFacts {
    // Refusal messages can quote these values. Doctor publishes only their presence.
    for value in [&mut snapshot.wayland_display, &mut snapshot.display]
        .into_iter()
        .flatten()
    {
        value.clear();
        value.push_str("<set>");
    }
    if let Some(kind) = &mut snapshot.xdg_session_type {
        if !matches!(
            kind.to_ascii_lowercase().as_str(),
            "wayland" | "x11" | "tty"
        ) {
            *kind = "unknown".into();
        }
    }
    let x11 = snapshot
        .x11
        .map(|extensions| (extensions.xtest, extensions.xi2, extensions.randr));
    let portals = snapshot.portals_queried.then(|| {
        (
            [
                snapshot.portals.input_capture,
                snapshot.portals.remote_desktop,
                snapshot.portals.clipboard,
                snapshot.portals.global_shortcuts,
            ],
            snapshot.impl_portal_backend.clone(),
        )
    });

    match platform_probe::decide(&snapshot, requested) {
        Ok(session) => {
            let mut capabilities = session.capabilities;
            capabilities.capture = session.supports_outgoing_input();
            let mut unavailable = capabilities.unavailable();
            if !capabilities.capture {
                unavailable.push("CAPTURE");
            }
            SessionFacts {
                decided: Some((
                    session.session_kind.as_str().to_owned(),
                    session.backend.name().to_owned(),
                )),
                refusal: None,
                x11,
                portals,
                advertised: capabilities.advertised(),
                unavailable,
                kind: Some(session.session_kind.as_str().to_owned()),
            }
        }
        Err(unsupported) => SessionFacts {
            decided: None,
            refusal: Some(unsupported.reason),
            x11,
            portals,
            advertised: Vec::new(),
            unavailable: Vec::new(),
            kind: if snapshot.wayland_display.is_some() {
                Some("wayland".into())
            } else if snapshot.display.is_some() {
                Some("x11".into())
            } else {
                None
            },
        },
    }
}

fn directory_facts(paths: &config::Paths) -> Vec<DirFacts> {
    let mut out = vec![
        directory_fact("paths.dir_config", Key::DoctorDirConfig, paths.config_dir()),
        directory_fact("paths.dir_data", Key::DoctorDirData, paths.data_dir()),
        directory_fact("paths.dir_state", Key::DoctorDirState, paths.state_dir()),
        directory_fact("paths.dir_logs", Key::DoctorDirLogs, &paths.logs_dir()),
    ];
    out.push(match paths.runtime_dir() {
        Some(runtime) => directory_fact("paths.dir_runtime", Key::DoctorDirRuntime, runtime),
        None => DirFacts {
            id: "paths.dir_runtime",
            role: Key::DoctorDirRuntime,
            state: DirState::Unresolved,
        },
    });
    out
}

fn directory_fact(id: &'static str, role: Key, path: &Path) -> DirFacts {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => DirFacts {
            id,
            role,
            state: DirState::Present(DirMetadata {
                is_directory: metadata.is_dir(),
                owner_writable: owner_writable(path, &metadata),
                wider_than_owner: identity::atomic::is_wider_than_owner(path).unwrap_or(false),
                mode: mode_of(&metadata),
            }),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => DirFacts {
            id,
            role,
            state: DirState::Missing,
        },
        Err(error) => DirFacts {
            id,
            role,
            state: DirState::Unreadable(error.to_string()),
        },
    }
}

fn file_facts(path: &Path) -> FileFacts {
    let state = match std::fs::symlink_metadata(path) {
        Ok(metadata) => FileState::Present(FileMetadata {
            is_regular: metadata.is_file(),
            wider_than_owner: identity::atomic::is_wider_than_owner(path).unwrap_or(false),
            size: metadata.len(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileState::Missing,
        Err(error) => FileState::Unreadable(error.to_string()),
    };
    FileFacts { state }
}

fn owner_writable(path: &Path, metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o200 != 0
    }
    #[cfg(not(unix))]
    {
        // Windows has no mode bits: the ACL work owns this question, and the owner-only
        // check of `identity::atomic::is_wider_than_owner` already ran beside it.
        let _ = (path, metadata);
        true
    }
}

fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

fn trust_facts(paths: &config::Paths) -> TrustFacts {
    match identity::TrustStore::load(&paths.trust_file()) {
        Ok(identity::atomic::LoadResult::Missing) => TrustFacts::Missing,
        Ok(identity::atomic::LoadResult::Loaded(store)) => TrustFacts::Loaded {
            total: store.len(),
            active: store.active().count(),
        },
        Ok(identity::atomic::LoadResult::Recovered { value, .. }) => TrustFacts::Recovered {
            total: value.len(),
            active: value.active().count(),
        },
        // The reason is dropped on purpose: `TrustStore::from_toml` names the offending
        // record's fingerprint, and a fingerprint is a node id.
        Ok(identity::atomic::LoadResult::Corrupt { .. }) | Err(_) => TrustFacts::Corrupt,
    }
}

fn config_facts(
    paths: &config::Paths,
) -> (
    ConfigFacts,
    platform_probe::BackendOverride,
    Option<std::net::IpAddr>,
) {
    use platform_probe::BackendOverride;
    let path = paths.config_file();
    let backup_present = paths.config_backup_file().exists();
    let (document, recovered) = match config::Config::load_with_recovery(&path) {
        Ok(value) => value,
        Err(config::ConfigError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound && !backup_present =>
        {
            return (ConfigFacts::Missing, BackendOverride::Auto, None);
        }
        Err(error) => {
            return (
                ConfigFacts::Invalid(classify(&error)),
                BackendOverride::Auto,
                None,
            )
        }
    };
    let requested = match document.platform.backend {
        config::Backend::X11 => BackendOverride::X11,
        config::Backend::Wayland => BackendOverride::Wayland,
        config::Backend::Auto => BackendOverride::Auto,
    };
    (
        ConfigFacts::Valid {
            config_version: document.config_version,
            backup_present,
            recovered,
            clipboard_enabled: document.clipboard.enabled,
            discovery_enabled: document.discovery.enabled,
            port_input: document.network.port_input,
            port_clipboard: document.network.port_clipboard,
            audio_enabled: document.audio.enabled,
            audio_role: audio_role_name(document.audio.role),
            audio_media_port: document.audio.media_port,
        },
        requested,
        document.network.listen_address.parse().ok(),
    )
}

/// The configured audio role, as the document writes it.
fn audio_role_name(role: config::AudioRole) -> &'static str {
    match role {
        config::AudioRole::Off => "off",
        config::AudioRole::Source => "source",
        config::AudioRole::Listener => "listener",
    }
}

/// Turns a [`config::ConfigError`] into the publishable fault the report localizes.
fn classify(error: &config::ConfigError) -> ConfigFault {
    match error {
        config::ConfigError::Parse { .. } => ConfigFault::Parse,
        config::ConfigError::Io { source, .. } => ConfigFault::Io(source.to_string()),
        config::ConfigError::MissingVersion => ConfigFault::MissingVersion,
        config::ConfigError::UnsupportedVersion { found } => ConfigFault::UnsupportedVersion(
            found
                .parse::<u64>()
                .map_or_else(|_| "?".into(), |n| n.to_string()),
        ),
        config::ConfigError::Invalid { key, expected, .. } => ConfigFault::Invalid {
            key: (*key).to_owned(),
            expected: expected.clone(),
        },
        config::ConfigError::Locked { .. } => ConfigFault::Locked,
        config::ConfigError::Serialize { .. } | config::ConfigError::Paths { .. } => {
            ConfigFault::Other
        }
    }
}

/// The packaged release signing key, as an Ed25519 SPKI.
///
/// Doctor checks the *file*, not a release: fetching a manifest would be a network call, and
/// the invariant that matters offline is that the key an update will be verified against is
/// the one `packaging/` ships. That the binary pins the same bytes is `bifrost-gui`'s own
/// test (`updater::tests::embedded_release_key_matches_packaged_spki`); doctor does not
/// duplicate the constant, because `bifrost-core` must not depend on the window.
fn release_key_facts() -> Result<usize, String> {
    let pem = include_str!("../../../packaging/release-signing-public-key.pem");
    let der = pem_der(pem).ok_or_else(|| "the packaged key is not PEM base64".to_owned())?;
    // Ed25519 SubjectPublicKeyInfo is a fixed 12-byte header plus the 32-byte key.
    const ED25519_SPKI_PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    if der.len() != ED25519_SPKI_PREFIX.len() + 32 || der[..12] != ED25519_SPKI_PREFIX {
        return Err(format!(
            "the packaged key is not a {}-byte Ed25519 SPKI ({} bytes)",
            ED25519_SPKI_PREFIX.len() + 32,
            der.len()
        ));
    }
    Ok(der.len())
}

/// Decodes a PEM body to DER. Only the body is read; the armour is not parsed further.
fn pem_der(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .flat_map(str::chars)
        .filter(|character| !character.is_whitespace())
        .collect();
    base64_decode(&body)
}

/// A minimal standard-alphabet base64 decoder, so the key check adds no dependency.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut accumulator: u32 = 0;
    let mut bits = 0u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        accumulator = (accumulator << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((accumulator >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Environment {
        Environment {
            app_version: "0.0.0-test",
            session: SessionFacts {
                decided: Some(("x11".to_owned(), "platform-x11".to_owned())),
                refusal: None,
                x11: Some((true, true, true)),
                portals: None,
                advertised: vec!["CAPTURE", "INJECT"],
                unavailable: vec!["TEXT_CLIPBOARD"],
                kind: Some("x11".to_owned()),
            },
            directories: vec![DirFacts {
                id: "paths.dir_config",
                role: Key::DoctorDirConfig,
                state: DirState::Present(DirMetadata {
                    is_directory: true,
                    owner_writable: true,
                    wider_than_owner: false,
                    mode: 0o700,
                }),
            }],
            identity: FileFacts {
                state: FileState::Present(FileMetadata {
                    is_regular: true,
                    wider_than_owner: false,
                    size: 48,
                }),
            },
            portal_restore: FileFacts {
                state: FileState::Missing,
            },
            trust: TrustFacts::Loaded {
                total: 2,
                active: 1,
            },
            config: ConfigFacts::Valid {
                config_version: 2,
                backup_present: true,
                recovered: false,
                clipboard_enabled: true,
                discovery_enabled: true,
                port_input: 47901,
                port_clipboard: 47902,
                audio_enabled: false,
                audio_role: "off",
                audio_media_port: 47903,
            },
            core: CoreFacts::NotRunning,
            input_port: Some(ProbeFacts::Free(47901)),
            clipboard_port: Some(ProbeFacts::Free(47902)),
            discovery_port: Some(ProbeFacts::Free(protocol::limits::PORT_CLIPBOARD)),
            clock: ClockFacts {
                monotonic: true,
                wall_unix_s: 1_800_000_000,
            },
            release_key: Ok(44),
            tray: Some(false),
        }
    }

    fn build(environment: &Environment) -> Report {
        Report {
            schema_version: SCHEMA_VERSION,
            app_version: "0.0.0-test",
            generated_at_unix_ms: 0,
            language: "en",
            checks: checks(Lang::En, environment),
        }
    }

    fn check<'a>(report: &'a [Check], id: &str) -> &'a Check {
        report
            .iter()
            .find(|check| check.id == id)
            .unwrap_or_else(|| panic!("{id} is missing from the report"))
    }

    #[test]
    fn the_most_severe_status_wins_and_only_a_failure_fails_the_process() {
        assert_eq!(Status::aggregate([]), Status::Pass);
        // A check that did not run must never outrank one that ran and found something.
        assert_eq!(
            Status::aggregate([Status::Pass, Status::Warn, Status::Skipped]),
            Status::Warn
        );
        assert_eq!(
            Status::aggregate([Status::Pass, Status::Unknown]),
            Status::Unknown
        );
        assert_eq!(
            Status::aggregate([Status::Warn, Status::Unknown, Status::Skipped]),
            Status::Unknown
        );
        assert_eq!(
            Status::aggregate([Status::Unknown, Status::Fail]),
            Status::Fail
        );

        let mut environment = facts();
        let report = build(&environment);
        assert_eq!(report.status(), Status::Warn, "the tray icon is not ready");
        assert_eq!(report.exit_code(), 0, "a warning must not fail the run");

        environment.session.refusal = Some("no graphical session".to_owned());
        environment.session.decided = None;
        environment.session.kind = None;
        let failed = build(&environment);
        assert_eq!(failed.status(), Status::Fail);
        assert_eq!(failed.exit_code(), EXIT_FAILED);
    }

    #[test]
    fn a_running_core_forbids_every_port_probe() {
        let mut environment = facts();
        environment.core = CoreFacts::Running;
        // The facts a probe would have produced are present and *must be ignored*: the check
        // has to report the skip, not a stale "free".
        environment.input_port = Some(ProbeFacts::Free(47901));
        environment.clipboard_port = Some(ProbeFacts::Free(47902));
        environment.discovery_port = Some(ProbeFacts::Free(protocol::limits::PORT_CLIPBOARD));
        let report = checks(Lang::En, &environment);
        for id in [
            "core.input_listener",
            "core.clipboard_listener",
            "core.discovery",
        ] {
            let check = check(&report, id);
            assert_eq!(check.status, Status::Skipped, "{id}");
            assert!(
                check.detail.contains("forbidden"),
                "{id} must say why it did not probe: {}",
                check.detail
            );
            assert_eq!(
                check.data.get("probed"),
                Some(&Fact::Boolean(false)),
                "{id}"
            );
        }
        // The same holds for a control channel that exists but did not answer: treating that
        // as "no core" would authorise a probe against a live listener.
        let mut unknown = environment.clone();
        unknown.core = CoreFacts::Unknown(CoreUncertainty::Timeout);
        let report = checks(Lang::En, &unknown);
        assert_eq!(check(&report, "core.running").status, Status::Unknown);
        for id in [
            "core.input_listener",
            "core.clipboard_listener",
            "core.discovery",
        ] {
            let skipped = check(&report, id);
            assert_eq!(skipped.status, Status::Skipped, "{id}");
            assert!(skipped
                .detail
                .contains(text(Lang::En, Key::DoctorCoreTimeout)));
        }
    }

    #[test]
    fn a_busy_port_fails_and_names_the_port() {
        let mut environment = facts();
        environment.input_port = Some(ProbeFacts::Busy {
            port: 47901,
            reason: "Address already in use".to_owned(),
        });
        let report = checks(Lang::En, &environment);
        let busy = check(&report, "core.input_listener");
        assert_eq!(busy.status, Status::Fail);
        assert!(busy.detail.contains("47901"), "{}", busy.detail);
        assert!(busy.detail.contains("Address already in use"));
    }

    /// A probe that never ran must not name a port, and an unreadable configuration must
    /// not be quoted as «the channel is off»: both would tell the user a fact nobody
    /// observed. Previously the skipped checks printed the documented defaults 47901/47902
    /// and the «off in the configuration» reason for a configuration that was never read.
    #[test]
    fn missing_configuration_is_not_a_choice_to_disable_sharing() {
        let mut environment = facts();
        environment.config = ConfigFacts::Missing;
        environment.input_port = None;
        environment.clipboard_port = None;
        environment.discovery_port = None;
        for lang in [Lang::En, Lang::Ru] {
            let report = checks(lang, &environment);
            for id in [
                "core.input_listener",
                "core.clipboard_listener",
                "core.discovery",
            ] {
                let check = check(&report, id);
                assert_eq!(check.status, Status::Skipped);
                assert!(
                    check.detail.contains(text(lang, Key::DoctorSkipNoConfig)),
                    "{id}: {}",
                    check.detail
                );
                assert!(!check.data.contains_key("port"));
            }
        }
    }

    #[test]
    fn a_colliding_port_pair_blocks_only_the_tcp_probes() {
        let mut environment = facts();
        environment.config = ConfigFacts::Valid {
            config_version: 2,
            backup_present: true,
            recovered: false,
            clipboard_enabled: true,
            discovery_enabled: true,
            port_input: 47901,
            port_clipboard: 47901,
            audio_enabled: false,
            audio_role: "off",
            audio_media_port: 47903,
        };
        // `collect` would not have probed a colliding pair, and the UDP probe is
        // independent of it: only the discovery socket has a fact.
        environment.input_port = None;
        environment.clipboard_port = None;
        let report = checks(Lang::En, &environment);
        assert_eq!(check(&report, "core.ports").status, Status::Fail);
        for id in ["core.input_listener", "core.clipboard_listener"] {
            let listener = check(&report, id);
            assert_eq!(listener.status, Status::Skipped);
            assert_eq!(listener.detail, check(&report, "core.ports").detail);
        }
        assert_eq!(check(&report, "core.discovery").status, Status::Pass);
    }

    #[test]
    fn a_missing_x11_extension_fails_and_names_what_is_missing() {
        let mut environment = facts();
        environment.session.x11 = Some((true, false, true));
        let report = checks(Lang::En, &environment);
        let x11 = check(&report, "session.x11");
        assert_eq!(x11.status, Status::Fail);
        assert!(x11.detail.contains("XInput2"), "{}", x11.detail);
        assert!(!x11.detail.contains("XTEST"), "{}", x11.detail);
        assert_eq!(x11.data.get("xinput2"), Some(&Fact::Boolean(false)));
    }

    #[test]
    fn a_directory_that_is_not_a_directory_or_not_writable_fails() {
        let mut environment = facts();
        environment.directories = vec![
            DirFacts {
                id: "paths.dir_config",
                role: Key::DoctorDirConfig,
                state: DirState::Present(DirMetadata {
                    is_directory: false,
                    owner_writable: true,
                    wider_than_owner: false,
                    mode: 0o600,
                }),
            },
            DirFacts {
                id: "paths.dir_data",
                role: Key::DoctorDirData,
                state: DirState::Present(DirMetadata {
                    is_directory: true,
                    owner_writable: false,
                    wider_than_owner: false,
                    mode: 0o500,
                }),
            },
            DirFacts {
                id: "paths.dir_state",
                role: Key::DoctorDirState,
                state: DirState::Present(DirMetadata {
                    is_directory: true,
                    owner_writable: true,
                    wider_than_owner: true,
                    mode: 0o755,
                }),
            },
            DirFacts {
                id: "paths.dir_logs",
                role: Key::DoctorDirLogs,
                state: DirState::Missing,
            },
            DirFacts {
                id: "paths.dir_runtime",
                role: Key::DoctorDirRuntime,
                state: DirState::Unreadable("permission denied".to_owned()),
            },
        ];
        let report = checks(Lang::En, &environment);
        assert_eq!(check(&report, "paths.dir_config").status, Status::Fail);
        assert_eq!(check(&report, "paths.dir_data").status, Status::Fail);
        // Wider than owner is a warning, not a failure: the node still runs, and refusing to
        // start over a directory is not this product's rule.
        assert_eq!(check(&report, "paths.dir_state").status, Status::Warn);
        assert_eq!(check(&report, "paths.dir_logs").status, Status::Warn);
        // A path that could not be inspected is unknown, never "missing".
        assert_eq!(check(&report, "paths.dir_runtime").status, Status::Unknown);
    }

    /// Five directories share one check shape, so each needs an id of its own: a consumer
    /// that keyed on a shared id would collapse five facts into one and lose four of them.
    #[test]
    fn every_check_id_is_unique() {
        let environment = facts();
        let mut environment = environment;
        environment.directories = vec![
            DirFacts {
                id: "paths.dir_config",
                role: Key::DoctorDirConfig,
                state: DirState::Missing,
            },
            DirFacts {
                id: "paths.dir_data",
                role: Key::DoctorDirData,
                state: DirState::Missing,
            },
            DirFacts {
                id: "paths.dir_state",
                role: Key::DoctorDirState,
                state: DirState::Missing,
            },
            DirFacts {
                id: "paths.dir_logs",
                role: Key::DoctorDirLogs,
                state: DirState::Missing,
            },
            DirFacts {
                id: "paths.dir_runtime",
                role: Key::DoctorDirRuntime,
                state: DirState::Unresolved,
            },
        ];
        let report = checks(Lang::En, &environment);
        let mut ids: Vec<&str> = report.iter().map(|check| check.id).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), before, "two checks share an id: {ids:?}");
        // …and the directory checks really are five, not one collapsed row.
        assert_eq!(
            report
                .iter()
                .filter(|check| check.id.starts_with("paths.dir_"))
                .count(),
            5
        );
    }

    #[test]
    fn a_damaged_trust_store_and_a_recovered_backup_are_told_apart() {
        let mut environment = facts();
        environment.trust = TrustFacts::Recovered {
            total: 2,
            active: 1,
        };
        let report = checks(Lang::En, &environment);
        let recovered = check(&report, "paths.trust_store");
        assert_eq!(recovered.status, Status::Warn);
        assert_eq!(recovered.data.get("revoked"), Some(&Fact::Number(1)));

        environment.trust = TrustFacts::Corrupt;
        let report = checks(Lang::En, &environment);
        assert_eq!(check(&report, "paths.trust_store").status, Status::Fail);

        environment.trust = TrustFacts::Missing;
        let report = checks(Lang::En, &environment);
        // A node that has never paired is not broken.
        assert_eq!(check(&report, "paths.trust_store").status, Status::Skipped);
    }

    #[test]
    fn wayland_reports_versions_without_promising_outgoing_input_or_a_grant() {
        use platform_probe::{BackendOverride, EnvSnapshot, HostOs, PortalVersions};
        for (desktop, capture, shortcuts) in [("GNOME", 1, 0), ("KDE", 2, 2), ("Sway", 0, 0)] {
            let mut environment = facts();
            let snapshot = EnvSnapshot::from_vars(
                HostOs::Linux,
                [
                    ("XDG_SESSION_TYPE", "wayland"),
                    ("WAYLAND_DISPLAY", "/private/wayland-socket"),
                    ("XDG_CURRENT_DESKTOP", desktop),
                ],
            )
            .with_portals(
                PortalVersions {
                    input_capture: capture,
                    remote_desktop: 2,
                    clipboard: 1,
                    global_shortcuts: shortcuts,
                },
                None,
            );
            environment.session = session_from_snapshot(snapshot.clone(), BackendOverride::Auto);
            assert!(!environment.session.advertised.contains(&"CAPTURE"));
            assert!(environment.session.advertised.contains(&"INJECT"));
            assert!(environment.session.unavailable.contains(&"CAPTURE"));
            let report = checks(Lang::En, &environment);
            assert_eq!(check(&report, "session.capabilities").status, Status::Warn);
            let mut missing = snapshot;
            missing.portals.remote_desktop = 1;
            environment.session = session_from_snapshot(missing, BackendOverride::Auto);
            let report = checks(Lang::En, &environment);
            assert_eq!(check(&report, "session.portals").status, Status::Fail);
            assert_eq!(
                check(&report, "session.portals").data["remote_desktop"],
                Fact::Number(1)
            );
        }
    }

    #[test]
    fn a_recovered_configuration_warns_and_an_invalid_one_fails() {
        let mut environment = facts();
        environment.config = ConfigFacts::Valid {
            config_version: 2,
            backup_present: true,
            recovered: true,
            clipboard_enabled: true,
            discovery_enabled: true,
            port_input: 47901,
            port_clipboard: 47902,
            audio_enabled: false,
            audio_role: "off",
            audio_media_port: 47903,
        };
        let report = checks(Lang::En, &environment);
        assert_eq!(check(&report, "paths.config").status, Status::Warn);

        environment.config = ConfigFacts::Invalid(ConfigFault::Invalid {
            key: "network.max_members".to_owned(),
            expected: "1..=4".to_owned(),
        });
        let report = checks(Lang::En, &environment);
        let invalid = check(&report, "paths.config");
        assert_eq!(invalid.status, Status::Fail);
        assert!(invalid.detail.contains("network.max_members"));
    }

    /// A tray marker that could not be read is an unknown, never «no icon»: the previous
    /// code flattened an unreadable marker into `Some(false)`, which turned an unsafe or
    /// unreadable instance directory into a warning that named the wrong cause.
    #[test]
    fn a_clock_before_the_first_release_warns_and_a_missing_monotonic_clock_fails() {
        let mut environment = facts();
        environment.clock = ClockFacts {
            monotonic: true,
            wall_unix_s: 1,
        };
        let report = checks(Lang::En, &environment);
        assert_eq!(check(&report, "system.clock").status, Status::Warn);

        environment.clock = ClockFacts {
            monotonic: false,
            wall_unix_s: 1_800_000_000,
        };
        let report = checks(Lang::En, &environment);
        assert_eq!(check(&report, "system.clock").status, Status::Fail);
    }

    #[test]
    fn an_unusable_release_key_fails() {
        let mut environment = facts();
        environment.release_key = Err("not an Ed25519 SPKI".to_owned());
        let report = checks(Lang::En, &environment);
        assert_eq!(check(&report, "build.release_key").status, Status::Fail);
    }

    #[test]
    fn the_json_document_carries_the_schema_version_and_every_check() {
        let environment = facts();
        let report = build(&environment);
        let value: serde_json::Value =
            serde_json::from_str(&report.to_json()).expect("the report is JSON");
        assert_eq!(value["schema_version"], SCHEMA_VERSION);
        assert_eq!(value["app_version"], "0.0.0-test");
        assert_eq!(value["language"], "en");
        let checks = value["checks"].as_array().expect("an array of checks");
        assert_eq!(checks.len(), report.checks.len());
        for entry in checks {
            assert!(entry["id"].is_string(), "{entry}");
            assert!(
                matches!(
                    entry["status"].as_str(),
                    Some("pass" | "warn" | "fail" | "skipped" | "unknown")
                ),
                "{entry}"
            );
            assert!(entry["group"].is_string(), "{entry}");
            assert!(entry["detail"].is_string(), "{entry}");
        }
        // The machine-readable half of a fact is a number or a boolean, never a string.
        for entry in checks {
            if let Some(data) = entry.get("data").and_then(serde_json::Value::as_object) {
                for (key, value) in data {
                    assert!(value.is_number() || value.is_boolean(), "{key} is {value}");
                }
            }
        }
    }

    /// The report is a support artifact: nothing in it may carry the shape of a secret.
    ///
    /// This is not a "the string is present" test. It builds the report from an environment
    /// that *contains* the sensitive facts — a private key file, a trust store with records,
    /// a configuration — and asserts that none of the values a user would have to redact
    /// reaches any published form. A future check that printed one of them fails here.
    #[test]
    fn no_secret_shaped_value_can_reach_the_report() {
        let environment = facts();
        let report = build(&environment);
        for secret in [
            // A private key, a DPAPI blob and a restore token must never appear, not even as
            // a path: the path names the user's profile.
            "identity.key",
            "identity.dpapi",
            "portal-restore.toml",
            "trust.toml",
            "config.toml",
            // A node id, a SAS-shaped number and an address are identities and locations.
            "3cf688e9bdd35236e2a585a8e6f376f90480c7b3328a37263729f751da7a177a",
            "482913",
            "192.168.1.10",
            "/home/",
            "C:\\Users",
        ] {
            assert!(
                !report.leaks(secret),
                "{secret:?} reached a published form of the report"
            );
        }
        // The facts the report *does* carry are the counts, not the records.
        let value: serde_json::Value =
            serde_json::from_str(&report.to_json()).expect("the report is JSON");
        let trust = value["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|entry| entry["id"] == "paths.trust_store")
            .expect("the trust check");
        assert_eq!(trust["data"]["records"], 2);
        assert_eq!(trust["data"]["active"], 1);
        assert_eq!(trust["data"]["revoked"], 1);
    }

    /// A corrupt trust store and an unknown control reply must not become an echo channel.
    ///
    /// `TrustStore::from_toml` names the offending record's fingerprint, and a fingerprint is
    /// a node id; a control reply may be a whole `status` line, which names node ids and peer
    /// display names. Both are classified into a fixed reason instead of being carried.
    #[test]
    fn a_corrupt_store_and_an_unknown_reply_are_classified_not_echoed() {
        let mut environment = facts();
        environment.trust = TrustFacts::Corrupt;
        environment.core = CoreFacts::Unknown(CoreUncertainty::UnexpectedReply);
        let report = build(&environment);
        assert!(
            !report.leaks("3cf688e9bdd35236e2a585a8e6f376f90480c7b3328a37263729f751da7a177a"),
            "a control reply reached the report"
        );
        assert_eq!(
            check(&report.checks, "paths.trust_store").status,
            Status::Fail
        );
    }

    #[test]
    fn the_base64_decoder_round_trips_the_packaged_key() {
        let der = pem_der(include_str!(
            "../../../packaging/release-signing-public-key.pem"
        ))
        .expect("the packaged key decodes");
        assert_eq!(der.len(), 44, "an Ed25519 SPKI is 44 bytes");
        assert_eq!(
            release_key_facts().expect("the packaged key is an Ed25519 SPKI"),
            44
        );
        assert!(base64_decode("!!!!").is_none());
        assert_eq!(base64_decode("QUJD").expect("ABC"), b"ABC");
    }

    #[test]
    fn doctor_options_reject_what_they_do_not_understand() {
        assert_eq!(
            parse_options(&["--json".to_owned()]).expect("json"),
            Options {
                json: true,
                lang: Lang::from_system()
            }
        );
        assert_eq!(
            parse_options(&["--lang".to_owned(), "ru".to_owned()])
                .expect("ru")
                .lang,
            Lang::Ru
        );
        assert!(parse_options(&["--lang".to_owned()]).is_err());
        assert!(parse_options(&["--lang".to_owned(), "de".to_owned()]).is_err());
        assert!(parse_options(&["--nope".to_owned()]).is_err());
    }
}
