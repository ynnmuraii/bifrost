//! Optional, source-local editing shortcuts. An active lease snapshots its
//! rules; it never changes physical admission, local keys or the receiver's
//! release ledger. Transform just once, before the clipboard can hold a run.
use super::{workspace, Session, TimedInput};
use config::shortcuts::{Direction, Reserved, Rules};
use geometry::NodeId;
use input_model::{
    HidKey, InputEvent as Event,
    KeyState::{self, Down, Up},
    PressedState,
};
use protocol::ipc;
use std::collections::BTreeMap;

const CTRL: HidKey = HidKey::keyboard(0xe0);
const RCTRL: HidKey = HidKey::keyboard(0xe4);
const SHIFT: HidKey = HidKey::keyboard(0xe1);
const RSHIFT: HidKey = HidKey::keyboard(0xe5);
const C: HidKey = HidKey::keyboard(6);
const V: HidKey = HidKey::keyboard(25);
const Y: HidKey = HidKey::keyboard(28);
const Z: HidKey = HidKey::keyboard(29);

#[derive(Default)]
pub(super) struct Shortcuts {
    saved: BTreeMap<NodeId, Rules>,
    reserved: Reserved,
    active: Option<Active>,
}

struct Active {
    rules: Rules,
    held: PressedState,
    mapping: Option<Mapping>,
    // A competing physical key/button ended this shortcut before its key-up.
    consumed: Option<HidKey>,
}

struct Mapping {
    source: HidKey,
    target: HidKey,
    shift: HidKey,
    shifted: bool,
}

impl Shortcuts {
    pub(super) fn saved(&self, peer: NodeId) -> Option<ipc::EditingShortcuts> {
        self.saved.get(&peer).copied().map(Into::into)
    }
    pub(super) fn conflict(&self, peer: NodeId) -> bool {
        self.saved
            .get(&peer)
            .is_some_and(|&rules| self.reserved.available(rules) != rules)
    }
    pub(super) fn applied(&mut self, peer: NodeId, rules: Rules) {
        if rules == Rules::default() {
            self.saved.remove(&peer);
        } else {
            self.saved.insert(peer, rules);
        }
    }
    pub(super) fn reserve(&mut self, hotkeys: &config::HotkeyBindings) {
        self.reserved = Reserved::from_bindings(hotkeys);
        if let Some(active) = &mut self.active {
            active.rules = self.reserved.available(active.rules);
        }
    }
    /// A lease boundary releases all injected keys at the receiver. Never
    /// send an old key-up (or restore an old Shift) to a new destination.
    pub(super) fn enter(&mut self, peer: Option<NodeId>) {
        self.active = peer
            .and_then(|id| self.saved.get(&id))
            .map(|&r| self.reserved.available(r))
            .filter(|r| *r != Rules::default())
            .map(|rules| Active {
                rules,
                held: PressedState::default(),
                mapping: None,
                consumed: None,
            });
    }
    pub(super) fn project(&mut self, events: &mut Vec<TimedInput>) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        // capture_runs ends on the first discrete event. All earlier samples
        // are pointer positions, which must not stop a held shortcut.
        if !matches!(
            events.last(),
            Some((
                Event::Key { .. } | Event::Button { .. } | Event::Scroll { .. },
                _
            ))
        ) {
            return;
        }
        let (event, stamp) = events.pop().expect("discrete tail");
        active.push(event, |e| events.push((e, stamp)));
    }
}

impl Active {
    fn start(&self, key: HidKey) -> Option<Mapping> {
        if !self.held.buttons.is_empty() {
            return None;
        }
        let mut ctrl = false;
        let mut shift = None;
        for &held in &self.held.keys {
            match held {
                CTRL | RCTRL if !ctrl => ctrl = true,
                SHIFT | RSHIFT if shift.is_none() => shift = Some(held),
                _ => return None,
            }
        }
        if !ctrl {
            return None;
        }
        let (direction, target) = match (key, shift.is_some()) {
            (C, _) => (self.rules.copy, C),
            (V, _) => (self.rules.paste, V),
            (Y, false) => (self.rules.redo, Z),
            (Z, true) => (self.rules.redo, Y),
            _ => return None,
        };
        if !matches!(
            (direction, shift),
            (Direction::AddShift, None) | (Direction::RemoveShift, Some(_))
        ) {
            return None;
        }
        Some(Mapping {
            source: key,
            target,
            shift: shift.unwrap_or(SHIFT),
            shifted: shift.is_none(),
        })
    }

    fn push(&mut self, event: Event, mut emit: impl FnMut(Event)) {
        let edge = |key, state| Event::Key { key, state };
        if let Event::Key { key, state: Down } = event {
            if self.held.keys.contains(&key) {
                return;
            }
        }
        if let Some(active) = self.mapping.take() {
            emit(edge(active.target, Up));
            let end = event == edge(active.source, Up);
            let restore = KeyState::from_down(!active.shifted);
            // A real Shift arriving exactly as we would release the synthetic
            // one (or vice versa) simply adopts the existing OS state.
            let adopt = event == edge(active.shift, KeyState::from_down(active.shifted));
            if !adopt {
                emit(edge(active.shift, restore));
            }
            if !end {
                self.consumed = Some(active.source);
            }
            self.held.apply(&event);
            if !end && !adopt {
                emit(event);
            }
            return;
        }
        if let Event::Key { key, state: Down } = event {
            if let Some(mapping) = self.start(key) {
                self.held.apply(&event);
                emit(edge(mapping.shift, KeyState::from_down(mapping.shifted)));
                emit(edge(mapping.target, Down));
                self.mapping = Some(mapping);
                return;
            }
        }
        self.held.apply(&event);
        if matches!(event,Event::Key{key,state:Up} if self.consumed==Some(key)) {
            self.consumed = None;
        } else {
            emit(event);
        }
    }
}

impl Session {
    pub(crate) fn set_shortcut_source(&mut self, rules: BTreeMap<String, Rules>) {
        self.shortcuts.saved = rules
            .into_iter()
            .filter_map(|(id, r)| Some((NodeId::new(config::node_id_from_hex(&id)?), r)))
            .collect();
    }

    pub(super) fn edit_shortcuts(
        &self,
        set: ipc::SetEditingShortcuts,
    ) -> Result<workspace::Edit, &'static str> {
        let peer = NodeId::new(
            set.peer_node_id
                .as_slice()
                .try_into()
                .map_err(|_| "BAD_REQUEST")?,
        );
        if peer == self.node_id || !self.trust.is_trusted(&peer) {
            return Err("UNKNOWN_PEER");
        }
        let rules = Rules::try_from(set.rules.ok_or("BAD_REQUEST")?)?;
        if self.shortcuts.reserved.available(rules) != rules {
            return Err("SHORTCUT_RESERVED");
        }
        Ok(workspace::Edit::Shortcuts(peer, rules))
    }
}

#[cfg(test)]
mod tests;
