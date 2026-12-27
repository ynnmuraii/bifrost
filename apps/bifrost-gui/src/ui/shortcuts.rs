//! Explicit per-destination choices. A status push, never a click, selects
//! the active mapping. The menu describes key positions, not typed text.
use super::{
    modal::row,
    theme::{fam, Palette},
    widgets::{self, Kind},
};
use crate::view_model::{Action, Request, ViewModel};
use config::shortcuts::{Direction, Rules};
use eframe::egui::Ui;
use protocol::ipc::GuiFeature;
use ui_text::{text, Key};

pub(super) fn show(ui: &mut Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let Some(w) = vm
        .workspace()
        .filter(|w| vm.gui_has(GuiFeature::EditingShortcuts) && w.peers().next().is_some())
    else {
        return;
    };
    let lang = vm.look.language;
    let current = vm.settings.editing_peer.as_deref();
    let busy = vm.silent
        || vm
            .inflight
            .iter()
            .any(|r| r.request == Request::EditingShortcuts);
    row(ui, pal, text(lang, Key::EditingShortcuts), false, |ui| {
        widgets::duo(ui, |ui| {
            for member in w.peers() {
                let selected = current == Some(&member.node_id);
                let name = w.peer_name(member, lang);
                if widgets::notice_button(
                    ui,
                    pal,
                    &name,
                    if selected { Kind::Solid } else { Kind::Plain },
                    !busy,
                )
                .clicked()
                {
                    actions.push(Action::ChooseEditingPeer(
                        (!selected).then(|| member.node_id.clone()),
                    ));
                }
            }
        });
        let Some(peer) = w.peers().find(|p| current == Some(&p.node_id)) else {
            widgets::hint(ui, pal, text(lang, Key::EditingChoose));
            return;
        };
        let Ok(rules) = Rules::try_from(peer.editing_shortcuts.unwrap_or_default()) else {
            widgets::hint(ui, pal, text(lang, Key::EditingUnsupported));
            return;
        };
        widgets::hint(ui, pal, text(lang, Key::EditingHelp));
        if peer.editing_conflict {
            widgets::wrapped(
                ui,
                text(lang, Key::EditingConflict),
                13.,
                fam::sans_medium(),
                pal.accent_ink,
            );
        }
        ui.add_enabled_ui(!busy, |ui| {
            ui.spacing_mut().item_spacing.y = 6.;
            let mut next = rules;
            for (label, dir, add, remove) in [
                (
                    Key::Copy,
                    &mut next.copy,
                    "Ctrl+C → Ctrl+Shift+C",
                    "Ctrl+Shift+C → Ctrl+C",
                ),
                (
                    Key::EditingPaste,
                    &mut next.paste,
                    "Ctrl+V → Ctrl+Shift+V",
                    "Ctrl+Shift+V → Ctrl+V",
                ),
                (
                    Key::EditingRedo,
                    &mut next.redo,
                    "Ctrl+Y → Ctrl+Shift+Z",
                    "Ctrl+Shift+Z → Ctrl+Y",
                ),
            ] {
                let choices = [Direction::Off, Direction::AddShift, Direction::RemoveShift];
                let index = choices.iter().position(|v| v == dir).unwrap_or_default();
                widgets::text(ui, text(lang, label), 13., fam::sans_medium(), pal.ink);
                if let Some(i) =
                    widgets::seg(ui, pal, &[text(lang, Key::EditingKeep), add, remove], index)
                {
                    *dir = choices[i];
                }
            }
            if rules != Rules::default()
                && widgets::small_button(ui, pal, text(lang, Key::Reset), true).clicked()
            {
                next = Rules::default();
            }
            if next != rules {
                actions.push(Action::SetEditingShortcuts {
                    peer: peer.node_id.clone(),
                    rules: next,
                });
            }
        });
    });
}
