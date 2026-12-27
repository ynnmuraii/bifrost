use super::{common, gui_endpoint_of, Harness, Window, DEADLINE};
use protocol::ipc::{self, gui_frame::Msg, ShortcutDirection};
use std::fs;

#[test]
fn editing_shortcuts_follow_only_the_selected_destination_and_next_lease() {
    let _guard = common::serial();
    let (h, ()) = Harness::start_with(false, true, |a, b| {
        for root in [a, b] {
            fs::create_dir_all(root.join("run/control-dry")).unwrap();
            fs::write(root.join("run/no-input-events-dry"), "").unwrap();
            fs::write(root.join("run/hotkey-enabled-dry"), "").unwrap();
        }
    });
    h.wait_linked();
    let mut ui = Window::open(&gui_endpoint_of(&h.a.root));
    let mut follower = Window::open(&gui_endpoint_of(&h.b.root));
    let peer = config::node_id_from_hex(&h.b.id).unwrap();
    assert!(ui
        .status()
        .features
        .contains(&(ipc::GuiFeature::EditingShortcuts as i32)));
    let request = |ui: &mut Window, id: [u8; 32], rules: Option<ipc::EditingShortcuts>| {
        let Msg::OpResult(result) =
            ui.request(Msg::SetEditingShortcuts(ipc::SetEditingShortcuts {
                peer_node_id: id.to_vec(),
                rules,
            }))
        else {
            panic!("missing save verdict")
        };
        result
    };
    let rules = ipc::EditingShortcuts {
        paste: ShortcutDirection::AddShift as i32,
        copy: ShortcutDirection::RemoveShift as i32,
        redo: ShortcutDirection::AddShift as i32,
    };
    assert!(!request(&mut ui, [0x39; 32], Some(rules)).ok);
    assert!(!request(&mut ui, peer, None).ok);
    assert!(
        !request(
            &mut ui,
            peer,
            Some(ipc::EditingShortcuts { redo: 7, ..rules })
        )
        .ok
    );
    assert!(request(&mut ui, peer, Some(rules)).ok);
    assert_eq!(ui.status().members[0].editing_shortcuts, Some(rules));
    assert!(follower.status().members[0].editing_shortcuts.is_none());
    let send = |keys: &str, edges: usize| {
        let dir = h.a.dry_control_dir();
        fs::write(dir.join("keys.tmp"), keys).unwrap();
        fs::rename(dir.join("keys.tmp"), dir.join("keys")).unwrap();
        let applied = h.b.dry_control_dir().join("injected-keys.txt");
        h.b.wait_for("ordered synthetic key delivery", DEADLINE, |s| {
            s.focus == "Remote"
                && fs::read_to_string(&applied).is_ok_and(|text| text.lines().count() >= edges)
        })
        .unwrap();
        let result = fs::read_to_string(&applied).unwrap();
        fs::remove_file(applied).unwrap();
        result
            .lines()
            .map(|line| {
                line.split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
    };
    let enter = || {
        h.a.switch_to(&h.b.id).unwrap();
        h.a.wait_dry_capture("Remote");
    };
    enter();
    // A settings change cannot alter the release of a key that is already down.
    assert_eq!(
        send("224 down\n25 down\n", 3),
        ["224 Down", "225 Down", "25 Down"]
    );
    assert!(request(&mut ui, peer, Some(ipc::EditingShortcuts::default())).ok);
    assert_eq!(send("25 up\n224 up\n", 3), ["25 Up", "225 Up", "224 Up"]);
    assert_eq!(
        send("228 down\n229 down\n6 down\n6 up\n229 up\n228 up\n", 8),
        ["228 Down", "229 Down", "229 Up", "6 Down", "6 Up", "229 Down", "229 Up", "228 Up"]
    );
    h.return_to_local();
    enter();
    assert_eq!(
        send("224 down\n25 down\n25 up\n224 up\n", 4),
        ["224 Down", "25 Down", "25 Up", "224 Up"]
    );
    h.return_to_local();
    let bind = Msg::SetHotkey(ipc::SetHotkey {
        action: ipc::HotkeyAction::QuickClipboard as i32,
        chord: "Ctrl+Shift+V".into(),
    });
    assert!(matches!(ui.request(bind),Msg::HotkeysResult(r) if r.success));
    assert_eq!(
        request(&mut ui, peer, Some(rules)).error_code,
        "SHORTCUT_RESERVED"
    );
    let redo = ipc::EditingShortcuts {
        redo: ShortcutDirection::AddShift as i32,
        ..Default::default()
    };
    assert!(request(&mut ui, peer, Some(redo)).ok);
    enter();
    assert_eq!(
        send("224 down\n28 down\n", 3),
        ["224 Down", "225 Down", "29 Down"]
    );
    h.a.trigger_emergency();
    h.a.wait_for("physical keys remain held locally", DEADLINE, |s| {
        s.focus == "Local" && s.peer == "-" && s.pressed == 2
    })
    .unwrap();
    h.b.wait_for(
        "receiver releases Ctrl, Shift and the translated key",
        DEADLINE,
        |s| {
            s.is_idle()
                && fs::read_to_string(h.b.dry_control_dir().join("released-counts.txt"))
                    .as_deref()
                    .is_ok_and(|counts| counts == "3 0")
        },
    )
    .unwrap();
    h.a.wait_dry_capture("Observe");
    let dir = h.a.dry_control_dir();
    fs::write(dir.join("keys.tmp"), "28 up\n224 up\n").unwrap();
    fs::rename(dir.join("keys.tmp"), dir.join("keys")).unwrap();
    h.a.wait_for("both physical keys were lifted", DEADLINE, |s| s.is_idle())
        .unwrap();
    assert!(!h.b.dry_control_dir().join("injected-keys.txt").exists());
    h.cycle();
    let config = config::Config::load(h.a.root.join("config/config.toml")).unwrap();
    assert_eq!(
        config.input.editing_shortcuts[&h.b.id],
        config::shortcuts::Rules::try_from(redo).unwrap()
    );
}
