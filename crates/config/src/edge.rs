//! Source-local crossing preferences. They are never published as part of the layout.

pub use crate::schema::EdgeMode as Mode;
use crate::{BridgeEndpointConfig as Endpoint, ConfigError, Edge};
use protocol::ipc;
use serde::{Deserialize, Serialize};

pub const MAX_RULES: usize = 128;
pub const MAX_APPLICATIONS: usize = 16;

/// The same input vocabulary as the local game guard. No patterns, paths
/// or window titles. Normalization is performed on focus changes, not motion.
pub fn application_key(value: &str) -> Option<String> {
    let key = crate::game_guard::sanitize_app(value)?.to_lowercase();
    (key.len() <= 128 && key != "." && key != "..").then_some(key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub mode: Mode,
    pub delay_ms: u32,
    pub pressure: u32,
    pub corners: bool,
    pub window_controls: bool,
    pub taskbar: Option<Edge>,
}

impl Policy {
    pub const DELAY: std::ops::RangeInclusive<u32> = 1..=5000;
    pub const PRESSURE: std::ops::RangeInclusive<u32> = 2..=64;

    /// An app can always prohibit automatic exit, never relax a screen rule
    /// or a protected region. Non-blocking modes only refine a Free edge.
    pub fn for_application(mut self, mode: Mode) -> Self {
        if mode == Mode::Blocked || self.mode == Mode::Free {
            self.mode = mode;
            self.delay_ms = if mode == Mode::Dwell { 250 } else { 0 };
            self.pressure = if mode == Mode::Resistance { 12 } else { 0 };
        }
        self
    }

    pub fn from_dwell(ms: u32) -> Self {
        if ms == 0 {
            Self::default()
        } else {
            Self {
                mode: Mode::Dwell,
                delay_ms: ms.min(*Self::DELAY.end()),
                ..Self::default()
            }
        }
    }

    pub fn valid(self) -> bool {
        (if self.mode == Mode::Dwell {
            Self::DELAY.contains(&self.delay_ms)
        } else {
            self.delay_ms == 0
        }) && (if self.mode == Mode::Resistance {
            Self::PRESSURE.contains(&self.pressure)
        } else {
            self.pressure == 0
        })
    }
}

impl From<Policy> for ipc::EdgePolicy {
    fn from(p: Policy) -> Self {
        Self {
            mode: p.mode.into(),
            delay_ms: p.delay_ms,
            pressure: p.pressure,
            corners: p.corners,
            window_controls: p.window_controls,
            taskbar: p.taskbar.map(String::from).unwrap_or_default(),
        }
    }
}

impl TryFrom<&ipc::EdgePolicy> for Policy {
    type Error = &'static str;
    fn try_from(value: &ipc::EdgePolicy) -> Result<Self, Self::Error> {
        let policy = Self {
            mode: Mode::parse(&value.mode).map_err(|_| "INVALID_EDGE_RULE")?,
            delay_ms: value.delay_ms,
            pressure: value.pressure,
            corners: value.corners,
            window_controls: value.window_controls,
            taskbar: if value.taskbar.is_empty() {
                None
            } else {
                Some(Edge::parse(&value.taskbar).map_err(|_| "INVALID_EDGE_RULE")?)
            },
        };
        policy.valid().then_some(policy).ok_or("INVALID_EDGE_RULE")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub a: Endpoint,
    pub b: Endpoint,
    pub policy: Policy,
}

impl Rule {
    pub fn same_pair(&self, other: &Self) -> bool {
        self.a == other.a && self.b == other.b || self.b == other.a && self.a == other.b
    }

    /// Resetting to the inherited setting drops the override.
    pub fn apply(self, rules: &mut Vec<Self>, default: Policy) {
        if let Some(index) = rules.iter().position(|old| old.same_pair(&self)) {
            if self.policy == default {
                rules.remove(index);
            } else {
                rules[index] = self;
            }
        } else if self.policy != default {
            rules.push(self);
        }
    }
}

pub(crate) fn validate(rules: &[Rule]) -> Result<(), ConfigError> {
    let bad = |index| {
        ConfigError::invalid(
            "input.edge_rules",
            index,
            "up to 128 distinct display pairs with a valid edge policy",
        )
    };
    if rules.len() > MAX_RULES {
        return Err(bad(rules.len()));
    }
    for (index, rule) in rules.iter().enumerate() {
        if !rule.policy.valid()
            || rule.a.node_id == rule.b.node_id
            || [&rule.a, &rule.b].iter().any(|e| {
                crate::node_id_from_hex(&e.node_id).is_none()
                    || e.node_id.bytes().any(|b| b.is_ascii_uppercase())
                    || e.display_id.is_empty()
                    || e.display_id.len() > 128
                    || e.display_id.chars().any(char::is_control)
            })
            || rules[..index].iter().any(|old| old.same_pair(rule))
        {
            return Err(bad(index));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_edges_are_bounded_canonical_and_cannot_weaken_a_screen_guard() {
        for bad in [
            "",
            "..",
            "c:\\app.exe",
            "/usr/bin/editor",
            "*.exe",
            "app\nname",
            &"а".repeat(65),
        ] {
            assert!(application_key(bad).is_none());
        }
        assert_eq!(
            application_key(" Редактор.EXE ").as_deref(),
            Some("редактор.exe")
        );
        let mut cfg = crate::Config::default();
        cfg.network.listen_address = "127.0.0.1".into();
        for n in 0..MAX_APPLICATIONS {
            cfg.input
                .app_edges
                .insert(format!("editor{n}"), Mode::Dwell);
        }
        assert!(cfg.validate().is_ok());
        cfg.input.app_edges.insert("game.exe".into(), Mode::Blocked);
        assert!(cfg.validate().is_err());
        cfg.input.app_edges.clear();
        cfg.input.app_edges.insert("Game.exe".into(), Mode::Blocked);
        assert!(cfg.validate().is_err());
        cfg.input.app_edges.clear();
        cfg.input.app_edges.insert("game.exe".into(), Mode::Free);
        assert!(cfg.validate().is_err());
        let protected = Policy {
            mode: Mode::Shortcut,
            window_controls: true,
            corners: true,
            ..Default::default()
        };
        for mode in [Mode::Smart, Mode::Dwell, Mode::Resistance, Mode::Free] {
            assert_eq!(protected.for_application(mode), protected);
        }
        assert_eq!(protected.for_application(Mode::Blocked).mode, Mode::Blocked);
        assert!(Policy::from_dwell(721)
            .for_application(Mode::Blocked)
            .valid());
        assert_eq!(
            Policy::from_dwell(721)
                .for_application(Mode::Smart)
                .delay_ms,
            721
        );
    }

    #[test]
    fn ambiguous_or_unsafe_overrides_do_not_survive_the_configuration_boundary() {
        let mut config = crate::Config::default();
        let rule = Rule {
            a: Endpoint {
                node_id: "ab".repeat(32),
                display_id: "A".into(),
                edge: Edge::Left,
            },
            b: Endpoint {
                node_id: "ba".repeat(32),
                display_id: "B".into(),
                edge: Edge::Right,
            },
            policy: Policy::from_dwell(350),
        };
        rule.clone()
            .apply(&mut config.input.edge_rules, Policy::default());
        let text = config.to_toml().unwrap();
        assert_eq!(crate::Config::from_str(&text).unwrap(), config);
        let mut reversed = Rule {
            a: rule.b,
            b: rule.a,
            policy: Policy {
                mode: Mode::Resistance,
                pressure: 12,
                ..Default::default()
            },
        };
        config.input.edge_rules.push(reversed.clone());
        assert!(config.validate().is_err());
        config.input.edge_rules.pop();
        reversed
            .clone()
            .apply(&mut config.input.edge_rules, Policy::default());
        assert_eq!(config.input.edge_rules, [reversed.clone()]);
        reversed.policy = Policy::default();
        reversed.apply(&mut config.input.edge_rules, Policy::default());
        assert!(config.input.edge_rules.is_empty());
        for (mode, ms, push) in [
            ("free", 1, 0),
            ("dwell", 0, 0),
            ("dwell", 5001, 0),
            ("unknown", 0, 0),
            ("resistance", 0, 65),
        ] {
            assert!(Policy::try_from(&ipc::EdgePolicy {
                mode: mode.into(),
                delay_ms: ms,
                pressure: push,
                ..Default::default()
            })
            .is_err());
        }
    }
}
