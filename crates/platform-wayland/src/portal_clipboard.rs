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
//! [`crate::clipboard::portal_markers`] therefore marks such a reading
//! [`clipboard::Marker::PortalSecret`] unless the selection carries the one documented hint
//! (`x-kde-passwordManagerHint`), which is classified by its value exactly as the
//! data-control and X11 adapters classify it.
//!
//! **A marked reading is never read.** The payload is not transferred at all — not even
//! inside this process — and only the marker-carrying invalidation is reported, so a
//! password that the portal cannot identify never reaches the agent, let alone the wire.
//!
//! # Runtime
//!
//! One tokio task owns the D-Bus subscriptions and the session handle; the agent talks to it
//! over two channels and never blocks on it. Pipe transfers — which can stall indefinitely,
//! because a source may never answer and a peer may never read — run on `spawn_blocking`
//! with the same bounded reader and cancellable writer the data-control adapter uses.

use std::future::Future;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use ashpd::desktop::clipboard::{
    Clipboard, IsClipboardSession, RequestClipboardOptions, SelectionOwnerChanged,
    SetSelectionOptions,
};
use ashpd::desktop::remote_desktop::RemoteDesktop;
use ashpd::desktop::Session;
use clipboard::{ClipboardContent, ContentKind};
use futures_util::stream::StreamExt;
use futures_util::Stream;
use tokio::sync::{mpsc, oneshot, OnceCell};

use crate::clipboard::portal_markers;
use crate::data_control::{
    read_bounded, read_content, serve, Change, HINT_BYTES, HINT_TIMEOUT, TRANSFER_TIMEOUT,
};
use crate::selection::{
    offers_kde_hint, swallow_echo, text_only_mime_of, text_only_offer_mime, KDE_PASSWORD_HINT,
};

/// The one `Clipboard` proxy of this process.
///
/// ashpd 0.13's `receive_selection_owner_changed` / `receive_selection_transfer` return
/// `impl Stream` *without* a `use<>` capturing bound, so the stream type borrows the portal
/// value it was created from; the stream outlives the call that made it, so the portal it
/// borrows has to outlive it too. A portal proxy is a stateless handle to the D-Bus interface
/// (all state lives in the session object), so one process-wide instance is enough — the same
/// arrangement `crate::capture` uses for `InputCapture`.
fn shared_portal() -> &'static OnceCell<Clipboard> {
    static PORTAL: OnceCell<Clipboard> = OnceCell::const_new();
    &PORTAL
}

async fn clipboard_portal() -> Result<&'static Clipboard, ashpd::Error> {
    shared_portal().get_or_try_init(Clipboard::new).await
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

type OwnerStream =
    Pin<Box<dyn Stream<Item = (Session<RemoteDesktop>, SelectionOwnerChanged)> + Send>>;
type TransferStream = Pin<Box<dyn Stream<Item = (Session<RemoteDesktop>, String, u32)> + Send>>;

/// The portal clipboard on one `RemoteDesktop` session.
///
/// Dropping it stops the task; the selection then belongs to whoever the compositor hands it
/// to, exactly as when a data-control handle is dropped.
pub struct PortalClipboard {
    commands: mpsc::UnboundedSender<Command>,
    changes: mpsc::UnboundedReceiver<Result<Change, clipboard::ClipboardError>>,
    /// The portal's own answer: `clipboard_enabled` from the session's `Start` response.
    enabled: bool,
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
        // The signals are subscribed before the task starts driving the session, so no
        // SelectionOwnerChanged emitted in between is missed. The streams borrow the
        // process-wide proxy, which outlives the task.
        let owner_changed = match portal
            .receive_selection_owner_changed::<RemoteDesktop>()
            .await
        {
            Ok(stream) => Box::pin(stream) as OwnerStream,
            Err(error) => {
                tracing::info!(%error, "no portal clipboard: cannot subscribe to SelectionOwnerChanged");
                return None;
            }
        };
        let transfer = match portal.receive_selection_transfer::<RemoteDesktop>().await {
            Ok(stream) => Box::pin(stream) as TransferStream,
            Err(error) => {
                tracing::info!(%error, "no portal clipboard: cannot subscribe to SelectionTransfer");
                return None;
            }
        };

        let (commands, command_rx) = mpsc::unbounded_channel();
        let (change_tx, changes) = mpsc::unbounded_channel();
        let stream = Stream0 {
            portal,
            session,
            commands: command_rx,
            changes: change_tx,
            applied: None,
            owned: None,
            generation: Arc::new(AtomicU64::new(0)),
            stopping: Arc::new(AtomicBool::new(false)),
        };
        tokio::spawn(stream.run(owner_changed, transfer));
        Some(Self {
            commands,
            changes,
            enabled,
            finished: false,
        })
    }

    /// The portal's own `clipboard_enabled` answer for this session.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The next change the *user* made, if the portal informed us of one.
    ///
    /// Never waits: the agent polls this from its own tick, where the deadline and the
    /// core-silence watchdog live too.
    pub fn poll_change(&mut self) -> Result<Option<Change>, clipboard::ClipboardError> {
        if self.finished {
            return Ok(None);
        }
        match self.changes.try_recv() {
            Ok(change) => change.map(Some),
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => {
                self.finished = true;
                Err(clipboard::ClipboardError::Invalid)
            }
        }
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

/// What the task owns; nothing here is shared with the agent's loop.
struct Stream0 {
    portal: &'static Clipboard,
    session: Arc<Session<RemoteDesktop>>,
    commands: mpsc::UnboundedReceiver<Command>,
    changes: mpsc::UnboundedSender<Result<Change, clipboard::ClipboardError>>,
    /// The payload this node applied, so its own selection is not reported back as a copy.
    applied: Option<Arc<ClipboardContent>>,
    /// The content this session currently offers, served on `SelectionTransfer`.
    owned: Option<Arc<ClipboardContent>>,
    generation: Arc<AtomicU64>,
    stopping: Arc<AtomicBool>,
}

impl Stream0 {
    async fn run(mut self, owner_changed: OwnerStream, transfer: TransferStream) {
        let mut owner_changed = owner_changed;
        let mut transfer = transfer;
        loop {
            tokio::select! {
                biased;
                command = self.commands.recv() => {
                    let Some(command) = command else { return };
                    self.apply(command).await;
                }
                changed = owner_changed.next() => {
                    let Some((_, changed)) = changed else { return };
                    self.read_selection(changed).await;
                }
                request = transfer.next() => {
                    let Some((_, mime_type, serial)) = request else { return };
                    self.serve_transfer(&mime_type, serial).await;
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
    async fn read_selection(&mut self, changed: SelectionOwnerChanged) {
        let mimes: Vec<String> = changed.mime_types().to_vec();
        let Some(mime) = text_only_mime_of(&mimes).map(str::to_owned) else {
            return;
        };
        let hint = offers_kde_hint(&mimes);
        let generation = self.generation.load(Ordering::SeqCst);
        let result = self.transfer_read(&mime, hint).await;
        if generation != self.generation.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(change) = &result {
            if change.markers.is_empty() && swallow_echo(&mut self.applied, &change.content) {
                return;
            }
        }
        let _ = self.changes.send(result);
    }

    /// The hint first, then the payload — and no payload at all for a marked selection.
    ///
    /// The kind is not a parameter: this route reads [`ContentKind::Text`] and nothing else,
    /// so an image can never be read here even by a future caller.
    async fn transfer_read(
        &self,
        mime: &str,
        hint: bool,
    ) -> Result<Change, clipboard::ClipboardError> {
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
        // The portal gives no concealed/transient vocabulary, so a reading that carries no
        // hint is marked conservatively; see `crate::clipboard::portal_markers`.
        let markers = portal_markers(hint, hint_value.as_deref());
        if !markers.is_empty() {
            // A marked selection is never read: the payload does not cross the portal pipe at
            // all, and the agent only learns that the copy was refused and why.
            return Ok(Change {
                content: ClipboardContent::Text(String::new()),
                markers,
            });
        }
        let read = self
            .portal
            .selection_read(&self.session, mime)
            .await
            .ok()
            .map(|fd| -> OwnedFd { fd.into() });
        // Unmarked by construction here, so the reader is given no markers to re-check.
        let content = tokio::task::spawn_blocking(move || {
            read_content(|| read, ContentKind::Text, &[], TRANSFER_TIMEOUT)
        })
        .await
        .map_err(|_| clipboard::ClipboardError::Invalid)??;
        Ok(Change {
            content,
            markers: Vec::new(),
        })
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
                let bytes = content.as_bytes().to_vec();
                let stopping = Arc::clone(&self.stopping);
                let current = Arc::clone(&self.generation);
                let generation = self.generation.load(Ordering::SeqCst);
                let deadline = Instant::now() + TRANSFER_TIMEOUT;
                tokio::task::spawn_blocking(move || {
                    serve(fd, &bytes, &stopping, &current, generation, deadline)
                })
                .await
                .is_ok()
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
