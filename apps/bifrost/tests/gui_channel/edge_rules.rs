use super::{common, gui_endpoint_of, shared_layout, Harness, Window, DEADLINE};
use config::edge::{Mode, Policy};
use protocol::ipc::{self, gui_frame::Msg};
use std::time::{Duration, Instant};

#[test]
fn application_rules_are_local_normalized_and_cannot_turn_into_a_game_guard_exception() {
    let _guard = common::serial();
    let h = Harness::start(false, false);
    h.wait_linked();
    let mut a = Window::open(&gui_endpoint_of(&h.a.root));
    let mut b = Window::open(&gui_endpoint_of(&h.b.root));
    let old = a.status();
    assert!(old.features.contains(&(ipc::GuiFeature::AppEdges as i32)));
    let update = |ui: &mut Window, name: &str, mode: &str| {
        let Msg::OpResult(result) = ui.request(Msg::SetAppEdge(ipc::AppEdge {
            app: name.into(),
            mode: mode.into(),
        })) else {
            panic!("expected a settings result")
        };
        result
    };
    for (name, mode) in [
        ("*", "smart"),
        ("/bin/paint", "blocked"),
        ("editor", "free"),
        ("editor", "unknown"),
        ("editor", "shortcut"),
    ] {
        assert!(!update(&mut a, name, mode).ok);
    }
    assert!(a.status().app_edges.is_empty());
    for mode in ["smart", "resistance", "dwell", "blocked"] {
        assert!(update(&mut a, "FileEditor.EXE", mode).ok);
        let s = a.status();
        assert_eq!(
            s.app_edges,
            [ipc::AppEdge {
                app: "fileeditor.exe".into(),
                mode: mode.into()
            }]
        );
        assert_eq!(s.game_guard_mode, old.game_guard_mode);
        assert_eq!(s.game_guard_allow_apps, old.game_guard_allow_apps);
        assert_eq!(s.game_guard_block_apps, old.game_guard_block_apps);
        assert!(b.status().app_edges.is_empty());
        let saved = config::Config::load(h.a.root.join("config/config.toml")).unwrap();
        assert_eq!(saved.input.app_edges["fileeditor.exe"].as_str(), mode);
    }
    assert!(update(&mut a, "FILEEDITOR.exe", "inherit").ok);
    assert!(a.status().app_edges.is_empty());
    assert!(config::Config::load(h.a.root.join("config/config.toml"))
        .unwrap()
        .input
        .app_edges
        .is_empty());
}

#[test]
fn pausing_prevents_an_automatic_lease_but_not_manual_switches_or_return() {
    let _guard = common::serial();
    let h = Harness::start_fault_controls(false, false);
    h.wait_linked();
    let mut ui = Window::open(&gui_endpoint_of(&h.a.root));
    let pause = |ui: &mut Window, minutes| matches!(ui.request(Msg::PauseEdges(ipc::PauseEdges{minutes})),Msg::OpResult(r) if r.ok);
    let before = ui.status();
    for n in [5, 15, 30] {
        assert!(pause(&mut ui, n));
        assert_eq!(ui.status().edge_pause_minutes, n);
    }
    assert!(!pause(&mut ui, 2));
    assert_eq!(ui.status().edge_pause_minutes, 30);
    h.a.wait_dry_capture("Observe");
    h.a.seed_dry_pointer(1650., 480.);
    h.a.hold_dry_pointer(1920., 480.);
    let old_clicks = h.a.dry_local_passthrough();
    h.a.trigger_dry_click();
    h.a.wait_for("only local clicks while paused", DEADLINE, |s| {
        s.is_idle() && h.a.dry_local_passthrough() > old_clicks
    })
    .unwrap();
    h.cycle();
    assert!(pause(&mut ui, 0));
    let after = ui.status();
    assert_eq!(after.edge_pause_minutes, 0);
    assert_eq!(after.game_guard_mode, before.game_guard_mode);
    assert_eq!(after.clipboard_enabled, before.clipboard_enabled);
    h.a.seed_dry_pointer(1650., 480.);
    h.a.hold_dry_pointer(1920., 480.);
    h.a.wait_for("the edge is live again", DEADLINE, |s| s.focus == "Remote")
        .unwrap();
    h.return_to_local();
}

#[test]
fn edge_rules_live_on_the_source_and_do_not_block_explicit_or_emergency_return() {
    let _guard = common::serial();
    let (h, ()) = Harness::start_with(false, true, |a, b| {
        for root in [a, b] {
            std::fs::create_dir_all(root.join("run/control-dry")).unwrap();
            std::fs::write(root.join("run/hotkey-enabled-dry"), "").unwrap();
        }
    });
    h.wait_linked();
    let mut a = Window::open(&gui_endpoint_of(&h.a.root));
    let mut b = Window::open(&gui_endpoint_of(&h.b.root));
    let doc = shared_layout(&mut a, &mut b);
    let request = |mode, revision| {
        Msg::SetEdgeRule(ipc::SetEdgeRule {
            revision,
            author: config::node_id_from_hex(&doc.author_node_id)
                .unwrap()
                .to_vec(),
            link_id: doc.links[0].id.clone(),
            policy: Some(
                Policy {
                    mode,
                    delay_ms: if mode == Mode::Dwell { 200 } else { 0 },
                    ..Default::default()
                }
                .into(),
            ),
        })
    };
    let save = |window: &mut Window, mode| {
        let response = window.request(request(mode, doc.revision));
        assert!(matches!(&response,Msg::OpResult(r) if r.ok), "{response:?}");
    };
    assert!(
        matches!(a.request(request(Mode::Blocked,doc.revision+1)),Msg::OpResult(r) if !r.ok && r.error_code=="LAYOUT_CONFLICT")
    );
    assert!(
        matches!(a.request(request(Mode::Shortcut,doc.revision)),Msg::OpResult(r) if !r.ok && r.error_code=="EDGE_NEEDS_KEY")
    );
    save(&mut a, Mode::Blocked);
    for (window, expected) in [(&mut a, Some("blocked")), (&mut b, None)] {
        let Msg::TopologyDoc(state) = window.request(Msg::GetTopology(ipc::GetTopology {})) else {
            panic!("missing map")
        };
        assert_eq!(state.revision, doc.revision);
        assert_eq!(
            state.links[0].policy.as_ref().map(|p| p.mode.as_str()),
            expected
        );
    }
    let touch = || {
        h.a.wait_dry_capture("Observe");
        h.a.seed_dry_pointer(1650., 480.);
        h.a.hold_dry_pointer(1930., 480.);
    };
    let remote = || {
        h.a.wait_for("remote after allowed crossing", DEADLINE, |s| {
            s.focus == "Remote"
        })
        .unwrap()
    };
    touch();
    // A real local click proves the marker was handled while this edge stayed local.
    let clicks = h.a.dry_local_passthrough();
    h.a.trigger_dry_click();
    h.a.wait_for("blocked edge passed a local click through", DEADLINE, |s| {
        s.is_idle() && h.a.dry_local_passthrough() > clicks
    })
    .unwrap();
    h.a.switch(&h.b.id).unwrap();
    remote();
    h.a.trigger_emergency();
    h.a.wait_for("emergency returned control", DEADLINE, |s| s.is_idle())
        .unwrap();
    h.a.seed_dry_pointer(1650., 480.);
    save(&mut a, Mode::Dwell);
    let started = Instant::now();
    touch();
    remote();
    assert!(started.elapsed() >= Duration::from_millis(200));
    h.return_to_local();
    h.a.seed_dry_pointer(1650., 480.);
    let action = ipc::HotkeyAction::ArmEdge as i32;
    assert!(
        matches!(a.request(Msg::SetHotkey(ipc::SetHotkey{action,chord:"Ctrl+F8".into()})),Msg::HotkeysResult(r) if r.success)
    );
    save(&mut a, Mode::Shortcut);
    touch();
    assert!(h.a.status().unwrap().is_idle());
    std::fs::write(h.a.root.join("run/hotkey-dry"), action.to_string()).unwrap();
    remote();
    h.return_to_local();
    h.a.seed_dry_pointer(1650., 480.);
    save(&mut a, Mode::Free);
    assert!(config::Config::load(h.a.root.join("config/config.toml"))
        .unwrap()
        .input
        .edge_rules
        .is_empty());
    touch();
    remote();
    h.return_to_local();
}
