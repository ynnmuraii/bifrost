//! Local presentation edits and the small, authenticated snapshot a peer may see.
//! No remote field here can update a pin, address, ownership or permission.

use geometry::NodeId;
use protocol::{ipc, wire};

use super::Session;
use crate::gui::Replies;

pub(super) enum Edit {
    Rename(String),
    Pointer(NodeId, config::PointerProfile),
    Shortcuts(NodeId, config::shortcuts::Rules),
    Edge(Box<config::edge::Rule>),
    AppEdge(String, Option<config::edge::Mode>),
    Activity(bool),
    Files(bool),
    Keyboard(config::KeyboardMode, bool),
}

impl Edit {
    fn persist(&self, config: &mut config::Config) {
        match self {
            Self::Rename(name) => config.node.display_name.clone_from(name),
            Self::Activity(enabled) => config.input.follow_activity = *enabled,
            Self::Files(enabled) => config.files.enabled = *enabled,
            Self::AppEdge(app, mode) => {
                if let Some(mode) = mode {
                    config.input.app_edges.insert(app.clone(), *mode);
                } else {
                    config.input.app_edges.remove(app);
                }
            }
            Self::Keyboard(mode, locks) => {
                config.input.keyboard_mode = *mode;
                config.input.share_locks = *locks;
            }
            Self::Edge(rule) => rule.as_ref().clone().apply(
                &mut config.input.edge_rules,
                config::edge::Policy::from_dwell(config.input.edge_dwell_ms),
            ),
            Self::Shortcuts(node, rules) => {
                let key = crate::command::node_id_hex(node);
                if *rules == config::shortcuts::Rules::default() {
                    config.input.editing_shortcuts.remove(&key);
                } else {
                    config.input.editing_shortcuts.insert(key, *rules);
                }
            }
            Self::Pointer(node, profile) => {
                let key = crate::command::node_id_hex(node);
                if *profile == config::PointerProfile::default() {
                    config.input.pointer_profiles.remove(&key);
                } else {
                    config.input.pointer_profiles.insert(key, *profile);
                }
            }
        }
    }
}

pub(super) struct Pending {
    out: Replies,
    request_id: u64,
    error: &'static str,
    save: tokio::task::JoinHandle<Result<Edit, config::ConfigError>>,
}

/// Joining by reference is cancellation-safe in the select loop.
pub(super) async fn saved(pending: &mut Option<Pending>) -> Option<Edit> {
    match pending {
        None => std::future::pending().await,
        Some(pending) => (&mut pending.save).await.ok()?.ok(),
    }
}

impl Session {
    pub(super) fn save_preference(&mut self, request_id: u64, out: Replies, edit: Edit) {
        let error = if request_id == 0 {
            "BAD_REQUEST"
        } else if matches!(&edit,Edit::Rename(name) if !protocol::valid_display_name(name)) {
            "INVALID_DISPLAY_NAME"
        } else if self.pending_preference.is_some() {
            "SETTINGS_BUSY"
        } else {
            let path = self.paths.config_file();
            let error = match &edit {
                Edit::Rename(_) => "RENAME_WRITE",
                Edit::Pointer(..)
                | Edit::Shortcuts(..)
                | Edit::Edge(_)
                | Edit::AppEdge(..)
                | Edit::Activity(_)
                | Edit::Keyboard(..)
                | Edit::Files(_) => "CONFIG_SAVE_FAILED",
            };
            // FileLock can take several seconds. Keep servicing the link during the save.
            let save = tokio::task::spawn_blocking(move || {
                config::lock::update_locked(&path, |config| edit.persist(config))?;
                Ok(edit)
            });
            self.pending_preference = Some(Pending {
                out,
                request_id,
                error,
                save,
            });
            return;
        };
        let _ = out.try_send((
            request_id,
            ipc::gui_frame::Msg::OpResult(ipc::OpResult {
                ok: false,
                error_code: error.into(),
            }),
        ));
    }

    pub(super) async fn finish_preference(&mut self, saved: Option<Edit>) {
        let pending = self
            .pending_preference
            .take()
            .expect("only pending writes complete");
        let ok = saved.is_some();
        match saved {
            Some(Edit::Rename(name)) => {
                self.display_name = name;
                self.local_hello.display_name.clone_from(&self.display_name);
                self.publish_local_hello().await;
                self.refresh_discovery_name();
                self.publish_workspace_info().await;
            }
            Some(Edit::Pointer(peer, profile)) => self.pointer.applied(peer, profile),
            Some(Edit::Shortcuts(peer, rules)) => self.shortcuts.applied(peer, rules),
            Some(Edit::Edge(rule)) => self.edge_saved(*rule),
            Some(Edit::AppEdge(app, mode)) => self.app_edge_saved(app, mode),
            Some(Edit::Files(enabled)) => {
                if enabled {
                    self.files.enabled = true;
                } else {
                    self.files.disable();
                }
                self.publish_local_hello().await;
            }
            Some(Edit::Keyboard(mode, locks)) => {
                self.set_keyboard_source(mode, locks);
                self.publish_local_hello().await;
            }
            Some(Edit::Activity(enabled)) => {
                self.activity.enabled = enabled;
                self.sync_activity().await;
            }
            None => {}
        }
        let result = ipc::OpResult {
            ok,
            error_code: if ok {
                String::new()
            } else {
                pending.error.into()
            },
        };
        let _ = pending
            .out
            .try_send((pending.request_id, ipc::gui_frame::Msg::OpResult(result)));
    }

    pub(super) async fn send_workspace_info(&self, peer: NodeId) {
        let Some(link) = self
            .manager
            .handle(&peer)
            .await
            .filter(|link| link.supports_workspace_info())
        else {
            return;
        };
        let info = wire::WorkspaceInfo {
            display_name: protocol::sanitize_system_name(&self.display_name),
            clipboard_enabled: (self.capabilities.text_clipboard
                && self.clipboard_pause.is_none()
                && self
                    .clipboard
                    .as_ref()
                    .is_none_or(|clipboard| clipboard.listening()))
            .then_some(self.clipboard.is_some()),
        };
        // A disappearing link is not a failed local save; the next link gets a fresh snapshot.
        let _ = link.send_workspace_info(info);
    }

    pub(super) async fn publish_workspace_info(&self) {
        for &peer in self.link_generations.keys() {
            self.send_workspace_info(peer).await;
        }
    }

    pub(super) fn peer_label<'a>(&'a self, peer: &NodeId, paired_name: &'a str) -> &'a str {
        self.peer_workspace
            .get(peer)
            .map_or(paired_name, |info| info.display_name.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::{saved, Edit, Replies};
    use protocol::ipc::gui_frame::Msg;

    #[tokio::test]
    async fn concurrent_rename_never_overwrites_a_pending_edit_or_stalls_status() {
        let mut fixture = super::super::test_support::build("rename-pending").await;
        let session = &mut fixture.session;
        let path = session.paths.config_file();
        let original = session.display_name.clone();
        let lock = config::FileLock::acquire(&path).unwrap();
        let (out, mut replies) = Replies::channel(4);
        session.save_preference(1, out.clone(), Edit::Rename("Стол".into()));
        session.save_preference(2, out, Edit::Rename("Second".into()));
        assert!(
            matches!(replies.recv().await, Some((2, Msg::OpResult(result))) if !result.ok && result.error_code == "SETTINGS_BUSY")
        );
        assert!(session
            .gui_topology_doc()
            .await
            .members
            .iter()
            .any(|m| m.display_name == original));
        drop(lock);
        let edit = saved(&mut session.pending_preference).await;
        session.finish_preference(edit).await;
        assert!(matches!(replies.recv().await, Some((1, Msg::OpResult(result))) if result.ok));
        assert_eq!(
            config::Config::load(path).unwrap().node.display_name,
            "Стол"
        );
        assert_eq!(session.local_hello.display_name, "Стол");
        fixture.close().await;
    }
}
