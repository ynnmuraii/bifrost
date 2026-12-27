//! EWMH observations only. Never probe grabs by acquiring one: that changes input.
use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt, Window},
    rust_connection::RustConnection,
};

pub struct Detector {
    connection: RustConnection,
    root: Window,
    active: u32,
    state: u32,
    fullscreen: u32,
}
impl Detector {
    pub fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let (connection, screen) = crate::local_connection().map_err(|e| e.to_string())?;
        let root = connection.setup().roots[screen].root;
        let active = connection
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
            .reply()?
            .atom;
        let state = connection
            .intern_atom(false, b"_NET_WM_STATE")?
            .reply()?
            .atom;
        let fullscreen = connection
            .intern_atom(false, b"_NET_WM_STATE_FULLSCREEN")?
            .reply()?
            .atom;
        Ok(Self {
            connection,
            root,
            active,
            state,
            fullscreen,
        })
    }
    pub fn observe(&self) -> Result<(bool, String), Box<dyn std::error::Error + Send + Sync>> {
        let active = self
            .connection
            .get_property(false, self.root, self.active, AtomEnum::WINDOW, 0, 1)?
            .reply()?;
        let Some(window) = active
            .value32()
            .and_then(|mut values| values.next())
            .filter(|window| *window != 0)
        else {
            return Ok((false, String::new()));
        };
        let state = self
            .connection
            .get_property(false, window, self.state, AtomEnum::ATOM, 0, 128)?
            .reply()?;
        let fullscreen = state
            .value32()
            .is_some_and(|mut values| values.any(|atom| atom == self.fullscreen));
        let class = self
            .connection
            .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 128)?
            .reply()?;
        let app = class
            .value
            .split(|byte| *byte == 0)
            .rfind(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .unwrap_or_default();
        if app.eq_ignore_ascii_case("bifrost") {
            return Ok((false, String::new()));
        }
        Ok((fullscreen, app))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::{
        protocol::xproto::{CreateWindowAux, PropMode, WindowClass},
        wrapper::ConnectionExt as _,
    };
    #[test]
    fn isolated_foreground_uses_class_not_title_and_does_not_hold_a_stale_app() {
        let Some(_serial) = crate::capture::isolated_native_test() else {
            return;
        };
        let detector = Detector::new().unwrap();
        let (c, _) = crate::local_connection().unwrap();
        let win = c.generate_id().unwrap();
        c.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            detector.root,
            0,
            0,
            32,
            32,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::default(),
        )
        .unwrap()
        .check()
        .unwrap();
        c.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"private document",
        )
        .unwrap();
        c.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"instance\0Studio\0",
        )
        .unwrap();
        c.change_property32(
            PropMode::REPLACE,
            win,
            detector.state,
            AtomEnum::ATOM,
            &[detector.fullscreen],
        )
        .unwrap();
        c.change_property32(
            PropMode::REPLACE,
            detector.root,
            detector.active,
            AtomEnum::WINDOW,
            &[win],
        )
        .unwrap()
        .check()
        .unwrap();
        assert_eq!(detector.observe().unwrap(), (true, "Studio".into()));
        c.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"instance\0Bifrost\0",
        )
        .unwrap()
        .check()
        .unwrap();
        assert_eq!(detector.observe().unwrap(), (false, String::new()));
        c.delete_property(detector.root, detector.active)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(detector.observe().unwrap(), (false, String::new()));
    }
}
