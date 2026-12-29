//! The `--dry-inject` backend: no OS input path at all.
//!
//! `Dry` is deliberately not "another platform": `--dry-inject` (deliberate, so a whole
//! transition can be exercised without a human at the keyboard) and "a session this build
//! cannot drive" (`super::refuse` / `super::unsupported_dry`) are two different objects that
//! happen to share one type, told apart by `simulated_input`.

use input_model::{CaptureKind, HidKey, InputEvent, MouseButton, Position};
use std::path::{Path, PathBuf};

use super::dry_clipboard::{DryClipboard, DryClipboardWorker};
#[cfg(test)]
use super::Injected;
use super::{ClipboardChange, Ready};

/// A backend that touches no OS input path.
///
/// Two callers use it: `--dry-inject` (deliberate, so the whole transition can be
/// exercised without a human at the keyboard) and a session this build cannot drive
/// (the node stays `Local` and keeps answering core, which is the documented
/// behaviour instead of exiting into a restart loop).
#[derive(Debug)]
pub struct Dry {
    pub(super) ready: Ready,
    pub(super) simulated_input: bool,
    pub(super) synthetic: input_model::PressedState,
    #[cfg(test)]
    pub(crate) release_calls: usize,
    #[cfg(test)]
    pub(super) fail_next_release: bool,
    /// Synthetic events still to be reported (`--dry-input-events`, a smoke aid).
    pub(super) scheduled: Vec<InputEvent>,
    /// One entry per poll tick: an event, or `None` for a tick that says nothing.
    ///
    /// Only `--dry-motion` fills this. A real agent only produces pointer events while a
    /// capture is armed, so this aid does the same: the steps wait in the queue until
    /// `begin_capture` arms it (the owner's `Observe` is a capture too) and stop flowing
    /// the moment capture is torn down. That is what lets a test see the difference between
    /// an observation core re-armed and one it let latch.
    pub(super) motion: std::collections::VecDeque<Option<InputEvent>>,
    pub(super) dry_displays: bool,
    /// `--dry-input-events` flows only under a `Remote` capture, matching the real hook.
    pub(super) capturing: bool,
    /// Whether *any* capture is armed (the owner's `Observe`, a `Temporary`, a `Remote`).
    ///
    /// This is what [`Dry::next_event`] gates `--dry-motion` on; `end_capture` clears it,
    /// exactly as the real capture hook stops producing events when the OS hook is torn
    /// down.
    pub(super) armed: bool,
    #[cfg(test)]
    pub(crate) capture_started: bool,
    /// Inject one startup completion instant without sleeping on the test host.
    #[cfg(test)]
    pub(crate) capture_completed_at: Option<std::time::Instant>,
    /// Optional no-desktop fault harness controls; never injects OS input.
    pub(super) control_dir: Option<PathBuf>,
    local_passthrough: u64,
    control_pointer_jitter: bool,
    /// A test aid for the emergency path with no desktop: when `BIFROST_DRY_EMERGENCY_FILE`
    /// names a path and that file appears, the dry backend reports the emergency
    /// combination once (and removes the file). `None` disables the aid.
    pub(super) emergency_file: Option<std::path::PathBuf>,
    pub(super) hotkey_file: Option<PathBuf>,
    pub(super) hotkeys: config::HotkeyBindings,
    /// The clipboard, when `--dry-clipboard-dir` named one. `None` is a dry agent with no
    /// clipboard at all, which is what it reports.
    pub(super) clipboard: Option<DryClipboard>,
    /// Runtime polling and application share one filesystem worker. The clipboard above
    /// remains the session's in-memory selection mirror; no runtime poll locks it.
    pub(super) clipboard_worker: Option<DryClipboardWorker>,
    #[cfg(test)]
    pub(crate) clipboard_apply_gate: Option<tokio::sync::oneshot::Receiver<()>>,
    #[cfg(test)]
    pub(crate) clipboard_apply_started: Option<tokio::sync::oneshot::Sender<()>>,
    #[cfg(test)]
    pub(crate) injected_outcome: Option<Injected>,
    #[cfg(test)]
    pub(crate) injected_batches: Vec<Vec<InputEvent>>,
}

/// Replaces one dry control file that a test polls from another process.
///
/// `fs::write` truncates before it writes, so a reader polling every couple of
/// milliseconds can catch the empty window — and a counter caught that way is not even a
/// number. The replacement is atomic instead: a reader sees the previous text or the new
/// one, never a half-written file.
fn write_control(path: &Path, text: &str) -> std::io::Result<()> {
    let staging = path.with_extension("writing");
    std::fs::write(&staging, text)?;
    std::fs::rename(&staging, path)
}

/// Takes the dry wheel turn a test left in `path`: the signed notch count, with the file removed.
///
/// A writer that is not atomic (`fs::write`) is visible as an empty file for a moment; consuming
/// that would drop the turn and the writer's text would land in an unlinked file. Anything that
/// is not yet a number stays in place for the next poll.
fn take_wheel_control(path: &Path) -> Option<i32> {
    let text = std::fs::read_to_string(path).ok()?;
    let detents = text.trim().parse::<i32>().ok()?;
    std::fs::remove_file(path).ok()?;
    Some(detents)
}

impl Dry {
    pub(super) fn new(
        ready: Ready,
        synthetic: usize,
        motion: bool,
        clipboard_dir: Option<PathBuf>,
        dry_displays: bool,
    ) -> Self {
        let mut scheduled = Vec::new();
        // Alternating down/up of HID usage 0x04: visibly synthetic, payload-free and
        // never text. It exists to exercise the batch path without a human at the
        // keyboard; a real capture never uses it.
        for step in 0..synthetic {
            scheduled.push(InputEvent::Key {
                key: HidKey::keyboard(0x04),
                state: if step % 2 == 0 {
                    input_model::KeyState::Down
                } else {
                    input_model::KeyState::Up
                },
            });
        }
        let clipboard = clipboard_dir.map(DryClipboard::new);
        let mut ready = ready;
        ready.set_text_clipboard(clipboard.is_some());
        ready.set_image_clipboard(false);
        Dry {
            ready,
            simulated_input: true,
            synthetic: Default::default(),
            #[cfg(test)]
            release_calls: 0,
            #[cfg(test)]
            fail_next_release: false,
            scheduled,
            motion: if motion && std::env::var_os("BIFROST_DRY_CONTROL_DIR").is_none() {
                motion_schedule()
            } else {
                std::collections::VecDeque::new()
            },
            capturing: false,
            armed: false,
            #[cfg(test)]
            capture_started: false,
            #[cfg(test)]
            capture_completed_at: None,
            control_dir: std::env::var_os("BIFROST_DRY_CONTROL_DIR").map(PathBuf::from),
            local_passthrough: 0,
            control_pointer_jitter: false,
            emergency_file: std::env::var_os("BIFROST_DRY_EMERGENCY_FILE")
                .map(std::path::PathBuf::from),
            hotkey_file: std::env::var_os("BIFROST_DRY_HOTKEY_FILE").map(PathBuf::from),
            hotkeys: config::HotkeyBindings::default(),
            clipboard,
            clipboard_worker: None,
            #[cfg(test)]
            clipboard_apply_gate: None,
            #[cfg(test)]
            clipboard_apply_started: None,
            #[cfg(test)]
            injected_outcome: None,
            #[cfg(test)]
            injected_batches: Vec::new(),
            dry_displays,
        }
    }

    pub(super) fn write_capture_mode(&self, kind: CaptureKind) {
        if let Some(dir) = &self.control_dir {
            if let Err(error) = write_control(&dir.join("capture-mode.txt"), &format!("{kind:?}")) {
                tracing::warn!(%error, "cannot write dry capture mode");
            }
        }
    }

    pub(super) fn record_release(&self, released: &super::Released) {
        if let Some(dir) = &self.control_dir {
            if released.keys != 0 || released.buttons != 0 {
                let counts = format!("{} {}", released.keys, released.buttons);
                if let Err(error) = write_control(&dir.join("released-counts.txt"), &counts) {
                    tracing::warn!(%error, "cannot record dry release counts");
                }
            }
        }
    }

    pub(super) async fn poll_control(&mut self) -> Option<InputEvent> {
        let dir = self.control_dir.as_ref()?;
        // File-only HID input for process tests; the dry backend never installs OS hooks.
        let keys_path = dir.join("keys");
        if let Ok(text) = std::fs::read_to_string(&keys_path) {
            let keys: Option<Vec<_>> = text
                .lines()
                .map(|line| {
                    let (usage, state) = line.split_once(' ')?;
                    let state = match state {
                        "down" => input_model::KeyState::Down,
                        "up" => input_model::KeyState::Up,
                        _ => return None,
                    };
                    Some(InputEvent::Key {
                        key: HidKey::keyboard(usage.parse().ok()?),
                        state,
                    })
                })
                .collect();
            if let Some(keys) = keys {
                // The caller only polls while armed. Observe must see physical
                // ups after an emergency; ending a lease releases synthetic
                // holds, not keys the person is still physically holding.
                if std::fs::remove_file(keys_path).is_ok() {
                    self.motion.extend(keys.into_iter().map(Some));
                }
            }
        }
        if std::fs::remove_file(dir.join("click")).is_ok() {
            if self.capturing {
                self.motion.push_front(Some(InputEvent::Button {
                    button: MouseButton::Left,
                    state: input_model::KeyState::Up,
                }));
                return Some(InputEvent::Button {
                    button: MouseButton::Left,
                    state: input_model::KeyState::Down,
                });
            }
            self.local_passthrough += 2;
            if let Err(error) = write_control(
                &dir.join("local-passthrough.txt"),
                &self.local_passthrough.to_string(),
            ) {
                tracing::warn!(%error, "cannot write dry local passthrough count");
            }
        }
        // A dry wheel, the way `click` is a dry click: the file holds the signed number of
        // notches, and every notch becomes its own event — a wheel run may not be merged, so
        // the queue hands them over one by one.
        if let Some((horizontal, detents)) = take_wheel_control(&dir.join("wheel"))
            .map(|v| (false, v))
            .or_else(|| take_wheel_control(&dir.join("hwheel")).map(|h| (true, h)))
        {
            if self.capturing && detents != 0 {
                let step = detents.signum() * 120;
                let event = InputEvent::Scroll {
                    h120: if horizontal { step } else { 0 },
                    v120: if horizontal { 0 } else { step },
                };
                for _ in 1..detents.unsigned_abs() {
                    self.motion.push_back(Some(event));
                }
                return Some(event);
            }
            if !self.capturing {
                // Outside Remote the local desktop would have scrolled; this is the same
                // "the edge stayed local" observation the click makes.
                self.local_passthrough += 1;
                if let Err(error) = write_control(
                    &dir.join("local-passthrough.txt"),
                    &self.local_passthrough.to_string(),
                ) {
                    tracing::warn!(%error, "cannot write dry local passthrough count");
                }
            }
        }
        // Drain a control-generated event before generating another held-pointer sample.
        if matches!(
            self.motion.front(),
            Some(Some(
                InputEvent::Button { .. } | InputEvent::Scroll { .. } | InputEvent::Key { .. }
            ))
        ) {
            return self.motion.pop_front().flatten();
        }
        let text = std::fs::read_to_string(dir.join("held-pointer.txt")).ok()?;
        let mut coordinates = text.split_whitespace();
        let x: f64 = coordinates.next()?.parse().ok()?;
        let y: f64 = coordinates.next()?.parse().ok()?;
        // A ready IPC frame can cancel this poll. Only acknowledge a sample
        // once no await separates the acknowledgement from the input event.
        tokio::time::sleep(POLL_TICK).await;
        self.control_pointer_jitter = !self.control_pointer_jitter;
        let sample_x = x + if self.control_pointer_jitter {
            1.0
        } else {
            0.0
        };
        if let Err(error) = write_control(&dir.join("pointer-observed.txt"), &text) {
            tracing::warn!(%error, "cannot acknowledge dry pointer sample");
        }
        Some(InputEvent::PointerAbsolute(Position::new(sample_x, y)))
    }

    /// Whether this dry agent has a clipboard at all (`--dry-clipboard-dir`).
    pub(super) fn clipboard_available(&self) -> bool {
        self.clipboard.is_some()
    }

    /// A copy the user made, per [`DryClipboard::poll`].
    pub(super) fn clipboard_change(&mut self) -> Option<ClipboardChange> {
        self.clipboard.as_mut().and_then(DryClipboard::poll)
    }

    /// Owns the selection: `Some` puts `text` on it, `None` releases it and forgets the text.
    ///
    /// Only `out.txt` is written — `in.txt` (and `in.markers`) belong to the outside world, and
    /// that is exactly what makes "core applied this" and "the user copied this" two different
    /// observations of the same directory.
    #[cfg(test)]
    pub(super) fn set_clipboard(&mut self, text: Option<&str>) -> Result<(), String> {
        let Some(clipboard) = self.clipboard.as_mut() else {
            return Err("CLIPBOARD_DISABLED: this dry agent has no --dry-clipboard-dir".to_owned());
        };
        std::fs::write(&clipboard.out_path, text.unwrap_or_default())
            .map_err(|error| format!("cannot write the dry clipboard selection: {error}"))?;
        match text {
            Some(text) => {
                clipboard.text = text.to_owned();
                clipboard.applied = Some(text.to_owned());
            }
            None => {
                clipboard.text.clear();
                // The selection is gone, so the payload is not "ours" any more: a later copy
                // of the same text is a real local copy.
                clipboard.applied = None;
            }
        }
        tracing::info!(
            bytes = clipboard.text.len(),
            released = text.is_none(),
            "dry clipboard: selection set"
        );
        Ok(())
    }
}

/// The `--dry-motion` pattern, in the node's logical space.
///
/// Ten steps to the right from x = 1600 (crossing a 1920-wide display at its right edge),
/// a pause long enough for a full `Local -> Preparing -> Remote` transition, twenty steps
/// back to the left (the first of them takes the virtual pointer out of the target display
/// through the entry edge, which is the return), and a final pause so the transcript is
/// stable. `None` entries are ticks that pass the time.
///
/// The pattern starts with a lead-in pause: a peer that has not finished its handshake
/// cannot accept a transition yet, and the FSM refuses one with `ReceiverUnsupported`
/// (which is what a real deployment wants — the check is «проверить capability-биты до
/// EnterPrepare» — but a smoke wants the links up first).
fn motion_schedule() -> std::collections::VecDeque<Option<InputEvent>> {
    /// Height to walk along: the middle of a 1080-tall display.
    const Y: f64 = 540.0;
    /// One second at the loop's tick rate (`POLL_TICK` is 5 ms).
    const TRANSITION_PAUSE: usize = 200;
    /// Three seconds for the mesh to establish links and exchange `Hello`.
    const LEAD_IN: usize = 600;
    let mut schedule = std::collections::VecDeque::new();
    for _ in 0..LEAD_IN {
        schedule.push_back(None);
    }

    let mut x = 1600.0;
    for _ in 0..10 {
        schedule.push_back(Some(InputEvent::PointerAbsolute(
            input_model::Position::new(x, Y),
        )));
        x += 40.0;
    }
    for _ in 0..TRANSITION_PAUSE {
        schedule.push_back(None);
    }
    let mut x = 1960.0;
    for _ in 0..20 {
        schedule.push_back(Some(InputEvent::PointerAbsolute(
            input_model::Position::new(x, Y),
        )));
        x -= 40.0;
    }
    for _ in 0..400 {
        schedule.push_back(None);
    }
    schedule
}

/// How long a non-blocking backend poll waits before reporting "no event".
///
/// It is the loop's tick: deadline expiry, the core-silence watchdog and the capture
/// queue are all serviced at this granularity, so it is kept well below the smallest
/// timing the documents name (challenge interval 100 ms, the 200 ms prepare budget,
/// the 300 ms silence limit).
pub(crate) const POLL_TICK: std::time::Duration = std::time::Duration::from_millis(5);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::dry_clipboard::tests::{dry_with_clipboard, read, temp_dir, write};
    use crate::backend::{Backend, Event};

    #[tokio::test]
    async fn simulated_session_release_reports_exact_holds_and_clears_only_on_success() {
        let mut dry = Dry::new(
            Ready::degraded("test", "platform-test", "windows"),
            0,
            false,
            None,
            false,
        );
        dry.control_dir = None;
        let mut backend = Backend::Dry(Box::new(dry));
        let key = HidKey::keyboard(0x04);
        let events = [
            InputEvent::Key {
                key,
                state: input_model::KeyState::Down,
            },
            InputEvent::Button {
                button: MouseButton::Left,
                state: input_model::KeyState::Down,
            },
            InputEvent::Button {
                button: MouseButton::Right,
                state: input_model::KeyState::Down,
            },
            InputEvent::Button {
                button: MouseButton::Right,
                state: input_model::KeyState::Up,
            },
        ];
        let injected = backend.inject(&events).await;
        assert_eq!(injected.applied, events.len());
        assert!(injected.os_error.is_empty());
        let (held, _, _) = backend.dry_input_state().unwrap();
        assert_eq!(held.keys, std::collections::BTreeSet::from([key]));
        assert_eq!(
            held.buttons,
            std::collections::BTreeSet::from([MouseButton::Left])
        );

        backend.fail_next_dry_release();
        assert_eq!(
            backend.release_session().await.unwrap_err(),
            "controlled native release failure"
        );
        let (held, _, _) = backend.dry_input_state().unwrap();
        assert_eq!(held.keys, std::collections::BTreeSet::from([key]));
        assert_eq!(
            held.buttons,
            std::collections::BTreeSet::from([MouseButton::Left])
        );

        let released = backend.release_session().await.expect("simulated release");
        assert_eq!((released.keys, released.buttons), (1, 1));
        assert!(backend.dry_input_state().unwrap().0.is_empty());
        let released = backend.release_session().await.expect("already released");
        assert_eq!((released.keys, released.buttons), (0, 0));
    }

    #[test]
    fn a_wheel_file_caught_empty_mid_write_is_left_for_the_next_poll() {
        let dir =
            std::env::temp_dir().join(format!("bifrost-wheel-control-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wheel");
        // What a truncating writer shows for a moment before its text lands.
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            take_wheel_control(&path),
            None,
            "an empty file is not a turn yet"
        );
        assert!(path.exists(), "and it must not be consumed");
        std::fs::write(&path, "-3").unwrap();
        assert_eq!(take_wheel_control(&path), Some(-3));
        assert!(!path.exists());
        assert_eq!(take_wheel_control(&path), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn dry_displays_returns_the_synthetic_monitor_only_when_enabled() {
        let ready = Ready::degraded("test", "platform-test", "windows");
        let mut backend = Backend::Dry(Box::new(Dry::new(ready.clone(), 0, false, None, true)));

        let displays = backend.displays().await;
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].id, "dry-0");
        assert_eq!(displays[0].logical, [0.0, 0.0, 1920.0, 1080.0]);

        let mut empty_backend = Backend::Dry(Box::new(Dry::new(ready, 0, false, None, false)));
        assert!(empty_backend.displays().await.is_empty());
    }

    #[tokio::test]
    async fn synthetic_hotkeys_update_transactionally_and_consume_one_action() {
        let dir = temp_dir("hotkey-updates");
        let marker = dir.join("pressed");
        let mut dry = Dry::new(
            Ready::degraded("test", "platform-test", "windows"),
            0,
            false,
            None,
            false,
        );
        dry.hotkey_file = Some(marker.clone());
        let mut backend = Backend::Dry(Box::new(dry));
        let mut bindings = config::HotkeyBindings::default();
        bindings.switch_next.clear();
        assert!(backend.set_hotkeys(&bindings).await.success);
        write(&marker, "2");
        assert_eq!(backend.next_event().await, None);
        assert!(!marker.exists());
        bindings.switch_next = "F2".to_owned();
        assert!(backend.set_hotkeys(&bindings).await.success);
        let mut invalid = bindings.clone();
        invalid.emergency_release.clear();
        assert!(!backend.set_hotkeys(&invalid).await.success);
        write(&marker, "2");
        assert!(matches!(
            backend.next_event().await,
            Some(Event::HotkeyPressed {
                action: config::HotkeyAction::SwitchNext,
                ..
            })
        ));
        assert!(!marker.exists());
        let Backend::Dry(dry) = &backend else {
            panic!("dry backend")
        };
        assert_eq!(dry.hotkeys.emergency_release, bindings.emergency_release);
        std::fs::remove_dir_all(dir).expect("remove hotkey controls");
    }

    #[tokio::test]
    async fn dry_temporary_click_is_local_only_and_emergency_releases_immediately() {
        let dir = temp_dir("local-passthrough");
        let mut dry = Dry::new(
            Ready::degraded("test", "platform-test", "windows"),
            0,
            false,
            None,
            false,
        );
        dry.control_dir = Some(dir.clone());
        dry.emergency_file = Some(dir.join("emergency"));
        let mut backend = Backend::Dry(Box::new(dry));
        backend
            .begin_capture(CaptureKind::Temporary, false)
            .await
            .expect("prepare");
        write(&dir.join("click"), "");
        assert!(backend.next_event().await.is_none());
        assert_eq!(read(&dir.join("local-passthrough.txt")), "2");
        backend
            .begin_capture(CaptureKind::Remote, false)
            .await
            .expect("commit");
        assert!(
            backend.next_event().await.is_none(),
            "local click must not be buffered"
        );
        write(&dir.join("emergency"), "");
        assert!(matches!(backend.next_event().await, Some(Event::Emergency)));
        let Backend::Dry(dry) = &backend else {
            panic!("dry backend");
        };
        assert!(!dry.capturing, "release precedes emergency delivery");
        assert_eq!(read(&dir.join("capture-mode.txt")), "Observe");
        std::fs::remove_dir_all(dir).expect("remove test controls");
    }

    #[tokio::test]
    async fn a_cancelled_pointer_poll_does_not_acknowledge_a_lost_sample() {
        let dir = temp_dir("cancelled-pointer");
        let mut dry = dry_with_clipboard(&dir);
        dry.control_dir = Some(dir.clone());
        let observed = dir.join("pointer-observed.txt");
        write(&dir.join("held-pointer.txt"), "360 480");
        // Poll once, then let a competing session event win the select.
        tokio::select! {
            biased;
            _ = dry.poll_control() => panic!("the motion tick must still be pending"),
            () = std::future::ready(()) => {}
        }
        assert!(!observed.exists());
        let Some(InputEvent::PointerAbsolute(p)) = dry.poll_control().await else {
            panic!("the same sample must still be deliverable")
        };
        assert_eq!(p.y, 480.);
        assert!((p.x - 360.).abs() <= 1.);
        assert_eq!(read(&observed), "360 480");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn dry_keys_preserve_edges_and_snapshot_only_the_dry_clipboard() {
        let dir = temp_dir("key-clipboard-snapshot");
        let mut dry = dry_with_clipboard(&dir);
        dry.control_dir = Some(dir.clone());
        dry.capturing = true;
        write(&dir.join("keys"), "224 down\n25 down\n25 up\n224 up\n");
        let mut events = Vec::new();
        for (usage, state) in [
            (224, input_model::KeyState::Down),
            (25, input_model::KeyState::Down),
            (25, input_model::KeyState::Up),
            (224, input_model::KeyState::Up),
        ] {
            let expected = InputEvent::Key {
                key: HidKey::keyboard(usage),
                state,
            };
            let event = dry.poll_control().await.expect("file-only key edge");
            assert_eq!(event, expected);
            events.push(event);
        }
        assert!(!dir.join("keys").exists());
        dry.set_clipboard(Some("applied before keys"))
            .expect("dry clipboard");
        let mut backend = Backend::Dry(Box::new(dry));
        let result = backend.inject(&events).await;
        assert_eq!(result.applied, events.len());
        assert!(result.os_error.is_empty());
        let hash = clipboard::sha256(b"applied before keys");
        assert_eq!(
            read(&dir.join("injected-keys.txt")),
            format!("224 Down {hash:?}\n25 Down {hash:?}\n25 Up {hash:?}\n224 Up {hash:?}\n"),
        );
        assert_eq!(read(&dir.join("out.txt")), "applied before keys");
        assert!(
            !dir.join("in.txt").exists(),
            "no simulated user copy was made"
        );
        std::fs::remove_dir_all(dir).expect("remove dry controls");
    }

    /// The dry backend without a directory keeps today's behaviour: no clipboard, no
    /// capability, and a refusal instead of a silent no-op.
    #[test]
    fn a_dry_session_without_a_directory_has_no_clipboard() {
        let mut dry = Dry::new(
            Ready::degraded("test", "platform-test", "windows"),
            0,
            false,
            None,
            false,
        );
        assert!(!dry.clipboard_available());
        assert!(dry.clipboard_change().is_none());
        assert!(dry.set_clipboard(Some("x")).is_err());
        assert!(dry.set_clipboard(None).is_err());
        assert!(
            !dry.ready
                .capabilities
                .iter()
                .any(|name| name == "TEXT_CLIPBOARD"),
            "no clipboard, no capability: {:?}",
            dry.ready.capabilities
        );
    }

    #[tokio::test]
    async fn dry_poll_results_before_an_apply_or_release_do_not_reoffer_the_old_copy() {
        for text in [Some("remote or history selection"), None] {
            let dir = temp_dir("dry-worker-stale-poll");
            let mut backend = Backend::Dry(Box::new(dry_with_clipboard(&dir)));
            backend.start_dry_clipboard_worker().unwrap();
            write(&dir.join("in.txt"), "unreported local copy");
            assert!(backend.poll_dry_clipboard().unwrap().unwrap().is_none());
            let applied = backend
                .begin_set_clipboard(
                    text.map(|text| clipboard::ClipboardContent::Text(text.to_owned())),
                )
                .unwrap()
                .await
                .unwrap();
            backend.complete_clipboard_apply(applied);
            // Apply completion also proves that the earlier worker poll has completed.
            assert!(backend.poll_dry_clipboard().unwrap().unwrap().is_none());
            backend.publish_dry_clipboard().unwrap();
            assert_eq!(
                std::fs::read_to_string(dir.join("out.txt")).unwrap(),
                text.unwrap_or_default()
            );
            drop(backend);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn the_synthetic_aid_only_fires_once_capture_is_remote() {
        let ready = Ready::degraded("test", "platform-test", "windows");
        let mut backend = Backend::Dry(Box::new(Dry::new(ready, 3, false, None, false)));

        // `TEMPORARY` is the window in which core is not yet a remote source and drops
        // captured input, so the aid must not be spent there: it is documented as «after
        // `BeginCapture(REMOTE)`».
        backend
            .begin_capture(CaptureKind::Temporary, false)
            .await
            .expect("temporary capture");
        assert!(
            backend.next_event().await.is_none(),
            "nothing is emitted while the capture is temporary"
        );

        backend
            .begin_capture(CaptureKind::Remote, false)
            .await
            .expect("remote capture");
        assert!(
            matches!(backend.next_event().await, Some(Event::Input(_))),
            "the synthetic edges arrive after the remote capture begins"
        );
    }
}
