//! A trial overlays only the owner's motion resolver. No replicated or persisted
//! topology changes until the originating GUI confirms a completed round trip.

use focus_router as fr;
use geometry::{NodeId, Segment, Topology};
use protocol::ipc::{self, gui_frame::Msg, TrialStage};

use super::{Handled, LayoutSource, Session};
use crate::{gui::Replies, layout::Pair};

const TRIAL_MS: u64 = 60_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Walk {
    Ready,
    Leaving(fr::LeaseId),
    Away(fr::LeaseId),
    Returning(fr::LeaseId),
    Confirmed,
}

pub(super) struct Trial {
    // None observes the existing route. It cannot be turned into a layout edit.
    pub(super) topology: Option<Topology>,
    pub(super) until: u64,
    base: Pair,
    index: usize,
    peer: NodeId,
    generation: [u8; 16],
    owner_serial: u64,
    client: [u8; 16],
    out: Replies,
    id: u64,
    walk: Walk,
}

impl Trial {
    fn progress(&self, stage: TrialStage, now: u64) -> Msg {
        Msg::TransitionProgress(ipc::TransitionProgress {
            trial_id: self.id,
            stage: stage as i32,
            remaining_ms: self.until.saturating_sub(now) as u32,
        })
    }

    fn report(&self, stage: TrialStage, now: u64) {
        let _ = self.out.try_send((0, self.progress(stage, now)));
    }

    fn document(&self, current: &config::TopologyConfig) -> Result<String, &'static str> {
        let tested = &self.topology.as_ref().ok_or("BAD_REQUEST")?.links[self.index];
        let mut edited = current.clone();
        let authored = edited
            .links
            .iter_mut()
            .find(|link| link.id == tested.id.as_str())
            .ok_or("LAYOUT_CONFLICT")?;
        for (end, live) in [
            (&mut authored.from, &tested.source),
            (&mut authored.to, &tested.target),
        ] {
            end.display = live.display.as_str().to_owned();
            end.start = live.segment.start;
            end.end = live.segment.end;
        }
        toml::to_string(&edited).map_err(|_| "INVALID_TOPOLOGY")
    }
}

/// The two edges, nodes and displays are fixed by the live link, not by GUI strings.
fn preview(
    topology: &Topology,
    local: NodeId,
    request: &ipc::TryTransition,
) -> Result<(Option<Topology>, usize, NodeId), &'static str> {
    let (index, link) = topology
        .links
        .iter()
        .enumerate()
        .find(|(_, link)| link.id.as_str() == request.link_id && link.bidirectional)
        .ok_or("TRIAL_NO_LINK")?;
    let peer = if link.source.node == local {
        link.target.node
    } else if link.target.node == local {
        link.source.node
    } else {
        return Err("TRIAL_NO_LINK");
    };
    if request.observe_only {
        if request.from.is_some() || request.to.is_some() {
            return Err("BAD_REQUEST");
        }
        return Ok((None, index, peer));
    }
    let span = |end: &geometry::Endpoint, span: Option<&ipc::TrialSpan>| {
        let span = span.ok_or("BAD_REQUEST")?;
        let display = topology
            .display(&end.node, &end.display)
            .ok_or("TRIAL_NO_LINK")?;
        let len = display.edge_length(end.edge);
        let segment = Segment::new(span.start, span.end);
        if end.display.as_str() != span.display_id
            || !segment.is_valid(len)
            || span.start < 0.0
            || span.end > len
            || segment.len() + 1e-6 < (len * 0.02).max(32.0)
        {
            return Err("TRIAL_SPAN");
        }
        Ok(segment)
    };
    let from = span(&link.source, request.from.as_ref())?;
    let to = span(&link.target, request.to.as_ref())?;
    let mut trial = topology.clone();
    trial.links[index].source.segment = from;
    trial.links[index].target.segment = to;
    geometry::validate_topology(&trial).map_err(|_| "TRIAL_SPAN")?;
    Ok((Some(trial), index, peer))
}

impl Session {
    pub(super) fn routing_topology(&self) -> Option<&Topology> {
        self.trial
            .as_ref()
            .and_then(|trial| trial.topology.as_ref())
            .or(self.topology.as_ref())
    }

    pub(super) fn start_trial(
        &mut self,
        id: u64,
        client: [u8; 16],
        out: &Replies,
        request: ipc::TryTransition,
    ) -> Msg {
        self.service_trial();
        match self.prepare_trial(id, client, out, &request) {
            Ok(trial) => {
                let ready = trial.progress(TrialStage::Ready, self.now_ms());
                if trial.topology.is_some() {
                    self.edges.cancel();
                }
                self.trial = Some(Box::new(trial));
                ready
            }
            Err(code) => Msg::OpResult(ipc::OpResult {
                ok: false,
                error_code: code.into(),
            }),
        }
    }

    fn prepare_trial(
        &self,
        id: u64,
        client: [u8; 16],
        out: &Replies,
        request: &ipc::TryTransition,
    ) -> Result<Trial, &'static str> {
        if id == 0 || out.is_closed() {
            return Err("BAD_REQUEST");
        }
        if self.trial.is_some() {
            return Err("TRIAL_BUSY");
        }
        if !self.router.is_owner()
            || !self.router.can_be_source()
            || self.router.focus() != fr::FocusState::Local
            || self.layout_editing_disabled.is_some()
            || self.edges.remaining_minutes(self.now_ms()) > 0
            || self.game_guard.reason(&self.game_guard_signals).is_some()
        {
            return Err("TRIAL_BLOCKED");
        }
        let base = self.layout_state.applied();
        if base.revision != request.expected_revision
            || base
                .author
                .is_none_or(|a| a.as_bytes() != request.expected_author.as_slice())
        {
            return Err("LAYOUT_CONFLICT");
        }
        if !self
            .layout
            .links
            .iter()
            .any(|link| link.id == request.link_id)
        {
            return Err("TRIAL_NO_LINK");
        }
        let (topology, index, peer) = preview(
            self.topology.as_ref().ok_or("TRIAL_NO_LINK")?,
            self.node_id,
            request,
        )?;
        let generation = *self.link_generations.get(&peer).ok_or("TRIAL_NO_LINK")?;
        Ok(Trial {
            topology,
            index,
            peer,
            generation,
            base,
            owner_serial: self.router.ownership().serial(),
            until: self.now_ms().saturating_add(TRIAL_MS),
            id,
            client,
            out: out.clone(),
            walk: Walk::Ready,
        })
    }

    pub(super) async fn finish_trial(
        &mut self,
        client: [u8; 16],
        request: ipc::FinishTransition,
    ) -> Result<Option<Handled>, &'static str> {
        self.service_trial();
        let trial = self
            .trial
            .as_ref()
            .filter(|trial| trial.client == client && trial.id == request.trial_id)
            .ok_or("TRIAL_ENDED")?;
        if !request.keep {
            if trial.topology.is_some() {
                self.edges.cancel();
            }
            self.trial = None;
            return Ok(None);
        }
        if trial.topology.is_none() {
            return Err("BAD_REQUEST");
        }
        if trial.walk != Walk::Confirmed || self.router.focus() != fr::FocusState::Local {
            return Err("TRIAL_NOT_RETURNED");
        }
        self.edges.cancel();
        let trial = self.trial.take().expect("matched trial");
        let text = trial.document(&self.layout)?;
        Ok(Some(
            self.layout_edit_document(text, trial.base, LayoutSource::local("gui", client))
                .await,
        ))
    }

    /// Called only from an actual edge resolution, after the FSM has accepted the request.
    pub(super) fn trial_departure(&mut self, index: usize) {
        let Some(trial) = &mut self.trial else { return };
        if let Some(lease) = self.router.lease().source() {
            if trial.index == index
                && lease.peer == trial.peer
                && lease.state == fr::SourceState::Preparing
            {
                trial.walk = Walk::Leaving(lease.lease_id);
            }
        }
    }

    pub(super) fn trial_return(&mut self, index: usize) {
        let Some(trial) = &mut self.trial else { return };
        if let Some(lease) = self.router.lease().source() {
            if trial.index == index
                && trial.walk == Walk::Away(lease.lease_id)
                && lease.state == fr::SourceState::Releasing
            {
                trial.walk = Walk::Returning(lease.lease_id);
            }
        }
    }

    pub(super) fn observe_trial_input(&mut self, input: &fr::Input, now: u64) {
        match input {
            fr::Input::Local(fr::LocalInput::SuspendOrLock) => self.interrupt_trial(),
            fr::Input::Net {
                from,
                message: fr::Message::LeaveAck { lease_id },
            } => {
                if let Some(trial) = &mut self.trial {
                    if trial.peer == *from
                        && trial.walk == Walk::Returning(*lease_id)
                        && now < trial.until
                        && self.router.lease().source().is_some_and(|s| {
                            s.peer == *from
                                && s.lease_id == *lease_id
                                && s.state == fr::SourceState::Releasing
                        })
                    {
                        trial.walk = Walk::Confirmed;
                        if trial.topology.is_some() {
                            trial.report(TrialStage::Returned, now);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn interrupt_trial(&mut self) {
        self.edges.cancel();
        if let Some(trial) = self.trial.take() {
            trial.report(TrialStage::Interrupted, self.now_ms());
        }
    }

    pub(super) fn service_trial(&mut self) {
        if self.trial.is_none() {
            return;
        }
        let now = self.now_ms();
        let trial = self.trial.as_mut().expect("active trial");
        if now >= trial.until {
            trial.report(TrialStage::Expired, now);
            if trial.topology.is_some() {
                self.edges.cancel();
            }
            self.trial = None;
            return;
        }
        if trial.out.is_closed()
            || !self.router.is_owner()
            || self.router.ownership().serial() != trial.owner_serial
            || self.layout_state.applied() != trial.base
            || self.layout_editing_disabled.is_some()
            || self.link_generations.get(&trial.peer) != Some(&trial.generation)
            || self.router.focus() == fr::FocusState::Blocked
        {
            self.interrupt_trial();
            return;
        }
        match trial.walk {
            Walk::Confirmed
                if trial.topology.is_none() && self.router.focus() == fr::FocusState::Local =>
            {
                trial.report(TrialStage::Returned, now);
                self.trial = None;
            }
            Walk::Leaving(id)
                if self
                    .router
                    .lease()
                    .source()
                    .is_some_and(|s| s.lease_id == id && s.state == fr::SourceState::Remote) =>
            {
                trial.walk = Walk::Away(id);
                trial.report(TrialStage::Away, now);
            }
            // A timeout, emergency release or explicit switch does not prove a return crossing.
            Walk::Away(_) | Walk::Returning(_) | Walk::Leaving(_)
                if self.router.focus() == fr::FocusState::Local =>
            {
                trial.walk = Walk::Ready;
                trial.report(TrialStage::Ready, now);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geometry::{
        Display, Edge, Endpoint, NodeDisplays, Position, Rect, Rotation, Scale, TransitionLink,
    };

    fn pair(local: NodeId, peer: NodeId) -> Topology {
        let bounds = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let display = Display {
            id: "panel".into(),
            logical_bounds: bounds,
            native_bounds: Some(bounds),
            rotation: Rotation::Deg0,
            scale: Scale::ONE,
            primary: true,
        };
        Topology::new(
            4,
            local,
            vec![
                NodeDisplays::new(local, vec![display.clone()], true),
                NodeDisplays::new(peer, vec![display], true),
            ],
            vec![TransitionLink::new(
                "desk",
                Endpoint::new(local, "panel", Edge::Right, Segment::new(0.0, 1080.0)),
                Endpoint::new(peer, "panel", Edge::Left, Segment::new(0.0, 1080.0)),
                true,
            )],
        )
    }

    fn request() -> ipc::TryTransition {
        let span = |start, end| {
            Some(ipc::TrialSpan {
                display_id: "panel".into(),
                start,
                end,
            })
        };
        ipc::TryTransition {
            link_id: "desk".into(),
            from: span(650.0, 1080.0),
            to: span(0.0, 604.6875),
            ..Default::default()
        }
    }

    #[test]
    fn observing_an_existing_crossing_neither_substitutes_spans_nor_accepts_an_unrelated_peer() {
        let (a, b) = (NodeId::new([1; 32]), NodeId::new([2; 32]));
        let source = pair(a, b);
        let mut observe = ipc::TryTransition {
            observe_only: true,
            link_id: "desk".into(),
            ..Default::default()
        };
        assert_eq!(preview(&source, b, &observe), Ok((None, 0, a)));
        assert_eq!(
            preview(&source, NodeId::new([3; 32]), &observe),
            Err("TRIAL_NO_LINK")
        );
        observe.from = request().from;
        assert_eq!(preview(&source, a, &observe), Err("BAD_REQUEST"));
    }

    #[test]
    fn only_the_owner_endpoints_are_adjusted_and_the_real_resolver_maps_both_directions() {
        let (a, b) = (NodeId::new([1; 32]), NodeId::new([2; 32]));
        let original = pair(a, b);
        let (Some(live), _, _) = preview(&original, a, &request()).unwrap() else {
            panic!("a span trial must have an overlay");
        };
        let outside = Position::new("panel", 1920.0, 300.0);
        assert!(geometry::resolve_transition(&original, &a, &outside).is_some());
        assert!(geometry::resolve_transition(&live, &a, &outside).is_none());
        let next = geometry::resolve_transition(&live, &a, &Position::new("panel", 1920.0, 810.0))
            .unwrap();
        assert_eq!(next.target.node, b);
        assert!((next.target_position.y - 225.0).abs() < 1e-6);
        let back =
            geometry::resolve_transition(&live, &b, &Position::new("panel", 0.0, 225.0)).unwrap();
        assert!((back.target_position.y - 810.0).abs() < 1e-6);
        assert!(preview(&original, NodeId::new([3; 32]), &request()).is_err());
        let mut bad = request();
        bad.to.as_mut().unwrap().display_id = "other".into();
        assert!(preview(&original, a, &bad).is_err());
        for bound in [f64::INFINITY, f64::NAN, -1.0, 0.0, 1.0, 1080.1] {
            bad = request();
            bad.to.as_mut().unwrap().end = bound;
            assert!(preview(&original, a, &bad).is_err());
        }
    }

    #[tokio::test]
    async fn expiry_window_loss_and_link_replacement_restore_the_original_without_a_save() {
        let mut fixture = super::super::test_support::build_coordinator("alignment").await;
        let s = &mut fixture.session;
        let peer = NodeId::new([2; 32]);
        let original = pair(s.node_id, peer);
        s.topology = Some(original.clone());
        let base = s.layout_state.applied();
        for case in 0..3 {
            let (out, mut replies) = Replies::channel(3);
            s.link_generations.insert(peer, [4; 16]);
            s.trial = Some(Box::new(Trial {
                topology: preview(&original, s.node_id, &request()).unwrap().0,
                index: 0,
                peer,
                generation: [4; 16],
                out,
                client: [1; 16],
                id: 5,
                walk: Walk::Ready,
                base,
                owner_serial: s.router.ownership().serial(),
                until: s.now_ms() + TRIAL_MS,
            }));
            assert_ne!(s.routing_topology(), Some(&original));
            match case {
                0 => s.trial.as_mut().unwrap().until = s.now_ms(),
                1 => replies.close(),
                _ => {
                    s.link_generations.insert(peer, [5; 16]);
                }
            }
            s.service_trial();
            assert_eq!(s.routing_topology(), Some(&original));
            assert_eq!(s.layout_state.applied(), base);
            if case != 1 {
                let expected = if case == 0 {
                    TrialStage::Expired
                } else {
                    TrialStage::Interrupted
                };
                assert!(
                    matches!(replies.try_recv(),Ok((0,Msg::TransitionProgress(p))) if p.stage()==expected && p.trial_id==5)
                );
            }
        }
        fixture.close().await;
    }
}
