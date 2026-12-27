//! Opt in only with two private `xvfb-run` servers. Both are explicitly named;
//! never let a missing fixture turn this into a test on the user's display.
use std::process::{Child, Command, Stdio};

use super::{common, gui_endpoint_of, Harness, Window};
use protocol::ipc::{self, gui_frame::Msg};

struct Core(Child);
impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(node: &common::Node, display: &str, auth: &str) -> Core {
    assert!(display.starts_with(':') && std::path::Path::new(auth).is_file());
    Core(
        Command::new(env!("CARGO_BIN_EXE_bifrost"))
            .arg("--root")
            .arg(&node.root)
            .arg("run")
            .env("XDG_SESSION_TYPE", "x11")
            .env("DISPLAY", display)
            .env("XAUTHORITY", auth)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&node.log).unwrap()))
            .spawn()
            .unwrap(),
    )
}

#[test]
fn two_isolated_x_servers_confirm_guides_without_a_lease_then_find_the_active_pointer() {
    use std::env::var;
    if var("BIFROST_X11_TEST_ISOLATED").as_deref() != Ok("1") || var("BIFROST_SECOND_XVFB").is_err()
    {
        eprintln!("requires two isolated Xvfb displays");
        return;
    }
    let _guard = common::serial();
    let primary = var("DISPLAY").unwrap();
    let secondary = var("BIFROST_SECOND_XVFB").unwrap();
    assert_ne!(primary, secondary);
    let mut h = Harness::start(false, false);
    h.wait_linked();
    h.a.stop();
    h.b.stop();
    let languages = var("BIFROST_X11_LANGUAGE_MATRIX").as_deref() == Ok("paired");
    if languages {
        for (display, auth, groups) in [
            (&primary, var("XAUTHORITY").unwrap(), "ru,us"),
            (&secondary, var("BIFROST_SECOND_XAUTH").unwrap(), "us,ru"),
        ] {
            assert!(display.starts_with(':') && std::path::Path::new(&auth).is_file());
            assert!(Command::new("setxkbmap")
                .env("DISPLAY", display)
                .env("XAUTHORITY", auth)
                .args(["-layout", groups])
                .status()
                .unwrap()
                .success());
        }
    }
    let mut first = start(&h.a, &primary, &var("XAUTHORITY").unwrap());
    let mut second = start(&h.b, &secondary, &var("BIFROST_SECOND_XAUTH").unwrap());
    // A restarted source can remember its id while its new claim is still pending.
    h.wait_linked();
    let mut left = Window::open(&gui_endpoint_of(&h.a.root));
    let mut right = Window::open(&gui_endpoint_of(&h.b.root));
    assert_eq!(left.status().backend, "platform-x11");
    assert_eq!(right.status().backend, "platform-x11");
    let find_id = ipc::HotkeyAction::FindCursor as i32;
    let assign = |chord: &str| {
        Msg::SetHotkey(ipc::SetHotkey {
            action: find_id,
            chord: chord.into(),
        })
    };
    let result = left.request(assign("Ctrl+Shift+F"));
    assert!(
        matches!(&result, Msg::HotkeysResult(r) if r.success && r.bindings.iter().any(|b| b.action==find_id && b.available && b.chord=="Ctrl+Shift+F")),
        "{result:?}"
    );
    assert!(
        matches!(left.request(assign("Ctrl+Alt+Shift+F12")),Msg::HotkeysResult(r) if !r.success)
    );
    let saved = config::Config::load(h.a.root.join("config/config.toml")).unwrap();
    assert_eq!(saved.input.hotkeys.find_cursor, "Ctrl+Shift+F");
    assert!(
        matches!(left.request(assign("")),Msg::HotkeysResult(r) if r.success && r.bindings.iter().any(|b|b.action==find_id && b.chord.is_empty() && !b.available))
    );
    let quick = ipc::HotkeyAction::QuickClipboard as i32;
    for chord in ["Ctrl+Alt+J", ""] {
        let result = left.request(Msg::SetHotkey(ipc::SetHotkey {
            action: quick,
            chord: chord.into(),
        }));
        assert!(
            matches!(result,Msg::HotkeysResult(r) if r.success && r.bindings.iter().any(|b|b.action==quick && b.available!=chord.is_empty()))
        );
        assert_eq!(
            config::Config::load(h.a.root.join("config/config.toml"))
                .unwrap()
                .input
                .hotkeys
                .quick_clipboard,
            chord
        );
    }
    // AgentReady can precede both desktop manifests. A live mTLS connection alone
    // is not yet a pair of displays that the owner can arrange.
    let ready = |doc: &ipc::TopologyDoc| {
        doc.members.len() == 2
            && doc
                .members
                .iter()
                .all(|m| m.online && m.displays.len() == 1)
    };
    let mut doc = match left.request(Msg::GetTopology(ipc::GetTopology {})) {
        Msg::TopologyDoc(doc) if ready(&doc) => doc,
        _ => left.wait_event("two native displays", |event| match event {
            Msg::TopologyDoc(doc) if ready(doc) => Some(doc.clone()),
            _ => None,
        }),
    };
    if doc.links.is_empty() {
        let reply = left.request(Msg::LayoutAuto(ipc::LayoutAuto {}));
        assert!(matches!(&reply,Msg::OpResult(r) if r.ok), "{reply:?}");
        let Msg::TopologyDoc(current) = left.request(Msg::GetTopology(ipc::GetTopology {})) else {
            panic!("missing layout")
        };
        doc = current;
    }
    let current = |other: &ipc::TopologyDoc| {
        other.revision == doc.revision
            && other.author_node_id == doc.author_node_id
            && ready(other)
            && !other.links.is_empty()
    };
    if !matches!(&right.request(Msg::GetTopology(ipc::GetTopology{})),Msg::TopologyDoc(other) if current(other))
    {
        right.wait_event(
            "both screens received the common layout",
            |event| match event {
                Msg::TopologyDoc(other) if current(other) => Some(()),
                _ => None,
            },
        );
    }
    let mark = ipc::ShowGuides {
        link_id: doc.links[0].id.clone(),
        revision: doc.revision,
        author: config::node_id_from_hex(&doc.author_node_id)
            .unwrap()
            .to_vec(),
        from_fraction: 0.65,
        to_fraction: 0.3,
    };
    let response = right.request(Msg::ShowGuides(mark.clone()));
    assert!(
        matches!(response,Msg::GuideResult(r) if !r.peer_submitted && !r.local_submitted),
        "a follower cannot drive marks"
    );
    let response = left.request(Msg::ShowGuides(mark));
    assert!(
        matches!(&response,Msg::GuideResult(r) if r.peer_submitted && r.local_submitted),
        "missing native receipts: {response:?}"
    );
    assert!(h.a.status().unwrap().is_idle() && h.b.status().unwrap().is_idle());
    let find = |ui: &mut Window| {
        let reply = ui.request(Msg::FindCursor(ipc::FindCursor {}));
        assert!(
            matches!(&reply,Msg::OpResult(r) if r.ok),
            "locator not submitted: {reply:?}"
        );
    };
    find(&mut left);
    assert!(h.a.status().unwrap().is_idle());
    h.a.switch(&h.b.id).unwrap();
    h.b.wait_for("remote injection active", super::DEADLINE, |s| {
        s.focus == "Remote"
    })
    .unwrap();
    find(&mut left);
    assert_eq!(left.status().active_peer_node_id, h.b.id);
    h.return_to_local();
    if languages {
        let set = |ui: &mut Window, mode: &str, locks| {
            let pref = ipc::KeyboardPreference {
                mode: mode.into(),
                locks,
            };
            let reply = ui.request(Msg::SetKeyboard(pref.clone()));
            assert!(matches!(reply,Msg::OpResult(ref r) if r.ok), "{reply:?}");
            assert_eq!(ui.status().keyboard, Some(pref));
        };
        for ui in [&mut left, &mut right] {
            let status = ui.status();
            assert!(status.keyboard_available && status.keyboard_locks_available);
            assert_eq!(status.keyboard.unwrap().mode, "independent");
            assert!(status.active_layout.is_empty());
            assert!(
                matches!(ui.request(Msg::SetKeyboard(ipc::KeyboardPreference{mode:"indicate".into(),locks:true})), Msg::OpResult(r) if !r.ok)
            );
        }
        // Both X servers start at group zero but list their physical layouts
        // in opposite order. Mirroring the group index would fail this test.
        for (source, receiver, expected) in [
            ("indicate", "share", "en"),
            ("share", "indicate", "en"),
            ("share", "share", "ru"),
        ] {
            set(&mut left, source, source == "share");
            set(&mut right, receiver, receiver == "share");
            h.a.switch(&h.b.id).unwrap();
            h.b.wait_for("keyboard target active", super::DEADLINE, |s| {
                s.focus == "Remote"
            })
            .unwrap();
            if left.status().active_layout != expected {
                left.wait_event("receiver keyboard readback", |m| match m {
                    Msg::Status(s) if s.focus == "REMOTE" && s.active_layout == expected => {
                        Some(())
                    }
                    _ => None,
                });
            }
            assert_eq!(left.status().active_layout, expected);
            h.return_to_local();
            assert!(left.status().active_layout.is_empty());
        }
        set(&mut right, "independent", false);
        assert!(!right.status().keyboard.unwrap().locks);
    }
    if var("BIFROST_X11_FILE_SELECTION").as_deref() == Ok("1") {
        super::files::native_file_clipboard(&h, &mut left, &mut right);
    }
    h.a.ctl("quit").unwrap();
    h.b.ctl("quit").unwrap();
    assert!(first.0.wait().unwrap().success());
    assert!(second.0.wait().unwrap().success());
}
