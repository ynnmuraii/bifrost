//! Wire ↔ agent conversion for hotkeys: `ipc::HotkeyBinding` ↔ `config::HotkeyBindings`.
//!
//! No platform, no I/O: this is the pure vocabulary translation the session loop and the
//! portal backend share.

use protocol::ipc;

pub fn wire_hotkey_action(action: config::HotkeyAction) -> ipc::HotkeyAction {
    match action {
        config::HotkeyAction::EmergencyRelease => ipc::HotkeyAction::EmergencyRelease,
        config::HotkeyAction::SwitchNext => ipc::HotkeyAction::SwitchNext,
        config::HotkeyAction::ReturnLocal => ipc::HotkeyAction::ReturnLocal,
        config::HotkeyAction::ClaimOwnership => ipc::HotkeyAction::ClaimOwnership,
        config::HotkeyAction::GameGuardToggle => ipc::HotkeyAction::GameGuardToggle,
    }
}

pub fn hotkeys_from_wire(
    bindings: &[ipc::HotkeyBinding],
) -> Result<config::HotkeyBindings, String> {
    let mut parsed = config::HotkeyBindings::default();
    let mut seen = [false; 5];
    for binding in bindings {
        let (index, action) = match ipc::HotkeyAction::try_from(binding.action) {
            Ok(ipc::HotkeyAction::EmergencyRelease) => (0, config::HotkeyAction::EmergencyRelease),
            Ok(ipc::HotkeyAction::SwitchNext) => (1, config::HotkeyAction::SwitchNext),
            Ok(ipc::HotkeyAction::ReturnLocal) => (2, config::HotkeyAction::ReturnLocal),
            Ok(ipc::HotkeyAction::ClaimOwnership) => (3, config::HotkeyAction::ClaimOwnership),
            Ok(ipc::HotkeyAction::GameGuardToggle) => (4, config::HotkeyAction::GameGuardToggle),
            _ => return Err("unknown hotkey action".to_owned()),
        };
        if std::mem::replace(&mut seen[index], true) {
            return Err("duplicate hotkey action".to_owned());
        }
        parsed.set(action, binding.chord.clone());
    }
    if seen.iter().any(|present| !present) {
        return Err("hotkey update must contain all five actions".to_owned());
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
                action: wire_hotkey_action(action) as i32,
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
                action: wire_hotkey_action(action) as i32,
                chord: chord.to_owned(),
                available: false,
                detail: String::new(),
            })
            .collect();
        let parsed = hotkeys_from_wire(&wire).expect("complete update");
        for (action, chord) in expected.iter() {
            assert_eq!(parsed.get(action), chord);
        }
        wire.pop();
        assert!(hotkeys_from_wire(&wire).is_err());
        wire.push(wire[0].clone());
        assert!(hotkeys_from_wire(&wire).is_err());
    }
}
