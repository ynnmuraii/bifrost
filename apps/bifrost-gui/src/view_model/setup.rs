//! A guide is local to this window. A discovery hint, an accepted request and
//! a pairing answer are not a successful pairing. A focus change is not a walk.

use std::time::{Duration, Instant};

use protocol::ipc::{self, gui_frame::Msg, TrialStage};
use ui_text::{text, Key};

use super::{node_id_bytes, Outcome, Request, Side, ViewModel};

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Guide {
    pub page: Page,
    /// From the SAS prompt, never a peer name, address or discovery hint.
    pub peer: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Page {
    #[default]
    Find,
    Manual,
    Place,
    Placed(Side),
    Check {
        id: u64,
        side: Side,
        stage: TrialStage,
        until: Instant,
    },
    Done(Side),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Manual(bool),
    Reposition,
    Check(String),
    Close,
}

impl Guide {
    pub(super) fn identify(&mut self, fingerprint: &str) {
        let peer = fingerprint.replace(':', "");
        self.peer = if peer.len() == 64 && peer.bytes().all(|c| c.is_ascii_hexdigit()) {
            peer.to_ascii_lowercase()
        } else {
            String::new()
        };
    }
}

impl ViewModel {
    pub(crate) fn active_guide(&self) -> Option<&Guide> {
        self.pairing
            .guide
            .as_deref()
            .filter(|_| self.connection.is_connected() && self.workspace().is_some())
    }

    pub(super) fn first_pair(&mut self) {
        let Some(workspace) = self.workspace() else {
            return;
        };
        if workspace.peers().next().is_none() {
            let mut guide = Guide::default();
            if let Some(prompt) = &self.pairing.prompt {
                guide.identify(&prompt.peer_fingerprint);
            }
            self.pairing.guide = Some(Box::new(guide));
            self.pairing.expanded = true;
        }
    }

    pub(super) fn setup_verdict(&mut self, paired: bool, correlated: bool) {
        let Some(guide) = &mut self.pairing.guide else {
            return;
        };
        if !matches!(guide.page, Page::Find | Page::Manual) {
            return;
        }
        if !paired {
            guide.peer.clear();
            return;
        }
        if correlated && !guide.peer.is_empty() {
            guide.page = Page::Place;
        } else {
            // Legacy results remain visible in the ordinary dock. No inferred identity.
            self.pairing.guide = None;
        }
    }

    pub(crate) fn edge_for(&self, link: &ipc::LinkView) -> Option<(Side, &str)> {
        let local = self.workspace()?.local_id()?;
        let (a, b) = link.from.as_ref().zip(link.to.as_ref())?;
        let (here, there) = if a.node_id == local {
            (a, b)
        } else if b.node_id == local {
            (b, a)
        } else {
            return None;
        };
        let peer = self
            .status
            .as_ref()?
            .members
            .iter()
            .find(|peer| peer.online && peer.node_id == there.node_id)?;
        let edge = config::Edge::parse(&here.edge).ok()?;
        Some((
            Side::ALL.into_iter().find(|s| s.edges().0 == edge)?,
            &peer.node_id,
        ))
    }

    pub(crate) fn can_check(&self, link: &ipc::LinkView) -> bool {
        let Some(ws) = self.workspace() else {
            return false;
        };
        self.gui_has(ipc::GuiFeature::CheckCrossing)
            && ws.0.focus == "LOCAL"
            && ws.0.edge_pause_minutes == 0
            && ws.0.game_guard_reason.is_empty()
            && !ws.needs_attention()
            && self.alignment.is_none()
            && self.editor.editable
            && !self.editor.dirty()
            && self.editor.save == super::Save::default()
            && link.active
            && link.bidirectional
            && !link.disabled
            && !link.policy.as_ref().is_some_and(|p| p.mode == "blocked")
            && self
                .edge_for(link)
                .is_some_and(|(_, peer)| ws.can_switch(peer))
    }

    pub(super) fn edit_setup(&mut self, edit: &Edit) {
        match edit {
            Edit::Manual(manual) => {
                if let Some(guide) = self
                    .pairing
                    .guide
                    .as_mut()
                    .filter(|g| matches!(g.page, Page::Find | Page::Manual))
                {
                    guide.page = if *manual { Page::Manual } else { Page::Find };
                }
            }
            Edit::Reposition => {
                if let Some(guide) = self
                    .pairing
                    .guide
                    .as_mut()
                    .filter(|g| matches!(g.page, Page::Placed(_)))
                {
                    guide.page = Page::Place;
                }
            }
            Edit::Check(link_id) => {
                let Some(link) = self
                    .editor
                    .links
                    .iter()
                    .find(|l| l.id == *link_id && self.can_check(l))
                else {
                    return;
                };
                let Some((side, peer)) = self.edge_for(link) else {
                    return;
                };
                if let Some(guide) = self.pairing.guide.as_ref() {
                    if guide.peer != peer || guide.page != Page::Placed(side) {
                        return;
                    }
                }
                let peer = peer.to_owned();
                let now = Instant::now();
                let id = self.begin_request(Request::CheckCrossing, now);
                self.outgoing.push((
                    id,
                    Msg::TryTransition(ipc::TryTransition {
                        link_id: link_id.clone(),
                        expected_revision: self.editor.revision,
                        expected_author: node_id_bytes(&self.editor.author),
                        observe_only: true,
                        ..Default::default()
                    }),
                ));
                self.pairing.guide = Some(Box::new(Guide {
                    peer,
                    page: Page::Check {
                        id,
                        side,
                        stage: TrialStage::Unspecified,
                        until: now + super::REQUEST_TIMEOUT,
                    },
                }));
                self.outcome = None;
            }
            Edit::Close => {
                if let Some(Guide {
                    page: Page::Check { id: trial_id, .. },
                    ..
                }) = self.pairing.guide.take().map(|g| *g)
                {
                    let id = self.begin_request(Request::CheckCrossing, Instant::now());
                    self.outgoing.push((
                        id,
                        Msg::FinishTransition(ipc::FinishTransition {
                            trial_id,
                            keep: false,
                        }),
                    ));
                }
                self.settings.first_run = false;
                self.pairing.expanded = self.pairing.prompt.is_some()
                    || self.pairing.window.is_some()
                    || self.incoming_pair_request.is_some()
                    || self
                        .outgoing_pair_request
                        .as_ref()
                        .is_some_and(|r| r.state == "waiting")
                    || self.pairing.dialing;
                self.pairing.paired = None;
            }
        }
    }

    pub(super) fn check_progress(&mut self, progress: &ipc::TransitionProgress) -> bool {
        let Some(guide) = &mut self.pairing.guide else {
            return false;
        };
        let Page::Check {
            id, side, stage, ..
        } = guide.page
        else {
            return false;
        };
        if id != progress.trial_id {
            return false;
        }
        let next = progress.stage();
        match next {
            TrialStage::Returned if stage == TrialStage::Away => guide.page = Page::Done(side),
            TrialStage::Ready | TrialStage::Away => {
                guide.page = Page::Check {
                    id,
                    side,
                    stage: next,
                    until: Instant::now() + Duration::from_millis(progress.remaining_ms.into()),
                }
            }
            _ => {
                self.check_failed(
                    id,
                    if next == TrialStage::Expired {
                        Key::TrialExpired
                    } else {
                        Key::TrialEnded
                    },
                );
            }
        }
        true
    }

    pub(super) fn check_failed(&mut self, request_id: u64, key: Key) {
        let Some(guide) = &mut self.pairing.guide else {
            return;
        };
        if let Page::Check { id, side, .. } = guide.page {
            if id == request_id {
                guide.page = Page::Placed(side);
                self.set_outcome(Outcome::failed(text(self.look.language, key)));
            }
        }
    }
}
