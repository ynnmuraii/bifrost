//! The session's single persistence worker writes two independent monotonic values:
//! an adopted (serial, node) and the largest serial seen, including pending hand-offs.

use std::path::PathBuf;

use geometry::NodeId;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct OwnershipSnapshot {
    pub pair: Option<(u64, NodeId)>,
    pub max_seen: u64,
}

impl OwnershipSnapshot {
    pub fn from_config(config: &config::Config) -> Self {
        let workspace = &config.workspace;
        let serial = workspace.owner_claim_serial;
        let pair = config::topology::node_id_from_hex(&workspace.owner_node_id)
            .filter(|_| serial != 0)
            .map(|bytes| (serial, NodeId::new(bytes)));
        Self {
            pair,
            max_seen: workspace.max_seen_serial.unwrap_or(0).max(serial),
        }
    }

    pub fn from_router(state: &focus_router::Ownership) -> Self {
        Self {
            pair: state.owner().map(|owner| (state.serial(), *owner)),
            max_seen: state.max_seen_serial(),
        }
    }

    pub fn merge(self, other: Self) -> Self {
        Self {
            pair: self.pair.max(other.pair),
            max_seen: self.max_seen.max(other.max_seen),
        }
    }
}

pub(super) struct OwnershipStore {
    path: PathBuf,
    saved: OwnershipSnapshot,
}

impl OwnershipStore {
    pub fn new(path: PathBuf, config: &config::Config) -> Self {
        Self {
            path,
            saved: OwnershipSnapshot::from_config(config),
        }
    }

    pub fn saved(&self) -> OwnershipSnapshot {
        self.saved
    }

    pub fn persist(&mut self, update: OwnershipSnapshot) -> Result<(), config::ConfigError> {
        let next = self.saved.merge(update);
        if next == self.saved {
            return Ok(());
        }
        self.saved = config::lock::update_locked(&self.path, |config| {
            // Another writer may have advanced either value since this worker started.
            let merged = next.merge(OwnershipSnapshot::from_config(config));
            let workspace = &mut config.workspace;
            if let Some((serial, owner)) = merged.pair {
                workspace.owner_claim_serial = serial;
                workspace.owner_node_id = identity::fingerprint(&owner);
            }
            workspace.max_seen_serial =
                (merged.max_seen > workspace.owner_claim_serial).then_some(merged.max_seen);
            merged
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use focus_router as fr;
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

    fn persist(store: &mut OwnershipStore, ownership: &fr::Ownership) {
        store
            .persist(OwnershipSnapshot::from_router(ownership))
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
    fn later_grant_with_smaller_node_id_is_not_blocked_by_a_pending_floor() {
        let (path, config) = temp_config("grant");
        let mut store = OwnershipStore::new(path.clone(), &config);
        let mut state = adopted(node(2), 7, node(2));
        state.begin_hand_off(node(1), 8);
        persist(&mut store, &state);
        state.complete_hand_off();
        persist(&mut store, &state);
        let saved = config::Config::load(&path).unwrap();
        assert_eq!(saved.workspace.owner_claim_serial, 8);
        assert_eq!(
            saved.workspace.owner_node_id,
            identity::fingerprint(&node(1))
        );
        assert_eq!(OwnershipSnapshot::from_config(&saved).max_seen, 8);
        assert_eq!(saved.workspace.max_seen_serial, None);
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
        let mut state = adopted(node(1), 8, node(1));
        state.observe_serial(10);
        persist(&mut store, &state);
        let persisted = config::Config::load(&path).expect("reload");
        assert_eq!(persisted.workspace.owner_claim_serial, 9);
        assert_eq!(persisted.workspace.max_seen_serial, Some(10));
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
        let saved = OwnershipSnapshot::from_config(&reloaded);
        let restored = fr::Ownership::new(local, true).restore(saved.max_seen, saved.pair);
        assert_eq!(restored.max_seen_serial(), 7, "the floor was lost");
        assert_eq!(
            restored.max_seen_serial() + 1,
            8,
            "the next claim is max_seen_serial + 1"
        );
        assert!(!restored.is_newer_than_current(1, &local));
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
    fn a_floor_without_an_owner_survives_without_naming_a_node() {
        let (path, config) = temp_config("ownerless");
        let mut store = OwnershipStore::new(path.clone(), &config);
        let mut ownership = fr::Ownership::new(node(1), true);
        ownership.observe_serial(5);
        persist(&mut store, &ownership);

        let saved = OwnershipSnapshot::from_config(&config::Config::load(&path).unwrap());
        let restored = fr::Ownership::new(node(1), true).restore(saved.max_seen, saved.pair);
        assert_eq!(restored.owner(), None);
        assert_eq!(restored.next_claim_serial(), 6);
    }
}
