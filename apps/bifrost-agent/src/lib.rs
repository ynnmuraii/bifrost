//! `bifrost-agent` — the input agent: capture, suppression, injection, the pressed
//! ledger and the watchdog. It creates no network sockets (`docs/03-architecture.md`,
//! agent rule 1: no TCP/UDP, enforced by [`netguard`] at run time and by
//! `tests/no_network.rs` in CI) and is spawned only by the core, as the separate process
//! `bifrost agent …` (the executable is `apps/bifrost`; this crate is its
//! `agent` role, [`run_agent`]).
//!
//! # How core finds it
//!
//! Core creates the local IPC endpoint before spawning this process and passes the
//! endpoint in `--ipc-endpoint`; the 32-byte launch token goes through a private
//! file named by `--token-file`, never through `argv` or the environment
//! («не в argv и не в env (видны через `ps`/Process Explorer)»). The file is read
//! once and deleted. The agent connects, the first frame must be `AgentAttach`,
//! and the token in it is compared against the file.
//!
//! # Modes
//!
//! `--dry-inject` is the smoke/diagnostic mode: the backend is still selected and
//! reported truthfully, but no OS input path is touched — no capture hooks and no
//! injection; `Inject` commands are logged with their batch shape instead. It is
//! what lets the end-to-end transition be exercised without a human at the
//! keyboard (see `docs/work/e2-slice-procedure.md`).

mod activity;
mod backend;
mod clipboard_wire;
mod cues;
mod displays;
mod events;
mod game_guard;
mod keyboard;
mod launch;
pub mod netguard;
mod repeat;
mod session;
mod takeover;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

/// The framed-IPC version this agent speaks (`AgentFrame.major`/`minor`).
const FRAME_MAJOR: u32 = protocol::limits::PROTOCOL_MAJOR;
const FRAME_MINOR: u32 = protocol::limits::PROTOCOL_MINOR;

#[derive(Debug)]
struct Args {
    /// `\\.\pipe\…` name on Windows, socket path on Unix; core chose it.
    ipc_endpoint: String,
    /// File holding the 32 launch-token bytes; deleted on read.
    token_file: PathBuf,
    /// No OS capture hooks, no `SendInput`: `Inject` is logged instead.
    dry_inject: bool,
    /// Test aid: emit this many synthetic key edges after `BeginCapture(REMOTE)`.
    dry_input_events: usize,
    /// Test aid: walk the synthetic pointer across this node's right edge and back.
    ///
    /// The edge trigger needs a pointer that *moves* in `Local`, which no OS call is
    /// involved in for a dry session, so this emits a fixed pattern in the node's logical
    /// space: right from x = 1600 to 1960 (crossing a 1920-wide display at the right
    /// edge), a one-second pause, then left back to 1200 and a two-second pause. It needs
    /// a display that covers those coordinates — the smoke uses the
    /// `[[topology.displays]]` snapshot, which is exactly what core falls back to when
    /// the agent reports nothing.
    dry_motion: bool,
    /// Report one synthetic monitor from dry mode for multi-core tests.
    dry_displays: bool,
    /// Test aid: a clipboard made of two files, so the whole clipboard path can be driven
    /// without a desktop. `<dir>/in.txt` is the outside world copying something (a local
    /// user copy), `<dir>/out.txt` is what this node's selection holds afterwards. Without
    /// it a dry agent has no clipboard at all and says so.
    dry_clipboard_dir: Option<PathBuf>,
    /// Where the rotating log file goes (`<logs>/bifrost-agent.log`), given by core.
    ///
    /// This binary does not read `config.toml` (it is core's file), so the directory is an
    /// argument; without it the agent logs to stderr alone, which is what a hand-started one
    /// wants anyway.
    logs_dir: Option<PathBuf>,
    /// Core-authorized development opt-in to capture external SendInput events.
    dev_capture_injected: bool,
}

const USAGE: &str = "\
bifrost agent — input agent (internal; spawned by `bifrost run`)

USAGE:
    bifrost agent --ipc-endpoint <name|path> --token-file <path> [--dry-inject]
                        [--dev-capture-injected] [--dry-displays]

OPTIONS:
    --ipc-endpoint <spec>    local IPC endpoint core created for this launch
    --token-file <path>      file with the 32-byte launch token (deleted on read)
    --dry-inject             no capture hooks and no injection; log Inject instead
    --dry-input-events <n>   with --dry-inject: emit n synthetic key edges (smoke aid)
    --dry-motion             with --dry-inject: walk the pointer over the right edge and back
    --dry-clipboard-dir <p>  with --dry-inject: a clipboard of in.txt/out.txt under <p>
    --dry-displays          with --dry-inject: report one synthetic 1920×1080 monitor
    --logs-dir <path>        write bifrost-agent.log there besides stderr
    --dev-capture-injected  development-only: capture externally injected input
";

fn parse_args(argv: Vec<String>) -> Result<Args, String> {
    let mut ipc_endpoint = None;
    let mut token_file = None;
    let mut dry_inject = false;
    let mut dry_input_events = 0usize;
    let mut dry_displays = false;
    let mut dry_motion = false;
    let mut dry_clipboard_dir = None;
    let mut logs_dir = None;
    let mut dev_capture_injected = false;
    let mut args = argv.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--ipc-endpoint" => {
                ipc_endpoint = Some(args.next().ok_or("--ipc-endpoint needs a value")?);
            }
            "--token-file" => {
                token_file = Some(PathBuf::from(
                    args.next().ok_or("--token-file needs a value")?,
                ));
            }
            "--dry-inject" => dry_inject = true,
            "--dev-capture-injected" => dev_capture_injected = true,
            "--dry-displays" => dry_displays = true,
            "--dry-motion" => dry_motion = true,
            "--dry-clipboard-dir" => {
                dry_clipboard_dir = Some(PathBuf::from(
                    args.next().ok_or("--dry-clipboard-dir needs a value")?,
                ));
            }
            "--logs-dir" => {
                logs_dir = Some(PathBuf::from(
                    args.next().ok_or("--logs-dir needs a value")?,
                ));
            }
            "--dry-input-events" => {
                let value = args.next().ok_or("--dry-input-events needs a value")?;
                dry_input_events = value
                    .parse()
                    .map_err(|_| format!("--dry-input-events: {value} is not a number"))?;
            }
            other => return Err(format!("unknown argument {other:?}\n\n{USAGE}")),
        }
    }

    if dry_displays && !dry_inject {
        return Err(format!("--dry-displays needs --dry-inject\n\n{USAGE}"));
    }
    if dry_clipboard_dir.is_some() && !dry_inject {
        // Reporting the mistake beats starting a real session that silently ignores it.
        return Err(format!("--dry-clipboard-dir needs --dry-inject\n\n{USAGE}"));
    }

    Ok(Args {
        ipc_endpoint: ipc_endpoint.ok_or("--ipc-endpoint is required")?,
        token_file: token_file.ok_or("--token-file is required")?,
        dry_inject,
        dry_input_events,
        dry_motion,
        dry_clipboard_dir,
        logs_dir,
        dry_displays,
        dev_capture_injected,
    })
}

/// Starts the logger: stderr, plus `<logs>/bifrost-agent.log` when core handed a directory.
///
/// stdout stays free for any future stdio channel, and the logs of this process are never the
/// place for key usages («Никогда: нажатия клавиш»). The rotation sizes are `[log]`'s defaults
/// (5 MiB, 5 files): the agent does not read `config.toml`, and a log file that rotates at the
/// documented size is worth more than a flag nobody would set.
fn init_logging(logs_dir: Option<&std::path::Path>) {
    let sink = logs_dir.and_then(|dir| logging::file_sink(dir, "bifrost-agent", 5, 5));
    let filter = tracing_subscriber::EnvFilter::try_from_env("BIFROST_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // Same rule as core: colour is for the stderr terminal, never for the file
    // (`logging::subscriber`), whose reader is usually a parser.
    logging::init(
        filter,
        sink.clone().map(logging::file_writer),
        std::io::stderr().is_terminal(),
    );
}

/// Runs the agent role. `args` is argv after `bifrost agent`; the returned code is the
/// process exit code (0 clean stop, 1 failure, 2 usage, 70 the no-network guard fired).
pub fn run_agent(args: Vec<String>) -> ExitCode {
    // Arguments first: `--logs-dir` is part of what the logger needs, and a bad argument is
    // reported on stderr whether or not a file is open.
    let args = match parse_args(args) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("bifrost agent: {message}");
            return ExitCode::from(2);
        }
    };
    init_logging(args.logs_dir.as_deref());
    if args.dev_capture_injected {
        tracing::warn!("dev: capturing externally injected input");
    }
    // Every process of the one executable has the same file name in a task list; the first
    // line of each role's log says which one this is.
    tracing::info!(
        role = "agent",
        pid = std::process::id(),
        endpoint = args.ipc_endpoint.as_str(),
        dry_inject = args.dry_inject,
        "bifrost agent starting"
    );
    // Rule 1 (no network sockets), checked now — which catches anything inherited from the
    // parent — and then every few seconds for as long as the agent lives.
    if let Err(violation) = netguard::start() {
        tracing::error!(%violation, "agent network guard failed");
        eprintln!("bifrost agent: {violation}");
        return ExitCode::from(netguard::EXIT_CODE);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("bifrost agent: cannot start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(session::run(&args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %error, "agent stopped");
            ExitCode::FAILURE
        }
    }
}
