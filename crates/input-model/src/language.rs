//! A language is not a keymap. Never substitute text for a physical HID usage.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Language {
    English,
    Russian,
}

impl Language {
    pub const fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Russian => "ru",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Locks {
    pub caps: bool,
    pub num: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyboardState {
    pub language: Language,
    /// No reliable lock mapping on this desktop. Never guess from LEDs or send a toggle.
    pub locks: Option<Locks>,
}
