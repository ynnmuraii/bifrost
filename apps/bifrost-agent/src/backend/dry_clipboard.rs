//! The `--dry-clipboard-dir` hook: a clipboard made of files.
//!
//! `in.txt` is the outside world copying something; `out.txt` mirrors what this node's
//! selection holds; `in.markers` names the secret markers of a copy. Nothing here touches an
//! OS input path or the IPC link.

use clipboard::Marker;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use super::{ClipboardApplyReceipt, ClipboardChange};

/// The `--dry-clipboard-dir` hook: a clipboard made of files.
///
/// `in.txt` is the outside world copying something — a local user copy, which is the only
/// thing that may surface as a change — while `out.txt` mirrors what this node's selection
/// holds, so a smoke can see what the agent applied without a desktop. `set_clipboard` writes
/// `out.txt` and never touches `in.txt`, which is what keeps "the user copied this" (a change
/// to `in.txt`) apart from "core sent this" (a change to `out.txt`) on one filesystem.
///
/// `in.markers`, read only when `in.txt` changes, is how a smoke expresses the copy a password
/// manager would mark (`AC-15`): the five names the IPC carries, separated by commas, spaces or
/// newlines, and an absent or empty file means "plain text". Anything else in it is ignored.
///
/// # Echo suppression
///
/// `in.txt` is only ever written by whoever is driving the smoke, so the way the outside world
/// reports "the selection now holds what you put there" (the OS notification this node caused)
/// is by writing that same text into `in.txt`. The text this backend last applied from core is
/// remembered in `applied`, and one matching observation is swallowed — which is the same rule
/// Windows implements with `GetClipboardSequenceNumber` and X11 with a comparison of the
/// observed text to the applied one. One observation, not all of them: a second identical write
/// with no intervening change is a user copy this hook cannot tell apart from a retry, and
/// reporting it is the safe direction (core's own echo history drops it downstream).
#[derive(Debug, Clone)]
pub(super) struct DryClipboard {
    in_path: PathBuf,
    markers_path: PathBuf,
    pub(super) out_path: PathBuf,
    /// The text this node's selection holds.
    pub(super) text: String,
    /// The cheap identity of `in.txt` (`(mtime, length)`, or `None` when it is absent) as of
    /// the last look — what makes the poll a `stat` rather than a read.
    observed: Option<(Option<SystemTime>, u64)>,
    /// When `in.txt` was last looked at, so a 5 ms loop tick does not turn into 200 stats a
    /// second.
    last_poll: Option<Instant>,
    /// The payload this backend last applied from core.
    pub(super) applied: Option<String>,
}

pub(super) enum DryClipboardCommand {
    Poll(tokio::sync::oneshot::Sender<DryClipboardPoll>),
    Publish(u64),
    Apply {
        text: Option<String>,
        reply: tokio::sync::oneshot::Sender<Result<ClipboardApplyReceipt, String>>,
    },
}

#[derive(Debug)]
pub(super) struct DryClipboardPoll {
    revision: u64,
    change: Option<ClipboardChange>,
    mirror: bool,
}

/// Serialize dry filesystem operations without borrowing or blocking the agent loop.
#[derive(Debug)]
pub(super) struct DryClipboardWorker {
    pub(super) commands: tokio::sync::mpsc::Sender<DryClipboardCommand>,
    pending: Option<(u64, tokio::sync::oneshot::Receiver<DryClipboardPoll>)>,
    publish: Option<u64>,
    /// A poll started before an incoming apply cannot re-offer that older selection.
    pub(super) apply_epoch: u64,
}

impl DryClipboardWorker {
    pub(super) fn new(mut clipboard: DryClipboard) -> Result<Self, String> {
        let (commands, mut receiver) = tokio::sync::mpsc::channel(2);
        std::thread::Builder::new()
            .name("bifrost-dry-clipboard".to_owned())
            .spawn(move || {
                let mut revision = 0u64;
                while let Some(command) = receiver.blocking_recv() {
                    match command {
                        DryClipboardCommand::Poll(reply) => {
                            let (change, mirror) = clipboard.read_change_at(Instant::now());
                            if mirror {
                                revision = revision.wrapping_add(1);
                            }
                            let _ = reply.send(DryClipboardPoll {
                                revision,
                                change,
                                mirror,
                            });
                        }
                        DryClipboardCommand::Publish(current) => {
                            if current == revision {
                                clipboard.write_out();
                            }
                        }
                        DryClipboardCommand::Apply { text, reply } => {
                            let result = std::fs::write(
                                &clipboard.out_path,
                                text.as_deref().unwrap_or_default(),
                            )
                            .map_err(|error| format!("cannot write dry clipboard: {error}"))
                            .map(|()| {
                                revision = revision.wrapping_add(1);
                                clipboard.text = text.as_deref().unwrap_or_default().to_owned();
                                clipboard.applied = text.clone();
                                ClipboardApplyReceipt::Dry(text, clipboard.text.clone())
                            });
                            let _ = reply.send(result);
                        }
                    }
                }
            })
            .map_err(|error| format!("cannot start dry clipboard worker: {error}"))?;
        Ok(Self {
            commands,
            pending: None,
            publish: None,
            apply_epoch: 0,
        })
    }

    pub(super) fn poll(&mut self) -> Result<Option<ClipboardChange>, String> {
        if let Some((epoch, receiver)) = self.pending.as_mut() {
            match receiver.try_recv() {
                Ok(result) => {
                    let current = *epoch == self.apply_epoch;
                    self.pending = None;
                    if current && result.mirror {
                        self.publish = Some(result.revision);
                    }
                    return Ok(if current { result.change } else { None });
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return Ok(None),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    return Err("dry clipboard worker ended during a poll".to_owned());
                }
            }
        }
        let (reply, receiver) = tokio::sync::oneshot::channel();
        match self.commands.try_send(DryClipboardCommand::Poll(reply)) {
            Ok(()) => self.pending = Some((self.apply_epoch, receiver)),
            // Application already occupies the bounded worker queue; do not queue polls.
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                return Err("dry clipboard worker ended before a poll".to_owned());
            }
        }
        Ok(None)
    }

    pub(super) fn publish(&mut self) -> Result<(), String> {
        if let Some(revision) = self.publish.take() {
            self.commands
                .try_send(DryClipboardCommand::Publish(revision))
                .map_err(|error| format!("cannot publish dry clipboard selection: {error}"))?;
        }
        Ok(())
    }
}

/// How often the dry hook is allowed to look at `in.txt`.
///
/// `pub(crate)` so the session's tests can wait it out instead of guessing.
pub(crate) const DRY_CLIPBOARD_POLL: Duration = Duration::from_millis(50);

/// The cheap identity of a file: its modification time and length, or `None` when it is not
/// there. Enough to notice a copy without reading the payload every tick.
fn file_stamp(path: &std::path::Path) -> Option<(Option<SystemTime>, u64)> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.modified().ok(), meta.len()))
}

/// The markers `<dir>/in.markers` names, in the order it names them.
///
/// The tokens are separated by anything whitespace, a comma or a semicolon; a name outside the
/// five the IPC carries is ignored (and logged at debug), and a file that is absent, unreadable
/// or empty means "no markers" — the same tolerance core's own marker decoding has for the wire.
fn read_markers(path: &std::path::Path) -> Vec<Marker> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut markers: Vec<Marker> = Vec::new();
    for token in text.split([',', ';', ' ', '\t', '\r', '\n']) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        match crate::clipboard_wire::marker_from_name(token) {
            Some(marker) if !markers.contains(&marker) => markers.push(marker),
            Some(_) => {}
            None => tracing::debug!(
                name = token,
                "ignoring an unknown marker name in in.markers"
            ),
        }
    }
    markers
}

impl DryClipboard {
    /// The hook for one directory, which is created when it is not there.
    ///
    /// Whatever `in.txt` holds at this moment is the selection as of now: it is *not* a change,
    /// so it is captured as the baseline instead of being reported.
    pub(super) fn new(dir: PathBuf) -> Self {
        let in_path = dir.join("in.txt");
        let markers_path = dir.join("in.markers");
        let out_path = dir.join("out.txt");
        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::warn!(
                %error,
                dir = dir.display().to_string(),
                "cannot create the dry clipboard directory"
            );
        }
        let observed = file_stamp(&in_path);
        let text = std::fs::read_to_string(&in_path).unwrap_or_default();
        let clipboard = DryClipboard {
            in_path,
            markers_path,
            out_path,
            text,
            observed,
            last_poll: None,
            applied: None,
        };
        clipboard.write_out();
        tracing::info!(
            dir = dir.display().to_string(),
            bytes = clipboard.text.len(),
            "dry clipboard armed: in.txt is a local copy, out.txt is the selection"
        );
        clipboard
    }

    /// Mirrors the selection into `out.txt`. Never logs the text, only its size.
    fn write_out(&self) {
        if let Err(error) = std::fs::write(&self.out_path, &self.text) {
            tracing::warn!(
                %error,
                path = self.out_path.display().to_string(),
                "cannot write the dry clipboard's out.txt"
            );
        }
    }

    /// Looks for a copy the user made, at most every [`DRY_CLIPBOARD_POLL`].
    pub(super) fn poll(&mut self) -> Option<ClipboardChange> {
        self.poll_at(Instant::now())
    }

    fn poll_at(&mut self, now: Instant) -> Option<ClipboardChange> {
        let (change, mirror) = self.read_change_at(now);
        if mirror {
            self.write_out();
        }
        change
    }

    /// Read on the worker; publication waits until the session has handled the change.
    fn read_change_at(&mut self, now: Instant) -> (Option<ClipboardChange>, bool) {
        if let Some(last) = self.last_poll {
            if now.duration_since(last) < DRY_CLIPBOARD_POLL {
                return (None, false);
            }
        }
        self.last_poll = Some(now);
        let current = file_stamp(&self.in_path);
        if current == self.observed {
            return (None, false);
        }
        self.observed = current;
        // A selection that disappeared is not a copy; keep what the node holds.
        if current.is_none() {
            return (None, false);
        }
        let Ok(text) = std::fs::read_to_string(&self.in_path) else {
            tracing::warn!(
                path = self.in_path.display().to_string(),
                "cannot read the dry clipboard's in.txt; ignoring the change"
            );
            return (None, false);
        };
        self.text = text.clone();
        if self.applied.as_deref() == Some(text.as_str()) {
            // The payload this node itself applied, showing up as a notification.
            self.applied = None;
            tracing::debug!(
                bytes = text.len(),
                "dry clipboard: swallowing its own payload"
            );
            return (None, true);
        }
        // The markers belong to this copy, not to the file: they are read when `in.txt` changes
        // and only for a change that is reported (an echo carries the applied payload, whose
        // markers core already knows).
        let markers = read_markers(&self.markers_path);
        (
            Some(ClipboardChange {
                content: clipboard::ClipboardContent::Text(text),
                markers,
            }),
            true,
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::backend::{Dry, Ready};

    /// A private directory under the system temp root, for the dry clipboard's files.
    pub(crate) fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "bifrost-agent-dry-{}-{}-{label}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the temporary directory must be creatable");
        dir
    }

    /// A dry backend with a clipboard in `dir`, as `--dry-inject --dry-clipboard-dir <dir>`.
    pub(crate) fn dry_with_clipboard(dir: &std::path::Path) -> Dry {
        Dry::new(
            Ready::degraded("test", "platform-test", "windows"),
            0,
            false,
            Some(dir.to_path_buf()),
            false,
        )
    }

    /// Waits out [`DRY_CLIPBOARD_POLL`] so the next poll looks at `in.txt`.
    pub(crate) fn wait_for_poll() {
        std::thread::sleep(DRY_CLIPBOARD_POLL + Duration::from_millis(10));
    }

    pub(crate) fn read(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).expect("the dry clipboard file must be readable")
    }

    pub(crate) fn write(path: &std::path::Path, text: &str) {
        std::fs::write(path, text).expect("the dry clipboard file must be writable");
    }

    /// The dry hook: `out.txt` mirrors the selection, a payload applied from core is never
    /// reported as a local change, and a copy the user makes always is.
    #[test]
    fn the_dry_clipboard_mirrors_the_selection_and_swallows_its_own_payload() {
        let dir = temp_dir("echo");
        let in_path = dir.join("in.txt");
        let out_path = dir.join("out.txt");
        let mut dry = dry_with_clipboard(&dir);
        assert!(
            dry.clipboard_available(),
            "--dry-clipboard-dir arms the clipboard"
        );
        assert!(
            dry.ready
                .capabilities
                .iter()
                .any(|name| name == "TEXT_CLIPBOARD"),
            "and it is advertised: {:?}",
            dry.ready.capabilities
        );
        assert!(dry.clipboard_change().is_none(), "nothing copied yet");
        assert_eq!(read(&out_path), "", "the selection starts empty");

        dry.set_clipboard(Some("привет"))
            .expect("the selection is taken");
        assert_eq!(read(&out_path), "привет", "out.txt mirrors the selection");
        assert!(
            !in_path.exists(),
            "applying from core must not write in.txt: that file is the user's"
        );

        // The outside world reporting the item this node caused — what a platform sends as the
        // notification for our own `set` — is not a local change.
        write(&in_path, "привет");
        wait_for_poll();
        assert!(
            dry.clipboard_change().is_none(),
            "the payload this node applied is not a local copy"
        );

        // A real copy is, and it carries no marker when `in.markers` says nothing.
        write(&in_path, "copied by the user");
        wait_for_poll();
        let change = dry.clipboard_change().expect("a local copy");
        assert_eq!(change.content.as_bytes(), b"copied by the user");
        assert!(change.markers.is_empty());
        assert_eq!(read(&out_path), "copied by the user");

        // Releasing forgets the text: the selection is empty, and `in.txt` is untouched.
        dry.set_clipboard(None).expect("the selection is released");
        assert_eq!(read(&out_path), "");
        assert_eq!(read(&in_path), "copied by the user");
        assert_eq!(dry.clipboard_change(), None);

        // Filesystem operations and descheduling may take longer than the poll interval.
        // Drive the production pacing check with explicit timestamps, not wall-clock guesses.
        write(&in_path, "another copy");
        let clipboard = dry.clipboard.as_mut().expect("dry clipboard");
        let last = clipboard.last_poll.expect("previous poll");
        assert!(clipboard
            .poll_at(last + DRY_CLIPBOARD_POLL - Duration::from_nanos(1))
            .is_none());
        let boundary = last + DRY_CLIPBOARD_POLL;
        assert_eq!(
            clipboard
                .poll_at(boundary)
                .expect("copy at interval boundary")
                .content
                .as_bytes(),
            b"another copy"
        );
        assert!(clipboard.poll_at(boundary).is_none());
    }

    /// `in.markers` is what makes `AC-15` testable without a password manager: the names are
    /// the ones the IPC carries, and nothing else in the file is guessed at.
    #[test]
    fn the_marker_file_names_the_markers_of_a_copy() {
        let dir = temp_dir("markers");
        let in_path = dir.join("in.txt");
        let markers_path = dir.join("in.markers");
        let mut dry = dry_with_clipboard(&dir);

        write(&in_path, "secret");
        write(&markers_path, "kde_secret\n");
        wait_for_poll();
        let change = dry.clipboard_change().expect("a marked copy");
        assert_eq!(change.content.as_bytes(), b"secret");
        assert_eq!(change.markers, vec![Marker::KdeSecret]);

        // Separators may be commas, spaces or newlines, an unknown name is ignored, and a
        // repeated one is not reported twice.
        write(&in_path, "another secret");
        write(
            &markers_path,
            "exclude_from_monitor, no_history  viewer_ignore\nportal_secret\nnot_a_marker\nno_history\n",
        );
        wait_for_poll();
        let change = dry.clipboard_change().expect("a marked copy");
        assert_eq!(
            change.markers,
            vec![
                Marker::ExcludeFromMonitor,
                Marker::NoHistory,
                Marker::ViewerIgnore,
                Marker::PortalSecret
            ]
        );

        // An empty file means plain text, and a later copy with no markers at all is plain too.
        write(&in_path, "plain again");
        write(&markers_path, "");
        wait_for_poll();
        assert!(dry.clipboard_change().expect("a copy").markers.is_empty());
        std::fs::remove_file(&markers_path).expect("the marker file goes away");
        write(&in_path, "plain once more");
        wait_for_poll();
        assert!(dry.clipboard_change().expect("a copy").markers.is_empty());

        // Rewriting the marker file alone is not a copy: only `in.txt` starts one.
        write(&markers_path, "kde_secret");
        wait_for_poll();
        assert!(
            dry.clipboard_change().is_none(),
            "markers without a new in.txt are not a change"
        );
    }

    #[tokio::test]
    async fn dry_worker_defers_publication_and_stale_mirrors_cannot_undo_apply_or_release() {
        let dir = temp_dir("dry-worker-publication");
        let dry = dry_with_clipboard(&dir);
        let worker = DryClipboardWorker::new(dry.clipboard.unwrap()).unwrap();
        write(&dir.join("in.txt"), "local copy");
        let (reply, read) = tokio::sync::oneshot::channel();
        worker
            .commands
            .send(DryClipboardCommand::Poll(reply))
            .await
            .unwrap();
        let local = read.await.unwrap();
        assert!(local.change.is_some());
        assert!(local.mirror);
        assert_eq!(std::fs::read_to_string(dir.join("out.txt")).unwrap(), "");

        for text in [Some("newer applied selection"), None] {
            let (reply, applied) = tokio::sync::oneshot::channel();
            worker
                .commands
                .send(DryClipboardCommand::Apply {
                    text: text.map(str::to_owned),
                    reply,
                })
                .await
                .unwrap();
            assert!(applied.await.unwrap().is_ok());
            worker
                .commands
                .send(DryClipboardCommand::Publish(local.revision))
                .await
                .unwrap();
            // A subsequent reply is a queue barrier, not a timing assumption.
            let (reply, settled) = tokio::sync::oneshot::channel();
            worker
                .commands
                .send(DryClipboardCommand::Poll(reply))
                .await
                .unwrap();
            assert!(settled.await.unwrap().change.is_none());
            assert_eq!(
                std::fs::read_to_string(dir.join("out.txt")).unwrap(),
                text.unwrap_or_default()
            );
        }
        drop(worker);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
