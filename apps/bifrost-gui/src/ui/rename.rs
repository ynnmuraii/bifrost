//! One local edit, shown either in the add-computer view or in the selected screen's details.

use eframe::egui::{
    self,
    text::{CCursor, CCursorRange},
    Ui,
};
use ui_text::{text, Key};

use super::{
    theme::{fam, font},
    widgets, Palette,
};
use crate::view_model::{Action, Request, ViewModel};

pub(super) fn show(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    name: &str,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    if !vm.gui_has(protocol::ipc::GuiFeature::Rename) {
        widgets::wrapped(ui, name, 17.0, fam::sans_semibold(), pal.ink);
        return;
    }
    let enabled = !vm.silent;
    let Some(draft) = vm.settings.rename_draft.as_ref() else {
        let title = ui
            .add(
                egui::Label::new(
                    egui::RichText::new(name)
                        .font(font(17.0, fam::sans_semibold()))
                        .color(pal.ink),
                )
                .wrap()
                .sense(egui::Sense::click()),
            )
            .on_hover_text(text(lang, Key::RenameComputerHint));
        let edit = widgets::small_button(ui, pal, text(lang, Key::RenameComputer), enabled);
        if enabled && (title.double_clicked() || edit.clicked()) {
            actions.push(Action::EditName(Some(name.to_owned())));
        }
        return;
    };
    if vm
        .inflight
        .iter()
        .any(|entry| entry.request == Request::RenameComputer)
    {
        widgets::wrapped(ui, draft, 15.0, fam::sans_semibold(), pal.ink);
        widgets::hint(ui, pal, text(lang, Key::Applying));
        return;
    }
    let mut value = draft.clone();
    let id = egui::Id::new("rename-this-computer");
    let first = ui.ctx().read_response(id).is_none();
    let label = ui.label(text(lang, Key::ComputerName));
    let mut field = egui::TextEdit::singleline(&mut value)
        .id(id)
        .desired_width(ui.available_width())
        .char_limit(128)
        .show(ui);
    let response = field.response.response.labelled_by(label.id);
    if first {
        response.request_focus();
        field.state.cursor.set_char_range(Some(CCursorRange::two(
            CCursor::new(0),
            CCursor::new(value.chars().count()),
        )));
        field.state.store(ui.ctx(), id);
    }
    let candidate = value.trim();
    let valid = protocol::valid_display_name(candidate);
    if !valid {
        widgets::wrapped(
            ui,
            text(lang, Key::InvalidComputerName),
            13.0,
            fam::sans(),
            pal.accent_ink,
        );
    }
    let (save, cancel) = ui
        .horizontal_wrapped(|ui| {
            let confirm =
                widgets::small_button(ui, pal, text(lang, Key::Apply), enabled && valid).clicked();
            let cancel = widgets::small_button(ui, pal, text(lang, Key::Cancel), true).clicked();
            (confirm, cancel)
        })
        .inner;
    if cancel || ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        actions.push(Action::EditName(None));
    } else if (save
        || (response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))))
        && enabled
        && valid
    {
        if candidate == name {
            actions.push(Action::EditName(None));
        } else {
            actions.push(Action::RenameComputer(candidate.to_owned()));
        }
    } else if response.changed() {
        actions.push(Action::EditName(Some(value)));
    }
}
