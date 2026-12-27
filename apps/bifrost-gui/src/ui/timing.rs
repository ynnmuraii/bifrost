//! Local scratchpad for one camera viewing the physical mouse and both displays.
//! No clipboard read, video access, IPC or clock comparison between hosts.
use super::{theme::fam, widgets, Palette};
use eframe::egui::{self, Ui};
use ui_text::{fill, milliseconds, text, Key, Lang};

const MAX_SAMPLES: usize = 256;
const TEXT_LIMIT: usize = 4096;

#[derive(Default)]
pub(super) struct Timing {
    rate: String,
    frames: String,
    reading: Reading,
}

#[derive(Debug, Default, PartialEq)]
enum Reading {
    #[default]
    Empty,
    InvalidRate,
    InvalidFrames,
    More(usize),
    Estimate {
        count: usize,
        p95: u32,
        fps: f64,
    },
}

fn estimate(rate: &str, frames: &str) -> Reading {
    if rate.trim().is_empty() && frames.trim().is_empty() {
        return Reading::Empty;
    }
    let decimal;
    let raw = if rate.contains(',') {
        decimal = rate.replace(',', ".");
        &decimal
    } else {
        rate
    };
    let Ok(fps) = raw.trim().parse::<f64>() else {
        return Reading::InvalidRate;
    };
    if !(1.0..=10_000.0).contains(&fps) || rate.len() > 12 {
        return Reading::InvalidRate;
    }
    if frames.len() > TEXT_LIMIT {
        return Reading::InvalidFrames;
    }
    let mut samples = [0; MAX_SAMPLES];
    let mut count = 0;
    for value in frames.split_whitespace() {
        let (Some(slot), Ok(gap)) = (samples.get_mut(count), value.parse::<u32>()) else {
            return Reading::InvalidFrames;
        };
        *slot = gap;
        count += 1;
    }
    if count < 20 {
        return Reading::More(count);
    }
    // Nearest rank: at 20 observations the 19th, not the slowest, determines p95.
    let rank = (95 * count).div_ceil(100) - 1;
    let (_, &mut p95, _) = samples[..count].select_nth_unstable(rank);
    Reading::Estimate { count, p95, fps }
}

fn ids() -> [egui::Id; 2] {
    [egui::Id::new("recording-fps"), egui::Id::new("frame-gaps")]
}

pub(super) fn clear(state: &mut Option<Timing>, ctx: &egui::Context) {
    if state.take().is_some() {
        for id in ids() {
            egui::TextEdit::store_state(ctx, id, Default::default());
        }
    }
}

pub(super) fn show(ui: &mut Ui, pal: &Palette, lang: Lang, state: &mut Option<Timing>) {
    ui.collapsing(text(lang, Key::VideoTitle), |ui| {
        let draft = state.get_or_insert_default();
        widgets::hint(ui, pal, text(lang, Key::VideoHelp));
        let [rate_id, frames_id] = ids();
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            let label = widgets::text(
                ui,
                text(lang, Key::VideoRate),
                13.,
                fam::sans_medium(),
                pal.ink,
            );
            let response = ui
                .add(
                    egui::TextEdit::singleline(&mut draft.rate)
                        .id(rate_id)
                        .char_limit(13)
                        .desired_width(86.)
                        .hint_text("240"),
                )
                .labelled_by(label.id);
            widgets::focus_ring(ui, pal, &response);
            changed |= response.changed();
        });
        let label = widgets::text(
            ui,
            text(lang, Key::VideoGaps),
            13.,
            fam::sans_medium(),
            pal.ink,
        );
        egui::ScrollArea::vertical()
            .id_salt("timing-samples")
            .max_height(88.)
            .show(ui, |ui| {
                let response = ui
                    .add(
                        egui::TextEdit::multiline(&mut draft.frames)
                            .id(frames_id)
                            .desired_width(f32::INFINITY)
                            .desired_rows(2)
                            .char_limit(TEXT_LIMIT + 1)
                            .hint_text("4 5 7 6 5"),
                    )
                    .labelled_by(label.id);
                widgets::focus_ring(ui, pal, &response);
                changed |= response.changed();
            });
        if changed {
            draft.reading = estimate(&draft.rate, &draft.frames);
        }
        let (line, color) = match draft.reading {
            Reading::InvalidRate => (text(lang, Key::VideoBadRate).to_owned(), pal.accent_ink),
            Reading::InvalidFrames => (text(lang, Key::VideoBadInput).to_owned(), pal.accent_ink),
            Reading::Estimate { count, p95, fps } => {
                let ms = milliseconds(lang, f64::from(p95) * 1000. / fps);
                (fill(lang, Key::VideoResult, &[&count, &ms]), pal.ink)
            }
            Reading::More(count) => (fill(lang, Key::VideoMore, &[&count]), pal.ink2),
            Reading::Empty => (fill(lang, Key::VideoMore, &[&0]), pal.ink2),
        };
        let result = widgets::wrapped(ui, &line, 14., fam::sans_semibold(), color);
        ui.ctx().accesskit_node_builder(result.id, |node| {
            node.set_live(egui::accesskit::Live::Polite)
        });
        if let Reading::Estimate { p95, fps, .. } = draft.reading {
            // Each event lies within one frame. Their difference lies within
            // one interval either side of the count, not two intervals.
            let lo = f64::from(p95.saturating_sub(1)) * 1000. / fps;
            let hi = (f64::from(p95) + 1.) * 1000. / fps;
            let range = fill(
                lang,
                Key::VideoSpread,
                &[&milliseconds(lang, lo), &milliseconds(lang, hi)],
            );
            widgets::hint(ui, pal, &range);
            if lo <= 30. && hi > 30. {
                widgets::hint(ui, pal, text(lang, Key::VideoIntersects));
            }
        }
        widgets::hint(ui, pal, text(lang, Key::VideoGoal));
        if widgets::small_button(
            ui,
            pal,
            text(lang, Key::VideoClear),
            !draft.frames.is_empty() || !draft.rate.is_empty(),
        )
        .clicked()
        {
            clear(state, ui.ctx());
            ui.ctx().request_repaint();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_needs_twenty_and_uses_the_recording_rate_not_ping() {
        let mut samples = "3 ".repeat(18);
        samples.push_str("40 ");
        assert_eq!(estimate("240", &samples), Reading::More(19));
        samples.push('7');
        assert_eq!(
            estimate("240", &samples),
            Reading::Estimate {
                count: 20,
                p95: 7,
                fps: 240.
            }
        );
        samples.push_str("\n9");
        assert_eq!(
            estimate("239,76", &samples),
            Reading::Estimate {
                count: 21,
                p95: 9,
                fps: 239.76
            }
        );
        assert_eq!(
            estimate("60", &"0 ".repeat(256)),
            Reading::Estimate {
                count: 256,
                p95: 0,
                fps: 60.
            }
        );
    }

    #[test]
    fn a_bad_or_truncated_recording_never_claims_the_valid_prefix() {
        let samples = "1 ".repeat(20);
        for rate in ["0", "NaN", "inf", "-1", "10001", ""] {
            assert_eq!(estimate(rate, &samples), Reading::InvalidRate);
        }
        for tail in ["-1", "2.5", "1,2", "4294967296", "unknown"] {
            assert_eq!(
                estimate("30", &format!("{samples}{tail}")),
                Reading::InvalidFrames
            );
        }
        assert_eq!(estimate("60", &"1 ".repeat(257)), Reading::InvalidFrames);
        assert_eq!(
            estimate("60", &(samples + &" ".repeat(TEXT_LIMIT))),
            Reading::InvalidFrames
        );
    }
}
