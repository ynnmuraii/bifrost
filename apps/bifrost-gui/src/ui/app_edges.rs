//! Application exceptions narrow automatic crossings; they never grant input.
use super::{
    map_view::edge_policy::describe,
    theme::{fam, Palette},
    widgets::{self, Kind},
};
use crate::view_model::{Action, Request, ViewModel};
use config::edge::Mode;
use eframe::egui::{self, Ui};
use protocol::ipc::{AppEdge, GuiFeature, HotkeyAction};
use ui_text::{text, Key};

pub(super) fn show(ui: &mut Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let Some(s) = vm
        .status
        .as_ref()
        .filter(|_| vm.gui_has(GuiFeature::AppEdges))
    else {
        return;
    };
    let lang = vm.look.language;
    if s.backend == "platform-wayland" && s.app_edges.is_empty() {
        return;
    }
    let busy = vm.silent || vm.inflight.iter().any(|r| r.request == Request::AppEdge);
    let can_detect = s.game_guard_signals.as_ref().is_some_and(|g| g.available);
    let label = |k| text(lang, k);
    widgets::wrapped(
        ui,
        label(Key::AppCrossings),
        15.,
        fam::sans_semibold(),
        pal.ink,
    );
    widgets::hint(
        ui,
        pal,
        label(if can_detect {
            Key::AppPolicyHelp
        } else {
            Key::AppNotDetected
        }),
    );
    let id = ui.id().with("app-crossing");
    let mut name = ui
        .data_mut(|d| d.get_temp::<String>(id))
        .unwrap_or_default();
    let remove = |app: &str| {
        Action::SetAppEdge(AppEdge {
            app: app.to_owned(),
            mode: "inherit".into(),
        })
    };
    for rule in &s.app_edges {
        ui.push_id(&rule.app, |ui| {
            let Ok(mode) = Mode::parse(&rule.mode) else {
                return;
            };
            widgets::duo(ui, |ui| {
                let title = widgets::wrapped(ui, &rule.app, 13., fam::mono(), pal.ink);
                if widgets::small_button(ui, pal, label(describe(mode).0), !busy && can_detect)
                    .labelled_by(title.id)
                    .clicked()
                {
                    name.clone_from(&rule.app);
                }
                if widgets::small_button(ui, pal, label(Key::Remove), !busy)
                    .labelled_by(title.id)
                    .clicked()
                {
                    actions.push(remove(&rule.app));
                }
            });
        });
    }
    if can_detect {
        let title = widgets::text(
            ui,
            label(Key::AppIdentifier),
            13.,
            fam::sans_medium(),
            pal.ink,
        );
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut name)
                    .id_salt(id)
                    .desired_width((ui.available_width() - 156.).max(96.))
                    .char_limit(128),
            )
            .labelled_by(title.id);
            if widgets::small_button(
                ui,
                pal,
                label(Key::AppUseLast),
                !s.game_guard_last_app.is_empty(),
            )
            .on_hover_text(&s.game_guard_last_app)
            .clicked()
            {
                name.clone_from(&s.game_guard_last_app);
            }
        });
        let application = config::edge::application_key(&name);
        let current = application
            .as_ref()
            .and_then(|key| s.app_edges.iter().find(|r| &r.app == key))
            .and_then(|r| Mode::parse(&r.mode).ok());
        let draft_id = id.with("mode");
        let mut mode = ui
            .data_mut(|d| d.get_temp::<(String, Option<Mode>, Mode)>(draft_id))
            .filter(|(n, old, _)| *n == name && *old == current)
            .map_or(current.unwrap_or(Mode::Smart), |(_, _, m)| m);
        let key_missing = |m| {
            m == Mode::Shortcut
                && !s.hotkeys.iter().any(|k| {
                    k.action == HotkeyAction::ArmEdge as i32 && k.available && !k.chord.is_empty()
                })
        };
        let full = current.is_none() && s.app_edges.len() >= config::edge::MAX_APPLICATIONS;
        widgets::duo(ui, |ui| {
            egui::ComboBox::from_id_salt("app-gesture")
                .width(200.)
                .selected_text(label(describe(mode).0))
                .show_ui(ui, |ui| {
                    for m in [
                        Mode::Smart,
                        Mode::Dwell,
                        Mode::Resistance,
                        Mode::Shortcut,
                        Mode::Blocked,
                    ] {
                        ui.selectable_value(&mut mode, m, label(describe(m).0));
                    }
                });
            let enabled = !busy
                && !full
                && application.is_some()
                && current != Some(mode)
                && !key_missing(mode);
            if widgets::notice_button(ui, pal, label(Key::Apply), Kind::Solid, enabled).clicked() {
                if let Some(app) = application.as_ref() {
                    actions.push(Action::SetAppEdge(AppEdge {
                        app: app.clone(),
                        mode: mode.into(),
                    }));
                }
            }
        });
        let hint = if !name.is_empty() && application.is_none() {
            Key::AppBadName
        } else if full {
            Key::AppEdgeLimit
        } else if key_missing(mode) {
            Key::EdgeNeedsKey
        } else {
            describe(mode).1
        };
        widgets::hint(ui, pal, label(hint));
        ui.data_mut(|d| {
            d.insert_temp(draft_id, (name.clone(), current, mode));
            d.insert_temp(id, name);
        });
    }
    ui.separator();
}
