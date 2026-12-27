//! A pushed status can display an invitation, never launch anything. Read
//! exactly one short history row only after a click. A second click consumes
//! the exact receipt in core before the GUI hands the reviewed URL to the OS.
use super::{ipc, Events, GuiEvent, Msg, Outcome, Request, ViewModel};
use bifrost_desktop::web_link::WebLink;
use std::time::Instant;
use ui_text::{text, Key};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Inspect { entry: u64, peer: String },
    ReviewReceived,
    Confirm,
    Decline,
    Cancel,
}

#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub peer: String,
    pub entry: u64,
    pub incoming: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) enum Flow {
    #[default]
    Idle,
    Reading(u64, Target),
    Preview(Target, WebLink),
    Sending(u64),
    Resolving(u64, Option<WebLink>),
    Approved(u64, WebLink),
    Opening(u64),
}

impl Flow {
    pub fn waiting(&self) -> Option<u64> {
        match self {
            Self::Reading(id, _) | Self::Sending(id) | Self::Resolving(id, _) => Some(*id),
            _ => None,
        }
    }
}

impl ViewModel {
    pub(crate) fn incoming_link(&self) -> Option<Target> {
        let ws = self.workspace()?;
        let prompt = ws.link_review()?;
        let peer = ws.peers().find(|p| {
            p.online
                && config::node_id_from_hex(&p.node_id).is_some_and(|id| prompt.peer_node_id == id)
        })?;
        Some(Target {
            entry: prompt.entry_id,
            peer: peer.node_id.clone(),
            incoming: true,
        })
    }

    fn link_available(&self, choice: &Target) -> bool {
        if self.silent || !self.gui_has(ipc::GuiFeature::LinkReview) {
            return false;
        }
        if choice.incoming {
            self.incoming_link()
                .is_some_and(|t| t.entry == choice.entry && t.peer == choice.peer)
        } else {
            self.clipboard_targets()
                .any(|p| p.link_review && p.node_id == choice.peer)
                && self.clipboard_history.iter().any(|e| {
                    e.id == choice.entry && e.size_bytes <= protocol::MAX_WEB_LINK_BYTES as u64
                })
        }
    }

    pub(super) fn reconcile_link(&mut self) {
        if let Flow::Reading(_, choice) | Flow::Preview(choice, _) = &self.link_flow {
            if !self.link_available(choice) {
                self.link_failure(Key::LinkExpired);
            }
        }
    }

    fn link_failure(&mut self, key: Key) {
        self.link_flow = Flow::Idle;
        self.set_outcome(Outcome::failed(text(self.look.language, key)));
    }
    pub(super) fn cancel_link(&mut self) {
        if let Some(id) = self.link_flow.waiting() {
            self.take_inflight(id);
        }
        self.link_flow = Flow::Idle;
    }

    fn inspect(&mut self, choice: Target) {
        if !self.link_available(&choice) {
            return self.link_failure(Key::LinkExpired);
        }
        let id = self.begin_request(Request::InspectLink, Instant::now());
        self.outgoing.push((
            id,
            Msg::GetClipboardHistoryItem(ipc::GetClipboardHistoryItem {
                id: choice.entry,
                copy_to_local: false,
            }),
        ));
        self.link_flow = Flow::Reading(id, choice);
    }

    fn resolve(&mut self, link: Option<WebLink>) {
        let Some(receipt) = self
            .workspace()
            .filter(|w| w.0.focus == "LOCAL")
            .and_then(|w| w.link_review())
            .cloned()
        else {
            return self.link_failure(Key::LinkExpired);
        };
        let id = self.begin_request(Request::ResolveLink, Instant::now());
        self.outgoing.push((id, Msg::ResolveLink(receipt)));
        self.link_flow = Flow::Resolving(id, link);
    }

    pub(super) fn edit_link(&mut self, edit: &Edit) {
        if matches!(edit, Edit::Cancel) {
            self.cancel_link();
            return;
        }
        if self.link_flow.waiting().is_some() || !self.gui_has(ipc::GuiFeature::LinkReview) {
            return;
        }
        self.outcome = None;
        match edit {
            Edit::Inspect { entry, peer } => self.inspect(Target {
                entry: *entry,
                peer: peer.clone(),
                incoming: false,
            }),
            Edit::ReviewReceived => {
                if let Some(choice) = self.incoming_link() {
                    self.inspect(choice);
                }
            }
            Edit::Confirm => {
                let Flow::Preview(choice, link) = std::mem::take(&mut self.link_flow) else {
                    return;
                };
                if !self.link_available(&choice) {
                    return self.link_failure(Key::LinkExpired);
                }
                if choice.incoming {
                    self.resolve(Some(link));
                } else {
                    let id = self.begin_request(Request::SendLink, Instant::now());
                    self.outgoing.push((
                        id,
                        Msg::SendLink(ipc::SendClipboardHistoryItem {
                            id: choice.entry,
                            peer_node_id: super::node_id_bytes(&choice.peer),
                        }),
                    ));
                    self.link_flow = Flow::Sending(id);
                }
            }
            Edit::Decline => self.resolve(None),
            Edit::Cancel => {}
        }
    }

    pub(super) fn link_text(&mut self, id: u64, row: ipc::ClipboardHistoryItem) {
        if self.link_flow.waiting() != Some(id) {
            return;
        }
        let Flow::Reading(_, choice) = std::mem::take(&mut self.link_flow) else {
            return;
        };
        if row.id != choice.entry || !self.link_available(&choice) {
            return self.link_failure(Key::LinkExpired);
        }
        let Some(link) =
            WebLink::parse(&row.text).filter(|_| row.chunk_count == 1 && row.chunk_index == 0)
        else {
            return self.link_failure(Key::LinkInvalid);
        };
        self.link_flow = Flow::Preview(choice, link);
    }

    pub(super) fn link_reply(&mut self, id: u64, result: ipc::OpResult) {
        if self.link_flow.waiting() != Some(id) {
            return;
        }
        if !result.ok {
            return self.link_failure(match result.error_code.as_str() {
                "LINK_INVALID" => Key::LinkInvalid,
                "LINK_EXPIRED" | "HISTORY_NOT_FOUND" => Key::LinkExpired,
                _ => Key::LinkUnavailable,
            });
        }
        match std::mem::take(&mut self.link_flow) {
            Flow::Resolving(_, Some(link))
                if self
                    .status
                    .as_ref()
                    .is_some_and(|s| s.clipboard_enabled && s.focus == "LOCAL") =>
            {
                self.link_flow = Flow::Approved(id, link)
            }
            Flow::Resolving(_, None) => {
                self.set_outcome(Outcome::info(text(self.look.language, Key::LinkDeclined)))
            }
            Flow::Sending(_) => {
                self.set_outcome(Outcome::done(text(self.look.language, Key::LinkSent)))
            }
            _ => self.link_failure(Key::LinkExpired),
        }
    }

    pub(super) fn check_link_deadline(&mut self, now: Instant) {
        if let Some(id) = self.link_flow.waiting() {
            if !self.inflight.iter().any(|r| r.id == id && now < r.deadline) {
                self.take_inflight(id);
                self.link_failure(Key::LinkExpired);
            }
        }
    }

    pub(super) fn link_opened(&mut self, id: u64, ok: bool) {
        if !matches!(self.link_flow, Flow::Opening(active) if active == id) {
            return;
        }
        self.link_flow = Flow::Idle;
        self.set_outcome(if ok {
            Outcome::done(text(self.look.language, Key::LinkHandedOff))
        } else {
            Outcome::failed(text(self.look.language, Key::LinkLaunchFailed))
        });
    }
}

pub(super) fn open(id: u64, link: WebLink, events: &Events) {
    let events = events.clone();
    tokio::spawn(async move {
        #[cfg(windows)]
        let ok = tokio::task::spawn_blocking(move || link.open())
            .await
            .unwrap_or(false);
        #[cfg(target_os = "linux")]
        let ok = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let uri = ashpd::Uri::parse(link.address()).ok()?;
            ashpd::desktop::open_uri::OpenFileRequest::default()
                .send_uri(&uri)
                .await
                .ok()?
                .response()
                .ok()
        })
        .await
        .ok()
        .flatten()
        .is_some();
        let _ = events.send(GuiEvent::LinkOpened(id, ok)).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view_model::{Action, CoreEndpoint, LocalConfig};
    fn recipient() -> ViewModel {
        let mut vm = ViewModel::new(
            CoreEndpoint::Ready {
                description: "fixture".into(),
            },
            LocalConfig::default(),
        );
        let status = ipc::Status {
            features: vec![ipc::GuiFeature::LinkReview as i32],
            clipboard_enabled: true,
            local_node_id: "11".repeat(32),
            focus: "LOCAL".into(),
            members: vec![ipc::MemberStatus {
                node_id: "22".repeat(32),
                online: true,
                ..Default::default()
            }],
            link_review: Some(ipc::LinkReview {
                entry_id: 7,
                peer_node_id: vec![0x22; 32],
            }),
            ..Default::default()
        };
        vm.apply(ipc::GuiFrame {
            msg: Some(Msg::Status(status)),
            ..Default::default()
        });
        vm
    }
    fn review(vm: &mut ViewModel) {
        vm.local(&Action::WebLink(Edit::ReviewReceived));
        let (id, _) = vm.take_outgoing().pop().unwrap();
        vm.apply(ipc::GuiFrame {
            request_id: id,
            msg: Some(Msg::ClipboardHistoryItem(ipc::ClipboardHistoryItem {
                id: 7,
                text: "https://example.org/private".into(),
                chunk_count: 1,
                ..Default::default()
            })),
            ..Default::default()
        });
    }
    #[test]
    fn a_browser_intent_needs_a_full_review_a_user_click_and_the_matching_local_receipt() {
        let mut vm = recipient();
        vm.local(&Action::WebLink(Edit::Confirm));
        assert!(vm.take_outgoing().is_empty());
        review(&mut vm);
        assert!(matches!(vm.link_flow, Flow::Preview(..)));
        assert!(!format!("{:?}", vm.link_flow).contains("private"));
        vm.local(&Action::WebLink(Edit::Confirm));
        let (id, Msg::ResolveLink(review)) = vm.take_outgoing().pop().unwrap() else {
            panic!("must consume the review first")
        };
        assert_eq!(review.entry_id, 7);
        let ack = |id| ipc::GuiFrame {
            request_id: id,
            msg: Some(Msg::OpResult(ipc::OpResult {
                ok: true,
                ..Default::default()
            })),
            ..Default::default()
        };
        vm.apply(ack(id + 1));
        assert!(matches!(vm.link_flow, Flow::Resolving(..)));
        vm.apply(ack(id));
        assert!(
            matches!(vm.link_flow,Flow::Approved(_,ref link) if link.address()=="https://example.org/private")
        );
    }
    #[test]
    fn declined_expired_or_disconnected_prompts_never_launch_even_after_late_success() {
        for action in 0..4 {
            let mut vm = recipient();
            review(&mut vm);
            vm.local(&Action::WebLink(if action == 0 {
                Edit::Decline
            } else {
                Edit::Confirm
            }));
            let (id, _) = vm.take_outgoing().pop().unwrap();
            match action {
                1 => vm.tick(Instant::now() + std::time::Duration::from_secs(6)),
                2 => vm.on_disconnected("lost".into()),
                3 => vm.local(&Action::WebLink(Edit::Cancel)),
                _ => {}
            }
            vm.apply(ipc::GuiFrame {
                request_id: id,
                msg: Some(Msg::OpResult(ipc::OpResult {
                    ok: true,
                    ..Default::default()
                })),
                ..Default::default()
            });
            assert!(matches!(vm.link_flow, Flow::Idle));
            assert!(vm.take_outgoing().is_empty());
        }
    }
}
