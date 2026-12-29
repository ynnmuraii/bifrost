//! The `eframe::App`: drain the client, fold what it said, draw the window, send what it asked.
//!
//! There is deliberately no decision in this file and none in [`crate::ui`]: an
//! [`Action`](crate::view_model::Action) produced by a widget is either a `GuiFrame` (handed
//! to [`GuiClient`](crate::view_model::GuiClient)) or a local change handed to the view model,
//! and the view model is where both are interpreted — [`Bridge`] is the one place that wires
//! them, so the same wiring runs in a test with no display.
//!
//! # Why this window costs nothing while it is idle
//!
//! * The renderer is `glow` (see the crate docs): no GPU device, no pipeline caches, and its
//!   resident size is the smallest of the two.
//! * eframe is reactive: a frame is drawn for an input event, for a repaint somebody asked
//!   for, and for nothing else. This file asks for exactly three things: a repaint when the
//!   client thread says something (`GuiClient::set_wake`), the one frame at which a pending
//!   request runs out (`ViewModel::next_wakeup`), and what `ui::draw` reports — 30 fps for the
//!   particle field, 1 Hz for a pairing countdown. The field asks for frames only while the
//!   window is visible *and* focused *and* the pointer is over the map, and stops as soon as
//!   the particles have settled where the pointer holds them.
//! * A minimised window asks for no timed frame at all.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::gui_settings::{self, Look};
use crate::ui::{self, Env, UiState};
use crate::view_model::{self, Bridge};

/// Distinct from closing the window: a paired exit event must not restart the tray.
pub(crate) static QUIT_DESKTOP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Size the GL surface before creating the window. Resizing only in the creation
/// callback can expose the unused part of the old back buffer on the first frame.
pub(crate) fn native_options(saved: Option<gui_settings::Placement>) -> eframe::NativeOptions {
    let (width, height, rgba) = bifrost_desktop::assets::icon_rgba();
    let initial = saved.map_or(crate::window::INITIAL, |p| p.size.map(f32::from));
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(initial)
            .with_min_inner_size(crate::window::MIN)
            .with_title(crate::TITLE)
            .with_app_id("bifrost")
            .with_icon(egui::IconData {
                rgba: rgba.to_vec(),
                width,
                height,
            }),
        ..Default::default()
    }
}

/// The window: the state that draws, and the client that talks to the core.
pub struct GuiApp {
    bridge: Bridge,
    ui: UiState,
    /// Where `gui.toml` is, when the configuration directory is known.
    look_file: Option<PathBuf>,
    /// The look as last written, so a file is written only when it changes.
    saved_look: Look,
    window: Option<gui_settings::Placement>,
    save_window_at: Option<Instant>,
    appearance: crate::system_look::Observer,
    /// The minimised flag `egui` reported last frame, so a change is logged exactly once.
    ///
    /// The other half of the diagnosis: a window that minimises *without* a
    /// «the window was asked to close» line above it was not this program's close handler.
    reported_minimized: Option<bool>,
    tray_check_due: Option<Instant>,
    updater: Option<crate::updater_runtime::Runtime>,
    file_picker: crate::file_picker::Picker,
    file_drag: crate::file_drag::Drag,
}

impl GuiApp {
    /// Wires the window up from the command line and opens the client thread.
    ///
    /// Every failure before the first frame — the directories, the endpoint, a broken
    /// `config.toml` — is carried into the view model and shown in the top bar, because a
    /// window that refuses to open cannot tell its user anything.
    pub(crate) fn new(
        cc: &eframe::CreationContext<'_>,
        boot: (view_model::ViewModel, view_model::GuiClient),
        updated: bool,
        login: bool,
    ) -> Self {
        let (mut view, client) = boot;
        ui::install_fonts(&cc.egui_ctx);
        // The client thread repaints the window when — and only when — it has something to say.
        let ctx = cc.egui_ctx.clone();
        client.set_wake(move || ctx.request_repaint());
        view.set_audio_art_wake(std::sync::Arc::new({
            let ctx = cc.egui_ctx.clone();
            move || ctx.request_repaint()
        }));
        let look_file = view
            .config
            .paths
            .as_ref()
            .map(|paths| gui_settings::path_in(paths.config_dir()));
        let window = view.look.window;
        if let Some(native) = cc.winit_window() {
            crate::window::restore(native, window);
        }
        let saved_look = view.look.clone();
        crate::audio::consume_navigation(&mut view, true);
        view.settings.autostart = crate::autostart::enabled();
        let start_core = should_start_core(view.config.config_was_missing, updated, login);
        let updater = crate::updater_runtime::Runtime::new(&mut view);
        let mut bridge = Bridge::new(view, client);
        if start_core {
            bridge.dispatch(view_model::Action::StartCore, Instant::now());
        }
        GuiApp {
            bridge,
            ui: UiState::new(Instant::now()),
            file_picker: Default::default(),
            file_drag: Default::default(),
            look_file,
            saved_look,
            window,
            save_window_at: None,
            appearance: crate::system_look::Observer::new(&cc.egui_ctx),
            reported_minimized: None,
            tray_check_due: None,
            updater,
        }
    }

    fn pump(&mut self, ctx: &egui::Context) -> bool {
        let arrived = self.bridge.pump();
        if self.bridge.view().settings.quit_desktop {
            QUIT_DESKTOP.store(true, std::sync::atomic::Ordering::Release);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        arrived
    }

    fn remember_window(&mut self, ctx: &egui::Context, now: Instant) {
        let current = crate::window::observe(ctx, self.window);
        if self.window != current {
            self.window = current;
            self.save_window_at = Some(now + Duration::from_millis(350));
        }
        if let Some(when) = self.save_window_at {
            if when <= now {
                self.bridge.view_mut().look.window = self.window;
                self.save_window_at = None;
            } else {
                ctx.request_repaint_after(when - now);
            }
        }
    }

    /// Writes `gui.toml` when the look changed.
    fn save_look(&mut self) {
        let look = &self.bridge.view().look;
        if look == &self.saved_look {
            return;
        }
        self.saved_look = look.clone();
        if let Some(file) = &self.look_file {
            // A look that cannot be remembered is not worth an error dialog.
            let _ = gui_settings::save(file, look);
        }
    }
}

impl eframe::App for GuiApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().visible()) == Some(false) {
            // eframe skips `ui` for hidden windows. Drain core events there too,
            // or a tray exit can leave a hidden window and a blocked IPC reader.
            self.pump(ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.bridge.view_mut().look.window = self.window;
        self.save_look();
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Root UI paints an opaque background; transparent popup corners must stay clear.
        [0.0; 4]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        use crate::view_model::files::Edit;
        if let Some(result) = self.file_picker.poll() {
            self.bridge.view_mut().file_picker_returned(result);
        }
        self.ui.drop_position = if ui.input(|i| !i.raw.dropped_files.is_empty()) {
            frame.winit_window().and_then(|w| {
                let origin = w.inner_position().ok()?;
                let [x, y] = bifrost_desktop::cursor_position()?;
                Some(
                    egui::pos2((x - origin.x) as f32, (y - origin.y) as f32)
                        / ui.ctx().pixels_per_point(),
                )
            })
        } else {
            None
        };
        let now = Instant::now();
        self.remember_window(ui.ctx(), now);
        let arrived = self.pump(ui.ctx());
        if self.bridge.view().settings.quit_desktop {
            return;
        }
        let view = self.bridge.view_mut();
        view.settings.system_reduced_motion = self.appearance.apply(ui.ctx(), &mut view.look);
        if crate::audio::NAVIGATION_WAKE.swap(false, std::sync::atomic::Ordering::AcqRel) {
            crate::audio::consume_navigation(self.bridge.view_mut(), false);
        }
        self.bridge.view_mut().tick(now);
        if self.bridge.view_mut().drain_artwork() {
            ui.ctx().request_repaint();
        }
        if let Some(updater) = &mut self.updater {
            updater.tick(&mut self.bridge, ui.ctx());
        }
        let close_requested = ui.ctx().input(|input| input.viewport().close_requested());
        if close_requested && self.bridge.view().audio.gui_ptt_held {
            self.bridge.dispatch(
                view_model::Action::Audio(crate::audio::AudioAction::SetPtt(false)),
                now,
            );
        }
        if close_requested
            && !crate::updater_runtime::RESTART.load(std::sync::atomic::Ordering::Acquire)
        {
            // The one place this window is asked to go away, and the one place it decides
            // what "away" means. The origin is the OS (the X, Alt+F4, a taskbar close, a
            // shutdown). Whole-desktop exit is handled separately above.
            // Logged at INFO because it is rare and because an owner
            // once reported the window minimising on «Открыть окно сопряжения» with a
            // collapsed dock, and the file has to answer that next time.
            let tray_ready = bifrost_desktop::tray_is_ready().unwrap_or(false);
            let decision = close_decision(tray_ready);
            tracing::info!(
                origin = "a native close request (the title bar's X, Alt+F4, a taskbar close)",
                tray_ready,
                ?decision,
                pairing_visible = self.bridge.view().pairing.expanded,
                modal = ?self.bridge.view().modal,
                "the window was asked to close"
            );
            if decision == Close::Minimize {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }

        let (focused, minimized) = ui.ctx().input(|input| {
            let viewport = input.viewport();
            (viewport.focused, viewport.minimized)
        });
        let minimized = minimized == Some(true);
        if !minimized && self.bridge.view().modal == Some(view_model::Modal::Settings) {
            if self.tray_check_due.is_none_or(|due| now >= due) {
                self.bridge.view_mut().settings.tray_warning =
                    match bifrost_desktop::tray_is_ready() {
                        Ok(true) => None,
                        Ok(false) => Some(ui_text::Key::TrayMissing),
                        Err(_) => Some(ui_text::Key::TrayUnknown),
                    };
                self.tray_check_due = Some(now + Duration::from_secs(2));
            }
            if let Some(due) = self.tray_check_due {
                ui.ctx()
                    .request_repaint_after(due.saturating_duration_since(now));
            }
        } else {
            self.tray_check_due = None;
        }
        if self.bridge.view().audio.gui_ptt_held
            && (focused != Some(true)
                || minimized
                || self.bridge.view().modal != Some(view_model::Modal::Audio))
        {
            self.bridge.dispatch(
                view_model::Action::Audio(crate::audio::AudioAction::SetPtt(false)),
                now,
            );
        }
        if self.reported_minimized != Some(minimized) {
            self.reported_minimized = Some(minimized);
            // Above, the close handler says when *this program* minimised the window. A
            // minimisation with no such line before it was the OS's own idea (or the window
            // manager's), which is what an owner's report of "it minimised by itself" has to
            // be told apart from.
            tracing::info!(minimized, focused = ?focused, "the window's minimised state changed");
        }
        let env = Env {
            now,
            // Animate only when the viewport positively reports focus and is not minimized.
            animate: !minimized && focused == Some(true),
        };
        let audio_actions = {
            let view = self.bridge.view_mut();
            let (theme, lang) = (view.look.theme, view.look.language);
            let mode = view.audio.player_mode(view.connection.is_connected());
            ui::audio_player::viewport(
                ui.ctx(),
                &mut view.audio_player,
                &mut view.look.player,
                theme,
                lang,
                mode,
            )
        };
        let audio_acted = !audio_actions.is_empty();
        for action in audio_actions {
            if matches!(action, crate::audio_player::AudioPlayerAction::OpenSettings) {
                ui.ctx().send_viewport_cmd_to(
                    egui::ViewportId::ROOT,
                    egui::ViewportCommand::Minimized(false),
                );
                ui.ctx()
                    .send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Focus);
            }
            self.bridge.dispatch(
                view_model::Action::Audio(crate::audio::AudioAction::Player(action)),
                now,
            );
        }
        let output = ui::draw(ui, self.bridge.view(), &mut self.ui, env);

        let acted = audio_acted || !output.actions.is_empty();
        for action in output.actions {
            match action {
                view_model::Action::Update(update) => {
                    if let Some(updater) = &mut self.updater {
                        updater.action(update, &mut self.bridge, ui.ctx());
                    }
                }
                view_model::Action::File(Edit::Choose) => {
                    self.bridge.dispatch(action, now);
                    let title =
                        ui_text::text(self.bridge.view().look.language, ui_text::Key::ChooseFile);
                    if let Err(key) = self.file_picker.start(frame, ui.ctx(), title) {
                        self.bridge.view_mut().file_picker_returned(Err(key));
                    }
                }
                view_model::Action::File(Edit::Drag(id)) => {
                    self.file_drag
                        .start(frame, ui.ctx(), self.bridge.view_mut(), id)
                }
                view_model::Action::File(Edit::OpenFolder) => {
                    crate::file_picker::open_folder(self.bridge.view_mut())
                }
                _ => self.bridge.dispatch(action, now),
            }
        }
        #[cfg(target_os = "linux")]
        self.file_drag.poll(self.bridge.view_mut());
        self.save_look();
        // What an action changed is drawn by the next frame; an arrival was folded after the
        // widgets that show it were laid out.
        if acted || arrived {
            ui.ctx().request_repaint();
        }
        if minimized {
            return;
        }
        let pending = self.bridge.view().next_wakeup(now);
        let wanted: Option<Duration> = match (output.repaint_after, pending) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(after) = wanted {
            ui.ctx().request_repaint_after(after);
        }
    }
}

/// What a close request of the window does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Close {
    /// The window goes; the tray icon stays as the way back.
    Quit,
    /// There is no tray icon: closing would leave the user with no window and no icon, so the
    /// window only goes to the taskbar.
    Minimize,
}

pub(crate) fn close_decision(tray_ready: bool) -> Close {
    if tray_ready {
        Close::Quit
    } else {
        Close::Minimize
    }
}

fn should_start_core(config_was_missing: bool, updated: bool, login: bool) -> bool {
    config_was_missing || updated || login
}

#[cfg(test)]
mod close_tests {
    use super::*;

    #[test]
    fn a_window_is_not_closed_into_nothing() {
        assert_eq!(close_decision(true), Close::Quit);
        assert_eq!(close_decision(false), Close::Minimize);
    }

    #[test]
    fn login_starts_core_but_manual_launch_preserves_a_stopped_core() {
        assert!(should_start_core(false, false, true));
        assert!(!should_start_core(false, false, false));
        assert!(should_start_core(true, false, false));
        assert!(should_start_core(false, true, false));
    }
}
