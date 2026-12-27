use super::*;
use input_model::{MouseButton, Position};

fn key(key: HidKey, state: KeyState) -> Event {
    Event::Key { key, state }
}
fn down(k: HidKey) -> Event {
    key(k, Down)
}
fn up(k: HidKey) -> Event {
    key(k, Up)
}
fn active(direction: Direction) -> Shortcuts {
    let mut shortcuts = Shortcuts::default();
    let id = NodeId::new([1; 32]);
    shortcuts.applied(
        id,
        Rules {
            copy: direction,
            paste: direction,
            redo: direction,
        },
    );
    shortcuts.enter(Some(id));
    shortcuts
}
fn send(s: &mut Shortcuts, events: &[Event]) -> Vec<Event> {
    let mut out = Vec::new();
    for (i, &e) in events.iter().enumerate() {
        let stamp = Some(i as u64 + 1);
        let mut run = vec![(e, stamp)];
        s.project(&mut run);
        assert!(run.iter().all(|(_, at)| *at == stamp));
        out.extend(run.into_iter().map(|(e, _)| e));
    }
    out
}
fn balanced(events: &[Event]) {
    let mut state = PressedState::default();
    for event in events {
        if let Event::Key { key, state: edge } = event {
            assert_eq!(
                state.keys.contains(key),
                edge.is_up(),
                "unpaired or repeated delivery"
            );
        }
        state.apply(event);
    }
    assert!(state.is_empty(), "a synthetic modifier or key was stranded");
}

#[test]
fn every_selected_direction_preserves_ctrl_and_the_actual_shift_side() {
    for ctrl in [CTRL, RCTRL] {
        for (plain, shifted) in [(C, C), (V, V), (Y, Z)] {
            let events = send(
                &mut active(Direction::AddShift),
                &[down(ctrl), down(plain), down(plain), up(plain), up(ctrl)],
            );
            assert_eq!(
                events,
                [
                    down(ctrl),
                    down(SHIFT),
                    down(shifted),
                    up(shifted),
                    up(SHIFT),
                    up(ctrl)
                ]
            );
            balanced(&events);
            for shift in [SHIFT, RSHIFT] {
                let events = send(
                    &mut active(Direction::RemoveShift),
                    &[
                        down(shift),
                        down(ctrl),
                        down(shifted),
                        down(shifted),
                        up(shifted),
                        up(shift),
                        up(ctrl),
                    ],
                );
                assert_eq!(
                    events,
                    [
                        down(shift),
                        down(ctrl),
                        up(shift),
                        down(plain),
                        up(plain),
                        down(shift),
                        up(shift),
                        up(ctrl)
                    ]
                );
                balanced(&events);
            }
        }
    }
}

#[test]
fn interruptions_never_shift_another_key_or_click_or_duplicate_a_physical_release() {
    let left = |state| Event::Button {
        button: MouseButton::Left,
        state,
    };
    let scroll = Event::Scroll {
        h120: -120,
        v120: 0,
    };
    for (direction, source, other) in [(Direction::AddShift, Y, Z), (Direction::RemoveShift, Z, Y)]
    {
        for side in [SHIFT, RSHIFT] {
            for interrupt in [
                vec![down(other), up(other)],
                vec![left(Down), left(Up)],
                vec![scroll],
                vec![up(CTRL)],
                if direction == Direction::AddShift {
                    vec![down(side), up(side)]
                } else {
                    vec![up(side)]
                },
            ] {
                let mut raw = vec![down(CTRL)];
                if direction == Direction::RemoveShift {
                    raw.push(down(side));
                }
                raw.push(down(source));
                raw.extend(&interrupt);
                raw.push(up(source));
                if direction == Direction::RemoveShift && !interrupt.contains(&up(side)) {
                    raw.push(up(side));
                }
                if !interrupt.contains(&up(CTRL)) {
                    raw.push(up(CTRL));
                }
                let delivered = send(&mut active(direction), &raw);
                balanced(&delivered);
                assert!(!delivered.contains(&up(source)));
                assert!(!delivered.contains(&down(source)));
                if interrupt[0] == left(Down) || interrupt[0] == scroll {
                    let mut held = PressedState::default();
                    for e in delivered.iter().take_while(|&&e| e != interrupt[0]) {
                        held.apply(e);
                    }
                    assert_eq!(
                        held.keys.contains(&side),
                        direction == Direction::RemoveShift
                    );
                    assert!(!held.keys.contains(&other));
                }
            }
        }
    }
}

#[test]
fn system_keys_altgr_both_sides_button_holds_and_unselected_combinations_pass_through() {
    let mut s = active(Direction::AddShift);
    for extra in [
        HidKey::keyboard(0xe2),
        HidKey::keyboard(0xe3),
        HidKey::keyboard(0xe6),
        HidKey::keyboard(0xe7),
        SHIFT,
        RCTRL,
        HidKey::keyboard(4),
    ] {
        let raw = [down(CTRL), down(extra), down(C), up(C), up(extra), up(CTRL)];
        assert_eq!(send(&mut s, &raw), raw);
    }
    let raw = [
        down(CTRL),
        Event::Button {
            button: MouseButton::Right,
            state: Down,
        },
        down(V),
        up(V),
        Event::Button {
            button: MouseButton::Right,
            state: Up,
        },
        up(CTRL),
    ];
    assert_eq!(send(&mut s, &raw), raw);
    let raw = [
        down(CTRL),
        down(HidKey::keyboard(0x4c)),
        up(HidKey::keyboard(0x4c)),
        up(CTRL),
    ];
    assert_eq!(send(&mut s, &raw), raw);
    let raw = [down(C), up(C)];
    assert_eq!(send(&mut s, &raw), raw);
}

#[test]
fn a_layout_or_binding_change_cannot_redirect_a_release_and_a_new_lease_starts_clean() {
    let mut s = active(Direction::AddShift);
    let position = Event::PointerAbsolute(Position::new(1.5, 2.));
    let mut delivered = send(&mut s, &[down(CTRL), down(Y), position]);
    assert_eq!(delivered, [down(CTRL), down(SHIFT), down(Z), position]);
    s.reserve(&config::HotkeyBindings {
        emergency_release: "Ctrl+Shift+Z".into(),
        ..Default::default()
    });
    let tail = [down(Y), up(Y), up(CTRL)];
    delivered.extend(send(&mut s, &[up(Y)]));
    delivered.extend(send(&mut s, &tail));
    assert_eq!(
        &delivered[4..],
        &[up(Z), up(SHIFT), down(Y), up(Y), up(CTRL)]
    );
    balanced(&delivered);
    assert_eq!(
        send(&mut s, &[down(CTRL), down(V)]),
        [down(CTRL), down(SHIFT), down(V)]
    );
    s.enter(None);
    s.enter(Some(NodeId::new([2; 32])));
    let raw = [down(CTRL), down(V), up(V), up(CTRL)];
    assert_eq!(send(&mut s, &raw), raw);
    s.enter(Some(NodeId::new([1; 32])));
    assert_eq!(send(&mut s, &[down(V), up(V)]), [down(V), up(V)]);
}
