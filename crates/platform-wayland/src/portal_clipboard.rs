//! The Wayland clipboard through `org.freedesktop.portal.Clipboard`, version 1.
//!
//! ADR-008 names two Wayland routes: `ext-data-control-v1` «там, где композитор его
//! реализует (KWin)» ([`crate::data_control`]), and the portal, which is the **only** route
//! on Mutter. This module is the second one. It is a *fallback*: the backend selects
//! data-control whenever the compositor advertises it and never runs both at once, because a
//! selection has exactly one owner.
//!
//! # Text only — no images, ever
//!
//! The product invariant in `AGENTS.md` («Product invariants») allows PNG carriage on
//! Windows/X11/KDE data-control only. This route therefore:
//!
//! * never advertises an image capability — the backend announces `TEXT_CLIPBOARD` alone;
//! * refuses an image payload on the apply path **before** `SetSelection` offers any MIME
//!   type, so the selection is never advertised as carrying an image;
//! * never reads an announced image MIME, so an image selection starts no transfer at all.
//!
//! Image bytes are never reinterpreted as text: both paths refuse instead. The data-control
//! route keeps its image capability exactly as it was — this is a property of *this* route,
//! not a downgrade of that one.
//!
//! # What the portal actually promises (read from the specification, not assumed)
//!
//! From <https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Clipboard.html>:
//!
//! * the portal **does not create a session**; it extends one that `RemoteDesktop` or
//!   `InputCapture` already made, and `RequestClipboard` «must be made before the session
//!   starts»;
//! * whether access was granted is reported as `clipboard_enabled` in the session's `Start()`
//!   response — the real portal answer, and the only source this backend uses for
//!   `BackendInfo.has_portal_clipboard`;
//! * «For input capture sessions, clipboard access is only available while the session is
//!   active». A `RemoteDesktop` session carries no such restriction, which is why the stream
//!   here is attached to the **injection** session: it is started once and stays up for the
//!   whole run. [`crate::clipboard::SessionKind`] carries that difference in the type, and
//!   [`crate::clipboard::availability_for`] refuses an inactive capture session instead of
//!   pretending otherwise;
//! * every other method «may only be called if clipboard access was given after starting the
//!   session», so the stream is only ever driven once `clipboard_enabled` answered `true`.
//!
//! # Secrets (KVM-041)
//!
//! The portal's selection model is MIME-only: `SelectionOwnerChanged` carries `mime_types`
//! and `session_is_owner`, and nothing else. There is **no** concealed/transient hint in the
//! interface, so a portal reading cannot establish that the content is not a password.
//! Only explicit local opt-in permits reading unclassified text. A secret or unreadable
//! hint always blocks the payload, even with that permission.
//!
//! # Runtime
//!
//! One tokio task owns the D-Bus subscriptions and the session handle; the agent talks to it
//! over two channels and never blocks on it. Pipe transfers — which can stall indefinitely,
//! because a source may never answer and a peer may never read — run on `spawn_blocking`
//! with the same bounded reader and cancellable writer the data-control adapter uses.

use std::collections::HashMap;
use std::future::Future;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ashpd::desktop::clipboard::{
    Clipboard, IsClipboardSession, RequestClipboardOptions, SetSelectionOptions,
};
use ashpd::desktop::remote_desktop::RemoteDesktop;
use ashpd::desktop::Session;
use ashpd::zbus::{proxy::SignalStream, Message};
use ashpd::zvariant::{ObjectPath, Value};
use clipboard::{ClipboardContent, ContentKind};
use futures_util::stream::StreamExt;
use tokio::sync::{mpsc, oneshot, OnceCell};

use crate::clipboard::portal_markers;
use crate::data_control::{
    read_bounded, read_content, serve, Change, HINT_BYTES, HINT_TIMEOUT, TRANSFER_TIMEOUT,
};
use crate::selection::{
    offers_kde_hint, swallow_echo, text_only_mime_of, text_only_offer_mime, KDE_PASSWORD_HINT,
};

/// Request, subscription and transfer must address the same portal connection.
async fn clipboard_portal() -> Result<&'static Clipboard, ashpd::Error> {
    static PORTAL: OnceCell<Clipboard> = OnceCell::const_new();
    PORTAL.get_or_try_init(Clipboard::new).await
}

/// Asks the portal for clipboard access on `session`, **before** that session is started.
///
/// Never fails the caller: the portal route is a fallback, and a compositor without the
/// interface (or an older one) must still capture and inject exactly as before. The return
/// value records whether the request was accepted, for the log line only — the answer that
/// decides the capability is `clipboard_enabled` in the session's own `Start` response.
pub async fn request<T: IsClipboardSession>(session: &Session<T>) -> bool {
    let portal = match clipboard_portal().await {
        Ok(portal) => portal,
        Err(error) => {
            tracing::info!(%error, "no portal clipboard: this compositor has no Clipboard portal");
            return false;
        }
    };
    if portal.version() == 0 {
        tracing::info!("no portal clipboard: the Clipboard interface reports version 0");
        return false;
    }
    match portal
        .request(session, RequestClipboardOptions::default())
        .await
    {
        Ok(()) => true,
        Err(error) => {
            tracing::info!(%error, "no portal clipboard: RequestClipboard was refused");
            false
        }
    }
}

/// One thing the caller asked the stream to do.
enum Command {
    /// Own the selection with this content (`None`: give the selection up).
    Set {
        content: Option<ClipboardContent>,
        applied: oneshot::Sender<Result<(), String>>,
    },
}

/// Mutter may keep just one text MIME when the offering application exits,
/// discarding the password hint. Never read a possible restore of a refused
/// item, even if unclassified text is allowed. No secret bytes or hashes here.
#[derive(Default)]
enum Reoffer {
    #[default]
    None,
    Block,
    Compare(Vec<u8>),
}

enum Reading {
    Refused(Vec<clipboard::Marker>),
    Text(ClipboardContent, Vec<u8>),
}

/// At most one unread local selection. A policy change retires both queued
/// content and an asynchronous read issued before the change.
#[derive(Default)]
struct ReadGate {
    allow_unclassified: Option<bool>,
    generation: u64,
    change: Option<Result<Change, clipboard::ClipboardError>>,
    reoffer: Reoffer,
}

impl ReadGate {
    fn configure(&mut self, policy: Option<bool>) {
        if self.allow_unclassified != policy {
            self.generation = self.generation.wrapping_add(1);
            self.allow_unclassified = policy;
            self.change = None;
            if matches!(self.reoffer, Reoffer::Compare(_)) {
                self.reoffer = Reoffer::Block;
            }
        }
    }

    fn begin(&mut self, single_format: bool) -> Option<(u64, bool)> {
        if !single_format {
            // A new multi-format owner starts a new decision. Until its hint is checked,
            // including while sharing is off, a later bare text offer is not trustworthy.
            self.reoffer = Reoffer::Block;
        } else if matches!(self.reoffer, Reoffer::Block) {
            return None;
        }
        Some((self.generation, self.allow_unclassified?))
    }

    fn publish(
        &mut self,
        generation: u64,
        single_format: bool,
        reading: Result<Reading, clipboard::ClipboardError>,
    ) {
        if self.generation != generation || self.allow_unclassified.is_none() {
            return;
        }
        self.change = Some(match reading {
            Ok(Reading::Refused(markers)) => Ok(Change {
                content: ClipboardContent::Text(String::new()),
                markers,
            }),
            Ok(Reading::Text(content, digest)) => {
                if single_format {
                    if matches!(std::mem::take(&mut self.reoffer), Reoffer::Compare(previous) if previous == digest)
                    {
                        return;
                    }
                } else {
                    self.reoffer = Reoffer::Compare(digest);
                }
                Ok(Change {
                    content,
                    markers: Vec::new(),
                })
            }
            Err(error) => Err(error),
        });
    }
}

#[derive(Debug, PartialEq)]
enum Selection {
    Own,
    External(Vec<String>),
}

/// The portal specifies `as`; GNOME 46 also sends `(as)` inside the variant.
/// ashpd's typed stream silently drops the entire notification in that case.
/// Accept only those two shapes, preserving every MIME (including secret hints).
fn selection_changed(message: &Message, session: &str) -> Option<Selection> {
    let body = message.body();
    let (path, mut options): (ObjectPath<'_>, HashMap<&str, Value<'_>>) =
        body.deserialize().ok()?;
    if path.as_str() != session {
        return None;
    }
    match options.remove("session_is_owner") {
        Some(Value::Bool(true)) => return Some(Selection::Own),
        Some(Value::Bool(false)) | None => {}
        _ => return None,
    }
    let mimes = match options.remove("mime_types")? {
        Value::Array(array) => Vec::<String>::try_from(array).ok()?,
        Value::Structure(tuple) if tuple.fields().len() == 1 => {
            <(Vec<String>,)>::try_from(tuple).ok()?.0
        }
        _ => return None,
    };
    Some(Selection::External(mimes))
}

/// The portal clipboard on one `RemoteDesktop` session.
///
/// Dropping it stops the task; the selection then belongs to whoever the compositor hands it
/// to, exactly as when a data-control handle is dropped.
pub struct PortalClipboard {
    commands: mpsc::UnboundedSender<Command>,
    reads: Arc<Mutex<ReadGate>>,
    stopping: Arc<AtomicBool>,
    finished: bool,
}

impl PortalClipboard {
    /// Starts the stream on a session that already reported `clipboard_enabled`.
    ///
    /// `None` when the portal refused the subscription, or when the portal interface is
    /// absent: this node then has no portal clipboard and says so rather than announcing one
    /// it cannot honour (ADR-008).
    pub async fn attach(session: Arc<Session<RemoteDesktop>>, enabled: bool) -> Option<Self> {
        if !enabled {
            tracing::info!(
                "no portal clipboard: the session's Start response reported clipboard_enabled = false"
            );
            return None;
        }
        let portal = match clipboard_portal().await {
            Ok(portal) => portal,
            Err(error) => {
                tracing::info!(%error, "no portal clipboard: this compositor has no Clipboard portal");
                return None;
            }
        };
        // ashpd exposes the session object path through Serialize, as for shortcuts.
        let Ok(toml::Value::String(session_path)) = toml::Value::try_from(session.as_ref()) else {
            tracing::warn!("no portal clipboard: cannot identify the RemoteDesktop session");
            return None;
        };
        let owner_changed = match portal.receive_signal("SelectionOwnerChanged").await {
            Ok(stream) => stream,
            Err(error) => {
                tracing::info!(%error, "no portal clipboard: cannot subscribe to SelectionOwnerChanged");
                return None;
            }
        };
        let transfer = match portal.receive_signal("SelectionTransfer").await {
            Ok(stream) => stream,
            Err(error) => {
                tracing::info!(%error, "no portal clipboard: cannot subscribe to SelectionTransfer");
                return None;
            }
        };

        let (commands, command_rx) = mpsc::unbounded_channel();
        let reads = Arc::new(Mutex::new(ReadGate::default()));
        let stopping = Arc::new(AtomicBool::new(false));
        let stream = Stream0 {
            portal,
            session,
            commands: command_rx,
            reads: Arc::clone(&reads),
            applied: None,
            owned: None,
            generation: Arc::new(AtomicU64::new(0)),
            stopping: Arc::clone(&stopping),
        };
        tokio::spawn(stream.run(session_path, owner_changed, transfer));
        Some(Self {
            commands,
            reads,
            stopping,
            finished: false,
        })
    }

    /// No source reads until the core confirms its sharing policy.
    pub fn set_read_policy(&mut self, enabled: bool, allow_unclassified: bool) {
        self.reads
            .lock()
            .expect("portal read gate")
            .configure(enabled.then_some(allow_unclassified));
    }

    /// The next change the *user* made, if the portal informed us of one.
    ///
    /// Never waits: the agent polls this from its own tick, where the deadline and the
    /// core-silence watchdog live too.
    pub fn poll_change(&mut self) -> Result<Option<Change>, clipboard::ClipboardError> {
        if self.finished {
            return Ok(None);
        }
        if self.commands.is_closed() {
            self.finished = true;
            return Err(clipboard::ClipboardError::Invalid);
        }
        self.reads
            .lock()
            .expect("portal read gate")
            .change
            .take()
            .transpose()
    }

    /// Owns the selection, or gives it up with `None`.
    ///
    /// The confirmation is the portal's own answer to `SetSelection`; an unconfirmed request
    /// is an error the agent reports, never a silent success.
    pub fn begin_set_content(
        &self,
        content: Option<ClipboardContent>,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let (applied, confirmation) = oneshot::channel();
        let sent = self.commands.send(Command::Set { content, applied });
        async move {
            sent.map_err(|_| "the portal clipboard stream is gone".to_owned())?;
            match confirmation.await {
                Ok(result) => result,
                Err(_) => Err("the portal clipboard stream stopped before confirming".to_owned()),
            }
        }
    }
}

impl Drop for PortalClipboard {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.set_read_policy(false, false);
    }
}

/// The portal task owns both D-Bus subscriptions.
struct Stream0 {
    portal: &'static Clipboard,
    session: Arc<Session<RemoteDesktop>>,
    commands: mpsc::UnboundedReceiver<Command>,
    reads: Arc<Mutex<ReadGate>>,
    /// The payload this node applied, so its own selection is not reported back as a copy.
    applied: Option<Arc<ClipboardContent>>,
    /// The content this session currently offers, served on `SelectionTransfer`.
    owned: Option<Arc<ClipboardContent>>,
    generation: Arc<AtomicU64>,
    stopping: Arc<AtomicBool>,
}

impl Stream0 {
    async fn run(
        mut self,
        session_path: String,
        mut owner_changed: SignalStream<'static>,
        mut transfer: SignalStream<'static>,
    ) {
        loop {
            tokio::select! {
                biased;
                command = self.commands.recv() => {
                    let Some(command) = command else { return };
                    self.apply(command).await;
                }
                changed = owner_changed.next() => {
                    let Some(message) = changed else { return };
                    match selection_changed(&message, &session_path) {
                        Some(Selection::Own) => {
                            self.applied = None;
                            self.reads.lock().expect("portal read gate").reoffer = Reoffer::None;
                        }
                        Some(Selection::External(mimes)) => self.read_selection(&mimes).await,
                        None => {}
                    }
                }
                request = transfer.next() => {
                    let Some(request) = request else { return };
                    let body = request.body();
                    if let Ok((path, mime, serial)) = body.deserialize::<(ObjectPath<'_>, &str, u32)>() {
                        if path.as_str() == session_path {
                            self.serve_transfer(mime, serial).await;
                        }
                    }
                }
            }
        }
    }

    /// Takes the selection for `content`, or gives it up.
    ///
    /// **Text only.** The product invariant (`AGENTS.md`) allows PNG carriage on
    /// Windows/X11/KDE data-control only, so an image payload is refused here — before
    /// `SetSelection` advertises anything and before any MIME type is offered. The bytes are
    /// never reinterpreted as text; the refusal is what the agent reports.
    async fn apply(&mut self, command: Command) {
        let Command::Set { content, applied } = command;
        if applied.is_closed() {
            return;
        }
        // A payload this route may never carry is refused here rather than advertised, and the
        // offered MIME list is the text one by construction — it can never name an image type.
        let offered = match content.as_ref().map(text_only_offer_mime).transpose() {
            Ok(offered) => offered,
            Err(refusal) => {
                let _ = applied.send(Err(refusal.detail().to_owned()));
                return;
            }
        };
        self.generation.fetch_add(1, Ordering::SeqCst);
        let result = match content {
            Some(content) => {
                let offered = [offered.expect("a payload was offered only when it was accepted")];
                let answer = self
                    .portal
                    .set_selection(
                        &self.session,
                        SetSelectionOptions::default().set_mime_types(&offered),
                    )
                    .await;
                match answer {
                    Ok(()) => {
                        let content = Arc::new(content);
                        self.applied = Some(Arc::clone(&content));
                        self.owned = Some(content);
                        Ok(())
                    }
                    Err(error) => Err(format!("SetSelection was refused: {error}")),
                }
            }
            None => {
                // An empty MIME list gives the selection up.
                let answer = self
                    .portal
                    .set_selection(&self.session, SetSelectionOptions::default())
                    .await;
                match answer {
                    Ok(()) => {
                        self.applied = None;
                        self.owned = None;
                        Ok(())
                    }
                    Err(error) => Err(format!("SetSelection was refused: {error}")),
                }
            }
        };
        let _ = applied.send(result);
    }

    /// Reads the selection the portal announced.
    ///
    /// **Text only.** An announced image MIME is never read by this route: the product
    /// invariant (`AGENTS.md`) allows PNG carriage on Windows/X11/KDE data-control only, so a
    /// selection that offers nothing but an image starts no transfer at all, and its bytes are
    /// never reinterpreted as text. The data-control route keeps its image capability
    /// ([`crate::selection::content_mime_of`]).
    ///
    /// A marked reading is **not** read either: the payload never crosses the portal pipe, so a
    /// password the portal cannot identify stays on the source's side of it.
    async fn read_selection(&mut self, mimes: &[String]) {
        if crate::selection::has_file_list(mimes) {
            let mut gate = self.reads.lock().expect("portal read gate");
            if let Some((generation, _)) = gate.begin(false) {
                gate.publish(
                    generation,
                    false,
                    Err(clipboard::ClipboardError::Superseded),
                );
            }
            return;
        }
        let Some(mime) = text_only_mime_of(mimes) else {
            return;
        };
        let single_format = mimes.len() == 1;
        let Some((generation, allow)) = self
            .reads
            .lock()
            .expect("portal read gate")
            .begin(single_format)
        else {
            return;
        };
        let result = self
            .transfer_read(mime, offers_kde_hint(mimes), allow, generation)
            .await;
        if let Ok(Reading::Text(content, _)) = &result {
            if swallow_echo(&mut self.applied, content) {
                return;
            }
        }
        self.reads
            .lock()
            .expect("portal read gate")
            .publish(generation, single_format, result);
    }

    /// The hint first, then the payload — and no payload at all for a marked selection.
    ///
    /// The kind is not a parameter: this route reads [`ContentKind::Text`] and nothing else,
    /// so an image can never be read here even by a future caller.
    async fn transfer_read(
        &self,
        mime: &str,
        hint: bool,
        allow_unclassified: bool,
        generation: u64,
    ) -> Result<Reading, clipboard::ClipboardError> {
        let hint_value = if hint {
            match self
                .portal
                .selection_read(&self.session, KDE_PASSWORD_HINT)
                .await
            {
                Ok(fd) => {
                    let fd: OwnedFd = fd.into();
                    tokio::task::spawn_blocking(move || {
                        read_bounded(&fd, HINT_BYTES, HINT_TIMEOUT).ok()
                    })
                    .await
                    .ok()
                    .flatten()
                }
                Err(error) => {
                    tracing::debug!(%error, "the portal clipboard hint could not be read");
                    None
                }
            }
        } else {
            None
        };
        let markers = portal_markers(hint, hint_value.as_deref(), allow_unclassified);
        if !markers.is_empty() {
            // A marked selection is never read: the payload does not cross the portal pipe at
            // all, and the agent only learns that the copy was refused and why.
            return Ok(Reading::Refused(markers));
        }
        if self.reads.lock().expect("portal read gate").generation != generation {
            return Err(clipboard::ClipboardError::Superseded);
        }
        let read = self
            .portal
            .selection_read(&self.session, mime)
            .await
            .ok()
            .map(|fd| -> OwnedFd { fd.into() });
        // Unmarked by construction here, so the reader is given no markers to re-check.
        tokio::task::spawn_blocking(move || {
            let content = read_content(|| read, ContentKind::Text, &[], TRANSFER_TIMEOUT)?;
            let digest = clipboard::sha256(content.as_bytes());
            Ok(Reading::Text(content, digest))
        })
        .await
        .map_err(|_| clipboard::ClipboardError::Invalid)?
    }

    /// Answers one `SelectionTransfer` request.
    ///
    /// The portal requires `SelectionWriteDone` for every serial, including the ones this
    /// session refuses, so a refusal is answered rather than ignored.
    async fn serve_transfer(&mut self, mime_type: &str, serial: u32) {
        let served = match self.owned.clone() {
            Some(content) if content.kind().mime() == mime_type => self
                .portal
                .selection_write(&self.session, serial)
                .await
                .map(|fd| (content, fd))
                .map_err(|error| format!("SelectionWrite was refused: {error}")),
            _ => Err("this session does not offer that MIME type".to_owned()),
        };
        let success = match served {
            Ok((content, fd)) => {
                let fd: OwnedFd = fd.into();
                let stopping = Arc::clone(&self.stopping);
                let current = Arc::clone(&self.generation);
                let generation = self.generation.load(Ordering::SeqCst);
                let deadline = Instant::now() + TRANSFER_TIMEOUT;
                tokio::task::spawn_blocking(move || {
                    serve(
                        fd,
                        content.as_bytes(),
                        &stopping,
                        &current,
                        generation,
                        deadline,
                    )
                })
                .await
                .unwrap_or(false)
            }
            Err(detail) => {
                tracing::debug!(%detail, serial, "the portal clipboard transfer was refused");
                false
            }
        };
        if let Err(error) = self
            .portal
            .selection_write_done(&self.session, serial, success)
            .await
        {
            tracing::debug!(%error, serial, "SelectionWriteDone was refused");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner_signal(mimes: Value<'_>, own: Value<'_>) -> Message {
        let path = ObjectPath::try_from("/test/session").unwrap();
        let fields = HashMap::from([("mime_types", mimes), ("session_is_owner", own)]);
        Message::signal(
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Clipboard",
            "SelectionOwnerChanged",
        )
        .unwrap()
        .build(&(path, fields))
        .unwrap()
    }

    #[test]
    fn standard_and_gnome_clipboard_signals_preserve_text_and_secret_hints() {
        let offered = ["text/plain;charset=utf-8", KDE_PASSWORD_HINT];
        for value in [
            Value::from(offered.to_vec()),
            Value::from((offered.to_vec(),)),
        ] {
            let msg = owner_signal(value, Value::Bool(false));
            let Some(Selection::External(mimes)) = selection_changed(&msg, "/test/session") else {
                panic!("external copy was lost");
            };
            assert_eq!(text_only_mime_of(&mimes), Some(offered[0]));
            assert!(offers_kde_hint(&mimes));
            assert!(!portal_markers(offers_kde_hint(&mimes), Some(b"secret"), true).is_empty());
            assert_eq!(selection_changed(&msg, "/test/other"), None);
        }
    }

    #[test]
    fn own_and_malformed_portal_notifications_never_start_a_local_read() {
        let text = vec!["text/plain"];
        let own = owner_signal(Value::from((text.clone(),)), Value::Bool(true));
        assert_eq!(
            selection_changed(&own, "/test/session"),
            Some(Selection::Own)
        );
        for msg in [
            owner_signal(Value::from((text.clone(), false)), Value::Bool(false)),
            owner_signal(Value::from("text/plain"), Value::Bool(false)),
            owner_signal(Value::from(text), Value::U32(0)),
        ] {
            assert_eq!(selection_changed(&msg, "/test/session"), None);
        }
    }

    fn reading(text: &str) -> Result<Reading, clipboard::ClipboardError> {
        Ok(Reading::Text(
            ClipboardContent::Text(text.into()),
            clipboard::sha256(text.as_bytes()),
        ))
    }

    #[test]
    fn a_stripped_secret_hint_must_not_reopen_the_payload_after_owner_exit() {
        let mut gate = ReadGate::default();
        gate.configure(Some(true));
        let (generation, _) = gate.begin(false).unwrap();
        gate.publish(
            generation,
            false,
            Ok(Reading::Refused(vec![clipboard::Marker::KdeSecret])),
        );
        assert!(
            gate.begin(true).is_none(),
            "must not request the restored text"
        );
        let refused = gate.change.take().unwrap().unwrap();
        assert!(refused.content.is_empty());
        assert_eq!(refused.markers, [clipboard::Marker::KdeSecret]);
        gate.configure(None);
        gate.configure(Some(true));
        assert!(gate.begin(true).is_none(), "there is no new owner evidence");
        let (generation, _) = gate.begin(false).expect("a new app offers its own formats");
        gate.publish(generation, false, reading("next copy"));
        assert_eq!(
            gate.change.take().unwrap().unwrap().content.as_bytes(),
            b"next copy"
        );
    }

    #[test]
    fn restored_text_is_not_a_second_copy_but_a_new_selection_still_is() {
        let mut gate = ReadGate::default();
        gate.configure(Some(true));
        for (single, text, expect_copy) in [
            (false, "one", true),
            (true, "one", false),
            (false, "one", true),
            (true, "two", true),
            (true, "two", true),
        ] {
            let (generation, _) = gate.begin(single).unwrap();
            gate.publish(generation, single, reading(text));
            assert_eq!(gate.change.take().is_some(), expect_copy);
        }
    }

    #[test]
    fn disabling_and_reenabling_drops_pending_and_inflight_portal_copies() {
        let mut reads = ReadGate::default();
        assert_eq!(reads.allow_unclassified, None);
        reads.configure(Some(true));
        let old = reads.generation;
        reads.publish(old, false, reading("sample"));
        assert!(reads.change.is_some());
        reads.configure(None);
        assert!(reads.change.is_none());
        reads.configure(Some(false));
        reads.publish(old, false, reading("sample"));
        assert!(reads.change.is_none());
        reads.publish(reads.generation, false, reading("sample"));
        assert!(reads.change.is_some());
    }
}
