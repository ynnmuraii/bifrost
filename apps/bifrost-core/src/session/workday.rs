//! Opt-in, local measurements. Count a committed departure, not a contact,
//! a failed attempt, a manual switch or the safety return to this computer.
use focus_router::{LeaseId, LeaseSlot, SourceState};
use protocol::ipc::{EditWorkday, WorkdayAction as Action, WorkdayReport};

#[derive(Default)]
pub(super) struct Check {
    revision: u64,
    started_ms: u64,
    report: Option<WorkdayReport>,
    pending: Option<LeaseId>,
}

impl Check {
    pub fn snapshot(&self, now: impl FnOnce() -> u64) -> Option<WorkdayReport> {
        let mut report = self.report?;
        if report.running {
            let minutes = now().saturating_sub(self.started_ms) / 60_000;
            report.minutes = u32::try_from(minutes).unwrap_or(u32::MAX);
        }
        Some(report)
    }

    pub fn transition(&mut self, edge: bool, slot: &LeaseSlot) {
        let Some(report) = self.report.as_mut().filter(|r| r.running) else {
            return;
        };
        let previous = self.pending.take();
        let Some(lease) = slot.source() else { return };
        match lease.state {
            SourceState::Preparing if edge => self.pending = Some(lease.lease_id),
            SourceState::Remote if previous == Some(lease.lease_id) => {
                report.crossings = report.crossings.saturating_add(1);
            }
            _ => {}
        }
    }

    /// Only edits advance the revision: another physical crossing does not
    /// invalidate an open menu, but a second click on a stale item does.
    pub fn edit(&mut self, request: EditWorkday, now: u64) -> bool {
        let current = self.report.as_ref().map_or(0, |r| r.revision);
        if current != request.revision {
            return false;
        }
        let mut report = self.snapshot(|| now).unwrap_or_default();
        match request.action() {
            Action::Start if self.report.is_none() => {
                self.started_ms = now;
                report.running = true;
            }
            Action::Clear if self.report.is_some() && !report.running => {
                self.report = None;
                self.started_ms = 0;
                return true;
            }
            _ if !report.running => return false,
            Action::Finish => {
                report.running = false;
                self.pending = None;
            }
            Action::Unwanted if report.unwanted < report.crossings => report.unwanted += 1,
            Action::UndoUnwanted if report.unwanted != 0 => report.unwanted -= 1,
            Action::Stuck if report.stuck != u32::MAX => report.stuck += 1,
            Action::UndoStuck if report.stuck != 0 => report.stuck -= 1,
            _ => return false,
        }
        self.revision = self.revision.wrapping_add(1).max(1);
        report.revision = self.revision;
        self.report = Some(report);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_do_not_cross_measurements_and_stopped_totals_do_not_age() {
        let mut check = Check::default();
        let cmd = |revision, action: Action| EditWorkday {
            revision,
            action: action as i32,
        };
        let start = cmd(0, Action::Start);
        assert!(check.edit(start, 100));
        let first = check.snapshot(|| 100).unwrap().revision;
        for action in [
            Action::Start,
            Action::Unwanted,
            Action::UndoUnwanted,
            Action::UndoStuck,
            Action::Clear,
            Action::Unspecified,
        ] {
            assert!(!check.edit(cmd(first, action), 101));
        }
        assert_eq!(check.snapshot(|| 0).unwrap().minutes, 0);
        let held = cmd(first, Action::Stuck);
        assert!(check.edit(held, 1000));
        assert!(!check.edit(held, 1001));
        let now = 100 + 8 * 60 * 60_000;
        let active = check.snapshot(|| now).unwrap();
        assert_eq!((active.minutes, active.stuck), (480, 1));
        assert!(check.edit(cmd(active.revision, Action::Finish), now));
        let result = check.snapshot(|| now + 600_000).unwrap();
        assert_eq!((result.minutes, result.stuck), (480, 1));
        assert!(!check.edit(cmd(result.revision, Action::UndoStuck), now));
        assert!(check.edit(cmd(result.revision, Action::Clear), now));
        assert!(check.snapshot(|| now).is_none());
        assert!(check.edit(start, now));
        assert!(!check.edit(held, now));
        assert_eq!(check.snapshot(|| now).unwrap().stuck, 0);
    }
}
