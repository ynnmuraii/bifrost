//! Source-only calibration. The entry point is already logical; scale subsequent
//! deltas once, never the entry, a held button or the local system cursor.

use config::PointerProfile;
use geometry::{DisplayId, NodeId, Point};
use protocol::{
    ipc::{self, gui_frame::Msg, PointerOperation},
    wire,
};
use std::collections::BTreeMap;

use super::{workspace, InputEvent, Session, TimedInput};
use crate::gui::Replies;

const PREVIEW_MS: u64 = 45_000;

struct Preview {
    node: NodeId,
    profile: PointerProfile,
    out: Replies,
    connection: [u8; 16],
    generation: [u8; 16],
    until: u64,
}

#[derive(Default)]
pub(super) struct Pointer {
    saved: BTreeMap<NodeId, PointerProfile>,
    trial: Option<Preview>,
    active: Option<Active>,
}

struct Active {
    peer: NodeId,
    lease: focus_router::LeaseId,
    source: Option<DisplayId>,
    target: Option<DisplayId>,
    gain: f64,
    wheel: Wheel,
}

/// Remainders are independent, signed hundredths of one wire unit. A new
/// lease or sensitivity starts clean, so a fraction never follows another user.
struct Wheel {
    gains: [i64; 2],
    residual: [i64; 2],
}

impl Wheel {
    fn new(profile: PointerProfile) -> Self {
        let gains = [profile.reverse_horizontal, profile.reverse_vertical]
            .map(|reverse| i64::from(profile.scroll_percent) * if reverse { -1 } else { 1 });
        Self {
            gains,
            residual: [0; 2],
        }
    }

    fn adjust(&mut self, events: &mut Vec<TimedInput>) {
        if self.gains == [100, 100] {
            return;
        }
        // capture_runs ends on the first discrete event, if there is one.
        let Some((InputEvent::Scroll { h120, v120 }, _)) = events.last_mut() else {
            return;
        };
        for (index, amount) in [&mut *h120, &mut *v120].into_iter().enumerate() {
            let raw = i64::from(*amount) * self.gains[index] + self.residual[index];
            self.residual[index] = raw % 100;
            *amount = (raw / 100).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        }
        if *h120 == 0 && *v120 == 0 {
            events.pop();
        }
    }
}

impl Pointer {
    pub(super) fn saved(&self, peer: NodeId) -> PointerProfile {
        self.saved.get(&peer).copied().unwrap_or_default()
    }

    pub(super) fn remaining(&self, node: NodeId, now: u64) -> u32 {
        self.trial
            .as_ref()
            .filter(|p| p.node == node)
            .map_or(0, |p| p.until.saturating_sub(now).div_ceil(1000) as u32)
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.trial.as_ref().map(|p| p.until)
    }

    pub(super) fn interrupt(&mut self) {
        self.trial = None;
        self.invalidate();
    }

    pub(super) fn invalidate(&mut self) {
        self.active = None;
    }

    pub(super) fn applied(&mut self, node: NodeId, value: PointerProfile) {
        if value == PointerProfile::default() {
            self.saved.remove(&node);
        } else {
            self.saved.insert(node, value);
        }
        if self.trial.as_ref().is_some_and(|p| p.node == node) {
            self.trial = None;
        }
        self.invalidate();
    }

    pub(super) fn motion(&self, delta: Point, base: f64) -> Point {
        let gain = self.active.as_ref().map_or(base, |active| active.gain);
        Point::new(delta.x * gain, delta.y * gain)
    }

    pub(super) fn scroll(&mut self, events: &mut Vec<TimedInput>) {
        if let Some(active) = &mut self.active {
            active.wheel.adjust(events);
        }
    }
}

/// Millimetres per logical unit. A manual diagonal takes precedence; an
/// implausible or missing report never creates a compensating multiplier.
fn pitch(display: &wire::Display, inches: Option<f64>) -> Option<f64> {
    let rect = display.logical_bounds.as_ref()?;
    if !(rect.width > 0.0 && rect.height > 0.0) {
        return None;
    }
    let diagonal = match inches {
        Some(value) => value * 25.4,
        None => {
            let p = display.physical_size.as_ref()?;
            let ratio = (p.width_mm / p.height_mm) / (rect.width / rect.height);
            if !(30.0..=2000.0).contains(&p.width_mm)
                || !(30.0..=2000.0).contains(&p.height_mm)
                || !(0.85..=1.15).contains(&ratio)
            {
                return None;
            }
            p.width_mm.hypot(p.height_mm)
        }
    };
    let logical = rect.width.hypot(rect.height);
    let plausible = match inches {
        Some(inches) => (3.0..=120.0).contains(&inches),
        None => (5.0..=100.0).contains(&(diagonal / 25.4)),
    };
    (logical.is_finite() && plausible).then_some(diagonal / logical)
}

fn scale(base: f64, profile: PointerProfile, panels: Option<(f64, f64)>) -> f64 {
    let distance = panels
        .filter(|_| profile.match_distance)
        .map_or(1.0, |(source, target)| (source / target).clamp(0.25, 4.0));
    let adjusted = base * (f64::from(profile.motion_percent) / 100.0) * distance;
    if adjusted.is_finite() && adjusted > 0.0 {
        adjusted
    } else {
        base
    }
}

impl Session {
    pub(crate) fn set_pointer_source(&mut self, profiles: BTreeMap<String, PointerProfile>) {
        self.pointer.saved = profiles
            .into_iter()
            .filter_map(|(id, value)| Some((NodeId::new(config::node_id_from_hex(&id)?), value)))
            .collect();
        self.pointer.invalidate();
    }

    fn panel_pitch(&self, node: NodeId, id: &DisplayId) -> Option<f64> {
        let displays = if node == self.node_id {
            &self.local_hello.displays
        } else {
            &self.peer_displays.get(&node)?.1
        };
        let display = displays.iter().find(|display| display.id == id.as_str())?;
        let manual = self
            .layout
            .map
            .displays
            .iter()
            .find(|row| {
                row.size_mode == config::SizeMode::Manual
                    && row.display_id == id.as_str()
                    && (row.node_id == "self" && node == self.node_id
                        || config::node_id_from_hex(
                            row.node_id.strip_prefix("peer:").unwrap_or(&row.node_id),
                        ) == Some(*node.as_bytes()))
            })
            .and_then(|row| row.diagonal_inches);
        pitch(display, manual)
    }

    /// Compute once per lease and display basis, not per polling sample.
    pub(super) fn prepare_pointer(&mut self, peer: NodeId, lease: focus_router::LeaseId) {
        let source = self.local_pointer.as_ref().map(|p| &p.display_id);
        let target = self.remote_pointer.as_ref().map(|p| &p.display_id);
        if self.pointer.active.as_ref().is_some_and(|active| {
            active.peer == peer
                && active.lease == lease
                && active.source.as_ref() == source
                && active.target.as_ref() == target
        }) {
            return;
        }
        let profile = self
            .pointer
            .trial
            .as_ref()
            .filter(|trial| trial.node == peer)
            .map_or_else(|| self.pointer.saved(peer), |p| p.profile);
        let panels = source
            .zip(target)
            .filter(|_| profile.match_distance)
            .and_then(|(a, b)| {
                Some((
                    self.panel_pitch(self.node_id, a)?,
                    self.panel_pitch(peer, b)?,
                ))
            });
        self.pointer.active = Some(Active {
            peer,
            lease,
            source: source.cloned(),
            target: target.cloned(),
            gain: scale(self.pointer_gain, profile, panels),
            wheel: Wheel::new(profile),
        });
    }

    pub(super) fn service_pointer(&mut self) {
        if self.pointer.trial.as_ref().is_some_and(|p| {
            self.now_ms() >= p.until
                || p.out.is_closed()
                || !self.router.is_owner()
                || self.link_generations.get(&p.node) != Some(&p.generation)
        }) {
            self.pointer.interrupt();
        }
    }

    pub(super) fn set_pointer(
        &mut self,
        id: u64,
        connection: [u8; 16],
        out: Replies,
        request: ipc::SetPointer,
    ) {
        self.service_pointer();
        let result = if id == 0 {
            Err("BAD_REQUEST")
        } else if self.pending_preference.is_some()
            && request.operation() != PointerOperation::Revert
        {
            Err("SETTINGS_BUSY")
        } else {
            self.pointer_request(connection, &out, &request)
        };
        if let Ok(Some(edit)) = result {
            self.save_preference(id, out, edit);
        } else {
            let _ = out.try_send((
                id,
                Msg::OpResult(ipc::OpResult {
                    ok: result.is_ok(),
                    error_code: result.err().unwrap_or_default().into(),
                }),
            ));
        }
    }

    fn pointer_request(
        &mut self,
        connection: [u8; 16],
        out: &Replies,
        request: &ipc::SetPointer,
    ) -> Result<Option<workspace::Edit>, &'static str> {
        let node = NodeId::new(
            request
                .peer_node_id
                .as_slice()
                .try_into()
                .map_err(|_| "BAD_REQUEST")?,
        );
        if node == self.node_id || !self.trust.is_trusted(&node) {
            return Err("UNKNOWN_PEER");
        }
        if self
            .pointer
            .trial
            .as_ref()
            .is_some_and(|p| p.connection != connection)
        {
            return Err("SETTINGS_BUSY");
        }
        if request.operation() == PointerOperation::Revert {
            if self.pointer.trial.as_ref().is_some_and(|p| p.node == node) {
                self.pointer.trial = None;
                self.pointer.invalidate();
            }
            return Ok(None);
        }
        let profile = PointerProfile::try_from(request.profile.ok_or("BAD_REQUEST")?)?;
        match request.operation() {
            PointerOperation::Try => {
                if !self.router.is_owner() || !self.router.can_be_source() {
                    return Err("POINTER_OFFLINE");
                }
                let generation = *self.link_generations.get(&node).ok_or("POINTER_OFFLINE")?;
                self.pointer.trial = Some(Preview {
                    node,
                    profile,
                    out: out.clone(),
                    connection,
                    generation,
                    until: self.now_ms() + PREVIEW_MS,
                });
                self.pointer.invalidate();
                Ok(None)
            }
            PointerOperation::Save => Ok(Some(workspace::Edit::Pointer(node, profile))),
            _ => Err("BAD_REQUEST"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_distance_uses_logical_pitch_not_native_pixels_and_missing_sizes_stay_neutral() {
        let panel = wire::Display {
            logical_bounds: Some(wire::Rect {
                width: 1920.0,
                height: 1080.0,
                ..Default::default()
            }),
            scale_x: 2.0,
            scale_y: 2.0,
            physical_size: Some(wire::PhysicalSize {
                width_mm: 480.0,
                height_mm: 270.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let a = pitch(&panel, None).unwrap();
        let b = pitch(&panel, Some(480.0_f64.hypot(270.0) / 25.4 / 2.0)).unwrap();
        let mut p = PointerProfile {
            motion_percent: 125,
            ..Default::default()
        };
        assert_eq!(scale(0.8, p, Some((a, b))), 1.0);
        p.match_distance = true;
        assert!((scale(0.8, p, Some((a, b))) - 2.0).abs() < 1e-10);
        assert!((scale(0.8, p, Some((b, a))) - 0.5).abs() < 1e-10);
        let mut unknown = panel;
        unknown.physical_size.as_mut().unwrap().width_mm = f64::NAN;
        assert_eq!(scale(0.8, p, Some(a).zip(pitch(&unknown, None))), 1.0);
        unknown.physical_size = None;
        assert_eq!(pitch(&unknown, None), None);
        for inches in [3.0, 120.0] {
            let actual = pitch(&unknown, Some(inches)).unwrap();
            assert!((actual * 1920.0_f64.hypot(1080.0) - inches * 25.4).abs() < 1e-8);
        }
    }

    #[test]
    fn fractional_wheel_accumulates_per_axis_and_never_steals_the_previous_timestamp() {
        let mut wheel = Wheel::new(PointerProfile {
            scroll_percent: 25,
            reverse_vertical: true,
            ..Default::default()
        });
        let motion = (
            InputEvent::PointerAbsolute(input_model::Position::new(1.0, 2.0)),
            Some(1),
        );
        for (i, (h, v)) in [(1, 1), (1, -1), (1, 3), (1, 1)].into_iter().enumerate() {
            let mut events = vec![motion, (InputEvent::Scroll { h120: h, v120: v }, Some(2))];
            wheel.adjust(&mut events);
            if i < 3 {
                assert_eq!(events, [motion]);
            } else {
                assert_eq!(
                    events,
                    [motion, (InputEvent::Scroll { h120: 1, v120: -1 }, Some(2))]
                );
            }
        }
        let mut fast = Wheel::new(PointerProfile {
            scroll_percent: 400,
            reverse_horizontal: true,
            ..Default::default()
        });
        let mut events = vec![(
            InputEvent::Scroll {
                h120: i32::MIN,
                v120: i32::MIN,
            },
            None,
        )];
        fast.adjust(&mut events);
        assert_eq!(
            events[0].0,
            InputEvent::Scroll {
                h120: i32::MAX,
                v120: i32::MIN
            }
        );
    }

    #[tokio::test]
    async fn trial_cannot_survive_expiry_or_replacement_of_the_authenticated_link() {
        let mut fixture = super::super::test_support::build_coordinator("pointer-ttl").await;
        let s = &mut fixture.session;
        let node = NodeId::new([2; 32]);
        let (out, _rx) = Replies::channel(4);
        let fast = PointerProfile {
            motion_percent: 200,
            ..Default::default()
        };
        s.set_pointer_source(
            [(
                crate::command::node_id_hex(&node),
                PointerProfile {
                    motion_percent: 50,
                    ..Default::default()
                },
            )]
            .into(),
        );
        s.link_generations.insert(node, [4; 16]);
        for (until, generation) in [(0, [4; 16]), (u64::MAX, [8; 16]), (u64::MAX, [4; 16])] {
            s.pointer.trial = Some(Preview {
                node,
                profile: fast,
                connection: [1; 16],
                out: out.clone(),
                generation,
                until,
            });
            s.pointer.invalidate();
            s.prepare_pointer(node, [6; 16]);
            let delta = Point::new(-8., 4.);
            assert_eq!(s.pointer.motion(delta, 1.), Point::new(-16., 8.));
            if generation == [4; 16] && until > 0 {
                s.feed(focus_router::Input::Local(
                    focus_router::LocalInput::SuspendOrLock,
                ))
                .await;
            }
            s.service_pointer();
            s.prepare_pointer(node, [6; 16]);
            assert_eq!(s.pointer.motion(delta, 1.), Point::new(-4., 2.));
            s.prepare_pointer(NodeId::new([3; 32]), [6; 16]);
            assert_eq!(s.pointer.motion(delta, 1.), delta);
        }
    }
}
