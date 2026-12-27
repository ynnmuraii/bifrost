//! Small static marks. The compositor gets only the bounds of the glyph, not a
//! desktop-sized transparent window. X11 uses the same opaque runs as its Shape mask.

use crate::{Edge, ACCENT};

const BLACK: u32 = 0xff101010;
const WHITE: u32 = 0xfffff8e9;
const ORANGE: u32 = 0xff000000 | ACCENT;

#[derive(Clone, Copy, Debug)]
enum Shape {
    Guide { edge: Edge, along: i32 },
    Locator,
    Language { russian: bool },
}

/// Coordinates are relative to the selected output, already in its drawing units.
#[derive(Clone, Copy, Debug)]
pub struct Marker {
    shape: Shape,
    origin: [i32; 2],
    size: [u32; 2],
    unit: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct Bar {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub argb: u32,
}

impl Marker {
    /// A fixed, high-contrast reference line exactly at the chosen fraction of the edge.
    pub fn guide(size: [i32; 2], edge: Edge, fraction: f64, scale: f64) -> Option<Self> {
        if !(0.0..=1.0).contains(&fraction) || !(0.25..=8.0).contains(&scale) {
            return None;
        }
        let unit = (scale.round() as i32).clamp(1, 4);
        let swap = |pair: [i32; 2]| {
            if edge.is_horizontal() {
                [pair[1], pair[0]]
            } else {
                pair
            }
        };
        let [depth, length] = swap(size);
        let (w, h) = (82 * unit, 33 * unit);
        if depth < w || length < h {
            return None;
        }
        let mark = (fraction * f64::from(length - 1)).round() as i32;
        let y = (mark - h / 2).clamp(0, length - h);
        let x = if matches!(edge, Edge::Bottom | Edge::Right) {
            depth - w
        } else {
            0
        };
        Some(Self {
            shape: Shape::Guide {
                edge,
                along: mark - y,
            },
            origin: swap([x, y]),
            size: swap([w, h]).map(|n| n as u32),
            unit,
        })
    }

    /// A top-centred badge, away from the point where a pointer just arrived.
    pub fn language(size: [i32; 2], scale: f64, russian: bool) -> Option<Self> {
        if !(0.25..=8.).contains(&scale) {
            return None;
        }
        let unit = (scale.round() as i32).clamp(1, 4);
        let (w, h) = (58 * unit, 34 * unit);
        if size[0] < w || size[1] < h + 12 * unit {
            return None;
        }
        Some(Self {
            shape: Shape::Language { russian },
            origin: [(size[0] - w) / 2, 12 * unit],
            size: [w as u32, h as u32],
            unit,
        })
    }

    /// The centre is left entirely transparent: finding a pointer must not cover it.
    pub fn locator(at: [i32; 2], scale: f64) -> Option<Self> {
        if !(0.25..=8.0).contains(&scale) {
            return None;
        }
        let unit = (scale.round() as i32).clamp(1, 4);
        let radius = 36 * unit;
        Some(Self {
            shape: Shape::Locator,
            origin: [at[0].checked_sub(radius)?, at[1].checked_sub(radius)?],
            size: [(radius * 2) as u32; 2],
            unit,
        })
    }

    pub const fn origin(self) -> [i32; 2] {
        self.origin
    }
    pub const fn size(self) -> [u32; 2] {
        self.size
    }

    pub fn bars(self, mut paint: impl FnMut(Bar)) {
        let u = self.unit;
        let mut bar = |x: i32, y: i32, w: i32, h: i32, argb| {
            let x0 = x.max(0);
            let y0 = y.max(0);
            let x1 = (x + w).min(self.size[0] as i32);
            let y1 = (y + h).min(self.size[1] as i32);
            if x1 > x0 && y1 > y0 {
                paint(Bar {
                    x: x0 as u16,
                    y: y0 as u16,
                    w: (x1 - x0) as u16,
                    h: (y1 - y0) as u16,
                    argb,
                });
            }
        };
        match self.shape {
            Shape::Guide { edge, along } => {
                let mut line = |start: i32, width: i32, radius: i32, color| {
                    let x = match edge {
                        Edge::Left | Edge::Top => start,
                        _ => 82 - start - width,
                    } * u;
                    let y = along - radius * u;
                    let h = 2 * radius * u + 1;
                    if edge.is_horizontal() {
                        bar(y, x, h, width * u, color);
                    } else {
                        bar(x, y, width * u, h, color);
                    }
                };
                line(0, 82, 3, BLACK);
                line(0, 80, 2, WHITE);
                line(0, 79, 1, ORANGE);
                line(6, 7, 16, BLACK);
                line(7, 5, 15, WHITE);
                line(8, 3, 14, ORANGE);
            }
            Shape::Language { russian } => {
                // Two small monospaced glyphs. No platform font or window focus needed.
                let letters = if russian {
                    [[30, 17, 17, 30, 20, 18, 17], [17, 17, 17, 17, 17, 17, 14]]
                // RU
                } else {
                    [[31, 16, 16, 30, 16, 16, 31], [17, 25, 25, 21, 19, 19, 17]]
                    // EN
                };
                bar(0, 0, 58 * u, 34 * u, BLACK);
                bar(0, 31 * u, 58 * u, 3 * u, ORANGE);
                for (i, glyph) in letters.iter().enumerate() {
                    for (row, bits) in glyph.iter().enumerate() {
                        for col in 0..5 {
                            if bits & (16 >> col) != 0 {
                                bar(
                                    (11 + i as i32 * 21 + col * 3) * u,
                                    (5 + row as i32 * 3) * u,
                                    3 * u,
                                    3 * u,
                                    WHITE,
                                );
                            }
                        }
                    }
                }
            }
            Shape::Locator => {
                for (offset, thick, color) in [(0, 9, BLACK), (1, 7, WHITE), (3, 3, ORANGE)] {
                    for reverse_x in [false, true] {
                        for reverse_y in [false, true] {
                            for (w, h) in [(thick, 21 - offset), (21 - offset, thick)] {
                                let x = if reverse_x { 72 - offset - w } else { offset };
                                let y = if reverse_y { 72 - offset - h } else { offset };
                                bar(x * u, y * u, w * u, h * u, color);
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn draw(self, pixels: &mut [u32]) {
        let stride = self.size[0] as usize;
        pixels.fill(0);
        self.bars(|run| {
            for y in run.y..run.y + run.h {
                let start = usize::from(y) * stride + usize::from(run.x);
                pixels[start..start + usize::from(run.w)].fill(run.argb);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_crosses_the_correct_border_even_at_the_extremes_on_scaled_displays() {
        let size = [2560, 1440];
        for edge in [Edge::Top, Edge::Right, Edge::Bottom, Edge::Left] {
            for at in [0.0, 0.2, 0.75, 1.0] {
                let m = Marker::guide(size, edge, at, 2.0).unwrap();
                let [x, y] = m.origin();
                let [w, h] = m.size();
                assert!(x >= 0 && y >= 0 && x + w as i32 <= size[0] && y + h as i32 <= size[1]);
                let mut pixels = vec![0; (w * h) as usize];
                m.draw(&mut pixels);
                let a = (at * 2559.0).round() as i32;
                let b = (at * 1439.0).round() as i32;
                let (px, py) = match edge {
                    Edge::Top => (a, 0),
                    Edge::Bottom => (a, 1439),
                    Edge::Left => (0, b),
                    Edge::Right => (2559, b),
                };
                assert_eq!(
                    pixels[(py - y) as usize * w as usize + (px - x) as usize],
                    ORANGE
                );
            }
        }
        assert!(Marker::guide(size, Edge::Left, f64::NAN, 1.0).is_none());
        assert!(Marker::guide([1, 1], Edge::Left, 0.5, 1.0).is_none());
    }

    #[test]
    fn language_badge_stays_on_the_selected_screen_and_the_two_glyphs_differ() {
        assert!(Marker::language([40, 40], 1., false).is_none());
        let render = |ru| {
            let m = Marker::language([900, 480], 2., ru).unwrap();
            let [w, h] = m.size();
            assert_eq!(m.origin()[0] * 2 + w as i32, 900);
            let mut pixels = vec![0; (w * h) as usize];
            m.draw(&mut pixels);
            assert!(pixels.contains(&WHITE) && pixels.contains(&ORANGE));
            pixels
        };
        assert_ne!(render(false), render(true));
    }

    #[test]
    fn locator_has_a_clear_centre_on_negative_monitor_origins() {
        let m = Marker::locator([-600, 200], 1.0).unwrap();
        assert_eq!(m.origin(), [-636, 164]);
        let mut pixels = vec![1; 72 * 72];
        m.draw(&mut pixels);
        for row in &pixels.as_chunks::<72>().0[18..54] {
            assert!(row[18..54].iter().all(|px| *px == 0));
        }
        assert_eq!(pixels[4 * 72 + 4], ORANGE);
        assert_eq!(pixels[67 * 72 + 67], ORANGE);
    }
}
