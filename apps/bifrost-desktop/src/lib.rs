//! Lightweight desktop process coordination, independent of the GUI framework.
pub mod assets;
mod instance;
mod process;
pub mod workspace;
pub use instance::{
    acquire, acquire_launcher, signal_existing_gui, spawn_role, start_tray, start_tray_from,
    stop_tray, stop_tray_and_wait, tray_is_ready, tray_is_running, InstanceGuard, InstanceOutcome,
    Role, TrayReady, TRAY_START_TIMEOUT,
};
#[cfg(windows)]
pub use process::named_pipe_is_released;
pub use process::process_has_exited;
