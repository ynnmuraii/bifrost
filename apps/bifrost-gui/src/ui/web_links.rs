use super::{
    theme::{fam, Palette},
    widgets::{self, Kind},
};
use crate::view_model::{
    web_links::{Edit, Flow},
    Action, ViewModel,
};
use eframe::egui::Ui;
use protocol::ipc::{ClipboardHistoryEntry, GuiFeature};
use ui_text::{fill, text, Key};

fn peer(vm: &ViewModel, id: &str) -> String {
    let Some(w) = vm.workspace() else {
        return String::new();
    };
    w.peers()
        .find(|p| p.node_id == id)
        .map(|p| w.peer_name(p, vm.look.language).into_owned())
        .unwrap_or_default()
}

/// The history preview is only a hint for drawing the action, never a URL
/// to pass to the OS. Fetch and check the whole entry before confirmation.
pub(super) fn targets(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    row: &ClipboardHistoryEntry,
    actions: &mut Vec<Action>,
) {
    if !vm.gui_has(GuiFeature::LinkReview)
        || row.size_bytes > protocol::MAX_WEB_LINK_BYTES as u64
        || !row
            .preview
            .split_once("://")
            .is_some_and(|(s, _)| s.eq_ignore_ascii_case("https") || s.eq_ignore_ascii_case("http"))
    {
        return;
    }
    let Some(w) = vm.workspace() else {
        return;
    };
    let mut peers = w.clipboard_targets().filter(|p| p.link_review).peekable();
    if peers.peek().is_none() {
        return;
    }
    let lang = vm.look.language;
    widgets::duo(ui, |ui| {
        widgets::hint(ui, pal, text(lang, Key::LinkOpenOn));
        for p in peers {
            let name = w.peer_name(p, lang);
            let response = widgets::notice_button(ui, pal, &name, Kind::Plain, !vm.silent);
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.set_label(fill(lang, Key::LinkTargetName, &[&name]))
            });
            if response.clicked() {
                actions.push(Action::WebLink(Edit::Inspect {
                    entry: row.id,
                    peer: p.node_id.clone(),
                }));
            }
        }
    });
}

pub(super) fn invitation(ui: &mut Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let Some(target) = vm.incoming_link() else {
        return;
    };
    let lang = vm.look.language;
    let local = vm.status.as_ref().is_some_and(|s| s.focus == "LOCAL") && !vm.silent;
    widgets::wrapped(
        ui,
        &fill(lang, Key::LinkInvitation, &[&peer(vm, &target.peer)]),
        14.,
        fam::sans_semibold(),
        pal.ink,
    );
    if !local {
        widgets::hint(ui, pal, text(lang, Key::LinkNeedsLocal));
    }
    widgets::duo(ui, |ui| {
        if widgets::notice_button(ui, pal, text(lang, Key::LinkReview), Kind::Solid, local)
            .clicked()
        {
            actions.push(Action::WebLink(Edit::ReviewReceived));
        }
        if widgets::small_button(ui, pal, text(lang, Key::FileDecline), local).clicked() {
            actions.push(Action::WebLink(Edit::Decline));
        }
    });
}

pub(super) fn review(ui: &mut Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let lang = vm.look.language;
    ui.spacing_mut().item_spacing.y = 9.;
    let Flow::Preview(choice, link) = &vm.link_flow else {
        let pending = match vm.link_flow {
            Flow::Sending(_) => Key::ClipboardSendProgress,
            Flow::Opening(_) => Key::LinkOpening,
            _ => Key::LinkChecking,
        };
        widgets::hint(ui, pal, text(lang, pending));
        return;
    };
    let lead = if choice.incoming {
        Key::LinkInvitation
    } else {
        Key::LinkSendTo
    };
    widgets::wrapped(
        ui,
        &fill(lang, lead, &[&peer(vm, &choice.peer)]),
        15.,
        fam::sans_semibold(),
        pal.ink,
    );
    widgets::wrapped(ui, link.origin(), 17., fam::sans_semibold(), pal.accent_ink);
    widgets::wrapped(ui, link.address(), 13., fam::mono(), pal.ink);
    let local = vm.status.as_ref().is_some_and(|s| s.focus == "LOCAL");
    let help = if !choice.incoming {
        Key::LinkCopyHint
    } else if local {
        Key::LinkTrustHint
    } else {
        Key::LinkNeedsLocal
    };
    widgets::hint(ui, pal, text(lang, help));
    widgets::duo(ui, |ui| {
        if widgets::button(ui, pal, text(lang, Key::Cancel), Kind::Plain, true).clicked() {
            actions.push(Action::WebLink(Edit::Cancel));
        }
        let label = if choice.incoming {
            Key::LinkOpenHere
        } else {
            Key::LinkAsk
        };
        if widgets::button(
            ui,
            pal,
            text(lang, label),
            Kind::Hot,
            !vm.silent && (!choice.incoming || local),
        )
        .clicked()
        {
            actions.push(Action::WebLink(Edit::Confirm));
        }
    });
}
