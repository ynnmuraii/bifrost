//! The window's half, driven against two real cores.
//!
//! `cargo test -p bifrost-gui` never opens a window: the view model is a struct literal and
//! `apply` is a pure fold, which is what the rest of the suite checks. This file is the other
//! half of that claim — the same [`Bridge`] the window owns (`apps/bifrost-gui/src/app.rs`), two
//! real `bifrost-core run` processes with the dry agent, and no display, no GPU and no network
//! beyond loopback. It is the GUI's counterpart of `apps/bifrost-core/tests/gui_channel.rs`: that
//! one speaks `GuiFrame` to two cores and asserts the contract; this one drives the *window*
//! — `boot`, the client thread with its own 2 s reconnect loop, `dispatch` and `pump` — and
//! asserts what the owner would see on the four screens.
//!
//! What it covers, in the order the owner meets them:
//!
//! * the status screen of a working pair: «Служба работает», both computers in the
//!   status and in the layout document, this computer owning input;
//! * the owner's first layout Apply after restoring revision 1: the link reaches both windows,
//!   listing pending edits leaves it applied, and a stale follower edit is refused;
//! * the pairing wizard: the address core pushes, the same six digits on both screens, both
//!   users confirming, both `trust.toml` records are written and the live link appears in each
//!   window without restarting either core;
//! * «Взять управление» on the follower, watched on its own status screen.
//!
//! Every wait is event-driven with a deadline and a message naming what was seen, never a
//! sleep that is hoped to be long enough.

use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bifrost_gui::view_model::{boot_with_program, stop_core, Action, Bridge, CliArgs, ViewModel};

/// How long any one state the window has to reach may take.
///
/// Two cores, two agents and a TLS handshake on a shared CI runner: the same 20 s
/// `bifrost-core`'s own harness allows, and a wait that runs out says what the window showed.
const DEADLINE: Duration = Duration::from_secs(20);

/// How long between two frames while waiting. The window redraws every 250 ms.
const FRAME: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------- one test at a time

/// Serialises the scenarios in this binary.
///
/// Each one runs two cores and two agents, and a two-core runner would otherwise have four
/// processes per test at once. A test that panics while holding the lock must not poison the
/// rest of the run.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------- the binary

/// The `bifrost` executable, which is every role: the daemon these tests start, its
/// agent, and the one the window itself starts through `boot_with_program`.
///
/// It is resolved from the environment first and from the layout last, because the layout is
/// not stable: cargo does not put this test's own executable at a fixed depth — it is
/// `target/debug/deps/cores-<hash>` under the classic layout and
/// `target/debug/build/bifrost-gui/<hash>/out/cores-<hash>` under cargo 1.100, where two
/// levels up is a build directory with no `bifrost` in it.
///
/// 1. `CARGO_BIN_EXE_bifrost`, the exact path cargo built. Only the package that owns the
///    binary gets it and that is not this one, so it is normally absent — kept because it is
///    right whenever it is there.
/// 2. `BIFROST_BIN`, the project's own convention (`apps/bifrost-core/src/audio/supervisor.rs`),
///    which `.github/workflows/ci.yml` already sets for both of its test steps.
/// 3. The profile directory above this executable — the nearest ancestor named `debug` or
///    `release`, which is where `cargo build --workspace` puts `bifrost` under either layout.
fn bifrost() -> PathBuf {
    let name = if cfg!(windows) {
        "bifrost.exe"
    } else {
        "bifrost"
    };
    let path = if let Some(path) = option_env!("CARGO_BIN_EXE_bifrost") {
        PathBuf::from(path)
    } else if let Some(path) = std::env::var_os("BIFROST_BIN") {
        PathBuf::from(path)
    } else {
        let exe = std::env::current_exe().expect("this test's own path");
        exe.ancestors()
            .find_map(|directory| {
                let profile = directory.file_name()?.to_str()?;
                matches!(profile, "debug" | "release").then(|| directory.join(name))
            })
            .unwrap_or_else(|| {
                exe.parent()
                    .and_then(Path::parent)
                    .expect("target/debug above target/debug/deps")
                    .join(name)
            })
    };
    assert!(
        path.is_file(),
        "{} is missing: run `cargo build --workspace` first — it is what puts `bifrost` \
         in target/debug, next to this test — or set BIFROST_BIN to the built executable",
        path.display()
    );
    path
}

/// A directory no other test of this run shares, under the system temporary directory.
fn unique_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let dir = std::env::temp_dir().join(format!(
        "bifrost-gui-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temporary directory");
    dir
}

/// `count` ports nothing is listening on.
///
/// The listeners are held open until the last port is read, so two calls cannot hand back the
/// same number: a node whose `port_input` and `port_clipboard` collide fails to bind its
/// second listener, and the suite would fail for a reason that has nothing to do with the
/// window.
fn free_ports(count: usize) -> Vec<u16> {
    let listeners: Vec<TcpListener> = (0..count)
        .map(|_| TcpListener::bind("127.0.0.1:0").expect("a free port"))
        .collect();
    listeners
        .iter()
        .map(|listener| listener.local_addr().expect("local address").port())
        .collect()
}

// ---------------------------------------------------------------- two cores on loopback

/// One running `bifrost-core run`, with the dry agent, killed when the test is done with it.
struct Core {
    root: PathBuf,
    log: PathBuf,
    child: Child,
}

impl Core {
    /// Starts the daemon with its own log beside its own root.
    fn start(root: PathBuf, label: &str, report_displays: bool) -> Core {
        let log = root.join(format!("{label}.log"));
        let out = std::fs::File::create(&log).expect("log file");
        let err = out.try_clone().expect("log file");
        let mut command = Command::new(bifrost());
        command
            .arg("--root")
            .arg(&root)
            .args(["run", "--dry-inject", "--dry-input-events", "4"]);
        if report_displays {
            command.arg("--dry-displays");
        }
        let child = command
            .stdout(Stdio::from(out))
            .stderr(Stdio::from(err))
            .spawn()
            .expect("bifrost-core starts");
        Core { root, log, child }
    }

    /// Waits until an empty agent report has already driven a topology rebuild.
    fn wait_for_empty_report_rebuild(&self) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let log = std::fs::read_to_string(&self.log).expect("core log");
            if let Some(report) = log.find("agent display report displays=0") {
                let after_report = &log[report..];
                let assembled = after_report.find("layout document assembled");
                let unusable = after_report.find("layout document unusable");
                if assembled.is_some() || unusable.is_some() {
                    assert!(
                        assembled.is_some_and(|assembled| {
                            unusable.is_none_or(|unusable| assembled < unusable)
                        }),
                        "an empty display report discarded the configured topology:\n{after_report}"
                    );
                    return;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the core did not report/rebuild its empty display set:\n{log}"
            );
            std::thread::sleep(FRAME);
        }
    }

    /// Kills the daemon and reaps it. Idempotent, so `Drop` may run after a caller stopped it.
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Two cores with their own roots, their own ports and their own config directories.
struct Lab {
    dir: PathBuf,
    a: Core,
    b: Core,
    a_id: String,
    b_id: String,
}

impl Lab {
    /// Two cores that are already paired, the way a working pair looks: the left computer
    /// claims on startup and owns input, the right one may own but does not claim.
    fn linked(label: &str) -> Lab {
        Lab::start(label, true, false, true)
    }
    /// A linked pair whose dry agents report no displays, exercising the configured fallback.
    fn linked_without_agent_displays(label: &str) -> Lab {
        Lab::start(label, true, false, false)
    }

    /// The coordinator restored revision 1; the follower starts with no applied document.
    fn restored_owner_layout(label: &str) -> Lab {
        Lab::start(label, true, true, true)
    }

    /// Two cores with no trust at all — what the pairing wizard starts from.
    fn unpaired(label: &str) -> Lab {
        Lab::start(label, false, false, true)
    }

    fn start(label: &str, pair_first: bool, owner_only_layout: bool, report_displays: bool) -> Lab {
        let dir = unique_dir(label);
        let a_root = dir.join("a");
        let b_root = dir.join("b");
        for root in [&a_root, &b_root] {
            std::fs::create_dir_all(root.join("config")).expect("config directory");
        }
        let ports = free_ports(4);
        write_config(&a_root, ports[0], ports[1], "left", true);
        write_config(&b_root, ports[2], ports[3], "right", false);
        if pair_first {
            // The CLI's own ceremony, before either core runs: a link is only ever dialled
            // from the peers read at startup (`ManagerConfig.peers`), so a pair that has to be
            // linked has to be paired first.
            pair(&a_root, &b_root, ports[0], ports[2]);
        }
        // `peers` loads-or-creates the identity, so the ids are the ones the cores will use.
        let a_id = node_id(&a_root);
        let b_id = node_id(&b_root);
        if pair_first {
            if owner_only_layout {
                write_topology(&a_root, &b_id, false);
                write_topology_revision(&b_root, &a_id, false, 0, "", 0, "");
            } else {
                write_topology(&a_root, &b_id, true);
                write_topology(&b_root, &a_id, true);
            }
        }
        Lab {
            dir,
            a: Core::start(a_root, "a", report_displays),
            b: Core::start(b_root, "b", report_displays),
            a_id,
            b_id,
        }
    }

    fn a_root(&self) -> &Path {
        &self.a.root
    }

    fn b_root(&self) -> &Path {
        &self.b.root
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        // The daemons hold their own logs open, so they go before the directory can on
        // Windows. The directory itself goes only when the test passed: a failure keeps its
        // logs, and the message a reader gets points at them.
        self.a.stop();
        self.b.stop();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// The base configuration of one node, in the shape `bifrost-core`'s own harness writes.
fn write_config(root: &Path, port: u16, clipboard_port: u16, name: &str, claim_on_startup: bool) {
    let document = format!(
        "config_version = 2\n\
         \n\
         [node]\n\
         display_name = \"{name}\"\n\
         can_own = true\n\
         claim_on_startup = {claim_on_startup}\n\
         \n\
         [network]\n\
         listen_address = \"127.0.0.1\"\n\
         port_input = {port}\n\
         port_clipboard = {clipboard_port}\n\
         max_members = 3\n\
         \n\
         [input]\n\
         require_emergency_hotkey = false\n\
         \n\
         [log]\n\
         level = \"info\"\n",
    );
    std::fs::write(root.join("config/config.toml"), document).expect("configuration");
}

/// A revision-one workspace with one display per computer and an optional shared edge.
fn write_topology(root: &Path, peer: &str, with_link: bool) {
    write_topology_revision(root, peer, with_link, 1, "self", 1, "self");
}

/// A workspace snapshot whose applied pair is explicit; revision zero still seeds both displays.
fn write_topology_revision(
    root: &Path,
    peer: &str,
    with_link: bool,
    revision: u64,
    author: &str,
    max_seen_revision: u64,
    max_seen_author: &str,
) {
    let path = root.join("config/config.toml");
    let mut document = std::fs::read_to_string(&path).expect("configuration");
    document.push_str(&format!(
        "\n\
         [topology]\n\
         revision = {revision}\n\
         author = \"{author}\"\n\
         max_seen_revision = {max_seen_revision}\n\
         max_seen_author = \"{max_seen_author}\"\n\
         \n\
         [[topology.displays]]\n\
         node = \"self\"\n\
         id = \"dry-0\"\n\
         logical = [0.0, 0.0, 1920.0, 1080.0]\n\
         primary = true\n\
         \n\
         [[topology.displays]]\n\
         node = \"peer:{peer}\"\n\
         id = \"dry-0\"\n\
         logical = [0.0, 0.0, 1920.0, 1080.0]\n\
         primary = true\n"
    ));
    if with_link {
        document.push_str(&format!(
            "\n\
             [[topology.links]]\n\
             id = \"right-to-left\"\n\
             bidirectional = true\n\
             \n\
             [topology.links.from]\n\
             node = \"self\"\n\
             display = \"dry-0\"\n\
             edge = \"right\"\n\
             start = 0.0\n\
             end = 1080.0\n\
             \n\
             [topology.links.to]\n\
             node = \"peer:{peer}\"\n\
             display = \"dry-0\"\n\
             edge = \"left\"\n\
             start = 0.0\n\
             end = 1080.0\n"
        ));
    }
    std::fs::write(&path, document).expect("topology document");
}

/// Pairs two roots through the CLI's own ceremony, answering «y» on both sides.
///
/// `apps/bifrost-core/tests/common/mod.rs::pair` is the same sequence, and that module is in
/// another package, so it cannot be imported: the opener prints the address and waits, the
/// dialer types it, and each side answers «yes» to the six digits. The wait for the opener's
/// own line is deliberate — a fixed pause loses that race on a loaded machine, and the dialer
/// then arrives before the listener is up.
fn pair(a_root: &Path, b_root: &Path, a_port: u16, b_port: u16) {
    let listen = format!("127.0.0.1:{b_port}");
    let mut opener = Command::new(bifrost())
        .arg("--root")
        .arg(b_root)
        .args(["pair", "--open", "--listen", listen.as_str()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the opener starts");
    opener
        .stdin
        .take()
        .expect("the opener's stdin")
        .write_all(b"y\n")
        .expect("the opener is answered");

    let opener_stdout = opener.stdout.take().expect("the opener's stdout");
    let opened = Arc::new(Mutex::new(String::new()));
    let (announced_tx, announced_rx) = std::sync::mpsc::channel();
    let reader = {
        let text = Arc::clone(&opened);
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(opener_stdout).lines() {
                let Ok(line) = line else { break };
                let mut collected = text.lock().expect("the opener's output");
                collected.push_str(&line);
                collected.push('\n');
                drop(collected);
                if line.contains("waiting for a peer to dial") {
                    let _ = announced_tx.send(());
                }
            }
        })
    };
    announced_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the pairing window must open before the other side dials it");

    let dial = format!("127.0.0.1:{b_port}");
    let mut dialer = Command::new(bifrost())
        .arg("--root")
        .arg(a_root)
        .args(["pair", "--dial", dial.as_str()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the dialer starts");
    dialer
        .stdin
        .take()
        .expect("the dialer's stdin")
        .write_all(b"y\n")
        .expect("the dialer is answered");

    let dialed = dialer.wait_with_output().expect("the dialer finishes");
    let status = opener.wait().expect("the opener finishes");
    let _ = reader.join();
    let text = format!(
        "{}{}",
        opened.lock().expect("the opener's output"),
        String::from_utf8_lossy(&dialed.stdout)
    );
    assert!(
        text.matches("paired with").count() == 2,
        "both sides must pair:\n{text}\n{}",
        String::from_utf8_lossy(&dialed.stderr)
    );
    assert!(status.success(), "the opener must exit cleanly");

    // Both records carry an address a restart can dial: the dialer typed the opener's, and
    // the opener learned the dialer's from `PairHello.listen_port` — the port the dialer
    // really listens on, not the documented default.
    let a_trust = std::fs::read_to_string(a_root.join("config/trust.toml")).expect("trust");
    let b_trust = std::fs::read_to_string(b_root.join("config/trust.toml")).expect("trust");
    assert!(
        a_trust.contains(&format!("127.0.0.1:{b_port}")),
        "the dialer must record the opener's port:\n{a_trust}"
    );
    assert!(
        b_trust.contains(&format!("127.0.0.1:{a_port}")),
        "the opener must record the dialer's own port:\n{b_trust}"
    );
}

/// One node's own id, from the `peers` subcommand (`node <64 hex>`).
fn node_id(root: &Path) -> String {
    let output = Command::new(bifrost())
        .arg("--root")
        .arg(root)
        .arg("peers")
        .output()
        .expect("`bifrost-core peers` runs");
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.strip_prefix("node ").map(str::trim).map(str::to_owned))
        .unwrap_or_else(|| panic!("no node id in `bifrost-core peers`:\n{text}"))
}

/// One control-channel request to a running core, retried as that CLI is retried.
///
/// The reply is one line (`OK focus=… members=… owner=…`); a failure to read it is a
/// transport flake, not an FSM one.
fn ctl(root: &Path, request: &str) -> String {
    let mut last = String::new();
    for attempt in 0..5 {
        let output = Command::new(bifrost())
            .arg("--root")
            .arg(root)
            .args(request.split(' '))
            .output()
            .expect("the control channel answers");
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if stdout.starts_with("OK ") {
            return stdout;
        }
        last = if stdout.is_empty() {
            String::from_utf8_lossy(&output.stderr).trim().to_owned()
        } else {
            stdout
        };
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    panic!(
        "`bifrost-core {request}` never answered for {}: {last}",
        root.display()
    );
}

/// How many links a running core holds, from its own control channel.
///
/// This is the number the window's `Status.members` carries, read from the process instead of
/// from the window's copy of it.
fn links(root: &Path) -> usize {
    let reply = ctl(root, "status");
    reply
        .split(' ')
        .find_map(|token| token.strip_prefix("members="))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no members= in `bifrost-core status`: {reply}"))
}

// ---------------------------------------------------------------- the window

/// A window on `root`, built exactly as `GuiApp::new` builds it.
///
/// `boot` resolves `config/`, `data/`, `state/` and `run/` from `--root`, finds the GUI
/// endpoint of that core and opens the client thread with its own 2 s reconnect loop; the
/// `Bridge` is what the window then owns and draws.
fn bridge_for(root: &Path) -> Bridge {
    let (view, client) = boot_with_program(
        CliArgs::parse(["--root".to_owned(), root.display().to_string()]),
        bifrost(),
    );
    Bridge::new(view, client)
}

/// Pumps the window until `ready` answers, or fails saying what the window showed.
///
/// One iteration is one frame: drain the client, age the request deadlines, look at the
/// state. Nothing here sleeps and hopes — a wait has a deadline and a message.
fn wait_for<T>(
    bridge: &mut Bridge,
    what: &str,
    mut ready: impl FnMut(&ViewModel) -> Option<T>,
) -> T {
    let deadline = Instant::now() + DEADLINE;
    loop {
        bridge.pump();
        bridge.view_mut().tick(Instant::now());
        if let Some(value) = ready(bridge.view()) {
            return value;
        }
        if Instant::now() >= deadline {
            let view = bridge.view();
            panic!(
                "{what}: not within {DEADLINE:?}. The window showed: endpoint={:?}, \
                 connection={:?}, status={:?}, pairing={:?}, outcome={:?}, log={:?}",
                view.endpoint, view.connection, view.status, view.pairing, view.outcome, view.log,
            );
        }
        std::thread::sleep(FRAME);
    }
}

/// How many of the window's log lines mention `needle`.
fn count_lines(view: &ViewModel, needle: &str) -> usize {
    view.log.iter().filter(|line| line.contains(needle)).count()
}

/// A file's text, once the process that owns it has put the expected content there.
///
/// A core writes `trust.toml` through `config::save::save_atomic`, which renames the old file
/// to `.bak` before the new one takes its place, and the window's `OpResult` for
/// `PairingAnswer` can reach the test before that write is on disk. So a single read can land
/// in the gap between the two renames, or before the write at all, and neither is a failure of
/// anything this test is about: the wait is bounded, and a wait that runs out says what the
/// file held.
fn read_when_ready(path: &Path, what: &str, ready: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + DEADLINE;
    loop {
        // What the file held, for the panic below: the read itself is the loop's only work,
        // so there is nothing to carry between turns.
        let last = match std::fs::read_to_string(path) {
            Ok(text) if ready(&text) => return text,
            Ok(text) => format!("it holds:\n{text}"),
            Err(error) => error.to_string(),
        };
        if Instant::now() >= deadline {
            panic!(
                "{what}: {} never held it within {DEADLINE:?} — {last}",
                path.display()
            );
        }
        std::thread::sleep(FRAME);
    }
}

/// Why this host cannot own input, when it cannot.
///
/// A host with no session at all — a headless Linux runner — has no X display and no Wayland
/// compositor, so the agent advertises no capabilities, core refuses to take ownership, and
/// the status screen's own «Ограничения и деградации» block says so. That is the product
/// behaving correctly on a machine that cannot be a KVM, and it is not what this test is
/// about: it is reported, with what to do about it, instead of being asserted away.
fn missing_session(status: &protocol::ipc::Status) -> Option<&'static str> {
    let absent = |bit: &str| {
        status
            .capabilities_unavailable
            .iter()
            .any(|name| name == bit)
    };
    (absent("CAPTURE") || absent("INJECT")).then_some(
        "this host advertises no capture/inject capability, so no node may own input here: a \
         headless Linux runner has no session, and `.github/workflows/ci.yml` runs this suite \
         under `xvfb-run` for exactly this reason",
    )
}

// ---------------------------------------------------------------- the scenarios

/// The status screen of a working pair, built from what core pushes and nothing else.
#[test]
fn the_status_screen_holds_the_linked_workspace() {
    let _serial = serial();
    let lab = Lab::linked_without_agent_displays("status");
    // Make the empty dry-agent report happen before the GUI connects, so this exercises the
    // snapshot fallback rather than depending on which startup message wins the race.
    lab.a.wait_for_empty_report_rebuild();
    lab.b.wait_for_empty_report_rebuild();
    let mut window = bridge_for(lab.a_root());

    // The client thread connects on its own, and a fresh link asks for `Status` **and**
    // `TopologyDoc` (§4 of the build spec): nothing here sends a request to get them.
    wait_for(&mut window, "the window to reach the core", |view| {
        (view.connection_label() == "Служба работает").then_some(())
    });

    // «Подключиться снова» is one of the two buttons that need no request of their own: it
    // goes through the client half, which drops the link and dials again.
    let before = count_lines(window.view(), "Служба работает");
    assert!(
        window.client().connect_again(),
        "the client thread is alive"
    );
    wait_for(&mut window, "the client to dial the core again", |view| {
        (count_lines(view, "Служба работает") > before).then_some(())
    });

    // Peer formation precedes the asynchronous startup claim. A linked follower snapshot is
    // valid intermediate state, not the status this scenario is asserting.
    let status = wait_for(
        &mut window,
        "the linked workspace's startup ownership",
        |view| {
            view.status
                .as_ref()
                .filter(|status| {
                    !status.members.is_empty()
                        && (status.is_owner || missing_session(status).is_some())
                })
                .cloned()
        },
    );
    assert!(
        status.connected,
        "two linked cores are a workspace: {status:?}"
    );
    assert_eq!(status.members.len(), 1, "one link, one member: {status:?}");
    assert_eq!(status.members[0].node_id.as_str(), lab.b_id.as_str());
    assert!(status.members[0].online, "a member of `members()` is up");
    // The name is the non-authoritative label the peer advertised
    // (`docs/05-protocol.md`: «Название устройства/адрес не являются идентичностью»), so it
    // is asserted by shape and not by value — it comes from the other core's `PairHello`.
    assert!(
        !status.members[0].display_name.is_empty(),
        "a member carries a name: {status:?}"
    );
    assert_eq!(status.focus, "LOCAL", "nothing is remote yet");
    if let Some(why) = missing_session(&status) {
        panic!("this computer does not own input: {why} ({status:?})");
    }
    assert!(
        status.is_owner,
        "the left computer claims on startup: {status:?}"
    );
    assert_eq!(status.role, "owner");

    // The document arrived with the status: the editor holds both computers, each with the
    // display its configuration declares.
    let nodes = wait_for(&mut window, "the document of the workspace", |view| {
        (view.editor.nodes.len() == 2).then(|| view.editor.nodes.clone())
    });
    let ids: Vec<&str> = nodes.iter().map(|node| node.node_id.as_str()).collect();
    assert!(
        ids.contains(&lab.a_id.as_str()) && ids.contains(&lab.b_id.as_str()),
        "the document must hold both computers: {ids:?}"
    );
    assert!(
        nodes.iter().all(|node| !node.displays.is_empty()),
        "every member of the document has a display: {nodes:?}"
    );
}

#[test]
fn renaming_a_live_computer_updates_both_maps_without_repairing_or_moving_screens() {
    let _serial = serial();
    let lab = Lab::linked("rename");
    let mut left = bridge_for(lab.a_root());
    let mut right = bridge_for(lab.b_root());
    // Each root seeds its own revision one with opposite placements. Wait for the
    // winning (revision, author), not just for a TCP link, before comparing geometry.
    let ready = |view: &ViewModel| {
        view.editor.nodes.len() == 2
            && view.editor.revision > 0
            && !view.editor.author.is_empty()
            && view.status.as_ref().is_some_and(|s| {
                s.owner_node_id == lab.a_id
                    && s.connected
                    && s.members.iter().any(|m| m.clipboard_enabled == Some(false))
            })
    };
    let (old_revision, author) = wait_for(
        &mut left,
        "one shared layout and clipboard status",
        |view| {
            right.pump();
            right.view_mut().tick(Instant::now());
            let other = right.view();
            (ready(view)
                && ready(other)
                && view.editor.author == other.editor.author
                && view.editor.revision == other.editor.revision)
                .then(|| (view.editor.revision, view.editor.author.clone()))
        },
    );
    let positions = |view: &ViewModel| {
        view.editor
            .nodes
            .iter()
            .zip(&view.editor.placement)
            .map(|(node, point)| (node.node_id.clone(), *point))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = positions(right.view());
    let paths = [lab.a_root(), lab.b_root()].map(|root| root.join("config/trust.toml"));
    let trust = paths.each_ref().map(|p| std::fs::read(p).unwrap());

    left.dispatch(
        Action::RenameComputer("invalid\nname".into()),
        Instant::now(),
    );
    wait_for(&mut left, "invalid rename rejected", |view| {
        view.outcome
            .as_ref()
            .filter(|o| !o.is_success())
            .map(|_| ())
    });
    assert_eq!(left.view().this_name(), "left");
    assert_eq!(
        left.view().settings.rename_draft.as_deref(),
        Some("invalid\nname")
    );
    let name = "Рабочий стол";
    left.dispatch(Action::RenameComputer(name.into()), Instant::now());
    wait_for(&mut left, "the saved local label", |view| {
        (view.this_name() == name && view.settings.rename_draft.is_none()).then_some(())
    });
    wait_for(
        &mut right,
        "the same label over the existing pinned link",
        |view| {
            let peer = view
                .peers()
                .into_iter()
                .find(|peer| peer.node_id == lab.a_id)?;
            (peer.online
                && peer.name == name
                && view
                    .editor
                    .nodes
                    .iter()
                    .any(|node| node.node_id == lab.a_id && node.display_name == name))
            .then_some(())
        },
    );
    assert_eq!(
        config::Config::load(lab.a_root().join("config/config.toml"))
            .unwrap()
            .node
            .display_name,
        name
    );
    assert_eq!(left.view().editor.revision, old_revision);
    assert_eq!(right.view().editor.author, author);
    assert_eq!(right.view().editor.revision, old_revision);
    assert_eq!(positions(right.view()), before);
    assert_eq!(paths.each_ref().map(|p| std::fs::read(p).unwrap()), trust);
    left.dispatch(Action::SetClipboard(true), Instant::now());
    wait_for(&mut right, "the peer's explicit clipboard change", |view| {
        (view
            .status
            .as_ref()?
            .members
            .iter()
            .any(|m| m.node_id == lab.a_id && m.clipboard_enabled == Some(true)))
        .then_some(())
    });
    assert!(
        !right.view().status.as_ref().unwrap().clipboard_enabled,
        "remote consent is never local consent"
    );
}

#[test]
fn workspace_profile_round_trip_changes_the_shared_map_and_local_tuning_but_never_permissions() {
    use bifrost_gui::view_model::{node_id_bytes, profiles::Edit, Request, Side};
    use protocol::ipc;
    let _serial = serial();
    let lab = Lab::restored_owner_layout("profile");
    let mut a = bridge_for(lab.a_root());
    let mut b = bridge_for(lab.b_root());
    let ready = |v: &ViewModel| {
        v.status
            .as_ref()
            .filter(|s| {
                s.connected
                    && s.layout_editable
                    && s.owner_node_id == lab.a_id
                    && s.layout_pending_edits == 0
                    && s.layout_revision > 0
                    && s.layout_revision == v.editor.revision
                    && s.layout_author.replace(':', "") == v.editor.author
                    && v.editor.nodes.len() == 2
                    && v.editor.save == Default::default()
            })
            .map(|_| ())
    };
    wait_for(&mut a, "owner screens", ready);
    wait_for(&mut b, "follower screens", ready);
    a.dispatch(
        Action::PlacePeer {
            node_id: lab.b_id.clone(),
            side: Side::Right,
        },
        Instant::now(),
    );
    wait_for(&mut a, "new pair of edges", |v| {
        ready(v).filter(|_| v.editor.links.len() == 1)
    });
    let link = a.view().editor.links[0].id.clone();
    let live_mode = |v: &ViewModel| {
        v.editor.links[0]
            .policy
            .as_ref()
            .map(config::edge::Policy::try_from)
            .transpose()
            .unwrap()
            .unwrap_or_default()
            .mode
    };
    let tune = |a: &mut Bridge, mode, percent| {
        let v = a.view();
        let policy: ipc::EdgePolicy = config::edge::Policy {
            mode,
            ..Default::default()
        }
        .into();
        a.dispatch(
            Action::SetEdgeRule(ipc::SetEdgeRule {
                revision: v.editor.revision,
                author: node_id_bytes(&v.editor.author),
                link_id: link.clone(),
                policy: Some(policy.clone()),
            }),
            Instant::now(),
        );
        wait_for(a, "edge saved locally", |v| {
            ready(v).filter(|_| {
                live_mode(v) == mode && !v.inflight.iter().any(|r| r.request == Request::EdgeRule)
            })
        });
        let profile = config::PointerProfile {
            motion_percent: percent,
            ..Default::default()
        };
        a.dispatch(
            Action::SetPointer {
                peer: lab.b_id.clone(),
                profile,
                operation: ipc::PointerOperation::Save,
            },
            Instant::now(),
        );
        wait_for(a, "pointer saved locally", |v| {
            ready(v).filter(|_| {
                v.status
                    .as_ref()
                    .unwrap()
                    .members
                    .iter()
                    .any(|m| m.node_id == lab.b_id && m.pointer_profile == Some(profile.into()))
                    && !v
                        .inflight
                        .iter()
                        .any(|r| matches!(r.request, Request::Pointer(_)))
            })
        });
    };
    tune(&mut a, config::edge::Mode::Blocked, 135);
    a.dispatch(Action::Profile(Edit::Save("Focus".into())), Instant::now());
    assert_eq!(a.view().profiles.names().len(), 1, "{:?}", a.view().outcome);
    let at = a.view().editor.applied_map.clone();
    let base = a.view().editor.revision;
    tune(&mut a, config::edge::Mode::Free, 100);
    let i = a
        .view()
        .editor
        .nodes
        .iter()
        .position(|n| n.node_id == lab.b_id)
        .unwrap();
    let pos = a.view().editor.placement[i];
    a.dispatch(
        Action::MoveNode {
            node_id: lab.b_id.clone(),
            x: pos.x,
            y: pos.y + 24.,
        },
        Instant::now(),
    );
    a.dispatch(Action::DropNode(lab.b_id.clone()), Instant::now());
    wait_for(&mut a, "adjusted map", |v| {
        ready(v).filter(|_| v.editor.revision > base)
    });
    let other = a.view().editor.applied_map.clone();
    assert_ne!(at, other);
    let config_file = lab.a_root().join("config/config.toml");
    let before = config::Config::load(&config_file).unwrap();
    for (edit, expected, percent, mode) in [
        (Edit::Preview(0), at, 135, config::edge::Mode::Blocked),
        (Edit::Undo, other, 100, config::edge::Mode::Free),
    ] {
        let base = a.view().editor.revision;
        a.dispatch(Action::Profile(edit), Instant::now());
        assert!(!a.view().profiles.busy());
        assert_eq!(base, a.view().editor.revision);
        a.dispatch(Action::Profile(Edit::Apply), Instant::now());
        wait_for(&mut a, "profile acknowledged", |v| {
            (!v.profiles.busy()).then_some(())
        });
        assert!(
            a.view().outcome.as_ref().is_some_and(|o| o.is_success()),
            "{:?}",
            a.view().outcome
        );
        assert!(a.view().editor.revision > base);
        assert_eq!(expected, a.view().editor.applied_map);
        assert_eq!(live_mode(a.view()), mode);
        let revision = a.view().editor.revision;
        wait_for(&mut b, "shared positions on follower", |v| {
            ready(v).filter(|_| v.editor.revision == revision && v.editor.applied_map == expected)
        });
        let saved = config::Config::load(&config_file).unwrap();
        assert_eq!(
            saved
                .input
                .pointer_profiles
                .get(&lab.b_id)
                .copied()
                .unwrap_or_default()
                .motion_percent,
            percent
        );
        assert_eq!(saved.files, before.files);
        assert_eq!(saved.clipboard, before.clipboard);
        assert_eq!(saved.audio, before.audio);
        assert_eq!(b.view().status.as_ref().unwrap().owner_node_id, lab.a_id);
        let peer = config::Config::load(lab.b_root().join("config/config.toml")).unwrap();
        assert!(peer.input.edge_rules.is_empty());
        assert!(peer.input.pointer_profiles.is_empty());
    }
}

/// The owner's restored revision is the CAS base for the first edit from the layout screen.
#[test]
fn the_first_owner_layout_apply_reaches_both_windows() {
    let _serial = serial();
    let lab = Lab::restored_owner_layout("layout-first-apply");
    let mut owner = bridge_for(lab.a_root());
    let mut follower = bridge_for(lab.b_root());

    let owner_status = wait_for(&mut owner, "the owner to restore revision 1", |view| {
        view.status
            .as_ref()
            .filter(|status| status.connected && status.is_owner && status.layout_revision == 1)
            .cloned()
    });
    let follower_status = wait_for(&mut follower, "the follower to adopt revision 1", |view| {
        view.status
            .as_ref()
            .filter(|status| {
                status.connected
                    && !status.is_owner
                    && status.owner_node_id == lab.a_id
                    && status.layout_revision == 1
            })
            .cloned()
    });
    assert_eq!(owner_status.owner_node_id, lab.a_id);
    assert_eq!(follower_status.layout_author, owner_status.layout_author);

    wait_for(
        &mut owner,
        "the owner's initial two-display document",
        |view| (view.editor.nodes.len() == 2).then_some(()),
    );
    wait_for(
        &mut follower,
        "the follower's initial two-display document",
        |view| (view.editor.nodes.len() == 2).then_some(()),
    );
    for (name, view) in [("owner", owner.view()), ("follower", follower.view())] {
        assert_eq!(view.editor.revision, 1, "{name} editor: {:?}", view.editor);
        assert!(
            view.editor.links.is_empty(),
            "{name} starts with no edge: {:?}",
            view.editor.links
        );
    }

    let stale_follower_request = {
        let view = follower.view();
        Action::UpdateTopology {
            layout_toml: view.layout_toml().into_bytes(),
            expected_revision: view.editor.revision,
            expected_author: bifrost_gui::view_model::node_id_bytes(&view.editor.author),
        }
    };

    // Only a map drag changes this draft; the document is sent on explicit Apply.
    let target = {
        let editor = &owner.view().editor;
        let this = editor
            .nodes
            .iter()
            .position(|node| node.node_id == lab.a_id)
            .expect("local node");
        bifrost_gui::map::Pt::new(
            editor.placement[this].x + editor.shapes[this].w,
            editor.placement[this].y + 12.5,
        )
    };
    owner.dispatch(
        Action::MoveNode {
            node_id: lab.b_id.clone(),
            x: target.x,
            y: target.y,
        },
        Instant::now(),
    );
    let expected_author = {
        let view = owner.view();
        let request = Action::UpdateTopology {
            layout_toml: view.layout_toml().into_bytes(),
            expected_revision: view.editor.revision,
            expected_author: bifrost_gui::view_model::node_id_bytes(&view.editor.author),
        };
        let Action::UpdateTopology { layout_toml, .. } = &request else {
            unreachable!();
        };
        let parsed: config::TopologyConfig =
            toml::from_str(std::str::from_utf8(layout_toml).expect("text"))
                .expect("the layout editor emits a topology document");
        assert_eq!(
            parsed.links.len(),
            1,
            "first Apply creates the GUI edge; self={:?}, other={:?}, displays={:?}",
            view.self_node(),
            view.editor
                .nodes
                .iter()
                .map(|node| &node.node_id)
                .collect::<Vec<_>>(),
            parsed.displays
        );
        bifrost_gui::view_model::node_id_bytes(&view.editor.author)
    };
    assert_eq!(
        expected_author,
        bifrost_gui::view_model::node_id_bytes(&lab.a_id)
    );

    owner.view_mut().outcome = None;
    owner.dispatch(Action::DropNode(lab.b_id.clone()), Instant::now());
    wait_for(&mut owner, "the first owner drop to be saved", |view| {
        (view.editor.revision == 2 && view.editor.save.sent.is_none()).then_some(())
    });

    let owner_status = wait_for(&mut owner, "the owner to apply revision 2", |view| {
        view.status
            .as_ref()
            .filter(|status| status.layout_revision == 2)
            .cloned()
    });
    assert_eq!(owner_status.layout_author, follower_status.layout_author);
    assert_eq!(
        owner.view().editor.links.len(),
        1,
        "the owner's applied document must contain the first edge: {:?}",
        owner.view().editor
    );
    let follower_doc = wait_for(
        &mut follower,
        "the follower to receive revision 2 and its edge",
        |view| {
            (view.editor.revision == 2 && !view.editor.links.is_empty())
                .then(|| view.editor.clone())
        },
    );
    assert!(
        owner.view().editor.save.sent.is_none(),
        "the accepted document leaves no layout save awaiting a verdict"
    );
    assert_eq!(owner.view().editor.revision, 2);
    assert_eq!(owner.view().editor.links.len(), 1);
    for root in [lab.a_root(), lab.b_root()] {
        let saved = config::Config::load(root.join("config/config.toml"))
            .expect("the applied document remains valid configuration");
        assert_eq!(saved.topology.revision, 2);
        assert_eq!(saved.topology.links.len(), 1);
    }
    follower.view_mut().outcome = None;
    follower.dispatch(stale_follower_request, Instant::now());
    wait_for(
        &mut follower,
        "the owner to refuse the stale follower edit",
        |view| {
            view.outcome
                .as_ref()
                .filter(|outcome| !outcome.is_success())
                .cloned()
        },
    );
    let refusal = follower
        .view()
        .outcome
        .as_ref()
        .expect("the refusal is shown");
    assert!(
        !refusal.is_success(),
        "the stale follower edit is refused: {refusal:?}"
    );
    assert_eq!(owner.view().editor.revision, 2);
    assert_eq!(owner.view().editor.links.len(), 1);
    assert_eq!(follower.view().editor.revision, 2);
    assert_eq!(follower.view().editor.links.len(), 1);
    assert_eq!(follower_doc.links.len(), 1, "{follower_doc:?}");
    assert_eq!(follower_doc.revision, owner.view().editor.revision);
}

fn normalized_links(mut links: Vec<config::LinkConfig>, local: &str) -> Vec<config::LinkConfig> {
    let local = config::node_id_from_hex(local).expect("local node id");
    for link in &mut links {
        for endpoint in [&mut link.from, &mut link.to] {
            let node = config::parse_node_ref(&endpoint.node, &local).expect("link node");
            endpoint.node = config::peer_reference(node.as_bytes());
        }
    }
    links
}

/// A follower must not expose an uncommitted topology while its persistence worker is blocked.
#[test]
fn a_follower_keeps_its_committed_gui_topology_while_storage_is_locked() {
    use protocol::ipc::{self, gui_frame::Msg};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _serial = serial();
    let mut lab = Lab::restored_owner_layout("follower-durability");
    let mut owner = bridge_for(lab.a_root());
    let mut follower = bridge_for(lab.b_root());
    wait_for(&mut owner, "the restored owner", |view| {
        view.status
            .as_ref()
            .is_some_and(|status| {
                status.connected && status.is_owner && status.layout_revision == 1
            })
            .then_some(())
    });
    wait_for(&mut owner, "the initial display map", |view| {
        (view.editor.nodes.len() == 2).then_some(())
    });
    wait_for(&mut follower, "the initial follower document", |view| {
        (view
            .status
            .as_ref()
            .is_some_and(|status| status.connected && status.layout_revision == 1)
            && view.editor.revision == 1)
            .then_some(())
    });
    let follower_config = lab.b_root().join("config/config.toml");
    wait_for(
        &mut follower,
        "the follower's durable initial revision",
        |_| {
            config::Config::load(&follower_config)
                .ok()
                .filter(|config| config.topology.revision == 1)
        },
    );
    let held = config::FileLock::acquire(&follower_config).expect("foreign follower writer");
    let target = {
        let editor = &owner.view().editor;
        let this = editor
            .nodes
            .iter()
            .position(|node| node.node_id == lab.a_id)
            .unwrap();
        bifrost_gui::map::Pt::new(
            editor.placement[this].x + editor.shapes[this].w,
            editor.placement[this].y + 12.5,
        )
    };
    owner.dispatch(
        Action::MoveNode {
            node_id: lab.b_id.clone(),
            x: target.x,
            y: target.y,
        },
        Instant::now(),
    );
    owner.dispatch(Action::DropNode(lab.b_id.clone()), Instant::now());
    wait_for(&mut owner, "the owner's durable save reply", |view| {
        (view.editor.revision == 2 && view.editor.save.sent.is_none()).then_some(())
    });
    let owner_saved =
        config::Config::load(lab.a_root().join("config/config.toml")).expect("owner config");
    assert_eq!(
        (
            owner_saved.topology.revision,
            owner_saved.topology.links.len()
        ),
        (2, 1)
    );
    let expected_disk_links = normalized_links(owner_saved.topology.links, &lab.a_id);
    let expected_gui_link = owner.view().editor.links[0].clone();
    let deadline = Instant::now() + DEADLINE;
    loop {
        let reply = ctl(lab.b_root(), "layout show");
        let revision = reply
            .split_whitespace()
            .find_map(|field| field.strip_prefix("revision="))
            .and_then(|value| value.parse::<u64>().ok())
            .expect("layout revision");
        if revision == 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "follower did not receive the new topology"
        );
    }

    let paths = config::Paths::new(
        lab.b_root().join("config"),
        lab.b_root().join("data"),
        lab.b_root().join("state"),
        Some(lab.b_root().join("run")),
    );
    let gui_endpoint = ::ipc::transport::gui_endpoint(&paths).expect("GUI endpoint");
    let ctl_endpoint = ::ipc::transport::ctl_endpoint(&paths).expect("control endpoint");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for probes in 1..=3 {
            follower.pump();
            assert_eq!(
                follower.view().editor.revision,
                1,
                "uncommitted document reached GUI push"
            );
            let mut gui =
                ::ipc::GuiLink::new(::ipc::transport::connect(&gui_endpoint).await.unwrap());
            gui.send(probes, Msg::GetStatus(ipc::GetStatus {}))
                .await
                .unwrap();
            let status = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let frame = gui.recv().await.unwrap();
                    if frame.request_id == 0 {
                        match &frame.msg {
                            Some(Msg::Status(status)) => assert_eq!(
                                status.layout_revision, 1,
                                "uncommitted status was pushed"
                            ),
                            Some(Msg::TopologyDoc(doc)) => {
                                assert_eq!(doc.revision, 1, "uncommitted document was pushed")
                            }
                            _ => {}
                        }
                    }
                    if frame.request_id == probes {
                        if let Some(Msg::Status(status)) = frame.msg {
                            break status;
                        }
                    }
                }
            })
            .await
            .expect("status remains responsive");
            assert_eq!(
                status.layout_revision, 1,
                "uncommitted revision reached GUI status"
            );
            gui.send(probes + 10_000, Msg::GetTopology(ipc::GetTopology {}))
                .await
                .unwrap();
            let document = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let frame = gui.recv().await.unwrap();
                    if frame.request_id == 0 {
                        match &frame.msg {
                            Some(Msg::Status(status)) => assert_eq!(
                                status.layout_revision, 1,
                                "uncommitted status was pushed"
                            ),
                            Some(Msg::TopologyDoc(doc)) => {
                                assert_eq!(doc.revision, 1, "uncommitted document was pushed")
                            }
                            _ => {}
                        }
                    }
                    if frame.request_id == probes + 10_000 {
                        if let Some(Msg::TopologyDoc(doc)) = frame.msg {
                            break doc;
                        }
                    }
                }
            })
            .await
            .expect("GetTopology remains responsive");
            assert_eq!(
                document.revision, 1,
                "uncommitted document reached GUI getter"
            );
            assert_eq!(
                config::Config::load(&follower_config)
                    .unwrap()
                    .topology
                    .revision,
                1
            );
            let mut control = ::ipc::transport::connect(&ctl_endpoint).await.unwrap();
            control.write_all(b"ping\n").await.unwrap();
            let mut pong = String::new();
            tokio::time::timeout(
                Duration::from_secs(2),
                BufReader::new(control).read_line(&mut pong),
            )
            .await
            .expect("control ping remains responsive")
            .unwrap();
            assert!(pong.contains("pong"));
        }
    });
    drop(held);
    let follower_saved = wait_for(&mut follower, "the follower's durable revision 2", |view| {
        if view.editor.revision != 2 || view.editor.links.len() != 1 {
            return None;
        }
        config::Config::load(&follower_config)
            .ok()
            .filter(|config| config.topology.revision == 2)
    });
    assert_eq!(
        normalized_links(follower_saved.topology.links, &lab.b_id),
        expected_disk_links
    );
    let follower_link = &follower.view().editor.links[0];
    assert_eq!(
        (
            &follower_link.id,
            &follower_link.from,
            &follower_link.to,
            follower_link.bidirectional
        ),
        (
            &expected_gui_link.id,
            &expected_gui_link.from,
            &expected_gui_link.to,
            expected_gui_link.bidirectional
        )
    );
    drop(owner);
    drop(follower);
    lab.a.stop();
    lab.b.stop();
    lab.b = Core::start(lab.b_root().to_owned(), "b-restarted", true);
    let mut restarted = bridge_for(lab.b_root());
    wait_for(
        &mut restarted,
        "the follower to restore the saved document without the owner",
        |view| {
            (view.connection.is_connected()
                && view.status.as_ref().is_some_and(|status| !status.connected)
                && view.editor.revision == 2
                && view.editor.links.len() == 1)
                .then_some(())
        },
    );
    let restored = config::Config::load(&follower_config).expect("restored follower config");
    assert_eq!(
        normalized_links(restored.topology.links, &lab.b_id),
        expected_disk_links
    );
    let restored_link = &restarted.view().editor.links[0];
    assert_eq!(
        (
            &restored_link.id,
            &restored_link.from,
            &restored_link.to,
            restored_link.bidirectional
        ),
        (
            &expected_gui_link.id,
            &expected_gui_link.from,
            &expected_gui_link.to,
            expected_gui_link.bidirectional
        )
    );
}

/// After a real failed write, another normal GUI edit can use the current topology.
#[test]
fn a_new_gui_edit_recovers_after_a_layout_write_failure() {
    let _serial = serial();
    let lab = Lab::restored_owner_layout("gui-write-recovery");
    let mut owner = bridge_for(lab.a_root());
    wait_for(&mut owner, "the restored owner and initial map", |view| {
        (view.status.as_ref().is_some_and(|status| {
            status.connected && status.is_owner && status.layout_revision == 1
        }) && view.editor.revision == 1
            && view.editor.nodes.len() == 2)
            .then_some(())
    });

    let config_path = lab.a_root().join("config/config.toml");
    let original = std::fs::read(&config_path).expect("original configuration");
    {
        let _held = config::FileLock::acquire(&config_path).expect("configuration lock");
        std::fs::remove_file(&config_path).expect("remove primary");
        std::fs::create_dir(&config_path).expect("block the primary write");
    }
    let target = {
        let editor = &owner.view().editor;
        let this = editor
            .nodes
            .iter()
            .position(|node| node.node_id == lab.a_id)
            .unwrap();
        bifrost_gui::map::Pt::new(
            editor.placement[this].x + editor.shapes[this].w,
            editor.placement[this].y + 12.5,
        )
    };
    owner.view_mut().outcome = None;
    owner.dispatch(
        Action::MoveNode {
            node_id: lab.b_id.clone(),
            x: target.x,
            y: target.y,
        },
        Instant::now(),
    );
    owner.dispatch(Action::DropNode(lab.b_id.clone()), Instant::now());
    wait_for(&mut owner, "the write failure", |view| {
        view.outcome
            .as_ref()
            .filter(|outcome| !outcome.is_success())
            .cloned()
    });
    assert_eq!(
        owner.view().outcome.as_ref().unwrap().text,
        ui_text::text(owner.view().look.language, ui_text::Key::LayoutWriteFailed)
    );
    let applied = ctl(lab.a_root(), "layout show");
    assert!(
        applied
            .split_whitespace()
            .any(|field| field == "revision=2"),
        "the rejected save must have reached the in-memory topology: {applied}"
    );
    {
        let _held = config::FileLock::acquire(&config_path).expect("configuration lock");
        std::fs::remove_dir(&config_path).expect("remove the write blocker");
        std::fs::write(&config_path, original).expect("restore primary");
    }

    drop(owner);
    let mut owner = bridge_for(lab.a_root());
    wait_for(&mut owner, "a reconnected owner and map", |view| {
        (view
            .status
            .as_ref()
            .is_some_and(|status| status.connected && status.is_owner)
            && view.editor.revision > 0
            && view.editor.nodes.len() == 2)
            .then_some(())
    });
    let target = {
        let editor = &owner.view().editor;
        let this = editor
            .nodes
            .iter()
            .position(|node| node.node_id == lab.a_id)
            .unwrap();
        let peer = editor
            .nodes
            .iter()
            .position(|node| node.node_id == lab.b_id)
            .unwrap();
        bifrost_gui::map::Pt::new(
            editor.placement[this].x - editor.shapes[peer].w,
            editor.placement[this].y + 12.5,
        )
    };
    owner.view_mut().outcome = None;
    owner.dispatch(
        Action::MoveNode {
            node_id: lab.b_id.clone(),
            x: target.x,
            y: target.y,
        },
        Instant::now(),
    );
    let draft: config::TopologyConfig =
        toml::from_str(&owner.view().layout_toml()).expect("normal GUI draft");
    let expected_links = normalized_links(draft.links, &lab.a_id);
    assert_eq!(expected_links.len(), 1, "the new edit changes the edge");
    owner.dispatch(Action::DropNode(lab.b_id.clone()), Instant::now());
    let failure = wait_for(&mut owner, "the new edit's verdict", |view| {
        if view.editor.revision == 3 && view.editor.save.sent.is_none() {
            Some(None)
        } else {
            view.outcome
                .as_ref()
                .filter(|outcome| !outcome.is_success())
                .map(|outcome| Some(outcome.text.clone()))
        }
    });
    assert!(
        failure.is_none(),
        "the normal edit was rejected: {failure:?}"
    );
    let saved = config::Config::load(&config_path).expect("durable configuration");
    assert_eq!(saved.topology.revision, 3);
    assert_eq!(
        normalized_links(saved.topology.links, &lab.a_id),
        expected_links
    );
    let visible: config::TopologyConfig =
        toml::from_str(&owner.view().layout_toml()).expect("visible GUI topology");
    assert_eq!(normalized_links(visible.links, &lab.a_id), expected_links);
}

/// The pairing wizard, driven through the view model, between two unpaired cores.
#[test]
fn the_pairing_wizard_pairs_two_cores_through_the_view_model() {
    let _serial = serial();
    let lab = Lab::unpaired("pairing");
    let mut left = bridge_for(lab.a_root());
    let mut right = bridge_for(lab.b_root());

    // Both windows are on their own core before the wizard starts.
    wait_for(&mut left, "the left window to reach its core", |view| {
        (view.connection_label() == "Служба работает").then_some(())
    });
    wait_for(&mut right, "the right window to reach its core", |view| {
        (view.connection_label() == "Служба работает").then_some(())
    });

    for view in [&mut left, &mut right] {
        wait_for(view, "fresh unpaired status", |vm| {
            vm.workspace()
                .filter(|w| w.peers().next().is_none())
                .map(|_| ())
        });
        view.dispatch(Action::ToggleDock, Instant::now());
        assert!(view.view().pairing.guide.is_some());
    }

    // 1. «Открыть окно сопряжения» on the left computer. The address is core's own — the
    //    window cannot guess it, which is why it arrives as a push.
    left.dispatch(Action::StartPairing { window_s: 120 }, Instant::now());
    let address = wait_for(
        &mut left,
        "the address to type on the other computer",
        |view| {
            view.pairing
                .window
                .as_ref()
                .map(|window| window.address.clone())
        },
    );
    assert!(address.starts_with("127.0.0.1:"), "{address}");

    // 2. «Подключиться по адресу» on the right one.
    right.dispatch(Action::PairWith(address), Instant::now());

    // 3. Both screens show six digits, and they are the same six.
    // PairWith's success only acknowledges reaching the prompt. Core may deliver that
    // reply before or after the pushed code; neither order completes the ceremony or
    // removes the code before the users answer.
    let left_code = wait_for(&mut left, "the left screen's six digits", |view| {
        view.pairing.code()
    });
    let right_code = wait_for(&mut right, "the right screen's six digits", |view| {
        view.pairing.code()
    });
    assert_eq!(left_code, right_code, "the two screens must agree");
    assert_eq!(
        left_code.replace(' ', "").len(),
        6,
        "six digits: {left_code}"
    );
    assert!(
        left_code
            .chars()
            .all(|digit| digit.is_ascii_digit() || digit == ' '),
        "the code is digits, grouped: {left_code}"
    );
    // The prompt names the other computer. The name is a label, not an identity
    // (`docs/05-protocol.md`), and it is the peer's own `PairHello.display_name`: asserted by
    // shape here, because what the *window* must get right is the code below.
    let peer_name = |view: &ViewModel| {
        view.pairing
            .prompt
            .as_ref()
            .map(|prompt| prompt.peer_name.clone())
    };
    for (view, side) in [(&left, "left"), (&right, "right")] {
        let name = peer_name(view.view());
        assert!(
            name.as_deref().is_some_and(|name| !name.is_empty()),
            "the {side} screen must name the other computer: {name:?}"
        );
    }
    let left_attempt = left
        .view()
        .pairing
        .attempt_id()
        .expect("the prompt carries its attempt");
    let right_attempt = right
        .view()
        .pairing
        .attempt_id()
        .expect("the prompt carries its attempt");
    assert_eq!(left_attempt.len(), 16, "an attempt_id is 16 bytes");

    // 4. Both users confirm. A ceremony has no verdict until **both** sides answered, and the
    //    answer to `PairingAnswer` *is* that verdict — so both answers are dispatched before
    //    either is waited for. The bridge is fire-and-forget: dispatching never blocks, which
    //    is exactly how two windows on two computers behave.
    left.dispatch(
        Action::Answer {
            attempt_id: left_attempt,
            approve: true,
        },
        Instant::now(),
    );
    right.dispatch(
        Action::Answer {
            attempt_id: right_attempt,
            approve: true,
        },
        Instant::now(),
    );

    let verdict = |view: &ViewModel| {
        view.outcome
            .as_ref()
            .filter(|outcome| outcome.is_success() && outcome.text.contains("сопряжён"))
            .map(|outcome| outcome.line(ui_text::Lang::Ru))
    };
    let left_line = wait_for(&mut left, "the left window's pairing verdict", verdict);
    let right_line = wait_for(&mut right, "the right window's pairing verdict", verdict);
    for line in [&left_line, &right_line] {
        assert!(line.starts_with("Готово: "), "the outcome line: {line}");
    }

    // Both cores wrote the record the ceremony exists for: the other computer, by id. The
    // record's `display_name` is the label the peer advertised in `PairHello` — never an
    // identity (`docs/05-protocol.md`) — so it is asserted only as present.
    let a_trust = read_when_ready(
        &lab.a_root().join("config/trust.toml"),
        "the left core's record of the right computer",
        |text| text.contains(&lab.b_id),
    );
    let b_trust = read_when_ready(
        &lab.b_root().join("config/trust.toml"),
        "the right core's record of the left computer",
        |text| text.contains(&lab.a_id),
    );
    for (store, side) in [(&a_trust, "left"), (&b_trust, "right")] {
        assert!(
            store.contains("display_name = \""),
            "the {side} record keeps a name for the peer:\n{store}"
        );
        assert!(
            store.contains("last_address = \"127.0.0.1:"),
            "the {side} record keeps the address a restart dials:\n{store}"
        );
    }

    // The trust records and live link both appear without restarting either core.
    let live = |view: &ViewModel| {
        view.status
            .as_ref()
            .filter(|status| status.connected && status.members.len() == 1)
            .cloned()
    };
    let left_status = wait_for(&mut left, "the left window's live link", live);
    let right_status = wait_for(&mut right, "the right window's live link", live);
    assert_eq!(left_status.members[0].display_name, "right");
    assert_eq!(right_status.members[0].display_name, "left");
    for (gui, peer) in [(&left, &lab.b_id), (&right, &lab.a_id)] {
        let guide = gui.view().pairing.guide.as_ref().unwrap();
        assert_eq!(&guide.peer, peer);
        assert_eq!(guide.page, bifrost_gui::view_model::setup::Page::Place);
    }
    for (root, side) in [(lab.a_root(), "left"), (lab.b_root(), "right")] {
        assert_eq!(links(root), 1, "the {side} core links without a restart");
    }
}

/// «Взять управление» on the follower, watched on its own status screen.
#[test]
fn the_claim_button_makes_the_follower_the_owner() {
    let _serial = serial();
    let lab = Lab::linked("claim");
    let mut follower = bridge_for(lab.b_root());

    // The workspace has to be settled before the button is pressed: the left computer claims
    // on startup, and a claim sent while *that* claim is still in flight is refused.
    let settled = wait_for(
        &mut follower,
        "the other computer to hold the workspace",
        |view| {
            view.status
                .as_ref()
                .filter(|status| {
                    status.connected
                        && status.owner_node_id.as_str() == lab.a_id.as_str()
                        && !status.is_owner
                })
                .cloned()
        },
    );
    assert_eq!(settled.role, "follower");
    assert_eq!(settled.members.len(), 1, "{settled:?}");
    if let Some(why) = missing_session(&settled) {
        panic!("this computer cannot take ownership: {why} ({settled:?})");
    }

    // `can_own = true` and `claim_on_startup = false` on this node, so the button has
    // something to change — and the status screen is where it shows.
    follower.dispatch(Action::Claim, Instant::now());
    let owned = wait_for(&mut follower, "this computer to become the owner", |view| {
        view.status
            .as_ref()
            .filter(|status| status.is_owner)
            .cloned()
    });
    assert_eq!(owned.role, "owner");
    assert_eq!(owned.owner_node_id.as_str(), lab.b_id.as_str());
    assert_eq!(owned.focus, "LOCAL", "ownership is not a transition");

    // The other computer really gave it up: its own control channel names the new owner.
    let a_status = ctl(lab.a_root(), "status");
    assert!(
        a_status.contains(&format!("owner={}", lab.b_id)),
        "the left core must report the new owner: {a_status}"
    );
}

#[test]
fn gui_doctor_reads_the_selected_profile_offline_and_skips_busy_probes_with_a_live_service() {
    use bifrost_gui::view_model::diagnostics::{Scan, Status};
    use ui_text::Lang;
    let _serial = serial();
    let root = unique_dir("gui-doctor");
    std::fs::create_dir_all(root.join("config")).unwrap();
    let path = root.join("config/config.toml");
    let invalid = b"not a config";
    std::fs::write(&path, invalid).unwrap();
    let mut bridge = bridge_for(&root);
    let check = |bridge: &mut Bridge, lang| {
        bridge.view_mut().look.language = lang;
        bridge.dispatch(Action::Diagnose, Instant::now());
        assert_eq!(bridge.view().settings.scan, Scan::Running);
        bridge.dispatch(Action::Diagnose, Instant::now());
        wait_for(bridge, "GUI doctor result", |view| {
            match &view.settings.scan {
                Scan::Ready(report) => Some(report.clone()),
                Scan::Unavailable => panic!("doctor failed to run"),
                _ => None,
            }
        })
    };
    let report = check(&mut bridge, Lang::Ru);
    assert!(report.current_language(Lang::Ru));
    assert!(report
        .checks
        .iter()
        .any(|c| c.id == "paths.config" && c.status == Status::Fail));
    assert_eq!(std::fs::read(&path).unwrap(), invalid);
    assert!(!bridge.view().connection.is_connected());
    let ports = free_ports(2);
    write_config(&root, ports[0], ports[1], "WORKSTATION", true);
    let mut core = Core::start(root.clone(), "doctor", true);
    wait_for(&mut bridge, "connected for live checks", |vm| {
        vm.workspace().map(|_| ())
    });
    let report = check(&mut bridge, Lang::En);
    assert!(report.current_language(Lang::En));
    assert!(report
        .checks
        .iter()
        .any(|c| c.id == "paths.config" && c.status == Status::Pass));
    assert!(report
        .checks
        .iter()
        .any(|c| c.id == "core.input_listener" && c.status == Status::Skipped));
    assert!(bridge.view().connection.is_connected());
    drop(bridge);
    core.stop();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_window_restarts_its_core_and_applies_a_lan_address() {
    let _serial = serial();
    let root = unique_dir("gui-restart");
    std::fs::create_dir_all(root.join("config")).expect("config directory");
    let ports = free_ports(2);
    write_config(&root, ports[0], ports[1], "restart", false);
    config::lock::update_locked(&root.join("config/config.toml"), |cfg| {
        cfg.discovery.enabled = false;
        cfg.pairing.accept_requests = false;
    })
    .unwrap();
    let mut bridge = bridge_for(&root);

    bridge.dispatch(Action::StartCore, Instant::now());
    let first_pid = wait_for(&mut bridge, "initial service and Status", |view| {
        (view.connection.is_connected() && view.status.is_some() && view.inflight.is_empty())
            .then(|| view.core.as_ref()?.pid)
            .flatten()
    });

    bridge.dispatch(Action::RestartCore, Instant::now());
    let second_pid = wait_for(
        &mut bridge,
        "service after restart and fresh Status",
        |view| {
            (view.connection.is_connected()
                && view.status.is_some()
                && view.inflight.is_empty()
                && count_lines(view, "Служба работает") >= 2)
                .then(|| view.core.as_ref()?.pid.filter(|pid| *pid != first_pid))
                .flatten()
        },
    );
    assert_ne!(
        second_pid, first_pid,
        "restart must launch a new core process"
    );

    bridge.dispatch(
        Action::ToggleModal(bifrost_gui::view_model::Modal::Settings),
        Instant::now(),
    );
    let address = wait_for(&mut bridge, "finish refreshing local addresses", |v| {
        let lan = &v.settings.lan;
        if lan.scanning {
            return None;
        }
        lan.candidates
            .iter()
            .find(|c| lan.available(&c.ip))
            .map(|c| c.ip.parse::<std::net::Ipv4Addr>().unwrap())
    });
    assert!(!address.is_loopback(), "the LAN candidate is not loopback");
    bridge.dispatch(
        Action::SelectLanAddress(address.to_string()),
        Instant::now(),
    );
    // An attached window has no owned PID; Apply must still shut down gracefully.
    bridge.view_mut().core = None;
    let held = config::FileLock::acquire(&root.join("config/config.toml")).unwrap();
    bridge.dispatch(Action::ApplyLanAddress, Instant::now());
    assert!(bridge.view().settings.lan.saving && bridge.view().settings.service.restart.is_none());
    bridge.dispatch(Action::Refresh, Instant::now());
    wait_for(
        &mut bridge,
        "status still works while the file is locked",
        |v| v.inflight.is_empty().then_some(()),
    );
    drop(held);
    wait_for(&mut bridge, "address saved before restart", |v| {
        (v.settings
            .lan
            .applied
            .as_ref()
            .is_some_and(|s| s.is_success())
            && v.settings.service.restart.is_some())
        .then_some(())
    });
    let saved =
        config::Config::load(root.join("config/config.toml")).expect("Apply writes a valid config");
    assert_eq!(saved.network.listen_address, address.to_string());

    let third_pid = wait_for(
        &mut bridge,
        "service after Apply and fresh Status",
        |view| {
            (view.connection.is_connected()
                && view.status.is_some()
                && view.inflight.is_empty()
                && view
                    .status
                    .as_ref()
                    .and_then(|s| s.local_listener.as_ref())
                    .is_some_and(|l| {
                        l.address == address.to_string() && l.port == u32::from(ports[0])
                    })
                && count_lines(view, "Служба работает") >= 3)
                .then(|| view.core.as_ref()?.pid.filter(|pid| *pid != second_pid))
                .flatten()
        },
    );
    assert_ne!(third_pid, second_pid, "Apply must restart the core");
    let listener = SocketAddr::from((address, ports[0]));
    assert!(
        TcpStream::connect_timeout(&listener, Duration::from_secs(2)).is_ok(),
        "the restarted core must bind the newly saved address {listener}"
    );

    stop_core(third_pid).expect("test stops its own core");
    drop(bridge);
    let _ = std::fs::remove_dir_all(root);
}
#[test]
fn quit_desktop_notifies_every_attached_window_before_service_exit() {
    let _serial = serial();
    let mut lab = Lab::unpaired("quit-desktop");
    let mut requester = bridge_for(lab.a_root());
    let mut observer = bridge_for(lab.a_root());
    for client in [&mut requester, &mut observer] {
        wait_for(client, "desktop commands supported", |view| {
            view.gui_has(protocol::ipc::GuiFeature::DesktopControls)
                .then_some(())
        });
    }
    requester.dispatch(Action::QuitDesktop, Instant::now());
    for client in [&mut requester, &mut observer] {
        wait_for(client, "explicit exit, not a lost connection", |view| {
            view.settings.quit_desktop.then_some(())
        });
    }
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(exit) = lab.a.child.try_wait().unwrap() {
            assert!(exit.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "desktop shutdown did not stop the core"
        );
        std::thread::sleep(FRAME);
    }
}

#[test]
fn the_window_stops_a_core_it_did_not_start() {
    let _serial = serial();
    let mut lab = Lab::unpaired("gui-shutdown");
    let mut window = bridge_for(lab.a_root());

    wait_for(&mut window, "the independently started core", |view| {
        view.connection.is_connected().then_some(())
    });
    assert!(
        window.view().core.is_none(),
        "the window did not start this core"
    );

    window.dispatch(Action::StopCore, Instant::now());
    wait_for(&mut window, "the stopped service status", |view| {
        (view.connection_label() == "Служба не запущена").then_some(())
    });

    let deadline = Instant::now() + DEADLINE;
    let exit = loop {
        if let Some(exit) = lab.a.child.try_wait().expect("check the core process") {
            break exit;
        }
        assert!(
            Instant::now() < deadline,
            "the core process did not exit after the GUI shutdown request"
        );
        std::thread::sleep(FRAME);
    };
    assert!(exit.success(), "the core exited cleanly: {exit}");
    assert!(!window.view().settings.quit_desktop);
}

/// Revocation removes local active trust, but the coordinator's map exclusion reaches
/// the other directly-trusting member even while the removed computer is offline.
#[test]
fn unpair_on_either_member_removes_an_offline_third_computer_from_both_maps() {
    let _serial = serial();
    for (revoke_on_owner, layout_only) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let dir = unique_dir("three-member-unpair");
        let roots = [dir.join("a"), dir.join("b"), dir.join("c")];
        let ports = free_ports(6);
        for (index, root) in roots.iter().enumerate() {
            std::fs::create_dir_all(root.join("config")).unwrap();
            write_config(
                root,
                ports[index * 2],
                ports[index * 2 + 1],
                ["owner", "follower", "offline"][index],
                index == 0,
            );
        }
        pair(&roots[0], &roots[1], ports[0], ports[2]);
        pair(&roots[0], &roots[2], ports[0], ports[4]);
        pair(&roots[1], &roots[2], ports[2], ports[4]);
        let ids = roots.each_ref().map(|root| node_id(root));
        let revoker = usize::from(!revoke_on_owner);
        if layout_only {
            let path = roots[revoker].join("config/trust.toml");
            let mut trust: toml::Value =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            trust["peers"]
                .as_array_mut()
                .unwrap()
                .retain(|peer| peer["node_id"].as_str() != Some(ids[2].as_str()));
            std::fs::write(path, toml::to_string(&trust).unwrap()).unwrap();
        }
        for index in 0..2 {
            write_topology_revision(&roots[index], &ids[1 - index], true, 1, &ids[0], 1, &ids[0]);
            let path = roots[index].join("config/config.toml");
            let mut document = std::fs::read_to_string(&path).unwrap();
            document.push_str(&format!(
                "\n[[topology.displays]]\nnode = \"peer:{}\"\nid = \"dry-0\"\nlogical = [0.0, 0.0, 1920.0, 1080.0]\nprimary = true\n",
                ids[2]
            ));
            std::fs::write(path, document).unwrap();
        }
        let mut a = Core::start(roots[0].clone(), "a", true);
        let mut b = Core::start(roots[1].clone(), "b", true);
        let mut owner = bridge_for(&roots[0]);
        let mut follower = bridge_for(&roots[1]);
        for bridge in [&mut owner, &mut follower] {
            wait_for(bridge, "three cards before unpair", |view| {
                (view.editor.nodes.len() == 3
                    && view
                        .status
                        .as_ref()
                        .is_some_and(|status| status.owner_node_id == ids[0] && status.connected))
                .then_some(())
            });
        }
        let reply = ctl(&roots[revoker], &format!("peers --revoke {}", ids[2]));
        assert!(reply.starts_with("OK "), "{reply}");
        if layout_only {
            assert!(reply.starts_with("OK removed from layout "), "{reply}");
        }
        for bridge in [&mut owner, &mut follower] {
            wait_for(bridge, "third card removed by pushed topology", |view| {
                (view.editor.nodes.len() == 2
                    && view.editor.nodes.iter().all(|node| node.node_id != ids[2]))
                .then_some(())
            });
        }
        let repeated = ctl(&roots[revoker], &format!("peers --revoke {}", ids[2]));
        assert!(
            repeated.starts_with("OK "),
            "cleanup must be idempotent: {repeated}"
        );
        let revoked_trust =
            std::fs::read_to_string(roots[revoker].join("config/trust.toml")).unwrap();
        let trusts = |text: &str, id: &str| {
            let store: toml::Value = toml::from_str(text).unwrap();
            store
                .get("peers")
                .and_then(toml::Value::as_array)
                .is_some_and(|peers| {
                    peers.iter().any(|peer| {
                        peer["node_id"].as_str() == Some(id)
                            && peer.get("revoked_at_unix_ms").is_none()
                    })
                })
        };
        assert!(
            !trusts(&revoked_trust, &ids[2]),
            "revoked trust must not remain active"
        );
        let retained_trust =
            std::fs::read_to_string(roots[1 - revoker].join("config/trust.toml")).unwrap();
        assert!(
            trusts(&retained_trust, &ids[2]),
            "no transitive trust removal"
        );
        drop(owner);
        drop(follower);
        a.stop();
        b.stop();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
