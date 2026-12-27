//! A mark on each display represents the same physical height (or width).
//! The editable draft and its temporary live trial never enter map autosave.

use std::time::{Duration, Instant};

use protocol::ipc::{self, gui_frame::Msg, TrialStage};
use ui_text::{text, Key};

use super::{node_id_bytes, Outcome, Request, ViewModel};

#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Open(String),
    Mark(usize, f64),
    ShowGuides,
    Try,
    Adjust,
    Keep,
    Close,
}

#[derive(Clone, Debug)]
pub struct Side {
    pub name: String,
    pub display: String,
    pub node: String,
    pub edge: config::Edge,
    /// A fraction of the display edge, never a desktop pixel coordinate.
    pub mark: f64,
    pub logical: f64,
    pub extent: f64,
    pub(crate) limits: (f64, f64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Editing,
    Starting(u64),
    Testing {
        id: u64,
        stage: TrialStage,
        until: Instant,
    },
    Stopping {
        close: bool,
        keep: bool,
    },
}

#[derive(Clone, Debug)]
pub struct Alignment {
    pub link: String,
    pub sides: [Side; 2],
    pub measured: bool,
    pub desktop: bool,
    pub phase: Phase,
    pub message: Option<String>,
    pub guide_message: Option<Key>,
    pub guide_request: Option<u64>,
    pub refresh_at: Option<Instant>,
    base: (u64, String),
}

impl Alignment {
    /// The largest common run through both marks. Even when one side is much
    /// shorter, corresponding distances either side of the mark stay equal.
    pub fn spans(&self) -> Option<[(f64, f64); 2]> {
        let room = |start: bool| {
            self.sides
                .iter()
                .map(|side| {
                    let distance = if start {
                        side.mark - side.limits.0
                    } else {
                        side.limits.1 - side.mark
                    };
                    distance * side.extent
                })
                .fold(f64::INFINITY, f64::min)
        };
        let (before, after) = (room(true), room(false));
        let mut spans = [(0.0, 0.0); 2];
        for (span, side) in spans.iter_mut().zip(&self.sides) {
            let start = (side.mark - before / side.extent).max(side.limits.0) * side.logical;
            let end = (side.mark + after / side.extent).min(side.limits.1) * side.logical;
            if end - start + 1e-6 < (0.02 * side.logical).max(32.0) {
                return None;
            }
            *span = (start, end);
        }
        Some(spans)
    }

    fn trial(&self) -> Option<ipc::TryTransition> {
        let spans = self.spans()?;
        let end = |index: usize| {
            Some(ipc::TrialSpan {
                display_id: self.sides[index].display.clone(),
                start: spans[index].0,
                end: spans[index].1,
            })
        };
        Some(ipc::TryTransition {
            link_id: self.link.clone(),
            expected_revision: self.base.0,
            expected_author: node_id_bytes(&self.base.1),
            from: end(0),
            to: end(1),
            observe_only: false,
        })
    }

    /// Draw in physical order even when the owner authored the link in reverse.
    pub fn order(&self) -> [usize; 2] {
        if matches!(self.sides[0].edge, config::Edge::Left | config::Edge::Top) {
            [1, 0]
        } else {
            [0, 1]
        }
    }
}

impl ViewModel {
    pub fn gui_has(&self, feature: ipc::GuiFeature) -> bool {
        self.connection.is_connected()
            && self
                .status
                .as_ref()
                .is_some_and(|s| s.features.contains(&(feature as i32)))
    }

    fn alignment_side(&self, link: &ipc::LinkView, end: &ipc::EndpointView) -> Result<Side, Key> {
        let node = self
            .editor
            .nodes
            .iter()
            .find(|node| node.node_id == end.node_id && node.online)
            .ok_or(Key::TrialNoLink)?;
        let auto = end.display_id == config::AUTO_DISPLAY;
        let display = if auto {
            let [display] = node.displays.as_slice() else {
                return Err(Key::TrialDesktopSplit);
            };
            display
        } else {
            node.displays
                .iter()
                .find(|d| d.id == end.display_id)
                .ok_or(Key::TrialNoLink)?
        };
        let edge = config::Edge::parse(&end.edge).map_err(|_| Key::TrialNoLink)?;
        let upright = matches!(edge, config::Edge::Left | config::Edge::Right);
        let logical = if upright { display.h } else { display.w };
        if logical <= 0.0 {
            return Err(Key::TrialNoLink);
        }
        let manual = self
            .editor
            .map
            .displays
            .iter()
            .find(|d| {
                d.node_id == node.node_id
                    && d.display_id == display.id
                    && d.size_mode == config::SizeMode::Manual
            })
            .and_then(|d| d.diagonal_inches);
        let extent = if let Some(inches) = manual {
            let aspect = if display.native_w > 0.0 && display.native_h > 0.0 {
                display.native_w / display.native_h
            } else {
                display.w / display.h
            };
            let (w, h) = crate::map::diagonal_size(inches, aspect);
            (if upright { h } else { w }) / crate::map::MM_SCALE
        } else {
            display.physical_size.as_ref().map_or(0.0, |p| {
                if upright {
                    p.height_mm
                } else {
                    p.width_mm
                }
            })
        };
        let (start, finish) = if auto {
            (0.0, logical)
        } else {
            (end.segment_start, end.segment_end)
        };
        let mut limits = (0.0_f64, 1.0_f64);
        // Never grow a segment through a neighbour sharing this edge.
        for adjacent in self
            .editor
            .links
            .iter()
            .filter(|l| l.id != link.id && !l.disabled)
        {
            for other in adjacent.from.iter().chain(adjacent.to.iter()) {
                if other.node_id != node.node_id
                    || other.display_id != display.id
                    || other.edge != end.edge
                {
                    continue;
                }
                if other.segment_end <= start {
                    limits.0 = limits.0.max(other.segment_end / logical);
                }
                if other.segment_start >= finish {
                    limits.1 = limits.1.min(other.segment_start / logical);
                }
            }
        }
        if limits.0 >= limits.1 {
            return Err(Key::TrialNoLink);
        }
        Ok(Side {
            name: node.label(self.look.language),
            display: display.id.clone(),
            node: node.node_id.clone(),
            edge,
            mark: ((start + finish) * 0.5 / logical).clamp(limits.0, limits.1),
            logical,
            extent,
            limits,
        })
    }

    fn alignment_for(&self, id: &str) -> Result<Alignment, Key> {
        if !self.gui_has(ipc::GuiFeature::Alignment) {
            return Err(Key::CoreRestartForTools);
        }
        if self.editor.dirty() || self.editor.save != super::Save::default() {
            return Err(Key::TrialBusy);
        }
        let link = self
            .editor
            .links
            .iter()
            .find(|link| link.id == id && link.active && !link.disabled && link.bidirectional)
            .ok_or(Key::TrialNoLink)?;
        let (from, to) = link
            .from
            .as_ref()
            .zip(link.to.as_ref())
            .ok_or(Key::TrialNoLink)?;
        let mut sides = [
            self.alignment_side(link, from)?,
            self.alignment_side(link, to)?,
        ];
        if !sides
            .iter()
            .any(|side| Some(side.node.as_str()) == self.self_node())
        {
            return Err(Key::TrialOtherPair);
        }
        let measured = sides.iter().all(|side| side.extent > 0.0);
        if !measured {
            for side in &mut sides {
                side.extent = 1.0;
            }
        }
        Ok(Alignment {
            link: link.id.clone(),
            sides,
            measured,
            desktop: from.display_id == config::AUTO_DISPLAY
                || to.display_id == config::AUTO_DISPLAY,
            base: (self.editor.revision, self.editor.author.clone()),
            phase: Phase::Editing,
            message: None,
            guide_message: None,
            guide_request: None,
            refresh_at: Some(Instant::now()),
        })
    }

    pub(super) fn edit_alignment(&mut self, edit: &Edit) {
        if let Edit::Open(id) = edit {
            if self.alignment.is_none() {
                match self.alignment_for(id) {
                    Ok(alignment) => self.alignment = Some(Box::new(alignment)),
                    Err(key) => self.set_outcome(Outcome::info(text(self.look.language, key))),
                }
            }
            return;
        }
        let Some(mut align) = self.alignment.take() else {
            return;
        };
        match (edit, align.phase) {
            (Edit::Close, Phase::Editing) => return,
            (Edit::Mark(index, mark), Phase::Editing) if mark.is_finite() => {
                if let Some(side) = align.sides.get_mut(*index) {
                    side.mark = mark.clamp(side.limits.0, side.limits.1);
                    align.message = None;
                    // One latest sample per drag interval, plus the final release.
                    align
                        .refresh_at
                        .get_or_insert_with(|| Instant::now() + Duration::from_millis(180));
                    align.guide_message = None;
                }
            }
            (Edit::ShowGuides, Phase::Editing)
                if align.guide_request.is_none() && self.gui_has(ipc::GuiFeature::ScreenCue) =>
            {
                let id = self.begin_request(Request::ShowGuides, Instant::now());
                align.guide_request = Some(id);
                align.refresh_at = None;
                self.outgoing.push((
                    id,
                    Msg::ShowGuides(ipc::ShowGuides {
                        link_id: align.link.clone(),
                        revision: align.base.0,
                        author: node_id_bytes(&align.base.1),
                        from_fraction: align.sides[0].mark,
                        to_fraction: align.sides[1].mark,
                    }),
                ));
            }
            (Edit::Try, Phase::Editing) => {
                if let Some(request) = align.trial() {
                    let id = self.begin_request(Request::TryTransition, Instant::now());
                    self.outgoing.push((id, Msg::TryTransition(request)));
                    align.message = None;
                    align.phase = Phase::Starting(id);
                }
            }
            (
                Edit::Keep | Edit::Adjust | Edit::Close,
                Phase::Testing {
                    id: trial_id,
                    stage,
                    ..
                },
            ) => {
                let keep = matches!(edit, Edit::Keep);
                if !keep || stage == TrialStage::Returned {
                    let id = self.begin_request(Request::FinishTransition, Instant::now());
                    self.outgoing.push((
                        id,
                        Msg::FinishTransition(ipc::FinishTransition { trial_id, keep }),
                    ));
                    align.phase = Phase::Stopping {
                        close: !matches!(edit, Edit::Adjust),
                        keep,
                    };
                }
            }
            _ => {}
        }
        self.alignment = Some(align);
    }

    pub(super) fn guides_result(&mut self, id: u64, result: ipc::GuideResult) {
        let Some(align) = self
            .alignment
            .as_mut()
            .filter(|a| a.guide_request == Some(id))
        else {
            return;
        };
        align.guide_request = None;
        if align.refresh_at.is_none() {
            align.guide_message = match (result.local_submitted, result.peer_submitted) {
                (true, true) => None,
                (false, true) => Some(Key::GuideHereUnavailable),
                (true, false) => Some(Key::GuidePeerUnavailable),
                (false, false) => Some(Key::GuidesUnavailable),
            };
        }
    }

    pub(super) fn alignment_progress(&mut self, progress: ipc::TransitionProgress) {
        let Some(align) = &mut self.alignment else {
            return;
        };
        let (Phase::Starting(id) | Phase::Testing { id, .. }) = align.phase else {
            return;
        };
        if id != progress.trial_id {
            return;
        }
        let stage = progress.stage();
        match stage {
            TrialStage::Ready | TrialStage::Away | TrialStage::Returned => {
                align.phase = Phase::Testing {
                    id,
                    stage,
                    until: Instant::now() + Duration::from_millis(progress.remaining_ms.into()),
                };
            }
            _ => {
                align.phase = Phase::Editing;
                let key = if stage == TrialStage::Expired {
                    Key::TrialExpired
                } else {
                    Key::TrialEnded
                };
                align.message = Some(text(self.look.language, key).into());
            }
        }
    }

    pub(super) fn alignment_result(&mut self, request: Request, result: &ipc::OpResult) {
        let Some(align) = &mut self.alignment else {
            return;
        };
        let lang = self.look.language;
        if let Phase::Stopping { close: true, keep } = align.phase {
            if result.ok {
                self.alignment = None;
                self.set_outcome(Outcome::done(text(
                    lang,
                    if keep { Key::Saved } else { Key::TrialUndone },
                )));
                return;
            }
        }
        align.phase = Phase::Editing;
        align.message = if result.ok {
            align.refresh_at = Some(Instant::now());
            None
        } else {
            Some(super::failure_text(lang, request, &result.error_code))
        };
        self.reconcile_alignment();
    }

    pub(super) fn reconcile_alignment(&mut self) {
        if self.alignment.as_ref().is_some_and(|a| {
            !matches!(a.phase, Phase::Stopping { .. })
                && (a.base.0 != self.editor.revision
                    || a.base.1 != self.editor.author
                    || !a.sides.iter().all(|s| {
                        self.editor.nodes.iter().any(|n| {
                            n.node_id == s.node
                                && n.online
                                && n.displays.iter().any(|d| {
                                    d.id == s.display
                                        && if matches!(
                                            s.edge,
                                            config::Edge::Left | config::Edge::Right
                                        ) {
                                            d.h == s.logical
                                        } else {
                                            d.w == s.logical
                                        }
                                })
                        })
                    }))
        }) {
            self.alignment = None;
            self.set_outcome(Outcome::info(text(self.look.language, Key::TrialEnded)));
        }
    }
}
