//! Optional visual commands. The peer selects neither a native window nor its
//! contents. A guide resolves against the active link; a locator requires a lease.
use super::Session;
use crate::gui::Replies;
use geometry::{Edge, NodeId};
use protocol::{
    ipc::{self, gui_frame::Msg},
    wire::{self, screen_cue::Body},
};

const RECEIPT_MS: u64 = 1200;

#[derive(Default)]
pub(super) struct Cues {
    pub(super) agent: bool,
    sequence: u64,
    next_guide: u64,
    next_locator: u64,
    pending: Option<Pending>,
}

enum Client {
    Guides(u64, Replies),
    Locator(Option<(u64, Replies)>),
    Peer {
        request: u64,
        handle: transport::LinkHandle,
    },
}

/// One operation, at most one local worker and one authenticated remote receipt.
struct Pending {
    id: u64,
    until: u64,
    client: Client,
    remote: Option<(NodeId, [u8; 16])>,
    local_result: Option<bool>,
    peer_result: Option<bool>,
}

impl Pending {
    fn complete(self) {
        let local = self.local_result.unwrap_or(false);
        let peer = self.peer_result.unwrap_or(false);
        match self.client {
            Client::Guides(request, out) => guides_reply(&out, request, local, peer),
            Client::Locator(reply) => cursor_reply(reply, local || peer),
            Client::Peer { request, handle } => {
                let _ = handle.send_screen_cue(wire::ScreenCue {
                    id: request,
                    body: Some(Body::Submitted(local)),
                });
            }
        }
    }
}

fn guides_reply(out: &Replies, request: u64, local_submitted: bool, peer_submitted: bool) {
    let _ = out.try_send((
        request,
        Msg::GuideResult(ipc::GuideResult {
            local_submitted,
            peer_submitted,
        }),
    ));
}

fn cursor_reply(reply: Option<(u64, Replies)>, ok: bool) {
    if let Some((id, out)) = reply {
        let _ = out.try_send((
            id,
            Msg::OpResult(ipc::OpResult {
                ok,
                error_code: if ok {
                    String::new()
                } else {
                    "CURSOR_UNAVAILABLE".into()
                },
            }),
        ));
    }
}

impl Cues {
    fn begin(
        &mut self,
        now: u64,
        client: Client,
        remote: Option<(NodeId, [u8; 16])>,
    ) -> &mut Pending {
        self.sequence = self.sequence.wrapping_add(1).max(1);
        self.pending.insert(Pending {
            id: self.sequence,
            until: now + RECEIPT_MS,
            client,
            remote,
            local_result: Some(false),
            peer_result: Some(false),
        })
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.until)
    }

    pub(super) fn agent_lost(&mut self) {
        self.agent = false;
        if let Some(pending) = self.pending.take() {
            pending.complete();
        }
    }
}

impl Session {
    pub(super) fn service_cues(&mut self) {
        let Some(pending) = &self.cues.pending else {
            return;
        };
        let expired = self.now_ms() >= pending.until;
        let disconnected = pending.remote.is_some_and(|(peer, connection)| {
            self.layout_connections.get(&peer) != Some(&connection)
        });
        if expired
            || disconnected
            || (pending.local_result.is_some() && pending.peer_result.is_some())
        {
            let mut pending = self.cues.pending.take().expect("observed pending cue");
            if disconnected {
                pending.peer_result = Some(false);
            }
            pending.complete();
        }
    }

    pub(super) fn mark_result(&mut self, result: ipc::MarkResult) {
        self.service_cues();
        if let Some(pending) = self
            .cues
            .pending
            .as_mut()
            .filter(|p| p.id == result.id && p.local_result.is_none())
        {
            pending.local_result = Some(result.submitted);
        }
    }

    /// Use the same rule for a local mark and a request from the verified owner.
    fn guide(
        &self,
        id: &str,
        revision: u64,
        author: &[u8],
    ) -> Option<(NodeId, bool, ipc::DisplayMark)> {
        let base = self.layout_state.applied();
        if revision == 0
            || base.revision != revision
            || base.author?.as_bytes() != author
            || self.router.focus() != focus_router::FocusState::Local
            || self.game_guard.reason(&self.game_guard_signals).is_some()
        {
            return None;
        }
        let link = self
            .topology
            .as_ref()?
            .links
            .iter()
            .find(|l| l.id.as_str() == id && l.bidirectional)?;
        let from = link.source.node == self.node_id;
        let (here, there) = if from {
            (&link.source, &link.target)
        } else {
            (&link.target, &link.source)
        };
        if here.node != self.node_id || !self.trust.is_trusted(&there.node) {
            return None;
        }
        let edge = match here.edge {
            Edge::Left => ipc::PortalEdge::Left,
            Edge::Right => ipc::PortalEdge::Right,
            Edge::Top => ipc::PortalEdge::Top,
            Edge::Bottom => ipc::PortalEdge::Bottom,
        };
        Some((
            there.node,
            from,
            ipc::DisplayMark {
                display_id: here.display.as_str().to_owned(),
                edge: edge as i32,
                ..Default::default()
            },
        ))
    }

    pub(super) async fn show_guides(&mut self, request: u64, out: Replies, guide: ipc::ShowGuides) {
        self.service_cues();
        let reject = || guides_reply(&out, request, false, false);
        if request == 0
            || self.cues.pending.is_some()
            || !self.router.is_owner()
            || !(0.0..=1.0).contains(&guide.from_fraction)
            || !(0.0..=1.0).contains(&guide.to_fraction)
        {
            return reject();
        }
        let Some((peer, from, mut mark)) =
            self.guide(&guide.link_id, guide.revision, &guide.author)
        else {
            return reject();
        };
        let Some(&connection) = self.layout_connections.get(&peer) else {
            return reject();
        };
        let Some(handle) = self.manager.handle(&peer).await else {
            return reject();
        };
        let (here, there) = if from {
            (guide.from_fraction, guide.to_fraction)
        } else {
            (guide.to_fraction, guide.from_fraction)
        };
        let agent = self.cues.agent;
        let pending = self.cues.begin(
            self.now_ms(),
            Client::Guides(request, out),
            Some((peer, connection)),
        );
        mark.id = pending.id;
        mark.fraction = here;
        if agent && self.agent.try_mark(mark) {
            pending.local_result = None;
        }
        let remote = wire::GuideMark {
            link_id: guide.link_id,
            revision: guide.revision,
            author: guide.author,
            fraction: there,
        };
        if handle
            .send_screen_cue(wire::ScreenCue {
                id: pending.id,
                body: Some(Body::Guide(remote)),
            })
            .is_ok()
        {
            pending.peer_result = None;
        }
    }

    pub(super) async fn find_cursor(&mut self, reply: Option<(u64, Replies)>) {
        self.service_cues();
        if self.cues.pending.is_some() {
            return cursor_reply(reply, false);
        }
        if let Some((peer, lease)) = self.remote_input_lease() {
            let Some(&connection) = self.layout_connections.get(&peer) else {
                return cursor_reply(reply, false);
            };
            let Some(handle) = self.manager.handle(&peer).await else {
                return cursor_reply(reply, false);
            };
            let pending = self.cues.begin(
                self.now_ms(),
                Client::Locator(reply),
                Some((peer, connection)),
            );
            if handle
                .send_screen_cue(wire::ScreenCue {
                    id: pending.id,
                    body: Some(Body::LocateLeaseId(lease.to_vec())),
                })
                .is_ok()
            {
                pending.peer_result = None;
            }
        } else if self.cues.agent
            && matches!(
                self.router.focus(),
                focus_router::FocusState::Local | focus_router::FocusState::Remote
            )
        {
            let pending = self.cues.begin(self.now_ms(), Client::Locator(reply), None);
            if self.agent.try_mark(ipc::DisplayMark {
                id: pending.id,
                locate: true,
                ..Default::default()
            }) {
                pending.local_result = None;
            }
        } else {
            cursor_reply(reply, false);
        }
    }

    pub(super) async fn receive_cue(
        &mut self,
        peer: NodeId,
        connection: [u8; 16],
        cue: wire::ScreenCue,
    ) {
        if self.layout_connections.get(&peer) != Some(&connection) {
            return;
        }
        self.service_cues();
        let Some(body) = cue.body else { return };
        if let Body::Submitted(ok) = body {
            if let Some(pending) = self.cues.pending.as_mut().filter(|p| {
                p.remote == Some((peer, connection)) && p.id == cue.id && p.peer_result.is_none()
            }) {
                pending.peer_result = Some(ok);
            }
            return;
        }
        let now = self.now_ms();
        if self.router.owner() != Some(&peer) || self.cues.pending.is_some() {
            return;
        }
        // Finishing alignment must not suppress a subsequent request to find the pointer.
        let (next, gap) = if matches!(body, Body::Guide(_)) {
            (&mut self.cues.next_guide, 150)
        } else {
            (&mut self.cues.next_locator, 1000)
        };
        if now < *next {
            return;
        }
        *next = now + gap;
        let mark =
            match body {
                Body::Guide(guide) if self.appearance.edge_effects => self
                    .guide(&guide.link_id, guide.revision, &guide.author)
                    .filter(|(other, _, _)| *other == peer)
                    .map(|(_, _, mut local)| {
                        local.fraction = guide.fraction;
                        local
                    }),
                Body::LocateLeaseId(lease)
                    if self.router.focus() == focus_router::FocusState::Remote
                        && self.router.lease().receiver().is_some_and(|r| {
                            r.source == peer && r.lease_id.as_slice() == lease
                        }) =>
                {
                    Some(ipc::DisplayMark {
                        locate: true,
                        ..Default::default()
                    })
                }
                _ => None,
            };
        let Some(handle) = self.manager.handle(&peer).await else {
            return;
        };
        let agent = self.cues.agent;
        let pending = self.cues.begin(
            now,
            Client::Peer {
                request: cue.id,
                handle,
            },
            Some((peer, connection)),
        );
        if let Some(mut mark) = mark.filter(|_| agent) {
            mark.id = pending.id;
            if self.agent.try_mark(mark) {
                pending.local_result = None;
            }
        }
    }
}
