//! Explicit short-lived overlays. Neither grab the pointer nor ask the WM to focus a window.
use edgefx::marker::Marker;
use x11rb::{
    connection::Connection,
    protocol::{
        shape,
        xproto::{
            self, ClipOrdering, ConnectionExt, CreateWindowAux, MapState, Rectangle, WindowClass,
        },
    },
    rust_connection::RustConnection,
};

type Error = Box<dyn std::error::Error>;

/// The private X connection owns and releases the window, GC and pixmap together.
pub struct MarkWindow {
    _connection: RustConnection,
}

impl MarkWindow {
    pub fn show(mark: Marker, origin: [i32; 2]) -> Result<Self, Error> {
        let (conn, screen) = connect()?;
        Self::present(conn, screen, mark, origin)
    }

    pub fn locate() -> Result<Self, Error> {
        let (conn, screen) = connect()?;
        let point = conn
            .query_pointer(conn.setup().roots[screen].root)?
            .reply()?;
        if !point.same_screen {
            return Err("pointer is on a different X screen".into());
        }
        let marker = Marker::locator([point.root_x.into(), point.root_y.into()], 1.0)
            .ok_or("invalid point")?;
        Self::present(conn, screen, marker, [0, 0])
    }

    fn present(
        conn: RustConnection,
        screen: usize,
        marker: Marker,
        origin: [i32; 2],
    ) -> Result<Self, Error> {
        let root = &conn.setup().roots[screen];
        let version = shape::query_version(&conn)?.reply()?;
        if (version.major_version, version.minor_version) < (1, 1) {
            return Err("Shape input regions unavailable".into());
        }
        let [x, y] = marker.origin();
        let [w, h] = marker.size().map(|n| n as u16);
        let (x, y) = (
            i16::try_from(origin[0].checked_add(x).ok_or("origin")?)?,
            i16::try_from(origin[1].checked_add(y).ok_or("origin")?)?,
        );
        let id = conn.generate_id()?;
        let pixmap = conn.generate_id()?;
        let gc = conn.generate_id()?;
        conn.create_pixmap(root.root_depth, pixmap, root.root, w, h)?
            .check()?;
        conn.create_gc(gc, pixmap, &xproto::CreateGCAux::new())?
            .check()?;
        let mut bars = Vec::new();
        marker.bars(|run| {
            bars.push((
                run.argb,
                Rectangle {
                    x: run.x as i16,
                    y: run.y as i16,
                    width: run.w,
                    height: run.h,
                },
            ))
        });
        let mut shape_rects = Vec::with_capacity(bars.len());
        for group in bars.chunk_by(|a, b| a.0 == b.0) {
            let color = group[0].0;
            let component = |shift: u32| ((color >> shift) & 255) as u16 * 257;
            let pixel = conn
                .alloc_color(
                    root.default_colormap,
                    component(16),
                    component(8),
                    component(0),
                )?
                .reply()?
                .pixel;
            conn.change_gc(gc, &xproto::ChangeGCAux::new().foreground(pixel))?;
            let start = shape_rects.len();
            shape_rects.extend(group.iter().map(|(_, r)| *r));
            conn.poly_fill_rectangle(pixmap, gc, &shape_rects[start..])?
                .check()?;
        }
        let attr = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixmap(pixmap);
        conn.create_window(
            root.root_depth,
            id,
            root.root,
            x,
            y,
            w,
            h,
            0,
            WindowClass::INPUT_OUTPUT,
            root.root_visual,
            &attr,
        )?
        .check()?;
        shape::rectangles(
            &conn,
            shape::SO::SET,
            shape::SK::BOUNDING,
            ClipOrdering::UNSORTED,
            id,
            0,
            0,
            &shape_rects,
        )?
        .check()?;
        // Never map a window if we cannot guarantee click-through.
        shape::rectangles(
            &conn,
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            id,
            0,
            0,
            &[],
        )?
        .check()?;
        conn.map_window(id)?.check()?;
        if conn.get_window_attributes(id)?.reply()?.map_state != MapState::VIEWABLE {
            return Err("X11 did not map the mark".into());
        }
        Ok(Self { _connection: conn })
    }
}

fn connect() -> Result<(RustConnection, usize), Error> {
    let display = std::env::var("DISPLAY")?;
    if !(display.starts_with(':') || display.starts_with("unix:")) {
        return Err("a local X server is required".into());
    }
    Ok(x11rb::connect(Some(&display))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgefx::Edge;

    #[test]
    fn native_marks_are_shaped_click_through_and_preserve_pointer_and_focus() {
        let Some(_serial) = crate::capture::isolated_native_test() else {
            return;
        };
        let (server, screen) = connect().unwrap();
        let root = server.setup().roots[screen].root;
        let pointer = || {
            let p = server.query_pointer(root).unwrap().reply().unwrap();
            (p.root_x, p.root_y, p.child)
        };
        let focus = || server.get_input_focus().unwrap().reply().unwrap().focus;
        let windows = || server.query_tree(root).unwrap().reply().unwrap().children;
        let initial = windows();
        let here = pointer();
        let foreground = focus();
        let marker = Marker::guide([640, 480], Edge::Right, 0.5, 1.0).unwrap();
        let window = MarkWindow::show(marker, [640, 0]).unwrap();
        let visible = windows();
        let id = *visible
            .iter()
            .find(|id| !initial.contains(id))
            .expect("mapped guide");
        let g = server.get_geometry(id).unwrap().reply().unwrap();
        assert_eq!((g.x + i16::try_from(g.width).unwrap(), g.y), (1280, 224));
        assert!(shape::get_rectangles(&server, id, shape::SK::INPUT)
            .unwrap()
            .reply()
            .unwrap()
            .rectangles
            .is_empty());
        assert!(!shape::get_rectangles(&server, id, shape::SK::BOUNDING)
            .unwrap()
            .reply()
            .unwrap()
            .rectangles
            .is_empty());
        let pixel = server
            .get_image(
                xproto::ImageFormat::Z_PIXMAP,
                root,
                1279,
                240,
                1,
                1,
                u32::MAX,
            )
            .unwrap()
            .reply()
            .unwrap();
        assert_eq!(&pixel.data[..3], &[0x2e, 0x5a, 0xff]);
        drop(window);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while windows().contains(&id) {
            assert!(std::time::Instant::now() < deadline, "guide not destroyed");
        }
        let locator = MarkWindow::locate().unwrap();
        assert_eq!(pointer(), here);
        assert_eq!(focus(), foreground);
        drop(locator);
    }
}
