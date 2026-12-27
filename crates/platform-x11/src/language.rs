//! XKB state, not the desktop's configured list or the text the user types.
use input_model::language::{KeyboardState, Language, Locks};
use x11rb::{
    protocol::{
        xkb::{self, ConnectionExt as _, Group, IMModsWhich, LedClass, NameDetail},
        xproto::{ConnectionExt as _, ModMask, Window},
    },
    rust_connection::RustConnection,
};

fn language(name: &[u8]) -> Option<Language> {
    match name.split(|b| *b == b'(').next()?.trim_ascii() {
        b"English" => Some(Language::English),
        b"Russian" => Some(Language::Russian),
        _ => None,
    }
}

/// One snapshot of the keyboard focus and the server's *actual* group names.
/// A desktop may keep a different group for every application.
pub struct Keyboard {
    conn: RustConnection,
    focus: Window,
    groups: [Option<Language>; 4],
}

impl Keyboard {
    pub fn open() -> Option<Self> {
        let (conn, _) = crate::local_connection().ok()?;
        if !conn.xkb_use_extension(1, 0).ok()?.reply().ok()?.supported {
            return None;
        }
        let focus = conn.get_input_focus().ok()?.reply().ok()?.focus;
        let groups = active_groups(&conn)?;
        Some(Self {
            conn,
            focus,
            groups,
        })
    }

    fn focused(&self) -> Option<bool> {
        Some(self.conn.get_input_focus().ok()?.reply().ok()?.focus == self.focus)
    }

    fn locks(&self, locked: ModMask) -> Option<Locks> {
        let read = |name: &[u8], mask: ModMask| {
            let atom = self.conn.intern_atom(true, name).ok()?.reply().ok()?.atom;
            if atom == 0 {
                return None;
            }
            let indicator = self
                .conn
                .xkb_get_named_indicator(
                    xkb::ID::USE_CORE_KBD.into(),
                    LedClass::DFLT_XI_CLASS,
                    xkb::ID::DFLT_XI_ID,
                    atom,
                )
                .ok()?
                .reply()
                .ok()?;
            // Refuse custom/missing mappings. An unrelated modifier must never
            // change because a desktop uses it to drive an indicator.
            (indicator.found
                && indicator.supported
                && indicator.map_mods == mask
                && indicator.map_which_mods == IMModsWhich::USE_LOCKED
                && indicator.map_which_groups == xkb::IMGroupsWhich::default()
                && indicator.map_ctrls == xkb::BoolCtrl::default()
                && indicator.on == locked.contains(mask))
            .then_some(indicator.on)
        };
        Some(Locks {
            caps: read(b"Caps Lock", ModMask::LOCK)?,
            num: read(b"Num Lock", ModMask::M2)?,
        })
    }

    pub fn state(&self) -> Option<KeyboardState> {
        let state = self
            .conn
            .xkb_get_state(xkb::ID::USE_CORE_KBD.into())
            .ok()?
            .reply()
            .ok()?;
        if state.base_group != 0 || state.latched_group != 0 || state.group != state.locked_group {
            return None;
        }
        let language = self
            .groups
            .get(usize::from(u8::from(state.group)))
            .copied()??;
        let locks = self.locks(state.locked_mods);
        self.focused()?.then_some(KeyboardState { language, locks })
    }

    pub fn align(&self, wanted: KeyboardState, live: impl Fn() -> bool) -> Option<KeyboardState> {
        let before = self.state()?;
        let mut group = Group::M1;
        let change = wanted.language != before.language;
        if change {
            let mut matching = self
                .groups
                .iter()
                .enumerate()
                .filter(|(_, lang)| **lang == Some(wanted.language));
            let Some((index, _)) = matching.next() else {
                return Some(before);
            };
            if matching.next().is_some() {
                return Some(before);
            }
            group = Group::from(index as u8);
        }
        let (mut affect, mut value) = (ModMask::default(), ModMask::default());
        if let (Some(a), Some(b)) = (before.locks, wanted.locks) {
            for (current, next, mask) in
                [(a.caps, b.caps, ModMask::LOCK), (a.num, b.num, ModMask::M2)]
            {
                if current != next {
                    affect |= mask;
                    if next {
                        value |= mask;
                    }
                }
            }
        }
        if !change && affect == ModMask::default() {
            return Some(before);
        }
        let device = xkb::ID::USE_CORE_KBD.into();
        if self.focus == 0
            || active_groups(&self.conn)? != self.groups
            || self
                .conn
                .query_keymap()
                .ok()?
                .reply()
                .ok()?
                .keys
                .iter()
                .any(|b| *b != 0)
            || self
                .conn
                .xkb_get_state(device)
                .ok()?
                .reply()
                .ok()?
                .ptr_btn_state
                != Default::default()
            || self.state()? != before
            || !live()
        {
            return None;
        }
        self.conn
            .xkb_latch_lock_state(
                device,
                affect,
                value,
                change,
                group,
                ModMask::default(),
                false,
                0,
            )
            .ok()?
            .check()
            .ok()?;
        self.state()
    }
}

fn active_groups(conn: &RustConnection) -> Option<[Option<Language>; 4]> {
    let names = conn
        .xkb_get_names(xkb::ID::USE_CORE_KBD.into(), NameDetail::GROUP_NAMES)
        .ok()?
        .reply()
        .ok()?;
    let mut groups = [None; 4];
    let mut atoms = names.value_list.groups?.into_iter();
    for (i, slot) in groups.iter_mut().enumerate() {
        if u8::from(names.group_names) & (1 << i) != 0 {
            let atom = atoms.next()?;
            if atom != 0 {
                *slot = language(&conn.get_atom_name(atom).ok()?.reply().ok()?.name);
            }
        }
    }
    Some(groups)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Run only on a private Xvfb explicitly provisioned with the us,ru keyboard.
    #[test]
    fn native_language_group_and_locks_require_matching_focus_and_live_permission() {
        if std::env::var("BIFROST_X11_LANGUAGE_MATRIX").as_deref() != Ok("1") {
            return;
        }
        let _serial = crate::capture::isolated_native_test().expect("isolated X server");
        use x11rb::{connection::Connection, protocol::xproto::InputFocus};
        let keyboard = Keyboard::open().unwrap();
        let en = KeyboardState {
            language: Language::English,
            locks: Some(Locks {
                caps: false,
                num: false,
            }),
        };
        let ru = KeyboardState {
            language: Language::Russian,
            locks: Some(Locks {
                caps: true,
                num: true,
            }),
        };
        assert_eq!(keyboard.state(), Some(en));
        assert!(keyboard.align(ru, || false).is_none());
        assert_eq!(keyboard.state(), Some(en));
        assert_eq!(keyboard.align(ru, || true), Some(ru));
        assert_eq!(Keyboard::open().unwrap().state(), Some(ru));
        let keep_locks = KeyboardState {
            language: Language::English,
            locks: None,
        };
        let en_locked = KeyboardState {
            language: Language::English,
            ..ru
        };
        assert_eq!(keyboard.align(keep_locks, || true), Some(en_locked));
        assert_eq!(keyboard.align(en, || true), Some(en));
        let root = keyboard.conn.setup().roots[0].root;
        assert_ne!(root, keyboard.focus);
        keyboard
            .conn
            .set_input_focus(InputFocus::PARENT, root, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(keyboard.align(ru, || true), None);
        assert_eq!(Keyboard::open().unwrap().state(), Some(en));
    }

    #[test]
    fn an_absent_language_does_not_change_the_current_group_or_locks() {
        if std::env::var("BIFROST_X11_LANGUAGE_MATRIX").as_deref() != Ok("single") {
            return;
        }
        let _serial = crate::capture::isolated_native_test().expect("isolated X server");
        let keyboard = Keyboard::open().unwrap();
        let before = keyboard.state().unwrap();
        assert_eq!(before.language, Language::English);
        let target = KeyboardState {
            language: Language::Russian,
            locks: Some(Locks {
                caps: true,
                num: true,
            }),
        };
        assert_eq!(keyboard.align(target, || true), Some(before));
        assert_eq!(keyboard.state(), Some(before));
    }

    #[test]
    fn language_names_do_not_conflate_unknown_or_custom_groups_with_english() {
        assert_eq!(language(b"English (US)"), Some(Language::English));
        assert_eq!(language(b"Russian (phonetic)"), Some(Language::Russian));
        assert_eq!(language(b"EnglishRussian"), None);
        assert_eq!(language(b"German"), None);
    }
}
