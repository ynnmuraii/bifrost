//! Workspace: input status, monitor map, on-demand pairing and named navigation.
//!
//! Everything here is drawing: widgets in, [`Action`]s out. What an action does is the view
//! model's and the bridge's business (`crate::view_model`), and where the geometry of the map
//! comes from is `crate::map`; this module only paints what those say and reports what the user
//! asked for.
//!
//! # Repaint
//!
//! Nothing in the drawing code asks for a frame on its own. [`draw`] returns when the *next*
//! frame is due ([`Output::repaint_after`]) and only for things that really change with time:
//! the particle field (30 fps while the pointer is over the map and it still reports movement,
//! and no frame at all once the particles have settled into the attracted or repelled state the
//! pointer holds them in), the 420 ms theme sweep, the pairing countdown (1 Hz, only while a
//! window is open) and the «10 минут назад» of a clipboard row (once a minute at its next whole
//! minute, hour or day, and only while the clipboard dialog is open). A window with the field
//! at rest, no theme sweep and no pairing window open draws when the user does something or the
//! service says something, and never otherwise.

mod alignment;
mod app_edges;
mod appearance;
pub mod audio_player;
pub mod audio_settings;
mod audio_summary;
mod bridge;
pub(crate) mod clipboard;
mod diagnostics;
mod dock;
mod field;
mod files;
mod map_view;
mod modal;
mod phantom;
mod profiles;
mod rename;
mod setup;
mod shortcuts;
mod theme;
mod theme_wave;
mod timing;
mod update;
mod web_links;
mod widgets;

use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Layout, Pos2, Rect, Sense, Stroke, UiBuilder, Vec2};

pub use bridge::Bridge as AsciiBridge;
pub use field::{Field, Frame as FieldFrame};
pub use theme::{apply as apply_theme, install_fonts, Palette};
/// The rail/settings icon set, exposed so the offscreen icon matrix renders the real vectors.
pub use widgets::{paint_icon as paint_rail_icon, Icon as RailIcon};

/// The mono face at `size`, for offscreen fixtures that label the real icon set.
pub fn theme_font(size: f32) -> eframe::egui::FontId {
    theme::font(size, theme::fam::mono())
}

use crate::gui_settings::Theme;
use crate::map::Pt;
use crate::view_model::{Action, Modal, ViewModel};
use theme::{fam, font};
use ui_text::{text, Key};
use widgets::{Dot, Icon, Kind};

/// The top bar's height.
const TOP_H: f32 = 60.0;
/// Reserve four pairing columns only when each can show its address and actions.
const NARROW: f32 = 1280.0;
/// How long the field asks to wait between frames. eframe's event loop wakes a little before
/// the requested time, so 50 ms measured as 28 frames a second on Windows (33 ms measured as
/// 58 — twice the cap), and that is the number the 30 fps ceiling is kept to.
pub const FIELD_FRAME: Duration = Duration::from_millis(50);

/// What the app tells the drawing code about the window.
#[derive(Debug, Clone, Copy)]
pub struct Env {
    /// Now.
    pub now: Instant,
    /// The window is visible and focused: the only time the field may move.
    pub animate: bool,
}

/// What a frame produced.
#[derive(Debug, Default)]
pub struct Output {
    /// What the user asked for.
    pub actions: Vec<Action>,
    /// When the next frame is needed even if nothing happens; `None` for «only on events».
    pub repaint_after: Option<Duration>,
}

/// A computer being dragged.
#[derive(Debug, Clone)]
struct Drag {
    node_id: String,
    start: Pt,
    grab: Pos2,
}

/// Which part of a linked edge the pointer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaddleHandle {
    Move,
    Start,
    End,
}

/// A paddle drag is independent of a computer drag.
#[derive(Debug, Clone)]
pub struct PaddleDrag {
    pub link_id: String,
    pub from: bool,
    pub span: (f64, f64),
    pub grab: Pos2,
    pub handle: PaddleHandle,
}

/// An aspect-locked display resize or independent display move in progress.
#[derive(Debug, Clone)]
pub struct DisplayResize {
    pub node_id: String,
    pub display_id: String,
    pub grab: Pos2,
    pub width: f64,
    pub aspect: f64,
    pub move_start: Option<Pt>,
}

/// The state of the drawing, as opposed to the state of the window: the field, the drag in
/// progress and the cached palette.
pub struct UiState {
    started: Instant,
    /// The particle field.
    pub field: Field,
    bridge: bridge::Bridge,
    phantom_art: phantom::PhantomArt,
    drag: Option<Drag>,
    pub paddle_drag: Option<PaddleDrag>,
    pub display_resize: Option<DisplayResize>,
    /// Selected display properties, keyed by stable node and display identities.
    pub selected_display: Option<(String, String)>,
    /// Selected bridge properties; all fragments share this parent identity.
    pub selected_bridge: Option<String>,
    // Invoking control and whether focus has yet to enter the properties panel.
    inspector_focus: Option<(egui::Id, bool)>,
    paddle_reveals: std::collections::HashMap<String, f32>,
    paddle_hover: Option<String>,
    hover: Option<(usize, usize)>,
    applied: Option<(Theme, bool)>,
    theme_wave: Option<theme_wave::Wave>,
    modal_open: Option<(Modal, f32)>,
    modal_return_focus: Option<egui::Id>,
    modal_focus_pending: bool,
    map_shown: Vec<Pos2>,
    map_cache: crate::view_model::layout::MapCache,
    pub history: clipboard::HistoryPanel,
    timing: Option<timing::Timing>,
    pub(crate) drop_position: Option<Pos2>,
}

impl UiState {
    /// A fresh drawing state; the clock of the field starts now.
    pub fn new(now: Instant) -> Self {
        UiState {
            started: now,
            field: Field::new(),
            bridge: bridge::Bridge::default(),
            phantom_art: phantom::PhantomArt::default(),
            drag: None,
            paddle_drag: None,
            display_resize: None,
            selected_display: None,
            selected_bridge: None,
            inspector_focus: None,
            paddle_reveals: std::collections::HashMap::new(),
            paddle_hover: None,
            hover: None,
            applied: None,
            theme_wave: None,
            modal_open: None,
            modal_return_focus: None,
            modal_focus_pending: false,
            map_shown: Vec::new(),
            map_cache: crate::view_model::layout::MapCache::default(),
            history: Default::default(),
            timing: None,
            drop_position: None,
        }
    }

    fn reveal_paddle_at(&mut self, link_id: &str, time: f32) {
        if let Some(last) = self.paddle_reveals.get_mut(link_id) {
            *last = time;
        } else {
            self.paddle_reveals.insert(link_id.to_owned(), time);
        }
    }

    fn t(&self, now: Instant) -> f32 {
        now.saturating_duration_since(self.started).as_secs_f32()
    }
}

/// Draws one frame of the whole window.
pub fn draw(ui: &mut egui::Ui, vm: &ViewModel, st: &mut UiState, env: Env) -> Output {
    let draw_started = Instant::now();
    // The faces are installed by the app before its first frame; a host that draws earlier
    // (a test harness) gets them here, one frame late, instead of a panic.
    if !ui
        .ctx()
        .fonts(|fonts| fonts.definitions().families.contains_key(&fam::pixel()))
    {
        install_fonts(ui.ctx());
        ui.ctx().request_repaint();
        return Output::default();
    }
    let reduced = vm.reduces_motion();
    let env = Env {
        animate: env.animate && !reduced,
        ..env
    };
    let pal = Palette::of(vm.look.theme);
    let theme_applied = st.applied != Some((pal.theme, reduced));
    if theme_applied {
        theme::apply(ui.ctx(), &pal, reduced);
        st.applied = Some((pal.theme, reduced));
    }
    let mut out = Output::default();
    let full = ui.ctx().content_rect();
    ui.painter().rect_filled(full, 0.0, pal.bg);

    let narrow = full.width() < NARROW;
    let rail_w = if full.width() >= 1080.0 { 176.0 } else { 144.0 };
    let body_w = full.width() - rail_w;
    let map_min_h = if full.height() >= 680.0 { 340.0 } else { 232.0 };
    let dock_h = dock::height(vm, narrow).min((full.height() - TOP_H - map_min_h).max(32.0));
    let top = Rect::from_min_size(full.min, Vec2::new(full.width(), TOP_H));
    let rail = Rect::from_min_max(Pos2::new(full.max.x - rail_w, top.max.y), full.max);
    let dock_rect = Rect::from_min_max(
        Pos2::new(full.min.x, full.max.y - dock_h),
        Pos2::new(full.min.x + body_w, full.max.y),
    );
    let map = Rect::from_min_max(
        Pos2::new(full.min.x, top.max.y),
        Pos2::new(full.min.x + body_w, dock_rect.min.y),
    );

    let t = st.t(env.now);
    if let Some(align) = &vm.alignment {
        topbar(ui, &pal, vm, top, narrow, &mut out.actions);
        alignment::show(
            ui,
            Rect::from_min_max(top.left_bottom(), full.max),
            &pal,
            vm,
            align,
            env.now,
            &mut out.actions,
        );
        return out;
    }
    let mut wants = if let Some(guide) = vm.active_guide() {
        setup::show(
            ui,
            Rect::from_min_max(top.left_bottom(), full.max),
            &pal,
            vm,
            guide,
            env.now,
            &mut out.actions,
        );
        None
    } else {
        let wants = map_view::draw(ui, &pal, vm, st, map, env, t, &mut out.actions);
        if dock_h > 0.0 {
            dock::draw(ui, &pal, vm, dock_rect, narrow, env.now, &mut out.actions);
        }
        rail_draw(ui, &pal, vm, rail, &mut out.actions);
        wants
    };
    topbar(ui, &pal, vm, top, narrow, &mut out.actions);
    if out
        .actions
        .iter()
        .any(|action| matches!(action, Action::StartPairing { .. }))
    {
        ui.ctx()
            .memory_mut(|memory| memory.request_focus(egui::Id::new("pairing-address")));
    }

    // The service banner's wait: its indicator moves while a core is on its way.
    if vm.waiting_for_core() && !reduced {
        wants = Some(wants.map_or(Duration::from_millis(50), |w| {
            w.min(Duration::from_millis(50))
        }));
    }

    // The one thing besides the field that moves by itself: the pairing countdown.
    if vm.pairing.window_deadline.is_some() && vm.pairing.window.is_some() {
        wants = Some(wants.map_or(Duration::from_secs(1), |w| w.min(Duration::from_secs(1))));
    }

    // «10 минут назад» rows of the clipboard dialog: the next frame is the one that changes the
    // soonest of them, which is a minute, an hour or a day away.
    if let Some(relabel) = modal::draw(ui, &pal, vm, st, full, t, &mut out.actions) {
        wants = Some(wants.map_or(relabel, |w| w.min(relabel)));
    }
    update::notice(ui, &pal, vm, &mut out.actions);
    if vm.modal.is_none()
        && !vm.appearance_open
        && st.selected_display.is_none()
        && st.selected_bridge.is_none()
        && vm.pairing.window.is_some()
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        out.actions.push(Action::ClosePairingWindow);
    }
    if env.animate && ui.style().animation_time > 0.0 {
        let changed_theme = out.actions.iter().find_map(|action| match action {
            Action::SetLook(look) if look.theme != vm.look.theme => Some(look.theme),
            _ => None,
        });
        if let Some(mut wave) = st.theme_wave.take() {
            if changed_theme.is_some() {
                wave.prepare_retarget(ui, vm.look.theme);
            }
            let completed_at = env.now + draw_started.elapsed();
            if wave.paint(ui, vm.look.theme, full, completed_at, !theme_applied) {
                st.theme_wave = Some(wave);
            }
        }
        if let Some(theme) = changed_theme {
            if let Some(wave) = &mut st.theme_wave {
                wave.retarget(theme);
            } else {
                st.theme_wave = Some(theme_wave::Wave::begin(ui, vm.look.theme, full, env.now));
            }
        }
        if st.theme_wave.is_some() {
            let frame = Duration::from_millis(16);
            wants = Some(wants.map_or(frame, |w| w.min(frame)));
        }
    } else {
        st.theme_wave = None;
    }
    out.repaint_after = wants;
    out
}

/// Lead with the actual input destination. Service details belong in diagnostics.
fn topbar(
    ui: &mut egui::Ui,
    pal: &Palette,
    vm: &ViewModel,
    rect: Rect,
    narrow: bool,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 0.0, pal.card);
    painter.line_segment(
        [
            Pos2::new(rect.min.x, rect.max.y - 0.5),
            Pos2::new(rect.max.x, rect.max.y - 0.5),
        ],
        pal.hairline(),
    );
    let mut bar = ui.new_child(
        UiBuilder::new()
            .id_salt("topbar")
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let bar = &mut bar;
    bar.spacing_mut().item_spacing.x = 12.0;
    bar.add_space(22.0);

    // Brand: the three-rectangle mark and the pixel wordmark.
    let (mark, _) = bar.allocate_exact_size(Vec2::new(22.0, 14.0), Sense::hover());
    let at = |x: f32, y: f32| Pos2::new(mark.min.x + x, mark.min.y + y);
    painter.rect_filled(
        Rect::from_min_max(at(0.0, 3.0), at(6.0, 11.0)),
        1.5,
        pal.ink,
    );
    painter.rect_stroke(
        Rect::from_min_max(at(9.5, 4.5), at(12.5, 9.5)),
        1.0,
        Stroke::new(1.5, pal.ink),
        egui::StrokeKind::Middle,
    );
    painter.rect_filled(
        Rect::from_min_max(at(16.0, 3.0), at(22.0, 11.0)),
        1.5,
        pal.accent,
    );
    widgets::text(bar, "BIFROST", 16.0, fam::pixel(), pal.ink);
    bar.add_space(-6.0);

    let connected = vm.connection.is_connected() && !vm.silent;
    let workspace = vm.workspace().filter(|_| connected);
    let status = if connected {
        vm.focus_line()
    } else {
        vm.connection_label().to_owned()
    };
    let (dot_rect, _) = bar.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
    widgets::paint_dot(
        &painter,
        pal,
        dot_rect.center(),
        if workspace.is_some_and(|w| {
            !matches!(
                w.input(),
                bifrost_desktop::workspace::Input::Blocked
                    | bifrost_desktop::workspace::Input::Unknown
            )
        }) {
            Dot::Ok
        } else {
            Dot::Off
        },
    );
    bar.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add_space(12.0 - 6.0);
        // The theme toggle: a 40 px circle.
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::click());
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        let hover = response.hovered() || response.has_focus();
        let label = if pal.theme == Theme::Dark {
            text(lang, Key::LightTheme)
        } else {
            text(lang, Key::DarkTheme)
        };
        let painter = ui.painter();
        painter.circle(
            rect.center(),
            20.0,
            if hover { pal.ink } else { pal.bg2 },
            if hover {
                Stroke::new(1.0, pal.ink)
            } else {
                pal.hairline()
            },
        );
        widgets::paint_icon(
            painter,
            Icon::Theme,
            rect.center(),
            18.0,
            if hover { pal.bg } else { pal.ink },
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
        if response.on_hover_text(label).clicked() {
            let mut look = vm.look.clone();
            look.theme = look.theme.toggled();
            look.follow_system_theme = false;
            actions.push(Action::SetLook(look));
        }
        ui.add_space(6.0);
        if let Some(workspace) = workspace {
            use crate::view_model::Request;
            let command = if workspace.can_return() {
                Some((Key::ReturnInput, Action::ReturnInput, Request::ReturnInput))
            } else if workspace.can_claim() {
                Some((Key::ClaimInput, Action::Claim, Request::Claim))
            } else {
                None
            };
            if let Some((key, action, request)) = command {
                let enabled = !vm.inflight.iter().any(|pending| pending.request == request);
                if widgets::small_button(ui, pal, text(lang, key), enabled).clicked() && enabled {
                    actions.push(action);
                }
            }
            if vm.incoming_pair_request.is_some() {
                widgets::text(
                    ui,
                    text(lang, Key::PairingRequestIncoming),
                    13.0,
                    fam::sans_semibold(),
                    pal.accent_ink,
                );
            } else if !narrow {
                if let Some(quality) = workspace.link_quality() {
                    let response =
                        widgets::text(ui, text(lang, quality), 13.0, fam::sans(), pal.ink2);
                    response.on_hover_ui(|ui| {
                        if let Some(delay) = vm.delay_line() {
                            ui.label(delay);
                        }
                    });
                }
            }
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(status)
                        .font(font(16.0, fam::sans_semibold()))
                        .color(pal.ink),
                )
                .truncate(),
            );
            if ui.available_width() > 152.0 {
                if let Some(detail) = vm.focus_detail() {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(detail)
                                .font(font(12.0, fam::mono()))
                                .color(pal.ink2),
                        )
                        .truncate(),
                    );
                }
            }
        });
    });
}

fn section_icon(section: Modal) -> Icon {
    match section {
        Modal::Pairs => Icon::Pairs,
        Modal::Keys => Icon::Keys,
        Modal::Clip => Icon::Clip,
        Modal::Files => Icon::Files,
        Modal::Profiles => Icon::Profiles,
        Modal::Diag => Icon::Diag,
        Modal::Settings => Icon::Settings,
        Modal::Audio => Icon::Headphones,
        Modal::Appearance => Icon::Appearance,
    }
}

/// Whole, named rows are targets. Short windows compact the spacing, never the vocabulary.
fn rail_draw(
    ui: &mut egui::Ui,
    pal: &Palette,
    vm: &ViewModel,
    rect: Rect,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 0.0, pal.card);
    painter.vline(rect.left() + 0.5, rect.y_range(), pal.hairline());
    let stride = ((rect.height() - 24.0) / (Modal::ALL.len() + 2) as f32).min(62.0);
    let mut row =
        |index: usize, icon: Icon, label: &'static str, selected: bool, action: Action| {
            let start = rect.min + Vec2::new(8.0, 12.0 + index as f32 * stride);
            let bounds = Rect::from_min_size(start, Vec2::new(rect.width() - 16.0, stride - 6.0));
            if rail_button(ui, pal, bounds, icon, selected, label) {
                actions.push(action);
            }
        };
    for (index, &section) in Modal::ALL.iter().enumerate() {
        row(
            index,
            section_icon(section),
            if section == Modal::Files && vm.workspace().and_then(|w| w.incoming_file()).is_some() {
                text(lang, Key::FileWaitingHere)
            } else if section == Modal::Clip
                && vm.workspace().and_then(|w| w.link_review()).is_some()
            {
                text(lang, Key::ClipboardWithLink)
            } else {
                section.title(lang)
            },
            vm.modal == Some(section),
            Action::ToggleModal(section),
        );
    }
    row(
        Modal::ALL.len(),
        Icon::Appearance,
        text(lang, Key::Appearance),
        vm.appearance_open,
        Action::ToggleAppearance,
    );
    row(
        Modal::ALL.len() + 1,
        Icon::Audio,
        text(lang, Key::AudioPlayer),
        vm.audio_player.open,
        Action::OpenAudioPlayer,
    );
}

fn rail_button(
    ui: &mut egui::Ui,
    pal: &Palette,
    btn: Rect,
    icon: Icon,
    on: bool,
    title: &'static str,
) -> bool {
    let painter = ui.painter().clone();
    let response = ui
        .interact(btn, ui.id().with(("rail", icon as u8)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Button, ui.is_enabled(), on, title)
    });
    if response.clicked() {
        response.request_focus();
    }
    let hover = response.hovered() || response.has_focus();
    if on {
        painter.rect(
            btn,
            pal.rad_sm(),
            pal.accent_soft,
            Stroke::new(1.0, pal.accent),
            egui::StrokeKind::Inside,
        );
    } else if hover {
        painter.rect(
            btn,
            pal.rad_sm(),
            pal.bg2,
            pal.hairline(),
            egui::StrokeKind::Inside,
        );
    }
    let ink = if on {
        pal.accent_ink
    } else if hover {
        pal.ink
    } else {
        pal.ink2
    };
    let margin = if btn.width() >= 150.0 { 14.0 } else { 8.0 };
    widgets::paint_icon(
        &painter,
        icon,
        Pos2::new(btn.left() + margin + 10.0, btn.center().y),
        20.0,
        ink,
    );
    let x = btn.left() + margin + 30.0;
    let label = painter.layout(
        title.to_owned(),
        font(13.0, fam::sans_medium()),
        ink,
        btn.right() - x - margin,
    );
    painter.galley(
        Pos2::new(x, btn.center().y - label.size().y / 2.0),
        label,
        ink,
    );
    response.clicked()
}

/// Convenience for the sub-modules: a plain button that pushes `action` when clicked.
fn act(
    ui: &mut egui::Ui,
    pal: &Palette,
    label: &str,
    kind: Kind,
    enabled: bool,
    actions: &mut Vec<Action>,
    action: impl FnOnce() -> Action,
) -> egui::Response {
    let response = widgets::button(ui, pal, label, kind, enabled);
    if enabled && response.clicked() {
        actions.push(action());
    }
    response
}
