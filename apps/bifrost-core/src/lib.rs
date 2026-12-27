//! `bifrost-core` — the process that owns TLS, the protocol, the router, the focus and
//! ownership FSMs, the link manager and agent supervision.
//!
//! This is a library: the executable is `apps/bifrost`, which hands every
//! command-line role other than `gui` and `agent` to [`run_core`].
//!
//! # CLI
//!
//! ```text
//! bifrost [--root DIR] [--config-dir DIR] [--data-dir DIR] [--state-dir DIR]
//!               [--runtime-dir DIR] <command>
//!
//!          run      [--dev-capture-injected] [--dry-inject] [--dry-displays] [--dry-input-events N]
//!                   [--listen IP] [--port-input N] [--port-clipboard N]
//!   peers    [--revoke NODE_ID]
//!   status
//!   quit
//!   switch   <peer id|display name> | [--to local|<peer id|display name>]
//!   clipboard-history
//!   clipboard-send <history id> <peer id|display name>
//! ```
//!
//! `pair` and `peers` work offline against the configuration directory; `status`, `quit`
//! and `switch` talk to a running core over the local control channel
//! ([`ctl`]). `run` is the daemon: it spawns and supervises the agent (the same executable
//! started as `bifrost agent …`), and it is the only role that listens on the network.

mod agent;
#[cfg(feature = "audio")]
mod audio;
mod clipboard;
mod clipboard_history;
mod clipboard_routing;
mod command;
mod ctl;
mod discovery;
mod doctor;
mod edgefx;
mod files;
mod gui;
mod ids;
mod job;
mod layout;
mod layout_store;
mod ownership_store;
mod pair;
mod persistence;
mod portal;
mod routing;
mod session;
mod topology;

use std::io::IsTerminal;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use config::Paths;
use focus_router::FocusRouter;
use identity::{IdentityPaths, NodeIdentity, TrustStore};
use platform_probe::BackendOverride;
use protocol::ipc::{AgentMode, BackendKind};
use transport::{BackoffBounds, LinkLiveness, LinkManager, ManagerConfig};

use crate::agent::Supervisor;
use crate::layout_store::LayoutStore;
use crate::ownership_store::OwnershipStore;
use crate::session::Session;

/// The framed-IPC version core speaks (`AgentFrame.major`/`minor`).
const FRAME_MAJOR: u32 = protocol::limits::PROTOCOL_MAJOR;

/// Outbound queue capacity per link.
const QUEUE_CAPACITY: usize = 64;

/// Runs the core CLI. `args` is argv after the program name (global options, then the
/// command); the returned code is the process exit code (0 ok, 1 failure, 2 usage).
pub fn run_core(args: Vec<String>) -> ExitCode {
    match dispatch(&args) {
        Ok(code) => ExitCode::from(code),
        Err(Failure::Usage(message)) => {
            eprintln!("bifrost: {message}");
            eprintln!("\n{USAGE}");
            ExitCode::from(2)
        }
        Err(Failure::Run(error)) => {
            eprintln!("bifrost: {error}");
            ExitCode::FAILURE
        }
    }
}

/// A usage error (exit 2) or a runtime failure (exit 1).
enum Failure {
    Usage(String),
    Run(String),
}

/// Flattens a [`Failure`] into its message, for the paths that return `String`.
fn failure_message(failure: Failure) -> String {
    match failure {
        Failure::Usage(message) | Failure::Run(message) => message,
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure::Run(message)
    }
}

impl From<config::ConfigError> for Failure {
    fn from(error: config::ConfigError) -> Self {
        Failure::Run(error.to_string())
    }
}

impl From<identity::IdentityError> for Failure {
    fn from(error: identity::IdentityError) -> Self {
        Failure::Run(error.to_string())
    }
}

const USAGE: &str = "\
Bifrost — software KVM

USAGE:
    bifrost                       open the window (same as `bifrost gui`)
    bifrost gui [GLOBAL]          open the window
    bifrost [GLOBAL] <command> [ARGS]
                                        command line and daemon (commands below)
    bifrost agent …               internal: the input agent, started by `run`
                                        as a separate process; not for hand use

GLOBAL:
    --root DIR          put config/, data/, state/ and run/ under DIR
    --config-dir DIR    override the configuration directory
    --data-dir DIR      override the data directory (identity key)
    --state-dir DIR     override the state directory (logs)
    --runtime-dir DIR   override the runtime directory (control channel)
    --help              print this help

    Every GLOBAL flag also takes the --flag=DIR form.

COMMANDS:
    run      run the daemon: links, focus FSM, agent supervision
    pair     pair with a peer: --open (listen) or --dial <ip:port>
    peers    list trusted peers, or --revoke <node id>
    status   ask a running core for its state
    quit     request a graceful stop of the local core and its agent
    switch   toggle with <peer>; set the direction with --to local|<peer>
    clipboard-history  list session clipboard history metadata
    clipboard-send ID TARGET  send one history item to an online trusted computer
    claim    take ownership of the workspace on this node
    abandon  give up ownership and stay a follower
    layout   the layout document: show | edit <file> | apply | discard
    doctor   read-only self-diagnosis: --json, --lang ru|en
                 exit 0 when no check failed, 1 when one did
";

/// The parsed global options and the command line behind them.
struct Args {
    paths: Paths,
    explicit_root: bool,
    command: String,
    rest: Vec<String>,
}

fn dispatch(argv: &[String]) -> Result<u8, Failure> {
    let Some(invocation) = parse_command_line(argv)? else {
        print!("{USAGE}");
        return Ok(0);
    };
    if invocation.command == "doctor" {
        let options = doctor_options(&invocation.rest)?;
        return Ok(doctor::report(&invocation.flags.inspect()?, options));
    }
    let explicit_root = invocation.flags.root.is_some();
    let paths = invocation.flags.resolve().map_err(Failure::Run)?;
    let args = Args {
        paths,
        explicit_root,
        command: invocation.command,
        rest: invocation.rest,
    };

    // A command that writes must be able to start with an empty root (`--root DIR`
    // promises a self-contained tree): the launcher writes its token into `run/`, the
    // identity and the trust store into `data/`/`config/`, logs into `state/`, and all of
    // them are owner-only («ACL на текущий SID в Windows», 0700 on Linux).
    if matches!(args.command.as_str(), "run" | "pair" | "peers") {
        prepare_dirs(&args.paths)?;
    }

    match args.command.as_str() {
        "run" => run(&args).map(|()| 0),
        "pair" => pair::main(&args.paths, &args.rest).map(|()| 0),
        "peers" => peers(&args).map(|()| 0),
        "status" => control(&args.paths, "status").map(|()| 0),
        "quit" => {
            if !args.rest.is_empty() {
                return Err(Failure::Usage("quit takes no arguments".into()));
            }
            control(&args.paths, "quit").map(|()| 0)
        }
        "update-all" => {
            if args.rest.len() != 2 || args.rest[0] != "--to" {
                return Err(Failure::Usage("update-all --to VERSION".into()));
            }
            control(&args.paths, &format!("update-all {}", args.rest[1])).map(|()| 0)
        }
        "update-status" => control(&args.paths, "update-status").map(|()| 0),
        command @ ("pair-request"
        | "pair-request-prompt"
        | "pair-request-answer"
        | "pair-request-cancel"
        | "pair-request-status"
        | "pair-prompt"
        | "pair-answer") => {
            let mut line = String::with_capacity(
                command.len() + args.rest.iter().map(|arg| arg.len() + 1).sum::<usize>(),
            );
            line.push_str(command);
            for argument in &args.rest {
                line.push(' ');
                line.push_str(argument);
            }
            ctl::Request::parse(&line).map_err(Failure::Usage)?;
            control(&args.paths, &line).map(|()| 0)
        }
        "clipboard-history" if args.rest.is_empty() => {
            control(&args.paths, "clipboard-history").map(|()| 0)
        }
        "clipboard-send" => {
            if args.rest.len() != 2 {
                return Err(Failure::Usage("clipboard-send ID TARGET".into()));
            }
            let line = format!("clipboard-send {} {}", args.rest[0], args.rest[1]);
            ctl::Request::parse(&line).map_err(Failure::Usage)?;
            control(&args.paths, &line).map(|()| 0)
        }
        // KVM-072: the layout document's CAS surface, until the GUI owns it.
        "layout" => {
            let verb = args.rest.first().ok_or_else(|| {
                Failure::Usage("layout takes show, edit <file>, apply, discard, or auto".to_owned())
            })?;
            let line = match verb.as_str() {
                "edit" => {
                    let path = args
                        .rest
                        .get(1)
                        .ok_or_else(|| Failure::Usage("layout edit needs a file".to_owned()))?;
                    format!("layout edit {path}")
                }
                other => format!("layout {other}"),
            };
            control(&args.paths, &line).map(|()| 0)
        }
        "switch" => control(&args.paths, &switch_line(&args.rest)?).map(|()| 0),
        // `GuiFrame.ClaimOwnership`/`AbandonOwnership` through the same line protocol the
        // GUI will use; the three-node harness claims from a script with these.
        "claim" => control(&args.paths, "claim").map(|()| 0),
        "abandon" => control(&args.paths, "abandon").map(|()| 0),
        other => Err(Failure::Usage(format!("unknown command {other:?}"))),
    }
}

/// `doctor`'s own options, as a usage error rather than a runtime failure.
fn doctor_options(rest: &[String]) -> Result<doctor::Options, Failure> {
    doctor::parse_options(rest).map_err(Failure::Usage)
}

/// What the command line asked for, before the directories are resolved.
struct Invocation {
    /// The global path flags, parsed by `config` so every role reads them the same way.
    flags: config::CliPaths,
    /// The command word.
    command: String,
    /// Everything behind the command word, untouched: these are the command's own options.
    rest: Vec<String>,
}

/// Reads the global flags, then the command word and the arguments behind it.
///
/// `Ok(None)` is `--help` before any command: the caller prints the usage. Both
/// `--root DIR` and `--root=DIR` are accepted (the one parser is
/// [`config::CliPaths`], which the window and the tray use too); an unknown option before
/// the command stays a usage error, as does a flag with no value.
fn parse_command_line(argv: &[String]) -> Result<Option<Invocation>, Failure> {
    let mut flags = config::CliPaths::default();
    let mut index = 0;
    let mut command = None;
    while index < argv.len() {
        let argument = argv[index].as_str();
        if matches!(argument, "--help" | "-h") {
            return Ok(None);
        }
        match flags.take(argv, index) {
            config::Taken::Yes(next) => index = next,
            config::Taken::MissingValue(flag) => {
                return Err(Failure::Usage(format!("{flag} needs a value")));
            }
            config::Taken::No => {
                if argument.starts_with('-') {
                    return Err(Failure::Usage(format!("unknown option {argument:?}")));
                }
                command = Some(argument.to_owned());
                index += 1;
                break;
            }
        }
    }
    let command = command.ok_or_else(|| Failure::Usage("no command given".to_owned()))?;
    Ok(Some(Invocation {
        flags,
        command,
        rest: argv[index..].to_vec(),
    }))
}

#[cfg(test)]
mod command_line_tests {
    use super::*;

    fn argv(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| (*value).to_owned()).collect()
    }

    fn invocation(list: &[&str]) -> Invocation {
        match parse_command_line(&argv(list)) {
            Ok(Some(invocation)) => invocation,
            Ok(None) => panic!("{list:?} is not --help"),
            Err(failure) => panic!("{list:?}: {}", failure_message(failure)),
        }
    }

    #[test]
    fn both_flag_spellings_reach_the_same_invocation() {
        let separated = invocation(&["--root", "/work", "--data-dir", "/elsewhere", "run"]);
        let inline = invocation(&["--root=/work", "--data-dir=/elsewhere", "run"]);
        assert_eq!(separated.flags, inline.flags);
        assert_eq!(separated.command, "run");
        assert_eq!(inline.command, "run");
        assert_eq!(separated.rest, inline.rest);
    }

    #[test]
    fn a_flag_without_a_value_and_an_unknown_option_are_usage_errors() {
        for list in [
            vec!["--root"],
            vec!["--root", "run"], // the command word is the value, so no command is left
            vec!["--nope", "run"],
        ] {
            match parse_command_line(&argv(&list)) {
                Err(Failure::Usage(_)) => {}
                _ => panic!("{list:?} must be a usage error"),
            }
        }
        assert!(matches!(parse_command_line(&argv(&["--help"])), Ok(None)));
    }

    #[test]
    fn the_command_tail_is_left_to_the_command() {
        let parsed = invocation(&["--root=/work", "run", "--dry-inject", "--root=/not-a-flag"]);
        assert_eq!(parsed.command, "run");
        assert_eq!(parsed.rest, argv(&["--dry-inject", "--root=/not-a-flag"]));
        assert_eq!(parsed.flags.root, Some(PathBuf::from("/work")));
    }

    /// `doctor` is a command of its own with options of its own, and a flag it does not know
    /// is a usage error rather than something it silently drops: a report that ignored a flag
    /// would look like it answered a question it did not.
    #[test]
    fn doctor_takes_its_own_options_and_refuses_the_others() {
        let parsed = invocation(&["--root=/work", "doctor", "--json", "--lang", "en"]);
        assert_eq!(parsed.command, "doctor");
        assert_eq!(parsed.rest, argv(&["--json", "--lang", "en"]));
        let Ok(options) = doctor_options(&parsed.rest) else {
            panic!("the options doctor knows");
        };
        assert!(options.json);
        assert_eq!(options.lang, ui_text::Lang::En);
        assert!(matches!(
            doctor_options(&argv(&["--nope"])),
            Err(Failure::Usage(_))
        ));
        assert!(matches!(
            doctor_options(&argv(&["--lang", "de"])),
            Err(Failure::Usage(_))
        ));
    }
}

/// Starts the logger at the level the configuration asks for, writing to stderr **and** to
/// the rotating file `docs/03-architecture.md` documents (`<logs>/bifrost-core.log`).
///
/// The file matters on the trial build: the GUI starts this core with no console at all
/// (`CREATE_NO_WINDOW`), so stderr goes nowhere, and a person asked "what happened?" has to
/// have a file to open. stderr is kept beside it, because the integration tests read a core's
/// log there and a terminal is where a human starts one by hand.
fn init_logging(paths: &Paths) {
    let configured = std::fs::read_to_string(paths.config_file())
        .ok()
        .and_then(|text| config::Config::from_str(&text).ok());
    let level = configured
        .as_ref()
        .map(|config| match config.log.level {
            config::LogLevel::Trace => "trace",
            config::LogLevel::Debug => "debug",
            config::LogLevel::Info => "info",
            config::LogLevel::Warn => "warn",
            config::LogLevel::Error => "error",
        })
        .unwrap_or("info");
    let (max_file_mb, max_files) = configured
        .as_ref()
        .map(|config| (config.log.max_file_mb, config.log.max_files))
        .unwrap_or((5, 5));
    let sink = logging::file_sink(&paths.logs_dir(), "bifrost-core", max_file_mb, max_files);
    let filter = tracing_subscriber::EnvFilter::try_from_env("BIFROST_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level));
    // Colour belongs to the destination: stderr is coloured only on a terminal, and the log
    // file never is (`logging::subscriber`). A hidden console on stderr used to colour the
    // file with it, which broke every parser that read the log.
    logging::init(
        filter,
        sink.clone().map(logging::file_writer),
        std::io::stderr().is_terminal(),
    );
    if let Some(sink) = sink {
        let path = sink.lock().map(|file| file.path().to_path_buf());
        if let Ok(path) = path {
            tracing::info!(path = %path.display(), "logging to the state directory");
        }
    }
}

/// `run`: the daemon.
fn run(args: &Args) -> Result<(), Failure> {
    init_logging(&args.paths);
    let options = RunOptions::parse(&args.rest, args.explicit_root)?;
    if options.dev_capture_injected {
        tracing::warn!("dev: capturing externally injected input");
    }
    let paths = &args.paths;

    // AC-16: the first run must not die on a missing `config.toml`. The owner of the
    // machine is not a developer, so the daemon writes a valid file itself — the
    // schema defaults plus this host's own LAN address — and only the case the
    // writer refuses (an unwritable directory) leaves the load error below standing.
    let wrote = match config::first_run::ensure_config(paths) {
        Ok(wrote) => wrote,
        Err(reason) => {
            tracing::warn!(%reason, "cannot write a first-run config.toml");
            false
        }
    };
    let config = config::Config::load(paths.config_file())?;
    if wrote {
        tracing::info!(
            path = %paths.config_file().display(),
            listen_address = %config.network.listen_address,
            "wrote the first-run configuration"
        );
    }
    // A file written by a build before `[input.hotkeys]` loaded above through the legacy
    // keys; the core owns the file, so it rewrites it once here — through the same lock
    // and the same whole-document writer as every other persistence. A failure is not
    // fatal: `config` already carries the mapped bindings, and refusing to start over a
    // cosmetic rewrite is exactly the failure this compatibility path exists to remove.
    match config::migrate_legacy_hotkeys(&paths.config_file()) {
        Ok(true) => tracing::info!("config migrated: legacy input hotkeys → [input.hotkeys]"),
        Ok(false) => {}
        Err(error) => tracing::warn!(%error, "cannot migrate the legacy hotkey keys"),
    }
    // The probe runs *before* the runtime exists. On Linux `read_snapshot` reaches the
    // portals through zbus's blocking client, which drives its own runtime: called from
    // inside this one it panics («Cannot start a runtime from within a runtime») and core
    // never starts. `docs/03-architecture.md` puts the probe in the same breath as the
    // session decision, and that decision needs nothing from the runtime.
    let session = decide_session(&config);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the runtime: {error}"))?;
    let future = run_async(paths, options, config, session);
    // Own the long-lived session on the heap, not in Tokio's synchronous poll stack.
    let result = runtime.block_on(Box::pin(future)).map_err(Failure::Run);
    drop(runtime);
    result?;
    if session::update::REEXEC.swap(false, std::sync::atomic::Ordering::AcqRel) {
        let exe = session::update::TARGET
            .get()
            .cloned()
            .ok_or_else(|| Failure::Run("Missing verified update target".into()))?;
        if session::update::RESTART_TRAY.swap(false, std::sync::atomic::Ordering::AcqRel) {
            if let Err(error) = bifrost_desktop::start_tray_from(
                &exe,
                &session::update::desktop_args(paths),
                bifrost_desktop::TRAY_START_TIMEOUT,
            ) {
                // Preserve the supervised core even if the desktop tray host is unavailable.
                tracing::error!(%error, "updated tray did not become ready");
            }
        }
        let mut command = std::process::Command::new(exe);
        command.args(std::env::args_os().skip(1));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            return Err(Failure::Run(command.exec().to_string()));
        }
        #[cfg(windows)]
        {
            command.spawn().map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
/// Heals a `network.listen_address` left behind by a DHCP renewal while the app was off.
///
/// Shared by `run` and the self-serving half of `pair`. The callers decide when the
/// address is config-driven; an explicit `--listen` is an operator decision and
/// never reaches here. Candidates are injected so the decision, the in-memory
/// update and the persistence can be tested without touching real NICs.
fn heal_stored_listen(
    paths: &Paths,
    config: &mut config::Config,
    candidates: &[config::Candidate],
) -> Result<Option<Ipv4Addr>, String> {
    let Ok(stored) = config.network.listen_address.parse::<Ipv4Addr>() else {
        // IPv6 or malformed: nothing the /24 rule can say about it.
        return Ok(None);
    };
    let network = &mut config.network;
    let pin = network.listen_adapter.as_deref();
    let address = match config::first_run::heal_listen_address(stored, pin, candidates) {
        config::ListenHeal::BindAsConfigured => stored,
        config::ListenHeal::Adopted(address) => address,
        config::ListenHeal::Unavailable => return Err(format!(
            "cannot identify the selected adapter for {stored}; available: {}; pick one in the settings screen",
            candidates.iter().map(|candidate| format!("{} ({})", candidate.address, candidate.name))
                .collect::<Vec<_>>().join(", ")
        )),
    };
    let selected = pin.or_else(|| config::first_run::adapter_for(address, candidates));
    if address != stored || selected != pin {
        config::first_run::save_listener(
            paths,
            address,
            selected,
            Some((&network.listen_address, pin)),
        )?;
        network.listen_address = address.to_string();
        network.listen_adapter = selected.map(str::to_owned);
    }
    Ok((address != stored).then_some(address))
}

/// The daemon's async half, so `run` only owns the runtime and the exit mapping.
async fn run_async(
    paths: &Paths,
    options: RunOptions,
    mut config: config::Config,
    session: LocalSession,
) -> Result<(), String> {
    let identity_paths = IdentityPaths {
        data_dir: paths.data_dir().to_path_buf(),
        key_file: paths.identity_file(),
        trust_file: paths.trust_file(),
    };
    let (identity, load) =
        NodeIdentity::load_or_create(&identity_paths).map_err(|error| error.to_string())?;
    tracing::info!(load = ?load, "identity loaded");
    let trust = load_trust(paths).map_err(failure_message)?;
    let identity = Arc::new(identity);
    let node_id = identity.node_id();

    let mut listen: SocketAddr = options
        .listen
        .clone()
        .unwrap_or_else(|| {
            format!(
                "{}:{}",
                config.network.listen_address, config.network.port_input
            )
        })
        .parse()
        .map_err(|error| format!("listen address: {error}"))?;
    let mut waiting_for_adapter = false;
    // A DHCP lease can change while Bifrost is off. Only the config-driven listener is
    // healed: an explicit `--listen` is an operator decision, not a stale stored value.
    if options.listen.is_some() {
        // A temporary override must never follow or persist the profile's adapter.
        config.network.listen_address = listen.ip().to_string();
        config.network.listen_adapter = None;
    } else if let std::net::IpAddr::V4(stored) = listen.ip() {
        if !stored.is_loopback() && !stored.is_unspecified() {
            let candidates = config::first_run::lan_interfaces();
            let pin = config.network.listen_adapter.as_deref();
            if pin.is_some()
                && config::heal_listen_address(stored, pin, &candidates)
                    == config::ListenHeal::Unavailable
            {
                // Login can precede DHCP. Keep the approved selection on disk;
                // loopback is temporary and never a substitute LAN or VPN.
                waiting_for_adapter = true;
                listen.set_ip(Ipv4Addr::LOCALHOST.into());
                tracing::info!("waiting for the selected LAN adapter");
            } else if let Some(healed) = heal_stored_listen(paths, &mut config, &candidates)? {
                listen.set_ip(healed.into());
            }
        }
    }
    let mut peers = dial_targets(&config, &trust).map_err(failure_message)?;
    peers.sort();
    peers.dedup();

    // The FSM owns the effective `can_own` predicate, so it is built before the Hello
    // it advertises: `Hello.can_own` and the local claim then share one function
    // instead of two expressions that can drift apart.
    let timing = focus_router::Timing {
        prepare_timeout_ms: u64::from(config.timing.prepare_timeout_ms),
        lease_ttl_ms: u64::from(config.timing.lease_ttl_ms),
        claim_grant_timeout_ms: u64::from(config.workspace.claim_grant_timeout_ms),
    };
    // `SequentialIds` is the replay/test source; production ids are random16
    // (`docs/05-protocol.md`), and a counter that restarts at 1 after a crash makes a peer
    // answer `LEASE_MISMATCH` because it remembers the burned ids.
    let ids = ids::RandomIds::new()?;
    let ownership_store = OwnershipStore::new(paths.config_file(), &config);
    let saved = ownership_store.saved();
    let router = FocusRouter::new(node_id, timing, ids, session.fsm)
        .with_claim_on_startup(config.node.claim_on_startup)
        .with_configured_can_own(config.node.can_own)
        .with_require_emergency_hotkey(config.input.require_emergency_hotkey)
        .with_persisted_ownership(saved.max_seen, saved.pair);

    let layout_store = LayoutStore::new(paths.config_file(), &config, node_id);
    let mut local_hello = routing::hello(
        node_id,
        config.node.display_name.as_str(),
        router.effective_can_own(),
        session.capabilities,
        session.session_kind,
        routing::Gossip {
            owner_serial: router.serial(),
            owner: router.owner().copied(),
            topology: layout_store.restored().applied(),
            displays_revision: 0,
        },
    );
    local_hello.system_name =
        protocol::sanitize_system_name(&platform_probe::system_name::detect());
    let session_hello = local_hello.clone();
    // The pairing window is served by this node's own link listener, distinguished by ALPN
    // (`docs/05-protocol.md`: `pair/1` on 47901). The gate is the one switch the transport
    // reads; the session owns the window behind it.
    let pairing_gate = transport::PairingGate::closed();
    let manager_config = ManagerConfig {
        identity: Arc::clone(&identity),
        trust: trust.clone(),
        local_hello,
        listen,
        // The pairing window the listener serves by ALPN (`pair/1` on this same port):
        // closed until the user opens it, so no unknown peer reaches the listener before
        // then (`docs/05-protocol.md`, «Сопряжение»).
        pairing: pairing_gate.clone(),
        peers,
        max_members: config.network.max_members,
        queue_capacity: QUEUE_CAPACITY,
        // The liveness cadence and the backoff bounds are settings, not transport
        // constants: `crates/config` validates both (`link_timeout_ms > link_ping_ms`,
        // `500 <= backoff <= 5000`) and the link layer only uses what it is handed.
        liveness: LinkLiveness {
            ping_ms: u64::from(config.workspace.link_ping_ms),
            offline_ms: u64::from(config.workspace.link_timeout_ms),
        },
        backoff: BackoffBounds {
            min_ms: config.network.reconnect_backoff_ms[0],
            max_ms: config.network.reconnect_backoff_ms[1],
        },
    };
    let (mut manager, link_events) =
        LinkManager::new(manager_config).map_err(|error| format!("link manager: {error}"))?;
    if waiting_for_adapter {
        manager.wait_for_adapter();
    }
    manager
        .load_pending_unpairs(&paths.state_dir().join("pending-unpairs.toml"))
        .await
        .map_err(|error| format!("pending unpair notices: {error}"))?;
    let manager = Arc::new(manager);
    let runner = Arc::clone(&manager);
    tokio::spawn(supervise_link_manager(runner));

    // `[clipboard]`: the second channel (ADR-008) exists only when the setting is on. It has a
    // listener of its own on `network.port_clipboard` and a dial list of its own, because
    // `KVM-042` («объём clipboard не блокирует key-up») is exactly about the two channels not
    // sharing a socket, a queue or a task.
    let (clipboard, clipboard_events) = if config.clipboard.enabled {
        let clipboard_listen = SocketAddr::new(listen.ip(), config.network.port_clipboard);
        let (endpoint, events) = clipboard::Clipboard::start(
            node_id,
            clipboard::Settings::from_config(&config.clipboard),
            Arc::clone(&identity),
            manager.shared_pins(),
            clipboard_listen,
            QUEUE_CAPACITY,
        )
        .await?;
        (Some(endpoint), events)
    } else {
        // Nothing listens and nothing dials, and the `select!` arm is disabled by the
        // `clipboard.is_some()` guard, so this receiver never fires.
        let (_unused, events) = tokio::sync::mpsc::channel(1);
        (None, events)
    };

    let endpoint = ctl::endpoint(private_root(paths)?)
        .map_err(|error| format!("control endpoint: {error}"))?;
    let server = ctl::Server::bind(&endpoint)
        .map_err(|error| format!("cannot own {}: {error}", endpoint.describe()))?;

    // The GUI's own endpoint, from the same rules (`ipc::transport::gui_endpoint`): it is
    // bound even with no window open, so `bifrost-gui` started first finds core when it appears.
    let gui_endpoint =
        ipc::transport::gui_endpoint(paths).map_err(|error| format!("GUI endpoint: {error}"))?;
    let gui_server = crate::gui::Server::bind(&gui_endpoint)
        .map_err(|error| format!("cannot own {}: {error}", gui_endpoint.describe()))?;
    tracing::info!(
        endpoint = gui_endpoint.describe().as_str(),
        "GUI channel bound"
    );
    let mut supervisor = Supervisor::new(
        options.agent.clone(),
        private_root(paths)?.to_path_buf(),
        private_root(paths)?.to_path_buf(),
        paths.logs_dir(),
        options.dry_inject,
        options.dry_input_events,
        options.dry_motion,
        options.dry_displays,
        options.dev_capture_injected,
        config.input.hotkeys.emergency_release.clone(),
        backend_kind(&config),
        config.input.require_emergency_hotkey,
        config.timing.agent_core_silence_ms,
        // The portal tokens core ships to the agent: `portal-restore.toml`, which only
        // a Wayland session ever fills (`docs/03-architecture.md`).
        portal::PortalGrants::load(paths.portal_restore_file()),
        crate::agent::TakeoverSettings {
            detection: takeover_detection(&config),
            threshold_px: config.input.takeover_threshold_px,
        },
        repeat_mode(&config),
    )
    .with_appearance(config.appearance);
    supervisor.set_hotkeys(config.input.hotkeys.clone());
    // The layout document is assembled by the session (`Session::rebuild_topology`), which
    // is also where it is rebuilt when the agent reports its displays; doing it here as well
    // would only produce a second, snapshot-only opinion of the same document.
    supervisor.start(AgentMode::Normal).await?;

    tracing::info!(
        listen = listen.to_string().as_str(),
        backend = session.backend.as_str(),
        session_kind = session.session_kind.as_str_name(),
        "starting"
    );
    let mut session = Session::new(
        router,
        manager,
        link_events,
        supervisor,
        server,
        node_id,
        session_hello,
        session.backend,
        trust,
        // The layout document and the pointer gain: what edge-triggered transitions
        // resolve against (`docs/03-architecture.md`, «Топология и движение»).
        config.topology.clone(),
        config.input.pointer_gain,
        f64::from(config.input.edge_hysteresis_px),
        // The ownership pair belongs in the configuration file, so a restart resumes the
        // counter it learned instead of claiming serial 1 again (`ownership_store`).
        ownership_store,
        layout_store,
        clipboard,
        clipboard_events,
        clipboard::Settings::from_config(&config.clipboard),
        SocketAddr::new(listen.ip(), config.network.port_clipboard),
        gui_server,
        Arc::clone(&identity),
        paths.clone(),
        listen,
        config.node.display_name.clone(),
        config.input.hotkeys.emergency_release.clone(),
        session.capabilities,
        options.dev_capture_injected,
        pairing_gate,
    );
    session.set_audio_source(config.audio, options.test_audio_dry);
    session.set_appearance_source(paths.config_file(), config.appearance);
    session.set_game_guard_source(config.game_guard);
    session.set_discovery_source(config.discovery, config.network, options.listen.is_none());
    session.set_pairing_request_source(config.pairing);
    session.set_hotkeys_source(config.input.hotkeys);
    session.set_activity_source(
        config.input.follow_activity,
        config.input.takeover_threshold_px,
    );
    session.set_keyboard_source(config.input.keyboard_mode, config.input.share_locks);
    session.set_file_source(config.files.enabled);
    session.set_pointer_source(config.input.pointer_profiles);
    session.set_shortcut_source(config.input.editing_shortcuts);
    session.set_edge_source(
        config.input.edge_dwell_ms,
        config.input.edge_rules,
        config.input.app_edges,
    );
    session.set_update_policy(config.update.allow_remote_request);
    session.run().await.map_err(|error| error.to_string())
}

/// Binding can fail temporarily (for example under local socket pressure).
/// Keep retrying instead of leaving an otherwise healthy core permanently offline.
async fn supervise_link_manager(manager: Arc<LinkManager>) {
    loop {
        match manager.run().await {
            Ok(()) => tracing::warn!("the link manager stopped; restarting"),
            Err(error) => tracing::error!(%error, "the link manager stopped; restarting"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    #[tokio::test]
    async fn manager_supervision_recovers_after_bind_failure() {
        let root = std::env::temp_dir().join(format!(
            "bifrost-network-recovery-{:x}",
            u128::from_le_bytes(identity::random16().unwrap())
        ));
        let identity = Arc::new(
            NodeIdentity::load_or_create(&IdentityPaths::rooted_at(&root))
                .unwrap()
                .0,
        );
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = occupied.local_addr().unwrap();
        let (manager, _events) = LinkManager::new(ManagerConfig {
            identity,
            trust: TrustStore::new(),
            local_hello: protocol::wire::Hello::default(),
            listen: address,
            peers: Vec::new(),
            max_members: 4,
            queue_capacity: 16,
            liveness: LinkLiveness::default(),
            backoff: BackoffBounds::default(),
            pairing: transport::PairingGate::closed(),
        })
        .unwrap();
        let manager = Arc::new(manager);
        assert!(
            manager.run().await.is_err(),
            "occupied listener must fail to bind"
        );
        let supervisor = tokio::spawn(supervise_link_manager(Arc::clone(&manager)));
        // The manager must not process commands while binding is failing.
        assert!(
            tokio::time::timeout(Duration::from_millis(25), manager.rebind_listener(address),)
                .await
                .is_err()
        );
        drop(occupied);
        let rebound =
            tokio::time::timeout(Duration::from_secs(3), manager.rebind_listener(address))
                .await
                .expect("supervisor must restart the manager")
                .expect("manager remains responsive");
        assert_eq!(rebound, address);
        supervisor.abort();
        let _ = supervisor.await;
        manager.kill_all().await;
        let _ = std::fs::remove_dir_all(root);
    }
}

/// The `run`-only options.
struct RunOptions {
    dev_capture_injected: bool,
    dry_inject: bool,
    /// Debug-only synthetic audio requires dry input and an explicit isolated global root;
    /// it must never activate a native audio backend or use the production user profile.
    test_audio_dry: bool,
    dry_input_events: usize,
    /// With `--dry-inject`: also walk the synthetic pointer over the right edge, so the
    /// edge-triggered transition can be exercised without a human at the keyboard.
    dry_motion: bool,
    /// With `--dry-inject`: report one synthetic monitor to exercise topology sharing.
    dry_displays: bool,
    agent: PathBuf,
    listen: Option<String>,
}

impl RunOptions {
    fn parse(rest: &[String], explicit_root: bool) -> Result<Self, Failure> {
        let mut dev_capture_injected = false;
        let mut dry_inject = false;
        let mut test_audio_dry = false;
        let mut dry_input_events = 0usize;
        let mut dry_motion = false;
        let mut dry_displays = false;
        let mut listen = None;
        let mut index = 0;
        while index < rest.len() {
            let argument = rest[index].as_str();
            match argument {
                "--dev-capture-injected" => {
                    dev_capture_injected = true;
                    index += 1;
                }
                "--dry-inject" => {
                    dry_inject = true;
                    index += 1;
                }
                "--test-audio-dry" => {
                    test_audio_dry = true;
                    index += 1;
                }
                "--dry-motion" => {
                    dry_motion = true;
                    index += 1;
                }
                "--dry-displays" => {
                    dry_displays = true;
                    index += 1;
                }
                "--dry-input-events" => {
                    let value = rest.get(index + 1).ok_or_else(|| {
                        Failure::Usage("--dry-input-events needs a value".to_owned())
                    })?;
                    dry_input_events = value
                        .parse()
                        .map_err(|_| Failure::Usage(format!("{value} is not a number")))?;
                    index += 2;
                }
                "--listen" => {
                    listen = Some(
                        rest.get(index + 1)
                            .ok_or_else(|| Failure::Usage("--listen needs an address".to_owned()))?
                            .clone(),
                    );
                    index += 2;
                }
                other => return Err(Failure::Usage(format!("unknown run option {other:?}"))),
            }
        }
        if dry_displays && !dry_inject {
            return Err(Failure::Usage(
                "--dry-displays requires --dry-inject".to_owned(),
            ));
        }
        validate_test_audio_dry(
            test_audio_dry,
            dry_inject,
            explicit_root,
            cfg!(debug_assertions),
        )?;
        let agent = agent::agent_program().map_err(Failure::Run)?;
        Ok(RunOptions {
            dev_capture_injected,
            dry_inject,
            test_audio_dry,
            dry_input_events,
            dry_motion,
            dry_displays,
            agent,
            listen,
        })
    }
}

fn validate_test_audio_dry(
    enabled: bool,
    dry_inject: bool,
    explicit_root: bool,
    debug: bool,
) -> Result<(), Failure> {
    if enabled {
        if !debug {
            return Err(Failure::Usage("--test-audio-dry is debug-only".to_owned()));
        }
        if !dry_inject || !explicit_root {
            return Err(Failure::Usage(
                "--test-audio-dry requires --dry-inject and an explicit global --root".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Creates the per-user directories a writing command needs.
///
/// Idempotent, and on Linux it also tightens the mode of an existing directory, which is
/// what makes a fresh `--root` usable without the caller preparing anything.
fn prepare_dirs(paths: &Paths) -> Result<(), Failure> {
    let mut dirs = vec![
        paths.config_dir().to_path_buf(),
        paths.data_dir().to_path_buf(),
        paths.state_dir().to_path_buf(),
        paths.logs_dir(),
    ];
    if let Some(runtime) = paths.runtime_dir() {
        dirs.push(runtime.to_path_buf());
    }
    for dir in dirs {
        identity::atomic::create_private_dir(&dir)
            .map_err(|error| Failure::Run(format!("cannot create {}: {error}", dir.display())))?;
    }
    Ok(())
}

/// The private directory the launch token and the per-launch endpoint live in.
///
/// Windows has no runtime directory, so the state directory is used there — exactly what
/// `ipc::transport::endpoint_root` mirrors. On Unix this **refuses** when the resolver in
/// [`config::paths`] produced nothing: the documented chain (`XDG_RUNTIME_DIR`,
/// `/run/user/<uid>`, a private `/tmp/bifrost-<uid>`) is the only source, and nothing here
/// falls back to a fourth location.
fn private_root(paths: &Paths) -> Result<&std::path::Path, String> {
    #[cfg(unix)]
    {
        paths.runtime_dir().ok_or_else(|| {
            "no usable runtime directory: XDG_RUNTIME_DIR is unset, /run/user/<uid> is not a \
             private directory of this user, and /tmp/bifrost-<uid> could not be created and \
             verified"
                .to_owned()
        })
    }
    #[cfg(not(unix))]
    {
        Ok(paths.runtime_dir().unwrap_or_else(|| paths.state_dir()))
    }
}

/// The local probe, reduced to what the core needs.
struct LocalSession {
    capabilities: platform_probe::Capabilities,
    fsm: focus_router::Capabilities,
    session_kind: protocol::wire::SessionKind,
    backend: String,
}

/// Probes this host.
///
/// `read_snapshot` is Linux-only; on Windows the host OS is the evidence, exactly as
/// in the agent.
fn decide_session(config: &config::Config) -> LocalSession {
    #[cfg(target_os = "linux")]
    let snapshot = platform_probe::read_snapshot();
    #[cfg(not(target_os = "linux"))]
    let snapshot = platform_probe::EnvSnapshot::new(platform_probe::HostOs::Windows);

    let requested = match config.platform.backend {
        config::Backend::X11 => BackendOverride::X11,
        config::Backend::Wayland => BackendOverride::Wayland,
        config::Backend::Auto => BackendOverride::Auto,
    };
    match platform_probe::decide(&snapshot, requested) {
        Ok(session) => LocalSession {
            // `input.takeover_detection = "off"` turns the detector off, and a capability is
            // a promise about behaviour: without a detector the node must not claim
            // `RECEIVER_TAKEOVER` (AC-13). `evdev` keeps the native detector on Windows and
            // X11 and is refused on a portal receiver, which never claims it anyway.
            capabilities: platform_probe::Capabilities {
                capture: session.supports_outgoing_input(),
                receiver_takeover: session.capabilities.receiver_takeover
                    && config.input.takeover_detection != config::TakeoverDetection::Off,
                // Capability describes adapter support, not the user's opt-in. A GUI toggle
                // must work on an existing input link without reconnecting it.
                //
                // Only the attached adapter knows whether its clipboard connection opened.
                // Start conservatively on every platform; AgentReady publishes the real
                // capability to already-connected peers as well as future handshakes.
                text_clipboard: false,
                image_clipboard: false,
                ..session.capabilities
            },
            fsm: focus_router::Capabilities {
                capture: session.supports_outgoing_input(),
                inject: session.capabilities.inject,
                absolute_pointer: session.capabilities.absolute_pointer,
                emergency_hotkey: session.capabilities.emergency_hotkey,
            },
            session_kind: wire_session_kind(session.session_kind),
            backend: session.backend.name().to_owned(),
        },
        Err(unsupported) => {
            tracing::warn!(reason = %unsupported, "unsupported session: this node stays local");
            LocalSession {
                capabilities: no_capabilities(),
                fsm: focus_router::Capabilities::default(),
                session_kind: protocol::wire::SessionKind::Unspecified,
                backend: String::new(),
            }
        }
    }
}

/// `[input].takeover_detection` in IPC terms.
fn takeover_detection(config: &config::Config) -> protocol::ipc::TakeoverDetection {
    match config.input.takeover_detection {
        config::TakeoverDetection::Auto => protocol::ipc::TakeoverDetection::Auto,
        config::TakeoverDetection::Evdev => protocol::ipc::TakeoverDetection::Evdev,
        config::TakeoverDetection::Off => protocol::ipc::TakeoverDetection::Off,
    }
}

/// `[input].repeat_mode` in IPC terms (ADR-006: one engine, chosen here).
fn repeat_mode(config: &config::Config) -> protocol::ipc::RepeatMode {
    match config.input.repeat_mode {
        config::RepeatMode::ReceiverNative => protocol::ipc::RepeatMode::ReceiverNative,
        config::RepeatMode::ReceiverSoftware => protocol::ipc::RepeatMode::ReceiverSoftware,
    }
}

/// Every capability off, for a session this build cannot drive.
///
/// `platform_probe::Capabilities` has no `Default` on purpose: a capability is a
/// claim, and the empty claim has to be written out.
fn no_capabilities() -> platform_probe::Capabilities {
    platform_probe::Capabilities {
        capture: false,
        inject: false,
        absolute_pointer: false,
        physical_hid_keys: false,
        text_clipboard: false,
        image_clipboard: false,
        native_repeat: false,
        software_repeat: false,
        receiver_takeover: false,
        displays_changed: false,
        emergency_hotkey: false,
    }
}

fn wire_session_kind(kind: platform_probe::SessionKind) -> protocol::wire::SessionKind {
    match kind {
        platform_probe::SessionKind::Windows => protocol::wire::SessionKind::Windows,
        platform_probe::SessionKind::X11 => protocol::wire::SessionKind::X11,
        platform_probe::SessionKind::Wayland => protocol::wire::SessionKind::Wayland,
    }
}

fn backend_kind(config: &config::Config) -> BackendKind {
    match config.platform.backend {
        config::Backend::Auto => BackendKind::Auto,
        config::Backend::X11 => BackendKind::X11,
        config::Backend::Wayland => BackendKind::Wayland,
    }
}

/// The addresses to dial: the configured peers plus every trusted peer's last known
/// address («адреса даёт сопряжение»).
fn dial_targets(config: &config::Config, trust: &TrustStore) -> Result<Vec<SocketAddr>, Failure> {
    let port = config.network.port_input;
    let mut addresses = Vec::new();
    for peer in &config.network.peers {
        let address: SocketAddr = peer
            .address
            .parse()
            .map_err(|error| Failure::Run(format!("peer address {}: {error}", peer.address)))?;
        addresses.push(address);
    }
    for peer in trust.active() {
        let Some(last) = peer.last_address.as_ref() else {
            continue;
        };
        match last.parse::<SocketAddr>() {
            Ok(address) => addresses.push(address),
            Err(_) => match last.parse::<std::net::IpAddr>() {
                Ok(ip) => addresses.push(SocketAddr::new(ip, port)),
                Err(error) => {
                    tracing::warn!(address = last.as_str(), %error, "unusable peer address");
                }
            },
        }
    }
    Ok(addresses)
}

/// Loads `trust.toml`, starting with an empty store when it is missing or damaged.
fn load_trust(paths: &Paths) -> Result<TrustStore, Failure> {
    let path = paths.trust_file();
    match TrustStore::load(&path) {
        Ok(identity::atomic::LoadResult::Missing) => Ok(TrustStore::new()),
        Ok(identity::atomic::LoadResult::Loaded(store)) => Ok(store),
        Ok(identity::atomic::LoadResult::Recovered {
            value,
            primary_error,
            backup,
        }) => {
            tracing::warn!(
                primary_error = primary_error.as_str(),
                backup = backup.display().to_string().as_str(),
                "trust.toml was damaged; the backup was loaded"
            );
            Ok(value)
        }
        Ok(identity::atomic::LoadResult::Corrupt { primary_error }) => {
            // «Если повреждены оба файла — дефолты, владелец не заявлен»: start
            // untrusted and stay local until the user pairs again.
            tracing::error!(
                primary_error = primary_error.as_str(),
                "trust.toml and its backup are unreadable; starting with no peers"
            );
            Ok(TrustStore::new())
        }
        Err(error) => Err(Failure::Run(error.to_string())),
    }
}

/// `peers`: list offline, or unpair through the running coordinator-aware core.
fn peers(args: &Args) -> Result<(), Failure> {
    init_logging(&args.paths);
    let paths = &args.paths;
    let identity_paths = IdentityPaths {
        data_dir: paths.data_dir().to_path_buf(),
        key_file: paths.identity_file(),
        trust_file: paths.trust_file(),
    };
    let (identity, _) = NodeIdentity::load_or_create(&identity_paths)?;
    let trust = load_trust(paths)?;

    let revoke = match args.rest.as_slice() {
        [] => None,
        [flag, id] if flag == "--revoke" => Some(id.clone()),
        _ => {
            return Err(Failure::Usage(
                "peers takes nothing or --revoke <node id>".to_owned(),
            ))
        }
    };

    if let Some(id) = revoke {
        let reference = command::PeerRef::new(id);
        // The running core owns trust, live pins and the shared layout CAS. Never
        // remove only trust offline and leave a stale computer in the stored map.
        if control_if_running(paths, &format!("revoke {reference}"))? {
            return Ok(());
        }
        return Err(Failure::Run(
            "start `bifrost run` before revoking a peer so the shared layout can be updated"
                .to_owned(),
        ));
    }

    println!("node {}", command::node_id_hex(&identity.node_id()));
    println!("fingerprint {}", identity.fingerprint_grouped());
    if trust.is_empty() {
        println!("no trusted peers");
        return Ok(());
    }
    for peer in &trust.peers {
        println!(
            "{} {} {} {}",
            if peer.is_active() { "peer" } else { "revoked" },
            command::node_id_hex(&peer.node_id),
            peer.display_name.as_str(),
            peer.last_address.as_deref().unwrap_or("-"),
        );
    }
    Ok(())
}

/// One request to a running core, when there may be none.
///
/// `Ok(true)`: a core answered (its reply was printed, and an `ERR` reply is a
/// [`Failure`]). `Ok(false)`: nothing is listening on the control endpoint, so the caller
/// does its own file-level work. A core that is there but does not answer in time is an
/// error for the caller — silently editing files under a stuck core would be worse.
fn control_if_running(paths: &Paths, line: &str) -> Result<bool, Failure> {
    let endpoint = ctl::endpoint(private_root(paths)?)
        .map_err(|error| format!("control endpoint: {error}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the runtime: {error}"))?;
    let reply = match runtime.block_on(async move {
        tokio::time::timeout(Duration::from_secs(5), ctl::request(&endpoint, line)).await
    }) {
        Err(_) => return Err(Failure::Run("the running core did not answer".to_owned())),
        // Nobody is listening: the endpoint is missing or refused the connection.
        Ok(Err(_)) => return Ok(false),
        Ok(Ok(reply)) => reply,
    };
    println!("{}", reply.trim_end());
    match ctl::Response::parse(&reply) {
        Ok(ctl::Response::Error { code, .. }) => Err(Failure::Run(code)),
        _ => Ok(true),
    }
}

/// The control line one `switch` invocation turns into.
///
/// Two spellings, one verb: `switch <peer>` keeps toggling on the state the core finds, while
/// `switch --to local|<peer>` names the destination (`ctl::Request::SwitchTo`). The former's
/// `--`-prefixed guard keeps a mistyped flag from being dialled as a peer id.
fn switch_line(arguments: &[String]) -> Result<String, Failure> {
    match arguments {
        [flag, target] if flag == "--to" && !target.trim().is_empty() => {
            Ok(format!("switch --to {target}"))
        }
        [peer] if !peer.starts_with("--") && !peer.trim().is_empty() => {
            Ok(format!("switch {peer}"))
        }
        _ => Err(Failure::Usage(
            "switch takes <peer> or --to local|<peer>".to_owned(),
        )),
    }
}

#[cfg(test)]
mod switch_cli_tests {
    use super::switch_line;

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn accepts_the_direction_and_the_legacy_toggle() {
        for (values, expected) in [
            (&["--to", "local"][..], "switch --to local"),
            (
                &["--to", "office desktop"][..],
                "switch --to office desktop",
            ),
            (&["desktop"][..], "switch desktop"),
        ] {
            assert_eq!(
                switch_line(&arguments(values)).ok().as_deref(),
                Some(expected)
            );
        }
        for values in [
            &[][..],
            &["--to"][..],
            &["--to", "  "][..],
            &["peer", "extra"][..],
            &["--local"][..],
        ] {
            assert!(
                switch_line(&arguments(values)).is_err(),
                "{values:?} is not a switch invocation"
            );
        }
    }
}

/// One request to a running core.
fn control(paths: &Paths, line: &str) -> Result<(), Failure> {
    init_logging(paths);
    let endpoint = ctl::endpoint(private_root(paths)?)
        .map_err(|error| format!("control endpoint: {error}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start the runtime: {error}"))?;
    // A full-rate-limit clipboard transfer reports its terminal result, not just enqueueing.
    let timeout = Duration::from_secs(if line.starts_with("clipboard-send ") {
        32
    } else {
        5
    });
    let reply = runtime.block_on(async move {
        tokio::time::timeout(timeout, ctl::request(&endpoint, line))
            .await
            .map_err(|_| "the running core did not answer".to_owned())?
            .map_err(|error| error.to_string())
    })?;
    println!("{}", reply.trim_end());
    match ctl::Response::parse(&reply) {
        Ok(ctl::Response::Error { code, .. }) => Err(Failure::Run(code)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod run_options_tests {
    use super::{validate_test_audio_dry, RunOptions};

    #[test]
    fn dev_capture_injected_is_explicit_and_off_by_default() {
        let parse = |arguments: &[&str]| {
            let arguments = arguments
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect::<Vec<_>>();
            RunOptions::parse(&arguments, false).unwrap_or_else(|_| panic!("valid run options"))
        };
        assert!(!parse(&[]).dev_capture_injected);
        assert!(parse(&["--dev-capture-injected"]).dev_capture_injected);
        assert!(!parse(&[]).test_audio_dry);
    }

    #[test]
    fn test_audio_dry_requires_debug_dry_input_and_explicit_root() {
        assert!(validate_test_audio_dry(false, false, false, false).is_ok());
        assert!(validate_test_audio_dry(true, true, true, true).is_ok());
        assert!(validate_test_audio_dry(true, false, true, true).is_err());
        assert!(validate_test_audio_dry(true, true, false, true).is_err());
        assert!(validate_test_audio_dry(true, true, true, false).is_err());
        let arguments = vec!["--test-audio-dry".to_owned()];
        assert!(RunOptions::parse(&arguments, true).is_err());
        let arguments = vec!["--test-audio-dry".to_owned(), "--dry-inject".to_owned()];
        assert!(RunOptions::parse(&arguments, false).is_err());
        assert_eq!(
            RunOptions::parse(&arguments, true).is_ok(),
            cfg!(debug_assertions),
        );
    }
}

#[cfg(test)]
mod listen_heal_tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// A fresh `--root`-shaped tree with a valid `config.toml`, after the pattern in
    /// `ownership_store` and `layout_store`. No NIC is ever enumerated here.
    fn temp_paths(label: &str) -> (Paths, config::Config) {
        let root = std::env::temp_dir().join(format!(
            "bifrost-listen-heal-{}-{}-{label}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let paths = Paths::new(
            root.join("config"),
            root.join("data"),
            root.join("state"),
            Some(root.join("run")),
        );
        std::fs::create_dir_all(paths.config_dir()).expect("a temporary config directory");

        let mut config = config::Config::default();
        config.network.listen_address = "192.168.1.37".to_owned();
        config.network.listen_adapter = Some("Ethernet 6".into());
        config.node.display_name = "listen heal test".to_owned();
        config.save(paths.config_file()).expect("a writable config");
        let config = config::Config::load(paths.config_file()).expect("a loadable config");
        (paths, config)
    }

    fn candidate(name: &str, address: Ipv4Addr) -> config::Candidate {
        config::Candidate {
            name: name.to_owned(),
            adapter_id: Some(name.to_owned()),
            address,
            index: 1,
            prefix_len: 24,
            is_up: true,
            has_default_route: false,
        }
    }

    #[test]
    fn an_adopted_address_is_persisted_and_every_other_field_survives() {
        let (paths, mut config) = temp_paths("adopted");
        let before = std::fs::read(paths.config_file()).expect("the original config bytes");
        let mut expected = config.clone();
        let healed = Ipv4Addr::new(192, 168, 1, 38);
        let candidates = [candidate("Ethernet 6", healed)];

        assert_eq!(
            heal_stored_listen(&paths, &mut config, &candidates).expect("the only replacement"),
            Some(healed)
        );
        assert_ne!(
            std::fs::read(paths.config_file()).expect("the rewritten config"),
            before
        );

        expected.network.listen_address = healed.to_string();
        let persisted = config::Config::load(paths.config_file()).expect("the healed config");
        assert_eq!(persisted, expected);
        assert_eq!(config.network.listen_address, healed.to_string());
    }

    #[test]
    fn legacy_address_is_pinned_only_after_observing_the_exact_address() {
        let (paths, mut config) = temp_paths("legacy");
        config.network.listen_adapter = None;
        config.save(paths.config_file()).unwrap();
        let other = candidate("Wi-Fi", Ipv4Addr::new(192, 168, 1, 42));
        assert!(heal_stored_listen(&paths, &mut config, &[other]).is_err());
        let original = candidate("Ethernet 6", Ipv4Addr::new(192, 168, 1, 37));
        assert_eq!(
            heal_stored_listen(&paths, &mut config, &[original]).unwrap(),
            None
        );
        let persisted = config::Config::load(paths.config_file()).unwrap();
        assert_eq!(
            persisted.network.listen_adapter.as_deref(),
            Some("Ethernet 6")
        );
        assert_eq!(persisted.network.listen_address, "192.168.1.37");
    }

    #[test]
    fn startup_refresh_never_overwrites_a_concurrent_user_selection() {
        let (paths, mut config) = temp_paths("concurrent");
        config::lock::update_locked(&paths.config_file(), |c| {
            c.network.listen_address = "192.168.1.11".into();
            c.network.listen_adapter = Some("Wi-Fi".into());
        })
        .unwrap();
        let next = candidate("Ethernet 6", Ipv4Addr::new(192, 168, 1, 38));
        assert!(heal_stored_listen(&paths, &mut config, &[next]).is_err());
        let saved = config::Config::load(paths.config_file()).unwrap();
        assert_eq!(saved.network.listen_address, "192.168.1.11");
        assert_eq!(saved.network.listen_adapter.as_deref(), Some("Wi-Fi"));
    }

    #[test]
    fn an_unavailable_address_names_every_adapter_in_the_error() {
        let (paths, mut config) = temp_paths("unavailable");
        let candidates = [
            candidate("Ethernet 6", Ipv4Addr::new(192, 168, 1, 38)),
            candidate("Ethernet 6", Ipv4Addr::new(192, 168, 1, 39)),
            candidate("Tailscale", Ipv4Addr::new(192, 168, 1, 40)),
        ];

        let error = heal_stored_listen(&paths, &mut config, &candidates)
            .expect_err("two physical replacements must refuse to choose");
        for expected in [
            "192.168.1.38 (Ethernet 6)",
            "192.168.1.39 (Ethernet 6)",
            "192.168.1.40 (Tailscale)",
        ] {
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn a_live_configured_address_leaves_the_config_file_untouched() {
        let (paths, mut config) = temp_paths("live");
        let before = std::fs::read(paths.config_file()).expect("the original config bytes");
        let candidates = [candidate("Ethernet 6", Ipv4Addr::new(192, 168, 1, 37))];

        assert_eq!(
            heal_stored_listen(&paths, &mut config, &candidates).expect("no heal needed"),
            None
        );
        assert_eq!(
            std::fs::read(paths.config_file()).expect("the config bytes"),
            before
        );
        assert_eq!(config.network.listen_address, "192.168.1.37");
    }
}
