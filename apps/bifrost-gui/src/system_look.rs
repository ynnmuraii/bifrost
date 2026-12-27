//! Desktop preferences. The selected theme remains a local user decision;
//! system accessibility preferences can reduce, never force, animation.
use crate::gui_settings::{Look, Theme};
use eframe::egui;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Preferences {
    theme: Option<Theme>,
    reduce_motion: bool,
}

impl Preferences {
    fn apply(self, look: &mut Look) -> bool {
        if let Some(theme) = self.theme.filter(|_| look.follow_system_theme) {
            look.theme = theme;
        }
        self.reduce_motion
    }
}

pub(crate) struct Observer {
    #[cfg(target_os = "linux")]
    current: tokio::sync::watch::Receiver<Preferences>,
    #[cfg(windows)]
    focused: bool,
    #[cfg(windows)]
    reduced: bool,
}

impl Observer {
    pub(crate) fn new(ctx: &egui::Context) -> Self {
        #[cfg(target_os = "linux")]
        let current = {
            let (send, recv) = tokio::sync::watch::channel(Preferences::default());
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("bifrost-desktop-settings".into())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    runtime.block_on(async {
                        tokio::select! {
                            _=send.closed()=>{},
                            _=watch(&send,&ctx)=>{},
                        }
                    });
                });
            recv
        };
        #[cfg(not(target_os = "linux"))]
        let _ = ctx;
        Self {
            #[cfg(target_os = "linux")]
            current,
            #[cfg(windows)]
            focused: false,
            #[cfg(windows)]
            reduced: bifrost_desktop::reduced_motion(),
        }
    }

    pub(crate) fn apply(&mut self, ctx: &egui::Context, look: &mut Look) -> bool {
        #[cfg(target_os = "linux")]
        let native = *self.current.borrow();
        #[cfg(windows)]
        let native = {
            let focused = ctx.input(|i| i.focused);
            if focused && !self.focused {
                self.reduced = bifrost_desktop::reduced_motion();
            }
            self.focused = focused;
            Preferences {
                theme: None,
                reduce_motion: self.reduced,
            }
        };
        #[cfg(not(any(windows, target_os = "linux")))]
        let native = Preferences::default();
        let theme = native.theme.or_else(|| {
            ctx.system_theme().map(|t| match t {
                egui::Theme::Dark => Theme::Dark,
                egui::Theme::Light => Theme::Light,
            })
        });
        Preferences { theme, ..native }.apply(look)
    }
}

#[cfg(target_os = "linux")]
async fn watch(send: &tokio::sync::watch::Sender<Preferences>, ctx: &egui::Context) {
    use ashpd::desktop::settings::{
        ColorScheme, ReducedMotion, Settings, APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY,
        REDUCED_MOTION_KEY,
    };
    use futures_util::StreamExt as _;
    const GNOME: &str = "org.gnome.desktop.interface";
    const ANIMATIONS: &str = "enable-animations";
    let Ok(portal) = Settings::new().await else {
        return;
    };
    // Subscribe before reading the initial values; a simultaneous user change
    // must not be lost between the snapshot and the first signal.
    let Ok(mut changes) = portal.receive_setting_changed().await else {
        return;
    };
    loop {
        let (scheme, reduced, animations) = tokio::join!(
            portal.color_scheme(),
            portal.reduced_motion(),
            portal.read::<bool>(GNOME, ANIMATIONS)
        );
        let state = Preferences {
            theme: match scheme {
                Ok(ColorScheme::PreferDark) => Some(Theme::Dark),
                Ok(ColorScheme::PreferLight) => Some(Theme::Light),
                _ => None,
            },
            reduce_motion: matches!(reduced, Ok(ReducedMotion::ReducedMotion))
                || matches!(animations, Ok(false)),
        };
        if send.send_replace(state) != state {
            ctx.request_repaint();
        }
        loop {
            let Some(change) = changes.next().await else {
                return;
            };
            if matches!(
                (change.namespace(), change.key()),
                (APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY | REDUCED_MOTION_KEY) | (GNOME, ANIMATIONS)
            ) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_follows_changes_until_a_person_chooses_a_theme() {
        let mut look = Look {
            follow_system_theme: true,
            theme: Theme::Dark,
            ..Default::default()
        };
        for theme in [Theme::Light, Theme::Dark, Theme::Light] {
            let settings = Preferences {
                theme: Some(theme),
                reduce_motion: true,
            };
            assert!(settings.apply(&mut look));
            assert_eq!(look.theme, theme);
            assert!(
                !look.reduce_motion,
                "the OS preference must not overwrite the user setting"
            );
        }
        look.follow_system_theme = false;
        Preferences {
            theme: Some(Theme::Dark),
            reduce_motion: false,
        }
        .apply(&mut look);
        assert_eq!(look.theme, Theme::Light);
    }
}
