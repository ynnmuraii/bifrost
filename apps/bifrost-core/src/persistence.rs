//! One serialized blocking writer for the stores that share `config.toml`.
//!
//! The stores take the cross-process [`config::FileLock`]; doing that on the session executor
//! stalls every action the loop owns. The session publishes its **latest intended state** into
//! one bounded slot and a worker thread applies it, dropping the mutex before any file work.
//!
//! Failure state is explicit per category (`ownership_error`, `applied_layout_error`,
//! `pending_error`) and survives until the current or superseding intent in that category is
//! successfully persisted, so a flush or shutdown that arrives *after* a failed write reports
//! that failure instead of the empty current batch. Notification ([`Persistence::take_error`]) is a
//! separate field: taking it never erases the durability state. Layout errors are always drained
//! from the store, even when the ownership write failed, so one category cannot hide the other.
//!
//! Publishing an unchanged value does not wake the worker; the same pair is retried after a
//! failure because the error is part of the comparison. A dead worker is recorded and reported,
//! never hidden behind a stuck "woken" flag.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use crate::layout::{Layout, Pair};
use crate::layout_store::LayoutStore;
use crate::ownership_store::{OwnershipSnapshot, OwnershipStore};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CompletionError {
    Superseded,
    Io(String),
}

pub(crate) type Completion = Result<(), CompletionError>;

#[derive(Clone, PartialEq, Eq)]
enum PendingAction {
    Write(Pair, String),
    Clear,
    ClearApplied(Pair, Pair),
}

struct PendingIntent {
    action: PendingAction,
    completion: tokio::sync::oneshot::Sender<Completion>,
}

#[derive(Default)]
struct Intent {
    ownership: Option<OwnershipSnapshot>,
    layout: Option<Box<(Pair, Pair, config::TopologyConfig)>>,
    layout_inflight: Option<(Pair, Pair)>,
    durable_layout: Option<(Pair, Pair)>,
    queued_layout_waiter: Option<tokio::sync::oneshot::Sender<Completion>>,
    inflight_layout_waiter: Option<tokio::sync::oneshot::Sender<Completion>>,
    #[cfg(test)]
    layout_started: Option<mpsc::Sender<(Pair, Pair)>>,
    pending: Option<PendingIntent>,
    /// What was last accepted for comparison, so unchanged publishes cost nothing. Retained on
    /// failure so the same pair can be retried.
    submitted_ownership: OwnershipSnapshot,
    submitted_layout: Option<(Pair, Pair)>,
    ownership_error: Option<String>,
    applied_layout_error: Option<String>,
    failed_layout: Option<(Pair, Pair)>,
    pending_error: Option<String>,
    /// Unread notification for the session; independent of the durability state above.
    notice: Option<String>,
    /// Answer waiters after the current intent; they receive the combined failure state.
    flushes: Vec<mpsc::Sender<Result<(), String>>>,
    stop: bool,
    /// Set when the worker channel is gone or the thread panicked.
    worker_gone: Option<String>,
    /// The sidecar still needs a human (kept in sync by the worker).
    pending_unresolved: bool,
}

/// Applies one ownership value to the intent slot; returns whether the worker must wake.
///
/// A hand-off can raise the floor before a new owner is adopted. Neither observation
/// should discard the other, even if the worker has not picked up the previous write.
fn merge_ownership(state: &mut Intent, update: OwnershipSnapshot) -> bool {
    let next = state.submitted_ownership.merge(update);
    if next == state.submitted_ownership && state.ownership_error.is_none() {
        return false;
    }
    state.submitted_ownership = next;
    state.ownership = Some(next);
    true
}

/// The handle the session owns.
pub(crate) struct Persistence {
    intent: Arc<Mutex<Intent>>,
    wake: mpsc::SyncSender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn combined(intent: &Intent) -> Option<String> {
    intent
        .ownership_error
        .clone()
        .or_else(|| intent.applied_layout_error.clone())
        .or_else(|| intent.pending_error.clone())
        .or_else(|| intent.worker_gone.clone())
}

impl Persistence {
    /// Moves both stores onto the worker thread. `pending_unresolved` seeds the sidecar flag.
    pub fn start(
        mut ownership: OwnershipStore,
        mut layout: LayoutStore,
        pending_unresolved: bool,
    ) -> Self {
        let restored = layout.restored();
        let intent = Arc::new(Mutex::new(Intent {
            durable_layout: Some((restored.applied(), restored.max_seen())),
            submitted_ownership: ownership.saved(),
            pending_unresolved,
            ..Intent::default()
        }));
        // Capacity one: `try_send` never blocks the session.
        let (wake, woken) = mpsc::sync_channel::<()>(1);
        let worker_intent = Arc::clone(&intent);
        let thread = std::thread::Builder::new()
            .name("bifrost-persistence".to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    while woken.recv().is_ok() {
                        let (
                            ownership_intent,
                            layout_intent,
                            layout_waiter,
                            pending,
                            pending_durable,
                            pending_failure,
                            flushes,
                            stop,
                        ) = {
                            let mut state = worker_intent.lock().expect("the intent slot");
                            let layout = state.layout.take();
                            state.layout_inflight = layout.as_ref().map(|value| (value.0, value.1));
                            #[cfg(test)]
                            if let (Some(key), Some(sender)) =
                                (state.layout_inflight, &state.layout_started)
                            {
                                let _ = sender.send(key);
                            }
                            let pending_durable = state.pending.as_ref().is_some_and(|intent| {
                            matches!(&intent.action, PendingAction::ClearApplied(applied, max_seen)
                                if state.durable_layout == Some((*applied, *max_seen)))
                        });
                            let pending_failure =
                                state
                                    .pending
                                    .as_ref()
                                    .and_then(|intent| match &intent.action {
                                        PendingAction::ClearApplied(applied, max_seen)
                                            if state.failed_layout
                                                == Some((*applied, *max_seen)) =>
                                        {
                                            state.applied_layout_error.clone()
                                        }
                                        _ => None,
                                    });
                            (
                                state.ownership.take(),
                                layout,
                                state.queued_layout_waiter.take(),
                                state.pending.take(),
                                pending_durable,
                                pending_failure,
                                std::mem::take(&mut state.flushes),
                                state.stop,
                            )
                        };
                        if let Some(key) = ownership_intent {
                            let outcome = ownership.persist(key);
                            let mut state = worker_intent.lock().expect("the intent slot");
                            match outcome {
                                Ok(()) => state.ownership_error = None,
                                Err(problem) => {
                                    let problem = problem.to_string();
                                    state.ownership_error = Some(problem.clone());
                                    state.notice = Some(problem);
                                }
                            }
                        }
                        let mut completed_layout = None;
                        if let Some(layout_intent) = layout_intent {
                            let (applied, max_seen, document) = *layout_intent;
                            layout.observe(&Layout::restore(applied, max_seen), &document);
                            let problem = layout.take_error();
                            completed_layout = Some(((applied, max_seen), problem.clone()));
                            let mut state = worker_intent.lock().expect("the intent slot");
                            if let Some(problem) = &problem {
                                state.applied_layout_error = Some(problem.clone());
                                state.failed_layout = Some((applied, max_seen));
                                state.notice = Some(problem.clone());
                            } else {
                                state.applied_layout_error = None;
                                state.failed_layout = None;
                                state.durable_layout = Some((applied, max_seen));
                            }
                            state.layout_inflight = None;
                            let result =
                                problem.map_or(Ok(()), |problem| Err(CompletionError::Io(problem)));
                            if let Some(waiter) = layout_waiter {
                                let _ = waiter.send(result.clone());
                            }
                            if let Some(waiter) = state.inflight_layout_waiter.take() {
                                let _ = waiter.send(result);
                            }
                            state.pending_unresolved = layout.pending_needs_manual_resolution();
                        }
                        let pending_outcome: Option<Option<String>> = pending.and_then(|intent| {
                            let blocked = if let PendingAction::ClearApplied(applied, max_seen) =
                                &intent.action
                            {
                                if pending_durable {
                                    None
                                } else {
                                    match &completed_layout {
                                        Some((key, None)) if *key == (*applied, *max_seen) => None,
                                        Some((key, Some(problem)))
                                            if *key == (*applied, *max_seen) =>
                                        {
                                            Some(CompletionError::Io(problem.clone()))
                                        }
                                        _ => Some(pending_failure.map_or(
                                            CompletionError::Superseded,
                                            CompletionError::Io,
                                        )),
                                    }
                                }
                            } else {
                                None
                            };
                            if let Some(problem) = blocked {
                                let _ = intent.completion.send(Err(problem));
                                return None;
                            }
                            match intent.action {
                                PendingAction::Write(base, document) => {
                                    layout.write_pending(base, &document)
                                }
                                PendingAction::Clear | PendingAction::ClearApplied(_, _) => {
                                    layout.clear_pending()
                                }
                            }
                            let problem = layout.take_error();
                            let _ = intent.completion.send(
                                problem
                                    .clone()
                                    .map_or(Ok(()), |problem| Err(CompletionError::Io(problem))),
                            );
                            Some(problem)
                        });
                        // A property of the store, not of the last action: a manual resolution must
                        // clear the flag even when the retry is a layout write, and a successful
                        // sidecar retry clears only the sidecar failure.
                        let unresolved_now = layout.pending_needs_manual_resolution();
                        {
                            let mut state = worker_intent.lock().expect("the intent slot");
                            state.pending_unresolved = unresolved_now;
                            match pending_outcome {
                                Some(Some(problem)) => {
                                    state.pending_error = Some(problem.clone());
                                    state.notice = Some(problem);
                                }
                                Some(None) => state.pending_error = None,
                                None => {}
                            }
                            let outcome = combined(&state).map_or(Ok(()), Err);
                            for flush in flushes {
                                let _ = flush.send(outcome.clone());
                            }
                            if stop {
                                break;
                            }
                        }
                    }
                }));
                if result.is_err() {
                    let mut state = worker_intent
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let problem = "the persistence worker panicked".to_owned();
                    state.worker_gone = Some(problem.clone());
                    state.notice = Some(problem.clone());
                    if let Some(pending) = state.pending.take() {
                        let _ = pending
                            .completion
                            .send(Err(CompletionError::Io(problem.clone())));
                    }
                    if let Some(waiter) = state.queued_layout_waiter.take() {
                        let _ = waiter.send(Err(CompletionError::Io(problem.clone())));
                    }
                    if let Some(waiter) = state.inflight_layout_waiter.take() {
                        let _ = waiter.send(Err(CompletionError::Io(problem.clone())));
                    }
                    for flush in state.flushes.drain(..) {
                        let _ = flush.send(Err(problem.clone()));
                    }
                    worker_intent.clear_poison();
                }
            })
            .expect("a persistence worker thread");
        Self {
            intent,
            wake,
            thread: Some(thread),
        }
    }

    /// Announces the slot without blocking. A dead worker becomes a recorded error.
    fn signal(&self) {
        if self
            .intent
            .lock()
            .expect("the intent slot")
            .worker_gone
            .is_some()
        {
            return;
        }
        match self.wake.try_send(()) {
            Ok(()) => {}
            // A pending wake will observe the same intent.
            Err(mpsc::TrySendError::Full(())) => {}
            Err(mpsc::TrySendError::Disconnected(())) => {
                let mut state = self.intent.lock().expect("the intent slot");
                let problem = "the persistence worker is gone".to_owned();
                state.worker_gone = Some(problem.clone());
                state.notice = Some(problem.clone());
                if let Some(pending) = state.pending.take() {
                    let _ = pending
                        .completion
                        .send(Err(CompletionError::Io(problem.clone())));
                }
                if let Some(waiter) = state.queued_layout_waiter.take() {
                    let _ = waiter.send(Err(CompletionError::Io(problem.clone())));
                }
                if let Some(waiter) = state.inflight_layout_waiter.take() {
                    let _ = waiter.send(Err(CompletionError::Io(problem.clone())));
                }
                for flush in state.flushes.drain(..) {
                    let _ = flush.send(Err(problem.clone()));
                }
            }
        }
    }

    /// The pair and floor the router just decided — only the values the store writes.
    pub fn observe_ownership(&self, ownership: &focus_router::Ownership) {
        let key = OwnershipSnapshot::from_router(ownership);
        let mut state = self.intent.lock().expect("the intent slot");
        if !merge_ownership(&mut state, key) {
            return;
        }
        drop(state);
        self.signal();
    }

    #[cfg(test)]
    pub(crate) fn watch_layout_start(&self) -> mpsc::Receiver<(Pair, Pair)> {
        let (sender, receiver) = mpsc::channel();
        self.intent.lock().expect("the intent slot").layout_started = Some(sender);
        receiver
    }

    /// The layout pair and the document it applies, when the pair changed or a retry is due.
    pub fn observe_layout(&self, layout: &Layout, topology: &config::TopologyConfig) {
        let key = (layout.applied(), layout.max_seen());
        let mut state = self.intent.lock().expect("the intent slot");
        if state.submitted_layout == Some(key) && state.applied_layout_error.is_none() {
            return;
        }
        state.submitted_layout = Some(key);
        if let Some(waiter) = state.queued_layout_waiter.take() {
            let _ = waiter.send(Err(CompletionError::Superseded));
        }
        state.layout = Some(Box::new((key.0, key.1, topology.clone())));
        drop(state);
        self.signal();
    }

    /// Acknowledges this exact applied pair only after its own queued write has completed.
    pub fn wait_layout(&self, layout: &Layout) -> tokio::sync::oneshot::Receiver<Completion> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let key = (layout.applied(), layout.max_seen());
        let mut state = self.intent.lock().expect("the intent slot");
        if let Some(problem) = state.worker_gone.clone() {
            let _ = sender.send(Err(CompletionError::Io(problem)));
        } else if state.durable_layout == Some(key)
            && (state.submitted_layout.is_none() || state.submitted_layout == Some(key))
            && state.applied_layout_error.is_none()
        {
            let _ = sender.send(Ok(()));
        } else if state.submitted_layout != Some(key) {
            let _ = sender.send(Err(CompletionError::Superseded));
        } else if state
            .layout
            .as_ref()
            .is_some_and(|value| (value.0, value.1) == key)
            && state.queued_layout_waiter.is_none()
        {
            state.queued_layout_waiter = Some(sender);
        } else if state.layout_inflight == Some(key) && state.inflight_layout_waiter.is_none() {
            state.inflight_layout_waiter = Some(sender);
        } else if state.layout.is_none() && state.layout_inflight != Some(key) {
            let result = match (&state.applied_layout_error, state.failed_layout) {
                (Some(problem), Some(failed)) if failed == key => {
                    Err(CompletionError::Io(problem.clone()))
                }
                _ => Err(CompletionError::Superseded),
            };
            let _ = sender.send(result);
        } else {
            let _ = sender.send(Err(CompletionError::Superseded));
        }
        receiver
    }

    /// A detached reply can verify that no newer layout has replaced its publication.
    pub fn layout_is_current(&self, layout: &Layout) -> impl Fn() -> bool + Send + 'static {
        let intent = Arc::clone(&self.intent);
        let key = (layout.applied(), layout.max_seen());
        move || {
            let state = intent.lock().expect("the intent slot");
            (state.submitted_layout.is_none() || state.submitted_layout == Some(key))
                && state.durable_layout == Some(key)
        }
    }
    /// The last applied pair that survived a write, never its possibly higher floor.
    pub(crate) fn durable_layout(&self) -> Pair {
        self.intent
            .lock()
            .expect("the intent slot")
            .durable_layout
            .map_or(Pair::NONE, |(applied, _)| applied)
    }

    /// The latest intent for this GUI document has finished, with success or failure.
    pub fn layout_write_finished(&self, applied: Pair) -> bool {
        let state = self.intent.lock().expect("the intent slot");
        state.submitted_layout.is_some_and(|key| {
            key.0 == applied
                && (state.durable_layout == Some(key)
                    || state.failed_layout == Some(key)
                    || state.worker_gone.is_some())
        })
    }

    /// A write failure belonging to the current layout intent remains visible until recovery.
    pub fn layout_write_failed(&self, applied: Pair) -> bool {
        let state = self.intent.lock().expect("the intent slot");
        let durable = state.submitted_layout == state.durable_layout
            && state.durable_layout.is_some_and(|key| key.0 == applied);
        !durable
            && (state.worker_gone.is_some()
                || state
                    .submitted_layout
                    .is_some_and(|key| key.0 == applied && state.failed_layout == Some(key)))
    }

    fn pending_action(&self, action: PendingAction) -> tokio::sync::oneshot::Receiver<Completion> {
        let (completion, receiver) = tokio::sync::oneshot::channel();
        let mut state = self.intent.lock().expect("the intent slot");
        if let Some(problem) = state.worker_gone.clone() {
            let _ = completion.send(Err(CompletionError::Io(problem)));
            return receiver;
        }
        if let Some(previous) = state.pending.replace(PendingIntent { action, completion }) {
            let _ = previous.completion.send(Err(CompletionError::Superseded));
        }
        drop(state);
        self.signal();
        receiver
    }

    /// The pending edit, with the base it was written against.
    pub fn write_pending(
        &self,
        base: Pair,
        layout_toml: &str,
    ) -> tokio::sync::oneshot::Receiver<Completion> {
        self.pending_action(PendingAction::Write(base, layout_toml.to_owned()))
    }

    /// The pending slot cleared (applied, discarded or replaced).
    pub fn clear_pending(&self) -> tokio::sync::oneshot::Receiver<Completion> {
        self.pending_action(PendingAction::Clear)
    }

    /// Clear an applied edit only after its replacement layout is durable.
    pub fn clear_applied_pending(
        &self,
        layout: &Layout,
    ) -> tokio::sync::oneshot::Receiver<Completion> {
        self.pending_action(PendingAction::ClearApplied(
            layout.applied(),
            layout.max_seen(),
        ))
    }

    /// The unread notification, if any. Never touches the durability state.
    pub fn take_error(&self) -> Option<String> {
        self.intent.lock().expect("the intent slot").notice.take()
    }

    /// Whether `layout.pending.toml` still needs a manual decision.
    pub fn pending_unresolved(&self) -> bool {
        self.intent
            .lock()
            .expect("the intent slot")
            .pending_unresolved
    }

    /// Applies everything published so far and reports the accumulated real failure, if any.
    ///
    /// The wait is not given an invented deadline: the worker may be inside a disk write, and an
    /// honest answer requires waiting for it.
    pub fn flush(&self) -> Result<(), String> {
        let (acknowledge, applied) = mpsc::channel();
        {
            let mut state = self.intent.lock().expect("the intent slot");
            if let Some(problem) = state.worker_gone.clone() {
                return Err(problem);
            }
            state.flushes.push(acknowledge);
        }
        self.signal();
        // `signal` records a disconnected worker; no ack can arrive then, and pretending to
        // wait would hang the session in its own shutdown.
        if let Some(problem) = self
            .intent
            .lock()
            .expect("the intent slot")
            .worker_gone
            .clone()
        {
            return Err(problem);
        }
        match applied.recv() {
            Ok(result) => result,
            Err(_) => Err(self
                .intent
                .lock()
                .expect("the intent slot")
                .worker_gone
                .clone()
                .unwrap_or_else(|| "the persistence worker stopped without answering".to_owned())),
        }
    }

    /// Drains the current intent, joins the worker, and returns the accumulated failure.
    pub fn shutdown(&mut self) -> Result<(), String> {
        let result = self.flush();
        {
            let mut state = self.intent.lock().expect("the intent slot");
            state.stop = true;
        }
        self.signal();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                return Err("the persistence worker panicked".to_owned());
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    fn temp_dir(label: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let dir = std::env::temp_dir().join(format!(
            "bifrost-persistence-{}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temp directory");
        dir
    }

    fn config_at(path: &std::path::Path) {
        let mut config = config::Config::default();
        config.network.listen_address = "127.0.0.1".to_owned();
        config.save(path).expect("a writable config");
    }

    fn node() -> geometry::NodeId {
        geometry::NodeId::new([7u8; 32])
    }

    fn wait_for_notice(persistence: &Persistence) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(problem) = persistence.take_error() {
                return Some(problem);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// A failure recorded before a flush is registered must still be reported by that flush.
    #[test]
    fn a_failure_before_the_barrier_is_reported() {
        let dir = temp_dir("before-barrier");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "not a directory").expect("the blocker");
        let path = blocker.join("config.toml");
        let config = config::Config::default();
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path, &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);

        let state = Layout::restore(Pair::new(3, node()), Pair::NONE);
        persistence.observe_layout(&state, &config.topology);
        let notice = wait_for_notice(&persistence).expect("the write really failed");
        assert!(!notice.is_empty());
        // The barrier was registered after the failure: it must not answer Ok.
        assert!(persistence.flush().is_err(), "flush hid an earlier failure");
        assert!(persistence.shutdown().is_err(), "shutdown hid it too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same pair is retried after a failure, and a successful retry clears the state.
    #[test]
    fn the_same_pair_retries_after_a_failure() {
        let dir = temp_dir("retry");
        let path = dir.join("config.toml");
        std::fs::create_dir_all(&path).expect("a directory where the file belongs");
        let config = config::Config::default();
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path.clone(), &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);
        let state = Layout::restore(Pair::new(3, node()), Pair::NONE);

        persistence.observe_layout(&state, &config.topology);
        assert!(
            persistence.flush().is_err(),
            "a directory is not a config file"
        );

        std::fs::remove_dir_all(&path).expect("clear the obstacle");
        config_at(&path);
        // Same pair as the failed publish: the cache must not suppress the retry.
        persistence.observe_layout(&state, &config.topology);
        persistence.flush().expect("the retry succeeds");
        persistence.shutdown().expect("clean shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One category's failure must not hide the other's, and layout errors are drained even
    /// when the ownership write succeeded.
    #[test]
    fn ownership_and_layout_errors_do_not_clobber_each_other() {
        let dir = temp_dir("categories");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).expect("the config");
        let ownership = OwnershipStore::new(path.clone(), &config);
        let mut layout = LayoutStore::new(path.clone(), &config, node());
        let pending = path
            .parent()
            .unwrap()
            .join(config::paths::LAYOUT_PENDING_FILE);
        std::fs::write(&pending, "links = []").expect("a legacy sidecar");
        let mut layout_state = layout.restored();
        assert_eq!(
            layout.restore_pending(&mut layout_state),
            crate::layout_store::PendingRestore::Legacy
        );
        let mut persistence = Persistence::start(ownership, layout, true);

        let failed = persistence.write_pending(Pair::new(4, node()), "links = []");
        assert!(failed.blocking_recv().expect("worker answered").is_err());
        assert!(
            persistence.flush().is_err(),
            "the unresolved sidecar must be reported"
        );
        assert!(
            persistence.flush().is_err(),
            "an empty barrier hid the sidecar failure"
        );
        assert!(persistence.pending_unresolved());

        // A successful applied-layout write in between must not clear the sidecar failure.
        persistence.observe_layout(
            &Layout::restore(Pair::new(2, node()), Pair::NONE),
            &config.topology,
        );
        assert!(
            persistence.flush().is_err(),
            "a successful layout write cleared the sidecar failure"
        );

        std::fs::remove_file(&pending).expect("manual resolution");
        let saved = persistence.write_pending(Pair::new(4, node()), "links = []");
        saved
            .blocking_recv()
            .expect("worker answered")
            .expect("sidecar saved");
        assert!(pending.exists(), "completion must follow publication");
        persistence
            .flush()
            .expect("after resolution the sidecar write works");
        assert!(!persistence.pending_unresolved());
        persistence.shutdown().expect("clean shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn applied_edit_is_not_cleared_when_its_layout_write_fails() {
        let dir = temp_dir("applied-layout-failure");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).expect("the config");
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path.clone(), &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);
        let pending = dir.join(config::paths::LAYOUT_PENDING_FILE);
        persistence
            .write_pending(Pair::NONE, "links = []")
            .blocking_recv()
            .expect("worker answered")
            .expect("pending saved");

        std::fs::remove_file(&path).expect("remove config");
        std::fs::create_dir(&path).expect("block config write");
        let updated = Layout::restore(Pair::new(2, node()), Pair::NONE);
        persistence.observe_layout(&updated, &config.topology);
        assert!(persistence.flush().is_err(), "layout write must fail");
        assert!(
            matches!(
                persistence
                    .wait_layout(&updated)
                    .blocking_recv()
                    .expect("layout completion"),
                Err(CompletionError::Io(_))
            ),
            "a late waiter must receive the real write failure"
        );
        assert!(matches!(
            persistence
                .clear_applied_pending(&updated)
                .blocking_recv()
                .expect("worker answered"),
            Err(CompletionError::Io(_))
        ));
        assert!(
            pending.exists(),
            "failed layout write must keep the pending edit"
        );

        std::fs::remove_dir(&path).expect("remove blocker");
        config_at(&path);
        persistence.observe_layout(&updated, &config.topology);
        persistence
            .clear_applied_pending(&updated)
            .blocking_recv()
            .expect("worker answered")
            .expect("layout and clear saved");
        assert!(
            !pending.exists(),
            "a durable applied layout permits clearing"
        );
        persistence.shutdown().expect("clean shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_completion_waits_for_actual_sidecar_publication() {
        let dir = temp_dir("pending-completion");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).expect("the config");
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path.clone(), &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);
        let held = config::FileLock::acquire(&path).expect("foreign lock");
        let mut claimed = focus_router::Ownership::new(node(), true);
        claimed.adopt(2, node());
        persistence.observe_ownership(&claimed);
        let completion = persistence.write_pending(Pair::NONE, "links = []");
        let (send, receive) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _ = send.send(completion.blocking_recv());
        });
        assert!(
            receive.recv_timeout(Duration::from_millis(100)).is_err(),
            "sidecar acknowledged while the worker was locked"
        );
        drop(held);
        receive
            .recv_timeout(Duration::from_secs(10))
            .expect("completion after unlock")
            .expect("worker answered")
            .expect("pending saved");
        waiter.join().expect("completion waiter");
        assert!(dir.join(config::paths::LAYOUT_PENDING_FILE).exists());
        persistence.shutdown().expect("clean shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlapping_pending_edits_finish_with_the_latest_document() {
        let dir = temp_dir("pending-overlap");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).expect("the config");
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path.clone(), &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);
        let held = config::FileLock::acquire(&path).expect("foreign lock");
        let mut claimed = focus_router::Ownership::new(node(), true);
        claimed.adopt(2, node());
        persistence.observe_ownership(&claimed);
        let first = persistence.write_pending(Pair::NONE, "first edit");
        let second = persistence.write_pending(Pair::new(2, node()), "second edit");
        drop(held);
        let first = first.blocking_recv().expect("first completion");
        if let Err(problem) = first {
            assert_eq!(problem, CompletionError::Superseded);
        }
        second
            .blocking_recv()
            .expect("second completion")
            .expect("latest edit saved");
        let contents = std::fs::read_to_string(dir.join(config::paths::LAYOUT_PENDING_FILE))
            .expect("pending sidecar");
        assert!(
            contents.contains("second edit"),
            "latest edit must be durable"
        );
        persistence
            .flush()
            .expect("supersession is not an I/O error");
        persistence.shutdown().expect("clean shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn durable_applied_pending_is_cleared_despite_a_newer_direct_layout() {
        let dir = temp_dir("pending-before-direct");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).expect("the config");
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path.clone(), &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);
        persistence
            .write_pending(Pair::NONE, "links = []")
            .blocking_recv()
            .expect("pending response")
            .expect("pending saved");
        let pending = dir.join(config::paths::LAYOUT_PENDING_FILE);
        assert!(pending.exists());
        let held = config::FileLock::acquire(&path).expect("foreign lock");
        let started = persistence.watch_layout_start();
        let applied = Layout::restore(Pair::new(2, node()), Pair::NONE);
        persistence.observe_layout(&applied, &config.topology);
        let applied_result = persistence.wait_layout(&applied);
        started
            .recv_timeout(Duration::from_secs(2))
            .expect("applied write started");
        let cleared = persistence.clear_applied_pending(&applied);
        let newer = Layout::restore(Pair::new(3, node()), Pair::NONE);
        persistence.observe_layout(&newer, &config.topology);
        let newer_result = persistence.wait_layout(&newer);
        drop(held);
        applied_result
            .blocking_recv()
            .expect("applied response")
            .expect("applied write");
        cleared
            .blocking_recv()
            .expect("clear response")
            .expect("applied pending cleared");
        newer_result
            .blocking_recv()
            .expect("newer response")
            .expect("newer direct write");
        assert!(
            !pending.exists(),
            "the applied pending sidecar must be removed"
        );
        assert_eq!(
            config::Config::load(&path)
                .expect("reloaded")
                .topology
                .revision,
            3
        );
        persistence.shutdown().expect("clean shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inflight_layout_completes_and_only_queued_layout_is_superseded() {
        let dir = temp_dir("layout-overlap");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).expect("the config");
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path.clone(), &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);
        let started = persistence.watch_layout_start();
        let held = config::FileLock::acquire(&path).expect("foreign lock");
        let first = Layout::restore(Pair::new(2, node()), Pair::NONE);
        let second = Layout::restore(Pair::new(3, node()), Pair::NONE);
        let third = Layout::restore(Pair::new(4, node()), Pair::NONE);
        persistence.observe_layout(&first, &config.topology);
        let first_result = persistence.wait_layout(&first);
        started
            .recv_timeout(Duration::from_secs(2))
            .expect("first layout entered worker");
        persistence.observe_layout(&second, &config.topology);
        let second_result = persistence.wait_layout(&second);
        persistence.observe_layout(&third, &config.topology);
        let third_result = persistence.wait_layout(&third);
        drop(held);
        first_result
            .blocking_recv()
            .expect("first completion")
            .expect("in-flight write succeeded");
        assert_eq!(
            second_result.blocking_recv().expect("queued completion"),
            Err(CompletionError::Superseded)
        );
        third_result
            .blocking_recv()
            .expect("last completion")
            .expect("latest layout saved");
        assert!(!persistence.layout_is_current(&first)());
        assert_eq!(
            config::Config::load(&path)
                .expect("reloaded")
                .topology
                .revision,
            4
        );
        persistence.shutdown().expect("clean shutdown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A queued named pair survives an ownerless publish: the floor a restart needs is not lost.
    #[test]
    fn an_ownerless_publish_never_drops_a_queued_named_pair() {
        let mut state = Intent::default();
        let mut router = focus_router::Ownership::new(node(), true);
        router.adopt(2, node());
        assert!(merge_ownership(
            &mut state,
            OwnershipSnapshot::from_router(&router)
        ));
        router.abandon();
        router.observe_serial(3);
        let ownerless = OwnershipSnapshot::from_router(&router);
        assert!(merge_ownership(&mut state, ownerless));
        let queued = state.ownership.expect("the queued pair survives");
        assert_eq!(queued.pair, Some((2, node())));
        assert_eq!(queued.max_seen, 3);
        assert!(!merge_ownership(&mut state, ownerless));
        state.ownership_error = Some("disk".to_owned());
        assert!(merge_ownership(&mut state, ownerless));
        assert_eq!(state.ownership, Some(queued));
    }

    #[test]
    fn pending_handoff_survives_restart_without_inventing_an_owner() {
        let dir = temp_dir("pending-handoff");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).unwrap();
        let other = geometry::NodeId::new([1; 32]);
        let mut state = focus_router::Ownership::new(node(), true);
        state.adopt(7, node());
        let mut persistence = Persistence::start(
            OwnershipStore::new(path.clone(), &config),
            LayoutStore::new(path.clone(), &config, node()),
            false,
        );
        let held = config::FileLock::acquire(&path).unwrap();
        persistence.observe_ownership(&state);
        state.begin_hand_off(other, 8);
        persistence.observe_ownership(&state);
        drop(held);
        persistence.shutdown().unwrap();

        let loaded = config::Config::load(&path).unwrap();
        let saved = OwnershipSnapshot::from_config(&loaded);
        let restored =
            focus_router::Ownership::new(node(), true).restore(saved.max_seen, saved.pair);
        assert_eq!(restored.owner(), Some(&node()));
        assert_eq!(restored.serial(), 7);
        assert_eq!(restored.next_claim_serial(), 9);
        assert!(restored.is_newer_than_current(8, &other));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Claim then abandon under a held lock: the queued named pair is what reaches the disk.
    #[test]
    fn a_claim_followed_by_abandon_keeps_the_named_floor() {
        let dir = temp_dir("claim-abandon");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).expect("the config");
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path.clone(), &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);

        let held = config::FileLock::acquire(&path).expect("a foreign writer's lock");
        let mut claimed = focus_router::Ownership::new(node(), true);
        claimed.adopt(2, node());
        persistence.observe_ownership(&claimed);
        // The release reports no owner; it must not replace the queued pair.
        persistence.observe_ownership(&focus_router::Ownership::new(node(), true));
        drop(held);
        persistence
            .flush()
            .expect("the queued named pair is written");
        persistence.shutdown().expect("clean shutdown");

        let reloaded = config::Config::load(&path).expect("the file parses");
        assert_eq!(
            reloaded.workspace.owner_claim_serial, 2,
            "the restart floor lost the claimed serial"
        );
        assert_eq!(
            reloaded.workspace.owner_node_id,
            identity::fingerprint(&node())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stopped worker is a recorded error, not a silently ignored send.
    #[test]
    fn a_disconnected_worker_is_visible() {
        let dir = temp_dir("worker-gone");
        let path = dir.join("config.toml");
        config_at(&path);
        let config = config::Config::load(&path).expect("the config");
        let ownership = OwnershipStore::new(path.clone(), &config);
        let layout = LayoutStore::new(path, &config, node());
        let mut persistence = Persistence::start(ownership, layout, false);
        persistence.shutdown().expect("clean shutdown");

        persistence.observe_ownership(&focus_router::Ownership::new(node(), true));
        let problem = persistence.flush().expect_err("the worker is gone");
        assert!(problem.contains("gone"), "{problem}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
