use super::{
    modal::row,
    theme::{fam, font, Palette},
    widgets::{self, Kind},
};
use crate::{
    gui_settings::Theme,
    view_model::{
        profiles::{Edit, Preview},
        Action, ViewModel,
    },
};
use eframe::egui::{self, Align2, Rect, Stroke, StrokeKind, Ui};
use ui_text::{fill, text, Key};

pub(super) fn body(ui: &mut Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let lang = vm.look.language;
    let shelf = &vm.profiles;
    let label = |key| text(lang, key);
    if let Some(error) = shelf.load_error {
        row(ui, pal, label(Key::WorkspaceProfiles), true, |ui| {
            widgets::hint(ui, pal, label(error));
        });
        return;
    }
    if shelf.busy() {
        row(ui, pal, label(Key::WorkspaceProfiles), true, |ui| {
            widgets::hint(ui, pal, label(Key::ProfileApplying));
        });
        return;
    }
    let ready = vm.profile_ready();
    if let Some(plan) = &shelf.preview {
        preview(ui, pal, vm, plan, actions);
        return;
    }
    if let Some((i, name)) = shelf
        .deleting
        .and_then(|i| Some((i, shelf.names().nth(i)?)))
    {
        row(ui, pal, label(Key::WorkspaceProfiles), true, |ui| {
            widgets::wrapped(
                ui,
                &fill(lang, Key::ProfileRemove, &[&name]),
                15.,
                fam::sans_medium(),
                pal.ink,
            );
            widgets::duo(ui, |ui| {
                if widgets::button(ui, pal, label(Key::Cancel), Kind::Plain, true).clicked() {
                    actions.push(Action::Profile(Edit::Back));
                }
                if widgets::button(ui, pal, label(Key::Remove), Kind::Hot, true).clicked() {
                    actions.push(Action::Profile(Edit::Delete(i)));
                }
            });
        });
        return;
    }
    row(ui, pal, label(Key::ProfileLibrary), false, |ui| {
        if shelf.can_undo()
            && widgets::notice_button(ui, pal, label(Key::ProfileUndo), Kind::Plain, ready)
                .clicked()
        {
            actions.push(Action::Profile(Edit::Undo));
        }
        if shelf.names().len() == 0 {
            widgets::wrapped(ui, label(Key::ProfileEmpty), 14., fam::sans(), pal.ink);
        }
        for (i, name) in shelf.names().enumerate() {
            ui.push_id(i, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let matched = shelf.matches(i);
                    let title = widgets::wrapped(
                        ui,
                        name,
                        15.,
                        fam::sans_semibold(),
                        if matched { pal.ink } else { pal.ink2 },
                    );
                    if widgets::notice_button(
                        ui,
                        pal,
                        label(Key::ProfilePreview),
                        Kind::Plain,
                        ready && matched,
                    )
                    .labelled_by(title.id)
                    .clicked()
                    {
                        actions.push(Action::Profile(Edit::Preview(i)));
                    }
                    if ui.link(label(Key::Remove)).labelled_by(title.id).clicked() {
                        actions.push(Action::Profile(Edit::AskDelete(i)));
                    }
                });
                if !shelf.matches(i) {
                    widgets::hint(ui, pal, label(Key::ProfileScreensChanged));
                }
            });
        }
    });
    row(ui, pal, label(Key::ProfileNew), true, |ui| {
        let title = widgets::text(
            ui,
            label(Key::ProfileName),
            13.,
            fam::sans_medium(),
            pal.ink,
        );
        let mut name = shelf.name.clone();
        let response = ui
            .add(
                egui::TextEdit::singleline(&mut name)
                    .desired_width(f32::INFINITY)
                    .char_limit(32)
                    .hint_text(label(Key::ProfileSample)),
            )
            .labelled_by(title.id);
        if response.changed() {
            actions.push(Action::Profile(Edit::Name(name.clone())));
        }
        let can_save = ready && !name.trim().is_empty();
        let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if (widgets::button(ui, pal, label(Key::ProfileSave), Kind::Hot, can_save).clicked()
            || enter)
            && can_save
        {
            actions.push(Action::Profile(Edit::Save(name)));
        }
        if !ready {
            widgets::hint(ui, pal, label(Key::ProfileBusy));
        }
    });
}

fn preview(ui: &mut Ui, pal: &Palette, vm: &ViewModel, plan: &Preview, actions: &mut Vec<Action>) {
    let lang = vm.look.language;
    let p = &plan.target;
    let theme = if p.appearance.follow_system_theme {
        Key::SystemTheme
    } else if p.appearance.theme == Theme::Dark {
        Key::Dark
    } else {
        Key::Light
    };
    let node_name = |id: &str| {
        vm.editor
            .nodes
            .iter()
            .find(|n| n.node_id == id)
            .map(|n| n.label(lang))
            .unwrap_or_default()
    };
    row(ui, pal, text(lang, Key::Layout), true, |ui| {
        widgets::wrapped(ui, &plan.name, 18., fam::sans_semibold(), pal.ink);
        ui.columns(2, |cols| {
            for (ui, (key, map)) in cols.iter_mut().zip([
                (Key::ProfileBefore, &plan.before.map),
                (Key::ProfileAfter, &p.map),
            ]) {
                widgets::cap(ui, pal, text(lang, key));
                miniature(ui, pal, map, &node_name, key == Key::ProfileAfter);
            }
        });
        widgets::wrapped(
            ui,
            &fill(
                lang,
                Key::ProfileSummary,
                &[&p.screens.len(), &p.links.len(), &text(lang, theme)],
            ),
            14.,
            fam::sans_medium(),
            pal.ink,
        );
        if !p.preferred.is_empty() {
            widgets::hint(
                ui,
                pal,
                &fill(lang, Key::ProfilePreferred, &[&node_name(&p.preferred)]),
            );
        }
        for link in &p.links {
            let endpoint =
                |e: &config::EndpointConfig| node_name(e.node.strip_prefix("peer:").unwrap_or(""));
            let (mode, _) = super::map_view::edge_policy::describe(p.rules[&link.id].mode);
            widgets::hint(
                ui,
                pal,
                &format!(
                    "{} — {}: {}",
                    endpoint(&link.from),
                    endpoint(&link.to),
                    text(lang, mode)
                ),
            );
        }
        for (node, profile) in &p.pointers {
            widgets::hint(
                ui,
                pal,
                &fill(
                    lang,
                    Key::ProfilePointer,
                    &[
                        &node_name(node),
                        &profile.motion_percent,
                        &profile.scroll_percent,
                    ],
                ),
            );
        }
        for (node, volume) in &p.volume {
            widgets::hint(
                ui,
                pal,
                &fill(lang, Key::ProfileVolume, &[&node_name(node), volume]),
            );
        }
        widgets::hint(ui, pal, text(lang, Key::ProfilePrivacy));
        widgets::duo(ui, |ui| {
            if widgets::button(ui, pal, text(lang, Key::Cancel), Kind::Plain, true).clicked() {
                actions.push(Action::Profile(Edit::Back));
            }
            if widgets::button(
                ui,
                pal,
                text(lang, Key::Apply),
                Kind::Hot,
                vm.profile_ready(),
            )
            .clicked()
            {
                actions.push(Action::Profile(Edit::Apply));
            }
        });
    });
}

fn miniature(
    ui: &mut Ui,
    pal: &Palette,
    map: &config::MapConfig,
    name: &impl Fn(&str) -> String,
    after: bool,
) {
    let (area, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 86.), egui::Sense::hover());
    let mut bounds = Rect::NOTHING;
    for d in &map.displays {
        let [x, y, w, h] = d.rect;
        bounds = bounds.union(Rect::from_min_size(
            egui::pos2(x as f32, y as f32),
            egui::vec2(w as f32, h as f32),
        ));
    }
    if !bounds.is_positive() || !bounds.is_finite() {
        return;
    }
    let scale = ((area.width() - 6.) / bounds.width()).min((area.height() - 6.) / bounds.height());
    let color = if after { pal.accent_ink } else { pal.ink2 };
    let painter = ui.painter_at(area);
    for d in &map.displays {
        let [x, y, w, h] = d.rect;
        let at = area.center() + (egui::pos2(x as f32, y as f32) - bounds.center()) * scale;
        let rect = Rect::from_min_size(at, egui::vec2(w as f32, h as f32) * scale).shrink(1.5);
        if !rect.is_positive() {
            continue;
        }
        painter.rect(
            rect,
            3.,
            if after { pal.accent_soft } else { pal.bg },
            Stroke::new(1., color),
            StrokeKind::Inside,
        );
        if rect.width() > 36. && rect.height() > 17. {
            let label = name(&d.node_id);
            let font = font(11., fam::mono());
            let galley = painter.layout_no_wrap(label, font, color);
            if galley.size().x <= rect.width() - 6. {
                painter.galley(
                    Align2::CENTER_CENTER
                        .anchor_size(rect.center(), galley.size())
                        .min,
                    galley,
                    color,
                );
            }
        }
    }
}

pub(super) fn suggestion(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    rect: Rect,
    actions: &mut Vec<Action>,
) -> bool {
    let Some((i, name)) = vm.profiles.suggestion() else {
        return false;
    };
    if vm.modal.is_some()
        || vm.appearance_open
        || vm.pairing.expanded
        || vm.incoming_pair_request.is_some()
        || vm.outcome.is_some()
        || !vm.profile_ready()
    {
        return false;
    }
    let lang = vm.look.language;
    let area = Rect::from_min_size(
        rect.min + egui::vec2(24., 60.),
        egui::vec2(rect.width() - 48., 22.),
    );
    let mut strip = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("profile-suggestion")
            .max_rect(area)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    if widgets::small_button(&mut strip, pal, text(lang, Key::Cancel), true).clicked() {
        actions.push(Action::Profile(Edit::Dismiss));
    }
    if widgets::small_button(&mut strip, pal, text(lang, Key::ProfilePreview), true).clicked() {
        actions.push(Action::Profile(Edit::Preview(i)));
    }
    strip.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.add(
            egui::Label::new(
                egui::RichText::new(fill(lang, Key::ProfileMatch, &[&name]))
                    .color(pal.accent_ink)
                    .font(font(13., fam::sans_medium())),
            )
            .truncate(),
        );
    });
    true
}
