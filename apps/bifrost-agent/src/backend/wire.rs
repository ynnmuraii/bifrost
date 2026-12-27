//! Wire ↔ agent conversion for hotkeys: `ipc::HotkeyBinding` ↔ `config::HotkeyBindings`.
//!
//! No platform, no I/O: this is the pure vocabulary translation the session loop and the
//! portal backend share.

use protocol::ipc;

pub fn hotkeys_from_wire(
    bindings: &[ipc::HotkeyBinding],
) -> Result<config::HotkeyBindings, String> {
    let mut parsed = config::HotkeyBindings::default();
    let mut seen = [false; config::HotkeyAction::ALL.len()];
    for binding in bindings {
        let action =
            config::HotkeyAction::from_ipc(binding.action).ok_or("unknown hotkey action")?;
        if std::mem::replace(&mut seen[action as usize], true) {
            return Err("duplicate hotkey action".to_owned());
        }
        parsed.set(action, binding.chord.clone());
    }
    if seen[..config::HotkeyAction::LEGACY_COUNT].contains(&false) {
        return Err("hotkey update is missing a required action".to_owned());
    }
    parsed.validate().map_err(|error| error.to_string())?;
    Ok(parsed)
}

pub fn hotkey_result(
    bindings: &config::HotkeyBindings,
    result: Result<(), String>,
    success_detail: &str,
) -> ipc::HotkeysResult {
    let success = result.is_ok();
    let detail = result.err().unwrap_or_else(|| success_detail.to_owned());
    ipc::HotkeysResult {
        success,
        detail: detail.clone(),
        bindings: bindings
            .iter()
            .map(|(action, chord)| ipc::HotkeyBinding {
                action: action.ipc() as i32,
                chord: chord.to_owned(),
                available: success && !chord.is_empty(),
                detail: if chord.is_empty() {
                    "Disabled".to_owned()
                } else {
                    detail.clone()
                },
            })
            .collect(),
    }
}

#[cfg(test)]
mod hotkey_tests {
    use super::*;

    #[test]
    fn complete_wire_set_roundtrips_and_rejects_partial_or_duplicate_updates() {
        let expected = config::HotkeyBindings::default();
        let mut wire: Vec<_> = expected
            .iter()
            .map(|(action, chord)| ipc::HotkeyBinding {
                action: action.ipc() as i32,
                chord: chord.to_owned(),
                available: false,
                detail: String::new(),
            })
            .collect();
        let parsed = hotkeys_from_wire(&wire).expect("complete update");
        for (action, chord) in expected.iter() {
            assert_eq!(parsed.get(action), chord);
        }
        wire.truncate(config::HotkeyAction::LEGACY_COUNT);
        assert!(hotkeys_from_wire(&wire).unwrap().find_cursor.is_empty());
        assert!(hotkeys_from_wire(&wire).unwrap().quick_clipboard.is_empty());
        wire.push(wire[0].clone());
        assert!(hotkeys_from_wire(&wire).is_err());
        wire.pop();
        wire.remove(0);
        assert!(hotkeys_from_wire(&wire).is_err());
    }
}
