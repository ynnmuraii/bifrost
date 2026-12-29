//! Properties take space next to the map without taking over its pointer or focus.

use eframe::egui::{self, Align, Layout, Rect, Ui, UiBuilder, Vec2};
use ui_text::{text, Key};

use super::{bridge_description, parse_diagonal};
use crate::ui::{theme::fam, widgets, Palette, UiState};
use crate::view_model::layout::{MapLink, MapModel, MapMonitor, MapNode};
use crate::view_model::{Action, ViewModel};

pub(super) fn split(rect: Rect, state: &UiState) -> (Rect, Option<Rect>) {
    if state.selected_display.is_none() && state.selected_bridge.is_none() {
        return (rect, None);
    }
    let (map, panel) = if rect.width() < 800.0 && rect.height() >= 420.0 {
        rect.split_top_bottom_at_y(rect.bottom() - (rect.height() * 0.45).min(300.0))
    } else {
        rect.split_left_right_at_x(rect.right() - (rect.width() * 0.37).clamp(244.0, 312.0))
    };
    (map, Some(panel))
}

pub(super) fn show(
    parent: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    st: &mut UiState,
    model: &MapModel,
    rect: Rect,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    let display = st.selected_display.as_ref().and_then(|(id, screen)| {
        let node = model.nodes.iter().find(|node| node.node_id == *id)?;
        let mon = node.mons.iter().find(|mon| mon.display_id == *screen)?;
        Some((node, mon))
    });
    let bridge = st
        .selected_bridge
        .as_ref()
        .and_then(|id| model.links.iter().find(|link| link.bridge_id == *id));
    let key = if display.is_some() {
        Key::DisplayProperties
    } else {
        Key::BridgeProperties
    };
    let painter = parent.painter();
    painter.rect_filled(rect, 0.0, pal.card);
    if rect.width() > rect.height() {
        painter.hline(rect.x_range(), rect.top(), pal.hairline());
    } else {
        painter.vline(rect.left(), rect.y_range(), pal.hairline());
    }
    let inside = rect.shrink2(Vec2::new(16.0, 12.0));
    let mut ui = parent.new_child(
        UiBuilder::new()
            .id_salt("monitor-inspector")
            .max_rect(inside),
    );
    ui.set_clip_rect(rect.intersect(parent.clip_rect()));
    let close = ui
        .horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (button, response) =
                    ui.allocate_exact_size(Vec2::splat(32.0), egui::Sense::click());
                let label = text(lang, Key::ClosePanel);
                let response = response
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(label);
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label)
                });
                if let Some((_, pending)) = &mut st.inspector_focus {
                    if *pending {
                        response.request_focus();
                        *pending = false;
                    }
                }
                widgets::focus_ring(ui, pal, &response);
                if response.hovered() || response.has_focus() {
                    ui.painter()
                        .circle_filled(button.center(), 16.0, pal.accent_soft);
                }
                widgets::paint_icon(
                    ui.painter(),
                    widgets::Icon::Close,
                    button.center(),
                    16.0,
                    pal.ink,
                );
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    widgets::text(ui, text(lang, key), 15.0, fam::sans_semibold(), pal.ink);
                });
                response.clicked()
            })
            .inner
        })
        .inner;
    if close
        || (display.is_none() && bridge.is_none())
        || (vm.modal.is_none()
            && (vm.settings.rename_draft.is_none()
                || !display.is_some_and(|(node, _)| vm.self_node() == Some(node.node_id.as_str())))
            && !vm.appearance_open
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
    {
        if vm.settings.rename_draft.is_some()
            && !vm.pairing.expanded
            && !vm
                .inflight
                .iter()
                .any(|entry| entry.request == crate::view_model::Request::RenameComputer)
        {
            actions.push(Action::EditName(None));
        }
        if let Some((id, _)) = st.inspector_focus.take() {
            ui.memory_mut(|mem| mem.request_focus(id));
        }
        st.selected_display = None;
        st.selected_bridge = None;
        ui.ctx().request_repaint();
        return;
    }
    ui.separator();
    let scroll_id = egui::Id::new((&st.selected_display, &st.selected_bridge));
    egui::ScrollArea::vertical()
        .id_salt(scroll_id)
        .auto_shrink([false, false])
        .show(&mut ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            if let Some((node, mon)) = display {
                display_details(ui, pal, vm, node, mon, actions);
                for link in &model.links {
                    if [(link.a, link.a_display), (link.b, link.b_display)]
                        .iter()
                        .any(|&(i, j)| {
                            model.nodes[i].node_id == node.node_id
                                && model.nodes[i]
                                    .mons
                                    .get(j)
                                    .is_some_and(|m| m.display_id == mon.display_id)
                        })
                    {
                        ui.separator();
                        bridge_details(ui, pal, vm, model, link, actions);
                    }
                }
            } else if let Some(link) = bridge {
                bridge_details(ui, pal, vm, model, link, actions);
                widgets::hint(ui, pal, text(lang, Key::BridgeAllSegments));
            }
            if let Some(focus) = ui
                .memory(|m| m.focused())
                .and_then(|id| ui.ctx().read_response(id))
            {
                if focus.gained_focus()
                    && !focus.interact_rect.contains_rect(focus.rect)
                    && focus.layer_id == ui.layer_id()
                {
                    focus.scroll_to_me(None);
                }
            }
            ui.add_space(12.0);
        });
}

fn platform_support(ui: &mut Ui, pal: &Palette, vm: &ViewModel, node: &str) {
    let Some(status) = vm
        .status
        .as_ref()
        .filter(|_| vm.connection.is_connected() && vm.workspace().is_some())
    else {
        return;
    };
    let local = status.local_node_id == node;
    let report = if local {
        status.platform_support
    } else {
        status
            .members
            .iter()
            .find(|member| member.online && member.node_id == node)
            .and_then(|member| member.platform_support)
    };
    let Some(report) = report else { return };
    let lang = vm.look.language;
    ui.separator();
    widgets::text(
        ui,
        text(
            lang,
            if local {
                Key::PlatformSupport
            } else {
                Key::AdvertisedSupport
            },
        ),
        13.0,
        fam::sans_medium(),
        pal.ink,
    );
    egui::Grid::new(("platform-support", node))
        .num_columns(2)
        .spacing([12.0, 4.0])
        .max_col_width(ui.available_width() - 48.0)
        .show(ui, |ui| {
            for (key, supported) in [
                (Key::SupportsCapture, report.capture),
                (Key::SupportsReceive, report.receive),
                (Key::SupportEmergency, report.emergency_hotkey),
                (Key::SupportClipboardText, report.text_clipboard),
                (Key::SupportClipboardImage, report.image_clipboard),
            ] {
                widgets::hint(ui, pal, text(lang, key));
                let answer = if supported { Key::Yes } else { Key::No };
                widgets::text(ui, text(lang, answer), 12.0, fam::sans_medium(), pal.ink);
                ui.end_row();
            }
        });
}

fn display_details(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    node: &MapNode,
    mon: &MapMonitor,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    let local = vm.self_node() == Some(node.node_id.as_str());
    if local && !vm.pairing.expanded {
        crate::ui::rename::show(ui, pal, vm, &node.name, actions);
    } else {
        widgets::wrapped(ui, &node.name, 17.0, fam::sans_semibold(), pal.ink);
    }
    widgets::wrapped(ui, &mon.res, 13.0, fam::mono(), pal.ink);
    let (address, port) = vm.listener();
    if local && port != 0 && crate::ui::dock::remotely_usable_address(address) {
        let socket = if address.contains(':') {
            format!("[{address}]:{port}")
        } else {
            format!("{address}:{port}")
        };
        ui.add(
            egui::Label::new(egui::RichText::new(socket).monospace().color(pal.ink))
                .selectable(true)
                .wrap(),
        );
    }
    if node.target
        && vm.gui_has(protocol::ipc::GuiFeature::ScreenCue)
        && widgets::small_button(ui, pal, text(lang, Key::FindCursor), !vm.silent).clicked()
    {
        actions.push(Action::FindCursor);
    }
    if !local
        && vm.gui_has(protocol::ipc::GuiFeature::Files)
        && widgets::small_button(
            ui,
            pal,
            text(lang, Key::SendFile),
            !vm.silent && vm.connection.is_connected(),
        )
        .clicked()
    {
        actions.push(Action::File(crate::view_model::files::Edit::Review {
            target: Some(node.node_id.clone()),
            file: None,
        }));
    }
    for value in [&node.os, &node.app_version] {
        if !value.is_empty() {
            widgets::hint(ui, pal, value);
        }
    }
    platform_support(ui, pal, vm, &node.node_id);
    if !local {
        super::pointer::show(ui, pal, vm, &node.node_id, actions);
    }
    ui.separator();
    let source = match mon.size_source {
        "auto" => Key::SizeSourceAuto,
        "manual" => Key::SizeSourceManual,
        _ => Key::SizeSourceUnknown,
    };
    widgets::text(
        ui,
        text(lang, Key::SizeSource),
        13.0,
        fam::sans_medium(),
        pal.ink,
    );
    widgets::hint(ui, pal, text(lang, source));
    let label = ui.label(text(lang, Key::DiagonalInches));
    let id = egui::Id::new(("display-diagonal", &node.node_id, &mon.display_id));
    let mut value = ui
        .ctx()
        .data_mut(|data| data.get_temp::<String>(id))
        .unwrap_or_else(|| {
            mon.diagonal_inches
                .map(|v| format!("{v:.2}"))
                .unwrap_or_default()
        });
    let edit = ui
        .add(
            egui::TextEdit::singleline(&mut value)
                .id_salt(id)
                .desired_width(ui.available_width())
                .hint_text(text(lang, Key::SizeSourceUnknown)),
        )
        .labelled_by(label.id);
    let parsed = parse_diagonal(&value);
    if !value.is_empty() && parsed.is_none() {
        ui.colored_label(pal.accent_ink, text(lang, Key::InvalidDiagonal));
    }
    let apply = widgets::small_button(ui, pal, text(lang, Key::ApplyDisplaySize), parsed.is_some())
        .clicked()
        || (edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)));
    if let Some(inches) = parsed.filter(|_| apply) {
        actions.push(Action::SetDisplayDiagonal {
            node_id: node.node_id.clone(),
            display_id: mon.display_id.clone(),
            inches,
        });
    }
    if edit.changed() {
        ui.ctx().data_mut(|data| data.insert_temp(id, value));
    }
    if widgets::small_button(ui, pal, text(lang, Key::ResetDisplaySize), true).clicked() {
        actions.push(Action::ResetDisplaySize {
            node_id: node.node_id.clone(),
            display_id: mon.display_id.clone(),
        });
        ui.ctx().data_mut(|data| data.remove::<String>(id));
    }
    widgets::hint(ui, pal, text(lang, Key::DisplaySizeMapOnly));
    widgets::hint(ui, pal, text(lang, Key::ShiftDragDisplay));
}

fn bridge_details(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    model: &MapModel,
    link: &MapLink,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    ui.push_id(&link.id, |ui| {
        widgets::wrapped(
            ui,
            &bridge_description(model, link, lang),
            13.0,
            fam::sans(),
            pal.ink,
        );
        if !link.disabled && vm.gui_has(protocol::ipc::GuiFeature::Alignment) {
            let start = widgets::button(
                ui,
                pal,
                text(lang, Key::AlignTransition),
                widgets::Kind::Solid,
                true,
            );
            if start.clicked() {
                actions.push(Action::Align(crate::view_model::alignment::Edit::Open(
                    link.id.clone(),
                )));
            }
        }
        if !link.disabled {
            if vm
                .editor
                .links
                .iter()
                .any(|edge| edge.id == link.id && vm.can_check(edge))
                && widgets::small_button(ui, pal, text(lang, Key::GuideCheck), true).clicked()
            {
                actions.push(Action::Setup(crate::view_model::setup::Edit::Check(
                    link.id.clone(),
                )));
            }
            super::edge_policy::show(ui, pal, vm, link, actions);
        }
        let action = if link.disabled {
            Key::EnableBridge
        } else {
            Key::DisableBridge
        };
        if widgets::small_button(ui, pal, text(lang, action), true).clicked() {
            actions.push(Action::SetBridgeEnabled {
                link_id: link.id.clone(),
                enabled: link.disabled,
            });
        }
    });
}
