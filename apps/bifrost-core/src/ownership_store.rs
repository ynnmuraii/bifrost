//! Monotonic ownership persistence without blocking the session decision loop.
//!
//! `docs/03-architecture.md` keeps the pair in `config.toml`
//! (`workspace.owner_claim_serial` «персистится: последний известный serial владения» and
//! `workspace.owner_node_id` «последний известный owner»), and `main.rs` already feeds it
//! back at startup: `FocusRouter::with_persisted_ownership` -> `Ownership::restore`. Nothing
//! wrote it back, and that is the restart bug the E2 smoke hit: the claimant mints
//! `max_seen_serial + 1` (see `focus-router/src/wire.rs`), so a restarted node that lost the
//! pair claimed serial 1 again while the survivor still held the pair it had learned - the
//! fresh claim then looked stale (`claim.serial < max_seen_serial` is refused) and the two
//! nodes disagreed about who owned the workspace.
//!
//! [`OwnershipStore::observe`] queues the latest named pair; one writer merges it into the
//! locked configuration. Orderly shutdown drains that writer. An ownerless floor keeps the
//! last named owner.
//!
//! The persistence worker calls [`OwnershipStore::observe_values`] and must see the write's
//! result, so the same pair can be retried instead of being logged and forgotten. That path
//! uses the same lock and the same monotonic floor. `owner_claim_serial` is restored as both
//! the floor and the owner's serial (`Ownership::restore`), so the value written is
//! `max(serial, max_seen_serial)`.
//!
//! What the schema cannot hold: `WorkspaceConfig` requires a *consistent* pair
//! («serial > 0 requires a non-empty node_id and vice versa»), so a floor with no owner to
//! name has nowhere to live. In that case the store leaves the file alone - the documented
//! meaning of the field is «последний известный owner», and clearing it would throw away the
//! floor the next start needs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

#[cfg(test)]
use focus_router as fr;
use geometry::NodeId;

type Pair = (u64, NodeId);

struct Pending {
    saved: Option<Pair>,
    writing: Option<Pair>,
    next: Option<Pair>,
    stopping: bool,
}

/// Coalesces ownership changes into one pending atomic read-modify-write.
pub struct OwnershipStore {
    path: PathBuf,
    pending: Arc<(Mutex<Pending>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl OwnershipStore {
    /// Seeds the last persisted pair from the configuration just loaded.
    pub fn new(path: PathBuf, config: &config::Config) -> Self {
        let pending = Arc::new((
            Mutex::new(Pending {
                saved: crate::owner_pair(config),
                writing: None,
                next: None,
                stopping: false,
            }),
            Condvar::new(),
        ));
        let queue = Arc::clone(&pending);
        let worker_path = path.clone();
        let worker = std::thread::spawn(move || write_pending(worker_path, queue));
        Self {
            path,
            pending,
            worker: Some(worker),
        }
    }

    /// Queues the latest named pair; no filesystem operation runs on this caller.
    ///
    /// A pending claim raises the high-water mark without adopting its owner, so this
    /// records the adopted serial only. The persistence worker uses [`Self::observe_values`]
    /// when the floor itself has to survive.
    #[cfg(test)]
    pub fn observe(&mut self, ownership: &fr::Ownership) {
        let Some(owner) = ownership.owner() else {
            return;
        };
        let pair = (ownership.serial(), *owner);
        if pair.0 == 0 {
            return;
        }
        let (lock, ready) = &*self.pending;
        let mut pending = lock.lock().expect("ownership queue");
        if covers(&pending, pair) {
            return;
        }
        pending.next = Some(pair);
        ready.notify_one();
    }

    /// Persists the router's ownership pair when it changed.
    ///
    /// Returns a write failure so the persistence worker can report it and retry the same
    /// values. The in-memory pair remains correct, and the session does not wait for file I/O:
    /// this runs on the persistence worker, under the same monotonic floor as [`Self::observe`].
    pub fn observe_values(
        &mut self,
        serial: u64,
        max_seen_serial: u64,
        owner: Option<NodeId>,
    ) -> Result<(), config::ConfigError> {
        let Some(owner) = owner else {
            // No owner to name, so no consistent pair to write; see the module note.
            return Ok(());
        };
        // `owner_claim_serial` is restored as both the floor and the owner's serial
        // (`Ownership::restore`), so the higher of the two is what has to survive.
        let pair = (max_seen_serial.max(serial), owner);
        // A serial of 0 with a named owner is the pair the schema refuses; nothing to say.
        if pair.0 == 0 || self.covered(pair) {
            return Ok(());
        }
        let saved = write_pair(&self.path, pair)?;
        self.note_saved(saved);
        Ok(())
    }

    fn covered(&self, pair: Pair) -> bool {
        let (lock, _) = &*self.pending;
        let pending = lock.lock().expect("ownership queue");
        covers(&pending, pair)
    }

    fn note_saved(&self, saved: Pair) {
        let (lock, _) = &*self.pending;
        let mut pending = lock.lock().expect("ownership queue");
        note_saved(&mut pending, saved);
    }
}

impl Drop for OwnershipStore {
    fn drop(&mut self) {
        let (lock, ready) = &*self.pending;
        {
            let mut pending = lock.lock().expect("ownership queue");
            pending.stopping = true;
            ready.notify_one();
        }
        // A normal restart must see the newest observed serial, not only the
        // last write that happened to finish before shutdown.
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                tracing::error!("ownership persistence worker panicked");
            }
        }
    }
}

fn covers(pending: &Pending, pair: Pair) -> bool {
    [pending.saved, pending.writing, pending.next]
        .into_iter()
        .flatten()
        .any(|known| known >= pair)
}

fn note_saved(pending: &mut Pending, saved: Pair) {
    // A synchronous persistence write and the coalescing worker share this floor.
    // Whichever finishes second must not record an older pair over a newer one.
    if pending.saved.is_none_or(|known| saved >= known) {
        pending.saved = Some(saved);
    }
    if pending.next.is_some_and(|queued| saved >= queued) {
        pending.next = None;
    }
}

fn write_pair(path: &Path, pair: Pair) -> Result<Pair, config::ConfigError> {
    config::lock::update_locked(path, |config| {
        // Another process may have persisted a newer floor while this
        // write was pending; never replace it with an older observation.
        if let Some(saved) = crate::owner_pair(config) {
            if saved > pair {
                return saved;
            }
        }
        config.workspace.owner_claim_serial = pair.0;
        config.workspace.owner_node_id = identity::fingerprint(&pair.1);
        pair
    })
}

fn write_pending(path: PathBuf, queue: Arc<(Mutex<Pending>, Condvar)>) {
    let (lock, ready) = &*queue;
    loop {
        let pair = {
            let mut pending = lock.lock().expect("ownership queue");
            while pending.next.is_none() && !pending.stopping {
                pending = ready.wait(pending).expect("ownership queue");
            }
            let Some(pair) = pending.next.take() else {
                return;
            };
            pending.writing = Some(pair);
            pair
        };
        let result = write_pair(&path, pair);
        if let Err(error) = &result {
            tracing::warn!(
                %error,
                serial = pair.0,
                "cannot persist ownership; a later observation may retry"
            );
        }
        let mut pending = lock.lock().expect("ownership queue");
        pending.writing = None;
        if let Ok(saved) = result {
            note_saved(&mut pending, saved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// A fresh directory holding a valid `config.toml`, and the configuration loaded from
    /// it - the same pair `main.rs` starts from.
    fn temp_config(label: &str) -> (PathBuf, config::Config) {
        let dir = std::env::temp_dir().join(format!(
            "bifrost-core-ownership-{}-{}-{label}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temporary directory");
        let path = dir.join("config.toml");
        // The smallest document `crates/config` accepts (`tests/validation.rs`).
        std::fs::write(
            &path,
            "config_version = 2\n[network]\nlisten_address = \"192.168.1.10\"\n",
        )
        .expect("write the initial configuration");
        let config = config::Config::load(&path).expect("load the initial configuration");
        (path, config)
    }

    fn node(byte: u8) -> NodeId {
        NodeId::new([byte; 32])
    }

    /// An ownership machine that has adopted `serial` for `owner`.
    fn persist(store: &mut OwnershipStore, ownership: &fr::Ownership) {
        store
            .observe_values(
                ownership.serial(),
                ownership.max_seen_serial(),
                ownership.owner().copied(),
            )
            .expect("persist");
    }

    fn adopted(local: NodeId, serial: u64, owner: NodeId) -> fr::Ownership {
        let mut ownership = fr::Ownership::new(local, true);
        ownership.adopt(serial, owner);
        ownership
    }

    #[test]
    fn the_pair_is_written_only_when_it_changes() {
        let (path, config) = temp_config("changed");
        let mut store = OwnershipStore::new(path.clone(), &config);
        let local = node(1);

        persist(&mut store, &adopted(local, 3, local));
        let persisted = config::Config::load(&path).expect("reload");
        assert_eq!(persisted.workspace.owner_claim_serial, 3);
        assert_eq!(
            persisted.workspace.owner_node_id,
            identity::fingerprint(&local)
        );

        // A rewrite would drop this comment, so the file itself proves the point: an
        // unchanged pair must not touch it.
        let edited = format!(
            "{}# written by hand\n",
            std::fs::read_to_string(&path).expect("read")
        );
        std::fs::write(&path, &edited).expect("edit");
        persist(&mut store, &adopted(local, 3, local));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            edited,
            "an unchanged pair rewrote the file"
        );

        persist(&mut store, &adopted(local, 4, local));
        let after = config::Config::load(&path).expect("reload");
        assert_eq!(after.workspace.owner_claim_serial, 4);
        assert!(
            !std::fs::read_to_string(&path)
                .expect("read")
                .contains("# written by hand"),
            "a changed pair did not rewrite the file"
        );
    }

    #[test]
    fn shutdown_persists_the_latest_owner_without_regressing_its_floor() {
        let (path, config) = temp_config("latest");
        let local = node(1);
        let mut store = OwnershipStore::new(path.clone(), &config);
        store.observe(&adopted(local, 3, local));
        store.observe(&adopted(local, 4, node(2)));
        store.observe(&adopted(local, 2, local));
        store.observe(&adopted(local, 4, local));
        drop(store);
        let persisted = config::Config::load(&path).expect("reload");
        assert_eq!(persisted.workspace.owner_claim_serial, 4);
        assert_eq!(
            persisted.workspace.owner_node_id,
            identity::fingerprint(&node(2))
        );
    }

    #[test]
    fn observations_during_file_contention_are_coalesced_and_flushed() {
        let (path, config) = temp_config("contended");
        let held = config::lock::FileLock::acquire(&path).expect("competing writer");
        let local = node(1);
        let mut store = OwnershipStore::new(path.clone(), &config);
        store.observe(&adopted(local, 1, local));
        store.observe(&adopted(local, 2, node(2)));
        assert_eq!(
            config::Config::load(&path)
                .unwrap()
                .workspace
                .owner_claim_serial,
            0
        );
        drop(held);
        drop(store);
        let persisted = config::Config::load(&path).expect("reload");
        assert_eq!(persisted.workspace.owner_claim_serial, 2);
        assert_eq!(
            persisted.workspace.owner_node_id,
            identity::fingerprint(&node(2))
        );
    }

    #[test]
    fn a_later_external_writer_keeps_its_newer_ownership_and_settings() {
        let (path, config) = temp_config("external");
        let mut store = OwnershipStore::new(path.clone(), &config);
        config::lock::update_locked(&path, |config| {
            config.workspace.owner_claim_serial = 9;
            config.workspace.owner_node_id = identity::fingerprint(&node(2));
            config.node.claim_on_startup = false;
        })
        .expect("external writer");
        store.observe(&adopted(node(1), 8, node(1)));
        drop(store);
        let persisted = config::Config::load(&path).expect("reload");
        assert_eq!(persisted.workspace.owner_claim_serial, 9);
        assert_eq!(
            persisted.workspace.owner_node_id,
            identity::fingerprint(&node(2))
        );
        assert!(!persisted.node.claim_on_startup);
    }

    #[test]
    fn a_reload_keeps_the_floor_so_the_next_claim_is_max_seen_plus_one() {
        let (path, config) = temp_config("reload");
        let mut store = OwnershipStore::new(path.clone(), &config);
        let local = node(1);
        persist(&mut store, &adopted(local, 7, local));

        let reloaded = config::Config::load(&path).expect("reload");
        assert_eq!(reloaded.workspace.owner_claim_serial, 7);
        assert_eq!(
            reloaded.workspace.owner_node_id,
            identity::fingerprint(&local)
        );

        // What `main.rs` does at startup, and what the claim guard compares against:
        // after the restart serial 1 is stale, and the next claim is 8, not 1.
        let restored = fr::Ownership::new(local, true).restore(
            reloaded.workspace.owner_claim_serial,
            Some((reloaded.workspace.owner_claim_serial, local)),
        );
        assert_eq!(restored.max_seen_serial(), 7, "the floor was lost");
        assert_eq!(
            restored.max_seen_serial() + 1,
            8,
            "the next claim is max_seen_serial + 1"
        );
        assert!(
            !restored.is_newer_than_seen(1, &local),
            "serial 1 is stale after the restart"
        );
    }

    #[test]
    fn alternating_store_writes_preserve_ownership_layout_and_external_settings() {
        let (path, config) = temp_config("interleaved");
        let local = node(1);
        // Both stores start with the same snapshot, as they do in the running core.
        let mut ownership_store = OwnershipStore::new(path.clone(), &config);
        let mut layout_store = crate::layout_store::LayoutStore::new(path.clone(), &config, local);
        let mut layout = layout_store.restored();

        for serial in 1..=3 {
            persist(&mut ownership_store, &adopted(local, serial, local));
            let persisted = config::Config::load(&path).expect("reload after ownership");
            assert_eq!(persisted.workspace.owner_claim_serial, serial);
            assert_eq!(persisted.topology.revision, serial - 1);
            if serial > 1 {
                assert!(!persisted.node.claim_on_startup);
                assert_eq!(
                    persisted.network.listen_address,
                    format!("192.168.1.{}", 9 + serial)
                );
            }

            // A settings editor writes between the two core stores.
            let mut edited = persisted;
            edited.node.claim_on_startup = false;
            edited.network.listen_address = format!("192.168.1.{}", 10 + serial);
            edited.save(&path).expect("save external settings");

            let outcome = layout.apply_edit(
                &crate::layout::Edit {
                    expected: layout.applied(),
                    editor: local,
                    layout_toml: "links = []".to_owned(),
                },
                local,
                true,
                |_| Ok(()),
            );
            assert!(matches!(outcome, crate::layout::EditOutcome::Applied(_)));
            layout_store.observe(&layout, &config::TopologyConfig::default());

            let persisted = config::Config::load(&path).expect("reload after layout");
            assert_eq!(persisted.workspace.owner_claim_serial, serial);
            assert_eq!(
                persisted.workspace.owner_node_id,
                identity::fingerprint(&local)
            );
            assert_eq!(persisted.topology.revision, serial);
            assert_eq!(persisted.topology.max_seen_revision, serial);
            assert!(!persisted.node.claim_on_startup);
            assert_eq!(
                persisted.network.listen_address,
                format!("192.168.1.{}", 10 + serial)
            );

            // Exercise the same reload views the next core consumes.
            let restored_ownership = fr::Ownership::new(local, true).restore(
                persisted.workspace.owner_claim_serial,
                Some((persisted.workspace.owner_claim_serial, local)),
            );
            assert_eq!(restored_ownership.serial(), serial);
            assert_eq!(restored_ownership.max_seen_serial(), serial);
            let restored_layout =
                crate::layout_store::LayoutStore::new(path.clone(), &persisted, local).restored();
            assert_eq!(restored_layout.applied(), layout.applied());
            assert_eq!(restored_layout.max_seen(), layout.max_seen());
        }
    }

    #[test]
    fn a_floor_without_an_owner_leaves_the_file_alone() {
        let (path, config) = temp_config("ownerless");
        let mut store = OwnershipStore::new(path.clone(), &config);
        let before = std::fs::read_to_string(&path).expect("read");

        // `max_seen_serial = 5` with nobody to name: the schema's consistent pair has
        // nowhere to put it, so the last known pair stays as it is.
        let mut ownership = fr::Ownership::new(node(1), true);
        ownership.observe_serial(5);
        store
            .observe_values(
                ownership.serial(),
                ownership.max_seen_serial(),
                ownership.owner().copied(),
            )
            .expect("persist");
        store.observe(&ownership);

        assert_eq!(std::fs::read_to_string(&path).expect("read"), before);
    }
}
