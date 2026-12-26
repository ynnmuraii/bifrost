//! Local presentation edits and the small, authenticated snapshot a peer may see.
//! No remote field here can update a pin, address, ownership or permission.

use geometry::NodeId;
use protocol::{ipc, wire};

use super::Session;
use crate::gui::Replies;

pub(super) struct Rename {
    out: Replies,
    request_id: u64,
    save: tokio::task::JoinHandle<Result<String, config::ConfigError>>,
}

/// Awaiting a JoinHandle by reference is cancellation-safe in the main select loop.
pub(super) async fn saved(pending: &mut Option<Rename>) -> Option<String> {
    match pending {
        None => std::future::pending().await,
        Some(rename) => (&mut rename.save).await.ok()?.ok(),
    }
}

impl Session {
    pub(super) async fn begin_rename(&mut self, request_id: u64, out: Replies, name: String) {
        let error = if request_id == 0 {
            "BAD_REQUEST"
        } else if !protocol::valid_display_name(&name) {
            "INVALID_DISPLAY_NAME"
        } else if self.pending_rename.is_some() {
            "RENAME_BUSY"
        } else {
            let path = self.paths.config_file();
            // FileLock can take several seconds. Never block lease renewal on a UI operation.
            let save = tokio::task::spawn_blocking(move || {
                config::lock::update_locked(&path, |config| {
                    config.node.display_name.clone_from(&name);
                    name
                })
            });
            self.pending_rename = Some(Rename {
                out,
                request_id,
                save,
            });
            return;
        };
        let _ = out
            .send((
                request_id,
                ipc::gui_frame::Msg::OpResult(ipc::OpResult {
                    ok: false,
                    error_code: error.into(),
                }),
            ))
            .await;
    }

    pub(super) async fn finish_rename(&mut self, saved: Option<String>) {
        let pending = self
            .pending_rename
            .take()
            .expect("only a pending rename can finish");
        let result = if let Some(name) = saved {
            self.display_name = name;
            self.local_hello.display_name.clone_from(&self.display_name);
            self.publish_local_hello().await;
            self.refresh_discovery_name();
            self.publish_workspace_info().await;
            ipc::OpResult {
                ok: true,
                error_code: String::new(),
            }
        } else {
            ipc::OpResult {
                ok: false,
                error_code: "RENAME_WRITE".into(),
            }
        };
        let _ = pending
            .out
            .send((pending.request_id, ipc::gui_frame::Msg::OpResult(result)))
            .await;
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
            clipboard_enabled: self
                .capabilities
                .text_clipboard
                .then_some(self.clipboard_settings.enabled),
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
    use super::{saved, Replies};
    use protocol::ipc::gui_frame::Msg;

    #[tokio::test]
    async fn concurrent_rename_never_overwrites_a_pending_edit_or_stalls_status() {
        let mut fixture = super::super::test_support::build("rename-pending").await;
        let session = &mut fixture.session;
        let path = session.paths.config_file();
        let original = session.display_name.clone();
        let lock = config::FileLock::acquire(&path).unwrap();
        let (out, mut replies) = Replies::channel(4);
        session.begin_rename(1, out.clone(), "Стол".into()).await;
        session.begin_rename(2, out, "Second".into()).await;
        assert!(
            matches!(replies.recv().await, Some((2, Msg::OpResult(result))) if !result.ok && result.error_code == "RENAME_BUSY")
        );
        assert!(session
            .gui_topology_doc()
            .await
            .members
            .iter()
            .any(|m| m.display_name == original));
        drop(lock);
        let name = saved(&mut session.pending_rename).await;
        session.finish_rename(name).await;
        assert!(matches!(replies.recv().await, Some((1, Msg::OpResult(result))) if result.ok));
        assert_eq!(
            config::Config::load(path).unwrap().node.display_name,
            "Стол"
        );
        assert_eq!(session.local_hello.display_name, "Стол");
        fixture.close().await;
    }
}
