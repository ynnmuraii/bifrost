//! Offscreen PNGs of the window: the main screen in both themes and every modal.
//!
//! ```text
//! cargo run -p bifrost-gui --example shots
//! ```
//! Pass `--root DIR --output DIR` (or `--live` for the user's default endpoint) to
//! snapshot a real core over IPC instead. This mode only queries state; it never
//! starts a core, applies a layout or sends a pairing decision. Both modes render
//! offscreen and never open a desktop window.
//! Add `--check-release` to live mode to fetch official release metadata read-only
//! for version badges; the IPC-reported versions remain untouched.
//!
//! Mock mode writes `polish-<state>-<theme>-<width>x<height>.png` at 1920×1080,
//! 1745×1091 and 1280×720, including every modal, appearance and disconnected states.
//! `--prefix NAME` overrides the prefix; `--zoom PCT` sets the real-mode zoom picture.
//! Rendering is offscreen through egui_kittest/wgpu and requires a working GPU adapter.
//! `--placement` writes only the owner placement sequence (before, preview, accepted)
//! at 1745×1091 in RU/EN and light/dark, using mocks and real move/drop actions.
//! `--gap-links` writes owner, dragged-paddle and vertical-gap views at 1745×1091
//! in RU/EN and light/dark, using only mocked topology and real layout actions.
//! `--metadata` writes only the map at 1745×1091 in RU/EN and light/dark, with the
//! member OS names and the native display resolutions the map now labels.
//! `--discovery` writes two discovered computers and the empty pairing dock in RU/EN,
//! light/dark, at 1745×1091 and 1280×720. The discovered entries are mock announcements.
//! `--phantoms` writes horizontal/vertical two-computer layouts with one/two discovered
//! peers, their action popup and the hidden dock, in RU/EN and light/dark at both sizes.
//! Its default output is `docs/work/phantom-shots`; `--output DIR` overrides it.
//! `--phantom-animation` captures deterministic shimmer phases and hover variants.
//! `--clipboard-routing` writes the open history destination menu, success/failure toasts,
//! and both Settings policies in RU/EN and light/dark at all three standard sizes.
//! These fixtures seed UI state directly and never synthesize desktop input.
//! `--map-edges-physical` writes auto/manual/unknown sizing, disabled bridges,
//! display/bridge properties, the bridge menu and resize preview/saved states in
//! RU/EN and light/dark at 1745×1091 and 900×640. Representative sliver geometry
//! arrives through persisted protobuf metadata; sizing uses the normal editor actions.
//! `--shot-filter properties,bridge-menu` regenerates only the affected popup scenes.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use bifrost_gui::egui;
use bifrost_gui::gui_settings::{Look, Theme};
use bifrost_gui::ui::{self, Env, UiState};
use bifrost_gui::view_model::{
    self, Action, Bridge, CliArgs, CoreEndpoint, LocalConfig, Modal, ServiceStart, ViewModel,
    SERVICE_START_TIMEOUT,
};
use egui_kittest::Harness;
use protocol::ipc;
use protocol::ipc::gui_frame::Msg;
use protocol::ipc::GuiFrame;
use protocol::wire;

const OUT_DIR: &str = "target/ui-shots";
const SIZES: [[u32; 2]; 3] = [[1920, 1080], [1745, 1091], [1280, 720]];

/// Node ids are 64 hex digits; the mockup's names are given a recognisable prefix.
static WORKSTATION: LazyLock<String> = LazyLock::new(|| format!("{:0<64}", "aa11aa11"));
static LAPTOP: LazyLock<String> = LazyLock::new(|| format!("{:0<64}", "7f3a91c20b6ed4a8"));
static HTPC: LazyLock<String> = LazyLock::new(|| format!("{:0<64}", "c04e5b175b17"));

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let option = |name: &str| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    let dir = option("--output").map_or_else(|| PathBuf::from(OUT_DIR), PathBuf::from);
    if args.iter().any(|arg| arg == "--pair-requests") {
        if let Err(error) = std::fs::create_dir_all(&dir) {
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
        let filter = option("--shot-filter");
        if filter.is_none() {
            let executable = match std::env::current_exe() {
                Ok(executable) => executable,
                Err(error) => {
                    eprintln!("{error}");
                    return std::process::ExitCode::FAILURE;
                }
            };
            // Match the animation captures: release GPU devices between small batches.
            for lang in ["ru", "en"] {
                for theme in ["light", "dark"] {
                    let status = std::process::Command::new(&executable)
                        .arg("--pair-requests")
                        .arg("--output")
                        .arg(&dir)
                        .arg("--shot-filter")
                        .arg(format!("{lang}-{theme}"))
                        .status();
                    match status {
                        Ok(status) if status.success() => {}
                        result => {
                            eprintln!("Pairing request capture failed: {result:?}");
                            return std::process::ExitCode::FAILURE;
                        }
                    }
                }
            }
            return std::process::ExitCode::SUCCESS;
        }
        for (theme, theme_tag) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
            for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
                let scenario = format!("{lang_tag}-{theme_tag}");
                if filter
                    .as_deref()
                    .is_some_and(|filter| !scenario.contains(filter))
                {
                    continue;
                }
                for state in ["prompt", "waiting", "declined", "settings"] {
                    let mut view = phantom_mockup(theme, lang, false);
                    view.pairing = Default::default();
                    view.modal = (state == "settings").then_some(Modal::Settings);
                    view.pairing.expanded = state != "settings";
                    if let Some(status) = &mut view.status {
                        status.accept_pairing_requests = true;
                    }
                    if state == "prompt" {
                        view.incoming_pair_request = Some(ipc::IncomingPairingRequest {
                            requester_node_id: vec![0xdd; 32],
                            display_name: "STUDIO-PC".into(),
                            system_name: "Windows 11".into(),
                            fingerprint: ["dddd"; 16].join(" "),
                            seconds_remaining: 60,
                        });
                    } else if state != "settings" {
                        view.outgoing_pair_request = Some(ipc::OutgoingPairingRequest {
                            node_id: "dd".repeat(32),
                            display_name: "STUDIO-PC".into(),
                            state: if state == "waiting" {
                                "waiting"
                            } else {
                                "declined"
                            }
                            .into(),
                        });
                    }
                    let file = dir.join(format!("pair-request-{state}-{lang_tag}-{theme_tag}.png"));
                    if let Err(error) = shoot(view, &file, [1745, 1091], false) {
                        eprintln!("{error}");
                        return std::process::ExitCode::FAILURE;
                    }
                    println!("{}", file.display());
                }
            }
        }
        return std::process::ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--game-guard") {
        if let Err(error) = std::fs::create_dir_all(&dir) {
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
        for (theme, theme_tag) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
            for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
                for (state, modal) in [("map", None), ("settings", Some(Modal::Settings))] {
                    let mut view = mockup(theme, modal, lang);
                    view.settings.game_guard_apps_open = modal == Some(Modal::Settings);
                    if let Some(status) = &mut view.status {
                        status.focus = "LOCAL".into();
                        status.local_node_id = WORKSTATION.to_owned();
                        status.game_guard_mode = "auto".into();
                        status.game_guard_reason = "fullscreen".into();
                        status.game_guard_last_app = "example-game.exe".into();
                        status.game_guard_block_apps = vec!["example-game.exe".into()];
                        status.game_guard_allow_apps = vec!["example-player.exe".into()];
                        status.game_guard_signals = Some(ipc::GameGuardSignals {
                            available: true,
                            fullscreen: true,
                            app: "example-game.exe".into(),
                            ..Default::default()
                        });
                    }
                    let file = dir.join(format!("game-guard-{state}-{lang_tag}-{theme_tag}.png"));
                    if let Err(error) = shoot(view, &file, [1745, 1091], false) {
                        eprintln!("{error}");
                        return std::process::ExitCode::FAILURE;
                    }
                    println!("{}", file.display());
                }
            }
        }
        return std::process::ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--phantom-animation") {
        let dir = option("--output").map_or_else(
            || PathBuf::from("docs/work/phantom-anim-shots"),
            PathBuf::from,
        );
        return phantom_animation_shots(&dir, option("--shot-filter").as_deref());
    }
    if args.iter().any(|arg| arg == "--phantoms") {
        let dir = option("--output")
            .map_or_else(|| PathBuf::from("docs/work/phantom-shots"), PathBuf::from);
        return phantom_shots(&dir);
    }
    if args.iter().any(|arg| arg == "--discovery") {
        return discovery_shots(&dir);
    }
    if args.iter().any(|arg| arg == "--updates") {
        return update_shots(&dir);
    }
    if args.iter().any(|arg| arg == "--clipboard-routing") {
        return clipboard_routing_shots(&dir);
    }
    if args.iter().any(|arg| arg == "--metadata") {
        if let Err(error) = std::fs::create_dir_all(&dir) {
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
        for (theme, theme_tag) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
            for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
                let file = dir.join(format!("metadata-{lang_tag}-{theme_tag}.png"));
                if let Err(error) = shoot(mockup(theme, None, lang), &file, [1745, 1091], false) {
                    eprintln!("{error}");
                    return std::process::ExitCode::FAILURE;
                }
                println!("{}", file.display());
            }
        }
        return std::process::ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--map-edges-physical") {
        return map_edges_physical_shots(
            &dir,
            option("--prefix")
                .as_deref()
                .unwrap_or("map-edges-physical"),
            option("--shot-filter").as_deref(),
        );
    }
    if args.iter().any(|arg| arg == "--gap-links") {
        return gap_link_shots(&dir, option("--prefix").as_deref().unwrap_or("gap-links"));
    }
    if args.iter().any(|arg| arg == "--placement") {
        return placement_shots(&dir, option("--prefix").as_deref().unwrap_or("placement"));
    }
    let filter = option("--shot-filter");
    let real = args.iter().any(|arg| arg == "--live" || arg == "--root");
    let prefix =
        option("--prefix").unwrap_or_else(|| if real { "real" } else { "polish" }.to_owned());
    let lang = match option("--lang").as_deref() {
        Some("en") => ui_text::Lang::En,
        _ => ui_text::Lang::Ru,
    };
    let zoom = option("--zoom")
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(150)
        .clamp(70, 300);
    let ascii = args.iter().any(|arg| arg == "--ascii");
    let check_release = args.iter().any(|arg| arg == "--check-release");
    let snapshot = if real {
        match real_snapshot(CliArgs::parse(args)) {
            Ok(mut view) => {
                if check_release {
                    match bifrost_gui::updater::check() {
                        Ok(release) => {
                            println!("release_source=GitHub tag={}", release.tag_name);
                            match bifrost_gui::updater::offer(
                                &release,
                                protocol::app_version(),
                                None,
                                true,
                            ) {
                                Ok(true) => {
                                    view.update =
                                        bifrost_gui::updater::State::Available(release.clone())
                                }
                                Ok(false) => view.update = bifrost_gui::updater::State::Current,
                                Err(error) => {
                                    eprintln!("cannot compare release version: {error}");
                                    return std::process::ExitCode::FAILURE;
                                }
                            }
                            view.checked_release = Some(release);
                        }
                        Err(error) => {
                            eprintln!("cannot check release: {error}");
                            return std::process::ExitCode::FAILURE;
                        }
                    }
                }
                Some(view)
            }
            Err(error) => {
                eprintln!("cannot snapshot core: {error}");
                return std::process::ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    if let Err(error) = std::fs::create_dir_all(&dir) {
        eprintln!("cannot create {}: {error}", dir.display());
        return std::process::ExitCode::FAILURE;
    }
    let mut written = 0usize;
    for theme in [Theme::Light, Theme::Dark] {
        let tag = if theme == Theme::Light {
            "light"
        } else {
            "dark"
        };
        let mut states = Vec::new();
        if let Some(snapshot) = &snapshot {
            let mut view = snapshot.clone();
            view.look.language = lang;
            view.look.theme = theme;
            if ascii {
                view.look.link_style = bifrost_gui::gui_settings::LinkStyle::Ascii;
            }
            view.modal = None;
            states.push((format!("{prefix}-main-{tag}"), view.clone()));
            let mut zoomed = view.clone();
            zoomed.look.zoom_percent = zoom;
            states.push((format!("{prefix}-zoom-{tag}"), zoomed));
            if let Some(owner) = with_owner_left_peer(&view) {
                states.push((format!("{prefix}-owner150-{tag}"), owner.clone()));
                let mut owner100 = owner;
                owner100.look.zoom_percent = 100;
                states.push((format!("{prefix}-owner100-{tag}"), owner100));
            }
            states.push((format!("{prefix}-window-{tag}"), with_window(view.clone())));
            if let Some(stacked) = with_vertical_peer(&view) {
                states.push((format!("{prefix}-vertical-{tag}"), stacked));
            }
            for modal in Modal::ALL {
                view.modal = Some(modal);
                states.push((
                    format!("{prefix}-modal-{}-{tag}", modal_name(modal)),
                    view.clone(),
                ));
            }
        } else {
            states.push((format!("{prefix}-main-{tag}"), mockup(theme, None, lang)));
            let mut workday = mockup(theme, Some(Modal::Diag), lang);
            workday.status.as_mut().unwrap().workday = Some(ipc::WorkdayReport {
                revision: 3,
                running: true,
                minutes: 265,
                crossings: 143,
                unwanted: 1,
                stuck: 0,
            });
            states.push((format!("{prefix}-workday-{tag}"), workday));
            for incoming in [true, false] {
                use view_model::web_links::Edit;
                let mut links = mockup(theme, Some(Modal::Clip), lang);
                let _ = links.take_outgoing();
                let mut status = links.status.take().unwrap();
                status.focus = "LOCAL".into();
                status.members[1].clipboard_enabled = Some(true);
                if incoming {
                    status.link_review = Some(ipc::LinkReview {
                        entry_id: 1,
                        peer_node_id: view_model::node_id_bytes(&LAPTOP),
                    });
                }
                links.apply(event(Msg::Status(status)));
                links.local(&Action::WebLink(if incoming {
                    Edit::ReviewReceived
                } else {
                    Edit::Inspect {
                        entry: 1,
                        peer: LAPTOP.clone(),
                    }
                }));
                let (request_id, _) = links.take_outgoing().pop().expect("link review");
                links.apply(ipc::GuiFrame {
                    request_id,
                    msg: Some(Msg::ClipboardHistoryItem(ipc::ClipboardHistoryItem {
                        id: 1,
                        text: "https://example.org/workspace/meeting/notes?view=desktop#devices"
                            .into(),
                        chunk_count: 1,
                        ..Default::default()
                    })),
                    ..Default::default()
                });
                let direction = if incoming { "receive" } else { "send" };
                states.push((format!("{prefix}-link-{direction}-{tag}"), links));
            }
            let mut shortcuts = mockup(theme, Some(Modal::Keys), lang);
            shortcuts.settings.editing_peer = Some(LAPTOP.clone());
            if let Some(s) = &mut shortcuts.status {
                s.members[1].editing_shortcuts = Some(
                    config::shortcuts::Rules {
                        paste: config::shortcuts::Direction::AddShift,
                        redo: config::shortcuts::Direction::RemoveShift,
                        ..Default::default()
                    }
                    .into(),
                );
            }
            states.push((format!("{prefix}-shortcuts-{tag}"), shortcuts));
            let mut apps = mockup(theme, Some(Modal::Settings), lang);
            apps.settings.game_guard_apps_open = true;
            if let Some(s) = apps.status.as_mut() {
                s.game_guard_signals = Some(ipc::GameGuardSignals {
                    available: true,
                    ..Default::default()
                });
                s.game_guard_last_app = "studio.exe".into();
                s.app_edges = vec![
                    ipc::AppEdge {
                        app: "editor.exe".into(),
                        mode: "smart".into(),
                    },
                    ipc::AppEdge {
                        app: "studio.exe".into(),
                        mode: "blocked".into(),
                    },
                ];
            }
            states.push((format!("{prefix}-app-edges-{tag}"), apps));
            if filter.as_ref().is_none_or(|f| f.contains("profile")) {
                let (offer, preview) = profile_views(theme, lang);
                states.push((format!("{prefix}-profile-offer-{tag}"), offer));
                states.push((format!("{prefix}-profile-preview-{tag}"), preview));
            }
            for vertical in [false, true] {
                let mut align = mockup(theme, None, lang);
                let mut status = align.status.take().unwrap();
                status.focus = "LOCAL".into();
                status.active_peer.clear();
                status.active_peer_node_id.clear();
                align.apply(event(Msg::Status(status)));
                let mut doc = ipc::TopologyDoc {
                    revision: align.editor.revision + 1,
                    author_node_id: WORKSTATION.to_owned(),
                    ..Default::default()
                };
                for (id, name, size, dims) in [
                    (
                        &*WORKSTATION,
                        "WORKSTATION",
                        "DISPLAY1",
                        (2560.0, 1440.0, 27.0),
                    ),
                    (&*LAPTOP, "LAPTOP", "eDP-1", (1920.0, 1080.0, 16.0)),
                ] {
                    let mut monitor = display(size, 0.0, 0.0, dims.0, dims.1, true, true);
                    let height = dims.2 * 25.4 / (16.0_f64 / 9.0).hypot(1.0);
                    monitor.physical_size = Some(wire::PhysicalSize {
                        width_mm: height * 16.0 / 9.0,
                        height_mm: height,
                        source: "edid".into(),
                    });
                    doc.members.push(ipc::MemberTopology {
                        node_id: id.clone(),
                        display_name: name.into(),
                        online: true,
                        displays: vec![monitor],
                        ..Default::default()
                    });
                }
                doc.links.push(ipc::LinkView {
                    id: "desk".into(),
                    from: auto(&WORKSTATION, if vertical { "BOTTOM" } else { "RIGHT" }),
                    to: auto(&LAPTOP, if vertical { "TOP" } else { "LEFT" }),
                    bidirectional: true,
                    active: true,
                    ..Default::default()
                });
                align.apply(event(Msg::TopologyDoc(doc)));
                if !vertical {
                    use view_model::setup::{Guide, Page};
                    let mut setup = align.clone();
                    setup.editor = Default::default();
                    let mut fresh = setup.status.clone().unwrap();
                    fresh.members.clear();
                    fresh.connected = false;
                    fresh.discovered_peers = vec![ipc::DiscoveredPeer {
                        node_id: LAPTOP.to_owned(),
                        display_name: "LAPTOP".into(),
                        system_name: "Linux".into(),
                        address: "192.168.1.24:47901".into(),
                        supports_pairing_requests: true,
                        ..Default::default()
                    }];
                    setup.apply(event(Msg::Status(fresh)));
                    setup.pairing.expanded = true;
                    setup.pairing.guide = Some(Box::default());
                    states.push((format!("{prefix}-guide-find-{tag}"), setup.clone()));
                    let mut waiting = setup.clone();
                    let status = waiting.status.as_mut().unwrap();
                    status.connected = false;
                    status.discovered_peers.clear();
                    status.local_listener = Some(ipc::LocalListener {
                        waiting_for_adapter: true,
                        follows_profile: true,
                        ..Default::default()
                    });
                    states.push((format!("{prefix}-guide-network-{tag}"), waiting));
                    setup.apply(event(Msg::PairingPrompt(ipc::PairingPrompt {
                        attempt_id: vec![7; 16],
                        sas_code: "482913".into(),
                        peer_name: "LAPTOP".into(),
                        peer_fingerprint: LAPTOP.to_owned(),
                        sas_ceremony_version: 1,
                        ..Default::default()
                    })));
                    states.push((format!("{prefix}-guide-confirm-{tag}"), setup));
                    for (step, page) in [
                        ("place", Page::Place),
                        (
                            "return",
                            Page::Check {
                                id: 1,
                                side: view_model::Side::Left,
                                stage: ipc::TrialStage::Away,
                                until: std::time::Instant::now()
                                    + std::time::Duration::from_secs(60),
                            },
                        ),
                        ("finish", Page::Done(view_model::Side::Top)),
                    ] {
                        let mut view = align.clone();
                        if matches!(
                            page,
                            Page::Check {
                                stage: ipc::TrialStage::Away,
                                ..
                            }
                        ) {
                            let status = view.status.as_mut().unwrap();
                            status.focus = "REMOTE".into();
                            status.active_peer = "LAPTOP".into();
                            status.active_peer_node_id = LAPTOP.to_owned();
                        }
                        view.pairing.guide = Some(Box::new(Guide {
                            peer: LAPTOP.to_owned(),
                            page,
                        }));
                        states.push((format!("{prefix}-guide-{step}-{tag}"), view));
                    }
                }
                use view_model::alignment::Edit;
                align.local(&Action::Align(Edit::Open("desk".into())));
                align.local(&Action::Align(Edit::Mark(0, 0.73)));
                align.local(&Action::Align(Edit::Mark(1, 0.32)));
                let axis = if vertical { "stacked" } else { "side" };
                states.push((format!("{prefix}-align-{axis}-{tag}"), align));
            }
            let mut conflict = mockup(theme, Some(Modal::Clip), lang);
            conflict.status.as_mut().unwrap().local_listener = Some(ipc::LocalListener {
                address: "192.168.1.10".into(),
                port: 47901,
                clipboard_waiting: true,
                ..Default::default()
            });
            states.push((format!("{prefix}-clip-waiting-{tag}"), conflict));
            let mut stopped = mockup(theme, Some(Modal::Clip), lang);
            let status = stopped.status.as_mut().unwrap();
            status.clipboard_enabled = false;
            status.clipboard_pause_minutes = Some(15);
            states.push((format!("{prefix}-clip-pause-{tag}"), stopped));
            let mut paused = mockup(theme, Some(Modal::Settings), lang);
            paused.status.as_mut().unwrap().edge_pause_minutes = 14;
            states.push((format!("{prefix}-paused-{tag}"), paused));
            let mut lost = mockup(theme, Some(Modal::Settings), lang);
            lost.local(&Action::SelectLanAddress("192.168.1.24".into()));
            lost.settings.lan.replace(Vec::new());
            states.push((format!("{prefix}-lan-lost-{tag}"), lost));
            let mut edge = mockup(theme, None, lang);
            edge.editor.links[0].policy = Some(
                config::edge::Policy {
                    corners: true,
                    window_controls: true,
                    taskbar: Some(config::Edge::Bottom),
                    ..config::edge::Policy::from_dwell(300)
                }
                .into(),
            );
            states.push((format!("{prefix}-edge-policy-{tag}"), edge));
            let mut pointer = mockup(theme, None, lang);
            pointer.local(&Action::EditPointer {
                peer: LAPTOP.to_owned(),
                profile: config::PointerProfile {
                    motion_percent: 140,
                    match_distance: true,
                    ..Default::default()
                },
            });
            pointer
                .status
                .as_mut()
                .unwrap()
                .members
                .iter_mut()
                .find(|m| m.node_id == *LAPTOP)
                .unwrap()
                .pointer_trial_s = 32;
            states.push((format!("{prefix}-pointer-{tag}"), pointer));
            let mut rename = mockup(theme, None, lang);
            rename.local(&Action::EditName(Some("WORKSTATION".into())));
            states.push((format!("{prefix}-rename-{tag}"), rename));
            states.push((
                format!("{prefix}-inspector-{tag}"),
                mockup(theme, None, lang),
            ));
            let mut restricted = mockup(theme, Some(Modal::Settings), lang);
            restricted.settings.tray_warning = Some(ui_text::Key::TrayMissing);
            restricted.update = bifrost_gui::updater::State::Unavailable(
                bifrost_desktop::update::UNSUPPORTED.into(),
            );
            states.push((format!("{prefix}-no-tray-{tag}"), restricted));
            states.push((
                format!("{prefix}-main-window-{tag}"),
                with_window(mockup(theme, None, lang)),
            ));
            let mut appearance = mockup(theme, None, lang);
            appearance.appearance_open = true;
            states.push((format!("{prefix}-appearance-{tag}"), appearance));
            let mut pairing = mockup(theme, None, lang);
            pairing.apply(event(Msg::PairingPrompt(ipc::PairingPrompt {
                attempt_id: vec![7; 16],
                peer_name: "LAPTOP".to_owned(),
                sas_code: "482913".to_owned(),
                local_fingerprint: "2C19 E07B 5A3F 8D61 …".to_owned(),
                peer_fingerprint: "7F3A 91C2 0B6E D4A8 …".to_owned(),
                sas_ceremony_version: 1,
            })));
            pairing.pairing.details = true;
            states.push((format!("{prefix}-pairing-{tag}"), pairing));
            let mut offline = mockup(theme, None, lang);
            offline.on_disconnected("Служба недоступна — автономный снимок".to_owned());
            states.push((format!("{prefix}-offline-{tag}"), offline));
            // The banner's two other states: a start in flight, and a start that failed.
            let mut starting = mockup(theme, None, lang);
            starting.on_disconnected("Служба недоступна — автономный снимок".to_owned());
            starting.settings.service.start = ServiceStart::Starting {
                since: Instant::now(),
            };
            states.push((format!("{prefix}-offline-starting-{tag}"), starting));
            let mut failed = mockup(theme, None, lang);
            failed.on_disconnected("Служба недоступна — автономный снимок".to_owned());
            failed.settings.service.start = ServiceStart::Failed {
                reason: ui_text::fill_named(
                    lang,
                    ui_text::Key::TheServiceDidNotAnswerInSeconds,
                    &[("seconds", &SERVICE_START_TIMEOUT.as_secs())],
                ),
            };
            states.push((format!("{prefix}-offline-failed-{tag}"), failed));
            for (name, phase) in [
                ("review", None),
                ("incoming", Some(ipc::FilePhase::Incoming)),
                ("transfer", Some(ipc::FilePhase::Receiving)),
                ("saved", Some(ipc::FilePhase::Saved)),
            ] {
                let mut vm = mockup(theme, Some(Modal::Files), lang);
                let s = vm.status.as_mut().unwrap();
                s.files_enabled = true;
                s.file_transfer = phase.map(|p| ipc::FileTransfer {
                    handle: vec![4; 16],
                    name: "Project notes (3).pdf".into(),
                    peer_node_id: LAPTOP.clone(),
                    size: 6220000,
                    processed: 2900000,
                    incoming: true,
                    phase: p as i32,
                    ..Default::default()
                });
                if phase.is_none() {
                    vm.settings.files.peer = Some(LAPTOP.clone());
                    vm.settings.files.path = std::env::temp_dir()
                        .join("Project notes (3).pdf")
                        .to_str()
                        .unwrap()
                        .into();
                }
                states.push((format!("{prefix}-files-{name}-{tag}"), vm));
            }
            for modal in Modal::ALL {
                states.push((
                    format!("{prefix}-modal-{}-{tag}", modal_name(modal)),
                    mockup(theme, Some(modal), lang),
                ));
            }
        }
        for (name, state) in states {
            // The main screen is shot as a live window — the field simulating, the ribbon of
            // «ASCII-изолиния» flowing — and the rest as they are when nothing moves.
            let live = name.ends_with(&format!("main-{tag}"));
            for size in SIZES.into_iter().chain([[960, 720], [760, 520]]) {
                let filename = format!("{name}-{}x{}.png", size[0], size[1]);
                if filter
                    .as_ref()
                    .is_some_and(|needle| !filename.contains(needle))
                {
                    continue;
                }
                let file = dir.join(filename);
                let selection = if name.ends_with(&format!("edge-policy-{tag}")) {
                    state
                        .map_model()
                        .links
                        .into_iter()
                        .find(|l| l.id == "link-0")
                        .map(|l| MapShotSelection::Bridge(l.bridge_id))
                } else if state.settings.pointer.is_some() {
                    Some(MapShotSelection::Display(LAPTOP.to_owned(), "eDP-1".into()))
                } else {
                    (name.ends_with(&format!("inspector-{tag}"))
                        || state.settings.rename_draft.is_some())
                    .then(|| MapShotSelection::Display(WORKSTATION.to_owned(), "DISPLAY1".into()))
                };
                match shoot_frame(
                    state.clone(),
                    &file,
                    size,
                    live,
                    None,
                    None,
                    None,
                    None,
                    selection,
                ) {
                    Ok(()) => {
                        println!("{}", file.display());
                        written += 1;
                    }
                    Err(why) => {
                        eprintln!("cannot render {}: {why}", file.display());
                        return std::process::ExitCode::FAILURE;
                    }
                }
            }
        }
    }
    println!("{written} pictures in {}", dir.display());
    std::process::ExitCode::SUCCESS
}

fn clipboard_routing_shots(dir: &Path) -> std::process::ExitCode {
    if let Err(error) = std::fs::create_dir_all(dir) {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for theme in [Theme::Light, Theme::Dark] {
            let theme_tag = if theme == Theme::Light {
                "light"
            } else {
                "dark"
            };
            for scene in [
                "send-menu",
                "sent",
                "failed",
                "policy-follow",
                "policy-broadcast",
                "images-on",
                "portal-restricted",
                "portal-allowed",
            ] {
                let settings = scene.starts_with("policy-");
                let mut vm = mockup(
                    theme,
                    Some(if settings {
                        Modal::Settings
                    } else {
                        Modal::Clip
                    }),
                    lang,
                );
                vm.pairing.prompt = None;
                if let Some(status) = vm.status.as_mut() {
                    status.local_node_id = WORKSTATION.to_owned();
                    status.clipboard_policy = if scene == "policy-broadcast" {
                        "broadcast"
                    } else {
                        "follow"
                    }
                    .to_owned();
                    status.clipboard_settle_ms = 700;
                    status.clipboard_images = scene == "images-on";
                    if scene.starts_with("portal-") {
                        status.backend = "platform-wayland".to_owned();
                        status.clipboard_images_supported = false;
                        status.allow_unclassified_portal_text = Some(scene == "portal-allowed");
                    }
                }
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                for entry in &mut vm.clipboard_history {
                    entry.time_unix_ms = now_ms.saturating_sub(120_000);
                }
                if matches!(scene, "sent" | "failed") {
                    let id = vm.begin_clipboard_send(&LAPTOP, Instant::now());
                    vm.apply(GuiFrame {
                        request_id: id,
                        ..event(Msg::OpResult(ipc::OpResult {
                            ok: scene == "sent",
                            error_code: "offline".to_owned(),
                        }))
                    });
                }
                for size in SIZES {
                    let file = dir.join(format!(
                        "clipboard-routing-{}-{theme_tag}-{scene}-{}x{}.png",
                        lang.code(),
                        size[0],
                        size[1],
                    ));
                    let menu = (scene == "send-menu").then_some(3);
                    if let Err(error) =
                        shoot_with_paddle(vm.clone(), &file, size, false, None, menu, None)
                    {
                        eprintln!("cannot render {}: {error}", file.display());
                        return std::process::ExitCode::FAILURE;
                    }
                    println!("{}", file.display());
                }
            }
        }
    }
    std::process::ExitCode::SUCCESS
}

fn update_shots(dir: &Path) -> std::process::ExitCode {
    use bifrost_gui::updater::{Release, State};
    if let Err(error) = std::fs::create_dir_all(dir) {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }
    let release = Release {
        tag_name: "v0.1.7".into(),
        name: Some("Bifrost 0.1.7".into()),
        body: Some("- Improved reliability and keyboard sharing.\n- Downloads are verified before replacing the binary.\n- Configuration and paired computers are preserved.\n- Additional fixes and improvements in this release.".into()),
        html_url: bifrost_gui::updater::RELEASES.into(),
        assets: Vec::new(),
        draft: false,
        prerelease: false,
    };
    for (theme_tag, theme) in [("light", Theme::Light), ("dark", Theme::Dark)] {
        for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
            for (state_tag, state) in [
                ("current", State::Current),
                ("checking", State::Checking),
                (
                    "unsupported",
                    State::Unavailable(bifrost_desktop::update::UNSUPPORTED.into()),
                ),
                ("managed", State::Unavailable("package-managed:deb".into())),
                ("available", State::Available(release.clone())),
                (
                    "error",
                    State::Error("GitHub: HTTP 403 (rate limit)".into()),
                ),
                ("startup", State::Available(release.clone())),
                ("badge", State::Available(release.clone())),
                ("badge-live-like", State::Available(release.clone())),
                ("badge-horizontal", State::Available(release.clone())),
                ("badge-vertical", State::Available(release.clone())),
                ("progress", State::Available(release.clone())),
                ("results", State::Available(release.clone())),
                ("confirmation", State::Available(release.clone())),
            ] {
                let mut view = mockup(theme, Some(Modal::Settings), lang);
                view.update = state;
                view.checked_release = Some(release.clone());
                if matches!(state_tag, "badge" | "progress" | "results") {
                    view.app_versions.insert(LAPTOP.to_owned(), "0.1.5".into());
                    view.app_versions
                        .insert(WORKSTATION.to_owned(), "0.1.6".into());
                    if state_tag == "badge" {
                        view.modal = None;
                    } else if let Some(status) = view.status.as_mut() {
                        status.allow_remote_update = true;
                        status.update_notice = "remote-update\tLAPTOP\t0.1.7\t".into();
                        let states = if state_tag == "progress" {
                            ["pending", "downloading", "restarting"]
                        } else {
                            ["done", "refused", "unreachable"]
                        };
                        status.update_nodes = [
                            (WORKSTATION.to_owned(), "WORKSTATION"),
                            (LAPTOP.to_owned(), "LAPTOP"),
                            (HTPC.to_owned(), "HTPC"),
                        ]
                        .into_iter()
                        .zip(states)
                        .map(|((node_id, name), state)| ipc::NodeUpdate {
                            node_id,
                            display_name: name.into(),
                            target_version: "0.1.7".into(),
                            status: state.into(),
                            detail: if state == "refused" {
                                "Remote updates disabled".into()
                            } else {
                                String::new()
                            },
                        })
                        .collect();
                    }
                }
                if matches!(
                    state_tag,
                    "badge-live-like" | "badge-horizontal" | "badge-vertical"
                ) {
                    // Replay the live monitor shapes and names, with a hypothetical newer release.
                    let vertical = state_tag == "badge-vertical";
                    let horizontal = state_tag == "badge-horizontal";
                    view.modal = None;
                    view.look.zoom_percent = 175;
                    view.apply(event(Msg::TopologyDoc(ipc::TopologyDoc {
                        revision: 15,
                        author_node_id: WORKSTATION.to_owned(),
                        members: vec![
                            ipc::MemberTopology {
                                node_id: WORKSTATION.to_owned(),
                                display_name: "WORKSTATION".into(),
                                system_name: "Windows 11".into(),
                                app_version: "0.1.6".into(),
                                online: true,
                                displays: if vertical {
                                    vec![display("DISPLAY1", 0.0, 0.0, 1920.0, 1080.0, true, true)]
                                } else {
                                    vec![
                                        display("DISPLAY1", 0.0, 247.0, 1920.0, 1080.0, true, true),
                                        display(
                                            "DISPLAY2", 1920.0, 0.0, 1080.0, 1920.0, false, true,
                                        ),
                                    ]
                                },
                            },
                            ipc::MemberTopology {
                                node_id: LAPTOP.to_owned(),
                                display_name: "LAPTOP".into(),
                                system_name: "CachyOS".into(),
                                app_version: "0.1.5".into(),
                                online: true,
                                displays: vec![display(
                                    "eDP-1", 0.0, 0.0, 1745.0, 1091.0, true, true,
                                )],
                            },
                        ],
                        links: vec![ipc::LinkView {
                            id: "update-reference".into(),
                            from: auto(&WORKSTATION, if horizontal { "RIGHT" } else { "BOTTOM" }),
                            to: auto(&LAPTOP, if horizontal { "LEFT" } else { "TOP" }),
                            bidirectional: true,
                            active: true,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })));
                    if let Some(status) = view.status.as_mut() {
                        status.members.retain(|member| member.node_id != *HTPC);
                        status.rtt_p95_us = 12_000;
                    }
                    view.app_versions.insert(LAPTOP.to_owned(), "0.1.5".into());
                    view.app_versions
                        .insert(WORKSTATION.to_owned(), "0.1.6".into());
                }
                if state_tag == "startup" {
                    view.modal = None;
                    view.update_notice = true;
                }
                if state_tag == "confirmation" {
                    view.update_confirm = true;
                    view.update_all_confirm = true;
                }
                let file = dir.join(format!("update-{state_tag}-{lang_tag}-{theme_tag}.png"));
                if let Err(error) = shoot(view, &file, [1745, 1091], false) {
                    eprintln!("{error}");
                    return std::process::ExitCode::FAILURE;
                }
                println!("{}", file.display());
            }
        }
    }
    std::process::ExitCode::SUCCESS
}

/// Deterministic offscreen alternative to pointer dragging: the same model operations
/// as the map, followed by a mocked core acknowledgment of the actual submitted links.
fn placement_shots(dir: &Path, prefix: &str) -> std::process::ExitCode {
    let render = || -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
            for (theme_tag, theme) in [("light", Theme::Light), ("dark", Theme::Dark)] {
                let mut vm = mockup(theme, None, lang);
                let mut doc = ipc::TopologyDoc {
                    revision: 15,
                    author_node_id: WORKSTATION.to_owned(),
                    forgotten_node_ids: Vec::new(),
                    members: vec![
                        ipc::MemberTopology {
                            app_version: String::new(),
                            node_id: WORKSTATION.to_owned(),
                            display_name: "WORKSTATION".to_owned(),
                            system_name: "Windows 11".to_owned(),
                            online: true,
                            displays: vec![
                                display("DISPLAY2", 0.0, 240.0, 1920.0, 1080.0, false, true),
                                display("DISPLAY1", 1920.0, 0.0, 1080.0, 1920.0, true, true),
                            ],
                        },
                        ipc::MemberTopology {
                            app_version: String::new(),
                            node_id: LAPTOP.to_owned(),
                            display_name: "LAPTOP".to_owned(),
                            system_name: "CachyOS".to_owned(),
                            online: true,
                            displays: vec![display("eDP-1", 0.0, 0.0, 1745.0, 1091.0, true, true)],
                        },
                    ],
                    links: Vec::new(),
                    ..Default::default()
                };
                vm.apply(event(Msg::TopologyDoc(doc.clone())));
                let owner = vm
                    .editor
                    .nodes
                    .iter()
                    .position(|n| n.node_id == *WORKSTATION)
                    .ok_or("missing mock workstation")?;
                let laptop = vm
                    .editor
                    .nodes
                    .iter()
                    .position(|n| n.node_id == *LAPTOP)
                    .ok_or("missing mock laptop")?;
                let scale = vm.editor.scale;
                let origin = bifrost_gui::map::Pt::new(80.0, 35.0);
                let target =
                    bifrost_gui::map::Pt::new(origin.x + 3000.0 * scale, origin.y + 1000.0 * scale);
                vm.editor.placement[owner] = origin;
                vm.editor.placement[laptop] = bifrost_gui::map::Pt::new(target.x + 45.0, target.y);
                vm.editor.baseline.clone_from(&vm.editor.placement);
                let save = |state: &ViewModel, phase: &str| -> Result<(), String> {
                    let file = dir.join(format!(
                        "{prefix}-{phase}-{lang_tag}-{theme_tag}-1745x1091.png"
                    ));
                    shoot(state.clone(), &file, [1745, 1091], false)?;
                    println!("{}", file.display());
                    Ok(())
                };
                save(&vm, "before")?;
                vm.move_node(&LAPTOP, target.x + 2.0, target.y);
                save(&vm, "preview")?;
                vm.local(&Action::DropNode(LAPTOP.to_owned()));
                let sent = vm
                    .editor
                    .save
                    .sent
                    .clone()
                    .ok_or("placement drop did not submit contacts")?;
                if sent.links.is_empty() {
                    return Err("placement drop submitted no concrete contacts".to_owned());
                }
                let endpoint = |end: &config::EndpointConfig| ipc::EndpointView {
                    node_id: if end.display == "eDP-1" {
                        LAPTOP.to_owned()
                    } else {
                        WORKSTATION.to_owned()
                    },
                    display_id: end.display.clone(),
                    edge: format!("{:?}", end.edge).to_uppercase(),
                    segment_start: end.start,
                    segment_end: end.end,
                };
                doc.links = sent
                    .links
                    .iter()
                    .map(|link| ipc::LinkView {
                        id: link.id.clone(),
                        from: Some(endpoint(&link.from)),
                        to: Some(endpoint(&link.to)),
                        bidirectional: link.bidirectional,
                        active: true,
                        inactive_reason: String::new(),
                        auto_displays: Vec::new(),
                        ..Default::default()
                    })
                    .collect();
                vm.apply(GuiFrame {
                    request_id: sent.request_id,
                    ..event(Msg::OpResult(ipc::OpResult {
                        ok: true,
                        ..Default::default()
                    }))
                });
                doc.revision += 1;
                vm.apply(event(Msg::TopologyDoc(doc)));
                save(&vm, "accepted")?;
            }
        }
        Ok(())
    };
    match render() {
        Ok(()) => {
            println!("12 pictures in {}", dir.display());
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot render placement sequence: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Metadata is delivered as an IPC snapshot; no native input or core mutation.
fn map_edges_physical_shots(
    dir: &Path,
    prefix: &str,
    filter: Option<&str>,
) -> std::process::ExitCode {
    let render = || -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
            for (theme_tag, theme) in [("light", Theme::Light), ("dark", Theme::Dark)] {
                for phase in [
                    "auto",
                    "manual",
                    "unknown",
                    "disabled",
                    "display-properties",
                    "auto-properties",
                    "unknown-properties",
                    "resize-preview",
                    "resize-saved",
                    "bridge-properties",
                    "bridge-menu",
                ] {
                    if filter
                        .is_some_and(|filter| !filter.split(',').any(|part| phase.contains(part)))
                    {
                        continue;
                    }
                    let mut vm = mockup(theme, None, lang);
                    vm.look.link_style = bifrost_gui::gui_settings::LinkStyle::Ascii;
                    vm.look.zoom_percent = 100;
                    vm.look.pan_x = 0;
                    vm.look.pan_y = 0;
                    vm.pairing.expanded = false;
                    vm.pairing.prompt = None;
                    vm.pairing.details = false;
                    if let Some(status) = vm.status.as_mut() {
                        status.members.retain(|member| member.node_id != *HTPC);
                        status.focus = "LOCAL".into();
                    }
                    let manual = matches!(phase, "manual" | "display-properties");
                    let disabled = phase == "disabled";
                    let mut laptop = display("03", 0.0, 0.0, 1745.0, 1091.0, true, true);
                    laptop.scale = 1.1;
                    if !matches!(phase, "unknown" | "unknown-properties") {
                        laptop.physical_size = Some(wire::PhysicalSize {
                            width_mm: 301.6,
                            height_mm: 188.5,
                            source: "edid".into(),
                        });
                    }
                    let map_display =
                        |node: &str, id: &str, x, y, width, height, mode, diagonal| {
                            wire::DisplayMap {
                                node_id: node.to_owned(),
                                display_id: id.to_owned(),
                                rect: Some(wire::Rect {
                                    x,
                                    y,
                                    width,
                                    height,
                                }),
                                size_mode: mode,
                                diagonal_inches: diagonal,
                            }
                        };
                    let endpoint = |node: &str, id: &str, edge| wire::BridgeEndpoint {
                        node_id: node.to_owned(),
                        display_id: id.to_owned(),
                        edge,
                    };
                    let link_endpoint = |node: &str, id: &str, edge: &str, start, end| {
                        Some(ipc::EndpointView {
                            node_id: node.to_owned(),
                            display_id: id.to_owned(),
                            edge: edge.to_owned(),
                            segment_start: start,
                            segment_end: end,
                        })
                    };
                    vm.apply(event(Msg::TopologyDoc(ipc::TopologyDoc {
                        revision: 17,
                        author_node_id: WORKSTATION.to_owned(),
                        members: vec![
                            ipc::MemberTopology {
                                node_id: WORKSTATION.to_owned(),
                                display_name: "PC".into(),
                                system_name: "Windows 11".into(),
                                online: true,
                                displays: vec![
                                    display("01", 0.0, 420.0, 1920.0, 1080.0, false, true),
                                    display("02", 1920.0, 0.0, 1080.0, 1920.0, true, true),
                                ],
                                ..Default::default()
                            },
                            ipc::MemberTopology {
                                node_id: LAPTOP.to_owned(),
                                display_name: "LAPTOP".into(),
                                system_name: "CachyOS".into(),
                                online: true,
                                displays: vec![laptop],
                                ..Default::default()
                            },
                        ],
                        links: vec![
                            ipc::LinkView {
                                id: "physical-main".into(),
                                from: link_endpoint(&WORKSTATION, "01", "LEFT", 0.0, 1071.0),
                                to: link_endpoint(&LAPTOP, "03", "RIGHT", 20.0, 1091.0),
                                bidirectional: true,
                                active: !disabled,
                                disabled,
                                ..Default::default()
                            },
                            ipc::LinkView {
                                id: "physical-short".into(),
                                from: link_endpoint(&LAPTOP, "03", "RIGHT", 0.0, 20.0),
                                to: link_endpoint(&WORKSTATION, "02", "LEFT", 400.0, 420.0),
                                bidirectional: true,
                                disabled: true,
                                short_candidate: true,
                                ..Default::default()
                            },
                        ],
                        map: Some(wire::MapDocument {
                            displays: vec![
                                map_display(&WORKSTATION, "01", 0.0, 31.5, 144.0, 81.0, 0, None),
                                map_display(&WORKSTATION, "02", 144.0, 0.0, 81.0, 144.0, 0, None),
                                map_display(
                                    &LAPTOP,
                                    "03",
                                    -138.075,
                                    30.0,
                                    130.875,
                                    81.825,
                                    if manual { 2 } else { 1 },
                                    manual.then_some(14.0),
                                ),
                            ],
                            bridges: vec![
                                wire::BridgeRule {
                                    a: Some(endpoint(&WORKSTATION, "01", 1)),
                                    b: Some(endpoint(&LAPTOP, "03", 2)),
                                    decision: i32::from(disabled),
                                },
                                wire::BridgeRule {
                                    a: Some(endpoint(&LAPTOP, "03", 2)),
                                    b: Some(endpoint(&WORKSTATION, "02", 1)),
                                    decision: 1,
                                },
                            ],
                        }),
                        ..Default::default()
                    })));
                    if matches!(
                        phase,
                        "auto" | "auto-properties" | "unknown" | "unknown-properties"
                    ) {
                        vm.local(&Action::ResetDisplaySize {
                            node_id: LAPTOP.to_owned(),
                            display_id: "03".into(),
                        });
                    } else if manual {
                        vm.local(&Action::SetDisplayDiagonal {
                            node_id: LAPTOP.to_owned(),
                            display_id: "03".into(),
                            inches: 14.0,
                        });
                    } else if matches!(phase, "resize-preview" | "resize-saved") {
                        vm.local(&Action::ResizeDisplay {
                            node_id: LAPTOP.to_owned(),
                            display_id: "03".into(),
                            width: 110.0,
                        });
                        if phase == "resize-saved" {
                            vm.local(&Action::DropDisplayResize);
                        }
                    }
                    for size in [[1745, 1091], [900, 640]] {
                        let file = dir.join(format!(
                            "{prefix}-{phase}-{lang_tag}-{theme_tag}-{}x{}.png",
                            size[0], size[1]
                        ));
                        let selection = match phase {
                            "display-properties" | "auto-properties" | "unknown-properties" => {
                                Some(MapShotSelection::Display(LAPTOP.to_owned(), "03".into()))
                            }
                            "resize-preview" => Some(MapShotSelection::Resize),
                            "bridge-menu" => {
                                let model = vm.map_model();
                                let index = model
                                    .links
                                    .iter()
                                    .position(|link| link.id == "physical-short")
                                    .ok_or("missing short fixture bridge")?;
                                Some(MapShotSelection::BridgeMenu(
                                    model.links[index].id.clone(),
                                    index,
                                ))
                            }
                            "bridge-properties" => {
                                let bridge = vm
                                    .map_model()
                                    .links
                                    .into_iter()
                                    .find(|link| !link.disabled)
                                    .ok_or("missing physical fixture bridge")?;
                                Some(MapShotSelection::Bridge(bridge.bridge_id))
                            }
                            _ => None,
                        };
                        shoot_frame(
                            vm.clone(),
                            &file,
                            size,
                            false,
                            None,
                            None,
                            None,
                            None,
                            selection,
                        )?;
                        println!("{}", file.display());
                    }
                }
            }
        }
        Ok(())
    };
    match render() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cannot render physical map edges: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

enum MapShotSelection {
    Display(String, String),
    Bridge(String),
    BridgeMenu(String, usize),
    Resize,
}

fn gap_link_shots(dir: &Path, prefix: &str) -> std::process::ExitCode {
    let render = || -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
            for (theme_tag, theme) in [("light", Theme::Light), ("dark", Theme::Dark)] {
                for phase in ["owner", "dragged", "vertical"] {
                    let vertical = phase == "vertical";
                    let mut vm = mockup(theme, None, lang);
                    vm.look.link_style = bifrost_gui::gui_settings::LinkStyle::Ascii;
                    vm.look.zoom_percent = 100;
                    vm.pairing.prompt = None;
                    vm.pairing.details = false;
                    if let Some(status) = vm.status.as_mut() {
                        status.members.retain(|member| member.node_id != *HTPC);
                        if let Some(pc) = status
                            .members
                            .iter_mut()
                            .find(|member| member.node_id == *WORKSTATION)
                        {
                            pc.display_name = "PC".to_owned();
                        }
                    }
                    vm.look.pan_x = 0;
                    vm.look.pan_y = 0;
                    vm.apply(event(Msg::TopologyDoc(ipc::TopologyDoc {
                        revision: 16,
                        author_node_id: WORKSTATION.to_owned(),
                        forgotten_node_ids: Vec::new(),
                        members: vec![
                            ipc::MemberTopology {
                                app_version: String::new(),
                                node_id: WORKSTATION.to_owned(),
                                display_name: "PC".to_owned(),
                                system_name: "Windows 11".to_owned(),
                                online: true,
                                displays: vec![
                                    display("01", 0.0, 420.0, 1920.0, 1080.0, false, true),
                                    display("02", 1920.0, 0.0, 1080.0, 1920.0, true, true),
                                ],
                            },
                            ipc::MemberTopology {
                                app_version: String::new(),
                                node_id: LAPTOP.to_owned(),
                                display_name: "LAPTOP".to_owned(),
                                system_name: "CachyOS".to_owned(),
                                online: true,
                                displays: vec![display("03", 0.0, 0.0, 1745.0, 1091.0, true, true)],
                            },
                        ],
                        links: vec![ipc::LinkView {
                            id: "owner-gap".to_owned(),
                            from: Some(ipc::EndpointView {
                                node_id: WORKSTATION.to_owned(),
                                display_id: "02".to_owned(),
                                edge: if vertical { "BOTTOM" } else { "RIGHT" }.to_owned(),
                                segment_start: if vertical { 0.0 } else { 414.5 },
                                segment_end: if vertical { 1080.0 } else { 1505.5 },
                            }),
                            to: Some(ipc::EndpointView {
                                node_id: LAPTOP.to_owned(),
                                display_id: "03".to_owned(),
                                edge: if vertical { "TOP" } else { "LEFT" }.to_owned(),
                                segment_start: 0.0,
                                segment_end: if vertical { 1080.0 } else { 1091.0 },
                            }),
                            bidirectional: true,
                            active: true,
                            inactive_reason: String::new(),
                            auto_displays: Vec::new(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })));
                    let owner = vm
                        .editor
                        .nodes
                        .iter()
                        .position(|n| n.node_id == *WORKSTATION)
                        .ok_or("missing gap owner")?;
                    let laptop = vm
                        .editor
                        .nodes
                        .iter()
                        .position(|n| n.node_id == *LAPTOP)
                        .ok_or("missing gap laptop")?;
                    let scale = vm.editor.scale;
                    let width = if vertical {
                        3665.0 * scale
                    } else {
                        4745.0 * scale + 72.0
                    };
                    let height = if vertical {
                        3011.0 * scale + 72.0
                    } else {
                        1920.0 * scale
                    };
                    let origin = bifrost_gui::map::Pt::new(
                        (bifrost_gui::map::STAGE_W - width) / 2.0,
                        (bifrost_gui::map::STAGE_H - height) / 2.0,
                    );
                    vm.editor.placement[owner] = origin;
                    vm.editor.placement[laptop] = if vertical {
                        bifrost_gui::map::Pt::new(
                            origin.x + 1920.0 * scale,
                            origin.y + 1920.0 * scale + 72.0,
                        )
                    } else {
                        bifrost_gui::map::Pt::new(
                            origin.x + 3000.0 * scale + 72.0,
                            origin.y + 414.5 * scale,
                        )
                    };
                    vm.editor.baseline.clone_from(&vm.editor.placement);
                    let drag = if phase == "dragged" {
                        let span = (
                            (414.5 + 150.0) * scale + origin.y,
                            (1505.5 - 150.0) * scale + origin.y,
                        );
                        vm.local(&Action::MovePaddle {
                            link_id: "owner-gap".to_owned(),
                            from: true,
                            start: span.0,
                            end: span.1,
                        });
                        Some(span)
                    } else {
                        None
                    };
                    let file = dir.join(format!(
                        "{prefix}-{phase}-{lang_tag}-{theme_tag}-1745x1091.png"
                    ));
                    shoot_gap(vm, &file, drag)?;
                    println!("{}", file.display());
                }
            }
        }
        Ok(())
    };
    match render() {
        Ok(()) => {
            println!("12 pictures in {}", dir.display());
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("cannot render gap links: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn shoot_gap(state: ViewModel, file: &Path, drag: Option<(f64, f64)>) -> Result<(), String> {
    shoot_with_paddle(state, file, [1745, 1091], false, drag, None, None)
}

fn real_snapshot(args: CliArgs) -> Result<ViewModel, String> {
    let (view, client) = view_model::boot(args);
    let mut bridge = Bridge::new(view, client);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut history_requested = false;
    loop {
        bridge.pump();
        if !history_requested && bridge.view().connection.is_connected() {
            bridge.dispatch(Action::RefreshClipboardHistory, Instant::now());
            history_requested = true;
        }
        let view = bridge.view();
        if view.connection.is_connected()
            && view.status.is_some()
            && view.editor.has_document()
            && view.inflight.is_empty()
        {
            let mut snapshot = view.clone();
            if let Some(paths) = &snapshot.config.paths {
                snapshot.look = bifrost_gui::gui_settings::load(
                    &bifrost_gui::gui_settings::path_in(paths.config_dir()),
                );
            }
            snapshot.pairing.details = snapshot.pairing.prompt.is_some();
            println!(
                "data_source=IPC node_names={:?} topology_revision={} pairing_open={} sas={:?}",
                snapshot
                    .editor
                    .nodes
                    .iter()
                    .map(|node| &node.display_name)
                    .collect::<Vec<_>>(),
                snapshot.editor.revision,
                snapshot.pairing.window.is_some(),
                snapshot
                    .pairing
                    .prompt
                    .as_ref()
                    .map(|prompt| &prompt.sas_code),
            );
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "no complete status/topology/history snapshot: {:?}",
                bridge.view().connection
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn profile_views(theme: Theme, lang: ui_text::Lang) -> (ViewModel, ViewModel) {
    use view_model::profiles::Edit;
    let scratch =
        std::env::temp_dir().join(format!("bifrost-shots-{}-profiles", std::process::id()));
    std::fs::create_dir(&scratch).expect("isolated profile fixture");
    let config = LocalConfig {
        paths: Some(config::Paths::new(&scratch, &scratch, &scratch, None)),
        ..Default::default()
    };
    let mut vm = mockup(theme, None, lang);
    vm.profiles = ViewModel::new(vm.endpoint.clone(), config.clone()).profiles;
    let mut status = vm.status.clone().unwrap();
    status.members.retain(|p| p.node_id != *HTPC);
    status.focus = "LOCAL".into();
    status.active_peer.clear();
    status.active_peer_node_id.clear();
    status
        .members
        .iter_mut()
        .find(|m| m.node_id == *LAPTOP)
        .unwrap()
        .pointer_profile
        .as_mut()
        .unwrap()
        .motion_percent = 125;
    vm.apply(event(Msg::Status(status.clone())));
    let mut doc = ipc::TopologyDoc {
        revision: 14,
        author_node_id: WORKSTATION.clone(),
        members: vec![
            ipc::MemberTopology {
                node_id: WORKSTATION.clone(),
                display_name: "WORKSTATION".into(),
                online: true,
                displays: vec![display("DISPLAY1", 0., 0., 2560., 1440., true, true)],
                ..Default::default()
            },
            ipc::MemberTopology {
                node_id: LAPTOP.clone(),
                display_name: "LAPTOP".into(),
                online: true,
                displays: vec![display("eDP-1", 0., 0., 1920., 1080., true, true)],
                ..Default::default()
            },
        ],
        links: vec![ipc::LinkView {
            id: "profile-link".into(),
            from: auto(&WORKSTATION, "LEFT"),
            to: auto(&LAPTOP, "RIGHT"),
            bidirectional: true,
            active: true,
            policy: Some(
                config::edge::Policy {
                    mode: config::edge::Mode::Smart,
                    ..Default::default()
                }
                .into(),
            ),
            ..Default::default()
        }],
        ..Default::default()
    };
    vm.apply(event(Msg::TopologyDoc(doc.clone())));
    vm.local(&Action::Profile(Edit::Save(
        ui_text::text(lang, ui_text::Key::ProfileSample).into(),
    )));
    let mut v = ViewModel::new(vm.endpoint, config);
    v.look = vm.look;
    v.apply(event(Msg::Status(status)));
    doc.links[0].from = auto(&WORKSTATION, "RIGHT");
    doc.links[0].to = auto(&LAPTOP, "LEFT");
    v.apply(event(Msg::TopologyDoc(doc)));
    let offer = v.clone();
    v.local(&Action::Profile(Edit::Preview(0)));
    std::fs::remove_dir_all(scratch).unwrap();
    (offer, v)
}

fn modal_name(modal: Modal) -> &'static str {
    match modal {
        Modal::Pairs => "pairs",
        Modal::Keys => "keys",
        Modal::Clip => "clip",
        Modal::Files => "files",
        Modal::Profiles => "profiles",
        Modal::Diag => "diag",
        Modal::Settings => "settings",
        Modal::Appearance => "appearance",
        Modal::Audio => "audio",
    }
}

fn shoot(state: ViewModel, file: &Path, size: [u32; 2], live: bool) -> Result<(), String> {
    shoot_with_paddle(state, file, size, live, None, None, None)
}

fn shoot_with_paddle(
    state: ViewModel,
    file: &Path,
    size: [u32; 2],
    live: bool,
    paddle: Option<(f64, f64)>,
    clipboard_menu: Option<u64>,
    phantom_menu: Option<String>,
) -> Result<(), String> {
    shoot_frame(
        state,
        file,
        size,
        live,
        paddle,
        clipboard_menu,
        phantom_menu,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn shoot_frame(
    state: ViewModel,
    file: &Path,
    size: [u32; 2],
    live: bool,
    paddle: Option<(f64, f64)>,
    clipboard_menu: Option<u64>,
    phantom_menu: Option<String>,
    preview: Option<(f32, bool)>,
    selection: Option<MapShotSelection>,
) -> Result<(), String> {
    let drawn = AssertUnwindSafe(|| {
        let started = Instant::now();
        let mut ui_state = UiState::new(started);
        let mut frame = 0_u32;
        ui_state.history.send_menu = clipboard_menu;
        let mut bridge_menu = None;
        let resize = matches!(&selection, Some(MapShotSelection::Resize));
        match selection {
            Some(MapShotSelection::Display(node, display)) => {
                ui_state.selected_display = Some((node, display));
            }
            Some(MapShotSelection::Bridge(link)) => ui_state.selected_bridge = Some(link),
            Some(MapShotSelection::BridgeMenu(link, index)) => bridge_menu = Some((link, index)),
            Some(MapShotSelection::Resize) => {
                ui_state.selected_display = Some((LAPTOP.to_owned(), "03".into()));
            }
            None => {}
        }
        let mut harness = Harness::builder()
            .with_size(egui::vec2(size[0] as f32, size[1] as f32))
            .wgpu()
            .build_ui(move |ui| {
                let env = Env {
                    now: preview.map_or_else(Instant::now, |(time, _)| {
                        started + Duration::from_secs_f32((frame as f32 * 0.05).min(time))
                    }),
                    animate: live || preview.is_some(),
                };
                frame += 1;
                if let Some(span) = paddle {
                    if ui.input(|input| input.pointer.primary_down()) {
                        ui_state.paddle_drag = Some(ui::PaddleDrag {
                            link_id: "owner-gap".to_owned(),
                            from: true,
                            span,
                            grab: egui::pos2(900.0, 450.0),
                            handle: ui::PaddleHandle::Move,
                        });
                    }
                }
                if let Some(node_id) = &phantom_menu {
                    egui::Popup::open_id(
                        ui.ctx(),
                        egui::Id::new(("phantom", node_id)).with("popup"),
                    );
                }
                if let Some((link, index)) = &bridge_menu {
                    egui::Popup::open_id(
                        ui.ctx(),
                        egui::Id::new(("bridge-menu", link, index)).with("popup"),
                    );
                }
                if resize {
                    ui_state.display_resize = Some(ui::DisplayResize {
                        node_id: LAPTOP.to_owned(),
                        display_id: "03".into(),
                        grab: egui::pos2(400.0, 300.0),
                        width: 110.0,
                        aspect: 1745.0 / 1091.0,
                        move_start: None,
                    });
                }
                let _ = ui::draw(ui, &state, &mut ui_state, env);
            });
        ui::install_fonts(&harness.ctx);
        if let Some((time, hover)) = preview {
            harness.run_steps((time / 0.05).ceil() as usize + 6);
            if hover {
                let response = harness
                    .ctx
                    .read_response(egui::Id::new(("phantom", "dd".repeat(32))))
                    .expect("visible phantom fixture");
                harness.event(egui::Event::PointerMoved(response.rect.center()));
            }
        }
        if paddle.is_some() || resize {
            // Hold only the harness pointer: the actual map paints its dragged accent.
            let pos = egui::pos2(900.0, 450.0);
            harness.event(egui::Event::WindowFocused(true));
            harness.event(egui::Event::PointerMoved(pos));
            harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
        }
        if live {
            // A window showing a live field has the pointer over the map: that is what lets the
            // field simulate, and «ASCII-изолиния» draws its ribbon of particles only then.
            harness.event(egui::Event::PointerMoved(egui::pos2(
                size[0] as f32 * 0.3,
                size[1] as f32 * 0.45,
            )));
        }
        if live {
            // The field eases along the wall clock: the ribbon needs a few seconds of it to be
            // the arc it draws rather than the marks still leaving their places.
            for _ in 0..30 {
                std::thread::sleep(Duration::from_millis(100));
                harness.run_steps(2);
            }
        }
        harness.run_steps(3);
        // The dialog is revealed over 0.32 s of the wall clock; let it finish.
        std::thread::sleep(Duration::from_millis(450));
        harness.run_steps(4);
        harness.render()
    });
    match std::panic::catch_unwind(drawn) {
        Ok(Ok(image)) => image.save(file).map_err(|error| error.to_string()),
        Ok(Err(why)) => Err(why),
        Err(payload) => Err(panic_text(&payload)),
    }
}

fn panic_text(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_owned();
    }
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    "unwound without a message".to_owned()
}

fn event(msg: Msg) -> GuiFrame {
    GuiFrame {
        seq: 1,
        request_id: 0,
        msg: Some(msg),
    }
}

/// One monitor of a mockup.
///
/// The laptop panel is a 1920×1200 mode under a 110 % scale,
/// so the compositor hands the map the 1745×1091 logical rectangle it draws.
fn display(
    id: &str,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    primary: bool,
    known: bool,
) -> ipc::DisplayView {
    let (native_width, native_height) = if matches!(id, "eDP-1" | "03") {
        (1920.0, 1200.0)
    } else {
        (w, h)
    };
    ipc::DisplayView {
        id: id.to_owned(),
        native_width: if known { native_width as u32 } else { 0 },
        native_height: if known { native_height as u32 } else { 0 },
        logical_x: x,
        logical_y: y,
        logical_w: w,
        logical_h: h,
        rotation_degrees: 0,
        primary,
        native_known: known,
        scale: if known {
            native_width / w.max(1.0)
        } else {
            1.0
        },
        ..Default::default()
    }
}

fn auto(node: &str, edge: &str) -> Option<ipc::EndpointView> {
    Some(ipc::EndpointView {
        node_id: node.to_owned(),
        display_id: "auto".to_owned(),
        edge: edge.to_owned(),
        segment_start: 0.0,
        segment_end: 0.0,
    })
}

fn discovery_shots(dir: &Path) -> std::process::ExitCode {
    if let Err(error) = std::fs::create_dir_all(dir) {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }
    for (theme, theme_tag) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
            for empty in [false, true] {
                let mut vm = mockup(theme, None, lang);
                vm.pairing.expanded = true;
                vm.pairing.prompt = None;
                vm.pairing.details = false;
                if !empty {
                    vm.status.as_mut().expect("mock status").discovered_peers = vec![
                        ipc::DiscoveredPeer {
                            node_id: "dd".repeat(32),
                            display_name: "STUDIO-PC".to_owned(),
                            address: "192.168.1.37:47901".to_owned(),
                            system_name: "Windows 11".to_owned(),
                            pairing_open: true,
                            protocol_version: protocol::PROTOCOL_MAJOR,
                            supports_pairing_requests: true,
                        },
                        ipc::DiscoveredPeer {
                            node_id: "ee".repeat(32),
                            display_name: "LINUX-LAPTOP".to_owned(),
                            address: "192.168.1.42:47901".to_owned(),
                            system_name: "Linux".to_owned(),
                            pairing_open: false,
                            protocol_version: protocol::PROTOCOL_MAJOR,
                            supports_pairing_requests: true,
                        },
                    ];
                }
                let state = if empty { "empty" } else { "two" };
                for size in [[1745, 1091], [1280, 720]] {
                    let file = dir.join(format!(
                        "discovery-{state}-{lang_tag}-{theme_tag}-{}x{}.png",
                        size[0], size[1],
                    ));
                    if let Err(error) = shoot(vm.clone(), &file, size, false) {
                        eprintln!("{error}");
                        return std::process::ExitCode::FAILURE;
                    }
                    println!("{}", file.display());
                }
            }
        }
    }
    std::process::ExitCode::SUCCESS
}

fn phantom_animation_shots(dir: &Path, filter: Option<&str>) -> std::process::ExitCode {
    let render = || -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        if filter.is_none() {
            // Release each offscreen GPU device before the next batch on small adapters.
            let executable = std::env::current_exe().map_err(|error| error.to_string())?;
            for lang in ["ru", "en"] {
                for theme in ["light", "dark"] {
                    for layout in ["horizontal", "vertical"] {
                        let status = std::process::Command::new(&executable)
                            .arg("--phantom-animation")
                            .arg("--output")
                            .arg(dir)
                            .arg("--shot-filter")
                            .arg(format!("{layout}-{lang}-{theme}"))
                            .status()
                            .map_err(|error| error.to_string())?;
                        if !status.success() {
                            return Err(format!("Phantom capture failed: {status}"));
                        }
                    }
                }
            }
            return Ok(());
        }
        for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
            for (theme_tag, theme) in [("light", Theme::Light), ("dark", Theme::Dark)] {
                for (layout, vertical) in [("horizontal", false), ("vertical", true)] {
                    let scenario = format!("{layout}-{lang_tag}-{theme_tag}");
                    if filter.is_some_and(|filter| !scenario.contains(filter)) {
                        continue;
                    }
                    for (index, time) in [0.0, 1.3, 2.7].into_iter().enumerate() {
                        for hover in [false, true] {
                            let mut vm = phantom_mockup(theme, lang, vertical);
                            for (peer, name) in vm
                                .status
                                .as_mut()
                                .expect("mock status")
                                .discovered_peers
                                .iter_mut()
                                .zip(["HTPC", "LAPTOP"])
                            {
                                peer.display_name = name.to_owned();
                            }
                            if !vertical {
                                vm.status
                                    .as_mut()
                                    .expect("mock status")
                                    .discovered_peers
                                    .truncate(1);
                            }
                            let file = dir.join(format!(
                                "phantom-{layout}-{lang_tag}-{theme_tag}-t{index}-hover{hover}.png"
                            ));
                            shoot_frame(
                                vm,
                                &file,
                                [1745, 1091],
                                false,
                                None,
                                None,
                                None,
                                Some((time, hover)),
                                None,
                            )?;
                            println!("{}", file.display());
                        }
                    }
                }
            }
        }
        Ok(())
    };
    match render() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn phantom_shots(dir: &Path) -> std::process::ExitCode {
    let render = || -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
        for (lang_tag, lang) in [("ru", ui_text::Lang::Ru), ("en", ui_text::Lang::En)] {
            for (theme_tag, theme) in [("light", Theme::Light), ("dark", Theme::Dark)] {
                for (layout_tag, vertical) in [("horizontal", false), ("vertical", true)] {
                    for phase in ["one", "two", "popup", "hidden"] {
                        let mut vm = phantom_mockup(theme, lang, vertical);
                        if phase == "one" {
                            vm.status
                                .as_mut()
                                .expect("mock status")
                                .discovered_peers
                                .truncate(1);
                        }
                        if phase == "hidden" {
                            vm.local(&Action::HideDiscovered("dd".repeat(32)));
                            vm.local(&Action::HideDiscovered("ee".repeat(32)));
                            // A saved entry stays recoverable even after its beacon disappears.
                            vm.look.hidden_discovered.insert(&"ff".repeat(32));
                            assert_eq!(vm.look.hidden_discovered.len(), 3);
                            assert_eq!(vm.discovered_peers().count(), 0);
                            assert_eq!(vm.hidden_discovered_peers().count(), 2);
                        }
                        for size in [[1745, 1091], [1280, 720]] {
                            let file = dir.join(format!(
                                "phantom-{layout_tag}-{phase}-{lang_tag}-{theme_tag}-{}x{}.png",
                                size[0], size[1],
                            ));
                            shoot_with_paddle(
                                vm.clone(),
                                &file,
                                size,
                                false,
                                None,
                                None,
                                (phase == "popup").then(|| "dd".repeat(32)),
                            )?;
                            println!("{}", file.display());
                        }
                    }
                }
            }
        }
        Ok(())
    };
    match render() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn phantom_mockup(theme: Theme, lang: ui_text::Lang, vertical: bool) -> ViewModel {
    let mut vm = mockup(theme, None, lang);
    vm.pairing.expanded = true;
    vm.look.zoom_percent = 100;
    vm.look.pan_x = 0;
    vm.look.pan_y = 0;
    vm.pairing.prompt = None;
    vm.pairing.details = false;
    let status = vm.status.as_mut().expect("mock status");
    status.members.retain(|member| member.node_id != *HTPC);
    status.discovered_peers = vec![
        ipc::DiscoveredPeer {
            node_id: "dd".repeat(32),
            display_name: "STUDIO-PC".to_owned(),
            address: "192.168.1.37:47901".to_owned(),
            system_name: "Windows 11".to_owned(),
            pairing_open: true,
            protocol_version: protocol::PROTOCOL_MAJOR,
            supports_pairing_requests: true,
        },
        ipc::DiscoveredPeer {
            node_id: "ee".repeat(32),
            display_name: "LINUX-LAPTOP".to_owned(),
            address: "192.168.1.42:47901".to_owned(),
            system_name: "Linux".to_owned(),
            pairing_open: false,
            protocol_version: protocol::PROTOCOL_MAJOR,
            supports_pairing_requests: true,
        },
    ];
    vm.apply(event(Msg::TopologyDoc(ipc::TopologyDoc {
        revision: 16,
        author_node_id: WORKSTATION.to_owned(),
        forgotten_node_ids: Vec::new(),
        members: vec![
            ipc::MemberTopology {
                app_version: String::new(),
                node_id: WORKSTATION.to_owned(),
                display_name: "WORKSTATION".to_owned(),
                system_name: "Windows 11".to_owned(),
                online: true,
                displays: vec![display("DISPLAY1", 0.0, 0.0, 1920.0, 1080.0, true, true)],
            },
            ipc::MemberTopology {
                app_version: String::new(),
                node_id: LAPTOP.to_owned(),
                display_name: "LAPTOP".to_owned(),
                system_name: "CachyOS".to_owned(),
                online: true,
                displays: vec![display("eDP-1", 0.0, 0.0, 1745.0, 1091.0, true, true)],
            },
        ],
        links: vec![ipc::LinkView {
            id: "phantom-fixture-link".to_owned(),
            from: auto(&WORKSTATION, if vertical { "BOTTOM" } else { "RIGHT" }),
            to: auto(&LAPTOP, if vertical { "TOP" } else { "LEFT" }),
            bidirectional: true,
            active: true,
            inactive_reason: String::new(),
            auto_displays: Vec::new(),
            ..Default::default()
        }],
        ..Default::default()
    })));
    let scale = vm.editor.scale;
    let width = if vertical {
        1920.0 * scale
    } else {
        3665.0 * scale + 72.0
    };
    let height = if vertical {
        2171.0 * scale + 72.0
    } else {
        1091.0 * scale
    };
    let origin = bifrost_gui::map::Pt::new(
        (bifrost_gui::map::STAGE_W - width) / 2.0,
        (bifrost_gui::map::STAGE_H - height) / 2.0,
    );
    for (index, node) in vm.editor.nodes.iter().enumerate() {
        vm.editor.placement[index] = if node.node_id == *WORKSTATION {
            origin
        } else if vertical {
            bifrost_gui::map::Pt::new(origin.x, origin.y + 1080.0 * scale + 72.0)
        } else {
            bifrost_gui::map::Pt::new(origin.x + 1920.0 * scale + 72.0, origin.y)
        };
    }
    assert_eq!(vm.editor.nodes.len(), 2);
    assert_eq!(vm.discovered_peers().count(), 2);
    vm
}

/// The three computers of the mockup: LAPTOP, this WORKSTATION with two displays, an HTPC that
/// is off; input is on the laptop.
fn mockup(theme: Theme, modal: Option<Modal>, lang: ui_text::Lang) -> ViewModel {
    let mut vm = ViewModel::new(
        CoreEndpoint::Ready {
            description: "pipe".to_owned(),
        },
        LocalConfig {
            display_name: "WORKSTATION".to_owned(),
            listen_address: "192.168.1.24".to_owned(),
            ..LocalConfig::default()
        },
    );
    vm.look = Look {
        language: lang,
        theme,
        ..Look::default()
    };
    vm.on_connected("pipe");
    vm.settings.lan.replace(
        ["192.168.1.24", "10.0.0.5"]
            .into_iter()
            .enumerate()
            .map(|(i, ip)| config::Candidate {
                address: ip.parse().unwrap(),
                index: i as u32 + 1,
                name: ["Ethernet", "Wi-Fi"][i].into(),
                adapter_id: None,
                prefix_len: 24,
                is_up: true,
                has_default_route: i == 0,
            })
            .collect(),
    );
    let member = |id: &str, name: &str, online: bool, owner: bool| ipc::MemberStatus {
        platform_support: online.then_some(ipc::PlatformSupport {
            receive: true,
            text_clipboard: true,
            ..Default::default()
        }),
        app_version: String::new(),
        remote_update: false,
        pairing_maybe_removed: false,
        clipboard_enabled: Some(name != "LAPTOP"),
        pointer_profile: Some(config::PointerProfile::default().into()),
        editing_shortcuts: None,
        editing_conflict: false,
        link_review: online,
        pointer_trial_s: 0,
        files_enabled: online,
        node_id: id.to_owned(),
        display_name: name.to_owned(),
        online,
        is_owner: owner,
        link_state: if online { "READY" } else { "CLOSING" }.to_owned(),
    };
    vm.apply(event(Msg::Status(ipc::Status {
        allow_remote_update: true,
        update_nodes: Vec::new(),
        update_notice: String::new(),
        role: "owner".to_owned(),
        focus: "REMOTE".to_owned(),
        active_peer: "LAPTOP".to_owned(),
        active_peer_node_id: LAPTOP.to_owned(),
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
            ipc::GuiFeature::ScreenCue as i32,
            ipc::GuiFeature::Pointer as i32,
            ipc::GuiFeature::EdgeRules as i32,
            ipc::GuiFeature::DesktopControls as i32,
            ipc::GuiFeature::CheckCrossing as i32,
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
        file_clipboard: true,
        keyboard: Some(ipc::KeyboardPreference {
            mode: "independent".into(),
            locks: false,
        }),
        keyboard_available: true,
        activity_available: true,
        local_node_id: WORKSTATION.to_owned(),
        discovery_enabled: true,
        emergency_hotkey: "Ctrl+Alt+Shift+F12".to_owned(),
        hotkeys: bifrost_gui::view_model::hotkeys::ROWS
            .iter()
            .map(|(action, _, chord)| ipc::HotkeyBinding {
                action: *action,
                chord: (*chord).to_owned(),
                available: true,
                detail: String::new(),
            })
            .collect(),
        backend: "platform-win".to_owned(),
        platform_support: Some(ipc::PlatformSupport {
            capture: true,
            receive: true,
            emergency_hotkey: true,
            text_clipboard: true,
            image_clipboard: true,
        }),
        // `[appearance]` as `config::AppearanceConfig` defaults it: both effects on.
        edge_effects: true,
        hide_remote_cursor: true,
        is_owner: true,
        owner_node_id: WORKSTATION.to_owned(),
        owner_serial: 14,
        members: vec![
            member(&WORKSTATION, "WORKSTATION", true, true),
            member(&LAPTOP, "LAPTOP", true, false),
            member(&HTPC, "HTPC", false, false),
        ],
        layout_revision: 14,
        layout_author: WORKSTATION.to_owned(),
        layout_editable: true,
        ..ipc::Status::default()
    })));
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    vm.apply(event(Msg::ClipboardHistory(ipc::ClipboardHistory {
        items: vec![
            ipc::ClipboardHistoryEntry {
                id: 3,
                direction: ipc::ClipboardHistoryDirection::Copied as i32,
                peer_name: "WORKSTATION".to_owned(),
                time_unix_ms: now_ms.saturating_sub(12_000),
                size_bytes: 86,
                preview: "Release notes — готово ✓".to_owned(),
            },
            ipc::ClipboardHistoryEntry {
                id: 2,
                direction: ipc::ClipboardHistoryDirection::Sent as i32,
                peer_name: "LAPTOP".to_owned(),
                time_unix_ms: now_ms.saturating_sub(75_000),
                size_bytes: 1_048_576,
                preview: "SELECT name, display_id FROM workspace_displays;".to_owned(),
            },
            ipc::ClipboardHistoryEntry {
                id: 1,
                direction: ipc::ClipboardHistoryDirection::Received as i32,
                peer_name: "HTPC".to_owned(),
                time_unix_ms: now_ms.saturating_sub(240_000),
                size_bytes: 43,
                preview: "https://example.org/meeting/notes".to_owned(),
            },
        ],
    })));
    vm.apply(event(Msg::TopologyDoc(ipc::TopologyDoc {
        revision: 14,
        author_node_id: WORKSTATION.to_owned(),
        forgotten_node_ids: Vec::new(),
        members: vec![
            ipc::MemberTopology {
                app_version: String::new(),
                node_id: LAPTOP.to_owned(),
                display_name: "LAPTOP".to_owned(),
                system_name: "CachyOS".to_owned(),
                online: true,
                displays: vec![display("eDP-1", 0.0, 0.0, 1745.0, 1091.0, true, true)],
            },
            ipc::MemberTopology {
                app_version: String::new(),
                node_id: WORKSTATION.to_owned(),
                display_name: "WORKSTATION".to_owned(),
                system_name: "Windows 11".to_owned(),
                online: true,
                displays: vec![
                    display("DISPLAY2", 0.0, 180.0, 1920.0, 1080.0, false, true),
                    display("DISPLAY1", 1920.0, 0.0, 2560.0, 1440.0, true, true),
                ],
            },
            ipc::MemberTopology {
                app_version: String::new(),
                node_id: HTPC.to_owned(),
                display_name: "HTPC".to_owned(),
                system_name: "Ubuntu 24.04".to_owned(),
                online: false,
                displays: vec![display("HDMI-1", 0.0, 0.0, 3840.0, 2160.0, true, false)],
            },
        ],
        links: vec![
            ipc::LinkView {
                id: "link-0".to_owned(),
                from: auto(&LAPTOP, "RIGHT"),
                to: auto(&WORKSTATION, "LEFT"),
                bidirectional: true,
                active: true,
                inactive_reason: String::new(),
                auto_displays: Vec::new(),
                ..Default::default()
            },
            ipc::LinkView {
                id: "link-1".to_owned(),
                from: auto(&WORKSTATION, "RIGHT"),
                to: auto(&HTPC, "LEFT"),
                bidirectional: true,
                active: true,
                inactive_reason: String::new(),
                auto_displays: Vec::new(),
                ..Default::default()
            },
        ],
        ..Default::default()
    })));
    if let Some(modal) = modal {
        vm.local(&Action::ToggleModal(modal));
    }
    vm
}

/// The real snapshot plus one more member placed directly below this computer, which is what a
/// drag onto the bottom edge produces: the map draws the pair as a `Bottom ↔ Top` link.
///
/// The extra member repeats the displays the dry core really reported, so the picture is the
/// real data with a real second computer rather than a mockup.
fn with_vertical_peer(view: &ViewModel) -> Option<ViewModel> {
    let local = view.editor.nodes.first()?.clone();
    if local.displays.is_empty() {
        return None;
    }
    let peer = "ab".repeat(32);
    let wire = |display: &bifrost_gui::view_model::EditorDisplay| ipc::DisplayView {
        id: display.id.clone(),
        native_width: display.native_w as u32,
        native_height: display.native_h as u32,
        logical_x: display.x,
        logical_y: display.y,
        logical_w: display.w,
        logical_h: display.h,
        rotation_degrees: display.rotation,
        primary: display.primary,
        native_known: display.native_known,
        scale: 1.0,
        physical_size: display.physical_size.clone(),
    };
    let mut view = view.clone();
    let mut document = ipc::TopologyDoc {
        revision: view.editor.revision,
        author_node_id: view.editor.author.clone(),
        forgotten_node_ids: view.editor.forgotten_nodes.clone(),
        members: view
            .editor
            .nodes
            .iter()
            .map(|node| ipc::MemberTopology {
                app_version: String::new(),
                system_name: String::new(),
                node_id: node.node_id.clone(),
                display_name: node.display_name.clone(),
                online: node.online,
                displays: node.displays.iter().map(wire).collect(),
            })
            .collect(),
        links: view.editor.links.clone(),
        ..Default::default()
    };
    document.members.push(ipc::MemberTopology {
        app_version: String::new(),
        system_name: String::new(),
        node_id: peer.clone(),
        display_name: "LAPTOP".to_owned(),
        online: true,
        displays: local.displays.iter().map(wire).collect(),
    });
    document.links.push(ipc::LinkView {
        id: "final-vertical".to_owned(),
        from: auto(&local.node_id, "BOTTOM"),
        to: auto(&peer, "TOP"),
        bidirectional: true,
        active: true,
        inactive_reason: String::new(),
        auto_displays: Vec::new(),
        ..Default::default()
    });
    view.apply(event(Msg::TopologyDoc(document)));
    if let Some(status) = view.status.as_mut() {
        status.members.push(ipc::MemberStatus {
            platform_support: None,
            app_version: String::new(),
            remote_update: false,
            pairing_maybe_removed: false,
            clipboard_enabled: None,
            pointer_profile: None,
            editing_shortcuts: None,
            editing_conflict: false,
            link_review: false,
            pointer_trial_s: 0,
            files_enabled: false,
            node_id: peer,
            display_name: "LAPTOP".to_owned(),
            online: true,
            is_owner: false,
            link_state: "READY".to_owned(),
        });
    }
    Some(view)
}

/// The owner's reference arrangement, rendered from the real reported displays only.
/// This is an offscreen copy: it never applies a placement to the service.
fn with_owner_left_peer(view: &ViewModel) -> Option<ViewModel> {
    let pc = view
        .editor
        .nodes
        .iter()
        .find(|node| node.displays.len() == 2)?;
    let laptop = view
        .editor
        .nodes
        .iter()
        .find(|node| node.node_id != pc.node_id && node.displays.len() == 1)?;
    let document = ipc::TopologyDoc {
        revision: view.editor.revision,
        author_node_id: view.editor.author.clone(),
        forgotten_node_ids: view.editor.forgotten_nodes.clone(),
        members: view
            .editor
            .nodes
            .iter()
            .map(|node| ipc::MemberTopology {
                app_version: String::new(),
                system_name: String::new(),
                node_id: node.node_id.clone(),
                display_name: node.display_name.clone(),
                online: node.online,
                displays: node
                    .displays
                    .iter()
                    .map(|display| ipc::DisplayView {
                        id: display.id.clone(),
                        native_width: display.native_w as u32,
                        native_height: display.native_h as u32,
                        logical_x: display.x,
                        logical_y: display.y,
                        logical_w: display.w,
                        logical_h: display.h,
                        rotation_degrees: display.rotation,
                        primary: display.primary,
                        native_known: display.native_known,
                        scale: 1.0,
                        physical_size: display.physical_size.clone(),
                    })
                    .collect(),
            })
            .collect(),
        links: vec![ipc::LinkView {
            id: "owner-left-reference".to_owned(),
            from: auto(&pc.node_id, "LEFT"),
            to: auto(&laptop.node_id, "RIGHT"),
            bidirectional: true,
            active: true,
            inactive_reason: String::new(),
            auto_displays: Vec::new(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut owner = view.clone();
    owner.apply(event(Msg::TopologyDoc(document)));
    owner.look.zoom_percent = 150;
    owner.look.pan_x = 0;
    owner.look.pan_y = 0;
    Some(owner)
}

/// The same, with an open pairing window instead of a prompt.
fn with_window(mut vm: ViewModel) -> ViewModel {
    vm.apply(event(Msg::PairingWindow(ipc::PairingWindow {
        open: true,
        address: "192.168.1.24:47901".to_owned(),
        seconds_remaining: 87,
        attempt_id: vec![7; 16],
    })));
    vm.pairing.prompt = None;
    vm
}
