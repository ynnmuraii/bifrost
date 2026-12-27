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

/// Windows' client-area animation accessibility setting. Read-only and local.
#[cfg(windows)]
pub fn reduced_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION,
    };
    let mut enabled = 1i32;
    // SAFETY: this getter writes one BOOL to a valid, live output buffer.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            std::ptr::addr_of_mut!(enabled).cast(),
            0,
        )
    };
    read != 0 && enabled == 0
}
