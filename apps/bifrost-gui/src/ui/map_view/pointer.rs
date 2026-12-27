//! Local settings for sending to one peer. Moving a slider changes the draft and
//! the ruler; only Try and Save change the actual input path.
use eframe::egui::{self, Pos2, Stroke, Ui, Vec2};
use protocol::ipc::{GuiFeature, PointerOperation as Op};
use ui_text::{fill, text, Key, Lang};

use crate::{
    ui::{theme::fam, widgets, Palette},
    view_model::{Action, Request, ViewModel},
};

pub(super) fn show(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    peer: &str,
    actions: &mut Vec<Action>,
) {
    let Some(status) = vm
        .status
        .as_ref()
        .filter(|_| vm.gui_has(GuiFeature::Pointer))
    else {
        return;
    };
    let Some(member) = status.members.iter().find(|m| m.node_id == peer) else {
        return;
    };
    let Some(saved) = member
        .pointer_profile
        .and_then(|p| config::PointerProfile::try_from(p).ok())
    else {
        return;
    };
    let lang = vm.look.language;
    let mut profile = vm
        .settings
        .pointer
        .as_ref()
        .filter(|(node, _)| node == peer)
        .map_or(saved, |(_, p)| *p);
    let before = profile;
    let pending = vm
        .inflight
        .iter()
        .any(|entry| matches!(entry.request, Request::Pointer(_)));
    let ttl = member.pointer_trial_s;
    ui.separator();
    ui.push_id(("pointer-on", peer), |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.add_enabled_ui(!pending && !vm.silent, |ui| {
            slider(
                ui,
                pal,
                lang,
                Key::PointerSpeed,
                &mut profile.motion_percent,
            );
            ruler(ui, pal, lang, profile.motion_percent);
            ui.checkbox(
                &mut profile.match_distance,
                text(lang, Key::MatchPointerDistance),
            );
            if profile.match_distance {
                widgets::wrapped(
                    ui,
                    text(lang, Key::MatchPointerHint),
                    12.0,
                    fam::sans(),
                    pal.ink2,
                );
            }
            ui.collapsing(text(lang, Key::ScrollOptions), |ui| {
                slider(ui, pal, lang, Key::ScrollSpeed, &mut profile.scroll_percent);
                ui.checkbox(
                    &mut profile.reverse_vertical,
                    text(lang, Key::ReverseVertical),
                );
                ui.checkbox(
                    &mut profile.reverse_horizontal,
                    text(lang, Key::ReverseHorizontal),
                );
            });
            if ttl > 0 {
                widgets::wrapped(
                    ui,
                    &fill(lang, Key::PointerTrial, &[&ttl]),
                    13.0,
                    fam::sans_medium(),
                    pal.accent_ink,
                );
            }
            let can_try = status.is_owner && member.online;
            if !can_try {
                widgets::wrapped(
                    ui,
                    text(lang, Key::PointerOffline),
                    12.0,
                    fam::sans(),
                    pal.ink2,
                );
            }
            ui.horizontal_wrapped(|ui| {
                let mut send = |op| {
                    actions.push(Action::SetPointer {
                        peer: peer.into(),
                        operation: op,
                        profile,
                    })
                };
                if widgets::small_button(ui, pal, text(lang, Key::TryTransition), can_try).clicked()
                {
                    send(Op::Try);
                }
                if widgets::small_button(
                    ui,
                    pal,
                    text(lang, Key::Apply),
                    profile != saved || ttl > 0,
                )
                .clicked()
                {
                    send(Op::Save);
                }
                if widgets::small_button(
                    ui,
                    pal,
                    text(lang, Key::Cancel),
                    profile != saved || ttl > 0,
                )
                .clicked()
                {
                    send(Op::Revert);
                }
                if profile != config::PointerProfile::default()
                    && widgets::small_button(ui, pal, text(lang, Key::Reset), true).clicked()
                {
                    profile = config::PointerProfile::default();
                }
            });
            if profile != before {
                actions.push(Action::EditPointer {
                    peer: peer.into(),
                    profile,
                });
            }
        });
    });
}

fn slider(ui: &mut Ui, pal: &Palette, lang: Lang, label: Key, value: &mut u32) {
    let label = text(lang, label);
    widgets::text(ui, label, 14.0, fam::sans_semibold(), pal.ink);
    ui.scope(|ui| {
        widgets::style_slider(ui, pal, pal.line);
        ui.spacing_mut().slider_width = ui.available_width();
        ui.spacing_mut().interact_size.y = 26.0;
        let response = ui.add(
            egui::Slider::new(value, config::PointerProfile::RANGE)
                .logarithmic(true)
                .show_value(false)
                .step_by(5.0),
        );
        response
            .widget_info(|| egui::WidgetInfo::slider(ui.is_enabled(), f64::from(*value), label));
    });
    ui.horizontal(|ui| {
        widgets::hint(ui, pal, text(lang, Key::PointerSlower));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            widgets::hint(ui, pal, text(lang, Key::PointerFaster));
        });
    });
}

/// The two paths are relative to the centre of the ruler, not OS cursor coordinates.
fn ruler(ui: &mut Ui, pal: &Palette, lang: Lang, percent: u32) {
    let (area, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 42.0), egui::Sense::hover());
    let p = ui.painter_at(area);
    p.rect_filled(area, 6.0, pal.bg2);
    let width = (area.width() * 0.5 - 9.0).max(0.0);
    let centre = area.center();
    let dx = response
        .hover_pos()
        .map_or(width * 0.42, |p| p.x - centre.x)
        .clamp(-width, width);
    for (dy, scale, ink) in [
        (-7.0, 1.0, pal.ink2),
        (7.0, percent as f32 / 100.0, pal.accent_ink),
    ] {
        let y = centre.y + dy;
        let x = centre.x + (dx * scale).clamp(-width, width);
        p.hline(centre.x - width..=centre.x + width, y, pal.hairline());
        p.line_segment(
            [Pos2::new(centre.x, y), Pos2::new(x, y)],
            Stroke::new(2.0, ink),
        );
        p.circle_filled(Pos2::new(x, y), 3.5, ink);
    }
    response.on_hover_text(text(lang, Key::PointerRulerHint));
}
