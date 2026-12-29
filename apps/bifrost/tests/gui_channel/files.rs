//! Real paired cores, disposable files and the public GUI IPC. The clipboard
//! stays off. Only the two-Xvfb acceptance case uses real selection owners.
use super::{common, gui_endpoint_of, Harness, Window, DEADLINE};
use protocol::ipc::{self, gui_frame::Msg, FileChoice as Choice, FilePhase as Phase, FileTransfer};
use std::{fs, path::Path};

fn enable(ui: &mut Window, enabled: bool) {
    let answer = ui.request(Msg::SetFiles(ipc::SetFiles { enabled }));
    assert!(matches!(answer,Msg::OpResult(r) if r.ok));
    let status = ui.status();
    assert_eq!(status.files_enabled, enabled);
    assert!(!status.clipboard_enabled);
}
fn ready(ui: &mut Window) {
    let both =
        |s: &ipc::Status| s.files_enabled && s.members.iter().any(|m| m.files_enabled && m.online);
    if !both(&ui.status()) {
        ui.wait_event("both opted in", |m| match m {
            Msg::Status(s) if both(s) => Some(()),
            _ => None,
        });
    }
}
#[cfg(target_os = "linux")]
pub(super) fn native_file_clipboard(h: &Harness, a: &mut Window, b: &mut Window) {
    let action = |handle| {
        Msg::FileClipboardRequest(ipc::FileClipboardRequest {
            saved_handle: handle,
        })
    };
    assert!(matches!(a.request(action(vec![])),Msg::OpResult(r) if !r.ok));
    for ui in [&mut *a, &mut *b] {
        enable(ui, true);
        assert!(ui.status().file_clipboard);
    }
    ready(a);
    ready(b);
    let input = h.a.root.join("Снимок #1.txt");
    fs::write(&input, b"local selection sample").unwrap();
    assert!(send(a, &h.b, &input).ok);
    let offer = wait(b, Phase::Incoming);
    assert!(matches!(b.request(action(offer.handle.clone())),Msg::OpResult(r) if !r.ok));
    assert!(decide(b, &offer, Choice::Accept));
    let saved = wait(b, Phase::Saved);
    wait(a, Phase::Sent);
    assert!(matches!(b.request(action(vec![0;16])),Msg::OpResult(r) if !r.ok));
    assert!(matches!(b.request(action(saved.handle.clone())),Msg::OpResult(r) if r.ok));
    let Msg::FileSelection(selection) = b.request(action(Vec::new())) else {
        panic!("no native URI selection");
    };
    let local = h.b.root.join("state/received").join(&saved.name);
    assert_eq!(Path::new(&selection.path), local);
    assert!(decide(b, &saved, Choice::Dismiss));
    assert!(matches!(b.request(action(saved.handle)),Msg::OpResult(r) if !r.ok));
    assert!(send(b, &h.a, Path::new(&selection.path)).ok);
    let back = wait(a, Phase::Incoming);
    assert!(decide(a, &back, Choice::Accept));
    wait(a, Phase::Saved);
    wait(b, Phase::Sent);
    assert_eq!(
        fs::read(h.a.root.join("state/received").join(&back.name)).unwrap(),
        fs::read(input).unwrap()
    );
    assert!(!a.status().clipboard_enabled && !b.status().clipboard_enabled);
    assert!(!h.a.log().contains(&back.name) && !h.b.log().contains(&back.name));
}

fn windows(h: &Harness) -> (Window, Window) {
    h.wait_linked();
    let mut a = Window::open(&gui_endpoint_of(&h.a.root));
    let mut b = Window::open(&gui_endpoint_of(&h.b.root));
    enable(&mut a, true);
    enable(&mut b, true);
    ready(&mut a);
    ready(&mut b);
    (a, b)
}
fn send(ui: &mut Window, peer: &common::Node, path: &Path) -> ipc::OpResult {
    let msg = ipc::SendFile {
        peer_node_id: config::node_id_from_hex(&peer.id).unwrap().to_vec(),
        path: path.to_str().unwrap().into(),
    };
    match ui.request(Msg::SendFile(msg)) {
        Msg::OpResult(r) => r,
        _ => panic!("missing send admission"),
    }
}
fn decide(ui: &mut Window, t: &FileTransfer, choice: Choice) -> bool {
    let msg = ipc::FileDecision {
        handle: t.handle.clone(),
        choice: choice as i32,
    };
    matches!(ui.request(Msg::FileDecision(msg)),Msg::OpResult(r) if r.ok)
}
fn wait(ui: &mut Window, phase: Phase) -> FileTransfer {
    let s = ui.status();
    if let Some(t) = s.file_transfer.filter(|t| t.phase() == phase) {
        return t;
    }
    ui.events.clear();
    ui.wait_event(&format!("file phase {phase:?}"), |m| {
        let Msg::Status(s) = m else { return None };
        let t = s.file_transfer.as_ref()?;
        if matches!(
            t.phase(),
            Phase::Unknown | Phase::Failed | Phase::Cancelled | Phase::Declined
        ) && t.phase() != phase
        {
            panic!(
                "expected {phase:?}, received {:?}: {}",
                t.phase(),
                t.error_code
            );
        }
        (t.phase() == phase).then(|| t.clone())
    })
}

#[test]
fn files_require_consent_at_both_ends_and_a_fresh_local_decision() {
    let _guard = common::serial();
    let h = Harness::start(false, false);
    h.wait_linked();
    let mut a = Window::open(&gui_endpoint_of(&h.a.root));
    let mut b = Window::open(&gui_endpoint_of(&h.b.root));
    let path = h.a.root.join("private-file.txt");
    fs::write(&path, b"not sent without consent").unwrap();
    let inbox = h.b.root.join("state/received");
    assert!(!a.status().files_enabled && !b.status().files_enabled);
    assert_eq!(send(&mut a, &h.b, &path).error_code, "FILES_OFF");
    enable(&mut a, true);
    assert_eq!(send(&mut a, &h.b, &path).error_code, "FILE_UNAVAILABLE");
    enable(&mut b, true);
    ready(&mut a);
    ready(&mut b);
    assert!(!send(&mut a, &h.b, Path::new("relative.txt")).ok);
    assert!(send(&mut a, &h.b, &path).ok);
    let offer = wait(&mut b, Phase::Incoming);
    assert_eq!(offer.name, "private-file.txt");
    assert_eq!(offer.peer_node_id, h.a.id);
    assert!(!inbox.exists());
    let mut stale = offer.clone();
    stale.handle[0] ^= 1;
    assert!(!decide(&mut b, &stale, Choice::Accept));
    assert_eq!(send(&mut a, &h.b, &path).error_code, "FILE_BUSY");
    assert!(decide(&mut b, &offer, Choice::Decline));
    assert!(!decide(&mut b, &offer, Choice::Accept));
    wait(&mut a, Phase::Declined);
    assert!(!inbox.exists());
    assert!(!h.a.log().contains("private-file.txt") && !h.b.log().contains("private-file.txt"));
}

#[test]
fn sleep_cancels_an_incoming_offer_without_changing_permissions_or_saving_the_file() {
    let _guard = common::serial();
    let h = Harness::start_fault_controls(false, false);
    let (mut a, mut b) = windows(&h);
    let path = h.a.root.join("before-sleep.txt");
    fs::write(&path, b"unconfirmed").unwrap();
    assert!(send(&mut a, &h.b, &path).ok);
    let offer = wait(&mut b, Phase::Incoming);
    fs::write(h.b.dry_control_dir().join("resume"), b"").unwrap();
    wait(&mut b, Phase::Cancelled);
    wait(&mut a, Phase::Cancelled);
    assert!(!decide(&mut b, &offer, Choice::Accept));
    assert!(a.status().files_enabled && b.status().files_enabled);
    assert!(!h.b.root.join("state/received").join(offer.name).exists());
}

#[test]
fn files_empty_and_multichunk_are_saved_both_ways_even_after_closing_the_window() {
    let _guard = common::serial();
    let h = Harness::start(false, false);
    let (mut a, mut b) = windows(&h);
    for forward in [true, false] {
        let (from, to, source, target, bytes) = if forward {
            (
                &mut a,
                &mut b,
                &h.a,
                &h.b,
                vec![42u8; protocol::FILE_CHUNK * 4 + 77],
            )
        } else {
            (&mut b, &mut a, &h.b, &h.a, Vec::new())
        };
        let leaf = "Запись 1.dat";
        let input = source.root.join(leaf);
        fs::write(&input, &bytes).unwrap();
        assert!(send(from, target, &input).ok);
        let incoming = wait(to, Phase::Incoming);
        assert_eq!(incoming.size, bytes.len() as u64);
        assert!(decide(to, &incoming, Choice::Accept));
        assert!(!decide(to, &incoming, Choice::Accept));
        *to = Window::open(&gui_endpoint_of(&target.root));
        let saved = wait(to, Phase::Saved);
        let sent = wait(from, Phase::Sent);
        assert_eq!(sent.processed, incoming.size);
        assert_eq!(saved.processed, incoming.size);
        let inbox = target.root.join("state/received");
        assert_eq!(fs::read(inbox.join(leaf)).unwrap(), bytes);
        assert_eq!(fs::read_dir(inbox).unwrap().count(), 1);
        assert!(decide(to, &saved, Choice::Dismiss));
        assert!(to.status().file_transfer.is_none());
        assert!(target.status().unwrap().is_idle() && source.status().unwrap().is_idle());
    }
}

#[test]
fn files_never_overwrite_an_existing_destination() {
    let _guard = common::serial();
    let h = Harness::start(false, false);
    let (mut a, mut b) = windows(&h);
    let inbox = h.b.root.join("state/received");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&inbox).unwrap();
    }
    #[cfg(windows)]
    fs::create_dir(&inbox).unwrap();
    let path = h.a.root.join("data.txt");
    let wanted = inbox.join("data.txt");
    fs::write(&path, b"new").unwrap();
    fs::write(&wanted, b"preserve").unwrap();
    assert!(send(&mut a, &h.b, &path).ok);
    let t = wait(&mut b, Phase::Incoming);
    assert!(decide(&mut b, &t, Choice::Accept));
    assert_eq!(wait(&mut b, Phase::Failed).error_code, "FILE_EXISTS");
    assert_eq!(wait(&mut a, Phase::Failed).error_code, "FILE_PEER_EXISTS");
    assert_eq!(fs::read(wanted).unwrap(), b"preserve");
    assert_eq!(fs::read_dir(inbox).unwrap().count(), 1);
}

#[test]
fn files_a_receiver_crash_never_publishes_the_part_or_contaminates_the_next_copy() {
    let _guard = common::serial();
    let mut h = Harness::start(false, false);
    let (mut a, mut b) = windows(&h);
    let input = h.a.root.join("interrupted.bin");
    fs::File::create(&input)
        .unwrap()
        .set_len(16 * 1024 * 1024)
        .unwrap();
    assert!(send(&mut a, &h.b, &input).ok);
    let offer = wait(&mut b, Phase::Incoming);
    assert!(decide(&mut b, &offer, Choice::Accept));
    let report = wait(&mut b, Phase::Receiving);
    assert!(report.processed < report.size);
    common::Node::kill_pid(h.b.pid()).expect("only the isolated dry receiver");
    drop((a, b));
    h.b.restart_without_input();
    h.a.restart_without_input();
    let (mut a, mut b) = windows(&h);
    let inbox = h.b.root.join("state/received");
    assert!(!inbox.join("interrupted.bin").exists());
    let next = h.a.root.join("next.txt");
    fs::write(&next, b"fresh").unwrap();
    assert!(send(&mut a, &h.b, &next).ok);
    let offer = wait(&mut b, Phase::Incoming);
    assert!(decide(&mut b, &offer, Choice::Accept));
    wait(&mut b, Phase::Saved);
    wait(&mut a, Phase::Sent);
    assert_eq!(fs::read(inbox.join("next.txt")).unwrap(), b"fresh");
    assert_eq!(fs::read_dir(inbox).unwrap().count(), 1);
}

#[test]
fn files_cancelling_in_flight_or_losing_the_parent_removes_unpublished_parts() {
    let _guard = common::serial();
    for fault in 0..5 {
        let mut h = Harness::start(false, false);
        let (mut a, mut b) = windows(&h);
        let path = h.a.root.join("large.bin");
        fs::File::create(&path)
            .unwrap()
            .set_len(16 * 1024 * 1024)
            .unwrap();
        assert!(send(&mut a, &h.b, &path).ok);
        let offer = wait(&mut b, Phase::Incoming);
        assert!(decide(&mut b, &offer, Choice::Accept));
        let report = wait(&mut b, Phase::Receiving);
        assert!(report.processed < report.size);
        match fault {
            0 => assert!(decide(&mut b, &offer, Choice::Cancel)),
            1 => {
                let current = wait(&mut a, Phase::Sending);
                assert!(decide(&mut a, &current, Choice::Cancel));
            }
            2 => enable(&mut b, false),
            3 => h.a.stop(),
            _ => assert!(
                matches!(b.request(Msg::RevokePeer(ipc::RevokePeer{peer_node_id:config::node_id_from_hex(&h.a.id).unwrap().to_vec()})),Msg::OpResult(r) if r.ok)
            ),
        }
        let inbox = h.b.root.join("state/received");
        h.b.wait_for("provisional data removed", DEADLINE, |s| {
            s.is_idle()
                && !h
                    .b
                    .root
                    .join("state/.bifrost-incoming/payload.part")
                    .exists()
                && fs::read_dir(&inbox).unwrap().count() == 0
        })
        .unwrap();
        assert!(!inbox.join("large.bin").exists());
        assert!(!b
            .status()
            .file_transfer
            .is_some_and(|t| t.phase() == Phase::Saved));
    }
}

#[cfg(unix)]
#[test]
fn files_source_mutation_after_offer_never_produces_an_end_or_saved_receipt() {
    let _guard = common::serial();
    let h = Harness::start(false, false);
    let (mut a, mut b) = windows(&h);
    let path = h.a.root.join("changing.bin");
    fs::write(&path, b"one").unwrap();
    assert!(send(&mut a, &h.b, &path).ok);
    let offer = wait(&mut b, Phase::Incoming);
    fs::write(&path, b"two").unwrap();
    assert!(decide(&mut b, &offer, Choice::Accept));
    assert_eq!(wait(&mut a, Phase::Failed).error_code, "FILE_CHANGED");
    wait(&mut b, Phase::Failed);
    assert!(!h.b.root.join("state/received/changing.bin").exists());
}
