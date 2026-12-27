//! There is no generic Wayland layout setter. Use the running KWin service
//! only, never Xwayland, injected chords, an extension or a settings write.
use ashpd::zbus::{self, fdo::DBusProxy, names::OwnedUniqueName};
use input_model::language::{KeyboardState, Language};
use std::path::PathBuf;

const PATH: &str = "/Layouts";
const IFACE: &str = "org.kde.KeyboardLayouts";

pub struct Keyboard {
    conn: zbus::Connection,
    owner: OwnedUniqueName,
}

impl Keyboard {
    pub async fn open() -> Option<Self> {
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok()?;
        if !address.starts_with("unix:") || address.contains(';') {
            return None;
        }
        let conn = zbus::connection::Builder::address(address.as_str())
            .ok()?
            .build()
            .await
            .ok()?;
        let bus = DBusProxy::new(&conn).await.ok()?;
        let owner = bus
            .get_name_owner("org.kde.keyboard".try_into().ok()?)
            .await
            .ok()?;
        if owner
            != bus
                .get_name_owner("org.kde.KWin".try_into().ok()?)
                .await
                .ok()?
        {
            return None;
        }
        Some(Self { conn, owner })
    }

    async fn groups(&self) -> Option<Vec<(String, String, String)>> {
        let list = self
            .conn
            .call_method(
                Some(self.owner.as_str()),
                PATH,
                Some(IFACE),
                "getLayoutsList",
                &(),
            )
            .await
            .ok()?;
        list.body().deserialize().ok()
    }

    async fn index(&self) -> Option<usize> {
        let reply = self
            .conn
            .call_method(
                Some(self.owner.as_str()),
                PATH,
                Some(IFACE),
                "getLayout",
                &(),
            )
            .await
            .ok()?;
        Some(reply.body().deserialize::<u32>().ok()? as usize)
    }

    pub async fn state(&self) -> Option<KeyboardState> {
        let groups = self.groups().await?;
        let current = groups.get(self.index().await?)?;
        Some(KeyboardState {
            language: language(&current.0)?,
            locks: None,
        })
    }

    pub async fn align(
        &self,
        wanted: KeyboardState,
        live: impl Fn() -> bool,
    ) -> Option<KeyboardState> {
        let before = self.state().await?;
        if before.language == wanted.language
            || !tokio::task::spawn_blocking(global_mode).await.ok()?
        {
            return Some(before);
        }
        let groups = self.groups().await?;
        let mut candidates = groups
            .iter()
            .enumerate()
            .filter(|(_, group)| language(&group.0) == Some(wanted.language));
        let Some((index, _)) = candidates.next() else {
            return Some(before);
        };
        if candidates.next().is_some() {
            return Some(before);
        }
        if self.state().await? != before || self.groups().await? != groups || !live() {
            return None;
        }
        let reply = self
            .conn
            .call_method(
                Some(self.owner.as_str()),
                PATH,
                Some(IFACE),
                "setLayout",
                &(index as u32,),
            )
            .await
            .ok()?;
        let _accepted = reply.body().deserialize::<bool>().ok()?;
        // A successful submission is not proof of the compositor's current group.
        self.state().await
    }
}

fn language(layout: &str) -> Option<Language> {
    match layout {
        "us" | "gb" => Some(Language::English),
        "ru" => Some(Language::Russian),
        _ => None,
    }
}

fn global_mode() -> bool {
    let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    else {
        return false;
    };
    std::fs::read_to_string(dir.join("kxkbrc")).is_ok_and(|s| is_global(&s))
}

// KWin doesn't expose an atomic focused-window guard on this interface. Never
// use setLayout in per-window, application, desktop or unknown policy mode.
fn is_global(config: &str) -> bool {
    let mut in_layout = false;
    let mut mode = None;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_layout = line == "[Layout]";
        } else if in_layout && line.starts_with("SwitchMode") {
            if mode.is_some() {
                return false;
            }
            mode = line.strip_prefix("SwitchMode=");
            if mode.is_none() {
                return false;
            }
        }
    }
    mode == Some("Global")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_changes_require_positive_global_policy() {
        assert!(is_global(
            "[Layout]\nUse=true\nSwitchMode=Global\n[Other]\nSwitchMode=Window"
        ));
        for config in [
            "",
            "[Other]\nSwitchMode=Global",
            "[Layout]\nSwitchMode=WinClass",
            "[Layout]\nSwitchMode=Global\nSwitchMode=Desktop",
            "[Layout]\nSwitchMode=Window",
        ] {
            assert!(!is_global(config));
        }
    }

    #[tokio::test]
    async fn language_changes_are_confirmed_on_a_private_kwin_with_an_english_and_russian_group() {
        if std::env::var("BIFROST_TEST_KWIN_LANGUAGE").as_deref() != Ok("1") {
            return;
        }
        let keyboard = Keyboard::open().await.unwrap();
        let en = KeyboardState {
            language: Language::English,
            locks: None,
        };
        let ru = KeyboardState {
            language: Language::Russian,
            locks: None,
        };
        assert_eq!(keyboard.state().await, Some(en));
        assert_eq!(keyboard.align(ru, || false).await, None);
        assert_eq!(keyboard.state().await, Some(en));
        assert_eq!(keyboard.align(ru, || true).await, Some(ru));
        assert_eq!(keyboard.align(en, || true).await, Some(en));
    }
}
