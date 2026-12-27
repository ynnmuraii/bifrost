//! Per-peer failed transition cooldowns; pointer hysteresis is enforced by the session.
use geometry::NodeId;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct TransitionRetry {
    failures: BTreeMap<NodeId, Failure>,
}
struct Failure {
    step: usize,
    until_ms: u64,
    reason: String,
}
impl TransitionRetry {
    pub(super) fn blocked(&self, peer: &NodeId, now_ms: u64) -> bool {
        self.failures
            .get(peer)
            .is_some_and(|failure| now_ms < failure.until_ms)
    }
    pub(super) fn fail(&mut self, peer: NodeId, now_ms: u64, reason: String) -> Option<u64> {
        const DELAYS: [u64; 3] = [250, 2_000, 10_000];
        let previous = self.failures.get(&peer).map(|failure| failure.step);
        let step = previous.map_or(0, |step| (step + 1).min(DELAYS.len() - 1));
        let delay = DELAYS[step];
        self.failures.insert(
            peer,
            Failure {
                step,
                until_ms: now_ms.saturating_add(delay),
                reason,
            },
        );
        (previous != Some(step)).then_some(delay)
    }
    pub(super) fn success(&mut self, peer: &NodeId) {
        self.failures.remove(peer);
    }
    // Keep the backoff step until success, but never report an expired refusal as active.
    pub(super) fn active(&self, now_ms: u64) -> impl Iterator<Item = (&NodeId, &str)> {
        self.failures
            .iter()
            .filter(move |(_, failure)| now_ms < failure.until_ms)
            .map(|(peer, failure)| (peer, failure.reason.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_refusals_are_bounded_and_success_resets_backoff() {
        let peer = NodeId::new([1; 32]);
        let mut retry = TransitionRetry::default();
        let mut attempts = 0;
        for now in 0..10_000 {
            if !retry.blocked(&peer, now) {
                attempts += 1;
                retry.fail(peer, now, "CaptureFailed".into());
            }
        }
        assert_eq!(attempts, 3);
        retry.success(&peer);
        assert!(!retry.blocked(&peer, 10_000));
        assert_eq!(retry.fail(peer, 10_000, "LeaseMismatch".into()), Some(250));
    }
    #[test]
    fn the_visible_refusal_ends_with_the_affected_edge_not_the_retry_history() {
        let a = NodeId::new([1; 32]);
        let b = NodeId::new([2; 32]);
        let mut retry = TransitionRetry::default();
        retry.fail(a, 0, "first".into());
        retry.fail(b, 200, "second".into());
        assert_eq!(retry.active(249).count(), 2);
        assert_eq!(retry.active(250).collect::<Vec<_>>(), [(&b, "second")]);
        assert!(!retry.blocked(&a, 250));
        assert!(retry.blocked(&b, 250));
        assert_eq!(retry.active(450).count(), 0);
        assert_eq!(retry.fail(a, 500, "refused".into()), Some(2_000));
        retry.success(&a);
        assert_eq!(retry.active(501).count(), 0);
    }

    #[test]
    fn warnings_only_advance_with_the_backoff_step() {
        let peer = NodeId::new([1; 32]);
        let mut retry = TransitionRetry::default();
        assert_eq!(retry.fail(peer, 0, "refusal".into()), Some(250));
        assert_eq!(retry.fail(peer, 250, "refusal".into()), Some(2_000));
        assert_eq!(retry.fail(peer, 2_250, "refusal".into()), Some(10_000));
        assert_eq!(retry.fail(peer, 12_250, "refusal".into()), None);
    }
}
