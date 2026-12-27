//! The launcher, never the tray, may start a core. A tray-only launch is complete
//! only after a same-user status reply and an actual desktop icon.
use std::{ffi::OsString, thread, time::Instant};

use crate::view_model::{self, CliArgs, GuiClient, GuiEvent, Launch, SERVICE_START_TIMEOUT};
use bifrost_desktop::{InstanceOutcome, TRAY_START_TIMEOUT};
use protocol::ipc::{self, gui_frame::Msg};

pub(super) enum Outcome {
    Background,
    Window { start_core: bool },
}

pub(super) fn start(args: &CliArgs, tray_args: &[OsString]) -> Outcome {
    let show = Outcome::Window { start_core: true };
    let Ok(paths) = args.resolve() else {
        return show;
    };
    // Never hide initial setup or a profile that the service cannot read.
    if !paths.config_file().is_file() || config::Config::load(paths.config_file()).is_err() {
        return show;
    }
    let (_, Some(endpoint)) = view_model::resolve_endpoint(&paths) else {
        return show;
    };
    // A login task must neither raise an existing window nor delay a manual open.
    let _guard = match bifrost_desktop::acquire_launcher() {
        Ok(InstanceOutcome::Started(guard)) => guard,
        Ok(InstanceOutcome::Existing) => return Outcome::Background,
        Err(_) => return show,
    };
    let mut client = GuiClient::start(Some(endpoint), Launch::with_flags(args.flags()));
    let here = thread::current();
    client.set_wake(move || here.unpark());
    let deadline = Instant::now() + SERVICE_START_TIMEOUT;
    let mut attempted = false;
    loop {
        for event in client.drain() {
            match event {
                GuiEvent::Connected { .. } => {
                    // A broken greeting is not permission to start a second core.
                    attempted = true;
                    if !client.send(1, Msg::GetStatus(ipc::GetStatus {})) {
                        return Outcome::Window { start_core: false };
                    }
                }
                GuiEvent::Disconnected { .. } if !attempted => {
                    attempted = true;
                    if !client.start_core() {
                        return Outcome::Window { start_core: false };
                    }
                }
                GuiEvent::Frame(frame) => match frame.msg {
                    Some(Msg::QuitDesktop(_)) if frame.request_id == 0 => {
                        return Outcome::Background
                    }
                    Some(Msg::Status(status)) if frame.request_id == 1 => {
                        if needs_attention(&status) {
                            return Outcome::Window { start_core: false };
                        }
                        if bifrost_desktop::start_tray(tray_args, TRAY_START_TIMEOUT).is_err() {
                            tracing::warn!("no tray host; opening the window instead");
                            return Outcome::Window { start_core: false };
                        }
                        return Outcome::Background;
                    }
                    _ => {}
                },
                GuiEvent::CoreStarted { started: Err(_) } | GuiEvent::NotSent { .. } => {
                    return Outcome::Window { start_core: false }
                }
                _ => {}
            }
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            tracing::warn!("background startup did not get a service reply; opening the window");
            return Outcome::Window {
                start_core: !attempted,
            };
        };
        thread::park_timeout(left);
    }
}

fn needs_attention(status: &ipc::Status) -> bool {
    status.agent_restart_circuit_open
        || !status.agent_degraded_reason.is_empty()
        || status.focus == "BLOCKED"
        || matches!(
            status.portal_state.as_str(),
            "denied" | "unavailable" | "permission_required"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unavailable_input_service_should_not_be_hidden_at_login() {
        let mut status = ipc::Status {
            focus: "LOCAL".into(),
            ..Default::default()
        };
        assert!(!needs_attention(&status));
        status.agent_degraded_reason = "No capture permission".into();
        assert!(needs_attention(&status));
        status.agent_degraded_reason.clear();
        status.agent_restart_circuit_open = true;
        assert!(needs_attention(&status));
    }
}
