//! Lightweight desktop process coordination, independent of the GUI framework.
pub mod assets;
mod instance;
mod process;
pub mod workspace;
pub use instance::{
    acquire, acquire_clipboard, acquire_launcher, show_clipboard, signal_existing_gui, spawn_role,
    start_tray, start_tray_from, stop_tray, stop_tray_and_wait, tray_is_ready, tray_is_running,
    InstanceGuard, InstanceOutcome, Role, TrayReady, TRAY_START_TIMEOUT,
};
#[cfg(windows)]
pub use process::named_pipe_is_released;
pub use process::process_has_exited;

/// Physical desktop position for a user-invoked quick window. A compositor
/// without a global coordinate API is responsible for window placement.
#[cfg(windows)]
pub fn cursor_position() -> Option<[i32; 2]> {
    use windows_sys::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: the OS writes to one initialized POINT; no pointer is retained.
    let ok = unsafe { GetCursorPos(&mut point) };
    (ok != 0).then_some([point.x, point.y])
}

#[cfg(target_os = "linux")]
pub fn cursor_position() -> Option<[i32; 2]> {
    use x11rb::{connection::Connection, protocol::xproto::ConnectionExt};
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
    {
        return None;
    }
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let point = conn.query_pointer(root).ok()?.reply().ok()?;
    point
        .same_screen
        .then_some([i32::from(point.root_x), i32::from(point.root_y)])
}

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
