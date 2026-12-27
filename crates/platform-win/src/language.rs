//! Foreground-thread keyboard state. The target application may reject a
//! language request; neither posting it nor receiving a reply proves a change.
use input_model::language::{KeyboardState, Language};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetKeyboardLayout, GetKeyboardLayoutList, HKL,
        },
        WindowsAndMessaging::{
            GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, SendMessageTimeoutW,
            GUITHREADINFO, SMTO_ABORTIFHUNG, SMTO_BLOCK, SMTO_ERRORONEXIT,
            WM_INPUTLANGCHANGEREQUEST,
        },
    },
};

fn language(id: usize) -> Option<Language> {
    // LOWORD(HKL) is the LANGID; its ten low bits select the primary language.
    match id & 0x03ff {
        0x09 => Some(Language::English),
        0x19 => Some(Language::Russian),
        _ => None,
    }
}

/// The exact window that had keyboard focus when a crossing was sampled.
#[derive(PartialEq, Eq)]
pub struct Keyboard {
    foreground: HWND,
    focus: HWND,
    thread: u32,
}

impl Keyboard {
    pub fn open() -> Option<Self> {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: only borrowed OS handles; info is a fully initialized, correctly sized struct.
        unsafe {
            let foreground = GetForegroundWindow();
            if foreground.0.is_null() {
                return None;
            }
            let thread = GetWindowThreadProcessId(foreground, None);
            if thread == 0 {
                return None;
            }
            GetGUIThreadInfo(thread, &mut info).ok()?;
            if info.hwndActive != foreground
                || info.hwndFocus.0.is_null()
                || GetWindowThreadProcessId(info.hwndFocus, None) != thread
            {
                return None;
            }
            Some(Self {
                foreground,
                focus: info.hwndFocus,
                thread,
            })
        }
    }

    pub fn state(&self) -> Option<KeyboardState> {
        // SAFETY: GetKeyboardLayout accepts a thread ID, not an owned handle.
        let layout = unsafe { GetKeyboardLayout(self.thread) };
        let language = language(layout.0 as usize)?;
        // GetKeyState on this worker reflects its own input queue, not the
        // foreground application's. Never turn that uncertainty into key presses.
        (Self::open().as_ref() == Some(self)).then_some(KeyboardState {
            language,
            locks: None,
        })
    }

    /// Only an unambiguous, already installed language. Never load a layout or
    /// attach input queues, and never retry in a newly focused window.
    pub fn align(&self, wanted: KeyboardState, live: impl Fn() -> bool) -> Option<KeyboardState> {
        let before = self.state()?;
        if before.language == wanted.language {
            return Some(before);
        }
        let mut installed = [HKL::default(); 64];
        // SAFETY: the OS writes at most installed.len() handles into this slice.
        let n = usize::try_from(unsafe { GetKeyboardLayoutList(Some(&mut installed)) }).ok()?;
        if n >= installed.len() {
            return Some(before);
        }
        let mut matching = installed[..n]
            .iter()
            .filter(|h| language(h.0 as usize) == Some(wanted.language));
        let Some(target) = matching.next() else {
            return Some(before);
        };
        if matching.next().is_some() {
            return Some(before);
        }
        // SAFETY: query only the down bit. A held key or button precludes a switch.
        if (1..=254).any(|vk| unsafe { GetAsyncKeyState(vk) } < 0)
            || self.state()? != before
            || !live()
        {
            return None;
        }
        // SAFETY: the HKL came from the OS; the bounded synchronous request
        // carries no borrowed memory and targets only the original focused HWND.
        let _ = unsafe {
            SendMessageTimeoutW(
                self.focus,
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(target.0 as isize),
                SMTO_BLOCK | SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT,
                30,
                None,
            )
        };
        self.state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_uses_primary_id_and_never_treats_an_unknown_keyboard_as_english() {
        assert_eq!(language(0x0409_0409), Some(Language::English));
        assert_eq!(language(0xf001_0809), Some(Language::English));
        assert_eq!(language(0x0419_0419), Some(Language::Russian));
        assert_eq!(language(0x0409_0407), None);
        assert_eq!(language(0), None);
    }
}
