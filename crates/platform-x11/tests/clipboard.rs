//! Real X11 CLIPBOARD transfers through a second, independent X connection.
//!
//! These tests touch the CLIPBOARD selection, so they may only run on a dedicated display. A
//! `DISPLAY` proves nothing: it may name the working desktop whose clipboard the test would
//! overwrite. The automated tests require the same explicit opt-in as the agent's X11
//! backend tests, and CI sets it only inside its own `xvfb-run` wrapper:
//!
//! ```text
//! BIFROST_X11_TEST_ISOLATED=1 xvfb-run -a cargo test -p platform-x11 --test clipboard
//! ```
//!
//! The older external-client smoke additionally needs `xclip` and stays ignored. Neither fixture
//! uses the adapter's INCR machines for its raw peer.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clipboard::{ClipboardContent, Marker};
use platform_x11::clipboard::{Clipboard, DEFAULT_MAX_REQUEST_SIZE};
use x11rb::connection::Connection as _;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux,
    EventMask, PropMode, Property, SelectionNotifyEvent, SelectionRequestEvent, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// The opt-in must be exactly `BIFROST_X11_TEST_ISOLATED=1`, checked before any connection:
/// without it this process must not even open a display, let alone take a selection.
fn isolated_xvfb() -> bool {
    let opt_in = std::env::var_os("BIFROST_X11_TEST_ISOLATED");
    if opt_in.as_deref() != Some(std::ffi::OsStr::new("1")) {
        eprintln!("requires BIFROST_X11_TEST_ISOLATED=1 inside a dedicated Xvfb");
        return false;
    }
    true
}

/// `xclip -selection clipboard -o`, byte for byte.
fn xclip_out() -> Vec<u8> {
    let output = Command::new("xclip")
        .args(["-selection", "clipboard", "-o", "-verbose"])
        .output()
        .expect("xclip runs");
    eprint!(
        "[xclip -o stderr] {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "xclip -o failed: {output:?}");
    output.stdout
}

/// Who the server says owns CLIPBOARD right now, from a third connection.
fn clipboard_owner() -> u32 {
    let (conn, _) = x11rb::connect(None).expect("probe display");
    conn.get_selection_owner(intern(&conn, "CLIPBOARD"))
        .expect("query owner")
        .reply()
        .expect("owner reply")
        .owner
}

/// Runs `xclip -selection clipboard -i` and feeds it `data`.
///
/// xclip forks: the process we wait on takes ownership, hands it to its child and exits, so
/// after this returns the selection belongs to an external client that keeps serving it.
fn xclip_in(data: &[u8]) {
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard", "-i"])
        .stdin(Stdio::piped())
        .spawn()
        .expect("xclip runs");
    child
        .stdin
        .as_mut()
        .expect("xclip stdin is piped")
        .write_all(data)
        .expect("xclip accepts the payload");
    drop(child.stdin.take());
    let status = child.wait().expect("xclip exits");
    assert!(status.success(), "xclip -i failed: {status:?}");
}

/// Drops any already-queued change notifications.
fn drain(clipboard: &Clipboard) {
    while clipboard.wait(Duration::from_millis(0)).is_some() {}
}

fn wait_for_change(clipboard: &Clipboard) -> bool {
    clipboard.wait(Duration::from_secs(10)).is_some()
}

#[test]
#[ignore = "needs a real X display and xclip"]
fn clipboard_round_trips_against_an_external_client() {
    let clipboard = Clipboard::connect().expect("the clipboard adapter connects");
    drain(&clipboard);

    // 1. Out: we own CLIPBOARD, an external client pastes it.
    let out = format!("bifrost-clipboard-smoke-out-{}", std::process::id());
    clipboard
        .set(ClipboardContent::Text(out.clone()))
        .expect("taking CLIPBOARD");
    println!("owner right after set: {}", clipboard_owner());
    assert_eq!(
        xclip_out(),
        out.as_bytes(),
        "xclip pasted exactly what we published"
    );
    println!("out: xclip -o printed {:?}", out);

    // 2. In: an external client owns CLIPBOARD, we see the change and read it.
    drain(&clipboard);
    let incoming = format!("bifrost-clipboard-smoke-in-{}", std::process::id());
    xclip_in(incoming.as_bytes());
    assert!(
        wait_for_change(&clipboard),
        "the external write was observed"
    );
    let snapshot = clipboard.read().expect("reading the external selection");
    assert_eq!(snapshot.content, Some(ClipboardContent::Text(incoming)));
    assert!(snapshot.markers.is_empty(), "plain text carries no marker");
    println!("in: read {:?} after a change", snapshot.content);

    // 3. A large text round trip. Outgoing transfer must use INCR; xclip chooses its own
    // incoming threshold, while both sides stay inside the text hard cap.
    let payload_len = clipboard::MAX_BYTES as usize;
    assert!(
        payload_len > DEFAULT_MAX_REQUEST_SIZE,
        "the payload must exceed this adapter's INCR threshold"
    );

    let big: Vec<u8> = (0..payload_len).map(|i| b'a' + (i % 26) as u8).collect();
    let big_text = std::str::from_utf8(&big).expect("the payload is ASCII");

    clipboard
        .set(ClipboardContent::Text(big_text.to_owned()))
        .expect("taking CLIPBOARD with a large payload");
    let pasted = xclip_out();
    assert_eq!(
        pasted.len(),
        payload_len,
        "INCR out: xclip received {} of {payload_len} bytes",
        pasted.len()
    );
    assert_eq!(pasted, big, "INCR out is byte-for-byte");
    println!("INCR out: {} bytes served to xclip -o", pasted.len());

    drain(&clipboard);
    xclip_in(&big);
    assert!(
        wait_for_change(&clipboard),
        "the large external write was observed"
    );
    let snapshot = clipboard
        .read()
        .expect("reading the large external selection");
    let content = snapshot.content.as_ref().expect("xclip published text");
    assert_eq!(
        content.len(),
        payload_len,
        "INCR in: read {} of {payload_len} bytes",
        content.len()
    );
    assert_eq!(content.as_bytes(), &big[..], "INCR in is byte-for-byte");
    println!(
        "INCR in: {} bytes read from xclip's selection",
        content.len()
    );

    // 4. KDE's secret hint, and its absence.
    let secret = "bifrost-clipboard-kde-secret-item";
    let owner = RawOwner::start(Some(secret), None, Some("secret"));
    assert!(
        wait_for_change(&clipboard),
        "the helper taking CLIPBOARD was observed"
    );
    let snapshot = clipboard.read().expect("reading the helper's selection");
    assert!(snapshot.content.unwrap().as_bytes().is_empty());
    assert_eq!(
        snapshot.markers,
        vec![Marker::KdeSecret],
        "x-kde-passwordManagerHint=secret is classified as a secret"
    );
    drop(owner);

    drain(&clipboard);
    let plain = "bifrost-clipboard-plain-item";
    xclip_in(plain.as_bytes());
    assert!(wait_for_change(&clipboard), "the plain write was observed");
    let snapshot = clipboard.read().expect("reading the plain selection");
    assert_eq!(
        snapshot.content,
        Some(ClipboardContent::Text(plain.to_owned()))
    );
    assert!(
        snapshot.markers.is_empty(),
        "an item with no secret hint carries no marker"
    );
    println!("plain: read {:?} with no marker", snapshot.content);
}

static SELECTION: Mutex<()> = Mutex::new(());

#[test]
fn immediate_reply_after_apply_is_one_external_change_in_either_size_order() {
    if !isolated_xvfb() {
        return;
    }
    let _guard = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    let local = Clipboard::connect().unwrap();
    let peer = Clipboard::connect().unwrap();
    for size in [97, 130_039, 97] {
        let outgoing = "a".repeat(size);
        let reply = "b".repeat(size);
        local.set(ClipboardContent::Text(outgoing.clone())).unwrap();
        assert!(wait_for_change(&peer));
        let sent = peer.read().unwrap().content.unwrap();
        assert!(sent.as_bytes() == outgoing.as_bytes());

        // Don't poll the local actor between its write and the other client's reply.
        // A self-notification would now read the *reply*, not the original text.
        peer.set(ClipboardContent::Text(reply.clone())).unwrap();
        assert!(wait_for_change(&local));
        let received = local.read().unwrap().content.unwrap();
        assert!(received.as_bytes() == reply.as_bytes());
        assert!(
            local.wait(Duration::ZERO).is_none(),
            "a single reply was offered twice ({size} bytes)"
        );
    }

    local
        .begin_set_file("/tmp/report.txt")
        .unwrap()
        .recv()
        .unwrap()
        .unwrap();
    assert!(wait_for_change(&local), "file selection must retire text");
    assert!(matches!(
        local.read(),
        Err(platform_x11::ClipboardError::Content(
            clipboard::ClipboardError::Superseded
        ))
    ));
}

#[test]
fn two_requestors_can_paste_the_same_large_selection_concurrently() {
    if !isolated_xvfb() {
        return;
    }
    let _guard = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    let owner = Clipboard::connect().unwrap();
    let text = "a".repeat(130_039);
    owner.set(ClipboardContent::Text(text.clone())).unwrap();
    let (a, sa) = x11rb::connect(None).unwrap();
    let (b, sb) = x11rb::connect(None).unwrap();
    let wa = raw_window(&a, sa);
    let wb = raw_window(&b, sb);
    let utf8 = intern(&a, "UTF8_STRING");
    let property = raw_request(&a, wa, utf8);
    // Both clients have been promised INCR before either deletes its property.
    let second = raw_read(&b, wb, utf8);
    let first = raw_receive(&a, wa, utf8, property);
    for received in [first, second] {
        assert!(received.incr && received.chunks > 1);
        assert!(received.bytes == text.as_bytes());
    }
}

#[test]
fn full_or_duplicate_paste_slots_are_refused_without_displacing_a_reader() {
    if !isolated_xvfb() {
        return;
    }
    let _guard = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    let owner = Clipboard::connect().unwrap();
    let text = "a".repeat(DEFAULT_MAX_REQUEST_SIZE + 1);
    owner.set(ClipboardContent::Text(text.clone())).unwrap();
    let (conn, screen) = x11rb::connect(None).unwrap();
    let target = intern(&conn, "UTF8_STRING");
    let first = raw_window(&conn, screen);
    let property = raw_request(&conn, first, target);
    assert_eq!(try_raw_request(&conn, first, target), None);
    let refused = (0..32)
        .map(|_| raw_window(&conn, screen))
        .find(|&window| try_raw_request(&conn, window, target).is_none())
        .expect("stalled readers must be bounded");
    assert!(raw_receive(&conn, first, target, property).bytes == text.as_bytes());
    assert!(raw_read(&conn, refused, target).bytes == text.as_bytes());
}

#[test]
fn changing_owner_cannot_mix_one_items_hint_with_another_items_text() {
    if !isolated_xvfb() {
        return;
    }
    let _guard = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    let reader = Clipboard::connect().unwrap();
    let (conn, screen) = x11rb::connect(None).unwrap();
    let window = raw_window(&conn, screen);
    let selection = intern(&conn, "CLIPBOARD");
    conn.set_selection_owner(window, selection, 0u32)
        .unwrap()
        .check()
        .unwrap();
    assert!(wait_for_change(&reader));
    thread::scope(|scope| {
        let read = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(3);
            let Event::SelectionRequest(request) = raw_event(&conn, deadline, |event| {
                matches!(event, Event::SelectionRequest(_))
            }) else {
                unreachable!()
            };
            assert_eq!(request.target, intern(&conn, "TARGETS"));
            // Replace the owner before the first one answers the outstanding request.
            let new_owner = RawOwner::start(Some("next"), None, Some("secret"));
            let event = SelectionNotifyEvent {
                response_type: xproto::SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: request.time,
                requestor: request.requestor,
                selection,
                target: request.target,
                property: 0,
            };
            conn.send_event(false, request.requestor, EventMask::NO_EVENT, event)
                .unwrap();
            conn.flush().unwrap();
            new_owner
        });
        let result = reader.read();
        let _owner = read.join().unwrap();
        assert!(matches!(
            result,
            Err(platform_x11::ClipboardError::Content(
                clipboard::ClipboardError::Superseded
            ))
        ));
        assert!(wait_for_change(&reader));
        let next = reader.read().unwrap();
        assert_eq!(next.markers, [Marker::KdeSecret]);
        assert!(next.content.unwrap().as_bytes().is_empty());
    });
}

#[test]
fn incr_uses_the_end_marker_and_refuses_a_truncated_selection() {
    if !isolated_xvfb() {
        return;
    }
    let _guard = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    let png = large_png();
    let reader = Clipboard::connect().unwrap();
    for bound in [
        0,
        (DEFAULT_MAX_REQUEST_SIZE / 2) as u32,
        png.len() as u32 + 1,
    ] {
        let _owner = RawOwner::start_with_bound(None, Some(png.clone()), None, Some(bound));
        assert!(wait_for_change(&reader));
        let result = reader.read();
        if bound as usize > png.len() {
            assert!(matches!(
                result,
                Err(platform_x11::ClipboardError::Content(
                    clipboard::ClipboardError::Invalid
                ))
            ));
        } else {
            assert!(result.unwrap().content.unwrap().as_bytes() == png);
        }
    }
}

#[test]
fn png_round_trips_through_independent_x11_clients() {
    if !isolated_xvfb() {
        return;
    }
    let _guard = SELECTION.lock().unwrap_or_else(|e| e.into_inner());
    // The opt-in promises a dedicated server: a missing display is a broken acceptance
    // environment, not a reason to pass silently.
    let (probe, _) =
        x11rb::connect(None).expect("BIFROST_X11_TEST_ISOLATED promises an Xvfb display");
    drop(probe);
    let clipboard = Clipboard::connect().expect("the clipboard adapter connects");
    let png = large_png();
    assert!(png.len() > DEFAULT_MAX_REQUEST_SIZE);

    // Independent readers must not replace one another's unfinished raw-owner INCR stream.
    let second_clipboard = Clipboard::connect().expect("the second clipboard adapter connects");
    let owner = RawOwner::start(None, Some(png.clone()), None);
    let start = Barrier::new(2);
    let (first, (second, second_clipboard)) = thread::scope(|scope| {
        let start_for_reader = &start;
        let reader = scope.spawn(move || {
            start_for_reader.wait();
            let result = second_clipboard.read();
            (result, second_clipboard)
        });
        start.wait();
        let first = clipboard.read();
        (first, reader.join().expect("the second PNG reader thread"))
    });
    for (index, result) in [first, second].into_iter().enumerate() {
        let snapshot = result.unwrap_or_else(|error| {
            panic!(
                "reading the raw PNG selection, reader {index}: {error:?}; {}",
                owner.diagnostics()
            )
        });
        let Some(ClipboardContent::Image { png: received }) = snapshot.content else {
            panic!("PNG content expected for reader {index}");
        };
        assert_eq!(received, png, "reader {index}");
        assert!(snapshot.markers.is_empty(), "reader {index}");
    }
    assert_eq!(owner.png_requests.load(Ordering::SeqCst), 2);
    assert_eq!(owner.incr_transfers.load(Ordering::SeqCst), 2);
    drop(second_clipboard);
    assert_eq!(
        clipboard_owner(),
        owner.window,
        "dropping a reader must preserve the raw owner's CLIPBOARD selection"
    );
    drop(owner);

    let owner = RawOwner::start(Some("text wins over PNG"), Some(png.clone()), None);
    let snapshot = clipboard.read().unwrap_or_else(|error| {
        panic!("reading mixed targets: {error:?}; {}", owner.diagnostics())
    });
    assert_eq!(
        snapshot.content,
        Some(ClipboardContent::Text("text wins over PNG".to_owned()))
    );
    assert!(snapshot.markers.is_empty());
    assert_eq!(owner.png_requests.load(Ordering::SeqCst), 0);
    drop(owner);

    clipboard
        .set(ClipboardContent::Image { png: png.clone() })
        .expect("owning PNG");
    let (requestor, screen) = x11rb::connect(None).expect("the raw requestor connects");
    let window = raw_window(&requestor, screen);
    let targets = raw_read(&requestor, window, intern(&requestor, "TARGETS"));
    assert_eq!(targets.type_, u32::from(AtomEnum::ATOM));
    assert_eq!(targets.format, 32);
    let (atoms, remainder) = targets.bytes.as_chunks::<4>();
    assert!(remainder.is_empty());
    for name in ["TARGETS", "TIMESTAMP", "image/png"] {
        assert!(
            atoms.contains(&intern(&requestor, name).to_ne_bytes()),
            "{name}"
        );
    }
    for name in ["UTF8_STRING", "TEXT"] {
        assert!(
            !atoms.contains(&intern(&requestor, name).to_ne_bytes()),
            "{name}"
        );
    }
    let png_atom = intern(&requestor, "image/png");
    let received = raw_read(&requestor, window, png_atom);
    assert!(received.incr, "large adapter-owned PNG must use INCR");
    assert!(
        received.chunks > 1,
        "PNG must cross several property writes"
    );
    assert_eq!(received.type_, png_atom);
    assert_eq!(received.format, 8);
    assert_eq!(received.bytes, png);

    // Observe native owner retirement before asserting it, rather than racing server cleanup.
    let selection = intern(&requestor, "CLIPBOARD");
    requestor
        .xfixes_query_version(5, 0)
        .unwrap()
        .reply()
        .unwrap();
    requestor
        .xfixes_select_selection_input(
            window,
            selection,
            SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE,
        )
        .unwrap()
        .check()
        .unwrap();
    drop(clipboard);
    raw_event(
        &requestor,
        Instant::now() + Duration::from_secs(10),
        |event| {
            matches!(event, Event::XfixesSelectionNotify(event)
            if event.selection == selection && event.owner == 0)
        },
    );
    assert_eq!(
        clipboard_owner(),
        0,
        "dropping the owner releases CLIPBOARD"
    );
    let clipboard = Clipboard::connect().expect("the clipboard adapter reconnects");

    let owner = RawOwner::start(None, Some(png), Some("secret"));
    let snapshot = clipboard.read().unwrap_or_else(|error| {
        panic!(
            "reading image secret markers: {error:?}; {}",
            owner.diagnostics()
        )
    });
    assert_eq!(snapshot.markers, [Marker::KdeSecret]);
    assert_eq!(
        snapshot.content,
        Some(ClipboardContent::Text(String::new()))
    );
    assert_eq!(owner.png_requests.load(Ordering::SeqCst), 0);
    assert_eq!(owner.incr_transfers.load(Ordering::SeqCst), 0);
}

fn raw_window(conn: &RustConnection, screen: usize) -> u32 {
    let window = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        conn.setup().roots[screen].root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .unwrap()
    .check()
    .unwrap();
    window
}

fn raw_property(
    conn: &RustConnection,
    window: u32,
    property: Atom,
    type_: Atom,
    format: u8,
    bytes: &[u8],
) {
    let unit_bytes = usize::from(format / 8);
    assert_eq!(bytes.len() % unit_bytes, 0);
    conn.change_property(
        PropMode::REPLACE,
        window,
        property,
        type_,
        format,
        (bytes.len() / unit_bytes) as u32,
        bytes,
    )
    .unwrap()
    .check()
    .unwrap();
}

struct RawRead {
    type_: Atom,
    format: u8,
    bytes: Vec<u8>,
    incr: bool,
    chunks: usize,
}

fn raw_event(conn: &RustConnection, deadline: Instant, matches: impl Fn(&Event) -> bool) -> Event {
    loop {
        assert!(Instant::now() < deadline, "raw selection peer timed out");
        if let Some(event) = conn.poll_for_event().expect("polling raw peer") {
            if matches(&event) {
                return event;
            }
        } else {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn raw_read(conn: &RustConnection, window: u32, target: Atom) -> RawRead {
    let property = raw_request(conn, window, target);
    raw_receive(conn, window, target, property)
}

fn raw_request(conn: &RustConnection, window: u32, target: Atom) -> Atom {
    try_raw_request(conn, window, target).expect("owner refused the requested target")
}

fn try_raw_request(conn: &RustConnection, window: u32, target: Atom) -> Option<Atom> {
    let selection = intern(conn, "CLIPBOARD");
    let property = intern(conn, "_BIFROST_TEST_PNG_READ");
    let deadline = Instant::now() + Duration::from_secs(10);
    conn.convert_selection(window, selection, target, property, 0u32)
        .unwrap()
        .check()
        .unwrap();
    conn.flush().unwrap();
    let Event::SelectionNotify(notify) = raw_event(conn, deadline, |event| {
        matches!(event, Event::SelectionNotify(notify)
            if notify.requestor == window && notify.selection == selection && notify.target == target)
    }) else {
        unreachable!("matched SelectionNotify");
    };
    if notify.property == 0 {
        return None;
    }
    assert_eq!(notify.property, property);
    Some(property)
}

fn raw_receive(conn: &RustConnection, window: u32, target: Atom, property: Atom) -> RawRead {
    let deadline = Instant::now() + Duration::from_secs(3);
    let read_property = || {
        let reply = conn
            .get_property(
                true,
                window,
                property,
                AtomEnum::ANY,
                0,
                (clipboard::MAX_IMAGE_BYTES / 4) as u32,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(reply.bytes_after, 0, "property exceeded the PNG hard cap");
        reply
    };
    let initial = read_property();
    if initial.type_ != intern(conn, "INCR") {
        return RawRead {
            type_: initial.type_,
            format: initial.format,
            bytes: initial.value,
            incr: false,
            chunks: 0,
        };
    }
    assert_eq!(initial.format, 32);
    let announced = initial.value32().unwrap().next().expect("INCR byte count") as usize;
    assert!(announced <= clipboard::MAX_IMAGE_BYTES as usize);
    let mut bytes = Vec::with_capacity(announced);
    let mut chunks = 0;
    loop {
        conn.flush().unwrap();
        raw_event(conn, deadline, |event| {
            matches!(event, Event::PropertyNotify(event)
                if event.window == window && event.atom == property && event.state == Property::NEW_VALUE)
        });
        let chunk = read_property();
        assert_eq!(chunk.type_, target);
        assert_eq!(chunk.format, 8);
        if chunk.value.is_empty() {
            assert_eq!(bytes.len(), announced);
            return RawRead {
                type_: target,
                format: 8,
                bytes,
                incr: true,
                chunks,
            };
        }
        assert!(bytes.len() + chunk.value.len() <= clipboard::MAX_IMAGE_BYTES as usize);
        bytes.extend_from_slice(&chunk.value);
        chunks += 1;
    }
}

/// One valid RGBA pixel, with a large ancillary text chunk to force INCR without a codec.
fn large_png() -> Vec<u8> {
    fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], bytes: &[u8]) {
        png.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        png.extend_from_slice(kind);
        png.extend_from_slice(bytes);
        let mut crc = u32::MAX;
        for byte in kind.iter().chain(bytes) {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        png.extend_from_slice(&(!crc).to_be_bytes());
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
    let mut text = vec![b'x'; DEFAULT_MAX_REQUEST_SIZE + 64];
    text[..8].copy_from_slice(b"Comment\0");
    chunk(&mut png, b"tEXt", &text);
    // Zlib stored block: filter byte + RGBA(0x12,0x34,0x56,0xff), then Adler-32.
    chunk(
        &mut png,
        b"IDAT",
        &[
            0x78, 1, 1, 5, 0, 0xfa, 0xff, 0, 0x12, 0x34, 0x56, 0xff, 2, 0x94, 1, 0x9c,
        ],
    );
    chunk(&mut png, b"IEND", &[]);
    png
}

fn intern(conn: &RustConnection, name: &str) -> Atom {
    conn.intern_atom(false, name.as_bytes())
        .expect("interning a helper atom")
        .reply()
        .expect("the atom reply")
        .atom
}

/// A tiny raw-X11 CLIPBOARD owner: a second client that answers exactly the targets this
/// adapter asks for, including the KDE secret hint `xclip` cannot carry.
struct RawOwner {
    window: u32,
    stop: Arc<AtomicBool>,
    png_requests: Arc<AtomicUsize>,
    incr_transfers: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl RawOwner {
    fn start(text: Option<&str>, png: Option<Vec<u8>>, hint: Option<&str>) -> Self {
        Self::start_with_bound(text, png, hint, None)
    }

    fn start_with_bound(
        text: Option<&str>,
        png: Option<Vec<u8>>,
        hint: Option<&str>,
        bound: Option<u32>,
    ) -> Self {
        let (conn, screen_num) = x11rb::connect(None).expect("the helper display");
        let window = raw_window(&conn, screen_num);
        let atoms = [
            "CLIPBOARD",
            "TARGETS",
            "TIMESTAMP",
            "UTF8_STRING",
            "TEXT",
            "x-kde-passwordManagerHint",
            "image/png",
            "INCR",
        ]
        .map(|name| intern(&conn, name));
        conn.set_selection_owner(window, atoms[0], 0u32)
            .expect("the helper takes CLIPBOARD")
            .check()
            .expect("the helper owns CLIPBOARD");
        conn.flush().expect("flushing the helper connection");

        let stop = Arc::new(AtomicBool::new(false));
        let png_requests = Arc::new(AtomicUsize::new(0));
        let incr_transfers = Arc::new(AtomicUsize::new(0));
        let stop_for_thread = Arc::clone(&stop);
        let requests = Arc::clone(&png_requests);
        let transfers = Arc::clone(&incr_transfers);
        let text = text.map(str::to_owned);
        let png = png.map(Arc::new);
        let hint = hint.map(str::to_owned);
        let thread = thread::spawn(move || {
            let mut active = HashMap::new();
            while !stop_for_thread.load(Ordering::Relaxed) {
                match conn.poll_for_event() {
                    Ok(Some(Event::SelectionRequest(request))) => {
                        if request.target == atoms[6] {
                            requests.fetch_add(1, Ordering::SeqCst);
                        }
                        if let Some(transfer) = serve(
                            &conn,
                            &atoms,
                            text.as_deref(),
                            png.as_ref(),
                            hint.as_deref(),
                            bound,
                            &request,
                        ) {
                            transfers.fetch_add(1, Ordering::SeqCst);
                            active.insert((transfer.window, transfer.property), transfer);
                        }
                    }
                    Ok(Some(Event::PropertyNotify(event))) if event.state == Property::DELETE => {
                        let key = (event.window, event.atom);
                        if let Some(transfer) = active.get_mut(&key) {
                            let end = (transfer.sent + DEFAULT_MAX_REQUEST_SIZE / 2)
                                .min(transfer.png.len());
                            let bytes = &transfer.png[transfer.sent..end];
                            raw_property(
                                &conn,
                                transfer.window,
                                transfer.property,
                                atoms[6],
                                8,
                                bytes,
                            );
                            transfer.sent = end;
                            if bytes.is_empty() {
                                active.remove(&key);
                            }
                            conn.flush().expect("flushing INCR chunk");
                        }
                    }
                    Ok(_) => thread::sleep(Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
            let _ = conn.destroy_window(window);
            let _ = conn.flush();
        });
        Self {
            window,
            stop,
            png_requests,
            incr_transfers,
            thread: Some(thread),
        }
    }

    fn diagnostics(&self) -> String {
        format!(
            "raw_owner={:#x}, selected_owner={:#x}, png_requests={}, incr_transfers={}",
            self.window,
            clipboard_owner(),
            self.png_requests.load(Ordering::SeqCst),
            self.incr_transfers.load(Ordering::SeqCst),
        )
    }
}

struct RawIncr {
    window: u32,
    property: Atom,
    png: Arc<Vec<u8>>,
    sent: usize,
}

impl Drop for RawOwner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Answers metadata/text directly and PNG through independent ICCCM INCR framing.
fn serve(
    conn: &RustConnection,
    atoms: &[Atom; 8],
    text: Option<&str>,
    png: Option<&Arc<Vec<u8>>>,
    hint: Option<&str>,
    bound: Option<u32>,
    request: &SelectionRequestEvent,
) -> Option<RawIncr> {
    let property = if request.property == 0 {
        request.target
    } else {
        request.property
    };
    let mut metadata = Vec::new();
    let reply = if request.target == atoms[1] {
        let mut targets = vec![atoms[1], atoms[2]];
        if text.is_some() {
            targets.extend_from_slice(&atoms[3..5]);
        }
        if png.is_some() {
            targets.push(atoms[6]);
        }
        if hint.is_some() {
            targets.push(atoms[5]);
        }
        for atom in targets {
            metadata.extend_from_slice(&atom.to_ne_bytes());
        }
        Some((u32::from(AtomEnum::ATOM), 32, metadata.as_slice()))
    } else if request.target == atoms[2] {
        metadata.extend_from_slice(&0u32.to_ne_bytes());
        Some((u32::from(AtomEnum::INTEGER), 32, metadata.as_slice()))
    } else if request.target == atoms[3] || request.target == atoms[4] {
        text.map(|text| (request.target, 8, text.as_bytes()))
    } else if request.target == atoms[5] {
        hint.map(|hint| (request.target, 8, hint.as_bytes()))
    } else if request.target == atoms[6] {
        png.map(|png| (request.target, 8, png.as_slice()))
    } else {
        None
    };
    let mut active = None;
    let sent = if let Some((type_, format, bytes)) = reply {
        if request.target == atoms[6] && bytes.len() > DEFAULT_MAX_REQUEST_SIZE {
            conn.change_window_attributes(
                request.requestor,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            )
            .unwrap()
            .check()
            .unwrap();
            raw_property(
                conn,
                request.requestor,
                property,
                atoms[7],
                32,
                &bound.unwrap_or(bytes.len() as u32).to_ne_bytes(),
            );
            active = Some(RawIncr {
                window: request.requestor,
                property,
                png: Arc::clone(png.expect("PNG reply")),
                sent: 0,
            });
        } else {
            raw_property(conn, request.requestor, property, type_, format, bytes);
        }
        property
    } else {
        0
    };
    let event = SelectionNotifyEvent {
        response_type: xproto::SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: request.time,
        requestor: request.requestor,
        selection: atoms[0],
        target: request.target,
        property: sent,
    };
    conn.send_event(false, request.requestor, EventMask::NO_EVENT, event)
        .unwrap();
    conn.flush().unwrap();
    active
}
