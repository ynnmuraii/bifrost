//! Persists the applied topology document and revision floor in `[topology]` of `config.toml`.
//!
//! `docs/06-development-plan.md`, KVM-072: «персистятся `max_seen_revision`/`max_seen_author`,
//! ревизия назад не идёт». The file is the same one the rest of the configuration lives in, so
//! the store reloads the latest [`config::Config`] before each rewrite, preserving unrelated
//! settings while replacing the topology section.
//!
//! The authors are stored as the lower-case hex fingerprint (`identity::fingerprint`), which is
//! what the schema asks for and what a human can compare; [`node_id_from_hex`] is the way back,
//! and an unparsable author is treated as "no revision" rather than as a panic on startup.

use std::path::PathBuf;

use geometry::NodeId;

use crate::layout::{Layout, Pair};

/// The sidecar format this build writes. A file with another version is kept, not applied.
const PENDING_VERSION: u32 = 1;

/// What `layout.pending.toml` holds at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingRestore {
    /// Nothing to restore.
    Empty,
    /// An envelope whose document and base were validated and put into the slot.
    Restored,
    /// A bare document (an older build's file): kept on disk, not applied, needs a human.
    Legacy,
    /// An envelope this build cannot trust: kept on disk, not applied, needs a human.
    Corrupt,
}

/// The persisted pending edit: the document **and** the CAS base it was written against.
///
/// The bare document alone cannot be restored safely: without its base a stale edit would be
/// re-sent against the current revision and pass a CAS it must fail (KVM-072/ADR-013).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingEnvelope {
    pending_version: u32,
    base_revision: u64,
    base_author: String,
    layout_toml: String,
}

/// The `[topology]` pair and floor, persisted across restarts.
pub struct LayoutStore {
    /// The configuration file this core was started with.
    path: PathBuf,
    /// What the file holds, so an unchanged pair is not rewritten.
    saved: (Pair, Pair),
    /// A `layout.pending.toml` this build could not interpret (legacy or damaged). While that
    /// file still exists it is the user's only copy, so writes and deletes are refused until a
    /// human moves it away.
    unresolved: std::cell::Cell<bool>,
    /// The last I/O problem, for the worker to surface instead of only logging it.
    last_error: std::cell::RefCell<Option<String>>,
}

impl LayoutStore {
    /// Seeds the store from the configuration that was just loaded.
    ///
    /// `self_node` is what the configuration means by `"self"`: a document authored here is
    /// stored with this node's own fingerprint, and a hand-written `"self"` must mean the same
    /// thing rather than being dropped as unparsable.
    pub fn new(path: PathBuf, config: &config::Config, self_node: NodeId) -> Self {
        let applied = pair_from_config(
            config.topology.revision,
            config.topology.author.as_str(),
            self_node,
        );
        let max_seen = pair_from_config(
            config.topology.max_seen_revision,
            config.topology.max_seen_author.as_str(),
            self_node,
        );
        Self {
            path,
            saved: (applied, max_seen),
            unresolved: std::cell::Cell::new(false),
            last_error: std::cell::RefCell::new(None),
        }
    }

    /// The view restored from the file: the applied revision and the floor.
    #[must_use]
    pub fn restored(&self) -> Layout {
        Layout::restore(self.saved.0, self.saved.1)
    }

    /// Writes a divergent local edit to `layout.pending.toml` (KVM-072).
    ///
    /// The path comes from `config::Paths` and lives next to the applied document; the caller
    /// owns the in-memory copy ([`crate::layout::Layout::hold_pending`]), this only survives a
    /// restart.
    pub fn write_pending(&self, base: Pair, layout_toml: &str) {
        let path = self.pending_path();
        if !self.may_replace_sidecar(&path) {
            return;
        }
        let envelope = PendingEnvelope {
            pending_version: PENDING_VERSION,
            base_revision: base.revision,
            base_author: base
                .author
                .map_or_else(String::new, |author| identity::fingerprint(&author)),
            layout_toml: layout_toml.to_owned(),
        };
        let text = match toml::to_string(&envelope) {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!(%error, "cannot encode the pending layout edit");
                *self.last_error.borrow_mut() = Some(format!("pending layout: {error}"));
                return;
            }
        };
        if let Err(error) = config::save::save_atomic(&path, &text) {
            tracing::warn!(%error, "cannot write the pending layout edit");
            *self.last_error.borrow_mut() = Some(format!("pending layout: {error}"));
        }
    }

    /// Restores a persisted pending edit into `layout`, with its original base and edit id.
    ///
    /// A bare document from an older build is never given a guessed base: it is kept on disk
    /// (the file is the only copy of the user's work) and reported, so the next save/discard
    /// cannot silently delete or mis-apply it. The caller must run this before any GUI/ctl
    /// consumer reads the slot.
    pub fn restore_pending(&mut self, layout: &mut Layout) -> PendingRestore {
        let path = self.pending_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return PendingRestore::Empty
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "cannot read the pending layout edit; it is kept");
                self.unresolved.set(true);
                return PendingRestore::Corrupt;
            }
        };
        // One parse: the value tells "legacy bare document" (no envelope keys) from an
        // envelope this build must trust or refuse.
        let document = match toml::from_str::<toml::Value>(&text) {
            Ok(document) => document,
            Err(_) => {
                tracing::warn!(
                    path = %path.display(),
                    "layout.pending.toml is not valid TOML; it is kept and not applied, and needs manual resolution"
                );
                self.unresolved.set(true);
                return PendingRestore::Corrupt;
            }
        };
        if document.get("pending_version").is_none() {
            tracing::warn!(
                path = %path.display(),
                "layout.pending.toml predates the base envelope; it is kept and not applied, and needs manual resolution"
            );
            self.unresolved.set(true);
            return PendingRestore::Legacy;
        }
        let envelope = match document.try_into::<PendingEnvelope>() {
            Ok(envelope) if envelope.pending_version == PENDING_VERSION => envelope,
            _ => {
                tracing::warn!(
                    path = %path.display(),
                    "layout.pending.toml has an unsupported envelope; it is kept and not applied, and needs manual resolution"
                );
                self.unresolved.set(true);
                return PendingRestore::Corrupt;
            }
        };
        if crate::session::parse_layout_toml(&envelope.layout_toml).is_err() {
            tracing::warn!(
                path = %path.display(),
                "layout.pending.toml holds an invalid topology document; it is kept and not applied, and needs manual resolution"
            );
            self.unresolved.set(true);
            return PendingRestore::Corrupt;
        }
        // `Pair::NONE` means "revision 0, no author": an envelope that names an author with
        // revision 0 is contradictory, not a document to guess a base for.
        let base = if envelope.base_revision == 0 {
            if !envelope.base_author.trim().is_empty() {
                tracing::warn!(
                    path = %path.display(),
                    "layout.pending.toml names a base author without a revision; it is kept and not applied, and needs manual resolution"
                );
                self.unresolved.set(true);
                return PendingRestore::Corrupt;
            }
            Pair::NONE
        } else {
            match node_id_from_hex(&envelope.base_author) {
                Some(author) => Pair::new(envelope.base_revision, author),
                None => {
                    tracing::warn!(
                        path = %path.display(),
                        "layout.pending.toml names an unparsable base author; it is kept and not applied, and needs manual resolution"
                    );
                    self.unresolved.set(true);
                    return PendingRestore::Corrupt;
                }
            }
        };
        layout.hold_pending(base, envelope.layout_toml);
        PendingRestore::Restored
    }

    /// Removes `layout.pending.toml` — the other half of [`Self::write_pending`].
    ///
    /// The file and the in-memory slot are one fact, so the file is written when an edit enters
    /// the slot ([`crate::layout::Layout::hold_pending`]) and removed when the slot clears: a
    /// silent `layout.pending.toml` left behind would tell the next reader (the GUI, a human)
    /// that an unapplied edit exists when the node holds none.
    ///
    /// `remove_file` is the atomic delete on both platforms — unlike a write there is no
    /// half-written state to protect against — and a file that is already gone is the normal
    /// case, not a failure.
    pub fn clear_pending(&self) {
        let path = self.pending_path();
        if !self.may_replace_sidecar(&path) {
            return;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                tracing::debug!(path = %path.display(), "the pending layout edit was removed");
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    path = %path.display(),
                    "cannot remove the pending layout edit"
                );
                *self.last_error.borrow_mut() = Some(format!("pending layout: {error}"));
            }
        }
    }

    /// Whether `layout.pending.toml` exists and still needs a manual decision.
    pub fn pending_needs_manual_resolution(&self) -> bool {
        self.unresolved.get() && self.pending_path().try_exists().unwrap_or(true)
    }

    /// The last I/O problem this store recorded (the worker surfaces it to the session).
    pub fn take_error(&self) -> Option<String> {
        self.last_error.borrow_mut().take()
    }

    /// Whether the sidecar may be replaced or removed.
    ///
    /// A legacy or damaged `layout.pending.toml` is the user's only copy of that edit; no
    /// automatic write may overwrite it (`.bak` keeps at most one older version) and no discard
    /// may delete it. A human resolves it by moving the file away; once it is gone this build
    /// proceeds normally, so the refusal disappears with the obstacle.
    fn may_replace_sidecar(&self, path: &std::path::Path) -> bool {
        if !self.unresolved.get() {
            return true;
        }
        if matches!(path.try_exists(), Ok(false)) {
            self.unresolved.set(false);
            return true;
        }
        tracing::error!(
            path = %path.display(),
            "layout.pending.toml needs manual resolution and was left untouched; no new pending edit is written and the slot is not cleared"
        );
        *self.last_error.borrow_mut() = Some("pending layout needs manual resolution".to_owned());
        false
    }

    /// Where `layout.pending.toml` lives: next to the configuration file it belongs to.
    fn pending_path(&self) -> PathBuf {
        self.path
            .parent()
            .map(|dir| dir.join(config::paths::LAYOUT_PENDING_FILE))
            .unwrap_or_else(|| PathBuf::from(config::paths::LAYOUT_PENDING_FILE))
    }

    /// Writes the applied document and revision pair back when the pair changes.
    ///
    /// A failure is logged and left for the next change to retry: a configuration write must
    /// not stop the session, and the pair is still correct in memory.
    pub fn observe(&mut self, layout: &Layout, topology: &config::TopologyConfig) {
        let applied = layout.applied();
        let max_seen = layout.max_seen();
        if (applied, max_seen) == self.saved {
            return;
        }
        let author = applied
            .author
            .map_or_else(String::new, |id| identity::fingerprint(&id));
        let max_seen_author = max_seen
            .author
            .map_or_else(String::new, |id| identity::fingerprint(&id));
        match config::lock::update_locked(&self.path, |config| {
            config.topology = topology.clone();
            config.topology.revision = applied.revision;
            config.topology.author = author;
            config.topology.max_seen_revision = max_seen.revision;
            config.topology.max_seen_author = max_seen_author;
        }) {
            Ok(()) => self.saved = (applied, max_seen),
            Err(error) => {
                tracing::warn!(
                    %error,
                    revision = applied.revision,
                    "cannot persist the layout revision; the next change will retry"
                );
                *self.last_error.borrow_mut() = Some(format!("layout revision: {error}"));
            }
        }
    }
}

/// A pair from the two `[topology]` fields; revision 0 means "no document", so a missing or
/// unparsable author is not an error there.
fn pair_from_config(revision: u64, author: &str, self_node: NodeId) -> Pair {
    if revision == 0 {
        return Pair::NONE;
    }
    if author.trim() == "self" {
        return Pair::new(revision, self_node);
    }
    match node_id_from_hex(author) {
        Some(author) => Pair::new(revision, author),
        None => {
            tracing::warn!(
                revision,
                author,
                "the stored layout author is not a node id; treating the revision as unseen"
            );
            Pair::NONE
        }
    }
}

/// The 32 identity bytes of a lower-case hex fingerprint.
pub(crate) fn node_id_from_hex(text: &str) -> Option<NodeId> {
    let text = text.trim();
    if text.len() != 64 {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(NodeId::new(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_config() -> (PathBuf, config::Config) {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let dir = std::env::temp_dir().join(format!(
            "bifrost-layout-store-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("a temp directory");
        let path = dir.join("config.toml");
        let mut config = config::Config::default();
        config.network.listen_address = "127.0.0.1".to_owned();
        config.save(&path).expect("a writable config");
        (path, config)
    }

    fn node(byte: u8) -> NodeId {
        let mut id = [0u8; 32];
        id[0] = byte;
        NodeId::new(id)
    }

    /// The hex round-trip the schema depends on.
    #[test]
    fn no_document_has_no_author_and_the_floor_is_not_an_applied_revision() {
        let local = node(1);
        let mut config = config::Config::default();
        config.topology.author = "self".into();
        config.topology.max_seen_author = identity::fingerprint(&node(2));
        config.topology.max_seen_revision = 17;
        let layout = LayoutStore::new(PathBuf::new(), &config, local).restored();
        assert_eq!(layout.applied(), Pair::NONE);
        assert_eq!(layout.max_seen(), Pair::new(17, node(2)));
        config.topology.revision = 8;
        let restored = LayoutStore::new(PathBuf::new(), &config, local).restored();
        assert_eq!(restored.applied(), Pair::new(8, local));
    }

    #[test]
    fn a_fingerprint_parses_back() {
        let id = node(0xab);
        let text = identity::fingerprint(&id);
        assert_eq!(node_id_from_hex(&text), Some(id));
        assert_eq!(node_id_from_hex("nonsense"), None);
        assert_eq!(node_id_from_hex(&text[..63]), None);
        assert_eq!(
            node_id_from_hex(&text.to_uppercase()),
            Some(id),
            "reading is lenient about case; writing is not"
        );
    }

    /// The pending file appears with the edit and goes away with the slot, so
    /// «a `layout.pending.toml` is here» always means «this node holds an unapplied edit».
    #[test]
    fn the_pending_file_follows_the_slot() {
        let (path, config) = temp_config();
        let store = LayoutStore::new(path, &config, node(7));
        let pending = store.pending_path();

        // Nothing pending: removing nothing is the normal case, not an error.
        store.clear_pending();
        assert!(!pending.exists(), "{pending:?} must not exist yet");

        store.write_pending(Pair::new(3, node(9)), "links = []");
        let written = std::fs::read_to_string(&pending).expect("the pending edit is written");
        assert!(
            written.contains("layout_toml = \"links = []\""),
            "{written}"
        );
        assert!(written.contains("base_revision = 3"), "{written}");
        assert!(
            written.contains(&identity::fingerprint(&node(9))),
            "{written}"
        );

        store.clear_pending();
        assert!(!pending.exists(), "the file went with the slot");
        // And it stays gone: a second clear is what every release path may call.
        store.clear_pending();
        assert!(!pending.exists());
    }

    /// The pending edit restores with the base it was written against, so a stale
    /// edit still conflicts instead of passing a CAS against the current revision.
    #[test]
    fn a_pending_edit_survives_a_restart_with_its_base() {
        let (path, config) = temp_config();
        let store = LayoutStore::new(path.clone(), &config, node(7));
        let base = Pair::new(3, node(9));
        let document = "[[displays]]\nnode = \"self\"\nid = \"panel\"\nlogical = [0.0, 0.0, 1920.0, 1080.0]\nprimary = true\n";
        store.write_pending(base, document);

        // A restart builds a new store from the same file; the slot starts empty.
        let mut restarted = LayoutStore::new(path.clone(), &config, node(7));
        let mut layout = restarted.restored();
        assert!(layout.pending().is_none());
        assert_eq!(
            restarted.restore_pending(&mut layout),
            PendingRestore::Restored
        );
        assert_eq!(layout.pending(), Some(document));
        assert_eq!(layout.pending_base(), Some(base));

        // The id is a function of base and document, so it matches an in-memory hold.
        let mut reference = Layout::restore(Pair::NONE, Pair::NONE);
        reference.hold_pending(base, document.to_owned());
        assert_eq!(layout.pending_with_id(), reference.pending_with_id());
    }

    /// A bare document from an older build has no base: it is kept for a human, never applied.
    #[test]
    fn a_legacy_bare_pending_document_is_kept_and_not_applied() {
        let (path, config) = temp_config();
        let mut store = LayoutStore::new(path.clone(), &config, node(7));
        let pending = store.pending_path();
        std::fs::write(&pending, "links = []").expect("an older build's file");

        let mut layout = store.restored();
        assert_eq!(store.restore_pending(&mut layout), PendingRestore::Legacy);
        assert!(layout.pending().is_none(), "no base was invented");
        assert_eq!(
            std::fs::read_to_string(&pending).expect("the file is kept"),
            "links = []"
        );
    }

    /// A damaged envelope is kept and reported, never guessed into a usable edit.
    #[test]
    fn a_corrupt_pending_envelope_is_kept_and_not_applied() {
        let (path, config) = temp_config();
        let mut store = LayoutStore::new(path.clone(), &config, node(7));
        let pending = store.pending_path();
        std::fs::write(
            &pending,
            "pending_version = 1\nbase_revision = 4\nbase_author = \"not-a-node-id\"\nlayout_toml = \"links = []\"\n",
        )
        .expect("a damaged envelope");

        let mut layout = store.restored();
        assert_eq!(store.restore_pending(&mut layout), PendingRestore::Corrupt);
        assert!(layout.pending().is_none());
        assert!(pending.exists(), "the user's only copy is kept");
    }

    #[test]
    fn zero_revision_with_an_author_is_not_restored() {
        let (path, config) = temp_config();
        let mut store = LayoutStore::new(path, &config, node(7));
        let pending = store.pending_path();
        let text = toml::to_string(&PendingEnvelope {
            pending_version: PENDING_VERSION,
            base_revision: 0,
            base_author: identity::fingerprint(&node(9)),
            layout_toml: "[[displays]]\nnode = \"self\"\nid = \"panel\"\nlogical = [0.0, 0.0, 1920.0, 1080.0]\nprimary = true\n".to_owned(),
        }).expect("valid envelope syntax");
        std::fs::write(&pending, &text).expect("contradictory base");
        let mut layout = store.restored();
        assert_eq!(store.restore_pending(&mut layout), PendingRestore::Corrupt);
        assert!(layout.pending().is_none());
        assert_eq!(std::fs::read_to_string(&pending).expect("retained"), text);
    }

    #[test]
    fn an_unreadable_pending_path_remains_protected_until_removed() {
        let (path, config) = temp_config();
        let mut store = LayoutStore::new(path, &config, node(7));
        let pending = store.pending_path();
        std::fs::create_dir(&pending).expect("unreadable sidecar");
        let mut layout = store.restored();
        assert_eq!(store.restore_pending(&mut layout), PendingRestore::Corrupt);
        assert!(store.pending_needs_manual_resolution());
        store.clear_pending();
        assert!(pending.is_dir(), "the unresolved path must not be deleted");
        std::fs::remove_dir(&pending).expect("manual resolution");
        store.write_pending(Pair::new(2, node(9)), "links = []");
        assert!(!store.pending_needs_manual_resolution());
    }

    /// An unresolved legacy/corrupt sidecar is the user's only copy; neither a new
    /// pending edit nor a discard may replace or delete it until a human moves it away.
    #[test]
    fn an_unresolved_sidecar_survives_new_edits_and_discards() {
        for (label, body) in [
            ("legacy", "links = []"),
            ("corrupt", "pending_version = 1\nbase_revision = 0\n"),
        ] {
            let (path, config) = temp_config();
            let mut store = LayoutStore::new(path, &config, node(7));
            let pending = store.pending_path();
            std::fs::write(&pending, body).expect("the unresolved file");
            let mut layout = store.restored();
            assert_ne!(
                store.restore_pending(&mut layout),
                PendingRestore::Restored,
                "{label}"
            );
            assert!(layout.pending().is_none(), "{label}: no guessed edit");

            // A new edit and a discard both leave the file alone.
            store.write_pending(Pair::new(2, node(9)), "links = []");
            store.clear_pending();
            assert_eq!(
                std::fs::read_to_string(&pending).expect("still the only copy"),
                body,
                "{label}: the unresolved file is untouched"
            );

            // Manual resolution (the file is moved away) re-enables the sidecar.
            std::fs::remove_file(&pending).expect("manual resolution");
            store.write_pending(Pair::new(2, node(9)), "links = []");
            let written = std::fs::read_to_string(&pending).expect("the new edit");
            assert!(written.contains("base_revision = 2"), "{written}");
        }
    }

    /// A restored (trusted) edit is discardable: the slot the node holds is the one the file
    /// describes, so clearing it must remove the file and keep the next load empty.
    #[test]
    fn a_restored_edit_can_be_discarded() {
        let (path, config) = temp_config();
        let store = LayoutStore::new(path.clone(), &config, node(7));
        store.write_pending(Pair::new(3, node(9)), "[[displays]]\nnode = \"self\"\nid = \"panel\"\nlogical = [0.0, 0.0, 1920.0, 1080.0]\nprimary = true\n");
        let pending = store.pending_path();

        let mut restarted = LayoutStore::new(path.clone(), &config, node(7));
        let mut layout = restarted.restored();
        assert_eq!(
            restarted.restore_pending(&mut layout),
            PendingRestore::Restored
        );
        assert_eq!(layout.pending_base(), Some(Pair::new(3, node(9))));
        restarted.clear_pending();
        assert!(!pending.exists(), "the selected edit is gone");

        let mut third = LayoutStore::new(path, &config, node(7));
        let mut restored = third.restored();
        assert_eq!(third.restore_pending(&mut restored), PendingRestore::Empty);
        assert!(restored.pending().is_none());
    }

    /// A stored pair survives a restart: the file is what the next core reads.
    #[test]
    fn the_pair_survives_a_reload() {
        let (path, config) = temp_config();
        // `self_node` is this node, the same one the reload below names; the pair that comes
        // back is the one `observe` wrote, so the identity is only here to resolve `"self"`.
        let mut store = LayoutStore::new(path.clone(), &config, node(7));
        let mut layout = store.restored();
        assert_eq!(layout.applied(), Pair::NONE);

        let outcome = layout.apply_edit(
            &crate::layout::Edit {
                expected: Pair::NONE,
                editor: node(9),
                layout_toml: "links = []".to_owned(),
            },
            node(1),
            true,
            |_| Ok(()),
        );
        assert!(matches!(outcome, crate::layout::EditOutcome::Applied(_)));
        let mut authored = config::TopologyConfig::default();
        authored.map.displays.push(config::DisplayMapConfig {
            node_id: "self".into(),
            display_id: "offline-panel".into(),
            rect: [-20.0, 10.0, 144.0, 81.0],
            size_mode: config::SizeMode::Manual,
            diagonal_inches: Some(24.0),
        });
        authored.map.bridges.push(config::BridgeRuleConfig {
            a: config::BridgeEndpointConfig {
                node_id: "self".into(),
                display_id: "offline-panel".into(),
                edge: config::Edge::Right,
            },
            b: config::BridgeEndpointConfig {
                node_id: config::peer_reference(node(2).as_bytes()),
                display_id: "peer-panel".into(),
                edge: config::Edge::Left,
            },
            decision: config::BridgeDecision::Disabled,
        });
        store.observe(&layout, &authored);

        let reloaded = config::Config::load(&path).expect("the file still parses");
        assert_eq!(reloaded.topology.map, authored.map);
        let restored = LayoutStore::new(path, &reloaded, node(7)).restored();
        assert_eq!(restored.applied(), Pair::new(1, node(1)));
        assert_eq!(restored.max_seen(), Pair::new(1, node(1)));
    }

    /// A hand-edited file whose `max_seen` trails the applied revision cannot lower the floor.
    #[test]
    fn a_hand_edited_floor_is_raised() {
        let (path, mut config) = temp_config();
        config.topology.revision = 5;
        config.topology.author = identity::fingerprint(&node(1));
        config.topology.max_seen_revision = 2;
        config.topology.max_seen_author = identity::fingerprint(&node(2));
        let store = LayoutStore::new(path, &config, node(7));
        assert_eq!(store.restored().max_seen(), Pair::new(5, node(1)));
    }
}
