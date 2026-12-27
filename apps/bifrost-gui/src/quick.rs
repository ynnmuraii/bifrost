//! A transient local history view. Never starts the service or the tray, never
//! writes window settings, and never injects a paste into an arbitrary window.

use std::process::ExitCode;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Instant;

use bifrost_desktop::{acquire_clipboard, InstanceOutcome};
use eframe::egui;
use ui_text::{text, Key};

use crate::{
    app, gui_settings, system_look, ui,
    view_model::{self, Bridge, CliArgs},
    window,
};

pub(crate) fn run(args: CliArgs) -> ExitCode {
    let guard = match acquire_clipboard() {
        Ok(InstanceOutcome::Started(guard)) => guard,
        Ok(InstanceOutcome::Existing) => return ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bifrost clipboard: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (mut view, client) = view_model::boot(args);
    if let Some(paths) = &view.config.paths {
        view.look = gui_settings::load(&gui_settings::path_in(paths.config_dir()));
    }
    let mut options = app::native_options(None);
    options.viewport = options
        .viewport
        .with_inner_size(window::PANEL_SIZE)
        .with_min_inner_size([340., 240.])
        .with_title(format!(
            "{} · {}",
            crate::TITLE,
            text(view.look.language, Key::QuickClipboard)
        ))
        .with_app_id("bifrost-clipboard")
        .with_active(true)
        .with_decorations(false)
        .with_resizable(false)
        .with_taskbar(false)
        .with_window_level(egui::WindowLevel::AlwaysOnTop);
    let result = eframe::run_native(
        "Bifrost Clipboard",
        options,
        Box::new(|cc| {
            if let Some(window) = cc.winit_window() {
                window::position_panel(window);
            }
            ui::install_fonts(&cc.egui_ctx);
            let ctx = cc.egui_ctx.clone();
            client.set_wake(move || ctx.request_repaint());
            let reopen = Arc::new(AtomicBool::new(false));
            let again = Arc::clone(&reopen);
            let ctx = cc.egui_ctx.clone();
            guard.set_show_handler(move || {
                again.store(true, Ordering::Release);
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
            })?;
            Ok(Box::new(Panel {
                bridge: Bridge::new(view, client),
                history: Default::default(),
                appearance: system_look::Observer::new(&cc.egui_ctx),
                applied: None,
                reopen,
                focused: false,
                loaded: false,
            }))
        }),
    );
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bifrost clipboard: {error}");
            ExitCode::FAILURE
        }
    }
}

struct Panel {
    bridge: Bridge,
    history: ui::clipboard::HistoryPanel,
    appearance: system_look::Observer,
    applied: Option<(gui_settings::Theme, bool)>,
    reopen: Arc<AtomicBool>,
    focused: bool,
    loaded: bool,
}

impl eframe::App for Panel {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.bridge.pump_for(true);
        if self.bridge.view().settings.quit_desktop || self.bridge.view().clipboard_copy_confirmed {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.reopen.swap(false, Ordering::AcqRel) {
            self.focused = false;
            if let Some(window) = frame.winit_window() {
                window::position_panel(window);
            }
            self.history.focus();
        }
        let focused = ctx.input(|input| input.viewport().focused);
        if self.focused && focused == Some(false) {
            self.history.clear(&ctx);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.focused |= focused == Some(true);
        let now = Instant::now();
        let vm = self.bridge.view_mut();
        vm.tick(now);
        vm.settings.system_reduced_motion = self.appearance.apply(&ctx, &mut vm.look);
        let current = (vm.look.theme, vm.reduces_motion());
        let pal = ui::Palette::of(vm.look.theme);
        if self.applied != Some(current) {
            ui::apply_theme(&ctx, &pal, current.1);
            self.applied = Some(current);
        }
        if !self.loaded && !vm.clipboard_history.is_empty() {
            self.history.focus();
            self.loaded = true;
        }
        let mut actions = Vec::new();
        if self.history.panel(ui, &pal, vm, &mut actions) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if !actions.is_empty() {
            for action in actions {
                self.bridge.dispatch(action, now);
            }
            ui.ctx().request_repaint();
        }
        if let Some(when) = self.bridge.view().next_wakeup(now) {
            ui.ctx().request_repaint_after(when);
        }
    }
}
