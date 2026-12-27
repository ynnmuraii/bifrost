//! Interpret the live status, not the last diagnostic file or a guessed OS capability.

use protocol::ipc::HotkeyAction;
use ui_text::{fill, text, Key, Lang};

use super::{Input, Workspace};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Remedy {
    RetryInput,
    Claim,
    Resume,
    Keys,
    Settings,
    Pairs,
    Clipboard,
}

impl Workspace<'_> {
    pub fn needs_attention(self) -> bool {
        let s = self.0;
        self.input_stopped()
            || !s.agent_degraded_reason.is_empty()
            || self.input() == Input::Blocked
            || matches!(
                s.portal_state.as_str(),
                "denied" | "unavailable" | "permission_required"
            )
    }

    /// Most important first. Only the local computer can perform a proposed action.
    pub fn advice(self, lang: Lang, mut emit: impl FnMut(&str, Option<Remedy>)) {
        let s = self.0;
        let missing = |id| s.capabilities_unavailable.iter().any(|name| name == id);
        match s.portal_state.as_str() {
            "permission_required" => emit(text(lang, Key::AdvicePortalWaiting), None),
            "denied" => emit(
                text(lang, Key::AdvicePortalDenied),
                Some(Remedy::RetryInput),
            ),
            "unavailable" => emit(text(lang, Key::AdvicePortalMissing), None),
            "restoring" => emit(
                text(
                    lang,
                    Key::ThePortalGrantIsBeingRestoredFromTheSavedTokenNoDialogIsExpected,
                ),
                None,
            ),
            _ if self.needs_attention() => {
                emit(text(lang, Key::AdviceInput), Some(Remedy::RetryInput))
            }
            _ => {
                if missing("CAPTURE") {
                    let key = if !missing("INJECT") && s.backend == "platform-wayland" {
                        Key::AdviceReceiveOnly
                    } else {
                        Key::AdviceNoCapture
                    };
                    emit(text(lang, key), None);
                } else if self.input() == Input::OwnedElsewhere && self.can_claim() {
                    emit(text(lang, Key::AdviceControl), Some(Remedy::Claim));
                }
                if missing("INJECT") {
                    emit(text(lang, Key::AdviceNoInject), None);
                }
            }
        }
        if missing("EMERGENCY_HOTKEY")
            || s.hotkeys
                .iter()
                .any(|b| b.action == HotkeyAction::EmergencyRelease as i32 && !b.available)
        {
            emit(text(lang, Key::AdviceEmergency), Some(Remedy::Keys));
        }
        if s.edge_pause_minutes != 0 {
            emit(
                &self.edge_note(lang),
                self.desktop_controls().then_some(Remedy::Resume),
            );
        } else if !s.game_guard_reason.is_empty() {
            let key = if s.game_guard_reason == "fullscreen" {
                Key::AdviceFullscreen
            } else {
                Key::AdviceGuard
            };
            emit(text(lang, key), Some(Remedy::Settings));
        }
        if !s.transition_disabled_reason.is_empty() {
            emit(text(lang, Key::AdviceRetry), None);
        }
        let network = self.network_issue();
        let clipboard = self.clipboard_network_issue();
        if let Some(reason) = network {
            emit(text(lang, reason), Some(Remedy::Settings));
        } else if let Some(reason) = clipboard {
            emit(text(lang, reason), Some(Remedy::Clipboard));
        }
        let no_clip = missing("TEXT_CLIPBOARD");
        if no_clip && s.clipboard_enabled {
            emit(text(lang, Key::AdviceClipMissing), None);
        }
        let mut local_off = false;
        for peer in self.peers() {
            let (key, action) = if !peer.online {
                if network.is_some() {
                    continue;
                } else if peer.pairing_maybe_removed {
                    (Key::AdviceUnpaired, Some(Remedy::Pairs))
                } else {
                    (Key::AdviceOffline, None)
                }
            } else if !no_clip
                && clipboard.is_none()
                && s.clipboard_enabled
                && peer.clipboard_enabled == Some(false)
            {
                (Key::EnablePeerClipboard, None)
            } else {
                local_off |= !s.clipboard_enabled && peer.clipboard_enabled == Some(true);
                continue;
            };
            emit(&fill(lang, key, &[&self.peer_name(peer, lang)]), action);
        }
        if let Some(note) = self.clipboard_pause_note(lang) {
            emit(&note, Some(Remedy::Clipboard));
        } else if local_off {
            if no_clip {
                emit(text(lang, Key::AdviceClipMissing), None);
            } else {
                emit(
                    text(lang, Key::AdviceLocalClipboard),
                    Some(Remedy::Clipboard),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ipc::{GuiFeature, MemberStatus, Status};

    fn issues(s: &Status) -> Vec<(String, Option<Remedy>)> {
        let mut result = Vec::new();
        Workspace(s).advice(Lang::En, |line, action| {
            result.push((line.to_owned(), action))
        });
        result
    }

    #[test]
    fn no_takeover_or_promise_to_receive_during_denial_or_failed_injection() {
        let mut s = Status {
            focus: "LOCAL".into(),
            owner_node_id: "other".into(),
            backend: "platform-wayland".into(),
            ..Default::default()
        };
        assert_eq!(issues(&s)[0].1, Some(Remedy::Claim));
        s.capabilities_unavailable.push("CAPTURE".into());
        assert_eq!(
            issues(&s),
            [(text(Lang::En, Key::AdviceReceiveOnly).into(), None)]
        );
        s.capabilities_unavailable.push("INJECT".into());
        assert_eq!(issues(&s)[0].0, text(Lang::En, Key::AdviceNoCapture));
        s.portal_state = "denied".into();
        assert_eq!(
            issues(&s),
            [(
                text(Lang::En, Key::AdvicePortalDenied).into(),
                Some(Remedy::RetryInput)
            )]
        );
        s.portal_state = "permission_required".into();
        assert_eq!(
            issues(&s),
            [(text(Lang::En, Key::AdvicePortalWaiting).into(), None)]
        );
    }

    #[test]
    fn a_missing_local_interface_is_not_a_lost_pair_or_a_peer_outage() {
        let mut s = Status {
            focus: "LOCAL".into(),
            members: vec![MemberStatus {
                node_id: "peer".into(),
                display_name: "LAPTOP".into(),
                ..Default::default()
            }],
            local_listener: Some(protocol::ipc::LocalListener {
                waiting_for_adapter: true,
                follows_profile: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            Workspace(&s).headline(Lang::Ru),
            text(Lang::Ru, Key::NetworkWaiting)
        );
        assert_eq!(
            issues(&s),
            [(
                text(Lang::En, Key::SelectedNetworkWaiting).into(),
                Some(Remedy::Settings)
            )]
        );
        s.local_listener.as_mut().unwrap().waiting_for_adapter = false;
        assert_eq!(issues(&s)[0].0, text(Lang::En, Key::NetworkPortBusy));
        s.local_listener.as_mut().unwrap().address = "192.168.1.5".into();
        assert_eq!(
            issues(&s)[0].0,
            fill(Lang::En, Key::AdviceOffline, &[&"LAPTOP"])
        );
    }

    #[test]
    fn distinguish_lost_pair_offline_peer_and_explicit_clipboard_mismatch() {
        let mut s = Status {
            local_node_id: "local".into(),
            clipboard_enabled: true,
            members: vec![
                MemberStatus {
                    node_id: "local".into(),
                    ..Default::default()
                },
                MemberStatus {
                    node_id: "peer".into(),
                    display_name: "Laptop".into(),
                    online: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert!(issues(&s).is_empty());
        s.members[1].clipboard_enabled = Some(false);
        assert_eq!(
            issues(&s)[0].0,
            fill(Lang::En, Key::EnablePeerClipboard, &[&"Laptop"])
        );
        s.members[1].online = false;
        assert_eq!(
            issues(&s),
            [(fill(Lang::En, Key::AdviceOffline, &[&"Laptop"]), None)]
        );
        s.members[1].pairing_maybe_removed = true;
        assert_eq!(issues(&s)[0].1, Some(Remedy::Pairs));
        s.members[1].online = true;
        s.members[1].clipboard_enabled = Some(true);
        s.clipboard_enabled = false;
        assert_eq!(issues(&s)[0].1, Some(Remedy::Clipboard));
    }

    #[test]
    fn pause_and_guard_have_different_remedies_and_never_automatically_disable_protection() {
        let mut s = Status {
            game_guard_reason: "fullscreen".into(),
            ..Default::default()
        };
        assert_eq!(
            issues(&s),
            [(
                text(Lang::En, Key::AdviceFullscreen).into(),
                Some(Remedy::Settings)
            )]
        );
        s.edge_pause_minutes = 5;
        assert_eq!(issues(&s)[0].1, None);
        s.features.push(GuiFeature::DesktopControls as i32);
        assert_eq!(issues(&s)[0].1, Some(Remedy::Resume));
    }
}
