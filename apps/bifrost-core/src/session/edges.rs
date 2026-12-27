//! A local gate ahead of normal switching. It can withhold an edge request,
//! never take a lease or relax physical-state, return or game-mode checks.
use super::{workspace, Session};
use config::{
    edge::{Mode, Policy, Rule},
    BridgeEndpointConfig as Endpoint,
};
use geometry::{Edge, NodeId, Point, Position, Size, Transition};
use protocol::ipc;

#[derive(Default)]
pub(super) struct Edges {
    fallback: Policy,
    rules: Vec<Rule>,
    apps: std::collections::BTreeMap<String, Mode>,
    foreground: Option<(NodeId, Mode)>,
    // Same order as the resolved topology, including split desktop-wide links.
    policies: Vec<Policy>,
    contact: Option<Contact>,
    await_retreat: bool,
    paused_until: u64,
}

struct Contact {
    crossing: Transition,
    waiting: Wait,
    until: u64,
}

enum Wait {
    Dwell,
    Shortcut,
    Push { remaining: f64 },
    Ready,
}

/// Tangential motion is never evidence of pushing against a wall.
fn effort(side: Edge, motion: Point) -> (f64, f64) {
    let normal = side.outward_normal();
    (
        motion.x * normal.x + motion.y * normal.y,
        (motion.y * normal.x - motion.x * normal.y).abs(),
    )
}

fn at_rim(side: Edge, p: &Position, size: Size) -> bool {
    match side {
        Edge::Left => p.x <= 1.0,
        Edge::Right => p.x >= size.width - 1.0,
        Edge::Top => p.y <= 1.0,
        Edge::Bottom => p.y >= size.height - 1.0,
    }
}

fn protected(policy: Policy, hit: &Transition, size: Size) -> bool {
    if policy.mode == Mode::Blocked {
        return true;
    }
    let end = &hit.source;
    let along = end.segment.start + hit.t * end.segment.len();
    let (x, y) = match end.edge {
        Edge::Left => (0., along),
        Edge::Right => (size.width, along),
        Edge::Top => (along, 0.),
        Edge::Bottom => (along, size.height),
    };
    let near_x = x.min(size.width - x);
    let near_y = y.min(size.height - y);
    // The top strip includes close buttons on either side of a maximised window.
    (policy.corners && near_x < 32. && near_y < 32.)
        || (policy.window_controls && y < 40. && near_x < 100.)
        || policy.taskbar.is_some_and(|side| match side.to_geometry() {
            Edge::Left => x < 48.,
            Edge::Right => size.width - x < 48.,
            Edge::Top => y < 48.,
            Edge::Bottom => size.height - y < 48.,
        })
}

fn authored(link: &config::LinkConfig, local: NodeId, policy: Policy) -> Option<Rule> {
    let endpoint = |e: &config::EndpointConfig| {
        let id = config::parse_node_ref(&e.node, local.as_bytes()).ok()?;
        Some(Endpoint {
            node_id: crate::command::node_id_hex(&id),
            display_id: e.display.clone(),
            edge: e.edge,
        })
    };
    Some(Rule {
        a: endpoint(&link.from)?,
        b: endpoint(&link.to)?,
        policy,
    })
}

impl Edges {
    pub(super) fn foreground_changed(&mut self, local: NodeId, signals: &ipc::GameGuardSignals) {
        self.cancel();
        self.foreground = if self.apps.is_empty() || !signals.available {
            None
        } else {
            config::edge::application_key(&signals.app)
                .and_then(|key| self.apps.get(&key).map(|&m| (local, m)))
        };
    }

    pub(super) fn applications(&self) -> Vec<ipc::AppEdge> {
        self.apps
            .iter()
            .map(|(app, mode)| ipc::AppEdge {
                app: app.clone(),
                mode: mode.as_str().into(),
            })
            .collect()
    }

    pub(super) fn cancel(&mut self) {
        self.contact = None;
    }
    /// An explicit return has no geometric entry point. Do not treat the
    /// virtual lease coordinate or a still-pinned cursor as a new approach.
    pub(super) fn returned_by_command(&mut self) {
        self.cancel();
        self.await_retreat = true;
    }

    pub(super) fn needs_seed(&self) -> bool {
        self.await_retreat
    }

    pub(super) fn observe_return(&mut self, p: &Position, size: Size, hysteresis: f64) {
        let inset = hysteresis.max(2.).min(size.width.min(size.height) * 0.25);
        self.await_retreat =
            p.x < inset || p.y < inset || size.width - p.x < inset || size.height - p.y < inset;
    }

    pub(super) fn discrete(&mut self, key: bool) {
        // A modifier may be part of the assigned shortcut. The agent reports
        // that action only after the entire physical chord has been released.
        if !key
            || !matches!(
                self.contact.as_ref().map(|c| &c.waiting),
                Some(Wait::Shortcut)
            )
        {
            self.cancel();
        }
    }

    pub(super) fn rebuild(&mut self, topology: Option<&geometry::Topology>) {
        self.cancel();
        self.policies.clear();
        if self.rules.is_empty() {
            return;
        }
        let Some(topology) = topology else { return };
        for link in &topology.links {
            let matches = |e: &Endpoint, actual: &geometry::Endpoint| {
                e.edge.to_geometry() == actual.edge
                    && (e.display_id == config::AUTO_DISPLAY
                        || e.display_id == actual.display.as_str())
                    && config::node_id_from_hex(&e.node_id) == Some(*actual.node.as_bytes())
            };
            // An exact screen pair is more specific than a whole desktop rule.
            let policy = self
                .rules
                .iter()
                .filter(|r| {
                    matches(&r.a, &link.source) && matches(&r.b, &link.target)
                        || matches(&r.b, &link.source) && matches(&r.a, &link.target)
                })
                .min_by_key(|r| {
                    u8::from(r.a.display_id == config::AUTO_DISPLAY)
                        + u8::from(r.b.display_id == config::AUTO_DISPLAY)
                })
                .map_or(self.fallback, |r| r.policy);
            self.policies.push(policy);
        }
    }

    pub(super) fn for_window(
        &self,
        local: NodeId,
        link: &config::LinkConfig,
    ) -> Option<ipc::EdgePolicy> {
        let mut policy = self.fallback;
        if !self.rules.is_empty() {
            let pair = authored(link, local, policy)?;
            if let Some(rule) = self.rules.iter().find(|r| r.same_pair(&pair)) {
                policy = rule.policy;
            }
        }
        (policy != Policy::default()).then(|| policy.into())
    }

    fn policy(&self, hit: &Transition) -> Policy {
        self.policies
            .get(hit.link)
            .copied()
            .unwrap_or(self.fallback)
    }

    pub(super) fn portal_allows(&self, hit: &Transition, size: Size) -> bool {
        // The activation alone does not establish dwell, pressure, direction or key release.
        let policy = self.policy(hit);
        policy.mode == Mode::Free && !protected(policy, hit, size)
    }

    pub(super) fn consider(
        &mut self,
        hit: Transition,
        p: &Position,
        size: Size,
        motion: Point,
        now: u64,
    ) -> Option<Transition> {
        let mut policy = self.policy(&hit);
        // A chain from a remote screen must not see the local foreground app.
        if let Some((source, mode)) = self.foreground {
            if source == hit.source.node {
                policy = policy.for_application(mode);
            }
        }
        let previous = self.contact.take();
        if protected(policy, &hit, size) {
            return None;
        }
        if policy.mode == Mode::Free {
            return Some(hit);
        }
        let side = hit.source.edge;
        let (normal, tangent) = effort(side, motion);
        if !at_rim(side, p, size) || !normal.is_finite() || !tangent.is_finite() {
            return None;
        }
        if policy.mode == Mode::Smart {
            return (normal > 0. && normal >= tangent * 1.25).then_some(hit);
        }
        if let Some(mut contact) = previous.filter(|c| {
            c.crossing.link == hit.link
                && c.crossing.direction == hit.direction
                && (matches!(c.waiting, Wait::Dwell) || now <= c.until)
        }) {
            // Subpixel jitter does not restart dwell while still in the rim.
            if normal < -1. {
                return None;
            }
            contact.crossing = hit;
            self.contact = Some(contact);
            self.push(motion, now);
            return None;
        }
        if normal <= 0. {
            return None;
        }
        let (waiting, duration) = match policy.mode {
            Mode::Dwell => (Wait::Dwell, u64::from(policy.delay_ms)),
            Mode::Resistance => (
                Wait::Push {
                    remaining: f64::from(policy.pressure),
                },
                600,
            ),
            Mode::Shortcut => (Wait::Shortcut, 2000),
            _ => return None,
        };
        self.contact = Some(Contact {
            crossing: hit,
            waiting,
            until: now.saturating_add(duration),
        });
        None
    }

    pub(super) fn pressure_wanted(&self) -> bool {
        matches!(
            self.contact.as_ref().map(|c| &c.waiting),
            Some(Wait::Push { .. })
        )
    }
    pub(super) fn push(&mut self, motion: Point, now: u64) {
        let Some(c) = &mut self.contact else { return };
        let Wait::Push { remaining } = &mut c.waiting else {
            return;
        };
        let (normal, tangent) = effort(c.crossing.source.edge, motion);
        if now > c.until || normal < 0. {
            self.cancel();
            return;
        }
        if normal.is_finite() && normal > tangent {
            *remaining -= normal;
            if *remaining <= 0. {
                c.waiting = Wait::Ready;
            }
        }
    }

    pub(super) fn released_chord(&mut self, now: u64) {
        if let Some(c) = self
            .contact
            .as_mut()
            .filter(|c| matches!(c.waiting, Wait::Shortcut) && now <= c.until)
        {
            c.waiting = Wait::Ready;
        }
    }
    pub(super) fn pause(&mut self, minutes: u32, now: u64) -> bool {
        if !matches!(minutes, 0 | 5 | 15 | 30) {
            return false;
        }
        self.cancel();
        self.paused_until = if minutes == 0 {
            0
        } else {
            now.saturating_add(u64::from(minutes) * 60_000)
        };
        true
    }

    pub(super) fn remaining_minutes(&self, now: u64) -> u32 {
        self.paused_until.saturating_sub(now).div_ceil(60_000) as u32
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.contact.as_ref().map(|c| c.until)
    }

    fn take_ready(&mut self, now: u64) -> Option<Transition> {
        let c = self.contact.as_ref()?;
        let allowed = match c.waiting {
            Wait::Dwell if now >= c.until => now - c.until <= 100,
            Wait::Ready => now <= c.until,
            _ if now >= c.until => false,
            _ => return None,
        };
        let contact = self.contact.take()?;
        allowed.then_some(contact.crossing)
    }
}

impl Session {
    pub(crate) fn set_edge_source(
        &mut self,
        dwell_ms: u32,
        rules: Vec<Rule>,
        apps: std::collections::BTreeMap<String, Mode>,
    ) {
        self.edges.apps = apps;
        self.edges
            .foreground_changed(self.node_id, &self.game_guard_signals);
        self.edges.fallback = Policy::from_dwell(dwell_ms);
        self.edges.rules = rules;
        self.edges.rebuild(self.topology.as_ref());
    }

    fn accepts_mode(&self, mode: Mode) -> Result<(), &'static str> {
        if mode == Mode::Shortcut
            && !self.hotkey_status.iter().any(|b| {
                b.action == ipc::HotkeyAction::ArmEdge as i32 && b.available && !b.chord.is_empty()
            })
        {
            return Err("EDGE_NEEDS_KEY");
        }
        Ok(())
    }

    pub(super) fn app_edge_edit(
        &self,
        request: ipc::AppEdge,
    ) -> Result<workspace::Edit, &'static str> {
        let app = config::edge::application_key(&request.app).ok_or("BAD_APP_NAME")?;
        let mode = if request.mode == "inherit" {
            None
        } else {
            let mode = Mode::parse(&request.mode).map_err(|_| "INVALID_EDGE_RULE")?;
            if mode == Mode::Free {
                return Err("INVALID_EDGE_RULE");
            }
            if self.edges.apps.len() >= config::edge::MAX_APPLICATIONS
                && !self.edges.apps.contains_key(&app)
            {
                return Err("APP_EDGE_LIMIT");
            }
            self.accepts_mode(mode)?;
            Some(mode)
        };
        Ok(workspace::Edit::AppEdge(app, mode))
    }

    pub(super) fn app_edge_saved(&mut self, app: String, mode: Option<Mode>) {
        if let Some(mode) = mode {
            self.edges.apps.insert(app, mode);
        } else {
            self.edges.apps.remove(&app);
        }
        self.edges
            .foreground_changed(self.node_id, &self.game_guard_signals);
    }

    pub(super) fn edge_edit(
        &self,
        request: &ipc::SetEdgeRule,
    ) -> Result<workspace::Edit, &'static str> {
        let base = self.layout_state.applied();
        if request.revision != base.revision
            || base
                .author
                .is_none_or(|a| a.as_bytes() != request.author.as_slice())
        {
            return Err("LAYOUT_CONFLICT");
        }
        let link = self
            .layout
            .links
            .iter()
            .find(|l| l.id == request.link_id)
            .ok_or("TRIAL_NO_LINK")?;
        let policy = Policy::try_from(request.policy.as_ref().ok_or("BAD_REQUEST")?)?;
        self.accepts_mode(policy.mode)?;
        let rule = authored(link, self.node_id, policy).ok_or("TRIAL_NO_LINK")?;
        for end in [&rule.a, &rule.b] {
            let node = NodeId::new(config::node_id_from_hex(&end.node_id).ok_or("UNKNOWN_PEER")?);
            if node != self.node_id && !self.trust.is_trusted(&node) {
                return Err("UNKNOWN_PEER");
            }
        }
        if self.edges.rules.len() >= config::edge::MAX_RULES
            && !self.edges.rules.iter().any(|r| r.same_pair(&rule))
        {
            return Err("EDGE_RULE_LIMIT");
        }
        Ok(workspace::Edit::Edge(Box::new(rule)))
    }

    pub(super) fn edge_saved(&mut self, rule: Rule) {
        rule.apply(&mut self.edges.rules, self.edges.fallback);
        self.edges.rebuild(self.topology.as_ref());
    }

    pub(super) async fn service_edge(&mut self) {
        if self.edges.contact.is_none() {
            return;
        }
        if !self.router.is_owner() || !self.router.can_be_source() || self.suppress_guarded_edge() {
            self.edges.cancel();
            return;
        }
        let Some(hit) = self.edges.take_ready(self.now_ms()) else {
            return;
        };
        if hit.source.node == self.node_id && self.router.focus() == focus_router::FocusState::Local
        {
            if let Some(position) = self.local_pointer.clone() {
                self.open_local_edge(&position, hit).await;
            }
        } else if self
            .remote_input_lease()
            .is_some_and(|(node, _)| node == hit.source.node)
            && self.link_generations.contains_key(&hit.target.node)
        {
            self.chain_to(hit.target.node, hit.target_position).await;
        }
    }
}

#[cfg(test)]
mod tests;
