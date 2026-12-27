//! The desktop's position is physical; the content size is in logical units.
//! Keep only geometry. Persisting egui memory would also persist widget state.

use eframe::egui;
use serde::{Deserialize, Serialize};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    monitor::MonitorHandle,
    window::Window,
};

pub(crate) const MIN: [f32; 2] = [760., 520.];
pub(crate) const INITIAL: [f32; 2] = [1280., 800.];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub size: [u16; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<[i32; 2]>,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Clone, Copy)]
struct Screen {
    origin: [i32; 2],
    size: [u32; 2],
    scale: f64,
}

impl From<MonitorHandle> for Screen {
    fn from(m: MonitorHandle) -> Self {
        let origin = m.position();
        let size = m.size();
        Self {
            origin: [origin.x, origin.y],
            size: [size.width, size.height],
            scale: m.scale_factor(),
        }
    }
}

impl Screen {
    fn contains(self, point: [i32; 2]) -> bool {
        (0..2).all(|i| {
            point[i]
                .checked_sub(self.origin[i])
                .is_some_and(|x| x >= 0 && (x as u32) < self.size[i])
        })
    }

    fn fit(self, saved: Option<Placement>) -> Fit {
        // Leave space for the title bar and the desktop panel. Use a smaller
        // logical floor on very small screens instead of hiding the close button.
        let available = [
            self.size[0]
                .saturating_sub((16. * self.scale) as u32)
                .max(1),
            self.size[1]
                .saturating_sub((64. * self.scale) as u32)
                .max(1),
        ];
        let physical = |logical: f32| (f64::from(logical) * self.scale).round() as u32;
        let min = std::array::from_fn(|i| physical(MIN[i]).min(available[i]));
        let requested: [u32; 2] = std::array::from_fn(|i| {
            physical(saved.map_or(INITIAL[i], |p| f32::from(p.size[i]))).max(min[i])
        });
        // The panel allowance is for recovery, not for overriding a valid
        // placement the user chose on this screen.
        if let Some(position) = saved.and_then(|p| p.position).filter(|p| self.contains(*p)) {
            if (0..2).all(|i| requested[i] <= self.size[i] - (position[i] - self.origin[i]) as u32)
            {
                return Fit {
                    min,
                    size: requested,
                    position: Some(position),
                };
            }
        }
        let size = std::array::from_fn(|i| requested[i].min(available[i]));
        let position = saved.and_then(|p| p.position).map(|p| {
            let same_screen = self.contains(p);
            std::array::from_fn(|i| {
                let start = self.origin[i];
                let spare = i32::try_from(available[i] - size[i]).unwrap_or(i32::MAX);
                if same_screen {
                    p[i].clamp(start, start.saturating_add(spare))
                } else {
                    start.saturating_add(spare / 2)
                }
            })
        });
        Fit {
            min,
            size,
            position,
        }
    }
}
struct Fit {
    min: [u32; 2],
    size: [u32; 2],
    position: Option<[i32; 2]>,
}

pub(crate) const PANEL_SIZE: [f32; 2] = [492., 438.];

impl Screen {
    fn panel_fit(self, cursor: [i32; 2]) -> ([i32; 2], [u32; 2]) {
        let logical = |n: f32| (f64::from(n) * self.scale).round() as u32;
        let mut position = [0; 2];
        let mut size = [0; 2];
        for i in 0..2 {
            let margin = logical(if i == 0 { 10. } else { 44. }).min(self.size[i] / 5);
            let space = self.size[i] - 2 * margin;
            size[i] = logical(PANEL_SIZE[i]).min(space);
            let low = self.origin[i].saturating_add(margin as i32);
            let high = low.saturating_add((space - size[i]) as i32);
            let offset = logical(14.) as i32;
            let near = cursor[i].saturating_add(offset);
            let far = cursor[i]
                .saturating_sub(offset)
                .saturating_sub(size[i] as i32);
            position[i] = if near <= high { near } else { far }.clamp(low, high);
        }
        (position, size)
    }
}

pub(crate) fn position_panel(window: &Window) {
    if window.outer_position().is_err() {
        return;
    }
    let Some(point) = bifrost_desktop::cursor_position() else {
        return;
    };
    let Some(screen) = window
        .available_monitors()
        .map(Screen::from)
        .find(|m| m.contains(point))
    else {
        return;
    };
    let ([x, y], [w, h]) = screen.panel_fit(point);
    window.set_outer_position(PhysicalPosition::new(x, y));
    if window.inner_size() != PhysicalSize::new(w, h) {
        let _ = window.request_inner_size(PhysicalSize::new(w, h));
    }
}

/// Called before the first paint. Wayland placement belongs to the compositor.
pub(crate) fn restore(window: &Window, saved: Option<Placement>) {
    let screen = saved
        .and_then(|p| p.position)
        .and_then(|pos| {
            window
                .available_monitors()
                .map(Screen::from)
                .find(|m| m.contains(pos))
        })
        .or_else(|| {
            window
                .current_monitor()
                .or_else(|| window.primary_monitor())
                .map(Screen::from)
        });
    let Some(screen) = screen.filter(|m| m.size[0] > 0 && m.size[1] > 0) else {
        return;
    };
    let fit = screen.fit(saved);
    window.set_min_inner_size(Some(PhysicalSize::new(fit.min[0], fit.min[1])));
    if let Some([x, y]) = fit.position.filter(|_| window.outer_position().is_ok()) {
        window.set_outer_position(PhysicalPosition::new(x, y));
    }
    let target = PhysicalSize::new(fit.size[0], fit.size[1]);
    if window.inner_size() != target {
        let _ = window.request_inner_size(target);
    }
    if saved.is_some_and(|p| p.maximized) {
        window.set_maximized(true);
    }
}

/// Record the most recent normal rectangle while it is available. Minimized
/// coordinates on Windows are sentinels. Wayland still reports content size.
pub(crate) fn observe(ctx: &egui::Context, last: Option<Placement>) -> Option<Placement> {
    let zoom = ctx.zoom_factor();
    ctx.input(|i| {
        let v = i.viewport();
        if v.minimized == Some(true) || v.fullscreen == Some(true) {
            return last;
        }
        if v.maximized == Some(true) {
            return Some(Placement {
                maximized: true,
                ..last.unwrap_or(Placement {
                    size: INITIAL.map(|s| s as u16),
                    position: None,
                    maximized: false,
                })
            });
        }
        let size = v.inner_rect.unwrap_or_else(|| i.viewport_rect()).size() * zoom;
        if !size.is_finite() || size.min_elem() < 1. {
            return last;
        }
        let position = v.outer_rect.map(|r| {
            let top_left = r.min * i.pixels_per_point();
            [top_left.x.round() as i32, top_left.y.round() as i32]
        });
        Some(Placement {
            size: [size.x.round() as u16, size.y.round() as u16],
            position,
            maximized: false,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_panel_stays_on_the_pointer_display_at_each_corner_and_scale() {
        for scale in [1., 1.25, 1.5, 2.] {
            let screen = Screen {
                origin: [-1280, -120],
                size: [1280, 720],
                scale,
            };
            for x in [-1280, -640, -1] {
                for y in [-120, 240, 599] {
                    let (p, size) = screen.panel_fit([x, y]);
                    assert!(screen.contains(p));
                    assert!(screen.contains([p[0] + size[0] as i32 - 1, p[1] + size[1] as i32 - 1]));
                }
            }
        }
    }

    #[test]
    fn negative_monitors_restore_in_physical_space_and_removed_displays_recover_onscreen() {
        let left = Screen {
            origin: [-2560, -320],
            size: [2560, 1440],
            scale: 1.5,
        };
        let saved = Placement {
            size: [1200, 680],
            position: Some([-2170, -224]),
            maximized: false,
        };
        let same = left.fit(Some(saved));
        assert_eq!(same.position, saved.position);
        assert_eq!(same.size, [1800, 1020]);
        let single = Screen {
            origin: [0, 0],
            size: [1366, 768],
            scale: 1.,
        };
        let restored = single.fit(Some(saved));
        assert_eq!(restored.size, [1200, 680]);
        assert_eq!(restored.position, Some([75, 12]));
        assert!(!left.contains([i32::MAX, i32::MIN]));
    }

    #[test]
    fn minimized_and_maximized_viewports_retain_normal_bounds_and_wayland_keeps_size() {
        let ctx = egui::Context::default();
        let initial = Placement {
            size: [1100, 690],
            position: Some([-2000, 110]),
            maximized: false,
        };
        for (minimized, maximized) in [(true, false), (false, true), (false, false)] {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(840., 540.),
                )),
                ..Default::default()
            };
            let root = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
            root.minimized = Some(minimized);
            root.maximized = Some(maximized);
            root.native_pixels_per_point = Some(1.5);
            let output = ctx.run_ui(input, |ui| {
                let expected = if minimized || maximized {
                    Placement {
                        maximized,
                        ..initial
                    }
                } else {
                    Placement {
                        size: [840, 540],
                        position: None,
                        maximized: false,
                    }
                };
                assert_eq!(observe(ui.ctx(), Some(initial)), Some(expected));
            });
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn title_bar_allowance_does_not_move_a_fitting_user_placement_at_double_scale() {
        let screen = Screen {
            origin: [0, 0],
            size: [1920, 1200],
            scale: 2.,
        };
        let saved = Placement {
            size: [875, 530],
            position: Some([99, 34]),
            maximized: false,
        };
        let fit = screen.fit(Some(saved));
        assert_eq!(fit.position, saved.position);
        assert_eq!(fit.size, [1750, 1060]);
    }

    #[test]
    fn mixed_scale_and_unusable_saved_sizes_never_hide_the_frame() {
        for scale in [1., 1.25, 1.5, 1.75, 2., 2.5] {
            let screen = Screen {
                origin: [0, 0],
                size: [1920, 1080],
                scale,
            };
            for size in [[1, 0], [860, 540], [u16::MAX; 2]] {
                let fit = screen.fit(Some(Placement {
                    size,
                    position: Some([1919, 1079]),
                    maximized: false,
                }));
                let [x, y] = fit.position.unwrap();
                assert!(
                    x >= 0
                        && y >= 0
                        && x as u32 + fit.size[0] <= 1920
                        && y as u32 + fit.size[1] < 1080
                );
                assert!(fit.size[0] >= fit.min[0] && fit.size[1] >= fit.min[1]);
            }
        }
    }
}
