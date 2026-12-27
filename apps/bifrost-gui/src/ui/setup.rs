//! First connection: one decision at a time, with the same trusted pairing
//! ceremony, layout editor and edge resolver as the ordinary map.

use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Pos2, Rect, Stroke, StrokeKind, Ui, Vec2};
use protocol::ipc::{GuiFeature, TrialStage};
use ui_text::{fill, text, Key};

use super::theme::{fam, font, Palette};
use super::widgets::{self, Kind};
use super::{act, dock};
use crate::view_model::setup::{Edit, Guide, Page};
use crate::view_model::{Action, Modal, Request, Side, ViewModel};

pub(super) fn show(
    ui: &mut Ui,
    area: Rect,
    pal: &Palette,
    vm: &ViewModel,
    guide: &Guide,
    now: Instant,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    let width = area.width().min(1024.0);
    let frame = Rect::from_center_size(area.center(), Vec2::new(width, area.height().min(560.0)));
    let sidebar = (width * 0.39).min(387.0);
    let (sketch, body) = frame.split_left_right_at_x(frame.left() + sidebar);
    let step = match guide.page {
        Page::Find | Page::Manual if vm.pairing.prompt.is_some() || !guide.peer.is_empty() => 2,
        Page::Find | Page::Manual => 1,
        Page::Place => 3,
        _ => 4,
    };
    let mut side = match guide.page {
        Page::Placed(side) | Page::Check { side, .. } | Page::Done(side) => side,
        _ => Side::Right,
    };
    let inset = body.shrink2(Vec2::new(22.0, 18.0));
    let mut panel = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("first-connection")
            .max_rect(inset),
    );
    panel.set_clip_rect(inset.intersect(ui.clip_rect()));
    panel.ctx().accesskit_node_builder(panel.id(), |node| {
        node.set_role(egui::accesskit::Role::Group);
        node.set_label(fill(lang, Key::GuideStep, &[&step]));
    });
    let mut footer = panel.new_child(egui::UiBuilder::new().id_salt("guide-footer").max_rect(
        Rect::from_min_max(inset.left_bottom() - Vec2::new(0.0, 46.0), inset.max),
    ));
    let done = matches!(guide.page, Page::Done(_))
        && vm.workspace().is_some_and(|ws| {
            ws.0.is_owner
                && ws.0.focus == "LOCAL"
                && !ws.needs_attention()
                && !vm.capability_missing("CAPTURE")
                && ws
                    .peers()
                    .any(|peer| peer.node_id == guide.peer && peer.online)
        });
    let close = if done { Key::Done3 } else { Key::GuideSkip };
    let leave = widgets::button(
        &mut footer,
        pal,
        text(lang, close),
        if done { Kind::Solid } else { Kind::Plain },
        true,
    )
    .clicked();
    let escape = vm.modal.is_none()
        && !vm.appearance_open
        && vm.pairing.window.is_none()
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    if leave || escape {
        actions.push(Action::Setup(Edit::Close));
    }
    let max_h = inset.height() - 58.;
    egui::ScrollArea::vertical()
        .id_salt(("guide-page", step, guide.page == Page::Manual, done))
        .max_height(max_h)
        .auto_shrink([false, true])
        .show(&mut panel, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(10., 12.);
            let title = |ui: &mut Ui, key| {
                guide_title(ui, pal, text(lang, key));
            };
            if matches!(guide.page, Page::Find | Page::Manual) {
                if vm.pairing.prompt.is_some() {
                    title(ui, Key::GuideCompare);
                    widgets::wrapped(
                        ui,
                        text(lang, Key::GuideCompareHint),
                        14.,
                        fam::sans(),
                        pal.ink2,
                    );
                    let pending = vm.inflight.iter().any(|r| {
                        r.request == Request::PairingAnswer
                            && r.pairing_attempt == vm.pairing.ceremony_id
                    });
                    ui.add_enabled_ui(!pending, |ui| dock::code(ui, pal, vm, now, actions));
                    if pending {
                        widgets::hint(ui, pal, text(lang, Key::GuideWaiting));
                    }
                } else if !guide.peer.is_empty() {
                    title(ui, Key::GuideWaiting);
                } else if vm.incoming_pair_request.is_some() {
                    title(ui, Key::GuideRequest);
                    widgets::wrapped(
                        ui,
                        text(lang, Key::GuideAcceptHint),
                        14.,
                        fam::sans(),
                        pal.ink2,
                    );
                    dock::request(ui, pal, vm, actions);
                } else if vm.pairing.dialing
                    || vm
                        .outgoing_pair_request
                        .as_ref()
                        .is_some_and(|r| r.state == "waiting")
                {
                    title(ui, Key::ConnectingToTheOtherComputer);
                    if !vm.pairing.dialing {
                        dock::request(ui, pal, vm, actions);
                    }
                } else if let Some(reason) = vm.workspace().and_then(|w| w.network_issue()) {
                    title(ui, Key::NetworkWaiting);
                    widgets::wrapped(ui, text(lang, reason), 14., fam::sans(), pal.ink2);
                    act(
                        ui,
                        pal,
                        text(lang, Key::Settings),
                        Kind::Plain,
                        true,
                        actions,
                        || Action::ToggleModal(Modal::Settings),
                    );
                } else if guide.page == Page::Manual || vm.pairing.window.is_some() {
                    title(ui, Key::ConnectByAddress2);
                    if vm.pairing.window.is_none() {
                        dock::dial(ui, pal, vm, actions);
                        ui.separator();
                    }
                    dock::window(ui, pal, vm, now, actions);
                    if vm.pairing.window.is_none() {
                        act(
                            ui,
                            pal,
                            text(lang, Key::GuideNearby),
                            Kind::Link,
                            true,
                            actions,
                            || Action::Setup(Edit::Manual(false)),
                        );
                    }
                } else {
                    title(ui, Key::GuideFind);
                    widgets::wrapped(
                        ui,
                        text(
                            lang,
                            if vm.discovered_peers().next().is_some() {
                                Key::GuideFindHint
                            } else {
                                Key::FirstRunHint
                            },
                        ),
                        15.,
                        fam::sans(),
                        pal.ink2,
                    );
                    nearby(ui, pal, vm, actions);
                }
            } else {
                paired(ui, pal, vm, guide, now, actions, &mut side);
            }
            if let Some(reason) = vm.outcome.as_ref().filter(|o| !o.is_success()) {
                widgets::wrapped(ui, &reason.text, 14., fam::sans_medium(), pal.accent_ink);
            }
            if let Some(focus) = ui
                .memory(|m| m.focused())
                .and_then(|id| ui.ctx().read_response(id))
            {
                if focus.gained_focus()
                    && focus.layer_id == ui.layer_id()
                    && !ui.clip_rect().contains_rect(focus.rect)
                    && !focus.rect.intersects(footer.min_rect())
                {
                    focus.scroll_to_me(None);
                }
            }
        });
    diagram(ui, sketch.shrink(24.0), pal, vm, guide, side, step);
}

fn guide_title(ui: &mut Ui, pal: &Palette, label: &str) {
    let title = widgets::wrapped(ui, label, 26., fam::sans_semibold(), pal.ink);
    ui.ctx().accesskit_node_builder(title.id, |node| {
        node.set_role(egui::accesskit::Role::Heading);
        node.set_label(label);
        node.set_level(1);
        node.set_live(egui::accesskit::Live::Polite);
    });
}

fn nearby(ui: &mut Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let lang = vm.look.language;
    if vm
        .outgoing_pair_request
        .as_ref()
        .is_some_and(|r| !matches!(r.state.as_str(), "accepted" | "cancelled"))
    {
        dock::request(ui, pal, vm, actions);
    }
    let mut peers = vm.discovered_peers().peekable();
    if peers.peek().is_none() {
        widgets::wrapped(
            ui,
            text(
                lang,
                if vm.discovery_enabled() {
                    Key::NoNearbyComputers
                } else {
                    Key::DiscoveryDisabled
                },
            ),
            14.,
            fam::sans(),
            pal.ink,
        );
    }
    for peer in peers {
        let name = if peer.display_name.is_empty() {
            text(lang, Key::WithoutAName)
        } else {
            &peer.display_name
        };
        ui.push_id(&peer.node_id, |ui| {
            ui.separator();
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let connect = act(
                        ui,
                        pal,
                        text(lang, Key::Connect),
                        Kind::Solid,
                        !vm.inflight
                            .iter()
                            .any(|r| r.request == Request::PairingRequest),
                        actions,
                        || Action::connect_discovered(peer),
                    );
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 4.;
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(name)
                                    .font(font(18., fam::sans_semibold()))
                                    .color(pal.ink),
                            )
                            .truncate(),
                        );
                        ui.ctx().accesskit_node_builder(connect.id, |node| {
                            node.set_label(fill(lang, Key::ChooseDiscovered, &[&name]))
                        });
                        if !peer.system_name.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&peer.system_name)
                                        .font(font(13., fam::sans()))
                                        .color(pal.ink2),
                                )
                                .truncate(),
                            );
                        }
                    });
                });
            });
            ui.collapsing(text(lang, Key::Details), |ui| {
                widgets::wrapped(ui, &peer.address, 13., fam::mono(), pal.ink2);
                if widgets::small_button(ui, pal, text(lang, Key::HideDiscovered), true).clicked() {
                    actions.push(Action::HideDiscovered(peer.node_id.clone()));
                }
            });
        });
    }
    ui.separator();
    act(
        ui,
        pal,
        text(lang, Key::GuideManual),
        Kind::Plain,
        true,
        actions,
        || Action::Setup(Edit::Manual(true)),
    );
    for peer in vm.hidden_discovered_peers() {
        ui.push_id(&peer.node_id, |ui| {
            ui.horizontal_wrapped(|ui| {
                widgets::hint(ui, pal, &peer.display_name);
                if widgets::small_button(ui, pal, text(lang, Key::ShowDiscovered), true).clicked() {
                    actions.push(Action::ShowDiscovered(peer.node_id.clone()));
                }
            })
        });
    }
}

fn paired(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    guide: &Guide,
    now: Instant,
    actions: &mut Vec<Action>,
    preview: &mut Side,
) {
    let lang = vm.look.language;
    let ws = vm
        .workspace()
        .expect("only a connected guide reaches this view");
    let title = |ui: &mut Ui, s: &str| {
        guide_title(ui, pal, s);
    };
    let explain = |ui: &mut Ui, key| {
        widgets::wrapped(ui, text(lang, key), 15., fam::sans(), pal.ink2);
    };
    let diagnose = |ui: &mut Ui, actions: &mut Vec<Action>| {
        act(
            ui,
            pal,
            text(lang, Key::Diagnostics),
            Kind::Plain,
            true,
            actions,
            || Action::ToggleModal(Modal::Diag),
        );
    };
    let Some(peer) = ws
        .peers()
        .find(|peer| peer.node_id == guide.peer && peer.online)
    else {
        title(ui, text(lang, Key::ThePairIsMade));
        explain(ui, Key::GuideWaitingForPeer);
        diagnose(ui, actions);
        return;
    };
    let name = ws.peer_name(peer, lang);
    if ws.needs_attention() || vm.capability_missing("CAPTURE") {
        title(ui, text(lang, Key::GuideWaitAccess));
        explain(
            ui,
            if !ws.needs_attention() && !vm.capability_missing("INJECT") {
                Key::GuideControls
            } else {
                Key::AdviceNoCapture
            },
        );
        diagnose(ui, actions);
        return;
    }
    if !ws.0.is_owner {
        title(ui, text(lang, Key::ThePairIsMade));
        explain(ui, Key::GuideOtherControls);
        if !ws.can_claim() {
            diagnose(ui, actions);
        }
        return;
    }
    match guide.page {
        Page::Place => {
            title(ui, &fill(lang, Key::AdviceSide, &[&name]));
            if vm
                .simple_pair()
                .is_some_and(|(_, i)| vm.editor.nodes[i].node_id == guide.peer)
            {
                explain(ui, Key::GuideSideHelp);
                ui.horizontal_wrapped(|ui| {
                    for side in Side::ALL {
                        let choice = act(
                            ui,
                            pal,
                            side.label(lang),
                            Kind::Solid,
                            true,
                            actions,
                            || Action::PlacePeer {
                                node_id: guide.peer.clone(),
                                side,
                            },
                        );
                        if choice.hovered() || choice.has_focus() {
                            *preview = side;
                        }
                    }
                });
            } else {
                explain(
                    ui,
                    if vm.editor.nodes.len() > 2 {
                        Key::AdviceNoRoute
                    } else {
                        Key::GuideWaitingForPeer
                    },
                );
                diagnose(ui, actions);
            }
        }
        Page::Placed(side) => {
            title(ui, text(lang, Key::GuideCheck));
            if vm.editor.save.sent.is_some() || vm.editor.dirty() {
                explain(ui, Key::GuideWaitLayout);
                return;
            }
            if !vm.gui_has(GuiFeature::CheckCrossing) {
                explain(ui, Key::CoreRestartForTools);
            } else if let Some(link) = vm.editor.links.iter().find(|link| {
                vm.edge_for(link) == Some((side, guide.peer.as_str())) && vm.can_check(link)
            }) {
                explain(ui, Key::GuideCheckHelp);
                act(
                    ui,
                    pal,
                    text(lang, Key::GuideStartCheck),
                    Kind::Solid,
                    true,
                    actions,
                    || Action::Setup(Edit::Check(link.id.clone())),
                );
            } else {
                explain(
                    ui,
                    if ws.0.edge_pause_minutes != 0 || !ws.0.game_guard_reason.is_empty() {
                        Key::TrialBlocked
                    } else {
                        Key::TrialNoLink
                    },
                );
                diagnose(ui, actions);
            }
            act(
                ui,
                pal,
                text(lang, Key::GuideChooseAgain),
                Kind::Plain,
                true,
                actions,
                || Action::Setup(Edit::Reposition),
            );
        }
        Page::Check {
            side, stage, until, ..
        } => {
            match stage {
                TrialStage::Ready => {
                    title(ui, text(lang, Key::GuideOut));
                    let key = match side {
                        Side::Left => Key::GuideLeaveLeft,
                        Side::Right => Key::GuideLeaveRight,
                        Side::Top => Key::GuideLeaveTop,
                        Side::Bottom => Key::GuideLeaveBottom,
                    };
                    widgets::wrapped(ui, &fill(lang, key, &[&name]), 16., fam::sans(), pal.ink);
                }
                TrialStage::Away => {
                    title(ui, text(lang, Key::GuideReturn));
                    explain(ui, Key::TrialAway);
                }
                _ => {
                    title(ui, text(lang, Key::GuideCheck));
                    explain(ui, Key::Applying);
                    return;
                }
            }
            let left = until
                .saturating_duration_since(now)
                .as_millis()
                .div_ceil(1000);
            widgets::hint(ui, pal, &fill(lang, Key::GuideCheckTime, &[&left]));
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        Page::Done(_) if ws.0.focus == "LOCAL" => {
            title(ui, text(lang, Key::GuideCompleted));
            explain(ui, Key::GuideOptional);
            ui.horizontal_wrapped(|ui| {
                for section in [Modal::Clip, Modal::Audio] {
                    act(
                        ui,
                        pal,
                        section.title(lang),
                        Kind::Plain,
                        true,
                        actions,
                        || Action::ToggleModal(section),
                    );
                }
            });
            let mut autostart = vm.settings.autostart;
            if ui
                .checkbox(&mut autostart, text(lang, Key::Autostart))
                .changed()
            {
                actions.push(Action::SetAutostart(autostart));
            }
            if let Some(error) = &vm.settings.autostart_error {
                widgets::hint(ui, pal, error);
            }
        }
        _ => {
            explain(ui, Key::ReturningInput);
        }
    }
}

fn diagram(
    ui: &Ui,
    rect: Rect,
    pal: &Palette,
    vm: &ViewModel,
    guide: &Guide,
    side: Side,
    step: u8,
) {
    let p = ui.painter();
    let lang = vm.look.language;
    let center = rect.center();
    let label = Pos2::new(rect.left(), rect.top() + 12.);
    p.text(
        label,
        Align2::LEFT_CENTER,
        text(lang, Key::GuideConnection),
        font(14., fam::sans_semibold()),
        pal.ink,
    );
    p.text(
        label + Vec2::new(0., 24.),
        Align2::LEFT_CENTER,
        fill(lang, Key::GuideStep, &[&step]),
        font(12., fam::mono()),
        pal.ink2,
    );
    let unit = (rect.width() / 4. - 3.).max(1.);
    for i in 0..4 {
        let start = Pos2::new(rect.left() + f32::from(i) * (unit + 4.), label.y + 49.);
        p.line_segment(
            [start, start + Vec2::new(unit, 0.)],
            Stroke::new(2., if i < step { pal.accent } else { pal.line }),
        );
    }
    let axis = match side {
        Side::Left => -Vec2::X,
        Side::Right => Vec2::X,
        Side::Top => -Vec2::Y,
        Side::Bottom => Vec2::Y,
    };
    let w = if side.horizontal() {
        rect.width() * 0.36
    } else {
        (rect.width() * 0.6).min((rect.height() - 102.) * 0.62)
    };
    let size = Vec2::new(w, w * 0.64);
    let gap = (rect.width() * 0.22).min(70.);
    let spacing = (if side.horizontal() { size.x } else { size.y }) + gap;
    let mid = center + Vec2::Y * 23.;
    let away = matches!(
        guide.page,
        Page::Check {
            stage: TrialStage::Away,
            ..
        }
    );
    for remote in [false, true] {
        let at = mid + axis * spacing * if remote { 0.5 } else { -0.5 };
        let bounds = Rect::from_center_size(at, size);
        let active = remote == away;
        let ink = if active { pal.accent_ink } else { pal.ink2 };
        p.rect(
            bounds,
            7.,
            if active { pal.accent_soft } else { pal.bg2 },
            Stroke::new(1.5, if active { pal.accent } else { pal.line }),
            StrokeKind::Inside,
        );
        p.text(
            at,
            Align2::CENTER_CENTER,
            if !remote {
                "01"
            } else if step < 3 {
                "?"
            } else {
                "02"
            },
            font(20., fam::mono_medium()),
            ink,
        );
        p.hline(
            bounds.shrink(w * 0.34).x_range(),
            bounds.bottom() + 6.,
            Stroke::new(2., ink),
        );
    }
    for i in -3..=3 {
        let a = mid + axis * (i as f32 * gap / 9.);
        let n = if away { -i } else { i };
        p.circle_filled(
            a,
            if n == 2 { 3.0 } else { 1.5 },
            if step >= 3 || n < 0 {
                pal.accent
            } else {
                pal.line
            },
        );
    }
    for (remote, key) in [(false, Key::ThisComputer), (true, Key::GuideNeedsPeer)] {
        let number = if !remote {
            "01"
        } else if step < 3 {
            "?"
        } else {
            "02"
        };
        let at = Pos2::new(rect.left(), rect.bottom() - if remote { 8. } else { 29. });
        p.text(
            at,
            Align2::LEFT_CENTER,
            number,
            font(12., fam::mono_medium()),
            if remote == away {
                pal.accent_ink
            } else {
                pal.ink2
            },
        );
        p.text(
            at + Vec2::X * 26.,
            Align2::LEFT_CENTER,
            text(lang, key),
            font(12., fam::sans()),
            pal.ink2,
        );
    }
}
