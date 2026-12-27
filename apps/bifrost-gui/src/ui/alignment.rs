//! A temporary work surface, not another settings dialog. Drag either edge marker;
//! the line between them is the path the pointer will take at that height.

use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Key as K, Pos2, Rect, Sense, Stroke, Ui, UiBuilder, Vec2};
use protocol::ipc::TrialStage;
use ui_text::{fill, text, Key};

use super::{
    theme::{fam, font},
    widgets::{self, Kind},
    Palette,
};
use crate::view_model::{
    alignment::{Alignment, Edit, Phase},
    Action, ViewModel,
};

pub(super) fn show(
    ui: &mut Ui,
    area: Rect,
    pal: &Palette,
    vm: &ViewModel,
    align: &Alignment,
    now: Instant,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    let inset = area.shrink2(Vec2::new(22.0, 14.0));
    let mut surface = ui.new_child(
        UiBuilder::new()
            .id_salt("transition-alignment")
            .max_rect(inset),
    );
    surface.set_clip_rect(area.intersect(ui.clip_rect()));
    let testing = matches!(align.phase, Phase::Testing { .. });
    let pending = matches!(align.phase, Phase::Starting(_) | Phase::Stopping { .. });
    let close = if testing { Key::UndoTrial } else { Key::Cancel };
    let status = vm.status.as_ref();
    let can_try = vm.workspace().is_some_and(|workspace| {
        let s = workspace.0;
        s.focus == "LOCAL"
            && s.game_guard_reason.is_empty()
            && s.edge_pause_minutes == 0
            && s.layout_editable
            && align
                .sides
                .iter()
                .any(|side| workspace.can_switch(&side.node))
    });
    let ready = align.spans().is_some();
    let stage = match align.phase {
        Phase::Editing if !ready => Key::TrialSpan,
        Phase::Editing if status.is_some_and(|s| s.edge_pause_minutes > 0) => Key::PauseBlocksTrial,
        Phase::Editing if !can_try => Key::TrialBlocked,
        Phase::Editing => Key::AlignHelp,
        Phase::Testing {
            stage: TrialStage::Returned,
            ..
        } => Key::TrialReturned,
        Phase::Testing {
            stage: TrialStage::Away,
            ..
        } => Key::TrialAway,
        Phase::Testing { .. } => Key::TrialReady,
        _ => Key::Applying,
    };
    egui::ScrollArea::vertical()
        .id_salt("alignment-body")
        .auto_shrink([false, false])
        .show(&mut surface, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            let margins = ((ui.available_width() - 920.0) * 0.5).max(0.0);
            let mut content = ui.max_rect().shrink2(Vec2::new(margins, 0.0));
            content.set_width(ui.available_width() - margins * 2.0);
            let mut field = ui.new_child(UiBuilder::new().max_rect(content));
            let page = &mut field;
            page.horizontal_wrapped(|ui| {
                widgets::text(
                    ui,
                    text(lang, Key::AlignTransition),
                    22.0,
                    fam::sans_semibold(),
                    pal.ink,
                );
                if let Phase::Testing { until, .. } = align.phase {
                    let left = until
                        .saturating_duration_since(now)
                        .as_millis()
                        .div_ceil(1000);
                    widgets::text(
                        ui,
                        &fill(lang, Key::TrialTime, &[&left]),
                        13.0,
                        fam::mono(),
                        pal.ink2,
                    );
                    if left > 0 {
                        ui.ctx().request_repaint_after(Duration::from_secs(1));
                    }
                }
            });
            widgets::wrapped(
                page,
                text(lang, stage),
                15.0,
                fam::sans_medium(),
                if stage == Key::TrialReturned {
                    pal.ok
                } else {
                    pal.ink
                },
            );
            let guides =
                align.phase == Phase::Editing && vm.gui_has(protocol::ipc::GuiFeature::ScreenCue);
            let extra = if guides {
                if align.guide_message.is_some() {
                    76.0
                } else {
                    32.0
                }
            } else {
                0.0
            };
            let height = (inset.height() - 225.0 - extra).clamp(140.0, 350.0);
            draw_pair(page, pal, align, height, actions);
            if align.phase == Phase::Editing {
                if guides {
                    let available = can_try && align.guide_request.is_none() && !vm.silent;
                    let click =
                        widgets::small_button(page, pal, text(lang, Key::ShowGuides), available)
                            .clicked();
                    if available {
                        if click || align.refresh_at.is_some_and(|at| at <= now) {
                            actions.push(Action::Align(Edit::ShowGuides));
                        } else if let Some(at) = align.refresh_at {
                            page.ctx()
                                .request_repaint_after(at.saturating_duration_since(now));
                        }
                    }
                    if let Some(reason) = align.guide_message {
                        widgets::wrapped(
                            page,
                            text(lang, reason),
                            13.0,
                            fam::sans_medium(),
                            pal.accent_ink,
                        );
                    }
                }
                let info = if align.measured {
                    Key::AlignMeasured
                } else {
                    Key::AlignEstimated
                };
                widgets::wrapped(page, text(lang, info), 13.0, fam::sans(), pal.ink2);
                if align.desktop {
                    widgets::wrapped(
                        page,
                        text(lang, Key::AlignDesktop),
                        13.0,
                        fam::sans(),
                        pal.ink2,
                    );
                }
            }
            if let Some(message) = &align.message {
                widgets::wrapped(page, message, 14.0, fam::sans(), pal.accent_ink);
            }
            page.horizontal_wrapped(|ui| {
                let (label, edit, enabled) = match align.phase {
                    Phase::Editing => (
                        Key::TryTransition,
                        Edit::Try,
                        can_try && ready && !vm.silent,
                    ),
                    Phase::Testing {
                        stage: TrialStage::Returned,
                        ..
                    } => (Key::KeepTrial, Edit::Keep, can_try && !vm.silent),
                    _ => (Key::Readjust, Edit::Adjust, !pending),
                };
                if widgets::button(ui, pal, text(lang, label), Kind::Hot, enabled).clicked() {
                    actions.push(Action::Align(edit));
                }
                if testing
                    && label == Key::KeepTrial
                    && widgets::button(ui, pal, text(lang, Key::Readjust), Kind::Plain, true)
                        .clicked()
                {
                    actions.push(Action::Align(Edit::Adjust));
                }
                if widgets::button(ui, pal, text(lang, close), Kind::Ghost, !pending).clicked()
                    || (!pending
                        && ui
                            .input_mut(|input| input.consume_key(egui::Modifiers::NONE, K::Escape)))
                {
                    actions.push(Action::Align(Edit::Close));
                }
            });
            ui.advance_cursor_after_rect(page.min_rect());
        });
}

fn draw_pair(
    ui: &mut Ui,
    pal: &Palette,
    align: &Alignment,
    height: f32,
    actions: &mut Vec<Action>,
) {
    let (area, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    let painter = ui.painter_at(area);
    let order = align.order();
    let upright = matches!(
        align.sides[0].edge,
        config::Edge::Left | config::Edge::Right
    );
    let max = align.sides[0].extent.max(align.sides[1].extent);
    let spans = align.spans();
    let mut points = [Pos2::ZERO; 2];
    for (slot, index) in order.into_iter().enumerate() {
        let side = &align.sides[index];
        let ratio = (side.extent / max) as f32;
        let sign = if slot == 0 { -1.0 } else { 1.0 };
        let (centre, size) = if upright {
            let w = (area.width() - 46.0) / 2.0;
            (
                area.center() + Vec2::new(sign * (w / 2.0 + 20.0), 0.0),
                Vec2::new(w, ((height - 10.0) * ratio).max(74.0)),
            )
        } else {
            let h = (height - 36.0) / 2.0;
            (
                area.center() + Vec2::new(0.0, sign * (h / 2.0 + 15.0)),
                Vec2::new(((area.width() - 16.0) * ratio).max(144.0), h),
            )
        };
        let rect = Rect::from_center_size(centre, size);
        let editing = align.phase == Phase::Editing;
        let response = ui.interact(
            rect,
            ui.id().with(("guide", index)),
            if editing {
                Sense::click_and_drag()
            } else {
                Sense::hover()
            },
        );
        response.widget_info(|| egui::WidgetInfo::slider(editing, side.mark * 100.0, &side.name));
        if editing {
            use egui::accesskit::{Action as Access, ActionData, Orientation};
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.set_orientation(if upright {
                    Orientation::Vertical
                } else {
                    Orientation::Horizontal
                });
                node.set_min_numeric_value(side.limits.0 * 100.);
                node.set_max_numeric_value(side.limits.1 * 100.);
                node.set_numeric_value_step(0.5);
                node.remove_action(Access::Click);
                node.add_action(Access::SetValue);
                if side.mark < side.limits.1 {
                    node.add_action(Access::Increment);
                }
                if side.mark > side.limits.0 {
                    node.add_action(Access::Decrement);
                }
            });
            let change = ui.input(|input| {
                for request in input.accesskit_action_requests(response.id, Access::SetValue) {
                    if let Some(ActionData::NumericValue(value)) = request.data {
                        if value.is_finite() {
                            return Some(value / 100.);
                        }
                    }
                }
                let delta = input.num_accesskit_action_requests(response.id, Access::Increment)
                    as f64
                    - input.num_accesskit_action_requests(response.id, Access::Decrement) as f64;
                (delta != 0.).then_some(side.mark + delta * 0.005)
            });
            if let Some(mark) = change {
                actions.push(Action::Align(Edit::Mark(index, mark)));
            }
        }
        let on_edge = |frac: f64| {
            if upright {
                Pos2::new(
                    centre.x - sign * size.x * 0.5,
                    rect.top() + size.y * frac as f32,
                )
            } else {
                Pos2::new(
                    rect.left() + size.x * frac as f32,
                    centre.y - sign * size.y * 0.5,
                )
            }
        };
        if editing {
            if let Some(p) = response
                .interact_pointer_pos()
                .filter(|_| response.clicked() || response.dragged())
            {
                let mark = if upright {
                    (p.y - rect.top()) / size.y
                } else {
                    (p.x - rect.left()) / size.x
                };
                response.request_focus();
                actions.push(Action::Align(Edit::Mark(
                    index,
                    f64::from(mark.clamp(0.0, 1.0)),
                )));
            }
            if response.has_focus() {
                let (prev, next) = if upright {
                    (K::ArrowUp, K::ArrowDown)
                } else {
                    (K::ArrowLeft, K::ArrowRight)
                };
                let delta = ui.input_mut(|input| {
                    i32::from(input.consume_key(egui::Modifiers::NONE, next))
                        - i32::from(input.consume_key(egui::Modifiers::NONE, prev))
                });
                if delta != 0 {
                    actions.push(Action::Align(Edit::Mark(
                        index,
                        side.mark + f64::from(delta) * 0.005,
                    )));
                }
            }
            response.clone().on_hover_cursor(if upright {
                egui::CursorIcon::ResizeVertical
            } else {
                egui::CursorIcon::ResizeHorizontal
            });
        }
        let stroke = if response.has_focus() {
            Stroke::new(2.0, pal.accent)
        } else {
            Stroke::new(1.0, pal.line)
        };
        painter.rect(rect, 9.0, pal.bg2, stroke, egui::StrokeKind::Inside);
        let normal = if upright {
            Vec2::new(sign, 0.0)
        } else {
            Vec2::new(0.0, sign)
        };
        for tick in 1..20 {
            let p = on_edge(f64::from(tick) * 0.05);
            let len = if tick % 5 == 0 { 14.0 } else { 6.0 };
            painter.line_segment([p, p + normal * len], pal.hairline());
        }
        if let Some(spans) = spans {
            let (a, b) = spans[index];
            painter.line_segment(
                [on_edge(a / side.logical), on_edge(b / side.logical)],
                Stroke::new(3.0, pal.accent_ink),
            );
        }
        let point = on_edge(side.mark);
        points[slot] = point;
        painter.line_segment(
            [point, point + normal * 23.0],
            Stroke::new(2.0, pal.accent_ink),
        );
        let mut layout = egui::text::LayoutJob::simple_singleline(
            side.name.clone(),
            font(16.0, fam::sans_semibold()),
            pal.ink,
        );
        layout.wrap.max_width = (size.x - 52.0).max(72.0);
        layout.wrap.max_rows = 1;
        layout.wrap.break_anywhere = true;
        let galley = painter.layout_job(layout);
        let pos = centre - galley.size() / 2.0;
        painter.galley(pos, galley, pal.ink);
        if size.y > 92.0 {
            painter.text(
                centre - Vec2::new(0.0, 25.0),
                Align2::CENTER_CENTER,
                if slot == 0 { "01" } else { "02" },
                font(15.0, fam::pixel()),
                pal.ink2,
            );
        }
    }
    painter.line_segment(points, Stroke::new(1.5, pal.accent));
    for p in points {
        painter.circle_filled(p, 6.0, pal.accent);
        painter.circle_filled(p, 2.0, pal.on_accent);
    }
}
