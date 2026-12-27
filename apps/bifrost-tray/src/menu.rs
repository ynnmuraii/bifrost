use bifrost_desktop::workspace::Workspace;
use protocol::ipc::{Status, TopologyDoc};
use ui_text::{fill, text, Key, Lang};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Open,
    OpenAudioPlayer,
    OpenAudioSettings,
    StopAllAudio,
    AudioReceiveMute(Vec<u8>),
    MicMute,
    MicPttRelease,
    /// A peer id or the empty string for Local. Never toggle a stale lease.
    Switch(String),
    Claim,
    QuickClipboard,
    DisableClipboard,
    PauseClipboard(u32),
    FindCursor,
    GameGuardToggle,
    PauseEdges(u32),
    MarkCrossing(u64),
    QuitDesktop,
    Stop,
    Exit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub label: String,
    pub action: Option<Action>,
}

pub(crate) fn headline(status: Option<&Status>, lang: Lang) -> String {
    status.map_or_else(
        || text(lang, Key::TheServiceIsStopped).to_owned(),
        |s| Workspace(s).headline(lang),
    )
}

/// A configured bridge is useful for ordering, not a prerequisite for manual switching.
fn linked(doc: &TopologyDoc, local: &str, peer: &str) -> bool {
    doc.links.iter().any(|link| {
        let (Some(a), Some(b)) = (&link.from, &link.to) else {
            return false;
        };
        (a.node_id == local && b.node_id == peer) || (a.node_id == peer && b.node_id == local)
    })
}

pub(crate) fn items(
    status: Option<&Status>,
    topology: Option<&TopologyDoc>,
    lang: Lang,
) -> Vec<Item> {
    let item = |key, action| Item {
        label: text(lang, key).into(),
        action,
    };
    let mut items = vec![
        item(Key::OpenBifrost, Some(Action::Open)),
        Item {
            label: headline(status, lang),
            action: None,
        },
    ];
    if let Some(s) = status {
        let workspace = Workspace(s);
        if workspace.can_return() {
            items.push(item(Key::ReturnInput, Some(Action::Switch(String::new()))));
        } else if workspace.can_claim() {
            items.push(item(Key::ClaimInput, Some(Action::Claim)));
        }
        let first = items.len();
        items.extend(workspace.destinations().map(|peer| Item {
            label: fill(lang, Key::SendInputTo, &[&workspace.peer_name(peer, lang)]),
            action: Some(Action::Switch(peer.node_id.clone())),
        }));
        if let Some((doc, local)) = topology.zip(workspace.local_id()) {
            items[first..].sort_by_key(|item| match &item.action {
                Some(Action::Switch(id)) => !linked(doc, local, id),
                _ => false,
            });
        }
        if s.features
            .contains(&(protocol::ipc::GuiFeature::ScreenCue as i32))
            && matches!(s.focus.as_str(), "REMOTE" | "LOCAL")
        {
            items.push(item(Key::FindCursor, Some(Action::FindCursor)));
        }
        items.push(item(Key::QuickClipboard, Some(Action::QuickClipboard)));
        if workspace.can_pause_clipboard() {
            if let Some(label) = workspace.clipboard_pause_note(lang) {
                items.push(Item {
                    label,
                    action: None,
                });
                items.push(item(Key::ResumeClipboard, Some(Action::PauseClipboard(0))));
            } else {
                items.push(Item {
                    label: fill(lang, Key::PauseClipboardFor, &[&15]),
                    action: Some(Action::PauseClipboard(15)),
                });
            }
        }
        if s.clipboard_enabled || s.clipboard_pause_minutes.is_some() {
            items.push(item(Key::DisableClipboard, Some(Action::DisableClipboard)));
        }
        if s.edge_pause_minutes > 0 || !s.game_guard_reason.is_empty() {
            items.push(Item {
                label: workspace.edge_note(lang),
                action: None,
            });
        }
        if let Some(revision) = workspace.can_mark_crossing() {
            items.push(item(Key::WorkdayMark, Some(Action::MarkCrossing(revision))));
        }
        if workspace.desktop_controls() {
            if s.edge_pause_minutes == 0 {
                items.extend(Workspace::PAUSE_CHOICES.map(|minutes| Item {
                    label: fill(lang, Key::PauseCrossingsFor, &[&minutes]),
                    action: Some(Action::PauseEdges(minutes)),
                }));
            } else {
                items.push(item(Key::ResumeCrossings, Some(Action::PauseEdges(0))));
            }
        }
    }
    let mode = match status.map(|s| s.game_guard_mode.as_str()) {
        Some("always") => Key::GameGuardAlways,
        Some("off") => Key::GameGuardOff,
        _ => Key::GameGuardAuto,
    };
    items.push(Item {
        label: format!("{}: {}", text(lang, Key::GameMode), text(lang, mode)),
        action: status.map(|_| Action::GameGuardToggle),
    });
    items.push(item(Key::StopTheService2, status.map(|_| Action::Stop)));
    items.push(item(Key::QuitTheServiceKeepsRunning, Some(Action::Exit)));
    if status.is_some_and(|s| Workspace(s).desktop_controls()) {
        items.push(item(Key::QuitDesktop, Some(Action::QuitDesktop)));
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ipc::{EndpointView, LinkView, MemberStatus};

    fn status() -> Status {
        Status {
            focus: "LOCAL".into(),
            is_owner: true,
            owner_node_id: "self".into(),
            members: ["self", "distant", "neighbour", "offline"]
                .into_iter()
                .map(|id| MemberStatus {
                    node_id: id.into(),
                    display_name: id.into(),
                    online: id != "offline",
                    is_owner: id == "self",
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn targets(menu: &[Item]) -> Vec<&str> {
        menu.iter()
            .filter_map(|item| match &item.action {
                Some(Action::Switch(id)) => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn only_a_running_check_with_an_unmarked_crossing_offers_a_tray_action() {
        use protocol::ipc::{GuiFeature, WorkdayReport};
        let mut s = status();
        s.features.push(GuiFeature::Workday as i32);
        let offered = |s: &Status| {
            items(Some(s), None, Lang::Ru)
                .into_iter()
                .any(|i| i.action == Some(Action::MarkCrossing(7)))
        };
        assert!(!offered(&s));
        s.workday = Some(WorkdayReport {
            revision: 7,
            running: true,
            crossings: 1,
            ..Default::default()
        });
        assert!(offered(&s));
        s.workday.as_mut().unwrap().unwanted = 1;
        assert!(!offered(&s));
        s.workday.as_mut().unwrap().crossings = 2;
        s.workday.as_mut().unwrap().running = false;
        assert!(!offered(&s));
    }

    #[test]
    fn pausing_the_clipboard_is_never_an_alternate_opt_in() {
        let mut s = status();
        let menu = |s: &Status| {
            items(Some(s), None, Lang::En)
                .into_iter()
                .filter_map(|i| match i.action {
                    Some(Action::PauseClipboard(m)) => Some(m),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        s.clipboard_enabled = true;
        assert!(menu(&s).is_empty());
        s.features
            .push(protocol::ipc::GuiFeature::PauseClipboard as i32);
        assert_eq!(menu(&s), [15]);
        s.clipboard_enabled = false;
        assert!(menu(&s).is_empty());
        for remaining in [15, 0] {
            s.clipboard_pause_minutes = Some(remaining);
            assert_eq!(menu(&s), [0]);
            assert!(items(Some(&s), None, Lang::Ru)
                .iter()
                .any(|i| i.action == Some(Action::DisableClipboard)));
        }
    }

    #[test]
    fn menu_lists_every_online_peer_with_linked_neighbours_first() {
        let mut s = status();
        let doc = TopologyDoc {
            links: vec![LinkView {
                from: Some(EndpointView {
                    node_id: "neighbour".into(),
                    ..Default::default()
                }),
                to: Some(EndpointView {
                    node_id: "self".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            targets(&items(Some(&s), Some(&doc), Lang::Ru)),
            ["neighbour", "distant"]
        );
        s.transition_disabled_reason = "neighbour refused an edge crossing".into();
        assert_eq!(
            targets(&items(Some(&s), Some(&doc), Lang::En)),
            ["neighbour", "distant"]
        );
        assert!(Workspace(&s).can_switch("distant"));
        s.focus = "REMOTE".into();
        s.active_peer_node_id = "distant".into();
        assert_eq!(
            targets(&items(Some(&s), Some(&doc), Lang::En)),
            ["", "neighbour"]
        );
        s.members.clear();
        s.transition_disabled_reason = "Source unavailable".into();
        assert_eq!(targets(&items(Some(&s), None, Lang::Ru)), [""]);
    }

    #[test]
    fn an_unfinished_or_blocked_transition_cannot_start_another_one() {
        let mut s = status();
        for (focus, home) in [
            ("BLOCKED", false),
            ("RELEASING", false),
            ("PREPARING", true),
        ] {
            s.focus = focus.into();
            assert_eq!(
                targets(&items(Some(&s), None, Lang::En)),
                if home { vec![""] } else { vec![] }
            );
        }
    }

    #[test]
    fn pausing_keeps_manual_destinations_and_leaves_close_stop_and_quit_distinct() {
        for lang in [Lang::Ru, Lang::En] {
            let mut s = status();
            let menu = |s: &Status| items(Some(s), None, lang);
            let pauses = |items: Vec<Item>| {
                items
                    .into_iter()
                    .filter_map(|m| {
                        if let Some(Action::PauseEdges(n)) = m.action {
                            Some(n)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            };
            assert!(pauses(menu(&s)).is_empty());
            s.features
                .push(protocol::ipc::GuiFeature::DesktopControls as i32);
            assert_eq!(pauses(menu(&s)), [5, 15, 30]);
            s.edge_pause_minutes = 12;
            assert_eq!(pauses(menu(&s)), [0]);
            let paused = menu(&s);
            assert!(paused.iter().any(|i| i.label.contains("12")));
            assert_eq!(targets(&paused), ["distant", "neighbour"]);
            let find = |a| {
                &paused
                    .iter()
                    .find(|i| i.action.as_ref() == Some(a))
                    .unwrap()
                    .label
            };
            assert_ne!(find(&Action::QuitDesktop), find(&Action::Exit));
            assert_ne!(find(&Action::QuitDesktop), find(&Action::Stop));
        }
    }

    #[test]
    fn game_mode_does_not_replace_the_route_or_prevent_manual_switching() {
        for lang in [Lang::Ru, Lang::En] {
            for (mode, key) in [
                ("auto", Key::GameGuardAuto),
                ("always", Key::GameGuardAlways),
                ("off", Key::GameGuardOff),
            ] {
                let s = Status {
                    game_guard_mode: mode.into(),
                    game_guard_reason: "fullscreen".into(),
                    ..status()
                };
                let menu = items(Some(&s), None, lang);
                assert_eq!(menu[1].label, text(lang, Key::InputHere));
                assert!(menu
                    .iter()
                    .any(|item| item.label == ui_text::game_guard_state(lang, "fullscreen")));
                assert!(menu
                    .iter()
                    .any(|item| item.action == Some(Action::GameGuardToggle)
                        && item.label.ends_with(text(lang, key))));
                assert_eq!(targets(&menu), ["distant", "neighbour"]);
            }
        }
    }

    #[test]
    fn locator_is_available_only_for_a_known_input_target_and_a_compatible_core() {
        let mut s = status();
        let shows = |s: &Status| {
            items(Some(s), None, Lang::En)
                .iter()
                .any(|item| item.action == Some(Action::FindCursor))
        };
        assert!(!shows(&s));
        s.features.push(protocol::ipc::GuiFeature::ScreenCue as i32);
        assert!(shows(&s));
        s.focus = "PREPARING".into();
        assert!(!shows(&s));
        s.focus = "REMOTE".into();
        assert!(shows(&s));
    }

    #[test]
    fn the_menu_never_enables_sharing_and_does_not_offer_offline_commands() {
        for lang in [Lang::Ru, Lang::En] {
            let offline = items(None, None, lang);
            assert_eq!(offline[1].label, text(lang, Key::TheServiceIsStopped));
            assert_eq!(
                offline
                    .iter()
                    .filter_map(|i| i.action.as_ref())
                    .collect::<Vec<_>>(),
                [&Action::Open, &Action::Exit]
            );
            let mut s = status();
            assert!(!items(Some(&s), None, lang)
                .iter()
                .any(|item| item.action == Some(Action::DisableClipboard)));
            s.clipboard_enabled = true;
            s.focus = "REMOTE".into();
            s.is_owner = false;
            s.owner_node_id = "distant".into();
            s.active_peer_node_id = "distant".into();
            let menu = items(Some(&s), None, lang);
            assert!(menu
                .iter()
                .any(|item| item.action == Some(Action::DisableClipboard)));
            assert_eq!(targets(&menu), [""]);
            assert!(menu[1].label.contains("distant"));
            assert_eq!(menu.last().unwrap().action, Some(Action::Exit));
        }
    }
}
