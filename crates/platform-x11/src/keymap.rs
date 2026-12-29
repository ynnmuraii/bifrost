//! Pure key/button mappings for the X11 backend (ADR-006).
//!
//! ADR-006 fixes the identity of a key as a **HID usage**: layout-independent,
//! never text. The wire carries HID usages; this module turns them into X11
//! keycodes for the *current XKB keymap* and back again.
//!
//! Under the standard XKB `evdev` rules (which every mainstream Linux
//! distribution uses) X11 keycode == Linux evdev code + 8 — see
//! [`X11_KEYCODE_OFFSET`]. That relation is keymap-*independent* because an XKB
//! keymap maps keycode -> keysym(s); it never reassigns keycodes. Consequence: the
//! mapping below stays correct if the user switches from `us` to `de`, while the
//! *characters* produced differ — which is exactly what ADR-006 wants (the remote
//! side decides the layout twice: once when injecting, once when displaying).
//!
//! Everything in this module is a pure function or a constant: no connection, no
//! I/O, no time. It is the main seam available to a unit-test author.
//!
//! Two conventions worth spelling out because they are easy to get wrong:
//!
//! * **Keycodes** are the wire-facing identity of a key. `evdev` codes are the
//!   input-event codes from `linux/input-event-codes.h` (`KEY_A` = 30, `KEY_F12`
//!   = 88). X11 keycodes are `evdev + 8` (`KEY_F12` -> 96).
//! * **X11 button numbers** are *not* evdev `BTN_*` codes. In the core protocol
//!   buttons 1..3 are left/middle/right, 4..7 are the wheel axes
//!   (up/down/left/right), and 8/9 are back/forward. Reusing 4/5 for
//!   back/forward — as some "1..5" tables do — would collide with vertical
//!   scrolling, so [`mouse_button_to_x11_button`] uses 1/2/3/8/9.

use input_model::{evdev_to_hid_usage, hid_key_to_evdev, HidKey, MouseButton};

/// Offset between a Linux evdev code and the X11 keycode of the current XKB
/// keymap under the standard `evdev` rules.
pub const X11_KEYCODE_OFFSET: u16 = 8;

/// One wheel notch in the Windows/`wl_pointer` unit (KVM DoD: 120 units = 1 notch).
pub const WHEEL_UNITS_PER_NOTCH: i32 = 120;

/// X11 button number for [`MouseButton::Left`].
pub const X11_BUTTON_LEFT: u8 = 1;
/// X11 button number for [`MouseButton::Middle`].
pub const X11_BUTTON_MIDDLE: u8 = 2;
/// X11 button number for [`MouseButton::Right`].
pub const X11_BUTTON_RIGHT: u8 = 3;
/// X11 wheel button: vertical scroll up (one notch per press/release pair).
pub const X11_BUTTON_WHEEL_UP: u8 = 4;
/// X11 wheel button: vertical scroll down.
pub const X11_BUTTON_WHEEL_DOWN: u8 = 5;
/// X11 wheel button: horizontal scroll left.
pub const X11_BUTTON_WHEEL_LEFT: u8 = 6;
/// X11 wheel button: horizontal scroll right.
pub const X11_BUTTON_WHEEL_RIGHT: u8 = 7;
/// X11 button number for [`MouseButton::Back`] (browser back).
pub const X11_BUTTON_BACK: u8 = 8;
/// X11 button number for [`MouseButton::Forward`] (browser forward).
pub const X11_BUTTON_FORWARD: u8 = 9;

/// HID keyboard-page usage of `F12`.
pub const HID_USAGE_F12: u16 = 0x45;

/// X11 keycode of `F12` (evdev `KEY_F12` = 88, + 8).
///
/// This is the emergency-combo key of the Linux source: `Ctrl+Alt+Shift+F12`,
/// handled inside capture, without core and without network. Note that some
/// distributions still bind `XF86Switch_VT_12` to this chord's keycode; the spike
/// must check manually that it does not switch virtual terminals.
pub const EMERGENCY_F12_X11_KEYCODE: u8 = keycode_for_hid_usage(HID_USAGE_F12);

/// Compile-time helper: HID keyboard usage -> X11 keycode, panicking on a usage
/// the shared `input-model` table does not map. Only used for the emergency key,
/// where a failure is a programming error and must break the build.
const fn keycode_for_hid_usage(usage: u16) -> u8 {
    match hid_key_to_evdev(HidKey::keyboard(usage)) {
        Some(evdev) => {
            let keycode = evdev + X11_KEYCODE_OFFSET;
            if keycode > u8::MAX as u16 {
                panic!("evdev code does not fit in an X11 keycode");
            }
            keycode as u8
        }
        None => panic!("HID usage must map to an evdev code"),
    }
}

/// Linux evdev code -> X11 keycode of the current XKB keymap (evdev + 8).
///
/// `None` when the result does not fit in the 8-bit X11 keycode space (a code
/// above 247), which no real key has.
pub fn evdev_to_x11_keycode(evdev: u16) -> Option<u8> {
    let keycode = evdev.checked_add(X11_KEYCODE_OFFSET)?;
    u8::try_from(keycode).ok()
}

/// HID usage -> X11 keycode, via the shared evdev table (ADR-006).
///
/// `None` for usages outside the keyboard page, for unmapped usages, and for
/// devices with no key here. A reserved usage mapped to the kernel sentinel
/// `KEY_UNKNOWN` (240) does produce `Some(248)`; that keycode is what the kernel
/// would use, and it is normally unbound in the keymap.
pub fn hid_key_to_x11_keycode(key: HidKey) -> Option<u8> {
    evdev_to_x11_keycode(hid_key_to_evdev(key)?)
}

/// X11 keycode -> evdev code (keycode - 8).
///
/// `None` for the first eight keycodes, which are not reachable from the evdev
/// rules (the minimum keycode there is 8, i.e. evdev 0 = `KEY_RESERVED`).
pub fn x11_keycode_to_evdev(keycode: u8) -> Option<u16> {
    u16::from(keycode).checked_sub(X11_KEYCODE_OFFSET)
}

/// X11 keycode -> HID usage (the inverse of [`hid_key_to_x11_keycode`]).
///
/// `None` when the keycode has no evdev equivalent, when no table entry maps to
/// that evdev code, and for `KEY_RESERVED`.
pub fn x11_keycode_to_hid_key(keycode: u8) -> Option<HidKey> {
    let evdev = x11_keycode_to_evdev(keycode)?;
    Some(HidKey::keyboard(evdev_to_hid_usage(evdev)?))
}

/// [`MouseButton`] -> X11 core button number.
///
/// Left/middle/right are 1/2/3; back/forward are 8/9 because 4..7 are the wheel
/// axes in the core protocol (see the module docs).
pub const fn mouse_button_to_x11_button(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => X11_BUTTON_LEFT,
        MouseButton::Middle => X11_BUTTON_MIDDLE,
        MouseButton::Right => X11_BUTTON_RIGHT,
        MouseButton::Back => X11_BUTTON_BACK,
        MouseButton::Forward => X11_BUTTON_FORWARD,
    }
}

/// X11 core button number -> [`MouseButton`], the inverse of
/// [`mouse_button_to_x11_button`].
///
/// `None` for the wheel buttons 4..7 and for buttons the product does not carry.
pub const fn x11_button_to_mouse_button(button: u8) -> Option<MouseButton> {
    match button {
        X11_BUTTON_LEFT => Some(MouseButton::Left),
        X11_BUTTON_MIDDLE => Some(MouseButton::Middle),
        X11_BUTTON_RIGHT => Some(MouseButton::Right),
        X11_BUTTON_BACK => Some(MouseButton::Back),
        X11_BUTTON_FORWARD => Some(MouseButton::Forward),
        _ => None,
    }
}

/// X11 wheel button -> the wheel scroll it represents, in 120-unit steps.
///
/// Positive vertical is "up" (button 4), matching the HID/Win32 sign convention
/// where a positive delta scrolls the content up. `None` for non-wheel buttons.
pub const fn wheel_from_x11_button(button: u8) -> Option<(i32, i32)> {
    match button {
        X11_BUTTON_WHEEL_UP => Some((0, WHEEL_UNITS_PER_NOTCH)),
        X11_BUTTON_WHEEL_DOWN => Some((0, -WHEEL_UNITS_PER_NOTCH)),
        X11_BUTTON_WHEEL_LEFT => Some((-WHEEL_UNITS_PER_NOTCH, 0)),
        X11_BUTTON_WHEEL_RIGHT => Some((WHEEL_UNITS_PER_NOTCH, 0)),
        _ => None,
    }
}
