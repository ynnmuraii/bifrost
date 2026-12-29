//! `GuiFrame` inside the session loop: the same operations the control verbs use, plus the
//! pushed events `docs/03-architecture.md` («GUI ↔ core») promises.
//!
//! This is a child module of [`crate::session`] on purpose: the GUI's requests *are* session
//! operations (`claim`, `abandon`, `reset-portals`, a layout edit), and putting them
//! anywhere else would either duplicate the FSM half of those operations or force every
//! field they touch to become `pub(crate)`. The transport half — the endpoint, the link, the
//! event fan-out — lives in [`crate::gui`], which knows nothing about the FSM.
//!
//! # Pushes
//!
//! Once per turn, [`Session::publish_gui_state`] sends changed `Status` and `TopologyDoc`.
//! While a layout write is pending, both report the view from the last finished write;
//! other session activity remains responsive. After a failed write the current document is
//! visible with its error, but this does not imply a durable acknowledgement.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use focus_router as fr;
use geometry::NodeId;
use protocol::ipc::{self as ipc, gui_frame::Msg};
use tokio::sync::{mpsc, oneshot};

use super::{ctl, pairing, Handled, LayoutSource, Session, LAYOUT_VERDICT_TIMEOUT};
use crate::gui::Replies;

#[derive(Clone, Copy)]
pub(super) enum ClipboardPause {
    Until(u64),
    Retry,
}

#[derive(Clone, Copy)]
enum Sharing {
    Save(bool),
    Pause(u32),
    Resume,
}

impl Session {
    /// Applies a retained item locally without offering it to another computer.
    async fn copy_clipboard_history(
        &mut self,
        payload: std::sync::Arc<Vec<u8>>,
        sha256: [u8; 32],
    ) -> Result<u64, &'static str> {
        if !self.capabilities.text_clipboard
            || self.agent.state() != crate::command::AgentState::Ready
        {
            return Err("CLIPBOARD_DISABLED");
        }
        let actions = match self.clipboard.as_mut() {
            Some(clipboard) => clipboard.history_to_agent(payload, sha256),
            None => {
                let standby = self
                    .clipboard_standby
                    .as_mut()
                    .ok_or("CLIPBOARD_DISABLED")?;
                crate::clipboard::history_to_agent(&mut standby.source, payload, sha256)
            }
        };
        for action in actions {
            match action {
                crate::clipboard::Out::AgentPayload {
                    version,
                    payload,
                    sha256,
                    kind,
                    reservation,
                } => {
                    let sequence = self.clipboard_payload_sequence(version);
                    if let Err(error) =
                        self.agent
                            .send_clipboard(sequence, payload, sha256, kind, reservation)
                    {
                        tracing::warn!(%error, "cannot queue clipboard history for the agent");
                        self.on_agent_lost().await;
                        return Err("AGENT_UNAVAILABLE");
                    }
                    return Ok(sequence);
                }
                crate::clipboard::Out::Cancel {
                    peer,
                    offer_id,
                    reason,
                } => {
                    if let Some(clipboard) = self.clipboard.as_ref() {
                        clipboard.cancel(peer, offer_id, reason).await;
                    }
                }
                _ => unreachable!(
                    "a history copy only cancels incoming transfers and sets the agent"
                ),
            }
        }
        Err("CLIPBOARD_APPLY_FAILED")
    }
    async fn set_clipboard_policy(&mut self, text: &str, settle_ms: u32) -> ipc::OpResult {
        let policy = match config::ClipboardRoutingPolicy::parse(text) {
            Ok(policy) => policy,
            Err(_) => return bad_request(),
        };
        let settle_ms = settle_ms.clamp(200, 3000);
        let path = self.paths.config_file();
        let saved = tokio::task::spawn_blocking(move || {
            config::lock::update_locked(&path, |config| {
                config.clipboard.policy = policy;
                config.clipboard.settle_ms = settle_ms;
            })
        })
        .await;
        if !matches!(saved, Ok(Ok(()))) {
            return ipc::OpResult {
                ok: false,
                error_code: "CONFIG_SAVE_FAILED".into(),
            };
        }
        self.clipboard_settings.routing_policy = policy;
        self.clipboard_settings.settle_ms = settle_ms;
        if let Some(endpoint) = self.clipboard.as_mut() {
            endpoint.set_routing_policy(policy, settle_ms);
        }
        if policy == config::ClipboardRoutingPolicy::Broadcast
            && self
                .clipboard_follow
                .routing
                .carried()
                .is_some_and(|item| item.origin == self.node_id)
        {
            self.clipboard_cleared().await;
        }
        ok()
    }

    /// Persists `[clipboard].images` and applies it to the running clipboard runtime.
    ///
    /// The flag is policy, not capability: a computer without a PNG backend may keep it on so
    /// that accepting images becomes possible once support arrives. Live retirement of
    /// in-flight PNG work belongs to the runtime (`Clipboard::set_images`).
    async fn set_clipboard_images(&mut self, enabled: bool) -> ipc::OpResult {
        let path = self.paths.config_file();
        let saved = tokio::task::spawn_blocking(move || {
            config::lock::update_locked(&path, |config| config.clipboard.images = enabled)
        })
        .await;
        if !matches!(saved, Ok(Ok(()))) {
            return ipc::OpResult {
                ok: false,
                error_code: "CONFIG_SAVE_FAILED".into(),
            };
        }
        self.clipboard_settings.policy.images = enabled;
        if let Some(endpoint) = self.clipboard.as_mut() {
            let out = Box::pin(endpoint.set_images(enabled)).await;
            Box::pin(self.apply_clipboard(out)).await;
        } else if !enabled {
            if let Err(error) = self.retire_clipboard_images().await {
                tracing::warn!(%error, "cannot revoke image clipboard apply");
                self.on_agent_lost().await;
                return ipc::OpResult {
                    ok: false,
                    error_code: "AGENT_UNAVAILABLE".to_owned(),
                };
            }
        }
        ok()
    }

    fn portal_clipboard_text(&self) -> Option<bool> {
        (self.portal_policy_generation.is_some() && self.capabilities.text_clipboard)
            .then_some(self.clipboard_settings.allow_unclassified_portal_text)
    }

    async fn set_portal_clipboard_text(&mut self, allow: bool) -> ipc::OpResult {
        let Some(current) = self.portal_clipboard_text() else {
            return bad_request();
        };
        if allow && self.clipboard.is_none() {
            return ipc::OpResult {
                ok: false,
                error_code: "CLIPBOARD_DISABLED".into(),
            };
        }
        if current == allow {
            return ok();
        }
        let path = self.paths.config_file();
        let saved = tokio::task::spawn_blocking(move || {
            config::lock::update_locked(&path, |config| {
                config.clipboard.allow_unclassified_portal_text = allow;
            })
        })
        .await;
        if !matches!(saved, Ok(Ok(()))) {
            return ipc::OpResult {
                ok: false,
                error_code: "CONFIG_SAVE_FAILED".into(),
            };
        }
        self.clipboard_settings.allow_unclassified_portal_text = allow;
        if !allow {
            if let Some(endpoint) = self.clipboard.as_mut() {
                endpoint.retire_local_copy().await;
            }
            if self
                .clipboard_follow
                .routing
                .carried()
                .is_some_and(|item| item.origin == self.node_id)
            {
                self.clipboard_cleared().await;
            }
        }
        self.update_portal_policy().await
    }

    async fn update_portal_policy(&mut self) -> ipc::OpResult {
        if let Err(error) = self.sync_portal_policy().await {
            tracing::warn!(%error, "cannot update portal clipboard permission");
            self.on_agent_lost().await;
            return ipc::OpResult {
                ok: false,
                error_code: "AGENT_UNAVAILABLE".into(),
            };
        }
        ok()
    }

    /// Publishes a frame to every connected GUI.
    pub(crate) fn publish(&self, message: Msg) {
        crate::gui::Server::publish(&self.gui_events, message);
    }

    /// This node's own `aa:bb:…` fingerprint, for the pairing prompt's "Подробнее".
    fn local_fingerprint(&self) -> String {
        identity::fingerprint_grouped(&self.node_id)
    }

    /// The status of this node, as `GetStatus` answers it and `Status` pushes it.
    ///
    /// Every field is read from what the loop already knows: nothing here measures anything
    /// on its own. `rtt_p95_us`/`rtt_jitter_us` come from the transport's per-link
    /// `Ping`/`Pong` measurement ([`status_rtt`] picks which link's numbers the single pair
    /// reports), and stay at zero — the GUI's «unknown» — until a link has answered enough
    /// pings.
    pub(crate) async fn gui_status(&mut self) -> ipc::Status {
        // Finish awaits before constructing the large protobuf reply.
        let pending_unpairs = self
            .manager
            .pending_unpairs()
            .await
            .into_iter()
            .map(|notice| ipc::PendingUnpairNotice {
                node_id: crate::command::node_id_hex(&notice.peer),
                created_unix_secs: notice.created_unix_secs,
            })
            .collect();
        let focus = self.router.focus();
        let lease_peer = self.lease_peer();
        let owner = self.router.owner().copied();
        let active_peer = lease_peer
            .and_then(|peer| {
                self.trust
                    .get(&peer)
                    .map(|record| self.peer_label(&peer, &record.display_name).to_owned())
            })
            .unwrap_or_default();
        let online = self.manager.members().await;
        // Latency is per connection, and `Status` carries one pair of fields, so
        // `status_rtt` picks the link that matters; a member's own latency has no field in
        // `MemberStatus` to travel in.
        let rtt = self.link_rtt(&online).await;
        let members = self
            .trust
            .peers
            .iter()
            .filter(|record| record.is_active())
            .map(|record| {
                let connected = online.contains(&record.node_id);
                ipc::MemberStatus {
                    node_id: crate::command::node_id_hex(&record.node_id),
                    display_name: self
                        .peer_label(&record.node_id, &record.display_name)
                        .to_owned(),
                    online: connected,
                    platform_support: if connected {
                        self.peer_platform_support(&record.node_id)
                    } else {
                        None
                    },
                    clipboard_enabled: self
                        .peer_workspace
                        .get(&record.node_id)
                        .filter(|_| connected)
                        .and_then(|info| info.clipboard_enabled),
                    pointer_profile: Some(self.pointer.saved(record.node_id).into()),
                    editing_shortcuts: self.shortcuts.saved(record.node_id),
                    editing_conflict: self.shortcuts.conflict(record.node_id),
                    link_review: connected && self.can_offer_link(record.node_id),
                    pointer_trial_s: self.pointer.remaining(record.node_id, self.now_ms()),
                    files_enabled: connected && self.files.available(&record.node_id),
                    is_owner: owner == Some(record.node_id),
                    link_state: if connected { "READY" } else { "OFFLINE" }.to_owned(),
                    app_version: self
                        .updates
                        .peers
                        .get(&record.node_id)
                        .map(|(v, _)| v.clone())
                        .unwrap_or_default(),
                    remote_update: connected
                        && self
                            .updates
                            .peers
                            .get(&record.node_id)
                            .is_some_and(|(_, capable)| *capable),
                    pairing_maybe_removed: pairing_maybe_removed(
                        connected,
                        self.peer_rejected_since
                            .get(&record.node_id)
                            .map(std::time::Instant::elapsed),
                    ),
                }
            })
            .collect();
        let applied = self
            .frozen_gui_layout()
            .map_or_else(|| self.layout_state.applied(), |fence| fence.pair);
        let mut status = ipc::Status {
            features: vec![
                ipc::GuiFeature::Rename as i32,
                ipc::GuiFeature::Alignment as i32,
                ipc::GuiFeature::ScreenCue as i32,
                ipc::GuiFeature::Pointer as i32,
                ipc::GuiFeature::EdgeRules as i32,
                ipc::GuiFeature::DesktopControls as i32,
                ipc::GuiFeature::CheckCrossing as i32,
                ipc::GuiFeature::HistoryAck as i32,
                ipc::GuiFeature::PauseClipboard as i32,
                ipc::GuiFeature::HistorySearch as i32,
                ipc::GuiFeature::ActivityOwnership as i32,
                ipc::GuiFeature::Keyboard as i32,
                ipc::GuiFeature::Files as i32,
                ipc::GuiFeature::FileClipboard as i32,
                ipc::GuiFeature::AppEdges as i32,
                ipc::GuiFeature::EditingShortcuts as i32,
                ipc::GuiFeature::LinkReview as i32,
                ipc::GuiFeature::Workday as i32,
            ],
            files_enabled: self.files.enabled,
            file_transfer: self.files.report(),
            file_clipboard: self.files.clipboard_supported,
            app_edges: self.edges.applications(),
            link_review: self.review_prompt(),
            workday: self.workday.snapshot(|| self.wall_ms()),
            local_listener: Some(match self.manager.bound_address() {
                Some(bound) if !self.discovery.waiting => ipc::LocalListener {
                    address: bound.ip().to_string(),
                    port: u32::from(bound.port()),
                    waiting_for_adapter: false,
                    follows_profile: self.discovery.follows_profile(),
                    clipboard_waiting: self
                        .clipboard
                        .as_ref()
                        .is_some_and(|clipboard| !clipboard.listening()),
                },
                _ => ipc::LocalListener {
                    waiting_for_adapter: self.discovery.waiting,
                    follows_profile: self.discovery.follows_profile(),
                    ..Default::default()
                },
            }),
            keyboard: Some(self.keyboard.preference()),
            keyboard_available: self.keyboard.available,
            keyboard_locks_available: self.keyboard.locks_available,
            follow_activity: self.activity.enabled,
            activity_available: self.activity_available(),
            role: if self.router.is_owner() {
                "owner".to_owned()
            } else {
                "follower".to_owned()
            },
            focus: focus_word(focus.as_str()).to_owned(),
            active_peer,
            active_peer_node_id: lease_peer
                .map(|peer| crate::command::node_id_hex(&peer))
                .unwrap_or_default(),
            connected: !online.is_empty(),
            clipboard_enabled: self
                .clipboard
                .as_ref()
                .is_some_and(crate::clipboard::Clipboard::is_enabled),
            clipboard_policy: self.clipboard_settings.routing_policy.as_str().to_owned(),
            clipboard_settle_ms: self.clipboard_settings.settle_ms,
            clipboard_images: self.clipboard_settings.policy.images,
            clipboard_images_supported: self.capabilities.image_clipboard,
            allow_unclassified_portal_text: self.portal_clipboard_text(),
            emergency_hotkey: self.emergency_hotkey.clone(),
            hotkeys: self.hotkey_status.clone(),
            rtt_p95_us: rtt.p95_us,
            rtt_jitter_us: rtt.jitter_us,
            last_error_code: self
                .pairing_error
                .clone()
                .or_else(|| {
                    self.last_layout_error
                        .as_ref()
                        .map(|(code, _)| code.clone())
                })
                .or_else(|| {
                    self.persistence
                        .layout_write_failed(self.layout_state.applied())
                        .then(|| "LAYOUT_WRITE_FAILED".to_owned())
                })
                .or_else(|| {
                    self.persistence
                        .pending_unresolved()
                        .then(|| "PENDING_LAYOUT_UNRESOLVED".to_owned())
                })
                .unwrap_or_default(),
            backend: self.backend.clone(),
            platform_support: self.local_platform_support(),
            capabilities_unavailable: self.unavailable_capabilities(),
            portal_state: self.portal_state.clone(),
            is_owner: self.router.is_owner(),
            local_node_id: crate::command::node_id_hex(&self.node_id),
            owner_node_id: owner
                .map_or_else(String::new, |owner| crate::command::node_id_hex(&owner)),
            owner_serial: self.router.serial(),
            members,
            layout_revision: applied.revision,
            layout_author: applied
                .author
                .map(|author| identity::fingerprint_grouped(&author))
                .unwrap_or_default(),
            layout_pending_edits: u32::from(self.layout_state.pending().is_some()),
            // A live link can precede the initial owner claim. Advertising
            // edits during that gap sends a user's first drop to the offline
            // pending slot instead of applying it.
            layout_editable: self.layout_editing_disabled.is_none()
                && (self.router.is_owner() || owner.is_some_and(|id| online.contains(&id))),
            active_layout: self.active_layout.clone(),
            agent_degraded_reason: self.agent_degraded_reason.clone(),
            agent_restart_circuit_open: self.agent_restart_circuit.is_open(),
            transition_disabled_reason: self.transition_disabled_reason(),
            edge_effects: self.appearance.edge_effects,
            hide_remote_cursor: self.appearance.hide_remote_cursor,
            discovered_peers: Vec::new(),
            discovery_enabled: self.discovery.enabled,
            accept_pairing_requests: self.pair_requests.enabled,
            allow_remote_update: self.updates.allow,
            update_nodes: self
                .updates
                .rows
                .iter()
                .filter(|(node, _)| **node != self.node_id)
                .map(|(_, row)| row.clone())
                .chain(self.updates.rows.get(&self.node_id).cloned())
                .collect(),
            update_notice: self.updates.notice.clone(),
            game_guard_signals: Some(self.game_guard_signals.clone()),
            game_guard_reason: if self.router.focus() == fr::FocusState::Local {
                self.game_guard
                    .reason(&self.game_guard_signals)
                    .unwrap_or("")
                    .to_owned()
            } else {
                String::new()
            },
            game_guard_mode: match self.game_guard.mode {
                config::game_guard::Mode::Auto => "auto",
                config::game_guard::Mode::Always => "always",
                config::game_guard::Mode::Off => "off",
            }
            .to_owned(),
            game_guard_block_apps: self.game_guard.block_apps.clone(),
            game_guard_allow_apps: self.game_guard.allow_apps.clone(),
            game_guard_last_app: self.game_guard_last_app.clone(),
            pending_unpairs,
            unpair_notice: self.unpair_notice.clone(),
            unpair_notice_id: self.unpair_notice_id,
            edge_pause_minutes: self.edges.remaining_minutes(self.now_ms()),
            clipboard_pause_minutes: self.clipboard_pause.map(|pause| match pause {
                ClipboardPause::Until(until) => {
                    until.saturating_sub(self.now_ms()).div_ceil(60_000).max(1) as u32
                }
                ClipboardPause::Retry => 0,
            }),
        };
        status.set_discovered_peers(self.discovery.table.peers());
        status
    }

    /// The latency `Status` reports, out of every link in `online`.
    ///
    /// See [`status_rtt`] for which link's numbers the single pair carries.
    pub(crate) async fn link_rtt(&self, online: &[NodeId]) -> transport::rtt::RttSnapshot {
        let mut links = Vec::with_capacity(online.len());
        for peer in online {
            if let Some(rtt) = self.manager.rtt(peer).await {
                links.push((*peer, rtt));
            }
        }
        status_rtt(self.router.focus(), self.lease_peer(), &links)
    }

    /// The peer of the active lease, whichever side of it this node is on.
    pub(super) fn lease_peer(&self) -> Option<NodeId> {
        match self.router.lease() {
            fr::LeaseSlot::Source(lease) => Some(lease.peer),
            fr::LeaseSlot::Receiver(lease) => Some(lease.source),
            fr::LeaseSlot::Idle => None,
        }
    }

    fn local_platform_support(&self) -> Option<ipc::PlatformSupport> {
        if self.agent.state() != crate::command::AgentState::Ready {
            return None;
        }
        let caps = self.capabilities;
        Some(ipc::PlatformSupport {
            capture: caps.capture,
            receive: caps.inject && caps.absolute_pointer,
            emergency_hotkey: caps.emergency_hotkey
                && self.hotkey_status.iter().any(|binding| {
                    binding.action == ipc::HotkeyAction::EmergencyRelease as i32
                        && binding.available
                }),
            text_clipboard: caps.text_clipboard,
            image_clipboard: caps.image_clipboard,
        })
    }

    // Both records follow Hello, CapabilitiesChanged and link teardown. Do not cache
    // another copy in the topology: the map deliberately outlives the connection.
    pub(super) fn peer_platform_support(&self, peer: &NodeId) -> Option<ipc::PlatformSupport> {
        let caps = self.router.live_capabilities(peer)?;
        let &(_, _, text_clipboard, image_clipboard, _, _) = self.clipboard_links.get(peer)?;
        Some(ipc::PlatformSupport {
            capture: caps.capture,
            receive: caps.receiver_ready(),
            emergency_hotkey: caps.emergency_hotkey,
            text_clipboard,
            image_clipboard,
        })
    }

    /// The capability bits this node does *not* have, by their documented names.
    ///
    /// `docs/03-architecture.md` («GUI (NFR)»): the window shows the active backend *and* its
    /// degradations — «отсутствие аварийной клавиши, отсутствие takeover, недоступный
    /// clipboard, ожидание портального диалога» — so the absent bits travel instead of being
    /// inferred from the backend's name.
    fn unavailable_capabilities(&self) -> Vec<String> {
        let bits = [
            ("CAPTURE", self.capabilities.capture),
            ("INJECT", self.capabilities.inject),
            ("ABSOLUTE_POINTER", self.capabilities.absolute_pointer),
            ("TEXT_CLIPBOARD", self.capabilities.text_clipboard),
            ("EMERGENCY_HOTKEY", self.capabilities.emergency_hotkey),
            ("RECEIVER_TAKEOVER", self.capabilities.receiver_takeover),
        ];
        bits.iter()
            .filter(|(_, present)| !present)
            .map(|(name, _)| (*name).to_owned())
            .collect()
    }

    /// The last GUI-visible layout while the latest applied write is still pending.
    fn frozen_gui_layout(&self) -> Option<&super::GuiLayoutFence> {
        self.gui_layout_fence
            .as_ref()
            .filter(|fence| !self.persistence.layout_write_finished(fence.target))
    }

    /// The layout editor's document, with its displays and links.
    ///
    /// A pending write keeps the prior finished view; a failed write exposes the current view
    /// with an error so the editor can make a subsequent edit against the actual applied pair.
    pub(crate) async fn gui_topology_doc(&self) -> ipc::TopologyDoc {
        if let Some(fence) = self.frozen_gui_layout() {
            return fence.document.clone();
        }
        self.gui_topology_doc_for(self.layout_state.applied()).await
    }

    pub(super) async fn gui_topology_doc_for(
        &self,
        applied: crate::layout::Pair,
    ) -> ipc::TopologyDoc {
        let online = self.manager.members().await;
        // The screens a desktop-anchored endpoint resolves to right now: «Весь рабочий стол
        // (авто)» is one line in the editor, and this is what it currently means. Empty for a
        // link that names its displays.
        let auto_displays = |endpoint: &protocol::wire::Endpoint| -> Vec<String> {
            if endpoint.display_id != config::AUTO_DISPLAY {
                return Vec::new();
            }
            let edge = match protocol::wire::Edge::try_from(endpoint.edge) {
                Ok(protocol::wire::Edge::Left) => geometry::Edge::Left,
                Ok(protocol::wire::Edge::Right) => geometry::Edge::Right,
                Ok(protocol::wire::Edge::Top) => geometry::Edge::Top,
                Ok(protocol::wire::Edge::Bottom) => geometry::Edge::Bottom,
                _ => return Vec::new(),
            };
            node_id_of(&endpoint.node_id)
                .and_then(|node| {
                    self.topology
                        .as_ref()
                        .and_then(|live| live.node(&node))
                        .map(|member| {
                            geometry::boundary_displays(member, edge)
                                .iter()
                                .map(|display| display.id.as_str().to_owned())
                                .collect::<Vec<String>>()
                        })
                })
                .unwrap_or_default()
        };
        // The display an inactive link is missing, matched straight from the endpoint the
        // document carries rather than by position, so a link's state cannot drift with the
        // order of the two lists. `None` means the endpoint's display is present.
        let missing_display = |side: geometry::EndpointSide,
                               endpoint: &protocol::wire::Endpoint| {
            self.inactive_links.iter().find_map(|link| {
                link.missing
                    .iter()
                    .find(|missing| {
                        missing.side == side
                            && missing.node.as_bytes() == endpoint.node_id.as_slice()
                            && missing.display.as_str() == endpoint.display_id
                    })
                    .map(|missing| missing.display.as_str().to_owned())
            })
        };
        let document = match self.applied_wire.clone() {
            Some(document) => document,
            // Before the first revision is published — a fresh workspace, a node that has just
            // started — the editor gets what this node actually knows: the assembled live
            // document (agent displays, configured links) instead of an empty shell it could
            // not edit.
            None => match &self.topology {
                Some(live) => crate::topology::wire_from_live(
                    live,
                    &self.layout,
                    applied.revision,
                    applied.author.unwrap_or(self.node_id),
                    self.node_id,
                ),
                None => protocol::wire::Topology::default(),
            },
        };
        let mut members: Vec<ipc::MemberTopology> = document
            .nodes
            .iter()
            .map(|node| ipc::MemberTopology {
                system_name: String::new(),
                app_version: String::new(),
                node_id: hex(&node.node_id),
                display_name: if node_id_of(&node.node_id) == Some(self.node_id) {
                    self.display_name.clone()
                } else {
                    node_id_of(&node.node_id)
                        .and_then(|node| self.trust.get(&node))
                        .map(|record| record.display_name.clone())
                        .unwrap_or_default()
                },
                displays: node.displays.iter().map(display_view).collect(),
                online: node_id_of(&node.node_id)
                    .is_some_and(|node| node == self.node_id || online.contains(&node)),
            })
            .collect();
        let local_id = crate::command::node_id_hex(&self.node_id);
        if !members.iter().any(|member| member.node_id == local_id) {
            members.push(ipc::MemberTopology {
                node_id: local_id,
                display_name: self.display_name.clone(),
                online: true,
                app_version: protocol::app_version().to_owned(),
                ..Default::default()
            });
        }
        append_missing_members(&mut members, &self.trust, &self.peer_displays, &online);
        members.retain(|member| {
            config::topology::node_id_from_hex(&member.node_id)
                .map(NodeId::new)
                .is_none_or(|node| !crate::topology::is_forgotten(&self.layout, &node))
        });
        for member in &mut members {
            let Some(node) = config::node_id_from_hex(&member.node_id).map(NodeId::new) else {
                continue;
            };
            let manifest = if node == self.node_id {
                member.app_version = protocol::app_version().to_owned();
                member.system_name.clone_from(&self.local_hello.system_name);
                Some(self.local_hello.displays.as_slice())
            } else {
                if let Some(info) = self.peer_workspace.get(&node) {
                    member.display_name.clone_from(&info.display_name);
                }
                if let Some((version, _)) = self.updates.peers.get(&node) {
                    member.app_version.clone_from(version);
                }
                if let Some(name) = self.peer_system_names.get(&node) {
                    member.system_name.clone_from(name);
                }
                self.peer_displays
                    .get(&node)
                    .map(|(_, displays)| displays.as_slice())
            };
            if let Some(manifest) = manifest {
                for display in &mut member.displays {
                    if let Some(source) = manifest.iter().find(|source| source.id == display.id) {
                        display.physical_size = source.physical_size.clone();
                    }
                }
            }
        }
        let authored = crate::topology::wire_document(
            &self.layout,
            applied.revision,
            applied.author.unwrap_or(self.node_id),
            self.node_id,
        );
        ipc::TopologyDoc {
            revision: applied.revision,
            author_node_id: applied
                .author
                .map(|author| crate::command::node_id_hex(&author))
                .unwrap_or_default(),
            members,
            forgotten_node_ids: self.layout.forgotten_nodes.clone(),
            map: Some(crate::topology::map_to_wire(&self.layout.map, self.node_id)),
            links: authored
                .authored_links
                .iter()
                .enumerate()
                .filter_map(|(index, link)| {
                    let from = link.from.as_ref()?;
                    let to = link.to.as_ref()?;
                    // A link the last rebuild left out because a monitor is not reported is
                    // carried as-is, marked inactive: the editor still shows the authored link,
                    // and says which display is missing instead of dropping it silently.
                    let missing = missing_display(geometry::EndpointSide::Source, from)
                        .or_else(|| missing_display(geometry::EndpointSide::Target, to));
                    let missing = missing.or_else(|| {
                        let authored = self.layout.links.get(index)?;
                        self.inactive_links
                            .iter()
                            .find(|inactive| {
                                inactive.id.as_str() == authored.id && inactive.missing.is_empty()
                            })
                            .map(|_| {
                                "auto layout link unresolved: a node it names reports no display on that edge"
                                    .to_owned()
                            })
                    });
                    // The whole document is unusable right now (overlapping links, say): no
                    // link works, and the editor must not draw them as if they did.
                    let missing = self.topology_error.clone().or(missing);
                    let mut resolved = auto_displays(from);
                    resolved.extend(auto_displays(to));
                    Some(ipc::LinkView {
                        id: link.id.clone(),
                        policy:self.layout.links.get(index).filter(|authored|authored.id==link.id).and_then(|authored|self.edges.for_window(self.node_id,authored)),
                        from: Some(endpoint_view(from)),
                        to: Some(endpoint_view(to)),
                        // A link's reverse direction is resolved by the same document
                        // (`geometry::resolve_motion`), which is what the editor shows.
                        bidirectional: link.bidirectional,
                        active: missing.is_none(),
                        inactive_reason: missing.unwrap_or_default(),
                        auto_displays: resolved,
                        disabled: self.layout.links.iter().find(|authored| authored.id == link.id)
                            .is_some_and(|authored| self.layout.link_disabled(authored, self.node_id.as_bytes())),
                        short_candidate: false,
                    })
                })
                .collect(),
        }
    }

    /// The divergent local edits kept after a partition: zero or one, with its id.
    pub(crate) fn gui_pending_edits(&self) -> ipc::PendingEdits {
        let applied = self.layout_state.applied();
        let edits = match self.layout_state.pending_with_id() {
            Some((edit_id, layout_toml)) => {
                let base = self.layout_state.pending_base().unwrap_or(applied);
                vec![ipc::PendingEdit {
                    edit_id: edit_id.to_vec(),
                    base_revision: base.revision,
                    base_author: base
                        .author
                        .map(|author| crate::command::node_id_hex(&author))
                        .unwrap_or_default(),
                    author_node_id: crate::command::node_id_hex(&self.node_id),
                    layout_toml: layout_toml.into_bytes(),
                }]
            }
            None => Vec::new(),
        };
        ipc::PendingEdits { edits }
    }

    async fn checked_preference(
        &mut self,
        request_id: u64,
        out: Replies,
        edit: Result<super::workspace::Edit, &'static str>,
    ) {
        match edit {
            Ok(edit) => self.save_preference(request_id, out, edit),
            Err(code) => {
                answer(
                    &out,
                    request_id,
                    Msg::OpResult(ipc::OpResult {
                        ok: false,
                        error_code: code.into(),
                    }),
                )
                .await
            }
        }
    }

    /// One `GuiFrame` request, answered on the connection it came from.
    pub(crate) async fn on_gui_request(&mut self, request: crate::gui::Request) {
        #[cfg(feature = "audio")]
        if let Some(audio) = &self.audio {
            audio.gui_activity(request.connection_id);
        }
        let audio_request = ::ipc::audio::is_request(&request.message);
        if audio_request {
            #[cfg(feature = "audio")]
            let (request_id, out) = if let Some(audio) = &self.audio {
                if matches!(
                    &request.message,
                    Msg::SetAudio(_) | Msg::SetSystemAudioSharing(_) | Msg::SetAudioPeerGain(_)
                ) {
                    audio.trusted(&self.trust);
                }
                match audio.submit(request) {
                    Ok(()) => return,
                    // A full queue still latches microphone safety; it does not acknowledge
                    // native completion or persistence, so retain the correlated error.
                    Err(request) => request,
                }
            } else {
                (request.request_id, request.out)
            };
            #[cfg(not(feature = "audio"))]
            let (request_id, out) = (request.request_id, request.out);
            answer(
                &out,
                request_id,
                Msg::OpResult(ipc::OpResult {
                    ok: false,
                    error_code: "AUDIO_UNAVAILABLE".to_owned(),
                }),
            )
            .await;
            return;
        }
        if matches!(request.message, Msg::SetHotkey(_)) {
            self.queue_hotkey(request).await;
            return;
        }
        let crate::gui::Request {
            request_id,
            connection_id,
            message,
            out,
        } = request;
        let source = LayoutSource::local("gui", connection_id);
        let ask_to_open = matches!(message, Msg::SendLink(_));
        match message {
            Msg::UpdateAll(update) => {
                let result = self.start_update_all(update.target_version).await;
                answer(
                    &out,
                    request_id,
                    Msg::OpResult(ipc::OpResult {
                        ok: result.is_ok(),
                        error_code: result.err().unwrap_or_default(),
                    }),
                )
                .await;
            }
            Msg::SetRemoteUpdate(policy) => {
                let path = self.paths.config_file();
                let enabled = policy.enabled;
                let saved = tokio::task::spawn_blocking(move || {
                    config::lock::update_locked(&path, |config| {
                        config.update.allow_remote_request = enabled
                    })
                })
                .await;
                let ok = matches!(saved, Ok(Ok(())));
                if ok {
                    self.updates.allow = enabled;
                }
                answer(
                    &out,
                    request_id,
                    Msg::OpResult(ipc::OpResult {
                        ok,
                        error_code: if ok {
                            String::new()
                        } else {
                            "CONFIG_SAVE_FAILED".into()
                        },
                    }),
                )
                .await;
            }
            Msg::UpdateProgress(progress) => {
                let ok = self.update_progress(progress, connection_id, &out).await;
                answer(
                    &out,
                    request_id,
                    Msg::OpResult(ipc::OpResult {
                        ok,
                        error_code: if ok {
                            String::new()
                        } else {
                            "UPDATE_NOT_ACTIVE".into()
                        },
                    }),
                )
                .await;
            }
            Msg::UpdateReady(ready) => {
                let ok = self.update_ready(&ready.target_version).await;
                answer(
                    &out,
                    request_id,
                    Msg::OpResult(ipc::OpResult {
                        ok,
                        error_code: if ok {
                            String::new()
                        } else {
                            "UPDATE_NOT_ACTIVE".into()
                        },
                    }),
                )
                .await;
            }
            Msg::GetStatus(_) => {
                let status = self.gui_status().await;
                self.gui_status = Some(status.clone());
                answer(&out, request_id, Msg::Status(status)).await;
                if let Some(prompt) = self.request_prompt() {
                    answer(&out, 0, Msg::IncomingPairingRequest(prompt)).await;
                }
                if let Some(waiting) = self.outgoing_request() {
                    answer(&out, 0, Msg::OutgoingPairingRequest(waiting)).await;
                }
                // Broadcast events are not history: a second/reconnected GUI needs the
                // current window and unanswered ceremony as well as the workspace status.
                if let Some(window) = self.pairing.window() {
                    answer(
                        &out,
                        0,
                        Msg::PairingWindow(ipc::PairingWindow {
                            open: true,
                            address: window.address.clone(),
                            seconds_remaining: window.remaining_s(self.now_ms()),
                            attempt_id: window.attempt_id.to_vec(),
                        }),
                    )
                    .await;
                }
                if let Some(prompt) = self.pairing.pending_prompt(self.now_ms()) {
                    answer(
                        &out,
                        0,
                        Msg::PairingPrompt(ipc::PairingPrompt {
                            attempt_id: prompt.ceremony_id.to_vec(),
                            peer_name: prompt.peer_name.clone(),
                            sas_code: prompt.sas_code.clone(),
                            local_fingerprint: prompt.local_fingerprint.clone(),
                            peer_fingerprint: prompt.peer_fingerprint.clone(),
                            sas_ceremony_version: prompt.sas_ceremony_version,
                        }),
                    )
                    .await;
                }
            }
            Msg::GetTopology(_) => {
                self.query_agent_displays().await;
                let doc = self.gui_topology_doc().await;
                self.gui_topology = Some(doc.clone());
                answer(&out, request_id, Msg::TopologyDoc(doc)).await;
            }
            Msg::ListPendingEdits(_) => {
                let edits = self.gui_pending_edits();
                answer(&out, request_id, Msg::PendingEdits(edits)).await;
            }
            Msg::RenameComputer(rename) => {
                self.save_preference(
                    request_id,
                    out,
                    super::workspace::Edit::Rename(rename.display_name),
                );
            }
            Msg::SetPointer(request) => self.set_pointer(request_id, connection_id, out, request),
            Msg::FileClipboardRequest(request) => {
                self.file_clipboard(request_id, out, request.saved_handle)
                    .await
            }
            Msg::SetFiles(set) => {
                if !set.enabled && request_id != 0 && self.pending_preference.is_none() {
                    self.files.disable();
                    self.publish_local_hello().await;
                }
                self.save_preference(request_id, out, super::workspace::Edit::Files(set.enabled));
            }
            Msg::SendFile(_) | Msg::FileDecision(_) => {
                let result = match message {
                    Msg::SendFile(send) if request_id != 0 => self.offer_file(send),
                    Msg::FileDecision(decision) if request_id != 0 => self.file_decision(decision),
                    _ => Err("BAD_REQUEST"),
                };
                answer(
                    &out,
                    request_id,
                    Msg::OpResult(ipc::OpResult {
                        ok: result.is_ok(),
                        error_code: result.err().unwrap_or_default().into(),
                    }),
                )
                .await;
            }
            Msg::SetKeyboard(pref) => {
                self.checked_preference(
                    request_id,
                    out,
                    self.keyboard.edit(&pref).ok_or("KEYBOARD_UNAVAILABLE"),
                )
                .await
            }
            Msg::SetActivityOwnership(request) => {
                let edit = (!request.enabled || self.activity_available())
                    .then_some(super::workspace::Edit::Activity(request.enabled))
                    .ok_or("ACTIVITY_UNAVAILABLE");
                self.checked_preference(request_id, out, edit).await;
            }
            Msg::SetEdgeRule(request) => {
                self.checked_preference(request_id, out, self.edge_edit(&request))
                    .await
            }
            Msg::SetEditingShortcuts(request) => {
                self.checked_preference(request_id, out, self.edit_shortcuts(request))
                    .await;
            }
            Msg::SetAppEdge(request) => {
                self.checked_preference(request_id, out, self.app_edge_edit(request))
                    .await
            }
            Msg::ClaimOwnership(_) => {
                let response = self.claim().await;
                answer(&out, request_id, Msg::OpResult(op_result(&response))).await;
            }
            Msg::AbandonOwnership(_) => {
                let response = self.abandon().await;
                answer(&out, request_id, Msg::OpResult(op_result(&response))).await;
            }
            Msg::RetryAgent(_) => {
                let result = self.retry_agent().await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::ResetPortalGrants(_) => {
                let response = self.reset_portals().await;
                answer(&out, request_id, Msg::OpResult(op_result(&response))).await;
            }
            Msg::EditWorkday(request) => {
                let result = if request_id != 0 && self.workday.edit(request, self.wall_ms()) {
                    ok()
                } else {
                    ipc::OpResult {
                        ok: false,
                        error_code: "WORKDAY_CHANGED".into(),
                    }
                };
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::PauseEdges(request) => {
                let result = if request_id != 0 && self.edges.pause(request.minutes, self.now_ms())
                {
                    ok()
                } else {
                    bad_request()
                };
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::QuitDesktop(_) if request_id != 0 => {
                self.publish(Msg::QuitDesktop(ipc::QuitDesktop {}));
                answer(&out, request_id, Msg::OpResult(ok())).await;
                self.shutdown_agent().await;
            }
            Msg::Shutdown(_) => {
                answer(&out, request_id, Msg::OpResult(ok())).await;
                self.shutdown_agent().await;
            }
            Msg::PauseClipboard(pause) if request_id != 0 => {
                let change = if pause.minutes == 0 {
                    Sharing::Resume
                } else {
                    Sharing::Pause(pause.minutes)
                };
                let result = Box::pin(self.set_clipboard(change)).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::SetClipboard(set) => {
                // Boxed for the same reason as the dispatcher itself: starting the runtime and
                // applying its first actions is the largest future here, and inlining it makes
                // the core's debug poll frame overflow its main-thread stack.
                let result = Box::pin(self.set_clipboard(Sharing::Save(set.enabled))).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::SetClipboardImages(set) => {
                // Image revocation is deep: keep it behind its own allocation as well.
                let result = Box::pin(self.set_clipboard_images(set.enabled)).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::SetPortalClipboardText(set) => {
                let result = Box::pin(self.set_portal_clipboard_text(set.allow_unclassified)).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::SetClipboardPolicy(set) => {
                let result = self.set_clipboard_policy(&set.policy, set.settle_ms).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::ResolveLink(receipt) => {
                let verdict = if request_id != 0 && self.consume_review(&receipt) {
                    ok()
                } else {
                    ipc::OpResult {
                        ok: false,
                        error_code: "LINK_EXPIRED".into(),
                    }
                };
                answer(&out, request_id, Msg::OpResult(verdict)).await;
            }
            Msg::SendClipboardHistoryItem(send) | Msg::SendLink(send) => {
                let Some(peer) = node_id_of(&send.peer_node_id).filter(|_| request_id != 0) else {
                    return answer(&out, request_id, Msg::OpResult(bad_request())).await;
                };
                let handled = self
                    .send_clipboard_history(send.id, peer, ask_to_open)
                    .await;
                match handled {
                    Handled::Reply(response) => {
                        answer(
                            &out,
                            request_id,
                            Msg::OpResult(clipboard_op_result(response)),
                        )
                        .await
                    }
                    Handled::Deferred(wait) | Handled::Durable(wait) => {
                        tokio::spawn(async move {
                            let response = wait.await.unwrap_or_else(|_| ctl::Response::Error {
                                code: "CLIPBOARD_SEND_FAILED".into(),
                                detail: "core stopped before delivery".into(),
                            });
                            answer(
                                &out,
                                request_id,
                                Msg::OpResult(clipboard_op_result(response)),
                            )
                            .await;
                        });
                    }
                }
            }
            Msg::SearchClipboardHistory(search) => {
                self.clipboard_history.search(search.query, request_id, out)
            }
            Msg::GetClipboardHistory(_) => {
                answer(
                    &out,
                    request_id,
                    Msg::ClipboardHistory(self.clipboard_history.entries()),
                )
                .await;
            }
            Msg::ClearClipboardHistory(_) => {
                self.clipboard_history.clear();
                self.reviews.clear();
                self.publish(Msg::ClipboardHistory(self.clipboard_history.entries()));
                answer(&out, request_id, Msg::OpResult(ok())).await;
            }
            Msg::GetClipboardHistoryItem(get) => {
                if get.copy_to_local {
                    let result = match self.clipboard_history.prepared(get.id) {
                        Some((payload, sha256)) => {
                            self.copy_clipboard_history(payload, sha256).await
                        }
                        None => Err("HISTORY_NOT_FOUND"),
                    };
                    match result {
                        Ok(sequence) => self.clipboard_follow.await_local_copy(
                            sequence,
                            self.now_ms(),
                            request_id,
                            out,
                        ),
                        Err(error) => {
                            answer(
                                &out,
                                request_id,
                                Msg::OpResult(ipc::OpResult {
                                    ok: false,
                                    error_code: error.into(),
                                }),
                            )
                            .await
                        }
                    }
                } else {
                    let Some(text) = self.clipboard_history.text(get.id) else {
                        return answer(
                            &out,
                            request_id,
                            Msg::OpResult(ipc::OpResult {
                                ok: false,
                                error_code: "HISTORY_NOT_FOUND".into(),
                            }),
                        )
                        .await;
                    };
                    let text = text.to_owned();
                    // A slow full-text reader must not hold the core's input/session loop.
                    tokio::spawn(async move {
                        let mut ranges = Vec::new();
                        let mut start = 0;
                        while start < text.len() {
                            let end = text.floor_char_boundary((start + 16 * 1024).min(text.len()));
                            ranges.push(start..end);
                            start = end;
                        }
                        if ranges.is_empty() {
                            ranges.push(0..0);
                        }
                        let count = ranges.len() as u32;
                        for (index, range) in ranges.into_iter().enumerate() {
                            if out
                                .send_wait((
                                    request_id,
                                    Msg::ClipboardHistoryItem(ipc::ClipboardHistoryItem {
                                        id: get.id,
                                        text: text[range].to_owned(),
                                        chunk_index: index as u32,
                                        chunk_count: count,
                                    }),
                                ))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    });
                }
            }
            Msg::SetAppearance(set) => {
                let result = self
                    .set_appearance(set.edge_effects, set.hide_remote_cursor)
                    .await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::SetGameGuard(set) => {
                let result = self.set_game_guard(set).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::SetDiscovery(set) => {
                let result = self.set_discovery(set.enabled).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::RevokePeer(revoke) => {
                let result = self.revoke_peer(&revoke.peer_node_id).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::ExportDiagnostics(export) => {
                let result = self.export_diagnostics(&export.target_path).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::ShowGuides(request) => self.show_guides(request_id, out, request).await,
            Msg::FindCursor(_) => self.find_cursor(Some((request_id, out))).await,
            Msg::TryTransition(request) => {
                let response = self.start_trial(request_id, connection_id, &out, request);
                answer(&out, request_id, response).await;
            }
            Msg::FinishTransition(request) => {
                match self.finish_trial(connection_id, request).await {
                    Ok(Some(handled)) => self.reply_handled(request_id, out, handled).await,
                    result => {
                        let outcome = ipc::OpResult {
                            ok: result.is_ok(),
                            error_code: result.err().unwrap_or_default().into(),
                        };
                        answer(&out, request_id, Msg::OpResult(outcome)).await;
                    }
                }
            }
            Msg::UpdateTopology(update) => {
                let text = match String::from_utf8(update.layout_toml) {
                    Ok(text) => text,
                    Err(_) => {
                        return answer(&out, request_id, Msg::OpResult(bad_request())).await;
                    }
                };
                let expected = layout_base(update.expected_revision, &update.expected_author);
                let handled = self.layout_edit_document(text, expected, source).await;
                self.reply_handled(request_id, out, handled).await;
            }
            Msg::SwitchTo(switch) => {
                // «Передать ввод» names its destination: a peer, or nothing at all for the
                // return home. The tray used to name the active peer on the way back, which
                // made its own repeated press a toggle (see `Session::switch_direction`).
                let peer =
                    (!switch.peer.is_empty()).then(|| crate::command::PeerRef::new(switch.peer));
                let response = self.switch_direction(peer.as_ref()).await;
                answer(&out, request_id, Msg::OpResult(op_result(&response))).await;
            }
            Msg::LayoutAuto(_) => {
                // The same path the `layout auto` control command takes: the GUI button and
                // the CLI cannot disagree about what "automatic" means.
                let handled = self.layout_auto(source).await;
                self.reply_handled(request_id, out, handled).await;
            }
            Msg::ApplyPendingEdit(apply) => {
                let matches = matches!(
                    self.layout_state.pending_with_id(),
                    Some((id, _)) if id.as_slice() == apply.edit_id.as_slice()
                );
                if !matches {
                    return answer(
                        &out,
                        request_id,
                        Msg::OpResult(ipc::OpResult {
                            ok: false,
                            error_code: "UNKNOWN_EDIT".to_owned(),
                        }),
                    )
                    .await;
                }
                let handled = self.layout_apply(source).await;
                self.reply_handled(request_id, out, handled).await;
            }
            Msg::DiscardPendingEdit(discard) => {
                let matched = self
                    .layout_state
                    .pending_id()
                    .is_some_and(|id| id.as_slice() == discard.edit_id.as_slice());
                let completion = if matched {
                    self.release_layout_pending()
                } else {
                    None
                };
                if let Some(completion) = completion {
                    let handled = super::after_pending(
                        completion,
                        ctl::Response::Status("pending=discarded".to_owned()),
                    );
                    self.reply_handled(request_id, out, handled).await;
                } else {
                    answer(
                        &out,
                        request_id,
                        Msg::OpResult(ipc::OpResult {
                            ok: false,
                            error_code: "UNKNOWN_EDIT".to_owned(),
                        }),
                    )
                    .await;
                }
            }
            Msg::StartPairing(start) => {
                let window_s = if start.window_s == 0 {
                    120
                } else {
                    start.window_s
                };
                let result = match self.open_pairing_window(window_s) {
                    Ok(_) => ok(),
                    Err((code, _detail)) => ipc::OpResult {
                        ok: false,
                        error_code: code,
                    },
                };
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::ClosePairingWindow(_) => {
                if let Some(window) = self.pairing.close() {
                    self.pairing_window_closed(window);
                }
                answer(&out, request_id, Msg::OpResult(ok())).await;
            }
            Msg::MutePairingRequester(request) => {
                let result = self.mute_pair_requester(&request.node_id);
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::RequestPairing(request) => {
                let result = self.start_pair_request(request);
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::AnswerPairingRequest(request) => {
                let result = self.answer_pair_request(request);
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::CancelPairingRequest(_) => {
                self.cancel_pair_request();
                answer(&out, request_id, Msg::OpResult(ok())).await;
            }
            Msg::SetPairingRequests(request) => {
                let result = self.set_pair_requests(request.enabled).await;
                answer(&out, request_id, Msg::OpResult(result)).await;
            }
            Msg::PairWith(dial) => {
                let wait = self.spawn_pair_dial(dial.address);
                spawn_op_result(request_id, out, wait).await;
            }
            Msg::PairingAnswer(peer_answer) => {
                let ceremony: pairing::CeremonyId =
                    match peer_answer.attempt_id.as_slice().try_into() {
                        Ok(ceremony) => ceremony,
                        Err(_) => {
                            return answer(&out, request_id, Msg::OpResult(bad_request())).await;
                        }
                    };
                match self.pairing.answer(&ceremony, peer_answer.approve) {
                    Ok(wait) => spawn_op_result(request_id, out, wait).await,
                    Err((code, _detail)) => {
                        answer(
                            &out,
                            request_id,
                            Msg::OpResult(ipc::OpResult {
                                ok: false,
                                error_code: code,
                            }),
                        )
                        .await;
                    }
                }
            }
            // A GUI never sends the pushed half of the contract.
            other => {
                tracing::warn!(
                    message = ?std::mem::discriminant(&other),
                    "a GUI sent a message only core sends"
                );
            }
        }
    }

    /// Publishes `Status` and `TopologyDoc` when they changed since the last publish.
    pub(crate) async fn publish_gui_state(&mut self) {
        if self.gui_events.receiver_count() == 0 {
            // Nobody is listening: computing the status would cost the loop for nothing. The
            // next GUI asks for it, and its own `GetStatus` sets `gui_status` as it answers.
            return;
        }
        let status = self.gui_status().await;
        if self.gui_status.as_ref() != Some(&status) {
            self.gui_status = Some(status.clone());
            self.publish(Msg::Status(status));
        }
        if let Some(fence) = self.frozen_gui_layout() {
            if self.gui_topology.as_ref() != Some(&fence.document) {
                let document = fence.document.clone();
                self.gui_topology = Some(document.clone());
                self.publish(Msg::TopologyDoc(document));
            }
            return;
        }
        let document = self.gui_topology_doc().await;
        if self.gui_topology.as_ref() != Some(&document) {
            self.gui_topology = Some(document.clone());
            self.publish(Msg::TopologyDoc(document));
        }
    }

    /// Folds one report from a ceremony task into the loop, and teaches the GUI.
    pub(crate) async fn on_pairing_event(&mut self, event: pairing::Event) {
        let now = self.now_ms();
        let Some(published) = self.pairing.on_event(event, now) else {
            return;
        };
        match published {
            pairing::PublishedEvent::Prompt(prompt) => {
                tracing::info!(
                    peer = prompt.peer_name.as_str(),
                    "pairing: the six digits are on both screens"
                );
                self.publish(Msg::PairingPrompt(ipc::PairingPrompt {
                    attempt_id: prompt.ceremony_id.to_vec(),
                    peer_name: prompt.peer_name,
                    sas_code: prompt.sas_code,
                    local_fingerprint: prompt.local_fingerprint,
                    peer_fingerprint: prompt.peer_fingerprint,
                    sas_ceremony_version: prompt.sas_ceremony_version,
                }));
                self.publish_gui_state().await;
            }
            pairing::PublishedEvent::Finished {
                ceremony_id,
                cancelled,
                outcome,
                window_closed,
                address,
                status,
                reply,
            } => {
                let (outcome_kind, peer_name) = match &outcome {
                    pairing::Outcome::Paired(peer) => {
                        (ipc::PairingOutcome::Paired, peer.display_name.clone())
                    }
                    pairing::Outcome::Rejected => (ipc::PairingOutcome::Rejected, String::new()),
                    pairing::Outcome::Failed(_) => (ipc::PairingOutcome::Failed, String::new()),
                };
                if let Some(window) = window_closed {
                    self.publish(Msg::PairingWindow(ipc::PairingWindow {
                        open: false,
                        address: String::new(),
                        seconds_remaining: 0,
                        attempt_id: window.attempt_id.to_vec(),
                    }));
                }
                let (verdict, durable): (pairing::Verdict, bool) = match outcome {
                    pairing::Outcome::Paired(peer) => {
                        // The same write the CLI's ceremony does: one `TrustedPeer`, atomically,
                        // with the address this side learned (`pairing::peer_address`).
                        let record = peer.trusted_peer(identity::now_unix_ms(), address);
                        let repaired_node = record.node_id;
                        let path = self.paths.trust_file();
                        let manager = Arc::clone(&self.manager);
                        let linked = record.clone();
                        let judgement =
                            commit_paired_peer(&self.trust, &path, record, async move {
                                manager
                                    .add_peer(linked)
                                    .await
                                    .map_err(|error| error.to_string())
                            })
                            .await;
                        let durable = judgement.is_paired();
                        if let Some(store) = judgement.store {
                            self.trust = store;
                        }
                        self.pairing_error = judgement.status.map(|code| code.to_owned());
                        if durable {
                            // A tombstone is cleared by the durable pairing, not by the link:
                            // a peer that will not connect yet must still stop being
                            // "forgotten", or the exclusion would outlive its own trust.
                            if crate::topology::is_forgotten(&self.layout, &repaired_node) {
                                let mut rejoined = self.layout.clone();
                                crate::topology::rejoin_node(&mut rejoined, repaired_node);
                                match toml::to_string_pretty(&rejoined) {
                                    Ok(text) => {
                                        let expected = self.layout_state.applied();
                                        let result = self
                                            .layout_edit_document(
                                                text,
                                                expected,
                                                super::LayoutSource::AUTO,
                                            )
                                            .await;
                                        // The canonical install path already applied the
                                        // edit (and cleared the exclusion) before returning;
                                        // nothing here rewrites the layout copy, which would
                                        // restore a stale revision/author over that install.
                                        match result {
                                            super::Handled::Reply(
                                                crate::ctl::Response::Error { code, detail },
                                            ) => tracing::warn!(
                                                %code,
                                                %detail,
                                                "the re-pair layout edit stays pending"
                                            ),
                                            super::Handled::Reply(_) => {}
                                            super::Handled::Deferred(_) => tracing::info!(
                                                "the re-pair layout edit awaits the coordinator"
                                            ),
                                            super::Handled::Durable(verdict) => {
                                                // Never wait for the sidecar here: this runs on
                                                // the session loop, which must stay responsive
                                                // while another process holds the config lock.
                                                // The trust is committed either way; the verdict
                                                // is only observed for the log.
                                                tokio::spawn(async move {
                                                    match verdict.await {
                                                        Ok(crate::ctl::Response::Error {
                                                            code,
                                                            detail,
                                                        }) => tracing::warn!(
                                                            %code,
                                                            %detail,
                                                            "the re-pair layout edit was refused"
                                                        ),
                                                        Ok(_) => tracing::debug!(
                                                            "the re-pair layout edit is durable"
                                                        ),
                                                        Err(_) => tracing::warn!(
                                                            "the re-pair layout verdict was lost"
                                                        ),
                                                    }
                                                });
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        tracing::error!(%error, "cannot render re-pair layout")
                                    }
                                }
                            }
                        }
                        (judgement.verdict, durable)
                    }
                    pairing::Outcome::Rejected => {
                        self.pairing_error = None;
                        tracing::info!("pairing rejected; nothing was written");
                        (Ok(()), false)
                    }
                    pairing::Outcome::Failed(detail) => {
                        tracing::warn!(detail = detail.as_str(), "pairing failed");
                        self.pairing_error = Some("PAIRING_FAILED".to_owned());
                        (Err(("PAIRING_FAILED".to_owned(), detail)), false)
                    }
                };
                // A pairing is reported as paired only when its record is durable; a durable
                // pairing whose link failed stays `Paired` and says so in `error_code`.
                let reported = if verdict.is_ok()
                    && (durable || outcome_kind != ipc::PairingOutcome::Paired)
                {
                    outcome_kind as i32
                } else {
                    ipc::PairingOutcome::Failed as i32
                };
                let message = pairing_result_message(
                    ceremony_id,
                    reported,
                    peer_name,
                    if cancelled {
                        Some("PAIRING_CANCELLED".to_owned())
                    } else {
                        self.pairing_error.clone()
                    },
                );
                self.publish(Msg::PairingResult(message));
                if let Some(reply) = reply {
                    let _ = reply.send(verdict);
                }
                self.refusal = Some(status);
                self.publish_gui_state().await;
            }
        }
    }

    /// Opens the pairing window and tells every GUI what the other node has to type.
    ///
    /// The control channel's `pair-open` calls this too: one window, one implementation, and
    /// both surfaces get the same address and `attempt_id`.
    pub(super) fn open_pairing_window(
        &mut self,
        window_s: u32,
    ) -> Result<pairing::Window, pairing::Refusal> {
        self.open_pairing_window_for(window_s, None)
    }

    pub(super) fn open_pairing_window_for(
        &mut self,
        window_s: u32,
        requester: Option<NodeId>,
    ) -> Result<pairing::Window, pairing::Refusal> {
        if self.awaiting_network() {
            return Err((
                "ADAPTER_WAITING".into(),
                "waiting for the selected LAN adapter".into(),
            ));
        }
        let now = self.now_ms();
        let opened = match requester {
            Some(requester) => self
                .pairing
                .open_for(now, window_s, self.listen, Some(requester)),
            None => self.pairing.open(now, window_s, self.listen),
        };
        match opened {
            Ok(window) => {
                tracing::info!(
                    address = window.address.as_str(),
                    seconds = window.seconds,
                    "pairing window open"
                );
                self.pairing_error = None;
                let remaining = window.remaining_s(now);
                self.publish(Msg::PairingWindow(ipc::PairingWindow {
                    open: true,
                    address: window.address.clone(),
                    seconds_remaining: remaining,
                    attempt_id: window.attempt_id.to_vec(),
                }));
                Ok(window)
            }
            Err((code, detail)) => {
                tracing::warn!(
                    code = code.as_str(),
                    detail = detail.as_str(),
                    "pairing window"
                );
                self.pairing_error = Some(code.clone());
                Err((code, detail))
            }
        }
    }

    /// Closes the window when its deadline passes, and ends the ceremonies whose code outlived
    /// theirs (checked once per loop turn).
    pub(crate) fn expire_pairing_window(&mut self) {
        self.pairing.expire_ceremonies(self.now_ms());
        if let Some(window) = self.pairing.expire(self.now_ms()) {
            self.pairing_window_closed(window);
        }
    }

    pub(super) fn pairing_window_closed(&self, window: pairing::Window) {
        tracing::info!(address = window.address.as_str(), "pairing window closed");
        self.publish(Msg::PairingWindow(ipc::PairingWindow {
            attempt_id: window.attempt_id.to_vec(),
            ..Default::default()
        }));
    }

    /// `PairWith`: dial the address the user typed and run the dialer's half.
    pub(super) fn spawn_pair_dial(
        &mut self,
        address: String,
    ) -> oneshot::Receiver<pairing::Verdict> {
        if self.awaiting_network() {
            let (send, wait) = oneshot::channel();
            let _ = send.send(Err((
                "ADAPTER_WAITING".into(),
                "waiting for the selected LAN adapter".into(),
            )));
            return wait;
        }
        let (ceremony_id, answer, mut cancelled) = self.pairing.begin();
        let wait = self.pairing.dial_started(ceremony_id);
        let parsed: std::net::SocketAddr = match address.parse() {
            Ok(address) => address,
            Err(error) => {
                self.pairing.dial_failed(
                    &ceremony_id,
                    "BAD_ADDRESS",
                    format!("{address:?}: {error}"),
                );
                return wait;
            }
        };
        let identity = Arc::clone(&self.identity);
        let events = self.pairing_events_tx.clone();
        let local_fingerprint = self.local_fingerprint();
        // What the other computer's prompt and trust record will show for this node.
        let display_name = self.display_name.clone();
        // The port this node listens on, which the opener records as *this* node's address
        // (`PairHello.listen_port`): the dialer's source port is ephemeral.
        let listen_port = self.listen.port();
        tokio::spawn(async move {
            let dial = identity::dial(
                parsed,
                &identity,
                crate::pair::WINDOW,
                listen_port,
                &display_name,
            );
            let result = tokio::select! {
                biased;
                _ = &mut cancelled => {
                    let _ = events.send(pairing::Event::Finished {
                        ceremony_id,
                        outcome: pairing::Outcome::Rejected,
                    }).await;
                    return;
                }
                result = dial => result,
            };
            match result {
                Ok(driver) => {
                    pairing::run(
                        driver,
                        ceremony_id,
                        answer,
                        cancelled,
                        false,
                        local_fingerprint,
                        events,
                    )
                    .await;
                }
                Err(error) => {
                    // The dial never reached a ceremony: the loop drops the registered
                    // ceremony and resolves the `PairWith` reply with this failure.
                    let _ = events
                        .send(pairing::Event::DialFailed {
                            ceremony_id,
                            code: "PAIR_FAILED".to_owned(),
                            detail: error.to_string(),
                        })
                        .await;
                }
            }
        });
        wait
    }

    /// One accepted `pair/1` connection: the opener's half of the ceremony.
    pub(crate) fn spawn_pair_accept(&mut self, connection: transport::PairingConnection) {
        if self.pairing.window().is_none_or(|window| {
            window.attempt_id != *connection.window.attempt_id()
                || self.now_ms() >= window.deadline_ms
        }) {
            return;
        }
        let (ceremony_id, answer, mut cancelled) = self.pairing.begin();
        self.pairing
            .accepted(ceremony_id, *connection.window.attempt_id());
        let identity = Arc::clone(&self.identity);
        let events = self.pairing_events_tx.clone();
        let local_fingerprint = self.local_fingerprint();
        let display_name = self.display_name.clone();
        let listen_port = self.listen.port();
        let window = connection.window.clone();
        let address = connection.address.to_string();
        let hello_timeout = opener_hello_timeout(&window, self.now_ms());
        tokio::spawn(async move {
            let accepted = tokio::select! {
                biased;
                _ = &mut cancelled => {
                    let _ = events.send(pairing::Event::Finished {
                        ceremony_id,
                        outcome: pairing::Outcome::Rejected,
                    }).await;
                    return;
                }
                result = within(
                    hello_timeout,
                    identity::accept_stream(
                        connection.stream, &identity, &window, Some(address),
                        listen_port, &display_name,
                    ),
                ) => result,
            };
            match accepted {
                Ok(driver) => {
                    pairing::run(
                        driver,
                        ceremony_id,
                        answer,
                        cancelled,
                        true,
                        local_fingerprint,
                        events,
                    )
                    .await;
                }
                Err(error) => {
                    // A dialer that completes TLS and then says nothing must not hold its slot:
                    // the failure releases the ceremony and the window's pending count.
                    let _ = events
                        .send(pairing::Event::Finished {
                            ceremony_id,
                            outcome: pairing::Outcome::Failed(error.to_string()),
                        })
                        .await;
                }
            }
        });
    }

    pub(super) async fn service_clipboard_pause(&mut self, now: u64) {
        if matches!(self.clipboard_pause,Some(ClipboardPause::Until(until)) if now>=until) {
            let _ = Box::pin(self.set_clipboard(Sharing::Resume)).await;
        }
    }

    /// A pause closes the actual data channel. Only Save changes the permission;
    /// resuming cannot enable sharing that has since been explicitly disabled.
    async fn set_clipboard(&mut self, change: Sharing) -> ipc::OpResult {
        let enabled = match change {
            Sharing::Save(enabled) => enabled,
            Sharing::Pause(5 | 15 | 30)
                if self.clipboard.is_some() && self.clipboard_settings.enabled =>
            {
                false
            }
            Sharing::Resume
                if self.clipboard_pause.is_some() && self.clipboard_settings.enabled =>
            {
                true
            }
            _ => return bad_request(),
        };
        let mut started = if enabled && self.clipboard.is_none() {
            let mut settings = self.clipboard_settings;
            settings.enabled = true;
            settings.policy.enabled = true;
            match crate::clipboard::Clipboard::start(
                self.node_id,
                settings,
                Arc::clone(&self.identity),
                self.manager.shared_pins(),
                (!self.awaiting_network()).then_some(self.clipboard_listen),
                crate::QUEUE_CAPACITY,
            )
            .await
            {
                Ok(runtime) => Some(runtime),
                Err(error) => {
                    tracing::warn!(%error, "cannot start clipboard sharing");
                    if matches!(change, Sharing::Resume) {
                        self.clipboard_pause = Some(ClipboardPause::Retry);
                    }
                    return ipc::OpResult {
                        ok: false,
                        error_code: "CLIPBOARD_START".to_owned(),
                    };
                }
            }
        } else {
            None
        };
        if matches!(change, Sharing::Save(_)) {
            let path = self.paths.config_file();
            let saved = tokio::task::spawn_blocking(move || {
                config::lock::update_locked(&path, |config| config.clipboard.enabled = enabled)
            })
            .await;
            if !matches!(saved, Ok(Ok(()))) {
                if let Some((clipboard, _)) = started.take() {
                    clipboard.stop().await;
                }
                tracing::warn!(?saved, "cannot persist clipboard opt-in");
                return ipc::OpResult {
                    ok: false,
                    error_code: "CONFIG_WRITE".into(),
                };
            }
            self.clipboard_settings.enabled = enabled;
            self.clipboard_settings.policy.enabled = enabled;
        }
        if let Some((mut clipboard, events)) = started {
            if let Some(standby) = self.clipboard_standby.take() {
                clipboard.restore(standby);
            }
            let mut out = clipboard
                .set_local_image_support(self.capabilities.image_clipboard)
                .await;
            for (&peer, &(connection, version, supported, image_supported, address, epoch)) in
                &self.clipboard_links
            {
                clipboard.set_peer_session(peer, connection, epoch);
                out.extend(
                    clipboard
                        .on_link_up(peer, connection, version, supported, address)
                        .await,
                );
                out.extend(
                    clipboard
                        .set_peer_image_support(peer, image_supported)
                        .await,
                );
            }
            self.clipboard_events = events;
            self.clipboard = Some(clipboard);
            // Do not embed the deep cancellation/agent-loss future in this lifecycle frame.
            Box::pin(self.apply_clipboard(out)).await;
        } else if !enabled {
            if let Some(clipboard) = self.clipboard.take() {
                self.clipboard_standby = Some(clipboard.stop().await);
            }
            // Completed send events queued before shutdown still describe real transfers.
            while let Ok(event) = self.clipboard_events.try_recv() {
                self.on_clipboard(event).await;
            }
            let (_, events) = mpsc::channel(1);
            self.clipboard_events = events;
        }
        if !enabled {
            self.clipboard_disabled().await;
        }
        self.clipboard_pause = match change {
            Sharing::Pause(minutes) => Some(ClipboardPause::Until(
                self.now_ms().saturating_add(u64::from(minutes) * 60_000),
            )),
            _ => None,
        };
        self.publish_workspace_info().await;
        let result = self.update_portal_policy().await;
        if !result.ok {
            return result;
        }
        let status = self.gui_status().await;
        self.gui_status = Some(status.clone());
        self.publish(Msg::Status(status));
        tracing::info!(enabled, "clipboard toggled from the GUI");
        ok()
    }

    pub(super) async fn set_game_guard(&mut self, set: ipc::SetGameGuard) -> ipc::OpResult {
        use config::game_guard::{GameGuardConfig, Mode};
        let mode = match set.mode.as_str() {
            "auto" => Mode::Auto,
            "always" => Mode::Always,
            "off" => Mode::Off,
            _ => return bad_request(),
        };
        let wanted = GameGuardConfig {
            mode,
            block_apps: set.block_apps,
            allow_apps: set.allow_apps,
        };
        if wanted.validate().is_err() {
            return bad_request();
        }
        let Some(path) = self.appearance_path.clone() else {
            return bad_request();
        };
        let persisted = wanted.clone();
        let saved = tokio::task::spawn_blocking(move || {
            config::lock::update_locked(&path, |config| config.game_guard = persisted)
        })
        .await;
        if !matches!(saved, Ok(Ok(()))) {
            return ipc::OpResult {
                ok: false,
                error_code: "GAME_GUARD_WRITE".to_owned(),
            };
        }
        self.game_guard = wanted;
        self.edges.cancel();
        self.game_guard_logged = false;
        ok()
    }

    /// `SetAppearance`: save `[appearance]` (this core is the config's single writer, under the
    /// cross-process lock) and push the values to the agent at once, so the effect changes
    /// live. A restarted agent gets them through `AgentAttach`.
    async fn set_appearance(
        &mut self,
        edge_effects: bool,
        hide_remote_cursor: bool,
    ) -> ipc::OpResult {
        let Some(path) = self.appearance_path.clone() else {
            return ipc::OpResult {
                ok: false,
                error_code: "APPEARANCE_UNAVAILABLE".to_owned(),
            };
        };
        let wanted = config::AppearanceConfig {
            edge_effects,
            hide_remote_cursor,
        };
        let saved = tokio::task::spawn_blocking(move || {
            config::lock::update_locked(&path, |config| config.appearance = wanted)
        })
        .await;
        if !matches!(saved, Ok(Ok(()))) {
            tracing::warn!("cannot save [appearance]");
            return ipc::OpResult {
                ok: false,
                error_code: "APPEARANCE_WRITE".to_owned(),
            };
        }
        self.appearance = wanted;
        self.agent.set_appearance(wanted);
        self.edgefx.set_enabled(edge_effects);
        let frame = ipc::agent_frame::Msg::SetEffects(ipc::SetEffects {
            edge_effects,
            hide_cursor: hide_remote_cursor,
        });
        if let Err(error) = self.agent.send(frame).await {
            tracing::warn!(%error, "cannot push the appearance to the agent");
        }
        tracing::info!(
            edge_effects,
            hide_remote_cursor,
            "appearance changed from the GUI"
        );
        ok()
    }

    /// A local revoke persists the restricted retry before dropping ordinary trust.
    pub(crate) async fn revoke_peer(&mut self, peer: &[u8]) -> ipc::OpResult {
        let Some(node) = node_id_of(peer) else {
            return bad_request();
        };
        if node == self.node_id {
            return bad_request();
        }
        self.files.lost_permission(node);
        #[cfg(feature = "audio")]
        if let Some(audio) = &self.audio {
            audio.revoke(node);
        }
        if self.trust.is_trusted(&node) {
            let state = self.paths.state_dir().join("pending-unpairs.toml");
            if let Err(error) = self.manager.queue_unpair(node, &state).await {
                tracing::warn!(%error, "cannot persist the pending unpair notice");
                return ipc::OpResult {
                    ok: false,
                    error_code: "UNPAIR_NOTICE_WRITE".to_owned(),
                };
            }
        }
        self.forget_peer(node).await
    }

    /// A link can remove trust only in its own authenticated identity.
    pub(super) async fn receive_unpaired(
        &mut self,
        peer: NodeId,
        notice: protocol::wire::Unpaired,
    ) {
        if node_id_of(&notice.requester_node_id) != Some(peer) || !self.trust.is_trusted(&peer) {
            return;
        }
        let name = self
            .trust
            .get(&peer)
            .map(|record| record.display_name.clone());
        let result = self.forget_peer(peer).await;
        if result.ok {
            self.unpair_notice = name.unwrap_or_default();
            self.unpair_notice_id = self.unpair_notice_id.saturating_add(1);
            tracing::info!(%peer, "peer removed pairing with this computer");
        }
    }

    /// Both removal paths share the same trust and stale-layout tombstones.
    async fn forget_peer(&mut self, node: NodeId) -> ipc::OpResult {
        self.reviews.capability(node, false);
        self.files.lost_permission(node);
        #[cfg(feature = "audio")]
        if let Some(audio) = &self.audio {
            audio.revoke(node);
        }
        let mut trust = self.trust.clone();
        let removed_trust = trust.revoke(&node, identity::trust::now_unix_ms());
        if !removed_trust && !crate::topology::layout_has_node(&self.layout, &node) {
            return ipc::OpResult {
                ok: false,
                error_code: "UNKNOWN_PEER".to_owned(),
            };
        }
        if let Err(error) = if removed_trust {
            trust.save(&self.paths.trust_file()).map(|_| ())
        } else {
            Ok(())
        } {
            tracing::warn!(%error, "cannot write the trust record");
            let state = self.paths.state_dir().join("pending-unpairs.toml");
            if let Err(error) = self.manager.load_pending_unpairs(&state).await {
                tracing::warn!(%error, "cannot discard the uncommitted unpair notice");
            }
            return ipc::OpResult {
                ok: false,
                error_code: "TRUST_WRITE".to_owned(),
            };
        }
        self.trust = trust;
        self.peer_rejected_since.remove(&node);
        if let Err(error) = self.manager.remove_peer(&node).await {
            tracing::warn!(%error, "cannot remove the live peer pin");
        }
        self.clipboard_links.remove(&node);
        if let Some(clipboard) = self.clipboard.as_mut() {
            clipboard.on_link_down(node).await;
        }
        // A revoke is the one case where the last known manifest goes away with the peer:
        // a link drop keeps it, so the map still shows the computer offline.
        self.peer_displays.remove(&node);
        self.peer_workspace.remove(&node);
        self.peer_system_names.remove(&node);
        let mut layout = self.layout.clone();
        crate::topology::forget_node(&mut layout, node);
        self.layout = layout.clone();
        self.rebuild_topology();
        let text = match toml::to_string_pretty(&layout) {
            Ok(text) => text,
            Err(error) => {
                tracing::error!(%error, "cannot render unpair layout");
                return ipc::OpResult {
                    ok: false,
                    error_code: "LAYOUT_WRITE".to_owned(),
                };
            }
        };
        let expected = self.layout_state.applied();
        let result = self
            .layout_edit_document(text, expected, super::LayoutSource::AUTO)
            .await;
        if let super::Handled::Reply(crate::ctl::Response::Error { code, detail }) = result {
            tracing::warn!(%code, %detail, "unpair layout edit remains pending");
            if code != "NO_COORDINATOR" {
                return ipc::OpResult {
                    ok: false,
                    error_code: code,
                };
            }
        }
        self.rebuild_topology();
        tracing::info!(
            peer = crate::command::node_id_hex(&node).as_str(),
            "peer revoked"
        );
        ok()
    }

    /// `ExportDiagnostics`: a report a human can attach to a bug.
    ///
    /// `docs/03-architecture.md` («Логи и diagnostic export»): never key presses, never
    /// clipboard content, never a private key or a portal restore token. Everything written
    /// here is the status line plus the paths and versions around it.
    async fn export_diagnostics(&mut self, target: &str) -> ipc::OpResult {
        let path = if target.trim().is_empty() {
            self.paths
                .state_dir()
                .join(format!("diagnostics-{}.txt", identity::now_unix_ms()))
        } else {
            std::path::PathBuf::from(target)
        };
        let status = self.gui_status().await;
        let window = self.pairing.window().map(|window| {
            format!(
                "open, {}s left, {}",
                window.remaining_s(self.now_ms()),
                window.address
            )
        });
        let mut report = String::new();
        let mut line = |text: String| {
            report.push_str(&text);
            report.push('\n');
        };
        line("Bifrost diagnostics".to_owned());
        line(format!("generated_at_unix_ms: {}", identity::now_unix_ms()));
        line(format!(
            "node_id: {}",
            crate::command::node_id_hex(&self.node_id)
        ));
        line(format!("backend: {}", self.backend));
        line(format!("focus: {} role: {}", status.focus, status.role));
        line(format!("owner: {}", status.owner_node_id));
        line(format!("owner_serial: {}", status.owner_serial));
        line(format!("layout_revision: {}", status.layout_revision));
        line(format!("layout_author: {}", status.layout_author));
        line(format!(
            "layout_pending_edits: {}",
            status.layout_pending_edits
        ));
        line(format!("layout_editable: {}", status.layout_editable));
        line(format!("clipboard_enabled: {}", status.clipboard_enabled));
        line(format!("portal_state: {}", status.portal_state));
        line(format!("emergency_hotkey: {}", status.emergency_hotkey));
        line(format!(
            "capabilities_unavailable: {}",
            status.capabilities_unavailable.join(",")
        ));
        line(format!(
            "pairing_window: {}",
            window.unwrap_or_else(|| "closed".to_owned())
        ));
        line(format!(
            "refusal: {}",
            self.refusal.clone().unwrap_or_default()
        ));
        line(format!("config: {}", self.paths.config_file().display()));
        line(format!("state: {}", self.paths.state_dir().display()));
        line(format!("logs: {}", self.paths.logs_dir().display()));
        line("members:".to_owned());
        for member in &status.members {
            line(format!(
                "  {} {} owner={} link={}",
                member.node_id, member.display_name, member.is_owner, member.link_state
            ));
        }
        for peer in self.trust.active() {
            line(format!(
                "trusted: {} {}",
                crate::command::node_id_hex(&peer.node_id),
                peer.display_name
            ));
        }
        match config::save::save_atomic(&path, &report) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "diagnostics exported");
                ipc::OpResult {
                    ok: true,
                    error_code: String::new(),
                }
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "cannot write diagnostics");
                ipc::OpResult {
                    ok: false,
                    error_code: "EXPORT_FAILED".to_owned(),
                }
            }
        }
    }

    /// Sends an answer now, or hands it to a task that waits for a verdict.
    async fn reply_handled(&mut self, request_id: u64, out: Replies, handled: Handled) {
        match handled {
            Handled::Reply(response) => {
                answer(&out, request_id, Msg::OpResult(op_result(&response))).await;
            }
            Handled::Durable(verdict) => {
                tokio::spawn(async move {
                    let result = verdict
                        .await
                        .map(|response| op_result(&response))
                        .unwrap_or_else(|_| ipc::OpResult {
                            ok: false,
                            error_code: "PENDING_WRITE_FAILED".to_owned(),
                        });
                    answer(&out, request_id, Msg::OpResult(result)).await;
                });
            }
            Handled::Deferred(verdict) => {
                // The same two seconds the control channel gives the coordinator: past that,
                // "the verdict has not arrived" is the answer (`PENDING_VERDICT`), and the edit
                // stays pending.
                tokio::spawn(async move {
                    let result = match tokio::time::timeout(LAYOUT_VERDICT_TIMEOUT, verdict).await {
                        Ok(Ok(response)) => op_result(&response),
                        Ok(Err(_)) | Err(_) => ipc::OpResult {
                            ok: false,
                            error_code: "PENDING_VERDICT".to_owned(),
                        },
                    };
                    answer(&out, request_id, Msg::OpResult(result)).await;
                });
            }
        }
    }
}

/// Answers a request whose reply arrives when the coordinator (or the other user) does.
async fn spawn_op_result(request_id: u64, out: Replies, wait: oneshot::Receiver<pairing::Verdict>) {
    tokio::spawn(async move {
        let result = match wait.await {
            Ok(Ok(())) => ok(),
            Ok(Err((code, _detail))) => ipc::OpResult {
                ok: false,
                error_code: code,
            },
            Err(_) => ipc::OpResult {
                ok: false,
                error_code: "PAIRING_GONE".to_owned(),
            },
        };
        answer(&out, request_id, Msg::OpResult(result)).await;
    });
}

/// Sends one frame, bounded so a wedged GUI cannot stall the loop.
async fn answer(out: &Replies, request_id: u64, message: Msg) {
    match out.try_send((request_id, message)) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Closed(_)) => {
            tracing::debug!("a GUI connection went away before its answer")
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            // The connection-owned sender explicitly cancels its writer on saturation.
            tracing::warn!("GUI reply queue full; connection must resynchronize");
        }
    }
}

fn pairing_maybe_removed(online: bool, rejected_for: Option<std::time::Duration>) -> bool {
    !online && rejected_for.is_some_and(|elapsed| elapsed >= std::time::Duration::from_secs(300))
}

/// The focus state in the words `docs/ipc.proto` fixes for `Status.focus` («LOCAL / PREPARING
/// / REMOTE / BLOCKED»).
///
/// The FSM's own `as_str` is the log's spelling (`Local`), and the control line has always
/// printed that; the GUI's contract is the uppercase enum, so the translation lives here
/// instead of changing the words a log reader is used to.
fn focus_word(state: &str) -> &'static str {
    match state {
        "Local" => "LOCAL",
        "Preparing" => "PREPARING",
        "Remote" => "REMOTE",
        "Releasing" => "RELEASING",
        "Blocked" => "BLOCKED",
        // A state this build does not know is not invented: the empty string is the contract's
        // "nothing to say", and the GUI shows no claim rather than a wrong one.
        _ => "",
    }
}

/// The success of an operation that has nothing else to report.
fn ok() -> ipc::OpResult {
    ipc::OpResult {
        ok: true,
        error_code: String::new(),
    }
}

/// The refusal of a request whose arguments cannot be read.
fn bad_request() -> ipc::OpResult {
    ipc::OpResult {
        ok: false,
        error_code: "BAD_REQUEST".to_owned(),
    }
}

fn clipboard_op_result(response: ctl::Response) -> ipc::OpResult {
    match response {
        ctl::Response::Error { code, detail } => {
            // A peer may supply the failure detail. Never forward arbitrary
            // peer text into the GUI log or an OS notification.
            let error_code = match (code.as_str(), detail.as_str()) {
                ("CLIPBOARD_SEND_FAILED", "peer is offline or untrusted") => {
                    "CLIPBOARD_TARGET_OFFLINE".into()
                }
                ("CLIPBOARD_SEND_FAILED", "history item not found") => "HISTORY_NOT_FOUND".into(),
                ("CLIPBOARD_SEND_FAILED", "clipboard is disabled") => "CLIPBOARD_DISABLED".into(),
                ("CLIPBOARD_SEND_FAILED", "clipboard transfer timed out") => {
                    "CLIPBOARD_SEND_TIMEOUT".into()
                }
                _ => code,
            };
            ipc::OpResult {
                ok: false,
                error_code,
            }
        }
        _ => ok(),
    }
}

/// A `ctl::Response` in `GuiFrame` terms: the code is the only thing a GUI acts on.
fn op_result(response: &ctl::Response) -> ipc::OpResult {
    match response {
        ctl::Response::Error { code, .. } => ipc::OpResult {
            ok: false,
            error_code: code.clone(),
        },
        _ => ok(),
    }
}

/// The `(revision, author)` base an `UpdateTopology` names.
///
/// An empty author is [`crate::layout::Pair::NONE`]: the document the GUI edited was the
/// empty first draft, which is what a fresh workspace starts from.
fn layout_base(revision: u64, author: &[u8]) -> crate::layout::Pair {
    match <[u8; 32]>::try_from(author) {
        Ok(bytes) => crate::layout::Pair::new(revision, geometry::NodeId::new(bytes)),
        Err(_) => crate::layout::Pair::NONE,
    }
}

/// One display of a member, as the editor sees it.
fn display_view(display: &protocol::wire::Display) -> ipc::DisplayView {
    let bounds = display.logical_bounds.unwrap_or_default();
    ipc::DisplayView {
        id: display.id.clone(),
        logical_x: bounds.x,
        logical_y: bounds.y,
        logical_w: bounds.width,
        logical_h: bounds.height,
        rotation_degrees: display.rotation_degrees,
        primary: display.primary,
        native_known: display.native_known,
        native_width: display
            .native_bounds
            .filter(|_| display.native_known)
            .map_or(0, |bounds| bounds.width.max(0.0) as u32),
        native_height: display
            .native_bounds
            .filter(|_| display.native_known)
            .map_or(0, |bounds| bounds.height.max(0.0) as u32),
        // `scale_x` is «positive finite logical -> native scale»; a zero would divide by zero in
        // the editor, so an unknown scale is 1.
        scale: if display.scale_x > 0.0 {
            display.scale_x
        } else {
            1.0
        },
        physical_size: display.physical_size.clone(),
    }
}

/// One link endpoint, as the editor sees it.
fn endpoint_view(endpoint: &protocol::wire::Endpoint) -> ipc::EndpointView {
    ipc::EndpointView {
        node_id: hex(&endpoint.node_id),
        display_id: endpoint.display_id.clone(),
        edge: match protocol::wire::Edge::try_from(endpoint.edge) {
            Ok(protocol::wire::Edge::Left) => "LEFT",
            Ok(protocol::wire::Edge::Right) => "RIGHT",
            Ok(protocol::wire::Edge::Top) => "TOP",
            Ok(protocol::wire::Edge::Bottom) => "BOTTOM",
            _ => "",
        }
        .to_owned(),
        segment_start: endpoint.segment_start,
        segment_end: endpoint.segment_end,
    }
}

/// Lower-case hex of a wire node id.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// The `NodeId` a 32-byte wire id names, when it is one.
fn node_id_of(bytes: &[u8]) -> Option<geometry::NodeId> {
    <[u8; 32]>::try_from(bytes).ok().map(geometry::NodeId::new)
}

/// What one paired ceremony leaves behind.
struct PairingCommit {
    /// The store to publish — already durable — or `None` when the write was refused.
    store: Option<identity::TrustStore>,
    /// What the `PairingAnswer`/`PairWith` waiter is told; `Ok` is a paired computer.
    verdict: pairing::Verdict,
    /// The status code the GUI shows, if any.
    status: Option<&'static str>,
}

impl PairingCommit {
    /// Whether the pairing itself is durable, independently of whether its link started.
    const fn is_paired(&self) -> bool {
        self.store.is_some()
    }
}

/// The `PairingResult` one finished ceremony pushes to the GUI.
///
/// `ceremony_id` is the local per-connection id the same GUI saw in `PairingPrompt` and sent
/// back in `PairingAnswer` — never the window's shared network `attempt_id`. `warning` is the
/// status code the commit produced, if any (`LINK_START` next to `PAIRED` means the trust
/// record is durable but the peer link did not start).
fn pairing_result_message(
    ceremony_id: pairing::CeremonyId,
    outcome: i32,
    peer_name: String,
    warning: Option<String>,
) -> ipc::PairingResult {
    ipc::PairingResult {
        outcome,
        peer_name,
        ceremony_id: ceremony_id.to_vec(),
        error_code: warning.unwrap_or_default(),
    }
}

/// Commits one paired ceremony: the durable trust record first, the live link second.
///
/// `start_link` is `LinkManager::add_peer` at the call site. Its failure is reported as its
/// own status and never rewrites the trust decision — both computers have already
/// committed, so a link that will not start must not read as "the pairing was cancelled".
/// A refused trust write leaves the caller's store and the disk exactly as they were.
async fn commit_paired_peer(
    trust: &identity::TrustStore,
    path: &std::path::Path,
    record: identity::TrustedPeer,
    start_link: impl Future<Output = Result<(), String>>,
) -> PairingCommit {
    let mut committed = trust.clone();
    committed.trust(record);
    if let Err(error) = committed.save(path) {
        tracing::warn!(%error, "cannot write the trust record");
        return PairingCommit {
            store: None,
            verdict: Err(("TRUST_WRITE".to_owned(), error.to_string())),
            status: Some("TRUST_WRITE"),
        };
    }
    let store = Some(committed);
    match start_link.await {
        Ok(()) => PairingCommit {
            store,
            verdict: Ok(()),
            status: None,
        },
        Err(error) => {
            tracing::warn!(%error, "cannot start the paired peer link");
            PairingCommit {
                store,
                verdict: Ok(()),
                status: Some("LINK_START"),
            }
        }
    }
}

/// How long an accepted `pair/1` connection may take to deliver its `PairHello`. The window
/// itself lasts two minutes; a dialer that completes TLS and then goes silent would otherwise
/// hold one of the three pending slots, a task and a socket until the window closes.
const OPENER_HELLO_TIMEOUT: Duration = Duration::from_secs(15);

fn opener_hello_timeout(window: &identity::PairingWindow, now_ms: u64) -> Duration {
    OPENER_HELLO_TIMEOUT.min(Duration::from_millis(
        window.deadline_ms().saturating_sub(now_ms),
    ))
}

/// `future` under `limit`; a timeout is an error like any other failure of the ceremony.
async fn within<T, E: std::fmt::Display>(
    limit: Duration,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(limit, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => {
            Err("the other computer did not complete the pairing handshake in time".to_owned())
        }
    }
}

#[cfg(test)]
mod portal_clipboard_tests {
    use super::*;

    #[tokio::test]
    async fn a_pause_is_not_consent_and_an_occupied_port_stays_paused_until_explicit_retry() {
        let mut fixture = super::super::test_support::build("clipboard-pause").await;
        let s = &mut fixture.session;
        s.clipboard_listen = "127.0.0.1:0".parse().unwrap();
        assert!(!Box::pin(s.set_clipboard(Sharing::Resume)).await.ok);
        assert!(!Box::pin(s.set_clipboard(Sharing::Pause(5))).await.ok);
        assert!(Box::pin(s.set_clipboard(Sharing::Save(true))).await.ok);
        assert!(!Box::pin(s.set_clipboard(Sharing::Pause(6))).await.ok);
        assert!(s.clipboard.is_some());
        let before = std::fs::read(s.paths.config_file()).unwrap();
        for minutes in [5, 15, 30] {
            assert!(Box::pin(s.set_clipboard(Sharing::Pause(minutes))).await.ok);
            let status = s.gui_status().await;
            assert_eq!(status.clipboard_pause_minutes, Some(minutes));
            assert!(!status.clipboard_enabled);
            let Some(ClipboardPause::Until(deadline)) = s.clipboard_pause else {
                panic!("missing deadline")
            };
            assert!(deadline <= s.now_ms() + u64::from(minutes) * 60_000);
            s.service_clipboard_pause(deadline - 1).await;
            assert!(s.clipboard.is_none());
            s.service_clipboard_pause(deadline).await;
            assert!(s.gui_status().await.clipboard_enabled);
        }
        assert!(Box::pin(s.set_clipboard(Sharing::Pause(5))).await.ok);
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        s.clipboard_listen = busy.local_addr().unwrap();
        s.service_clipboard_pause(u64::MAX).await;
        assert_eq!(s.gui_status().await.clipboard_pause_minutes, Some(0));
        assert!(s.clipboard.is_none());
        drop(busy);
        s.service_clipboard_pause(u64::MAX).await;
        assert!(
            s.clipboard.is_none(),
            "a failed resume needs a deliberate retry"
        );
        assert!(Box::pin(s.set_clipboard(Sharing::Resume)).await.ok);
        assert!(s.clipboard_pause.is_none());
        assert_eq!(std::fs::read(s.paths.config_file()).unwrap(), before);
        assert!(Box::pin(s.set_clipboard(Sharing::Pause(15))).await.ok);
        assert!(Box::pin(s.set_clipboard(Sharing::Save(false))).await.ok);
        assert!(!Box::pin(s.set_clipboard(Sharing::Resume)).await.ok);
        assert!(s.clipboard.is_none() && s.clipboard_pause.is_none());
        fixture.close().await;
    }

    #[tokio::test]
    async fn only_an_active_portal_reader_can_enable_unclassified_copies() {
        let mut fixture = super::super::test_support::build("clipboard-consent").await;
        let session = &mut fixture.session;
        session.capabilities.text_clipboard = true;
        assert_eq!(
            session.gui_status().await.allow_unclassified_portal_text,
            None
        );
        assert!(!session.set_portal_clipboard_text(true).await.ok);
        session.portal_policy_generation = Some(1);
        assert_eq!(
            session.gui_status().await.allow_unclassified_portal_text,
            Some(false)
        );
        assert_eq!(
            session.set_portal_clipboard_text(true).await.error_code,
            "CLIPBOARD_DISABLED"
        );
        let saved = config::Config::load(session.paths.config_file()).unwrap();
        assert!(!saved.clipboard.allow_unclassified_portal_text);
        fixture.close().await;
    }

    #[tokio::test]
    async fn queued_portal_chunks_cannot_replace_the_current_copy_after_revocation() {
        let mut fixture = super::super::test_support::build("clipboard-stale").await;
        let session = &mut fixture.session;
        session.clipboard_listen = "127.0.0.1:0".parse().unwrap();
        assert!(
            Box::pin(session.set_clipboard(Sharing::Save(true)))
                .await
                .ok
        );
        session.portal_policy_generation = Some(3);
        let item = crate::clipboard_routing::Item {
            origin: session.node_id,
            version: 7,
            hash: [1; 32],
        };
        session.clipboard_follow.routing.copy(item);
        let copy = |generation| ipc::AgentFrame {
            msg: Some(ipc::agent_frame::Msg::ClipboardChanged(
                ipc::ClipboardChanged {
                    portal_generation: generation,
                    origin_version: 8,
                    chunk_count: 1,
                    markers: vec!["portal_secret".into()],
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        session.on_agent_frame(copy(2)).await.unwrap();
        assert_eq!(session.clipboard_follow.routing.carried(), Some(item));
        session.on_agent_frame(copy(3)).await.unwrap();
        assert_eq!(session.clipboard_follow.routing.carried(), None);
        session.clipboard.take().unwrap().stop().await;
        fixture.close().await;
    }
}

#[cfg(test)]
mod opener_tests {
    use super::*;

    #[test]
    fn handshake_deadline_never_outlives_its_pairing_window() {
        let window = identity::PairingWindow::open(0, [1; 16]);
        assert_eq!(opener_hello_timeout(&window, 0), OPENER_HELLO_TIMEOUT);
        assert_eq!(
            opener_hello_timeout(&window, window.deadline_ms() - 1),
            Duration::from_millis(1)
        );
        assert_eq!(
            opener_hello_timeout(&window, window.deadline_ms()),
            Duration::ZERO
        );
    }

    /// Review R5': a silent dialer must fail the ceremony instead of holding its slot.
    #[tokio::test]
    async fn a_silent_dialer_times_out_instead_of_holding_its_slot() {
        let error = within::<(), String>(
            Duration::from_millis(50),
            std::future::pending::<Result<(), String>>(),
        )
        .await
        .expect_err("a handshake that never finishes is a failure");
        assert!(error.contains("in time"), "{error}");
        assert_eq!(
            within::<u8, String>(Duration::from_secs(1), async { Ok(7) }).await,
            Ok(7)
        );
    }
}

/// Stored layout membership is not transport membership: newly paired peers may
/// have no displays and therefore no node in the stored layout yet.
fn append_missing_members(
    members: &mut Vec<ipc::MemberTopology>,
    trust: &identity::TrustStore,
    displays: &std::collections::BTreeMap<NodeId, (u64, Vec<protocol::wire::Display>)>,
    online: &[NodeId],
) {
    for record in trust.peers.iter().filter(|record| record.is_active()) {
        let node_id = crate::command::node_id_hex(&record.node_id);
        if members.iter().any(|member| member.node_id == node_id) {
            continue;
        }
        members.push(ipc::MemberTopology {
            system_name: String::new(),
            app_version: String::new(),
            node_id,
            display_name: record.display_name.clone(),
            displays: displays
                .get(&record.node_id)
                .map(|(_, displays)| displays.iter().map(display_view).collect())
                .unwrap_or_default(),
            online: online.contains(&record.node_id),
        });
    }
}

#[cfg(test)]
mod presence_tests {
    use super::*;

    #[test]
    fn a_live_unlisted_peer_is_online_without_displays_in_either_direction() {
        for (local, peer) in [
            (NodeId::from([1; 32]), NodeId::from([2; 32])),
            (NodeId::from([2; 32]), NodeId::from([1; 32])),
        ] {
            let trust = identity::TrustStore {
                peers: vec![identity::TrustedPeer::paired(peer, "peer", None, 0)],
            };
            let mut members = vec![ipc::MemberTopology {
                node_id: crate::command::node_id_hex(&local),
                online: true,
                ..Default::default()
            }];
            append_missing_members(&mut members, &trust, &Default::default(), &[peer]);
            assert_eq!(members.len(), 2);
            assert!(members[1].online);
            assert!(members[1].displays.is_empty());
            append_missing_members(&mut members, &trust, &Default::default(), &[peer]);
            assert_eq!(members.len(), 2);
            members.pop();
            append_missing_members(&mut members, &trust, &Default::default(), &[]);
            assert!(!members[1].online);
        }
    }
}

/// The latency the single `Status` pair reports, out of every connected link's measurement.
///
/// `Status` has one `rtt_p95_us`/`rtt_jitter_us` pair and `MemberStatus` carries no latency of
/// its own, so the line speaks for the one link that matters:
///
/// * while focus is remote, the active lease's peer — that is the path the keystrokes take;
/// * otherwise the worst connected peer, by p95 and then by jitter, so a degraded link is not
///   hidden behind a healthy one (an average would hide exactly that).
///
/// A link with fewer than [`transport::rtt::MIN_SAMPLES`] answered pings is unknown: it never
/// overrides or wins against a known value, and when every link is unknown the result is the
/// zero pair the GUI draws as «—».
fn status_rtt(
    focus: fr::FocusState,
    lease_peer: Option<NodeId>,
    links: &[(NodeId, transport::rtt::RttSnapshot)],
) -> transport::rtt::RttSnapshot {
    if focus == fr::FocusState::Remote {
        if let Some(found) = lease_peer.and_then(|peer| {
            links
                .iter()
                .find(|(other, rtt)| *other == peer && rtt.is_known())
        }) {
            return found.1;
        }
    }
    links
        .iter()
        .filter(|(_, rtt)| rtt.is_known())
        .max_by_key(|(_, rtt)| (rtt.p95_us, rtt.jitter_us))
        .map_or_else(transport::rtt::RttSnapshot::default, |(_, rtt)| *rtt)
}

#[cfg(test)]
mod rtt_tests {
    use super::*;
    use transport::rtt::RttSnapshot;

    fn sampled(p95_us: u32, jitter_us: u32) -> RttSnapshot {
        RttSnapshot {
            p95_us,
            jitter_us,
            samples: 5,
        }
    }

    fn unknown() -> RttSnapshot {
        RttSnapshot {
            samples: 2,
            ..RttSnapshot::default()
        }
    }

    #[test]
    fn remote_focus_reports_the_active_lease_peer() {
        let active = NodeId::from([2; 32]);
        let links = [
            (active, sampled(4_000, 100)),
            (NodeId::from([3; 32]), sampled(40_000, 9_000)),
        ];
        assert_eq!(
            status_rtt(fr::FocusState::Remote, Some(active), &links),
            sampled(4_000, 100),
            "the path input actually takes, not the worst link"
        );
    }

    #[test]
    fn remote_focus_falls_back_to_the_worst_link_when_the_lease_peer_is_unknown() {
        let active = NodeId::from([2; 32]);
        let links = [
            (active, unknown()),
            (NodeId::from([3; 32]), sampled(40_000, 9_000)),
        ];
        assert_eq!(
            status_rtt(fr::FocusState::Remote, Some(active), &links),
            sampled(40_000, 9_000)
        );
        assert_eq!(
            status_rtt(fr::FocusState::Remote, Some(NodeId::from([9; 32])), &links),
            sampled(40_000, 9_000),
            "a peer with no live link cannot be reported"
        );
    }

    #[test]
    fn local_focus_reports_the_worst_connected_peer() {
        let links = [
            (NodeId::from([1; 32]), sampled(5_000, 200)),
            (NodeId::from([2; 32]), sampled(5_000, 900)),
            (NodeId::from([3; 32]), unknown()),
        ];
        // Equal p95: the jitterier link is the one worth showing.
        assert_eq!(
            status_rtt(fr::FocusState::Local, Some(NodeId::from([1; 32])), &links),
            sampled(5_000, 900)
        );
        // The lease peer is irrelevant while this node has the input.
        assert_eq!(
            status_rtt(fr::FocusState::Preparing, None, &links),
            sampled(5_000, 900)
        );
    }

    #[test]
    fn no_measurement_reports_the_unknown_pair() {
        assert_eq!(
            status_rtt(
                fr::FocusState::Remote,
                Some(NodeId::from([1; 32])),
                &[(NodeId::from([1; 32]), unknown())]
            ),
            RttSnapshot::default()
        );
        assert_eq!(
            status_rtt(fr::FocusState::Local, None, &[]),
            RttSnapshot::default()
        );
    }
}

#[cfg(test)]
mod unpair_tests {
    use super::pairing_maybe_removed;
    use std::time::Duration;

    #[test]
    fn fallback_requires_a_long_explicit_rejection_and_an_offline_peer() {
        assert!(
            !pairing_maybe_removed(false, None),
            "network failure is not evidence"
        );
        assert!(!pairing_maybe_removed(
            false,
            Some(Duration::from_secs(299))
        ));
        assert!(pairing_maybe_removed(false, Some(Duration::from_secs(300))));
        assert!(!pairing_maybe_removed(true, Some(Duration::from_secs(600))));
    }
}

#[cfg(test)]
mod pairing_commit_tests {
    use super::commit_paired_peer;
    use identity::atomic::LoadResult;
    use identity::{TrustStore, TrustedPeer};

    fn temp_root(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "bifrost-core-pairing-trust-{}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temporary directory");
        root
    }

    fn record(marker: u8) -> TrustedPeer {
        TrustedPeer::paired(
            geometry::NodeId::new([marker; 32]),
            "LAPTOP",
            None,
            1_700_000_000_000,
        )
    }

    fn reload(path: &std::path::Path) -> TrustStore {
        match TrustStore::load(path).expect("reload the trust store") {
            LoadResult::Loaded(store) | LoadResult::Recovered { value: store, .. } => store,
            other => panic!("a committed store must load, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_durable_pairing_survives_a_link_that_will_not_start() {
        let root = temp_root("link-closed");
        let path = root.join("trust.toml");
        let peer = record(7);
        // The same shape `manager.add_peer` fails with once the manager's channel is gone.
        let commit = commit_paired_peer(&TrustStore::new(), &path, peer.clone(), async {
            Err("the link manager is not running".to_owned())
        })
        .await;
        assert!(
            commit.is_paired(),
            "a durable pairing is not a failed pairing"
        );
        assert!(
            commit.verdict.is_ok(),
            "the waiter hears success, not a rolled-back ceremony"
        );
        assert_eq!(
            commit.status,
            Some("LINK_START"),
            "the link problem is its own status"
        );
        assert!(
            reload(&path).is_trusted(&peer.node_id),
            "the disk trusts the peer a restart would remember"
        );
        assert!(commit
            .store
            .expect("the committed store")
            .is_trusted(&peer.node_id));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_durable_pairing_with_a_live_link_reports_no_status() {
        let root = temp_root("link-ok");
        let path = root.join("trust.toml");
        let peer = record(6);
        let commit =
            commit_paired_peer(&TrustStore::new(), &path, peer.clone(), async { Ok(()) }).await;
        assert!(commit.is_paired());
        assert_eq!(commit.status, None);
        assert!(reload(&path).is_trusted(&peer.node_id));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_refused_write_leaves_memory_and_the_previous_disk_trust_untouched() {
        let root = temp_root("write-refused");
        let path = root.join("trust.toml");
        let earlier = record(1);
        let first =
            commit_paired_peer(&TrustStore::new(), &path, earlier.clone(), async { Ok(()) }).await;
        assert!(first.is_paired(), "the earlier pairing is durable");
        let memory = first.store.expect("the earlier committed store");

        // Block the atomic writer's own temporary file, not a different path: a directory
        // where `<trust>.tmp` must go makes the save fail on every platform.
        std::fs::create_dir_all(path.with_extension("toml.tmp")).expect("blocker directory");
        let peer = record(8);
        let refused = commit_paired_peer(&memory, &path, peer.clone(), async { Ok(()) }).await;
        assert!(!refused.is_paired(), "nothing was written");
        assert_eq!(refused.status, Some("TRUST_WRITE"));
        assert!(matches!(&refused.verdict, Err((code, _)) if code.as_str() == "TRUST_WRITE"));
        assert!(refused.store.is_none());
        assert!(
            !memory.is_trusted(&peer.node_id) && memory.len() == 1,
            "memory keeps exactly the trust the disk has"
        );
        let disk = reload(&path);
        assert!(
            disk.is_trusted(&earlier.node_id) && !disk.is_trusted(&peer.node_id),
            "the previous durable trust is intact"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod pairing_result_tests {
    use super::{ipc, pairing_result_message, Msg};

    #[test]
    fn the_pushed_result_carries_the_local_ceremony_and_its_warning() {
        let ceremony_id = [0x2a; 16];
        assert_eq!(
            ipc::PairingOutcome::Failed as i32,
            3,
            "the outcome enum is unchanged"
        );
        for (outcome, warning, expected) in [
            (ipc::PairingOutcome::Paired, None, ""),
            (
                ipc::PairingOutcome::Paired,
                Some("LINK_START"),
                "LINK_START",
            ),
        ] {
            let message = pairing_result_message(
                ceremony_id,
                outcome as i32,
                "LAPTOP".to_owned(),
                warning.map(|code| code.to_owned()),
            );
            assert_eq!(message.outcome, outcome as i32);
            assert_eq!(message.peer_name, "LAPTOP");
            assert_eq!(message.ceremony_id, ceremony_id.to_vec());
            assert_eq!(message.error_code, expected);
            assert_eq!(
                protocol::validate::ceremony_id(&message.ceremony_id),
                Ok(()),
                "the core always sends the exact local ceremony id"
            );

            // The real push path the loop uses: request_id 0, event fan-out.
            let (events, mut pushed) = tokio::sync::broadcast::channel(4);
            crate::gui::Server::publish(&events, Msg::PairingResult(message.clone()));
            let (request_id, pushed_message) = pushed.try_recv().expect("the event is pushed");
            assert_eq!(request_id, 0, "an event answers no request");
            match pushed_message {
                Msg::PairingResult(received) => assert_eq!(received, message),
                other => panic!("unexpected push: {:?}", std::mem::discriminant(&other)),
            }

            // The bytes the GUI decodes, through the authoritative IPC frame.
            let frame = ipc::GuiFrame {
                seq: 1,
                request_id: 0,
                msg: Some(Msg::PairingResult(message.clone())),
            };
            let bytes = protocol::encode_message(protocol::Channel::Ipc, &frame).expect("encode");
            let decoded = protocol::decode_message::<ipc::GuiFrame>(protocol::Channel::Ipc, &bytes)
                .expect("decode")
                .expect("frame");
            let Some(Msg::PairingResult(decoded)) = decoded.msg else {
                panic!("a PairingResult stays a PairingResult");
            };
            assert_eq!(decoded, message);
        }

        // A refused trust write is a Failed outcome with its own code, still correlated.
        let refused = pairing_result_message(
            ceremony_id,
            ipc::PairingOutcome::Failed as i32,
            String::new(),
            Some("TRUST_WRITE".to_owned()),
        );
        assert_eq!(refused.error_code, "TRUST_WRITE");
        assert_eq!(refused.ceremony_id, ceremony_id.to_vec());
    }

    #[test]
    fn an_older_core_pushes_an_uncorrelated_result_a_gui_must_accept() {
        // Protobuf defaults from a core that predates the fields: no id, no code.
        let legacy = ipc::PairingResult {
            outcome: ipc::PairingOutcome::Paired as i32,
            ..Default::default()
        };
        assert_eq!(protocol::validate::ceremony_id(&legacy.ceremony_id), Ok(()));
        assert!(legacy.error_code.is_empty());
    }
}

#[cfg(test)]
mod pairing_publication_tests {
    use super::{ipc, pairing, Msg};
    use crate::session::test_support;
    use geometry::NodeId;
    use identity::atomic::LoadResult;
    use identity::{SasCode, TrustStore};

    fn paired(node: NodeId) -> identity::PairedPeer {
        identity::PairedPeer {
            node_id: node,
            display_name: "LAPTOP".to_owned(),
            sas: SasCode::from_exporter_bytes([0x11; identity::EXPORTER_BYTES]),
            fingerprint: identity::fingerprint(&node),
        }
    }

    /// The pushed frame a GUI sees after one finished pairing, skipping the status pushes.
    fn pairing_result(
        events: &mut tokio::sync::broadcast::Receiver<crate::gui::Outgoing>,
    ) -> ipc::PairingResult {
        loop {
            let (request_id, message) = events.try_recv().expect("a pushed frame");
            assert_eq!(request_id, 0, "an event answers no request");
            if let Msg::PairingResult(result) = message {
                return result;
            }
        }
    }

    /// A durable pairing whose link could not start is still `Paired`, carries the ceremony
    /// id and the warning, and clears the tombstone of a peer that was forgotten before.
    #[tokio::test]
    async fn a_durable_pairing_clears_the_tombstone_and_reports_the_link_warning() {
        let mut fixture = test_support::build_coordinator("pairing-durable").await;
        let peer = NodeId::new([0x21; 32]);
        crate::topology::forget_node(&mut fixture.session.layout, peer);
        assert!(crate::topology::is_forgotten(
            &fixture.session.layout,
            &peer
        ));

        let (ceremony_id, _answer, _cancelled) = fixture.session.pairing.begin();
        fixture
            .session
            .on_pairing_event(pairing::Event::Finished {
                ceremony_id,
                outcome: pairing::Outcome::Paired(Box::new(paired(peer))),
            })
            .await;

        let result = pairing_result(&mut fixture.events);
        assert_eq!(result.outcome, ipc::PairingOutcome::Paired as i32);
        assert_eq!(result.peer_name, "LAPTOP");
        assert_eq!(
            result.ceremony_id,
            ceremony_id.to_vec(),
            "the local ceremony"
        );
        assert_eq!(
            result.error_code, "LINK_START",
            "the closed manager is a link warning, not a failed pairing"
        );

        assert!(
            fixture.reload_trust().is_trusted(&peer),
            "the record a restart would load trusts the peer"
        );
        assert!(
            !crate::topology::is_forgotten(&fixture.session.layout, &peer),
            "the tombstone does not outlive its trust"
        );
        // The canonical install path applied the edit: the applied pair and the document on
        // disk agree, with no stale revision/author copied over them.
        let applied = fixture.session.layout_state.applied();
        assert!(applied.revision > 0, "the rejoin produced a revision");
        assert_eq!(
            applied.author,
            Some(fixture.identity.node_id()),
            "the editor authored the applied revision"
        );
        let _ = fixture.session.persistence.flush();
        let stored = config::Config::load(fixture.session.paths.config_file())
            .expect("the fixture keeps a valid configuration");
        assert_eq!(stored.topology.revision, applied.revision);
        assert_eq!(
            stored.topology.author,
            crate::command::node_id_hex(&fixture.identity.node_id())
        );
        fixture.close().await;
    }

    #[tokio::test]
    async fn editing_requires_a_reachable_coordinator_even_before_the_first_claim() {
        let mut unowned = test_support::build("gui-no-owner").await;
        assert!(!unowned.session.gui_status().await.layout_editable);
        unowned.close().await;
        let mut local = test_support::build_coordinator("gui-local-owner").await;
        assert!(local.session.gui_status().await.layout_editable);
        local.session.layout_editing_disabled = Some("newer layout pending".into());
        assert!(!local.session.gui_status().await.layout_editable);
        local.close().await;
    }

    /// Unowned by default: without a coordinator the exclusion survives and the rejoin is
    /// queued, never erased.
    #[tokio::test]
    async fn a_rejoin_without_a_coordinator_keeps_the_exclusion_and_queues_the_edit() {
        let mut fixture = test_support::build("pairing-unowned").await;
        let peer = NodeId::new([0x23; 32]);
        crate::topology::forget_node(&mut fixture.session.layout, peer);
        assert!(crate::topology::is_forgotten(
            &fixture.session.layout,
            &peer
        ));

        let (ceremony_id, _answer, _cancelled) = fixture.session.pairing.begin();
        fixture
            .session
            .on_pairing_event(pairing::Event::Finished {
                ceremony_id,
                outcome: pairing::Outcome::Paired(Box::new(paired(peer))),
            })
            .await;

        let result = pairing_result(&mut fixture.events);
        assert_eq!(result.outcome, ipc::PairingOutcome::Paired as i32);
        assert_eq!(result.ceremony_id, ceremony_id.to_vec());
        assert!(
            fixture.reload_trust().is_trusted(&peer),
            "the trust record is durable regardless of the coordinator"
        );
        assert!(
            crate::topology::is_forgotten(&fixture.session.layout, &peer),
            "no coordinator must not erase the applied exclusion"
        );
        assert!(
            fixture.session.layout_state.pending().is_some(),
            "the rejoin is kept as a pending edit instead"
        );
        fixture.close().await;
    }

    /// A refused trust write is not a pairing: nothing is durable and nothing is trusted.
    #[tokio::test]
    async fn a_refused_trust_write_reports_failed_and_trusts_nobody() {
        let mut fixture = test_support::build("sp09-refused").await;
        let trust_path = fixture.trust_path();
        // Block the atomic writer's own temporary file: a directory where `<trust>.tmp` goes.
        std::fs::create_dir_all(trust_path.with_extension("toml.tmp")).expect("blocker directory");
        let peer = NodeId::new([0x22; 32]);

        let (ceremony_id, _answer, _cancelled) = fixture.session.pairing.begin();
        fixture
            .session
            .on_pairing_event(pairing::Event::Finished {
                ceremony_id,
                outcome: pairing::Outcome::Paired(Box::new(paired(peer))),
            })
            .await;

        let result = pairing_result(&mut fixture.events);
        assert_eq!(result.outcome, ipc::PairingOutcome::Failed as i32);
        assert_eq!(result.error_code, "TRUST_WRITE");
        assert_eq!(result.ceremony_id, ceremony_id.to_vec());
        assert!(!fixture.session.trust.is_trusted(&peer));
        assert!(matches!(
            TrustStore::load(&trust_path),
            Ok(LoadResult::Missing)
        ));
        fixture.close().await;
    }
}
