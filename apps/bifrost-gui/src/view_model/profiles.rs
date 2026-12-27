//! Local workspace snapshots. No merge on conflict and no 'apply on sight'.
//! The only shared operation is the same document CAS as the map editor uses.
mod restore;
mod store;

use super::{ipc, node_id_bytes, LocalConfig, Modal, Outcome, Request, ViewModel};
use std::path::PathBuf;
use store::{Book, Entry, Screen, Snapshot};
use ui_text::{text, Key};

#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Name(String),
    Save(String),
    Preview(usize),
    Back,
    Apply,
    Undo,
    AskDelete(usize),
    Delete(usize),
    Dismiss,
}

#[derive(Debug, Clone, PartialEq)]
struct Base {
    revision: u64,
    author: String,
    local: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Preview {
    pub name: String,
    pub before: Snapshot,
    pub target: Snapshot,
    base: Base,
    undo: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Shelf {
    book: Book,
    pub(crate) name: String,
    path: Option<PathBuf>,
    pub(crate) load_error: Option<Key>,
    pub(crate) deleting: Option<usize>,
    pub(crate) preview: Option<Box<Preview>>,
    pending: Option<Box<restore::Pending>>,
    undo: Option<(Base, Snapshot)>,
    last: Vec<Screen>,
    online: bool,
    suggestion: Option<usize>,
}

impl Shelf {
    pub(super) fn load(config: &LocalConfig) -> Self {
        let Some(paths) = &config.paths else {
            return Self::default();
        };
        let path = paths.config_dir().join("profiles.toml");
        let mut shelf = Self::default();
        match Book::load(&path) {
            Ok(book) => {
                shelf.book = book;
                shelf.path = Some(path);
            }
            Err(e) => shelf.load_error = Some(e),
        }
        shelf
    }
    pub fn names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.book.entries.iter().map(|e| e.name.as_str())
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn can_undo(&self) -> bool {
        self.undo.is_some() && !self.busy()
    }
    pub fn suggestion(&self) -> Option<(usize, &str)> {
        let i = self.suggestion?;
        Some((i, &self.book.entries.get(i)?.name))
    }
    pub(crate) fn matches(&self, i: usize) -> bool {
        self.book
            .entries
            .get(i)
            .is_some_and(|p| p.data.screens == self.last)
    }
    pub(super) fn close(&mut self) {
        self.preview = None;
        self.deleting = None;
        self.suggestion = None;
    }
    pub(super) fn disconnected(&mut self) {
        self.close();
        self.pending = None;
        self.undo = None;
        self.last.clear();
    }
}

impl ViewModel {
    fn profile_source(&self) -> Option<&str> {
        let status = self.status.as_ref()?;
        if self.silent
            || !self.gui_has(ipc::GuiFeature::Pointer)
            || !self.gui_has(ipc::GuiFeature::EdgeRules)
            || self.editor.dirty()
            || self.editor.save != Default::default()
            || self.alignment.is_some()
            || status.layout_revision != self.editor.revision
            // Status carries the display fingerprint (four hex digits per
            // group). Only TopologyDoc's canonical id goes into the CAS.
            || !status.layout_author.bytes().filter(|&b| b != b':').eq(self.editor.author.bytes())
            || (self.editor.revision != 0 && config::node_id_from_hex(&self.editor.author).is_none())
            || status.layout_pending_edits != 0
            || self.audio.pending
            || self.audio.dirty
            || status.members.iter().any(|m| m.pointer_trial_s != 0)
            || self.inflight.iter().any(|r| {
                matches!(
                    r.request,
                    Request::Pointer(_) | Request::EdgeRule | Request::UpdateTopology
                )
            })
        {
            return None;
        }
        let local = self.self_node()?;
        if local != status.local_node_id
            || self.editor.nodes.iter().any(|n| {
                n.displays.is_empty()
                    || (n.node_id != local
                        && !status.members.iter().any(|m| m.node_id == n.node_id))
            })
        {
            return None;
        }
        Some(local)
    }

    fn profile_base(&self) -> Option<Base> {
        let local = self.profile_source()?;
        Some(Base {
            revision: self.editor.revision,
            author: self.editor.author.clone(),
            local: local.into(),
        })
    }

    fn screens(&self) -> Vec<Screen> {
        let mut screens: Vec<_> = self
            .editor
            .nodes
            .iter()
            .flat_map(|node| {
                node.displays.iter().map(|d| Screen {
                    node: node.node_id.clone(),
                    id: d.id.clone(),
                    logical: [d.x, d.y, d.w, d.h],
                    primary: d.primary,
                    rotation: d.rotation,
                })
            })
            .collect();
        screens.sort_unstable_by(|a, b| (&a.node, &a.id).cmp(&(&b.node, &b.id)));
        screens
    }

    /// Only control an existing, unmuted local playback session. Neither
    /// the allowlists nor the microphone model are part of this snapshot.
    fn profile_volume(&self, node: &str) -> Option<(u64, u32)> {
        let audio = self
            .audio
            .status
            .as_ref()
            .filter(|s| s.enabled && s.role() == ipc::AudioRole::Listener)?;
        let id = config::node_id_from_hex(node)?;
        let stream = audio.sessions.iter().find(|s| {
            s.peer == id
                && !s.muted
                && s.kind() == ipc::AudioKind::System
                && s.local_role() == ipc::AudioRole::Listener
                && s.state() == ipc::AudioSessionState::Running
        })?;
        Some((audio.revision, stream.gain_percent))
    }

    fn snapshot(&self, base: &Base) -> Option<Snapshot> {
        let status = self.status.as_ref()?;
        let screens = self.screens();
        let mut map = self.current_map();
        // A previous dock may have left dormant rows. Save only what is
        // visible now and merge any still-dormant rows from the live document.
        let visible = |node: &str, id: &str| screens.iter().any(|s| s.node == node && s.id == id);
        map.displays.retain(|d| visible(&d.node_id, &d.display_id));
        map.bridges.retain(|r| {
            [&r.a, &r.b]
                .iter()
                .all(|e| visible(&e.node_id, &e.display_id))
        });
        let mut links = self.editor_links();
        links.retain(|l| applies(l, &screens));
        let mut rules = std::collections::BTreeMap::new();
        for link in &links {
            let view = self.editor.links.iter().find(|v| v.id == link.id)?;
            rules.insert(link.id.clone(), super::layout::saved_policy(view)?);
        }
        let mut pointers = std::collections::BTreeMap::new();
        let mut volume = std::collections::BTreeMap::new();
        for node in self.editor.nodes.iter().filter(|n| n.node_id != base.local) {
            let peer = status.members.iter().find(|m| m.node_id == node.node_id)?;
            pointers.insert(
                peer.node_id.clone(),
                config::PointerProfile::try_from(peer.pointer_profile?).ok()?,
            );
            if let Some((_, gain)) = self.profile_volume(&peer.node_id) {
                volume.insert(peer.node_id.clone(), gain);
            }
        }
        let data = Snapshot {
            screens,
            map,
            links,
            rules,
            pointers,
            preferred: status.owner_node_id.clone(),
            volume,
            appearance: (&self.look).into(),
        };
        data.valid().then_some(data)
    }

    pub(super) fn match_profiles(&mut self) {
        if self.profiles.busy() {
            return;
        }
        if self.profiles.undo.as_ref().is_some_and(|(b, _)| {
            b.revision != self.editor.revision || b.author != self.editor.author
        }) {
            self.profiles.undo = None;
        }
        if self.profiles.book.entries.is_empty() {
            return;
        }
        let current = self.screens();
        let online = self.editor.nodes.iter().all(|n| n.online);
        if current == self.profiles.last && self.profiles.online == online {
            return;
        }
        self.profiles.online = online;
        self.profiles.last = current;
        self.profiles.suggestion = None;
        if self.modal == Some(Modal::Profiles) || !online {
            return;
        }
        let mut candidates = self
            .profiles
            .book
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.data.screens == self.profiles.last);
        if let Some((i, entry)) = candidates.next() {
            if candidates.next().is_none()
                && (entry.data.appearance != (&self.look).into()
                    || entry.data.links != self.editor_links()
                    || !entry.data.same_map(&self.current_map())
                    || self.editor.links.iter().any(|l| {
                        entry
                            .data
                            .rules
                            .get(&l.id)
                            .is_some_and(|r| super::layout::saved_policy(l) != Some(*r))
                    })
                    || self.status.as_ref().is_some_and(|s| {
                        s.members.iter().any(|m| {
                            entry
                                .data
                                .pointers
                                .get(&m.node_id)
                                .is_some_and(|p| Some((*p).into()) != m.pointer_profile)
                        })
                    }))
            {
                self.profiles.suggestion = Some(i);
            }
        }
    }

    pub(crate) fn profile_ready(&self) -> bool {
        !self.profiles.busy() && self.profile_source().is_some()
    }

    pub(super) fn profile_action(&mut self, edit: &Edit) {
        if self.profiles.busy() {
            return;
        }
        self.profiles.suggestion = None;
        if let Err(key) = self.edit_profile(edit) {
            self.set_outcome(Outcome::failed(text(self.look.language, key)));
        }
    }

    fn edit_profile(&mut self, edit: &Edit) -> Result<(), Key> {
        if matches!(edit, Edit::Dismiss) {
            return Ok(());
        }
        if self.profiles.load_error.is_some() {
            return Err(Key::ProfilesUnreadable);
        }
        if let Edit::Name(name) = edit {
            self.profiles.name.clone_from(name);
            return Ok(());
        }
        if matches!(edit, Edit::Back) {
            self.profiles.close();
            self.outcome = None;
            return Ok(());
        }
        if let Edit::AskDelete(i) | Edit::Delete(i) = edit {
            if *i >= self.profiles.book.entries.len() {
                return Err(Key::ProfileBookChanged);
            }
            if matches!(edit, Edit::AskDelete(_)) {
                self.profiles.deleting = Some(*i);
                return Ok(());
            }
            if self.profiles.deleting != Some(*i) {
                return Err(Key::ProfileBookChanged);
            }
            let path = self
                .profiles
                .path
                .as_deref()
                .ok_or(Key::ProfileWriteFailed)?;
            self.profiles.book.change(path, |entries| {
                entries.remove(*i);
            })?;
            self.profiles.close();
            self.outcome = None;
            return Ok(());
        }
        let base = self.profile_base().ok_or(Key::ProfileBusy)?;
        let before = self.snapshot(&base).ok_or(Key::ProfileScreensChanged)?;
        match edit {
            Edit::Save(name) => {
                let name = name.trim();
                if !store::valid_name(name) {
                    return Err(Key::ProfileNameRequired);
                }
                if self.profiles.names().any(|n| n == name) {
                    return Err(Key::ProfileExists);
                }
                if self.profiles.book.entries.len() >= store::MAX {
                    return Err(Key::ProfilesFull);
                }
                let path = self
                    .profiles
                    .path
                    .as_deref()
                    .ok_or(Key::ProfileWriteFailed)?;
                self.profiles.last.clone_from(&before.screens);
                self.profiles.book.change(path, |entries| {
                    entries.push(Entry {
                        name: name.into(),
                        data: before,
                    })
                })?;
                self.profiles.name.clear();
                self.profiles.close();
                self.set_outcome(Outcome::done(text(self.look.language, Key::ProfileSaved)));
            }
            Edit::Preview(_) | Edit::Undo => {
                let (name, target) = match edit {
                    Edit::Preview(i) => {
                        let entry = self
                            .profiles
                            .book
                            .entries
                            .get(*i)
                            .ok_or(Key::ProfileBookChanged)?;
                        (entry.name.clone(), &entry.data)
                    }
                    _ => {
                        let (_, old) = self
                            .profiles
                            .undo
                            .as_ref()
                            .filter(|(at, _)| *at == base)
                            .ok_or(Key::ProfileStale)?;
                        (text(self.look.language, Key::ProfileUndo).into(), old)
                    }
                };
                if target.screens != before.screens
                    || target.pointers.keys().ne(before.pointers.keys())
                {
                    return Err(Key::ProfileScreensChanged);
                }
                self.modal = Some(Modal::Profiles);
                self.appearance_open = false;
                self.outcome = None;
                self.profiles.deleting = None;
                self.profiles.preview = Some(Box::new(Preview {
                    name,
                    before,
                    target: target.clone(),
                    base,
                    undo: matches!(edit, Edit::Undo),
                }));
            }
            Edit::Apply => {
                let preview = self.profiles.preview.take().ok_or(Key::ProfileStale)?;
                if self.modal != Some(Modal::Profiles)
                    || preview.base != base
                    || preview.before != before
                {
                    return Err(Key::ProfileStale);
                }
                self.start_restore(preview)?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn applies(link: &config::LinkConfig, screens: &[Screen]) -> bool {
    [&link.from, &link.to].iter().all(|e| {
        screens.iter().any(|s| {
            e.node.strip_prefix("peer:") == Some(&s.node) && (e.is_auto() || e.display == s.id)
        })
    })
}
