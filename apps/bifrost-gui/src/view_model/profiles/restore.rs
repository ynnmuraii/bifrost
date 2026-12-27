//! Do not route a saved workspace through automatic drag/rebase. A conflicting
//! revision is a reason to preview again, never to replay an old document.
use super::{applies, ipc, node_id_bytes, Key, Outcome, Preview, Request, ViewModel};
use ipc::gui_frame::Msg;
use std::{collections::VecDeque, time::Instant};
use ui_text::text;

#[derive(Clone, Debug)]
enum Step {
    Layout,
    ReadLayout,
    ReadBase,
    Edge(String),
    ReadEdges,
    Pointer(String),
    ReadPointers,
    Volume(String),
    ReadVolume,
}

#[derive(Debug, Clone)]
pub(super) struct Pending {
    plan: Box<Preview>,
    waiting: u64,
    steps: VecDeque<Step>,
    confirmed: bool,
    skipped_audio: bool,
}

impl ViewModel {
    pub(super) fn start_restore(&mut self, plan: Box<Preview>) -> Result<(), Key> {
        let mut steps = VecDeque::new();
        let p = &plan.target;
        let old = &plan.before;
        let move_map = !p.same_map(&old.map) || p.links != old.links;
        if move_map {
            if !self.editor.editable {
                return Err(Key::ProfileBusy);
            }
            steps.extend([Step::Layout, Step::ReadLayout, Step::ReadBase]);
        }
        for (link, rule) in &p.rules {
            if !move_map && old.rules.get(link) == Some(rule) {
                continue;
            }
            if rule.mode == config::edge::Mode::Shortcut
                && !self.status.as_ref().is_some_and(|s| {
                    s.hotkeys.iter().any(|b| {
                        b.action == ipc::HotkeyAction::ArmEdge as i32
                            && b.available
                            && !b.chord.is_empty()
                    })
                })
            {
                return Err(Key::EdgeNeedsKey);
            }
            steps.push_back(Step::Edge(link.clone()));
        }
        if matches!(steps.back(), Some(Step::Edge(_))) {
            steps.push_back(Step::ReadEdges);
        }
        for (node, pointer) in &p.pointers {
            if old.pointers.get(node) != Some(pointer) {
                steps.push_back(Step::Pointer(node.clone()));
            }
        }
        if matches!(steps.back(), Some(Step::Pointer(_))) {
            steps.push_back(Step::ReadPointers);
        }
        let mut skipped_audio = false;
        for (node, volume) in &p.volume {
            match old.volume.get(node) {
                None => skipped_audio = true,
                Some(current) if volume != current => {
                    steps.extend([Step::Volume(node.clone()), Step::ReadVolume])
                }
                _ => {}
            }
        }
        let mut job = Box::new(Pending {
            plan,
            waiting: 0,
            steps,
            confirmed: false,
            skipped_audio,
        });
        self.outcome = None;
        self.restore_next(&mut job)?;
        if job.waiting != 0 {
            self.profiles.pending = Some(job);
        }
        Ok(())
    }

    fn profile_layout(&self, plan: &Preview) -> Result<Msg, Key> {
        let p = &plan.target;
        let mut links = p.links.clone();
        links.extend(
            self.editor_links()
                .into_iter()
                .filter(|l| !applies(l, &p.screens)),
        );
        // Never import a revision, display manifest or forgotten list from disk.
        let mut document = self.topology_with(links);
        let visible = |node: &str, id: &str| p.screens.iter().any(|s| s.node == node && s.id == id);
        document
            .map
            .displays
            .retain(|d| !visible(&d.node_id, &d.display_id));
        document.map.displays.extend_from_slice(&p.map.displays);
        document.map.bridges.retain(|r| {
            [&r.a, &r.b]
                .iter()
                .any(|e| !visible(&e.node_id, &e.display_id))
        });
        document.map.bridges.extend_from_slice(&p.map.bridges);
        document
            .validate()
            .map_err(|_| Key::ProfileScreensChanged)?;
        let layout_toml = toml::to_string(&document)
            .map_err(|_| Key::ProfileWriteFailed)?
            .into_bytes();
        if layout_toml.len() > protocol::limits::MAX_FRAME_IPC - 256 {
            return Err(Key::ProfileTooLarge);
        }
        Ok(Msg::UpdateTopology(ipc::UpdateTopology {
            layout_toml,
            expected_revision: plan.base.revision,
            expected_author: node_id_bytes(&plan.base.author),
        }))
    }

    fn restore_next(&mut self, job: &mut Pending) -> Result<(), Key> {
        job.waiting = 0;
        let plan = &job.plan;
        let p = &plan.target;
        // Wait for both halves of a just-acknowledged revision before using
        // it as an edge-rule base. Every later mutation checks that same pair.
        if !matches!(job.steps.front(), Some(Step::ReadLayout | Step::ReadBase))
            && (self.profile_base().as_ref() != Some(&plan.base) || self.screens() != p.screens)
        {
            return Err(Key::ProfileStale);
        }
        let message = loop {
            break match job.steps.front() {
                Some(Step::Layout) => self.profile_layout(plan)?,
                Some(Step::ReadEdges | Step::ReadLayout) => Msg::GetTopology(ipc::GetTopology {}),
                Some(Step::ReadPointers | Step::ReadBase) => Msg::GetStatus(ipc::GetStatus {}),
                Some(Step::ReadVolume) => Msg::GetAudioStatus(ipc::GetAudioStatus {}),
                Some(Step::Edge(id)) => {
                    let policy = p.rules[id];
                    let current = self
                        .editor
                        .links
                        .iter()
                        .find(|l| l.id == *id)
                        .ok_or(Key::ProfileStale)?;
                    if crate::view_model::layout::saved_policy(current).ok_or(Key::ProfileStale)?
                        == policy
                    {
                        job.steps.pop_front();
                        continue;
                    }
                    Msg::SetEdgeRule(ipc::SetEdgeRule {
                        link_id: id.clone(),
                        revision: plan.base.revision,
                        author: node_id_bytes(&plan.base.author),
                        policy: Some(policy.into()),
                    })
                }
                Some(Step::Pointer(node)) => Msg::SetPointer(ipc::SetPointer {
                    peer_node_id: node_id_bytes(node),
                    operation: ipc::PointerOperation::Save as i32,
                    profile: Some(p.pointers[node].into()),
                }),
                Some(Step::Volume(node)) => {
                    let Some((revision, current)) = self.profile_volume(node) else {
                        return Err(Key::ProfileStale);
                    };
                    if plan.before.volume.get(node) != Some(&current) {
                        return Err(Key::ProfileStale);
                    }
                    Msg::SetAudioPeerGain(ipc::SetAudioPeerGain {
                        peer_node_id: node_id_bytes(node),
                        gain_percent: p.volume[node],
                        muted: false,
                        expected_revision: revision,
                    })
                }
                None => {
                    let current = self.snapshot(&plan.base).ok_or(Key::ProfileStale)?;
                    if !p.same_map(&current.map)
                        || current.links != p.links
                        || current.rules != p.rules
                        || current.pointers != p.pointers
                        || p.volume.iter().any(|(node, value)| {
                            plan.before.volume.contains_key(node)
                                && current.volume.get(node) != Some(value)
                        })
                    {
                        return Err(Key::ProfileStale);
                    }
                    p.appearance.restore(&mut self.look);
                    self.settings.pointer = None;
                    self.profiles.undo =
                        (!plan.undo).then(|| (plan.base.clone(), plan.before.clone()));
                    let key = if job.skipped_audio {
                        Key::ProfileAudioSkipped
                    } else {
                        Key::ProfileApplied
                    };
                    self.set_outcome(Outcome::done(text(self.look.language, key)));
                    return Ok(());
                }
            };
        };
        job.waiting = self.begin_request(Request::Profile, Instant::now());
        self.outgoing.push((job.waiting, message));
        Ok(())
    }

    pub(in crate::view_model) fn profile_reply(&mut self, id: u64, message: Msg) {
        let Some(mut job) = self.profiles.pending.take() else {
            return;
        };
        if id != job.waiting {
            self.profiles.pending = Some(job);
            return;
        }
        let result = match (job.steps.pop_front(), message) {
            (Some(Step::ReadLayout | Step::ReadEdges), Msg::TopologyDoc(doc)) => {
                self.apply_topology(doc);
                Ok(())
            }
            (Some(Step::ReadBase), Msg::Status(s)) => {
                self.apply_status(s);
                self.profile_base()
                    .filter(|b| {
                        b.local == job.plan.base.local
                            && b.revision > job.plan.base.revision
                            && self
                                .editor_links()
                                .into_iter()
                                .filter(|l| applies(l, &job.plan.target.screens))
                                .eq(job.plan.target.links.iter().cloned())
                            && job
                                .plan
                                .target
                                .map
                                .displays
                                .iter()
                                .all(|d| self.editor.applied_map.displays.contains(d))
                            && job
                                .plan
                                .target
                                .map
                                .bridges
                                .iter()
                                .all(|r| self.editor.applied_map.bridges.contains(r))
                    })
                    .map(|b| job.plan.base = b)
                    .ok_or(Key::ProfileStale)
            }
            (Some(Step::ReadPointers), Msg::Status(s)) => {
                self.apply_status(s);
                Ok(())
            }
            (Some(Step::ReadVolume), Msg::AudioStatus(s)) => {
                self.apply_audio_status(id, s);
                Ok(())
            }
            (
                Some(Step::Layout | Step::Edge(_) | Step::Pointer(_) | Step::Volume(_)),
                Msg::OpResult(result),
            ) if result.ok => {
                job.confirmed = true;
                Ok(())
            }
            (_, Msg::OpResult(result)) if result.error_code == "LAYOUT_CONFLICT" => {
                Err(Key::ProfileStale)
            }
            _ => Err(Key::ProfileWriteFailed),
        }
        .and_then(|_| self.restore_next(&mut job));
        match result {
            Ok(()) if job.waiting != 0 => self.profiles.pending = Some(job),
            Ok(()) => {}
            Err(mut key) => {
                if job.confirmed {
                    key = Key::ProfilePartial;
                    self.profiles.undo = Some((job.plan.base, job.plan.before));
                    self.profiles.suggestion = None;
                    for (request, message) in [
                        (Request::GetTopology, Msg::GetTopology(ipc::GetTopology {})),
                        (Request::GetStatus, Msg::GetStatus(ipc::GetStatus {})),
                    ] {
                        let id = self.begin_request(request, Instant::now());
                        self.outgoing.push((id, message));
                    }
                }
                self.set_outcome(Outcome::failed(text(self.look.language, key)));
            }
        }
    }

    pub(in crate::view_model) fn check_profile_deadline(&mut self, now: Instant) {
        if let Some(job) = &self.profiles.pending {
            if !self
                .inflight
                .iter()
                .any(|r| r.id == job.waiting && now < r.deadline)
            {
                self.take_inflight(job.waiting);
                self.profiles.pending = None;
                self.set_outcome(Outcome::failed(text(
                    self.look.language,
                    Key::ProfilePartial,
                )));
            }
        }
    }
}
