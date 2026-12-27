//! A link offer is still an ordinary, opted-in clipboard transfer. Only the
//! receiving GUI can open a URL, after checking the exact history row with us.
use super::Session;
use bifrost_desktop::web_link::WebLink;
use geometry::NodeId;
use protocol::ipc;
use std::collections::BTreeSet;

const TTL_MS: u64 = 60_000;

#[derive(Default)]
pub(super) struct Reviews {
    supported: BTreeSet<NodeId>,
    pending: Option<Pending>,
}
struct Pending {
    peer: NodeId,
    version: u64,
    hash: [u8; 32],
    entry: u64,
    until: u64,
    applied: bool,
}

impl Reviews {
    pub fn capability(&mut self, peer: NodeId, enabled: bool) {
        if enabled {
            self.supported.insert(peer);
        } else {
            self.supported.remove(&peer);
            self.revoke(peer);
        }
    }
    pub fn revoke(&mut self, peer: NodeId) {
        if self.pending.as_ref().is_some_and(|p| p.peer == peer) {
            self.clear();
        }
    }
    pub fn clear(&mut self) {
        self.pending = None;
    }
    pub fn deadline(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.until)
    }
    pub fn expire(&mut self, now: u64) {
        if self.deadline().is_some_and(|t| t <= now) {
            self.clear();
        }
    }
    pub fn applied(&mut self, peer: NodeId, version: u64, hash: [u8; 32], ok: bool) {
        if let Some(p) = self
            .pending
            .as_mut()
            .filter(|p| p.peer == peer && p.version == version && p.hash == hash)
        {
            if ok {
                p.applied = true;
            } else {
                self.clear();
            }
        }
    }
}

impl Session {
    pub(super) fn review_available(&self, peer: NodeId) -> bool {
        self.reviews.supported.contains(&peer)
            && self.trust.is_trusted(&peer)
            && self.clipboard_follow.peers.get(&peer) == Some(&true)
            && self
                .clipboard_links
                .get(&peer)
                .is_some_and(|link| link.2 && link.5.is_some())
            && self.capabilities.text_clipboard
            && self.clipboard.is_some()
            && self.clipboard_pause.is_none()
    }

    pub(super) fn can_offer_link(&self, peer: NodeId) -> bool {
        self.review_available(peer)
            && self
                .peer_workspace
                .get(&peer)
                .and_then(|i| i.clipboard_enabled)
                == Some(true)
    }

    pub(super) fn remember_link(&mut self, peer: NodeId, version: u64, hash: [u8; 32], entry: u64) {
        if !self.review_available(peer)
            || self
                .clipboard_history
                .text(entry)
                .and_then(WebLink::parse)
                .is_none()
        {
            return;
        }
        self.reviews.pending = Some(Pending {
            peer,
            version,
            hash,
            entry,
            until: self.now_ms().saturating_add(TTL_MS),
            applied: false,
        });
    }

    pub(super) fn review_prompt(&self) -> Option<ipc::LinkReview> {
        let pending = self.reviews.pending.as_ref()?;
        if !pending.applied
            || pending.until <= self.now_ms()
            || !self.review_available(pending.peer)
            || self.clipboard_history.text(pending.entry).is_none()
        {
            return None;
        }
        Some(ipc::LinkReview {
            entry_id: pending.entry,
            peer_node_id: pending.peer.as_bytes().to_vec(),
        })
    }

    pub(super) fn consume_review(&mut self, review: &ipc::LinkReview) -> bool {
        if self.router.focus() != focus_router::FocusState::Local
            || !matches!(self.router.lease(), focus_router::LeaseSlot::Idle)
            || self.review_prompt().as_ref() != Some(review)
        {
            return false;
        }
        self.reviews.clear();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pending(peer: NodeId) -> Reviews {
        let mut reviews = Reviews::default();
        reviews.capability(peer, true);
        reviews.pending = Some(Pending {
            peer,
            entry: 1,
            version: 3,
            hash: [9; 32],
            applied: false,
            until: 100,
        });
        reviews
    }
    #[test]
    fn review_needs_the_exact_native_ack_and_expires_on_time_or_withdrawal() {
        let peer = NodeId::new([1; 32]);
        let other = NodeId::new([2; 32]);
        let mut r = pending(peer);
        r.applied(other, 3, [9; 32], true);
        r.applied(peer, 4, [9; 32], true);
        r.applied(peer, 3, [0; 32], true);
        assert!(!r.pending.as_ref().unwrap().applied);
        r.applied(peer, 3, [9; 32], false);
        assert!(r.pending.is_none());
        let mut r = pending(peer);
        r.applied(peer, 3, [9; 32], true);
        r.expire(99);
        assert!(r.pending.unwrap().applied);
        let mut r = pending(peer);
        r.expire(100);
        assert!(r.pending.is_none());
        let mut r = pending(peer);
        r.capability(peer, false);
        r.capability(peer, true);
        assert!(r.pending.is_none());
    }
}
