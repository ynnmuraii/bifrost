//! `bifrost-gui` — the Bifrost window: one binary, no web runtime.
//!
//! # Why eframe/egui with glow
//!
//! Pure Rust, one binary, no webview and no web runtime: the window is the same kind of
//! program as `bifrost-core`, built by the same toolchain for Windows, X11 and Wayland. The
//! renderer is `glow` (OpenGL, libraries loaded at runtime, no system `-dev` packages on
//! Linux) and not `wgpu`, because this window is open all day and mostly idle: glow creates no
//! GPU device, no pipeline or shader caches and no staging belts, so its resident size is a
//! fraction of wgpu's, and with eframe's reactive loop an idle frame costs nothing at all
//! (`docs/design` of the UI and the measurements in the build report).
//!
//! # Responsibility
//!
//! `docs/03-architecture.md`, «GUI (NFR)» and the `bifrost-gui` row of the responsibility table:
//! the window shows *where input goes*, who owns it, what this machine can and cannot do,
//! and it is the only place a human pairs two computers or edits the layout document. It has
//! no path to the FSM, the network or the input devices — everything it does is a `GuiFrame`
//! on the local channel (`crate::view_model`), and closing it does not touch a running
//! session.
//!
//! # Layout of the crate
//!
//! * [`view_model`] — all state and all decisions, with no `egui` type in sight, so
//!   `cargo test -p bifrost-gui` never needs a display or a GPU; [`view_model::layout`] is the
//!   map's model on top of [`map`].
//! * [`map`] — the geometry of «Карта мониторов»: placement, snapping, links; pure functions.
//! * [`gui_settings`] — the theme and background, in the GUI's own `gui.toml`.
//! * [`ui`] — the window of the mockup: widgets in, [`view_model::Action`]s out.
//! * [`app`] — the `eframe::App` that glues the two together and decides when to repaint.

#![forbid(unsafe_code)]

pub use protocol::app_version;
pub use ui_text;

pub mod app;
pub mod audio;
pub mod audio_path;
pub mod audio_player;
pub mod audio_wire;
pub mod autostart;
mod core_exit;
mod file_drag;
mod file_picker;
pub mod gui_settings;
pub mod headless_update;
pub mod map;
mod quick;
mod quiet;
mod system_look;
pub mod ui;
pub mod updater;
pub mod updater_runtime;
pub mod view_model;
mod window;

// The tests draw the screens with the very same `egui` the window uses, so the version is
// re-exported instead of being repeated in `[dev-dependencies]` (where it could drift).
pub use eframe::egui;

/// The window's title, used by the binary and by the tests: the product name the owner
/// reads in the title bar and in the taskbar. (The top bar draws the wordmark
/// `BIFROST`, in the logo's pixel style.)
pub const TITLE: &str = "Bifrost";

/// Opens the window and returns when it is closed. This is the `gui` role of the one
/// `bifrost` executable (`apps/bifrost`); `args` is argv after the program name and
/// after the `gui` token. Start the client and resolve the window settings before
/// creating the native surface so the first frame uses the saved geometry.
pub fn run_gui(mut args: Vec<String>) -> std::process::ExitCode {
    let (startup, no_tray) = startup_flags(&mut args);
    let paths = view_model::CliArgs::parse(&args);
    if startup == Startup::Clipboard {
        return quick::run(paths);
    }
    init_logging(&paths);
    let tray_args: Vec<std::ffi::OsString> = paths.flags().into_iter().map(Into::into).collect();
    let login = if startup == Startup::Login && !no_tray {
        match quiet::start(&paths, &tray_args) {
            quiet::Outcome::Background => return std::process::ExitCode::SUCCESS,
            quiet::Outcome::Window { start_core } => start_core,
        }
    } else {
        startup == Startup::Login
    };
    let instance = match bifrost_desktop::acquire(bifrost_desktop::Role::Gui) {
        Ok(bifrost_desktop::InstanceOutcome::Started(instance)) => instance,
        Ok(bifrost_desktop::InstanceOutcome::Existing) => {
            // `acquire` has just signalled the window that already exists to show itself.
            tracing::info!(
                origin = "single-instance show signal",
                "another Bifrost window is running: it was asked to show itself"
            );
            return std::process::ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("bifrost gui: single instance: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    // The tray is started with the window, not after it closes: by the time the user closes the
    // window the icon is normally there, and the close handler (`app::close_decision`) can
    // refuse to leave the user with neither.
    if !no_tray && !bifrost_desktop::tray_is_ready().unwrap_or(false) {
        let tray_args = tray_args.clone();
        let _ = std::thread::Builder::new()
            .name("bifrost-tray-start".into())
            .spawn(move || {
                if let Err(error) =
                    bifrost_desktop::start_tray(&tray_args, bifrost_desktop::TRAY_START_TIMEOUT)
                {
                    eprintln!("bifrost gui: tray: {error}");
                }
            });
    }
    let (mut view, client) = view_model::boot(paths);
    if let Some(paths) = &view.config.paths {
        view.look = gui_settings::load(&gui_settings::path_in(paths.config_dir()));
    }
    let options = app::native_options(view.look.window);
    let result = eframe::run_native(
        TITLE,
        options,
        Box::new(|cc| {
            let ctx = cc.egui_ctx.clone();
            instance.set_show_handler(move || {
                audio::NAVIGATION_WAKE.store(true, std::sync::atomic::Ordering::Release);
                tracing::info!(
                    origin = "show signal (tray «Открыть Bifrost», or a second launch)",
                    "showing the window"
                );
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
            })?;
            Ok(Box::new(app::GuiApp::new(
                cc,
                (view, client),
                startup == Startup::Updated,
                login,
            )))
        }),
    );
    if updater_runtime::RESTART.load(std::sync::atomic::Ordering::Acquire) {
        // Release the GUI instance lock before starting (or exec-ing) its replacement.
        drop(instance);
        return match updater_runtime::restart(&args) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("bifrost restart: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    match result {
        Ok(()) => {
            // The close handler only lets the window go while the icon is up; this covers a
            // tray that died in between.
            if !no_tray
                && !app::QUIT_DESKTOP.load(std::sync::atomic::Ordering::Acquire)
                && !bifrost_desktop::tray_is_ready().unwrap_or(false)
            {
                if let Err(error) =
                    bifrost_desktop::start_tray(&tray_args, bifrost_desktop::TRAY_START_TIMEOUT)
                {
                    eprintln!("bifrost gui: tray: {error}");
                }
            }
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            // No console in this role on Windows; the message is for a terminal launch.
            eprintln!("bifrost gui: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// The window's own log: `<state>/logs/bifrost-gui.log`, rotating as the daemon's does.
///
/// On Windows this role is a `windows_subsystem = "windows"` program with no console, so
/// neither `eprintln!` nor a stderr layer reaches anybody: a person asking "why did the window
/// do that?" has to be able to open a file. The one thing the window does to its own window —
/// a close request answered with a minimisation rather than an exit (`app::close_decision`) —
/// is exactly such a question, and its origin was unknown the last time the owner reported it.
///
/// The level and the rotation are `config.toml`'s `[log]` section, read here as the daemon
/// reads it, so one file of settings covers both roles; `BIFROST_LOG` overrides either. A host
/// whose directories cannot be resolved, or whose log directory cannot be opened, keeps
/// stderr alone rather than refusing to open a window.
fn init_logging(args: &view_model::CliArgs) {
    use std::io::IsTerminal;

    let paths = args.resolve().ok();
    let configured = paths
        .as_ref()
        .and_then(|paths| std::fs::read_to_string(paths.config_file()).ok())
        .and_then(|text| config::Config::from_str(&text).ok());
    let level = configured
        .as_ref()
        .map(|config| match config.log.level {
            config::LogLevel::Trace => "trace",
            config::LogLevel::Debug => "debug",
            config::LogLevel::Info => "info",
            config::LogLevel::Warn => "warn",
            config::LogLevel::Error => "error",
        })
        .unwrap_or("info");
    let (max_file_mb, max_files) = configured
        .as_ref()
        .map(|config| (config.log.max_file_mb, config.log.max_files))
        .unwrap_or((5, 5));
    let sink = paths.as_ref().and_then(|paths| {
        logging::file_sink(&paths.logs_dir(), "bifrost-gui", max_file_mb, max_files)
    });
    let filter = tracing_subscriber::EnvFilter::try_from_env("BIFROST_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level));
    // The same rule as core and the agent: colour belongs to a stderr terminal, never to the
    // file (`logging::subscriber`), whose reader is a person or a parser.
    logging::init(
        filter,
        sink.clone().map(logging::file_writer),
        std::io::stderr().is_terminal(),
    );
    if let Some(sink) = sink {
        if let Ok(path) = sink.lock().map(|file| file.path().to_path_buf()) {
            tracing::info!(path = %path.display(), "logging to the state directory");
        }
    }
    // The app-directory move runs before any subscriber exists (the window has no
    // console), so its warnings are replayed here, into the window's own log.
    config::relocate::log_last_report();
}

#[cfg(test)]
mod tests {
    /// The owner reads the product name in the title bar and in the taskbar.
    #[test]
    fn the_window_title_is_the_product_name() {
        assert_eq!(super::TITLE, "Bifrost");
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Startup {
    Window,
    Login,
    Updated,
    Clipboard,
}

fn startup_flags(args: &mut Vec<String>) -> (Startup, bool) {
    let mut no_tray = false;
    let mut clipboard = false;
    let mut updated = false;
    let mut background = false;
    let mut value = false;
    args.retain(|arg| {
        if std::mem::take(&mut value) {
            return true;
        }
        match arg.as_str() {
            "--updated" => updated = true,
            "--login" | "--tray" => background = true,
            "--no-tray" => {
                // Keep the flag on GUI restarts. Only path flags reach the core.
                no_tray = true;
                return true;
            }
            "--clipboard" => clipboard = true,
            other => {
                value = config::PATH_FLAGS.contains(&other);
                return true;
            }
        }
        false
    });
    let startup = if updated {
        Startup::Updated
    } else if background {
        Startup::Login
    } else if clipboard {
        Startup::Clipboard
    } else {
        Startup::Window
    };
    (startup, no_tray)
}

#[cfg(test)]
mod startup_tests {
    use super::Startup;

    #[test]
    fn no_tray_persists_only_for_the_window_and_never_consumes_a_path() {
        let mut args = vec!["--root".into(), "--no-tray".into()];
        assert_eq!(super::startup_flags(&mut args), (Startup::Window, false));
        args.extend(["--no-tray".into(), "--login".into()]);
        assert_eq!(super::startup_flags(&mut args), (Startup::Login, true));
        assert_eq!(
            config::CliPaths::parse(&args).flags(),
            ["--root", "--no-tray"]
        );
        args.push("--updated".into());
        assert_eq!(super::startup_flags(&mut args), (Startup::Updated, true));
    }

    #[test]
    fn quiet_flags_never_eat_a_path_or_hide_an_update_restart() {
        let mut path = vec!["--root".into(), "--tray".into()];
        assert_eq!(super::startup_flags(&mut path), (Startup::Window, false));
        assert_eq!(path, ["--root", "--tray"]);
        let mut args = vec!["--tray".into(), "--root=office".into()];
        assert_eq!(super::startup_flags(&mut args), (Startup::Login, false));
        assert_eq!(args, ["--root=office"]);
        args.extend(["--login".into(), "--updated".into()]);
        assert_eq!(super::startup_flags(&mut args), (Startup::Updated, false));
        assert_eq!(args, ["--root=office"]);
    }

    #[test]
    fn panel_is_an_explicit_role_not_a_path_component_or_login_window() {
        let mut args = vec!["--root".into(), "--clipboard".into()];
        assert_eq!(super::startup_flags(&mut args), (Startup::Window, false));
        args.push("--clipboard".into());
        assert_eq!(super::startup_flags(&mut args), (Startup::Clipboard, false));
        assert_eq!(args, ["--root", "--clipboard"]);
        args.extend(["--login".into(), "--clipboard".into()]);
        assert_eq!(super::startup_flags(&mut args), (Startup::Login, false));
    }

    #[test]
    fn login_is_explicit_and_not_forwarded_to_restarts() {
        let mut manual = vec!["--root".into(), "scratch folder".into()];
        assert_eq!(super::startup_flags(&mut manual), (Startup::Window, false));
        let mut login = vec!["--login".into(), "--root".into(), "scratch folder".into()];
        assert_eq!(super::startup_flags(&mut login), (Startup::Login, false));
        assert_eq!(login, manual);
        login.push("--updated".into());
        assert_eq!(super::startup_flags(&mut login), (Startup::Updated, false));
        assert_eq!(login, manual);
    }
}
