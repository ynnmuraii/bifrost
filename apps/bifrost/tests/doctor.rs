//! `bifrost doctor` against the real binary, in an isolated `--root`.
//!
//! The unit tests in `apps/bifrost-core/src/doctor.rs` prove the classification, the
//! aggregation and the redaction on injected facts. This file proves what those cannot: that
//! the shipped executable accepts the subcommand, that its process exit code really is the
//! aggregated verdict, and that `--json` is a document a script can parse — the exit code is
//! asserted *against* the statuses in the document, so a report that computed one and
//! returned the other fails here.
//!
//! Every scenario uses `--root`, so nothing here reads or writes a developer's profile, and
//! nothing is `--ignored`: doctor opens no input device and drives no desktop input.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The workspace binary under test.
fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bifrost"))
}

/// A directory no other test shares.
fn unique_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "bifrost-doctor-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("a clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("the root directory");
    root
}

/// A port nothing is listening on right now.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("a probe socket")
        .local_addr()
        .expect("a bound address")
        .port()
}

/// Two ports that are free **and different from each other**.
///
/// Two separate [`free_port`] calls can hand back the same number: the first listener is
/// dropped before the second one binds, so the OS is free to reuse it. A configuration whose
/// input and clipboard ports are equal is a real `core.ports` failure, so a fixture that
/// asks twice would fail at random. Both reservations are held at the same time here, which
/// is the only thing that makes them distinct; the child processes bind the released ports
/// themselves, so this is not an inherited-listener hand-off.
fn distinct_ports() -> (u16, u16) {
    let first = TcpListener::bind("127.0.0.1:0").expect("the first probe socket");
    let second = TcpListener::bind("127.0.0.1:0").expect("the second probe socket");
    let ports = (
        first.local_addr().expect("a bound address").port(),
        second.local_addr().expect("a bound address").port(),
    );
    drop((first, second));
    assert_ne!(ports.0, ports.1, "the OS handed back one port twice");
    ports
}

/// Writes a valid `config.toml` with the given ports and no peers.
fn write_config(root: &Path, port_input: u16, port_clipboard: u16) {
    let config_dir = root.join("config");
    std::fs::create_dir_all(&config_dir).expect("the config directory");
    let text = format!(
        r#"config_version = 2

[node]
display_name = "doctor"
can_own = true
claim_on_startup = false

[platform]
backend = "auto"

[network]
listen_address = "127.0.0.1"
port_input = {port_input}
port_clipboard = {port_clipboard}

[topology]
[[topology.displays]]
node = "self"
id = "dry-0"
logical = [0, 0, 1920, 1080]
primary = true
"#
    );
    std::fs::write(config_dir.join("config.toml"), text).expect("config.toml");
}

/// One `bifrost doctor` run.
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn doctor(root: &Path, extra: &[&str]) -> Run {
    let output = Command::new(binary())
        .arg("--root")
        .arg(root)
        .arg("doctor")
        .args(extra)
        .output()
        .expect("running bifrost doctor");
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The exit code the document's own statuses demand: `1` when any check is `fail`, else `0`.
///
/// Computed from the parsed document rather than hard-coded, so the assertion is "the process
/// agreed with its report", not "the process returned the number this test expected".
fn verdict_of(document: &serde_json::Value) -> i32 {
    let any_failed = document["checks"]
        .as_array()
        .expect("an array of checks")
        .iter()
        .any(|check| check["status"] == "fail");
    i32::from(any_failed)
}

/// Starts `bifrost run --dry-inject` for `root` and waits until it answers `status`.
fn start_core(root: &Path) -> Child {
    let mut child = Command::new(binary())
        .arg("--root")
        .arg(root)
        .args(["run", "--dry-inject"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning bifrost run");
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if let Ok(output) = Command::new(binary())
            .arg("--root")
            .arg(root)
            .arg("status")
            .output()
        {
            if output.status.success() {
                return child;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("the core did not answer `status` in time");
}

/// The real binary's `--json` document carries the schema version, covers every group, and
/// its process exit code agrees with the statuses inside the document — in **both**
/// directions.
///
/// Two roots, two directions, one invariant. The **broken** root collides its two ports,
/// which is a pure check and therefore the same on every host and in every run: that run must
/// exit 1. The **healthy** root must exit exactly what its own document says, which is 0
/// unless something failed.
///
/// The healthy root deliberately does **not** assert "nothing failed, therefore 0". Under
/// `cargo test --workspace` the test binaries run in parallel, and a port doctor probes can
/// be taken by another binary between this test's reservation and the probe — the report then
/// honestly says `fail` and the process honestly exits 1. Asserting a fixed 0 there made this
/// test flaky (it failed once in a full workspace run and passed three times in a row alone);
/// the invariant is what the contract actually promises, and it holds either way.
#[test]
fn the_real_binary_reports_a_schema_versioned_document_and_exits_by_its_verdict() {
    let root = unique_root("contract");
    let (input, clipboard) = distinct_ports();
    write_config(&root, input, clipboard);

    let run = doctor(&root, &["--json"]);
    let document: serde_json::Value = serde_json::from_str(&run.stdout).unwrap_or_else(|error| {
        panic!(
            "`--json` is not one JSON document: {error}\nstdout:\n{}",
            run.stdout
        )
    });

    // 1. The contract a consumer keys on is present and is a number.
    let schema = document["schema_version"]
        .as_u64()
        .expect("schema_version is a number");
    assert!(schema >= 1, "schema_version = {schema}");
    assert_eq!(
        document["app_version"].as_str(),
        Some(protocol::app_version()),
        "the document names the binary that produced it"
    );
    assert_eq!(
        document["language"],
        bifrost_gui::ui_text::Lang::from_system().code(),
        "the default language follows the system"
    );

    // 2. Every check carries the fields a script reads.
    let checks = document["checks"].as_array().expect("an array of checks");
    assert!(!checks.is_empty(), "the report is empty");
    for check in checks {
        assert!(check["id"].is_string(), "{check}");
        assert!(check["group"].is_string(), "{check}");
        assert!(check["detail"].is_string(), "{check}");
        assert!(
            matches!(
                check["status"].as_str(),
                Some("pass" | "warn" | "fail" | "skipped" | "unknown")
            ),
            "an unknown status would break every consumer: {check}"
        );
    }

    // 3. Every group the report promises is present.
    for group in ["build", "session", "paths", "core", "system"] {
        assert!(
            checks
                .iter()
                .any(|check| check["group"].as_str() == Some(group)),
            "no check in group {group}"
        );
    }

    // 4. The process exit code is the document's own verdict — whichever way it went. A
    //    parallel test binary can make a port probe fail, so the code is read from the
    //    report rather than pinned.
    assert_eq!(
        run.code,
        verdict_of(&document),
        "the process exit code disagrees with the statuses in its own report"
    );

    // 5. Doctor creates nothing it reports on.
    for name in ["data", "state", "run"] {
        assert!(
            !root.join(name).exists(),
            "doctor created {name}/ under an isolated root"
        );
    }
    let _ = std::fs::remove_dir_all(&root);

    // 6. The other direction, and the one that is deterministic: one real failure, and the
    //    process must exit 1. Colliding ports are a pure check, so this does not depend on
    //    the host's session, on a parallel test binary, or on anything else.
    let broken = unique_root("contract-broken");
    let port = free_port();
    write_config(&broken, port, port);
    let run = doctor(&broken, &["--json"]);
    let document: serde_json::Value = serde_json::from_str(&run.stdout).expect("JSON");
    let ports = document["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["id"] == "core.ports")
        .expect("the ports check")
        .clone();
    assert_eq!(ports["status"], "fail", "{ports}");
    assert_eq!(
        run.code,
        verdict_of(&document),
        "the process exit code disagrees with the statuses in its own report"
    );
    assert_eq!(run.code, 1, "one failed check must exit 1");
    let _ = std::fs::remove_dir_all(&broken);
}

/// A running core must forbid the port probe: with the configured input port held by
/// something else, the two runs must disagree — `fail` when no core runs, `skipped` when one
/// does. A report that probed anyway would show `fail` in both.
#[test]
fn a_running_core_changes_the_verdict_from_busy_to_skipped() {
    let root = unique_root("running");
    let (port, clipboard) = distinct_ports();
    write_config(&root, port, clipboard);
    let _occupant = TcpListener::bind(("127.0.0.1", port)).expect("the occupying listener");

    let stopped = doctor(&root, &["--json"]);
    let stopped_document: serde_json::Value = serde_json::from_str(&stopped.stdout).expect("JSON");
    let busy = stopped_document["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["id"] == "core.input_listener")
        .expect("the input listener check")
        .clone();
    assert_eq!(busy["status"], "fail", "{busy}");

    let mut core = start_core(&root);
    let running = doctor(&root, &["--json"]);
    let running_document: serde_json::Value = serde_json::from_str(&running.stdout).expect("JSON");
    let checks = running_document["checks"].as_array().expect("checks");
    for id in [
        "core.input_listener",
        "core.clipboard_listener",
        "core.discovery",
    ] {
        let check = checks
            .iter()
            .find(|check| check["id"] == id)
            .unwrap_or_else(|| panic!("{id} is missing"));
        assert_eq!(check["status"], "skipped", "{id}: {check}");
        assert_eq!(check["data"]["probed"], false, "{id}: {check}");
    }
    assert_eq!(
        checks
            .iter()
            .find(|check| check["id"] == "core.running")
            .expect("the running check")["status"],
        "pass"
    );
    // The verdict still matches the document, in the other direction.
    assert_eq!(running.code, verdict_of(&running_document));

    let _ = core.kill();
    let _ = core.wait();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn an_unreadable_control_endpoint_does_not_authorize_listener_probes() {
    let root = unique_root("control-failed");
    let (port, clipboard) = distinct_ports();
    write_config(&root, port, clipboard);
    // An ordinary file in place of the parent prevents traversal (ENOTDIR).
    std::fs::write(root.join("run"), "not a directory").unwrap();
    let run = doctor(&root, &["--json"]);
    let document: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    let checks = document["checks"].as_array().unwrap();
    let running = checks.iter().find(|c| c["id"] == "core.running").unwrap();
    assert_eq!(running["status"], "unknown");
    let input = checks
        .iter()
        .find(|c| c["id"] == "core.input_listener")
        .unwrap();
    assert!(running["data"].get("running").is_none());
    assert_eq!(input["data"]["probed"], false);
    std::fs::remove_dir_all(root).unwrap();
}

/// The human report is bilingual, and the language never changes the verdict.
#[test]
fn the_human_report_is_bilingual_and_the_language_never_changes_the_verdict() {
    let root = unique_root("human");
    let (input, clipboard) = distinct_ports();
    write_config(&root, input, clipboard);

    let ru = doctor(&root, &["--lang", "ru"]);
    let en = doctor(&root, &["--lang", "en"]);
    assert_eq!(ru.code, en.code, "the language changed the verdict");
    assert_ne!(ru.stdout, en.stdout, "both languages printed the same text");
    assert!(
        ru.stdout.contains("Диагностика Bifrost"),
        "the Russian report has no heading:\n{}",
        ru.stdout
    );
    assert!(
        en.stdout.contains("Bifrost diagnostics"),
        "the English report has no heading:\n{}",
        en.stdout
    );
    // The status words are localized too, and both languages reach the same verdict.
    assert!(
        ru.stdout.contains("[ОК]") || ru.stdout.contains("[ВНИМ]"),
        "the Russian report has no status word:\n{}",
        ru.stdout
    );
    assert!(
        en.stdout.contains("[PASS]") || en.stdout.contains("[WARN]"),
        "the English report has no status word:\n{}",
        en.stdout
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// An unknown option is a usage error (exit 2) and prints no report at all.
#[test]
fn an_unknown_option_is_a_usage_error_and_not_a_report() {
    let root = unique_root("usage");
    let (input, clipboard) = distinct_ports();
    write_config(&root, input, clipboard);

    let run = doctor(&root, &["--nope"]);
    assert_eq!(run.code, 2, "a usage error is exit 2:\n{}", run.stderr);
    assert!(
        run.stdout.trim().is_empty(),
        "a usage error must not print a report:\n{}",
        run.stdout
    );
    assert!(
        run.stderr.contains("unknown doctor option"),
        "{}",
        run.stderr
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn doctor_reports_backup_recovery_without_rewriting_the_primary() {
    let root = unique_root("recovered");
    let (input, clipboard) = distinct_ports();
    write_config(&root, input, clipboard);
    let primary = root.join("config/config.toml");
    let backup = primary.with_extension("toml.bak");
    std::fs::rename(&primary, &backup).unwrap();
    let bytes = std::fs::read(&backup).unwrap();
    for damaged in [false, true] {
        if damaged {
            std::fs::write(&primary, "config_version = 'private-value'").unwrap();
        }
        let run = doctor(&root, &["--json"]);
        let report: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
        let checks = report["checks"].as_array().unwrap();
        let config = checks.iter().find(|c| c["id"] == "paths.config").unwrap();
        assert_eq!(config["status"], "warn");
        assert_eq!(config["data"]["recovered_from_backup"], true);
        let ports = checks.iter().find(|c| c["id"] == "core.ports").unwrap();
        assert_eq!(ports["data"]["port_input"], input);
        assert_eq!(std::fs::read(&backup).unwrap(), bytes);
        assert_eq!(primary.exists(), damaged);
        if damaged {
            assert_eq!(
                std::fs::read_to_string(&primary).unwrap(),
                "config_version = 'private-value'"
            );
        }
    }
    std::fs::remove_file(backup).unwrap();
    let invalid = doctor(&root, &["--json"]);
    assert_eq!(invalid.code, 1);
    assert!(!invalid.stdout.contains("private-value"));
    std::fs::remove_dir_all(root).unwrap();
}

fn diagnostic_check<'a>(document: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    document["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| panic!("missing {id}"))
}

#[test]
fn listener_checks_never_quote_a_configuration_they_could_not_read() {
    let root = unique_root("invalid-config");
    let directory = root.join("config");
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(directory.join("config.toml"), "config_version = 'invalid'").unwrap();
    let run = doctor(&root, &["--json", "--lang", "en"]);
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(diagnostic_check(&doc, "paths.config")["status"], "fail");
    for id in [
        "core.input_listener",
        "core.clipboard_listener",
        "core.discovery",
    ] {
        let check = diagnostic_check(&doc, id);
        assert_eq!(check["status"], "skipped", "{id}");
        assert_eq!(check["data"]["probed"], false);
        assert!(check["data"].get("port").is_none());
        assert!(
            check["detail"]
                .as_str()
                .unwrap()
                .contains("the configuration could not be read"),
            "{check}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn colliding_tcp_ports_do_not_suppress_the_independent_discovery_probe() {
    let root = unique_root("collision");
    let port = free_port();
    write_config(&root, port, port);
    use std::io::Write;
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(root.join("config/config.toml"))
            .unwrap(),
        "\n[clipboard]\nenabled = true"
    )
    .unwrap();
    let run = doctor(&root, &["--json", "--lang", "ru"]);
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    let collision = diagnostic_check(&doc, "core.ports");
    assert_eq!(collision["status"], "fail");
    for id in ["core.input_listener", "core.clipboard_listener"] {
        let check = diagnostic_check(&doc, id);
        assert_eq!(check["status"], "skipped", "{id}");
        assert_eq!(check["detail"], collision["detail"]);
        assert_eq!(check["data"]["probed"], false);
    }
    let discovery = diagnostic_check(&doc, "core.discovery");
    assert_eq!(discovery["data"]["probed"], true, "{discovery}");
    assert_eq!(discovery["data"]["port"], 47902);
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn an_unsafe_tray_marker_is_unknown_and_is_never_followed_or_repaired() {
    use std::os::unix::fs::{symlink, DirBuilderExt};
    let root = unique_root("tray-unreadable");
    let runtime = root.join("runtime");
    let instance = runtime.join("bifrost");
    let marker = instance.join("tray.ready");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&instance)
        .unwrap();
    let report = || {
        let output = Command::new(binary())
            .arg("--root")
            .arg(&root)
            .args(["doctor", "--json"])
            .env("XDG_RUNTIME_DIR", &runtime)
            .output()
            .unwrap();
        let doc = serde_json::from_slice(&output.stdout).unwrap();
        diagnostic_check(&doc, "system.tray").clone()
    };
    assert_eq!(report()["status"], "warn");
    symlink("not-a-marker", &marker).unwrap();
    let unknown = report();
    assert_eq!(unknown["status"], "unknown");
    assert!(unknown["data"].get("icon_on_screen").is_none());
    assert!(marker.is_symlink());
    assert!(!instance.join("not-a-marker").exists());
    std::fs::remove_dir_all(root).unwrap();
}

/// A trust store with a real record must show up as counts and never as its contents.
#[test]
fn a_report_never_prints_a_path_a_key_or_an_address() {
    let root = unique_root("redaction");
    let (input, clipboard) = distinct_ports();
    write_config(&root, input, clipboard);
    let config_dir = root.join("config");
    let text = concat!(
        "[[peers]]\n",
        "node_id = \"3cf688e9bdd35236e2a585a8e6f376f90480c7b3328a37263729f751da7a177a\"\n",
        "display_name = \"Secret Laptop\"\n",
        "last_address = \"192.168.1.10:47901\"\n",
        "paired_at_unix_ms = 1\n",
        "clipboard_allowed = false\n",
    );
    // The fixture must be a store doctor can load: a record missing a required field is
    // Corrupt, and then the counts this test asserts on are absent for a reason that has
    // nothing to do with redaction.
    identity::TrustStore::from_toml(text).expect("the fixture is a loadable trust store");
    std::fs::write(config_dir.join("trust.toml"), text).expect("trust.toml");

    let run = doctor(&root, &["--json"]);
    let text = doctor(&root, &["--lang", "en"]).stdout;
    for secret in [
        "3cf688e9bdd35236e2a585a8e6f376f90480c7b3328a37263729f751da7a177a",
        "Secret Laptop",
        "192.168.1.10",
        "trust.toml",
        "config.toml",
        "identity.key",
    ] {
        assert!(!run.stdout.contains(secret), "{secret:?} is in the JSON");
        assert!(!text.contains(secret), "{secret:?} is in the report");
    }
    let document: serde_json::Value = serde_json::from_str(&run.stdout).expect("JSON");
    let trust = document["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["id"] == "paths.trust_store")
        .expect("the trust check")
        .clone();
    assert_eq!(trust["data"]["records"], 1, "{trust}");
    assert_eq!(trust["data"]["active"], 1, "{trust}");
    let _ = std::fs::remove_dir_all(&root);
}
