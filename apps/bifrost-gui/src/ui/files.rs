use super::{
    modal::row,
    theme::{fam, Palette},
    widgets::{self, Kind},
};
use crate::view_model::{
    files::{issue, Edit},
    Action, ViewModel,
};
use eframe::egui::{self, Ui};
use protocol::ipc::{self, FileChoice as Choice, FilePhase as Phase, FileTransfer};
use ui_text::{fill, text, Key};

pub(super) fn body(ui: &mut Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let lang = vm.look.language;
    let Some(w) = vm
        .workspace()
        .filter(|_| vm.connection.is_connected() && vm.gui_has(ipc::GuiFeature::Files))
    else {
        row(ui, pal, text(lang, Key::Files), true, |ui| {
            widgets::hint(ui, pal, text(lang, Key::FileUnavailable));
        });
        return;
    };
    let busy = vm.file_pending();
    if !w.0.files_enabled {
        row(ui, pal, text(lang, Key::FilePermission), true, |ui| {
            widgets::wrapped(ui, text(lang, Key::FilePolicy), 14., fam::sans(), pal.ink);
            if widgets::button(ui, pal, text(lang, Key::EnableFiles), Kind::Hot, !busy).clicked() {
                actions.push(Action::File(Edit::Enable(true)));
            }
        });
        return;
    }
    let draft = &vm.settings.files;
    if let Some(t) = &w.0.file_transfer {
        let terminal = matches!(
            t.phase(),
            Phase::Sent
                | Phase::Saved
                | Phase::Declined
                | Phase::Cancelled
                | Phase::Unknown
                | Phase::Failed
        );
        if !terminal || (draft.path.is_empty() && draft.peer.is_none()) {
            let name = w
                .peers()
                .find(|peer| peer.node_id == t.peer_node_id)
                .map(|p| w.peer_name(p, lang));
            transfer(
                ui,
                pal,
                vm,
                t,
                name.as_deref().unwrap_or(text(lang, Key::FilePeerUnknown)),
                actions,
            );
            return;
        }
    }
    row(ui, pal, text(lang, Key::FileRecipient), false, |ui| {
        if w.peers().next().is_none() {
            widgets::hint(ui, pal, text(lang, Key::FileUnavailable));
            return;
        }
        for p in w.peers() {
            let label = w.peer_name(p, lang);
            let kind = if draft.peer.as_deref() == Some(&p.node_id) {
                Kind::Solid
            } else {
                Kind::Plain
            };
            if widgets::button(ui, pal, &label, kind, !busy && p.online && p.files_enabled)
                .clicked()
            {
                actions.push(Action::File(Edit::Target(p.node_id.clone())));
            }
            if !p.online {
                widgets::hint(ui, pal, text(lang, Key::FileOffline));
            } else if !p.files_enabled {
                widgets::hint(ui, pal, text(lang, Key::FilePeerOff));
            }
        }
    });
    row(ui, pal, text(lang, Key::FileToSend), true, |ui| {
        let can_pick = !busy && !draft.picking;
        if let Some(name) = draft.name() {
            widgets::wrapped(ui, name, 16., fam::sans_semibold(), pal.ink);
        }
        if draft.manual {
            let mut path = draft.path.clone();
            let label = ui.label(text(lang, Key::FilePath));
            if ui
                .add(
                    egui::TextEdit::singleline(&mut path)
                        .desired_width(f32::INFINITY)
                        .char_limit(4096),
                )
                .labelled_by(label.id)
                .changed()
            {
                actions.push(Action::File(Edit::Path(path)));
            }
        }
        widgets::duo(ui, |ui| {
            if widgets::button(
                ui,
                pal,
                text(
                    lang,
                    if draft.picking {
                        Key::FilePicking
                    } else {
                        Key::ChooseFile
                    },
                ),
                Kind::Plain,
                can_pick,
            )
            .clicked()
            {
                actions.push(Action::File(Edit::Choose));
            }
            if w.0.file_clipboard
                && vm.gui_has(ipc::GuiFeature::FileClipboard)
                && widgets::button(
                    ui,
                    pal,
                    text(lang, Key::FromFileClipboard),
                    Kind::Plain,
                    can_pick,
                )
                .clicked()
            {
                actions.push(Action::File(Edit::FromClipboard));
            }
            if !draft.manual
                && widgets::button(ui, pal, text(lang, Key::FilePath), Kind::Link, can_pick)
                    .clicked()
            {
                actions.push(Action::File(Edit::Manual));
            }
        });
        if draft.path.is_empty() {
            let help = if w.0.backend == "platform-wayland" {
                Key::FilePickWayland
            } else {
                Key::FileDropHint
            };
            widgets::hint(ui, pal, text(lang, help));
        }
        if let Some(target) = w
            .peers()
            .find(|p| draft.peer.as_deref() == Some(&p.node_id) && p.online && p.files_enabled)
        {
            if draft.name().is_some() {
                widgets::wrapped(
                    ui,
                    &fill(lang, Key::FileGoingTo, &[&w.peer_name(target, lang)]),
                    14.,
                    fam::sans_medium(),
                    pal.ink,
                );
                if widgets::button(ui, pal, text(lang, Key::SendFile), Kind::Hot, can_pick)
                    .clicked()
                {
                    actions.push(Action::File(Edit::Send {
                        peer: target.node_id.clone(),
                        path: draft.path.clone(),
                    }));
                }
            } else if !draft.path.is_empty() {
                widgets::hint(ui, pal, text(lang, Key::FileNameRejected));
            }
        }
    });
}

fn transfer(
    ui: &mut Ui,
    pal: &Palette,
    vm: &ViewModel,
    t: &FileTransfer,
    peer: &str,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    let can_act = !vm.file_pending();
    let stage = t.phase();
    let title = match stage {
        Phase::Preparing => Key::FilePreparing,
        Phase::Offered => Key::FileWaiting,
        Phase::Incoming => Key::FileIncoming,
        Phase::Opening => Key::FileOpening,
        Phase::Sending => Key::FileSending,
        Phase::Receiving => Key::FileReceiving,
        Phase::Confirming => Key::FileConfirming,
        Phase::Sent => Key::FileSent,
        Phase::Saved => Key::FileSaved,
        Phase::Cancelled => Key::FileCancelled,
        Phase::Declined => Key::FileDeclined,
        Phase::Unknown => Key::FileUnknown,
        Phase::Failed | Phase::Unspecified => issue(&t.error_code),
    };
    row(
        ui,
        pal,
        text(
            lang,
            if t.incoming {
                Key::FileSender
            } else {
                Key::FileRecipient
            },
        ),
        true,
        |ui| {
            widgets::wrapped(ui, peer, 16., fam::sans_semibold(), pal.ink);
            let draggable = t.incoming
                && stage == Phase::Saved
                && can_act
                && vm
                    .status
                    .as_ref()
                    .is_some_and(|s| matches!(s.backend.as_str(), "platform-win" | "platform-x11"));
            let name = widgets::wrapped(
                ui,
                &t.name,
                16.,
                fam::mono(),
                if draggable { pal.accent_ink } else { pal.ink },
            );
            if draggable {
                let gesture = ui
                    .interact(
                        name.rect.expand2(egui::vec2(0., 3.)),
                        name.id.with("drag-saved"),
                        egui::Sense::click_and_drag(),
                    )
                    .on_hover_cursor(egui::CursorIcon::Grab);
                if gesture.drag_started_by(egui::PointerButton::Primary) {
                    actions.push(Action::File(Edit::Drag(t.handle.clone())));
                }
                if gesture.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                }
                widgets::hint(ui, pal, text(lang, Key::DragSavedFile));
            }
            widgets::wrapped(
                ui,
                text(lang, title),
                14.,
                fam::sans_medium(),
                if matches!(stage, Phase::Unknown | Phase::Failed) {
                    pal.accent_ink
                } else {
                    pal.ink
                },
            );
            if matches!(stage, Phase::Preparing | Phase::Sending | Phase::Receiving) && t.size > 0 {
                ui.add(
                    egui::ProgressBar::new((t.processed as f64 / t.size as f64) as f32)
                        .desired_height(7.)
                        .fill(pal.accent),
                );
                widgets::hint(
                    ui,
                    pal,
                    &fill(
                        lang,
                        Key::FileBytesProgress,
                        &[
                            &bytes(t.processed),
                            &bytes(t.size),
                            &(t.processed.saturating_mul(100) / t.size),
                        ],
                    ),
                );
            } else if stage != Phase::Preparing {
                widgets::hint(ui, pal, &fill(lang, Key::FileBytes, &[&bytes(t.size)]));
            }
            if t.incoming && matches!(stage, Phase::Incoming | Phase::Saved) {
                widgets::hint(ui, pal, text(lang, Key::FileInbox));
            }
            if t.incoming
                && stage == Phase::Saved
                && vm.gui_has(ipc::GuiFeature::FileClipboard)
                && vm.status.as_ref().is_some_and(|s| s.file_clipboard)
                && widgets::button(
                    ui,
                    pal,
                    text(lang, Key::CopyReceivedFile),
                    Kind::Hot,
                    can_act,
                )
                .clicked()
            {
                actions.push(Action::File(Edit::CopyReceived(t.handle.clone())));
            }
            widgets::duo(ui, |ui| {
                let mut button = |key, kind, choice| {
                    if widgets::button(ui, pal, text(lang, key), kind, can_act).clicked() {
                        actions.push(Action::File(Edit::Decide {
                            handle: t.handle.clone(),
                            choice,
                        }));
                    }
                };
                match stage {
                    Phase::Incoming => {
                        button(Key::FileDecline, Kind::Plain, Choice::Decline);
                        button(Key::FileAccept, Kind::Hot, Choice::Accept);
                    }
                    Phase::Preparing
                    | Phase::Offered
                    | Phase::Opening
                    | Phase::Sending
                    | Phase::Receiving => button(Key::Cancel, Kind::Plain, Choice::Cancel),
                    Phase::Confirming => {}
                    _ => {
                        button(Key::Done3, Kind::Plain, Choice::Dismiss);
                        if t.incoming
                            && matches!(stage, Phase::Saved | Phase::Failed)
                            && widgets::button(
                                ui,
                                pal,
                                text(lang, Key::OpenReceivedFolder),
                                Kind::Solid,
                                can_act,
                            )
                            .clicked()
                        {
                            actions.push(Action::File(Edit::OpenFolder));
                        }
                    }
                }
            });
        },
    );
}

fn bytes(n: u64) -> String {
    let mut digits = n.to_string();
    for i in (1..digits.len()).rev().skip(2).step_by(3) {
        digits.insert(i, ' ');
    }
    digits
}

pub(super) fn drop_review(target: Option<String>, dropped: &[egui::DroppedFileHandle]) -> Edit {
    match dropped {
        [file] => Edit::Review {
            target,
            file: Some(file.path().to_path_buf()),
        },
        _ => Edit::InvalidDrop,
    }
}
