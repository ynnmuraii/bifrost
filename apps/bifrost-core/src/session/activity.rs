//! Opt-in local gesture -> ordinary ownership claim. This policy cannot
//! grant ownership, arm a remote capture or dispose of an active lease.
use super::{fr, Msg, NodeId, Session};
use crate::command::AgentState;
use protocol::ipc::{LocalActivity, WatchActivity};

#[derive(Default)]
pub(super) struct Activity {
    pub enabled: bool,
    pub supported: bool,
    threshold: u32,
    generation: u64,
    watching: Option<(NodeId, u64)>,
    resume_ms: u64,
}

impl Activity {
    pub fn reset(&mut self, now: u64) {
        self.watching = None;
        // A trailing edge at handoff must not bounce control back.
        self.resume_ms = now.saturating_add(800);
    }

    fn accepts(&self, report: &LocalActivity, owner: Option<(NodeId, u64)>, now_us: u64) -> bool {
        self.watching.is_some()
            && self.watching == owner
            && report.generation == self.generation
            && report.observed_us != 0
            && now_us
                .checked_sub(report.observed_us)
                .is_some_and(|age| age <= 250_000)
    }
}

impl Session {
    pub(crate) fn set_activity_source(&mut self, enabled: bool, threshold: u32) {
        self.activity.enabled = enabled;
        self.activity.threshold = threshold;
    }

    pub(super) fn activity_available(&self) -> bool {
        self.activity.supported
            && self.agent.state() == AgentState::Ready
            && self.router.effective_can_own()
    }

    fn activity_owner(&self) -> Option<(NodeId, u64)> {
        if !self.activity.enabled
            || !self.activity_available()
            || self.router.ownership().state() != fr::OwnershipState::Follower
            || self.router.focus() != fr::FocusState::Local
            || self.router.lease().receiver().is_some()
        {
            return None;
        }
        let owner = *self.router.owner()?;
        self.link_generations
            .contains_key(&owner)
            .then_some((owner, self.router.serial()))
    }

    pub(super) async fn sync_activity(&mut self) {
        if !self.activity.enabled && self.activity.watching.is_none() {
            return;
        }
        let owner = self.activity_owner();
        if self.activity.watching == owner {
            return;
        }
        if self.activity.watching.is_some() {
            self.stop_activity().await;
            return;
        }
        if self.now_ms() < self.activity.resume_ms {
            return;
        }
        self.activity.generation = self.activity.generation.wrapping_add(1).max(1);
        let request = WatchActivity {
            generation: self.activity.generation,
            threshold_px: self.activity.threshold,
        };
        if self.agent.send(Msg::WatchActivity(request)).await.is_ok() {
            self.activity.watching = owner;
        } else {
            self.activity.supported = false;
        }
    }

    async fn stop_activity(&mut self) {
        self.activity.reset(self.now_ms());
        if self.agent.state() == AgentState::Ready
            && self
                .agent
                .send(Msg::WatchActivity(WatchActivity::default()))
                .await
                .is_err()
        {
            self.activity.supported = false;
        }
    }

    pub(super) async fn on_activity(&mut self, report: &LocalActivity) {
        if self.activity.watching.is_none() || report.generation != self.activity.generation {
            return;
        }
        let claim = self.activity.accepts(
            report,
            self.activity_owner(),
            ipc::clock::host_monotonic_us().unwrap_or(0),
        );
        self.stop_activity().await;
        if report.observed_us == 0 {
            self.activity.supported = false;
        } else if claim && self.activity_available() {
            self.edges.returned_by_command();
            self.feed(fr::Input::Local(fr::LocalInput::Claim {
                reason: fr::ClaimReason::Takeover,
            }))
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_is_bound_to_a_live_owner_generation_and_time_window() {
        let pair = Some((NodeId::new([2; 32]), 16));
        let mut a = Activity {
            watching: pair,
            generation: 7,
            ..Default::default()
        };
        let r = LocalActivity {
            generation: 7,
            observed_us: 500_000,
        };
        assert!(a.accepts(&r, pair, 750_000));
        assert!(!a.accepts(&r, pair, 750_001));
        assert!(!a.accepts(&r, pair, 499_999));
        assert!(!a.accepts(&r, Some((NodeId::new([2; 32]), 17)), 500_001));
        assert!(!a.accepts(&r, Some((NodeId::new([3; 32]), 16)), 500_001));
        assert!(!a.accepts(&r, None, 500_001));
        assert!(!a.accepts(&LocalActivity { generation: 6, ..r }, pair, 500_001));
        a.reset(700);
        assert!(!a.accepts(&r, pair, 500_001));
    }
}
