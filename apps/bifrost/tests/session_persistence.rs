//! The session loop remains responsive while another process holds the config lock.
//!
//! Two real cores run in the harness; the test process holds the same file lock a second
//! `bifrost` (a CLI, a restart) would, then asks the core to claim, abandon and ping. Claiming
//! changes the persisted ownership pair — the write that used to run inside the loop and wait
//! out the lock. A lease release and the focus/pressed state are checked under the same lock,
//! because those are the actions a stalled loop actually owes the user.

mod common;

use std::time::{Duration, Instant};

fn field<'a>(line: &'a str, name: &str) -> &'a str {
    line.split_whitespace()
        .find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("{line:?} has no {name}"))
}

#[test]
fn claim_release_and_ping_answer_while_a_foreign_writer_holds_the_config_lock() {
    let _serial = common::serial();
    let (harness, ()) = common::Harness::start_with(false, true, |a, b| {
        for root in [a, b] {
            std::fs::create_dir_all(root.join("run/control-dry")).expect("dry controls");
        }
        let path = a.join("config/config.toml");
        let mut config = config::Config::load(&path).expect("source configuration");
        config.node.claim_on_startup = false;
        config.save(&path).expect("disable the startup claim");
    });
    for node in [&harness.a, &harness.b] {
        node.wait_for(
            "link and dry agent ready",
            Duration::from_secs(20),
            |status| status.members >= 1 && status.agent == "ready" && status.backend != "-",
        )
        .expect("the linked dry cores must be ready");
    }
    let path = harness.a.root.join("config").join("config.toml");
    assert!(
        path.exists(),
        "the core has a configuration at {}",
        path.display()
    );

    // The durable pair at startup, so the expectation after a claim names a specific value.
    let initial = config::Config::load(&path).expect("the startup configuration");
    let initial_serial = initial.workspace.owner_claim_serial;
    let local = harness.a.ctl("status").expect("status before the lock");
    let local_node = field(&local, "node").to_owned();

    let foreign = config::FileLock::acquire(&path).expect("a foreign writer's lock");

    // `claim` ACKs the hand-over to the FSM; the ownership grant arrives through the link, so
    // the decision to persist is observed by waiting for the owner role, not by reading the
    // ACK as a grant.
    let claim_started = Instant::now();
    let claim = harness.a.ctl("claim").expect("the claim is answered");
    assert!(claim.starts_with("OK"), "{claim}");
    assert!(
        claim_started.elapsed() < Duration::from_secs(2),
        "claim took {:?} behind a foreign writer",
        claim_started.elapsed()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut status = String::new();
    while Instant::now() < deadline {
        status = harness.a.ctl("status").expect("status under the lock");
        if field(&status, "role") == "owner" && field(&status, "owner") != "-" {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        field(&status, "role"),
        "owner",
        "no ownership grant: {status}"
    );
    let decided_serial: u64 = field(&status, "serial").parse().expect("a serial");
    assert!(
        decided_serial > initial_serial,
        "the granted serial must advance: {status}"
    );
    assert_eq!(
        field(&status, "focus"),
        "Local",
        "the claiming node focuses locally: {status}"
    );
    assert_eq!(field(&status, "pressed"), "0", "{status}");
    harness
        .b
        .wait_for(
            "peer observes the owner",
            Duration::from_secs(5),
            |status| status.owner == local_node,
        )
        .expect("the peer must see the grant before the switch");

    // Establish an actual active remote lease before asking the owner to abandon it.
    harness.a.switch(&harness.b.id).expect("switch is answered");
    for node in [&harness.a, &harness.b] {
        node.wait_for("remote lease active", Duration::from_secs(5), |status| {
            status.focus == "Remote"
        })
        .expect("the lease must be active before abandon");
    }

    // A lease release under the same lock: abandon must not wait for the config write.
    let abandon = harness.a.ctl("abandon").expect("the release is answered");
    assert!(abandon.starts_with("OK"), "{abandon}");
    for node in [&harness.a, &harness.b] {
        node.wait_for("lease released", Duration::from_secs(5), |status| {
            status.focus == "Local" && status.pressed == 0
        })
        .expect("both endpoints must release before unlocking");
    }

    let ping_started = Instant::now();
    let ping = control_ping(&harness.a);
    assert!(ping.contains("pong"), "{ping}");
    assert!(
        ping_started.elapsed() < Duration::from_secs(2),
        "ping took {:?} while a foreign writer held the config lock",
        ping_started.elapsed()
    );

    drop(foreign);
    // Once the lock is gone the queued intent lands: a specific new pair, not merely non-zero.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut observed = None;
    while Instant::now() < deadline {
        if let Ok(config) = config::Config::load(&path) {
            if config.workspace.owner_claim_serial > initial_serial {
                observed = Some(config.workspace);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let workspace = observed.expect("the new ownership pair was not persisted");
    assert_eq!(
        workspace.owner_claim_serial, decided_serial,
        "the exact serial the core decided is the one that must survive"
    );
    let durable = workspace
        .owner_node_id
        .replace(['-', ':'], "")
        .to_lowercase();
    let expected = local_node.replace(['-', ':'], "").to_lowercase();
    assert_eq!(
        durable, expected,
        "the persisted owner is the claiming node"
    );
}

#[test]
fn applied_layout_reply_waits_for_durability_without_stalling_ping() {
    let _serial = common::serial();
    let harness = common::Harness::start_with_displays();
    harness.wait_linked();
    let config_path = harness.a.root.join("config/config.toml");
    let before = config::Config::load(&config_path)
        .expect("startup config")
        .topology
        .revision;
    let edit = harness.dir.join("durable-layout.toml");
    std::fs::write(&edit, "[[displays]]\nnode = \"self\"\nid = \"durable-panel\"\nlogical = [0.0, 0.0, 1920.0, 1080.0]\nprimary = true\n")
        .expect("valid layout");
    let held = config::FileLock::acquire(&config_path).expect("foreign writer");
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let node = &harness.a;
        let command = format!("layout edit {}", edit.display());
        scope.spawn(move || {
            let _ = send.send(node.ctl(&command));
        });
        let premature = receive.recv_timeout(Duration::from_millis(300));
        let pong = control_ping(&harness.a);
        assert!(pong.contains("pong"), "{pong}");
        drop(held);
        assert!(premature.is_err(), "applied reply preceded durable storage");
        let reply = receive
            .recv_timeout(Duration::from_secs(10))
            .expect("reply after unlock")
            .expect("layout applied");
        assert!(reply.starts_with("OK"), "{reply}");
    });
    let after = config::Config::load(&config_path).expect("saved layout");
    assert!(
        after.topology.revision > before,
        "the acknowledged revision must survive reload"
    );
}

fn control_ping(node: &common::Node) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("control runtime");
    runtime.block_on(async {
        let endpoint = ipc::transport::ctl_endpoint(&common::paths_under(&node.root))
            .expect("control endpoint");
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut stream = ipc::transport::connect(&endpoint)
                .await
                .expect("control connection");
            stream.write_all(b"ping\n").await.expect("ping request");
            stream.flush().await.expect("flush ping");
            let mut reply = String::new();
            BufReader::new(stream)
                .read_line(&mut reply)
                .await
                .expect("ping reply");
            reply
        })
        .await
        .expect("ping timed out")
    })
}

fn pending_edits(node: &common::Node) -> Vec<protocol::ipc::PendingEdit> {
    use protocol::ipc::gui_frame::Msg;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("GUI runtime");
    runtime.block_on(async {
        let stream = ipc::transport::connect(&common::gui_endpoint_of(&node.root))
            .await
            .expect("GUI connection");
        let mut link = ipc::GuiLink::new(stream);
        link.send(1, Msg::ListPendingEdits(protocol::ipc::ListPendingEdits {}))
            .await
            .expect("list pending");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let frame = link.recv().await.expect("GUI response");
                if frame.request_id == 1 {
                    match frame.msg.expect("response message") {
                        Msg::PendingEdits(edits) => break edits.edits,
                        other => panic!("unexpected GUI response: {other:?}"),
                    }
                }
            }
        })
        .await
        .expect("pending edits response")
    })
}

#[test]
fn pending_edit_survives_restart_with_its_stale_base_and_gui_id() {
    let _serial = common::serial();
    let mut harness = common::Harness::start(true, true);
    harness.wait_linked();
    let proxy = harness.proxy.as_ref().expect("proxy");
    proxy.blackhole();
    harness
        .b
        .wait_for("partition", Duration::from_secs(20), |s| s.members == 0)
        .expect("partition observed");
    let document = "[[displays]]\nnode = \"self\"\nid = \"pending-panel\"\nlogical = [0.0, 0.0, 1920.0, 1080.0]\nprimary = true\n";
    let path = harness.dir.join("pending-edit.toml");
    std::fs::write(&path, document).expect("edit document");
    let edit = format!("layout edit {}", path.display());
    let refusal = harness
        .b
        .ctl(&edit)
        .expect_err("partition retains the edit");
    assert!(refusal.contains("NO_COORDINATOR"), "{refusal}");
    let before = pending_edits(&harness.b);
    assert_eq!(before.len(), 1);
    let pending_file = harness
        .b
        .root
        .join("config")
        .join(config::paths::LAYOUT_PENDING_FILE);
    assert!(pending_file.exists(), "pending edit was not persisted");

    let winner = harness.dir.join("winner.toml");
    std::fs::write(&winner, document.replace("pending-panel", "winner-panel"))
        .expect("winner document");
    harness
        .a
        .ctl(&format!("layout edit {}", winner.display()))
        .expect("winner applies");

    harness.proxy.as_ref().expect("proxy").forward();
    let deadline = Instant::now() + Duration::from_secs(20);
    let winning = harness.a.ctl("layout show").expect("winner layout");
    loop {
        let follower = harness.b.ctl("layout show").expect("follower layout");
        if field(&follower, "revision") == field(&winning, "revision")
            && field(&follower, "author") == field(&winning, "author")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "winner was not replicated: {follower}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let winning_revision: u64 = field(&winning, "revision").parse().expect("revision");
    while Instant::now() < deadline {
        if config::Config::load(&harness.b.root.join("config/config.toml"))
            .is_ok_and(|config| config.topology.revision == winning_revision)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        config::Config::load(&harness.b.root.join("config/config.toml"))
            .expect("follower config")
            .topology
            .revision,
        winning_revision,
        "the changed applied revision must survive restart"
    );
    harness.b.restart_without_input();
    harness
        .b
        .wait_for("restarted core rejoined", Duration::from_secs(20), |s| {
            s.agent == "ready" && s.members >= 1 && s.owner == harness.a.id
        })
        .expect("restart rejoined the coordinator");
    let after = pending_edits(&harness.b);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].edit_id, before[0].edit_id);
    assert_eq!(after[0].base_revision, before[0].base_revision);
    assert_eq!(after[0].base_author, before[0].base_author);
    assert_eq!(after[0].layout_toml, before[0].layout_toml);
    assert_eq!(
        field(
            &harness.b.ctl("layout show").expect("layout show"),
            "pending"
        ),
        "yes"
    );
    let conflict = harness
        .b
        .ctl("layout apply")
        .expect_err("stale base must conflict");
    assert!(conflict.contains("LAYOUT_CONFLICT"), "{conflict}");
    assert_eq!(pending_edits(&harness.b)[0].edit_id, before[0].edit_id);
    harness
        .b
        .ctl("layout discard")
        .expect("discard selected edit");
    assert!(
        !pending_file.exists(),
        "discard replied before the sidecar was removed"
    );
    assert!(pending_edits(&harness.b).is_empty());
}
