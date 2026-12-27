//! Edge behavior belongs to a pair of displays, not to an OS or a global switch.
use config::{
    edge::{Mode, Policy},
    Edge,
};
use eframe::egui::{self, Ui};
use protocol::ipc;
use ui_text::{text, Key};

use crate::{
    ui::{theme::fam, widgets, Palette},
    view_model::{layout::MapLink, Action, Modal, Request, ViewModel},
};

fn describe(mode: Mode) -> (Key, Key) {
    match mode {
        Mode::Free => (Key::EdgeFree, Key::EdgeFreeHint),
        Mode::Smart => (Key::EdgeSmart, Key::EdgeSmartHint),
        Mode::Resistance => (Key::EdgeResistance, Key::EdgeResistanceHint),
        Mode::Dwell => (Key::EdgeDwell, Key::EdgeDwellHint),
        Mode::Shortcut => (Key::EdgeShortcut, Key::EdgeShortcutHint),
        Mode::Blocked => (Key::EdgeBlocked, Key::EdgeBlockedHint),
    }
}

fn bar(side: Option<Edge>) -> Key {
    match side {
        None => Key::EdgeNoStrip,
        Some(Edge::Left) => Key::Left,
        Some(Edge::Right) => Key::Right,
        Some(Edge::Top) => Key::Top,
        Some(Edge::Bottom) => Key::Bottom,
    }
}

pub(super) fn show(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    link: &MapLink,
    actions: &mut Vec<Action>,
) {
    if !vm.gui_has(ipc::GuiFeature::EdgeRules) {
        return;
    }
    let Some(applied) = vm.editor.links.iter().find(|l| l.id == link.id) else {
        return;
    };
    let Ok(value) = applied.policy.as_ref().map(Policy::try_from).transpose() else {
        return;
    };
    let saved = value.unwrap_or_default();
    let lang = vm.look.language;
    let id = ui.id().with((
        "edge-policy",
        &link.bridge_id,
        vm.editor.revision,
        &vm.editor.author,
    ));
    let mut draft = ui
        .data_mut(|data| data.get_temp::<(Policy, Policy)>(id))
        .filter(|(base, _)| *base == saved)
        .map_or(saved, |(_, edit)| edit);
    let original = draft;
    let pending = vm
        .inflight
        .iter()
        .any(|entry| entry.request == Request::EdgeRule);
    ui.separator();
    ui.add_enabled_ui(!pending && !vm.silent, |ui| {
        ui.spacing_mut().item_spacing.y = 6.;
        widgets::wrapped(
            ui,
            text(lang, Key::EdgeBehavior),
            14.,
            fam::sans_semibold(),
            pal.ink,
        );
        let before = draft.mode;
        let choice = egui::ComboBox::from_id_salt("crossing-mode")
            .width(ui.available_width())
            .selected_text(text(lang, describe(before).0))
            .show_ui(ui, |ui| {
                for mode in [
                    Mode::Free,
                    Mode::Smart,
                    Mode::Resistance,
                    Mode::Dwell,
                    Mode::Shortcut,
                    Mode::Blocked,
                ] {
                    ui.selectable_value(&mut draft.mode, mode, text(lang, describe(mode).0));
                }
            });
        choice.response.on_hover_text(text(lang, Key::EdgeBehavior));
        if before != draft.mode {
            draft.delay_ms = if draft.mode == Mode::Dwell {
                saved.delay_ms.max(250)
            } else {
                0
            };
            draft.pressure = if draft.mode == Mode::Resistance {
                saved.pressure.max(12)
            } else {
                0
            };
        }
        widgets::hint(ui, pal, text(lang, describe(draft.mode).1));
        let mut valid = true;
        match draft.mode {
            Mode::Dwell => {
                ui.scope(|ui| {
                    widgets::style_slider(ui, pal, pal.line);
                    ui.spacing_mut().slider_width = (ui.available_width() - 86.).max(60.);
                    ui.add(
                        egui::Slider::new(&mut draft.delay_ms, Policy::DELAY)
                            .logarithmic(true)
                            .suffix(text(lang, Key::EdgeMilliseconds)),
                    );
                });
            }
            Mode::Resistance => {
                ui.scope(|ui| {
                    widgets::style_slider(ui, pal, pal.line);
                    ui.spacing_mut().slider_width = ui.available_width();
                    ui.add(
                        egui::Slider::new(&mut draft.pressure, Policy::PRESSURE).show_value(false),
                    );
                    ui.horizontal(|ui| {
                        widgets::hint(ui, pal, text(lang, Key::EdgeLighter));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            widgets::hint(ui, pal, text(lang, Key::EdgeFirmer));
                        });
                    });
                });
            }
            Mode::Shortcut => {
                let binding = vm.status.as_ref().and_then(|s| {
                    s.hotkeys.iter().find(|b| {
                        b.action == ipc::HotkeyAction::ArmEdge as i32
                            && b.available
                            && !b.chord.is_empty()
                    })
                });
                if let Some(b) = binding {
                    widgets::text(ui, &b.chord, 14., fam::mono(), pal.ink);
                } else {
                    valid = false;
                    widgets::wrapped(
                        ui,
                        text(lang, Key::EdgeNeedsKey),
                        13.,
                        fam::sans(),
                        pal.accent_ink,
                    );
                    if widgets::small_button(ui, pal, text(lang, Key::Keys), true).clicked() {
                        actions.push(Action::ToggleModal(Modal::Keys));
                    }
                }
            }
            _ => {}
        }
        if draft.mode != Mode::Blocked {
            ui.checkbox(&mut draft.corners, text(lang, Key::EdgeCorners));
            ui.checkbox(&mut draft.window_controls, text(lang, Key::EdgeControls));
            widgets::hint(ui, pal, text(lang, Key::EdgeTaskbar));
            egui::ComboBox::from_id_salt("taskbar-side")
                .width(ui.available_width())
                .selected_text(text(lang, bar(draft.taskbar)))
                .show_ui(ui, |ui| {
                    for side in [
                        None,
                        Some(Edge::Bottom),
                        Some(Edge::Left),
                        Some(Edge::Top),
                        Some(Edge::Right),
                    ] {
                        ui.selectable_value(&mut draft.taskbar, side, text(lang, bar(side)));
                    }
                });
            if draft.taskbar.is_some() {
                widgets::hint(ui, pal, text(lang, Key::EdgeTaskbarHint));
            }
        }
        if vm
            .status
            .as_ref()
            .is_some_and(|s| s.backend == "platform-wayland")
        {
            widgets::hint(ui, pal, text(lang, Key::EdgePortal));
        }
        ui.horizontal_wrapped(|ui| {
            if widgets::small_button(ui, pal, text(lang, Key::Apply), draft != saved && valid)
                .clicked()
            {
                actions.push(Action::SetEdgeRule(ipc::SetEdgeRule {
                    link_id: link.id.clone(),
                    revision: vm.editor.revision,
                    author: crate::view_model::node_id_bytes(&vm.editor.author),
                    policy: Some(draft.into()),
                }));
            }
            if draft != saved
                && widgets::small_button(ui, pal, text(lang, Key::Cancel), true).clicked()
            {
                draft = saved;
            }
        });
    });
    if draft != original {
        ui.data_mut(|data| data.insert_temp(id, (saved, draft)));
    }
    ui.separator();
}
