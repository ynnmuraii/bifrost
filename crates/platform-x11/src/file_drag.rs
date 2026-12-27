//! A second, local drag of a saved file, not a continuation of a KVM button
//! hold. The original source never grabs a pointer, forwards a click or moves
//! a file. Only XdndSelection is served, never CLIPBOARD or PRIMARY.
use std::{
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{xproto::*, Event},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
    CURRENT_TIME, NONE,
};

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        XdndSelection, XdndAware, XdndEnter, XdndPosition, XdndLeave,
        XdndStatus, XdndDrop, XdndFinished, XdndActionCopy, XdndActionList, TARGETS,
    }
}

type Error = Box<dyn std::error::Error>;
struct Drag {
    conn: RustConnection,
    root: Window,
    source: Window,
    parent: Window,
    a: Atoms,
    uri: Atom,
}

impl Drag {
    fn open(parent: Window) -> Result<Self, Error> {
        let (conn, screen) = crate::local_connection()?;
        let root = conn.setup().roots[screen].root;
        let a = Atoms::new(&conn)?.reply()?;
        let uri = conn
            .intern_atom(false, clipboard::files::URI.as_bytes())?
            .reply()?
            .atom;
        let held = conn
            .query_pointer(root)?
            .reply()?
            .mask
            .contains(KeyButMask::BUTTON1);
        if !held || conn.get_selection_owner(a.XdndSelection)?.reply()?.owner != NONE {
            return Err("no new drag gesture".into());
        }
        let source = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            source,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::default(),
        )?
        .check()?;
        conn.change_property32(
            PropMode::REPLACE,
            source,
            a.XdndActionList,
            AtomEnum::ATOM,
            &[a.XdndActionCopy],
        )?;
        conn.set_selection_owner(source, a.XdndSelection, CURRENT_TIME)?;
        if conn.get_selection_owner(a.XdndSelection)?.reply()?.owner != source {
            return Err("selection refused".into());
        }
        Ok(Self {
            conn,
            root,
            source,
            parent,
            a,
            uri,
        })
    }

    fn target(&self, mut child: Window) -> Result<Option<(Window, u32)>, Error> {
        // A reparenting WM places a frame between the root and the application.
        for _ in 0..12 {
            if child == NONE || child == self.parent || child == self.source {
                break;
            }
            let property = self
                .conn
                .get_property(false, child, self.a.XdndAware, AtomEnum::ATOM, 0, 1)?
                .reply()?;
            if let Some(version) = property
                .value32()
                .and_then(|mut items| items.next())
                .filter(|v| *v >= 3)
            {
                return Ok(Some((child, version.min(5))));
            }
            child = self.conn.query_pointer(child)?.reply()?.child;
        }
        Ok(None)
    }

    fn send(&self, target: Window, kind: Atom, values: [u32; 4]) -> Result<(), Error> {
        let [a, b, c, d] = values;
        let event = ClientMessageEvent::new(32, target, kind, [self.source, a, b, c, d]);
        self.conn
            .send_event(false, target, EventMask::NO_EVENT, event)?;
        self.conn.flush()?;
        Ok(())
    }

    fn serve(&self, r: SelectionRequestEvent, bytes: &[u8], dropped: bool) -> Result<bool, Error> {
        if r.selection != self.a.XdndSelection || r.owner != self.source {
            return Ok(false);
        }
        let property = if r.property == NONE {
            r.target
        } else {
            r.property
        };
        let deliver = r.target == self.uri && dropped;
        let result = if deliver {
            self.conn.change_property8(
                PropMode::REPLACE,
                r.requestor,
                property,
                self.uri,
                bytes,
            )?;
            property
        } else if r.target == self.a.TARGETS {
            self.conn.change_property32(
                PropMode::REPLACE,
                r.requestor,
                property,
                AtomEnum::ATOM,
                &[self.a.TARGETS, self.uri],
            )?;
            property
        } else {
            NONE
        };
        self.conn.send_event(
            false,
            r.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: r.time,
                requestor: r.requestor,
                selection: r.selection,
                target: r.target,
                property: result,
            },
        )?;
        self.conn.flush()?;
        Ok(deliver)
    }
}

/// The caller runs this off the window thread while the user's *new* primary
/// button gesture lasts. Dropping the cancellation sender aborts the drag.
pub fn copy(path: &str, parent: Window, stop: &Receiver<()>) -> Result<bool, Error> {
    if !matches!(stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
        return Ok(false);
    }
    let file = clipboard::files::Selection::new(path).ok_or("invalid local path")?;
    let bytes = file
        .payload(clipboard::files::URI)
        .ok_or("unsupported representation")?;
    let drag = Drag::open(parent)?;
    let a = &drag.a;
    let mut target = None;
    let mut pending = None;
    let mut acknowledged = None;
    let mut released = None;
    let mut delivered = false;
    let mut dropped = false;
    let mut until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        for _ in 0..32 {
            let Some(event) = drag.conn.poll_for_event()? else {
                break;
            };
            match event {
                Event::SelectionClear(_) => return Ok(false),
                Event::SelectionRequest(r) => delivered |= drag.serve(r, bytes, dropped)?,
                Event::ClientMessage(m) if m.window == drag.source && m.format == 32 => {
                    let [from, flags, action, _, preferred] = m.data.as_data32();
                    if target.is_none_or(|(w, _)| w != from) {
                        continue;
                    }
                    if m.type_ == a.XdndStatus && pending.is_some() {
                        acknowledged = pending
                            .take()
                            .map(|pos| (pos, flags & 1 != 0 && preferred == a.XdndActionCopy));
                    } else if m.type_ == a.XdndFinished && dropped {
                        return Ok(delivered
                            && (target.is_some_and(|(_, v)| v < 5)
                                || (flags & 1 != 0 && action == a.XdndActionCopy)));
                    }
                }
                _ => {}
            }
        }
        if !dropped {
            let p = drag.conn.query_pointer(drag.root)?.reply()?;
            let held = p.mask.contains(KeyButMask::BUTTON1);
            let xy = ((p.root_x as u16 as u32) << 16) | u32::from(p.root_y as u16);
            let next = drag.target(p.child)?;
            if let Some(at) = released {
                if held || next != target || at != xy {
                    break;
                }
            } else if !held {
                if target != next {
                    break;
                }
                released = Some(xy);
                until = Instant::now() + Duration::from_millis(180);
            }
            if target != next {
                if let Some((w, _)) = target {
                    drag.send(w, a.XdndLeave, [0; 4])?;
                }
                target = next;
                pending = None;
                acknowledged = None;
                if let Some((w, version)) = target {
                    drag.send(w, a.XdndEnter, [version << 24, drag.uri, 0, 0])?;
                }
            }
            if let Some((w, _)) = target {
                // No drop using an earlier folder's approval. At most one
                // outstanding position, including the final release point.
                if pending.is_none() && acknowledged.is_none_or(|(pos, _)| pos != xy) {
                    drag.send(w, a.XdndPosition, [0, xy, CURRENT_TIME, a.XdndActionCopy])?;
                    pending = Some(xy);
                } else if !held && pending.is_none() {
                    if acknowledged != Some((xy, true))
                        || !matches!(stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty))
                    {
                        break;
                    }
                    drag.send(w, a.XdndDrop, [0, CURRENT_TIME, 0, 0])?;
                    dropped = true;
                    until = Instant::now() + Duration::from_secs(3);
                }
            } else if !held {
                break;
            }
        }
        if !matches!(
            stop.recv_timeout(Duration::from_millis(16)),
            Err(RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
    if let Some((w, _)) = target.filter(|_| !dropped) {
        drag.send(w, a.XdndLeave, [0; 4])?;
    }
    Ok(false)
}
