//! Editing shortcuts, not macros or general-purpose key substitution. The
//! source and target both retain physical Ctrl; no arbitrary key is accepted.
use crate::{Hotkey, HotkeyBindings, Modifier};
use protocol::ipc;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    #[default]
    Off,
    AddShift,
    RemoveShift,
}

impl Direction {
    fn decode(value: i32) -> Result<Self, &'static str> {
        use ipc::ShortcutDirection as Wire;
        match Wire::try_from(value) {
            Ok(Wire::Off) => Ok(Self::Off),
            Ok(Wire::AddShift) => Ok(Self::AddShift),
            Ok(Wire::RemoveShift) => Ok(Self::RemoveShift),
            Err(_) => Err("BAD_REQUEST"),
        }
    }
    fn wire(self) -> i32 {
        use ipc::ShortcutDirection as Wire;
        match self {
            Self::Off => Wire::Off as i32,
            Self::AddShift => Wire::AddShift as i32,
            Self::RemoveShift => Wire::RemoveShift as i32,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub copy: Direction,
    pub paste: Direction,
    pub redo: Direction,
}

impl From<Rules> for ipc::EditingShortcuts {
    fn from(value: Rules) -> Self {
        Self {
            copy: value.copy.wire(),
            paste: value.paste.wire(),
            redo: value.redo.wire(),
        }
    }
}
impl TryFrom<ipc::EditingShortcuts> for Rules {
    type Error = &'static str;
    fn try_from(value: ipc::EditingShortcuts) -> Result<Self, Self::Error> {
        Ok(Self {
            copy: Direction::decode(value.copy)?,
            paste: Direction::decode(value.paste)?,
            redo: Direction::decode(value.redo)?,
        })
    }
}

/// Derived only when local bindings change. An emergency or another local
/// shortcut always wins, including over an older saved remote mapping.
#[derive(Default, Clone, Copy)]
pub struct Reserved {
    copy: bool,
    paste: bool,
    redo: bool,
}
impl Reserved {
    pub fn from_bindings(hotkeys: &HotkeyBindings) -> Self {
        let mut reserved = Self::default();
        for (_, chord) in hotkeys.iter() {
            let Ok(key) = Hotkey::parse(chord) else {
                continue;
            };
            if !key.has(Modifier::Ctrl) || key.has(Modifier::Super) || key.has(Modifier::Alt) {
                continue;
            }
            match (key.key(), key.has(Modifier::Shift)) {
                ("C", _) => reserved.copy = true,
                ("V", _) => reserved.paste = true,
                ("Y", false) | ("Z", true) => reserved.redo = true,
                _ => {}
            }
        }
        reserved
    }
    pub fn available(self, mut rules: Rules) -> Rules {
        if self.copy {
            rules.copy = Direction::Off;
        }
        if self.paste {
            rules.paste = Direction::Off;
        }
        if self.redo {
            rules.redo = Direction::Off;
        }
        rules
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn editing_shortcuts_require_valid_rules_and_never_steal_an_emergency_binding() {
        let mut config = crate::Config::default();
        config.network.listen_address = "127.0.0.1".into();
        let rules = Rules {
            copy: Direction::AddShift,
            paste: Direction::RemoveShift,
            redo: Direction::AddShift,
        };
        config
            .input
            .editing_shortcuts
            .insert("aa".repeat(32), rules);
        assert_eq!(
            crate::Config::from_str(&config.to_toml().unwrap()).unwrap(),
            config
        );
        assert!(config.validate().is_ok());
        let mut keys = HotkeyBindings {
            emergency_release: "Shift+Ctrl+v".into(),
            ..Default::default()
        };
        let active = Reserved::from_bindings(&keys).available(rules);
        assert_eq!(
            active,
            Rules {
                paste: Direction::Off,
                ..rules
            }
        );
        keys.switch_next = "Ctrl+Y".into();
        keys.quick_clipboard = "ctrl+c".into();
        assert_eq!(
            Reserved::from_bindings(&keys).available(rules),
            Rules::default()
        );
        config
            .input
            .editing_shortcuts
            .insert("Laptop".into(), rules);
        assert!(config.validate().is_err());
        assert!(Rules::try_from(ipc::EditingShortcuts {
            paste: 88,
            ..Default::default()
        })
        .is_err());
        assert!(crate::Config::from_str(
            "config_version=2\n[input.editing_shortcuts.peer]\ncopy='Alt+F4'"
        )
        .is_err());
    }
}
