//! Short-lived, input-transparent marks. Opening an X connection, querying outputs
//! or waiting for layer-shell configure must never delay capture or the watchdog.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use edgefx::{marker::Marker, Edge};
use ipc::AgentSender;
use protocol::ipc::{agent_frame::Msg, DisplayMark, MarkResult, PortalEdge};

use crate::{backend::Backend, displays::DisplaysState};

#[derive(Default)]
pub(crate) struct Marks(Option<SyncSender<Job>>);

struct Job {
    id: u64,
    sender: AgentSender,
    plan: Plan,
    until: Instant,
}

#[derive(Clone, Copy)]
enum Plan {
    Native(Marker, [i32; 2]),
    Locate,
    #[cfg(target_os = "linux")]
    Layer(Marker, [i32; 4]),
}

impl Plan {
    fn new(command: &DisplayMark, backend: &Backend, displays: &DisplaysState) -> Option<Self> {
        if command.id == 0 || matches!(backend, Backend::Dry(_)) {
            return None;
        }
        if command.locate {
            #[cfg(target_os = "linux")]
            if matches!(backend, Backend::Wayland(_)) {
                // No global cursor query. Never light up an old injected position.
                return None;
            }
            return Some(Self::Locate);
        }
        let edge = match command.edge() {
            PortalEdge::Left => Edge::Left,
            PortalEdge::Right => Edge::Right,
            PortalEdge::Top => Edge::Top,
            PortalEdge::Bottom => Edge::Bottom,
            PortalEdge::Unspecified => return None,
        };
        let display = displays.find(&command.display_id)?;
        #[cfg(target_os = "linux")]
        if matches!(backend, Backend::Wayland(_)) {
            let rect = display.logical.map(|v| v.round() as i32);
            let mark = Marker::guide([rect[2], rect[3]], edge, command.fraction, 1.0)?;
            return Some(Self::Layer(mark, rect));
        }
        let [x, y, w, h] = display.native?;
        Some(Self::Native(
            Marker::guide([w, h], edge, command.fraction, display.scale)?,
            [x, y],
        ))
    }
}

fn report(sender: &AgentSender, id: u64, submitted: bool) {
    if id != 0 {
        sender.try_cosmetic(Msg::MarkResult(MarkResult { id, submitted }));
    }
}

impl Marks {
    pub(crate) fn submit(
        &mut self,
        command: &DisplayMark,
        backend: &Backend,
        displays: &DisplaysState,
        sender: AgentSender,
    ) {
        let Some(plan) = Plan::new(command, backend, displays) else {
            return report(&sender, command.id, false);
        };
        self.enqueue(
            command.id,
            plan,
            sender,
            if command.locate { 900 } else { 4000 },
        );
    }

    pub fn language(
        &mut self,
        backend: &Backend,
        displays: &DisplaysState,
        display: &str,
        russian: bool,
        sender: AgentSender,
    ) {
        let Some(d) = displays.find(display) else {
            return;
        };
        #[cfg(target_os = "linux")]
        if matches!(backend, Backend::Wayland(_)) {
            let rect = d.logical.map(|v| v.round() as i32);
            if let Some(mark) = Marker::language([rect[2], rect[3]], 1., russian) {
                self.enqueue(0, Plan::Layer(mark, rect), sender, 900);
            }
            return;
        }
        let _ = backend;
        if let Some([x, y, w, h]) = d.native {
            if let Some(mark) = Marker::language([w, h], d.scale, russian) {
                self.enqueue(0, Plan::Native(mark, [x, y]), sender, 900);
            }
        }
    }

    fn enqueue(&mut self, id: u64, plan: Plan, sender: AgentSender, ttl_ms: u64) {
        if self.0.is_none() {
            let (tx, rx) = mpsc::sync_channel(1);
            if std::thread::Builder::new()
                .name("bifrost-marks".into())
                .spawn(move || worker(rx))
                .is_err()
            {
                return report(&sender, id, false);
            }
            self.0 = Some(tx);
        }
        let ttl = Duration::from_millis(ttl_ms);
        let job = Job {
            id,
            sender,
            plan,
            until: Instant::now() + ttl,
        };
        if let Err(error) = self.0.as_ref().unwrap().try_send(job) {
            let job = match error {
                mpsc::TrySendError::Full(job) => job,
                mpsc::TrySendError::Disconnected(job) => {
                    self.0 = None;
                    job
                }
            };
            report(&job.sender, job.id, false);
        }
    }
}

fn worker(rx: Receiver<Job>) {
    let mut next = rx.recv().ok();
    while let Some(job) = next.take() {
        if Instant::now() < job.until {
            next = match job.plan {
                #[cfg(windows)]
                Plan::Native(mark, origin) => hold(
                    &rx,
                    &job,
                    platform_win::strip::MarkWindow::show(mark, origin),
                    platform_win::strip::MarkWindow::dispatch,
                ),
                #[cfg(windows)]
                Plan::Locate => hold(
                    &rx,
                    &job,
                    platform_win::strip::MarkWindow::locate(),
                    platform_win::strip::MarkWindow::dispatch,
                ),
                #[cfg(target_os = "linux")]
                Plan::Native(mark, origin) => hold(
                    &rx,
                    &job,
                    platform_x11::marker::MarkWindow::show(mark, origin).ok(),
                    |_| {},
                ),
                #[cfg(target_os = "linux")]
                Plan::Locate => hold(
                    &rx,
                    &job,
                    platform_x11::marker::MarkWindow::locate().ok(),
                    |_| {},
                ),
                #[cfg(target_os = "linux")]
                Plan::Layer(mark, rect) => hold(
                    &rx,
                    &job,
                    platform_wayland::overlay::MarkWindow::show(mark, rect).ok(),
                    |_| {},
                ),
                #[cfg(not(any(windows, target_os = "linux")))]
                _ => None,
            };
        } else {
            report(&job.sender, job.id, false);
        }
        // No visible mark means no timer and no native resources.
        if next.is_none() {
            next = rx.recv().ok();
        }
    }
}

fn hold<W>(rx: &Receiver<Job>, job: &Job, window: Option<W>, dispatch: impl Fn(&W)) -> Option<Job> {
    report(
        &job.sender,
        job.id,
        window.is_some() && Instant::now() < job.until,
    );
    let window = window?;
    loop {
        let remaining = job.until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        #[cfg(windows)]
        let remaining = remaining.min(Duration::from_millis(50));
        match rx.recv_timeout(remaining) {
            Ok(newer) => return Some(newer),
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => dispatch(&window),
        }
    }
}
