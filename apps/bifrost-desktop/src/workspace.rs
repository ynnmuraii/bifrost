//! What the current core snapshot means to a person. No requests, timers or local state.

mod advice;
pub use advice::Remedy;

use std::borrow::Cow;

use protocol::ipc::{MemberStatus, Status};
use ui_text::{fill, fill_named, text, Key, Lang};

/// `REMOTE` describes both ends of a lease. Only its source is controlling another screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Here,
    Sending,
    Receiving,
    OwnedElsewhere,
    Preparing,
    Returning,
    Blocked,
    Unknown,
}

/// A borrowed view of the latest core report, shared by tray and window.
#[derive(Clone, Copy)]
pub struct Workspace<'a>(pub &'a Status);

impl<'a> Workspace<'a> {
    pub fn local_id(self) -> Option<&'a str> {
        let status = self.0;
        if !status.local_node_id.is_empty() {
            Some(&status.local_node_id)
        } else if status.is_owner && !status.owner_node_id.is_empty() {
            Some(&status.owner_node_id)
        } else {
            None
        }
    }

    /// Only members of the trusted roster, never discovery results or the local host.
    pub fn peers(self) -> impl Iterator<Item = &'a MemberStatus> {
        let local = self.local_id();
        self.0
            .members
            .iter()
            .filter(move |peer| !peer.node_id.is_empty() && local != Some(peer.node_id.as_str()))
    }

    pub fn input(self) -> Input {
        let s = self.0;
        match s.focus.as_str() {
            "LOCAL" if !s.is_owner && !s.owner_node_id.is_empty() => Input::OwnedElsewhere,
            "LOCAL" => Input::Here,
            "PREPARING" => Input::Preparing,
            "REMOTE" if !s.is_owner && (s.role == "follower" || !s.owner_node_id.is_empty()) => {
                Input::Receiving
            }
            "REMOTE" => Input::Sending,
            "RELEASING" => Input::Returning,
            "BLOCKED" => Input::Blocked,
            _ => Input::Unknown,
        }
    }

    pub const PAUSE_CHOICES: [u32; 3] = [5, 15, 30];

    pub fn incoming_file(self) -> Option<&'a protocol::ipc::FileTransfer> {
        self.0.file_transfer.as_ref().filter(|t| {
            self.0.files_enabled
                && t.incoming
                && t.phase() == protocol::ipc::FilePhase::Incoming
                && t.handle.len() == 16
        })
    }

    pub fn link_review(self) -> Option<&'a protocol::ipc::LinkReview> {
        self.0.link_review.as_ref().filter(|r| {
            r.entry_id != 0
                && r.peer_node_id.len() == 32
                && self.0.clipboard_enabled
                && self.0.clipboard_pause_minutes.is_none()
                && self
                    .0
                    .features
                    .contains(&(protocol::ipc::GuiFeature::LinkReview as i32))
        })
    }

    pub fn network_issue(self) -> Option<Key> {
        let listener = self.0.local_listener.as_ref()?;
        if listener.waiting_for_adapter {
            Some(Key::SelectedNetworkWaiting)
        } else if listener.address.is_empty() {
            Some(Key::NetworkPortBusy)
        } else {
            None
        }
    }

    pub fn clipboard_network_issue(self) -> Option<Key> {
        if !self.0.clipboard_enabled {
            return None;
        }
        self.network_issue().or_else(|| {
            self.0
                .local_listener
                .as_ref()?
                .clipboard_waiting
                .then_some(Key::ClipboardPortWaiting)
        })
    }

    pub fn input_stopped(self) -> bool {
        self.0.agent_restart_circuit_open
    }

    pub fn clipboard_resume_failed(self) -> bool {
        self.0.clipboard_pause_minutes == Some(0)
    }

    /// Never infer identity from a display name or offer a discovery card.
    /// A legacy peer's lack of a status report is not an explicit refusal.
    pub fn clipboard_targets(self) -> impl Iterator<Item = &'a MemberStatus> {
        let local_enabled = self.0.clipboard_enabled
            && self.clipboard_network_issue().is_none()
            && !self.0.local_node_id.is_empty()
            && self.0.clipboard_pause_minutes.is_none();
        self.peers().filter(move |peer| {
            local_enabled && peer.online && peer.clipboard_enabled != Some(false)
        })
    }

    pub fn can_pause_clipboard(self) -> bool {
        (self.0.clipboard_enabled || self.0.clipboard_pause_minutes.is_some())
            && self
                .0
                .features
                .contains(&(protocol::ipc::GuiFeature::PauseClipboard as i32))
    }

    pub fn clipboard_pause_note(self, lang: Lang) -> Option<String> {
        self.0.clipboard_pause_minutes.map(|minutes| {
            if self.clipboard_resume_failed() {
                text(lang, Key::ClipboardResumeFailed).to_owned()
            } else {
                fill(lang, Key::ClipboardPaused, &[&minutes])
            }
        })
    }

    pub fn can_mark_crossing(self) -> Option<u64> {
        let run = self.0.workday.as_ref()?;
        (run.running
            && run.unwanted < run.crossings
            && self
                .0
                .features
                .contains(&(protocol::ipc::GuiFeature::Workday as i32)))
        .then_some(run.revision)
    }

    pub fn desktop_controls(self) -> bool {
        self.0
            .features
            .contains(&(protocol::ipc::GuiFeature::DesktopControls as i32))
    }

    pub fn edge_note(self, lang: Lang) -> String {
        match self.0.edge_pause_minutes {
            0 => ui_text::game_guard_state(lang, &self.0.game_guard_reason),
            left => fill(lang, Key::EdgesPaused, &[&left]),
        }
    }

    pub fn can_claim(self) -> bool {
        let s = self.0;
        !s.is_owner
            && s.focus == "LOCAL"
            && !s.agent_restart_circuit_open
            && !s
                .capabilities_unavailable
                .iter()
                .any(|name| name == "CAPTURE")
    }

    /// Return always names Local, including when a peer vanished or new transfers are blocked.
    pub fn can_return(self) -> bool {
        matches!(
            self.input(),
            Input::Sending | Input::Receiving | Input::Preparing
        )
    }

    /// Explicit controls are independent of edge cooldowns. The diagnostic line
    /// can describe an entirely different computer and is not an authorization bit.
    pub fn destinations(self) -> impl Iterator<Item = &'a MemberStatus> {
        let s = self.0;
        let available = s.is_owner
            && matches!(self.input(), Input::Here | Input::Sending)
            && !s.agent_restart_circuit_open
            && !s
                .capabilities_unavailable
                .iter()
                .any(|name| name == "CAPTURE");
        self.peers()
            .filter(move |peer| available && peer.online && peer.node_id != s.active_peer_node_id)
    }

    pub fn can_switch(self, destination: &str) -> bool {
        if destination.is_empty() {
            self.can_return()
        } else {
            self.destinations().any(|peer| peer.node_id == destination)
        }
    }

    /// Names may collide. Use enough of the id to disambiguate, not just the first few digits.
    pub fn peer_name(self, peer: &'a MemberStatus, lang: Lang) -> Cow<'a, str> {
        let mut prefix = 0;
        for other in &self.0.members {
            if other.node_id != peer.node_id && other.display_name == peer.display_name {
                let shared = peer
                    .node_id
                    .bytes()
                    .zip(other.node_id.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                prefix = prefix.max(shared + 1);
            }
        }
        if prefix == 0 && !peer.display_name.is_empty() {
            return Cow::Borrowed(&peer.display_name);
        }
        let short = peer.node_id.get(..prefix.max(8)).unwrap_or(&peer.node_id);
        if peer.display_name.is_empty() {
            Cow::Owned(fill(lang, Key::ComputerNamed, &[&short]))
        } else {
            Cow::Owned(format!("{} · {short}", peer.display_name))
        }
    }

    pub fn headline(self, lang: Lang) -> String {
        let s = self.0;
        let route = self.input();
        if !s.connected
            && matches!(route, Input::Here | Input::OwnedElsewhere)
            && self.network_issue().is_some()
        {
            return text(lang, Key::NetworkWaiting).to_owned();
        }
        let key = match route {
            Input::Here => Key::InputHere,
            Input::Preparing => Key::PreparingTheSwitch,
            Input::Returning => Key::ReturningInput,
            Input::Blocked => Key::InputStoppedBecauseOfAnError,
            Input::Unknown if s.focus.is_empty() => Key::NoDataFromTheService,
            Input::Unknown => {
                return fill_named(
                    lang,
                    Key::InputTheServiceReportedAnUnknownStateOther,
                    &[("other", &s.focus)],
                )
            }
            Input::Sending | Input::Receiving | Input::OwnedElsewhere => {
                let (id, label) = match route {
                    Input::OwnedElsewhere => (&s.owner_node_id, Key::ControlledElsewhere),
                    Input::Receiving => (&s.active_peer_node_id, Key::ReceivingInput),
                    _ => (&s.active_peer_node_id, Key::InputOnPeer),
                };
                let name = self
                    .peers()
                    .find(|peer| peer.node_id == *id)
                    .map(|peer| self.peer_name(peer, lang))
                    .unwrap_or_else(|| {
                        Cow::Borrowed(
                            if route != Input::OwnedElsewhere && !s.active_peer.is_empty() {
                                &s.active_peer
                            } else {
                                text(lang, Key::TheOtherComputer)
                            },
                        )
                    });
                return fill_named(lang, label, &[("peer", &name)]);
            }
        };
        text(lang, key).to_owned()
    }

    /// A description of the measured link, not an estimate of input-to-photon latency.
    pub fn link_quality(self) -> Option<Key> {
        let s = self.0;
        if !s.connected || s.rtt_p95_us == 0 {
            return None;
        }
        Some(if s.rtt_jitter_us >= 10_000 {
            Key::UnevenConnection
        } else if s.rtt_p95_us > 30_000 {
            Key::SlowConnection
        } else if s.rtt_p95_us <= 5_000 && s.rtt_jitter_us <= 2_000 {
            Key::FastConnection
        } else {
            Key::NormalConnection
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_uses_stable_ids_and_rechecks_after_the_menu_opens() {
        let mut s = Status {
            focus: "LOCAL".into(),
            is_owner: true,
            owner_node_id: "local".into(),
            ..Default::default()
        };
        for id in ["local", "01234567a", "01234567b"] {
            s.members.push(MemberStatus {
                node_id: id.into(),
                display_name: "Desk".into(),
                online: true,
                ..Default::default()
            });
        }
        assert_eq!(Workspace(&s).destinations().count(), 2);
        assert!(!Workspace(&s).can_switch("local"));
        assert!(!Workspace(&s).can_switch("Desk"));
        assert_ne!(
            Workspace(&s).peer_name(&s.members[1], Lang::Ru),
            Workspace(&s).peer_name(&s.members[2], Lang::Ru)
        );
        s.members[1].online = false;
        assert!(!Workspace(&s).can_switch("01234567a"));
        s.focus = "REMOTE".into();
        s.active_peer_node_id = "01234567b".into();
        assert!(!Workspace(&s).can_switch("01234567b"));
        s.transition_disabled_reason = "Unavailable".into();
        assert!(Workspace(&s).can_switch(""));
        s.focus = "LOCAL".into();
        assert!(!Workspace(&s).can_switch(""));
    }

    #[test]
    fn a_follower_is_not_a_source_and_missing_capture_cannot_be_claimed() {
        let mut s = Status {
            focus: "LOCAL".into(),
            role: "follower".into(),
            owner_node_id: "owner".into(),
            local_node_id: "self".into(),
            ..Default::default()
        };
        assert_eq!(Workspace(&s).input(), Input::OwnedElsewhere);
        assert!(Workspace(&s).can_claim());
        s.capabilities_unavailable.push("CAPTURE".into());
        assert!(!Workspace(&s).can_claim());
        s.focus = "REMOTE".into();
        assert_eq!(Workspace(&s).input(), Input::Receiving);
        assert!(Workspace(&s).can_return());
        assert_eq!(Workspace(&s).destinations().count(), 0);
    }

    #[test]
    fn unknown_and_disconnected_links_are_not_described_as_fast() {
        let mut s = Status {
            connected: true,
            ..Default::default()
        };
        assert_eq!(Workspace(&s).link_quality(), None);
        s.rtt_p95_us = 3_000;
        assert_eq!(Workspace(&s).link_quality(), Some(Key::FastConnection));
        s.rtt_p95_us = 21_000;
        s.rtt_jitter_us = 10_000;
        assert_eq!(Workspace(&s).link_quality(), Some(Key::UnevenConnection));
        s.connected = false;
        assert_eq!(Workspace(&s).link_quality(), None);
    }
}
