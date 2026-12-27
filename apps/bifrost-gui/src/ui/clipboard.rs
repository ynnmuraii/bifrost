//! Clipboard actions shared by settings and the keyboard panel.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bifrost_desktop::workspace::Workspace;
use eframe::egui::{self, Align, Layout, Ui, Vec2};
use protocol::ipc::{ClipboardHistoryDirection as Direction, ClipboardHistoryEntry, GuiFeature};
use ui_text::{ago, ago_next_change_in, clipboard_size, fill, fill_named, text, Key};

use super::theme::{fam, font};
use super::{widgets, Palette};
use crate::view_model::{Action, HistoryQuery, Request, ViewModel};

/// Private to one open panel. No persistence or logging, including the text-edit undoer.
#[derive(Default)]
pub struct HistoryPanel {
    pub send_menu: Option<u64>,
    confirm_clear: bool,
    query: String,
    due: Option<f64>,
    newest: Option<u64>,
    selected: Option<u64>,
    focus_search: bool,
}

impl HistoryPanel {
    /// The small window deliberately has no configuration, pairing or remote input controls.
    pub(crate) fn panel(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        vm: &ViewModel,
        actions: &mut Vec<Action>,
    ) -> bool {
        let lang = vm.look.language;
        let mut close = !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let rect = ui.ctx().content_rect();
        ui.painter().rect(
            rect,
            0.,
            pal.bg,
            egui::Stroke::new(1., pal.line),
            egui::StrokeKind::Inside,
        );
        let mut panel = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("quick-panel")
                .max_rect(rect.shrink(16.)),
        );
        let page = &mut panel;
        page.spacing_mut().item_spacing = Vec2::new(8., 8.);
        page.horizontal(|ui| {
            widgets::text(
                ui,
                text(lang, Key::QuickClipboard),
                20.,
                fam::sans_semibold(),
                pal.ink,
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                close |=
                    widgets::small_button(ui, pal, text(lang, Key::ClosePanel), true).clicked();
            });
        });
        let Some(ws) = vm.workspace() else {
            widgets::wrapped(
                page,
                text(
                    lang,
                    if vm.connection.is_connected() {
                        Key::QuickClipboardLoading
                    } else {
                        Key::QuickClipboardOffline
                    },
                ),
                14.,
                fam::sans(),
                pal.ink,
            );
            return close;
        };
        if !matches!(vm.link_flow, crate::view_model::web_links::Flow::Idle) {
            self.send_menu = None;
            egui::ScrollArea::vertical()
                .id_salt("link-quick-review")
                .show(page, |ui| super::web_links::review(ui, pal, vm, actions));
            return close;
        }
        super::web_links::invitation(page, pal, vm, actions);
        let pending = |kind| vm.inflight.iter().any(|r| r.request == kind);
        let busy = if pending(Request::CopyClipboardHistory) {
            Some(Key::ClipboardCopyProgress)
        } else if pending(Request::SendClipboardHistory) {
            Some(Key::ClipboardSendProgress)
        } else if pending(Request::GetClipboardHistory) {
            Some(Key::QuickClipboardLoading)
        } else {
            None
        };
        if let Some(message) = busy {
            widgets::hint(page, pal, text(lang, message));
        } else if let Some(result) = &vm.outcome {
            let notice = widgets::wrapped(
                page,
                &result.text,
                13.,
                fam::sans_medium(),
                if result.is_success() {
                    pal.ink
                } else {
                    pal.accent_ink
                },
            );
            page.ctx().accesskit_node_builder(notice.id, |node| {
                node.set_live(egui::accesskit::Live::Polite)
            });
        } else if let Some(reason) = ws.clipboard_network_issue() {
            widgets::wrapped(page, text(lang, reason), 13., fam::sans(), pal.accent_ink);
        } else if !ws.0.clipboard_enabled && ws.0.clipboard_pause_minutes.is_none() {
            widgets::hint(page, pal, text(lang, Key::TheSharedClipboardIsOff));
        } else if !vm.clipboard_history.is_empty() {
            widgets::hint(page, pal, text(lang, Key::QuickClipboardUse));
        }
        let compact = page.available_height() < 305.;
        if !compact {
            pause(page, pal, vm, actions);
            self.controls(page, pal, vm, actions);
        }
        egui::ScrollArea::vertical()
            .id_salt("quick-results")
            .auto_shrink([false, true])
            .show(page, |ui| {
                if compact {
                    pause(ui, pal, vm, actions);
                    self.controls(ui, pal, vm, actions);
                }
                if let Some(next) = self.rows(ui, pal, vm, actions) {
                    ui.ctx().request_repaint_after(next);
                }
            });
        close
    }

    fn search_id() -> egui::Id {
        egui::Id::new("history-find")
    }

    pub(crate) fn focus(&mut self) {
        self.focus_search = true;
    }

    pub(crate) fn clear(&mut self, ctx: &egui::Context) {
        if self.newest.is_some() || !self.query.is_empty() {
            egui::TextEdit::store_state(ctx, Self::search_id(), Default::default());
        }
        *self = Self::default();
    }

    pub(crate) fn controls(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        vm: &ViewModel,
        actions: &mut Vec<Action>,
    ) {
        let lang = vm.look.language;
        let connected = vm.connection.is_connected() && !vm.silent;
        ui.spacing_mut().item_spacing = Vec2::new(8., 6.);
        let Some(newest) = vm.clipboard_history.first().map(|item| item.id) else {
            self.clear(ui.ctx());
            widgets::hint(ui, pal, text(lang, Key::ClipboardHistoryPrivacy));
            return;
        };
        if self.newest != Some(newest) {
            self.newest = Some(newest);
            if !self.query.is_empty() {
                self.due = Some(0.);
            }
            if self
                .send_menu
                .is_some_and(|open| !vm.clipboard_history.iter().any(|e| e.id == open))
            {
                self.send_menu = None;
            }
        }
        if self.confirm_clear {
            widgets::wrapped(
                ui,
                text(lang, Key::ConfirmClearHistory),
                13.,
                fam::sans(),
                pal.ink,
            );
            ui.horizontal_wrapped(|ui| {
                if widgets::small_button(ui, pal, text(lang, Key::Cancel), true).clicked() {
                    self.confirm_clear = false;
                }
                if widgets::small_button(ui, pal, text(lang, Key::ClearHistory), connected)
                    .clicked()
                {
                    actions.push(Action::ClearClipboardHistory);
                    self.confirm_clear = false;
                }
            });
        } else {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::small_button(ui, pal, text(lang, Key::ClearHistory), connected)
                        .clicked()
                    {
                        self.confirm_clear = true;
                    }
                    if vm.gui_has(GuiFeature::HistorySearch) {
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            self.search(ui, pal, vm, actions)
                        });
                    }
                });
            });
        }
        widgets::hint(ui, pal, text(lang, Key::ClipboardHistoryPrivacy));
    }

    fn search(&mut self, ui: &mut Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
        let label = text(vm.look.language, Key::FindClipboard);
        let id = Self::search_id();
        let pending = vm
            .inflight
            .iter()
            .any(|e| e.request == Request::SearchHistory);
        if !self.query.is_empty()
            && widgets::small_button(
                ui,
                pal,
                text(vm.look.language, Key::FindClipboardReset),
                true,
            )
            .clicked()
        {
            self.clear(ui.ctx());
            self.focus_search = true;
        }
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .id(id)
                .hint_text(label)
                .char_limit(protocol::limits::MAX_CLIPBOARD_SEARCH_CHARS)
                .desired_width(ui.available_width()),
        );
        ui.ctx()
            .accesskit_node_builder(id, |node| node.set_label(label));
        if std::mem::take(&mut self.focus_search)
            || ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
        {
            response.request_focus();
        }
        widgets::focus_ring(ui, pal, &response);
        let now = ui.input(|i| i.time);
        if response.changed() {
            self.send_menu = None;
            self.selected = None;
            self.due = (!self.query.is_empty()).then_some(now + 0.12);
        }
        if let Some(due) = self.due {
            if now < due {
                ui.ctx()
                    .request_repaint_after(Duration::from_secs_f64(due - now));
            } else if !pending {
                self.due = None;
                actions.push(Action::SearchHistory(HistoryQuery(self.query.clone())));
            }
            return;
        }
        if pending || (!self.query.is_empty() && vm.history_matches.is_none()) {
            return;
        }
        let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if !response.has_focus() && !enter {
            return;
        }
        ui.memory_mut(|mem| {
            mem.set_focus_lock_filter(
                id,
                egui::EventFilter {
                    vertical_arrows: true,
                    ..Default::default()
                },
            )
        });
        let delta = ui.input_mut(|i| {
            i32::from(i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown))
                - i32::from(i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp))
        });
        let entries = || {
            vm.clipboard_history
                .iter()
                .filter(|e| self.visible(vm, e.id))
        };
        let current = entries()
            .position(|row| Some(row.id) == self.selected)
            .unwrap_or_default();
        let wanted = current.saturating_add_signed(delta as isize);
        self.selected = entries()
            .nth(wanted)
            .or_else(|| entries().next_back())
            .map(|e| e.id);
        if enter {
            if let Some(id) = self.selected {
                actions.push(Action::CopyClipboardHistory(id));
            }
            response.request_focus();
        }
    }

    fn visible(&self, vm: &ViewModel, id: u64) -> bool {
        self.query.is_empty()
            || vm
                .history_matches
                .as_ref()
                .is_some_and(|ids| ids.contains(&id))
    }

    pub(crate) fn rows(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        vm: &ViewModel,
        actions: &mut Vec<Action>,
    ) -> Option<Duration> {
        let lang = vm.look.language;
        let waiting = self.due.is_some()
            || vm
                .inflight
                .iter()
                .any(|r| r.request == Request::SearchHistory)
            || actions
                .iter()
                .any(|a| matches!(a, Action::SearchHistory(_)));
        if vm.clipboard_history.is_empty() {
            widgets::wrapped(
                ui,
                text(lang, Key::TheHistoryIsEmptyForNow),
                13.,
                fam::sans(),
                pal.ink,
            );
            return None;
        }
        if !self.query.is_empty() && waiting {
            widgets::hint(ui, pal, text(lang, Key::ClipboardSearching));
            return None;
        }
        if !self.query.is_empty() && vm.history_matches.is_none() {
            widgets::hint(ui, pal, text(lang, Key::ClipboardSearchFailed));
            if widgets::small_button(ui, pal, text(lang, Key::Refresh), true).clicked() {
                self.due = Some(0.);
            }
            return None;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut next = None;
        let can_send = vm.clipboard_targets().next().is_some();
        let focus = ui.memory(|m| m.has_focus(Self::search_id()));
        for entry in &vm.clipboard_history {
            if !self.visible(vm, entry.id) {
                continue;
            }
            let age = now.saturating_sub(entry.time_unix_ms / 1000);
            let wait = Duration::from_secs(ago_next_change_in(age));
            next = Some(next.map_or(wait, |time: Duration| time.min(wait)));
            let selected = focus && Some(entry.id) == self.selected;
            let row = ui.push_id(entry.id, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8., 2.);
                ui.separator();
                let direction = match entry.direction() {
                    Direction::Sent => Key::Sent,
                    Direction::Copied => Key::Copied,
                    Direction::Received => Key::Received,
                    _ => Key::Transfer,
                };
                let meta = fill_named(
                    lang,
                    Key::HistoryEntryMetadata,
                    &[
                        ("direction", &text(lang, direction)),
                        ("peer_name", &entry.peer_name),
                        ("age", &ago(lang, age)),
                        ("size", &clipboard_size(lang, entry.size_bytes)),
                    ],
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(meta)
                            .font(font(11., fam::sans()))
                            .color(pal.ink2),
                    )
                    .truncate(),
                );
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let connected = vm.connection.is_connected() && !vm.silent;
                        if widgets::small_button(ui, pal, text(lang, Key::Copy), connected)
                            .clicked()
                        {
                            self.send_menu = None;
                            actions.push(Action::CopyClipboardHistory(entry.id));
                        }
                        if widgets::small_button(
                            ui,
                            pal,
                            text(lang, Key::SendClipboardTo),
                            connected && can_send,
                        )
                        .clicked()
                        {
                            self.send_menu = (self.send_menu != Some(entry.id)).then_some(entry.id);
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let preview = entry
                                .preview
                                .replace(['\r', '\n', '\u{0085}', '\u{2028}', '\u{2029}'], " ");
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(preview)
                                        .font(font(13., fam::sans()))
                                        .color(if selected { pal.accent_ink } else { pal.ink }),
                                )
                                .truncate(),
                            );
                        });
                    })
                });
                if self.send_menu == Some(entry.id) {
                    self.targets(ui, pal, vm, entry, actions);
                }
            });
            if selected
                && ui.input(|i| {
                    i.key_pressed(egui::Key::ArrowDown) || i.key_pressed(egui::Key::ArrowUp)
                })
            {
                row.response.scroll_to_me(None);
            }
        }
        if next.is_none() {
            widgets::hint(ui, pal, text(lang, Key::ClipboardNothingFound));
        }
        next
    }

    fn targets(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        vm: &ViewModel,
        entry: &ClipboardHistoryEntry,
        actions: &mut Vec<Action>,
    ) {
        let Some(ws) = vm
            .workspace()
            .filter(|_| vm.clipboard_targets().next().is_some())
        else {
            self.send_menu = None;
            return;
        };
        let lang = vm.look.language;
        ui.horizontal_wrapped(|ui| {
            widgets::hint(ui, pal, text(lang, Key::SendClipboardTo));
            for member in vm.clipboard_targets() {
                if widgets::small_button(ui, pal, &ws.peer_name(member, lang), true).clicked() {
                    actions.push(Action::SendClipboardHistory {
                        id: entry.id,
                        peer_node_id: member.node_id.clone(),
                    });
                    self.send_menu = None;
                }
            }
            if widgets::small_button(ui, pal, text(lang, Key::Cancel), true).clicked() {
                self.send_menu = None;
            }
        });
        super::web_links::targets(ui, pal, vm, entry, actions);
    }
}

pub(crate) fn pause(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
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
