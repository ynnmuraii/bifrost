//! Clipboard actions shared by settings and the keyboard panel.

use bifrost_desktop::workspace::Workspace;
use eframe::egui;
use ui_text::{fill, text, Key};

use super::{widgets, Palette};
use crate::view_model::{Action, Request, ViewModel};

pub(super) fn pause(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let Some(ws) = vm.workspace().filter(|w| w.can_pause_clipboard()) else {
        return;
    };
    let lang = vm.look.language;
    let enabled = !vm.inflight.iter().any(|entry| {
        matches!(
            entry.request,
            Request::PauseClipboard | Request::SetClipboard
        )
    });
    if let Some(note) = ws.clipboard_pause_note(lang) {
        widgets::wrapped(
            ui,
            &note,
            13.,
            super::theme::fam::sans_semibold(),
            pal.accent_ink,
        );
        if widgets::small_button(ui, pal, text(lang, Key::ResumeClipboard), enabled).clicked() {
            actions.push(Action::PauseClipboard(0));
        }
        widgets::hint(ui, pal, text(lang, Key::ClipboardPauseNote));
    } else {
        let pause = widgets::small_button(ui, pal, text(lang, Key::PauseClipboard), enabled);
        egui::Popup::menu(&pause).show(|ui| {
            for minutes in Workspace::PAUSE_CHOICES {
                if ui
                    .button(fill(lang, Key::PauseClipboardFor, &[&minutes]))
                    .clicked()
                {
                    actions.push(Action::PauseClipboard(minutes));
                    ui.close();
                }
            }
        });
    }
}
