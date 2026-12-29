//! The rail's windows, in the mockup's «terminal load» frame.
//!
//! The opening is the only animation here: the dialog is revealed top-down in eight steps over
//! 0.32 s (the mockup's `steps(8)` clip-path), and the next frame is requested only until that
//! is done.
//!
//! Modal bodies scroll independently of their fixed header and footer. Every final row
//! keeps 16 px below its contents. Keys edits service-owned bindings through IPC only,
//! while preserving the autonomous emergency-release warning.

use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, Layout, Pos2, Rect, Sense, Stroke, StrokeKind, UiBuilder, Vec2,
};

use super::theme::{fam, font, Palette};
use super::widgets::{self, Icon, Kind};
use super::{act, UiState};
use crate::view_model::{Action, Modal, ViewModel};
use ui_text::{fill, text, Key, Lang};

/// The reveal time of a dialog, seconds.
const OPEN_FOR: f32 = 0.32;
/// The label column of a row.
const LABEL_W: f32 = 172.0;
/// The header's height.
const HEAD_H: f32 = 84.0;

/// Keep the incumbent dialog painting, while egui owns modal input and keyboard scope.
pub fn draw(
    ui: &mut egui::Ui,
    pal: &Palette,
    vm: &ViewModel,
    st: &mut UiState,
    full: Rect,
    t: f32,
    actions: &mut Vec<Action>,
) -> Option<Duration> {
    let open = vm.appearance_open || vm.modal.is_some();
    if vm.modal != Some(Modal::Diag) || vm.appearance_open {
        super::timing::clear(&mut st.timing, ui.ctx());
    }
    if !open {
        st.modal_focus_pending = false;
        if st.modal_open.is_some() {
            if let Some(id) = st.modal_return_focus.take() {
                ui.memory_mut(|memory| memory.request_focus(id));
                // The root widgets were still blocked by the previous pass's modal layer.
                ui.ctx().request_repaint();
            }
        }
        return draw_contents(ui, pal, vm, st, full, t, actions);
    }
    if st.modal_open.is_none() {
        st.modal_return_focus = ui.memory(|memory| memory.focused());
        st.modal_focus_pending = true;
    }
    let area = egui::Area::new(egui::Id::new("bifrost-modal"))
        .order(egui::Order::Foreground)
        .movable(false)
        .fixed_pos(full.min);
    ui.memory_mut(|memory| memory.set_modal_layer(area.layer()));
    area.show(ui.ctx(), |ui| {
        ui.set_min_size(full.size());
        // A new Area first lays out disabled sizing widgets, which surrender requested focus.
        if st.modal_focus_pending && ui.is_enabled() {
            ui.memory_mut(|memory| memory.request_focus(egui::Id::new("modal-x")));
            st.modal_focus_pending = false;
        }
        draw_contents(ui, pal, vm, st, full, t, actions)
    })
    .inner
}

/// Draws the open modal, if there is one, over everything.
///
/// Returns when the next frame is due for the relative times the open dialog shows (`None` when
/// none of them changes on a clock), which the caller folds into its own repaint schedule.
fn draw_contents(
    ui: &mut egui::Ui,
    pal: &Palette,
    vm: &ViewModel,
    st: &mut UiState,
    full: Rect,
    t: f32,
    actions: &mut Vec<Action>,
) -> Option<Duration> {
    let lang = vm.look.language;
    let Some(modal) = (if vm.appearance_open {
        Some(Modal::Appearance)
    } else {
        vm.modal
    }) else {
        if st
            .modal_open
            .take()
            .is_some_and(|(section, _)| section == Modal::Clip)
        {
            st.history.clear(ui.ctx());
        }
        ui.ctx().data_mut(|d| {
            d.remove::<crate::view_model::hotkeys::Editor>(egui::Id::new("hotkey-editor"));
        });
        return None;
    };
    let started = match st.modal_open {
        Some((open, at)) if open == modal => at,
        _ => {
            if modal != Modal::Clip {
                st.history.clear(ui.ctx());
            }
            st.modal_open = Some((modal, t));
            t
        }
    };
    let progress = if vm.reduces_motion() {
        1.0
    } else {
        ((t - started) / OPEN_FOR).clamp(0.0, 1.0)
    };
    if progress < 1.0 {
        ui.ctx().request_repaint();
    }
    let stepped = (progress * 8.0).floor() / 8.0;

    // The scrim: a click outside the dialog closes it, and so does Escape.
    let painter = ui.painter().clone();
    painter.rect_filled(full, 0.0, pal.scrim);
    let scrim = ui.interact(full, egui::Id::new("scrim"), Sense::CLICK);
    let capture_id = egui::Id::new("hotkey-editor");
    let capturing = ui.ctx().data(|d| {
        d.get_temp::<crate::view_model::hotkeys::Editor>(capture_id)
            .is_some_and(|editor| editor.capturing.is_some())
    });
    let popup_open = egui::Popup::is_any_open(ui.ctx());
    let escape = !capturing
        && !popup_open
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));

    let width = (full.width() - 48.0).min(680.0);
    let clipboard_feedback = vm
        .outcome
        .as_ref()
        .filter(|_| {
            matches!(
                modal,
                Modal::Clip | Modal::Files | Modal::Profiles | Modal::Keys
            ) || (modal == Modal::Settings && vm.settings.game_guard_apps_open)
        })
        .map(|outcome| {
            (
                painter.layout(
                    outcome.text.clone(),
                    font(13.0, fam::sans_medium()),
                    pal.ink,
                    (width - 56.0).max(40.0),
                ),
                match outcome.kind {
                    crate::view_model::OutcomeKind::Success => pal.ok,
                    crate::view_model::OutcomeKind::Failure => pal.accent,
                    crate::view_model::OutcomeKind::Info => pal.line,
                },
            )
        });
    let feedback_h = clipboard_feedback
        .as_ref()
        .map_or(0.0, |(galley, _)| galley.size().y + 24.0);
    let header_h = HEAD_H + feedback_h;
    let max_h = full.height() - 48.0;
    let height_id = egui::Id::new(("modal-height", modal));
    let known: Option<f32> = ui.ctx().data(|d| d.get_temp(height_id));
    let height = known.unwrap_or(420.0).min(max_h);
    let rect = Rect::from_center_size(full.center(), Vec2::new(width, height));
    // Disabled controls and whitespace can pass a click through to the scrim.
    let outside = scrim.clicked()
        && scrim
            .interact_pointer_pos()
            .is_some_and(|point| !rect.contains(point));
    if outside || escape {
        ui.ctx()
            .data_mut(|d| d.remove::<crate::view_model::hotkeys::Editor>(capture_id));
        actions.push(Action::CloseModal);
    }
    let reveal = Rect::from_min_max(
        rect.min - Vec2::splat(40.0),
        Pos2::new(
            rect.max.x + 40.0,
            rect.min.y + height * stepped + if stepped >= 1.0 { 80.0 } else { 0.0 },
        ),
    );
    let clipped = painter.with_clip_rect(reveal.intersect(full));
    clipped.add(
        egui::epaint::Shadow {
            offset: [0, 30],
            blur: 80,
            spread: 0,
            color: pal.shadow_dialog,
        }
        .as_shape(rect, pal.rad()),
    );
    clipped.rect(
        rect,
        pal.rad(),
        pal.bg,
        Stroke::new(1.0, pal.line),
        StrokeKind::Inside,
    );

    let mut dialog = ui.new_child(
        UiBuilder::new()
            .id_salt(("modal", modal as u8))
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min)),
    );
    let dialog = &mut dialog;
    dialog.ctx().accesskit_node_builder(dialog.id(), |node| {
        node.set_role(egui::accesskit::Role::Dialog);
        node.set_label(modal.title(lang));
        node.set_modal();
    });
    dialog.set_clip_rect(reveal.intersect(full));
    dialog.spacing_mut().item_spacing = Vec2::ZERO;

    header(dialog, pal, vm, modal, rect, actions);
    if let Some((galley, edge)) = clipboard_feedback {
        let top = rect.top() + HEAD_H;
        let painter = dialog.painter();
        painter.circle_filled(
            Pos2::new(rect.left() + 24.0, top + feedback_h / 2.0),
            3.0,
            edge,
        );
        painter.galley(Pos2::new(rect.left() + 36.0, top + 12.0), galley, pal.ink);
        painter.hline(rect.x_range(), top + feedback_h - 0.5, pal.hairline());
    }
    /// The height of a dialog's footer.
    const FOOT_H: f32 = 72.0;
    // Only the dialogs with an action of their own have a footer; one that held nothing but
    // «Закрыть» is gone, because the × in the header, Escape and a click outside the dialog
    // are all ways out of any of them.
    let foot_h = if has_footer(modal) { FOOT_H } else { 0.0 };
    let body_h = (height - header_h - foot_h).max(0.0);
    let body_rect = Rect::from_min_max(
        Pos2::new(rect.left(), rect.top() + header_h),
        Pos2::new(rect.right(), rect.bottom() - foot_h),
    );
    let mut body = dialog.new_child(
        UiBuilder::new()
            .id_salt(("modal-body", modal as u8))
            .max_rect(body_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    body.set_clip_rect(body_rect.intersect(reveal).intersect(full));
    let mut relabel: Option<Duration> = None;
    let used = egui::ScrollArea::vertical()
        .id_salt(("modal-scroll", modal as u8))
        .max_height(body_h)
        .auto_shrink([false, true])
        .show(&mut body, |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            match modal {
                Modal::Pairs => pairs_body(ui, pal, vm, actions),
                Modal::Keys => keys_body(ui, pal, vm, actions),
                Modal::Clip => clip_body(ui, pal, vm, st, &mut relabel, actions),
                Modal::Files => super::files::body(ui, pal, vm, actions),
                Modal::Profiles => super::profiles::body(ui, pal, vm, actions),
                Modal::Diag => super::diagnostics::body(ui, pal, vm, &mut st.timing, actions),
                Modal::Settings => settings_body(ui, pal, vm, actions),
                Modal::Appearance => super::appearance::body(ui, pal, vm, actions),
                Modal::Audio => super::audio_settings::body(ui, pal, vm, actions),
            }
            // Native checkboxes and other controls do not request keyboard focus reveal.
            // Submit the target before this ScrollArea settles, only on a clipped transition.
            if let Some(response) = ui
                .memory(|memory| memory.focused())
                .and_then(|id| ui.ctx().read_response(id))
            {
                if response.gained_focus()
                    && response.layer_id == ui.layer_id()
                    && !response.interact_rect.contains_rect(response.rect)
                {
                    response.scroll_to_me(None);
                }
            }
        });
    if foot_h > 0.0 {
        let footer_rect =
            Rect::from_min_max(Pos2::new(rect.left(), rect.bottom() - foot_h), rect.max);
        let mut foot = dialog.new_child(
            UiBuilder::new()
                .id_salt(("modal-footer", modal as u8))
                .max_rect(footer_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        foot.set_clip_rect(footer_rect.intersect(reveal).intersect(full));
        footer(&mut foot, pal, |ui| {
            act(
                ui,
                pal,
                text(lang, Key::OpenThePairingWindow2),
                Kind::Hot,
                vm.connection.is_connected(),
                actions,
                || Action::StartPairing { window_s: 120 },
            );
        });
    }
    let measured = header_h + used.content_size.y + foot_h;
    if (known.unwrap_or(0.0) - measured).abs() > 0.5 {
        ui.ctx().data_mut(|d| d.insert_temp(height_id, measured));
        ui.ctx().request_repaint();
    }
    relabel
}

fn has_footer(modal: Modal) -> bool {
    modal == Modal::Pairs
}

/// Keep the same icon and label as the section's launcher.
fn header(
    ui: &mut egui::Ui,
    pal: &Palette,
    vm: &ViewModel,
    modal: Modal,
    rect: Rect,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    let head = Rect::from_min_size(rect.min, Vec2::new(rect.width(), HEAD_H));
    let painter = ui.painter().clone();
    painter.line_segment(
        [
            Pos2::new(head.min.x, head.max.y - 0.5),
            Pos2::new(head.max.x, head.max.y - 0.5),
        ],
        pal.hairline(),
    );
    widgets::paint_icon(
        &painter,
        super::section_icon(modal),
        Pos2::new(head.left() + 34.0, head.center().y),
        26.0,
        pal.accent_ink,
    );
    let tx = head.left() + 64.0;
    let right = head.max.x - 76.;
    let mut title_width = (right - tx).max(1.);
    if modal == Modal::Files && vm.status.as_ref().is_some_and(|s| s.files_enabled) {
        let mut controls = ui.new_child(
            UiBuilder::new()
                .id_salt("disable-files")
                .max_rect(Rect::from_min_max(
                    Pos2::new(right - 220., head.center().y - 16.),
                    Pos2::new(right, head.bottom()),
                ))
                .layout(Layout::top_down(Align::Max)),
        );
        if widgets::notice_button(
            &mut controls,
            pal,
            text(lang, Key::DisableFiles),
            Kind::Plain,
            !vm.silent && !vm.file_pending(),
        )
        .clicked()
        {
            actions.push(Action::File(crate::view_model::files::Edit::Enable(false)));
        }
        title_width = (controls.min_rect().left() - 16. - tx).max(1.);
    }
    if modal == Modal::Settings && vm.gui_has(protocol::ipc::GuiFeature::DesktopControls) {
        use bifrost_desktop::workspace::Workspace;
        let status = vm
            .status
            .as_ref()
            .expect("a current feature requires a status");
        let paused = status.edge_pause_minutes > 0;
        let top = if paused {
            head.top() + 12.
        } else {
            head.center().y - 16.
        };
        let mut controls = ui.new_child(
            UiBuilder::new()
                .id_salt("edge-pause")
                .max_rect(Rect::from_min_max(
                    Pos2::new(right - 240., top),
                    Pos2::new(right, head.bottom()),
                ))
                .layout(Layout::top_down(Align::Max)),
        );
        let button = widgets::notice_button(
            &mut controls,
            pal,
            text(
                lang,
                if paused {
                    Key::ResumeCrossings
                } else {
                    Key::PauseCrossings
                },
            ),
            Kind::Plain,
            !vm.silent,
        )
        .on_hover_text(text(lang, Key::ResumeCrossingsHint));
        if paused {
            if button.clicked() {
                actions.push(Action::PauseEdges(0));
            }
            widgets::hint(&mut controls, pal, &Workspace(status).edge_note(lang));
        } else {
            egui::Popup::menu(&button).show(|ui| {
                for minutes in Workspace::PAUSE_CHOICES {
                    if ui
                        .button(fill(lang, Key::PauseCrossingsFor, &[&minutes]))
                        .clicked()
                    {
                        actions.push(Action::PauseEdges(minutes));
                        ui.close();
                    }
                }
            });
        }
        title_width = (controls.min_rect().left() - 16. - tx).max(1.);
    }
    let mut title_job = egui::text::LayoutJob::simple_singleline(
        if modal == Modal::Audio && rect.width() < 520.0 {
            text(lang, Key::AudioDiagnostics)
        } else {
            modal.title(lang)
        }
        .to_owned(),
        font(24.0, fam::sans_semibold()),
        pal.ink,
    );
    title_job.wrap.max_width = title_width;
    title_job.wrap.max_rows = 1;
    title_job.wrap.break_anywhere = true;
    let title = painter.layout_job(title_job);
    let title_h = title.size().y;
    painter.galley(Pos2::new(tx, head.min.y + 16.0), title, pal.ink);
    let subtitle = modal.subtitle(lang);
    if subtitle != modal.title(lang) {
        let sub = painter.layout(
            subtitle.to_owned(),
            font(13.0, fam::sans()),
            pal.ink2,
            title_width,
        );
        painter.galley(Pos2::new(tx, head.top() + title_h + 21.0), sub, pal.ink2);
    }
    // The close button.
    let close = Rect::from_min_size(
        Pos2::new(head.max.x - 16.0 - 44.0, head.min.y + 20.0),
        Vec2::splat(44.0),
    );
    let response = ui
        .interact(close, egui::Id::new("modal-x"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, text(lang, Key::ClosePanel))
    });
    let hover = response.hovered() || response.has_focus();
    painter.circle(
        close.center(),
        22.0,
        if hover { pal.accent } else { pal.bg2 },
        if hover {
            Stroke::new(1.0, pal.accent)
        } else {
            pal.hairline()
        },
    );
    widgets::paint_icon(
        &painter,
        Icon::Close,
        close.center(),
        16.0,
        if hover { pal.on_accent } else { pal.ink },
    );
    if response.clicked() {
        actions.push(Action::CloseModal);
    }
    ui.allocate_space(Vec2::new(rect.width(), HEAD_H));
}

/// One `.row`: a label column and a content column, with a hairline under it.
pub(super) fn row(
    ui: &mut egui::Ui,
    pal: &Palette,
    label: &str,
    last: bool,
    add: impl FnOnce(&mut egui::Ui),
) {
    row_with_padding(ui, pal, label, last, 16.0, 16.0, add);
}

/// Compact settings rows keep release actions visible alongside clipboard and game mode.
/// The final row retains its normal bottom padding.
fn settings_row(
    ui: &mut egui::Ui,
    pal: &Palette,
    label: &str,
    last: bool,
    add: impl FnOnce(&mut egui::Ui),
) {
    row_with_padding(
        ui,
        pal,
        label,
        last,
        0.0,
        if last { 16.0 } else { 8.0 },
        add,
    );
}

fn row_with_padding(
    ui: &mut egui::Ui,
    pal: &Palette,
    label: &str,
    last: bool,
    top_padding: f32,
    bottom_padding: f32,
    add: impl FnOnce(&mut egui::Ui),
) {
    let left = ui.max_rect().left();
    let right = ui.max_rect().right();
    let top = ui.cursor().min.y + top_padding;
    let content = Rect::from_min_max(
        Pos2::new(left + 20.0 + LABEL_W + 20.0, top),
        Pos2::new(right - 20.0, top + 100_000.0),
    );
    let painter = ui.painter().clone();
    let mut job = egui::text::LayoutJob::default();
    job.append(
        &label.to_uppercase(),
        0.0,
        egui::text::TextFormat {
            font_id: font(11.0, fam::mono()),
            color: pal.ink2,
            extra_letter_spacing: 0.77,
            ..Default::default()
        },
    );
    job.wrap.max_width = LABEL_W;
    let galley = painter.layout_job(job);
    let label_bottom = top + 4.0 + galley.size().y;
    painter.galley(Pos2::new(left + 20.0, top + 4.0), galley, pal.ink2);
    let inner = ui.scope_builder(
        UiBuilder::new()
            .max_rect(content)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 10.0);
            add(ui);
        },
    );
    ui.ctx().accesskit_node_builder(inner.response.id, |node| {
        node.set_role(egui::accesskit::Role::Group);
        node.set_label(label);
    });
    let bottom = inner.response.rect.max.y.max(label_bottom).max(top + 20.0) + bottom_padding;
    // The scope already advanced the cursor past its contents, not the row padding.
    ui.add_space((bottom - ui.cursor().min.y).max(0.0));
    if !last {
        painter.line_segment(
            [
                Pos2::new(left, bottom - 0.5),
                Pos2::new(right, bottom - 0.5),
            ],
            pal.hairline(),
        );
    }
}

/// `.dlg-f`: right-aligned buttons under a hairline.
fn footer(ui: &mut egui::Ui, pal: &Palette, add: impl FnOnce(&mut egui::Ui)) {
    let left = ui.max_rect().left();
    let right = ui.max_rect().right();
    let top = ui.cursor().min.y;
    ui.painter().line_segment(
        [Pos2::new(left, top + 0.5), Pos2::new(right, top + 0.5)],
        pal.hairline(),
    );
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.add_space(20.0);
        ui.allocate_ui_with_layout(
            Vec2::new(right - left - 40.0, 44.0),
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                add(ui);
            },
        );
    });
    ui.add_space(14.0);
}

fn pairs_body(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let lang = vm.look.language;
    let peers = vm.peers();
    for (index, peer) in peers.iter().enumerate() {
        let left = ui.max_rect().left();
        let right = ui.max_rect().right();
        let top = ui.cursor().min.y + 14.0;
        let icon = Rect::from_min_size(Pos2::new(left + 20.0, top), Vec2::splat(44.0));
        let painter = ui.painter().clone();
        if peer.online {
            painter.rect(
                icon,
                pal.rad_sm(),
                pal.bg2,
                Stroke::new(1.0, pal.line),
                StrokeKind::Inside,
            );
        } else {
            painter.add(egui::Shape::dashed_line(
                &[
                    icon.left_top(),
                    icon.right_top(),
                    icon.right_bottom(),
                    icon.left_bottom(),
                    icon.left_top(),
                ],
                Stroke::new(1.0, pal.line),
                3.0,
                2.0,
            ));
        }
        let ic = painter.layout_no_wrap(
            peer.initials.clone(),
            font(13.0, fam::pixel()),
            if peer.online { pal.ink } else { pal.ink2 },
        );
        painter.galley(icon.center() - ic.size() / 2.0, ic, pal.ink);
        let name =
            painter.layout_no_wrap(peer.name.clone(), font(16.0, fam::sans_semibold()), pal.ink);
        let nh = name.size().y;
        painter.galley(Pos2::new(icon.max.x + 16.0, top + 3.0), name, pal.ink);
        let meta = painter.layout_no_wrap(peer.meta.clone(), font(11.0, fam::mono()), pal.ink2);
        painter.galley(Pos2::new(icon.max.x + 16.0, top + 3.0 + nh), meta, pal.ink2);
        // State and the delete button, right-aligned.
        let asking = vm.settings.revoke.as_deref() == Some(peer.node_id.as_str());
        let label = if peer.online {
            text(lang, Key::Online)
        } else {
            text(lang, Key::Offline)
        };
        let state = painter.layout_no_wrap(label.to_owned(), font(12.0, fam::mono()), pal.ink2);
        let button_w = painter
            .layout_no_wrap(
                text(lang, Key::Remove).to_owned(),
                font(13.0, fam::sans_medium()),
                Color32::WHITE,
            )
            .size()
            .x
            + 36.0;
        let bx = right - 20.0 - button_w;
        let sx = bx - 8.0 - state.size().x;
        widgets::paint_dot(
            &painter,
            pal,
            Pos2::new(sx - 12.0, top + 22.0),
            if peer.online {
                widgets::Dot::Ok
            } else {
                widgets::Dot::Off
            },
        );
        painter.galley(
            Pos2::new(sx, top + 22.0 - state.size().y / 2.0),
            state,
            pal.ink2,
        );
        let button = Rect::from_min_size(Pos2::new(bx, top), Vec2::new(button_w, 44.0));
        let mut child = ui.new_child(
            UiBuilder::new()
                .id_salt(("peer", &peer.node_id))
                .max_rect(button),
        );
        if widgets::button(
            &mut child,
            pal,
            text(lang, Key::Remove),
            Kind::Plain,
            !asking,
        )
        .clicked()
        {
            actions.push(Action::SelectRevoke(Some(peer.node_id.clone())));
        }
        ui.allocate_space(Vec2::new(right - left, 14.0 + 44.0 + 16.0));
        if peer.pairing_maybe_removed {
            ui.horizontal_wrapped(|ui| {
                ui.add_space(20.0);
                widgets::hint(ui, pal, text(lang, Key::PairingMaybeRemoved));
                widgets::hint(ui, pal, "·");
                act(
                    ui,
                    pal,
                    text(lang, Key::Remove),
                    Kind::Plain,
                    true,
                    actions,
                    || Action::RevokePeer(crate::view_model::node_id_bytes(&peer.node_id)),
                );
            });
            ui.add_space(8.0);
        }
        if asking {
            let id = peer.node_id.clone();
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                ui.allocate_ui(Vec2::new(right - left - 40.0, 10.0), |ui| {
                    widgets::warn(ui, pal, |ui| {
                        widgets::wrapped(
                            ui,
                            &fill(
                                lang,
                                Key::RemoveFromThePairYouWillHaveToPairAgain,
                                &[&peer.name],
                            ),
                            14.0,
                            fam::sans(),
                            pal.ink,
                        );
                        widgets::duo(ui, |ui| {
                            act(
                                ui,
                                pal,
                                text(lang, Key::YesRemove),
                                Kind::Hot,
                                true,
                                actions,
                                || Action::RevokePeer(crate::view_model::node_id_bytes(&id)),
                            );
                            act(
                                ui,
                                pal,
                                text(lang, Key::Cancel),
                                Kind::Plain,
                                true,
                                actions,
                                || Action::SelectRevoke(None),
                            );
                        });
                    });
                });
            });
            ui.add_space(16.0);
        }
        if index + 1 < peers.len() {
            painter.line_segment(
                [
                    Pos2::new(left, ui.cursor().min.y - 0.5),
                    Pos2::new(right, ui.cursor().min.y - 0.5),
                ],
                pal.hairline(),
            );
        }
    }
    if peers.is_empty() {
        row(ui, pal, text(lang, Key::Empty), true, |ui| {
            widgets::text(
                ui,
                text(lang, Key::NobodyYetOpenThePairingWindow2),
                14.0,
                fam::sans(),
                pal.ink,
            );
        });
    }
}

fn keyboard_language(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    use protocol::ipc::{GuiFeature, KeyboardPreference};
    let Some(status) = vm
        .status
        .as_ref()
        .filter(|_| vm.gui_has(GuiFeature::Keyboard))
    else {
        return;
    };
    let Some(pref) = status.keyboard.as_ref() else {
        return;
    };
    let lang = vm.look.language;
    settings_row(ui, pal, text(lang, Key::InputLanguage), false, |ui| {
        let modes = ["independent", "indicate", "share"];
        let current = modes.iter().position(|m| *m == pref.mode).unwrap_or(0);
        if status.keyboard_available {
            ui.add_enabled_ui(vm.connection.is_connected(), |ui| {
                if let Some(i) = widgets::seg(
                    ui,
                    pal,
                    &[
                        text(lang, Key::SeparateLanguages),
                        text(lang, Key::IndicateLanguage),
                        text(lang, Key::ShareLanguage),
                    ],
                    current,
                ) {
                    actions.push(Action::SetKeyboard(KeyboardPreference {
                        mode: modes[i].into(),
                        locks: false,
                    }));
                }
                if current == 2 && (status.keyboard_locks_available || pref.locks) {
                    let mut locks = pref.locks;
                    if ui
                        .checkbox(&mut locks, text(lang, Key::ShareLockState))
                        .changed()
                    {
                        actions.push(Action::SetKeyboard(KeyboardPreference {
                            mode: pref.mode.clone(),
                            locks,
                        }));
                    }
                }
            });
        } else if current != 0
            && widgets::button(
                ui,
                pal,
                text(lang, Key::SeparateLanguages),
                Kind::Plain,
                vm.connection.is_connected(),
            )
            .clicked()
        {
            actions.push(Action::SetKeyboard(KeyboardPreference {
                mode: modes[0].into(),
                locks: false,
            }));
        }
        let help = match current {
            _ if !status.keyboard_available => Key::LanguageUnavailable,
            1 => Key::IndicateLanguageHelp,
            2 if status.backend == "platform-wayland" => Key::KwinLanguageHelp,
            2 => Key::ShareLanguageHelp,
            _ => Key::SeparateLanguagesHelp,
        };
        widgets::hint(ui, pal, text(lang, help));
    });
}

fn keys_body(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    use crate::view_model::hotkeys::{self, Editor, ROWS};
    let lang = vm.look.language;
    if let Some(status) = vm
        .status
        .as_ref()
        .filter(|_| vm.gui_has(protocol::ipc::GuiFeature::ActivityOwnership))
    {
        row(ui, pal, text(lang, Key::ActivitySource), false, |ui| {
            if status.activity_available || status.follow_activity {
                ui.add_enabled_ui(vm.connection.is_connected(), |ui| {
                    if let Some(index) = widgets::seg(
                        ui,
                        pal,
                        &[
                            text(lang, Key::ActivityManual),
                            text(lang, Key::ActivityAuto),
                        ],
                        usize::from(status.follow_activity),
                    ) {
                        actions.push(Action::SetActivityOwnership(index == 1));
                    }
                });
            }
            widgets::hint(
                ui,
                pal,
                text(
                    lang,
                    if status.activity_available {
                        Key::ActivityHelp
                    } else {
                        Key::ActivityBlocked
                    },
                ),
            );
        });
    }
    keyboard_language(ui, pal, vm, actions);
    super::shortcuts::show(ui, pal, vm, actions);
    let id = egui::Id::new("hotkey-editor");
    let mut editor = ui
        .ctx()
        .data(|d| d.get_temp::<Editor>(id))
        .unwrap_or_default();
    if !vm.connection.is_connected() {
        editor.capturing = None;
    }
    let bindings = vm
        .status
        .as_ref()
        .map(|s| s.hotkeys.as_slice())
        .unwrap_or_default();
    if let Some((action, chord)) = ui.input(|input| editor.capture(lang, &input.events, bindings)) {
        actions.push(Action::SetHotkey { action, chord });
    }
    for (action, label, default) in ROWS {
        let binding = bindings.iter().find(|binding| binding.action == action);
        if default.is_empty() && binding.is_none() {
            continue;
        }
        row(ui, pal, text(lang, label), action == 1, |ui| {
            let current = binding.map(|b| b.chord.as_str()).unwrap_or(default);
            let chord = ui.scope(|ui| {
                if current.is_empty() {
                    widgets::hint(ui, pal, text(lang, Key::NoKeyAssigned));
                } else {
                    widgets::chord(ui, pal, current);
                }
            });
            if matches!(action, 1 | 3) {
                chord
                    .response
                    .on_hover_text(text(lang, Key::SourceLocalSoundReleaseHint));
            }
            ui.horizontal_wrapped(|ui| {
                let connected = vm.connection.is_connected() && binding.is_some();
                ui.add_enabled_ui(connected, |ui| {
                    if widgets::button(ui, pal, text(lang, Key::Change), Kind::Solid, true)
                        .clicked()
                    {
                        editor.capturing = Some(action);
                        editor.error = None;
                    }
                    let reset_label = if default.is_empty() {
                        Key::DisableShortcut
                    } else {
                        Key::Reset
                    };
                    if widgets::button(
                        ui,
                        pal,
                        text(lang, reset_label),
                        Kind::Plain,
                        current != default,
                    )
                    .clicked()
                    {
                        match hotkeys::validate(lang, action, default, bindings) {
                            Ok(()) => {
                                editor.capturing = None;
                                editor.error = None;
                                actions.push(Action::SetHotkey {
                                    action,
                                    chord: default.to_owned(),
                                });
                            }
                            Err(error) => editor.error = Some(error),
                        }
                    }
                });
            });
            if editor.capturing == Some(action) {
                widgets::wrapped(
                    ui,
                    text(lang, Key::PressAShortcutEscCancels),
                    12.0,
                    fam::sans(),
                    pal.ink,
                );
            }
            if let Some(binding) = binding {
                if !binding.available && !current.is_empty() {
                    widgets::wrapped(ui, text(lang, Key::Unavailable), 12.0, fam::sans(), pal.ink);
                }
                if !binding.detail.is_empty() && !current.is_empty() {
                    widgets::wrapped(ui, &binding.detail, 12.0, fam::sans(), pal.ink);
                }
            } else {
                widgets::wrapped(
                    ui,
                    text(lang, Key::WaitingForTheServiceStatus),
                    12.0,
                    fam::sans(),
                    pal.ink,
                );
            }
            if action == 1
                && vm.connection.is_connected()
                && !vm.silent
                && (binding.is_some() || vm.capability_missing("EMERGENCY_HOTKEY"))
            {
                widgets::warn(ui, pal, |ui| {
                    let warning = if binding.is_some_and(|binding| !binding.available)
                        || vm.capability_missing("EMERGENCY_HOTKEY")
                    {
                        text(lang, Key::TheEmergencyKeyIsUnavailableOnThisSystemTheKeyboardCanOnlyBeReleasedWithTheMouse)
                    } else {
                        text(lang, Key::AlwaysGivesTheMouseAndKeyboardBackToThisComputerEvenIfTheServiceIsStuck)
                    };
                    widgets::wrapped(ui, warning, 12.0, fam::sans(), pal.ink);
                });
            }
        });
    }
    // The local pre-check names a sentence from the catalogue and then the exact reason, the way
    // an agent's own detail line is shown; the core's answer has no catalogue sentence of its own.
    if let Some(error) = editor.error.as_ref() {
        widgets::warn(ui, pal, |ui| {
            widgets::wrapped(
                ui,
                text(lang, Key::InvalidShortcut),
                12.0,
                fam::sans(),
                pal.ink,
            );
            widgets::wrapped(ui, error, 12.0, fam::sans(), pal.ink);
        });
    }
    if let Some(error) = vm.hotkeys_error.as_ref() {
        widgets::warn(ui, pal, |ui| {
            widgets::wrapped(ui, error, 12.0, fam::sans(), pal.ink);
        });
    }
    ui.ctx().data_mut(|d| d.insert_temp(id, editor));
}

fn clip_body(
    ui: &mut egui::Ui,
    pal: &Palette,
    vm: &ViewModel,
    st: &mut UiState,
    // The soonest a relative label of a row changes; `draw` asks for its next frame then.
    relabel: &mut Option<Duration>,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    if !matches!(vm.link_flow, crate::view_model::web_links::Flow::Idle) {
        st.history.send_menu = None;
        row(ui, pal, text(lang, Key::LinkReview), true, |ui| {
            super::web_links::review(ui, pal, vm, actions)
        });
        return;
    }
    if vm.workspace().and_then(|w| w.link_review()).is_some() {
        row(ui, pal, text(lang, Key::IncomingWebLink), false, |ui| {
            super::web_links::invitation(ui, pal, vm, actions)
        });
    }
    let pending = vm.settings.clipboard_pending;
    let on = pending.unwrap_or_else(|| vm.status.as_ref().is_some_and(|s| s.clipboard_enabled));
    let paused = vm
        .status
        .as_ref()
        .is_some_and(|s| s.clipboard_pause_minutes.is_some());
    // A backend that cannot deliver the clipboard is told so by the core: the toggle is then
    // not offered at all, because a switch that does nothing is worse than no switch.
    let live = vm.connection.is_connected() && vm.workspace().is_some();
    let missing = vm.capability_missing("TEXT_CLIPBOARD");
    let network = vm.workspace().and_then(|w| w.clipboard_network_issue());
    let portal = vm
        .status
        .as_ref()
        .and_then(|s| s.allow_unclassified_portal_text);
    let changing_portal = vm
        .inflight
        .iter()
        .any(|request| request.request == crate::view_model::Request::SetPortalClipboardText);
    let editable = live && pending.is_none() && !missing && !changing_portal;
    row(ui, pal, text(lang, Key::SharedClipboard), false, |ui| {
        if paused && pending.is_none() {
            super::clipboard::pause(ui, pal, vm, actions);
            if widgets::small_button(
                ui,
                pal,
                text(lang, Key::DisableClipboard),
                vm.connection.is_connected() && !vm.silent,
            )
            .clicked()
            {
                actions.push(Action::SetClipboard(false));
            }
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(editable, |ui| {
                if let Some(i) = widgets::seg(
                    ui,
                    pal,
                    &[text(lang, Key::On), text(lang, Key::Off)],
                    usize::from(!on),
                ) {
                    actions.push(Action::SetClipboard(i == 0));
                }
            });
            super::clipboard::pause(ui, pal, vm, actions);
        });
        let line = if pending.is_some() {
            text(lang, Key::Applying)
        } else if !live {
            text(lang, Key::WaitingForTheServiceStatus)
        } else if missing {
            text(lang, Key::ThisSystemCannotCarryTheClipboard)
        } else if let Some(reason) = network {
            text(lang, reason)
        } else if on && portal == Some(false) {
            text(lang, Key::PortalClipboardRestricted)
        } else if on {
            text(lang, Key::TextCanBeCopiedOnOneComputerAndPastedOnTheOther)
        } else {
            text(lang, Key::TheSharedClipboardIsOff)
        };
        widgets::wrapped(ui, line, 13.0, fam::sans(), pal.ink);
        if missing {
            widgets::hint(
                ui,
                pal,
                text(
                    lang,
                    Key::TheServiceReportedThatTheSharedClipboardIsUnavailable,
                ),
            );
        }
    });
    if on && !missing && network.is_none() {
        if let Some(workspace) = vm.workspace() {
            for member in workspace
                .peers()
                .filter(|p| p.online && p.clipboard_enabled == Some(false))
            {
                let name = workspace.peer_name(member, lang);
                row(ui, pal, text(lang, Key::Clipboard), false, |ui| {
                    let line = fill(lang, Key::EnablePeerClipboard, &[&name]);
                    widgets::wrapped(ui, &line, 13.0, fam::sans(), pal.ink);
                });
            }
        }
    }
    if let Some(allow) = portal {
        row(ui, pal, text(lang, Key::PortalClipboardText), false, |ui| {
            if !missing
                && vm.connection.is_connected()
                && !vm.silent
                && !vm.clipboard_images_supported()
            {
                widgets::hint(ui, pal, text(lang, Key::ThisSystemCannotSendImages));
            }
            widgets::wrapped(
                ui,
                text(lang, Key::PortalClipboardRisk),
                13.0,
                fam::sans(),
                pal.ink,
            );
            // A saved permission can be withdrawn even while sharing is off.
            ui.add_enabled_ui(editable && (on || allow), |ui| {
                ui.push_id("clipboard-portal", |ui| {
                    if let Some(i) = widgets::seg(
                        ui,
                        pal,
                        &[
                            text(lang, Key::AllowPortalText),
                            text(lang, Key::BlockPortalText),
                        ],
                        usize::from(!allow),
                    ) {
                        if (i == 0) != allow {
                            actions.push(Action::SetPortalClipboardText(i == 0));
                        }
                    }
                });
            });
            if changing_portal {
                widgets::hint(ui, pal, text(lang, Key::Applying));
            }
        });
    } else {
        row(ui, pal, text(lang, Key::Images), false, |ui| {
            let images_pending = vm.settings.clipboard_images_pending;
            let images_on = vm.clipboard_images_enabled();
            // Policy (the file's `images`) is separate from capability: a computer whose backend
            // cannot read or own PNG is told so and cannot switch the option on.
            let supported = vm.clipboard_images_supported();
            ui.add_enabled_ui(vm.clipboard_images_editable(), |ui| {
                // Two on/off segments in one panel would share `seg`'s id; the images switch
                // gets a scope of its own so its pill animates independently.
                ui.push_id("clipboard-images", |ui| {
                    if let Some(i) = widgets::seg(
                        ui,
                        pal,
                        &[text(lang, Key::On), text(lang, Key::Off)],
                        usize::from(!images_on),
                    ) {
                        actions.push(Action::SetClipboardImages(i == 0));
                    }
                });
            });
            let blocking = if images_pending.is_some() {
                Some(text(lang, Key::Applying))
            } else if paused {
                None
            } else if !live {
                Some(text(lang, Key::WaitingForTheServiceStatus))
            } else if missing {
                Some(text(lang, Key::ThisSystemCannotCarryTheClipboard))
            } else if !supported {
                Some(text(lang, Key::ThisSystemCannotSendImages))
            } else if !on {
                Some(text(lang, Key::TheSharedClipboardIsOff))
            } else {
                None
            };
            if let Some(line) = blocking {
                widgets::wrapped(ui, line, 13.0, fam::sans(), pal.ink);
            }
            if on && !missing && supported && images_pending.is_none() {
                widgets::hint(
                    ui,
                    pal,
                    text(
                        lang,
                        Key::ImagesAreSentAsPngUpToTheConfiguredSizeAndAreNotKeptInHistory,
                    ),
                );
            }
        });
    }
    row(ui, pal, text(lang, Key::WhatIsCarried), false, |ui| {
        // The sentence follows the option that is actually in force and supported here.
        let images_carried = vm.clipboard_images_enabled() && vm.clipboard_images_supported();
        widgets::wrapped(
            ui,
            text(
                lang,
                if images_carried {
                    Key::TextAndImagesNoFiles
                } else {
                    Key::TextOnlyNoFilesNoImages
                },
            ),
            14.0,
            fam::sans(),
            pal.ink,
        );
        widgets::hint(
            ui,
            pal,
            text(lang, Key::TheClipboardNeverReachesTheDiagnosticsReports),
        );
    });
    row(ui, pal, text(lang, Key::History), true, |ui| {
        st.history.controls(ui, pal, vm, actions);
        *relabel = st.history.rows(ui, pal, vm, actions);
    });
}

fn settings_body(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let lang = vm.look.language;
    settings_row(ui, pal, text(lang, Key::GameMode), false, |ui| {
        let Some(status) = &vm.status else {
            widgets::hint(ui, pal, text(lang, Key::Service));
            return;
        };
        let mut mode = status.game_guard_mode.clone();
        let selected = match mode.as_str() {
            "always" => 1,
            "off" => 2,
            _ => 0,
        };
        widgets::duo(ui, |ui| {
            if let Some(index) = widgets::seg(
                ui,
                pal,
                &[
                    text(lang, Key::GameGuardAuto),
                    text(lang, Key::GameGuardAlways),
                    text(lang, Key::GameGuardOff),
                ],
                selected,
            ) {
                mode = ["auto", "always", "off"][index].to_owned();
                actions.push(Action::SetGameGuard(protocol::ipc::SetGameGuard {
                    mode: mode.clone(),
                    block_apps: status.game_guard_block_apps.clone(),
                    allow_apps: status.game_guard_allow_apps.clone(),
                }));
            }
            if widgets::button(
                ui,
                pal,
                text(lang, Key::GameGuardApps),
                Kind::Link,
                vm.connection.is_connected(),
            )
            .on_hover_text(text(lang, Key::GameGuardHelp))
            .clicked()
            {
                actions.push(Action::ToggleGameGuardApps);
            }
        });
        if status.backend == "platform-wayland" {
            widgets::hint(ui, pal, text(lang, Key::GameGuardWayland));
        }
        if !vm.settings.game_guard_apps_open {
            return;
        }
        super::app_edges::show(ui, pal, vm, actions);
        let id = ui.id().with("game_guard_lists");
        let mut lists = ui
            .data_mut(|data| data.get_temp::<(String, String)>(id))
            .unwrap_or_else(|| {
                (
                    status.game_guard_block_apps.join(", "),
                    status.game_guard_allow_apps.join(", "),
                )
            });
        ui.label(text(lang, Key::GameGuardBlockApps));
        ui.add(
            egui::TextEdit::singleline(&mut lists.0)
                .char_limit(8256)
                .desired_width(f32::INFINITY),
        );
        ui.label(text(lang, Key::GameGuardAllowApps));
        ui.add(
            egui::TextEdit::singleline(&mut lists.1)
                .char_limit(8256)
                .desired_width(f32::INFINITY),
        );
        let app = status.game_guard_last_app.as_str();
        if widgets::button(
            ui,
            pal,
            text(lang, Key::GameGuardAddCurrent),
            Kind::Plain,
            !app.is_empty(),
        )
        .on_hover_text(app)
        .clicked()
        {
            if !lists.0.trim().is_empty() {
                lists.0.push_str(", ");
            }
            lists.0.push_str(app);
        }
        let parse = |value: &str| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let wanted = protocol::ipc::SetGameGuard {
            mode,
            block_apps: parse(&lists.0),
            allow_apps: parse(&lists.1),
        };
        let valid = config::game_guard::GameGuardConfig {
            mode: config::game_guard::Mode::Auto,
            block_apps: wanted.block_apps.clone(),
            allow_apps: wanted.allow_apps.clone(),
        }
        .validate()
        .is_ok();
        if widgets::button(ui, pal, text(lang, Key::GameGuardSave), Kind::Solid, valid).clicked() {
            actions.push(Action::SetGameGuard(wanted));
        }
        ui.data_mut(|data| data.insert_temp(id, lists));
        widgets::hint(ui, pal, text(lang, Key::GameGuardHelp));
    });
    // The window's own language. The tray reads the same `gui.toml`, so it follows the choice;
    // the change is instant, because every string is drawn from the catalogue each frame.
    settings_row(ui, pal, text(lang, Key::Language), false, |ui| {
        let mut look = vm.look.clone();
        if let Some(i) = widgets::seg(
            ui,
            pal,
            &[Lang::Ru.code().to_uppercase().as_str(), "EN"],
            usize::from(look.language == Lang::En),
        ) {
            look.language = if i == 0 { Lang::Ru } else { Lang::En };
            actions.push(Action::SetLook(look));
        }
    });
    settings_row(ui, pal, text(lang, Key::Autostart), false, |ui| {
        if let Some(i) = widgets::seg(
            ui,
            pal,
            &[text(lang, Key::On), text(lang, Key::Off)],
            usize::from(!vm.settings.autostart),
        ) {
            actions.push(Action::SetAutostart(i == 0));
        }
        if let Some(error) = &vm.settings.autostart_error {
            widgets::wrapped(ui, error, 13.0, fam::sans(), pal.ink);
        }
        if let Some(key) = vm.settings.tray_warning {
            widgets::hint(ui, pal, text(lang, key));
        }
    });
    settings_row(ui, pal, text(lang, Key::ClipboardRouting), false, |ui| {
        let status = vm.status.as_ref();
        let broadcast = status.is_some_and(|status| status.clipboard_policy == "broadcast");
        let pending = vm
            .inflight
            .iter()
            .any(|request| request.request == crate::view_model::Request::SetClipboardPolicy);
        let toggle = ui.add_enabled_ui(vm.connection.is_connected() && !pending, |ui| {
            if let Some(i) = widgets::seg(
                ui,
                pal,
                &[
                    text(lang, Key::ClipboardFollow),
                    text(lang, Key::ClipboardBroadcast),
                ],
                usize::from(broadcast),
            ) {
                let settle_ms = status.map_or(700, |status| {
                    if status.clipboard_settle_ms == 0 {
                        700
                    } else {
                        status.clipboard_settle_ms.clamp(200, 3000)
                    }
                });
                actions.push(Action::SetClipboardPolicy {
                    policy: if i == 0 { "follow" } else { "broadcast" }.to_owned(),
                    settle_ms,
                });
            }
        });
        toggle.response.on_hover_text(text(
            lang,
            if broadcast {
                Key::ClipboardBroadcastHint
            } else {
                Key::ClipboardFollowHint
            },
        ));
        if pending {
            widgets::hint(ui, pal, text(lang, Key::Applying));
        }
    });
    settings_row(ui, pal, text(lang, Key::LanDiscovery), false, |ui| {
        let pending = vm.settings.discovery_pending;
        let toggle = ui.add_enabled_ui(vm.connection.is_connected() && pending.is_none(), |ui| {
            if let Some(i) = widgets::seg(
                ui,
                pal,
                &[text(lang, Key::On), text(lang, Key::Off)],
                usize::from(!vm.discovery_enabled()),
            ) {
                actions.push(Action::SetDiscovery(i == 0));
            }
        });
        // Keep this a single-control row so release actions still fit at desktop heights.
        toggle
            .response
            .on_hover_text(text(lang, Key::DiscoveryExplanation));
        if pending.is_some() {
            widgets::hint(ui, pal, text(lang, Key::Applying));
        }
    });
    settings_row(ui, pal, text(lang, Key::PairingRequests), false, |ui| {
        let enabled = vm
            .status
            .as_ref()
            .map_or(vm.config.accept_pairing_requests, |status| {
                status.accept_pairing_requests
            });
        ui.add_enabled_ui(vm.connection.is_connected(), |ui| {
            if let Some(i) = widgets::seg(
                ui,
                pal,
                &[text(lang, Key::On), text(lang, Key::Off)],
                usize::from(!enabled),
            ) {
                actions.push(Action::SetPairingRequests(i == 0));
            }
        });
    });
    settings_row(ui, pal, text(lang, Key::LANAddress), false, |ui| {
        let lan = &vm.settings.lan;
        let busy = lan.scanning
            || lan.saving
            || vm.settings.service.restart.is_some()
            || vm.settings.service.stopping.is_some();
        let mut options = lan.options(&vm.config.listen_address);
        let auto = text(lang, Key::AutomaticLan);
        let auto_index = options.len();
        options.push(auto.to_owned());
        let selected = vm.selected_listener().unwrap_or_default();
        let available = vm.can_apply_lan(selected);
        widgets::duo(ui, |ui| {
            let shown = match selected {
                "" => "—",
                config::first_run::AUTO_ADAPTER => auto,
                ip => ip,
            };
            if let Some(i) = ui
                .add_enabled_ui(!busy, |ui| {
                    widgets::select(
                        ui,
                        pal,
                        "set-addr",
                        text(lang, Key::LANAddress),
                        shown,
                        &options,
                    )
                })
                .inner
            {
                let choice = if i == auto_index {
                    config::first_run::AUTO_ADAPTER
                } else {
                    &options[i]
                };
                actions.push(Action::SelectLanAddress(choice.to_owned()));
            }
            act(
                ui,
                pal,
                text(lang, Key::Apply),
                Kind::Plain,
                !busy && available,
                actions,
                || Action::ApplyLanAddress,
            );
            act(
                ui,
                pal,
                text(lang, Key::Refresh),
                Kind::Link,
                !busy,
                actions,
                || Action::RefreshLan,
            );
        });
        if lan.scanning {
            widgets::hint(ui, pal, text(lang, Key::ScanningNetworks));
        } else if lan.saving {
            widgets::hint(ui, pal, text(lang, Key::Applying));
        } else if let Some(applied) = &lan.applied {
            widgets::wrapped(ui, &applied.line(lang), 13.0, fam::sans(), pal.ink);
        } else if !selected.is_empty() && !available {
            widgets::wrapped(
                ui,
                text(lang, Key::LanChoiceChanged),
                13.,
                fam::sans(),
                pal.accent_ink,
            );
        } else if let Some(address) = lan.address(selected) {
            widgets::hint(ui, pal, &address.name);
        }
        widgets::hint(
            ui,
            pal,
            text(
                lang,
                if selected == config::first_run::AUTO_ADAPTER {
                    Key::AutomaticLanHint
                } else {
                    Key::AfterApplyTheServiceRestartsOnTheNewAddress
                },
            ),
        );
    });
    settings_row(ui, pal, text(lang, Key::Service), false, |ui| {
        let busy = vm.settings.service.restart.is_some()
            || vm.settings.service.stopping.is_some()
            || vm.settings.lan.saving;
        widgets::duo(ui, |ui| {
            act(
                ui,
                pal,
                text(lang, Key::Restart),
                Kind::Plain,
                !busy,
                actions,
                || Action::RestartCore,
            );
            act(
                ui,
                pal,
                text(lang, Key::Stop),
                Kind::Plain,
                vm.connection.is_connected() && !busy,
                actions,
                || Action::StopCore,
            );
            if vm.gui_has(protocol::ipc::GuiFeature::DesktopControls)
                && widgets::button(
                    ui,
                    pal,
                    text(lang, Key::QuitDesktop),
                    Kind::Link,
                    !busy && !vm.silent,
                )
                .on_hover_text(text(lang, Key::QuitDesktopHint))
                .clicked()
            {
                actions.push(Action::QuitDesktop);
            }
        });
        if let Some(line) = &vm.settings.service.line {
            widgets::wrapped(ui, &line.line(lang), 13.0, fam::sans(), pal.ink);
        }
        if vm.settings.first_run {
            widgets::hint(
                ui,
                pal,
                text(lang, Key::TheSettingsWereCreatedAutomaticallyConfigToml2),
            );
            act(
                ui,
                pal,
                text(lang, Key::Understood),
                Kind::Plain,
                true,
                actions,
                || Action::DismissFirstRun,
            );
        }
    });
    // Portals are a Wayland desktop's, and only a Wayland desktop's: a window on Windows or
    // X11 has nothing to forget and does not show the row at all.
    if vm.uses_portals() {
        settings_row(ui, pal, text(lang, Key::Portals), false, |ui| {
            act(
                ui,
                pal,
                text(lang, Key::ForgetThePortalGrants2),
                Kind::Plain,
                vm.connection.is_connected(),
                actions,
                || Action::ResetPortalGrants,
            );
            widgets::hint(ui, pal, text(lang, Key::TheServiceWillAskForTheGrantsAgain));
        });
    }
    if !matches!(vm.update, crate::updater::State::Unavailable(_)) {
        settings_row(ui, pal, text(lang, Key::StartupUpdates), false, |ui| {
            // The other on/off segment uses the same labels; keep its animation and hit IDs separate.
            ui.push_id("startup-updates", |ui| {
                if let Some(i) = widgets::seg(
                    ui,
                    pal,
                    &[text(lang, Key::On), text(lang, Key::Off)],
                    usize::from(!vm.look.check_updates),
                ) {
                    actions.push(Action::Update(crate::updater::Action::Startup(i == 0)));
                }
            });
        });
    }
    settings_row(ui, pal, text(lang, Key::Version), true, |ui| {
        super::update::settings(ui, pal, vm, actions);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui_settings::Theme;

    #[test]
    fn rows_keep_bottom_padding_after_short_and_tall_content() {
        let ctx = egui::Context::default();
        super::super::install_fonts(&ctx);
        let pal = Palette::of(Theme::Dark);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            for height in [20.0, 120.0] {
                let mut content_bottom = 0.0;
                row(ui, &pal, "Row", true, |ui| {
                    content_bottom = ui.allocate_space(Vec2::new(100.0, height)).1.bottom();
                });
                assert!((ui.cursor().min.y - content_bottom - 16.0).abs() < 0.5);
            }
        });
        output.drop_without_applying_deltas();
    }
}
