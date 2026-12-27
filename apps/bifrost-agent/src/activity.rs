//! A follower observes locally. Only a completed gesture, never the events,
//! may leave this process. The native source already filters injection and repeat.
use input_model::{InputEvent, KeyState, Position};
use std::time::{Duration, Instant};

const MOTION_WINDOW: Duration = Duration::from_millis(250);
const PRESS_WINDOW: Duration = Duration::from_millis(750);

#[derive(Debug)]
pub(crate) struct Watch {
    pub generation: u64,
    threshold_squared: f64,
    motion: Option<(Instant, Position, Position)>,
    press: Option<(Instant, InputEvent)>,
}

impl Watch {
    pub fn new(generation: u64, threshold: u32) -> Self {
        Self {
            generation,
            // Never infer a change of driver from sub-pixel jitter, even if
            // receiver takeover was configured to react to any motion.
            threshold_squared: f64::from(threshold.max(6)).powi(2),
            motion: None,
            press: None,
        }
    }

    pub fn observe(&mut self, event: InputEvent, now: Instant) -> bool {
        use InputEvent::*;
        match event {
            PointerAbsolute(p) if p.x.is_finite() && p.y.is_finite() => {
                let Some((start, anchor, previous)) = self.motion else {
                    self.motion = Some((now, p, p));
                    return false;
                };
                if now.duration_since(start) > MOTION_WINDOW {
                    self.motion = Some((now, p, p));
                    return false;
                }
                if previous == p {
                    return false;
                }
                self.motion = Some((start, anchor, p));
                // Ignore a single pointer seed or warp. Count net displacement,
                // not the length of the path traced by a vibrating trackpad.
                if previous != anchor
                    && (p.x - anchor.x).powi(2) + (p.y - anchor.y).powi(2) >= self.threshold_squared
                {
                    self.motion = None;
                    return self.press.is_none();
                }
                false
            }
            Key {
                state: KeyState::Up,
                ..
            }
            | Button {
                state: KeyState::Up,
                ..
            } => {
                self.motion = None;
                self.press
                    .take()
                    .is_some_and(|(at, up)| up == event && now.duration_since(at) <= PRESS_WINDOW)
            }
            _ => {
                self.motion = None;
                self.press = match event {
                    Key { key, .. }
                        if key.page == input_model::HID_PAGE_KEYBOARD
                            && (4..0xe0).contains(&key.usage) =>
                    {
                        Some((
                            now,
                            Key {
                                key,
                                state: KeyState::Up,
                            },
                        ))
                    }
                    Button { button, .. } => Some((
                        now,
                        Button {
                            button,
                            state: KeyState::Up,
                        },
                    )),
                    _ => None,
                };
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use input_model::HidKey;

    #[test]
    fn activity_rejects_jitter_an_isolated_jump_and_slow_drift() {
        let mut watch = Watch::new(1, 12);
        let mut at = Instant::now();
        let point = |x| InputEvent::PointerAbsolute(Position::new(x, 43.));
        for x in [20., 21., 19., 20., 18., 20.].into_iter().cycle().take(100) {
            assert!(!watch.observe(point(x), at));
            at += Duration::from_millis(1);
        }
        for x in [100., 500., 800.] {
            at += MOTION_WINDOW + Duration::from_millis(1);
            assert!(!watch.observe(point(x), at));
        }
        assert!(!watch.observe(point(820.), at));
        assert!(!watch.observe(point(820.), at));
        assert!(watch.observe(point(824.), at));
    }

    #[test]
    fn activity_needs_a_matching_fresh_release_not_a_modifier_or_wheel() {
        let mut watch = Watch::new(4, 12);
        let start = Instant::now();
        let key = |usage, state| InputEvent::Key {
            key: HidKey::keyboard(usage),
            state,
        };
        use KeyState::{Down, Up};
        for e in [
            key(4, Up),
            key(224, Down),
            key(224, Up),
            InputEvent::Scroll { h120: 0, v120: 120 },
            key(4, Down),
            key(5, Up),
            key(4, Up),
            key(4, Down),
        ] {
            assert!(!watch.observe(e, start));
        }
        let late = start + Duration::from_secs(2);
        assert!(!watch.observe(key(4, Up), late));
        assert!(!watch.observe(key(4, Down), late));
        assert!(watch.observe(key(4, Up), late));
    }
}
