//! The map's model: the applied document turned into something draggable, and back.
//!
//! Drags edit a local placement; only a valid drop queues a document through the CAS path.

use super::{
    endpoint_config, node_id_bytes, node_reference, short_id, short_key, Action, EditorDisplay,
    Request, Save, Sent, Side, ViewModel, HINT_FOR, SAVED_FOR,
};
use crate::map::{self, DocLink, Pt, Rect};
use ui_text::{fill, fill_named, text, Key};

/// The core elides Free without protections. An unknown explicit policy is
/// not equivalent to absence: don't overwrite it from this version of the UI.
pub(crate) fn saved_policy(link: &protocol::ipc::LinkView) -> Option<config::edge::Policy> {
    match &link.policy {
        None => Some(config::edge::Policy::default()),
        Some(policy) => config::edge::Policy::try_from(policy).ok(),
    }
}

pub(super) fn map_from_view(doc: Option<&protocol::wire::MapDocument>) -> config::MapConfig {
    let Some(doc) = doc else {
        return config::MapConfig::default();
    };
    let endpoint = |e: &protocol::wire::BridgeEndpoint| -> Option<config::BridgeEndpointConfig> {
        Some(config::BridgeEndpointConfig {
            node_id: e.node_id.clone(),
            display_id: e.display_id.clone(),
            edge: match protocol::wire::Edge::try_from(e.edge).ok()? {
                protocol::wire::Edge::Left => config::Edge::Left,
                protocol::wire::Edge::Right => config::Edge::Right,
                protocol::wire::Edge::Top => config::Edge::Top,
                protocol::wire::Edge::Bottom => config::Edge::Bottom,
                _ => return None,
            },
        })
    };
    config::MapConfig {
        displays: doc
            .displays
            .iter()
            .filter_map(|d| {
                let r = d.rect.as_ref()?;
                Some(config::DisplayMapConfig {
                    node_id: d.node_id.clone(),
                    display_id: d.display_id.clone(),
                    rect: [r.x, r.y, r.width, r.height],
                    diagonal_inches: d.diagonal_inches,
                    size_mode: match d.size_mode {
                        1 => config::SizeMode::Auto,
                        2 => config::SizeMode::Manual,
                        _ => config::SizeMode::Legacy,
                    },
                })
            })
            .collect(),
        bridges: doc
            .bridges
            .iter()
            .filter_map(|r| {
                Some(config::BridgeRuleConfig {
                    a: endpoint(r.a.as_ref()?)?,
                    b: endpoint(r.b.as_ref()?)?,
                    decision: if r.decision == 1 {
                        config::BridgeDecision::Disabled
                    } else {
                        config::BridgeDecision::Enabled
                    },
                })
            })
            .collect(),
    }
}

/// How a drawn link is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// Up, and input is not going through it now.
    Idle,
    /// Input is going through it now.
    Active,
    /// One of its computers is not in the network.
    Offline,
    /// The core keeps the link but a display it names is not reported.
    Inactive,
}

/// One display of a drawn computer.
#[derive(Debug, Clone, PartialEq)]
pub struct MapMonitor {
    /// Relative to the computer's corner, in stage units.
    pub rect: Rect,
    /// «01».
    pub num: String,
    /// «1920×1080», «≈ 3840×2160», with the rotation when it is not 0.
    pub res: String,
    /// «ввод» on the active display, otherwise empty.
    pub tag: &'static str,
    pub display_id: String,
    pub diagonal_inches: Option<f64>,
    pub size_source: &'static str,
    pub aspect: f64,
}

/// One computer of the map.
#[derive(Debug, Clone, PartialEq)]
pub struct MapNode {
    /// The member's id.
    pub node_id: String,
    /// Its name.
    pub name: String,
    /// The line under the name.
    pub os: String,
    /// Compact connection/input state shown below the computer.
    pub focus: String,
    /// Sanitized application version, empty for an older peer.
    pub app_version: String,
    /// One quiet line, only for a known version below the workspace maximum.
    pub update_badge: String,
    pub game_guard_badge: String,
    /// In the network, as far as the core knows.
    pub online: bool,
    /// Input goes here now.
    pub target: bool,
    /// The size of any of its displays is a guess (Wayland portals).
    pub approx: bool,
    /// Top-left on the stage.
    pub at: Pt,
    /// Box size on the stage.
    pub w: f64,
    /// Box size on the stage.
    pub h: f64,
    /// Its displays.
    pub mons: Vec<MapMonitor>,
}

/// One link between two computers.
#[derive(Debug, Clone, PartialEq)]
pub struct MapLink {
    /// Index of the left/upper computer in [`MapModel::nodes`].
    pub a: usize,
    /// Index of the right/lower computer.
    pub b: usize,
    /// Where it leaves the left/upper computer.
    pub from: Pt,
    /// Where it arrives at the right/lower one.
    pub to: Pt,
    /// Side by side or stacked.
    pub dir: map::Dir,
    /// The shared stretch of the two edges, along the axis of the edge.
    pub span: (f64, f64),
    /// Independent endpoint intervals in world tangent coordinates.
    pub a_span: (f64, f64),
    /// Destination endpoint interval in world tangent coordinates.
    pub b_span: (f64, f64),
    /// Display indices in the respective computer.
    pub a_display: usize,
    /// Destination display index in its computer.
    pub b_display: usize,
    /// Stable configuration link identity.
    pub id: String,
    /// What the link is doing.
    pub state: LinkState,
    /// `true` for an `auto` link: the whole desktop's edge.
    pub whole_desktop: bool,
    /// `true` when input flows from `from` to `to` (only meaningful while active).
    pub forward: bool,
    pub bridge_id: String,
    pub disabled: bool,
    pub short_candidate: bool,
    pub a_logical_length: f64,
    pub b_logical_length: f64,
}

/// Everything the map draws.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MapModel {
    /// The computers.
    pub nodes: Vec<MapNode>,
    /// The links.
    pub links: Vec<MapLink>,
    /// How many displays there are in all.
    pub screens: usize,
    /// The map differs from the applied document.
    pub dirty: bool,
}

/// Stable presentation, invalidated by the complete editable geometry and live map inputs,
/// not just topology revision. Animation/drag interaction remains in `UiState`.
#[derive(Default)]
pub struct MapCache {
    entry: Option<MapCacheEntry>,
}

struct MapCacheEntry {
    editor: super::LayoutEditor,
    language: ui_text::Lang,
    own_node: Option<String>,
    route: (Option<usize>, Option<usize>),
    status_present: bool,
    backend: String,
    guard: String,
    pause_minutes: u32,
    versions: std::collections::BTreeMap<String, String>,
    release: Option<String>,
    model: MapModel,
}

impl MapCache {
    pub fn get(&mut self, vm: &ViewModel) -> &MapModel {
        let own_node = vm.self_node();
        let route = vm.route();
        let backend = vm
            .status
            .as_ref()
            .map_or("", |status| status.backend.as_str());
        let guard = vm
            .status
            .as_ref()
            .map_or("", |status| status.game_guard_reason.as_str());
        let pause_minutes = vm.status.as_ref().map_or(0, |s| s.edge_pause_minutes);
        let release = match (&vm.checked_release, &vm.update) {
            (Some(release), _) | (None, crate::updater::State::Available(release)) => {
                Some(release.tag_name.as_str())
            }
            _ => None,
        };
        if self.entry.as_ref().is_none_or(|entry| {
            entry.editor != vm.editor
                || entry.language != vm.look.language
                || entry.own_node.as_deref() != own_node
                || entry.route != route
                || entry.status_present != vm.status.is_some()
                || entry.backend != backend
                || entry.guard != guard
                || entry.pause_minutes != pause_minutes
                || entry.versions != vm.app_versions
                || entry.release.as_deref() != release
        }) {
            self.entry = Some(MapCacheEntry {
                editor: vm.editor.clone(),
                language: vm.look.language,
                own_node: own_node.map(str::to_owned),
                route,
                status_present: vm.status.is_some(),
                backend: backend.to_owned(),
                guard: guard.to_owned(),
                pause_minutes,
                versions: vm.app_versions.clone(),
                release: release.map(str::to_owned),
                model: vm.map_model(),
            });
        }
        &self.entry.as_ref().expect("map cache initialised").model
    }
}

/// One computer in the list of pairs and in the top bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRow {
    /// The member's id.
    pub node_id: String,
    /// Its name.
    pub name: String,
    /// Two letters for the icon.
    pub initials: String,
    /// «7F3A·91C2».
    pub meta: String,
    /// In the network.
    pub online: bool,
    /// Offline fallback supplied by the core, never inferred from discovery.
    pub pairing_maybe_removed: bool,
}

/// The singular/few/many form of a Russian noun for `n`.
pub fn plural(n: usize, forms: [&'static str; 3]) -> &'static str {
    let (tens, ones) = (n % 100, n % 10);
    if (11..=14).contains(&tens) || ones == 0 || ones >= 5 {
        forms[2]
    } else if ones == 1 {
        forms[0]
    } else {
        forms[1]
    }
}

impl ViewModel {
    fn index_of(&self, node_id: &str) -> Option<usize> {
        self.editor
            .nodes
            .iter()
            .position(|node| node.node_id == node_id)
    }

    /// The applied links as «b is on side s of a» between member indices.
    fn doc_links(&self) -> Vec<DocLink> {
        self.doc_links_from(
            &self
                .applied_links()
                .into_iter()
                .map(|(_, link)| link)
                .collect::<Vec<_>>(),
        )
    }

    fn doc_links_from(&self, links: &[config::LinkConfig]) -> Vec<DocLink> {
        links
            .iter()
            .filter_map(|link| {
                let a = self
                    .editor
                    .nodes
                    .iter()
                    .position(|n| node_reference(&n.node_id) == link.from.node)?;
                let b = self
                    .editor
                    .nodes
                    .iter()
                    .position(|n| node_reference(&n.node_id) == link.to.node)?;
                let side = match link.from.edge {
                    config::Edge::Left => Side::Left,
                    config::Edge::Right => Side::Right,
                    config::Edge::Top => Side::Top,
                    config::Edge::Bottom => Side::Bottom,
                };
                let contact = if link.from.is_auto() && link.to.is_auto() {
                    None
                } else {
                    Some((
                        self.endpoint_segment(a, &link.from, map::BASE_SCALE)?,
                        self.endpoint_segment(b, &link.to, map::BASE_SCALE)?,
                    ))
                };
                (a != b).then_some(DocLink {
                    a,
                    side,
                    b,
                    contact,
                })
            })
            .collect()
    }

    /// A concrete endpoint in the node's normalized local coordinates.
    fn endpoint_segment(
        &self,
        node: usize,
        endpoint: &config::EndpointConfig,
        scale: f64,
    ) -> Option<Rect> {
        let displays = &self.editor.nodes.get(node)?.displays;
        if endpoint.is_auto() {
            let min_x = displays.iter().map(|d| d.x).fold(f64::INFINITY, f64::min);
            let min_y = displays.iter().map(|d| d.y).fold(f64::INFINITY, f64::min);
            let w = displays
                .iter()
                .map(|d| d.x + d.w - min_x)
                .fold(0.0, f64::max)
                * scale;
            let h = displays
                .iter()
                .map(|d| d.y + d.h - min_y)
                .fold(0.0, f64::max)
                * scale;
            return Some(match endpoint.edge {
                config::Edge::Left => Rect::new(0.0, 0.0, 0.0, h),
                config::Edge::Right => Rect::new(w, 0.0, 0.0, h),
                config::Edge::Top => Rect::new(0.0, 0.0, w, 0.0),
                config::Edge::Bottom => Rect::new(0.0, h, w, 0.0),
            });
        }
        let index = displays.iter().position(|d| d.id == endpoint.display)?;
        let display = &displays[index];
        let rect = *self.editor.shapes.get(node)?.mons.get(index)?;
        let vertical = matches!(endpoint.edge, config::Edge::Left | config::Edge::Right);
        let extent = if vertical { rect.h } else { rect.w };
        let logical = if vertical { display.h } else { display.w };
        let (start, end) = map::layout_span((endpoint.start, endpoint.end), 0.0, extent, logical);
        Some(match endpoint.edge {
            config::Edge::Left => Rect::new(rect.x, rect.y + start, 0.0, end - start),
            config::Edge::Right => Rect::new(rect.x + rect.w, rect.y + start, 0.0, end - start),
            config::Edge::Top => Rect::new(rect.x + start, rect.y, end - start, 0.0),
            config::Edge::Bottom => Rect::new(rect.x + start, rect.y + rect.h, end - start, 0.0),
        })
    }

    pub(super) fn current_map(&self) -> config::MapConfig {
        let mut result = self.editor.map.clone();
        for (i, node) in self.editor.nodes.iter().enumerate() {
            let Some(shape) = self.editor.shapes.get(i) else {
                continue;
            };
            let Some(at) = self.editor.placement.get(i) else {
                continue;
            };
            for (j, d) in node.displays.iter().enumerate() {
                let Some(rect) = shape.mons.get(j) else {
                    continue;
                };
                let absolute = [at.x + rect.x, at.y + rect.y, rect.w, rect.h];
                if let Some(row) = result
                    .displays
                    .iter_mut()
                    .find(|r| r.node_id == node.node_id && r.display_id == d.id)
                {
                    row.rect = absolute;
                } else {
                    let auto = d.physical_size.is_some()
                        && (self.editor.revision == 0
                            || !self.editor.applied_map.displays.is_empty());
                    result.displays.push(config::DisplayMapConfig {
                        node_id: node.node_id.clone(),
                        display_id: d.id.clone(),
                        rect: absolute,
                        size_mode: if auto {
                            config::SizeMode::Auto
                        } else {
                            config::SizeMode::Legacy
                        },
                        diagonal_inches: if auto {
                            d.physical_size
                                .as_ref()
                                .map(|s| s.width_mm.hypot(s.height_mm) / 25.4)
                        } else {
                            None
                        },
                    });
                }
            }
        }
        result
    }

    fn pair(
        &self,
        a: usize,
        am: usize,
        ae: config::Edge,
        b: usize,
        bm: usize,
        be: config::Edge,
    ) -> (config::BridgeEndpointConfig, config::BridgeEndpointConfig) {
        let endpoint = |n: usize, m: usize, edge| config::BridgeEndpointConfig {
            node_id: self.editor.nodes[n].node_id.clone(),
            display_id: self.editor.nodes[n].displays[m].id.clone(),
            edge,
        };
        (endpoint(a, am, ae), endpoint(b, bm, be))
    }

    fn rule(
        &self,
        a: &config::BridgeEndpointConfig,
        b: &config::BridgeEndpointConfig,
    ) -> Option<config::BridgeDecision> {
        self.editor
            .map
            .bridges
            .iter()
            .find(|r| r.matches(a, b))
            .map(|r| r.decision)
    }

    fn geo_short(&self, g: &map::GeoLink) -> bool {
        let (a, b) = (
            &self.editor.nodes[g.a].displays[g.a_display],
            &self.editor.nodes[g.b].displays[g.b_display],
        );
        let (am, bm) = (
            self.editor.shapes[g.a].mons[g.a_display],
            self.editor.shapes[g.b].mons[g.b_display],
        );
        let (maps, logical) = match g.dir {
            map::Dir::Horizontal => ([am.h, bm.h], [a.h, b.h]),
            map::Dir::Vertical => ([am.w, bm.w], [a.w, b.w]),
        };
        map::short_overlap(g.span.1 - g.span.0, maps, logical)
    }

    pub(crate) fn set_bridge_enabled(&mut self, id: &str, enabled: bool) {
        if !self.editor.editable || !self.connection.is_connected() {
            return;
        }
        let Some(link) = self
            .map_model()
            .links
            .into_iter()
            .find(|l| l.id == id || l.bridge_id == id)
        else {
            return;
        };
        let edges = link.dir;
        let (ae, be) = match edges {
            map::Dir::Horizontal => (config::Edge::Right, config::Edge::Left),
            map::Dir::Vertical => (config::Edge::Bottom, config::Edge::Top),
        };
        // Authored links can be oriented in reverse; their actual endpoints win.
        let (a, b) = if let Some(doc) = self.editor_links().into_iter().find(|d| d.id == link.id) {
            (
                config::BridgeEndpointConfig {
                    node_id: self.editor.nodes[link.a].node_id.clone(),
                    display_id: doc.from.display,
                    edge: doc.from.edge,
                },
                config::BridgeEndpointConfig {
                    node_id: self.editor.nodes[link.b].node_id.clone(),
                    display_id: doc.to.display,
                    edge: doc.to.edge,
                },
            )
        } else {
            self.pair(link.a, link.a_display, ae, link.b, link.b_display, be)
        };
        self.editor.map.bridges.retain(|r| !r.matches(&a, &b));
        self.editor.map.bridges.push(config::BridgeRuleConfig {
            a,
            b,
            decision: if enabled {
                config::BridgeDecision::Enabled
            } else {
                config::BridgeDecision::Disabled
            },
        });
        self.save_map_edit();
    }

    fn save_map_edit(&mut self) {
        self.editor.map = self.current_map();
        self.editor.save.map = Some(self.editor.map.clone());
        self.editor.save.wanted = Some(self.editor_links_reconciled(true));
        self.editor.save.paddles = self.editor.save.wanted.clone();
        self.editor.save.placement = Some(self.editor.placement.clone());
        self.apply_draft();
    }

    pub(crate) fn move_display(&mut self, node: &str, display: &str, x: f64, y: f64) {
        if !self.editor.editable
            || !self.connection.is_connected()
            || !x.is_finite()
            || !y.is_finite()
        {
            return;
        }
        if self.editor.resize_baseline.is_none() {
            self.editor.resize_baseline = Some(self.current_map());
        }
        self.editor.map = self.current_map();
        if let Some(row) = self
            .editor
            .map
            .displays
            .iter_mut()
            .find(|r| r.node_id == node && r.display_id == display)
        {
            row.rect[0] = x;
            row.rect[1] = y;
        }
        self.refresh_map_shapes();
    }

    pub(crate) fn resize_display(&mut self, node: &str, display: &str, width: f64) {
        if !self.editor.editable || !self.connection.is_connected() || !width.is_finite() {
            return;
        }
        let Some(i) = self.index_of(node) else { return };
        let Some(j) = self.editor.nodes[i]
            .displays
            .iter()
            .position(|d| d.id == display)
        else {
            return;
        };
        let aspect = display_aspect(&self.editor.nodes[i].displays[j]);
        let inches = width / map::MM_SCALE / 25.4 * (1.0 + 1.0 / (aspect * aspect)).sqrt();
        if !(3.0..=120.0).contains(&inches) {
            return;
        }
        if self.editor.resize_baseline.is_none() {
            self.editor.resize_baseline = Some(self.current_map());
        }
        self.editor.map = self.current_map();
        if let Some(row) = self
            .editor
            .map
            .displays
            .iter_mut()
            .find(|r| r.node_id == node && r.display_id == display)
        {
            row.rect[2] = width;
            row.rect[3] = width / aspect;
            row.size_mode = config::SizeMode::Manual;
            row.diagonal_inches = Some(inches);
        }
        self.refresh_map_shapes();
    }

    fn refresh_map_shapes(&mut self) {
        for (i, node) in self.editor.nodes.iter().enumerate() {
            let Some(shape) = self.editor.shapes.get_mut(i) else {
                continue;
            };
            let at = self.editor.placement[i];
            for (j, d) in node.displays.iter().enumerate() {
                if let Some(row) = self
                    .editor
                    .map
                    .displays
                    .iter()
                    .find(|r| r.node_id == node.node_id && r.display_id == d.id)
                {
                    if let Some(rect) = shape.mons.get_mut(j) {
                        *rect = Rect::new(
                            row.rect[0] - at.x,
                            row.rect[1] - at.y,
                            row.rect[2],
                            row.rect[3],
                        );
                    }
                }
            }
            let min_x = shape.mons.iter().map(|r| r.x).fold(f64::INFINITY, f64::min);
            let min_y = shape.mons.iter().map(|r| r.y).fold(f64::INFINITY, f64::min);
            if min_x.is_finite() && min_y.is_finite() {
                for rect in &mut shape.mons {
                    rect.x -= min_x;
                    rect.y -= min_y;
                }
                self.editor.placement[i].x += min_x;
                self.editor.placement[i].y += min_y;
            }
            shape.w = shape.mons.iter().map(|r| r.x + r.w).fold(0.0, f64::max);
            shape.h = shape.mons.iter().map(|r| r.y + r.h).fold(0.0, f64::max);
        }
    }

    pub(crate) fn set_display_diagonal(&mut self, node: &str, display: &str, inches: f64) {
        if !inches.is_finite() || !(3.0..=120.0).contains(&inches) {
            return;
        }
        let Some(d) = self
            .editor
            .nodes
            .iter()
            .find(|n| n.node_id == node)
            .and_then(|n| n.displays.iter().find(|d| d.id == display))
        else {
            return;
        };
        let (width, _) = map::diagonal_size(inches, display_aspect(d));
        self.resize_display(node, display, width);
        self.drop_display_resize();
    }

    pub(crate) fn reset_display_size(&mut self, node: &str, display: &str) {
        if !self.editor.editable || !self.connection.is_connected() {
            return;
        }
        let Some(d) = self
            .editor
            .nodes
            .iter()
            .find(|n| n.node_id == node)
            .and_then(|n| n.displays.iter().find(|d| d.id == display))
        else {
            return;
        };
        let (width, height, diagonal, mode) = d.physical_size.as_ref().map_or(
            (
                d.w * map::BASE_SCALE,
                d.h * map::BASE_SCALE,
                None,
                config::SizeMode::Legacy,
            ),
            |s| {
                (
                    s.width_mm * map::MM_SCALE,
                    s.height_mm * map::MM_SCALE,
                    Some(s.width_mm.hypot(s.height_mm) / 25.4),
                    config::SizeMode::Auto,
                )
            },
        );
        self.editor.resize_baseline = Some(self.current_map());
        self.editor.map = self.current_map();
        if let Some(row) = self
            .editor
            .map
            .displays
            .iter_mut()
            .find(|r| r.node_id == node && r.display_id == display)
        {
            row.rect[2] = width;
            row.rect[3] = height;
            row.diagonal_inches = diagonal;
            row.size_mode = mode;
        }
        self.refresh_map_shapes();
        self.drop_display_resize();
    }

    pub(crate) fn drop_display_resize(&mut self) {
        if self.editor.resize_baseline.is_none() {
            return;
        }
        let valid = (0..self.editor.nodes.len()).all(|i| self.drop_is_valid(i))
            && self.editor.shapes.iter().all(|s| {
                s.mons.iter().enumerate().all(|(i, a)| {
                    s.mons.iter().skip(i + 1).all(|b| {
                        a.x + a.w <= b.x + 1e-6
                            || b.x + b.w <= a.x + 1e-6
                            || a.y + a.h <= b.y + 1e-6
                            || b.y + b.h <= a.y + 1e-6
                    })
                })
            });
        if !valid {
            self.cancel_display_resize();
            self.flash(
                text(
                    self.look.language,
                    Key::PutTheComputerNextToANeighbourWithoutOverlaps,
                ),
                HINT_FOR,
            );
            return;
        }
        self.editor.resize_baseline = None;
        self.save_map_edit();
    }

    pub(crate) fn cancel_display_resize(&mut self) {
        if let Some(map) = self.editor.resize_baseline.take() {
            self.editor.map = map;
            self.refresh_map_shapes();
        }
    }

    /// Draws the applied document afresh: shapes, first placement, no draft.
    pub(crate) fn rebuild_layout(&mut self) {
        self.editor.scale = map::BASE_SCALE;
        self.editor.shapes = self
            .editor
            .nodes
            .iter()
            .map(|node| {
                let rects: Vec<_> = node
                    .displays
                    .iter()
                    .map(|d| {
                        self.editor
                            .map
                            .displays
                            .iter()
                            .find(|r| r.node_id == node.node_id && r.display_id == d.id)
                            .map_or_else(
                                || {
                                    let (w, h) = if self.editor.revision == 0
                                        || !self.editor.map.displays.is_empty()
                                    {
                                        d.physical_size.as_ref().map_or(
                                            (d.w * map::BASE_SCALE, d.h * map::BASE_SCALE),
                                            |size| {
                                                (
                                                    size.width_mm * map::MM_SCALE,
                                                    size.height_mm * map::MM_SCALE,
                                                )
                                            },
                                        )
                                    } else {
                                        (d.w * map::BASE_SCALE, d.h * map::BASE_SCALE)
                                    };
                                    Rect::new(d.x * map::BASE_SCALE, d.y * map::BASE_SCALE, w, h)
                                },
                                |r| Rect::new(r.rect[0], r.rect[1], r.rect[2], r.rect[3]),
                            )
                    })
                    .collect();
                if rects.is_empty() {
                    map::Shape::new(&[Rect::new(0.0, 0.0, 1920.0, 1080.0)], map::BASE_SCALE)
                } else {
                    map::Shape::new(&rects, 1.0)
                }
            })
            .collect();
        let anchor = self
            .self_node()
            .and_then(|id| self.index_of(id))
            .unwrap_or(0);
        let links = self.doc_links();
        self.editor.placement =
            map::place_at_scale(&self.editor.shapes, &links, anchor, map::BASE_SCALE);
        for (i, node) in self.editor.nodes.iter().enumerate() {
            let rows: Vec<_> = self
                .editor
                .map
                .displays
                .iter()
                .filter(|r| r.node_id == node.node_id)
                .collect();
            if !rows.is_empty() {
                self.editor.placement[i] = Pt::new(
                    rows.iter().map(|r| r.rect[0]).fold(f64::INFINITY, f64::min),
                    rows.iter().map(|r| r.rect[1]).fold(f64::INFINITY, f64::min),
                );
            }
        }
        self.editor.baseline = self.editor.placement.clone();
        if let Some(placement) = &self.editor.save.placement {
            if placement.len() == self.editor.nodes.len() {
                self.editor.placement.clone_from(placement);
            }
        }
        // A changed manifest/replacement document invalidates an in-progress drag.
        // Retain only the accepted drop, which editor_links reprojects and clamps.
        self.editor.paddles = self.editor.save.wanted.clone().or_else(|| {
            self.editor
                .save
                .sent
                .as_ref()
                .map(|sent| sent.links.clone())
        });
        if self.editor.save.wanted.is_some() {
            let reconciled = self.editor_links_reconciled(true);
            self.editor.paddles = Some(reconciled.clone());
            self.editor.save.paddles = Some(reconciled.clone());
            self.editor.save.wanted = Some(reconciled);
        }
    }

    pub(crate) fn restore_placement(&mut self) {
        self.editor.placement.clone_from(
            self.editor
                .save
                .placement
                .as_ref()
                .unwrap_or(&self.editor.baseline),
        );
        self.editor.paddles = self
            .editor
            .save
            .wanted
            .clone()
            .or_else(|| {
                self.editor
                    .save
                    .sent
                    .as_ref()
                    .map(|sent| sent.links.clone())
            })
            .or_else(|| self.editor.save.paddles.clone());
    }

    fn drop_is_valid(&self, i: usize) -> bool {
        if !self.connection.is_connected() || !self.editor.has_document() || !self.editor.editable {
            return false;
        }
        let pos = &self.editor.placement;
        let shapes = &self.editor.shapes;
        if pos.len() != shapes.len() || i >= pos.len() {
            return false;
        }
        for a in 0..pos.len() {
            for b in a + 1..pos.len() {
                if shapes[a].mons.iter().any(|ma| {
                    shapes[b].mons.iter().any(|mb| {
                        pos[a].x + ma.x < pos[b].x + mb.x + mb.w - 1e-6
                            && pos[b].x + mb.x < pos[a].x + ma.x + ma.w - 1e-6
                            && pos[a].y + ma.y < pos[b].y + mb.y + mb.h - 1e-6
                            && pos[b].y + mb.y < pos[a].y + ma.y + ma.h - 1e-6
                    })
                }) {
                    return false;
                }
            }
        }
        true
    }

    /// A one-click choice is safe only for one unambiguous pair. Never replace
    /// a pending edit, a missing monitor or a layout belonging to a third node.
    pub(crate) fn simple_pair(&self) -> Option<(usize, usize)> {
        let e = &self.editor;
        let workspace = self.workspace()?;
        if !self.connection.is_connected()
            || !e.editable
            || e.nodes.len() != 2
            || e.placement.len() != 2
            || e.shapes.len() != 2
            || e.nodes.iter().any(|node| node.displays.is_empty())
            || e.dirty()
            || e.save.sent.is_some()
            || e.save.reloading
            || e.save.awaiting.is_some()
            || self.alignment.is_some()
        {
            return None;
        }
        let here = self.index_of(workspace.local_id()?)?;
        let there = 1 - here;
        workspace
            .peers()
            .any(|peer| peer.node_id == e.nodes[there].node_id && peer.online)
            .then_some((here, there))
    }

    pub(super) fn place_peer(&mut self, node_id: &str, side: Side) {
        let Some((here, there)) = self.simple_pair() else {
            return;
        };
        if self.editor.nodes[there].node_id != node_id {
            return;
        }
        if let Some(guide) = &mut self.pairing.guide {
            if guide.page != super::setup::Page::Place
                || guide.peer != node_id
                || !self.status.as_ref().is_some_and(|s| s.is_owner)
            {
                return;
            }
            guide.page = super::setup::Page::Placed(side);
        } else if !self.editor.links.is_empty() {
            return;
        }
        let e = &mut self.editor;
        let at = map::adjacent(&e.shapes[here], e.placement[here], &e.shapes[there], side);
        if at == e.placement[there] {
            // A pair with no authored link may already be drawn on this side.
            if e.links.is_empty() {
                self.save_map_edit();
            }
        } else {
            e.placement[there] = at;
            self.drop_node(node_id);
        }
    }

    pub(crate) fn drop_node(&mut self, node_id: &str) {
        let lang = self.look.language;
        let Some(i) = self.index_of(node_id) else {
            return;
        };
        if !self.editor.dirty() {
            return;
        }
        if !self.drop_is_valid(i) {
            // Restore only the invalid move, retaining a previous accepted drop.
            self.restore_placement();
            self.flash(
                text(lang, Key::PutTheComputerNextToANeighbourWithoutOverlaps),
                HINT_FOR,
            );
            return;
        }
        self.editor.save.wanted = Some(self.editor_links());
        self.editor.save.paddles = self.editor.save.wanted.clone();
        self.editor.save.placement = Some(self.editor.placement.clone());
        self.editor.save.map = Some(self.current_map());
        self.apply_draft();
    }

    /// The single place a dropped draft becomes a wire request.
    pub(crate) fn apply_draft(&mut self) {
        if self.editor.save.sent.is_some()
            || self.editor.save.reloading
            || self.editor.save.awaiting.is_some()
        {
            return;
        }
        let Some(links) = self.editor.save.wanted.clone() else {
            return;
        };
        let applied: Vec<_> = self
            .applied_links()
            .into_iter()
            .map(|(_, link)| link)
            .collect();
        let draft_map = self
            .editor
            .save
            .map
            .clone()
            .unwrap_or_else(|| self.current_map());
        if same_links(&links, &applied) && draft_map == self.editor.applied_map {
            self.editor.save = Save::default();
            self.editor.baseline.clone_from(&self.editor.placement);
            self.editor.paddles = None;
            return;
        }
        self.editor.save.map = Some(draft_map.clone());
        let layout_toml = match toml::to_string(&self.topology_with(links.clone())) {
            Ok(text) => text.into_bytes(),
            Err(_) => {
                self.editor.save = Save::default();
                self.editor.paddles = None;
                self.editor.map = self.editor.applied_map.clone();
                self.rebuild_layout();
                return;
            }
        };
        let action = Action::UpdateTopology {
            layout_toml,
            expected_revision: self.editor.revision,
            expected_author: node_id_bytes(&self.editor.author),
        };
        let Some((request, message)) = action.wire() else {
            return;
        };
        let request_id = self.begin_request(request, std::time::Instant::now());
        self.editor.save.sent = Some(Sent {
            request_id,
            base_revision: self.editor.revision,
            links,
            map: draft_map,
        });
        self.outgoing.push((request_id, message));
    }

    pub(crate) fn on_layout_verdict(
        &mut self,
        request_id: u64,
        result: &protocol::ipc::OpResult,
    ) -> bool {
        let lang = self.look.language;
        if !self
            .editor
            .save
            .sent
            .as_ref()
            .is_some_and(|sent| sent.request_id == request_id)
        {
            return false;
        }
        let sent = self.editor.save.sent.take().expect("matched save");
        if result.ok {
            if self
                .editor
                .save
                .wanted
                .as_ref()
                .is_some_and(|wanted| same_links(wanted, &sent.links))
                && self.editor.save.map.as_ref() == Some(&sent.map)
            {
                self.editor.save.wanted = None;
                self.editor.save.map = None;
            }
            self.editor.save.awaiting = Some(sent.base_revision);
            self.flash(text(lang, Key::Saved), SAVED_FOR);
            self.continue_save();
            return false;
        }
        if result.error_code == "LAYOUT_CONFLICT" && !self.editor.save.retried {
            self.editor.save.retried = true;
            self.editor.save.reloading = true;
            let id = self.begin_request(Request::GetTopology, std::time::Instant::now());
            self.outgoing.push((
                id,
                protocol::ipc::gui_frame::Msg::GetTopology(protocol::ipc::GetTopology {}),
            ));
            return true;
        }
        self.editor.save = Save::default();
        self.editor.paddles = None;
        self.editor.map = self.editor.applied_map.clone();
        self.rebuild_layout();
        false
    }

    pub(crate) fn continue_save(&mut self) {
        if let Some(base) = self.editor.save.awaiting {
            if self.editor.revision <= base {
                return;
            }
            self.editor.save.awaiting = None;
            if self.editor.save.wanted.is_none() {
                let accepted = self.editor.save.placement.take();
                self.editor.save = Save::default();
                let applied: Vec<_> = self
                    .applied_links()
                    .into_iter()
                    .map(|(_, link)| link)
                    .collect();
                if self
                    .editor
                    .paddles
                    .as_ref()
                    .is_some_and(|draft| same_links(draft, &applied))
                {
                    self.editor.paddles = None;
                }
                if let Some(accepted) = accepted.filter(|p| p.len() == self.editor.nodes.len()) {
                    self.editor.baseline.clone_from(&accepted);
                    self.editor.placement = accepted;
                }
                self.editor.map = self.editor.applied_map.clone();
            }
        }
        self.apply_draft();
    }

    /// A free drag: proximity creates links without changing the requested placement.
    pub fn move_node(&mut self, node_id: &str, x: f64, y: f64) {
        let Some(i) = self.index_of(node_id) else {
            return;
        };
        if i >= self.editor.placement.len() || !x.is_finite() || !y.is_finite() {
            return;
        }
        self.editor.placement[i] = Pt::new(x, y);
    }

    /// A keyboard step: no snapping, so a step is always the step that was asked for.
    pub fn nudge_node(&mut self, node_id: &str, dx: f64, dy: f64) {
        let Some(i) = self.index_of(node_id) else {
            return;
        };
        if let Some(at) = self.editor.placement.get_mut(i) {
            at.x = (at.x + dx).clamp(-60.0, map::STAGE_W + 60.0);
            at.y = (at.y + dy).clamp(-70.0, map::STAGE_H + 40.0);
        }
    }
    /// Adjust one endpoint locally in absolute stage tangent coordinates.
    pub fn move_paddle(&mut self, link_id: &str, from: bool, start: f64, end: f64) {
        if !start.is_finite() || !end.is_finite() || !self.editor.editable {
            return;
        }
        let mut links = self.editor_links();
        let Some(doc) = links.iter_mut().find(|doc| doc.id == link_id) else {
            return;
        };
        let Some(a) = self
            .editor
            .nodes
            .iter()
            .position(|n| node_reference(&n.node_id) == doc.from.node)
        else {
            return;
        };
        let Some(b) = self
            .editor
            .nodes
            .iter()
            .position(|n| node_reference(&n.node_id) == doc.to.node)
        else {
            return;
        };
        let Some(facing) = self
            .faced(&self.editor.placement)
            .into_iter()
            .filter(|g| self.geometric_endpoints(doc, g).is_some())
            .max_by(|left, right| {
                let score = |g: &map::GeoLink| {
                    let display = if g.a == a { g.a_display } else { g.b_display };
                    let mon = self.editor.shapes[a].mons[display];
                    let at = self.editor.placement[a];
                    let origin = match g.dir {
                        map::Dir::Horizontal => at.y + mon.y,
                        map::Dir::Vertical => at.x + mon.x,
                    };
                    (g.span.1.min(origin + doc.from.end * self.editor.scale)
                        - g.span.0.max(origin + doc.from.start * self.editor.scale))
                    .max(0.0)
                };
                score(left).total_cmp(&score(right))
            })
        else {
            return;
        };
        let (node, display, endpoint) = if from {
            (
                a,
                if facing.a == a {
                    facing.a_display
                } else {
                    facing.b_display
                },
                &mut doc.from,
            )
        } else {
            (
                b,
                if facing.b == b {
                    facing.b_display
                } else {
                    facing.a_display
                },
                &mut doc.to,
            )
        };
        let mon = self.editor.shapes[node].mons[display];
        let at = self.editor.placement[node];
        let origin = match facing.dir {
            map::Dir::Horizontal => at.y + mon.y,
            map::Dir::Vertical => at.x + mon.x,
        };
        let span = map::clamp_paddle(start, end, facing.span.0, facing.span.1);
        let d = &self.editor.nodes[node].displays[display];
        let (extent, logical) = match facing.dir {
            map::Dir::Horizontal => (mon.h, d.h),
            map::Dir::Vertical => (mon.w, d.w),
        };
        (endpoint.start, endpoint.end) = map::logical_span(span, origin, extent, logical);
        self.editor.paddles = Some(links);
    }

    /// Queue the latest endpoint draft using the existing CAS autosave.
    pub fn drop_paddle(&mut self) {
        if self.editor.paddles.is_none() || !self.connection.is_connected() || !self.editor.editable
        {
            return;
        }
        self.editor.save.wanted = Some(self.editor_links());
        self.editor.save.paddles = self.editor.save.wanted.clone();
        self.editor.save.placement = Some(self.editor.placement.clone());
        self.editor.save.map = Some(self.current_map());
        self.apply_draft();
    }

    /// The pairs of members that face each other in `placement`, with how they face.
    fn faced(&self, placement: &[Pt]) -> Vec<map::GeoLink> {
        map::links(&self.editor.shapes, placement)
    }

    /// Endpoints in geometric order, and whether the document order is reversed.
    fn geometric_endpoints<'a>(
        &self,
        doc: &'a config::LinkConfig,
        g: &map::GeoLink,
    ) -> Option<(&'a config::EndpointConfig, &'a config::EndpointConfig, bool)> {
        let (ae, be) = g.side_of_b().edges();
        let matches = |a: &config::EndpointConfig, b: &config::EndpointConfig| {
            a.node == node_reference(&self.editor.nodes[g.a].node_id)
                && b.node == node_reference(&self.editor.nodes[g.b].node_id)
                && a.edge == ae
                && b.edge == be
                && self.editor.nodes[g.a]
                    .displays
                    .get(g.a_display)
                    .is_some_and(|d| d.id == a.display)
                && self.editor.nodes[g.b]
                    .displays
                    .get(g.b_display)
                    .is_some_and(|d| d.id == b.display)
        };
        if matches(&doc.from, &doc.to) {
            Some((&doc.from, &doc.to, false))
        } else if matches(&doc.to, &doc.from) {
            Some((&doc.to, &doc.from, true))
        } else {
            None
        }
    }

    /// The applied links, as the configuration schema writes them.
    fn applied_links(&self) -> Vec<(Option<(usize, usize)>, config::LinkConfig)> {
        self.editor
            .links
            .iter()
            .enumerate()
            .filter_map(|(index, link)| {
                let from = link.from.as_ref()?;
                let to = link.to.as_ref()?;
                let ends = self.index_of(&from.node_id).zip(self.index_of(&to.node_id));
                Some((
                    ends,
                    config::LinkConfig {
                        id: if link.id.is_empty() {
                            format!("link-{index}")
                        } else {
                            link.id.clone()
                        },
                        from: endpoint_config(from)?,
                        to: endpoint_config(to)?,
                        bidirectional: link.bidirectional,
                    },
                ))
            })
            .collect()
    }

    /// The links the map draft would save: untouched document pairs as they are, moved pairs
    /// as their exact contacts. The document's own text comes from this.
    pub fn editor_links(&self) -> Vec<config::LinkConfig> {
        self.editor_links_reconciled(false)
    }

    fn editor_links_reconciled(&self, reconcile: bool) -> Vec<config::LinkConfig> {
        let applied = self.editor.paddles.as_ref().map_or_else(
            || self.applied_links(),
            |links| {
                links
                    .iter()
                    .cloned()
                    .map(|link| {
                        let a = self
                            .editor
                            .nodes
                            .iter()
                            .position(|n| node_reference(&n.node_id) == link.from.node);
                        let b = self
                            .editor
                            .nodes
                            .iter()
                            .position(|n| node_reference(&n.node_id) == link.to.node);
                        (a.zip(b), link)
                    })
                    .collect()
            },
        );
        if (!reconcile && !self.editor.dirty())
            || self.editor.placement.len() != self.editor.nodes.len()
        {
            return applied.into_iter().map(|(_, link)| link).collect();
        }
        let now = self.faced(&self.editor.placement);
        let baseline = &self.editor.baseline;
        let moved = |i: usize| {
            reconcile
                || self.editor.map != self.editor.applied_map
                || self.editor.placement.get(i) != baseline.get(i)
        };
        let mut links: Vec<config::LinkConfig> = Vec::new();
        for (ends, link) in &applied {
            let missing = ends.is_none_or(|(i, j)| {
                (!link.from.is_auto()
                    && !self.editor.nodes[i]
                        .displays
                        .iter()
                        .any(|d| d.id == link.from.display))
                    || (!link.to.is_auto()
                        && !self.editor.nodes[j]
                            .displays
                            .iter()
                            .any(|d| d.id == link.to.display))
            });
            if missing || ends.is_some_and(|(i, j)| !moved(i) && !moved(j)) {
                links.push(link.clone());
            }
        }
        for link in &now {
            if !moved(link.a) && !moved(link.b) {
                continue;
            }
            let (a, b) = (
                self.editor.nodes[link.a].node_id.as_str(),
                self.editor.nodes[link.b].node_id.as_str(),
            );
            let (a_edge, b_edge) = link.side_of_b().edges();
            let (pa, pb) = self.pair(
                link.a,
                link.a_display,
                a_edge,
                link.b,
                link.b_display,
                b_edge,
            );
            if self.geo_short(link) && self.rule(&pa, &pb) != Some(config::BridgeDecision::Enabled)
            {
                continue;
            }
            let existing = applied
                .iter()
                .map(|(_, doc)| doc)
                .filter(|doc| {
                    !links.iter().any(|saved| saved.id == doc.id)
                        && self.geometric_endpoints(doc, link).is_some()
                })
                .max_by(|left, right| {
                    let mon = self.editor.shapes[link.a].mons[link.a_display];
                    let at = self.editor.placement[link.a];
                    let origin = match link.dir {
                        map::Dir::Horizontal => at.y + mon.y,
                        map::Dir::Vertical => at.x + mon.x,
                    };
                    let overlap = |doc: &config::LinkConfig| {
                        let (a, _, _) = self
                            .geometric_endpoints(doc, link)
                            .expect("matched endpoints");
                        let d = &self.editor.nodes[link.a].displays[link.a_display];
                        let (extent, logical) = match link.dir {
                            map::Dir::Horizontal => (mon.h, d.h),
                            map::Dir::Vertical => (mon.w, d.w),
                        };
                        let (start, end) =
                            map::layout_span((a.start, a.end), origin, extent, logical);
                        (link.span.1.min(end) - link.span.0.max(start)).max(0.0)
                    };
                    overlap(left).total_cmp(&overlap(right))
                });
            let mut id = existing.map(|doc| doc.id.clone()).unwrap_or_else(|| {
                format!(
                    "gui-{}-{}-{}-{}",
                    short_key(a),
                    short_key(b),
                    link.a_display,
                    link.b_display
                )
            });
            while links.iter().any(|existing| existing.id == id) {
                id.push('x');
            }
            let endpoint = |node: usize,
                            display: usize,
                            edge: config::Edge,
                            previous: Option<&config::EndpointConfig>| {
                let mon = self.editor.shapes[node].mons[display];
                let at = self.editor.placement[node];
                let origin = match link.dir {
                    map::Dir::Horizontal => at.y + mon.y,
                    map::Dir::Vertical => at.x + mon.x,
                };
                let d = &self.editor.nodes[node].displays[display];
                let (extent, logical) = match link.dir {
                    map::Dir::Horizontal => (mon.h, d.h),
                    map::Dir::Vertical => (mon.w, d.w),
                };
                let span = previous.map_or(link.span, |e| {
                    let (start, end) = map::layout_span((e.start, e.end), origin, extent, logical);
                    map::clamp_paddle(start, end, link.span.0, link.span.1)
                });
                let (start, end) = map::logical_span(span, origin, extent, logical);
                config::EndpointConfig {
                    node: node_reference(&self.editor.nodes[node].node_id),
                    display: self.editor.nodes[node].displays[display].id.clone(),
                    edge,
                    start,
                    end,
                }
            };
            // A guessed desktop has no stable display identity to persist.
            if self.editor.nodes[link.a]
                .displays
                .get(link.a_display)
                .is_none()
                || self.editor.nodes[link.b]
                    .displays
                    .get(link.b_display)
                    .is_none()
            {
                continue;
            }
            let ends = existing.and_then(|doc| self.geometric_endpoints(doc, link));
            let a = endpoint(link.a, link.a_display, a_edge, ends.map(|(a, _, _)| a));
            let b = endpoint(link.b, link.b_display, b_edge, ends.map(|(_, b, _)| b));
            let (from, to) = if ends.is_some_and(|(_, _, reversed)| reversed) {
                (b, a)
            } else {
                (a, b)
            };
            links.push(config::LinkConfig {
                id,
                from,
                to,
                bidirectional: existing.is_none_or(|doc| doc.bidirectional),
            });
        }
        links
    }

    /// Source and destination of a committed route. A third node cannot infer the target
    /// just from knowing who owns input.
    fn route(&self) -> (Option<usize>, Option<usize>) {
        use bifrost_desktop::workspace::Input;
        let Some(workspace) = self.workspace().filter(|_| self.connection.is_connected()) else {
            return (None, None);
        };
        let status = workspace.0;
        let this = self.self_node().and_then(|id| self.index_of(id));
        let peer = || {
            if !status.active_peer_node_id.is_empty() {
                return self.index_of(&status.active_peer_node_id);
            }
            // An older core only sends a name. Never guess between duplicate names.
            let mut matches = self.editor.nodes.iter().enumerate().filter(|(_, node)| {
                !status.active_peer.is_empty() && node.display_name == status.active_peer
            });
            let (index, _) = matches.next()?;
            matches.next().is_none().then_some(index)
        };
        match workspace.input() {
            Input::Here => (this, this),
            Input::Sending => (this, peer()),
            Input::Receiving => (peer(), this),
            _ => (None, None),
        }
    }

    /// The name of this computer.
    pub fn this_name(&self) -> String {
        let lang = self.look.language;
        self.self_node()
            .and_then(|id| self.editor.nodes.iter().find(|n| n.node_id == id))
            .map(|n| n.label(lang))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.config.display_name.clone())
    }

    /// The headline of the map: «3 компьютера · 4 экрана».
    pub fn map_title(&self) -> String {
        let lang = self.look.language;
        let nodes = self.editor.nodes.len();
        let screens: usize = self.editor.nodes.iter().map(|n| n.displays.len()).sum();
        format!(
            "{nodes} {} · {screens} {}",
            plural(
                nodes,
                [
                    text(lang, Key::Computer),
                    text(lang, Key::ComputersFew),
                    text(lang, Key::ComputersMany)
                ]
            ),
            plural(
                screens,
                [
                    text(lang, Key::Display),
                    text(lang, Key::DisplaysFew),
                    text(lang, Key::DisplaysMany)
                ]
            ),
        )
    }

    /// Everything the map draws, from the draft and the live state.
    pub fn map_model(&self) -> MapModel {
        let lang = self.look.language;
        let editor = &self.editor;
        let ready = editor.shapes.len() == editor.nodes.len()
            && editor.placement.len() == editor.nodes.len();
        if !ready {
            return MapModel::default();
        }
        let this = self.self_node().and_then(|id| self.index_of(id));
        let (source, target) = self.route();
        let backend = self.backend_label();
        let mut number = 0usize;
        let mut nodes = Vec::with_capacity(editor.nodes.len());
        let highest_version = self.highest_app_version();
        for (i, node) in editor.nodes.iter().enumerate() {
            let is_target = target == Some(i) && self.status.is_some();
            let single = node.displays.len() == 1;
            let mut mons = Vec::with_capacity(node.displays.len());
            for (k, display) in node.displays.iter().enumerate() {
                number += 1;
                let rect = editor.shapes[i].mons.get(k).copied().unwrap_or_default();
                let tag = if is_target && (display.primary || single) {
                    text(lang, Key::Input)
                } else {
                    ""
                };
                let sizing = editor
                    .map
                    .displays
                    .iter()
                    .find(|r| r.node_id == node.node_id && r.display_id == display.id);
                mons.push(MapMonitor {
                    rect,
                    num: format!("{number:02}"),
                    res: resolution(display),
                    tag,
                    display_id: display.id.clone(),
                    diagonal_inches: sizing.and_then(|r| r.diagonal_inches).or_else(|| {
                        display
                            .physical_size
                            .as_ref()
                            .map(|s| s.width_mm.hypot(s.height_mm) / 25.4)
                    }),
                    size_source: match sizing.map(|r| r.size_mode) {
                        Some(config::SizeMode::Manual) => "manual",
                        Some(config::SizeMode::Auto) => "auto",
                        _ if display.physical_size.is_some()
                            && (editor.revision == 0 || !editor.map.displays.is_empty()) =>
                        {
                            "auto"
                        }
                        _ => "unknown",
                    },
                    aspect: display_aspect(display),
                });
            }
            let os = if this == Some(i) {
                let backend = if node.system_name.is_empty() {
                    backend.clone()
                } else {
                    node.system_name.clone()
                };
                if backend == text(lang, Key::Unknown) {
                    text(lang, Key::ThisComputer).to_owned()
                } else {
                    fill_named(lang, Key::ThisComputerBackend, &[("backend", &backend)])
                }
            } else if !node.system_name.is_empty() {
                format!(
                    "{} · {}",
                    text(
                        lang,
                        if node.online {
                            Key::Online
                        } else {
                            Key::Offline2
                        }
                    ),
                    node.system_name
                )
            } else {
                String::new()
            };
            let focus = if node.displays.is_empty() {
                text(lang, Key::TheDisplaysHaveNotArrivedYet).to_owned()
            } else if is_target {
                text(lang, Key::InputHere2).to_owned()
            } else if this == Some(i) {
                text(lang, Key::ThisComputer).to_owned()
            } else if !node.online {
                text(lang, Key::Offline2).to_owned()
            } else {
                text(lang, Key::Online).to_owned()
            };
            let version = self.node_app_version(&node.node_id);
            let needs_update = super::version_is_older(&version, &highest_version);
            nodes.push(MapNode {
                node_id: node.node_id.clone(),
                name: node.label(lang),
                os,
                focus,
                app_version: {
                    if version.is_empty() {
                        text(lang, Key::VersionUnknown).to_owned()
                    } else {
                        format!("Bifrost {version}")
                    }
                },
                update_badge: if needs_update {
                    fill(lang, Key::UpdateAvailable, &[&highest_version])
                } else {
                    String::new()
                },
                game_guard_badge: if this == Some(i) {
                    self.status
                        .as_ref()
                        .map(|status| bifrost_desktop::workspace::Workspace(status).edge_note(lang))
                        .unwrap_or_default()
                } else {
                    String::new()
                },
                online: node.online,
                target: is_target,
                approx: node.displays.iter().any(|d| !d.native_known),
                at: editor.placement[i],
                w: editor.shapes[i].w,
                h: editor.shapes[i].h,
                mons,
            });
        }
        let dirty = editor.dirty();
        let mut links = Vec::new();
        let facing = self.faced(&editor.placement);
        for doc in self.editor_links() {
            let Some(a) = editor
                .nodes
                .iter()
                .position(|n| node_reference(&n.node_id) == doc.from.node)
            else {
                continue;
            };
            let Some(b) = editor
                .nodes
                .iter()
                .position(|n| node_reference(&n.node_id) == doc.to.node)
            else {
                continue;
            };
            let whole_desktop = doc.from.is_auto() || doc.to.is_auto();
            let mut missing = false;
            let mut endpoint = |node: usize, e: &config::EndpointConfig| {
                let local = self
                    .endpoint_segment(node, e, editor.scale)
                    .unwrap_or_else(|| {
                        missing |= !e.is_auto();
                        let shape = &editor.shapes[node];
                        let start = e.start * editor.scale;
                        let length = (e.end - e.start) * editor.scale;
                        match e.edge {
                            config::Edge::Left => Rect::new(
                                0.0,
                                start,
                                0.0,
                                if e.is_auto() { shape.h } else { length },
                            ),
                            config::Edge::Right => Rect::new(
                                shape.w,
                                start,
                                0.0,
                                if e.is_auto() { shape.h } else { length },
                            ),
                            config::Edge::Top => Rect::new(
                                start,
                                0.0,
                                if e.is_auto() { shape.w } else { length },
                                0.0,
                            ),
                            config::Edge::Bottom => Rect::new(
                                start,
                                shape.h,
                                if e.is_auto() { shape.w } else { length },
                                0.0,
                            ),
                        }
                    });
                let at = editor.placement[node];
                Rect::new(at.x + local.x, at.y + local.y, local.w, local.h)
            };
            let f = endpoint(a, &doc.from);
            let t = endpoint(b, &doc.to);
            let dir = match doc.from.edge {
                config::Edge::Left | config::Edge::Right => map::Dir::Horizontal,
                config::Edge::Top | config::Edge::Bottom => map::Dir::Vertical,
            };
            let a_span = match dir {
                map::Dir::Horizontal => (f.y, f.y + f.h),
                map::Dir::Vertical => (f.x, f.x + f.w),
            };
            let b_span = match dir {
                map::Dir::Horizontal => (t.y, t.y + t.h),
                map::Dir::Vertical => (t.x, t.x + t.w),
            };
            let a_display = editor.nodes[a]
                .displays
                .iter()
                .position(|d| d.id == doc.from.display)
                .unwrap_or(0);
            let b_display = editor.nodes[b]
                .displays
                .iter()
                .position(|d| d.id == doc.to.display)
                .unwrap_or(0);
            let span = facing
                .iter()
                .filter(|g| self.geometric_endpoints(&doc, g).is_some())
                .max_by(|left, right| {
                    let score = |g: &map::GeoLink| {
                        (g.span.1.min(a_span.1) - g.span.0.max(a_span.0)).max(0.0)
                    };
                    score(left).total_cmp(&score(right))
                })
                .map_or((a_span.0.max(b_span.0), a_span.1.min(b_span.1)), |g| g.span);
            let from = Pt::new(f.x + f.w / 2.0, f.y + f.h / 2.0);
            let to = Pt::new(t.x + t.w / 2.0, t.y + t.h / 2.0);
            let documented = editor.links.iter().find(|l| l.id == doc.id);
            let (a_node, b_node) = (&editor.nodes[a], &editor.nodes[b]);
            let offline = !a_node.online || !b_node.online;
            let active = !offline
                && ((source == Some(a) && target == Some(b))
                    || (source == Some(b) && target == Some(a)));
            let state = if missing || documented.is_some_and(|d| !d.active) && !dirty {
                LinkState::Inactive
            } else if offline {
                LinkState::Offline
            } else if active {
                LinkState::Active
            } else {
                LinkState::Idle
            };
            let forward = source == Some(a);
            let pa = config::BridgeEndpointConfig {
                node_id: a_node.node_id.clone(),
                display_id: doc.from.display.clone(),
                edge: doc.from.edge,
            };
            let pb = config::BridgeEndpointConfig {
                node_id: b_node.node_id.clone(),
                display_id: doc.to.display.clone(),
                edge: doc.to.edge,
            };
            let short = if whole_desktop || missing {
                false
            } else {
                let da = &a_node.displays[a_display];
                let db = &b_node.displays[b_display];
                let (ea, eb) = match dir {
                    map::Dir::Horizontal => (da.h, db.h),
                    map::Dir::Vertical => (da.w, db.w),
                };
                doc.from.end - doc.from.start + map::MIN_OVERLAP < 32.0_f64.max(ea * 0.02)
                    || doc.to.end - doc.to.start + map::MIN_OVERLAP < 32.0_f64.max(eb * 0.02)
            };
            let decision = self.rule(&pa, &pb);
            links.push(MapLink {
                a,
                b,
                from,
                to,
                dir,
                span,
                a_span,
                b_span,
                a_display,
                b_display,
                id: doc.id.clone(),
                state,
                whole_desktop,
                forward,
                bridge_id: bridge_identity(&pa, &pb),
                disabled: decision == Some(config::BridgeDecision::Disabled)
                    || short && decision != Some(config::BridgeDecision::Enabled),
                short_candidate: short && decision.is_none(),
                a_logical_length: doc.from.end - doc.from.start,
                b_logical_length: doc.to.end - doc.to.start,
            });
        }
        // Short geometric candidates remain visible even though they are not runtime links.
        for g in &facing {
            let (ae, be) = g.side_of_b().edges();
            let (pa, pb) = self.pair(g.a, g.a_display, ae, g.b, g.b_display, be);
            let bridge_id = bridge_identity(&pa, &pb);
            if links.iter().any(|l| {
                l.bridge_id == bridge_id
                    && (l.span.0 - g.span.0).abs() < map::MIN_OVERLAP
                    && (l.span.1 - g.span.1).abs() < map::MIN_OVERLAP
            }) {
                continue;
            }
            if !self.geo_short(g) && self.rule(&pa, &pb) != Some(config::BridgeDecision::Disabled) {
                continue;
            }
            let am = editor.shapes[g.a].mons[g.a_display];
            let bm = editor.shapes[g.b].mons[g.b_display];
            let da = &editor.nodes[g.a].displays[g.a_display];
            let db = &editor.nodes[g.b].displays[g.b_display];
            let len = g.span.1 - g.span.0;
            let (a_len, b_len) = match g.dir {
                map::Dir::Horizontal => (len / am.h * da.h, len / bm.h * db.h),
                map::Dir::Vertical => (len / am.w * da.w, len / bm.w * db.w),
            };
            links.push(MapLink {
                a: g.a,
                b: g.b,
                from: g.from,
                to: g.to,
                dir: g.dir,
                span: g.span,
                a_span: g.span,
                b_span: g.span,
                a_display: g.a_display,
                b_display: g.b_display,
                id: bridge_id.clone(),
                bridge_id,
                state: LinkState::Idle,
                whole_desktop: false,
                forward: true,
                disabled: true,
                short_candidate: self.rule(&pa, &pb).is_none(),
                a_logical_length: a_len,
                b_logical_length: b_len,
            });
        }
        MapModel {
            nodes,
            links,
            screens: number,
            dirty,
        }
    }

    /// The other computers: members of `Status` that are not this one.
    pub fn peers(&self) -> Vec<PeerRow> {
        let lang = self.look.language;
        let Some(status) = &self.status else {
            return Vec::new();
        };
        let this = self.self_node();
        let workspace = bifrost_desktop::workspace::Workspace(status);
        workspace
            .peers()
            .filter(|m| Some(m.node_id.as_str()) != this)
            .map(|m| {
                let name = workspace.peer_name(m, lang).into_owned();
                let id = short_id(&m.node_id).to_uppercase();
                let meta = if id.chars().count() == 8 {
                    let (l, r) = id.split_at(4);
                    format!("{l}·{r}")
                } else {
                    id
                };
                PeerRow {
                    node_id: m.node_id.clone(),
                    initials: name
                        .chars()
                        .filter(|c| c.is_alphanumeric())
                        .take(2)
                        .flat_map(char::to_uppercase)
                        .collect(),
                    name,
                    meta,
                    online: m.online,
                    pairing_maybe_removed: !m.online && m.pairing_maybe_removed,
                }
            })
            .collect()
    }
}

fn display_aspect(display: &EditorDisplay) -> f64 {
    if display.native_w > 0.0 && display.native_h > 0.0 {
        display.native_w / display.native_h
    } else {
        display.w / display.h
    }
}

fn bridge_identity(a: &config::BridgeEndpointConfig, b: &config::BridgeEndpointConfig) -> String {
    let key =
        |e: &config::BridgeEndpointConfig| format!("{:?}", (&e.node_id, &e.display_id, e.edge));
    let (a, b) = (key(a), key(b));
    if a <= b {
        format!("{a}|{b}")
    } else {
        format!("{b}|{a}")
    }
}

/// «1920×1080», «≈ 3840×2160», and «· 90°» for a rotated display.
fn resolution(display: &EditorDisplay) -> String {
    let known = display.native_known;
    let (width, height) = if known {
        (
            if display.native_w > 0.0 {
                display.native_w
            } else {
                display.w * display.scale
            },
            if display.native_h > 0.0 {
                display.native_h
            } else {
                display.h * display.scale
            },
        )
    } else {
        (display.w, display.h)
    };
    let scale = if known && (display.scale - 1.0).abs() > 0.005 {
        format!(" · {:.0}%", display.scale * 100.0)
    } else {
        String::new()
    };
    let rotation = if display.rotation == 0 {
        String::new()
    } else {
        format!(" · {}°", display.rotation)
    };
    format!(
        "{}{width:.0}×{height:.0}{scale}{rotation}",
        if known { "" } else { "≈ " }
    )
}

fn same_links(a: &[config::LinkConfig], b: &[config::LinkConfig]) -> bool {
    a.len() == b.len() && a.iter().all(|link| b.contains(link))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view_model::{CoreEndpoint, EditorNode, LocalConfig};

    #[test]
    fn disabled_bridge_pair_survives_regeneration_and_reverse_order() {
        let mut vm = paddles();
        let link = vm.map_model().links.remove(0);
        vm.set_bridge_enabled(&link.id, false);
        assert!(vm.map_model().links.iter().all(|l| l.disabled));
        let rules = vm.editor.map.bridges.clone();
        let id = vm.editor.nodes[1].node_id.clone();
        let at = vm.editor.placement[1];
        vm.move_node(&id, at.x + 5.0, at.y + 5.0);
        assert!(vm
            .map_model()
            .links
            .iter()
            .filter(|l| l.bridge_id == link.bridge_id)
            .all(|l| l.disabled));
        assert_eq!(vm.editor.map.bridges, rules);
        let rule = &rules[0];
        assert!(rule.matches(&rule.b, &rule.a));
        let persisted = vm.topology_with(vm.editor_links());
        let text = toml::to_string(&persisted).unwrap();
        let loaded: config::TopologyConfig = toml::from_str(&text).unwrap();
        assert_eq!(loaded.map.bridges, rules);
        vm.set_bridge_enabled(&link.bridge_id, true);
        assert!(vm
            .map_model()
            .links
            .iter()
            .filter(|l| l.bridge_id == link.bridge_id)
            .all(|l| !l.disabled));
    }

    #[test]
    fn display_resize_only_changes_layout_and_cancel_restores_it() {
        let mut vm = paddles();
        let node = vm.editor.nodes[0].node_id.clone();
        let display = vm.editor.nodes[0].displays[0].clone();
        let before = vm.current_map();
        vm.resize_display(&node, &display.id, 100.0);
        assert_eq!(vm.editor.nodes[0].displays[0], display);
        assert_ne!(vm.current_map(), before);
        assert_eq!(
            vm.editor.map.displays[0].size_mode,
            config::SizeMode::Manual
        );
        vm.cancel_display_resize();
        assert_eq!(vm.current_map(), before);
    }

    #[test]
    fn cancelled_paddle_drag_restores_last_drop_without_changing_the_queue() {
        let mut vm = paddles();
        let link = vm.map_model().links.remove(0);
        vm.move_paddle(&link.id, true, link.span.0 + 10.0, link.span.0 + 30.0);
        vm.drop_paddle();
        let dropped = vm.editor_links();
        let save = vm.editor.save.clone();
        vm.move_paddle(&link.id, true, link.span.0 + 40.0, link.span.0 + 60.0);
        assert_ne!(vm.editor_links(), dropped);
        vm.restore_placement();
        assert_eq!(vm.editor_links(), dropped);
        assert_eq!(vm.editor.save, save);
    }

    #[test]
    fn geometry_rebuild_discards_undropped_paddle_adjustment() {
        let mut vm = paddles();
        let link = vm.map_model().links.remove(0);
        vm.move_paddle(&link.id, true, link.span.0 + 10.0, link.span.0 + 30.0);
        assert!(vm.editor.paddles.is_some());
        vm.editor.nodes[0].displays[0].h = 720.0;
        vm.rebuild_layout();
        assert!(vm.editor.paddles.is_none());
    }

    #[test]
    fn reversed_horizontal_and_vertical_links_keep_endpoint_ownership_on_edit_and_move() {
        for vertical in [false, true] {
            let mut vm = paddles();
            if vertical {
                let at = vm.editor.placement[0];
                vm.editor.placement[1] = Pt::new(at.x, at.y + vm.editor.shapes[0].h + 40.0);
            }
            let mut docs = vm.editor_links();
            let doc = &mut docs[0];
            std::mem::swap(&mut doc.from, &mut doc.to);
            docs[0].id = "reversed".into();
            vm.editor.paddles = Some(docs.clone());
            let link = vm.map_model().links.remove(0);
            vm.move_paddle(&link.id, true, link.span.0 + 15.0, link.span.0 + 35.0);
            let adjusted = vm.editor_links().remove(0);
            assert_eq!(adjusted.id, "reversed");
            assert_eq!(adjusted.from.node, docs[0].from.node);
            assert_eq!(adjusted.to, docs[0].to);
            assert_ne!(adjusted.from.start, docs[0].from.start);
            vm.move_paddle(&link.id, false, link.span.0 + 10.0, link.span.0 + 50.0);
            let adjusted = vm.editor_links().remove(0);
            let id = vm.editor.nodes[1].node_id.clone();
            let at = vm.editor.placement[1];
            vm.move_node(&id, at.x + 5.0, at.y + 5.0);
            let moved = vm.editor_links().remove(0);
            assert_eq!(moved.id, adjusted.id);
            assert_eq!(moved.from, adjusted.from);
            assert_eq!(moved.to.node, adjusted.to.node);
            assert_eq!(moved.to.start, adjusted.to.start);
        }
    }

    #[test]
    fn resized_displays_reconcile_queued_segments_before_cas_submission() {
        let mut vm = paddles();
        let link = vm.map_model().links.remove(0);
        vm.move_paddle(&link.id, true, link.span.0 + 40.0, link.span.0 + 70.0);
        vm.move_paddle(&link.id, false, link.span.0 + 40.0, link.span.0 + 70.0);
        vm.drop_paddle();
        let first = vm.editor.save.sent.clone().unwrap();
        vm.take_outgoing();
        vm.move_paddle(&link.id, true, link.span.0 + 50.0, link.span.0 + 75.0);
        vm.move_paddle(&link.id, false, link.span.0 + 50.0, link.span.0 + 75.0);
        vm.drop_paddle();
        for node in &mut vm.editor.nodes {
            node.displays[0].h = 400.0;
        }
        vm.rebuild_layout();
        let reconciled = vm.editor.save.wanted.clone().unwrap();
        assert_eq!(vm.editor_links(), reconciled);
        for doc in &reconciled {
            assert!(doc.from.end <= 400.0 + 1e-6);
            assert!(doc.to.end <= 400.0 + 1e-6);
        }
        assert_eq!(vm.editor.save.sent.as_ref(), Some(&first));
        vm.on_layout_verdict(
            first.request_id,
            &protocol::ipc::OpResult {
                ok: true,
                error_code: String::new(),
            },
        );
        vm.editor.revision += 1;
        vm.continue_save();
        assert_eq!(vm.editor.save.sent.as_ref().unwrap().links, reconciled);
    }

    fn paddles() -> ViewModel {
        let mut vm = ViewModel::new(
            CoreEndpoint::Ready {
                description: "paddle-test".into(),
            },
            LocalConfig::default(),
        );
        vm.on_connected("paddle-test");
        vm.editor.editable = true;
        vm.editor.nodes = ["aa".repeat(32), "bb".repeat(32)]
            .into_iter()
            .map(|id| EditorNode {
                node_id: id,
                display_name: String::new(),
                system_name: String::new(),
                online: true,
                displays: vec![EditorDisplay {
                    id: "stable-display".into(),
                    x: 0.0,
                    y: 0.0,
                    w: 1920.0,
                    h: 1080.0,
                    primary: true,
                    native_known: true,
                    native_w: 1920.0,
                    native_h: 1080.0,
                    scale: 1.0,
                    rotation: 0,
                    physical_size: None,
                }],
            })
            .collect();
        vm.rebuild_layout();
        let a = vm.editor.placement[0];
        vm.editor.placement[1] = Pt::new(a.x + vm.editor.shapes[0].w + 40.0, a.y);
        vm
    }

    #[test]
    fn independent_paddles_round_trip_without_moving_nodes() {
        let mut vm = paddles();
        let link = vm.map_model().links.remove(0);
        let positions = vm.editor.placement.clone();
        vm.move_paddle(&link.id, true, link.span.0 + 12.0, link.span.0 + 30.0);
        vm.move_paddle(&link.id, false, link.span.0 + 36.0, link.span.0 + 60.0);
        assert_eq!(vm.editor.placement, positions);
        assert!(vm.take_outgoing().is_empty());
        let links = vm.editor_links();
        assert_ne!(links[0].from.start, links[0].to.start);
        assert_eq!(links[0].from.display, "stable-display");
        let topology = vm.topology_with(links.clone());
        let text = toml::to_string(&topology).unwrap();
        let restored: config::TopologyConfig = toml::from_str(&text).unwrap();
        assert_eq!(restored.links, topology.links);
        vm.drop_paddle();
        assert!(vm.editor.save.sent.is_some());
    }

    #[test]
    fn paddles_clamp_and_disappear_when_displays_stop_facing() {
        let mut vm = paddles();
        let link = vm.map_model().links.remove(0);
        vm.move_paddle(&link.id, true, link.span.0 - 100.0, link.span.1 + 100.0);
        let adjusted = vm.map_model().links.remove(0);
        assert_eq!(adjusted.a_span, link.span);
        let id = vm.editor.nodes[1].node_id.clone();
        let at = vm.editor.placement[1];
        vm.move_node(&id, at.x, at.y + 500.0);
        assert!(vm.editor_links().is_empty());
    }

    #[test]
    fn paddle_drop_queue_is_latest_wins() {
        let mut vm = paddles();
        let link = vm.map_model().links.remove(0);
        vm.move_paddle(&link.id, true, link.span.0, link.span.0 + 20.0);
        vm.drop_paddle();
        let first = vm.editor.save.sent.clone().unwrap();
        vm.take_outgoing();
        vm.move_paddle(&link.id, false, link.span.0 + 30.0, link.span.0 + 50.0);
        vm.drop_paddle();
        let latest = vm.editor_links();
        assert_eq!(vm.editor.save.wanted.as_ref(), Some(&latest));
        assert_eq!(vm.editor.save.sent.as_ref(), Some(&first));
        assert!(vm.take_outgoing().is_empty());
        vm.on_layout_verdict(
            first.request_id,
            &protocol::ipc::OpResult {
                ok: true,
                error_code: String::new(),
            },
        );
        assert!(vm.take_outgoing().is_empty());
        vm.editor.revision += 1;
        vm.continue_save();
        assert_eq!(vm.editor.save.sent.as_ref().unwrap().links, latest);
    }

    #[test]
    fn legacy_whole_desktop_and_contact_documents_stay_untouched() {
        let mut vm = paddles();
        vm.editor.baseline = vm.editor.placement.clone();
        let endpoint =
            |node: &str, display: &str, edge: &str, start, end| protocol::ipc::EndpointView {
                node_id: node.into(),
                display_id: display.into(),
                edge: edge.into(),
                segment_start: start,
                segment_end: end,
            };
        for display in ["auto", "stable-display"] {
            vm.editor.links = vec![protocol::ipc::LinkView {
                id: "legacy".into(),
                from: Some(endpoint(
                    &vm.editor.nodes[0].node_id,
                    display,
                    "right",
                    100.0,
                    500.0,
                )),
                to: Some(endpoint(
                    &vm.editor.nodes[1].node_id,
                    display,
                    "left",
                    200.0,
                    600.0,
                )),
                bidirectional: true,
                active: true,
                ..Default::default()
            }];
            let links = vm.editor_links();
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].id, "legacy");
            assert_eq!(links[0].from.display, display);
            assert_eq!(links[0].to.display, display);
            assert_eq!(vm.map_model().links.len(), 1);
        }
    }

    #[test]
    fn moving_nodes_preserves_offsets_then_clamps_to_smaller_overlap() {
        let mut vm = paddles();
        let link = vm.map_model().links.remove(0);
        vm.move_paddle(&link.id, false, link.span.0 + 20.0, link.span.0 + 50.0);
        let before = vm.editor_links()[0].to.clone();
        let id = vm.editor.nodes[1].node_id.clone();
        let at = vm.editor.placement[1];
        vm.move_node(&id, at.x + 10.0, at.y + 5.0);
        assert_eq!(vm.editor_links()[0].to, before);
        let shrinking_overlap = vm.editor.shapes[0].h - 10.0;
        vm.move_node(&id, at.x + 10.0, at.y + shrinking_overlap);
        let clamped = vm.map_model().links.remove(0);
        assert!(clamped.b_span.0 >= clamped.span.0);
        assert!(clamped.b_span.1 <= clamped.span.1);
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    #[test]
    fn native_mode_and_scale_are_labels_not_layout_geometry() {
        let mut display = EditorDisplay {
            id: "eDP-1".into(),
            x: 0.0,
            y: 0.0,
            w: 2560.0 / 1.5,
            h: 1600.0 / 1.5,
            primary: true,
            native_known: true,
            native_w: 2560.0,
            native_h: 1600.0,
            scale: 1.5,
            rotation: 0,
            physical_size: None,
        };
        assert_eq!(resolution(&display), "2560×1600 · 150%");
        assert_eq!(display.w, 2560.0 / 1.5);
        display.native_known = false;
        assert_eq!(resolution(&display), "≈ 1707×1067");

        // A peer of a version without the native fields: the scale still reconstructs them.
        display.native_known = true;
        display.native_w = 0.0;
        display.native_h = 0.0;
        assert_eq!(resolution(&display), "2560×1600 · 150%");

        // 100 % carries no note, and a rotated monitor keeps its degree suffix.
        display.scale = 1.0;
        display.native_w = 1920.0;
        display.native_h = 1200.0;
        assert_eq!(resolution(&display), "1920×1200");
        display.rotation = 90;
        assert_eq!(resolution(&display), "1920×1200 · 90°");
    }

    #[test]
    fn malformed_remote_physical_metadata_stays_unknown() {
        for size in [
            [0.0, 300.0],
            [f64::NAN, 300.0],
            [10000.0, 300.0],
            [500.0, 30.0],
        ] {
            let view = protocol::ipc::DisplayView {
                logical_w: 1920.0,
                logical_h: 1080.0,
                physical_size: Some(protocol::wire::PhysicalSize {
                    width_mm: size[0],
                    height_mm: size[1],
                    source: "edid".into(),
                }),
                ..Default::default()
            };
            let display = EditorDisplay::from_view(&view);
            assert!(display.physical_size.is_none());
            assert_eq!((display.w, display.h), (1920.0, 1080.0));
        }
    }
}
