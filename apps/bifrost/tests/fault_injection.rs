//! Fault injection for the E2 gate: 1000 transitions, a broken link, a dead agent.
//!
//! `docs/06-development-plan.md` (gate after E2: «стабилен ли FSM — если есть залипания или
//! дубли, не добавлять функции до исправления») and `docs/07-quality-security.md`
//! («Fault injection») ask for exactly these runs, and `AC-01`/`AC-02`/`AC-14` are the
//! criteria they measure. Every scenario drives two real `bifrost-core` processes on loopback
//! through the control channel — the E2 slice as a user runs it, with dry agents standing
//! in for the OS input.
//! Dry file controls also cover held-edge refusal storms, emergency cancellation in
//! Preparing, local click passthrough during failed Temporary capture, and stale
//! topology edges without a live link. None of these controls inject desktop input.
//! Short Temporary captures are observed from the agent's durable log concurrently
//! with the switch CLI; click completion must precede the logged capture release.
//!
//! ```text
//! # the fast variant that runs with the workspace suite (50 cycles + the fault cases)
//! cargo test -p bifrost --test fault_injection
//!
//! # the full run: 1000 cycles, and the suspend case
//! cargo test -p bifrost --test fault_injection -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The harness is `tests/common/mod.rs`; it polls `status` instead of sleeping, so a slow
//! host stretches a wait rather than breaking a test, and it reports the latency it
//! measured even when the assertion passes.

mod common;

use common::{Harness, AC_02_BUDGET_MS, HOST_SLACK_MS, LEASE_TTL_MS};
use std::time::{Duration, Instant};

/// The budget a shared host may add on top of the product's promise.
fn budget_with_slack() -> f64 {
    (AC_02_BUDGET_MS + HOST_SLACK_MS) as f64
}

/// One of the harness's own numbers, printed so a passing run still reports it.
fn report(label: &str, values: &[f64]) {
    if values.is_empty() {
        println!("{label}: no samples");
        return;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    let pick = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
    println!(
        "{label}: n={} p50={:.1}ms p95={:.1}ms p99={:.1}ms max={:.1}ms",
        sorted.len(),
        pick(0.50),
        pick(0.95),
        pick(0.99),
        sorted[sorted.len() - 1],
    );
}

/// The first `Local` the node logged at or after `after_ms`.
fn local_after(node: &common::Node, after_ms: i64) -> Option<i64> {
    node.focus_events()
        .into_iter()
        .find(|(at, value)| *at >= after_ms && value == "Local")
        .map(|(at, _)| at)
}

/// Runs `cycles` switch cycles and asserts the invariants of every one of them.
///
/// Returns the source's own latencies: `to_remote` and `to_local`, from the log's
/// `control request request=Switch` to the focus line it produced.
fn run_cycles(harness: &Harness, cycles: usize) -> (Vec<f64>, Vec<f64>) {
    let started = Instant::now();
    for cycle in 0..cycles {
        harness.cycle();
        if cycle % 100 == 99 {
            println!(
                "  {}/{} cycles ({:?})",
                cycle + 1,
                cycles,
                started.elapsed()
            );
        }
    }
    let windows = harness.a.switch_windows();
    let mut to_remote = Vec::new();
    let mut to_local = Vec::new();
    for window in &windows {
        for (state, latency) in window {
            match state.as_str() {
                "Remote" => to_remote.push(*latency),
                "Local" => to_local.push(*latency),
                _ => {}
            }
        }
    }
    (to_remote, to_local)
}

/// The plain slice: a link, a transition, and a clean return.
#[test]
fn a_pair_links_and_returns_to_local_with_an_empty_ledger() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(false, false);
    harness.wait_linked();
    harness.cycle();
    let status = harness.a.status().expect("status");
    assert_eq!(status.focus, "Local");
    assert_eq!(status.pressed, 0);
    assert_eq!(status.peer, "-");
}

/// A held edge is one intent, not an unbounded stream of prepare retries.
#[test]
fn an_always_refusing_peer_gets_at_most_five_attempts_in_ten_seconds() {
    let _serial = common::serial();
    let harness = Harness::start_fault_controls(false, true);
    harness.wait_linked();
    harness.a.wait_dry_capture("Observe");
    harness.a.seed_dry_pointer(1600.0, 540.0);
    let before = harness.a.marked("pointer reached a link edge").len();
    harness.a.hold_dry_pointer(1960.0, 540.0);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        assert!(
            harness.a.marked("pointer reached a link edge").len() - before <= 5,
            "a held pointer caused a transition storm against a refusing peer"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let attempts = harness.a.marked("pointer reached a link edge").len() - before;
    assert!(
        attempts > 0,
        "the held edge must actually exercise preparation"
    );
    assert!(attempts <= 5, "{attempts} attempts in ten seconds");
    harness
        .a
        .wait_for(
            "failed preparation releases input",
            Duration::from_secs(2),
            |s| s.is_idle(),
        )
        .expect("a refusal must leave input local");
    assert!(
        harness
            .a
            .focus_events()
            .iter()
            .any(|(_, focus)| focus == "Preparing"),
        "the refusing receiver must be reached, not bypassed by a source preflight"
    );
    assert!(
        !harness
            .a
            .focus_events()
            .iter()
            .any(|(_, focus)| focus == "Remote"),
        "the always-refusing receiver must never gain input"
    );
}

/// The emergency interrupts a pending prepare, without waiting for its timeout.
#[test]
fn emergency_during_preparing_returns_local_within_one_hundred_milliseconds() {
    let _serial = common::serial();
    let harness = Harness::start_fault_controls(true, false);
    harness.wait_linked();
    harness.proxy.as_ref().expect("proxy").blackhole();
    harness.a.switch(&harness.b.id).expect("start preparation");
    // `Temporary` is commanded inside `Preparing`, so the state is armed here. Fire at
    // once: a `status` round trip spawns a second CLI process (up to five attempts with
    // 100 ms sleeps) and on a loaded runner outlives the 200 ms prepare, so the check saw
    // the timeout's `Local`. The phase is read from the FSM's own log below instead.
    harness.a.wait_dry_capture("Temporary");
    let fired = common::now_millis();
    harness.a.trigger_emergency();
    harness
        .a
        .wait_for("emergency restores Local", Duration::from_secs(2), |s| {
            s.is_idle()
        })
        .expect("emergency must release the pending prepare");
    let local = local_after(&harness.a, fired).expect("Local transition after emergency");
    assert!(
        local - fired <= 100,
        "emergency took {}ms during Preparing (budget 100ms)",
        local - fired
    );
    assert!(
        harness
            .a
            .focus_events()
            .iter()
            .any(|(_, focus)| focus == "Preparing"),
        "the emergency must interrupt a Preparing phase, not an already-local node"
    );
    harness.a.wait_dry_capture("Observe");
}

/// Temporary does not suppress discrete local input even if the prepare times out.
#[test]
fn a_click_during_a_failed_temporary_capture_reaches_the_local_desktop() {
    let _serial = common::serial();
    let harness = Harness::start_fault_controls(true, false);
    harness.wait_linked();
    harness.proxy.as_ref().expect("proxy").blackhole();
    let before = harness.a.dry_local_passthrough();
    let started = common::now_millis();
    let (temporary, clicked) = std::thread::scope(|scope| {
        // Watch concurrently: the switch CLI can return after the short capture ended.
        let click = scope.spawn(|| {
            let temporary = harness.a.wait_dry_capture_started("Temporary", started);
            harness.a.trigger_dry_click();
            let deadline = Instant::now() + Duration::from_secs(2);
            while harness.a.dry_local_passthrough() == before {
                assert!(
                    Instant::now() < deadline,
                    "the local click was lost during Preparing"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            (temporary, common::now_millis())
        });
        harness.a.switch(&harness.b.id).expect("start preparation");
        click.join().expect("click observer")
    });
    assert_eq!(
        harness.a.dry_local_passthrough() - before,
        2,
        "both the local button down and up must pass through exactly once"
    );
    harness
        .a
        .wait_for("prepare times out", Duration::from_secs(2), |s| s.is_idle())
        .expect("failed Temporary capture must release input");
    assert_eq!(harness.a.dry_local_passthrough() - before, 2);
    harness.a.wait_dry_capture("Observe");
    let agent_log = std::fs::read_to_string(harness.a.root.join("state/logs/bifrost-agent.log"))
        .expect("agent capture log");
    let released = agent_log
        .lines()
        .filter(|line| {
            line.contains("self-timeout of a temporary capture")
                || line.contains("dry mode: buffered events would be replayed locally")
        })
        .filter_map(common::utc_millis)
        .find(|at| *at >= temporary)
        .expect("failed Temporary capture must log its release");
    assert!(
        clicked >= temporary && clicked < released,
        "the click must pass through during Temporary, not after its release"
    );
    // Re-observe after teardown deliberately: a current-mode snapshot loses this evidence.
    assert_eq!(
        harness.a.wait_dry_capture_started("Temporary", started),
        temporary
    );
    assert!(
        !harness
            .a
            .focus_events()
            .iter()
            .any(|(_, focus)| focus == "Remote"),
        "the blackholed prepare must not commit"
    );
}

#[test]
fn remote_clicks_deliver_both_edges_immediately_and_after_settling() {
    let _serial = common::serial();
    let harness = Harness::start_fault_controls(false, false);
    harness.wait_linked();
    harness.a.switch(&harness.b.id).expect("start remote lease");
    harness
        .a
        .wait_for("A is Remote", Duration::from_secs(10), |status| {
            status.focus == "Remote"
        })
        .expect("source must enter Remote");
    for click in 1..=2 {
        harness.a.trigger_dry_click();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let actual = harness.b.dry_injected_buttons();
            if actual.len() >= click * 2 {
                assert_eq!(
                    actual,
                    ["Left Down", "Left Up"].repeat(click),
                    "receiver must apply every click edge exactly once and in order"
                );
                break;
            }
            assert!(Instant::now() < deadline, "remote click lost: {actual:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
        if click == 1 {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
    harness.return_to_local();
    assert_eq!(
        harness.b.dry_injected_buttons(),
        ["Left Down", "Left Up"].repeat(2)
    );
    for (node, stage) in [(&harness.a, "captured_edges"), (&harness.b, "inject_edges")] {
        let log = node.log();
        let snapshot = log
            .lines()
            .find(|line| {
                line.contains("lease liveness diagnostics") && line.contains("final_snapshot=true")
            })
            .expect("lease end must retain its final input counters");
        let edges = snapshot
            .split_once(&format!("{stage}="))
            .expect("stage counters in final snapshot")
            .1
            .split('}')
            .next()
            .expect("counter fields");
        assert!(
            edges.contains("buttons_down: 2, buttons_up: 2"),
            "both clicks must remain counted after summary throttling: {snapshot}"
        );
    }
}

/// The wheel is the one input whose loss leaves no trace on either side, so it gets the
/// statement the clicks get: every detent the source scrolls arrives at the receiver as its
/// own event, in order, at 120 units each, and the motion path never merges a run of them
/// away.
#[test]
fn remote_wheel_detents_reach_the_receiver_one_by_one() {
    let _serial = common::serial();
    let harness = Harness::start_fault_controls(false, false);
    harness.wait_linked();
    harness.a.switch(&harness.b.id).expect("start remote lease");
    harness
        .a
        .wait_for("A is Remote", Duration::from_secs(10), |status| {
            status.focus == "Remote"
        })
        .expect("source must enter Remote");
    // Down, down, up, down: the first two share a direction — the run a coalescer would be
    // tempted to merge — and the third reverses it.
    for (index, detents) in [1, 1, -1, 1].into_iter().enumerate() {
        harness.a.trigger_dry_wheel(detents);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let actual = harness.b.dry_injected_wheel();
            if actual.len() > index {
                assert_eq!(actual.len(), index + 1, "one event per detent: {actual:?}");
                break;
            }
            assert!(Instant::now() < deadline, "remote wheel lost: {actual:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    harness.return_to_local();
    assert_eq!(
        harness.b.dry_injected_wheel(),
        ["0 120", "0 120", "0 -120", "0 120"],
        "every detent must arrive exactly once, in order, at 120 units"
    );
    // The liveness line carries the wheel at every stage it prints, so a live run can tell
    // "the source never scrolled" from "the receiver never got it".
    for (node, stage) in [(&harness.a, "captured_edges"), (&harness.b, "inject_edges")] {
        let log = node.log();
        let snapshot = log
            .lines()
            .find(|line| {
                line.contains("lease liveness diagnostics") && line.contains("final_snapshot=true")
            })
            .expect("lease end must retain its final input counters");
        let edges = snapshot
            .split_once(&format!("{stage}="))
            .expect("stage counters in final snapshot")
            .1
            .split('}')
            .next()
            .expect("counter fields");
        assert!(
            edges.contains("wheel_v: 4, wheel_h: 0"),
            "all four detents must remain counted after summary throttling: {snapshot}"
        );
    }
}

/// A stale topology link cannot arm suppression when its transport is absent.
#[test]
fn a_held_edge_without_a_live_link_never_enters_preparing() {
    let _serial = common::serial();
    let harness = Harness::start_fault_controls(false, false);
    harness.wait_linked();
    harness.a.wait_dry_capture("Observe");
    harness.a.seed_dry_pointer(1600.0, 540.0);
    common::Node::kill_pid(harness.b.pid()).expect("stop the dry peer");
    harness
        .a
        .wait_for("peer link is gone", Duration::from_secs(10), |s| {
            s.members == 0 && s.is_idle()
        })
        .expect("the source must observe link loss");
    let before = harness.a.focus_events().len();
    harness.a.hold_dry_pointer(1960.0, 540.0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        assert!(
            harness.a.focus_events()[before..]
                .iter()
                .all(|(_, focus)| focus != "Preparing"),
            "a dead peer must be rejected before Temporary capture"
        );
        assert!(harness.a.status().expect("unlinked status").is_idle());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A restored source must reconcile a newer remembered pair without a manual claim.
#[test]
fn restored_owner_reconciles_a_receivers_higher_serial_before_switching() {
    let _serial = common::serial();
    const SOURCE_SERIAL: u64 = 1;
    const RECEIVER_SERIAL: u64 = 2;
    let (harness, ()) = Harness::start_with(false, false, |a_root, b_root| {
        common::seed_restored_source_owner(a_root, b_root, SOURCE_SERIAL, RECEIVER_SERIAL);
    });
    harness.wait_linked();

    let source = harness
        .a
        .wait_for(
            "restored source adopts at least the receiver's remembered serial",
            Duration::from_secs(20),
            |status| {
                status.role == "owner"
                    && status.owner == harness.a.id
                    && status.serial >= RECEIVER_SERIAL
            },
        )
        .expect("the lower restored source pair must reconcile automatically");
    let receiver = harness
        .b
        .wait_for(
            "receiver agrees on the restored source's ownership pair",
            Duration::from_secs(20),
            |status| status.owner == source.owner && status.serial == source.serial,
        )
        .expect("both cores must agree on the same ownership pair");
    assert_eq!(receiver.owner, harness.a.id);
    assert_eq!(receiver.serial, source.serial);
    assert!(source.serial > SOURCE_SERIAL);

    // Only normal switch requests: Remote on both, then Local with no pressed inputs.
    harness.cycle();
    for node in [&harness.a, &harness.b] {
        let status = node.status().expect("status after returning Local");
        assert_eq!(status.owner, source.owner);
        assert_eq!(status.serial, source.serial);
        assert!(
            status.is_idle(),
            "cleanup must leave no lease or keys: {status:?}"
        );
    }
}

/// The CI variant of the 1000-cycle run: fifty transitions, every invariant checked.
#[test]
fn fifty_transitions_run_in_ci() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(false, false);
    harness.wait_linked();
    let (to_remote, to_local) = run_cycles(&harness, 50);
    assert_eq!(
        to_remote.len(),
        50,
        "every switch to the peer must be logged"
    );
    assert_eq!(to_local.len(), 50, "every return must be logged");
    report("switch -> Remote", &to_remote);
    report("switch -> Local", &to_local);
    // A transition is tens of milliseconds on an idle host; five seconds is the
    // "something is wrong" line, not a performance target.
    for latency in to_remote.iter().chain(&to_local) {
        assert!(
            *latency < 5_000.0,
            "a transition took {latency} ms, which is a stall rather than a transition"
        );
    }
}

/// `AC-01`: 1000 transitions to the peer and back, with no stuck focus and no lost edges.
///
/// Ignored by default because it takes minutes; `docs/07-quality-security.md` asks for it
/// before the E2 gate is called closed.
#[test]
#[ignore = "1000 cycles: cargo test -p bifrost --test fault_injection -- --ignored --nocapture --test-threads=1"]
fn a_thousand_transitions_leave_no_lease_and_no_held_input() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(false, false);
    harness.wait_linked();
    let started = Instant::now();
    let (to_remote, to_local) = run_cycles(&harness, 1000);
    println!("1000 cycles in {:?}", started.elapsed());
    report("switch -> Remote", &to_remote);
    report("switch -> Local", &to_local);
    assert_eq!(to_remote.len(), 1000);
    assert_eq!(to_local.len(), 1000);
    for latency in to_remote.iter().chain(&to_local) {
        assert!(*latency < 5_000.0, "a transition took {latency} ms");
    }
}

/// The edge trigger, without the control channel: `--dry-motion` walks the pointer out
/// and back, and the geometry resolves both crossings.
#[test]
fn the_edge_trigger_drives_a_cycle_without_the_ctl_channel() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(false, true);
    harness.wait_linked();
    // The aid walks 1600 -> 1960 (crossing 1920) after a three-second lead-in, pauses a
    // second, and walks back to 1200, so the whole round trip is over in ~8 s.
    harness
        .a
        .wait_for("the edge crossing", Duration::from_secs(30), |status| {
            status.focus == "Remote"
        })
        .expect("the pointer must cross the configured edge");
    harness
        .b
        .wait_for(
            "the peer is the receiver",
            Duration::from_secs(10),
            |status| status.focus == "Remote",
        )
        .expect("the peer must receive the lease");
    harness
        .a
        .wait_for("the return sweep", Duration::from_secs(30), |status| {
            status.is_idle()
        })
        .expect("the return sweep must release the lease");
    harness
        .b
        .wait_for("the peer returns", Duration::from_secs(10), |status| {
            status.is_idle()
        })
        .expect("the peer must return to Local");
    harness.assert_idle_or_remote("Local");
    assert!(
        harness.a.switch_windows().is_empty(),
        "the edge cycle must not need the control channel"
    );
}

/// A return to `Local` tears the session capture down — and with it the owner's own
/// observation of the local pointer. If the owner does not re-arm it, the observer is
/// latched as armed forever and no later edge crossing can start: the pointer is never
/// watched again, so the second crossing never happens.
#[test]
fn the_owner_re_arms_its_observation_after_returning_to_local() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(false, false);
    harness.wait_linked();
    // `wait_linked` returns when the status says owner; the observation is armed a moment
    // later (the claim itself takes the grant window, and the arm follows it), so wait for
    // the arm rather than reading the count in the same breath as the ownership change.
    let deadline = Instant::now() + Duration::from_secs(10);
    while harness.a.observe_arms() < 1 {
        assert!(
            Instant::now() < deadline,
            "the owning source must observe the local pointer once the workspace is its own"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let armed_before = harness.a.observe_arms();

    // Observation is armed on a session tick, not synchronously with Local. Wait after
    // each return: two ctl-driven cycles can otherwise finish inside one tick and
    // legitimately share the same final re-arm.
    for cycle in 1..=2 {
        harness.cycle();
        let deadline = Instant::now() + Duration::from_secs(10);
        while harness.a.observe_arms() < armed_before + cycle {
            let armed = harness.a.observe_arms();
            assert!(
                Instant::now() < deadline,
                "the owner stopped observing after {armed} arm(s): return {cycle} must \
                 restore a live observer (while {armed_before} were expected before the cycles)"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The owner's observation follows the agent's capture, it does not latch. The emergency
/// combination pressed while the node is already `Local` tears that capture down on the
/// agent with no FSM transition (core's `on_emergency` is a no-op on an idle slot, so no
/// `EndCapture` is ever emitted); core has to notice the capture is gone and arm a fresh
/// observation. A latched `observe_armed` leaves the pointer unwatched, so the edge the
/// dry walk crosses afterwards never starts a transition until core is restarted.
#[test]
fn the_emergency_while_local_re_arms_the_observation_without_a_restart() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(false, true);
    harness.wait_linked();

    // The emergency must land while core is `Local` and the observation is already armed;
    // firing it before that would only test startup.
    let deadline = Instant::now() + Duration::from_secs(20);
    while harness.a.observe_arms() < 1 {
        assert!(
            Instant::now() < deadline,
            "the owner never armed its observation"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let armed_before = harness.a.observe_arms();
    assert_eq!(
        harness.a.status().expect("status").focus,
        "Local",
        "the emergency must land while input is local"
    );

    harness.a.trigger_emergency();

    // The capture is gone; core must arm a fresh observation on its next tick. This is the
    // regression: on the latched build the count never moves.
    let deadline = Instant::now() + Duration::from_secs(15);
    while harness.a.observe_arms() <= armed_before {
        assert!(
            Instant::now() < deadline,
            "the emergency left the observation latched: still {armed_before} arm(s), no \
             re-arm without a restart"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // And the re-armed observation must actually notice the pointer: the dry walk crosses
    // the right edge, a `Local -> Preparing -> Remote` with no restart in between.
    harness
        .a
        .wait_for(
            "the crossing after the emergency",
            Duration::from_secs(30),
            |status| status.focus == "Remote",
        )
        .expect("the pointer must cross the edge once the observation is re-armed");
}

fn cross(h: &Harness) {
    h.a.wait_dry_capture("Observe");
    h.a.seed_dry_pointer(1600., 540.);
    h.a.hold_dry_pointer(1960., 540.);
    for node in [&h.a, &h.b] {
        node.wait_for("committed edge crossing", Duration::from_secs(10), |s| {
            s.focus == "Remote"
        })
        .unwrap();
    }
    h.a.wait_dry_capture("Remote");
}

fn physical(node: &common::Node, event: &str) {
    let dir = node.dry_control_dir();
    std::fs::write(dir.join("key.tmp"), event).unwrap();
    std::fs::rename(dir.join("key.tmp"), dir.join("keys")).unwrap();
}

/// These are dry wake events, not a hardware power cycle. A live TCP link
/// removes packet loss and timeouts as possible reasons for the release.
#[test]
fn a_resume_at_either_end_releases_held_input_before_the_next_edge() {
    let _serial = common::serial();
    let h = Harness::start_fault_controls(false, false);
    h.wait_linked();
    let agents = [h.a.agent_pid().unwrap(), h.b.agent_pid().unwrap()];
    let wait = Duration::from_secs(10);
    let applied = h.b.dry_control_dir().join("injected-keys.txt");
    let released = h.b.dry_control_dir().join("released-counts.txt");
    for (round, node) in [&h.a, &h.b].into_iter().enumerate() {
        cross(&h);
        physical(&h.a, "224 down\n");
        h.b.wait_for("receiver holds Ctrl", wait, |_| {
            std::fs::read_to_string(&applied).is_ok_and(|s| s.lines().count() == round + 1)
        })
        .unwrap();
        let started = Instant::now();
        std::fs::write(node.dry_control_dir().join("resume"), b"").unwrap();
        h.a.wait_for("physical Ctrl is still down", wait, |s| {
            s.focus == "Local" && s.pressed == 1 && s.members == 1
        })
        .unwrap();
        h.b.wait_for("receiver released injected Ctrl", wait, |s| {
            s.is_idle()
                && s.members == 1
                && std::fs::read_to_string(&released)
                    .as_deref()
                    .is_ok_and(|n| n == "1 0")
        })
        .unwrap();
        std::fs::remove_file(&released).unwrap();
        let release_time = started.elapsed();
        physical(&h.a, "224 up\n");
        h.a.wait_for("local key-up", wait, |s| s.is_idle()).unwrap();
        cross(&h);
        // A gap in manual pointer samples must not generate extra key presses.
        std::fs::remove_file(h.a.dry_control_dir().join("held-pointer.txt")).unwrap();
        h.a.trigger_dry_click();
        h.b.wait_for("new click after resume", wait, |_| {
            h.b.dry_injected_buttons().len() >= (round + 1) * 2
        })
        .unwrap();
        let role = if round == 0 { "source" } else { "receiver" };
        println!(
            "dry resume ({role}): released in {release_time:?}, fresh edge and click in {:?}",
            started.elapsed()
        );
        h.a.hold_dry_pointer(1300., 540.);
        for side in [&h.a, &h.b] {
            side.wait_for("clean edge return", wait, |s| s.is_idle())
                .unwrap();
        }
        assert_eq!(
            h.b.dry_injected_buttons(),
            ["Left Down", "Left Up"].repeat(round + 1)
        );
        assert_eq!(
            std::fs::read_to_string(&applied).unwrap().lines().count(),
            round + 1
        );
    }
    assert_eq!([h.a.agent_pid().unwrap(), h.b.agent_pid().unwrap()], agents);
    assert!(h.a.switch_windows().is_empty());
}

/// Network recovery must need neither a manual claim nor a new pairing. A
/// cursor parked against the edge must not hand control back on reconnect.
#[test]
fn a_reconnected_edge_accepts_only_a_fresh_crossing_without_manual_repair() {
    let _serial = common::serial();
    let h = Harness::start_fault_controls(true, false);
    let proxy = h.proxy.as_ref().unwrap();
    let wait = Duration::from_secs(10);
    h.wait_linked();
    for (round, fault) in ["reset", "blackhole"].into_iter().enumerate() {
        cross(&h);
        let with_ctrl = fault == "blackhole";
        let old_links = h.a.marked("link up").len();
        let applied = h.b.dry_control_dir().join("injected-keys.txt");
        if with_ctrl {
            physical(&h.a, "224 down\n");
            h.b.wait_for("receiver holds synthetic Ctrl", wait, |_| {
                std::fs::read_to_string(&applied).is_ok_and(|s| s.starts_with("224 Down"))
            })
            .unwrap();
            proxy.blackhole();
            for node in [&h.a, &h.b] {
                node.wait_for("unreachable link retired", wait, |s| s.members == 0)
                    .unwrap();
            }
            proxy.forward();
        } else {
            proxy.reset();
        }
        let restored = Instant::now();
        h.a.wait_for("control stays here after loss", wait, |s| {
            s.focus == "Local" && s.peer == "-" && s.pressed == usize::from(with_ctrl)
        })
        .unwrap();
        h.b.wait_for("synthetic holds released", wait, |s| s.is_idle())
            .unwrap();
        if with_ctrl {
            let released = h.b.dry_control_dir().join("released-counts.txt");
            assert_eq!(std::fs::read_to_string(released).unwrap(), "1 0");
            physical(&h.a, "224 up\n");
            h.a.wait_for("physical Ctrl released locally", wait, |s| s.is_idle())
                .unwrap();
        }
        h.a.wait_for("fresh authenticated connection", wait, |s| {
            s.members == 1 && h.a.marked("link up").len() > old_links
        })
        .unwrap();
        h.wait_linked();
        let relinked = restored.elapsed();
        h.a.hold_dry_pointer(1965., 540.);
        let before = h.a.dry_local_passthrough();
        h.a.trigger_dry_click();
        h.a.wait_for("a click at the parked edge remains local", wait, |s| {
            s.is_idle() && h.a.dry_local_passthrough() == before + 2
        })
        .unwrap();
        cross(&h);
        h.a.trigger_dry_click();
        h.b.wait_for("new click actually arrived", wait, |_| {
            h.b.dry_injected_buttons().len() >= (round + 1) * 2
        })
        .unwrap();
        println!(
            "{fault}: reconnected in {relinked:?}, fresh edge and click in {:?}",
            restored.elapsed()
        );
        h.a.hold_dry_pointer(1300., 540.);
        for node in [&h.a, &h.b] {
            node.wait_for("return over the same edge", wait, |s| s.is_idle())
                .unwrap();
        }
        assert_eq!(
            h.b.dry_injected_buttons(),
            ["Left Down", "Left Up"].repeat(round + 1)
        );
        if with_ctrl {
            assert_eq!(std::fs::read_to_string(applied).unwrap().lines().count(), 1);
        }
    }
    assert!(h.a.switch_windows().is_empty());
}

/// `AC-02`, blackhole: the link stays up at the socket level and says nothing.
#[test]
fn a_blackholed_link_returns_both_sides_to_local() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(true, false);
    harness.wait_linked();
    harness.a.switch(&harness.b.id).expect("switch");
    harness
        .a
        .wait_for("A is Remote", Duration::from_secs(10), |s| {
            s.focus == "Remote"
        })
        .expect("Remote");
    let proxy = harness.proxy.as_ref().expect("a proxied link");
    let injected = common::now_millis();
    proxy.blackhole();
    let injected_after = common::now_millis();

    harness
        .a
        .wait_for("A returns to Local", Duration::from_secs(10), |s| {
            s.is_idle()
        })
        .expect("A must return to Local");
    harness
        .b
        .wait_for("B returns to Local", Duration::from_secs(10), |s| {
            s.is_idle()
        })
        .expect("B must return to Local");
    let a_ms = local_after(&harness.a, injected).expect("A logs its Local");
    let b_ms = local_after(&harness.b, injected).expect("B logs its Local");
    println!(
        "blackhole: A {} ms, B {} ms (injection {} ms; budget {LEASE_TTL_MS} + 100)",
        a_ms - injected,
        b_ms - injected,
        injected_after - injected,
    );
    for (name, value) in [("A", a_ms), ("B", b_ms)] {
        assert!(
            (value - injected) as f64 <= budget_with_slack(),
            "{name} took {} ms to return to Local after the blackhole",
            value - injected
        );
    }
    // The lease watchdog is the only thing that can have released: the socket is open.
    assert!(
        !harness.a.marked("LeaseExpired").is_empty(),
        "A must report the expired lease, not a link loss"
    );
    proxy.forward();
}

/// `AC-02`, RST: the peer's death is reported as a link failure, not as a lease expiry.
#[test]
fn a_reset_link_returns_both_sides_to_local() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(true, false);
    harness.wait_linked();
    harness.a.switch(&harness.b.id).expect("switch");
    harness
        .a
        .wait_for("A is Remote", Duration::from_secs(10), |s| {
            s.focus == "Remote"
        })
        .expect("Remote");
    let proxy = harness.proxy.as_ref().expect("a proxied link");
    let injected = common::now_millis();
    proxy.reset();

    harness
        .a
        .wait_for("A returns to Local", Duration::from_secs(10), |s| {
            s.is_idle()
        })
        .expect("A must return to Local");
    harness
        .b
        .wait_for("B returns to Local", Duration::from_secs(10), |s| {
            s.is_idle()
        })
        .expect("B must return to Local");
    let a_ms = local_after(&harness.a, injected).expect("A logs its Local");
    let b_ms = local_after(&harness.b, injected).expect("B logs its Local");
    println!(
        "RST: A {} ms, B {} ms (budget {LEASE_TTL_MS} + 100)",
        a_ms - injected,
        b_ms - injected,
    );
    for (name, value) in [("A", a_ms), ("B", b_ms)] {
        assert!(
            (value - injected) as f64 <= budget_with_slack(),
            "{name} took {} ms to return to Local after the reset",
            value - injected
        );
    }
}

/// The receiver's agent dies mid-Remote: core tells the FSM, releases, and restarts it in
/// `RECOVERY`.
#[test]
fn a_killed_receiver_agent_returns_to_local() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(false, false);
    harness.wait_linked();
    harness.a.switch(&harness.b.id).expect("switch");
    harness
        .a
        .wait_for("A is Remote", Duration::from_secs(10), |s| {
            s.focus == "Remote"
        })
        .expect("Remote");
    let agent = harness.b.agent_pid().expect("the receiver's agent");
    let injected = common::now_millis();
    common::Node::kill_pid(agent).expect("the agent is killed");
    let injected_after = common::now_millis();

    harness
        .a
        .wait_for("A returns to Local", Duration::from_secs(10), |s| {
            s.is_idle()
        })
        .expect("A must return to Local");
    let a_ms = local_after(&harness.a, injected).expect("A logs its Local");
    println!(
        "agent kill: A {} ms (injection {} ms; budget {LEASE_TTL_MS} + 100)",
        a_ms - injected,
        injected_after - injected,
    );
    assert!(
        (a_ms - injected_after) as f64 <= budget_with_slack(),
        "A took {} ms to return to Local after the receiver's agent died",
        a_ms - injected_after
    );
    harness
        .b
        .wait_for("B restarts its agent", Duration::from_secs(20), |s| {
            s.agent == "ready"
        })
        .expect("B must restart its agent");
    // The receiver must have gone through the documented recovery path.
    let recovery = harness.b.marked("restarting the agent in RECOVERY");
    assert!(
        !recovery.is_empty(),
        "B must report «restarting in RECOVERY»:\n{}",
        harness.b.log()
    );
}

/// A frozen core cannot send a `Leave`, and the socket stays open: only the source's own
/// watchdog can end the lease.
#[test]
#[ignore = "needs process suspension (NtSuspendProcess / SIGSTOP): cargo test -p bifrost --test fault_injection -- --ignored --nocapture --test-threads=1"]
fn a_suspended_receiver_core_trips_the_source_watchdog() {
    // One harness at a time: see `common::serial`.
    let _serial = common::serial();
    let harness = Harness::start(false, false);
    harness.wait_linked();
    harness.a.switch(&harness.b.id).expect("switch");
    harness
        .a
        .wait_for("A is Remote", Duration::from_secs(10), |s| {
            s.focus == "Remote"
        })
        .expect("Remote");
    let injected = common::now_millis();
    harness.b.suspend().expect("the receiver is frozen");
    let injected_after = common::now_millis();

    harness
        .a
        .wait_for("A returns to Local", Duration::from_secs(10), |s| {
            s.is_idle()
        })
        .expect("A must return to Local");
    let a_ms = local_after(&harness.a, injected).expect("A logs its Local");
    let path = if !harness.a.marked("LeaseExpired").is_empty() {
        "the lease watchdog"
    } else if !harness.a.marked("peer -> core Leave").is_empty() {
        "a Leave that beat the freeze"
    } else {
        "an unrecognised path"
    };
    println!(
        "suspend: A {} ms after the suspension returned \
         (the call took {} ms; budget {LEASE_TTL_MS} + 100; released by {path})",
        a_ms - injected_after,
        injected_after - injected,
    );
    assert!(
        (a_ms - injected_after) as f64 <= budget_with_slack(),
        "A took {} ms to return to Local after the receiver stopped answering",
        a_ms - injected_after
    );
    harness.b.resume().expect("the receiver is resumed");
    harness
        .b
        .wait_for("B returns to Local", Duration::from_secs(10), |s| {
            s.is_idle()
        })
        .expect("B must return to Local once it runs again");
}
