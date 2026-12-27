//! Notification text is always local catalogue text. No device name, address,
//! SAS, file name, path or clipboard preview reaches a lock screen or daemon.
use bifrost_desktop::workspace::Workspace;
use protocol::ipc::{IncomingPairingRequest, Status};
use std::time::{Duration, Instant};
use ui_text::Key;

#[derive(Default)]
pub(super) struct Alerts {
    pairing: bool,
    last_pairing: Option<Instant>,
    file: Option<[u8; 16]>,
    last_file: Option<Instant>,
    link: Option<u64>,
    last_link: Option<Instant>,
    input_stopped: bool,
    resume_failed: bool,
    next: u64,
}

/// The sequence distinguishes two different offers, even if the native UI
/// coalesced the intervening clear. It is local to this tray process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Alert {
    pub id: u64,
    pub text: Key,
}

fn due(last: &mut Option<Instant>, now: Instant, interval: Duration) -> bool {
    if last.is_some_and(|at| now.saturating_duration_since(at) < interval) {
        return false;
    }
    *last = Some(now);
    true
}

impl Alerts {
    pub fn pairing(
        &mut self,
        request: &IncomingPairingRequest,
        now: Instant,
        current: &mut Option<Alert>,
    ) {
        let pending = request.seconds_remaining != 0 && request.requester_node_id.len() == 32;
        if pending && !self.pairing && due(&mut self.last_pairing, now, Duration::from_secs(30)) {
            *current = Some(self.new_alert(Key::AlertPairing));
        } else if !pending && current.is_some_and(|a| a.text == Key::AlertPairing) {
            *current = None;
        }
        self.pairing = pending;
    }

    pub fn status(&mut self, s: &Status, now: Instant, current: &mut Option<Alert>) {
        let workspace = Workspace(s);
        let file = workspace
            .incoming_file()
            .and_then(|f| f.handle.as_slice().try_into().ok());
        let link = workspace.link_review().map(|r| r.entry_id);
        let input = workspace.input_stopped();
        let resume = workspace.clipboard_resume_failed();
        let next = if input && !self.input_stopped {
            Some(Key::AlertInput)
        } else if file.is_some()
            && self.file != file
            && due(&mut self.last_file, now, Duration::from_secs(10))
        {
            Some(Key::AlertFile)
        } else if link.is_some()
            && self.link != link
            && due(&mut self.last_link, now, Duration::from_secs(30))
        {
            Some(Key::AlertLink)
        } else if resume && !self.resume_failed {
            Some(Key::ClipboardResumeFailed)
        } else {
            None
        };
        if let Some(key) = next {
            *current = Some(self.new_alert(key));
        } else if current.is_some_and(|a| match a.text {
            Key::AlertFile => file != self.file,
            Key::AlertLink => link != self.link,
            Key::AlertInput => !input,
            Key::ClipboardResumeFailed => !resume,
            _ => false,
        }) {
            *current = None;
        }
        self.file = file;
        self.link = link;
        self.resume_failed = resume;
        self.input_stopped = input;
    }

    fn new_alert(&mut self, text: Key) -> Alert {
        self.next += 1;
        Alert {
            id: self.next,
            text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ipc::{FilePhase, FileTransfer};
    use ui_text::{text, Lang};
    #[test]
    fn offers_are_transient_private_and_not_replayed_by_status_or_audio_polling() {
        let mut alerts = Alerts::default();
        let mut active = None;
        let now = Instant::now();
        let mut s = Status {
            files_enabled: true,
            game_guard_reason: "fullscreen".into(),
            focus: "REMOTE".into(),
            active_peer: "untrusted label".into(),
            ..Default::default()
        };
        alerts.status(&s, now, &mut active);
        assert_eq!(active, None);
        s.file_transfer = Some(FileTransfer {
            incoming: true,
            phase: FilePhase::Incoming as i32,
            handle: vec![4; 16],
            name: "private_name.txt".into(),
            ..Default::default()
        });
        alerts.status(&s, now, &mut active);
        let first = active.unwrap();
        assert_eq!(first.text, Key::AlertFile);
        for lang in [Lang::En, Lang::Ru] {
            assert!(!text(lang, first.text).contains("private_name"));
        }
        s.rtt_p95_us = 12_000;
        s.file_transfer.as_mut().unwrap().processed = 22;
        alerts.status(&s, now + Duration::from_secs(15), &mut active);
        assert_eq!(active, Some(first));
        s.file_transfer.as_mut().unwrap().phase = FilePhase::Receiving as i32;
        alerts.status(&s, now + Duration::from_secs(16), &mut active);
        assert_eq!(active, None);
        s.file_transfer.as_mut().unwrap().phase = FilePhase::Incoming as i32;
        s.file_transfer.as_mut().unwrap().handle = vec![5; 16];
        alerts.status(&s, now + Duration::from_secs(17), &mut active);
        assert_ne!(active.unwrap().id, first.id);
        s.files_enabled = false;
        alerts.status(&s, now + Duration::from_secs(18), &mut active);
        assert_eq!(active, None);
    }
    #[test]
    fn transient_reconnect_and_pauses_are_silent_but_a_failed_resume_or_exhausted_recovery_needs_attention(
    ) {
        let mut alerts = Alerts::default();
        let mut active = None;
        let now = Instant::now();
        let mut s = Status {
            agent_degraded_reason: "recovering".into(),
            clipboard_pause_minutes: Some(5),
            ..Default::default()
        };
        alerts.status(&s, now, &mut active);
        assert_eq!(active, None);
        s.clipboard_pause_minutes = Some(0);
        alerts.status(&s, now, &mut active);
        assert_eq!(active.unwrap().text, Key::ClipboardResumeFailed);
        s.agent_restart_circuit_open = true;
        alerts.status(&s, now, &mut active);
        let problem = active.unwrap();
        assert_eq!(problem.text, Key::AlertInput);
        s.clipboard_pause_minutes = None;
        alerts.status(&s, now, &mut active);
        assert_eq!(active, Some(problem));
        s.agent_restart_circuit_open = false;
        alerts.status(&s, now, &mut active);
        assert_eq!(active, None);
    }
    #[test]
    fn a_replayed_request_or_new_requester_cannot_flood_notifications() {
        let mut alerts = Alerts::default();
        let mut active = None;
        let now = Instant::now();
        let mut prompt = IncomingPairingRequest {
            requester_node_id: vec![9; 32],
            seconds_remaining: 60,
            ..Default::default()
        };
        alerts.pairing(&prompt, now, &mut active);
        let first = active.unwrap();
        assert_eq!(first.text, Key::AlertPairing);
        prompt.seconds_remaining = 55;
        alerts.pairing(&prompt, now + Duration::from_secs(5), &mut active);
        assert_eq!(active, Some(first));
        alerts.pairing(
            &IncomingPairingRequest::default(),
            now + Duration::from_secs(6),
            &mut active,
        );
        assert!(active.is_none());
        prompt.requester_node_id = vec![8; 32];
        alerts.pairing(&prompt, now + Duration::from_secs(7), &mut active);
        assert!(active.is_none());
        alerts.pairing(
            &IncomingPairingRequest::default(),
            now + Duration::from_secs(8),
            &mut active,
        );
        alerts.pairing(&prompt, now + Duration::from_secs(31), &mut active);
        assert_ne!(active.unwrap().id, first.id);
    }
}
