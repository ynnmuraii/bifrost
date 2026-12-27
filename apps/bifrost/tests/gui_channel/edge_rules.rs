use super::{common, gui_endpoint_of, shared_layout, Harness, Window, DEADLINE};
use config::edge::{Mode, Policy};
use protocol::ipc::{self, gui_frame::Msg};
use std::time::{Duration, Instant};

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
