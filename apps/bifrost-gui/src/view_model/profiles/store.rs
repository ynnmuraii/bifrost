//! A local allowlist, not a serialized configuration or IPC status. No policy,
//! pairing, key bindings, launch settings or microphone settings are copied.
use crate::gui_settings::{self, FieldMode, LinkStyle, Look, Theme};
use config::{edge::Policy, LinkConfig, MapConfig, PointerProfile};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Read, path::Path, time::Duration};
use ui_text::Key;

pub(super) const MAX: usize = 12;
const MAX_BYTES: u64 = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Book {
    version: u8,
    pub entries: Vec<Entry>,
}

impl Default for Book {
    fn default() -> Self {
        Self {
            version: 1,
            entries: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    pub name: String,
    pub data: Snapshot,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    pub screens: Vec<Screen>,
    pub map: MapConfig,
    pub links: Vec<LinkConfig>,
    pub rules: BTreeMap<String, Policy>,
    pub pointers: BTreeMap<String, PointerProfile>,
    pub preferred: String,
    pub volume: BTreeMap<String, u32>,
    pub appearance: Appearance,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Screen {
    pub node: String,
    pub id: String,
    pub logical: [f64; 4],
    pub primary: bool,
    pub rotation: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Appearance {
    pub theme: Theme,
    pub follow_system_theme: bool,
    pub reduce_motion: bool,
    field: FieldMode,
    speed: f32,
    clouds: bool,
    link_style: LinkStyle,
    zoom_percent: u16,
    pan_x: i16,
    pan_y: i16,
}

impl From<&Look> for Appearance {
    fn from(l: &Look) -> Self {
        Self {
            theme: l.theme,
            follow_system_theme: l.follow_system_theme,
            reduce_motion: l.reduce_motion,
            field: l.field,
            speed: l.speed,
            clouds: l.clouds,
            link_style: l.link_style,
            zoom_percent: l.zoom_percent,
            pan_x: l.pan_x,
            pan_y: l.pan_y,
        }
    }
}

impl Appearance {
    pub(super) fn restore(&self, l: &mut Look) {
        if !self.follow_system_theme {
            l.theme = self.theme;
        }
        l.follow_system_theme = self.follow_system_theme;
        l.reduce_motion = self.reduce_motion;
        l.field = self.field;
        l.speed = self.speed;
        l.clouds = self.clouds;
        l.link_style = self.link_style;
        l.zoom_percent = self.zoom_percent;
        l.pan_x = self.pan_x;
        l.pan_y = self.pan_y;
    }
}

impl Snapshot {
    /// Membership reports can reorder displays without moving any of them.
    /// A cosmetic restore must not publish a revision just to reorder rows.
    pub(super) fn same_map(&self, map: &MapConfig) -> bool {
        self.map.displays.len() == map.displays.len()
            && self.map.displays.iter().all(|d| map.displays.contains(d))
            && self.map.bridges.len() == map.bridges.len()
            && self.map.bridges.iter().all(|r| map.bridges.contains(r))
    }

    pub(super) fn valid(&self) -> bool {
        let a = &self.appearance;
        let node = |key: &str| self.screens.iter().any(|s| s.node == key);
        let display =
            |key: &str, id: &str| self.screens.iter().any(|s| s.node == key && s.id == id);
        let endpoint = |e: &config::EndpointConfig| {
            e.node.strip_prefix("peer:").is_some_and(|id| {
                if e.is_auto() {
                    node(id)
                } else {
                    display(id, &e.display)
                }
            })
        };
        !self.screens.is_empty()
            && self.screens.iter().all(|s| {
                config::node_id_from_hex(&s.node).is_some()
                    && !s.id.is_empty()
                    && s.logical.iter().all(|n| n.is_finite())
                    && s.logical[2] > 0.
                    && s.logical[3] > 0.
            })
            && self
                .screens
                .windows(2)
                .all(|p| (&p[0].node, &p[0].id) < (&p[1].node, &p[1].id))
            && (self.preferred.is_empty() || node(&self.preferred))
            && self.map.displays.len() == self.screens.len()
            && self
                .map
                .displays
                .iter()
                .all(|r| display(&r.node_id, &r.display_id))
            && self.map.bridges.iter().all(|r| {
                [&r.a, &r.b]
                    .iter()
                    .all(|e| display(&e.node_id, &e.display_id))
            })
            && self
                .links
                .iter()
                .all(|l| endpoint(&l.from) && endpoint(&l.to))
            && self.rules.len() == self.links.len()
            && self
                .rules
                .iter()
                .all(|(id, p)| p.valid() && self.links.iter().any(|l| l.id == *id))
            && self.pointers.iter().all(|(id, p)| node(id) && p.valid())
            && self.volume.iter().all(|(id, v)| node(id) && *v <= 100)
            && (gui_settings::SPEED_MIN..=gui_settings::SPEED_MAX).contains(&a.speed)
            && (gui_settings::ZOOM_MIN..=gui_settings::ZOOM_MAX).contains(&a.zoom_percent)
            && [a.pan_x, a.pan_y]
                .iter()
                .all(|p| (-gui_settings::PAN_MAX..=gui_settings::PAN_MAX).contains(p))
            && config::TopologyConfig {
                map: self.map.clone(),
                links: self.links.clone(),
                ..Default::default()
            }
            .validate()
            .is_ok()
    }
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= 32
        && !name.chars().any(char::is_control)
}

impl Book {
    pub fn load(path: &Path) -> Result<Self, Key> {
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            _ => return Err(Key::ProfilesUnreadable),
        };
        let mut raw = String::new();
        if file
            .take(MAX_BYTES + 1)
            .read_to_string(&mut raw)
            .map_err(|_| Key::ProfilesUnreadable)? as u64
            > MAX_BYTES
        {
            return Err(Key::ProfilesUnreadable);
        }
        let book: Self = toml::from_str(&raw).map_err(|_| Key::ProfilesUnreadable)?;
        if book.version != 1
            || book.entries.len() > MAX
            || book.entries.iter().enumerate().any(|(i, e)| {
                !valid_name(&e.name)
                    || !e.data.valid()
                    || book.entries[..i].iter().any(|old| old.name == e.name)
            })
        {
            return Err(Key::ProfilesUnreadable);
        }
        Ok(book)
    }

    /// A concurrent editor or an unfamiliar version must not be overwritten.
    pub fn change(&mut self, path: &Path, change: impl FnOnce(&mut Vec<Entry>)) -> Result<(), Key> {
        let _lock = config::FileLock::acquire_within(path, Duration::ZERO)
            .map_err(|_| Key::ProfileWriteFailed)?;
        let mut next = Self::load(path)?;
        if next != *self {
            return Err(Key::ProfileBookChanged);
        }
        change(&mut next.entries);
        let contents = toml::to_string(&next).map_err(|_| Key::ProfileWriteFailed)?;
        if contents.len() as u64 > MAX_BYTES {
            return Err(Key::ProfilesFull);
        }
        config::save_atomic_with(
            path,
            &contents,
            config::SaveOptions {
                mode: Some(0o600),
                ..Default::default()
            },
        )
        .map_err(|_| Key::ProfileWriteFailed)?;
        *self = next;
        Ok(())
    }
}
