//! Fixtures shared by the window's tests: a view model with no window and no core.
//!
//! Every value here is a `GuiFrame` the core could really send — the tests are about what the
//! window does with them, not about a made-up shape of the contract.

#![allow(dead_code)]

use bifrost_gui::view_model::{CoreEndpoint, LocalConfig, ViewModel};
use protocol::ipc;
use protocol::ipc::gui_frame::Msg;
use protocol::ipc::GuiFrame;

/// The node id of «this computer» in the fixtures.
pub const SELF_NODE: &str = "aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11aa11";
/// The node id of the other computer in the fixtures.
pub const PEER_NODE: &str = "bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22bb22";

/// A window that knows where the core is and nothing else.
pub fn view() -> ViewModel {
    ViewModel::new(
        CoreEndpoint::Ready {
            description: r"\\.\pipe\bifrost-S-1-5-21-0-0-0-1001".to_owned(),
        },
        LocalConfig {
            display_name: "Workstation".to_owned(),
            ..LocalConfig::default()
        },
    )
}

pub fn networks(ips: &[&str]) -> Vec<config::Candidate> {
    ips.iter()
        .enumerate()
        .map(|(i, ip)| config::Candidate {
            index: i as u32 + 1,
            name: format!("LAN {}", i + 1),
            adapter_id: Some(format!("adapter-{i}")),
            address: ip.parse().unwrap(),
            prefix_len: 24,
            is_up: true,
            has_default_route: i == 0,
        })
        .collect()
}

/// Explicit isolated GUI storage for profile persistence tests.
pub struct ProfileDir(pub std::path::PathBuf);
impl ProfileDir {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bifrost-profiles-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    pub fn open(&self) -> ViewModel {
        let config = LocalConfig {
            paths: Some(config::Paths::new(&self.0, &self.0, &self.0, None)),
            ..Default::default()
        };
        let mut vm = ViewModel::new(view().endpoint, config);
        vm.apply(event(Msg::Status(status_with("LOCAL"))));
        vm.apply(event(Msg::TopologyDoc(two_node_doc(7))));
        vm
    }
}
impl Drop for ProfileDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A frame carrying one message; `request_id` is 0 for events, as the contract says.
pub fn event(msg: Msg) -> GuiFrame {
    GuiFrame {
        seq: 1,
        request_id: 0,
        msg: Some(msg),
    }
}

/// A frame answering the request `request_id` named.
pub fn answer(request_id: u64, msg: Msg) -> GuiFrame {
    GuiFrame {
        seq: 2,
        request_id,
        msg: Some(msg),
    }
}

/// A `Status` of two members with this computer owning input.
pub fn status_with(focus: &str) -> ipc::Status {
    ipc::Status {
        role: "owner".to_owned(),
        focus: focus.to_owned(),
        active_peer: if focus == "REMOTE" {
            "linux-box".to_owned()
        } else {
            String::new()
        },
        active_peer_node_id: if focus == "REMOTE" {
            PEER_NODE.to_owned()
        } else {
            String::new()
        },
        connected: true,
        clipboard_enabled: true,
        clipboard_policy: "follow".to_owned(),
        clipboard_settle_ms: 700,
        clipboard_images: false,
        clipboard_images_supported: true,
        allow_unclassified_portal_text: None,
        features: vec![
            ipc::GuiFeature::Rename as i32,
            ipc::GuiFeature::Alignment as i32,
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
        ],
        keyboard: Some(ipc::KeyboardPreference {
            mode: "independent".into(),
            locks: false,
        }),
        keyboard_available: true,
        keyboard_locks_available: false,
        files_enabled: false,
        file_transfer: None,
        file_clipboard: true,
        app_edges: vec![],
        link_review: None,
        workday: None,
        local_listener: None,
        platform_support: None,
        activity_available: true,
        follow_activity: false,
        discovery_enabled: true,
        accept_pairing_requests: true,
        discovered_peers: Vec::new(),
        edge_effects: true,
        hide_remote_cursor: true,
        emergency_hotkey: "Ctrl+Alt+Shift+F12".to_owned(),
        hotkeys: config::HotkeyBindings::default()
            .iter()
            .map(|(action, chord)| ipc::HotkeyBinding {
                action: action.ipc() as i32,
                chord: chord.to_owned(),
                available: true,
                detail: String::new(),
            })
            .collect(),
        rtt_p95_us: 0,
        rtt_jitter_us: 0,
        last_error_code: String::new(),
        backend: "platform-win".to_owned(),
        capabilities_unavailable: vec!["RECEIVER_TAKEOVER".to_owned()],
        portal_state: String::new(),
        agent_degraded_reason: String::new(),
        agent_restart_circuit_open: false,
        transition_disabled_reason: String::new(),
        is_owner: true,
        local_node_id: SELF_NODE.to_owned(),
        owner_node_id: SELF_NODE.to_owned(),
        owner_serial: 7,
        allow_remote_update: true,
        update_nodes: Vec::new(),
        update_notice: String::new(),
        pending_unpairs: Vec::new(),
        unpair_notice: String::new(),
        unpair_notice_id: 0,
        edge_pause_minutes: 0,
        clipboard_pause_minutes: None,
        game_guard_signals: None,
        game_guard_mode: "auto".into(),
        game_guard_reason: String::new(),
        game_guard_last_app: String::new(),
        game_guard_block_apps: Vec::new(),
        game_guard_allow_apps: Vec::new(),
        members: vec![
            ipc::MemberStatus {
                platform_support: None,
                app_version: String::new(),
                remote_update: false,
                pairing_maybe_removed: false,
                clipboard_enabled: None,
                pointer_profile: Some(config::PointerProfile::default().into()),
                editing_shortcuts: None,
                editing_conflict: false,
                link_review: false,
                pointer_trial_s: 0,
                files_enabled: false,
                node_id: SELF_NODE.to_owned(),
                display_name: "Workstation".to_owned(),
                online: true,
                is_owner: true,
                link_state: "READY".to_owned(),
            },
            ipc::MemberStatus {
                platform_support: None,
                app_version: String::new(),
                remote_update: false,
                pairing_maybe_removed: false,
                clipboard_enabled: None,
                pointer_profile: Some(config::PointerProfile::default().into()),
                editing_shortcuts: None,
                editing_conflict: false,
                link_review: false,
                pointer_trial_s: 0,
                files_enabled: false,
                node_id: PEER_NODE.to_owned(),
                display_name: "linux-box".to_owned(),
                online: true,
                is_owner: false,
                link_state: "READY".to_owned(),
            },
        ],
        layout_revision: 7,
        layout_author: SELF_NODE.to_owned(),
        layout_pending_edits: 0,
        layout_editable: true,
        active_layout: if focus == "REMOTE" {
            "ru".to_owned()
        } else {
            String::new()
        },
    }
}

/// A document with this computer's screen and the other computer's laptop panel.
pub fn two_node_doc(revision: u64) -> ipc::TopologyDoc {
    ipc::TopologyDoc {
        revision,
        author_node_id: SELF_NODE.to_owned(),
        forgotten_node_ids: Vec::new(),
        members: vec![
            ipc::MemberTopology {
                app_version: String::new(),
                node_id: SELF_NODE.to_owned(),
                display_name: "Workstation".to_owned(),
                system_name: String::new(),
                online: true,
                displays: vec![display("\\\\.\\DISPLAY1", 0.0, 0.0, 1920.0, 1080.0, true)],
            },
            ipc::MemberTopology {
                app_version: String::new(),
                node_id: PEER_NODE.to_owned(),
                display_name: "linux-box".to_owned(),
                system_name: String::new(),
                online: true,
                displays: vec![display("eDP-1", 0.0, 0.0, 1600.0, 900.0, false)],
            },
        ],
        links: Vec::new(),
        ..Default::default()
    }
}

/// One display of a member.
fn display(id: &str, x: f64, y: f64, w: f64, h: f64, primary: bool) -> ipc::DisplayView {
    ipc::DisplayView {
        id: id.to_owned(),
        native_width: w as u32,
        native_height: h as u32,
        logical_x: x,
        logical_y: y,
        logical_w: w,
        logical_h: h,
        rotation_degrees: 0,
        primary,
        native_known: primary,
        scale: 1.0,
        ..Default::default()
    }
}

/// A prompt with the six-digit code of ADR-010.
pub fn pairing_prompt() -> ipc::PairingPrompt {
    ipc::PairingPrompt {
        attempt_id: vec![0x42; 16],
        peer_name: "linux-box".to_owned(),
        sas_code: "482913".to_owned(),
        local_fingerprint: "A1:B2:C3".to_owned(),
        peer_fingerprint: "D4:E5:F6".to_owned(),
        sas_ceremony_version: 1,
    }
}

/// The attempted id of [`pairing_prompt`].
pub fn attempt_id() -> Vec<u8> {
    vec![0x42; 16]
}
