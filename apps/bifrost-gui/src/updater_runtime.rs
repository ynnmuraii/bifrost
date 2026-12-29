//! Background jobs and the orderly hand-off to the newly verified executable.
use crate::updater::{self, Action, State};
use crate::view_model::{self, Bridge, Modal};
use eframe::egui;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use ui_text::{fill, Key};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Notice<'a> {
    Empty,
    RestartGui,
    RestartCore,
    Remote {
        requester: &'a str,
        version: &'a str,
        detail: &'a str,
    },
    Other(&'a str),
}

impl<'a> Notice<'a> {
    pub(crate) fn parse(value: &'a str) -> Self {
        if value.is_empty() {
            Self::Empty
        } else if value.starts_with("restart-gui-core:") {
            Self::RestartCore
        } else if value.starts_with("restart-gui:") {
            Self::RestartGui
        } else {
            let mut fields = value.splitn(4, '\t');
            if fields.next() == Some("remote-update") {
                if let (Some(requester), Some(version), Some(detail)) =
                    (fields.next(), fields.next(), fields.next())
                {
                    return Self::Remote {
                        requester,
                        version,
                        detail,
                    };
                }
            }
            Self::Other(value)
        }
    }

    pub(crate) fn visible(&self) -> bool {
        !matches!(self, Self::Empty | Self::RestartGui | Self::RestartCore)
    }
}

pub(crate) fn active_update_rows(status: &protocol::ipc::Status) -> bool {
    status.update_nodes.iter().any(|row| {
        matches!(
            row.status.as_str(),
            "pending" | "downloading" | "restarting"
        )
    })
}

pub(crate) static RESTART: AtomicBool = AtomicBool::new(false);
static START_CORE: AtomicBool = AtomicBool::new(true);
static TARGET: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
enum Event {
    Checked(Result<updater::Release, String>, bool),
    Progress(u64, Option<u64>),
    Installed(Result<std::fs::File, String>),
}
#[derive(Default)]
pub(crate) enum CoreHandoff {
    #[default]
    Idle,
    Waiting {
        since: Instant,
        reconnected: bool,
    },
    Ready,
    Abandoned,
}

#[derive(Debug, PartialEq, Eq)]
enum CoreDecision {
    Hold,
    Waiting,
    Restart,
    TimedOut,
}

impl CoreHandoff {
    const TIMEOUT: Duration = Duration::from_secs(30);

    pub(crate) fn connected(&mut self) {
        if let Self::Waiting { reconnected, .. } = self {
            *reconnected = true;
        }
    }

    pub(crate) fn observe(&mut self, notice: &str, now: Instant) {
        match (&*self, Notice::parse(notice)) {
            (Self::Idle, Notice::RestartCore) => {
                *self = Self::Waiting {
                    since: now,
                    reconnected: false,
                };
            }
            // exec preserves the PID on Unix. A status on a new channel, not
            // disappearance of one notice or the old PID, confirms the restart.
            (
                Self::Waiting {
                    since,
                    reconnected: true,
                },
                Notice::Empty,
            ) if now.saturating_duration_since(*since) <= Self::TIMEOUT => {
                *self = Self::Ready;
            }
            (Self::Abandoned, Notice::Empty) => *self = Self::Idle,
            _ => {}
        }
    }

    fn step(&mut self, now: Instant) -> CoreDecision {
        match self {
            Self::Ready => {
                *self = Self::Idle;
                CoreDecision::Restart
            }
            Self::Waiting { since, .. }
                if now.saturating_duration_since(*since) >= Self::TIMEOUT =>
            {
                *self = Self::Abandoned;
                CoreDecision::TimedOut
            }
            Self::Waiting { .. } => CoreDecision::Waiting,
            _ => CoreDecision::Hold,
        }
    }
}

pub(crate) struct Runtime {
    startup: Option<Instant>,
    sender: mpsc::Sender<Event>,
    receiver: mpsc::Receiver<Event>,
    stopping: Option<crate::core_exit::Wait>,
    busy: bool,
    install_lock: Option<std::fs::File>,
    coordinator_due: Instant,
}
impl Runtime {
    // Only a window with a restart target may register as the core's coordinator
    // or act on restart notices. A different installation may share the same IPC.
    pub fn new(view: &mut view_model::ViewModel) -> Option<Self> {
        let (exe, _) = match bifrost_desktop::update::installation() {
            Ok(installation) => installation,
            Err(detail) => {
                view.update = State::Unavailable(detail);
                return None;
            }
        };
        updater::clean_old(&exe);
        let _ = TARGET.set(exe);
        let (sender, receiver) = mpsc::channel();
        Some(Self {
            startup: Some(Instant::now() + Duration::from_secs(3)),
            sender,
            receiver,
            stopping: None,
            busy: false,
            install_lock: None,
            coordinator_due: Instant::now(),
        })
    }
    fn check(&mut self, ctx: &egui::Context, manual: bool) {
        if self.busy {
            return;
        }
        self.busy = true;
        let sender = self.sender.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(Event::Checked(updater::check(), manual));
            ctx.request_repaint();
        });
    }
    pub fn action(&mut self, action: Action, bridge: &mut Bridge, ctx: &egui::Context) {
        let mesh_busy = bridge
            .view()
            .status
            .as_ref()
            .is_some_and(active_update_rows);
        if mesh_busy
            && matches!(
                action,
                Action::Install | Action::InstallAll | Action::Confirm | Action::ConfirmAll
            )
        {
            return;
        }
        match action {
            Action::ConfirmAll => {
                let view = bridge.view_mut();
                view.update_confirm = true;
                view.update_all_confirm = true;
                view.modal = Some(Modal::Settings);
            }
            Action::InstallAll => {
                if self.busy {
                    return;
                }
                if let Some(release) = &bridge.view().checked_release {
                    if let Ok(version) = release.version() {
                        bridge.dispatch(
                            view_model::Action::UpdateAll(version.to_string()),
                            Instant::now(),
                        );
                        bridge.view_mut().update_confirm = false;
                        bridge.view_mut().update_all_confirm = false;
                    }
                }
            }
            Action::Check => {
                self.startup = None;
                if !self.busy {
                    bridge.view_mut().update = State::Checking;
                    self.check(ctx, true);
                }
            }
            Action::Startup(enabled) => bridge.view_mut().look.check_updates = enabled,
            Action::Later => bridge.view_mut().update_notice = false,
            Action::Skip => {
                let view = bridge.view_mut();
                if let State::Available(release) = &view.update {
                    if let Ok(v) = release.version() {
                        view.look.skipped_update = Some([v.major, v.minor, v.patch]);
                    }
                }
                view.update_notice = false;
            }
            Action::Confirm => {
                let view = bridge.view_mut();
                view.update_notice = false;
                view.update_all_confirm = false;
                view.update_confirm = true;
                view.modal = Some(Modal::Settings);
            }
            Action::Cancel => {
                bridge.view_mut().update_confirm = false;
                bridge.view_mut().update_all_confirm = false;
            }
            Action::Install => {
                if self.busy {
                    return;
                }
                let State::Available(release) = &bridge.view().update else {
                    return;
                };
                let release = release.clone();
                let lang = bridge.view().look.language;
                let exe = match bifrost_desktop::update::installation() {
                    Ok((exe, _)) => exe,
                    Err(detail) => {
                        let view = bridge.view_mut();
                        view.update_confirm = false;
                        view.update = State::Unavailable(detail);
                        return;
                    }
                };
                let sender = self.sender.clone();
                let ctx = ctx.clone();
                self.busy = true;
                bridge.view_mut().update_confirm = false;
                bridge.view_mut().update = State::Downloading {
                    received: 0,
                    total: None,
                };
                std::thread::spawn(move || {
                    let result = (|| {
                        // The only way to the lock: a package-managed install is refused here,
                        // before `prepare` reaches the network and before `replace` stages a file.
                        let lock = updater::begin_install(&exe)?;
                        let bytes = updater::prepare(&release, &mut |received, total| {
                            let _ = sender.send(Event::Progress(received, total));
                            ctx.request_repaint();
                        })?;
                        // Keep the process lock through the orderly restart handoff.
                        updater::replace(&exe, &bytes).map_err(|error| {
                            if error.kind() == std::io::ErrorKind::PermissionDenied {
                                fill(
                                    lang,
                                    Key::UpdateNoPermission,
                                    &[&exe.parent().unwrap_or(&exe).display().to_string()],
                                )
                            } else {
                                error.to_string()
                            }
                        })?;
                        Ok(lock)
                    })();
                    let _ = sender.send(Event::Installed(result));
                    ctx.request_repaint();
                });
            }
        }
    }
    pub fn tick(&mut self, bridge: &mut Bridge, ctx: &egui::Context) {
        let now = Instant::now();
        if now >= self.coordinator_due {
            bridge.dispatch(
                view_model::Action::RegisterUpdateCoordinator(std::process::id()),
                now,
            );
            self.coordinator_due = now + Duration::from_secs(5);
        }
        ctx.request_repaint_after(self.coordinator_due.saturating_duration_since(now));
        let notice = bridge
            .view()
            .status
            .as_ref()
            .map(|s| Notice::parse(&s.update_notice));
        let restart_gui = matches!(notice, Some(Notice::RestartGui));
        match bridge.update_handoff.step(now) {
            CoreDecision::Hold => {}
            CoreDecision::Waiting => {
                self.busy = true;
                bridge.view_mut().update = State::Restarting;
            }
            CoreDecision::Restart => {
                START_CORE.store(false, Ordering::Release);
                RESTART.store(true, Ordering::Release);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            CoreDecision::TimedOut => {
                self.busy = false;
                let lang = bridge.view().look.language;
                bridge.view_mut().update =
                    State::Error(ui_text::text(lang, Key::UpdateCoreTimeout).into());
            }
        }
        if self.stopping.is_none() && restart_gui {
            let paths = bridge.view().config.paths.clone();
            let pid = bridge.view().core.as_ref().and_then(|core| core.pid);
            if let Some(paths) = paths {
                match crate::core_exit::Wait::new(&paths, pid, now) {
                    Ok(wait) => {
                        let _ = bifrost_desktop::stop_tray();
                        self.stopping = Some(wait);
                        self.busy = true;
                        bridge.view_mut().update = State::Restarting;
                    }
                    Err(error) => bridge.view_mut().update = State::Error(error),
                }
            }
        }
        if let Some(startup) = self.startup {
            if now >= startup {
                self.startup = None;
                if bridge.view().look.check_updates {
                    self.check(ctx, false);
                }
            } else {
                ctx.request_repaint_after(startup - now);
            }
        }
        for event in self.receiver.try_iter() {
            match event {
                Event::Checked(result, manual) => {
                    self.busy = false;
                    let view = bridge.view_mut();
                    let result = result.and_then(|release| {
                        view.checked_release = Some(release.clone());
                        updater::offer(
                            &release,
                            protocol::app_version(),
                            view.look.skipped_update,
                            manual,
                        )
                        .map(|offer| {
                            if offer {
                                State::Available(release)
                            } else {
                                State::Current
                            }
                        })
                    });
                    match result {
                        Ok(state) => {
                            tracing::info!(
                                manual,
                                current_version = protocol::app_version(),
                                update_available = matches!(state, State::Available(_)),
                                "release update check completed"
                            );
                            view.update_notice = !manual && matches!(state, State::Available(_));
                            view.update = state;
                        }
                        Err(error) if manual => {
                            view.update = State::Error(view_model::short_error(&error))
                        }
                        Err(_) => {}
                    }
                }
                Event::Progress(received, total) => {
                    bridge.view_mut().update = State::Downloading { received, total }
                }
                Event::Installed(Err(error)) => {
                    self.busy = false;
                    self.install_lock = None;
                    bridge.view_mut().update = State::Error(view_model::short_error(&error));
                }
                Event::Installed(Ok(lock)) => {
                    self.install_lock = Some(lock);
                    // Shutdown may drop the GUI link before core has released its listeners.
                    bridge.shutdown_for_update(now);
                    if let Err(error) = bifrost_desktop::stop_tray() {
                        if bifrost_desktop::tray_is_running() {
                            self.busy = false;
                            self.install_lock = None;
                            bridge.view_mut().update = State::Error(error.to_string());
                            continue;
                        }
                    }
                    bridge.view_mut().update = State::Restarting;
                    let wait = bridge
                        .view()
                        .config
                        .paths
                        .as_ref()
                        .ok_or_else(|| {
                            "Cannot wait for core shutdown: settings directories are unknown"
                                .to_owned()
                        })
                        .and_then(|paths| {
                            crate::core_exit::Wait::new(
                                paths,
                                bridge.view().core.as_ref().and_then(|core| core.pid),
                                now,
                            )
                        });
                    match wait {
                        Ok(wait) => self.stopping = Some(wait),
                        Err(error) => {
                            self.busy = false;
                            self.install_lock = None;
                            bridge.view_mut().update = State::Error(error);
                        }
                    }
                }
            }
        }
        if let Some(wait) = &self.stopping {
            let step = wait.poll(now);
            if step == crate::core_exit::Step::Exited && !bifrost_desktop::tray_is_running() {
                self.stopping = None;
                RESTART.store(true, Ordering::Release);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if wait.timed_out(now) {
                self.stopping = None;
                self.busy = false;
                self.install_lock = None;
                bridge.view_mut().update = State::Error(
                    ui_text::text(bridge.view().look.language, Key::UpdateStopFailed).into(),
                );
            }
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Preserve path overrides; a separately supervised core must not be launched twice.
pub fn restart_command(
    exe: &std::path::Path,
    args: &[String],
    start_core: bool,
) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command.arg("gui");
    if start_core {
        command.arg("--updated");
    }
    command.args(args);
    command
}
pub(crate) fn restart(args: &[String]) -> std::io::Result<()> {
    let exe = TARGET
        .get()
        .ok_or_else(|| std::io::Error::other("No verified replacement target"))?;
    let mut command = restart_command(exe, args, START_CORE.load(Ordering::Acquire));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Same PID: a systemd --user unit must not see its GUI/main process exit.
        Err(command.exec())
    }
    #[cfg(windows)]
    {
        command.spawn().map(|_| ())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_requires_a_fresh_status_on_a_new_connection() {
        let start = Instant::now();
        let mut handoff = CoreHandoff::Idle;
        handoff.observe("restart-gui-core:0.6.1", start);
        handoff.observe("", start);
        assert_eq!(handoff.step(start), CoreDecision::Waiting, "old connection");
        handoff.connected();
        assert_eq!(handoff.step(start), CoreDecision::Waiting, "no new status");
        handoff.observe("restart-gui-core:0.6.1", start);
        assert_eq!(handoff.step(start), CoreDecision::Waiting);
        let boundary = start + Duration::from_secs(30);
        handoff.observe("", boundary);
        assert_eq!(handoff.step(boundary), CoreDecision::Restart);
        assert_eq!(handoff.step(boundary), CoreDecision::Hold);
    }

    #[test]
    fn a_timed_out_restart_does_not_close_the_window_on_a_late_reconnect() {
        let start = Instant::now();
        let mut handoff = CoreHandoff::Idle;
        handoff.observe("restart-gui-core:0.6.1", start);
        let boundary = start + Duration::from_secs(30);
        assert_eq!(
            handoff.step(boundary - Duration::from_millis(1)),
            CoreDecision::Waiting
        );
        assert_eq!(handoff.step(boundary), CoreDecision::TimedOut);
        handoff.connected();
        for notice in ["restart-gui-core:0.6.1", ""] {
            handoff.observe(notice, boundary);
            assert_eq!(handoff.step(boundary), CoreDecision::Hold);
        }
        handoff.observe("restart-gui-core:0.6.2", boundary);
        assert_eq!(handoff.step(boundary), CoreDecision::Waiting);
    }

    #[test]
    fn a_restart_observed_in_one_event_batch_still_needs_a_timely_status() {
        let start = Instant::now();
        for (elapsed, expected) in [(1, CoreDecision::Restart), (31, CoreDecision::TimedOut)] {
            let mut handoff = CoreHandoff::Idle;
            handoff.observe("restart-gui-core:0.6.1", start);
            handoff.connected();
            let end = start + Duration::from_secs(elapsed);
            handoff.observe("", end);
            assert_eq!(handoff.step(end), expected);
        }
    }

    #[test]
    fn notices_preserve_restart_prefix_and_legacy_remote_fallback() {
        assert_eq!(Notice::parse("restart-gui:any suffix"), Notice::RestartGui);
        assert_eq!(Notice::parse("restart-gui-core:"), Notice::RestartCore);
        assert_eq!(Notice::parse("restart-gui-core:x\ty"), Notice::RestartCore);
        assert_eq!(
            Notice::parse("restart-gui-core"),
            Notice::Other("restart-gui-core")
        );
        assert_eq!(
            Notice::parse("remote-update\tpeer\t0.4.0\tfirst\tsecond"),
            Notice::Remote {
                requester: "peer",
                version: "0.4.0",
                detail: "first\tsecond"
            }
        );
        assert_eq!(
            Notice::parse("remote-update\tpeer\t0.4.0"),
            Notice::Other("remote-update\tpeer\t0.4.0")
        );
    }
    #[test]
    fn restart_retains_config_flags() {
        let args = vec!["--root".into(), "scratch folder".into()];
        let command = restart_command(std::path::Path::new("bifrost"), &args, true);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["gui", "--updated", "--root", "scratch folder"]
        );
    }
    #[test]
    fn separately_supervised_core_is_not_started_by_the_replacement_gui() {
        let args = vec!["--root".into(), "scratch folder".into()];
        let command = restart_command(std::path::Path::new("bifrost"), &args, false);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["gui", "--root", "scratch folder"]
        );
    }
}
