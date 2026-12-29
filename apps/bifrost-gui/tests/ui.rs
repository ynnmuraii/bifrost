//! The window of the mockup, drawn with no display and no GPU.
//!
//! `egui::Context::run_ui` lays the widgets out and returns the shapes, so these tests read the
//! text the window actually emitted, click where a button was drawn, and check the repaint
//! contract of the build spec: an idle window schedules no frame at all.

mod support;

use std::time::{Duration, Instant};

use bifrost_gui::egui::{self, Shape};
use bifrost_gui::gui_settings::{FieldMode, Look, Theme};
use bifrost_gui::ui::{self, Env, Output, UiState};
use bifrost_gui::view_model::{Action, Modal, ViewModel, SERVICE_START_TIMEOUT};
use protocol::ipc;
use protocol::ipc::gui_frame::Msg;
use support::{event, pairing_prompt, status_with, two_node_doc, view, PEER_NODE, SELF_NODE};

const SIZE: egui::Vec2 = egui::vec2(1280.0, 800.0);

#[test]
fn audit_legacy_pairing_shows_a_localized_warning() {
    for (lang, warning) in [
        (
            ui_text::Lang::Ru,
            "LEGACY: слабая защита кода сопряжения. Перед подтверждением проверьте компьютер независимым способом.",
        ),
        (
            ui_text::Lang::En,
            "LEGACY: weaker pairing-code protection. Verify the computer independently before confirming.",
        ),
    ] {
        for version in [0, 1, 2] {
            for theme in [Theme::Light, Theme::Dark] {
                let mut vm = connected();
                vm.look.language = lang;
                vm.look.theme = theme;
                vm.pairing.expanded = true;
                let mut prompt = pairing_prompt();
                prompt.sas_ceremony_version = version;
                vm.apply(event(Msg::PairingPrompt(prompt)));
                let mut harness = Harness::new();
                let frame = harness.settle(&vm, false);
                assert_eq!(
                    frame.texts.iter().any(|(label, _)| label == warning),
                    version != 1,
                    "version={version}, language={lang:?}, theme={theme:?}"
                );
                let at = text_position(
                    &mut harness,
                    &vm,
                    ui_text::text(lang, ui_text::Key::YesTheyMatch),
                );
                let frame = harness.frame(&vm, false, SIZE, click_at(at));
                assert!(
                    frame
                        .output
                        .actions
                        .iter()
                        .any(|action| matches!(action, Action::Answer { approve: true, .. }))
                );
            }
        }
    }
}

#[test]
fn paired_link_failure_is_visible_in_both_themes_and_languages() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for theme in [Theme::Light, Theme::Dark] {
            let mut vm = connected();
            vm.look.language = lang;
            vm.look.theme = theme;
            let prompt = pairing_prompt();
            vm.apply(event(Msg::PairingPrompt(prompt.clone())));
            vm.apply(event(Msg::PairingResult(ipc::PairingResult {
                outcome: ipc::PairingOutcome::Paired as i32,
                peer_name: prompt.peer_name,
                ceremony_id: prompt.attempt_id,
                error_code: "LINK_START".into(),
            })));
            let outcome = vm.outcome.as_ref().expect("paired warning");
            let expected = ui_text::text(lang, ui_text::Key::PairingSavedLinkFailed);
            assert!(outcome.is_success(), "pairing was saved");
            assert_eq!(outcome.text, expected);
            let mut harness = Harness::new();
            let frame = harness.settle(&vm, false);
            let index = frame
                .texts
                .iter()
                .position(|(text, _)| text.contains(expected))
                .expect("the real surface must show the localized warning");
            let rect = frame.texts[index].1;
            let clip = frame.text_clips[index];
            assert!(rect.width() > 0.0 && rect.height() > 0.0);
            assert!(rect.left() >= 0.0 && rect.right() <= SIZE.x);
            assert!(rect.top() >= 0.0 && rect.bottom() <= SIZE.y);
            assert!(rect.left() >= clip.left() && rect.right() <= clip.right());
            assert!(rect.top() >= clip.top() && rect.bottom() <= clip.bottom());
        }
    }
}

#[test]
fn pairing_confirmation_is_reachable_and_activatable_by_keyboard() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.pairing.expanded = true;
        let prompt = pairing_prompt();
        vm.apply(event(Msg::PairingPrompt(prompt.clone())));
        let mut harness = Harness::new();
        harness.ctx.enable_accesskit();
        let first = harness.frame(&vm, false, SIZE, Vec::new());
        let label = ui_text::text(lang, ui_text::Key::YesTheyMatch);
        assert!(
            shows(&first, label),
            "confirmation must be visible before keyboard navigation"
        );
        let target = first
            .buttons
            .iter()
            .find_map(|(id, name)| (name == label).then_some(*id))
            .expect("confirmation exposes a named button");
        let release = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut reached = false;
        for _ in 0..80 {
            harness.frame(&vm, false, SIZE, vec![key(egui::Key::Tab)]);
            harness.frame(&vm, false, SIZE, vec![release(egui::Key::Tab)]);
            if harness.ctx.memory(|memory| {
                memory
                    .focused()
                    .is_some_and(|id| id.accesskit_id() == target)
            }) {
                reached = true;
                break;
            }
        }
        assert!(reached, "pairing confirmation must be reachable by Tab");
        let frame = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Enter)]);
        assert!(
            frame.output.actions.iter().any(|action| matches!(
                action,
                Action::Answer { attempt_id, approve: true } if attempt_id == &prompt.attempt_id
            )),
            "Enter must submit the focused pairing confirmation"
        );
    }
}

#[test]
fn pairing_request_prompt_buttons_send_the_selected_certificate_identity() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for (key, accept) in [
            (ui_text::Key::PairingRequestAccept, true),
            (ui_text::Key::PairingRequestDecline, false),
        ] {
            let mut vm = connected();
            vm.look.language = lang;
            vm.apply(event(Msg::IncomingPairingRequest(
                ipc::IncomingPairingRequest {
                    requester_node_id: vec![7; 32],
                    display_name: "WORKSTATION".into(),
                    fingerprint: "0707 0707".into(),
                    seconds_remaining: 60,
                    ..Default::default()
                },
            )));
            let mut harness = Harness::new();
            let frame = harness.settle(&vm, false);
            assert!(frame
                .texts
                .iter()
                .any(|(label, _)| label.contains("WORKSTATION")));
            let at = text_position(&mut harness, &vm, ui_text::text(lang, key));
            let frame = harness.frame(&vm, false, SIZE, click_at(at));
            assert!(frame
                .output
                .actions
                .contains(&Action::AnswerPairingRequest {
                    requester_node_id: vec![7; 32],
                    accept
                }));
        }
    }
}

#[test]
fn outgoing_request_wait_has_a_real_cancel_action() {
    let mut vm = connected();
    vm.outgoing_pair_request = Some(ipc::OutgoingPairingRequest {
        display_name: "WORKSTATION".into(),
        state: "waiting".into(),
        ..Default::default()
    });
    vm.pairing.expanded = true;
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    let at = text_position(
        &mut harness,
        &vm,
        ui_text::text(vm.look.language, ui_text::Key::Cancel),
    );
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(frame.output.actions.contains(&Action::CancelPairingRequest));
}

#[test]
fn remote_unpair_notice_is_localized_and_dismisses_without_reappearing() {
    for (lang, label, close) in [
        (
            ui_text::Lang::Ru,
            "Peer удалил сопряжение с этим компьютером",
            "Понятно",
        ),
        (
            ui_text::Lang::En,
            "Peer removed pairing with this computer",
            "Understood",
        ),
    ] {
        let mut vm = connected();
        vm.look.language = lang;
        let mut status = status_with("LOCAL");
        status.unpair_notice = "Peer".into();
        status.unpair_notice_id = 1;
        vm.apply(event(Msg::Status(status.clone())));
        let mut harness = Harness::new();
        let frame = harness.settle(&vm, false);
        assert!(frame.texts.iter().any(|(text, _)| text == label));
        let at = text_position(&mut harness, &vm, close);
        let frame = harness.frame(&vm, false, SIZE, click_at(at));
        assert!(frame.output.actions.contains(&Action::DismissUnpairNotice));
        for action in &frame.output.actions {
            vm.local(action);
        }
        vm.apply(event(Msg::Status(status)));
        let frame = harness.settle(&vm, false);
        assert!(!frame.texts.iter().any(|(text, _)| text == label));
    }
}

#[test]
fn offline_unpair_fallback_removes_the_peer_in_one_click() {
    let mut vm = connected();
    let mut status = status_with("LOCAL");
    let peer = status
        .members
        .iter_mut()
        .find(|m| m.node_id == PEER_NODE)
        .unwrap();
    peer.online = false;
    peer.pairing_maybe_removed = true;
    vm.apply(event(Msg::Status(status)));
    vm.local(&Action::ToggleModal(Modal::Pairs));
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    harness.now += Duration::from_secs(1);
    let frame = harness.settle(&vm, false);
    assert!(frame.texts.iter().any(|(text, _)| {
        text == "возможно, сопряжение удалено на том компьютере"
    }));
    let remove = frame
        .texts
        .iter()
        .filter(|(text, _)| text == "Удалить")
        .max_by(|(_, a), (_, b)| a.center().y.total_cmp(&b.center().y))
        .expect("fallback remove button")
        .1
        .center();
    let frame = harness.frame(&vm, false, SIZE, click_at(remove));
    assert!(frame.output.actions.contains(&Action::RevokePeer(
        bifrost_gui::view_model::node_id_bytes(PEER_NODE)
    )));
    assert!(!frame
        .output
        .actions
        .iter()
        .any(|action| matches!(action, Action::SelectRevoke(_))));
}

/// One frame of the window: the text it painted (with the tight box around each glyph's ink, in
/// the frame's own coordinates), the rectangles it filled, and what it produced.
struct Frame {
    texts: Vec<(String, egui::Rect)>,
    text_clips: Vec<egui::Rect>,
    buttons: Vec<(egui::accesskit::NodeId, String)>,
    sliders: Vec<(egui::accesskit::NodeId, String)>,
    radios: Vec<(egui::accesskit::NodeId, String)>,
    visible_texts: Vec<(String, egui::Rect)>,
    rects: Vec<egui::Rect>,
    output: Output,
}

struct Harness {
    ctx: egui::Context,
    state: UiState,
    now: Instant,
}

impl Harness {
    fn new() -> Self {
        let ctx = egui::Context::default();
        ui::install_fonts(&ctx);
        Harness {
            ctx,
            state: UiState::new(Instant::now()),
            now: Instant::now(),
        }
    }

    fn frame(
        &mut self,
        vm: &ViewModel,
        animate: bool,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> Frame {
        let mut input = egui::RawInput::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        input.screen_rect = Some(rect);
        input.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                inner_rect: Some(rect),
                ..Default::default()
            },
        );
        input.events = events;
        let env = Env {
            now: self.now,
            animate,
        };
        let mut produced = Output::default();
        let state = &mut self.state;
        let output = self.ctx.run_ui(input, |ui| {
            produced = ui::draw(ui, vm, state, env);
        });
        let mut frame = Frame {
            texts: Vec::new(),
            text_clips: Vec::new(),
            buttons: Vec::new(),
            sliders: Vec::new(),
            radios: Vec::new(),
            visible_texts: Vec::new(),
            rects: Vec::new(),
            output: produced,
        };
        if let Some(update) = &output.platform_output.accesskit_update {
            for (id, node) in &update.nodes {
                let group = match node.role() {
                    egui::accesskit::Role::Button => &mut frame.buttons,
                    egui::accesskit::Role::Slider => &mut frame.sliders,
                    egui::accesskit::Role::RadioButton => &mut frame.radios,
                    _ => continue,
                };
                if let Some(label) = node.label() {
                    group.push((*id, label.to_owned()));
                }
            }
        }
        for clipped in &output.shapes {
            collect(&clipped.shape, clipped.clip_rect, &mut frame);
        }
        assert!(
            output
                .viewport_output
                .values()
                .all(|viewport| viewport.commands.iter().all(|command| !matches!(
                    command,
                    egui::ViewportCommand::Close
                        | egui::ViewportCommand::Minimized(true)
                        | egui::ViewportCommand::Visible(false)
                ))),
            "drawing widgets must not hide or close the native window"
        );
        output.drop_without_applying_deltas();
        frame
    }

    /// Two frames: the first one sizes the panels and the font atlas, the second is the window.
    fn settle(&mut self, vm: &ViewModel, animate: bool) -> Frame {
        self.frame(vm, animate, SIZE, Vec::new());
        self.frame(vm, animate, SIZE, Vec::new())
    }
}

fn collect(shape: &Shape, clip_rect: egui::Rect, frame: &mut Frame) {
    match shape {
        Shape::Text(text) => {
            let bounds = text.galley.mesh_bounds.translate(text.pos.to_vec2());
            frame.texts.push((text.galley.text().to_owned(), bounds));
            frame.text_clips.push(clip_rect);
            if clip_rect.contains_rect(bounds) {
                let painted = text
                    .galley
                    .rows
                    .iter()
                    .flat_map(|row| &row.glyphs)
                    .map(|glyph| glyph.chr)
                    .collect();
                frame.visible_texts.push((painted, bounds));
            }
        }
        Shape::Rect(rect) => frame.rects.push(rect.rect),
        Shape::Vec(shapes) => shapes
            .iter()
            .for_each(|shape| collect(shape, clip_rect, frame)),
        _ => {}
    }
}

fn shows(frame: &Frame, needle: &str) -> bool {
    frame.texts.iter().any(|(text, _)| text.contains(needle))
}

fn expect(frame: &Frame, needles: &[&str]) {
    for needle in needles {
        assert!(
            shows(frame, needle),
            "missing {needle:?} in {:?}",
            frame.texts
        );
    }
}

/// A connected window with two computers, the layout document and an owner's status.
fn connected() -> ViewModel {
    let mut vm = view();
    vm.on_connected("endpoint");
    vm.config.listen_address = "192.168.1.24".to_owned();
    vm.apply(event(Msg::Status(status_with("LOCAL"))));
    vm.apply(event(Msg::TopologyDoc(two_node_doc(14))));
    vm
}

#[test]
fn profile_offer_on_reconnection_leaves_the_map_title_and_add_action_visible() {
    use bifrost_gui::view_model::profiles::Edit;
    use ui_text::{text, Key};
    let dir = support::ProfileDir::new();
    let mut saved = dir.open();
    saved.look.reduce_motion = true;
    saved.local(&Action::Profile(Edit::Save(
        "Студия у окна — основной монитор".into(),
    )));
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = dir.open();
        vm.look.language = lang;
        let mut doc = two_node_doc(7);
        doc.members[1].online = false;
        vm.apply(event(Msg::TopologyDoc(doc)));
        assert!(vm.profiles.suggestion().is_none());
        vm.apply(event(Msg::TopologyDoc(two_node_doc(7))));
        let mut h = Harness::new();
        let size = egui::vec2(760., 520.);
        h.frame(&vm, false, size, vec![]);
        let frame = h.frame(&vm, false, size, vec![]);
        let pos = |label: &str| {
            frame
                .visible_texts
                .iter()
                .find(|(t, _)| t == label)
                .unwrap_or_else(|| panic!("missing {label}"))
                .1
        };
        let preview = pos(text(lang, Key::ProfilePreview));
        assert!(preview.top() > pos(&vm.map_title()).bottom());
        assert!(preview.top() > pos(text(lang, Key::AddComputer)).bottom());
        let out = h.frame(&vm, false, size, click_at(preview.center())).output;
        assert_eq!(out.actions, vec![Action::Profile(Edit::Preview(0))]);
    }
}

#[test]
fn profile_preview_cancel_and_confirm_are_distinct_gestures_in_both_languages() {
    use bifrost_gui::view_model::profiles::Edit;
    use ui_text::{text, Key};
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let dir = support::ProfileDir::new();
        let mut vm = dir.open();
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        vm.look.field = FieldMode::Off;
        vm.local(&Action::ToggleModal(Modal::Profiles));
        vm.local(&Action::Profile(Edit::Name("Studio".into())));
        let mut h = Harness::new();
        let click = |h: &mut Harness, vm: &mut ViewModel, k| {
            h.settle(vm, false);
            let at = text_position(h, vm, text(lang, k));
            let acts = h.frame(vm, false, SIZE, click_at(at)).output.actions;
            assert_eq!(acts.len(), 1, "{k:?} {acts:?}");
            vm.local(&acts[0]);
        };
        click(&mut h, &mut vm, Key::ProfileSave);
        vm.look.field = FieldMode::Attract;
        click(&mut h, &mut vm, Key::ProfilePreview);
        let frame = h.settle(&vm, false);
        expect(
            &frame,
            &[
                "Studio",
                text(lang, Key::ProfilePrivacy),
                text(lang, Key::Apply),
            ],
        );
        click(&mut h, &mut vm, Key::Cancel);
        assert_eq!(vm.look.field, FieldMode::Attract);
        click(&mut h, &mut vm, Key::ProfilePreview);
        click(&mut h, &mut vm, Key::Apply);
        assert_eq!(vm.look.field, FieldMode::Off);
        click(&mut h, &mut vm, Key::ProfileUndo);
        click(&mut h, &mut vm, Key::Apply);
        assert_eq!(vm.look.field, FieldMode::Attract);
        assert!(vm.take_outgoing().is_empty());
    }
}

#[test]
fn the_main_screen_prioritises_screens_and_reserves_pairing_for_add_computer() {
    let mut vm = connected();
    let mut harness = Harness::new();
    let frame = harness.settle(&vm, false);
    expect(
        &frame,
        &[
            "BIFROST",
            "Ввод здесь",
            "2 компьютера · 2 экрана",
            "Workstation",
            "linux-box",
            "ввод здесь",
            "в сети",
            "Добавить компьютер",
        ],
    );
    for hidden in [
        "192.168.1.24",
        ":47901",
        "1920×1080",
        "ОКНО СОПРЯЖЕНИЯ",
        "КОД СОПРЯЖЕНИЯ",
    ] {
        assert!(!shows(&frame, hidden), "{hidden}");
    }
    let at = text_position(&mut harness, &vm, "Добавить компьютер");
    let clicked = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(clicked.output.actions.contains(&Action::ToggleDock));
    vm.local(&Action::ToggleDock);
    let frame = harness.settle(&vm, false);
    expect(
        &frame,
        &[
            "ЭТОТ КОМПЬЮТЕР",
            "ОКНО СОПРЯЖЕНИЯ",
            "ПОДКЛЮЧИТЬСЯ ПО АДРЕСУ",
            "КОД СОПРЯЖЕНИЯ",
            "Открыть окно сопряжения",
            "Подключиться",
            "Код появится после подключения",
            "192.168.1.24",
            ":47901",
        ],
    );
    for removed in [
        "Связь краёв",
        "Сюда идёт ввод",
        "Размер приблизительный",
        "Тяните компьютер — края примагнитятся",
        "Ввод ",
        "осн.",
        "← ввод",
        "ввод →",
    ] {
        assert!(
            !frame.texts.iter().any(|(text, _)| text == removed),
            "{removed} must not be drawn"
        );
    }
}

#[test]
fn the_header_names_the_real_target_and_returns_explicitly_even_when_the_link_fails() {
    use ui_text::{text, Key, Lang};
    for lang in [Lang::Ru, Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        let mut s = status_with("REMOTE");
        s.transition_disabled_reason = "Peer gone".into();
        s.rtt_p95_us = 4_000;
        vm.apply(event(Msg::Status(s)));
        let mut harness = Harness::new();
        let frame = harness.settle(&vm, false);
        let top = |needle: &str| {
            frame
                .visible_texts
                .iter()
                .any(|(label, rect)| rect.top() < 60.0 && label.contains(needle))
        };
        assert!(top(&vm.focus_line()));
        assert!(!top(&vm.config.listen_address));
        assert!(top(text(lang, Key::FastConnection)));
        let at = text_position(&mut harness, &vm, text(lang, Key::ReturnInput));
        let click = harness.frame(&vm, false, SIZE, click_at(at));
        assert!(click.output.actions.iter().any(|a| matches!(a.wire(),
            Some((_, Msg::SwitchTo(command))) if command.peer.is_empty())));
        vm.apply(event(Msg::Status(status_with("LOCAL"))));
        let frame = harness.frame(&vm, false, SIZE, click_at(at));
        assert!(!frame.output.actions.contains(&Action::ReturnInput));
    }
}

#[test]
fn empty_and_disabled_discovery_preserve_map_labels_and_manual_pairing() {
    for enabled in [true, false] {
        let mut vm = connected();
        vm.status.as_mut().unwrap().discovery_enabled = enabled;
        vm.local(&Action::ToggleDock);
        let mut harness = Harness::new();
        let frame = harness.settle(&vm, false);
        expect(
            &frame,
            &[
                "ПОДКЛЮЧИТЬСЯ ПО АДРЕСУ",
                ui_text::text(
                    vm.look.language,
                    if enabled {
                        ui_text::Key::NoNearbyComputers
                    } else {
                        ui_text::Key::DiscoveryDisabled
                    },
                ),
            ],
        );
    }
}

#[test]
fn discovered_rows_keep_identity_and_manual_pairing_visible() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for theme in [Theme::Light, Theme::Dark] {
            for size in [egui::vec2(1280.0, 720.0), egui::vec2(1745.0, 1091.0)] {
                let mut vm = connected();
                vm.look.language = lang;
                vm.look.theme = theme;
                vm.status.as_mut().unwrap().discovered_peers = vec![
                    ipc::DiscoveredPeer {
                        node_id: "cc".repeat(32),
                        display_name: "STUDIO-PC".to_owned(),
                        address: "192.168.1.37:47901".to_owned(),
                        system_name: "Windows 11".to_owned(),
                        pairing_open: true,
                        protocol_version: 1,
                        supports_pairing_requests: true,
                    },
                    ipc::DiscoveredPeer {
                        node_id: "dd".repeat(32),
                        display_name: "LINUX-LAPTOP".to_owned(),
                        address: "192.168.1.42:47901".to_owned(),
                        system_name: "Linux".to_owned(),
                        pairing_open: false,
                        protocol_version: 1,
                        supports_pairing_requests: true,
                    },
                ];
                vm.local(&Action::ToggleDock);
                let address = "192.168.1.60:47901";
                vm.pairing.address = address.to_owned();
                let mut harness = Harness::new();
                harness.frame(&vm, false, size, Vec::new());
                let frame = harness.frame(&vm, false, size, Vec::new());
                expect(
                    &frame,
                    &[
                        "STUDIO-PC",
                        "192.168.1.37:47901",
                        "Windows 11",
                        "LINUX-LAPTOP",
                        "192.168.1.42:47901",
                        "Linux",
                        ui_text::text(lang, ui_text::Key::PairingWindowOpen),
                    ],
                );
                for (text, bounds) in &frame.texts {
                    if text.contains("STUDIO-PC") || text.contains("LINUX-LAPTOP") {
                        assert!(bounds.top() >= 0.0 && bounds.bottom() < size.y);
                    }
                }
                let manual_address = frame
                    .texts
                    .iter()
                    .find(|(label, _)| label == address)
                    .expect("manual pairing remains visible beside discovered computers")
                    .1;
                assert!(manual_address.top() >= 0.0 && manual_address.bottom() < size.y);
                harness.frame(&vm, false, size, click_at(manual_address.center()));
                let frame = harness.frame(&vm, false, size, vec![key(egui::Key::Enter)]);
                assert_eq!(
                    frame.output.actions,
                    vec![Action::PairWith(address.to_owned())]
                );
            }
        }
    }
}

#[test]
fn a_link_whose_display_is_missing_is_named_on_the_map() {
    // Nothing is said while every link names a display that was reported.
    let mut harness = Harness::new();
    let frame = harness.settle(&connected(), false);
    assert!(
        !shows(&frame, "неактивна"),
        "a usable link earns no notice: {:?}",
        frame.texts
    );

    let end = |node: &str, display: &str, edge: &str| {
        Some(ipc::EndpointView {
            node_id: node.to_owned(),
            display_id: display.to_owned(),
            edge: edge.to_owned(),
            segment_start: 100.0,
            segment_end: 500.0,
        })
    };
    let mut vm = connected();
    let mut doc = two_node_doc(15);
    doc.links = vec![ipc::LinkView {
        id: "contact".to_owned(),
        from: end(SELF_NODE, "\\\\.\\DISPLAY1", "RIGHT"),
        to: end(PEER_NODE, "eDP-1", "LEFT"),
        bidirectional: true,
        active: false,
        inactive_reason: "eDP-1".to_owned(),
        auto_displays: Vec::new(),
        ..Default::default()
    }];
    vm.apply(event(Msg::TopologyDoc(doc)));

    let frame = harness.settle(&vm, false);
    expect(
        &frame,
        &["Связь contact неактивна: экран «eDP-1» не найден"],
    );
}

#[test]
fn first_connection_goes_from_discovery_to_sas_then_only_the_verified_pair_can_be_positioned() {
    use bifrost_gui::view_model::{
        setup::{Edit, Page},
        Request, Side,
    };
    use ui_text::{text, Key, Lang};
    for (lang, theme) in [(Lang::Ru, Theme::Dark), (Lang::En, Theme::Light)] {
        let mut vm = view();
        vm.look.language = lang;
        vm.look.theme = theme;
        vm.settings.first_run = true;
        let mut status = status_with("LOCAL");
        status.members.clear();
        status.connected = false;
        status.discovered_peers = vec![ipc::DiscoveredPeer {
            node_id: PEER_NODE.into(),
            display_name: "LAPTOP".into(),
            system_name: "Linux".into(),
            address: "192.168.1.12:47901".into(),
            supports_pairing_requests: true,
            ..Default::default()
        }];
        vm.apply(event(Msg::Status(status.clone())));
        let mut h = Harness::new();
        let frame = h.settle(&vm, false);
        expect(
            &frame,
            &[
                text(lang, Key::GuideFind),
                "LAPTOP",
                text(lang, Key::Connect),
            ],
        );
        assert!(!shows(&frame, "192.168.1.12:47901"));
        let click = |h: &mut Harness, vm: &ViewModel, k| {
            h.settle(vm, false);
            let at = text_position(h, vm, text(lang, k));
            h.frame(vm, false, SIZE, click_at(at)).output.actions
        };
        assert!(click(&mut h, &vm, Key::GuideManual).contains(&Action::Setup(Edit::Manual(true))));
        vm.local(&Action::Setup(Edit::Manual(true)));
        expect(
            &h.settle(&vm, false),
            &[
                text(lang, Key::OpenThePairingWindow2),
                text(lang, Key::ConnectByAddress2),
            ],
        );
        vm.local(&Action::Setup(Edit::Manual(false)));
        let connect = Action::connect_discovered(&status.discovered_peers[0]);
        assert!(click(&mut h, &vm, Key::Connect).contains(&connect));
        vm.local(&connect);
        let mut prompt = pairing_prompt();
        prompt.peer_fingerprint = vec!["bb22"; 16].join(":");
        vm.apply(event(Msg::PairingPrompt(prompt.clone())));
        let frame = h.settle(&vm, false);
        expect(
            &frame,
            &[
                text(lang, Key::GuideCompare),
                text(lang, Key::GuideCompareHint),
            ],
        );
        assert!(
            click(&mut h, &vm, Key::YesTheyMatch).contains(&Action::Answer {
                attempt_id: prompt.attempt_id.clone(),
                approve: true
            })
        );
        let id = vm.begin_request(Request::PairingAnswer, Instant::now());
        vm.apply(support::answer(
            id,
            Msg::OpResult(ipc::OpResult {
                ok: true,
                ..Default::default()
            }),
        ));
        expect(&h.settle(&vm, false), &[text(lang, Key::GuideWaiting)]);
        let result = |ceremony_id| {
            event(Msg::PairingResult(ipc::PairingResult {
                outcome: ipc::PairingOutcome::Paired as i32,
                peer_name: "LAPTOP".into(),
                ceremony_id,
                ..Default::default()
            }))
        };
        vm.apply(result(vec![99; 16]));
        assert_eq!(vm.pairing.guide.as_ref().unwrap().page, Page::Find);
        vm.apply(result(prompt.attempt_id));
        expect(
            &h.settle(&vm, false),
            &[text(lang, Key::GuideWaitingForPeer)],
        );
        let mut wrong = status_with("LOCAL");
        wrong.members[1].node_id = "cc".repeat(32);
        wrong.members[1].display_name = "LAPTOP".into();
        vm.apply(event(Msg::Status(wrong)));
        vm.apply(event(Msg::TopologyDoc(two_node_doc(2))));
        expect(
            &h.settle(&vm, false),
            &[text(lang, Key::GuideWaitingForPeer)],
        );
        vm.apply(event(Msg::Status(status_with("LOCAL"))));
        let place = Action::PlacePeer {
            node_id: PEER_NODE.into(),
            side: Side::Left,
        };
        assert!(click(&mut h, &vm, Key::Left).contains(&place));
        vm.local(&place);
        assert!(vm.editor.save.sent.is_some());
        assert_eq!(
            vm.pairing.guide.as_ref().unwrap().page,
            Page::Placed(Side::Left)
        );
        vm.local(&Action::Setup(Edit::Close));
        assert!(vm.pairing.guide.is_none());
        vm.apply(event(Msg::Status(status_with("LOCAL"))));
        assert!(vm.pairing.guide.is_none());
    }
}

#[test]
fn checking_a_bridge_needs_a_matching_round_trip_and_never_grants_optional_permissions() {
    use bifrost_gui::view_model::setup::{Edit, Page};
    use ui_text::{text, Key};
    let mut vm = connected();
    let lang = vm.look.language;
    let mut doc = two_node_doc(15);
    doc.links.push(ipc::LinkView {
        id: "cross".into(),
        from: Some(ipc::EndpointView {
            node_id: SELF_NODE.into(),
            edge: "RIGHT".into(),
            ..Default::default()
        }),
        to: Some(ipc::EndpointView {
            node_id: PEER_NODE.into(),
            edge: "LEFT".into(),
            ..Default::default()
        }),
        active: true,
        bidirectional: true,
        ..Default::default()
    });
    vm.apply(event(Msg::TopologyDoc(doc)));
    let start = Action::Setup(Edit::Check("cross".into()));
    let s = vm.status.as_mut().unwrap();
    s.clipboard_enabled = false;
    s.features.clear();
    vm.local(&start);
    assert!(vm.take_outgoing().is_empty());
    let mut s = status_with("LOCAL");
    s.clipboard_enabled = false;
    s.capabilities_unavailable.push("CAPTURE".into());
    vm.apply(event(Msg::Status(s.clone())));
    vm.local(&start);
    assert!(vm.take_outgoing().is_empty());
    s.capabilities_unavailable.clear();
    vm.apply(event(Msg::Status(s.clone())));
    vm.local(&start);
    let sent = vm.take_outgoing();
    let [(id, Msg::TryTransition(request))] = sent.as_slice() else {
        panic!("expected one read-only crossing check")
    };
    assert!(request.observe_only && request.from.is_none() && request.to.is_none());
    let progress = |trial_id, stage| {
        event(Msg::TransitionProgress(ipc::TransitionProgress {
            trial_id,
            stage,
            remaining_ms: 59000,
        }))
    };
    let mut h = Harness::new();
    vm.apply(support::answer(
        *id,
        progress(*id, ipc::TrialStage::Ready as i32).msg.unwrap(),
    ));
    expect(&h.settle(&vm, false), &[text(lang, Key::GuideOut)]);
    vm.apply(progress(*id, ipc::TrialStage::Away as i32));
    expect(&h.settle(&vm, false), &[text(lang, Key::GuideReturn)]);
    vm.apply(progress(*id + 1, ipc::TrialStage::Returned as i32));
    assert!(!shows(
        &h.settle(&vm, false),
        text(lang, Key::GuideCompleted)
    ));
    vm.apply(progress(*id, ipc::TrialStage::Ready as i32));
    assert!(!shows(
        &h.settle(&vm, false),
        text(lang, Key::GuideCompleted)
    ));
    vm.apply(progress(*id, ipc::TrialStage::Away as i32));
    vm.apply(progress(*id, ipc::TrialStage::Returned as i32));
    assert!(matches!(
        vm.pairing.guide.as_ref().unwrap().page,
        Page::Done(_)
    ));
    let frame = h.settle(&vm, false);
    expect(
        &frame,
        &[
            text(lang, Key::GuideCompleted),
            text(lang, Key::Autostart),
            Modal::Audio.title(lang),
            Modal::Clip.title(lang),
        ],
    );
    assert!(!vm.settings.autostart && !vm.status.as_ref().unwrap().clipboard_enabled);
    assert!(vm.take_outgoing().is_empty());
    s.capabilities_unavailable.push("CAPTURE".into());
    vm.apply(event(Msg::Status(s)));
    let frame = h.settle(&vm, false);
    assert!(!shows(&frame, text(lang, Key::GuideCompleted)));
    expect(&frame, &[text(lang, Key::GuideWaitAccess)]);
}

fn access_event(
    node: egui::accesskit::NodeId,
    action: egui::accesskit::Action,
    data: Option<egui::accesskit::ActionData>,
) -> egui::Event {
    egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
        action,
        target_tree: egui::accesskit::TreeId::ROOT,
        target_node: node,
        data,
    })
}

#[test]
fn keyboard_and_assistive_actions_reach_display_properties_rename_and_zoom_without_a_pointer() {
    use egui::accesskit::Action as Access;
    use ui_text::{text, Key};
    let vm = connected();
    let mut h = Harness::new();
    h.ctx.enable_accesskit();
    let frame = h.settle(&vm, false);
    let display = frame
        .buttons
        .iter()
        .find(|(_, s)| s.contains("Workstation"))
        .unwrap()
        .0;
    let zoom = frame
        .buttons
        .iter()
        .find(|(_, s)| s == text(vm.look.language, Key::ZoomInMap))
        .unwrap()
        .0;
    let update = h.frame(
        &vm,
        false,
        SIZE,
        vec![access_event(zoom, Access::Click, None)],
    );
    assert!(
        matches!(update.output.actions.as_slice(),[Action::SetLook(l)] if l.zoom_percent>vm.look.zoom_percent)
    );
    h.frame(
        &vm,
        false,
        SIZE,
        vec![access_event(display, Access::Focus, None)],
    );
    h.settle(&vm, false);
    let frame = h.frame(&vm, false, SIZE, vec![key(egui::Key::F2)]);
    assert!(frame
        .output
        .actions
        .contains(&Action::EditName(Some("Workstation".into()))));
    let mut h = Harness::new();
    h.ctx.enable_accesskit();
    h.settle(&vm, false);
    h.frame(
        &vm,
        false,
        SIZE,
        vec![access_event(display, Access::Click, None)],
    );
    let open = h.settle(&vm, false);
    expect(&open, &[text(vm.look.language, Key::DisplayProperties)]);
    let close = open
        .buttons
        .iter()
        .find(|(_, s)| s == text(vm.look.language, Key::ClosePanel))
        .unwrap()
        .0;
    assert_eq!(
        h.ctx.memory(|m| m.focused().map(|id| id.accesskit_id())),
        Some(close)
    );
    h.frame(&vm, false, SIZE, vec![key(egui::Key::Escape)]);
    h.settle(&vm, false);
    assert_eq!(
        h.ctx.memory(|m| m.focused().map(|id| id.accesskit_id())),
        Some(display)
    );
}

#[test]
fn horizontal_keys_select_one_radio_option_and_do_not_move_a_background_monitor() {
    use egui::accesskit::Action as Access;
    use ui_text::{text, Key};
    let mut vm = connected();
    vm.look.reduce_motion = true;
    vm.appearance_open = true;
    let mut h = Harness::new();
    h.ctx.enable_accesskit();
    let frame = h.settle(&vm, false);
    let sys = frame
        .radios
        .iter()
        .find(|(_, s)| s == text(vm.look.language, Key::SystemTheme))
        .unwrap()
        .0;
    h.frame(
        &vm,
        false,
        SIZE,
        vec![access_event(sys, Access::Focus, None)],
    );
    h.settle(&vm, false);
    let frame = h.frame(&vm, false, SIZE, vec![key(egui::Key::ArrowLeft)]);
    assert!(
        matches!(frame.output.actions.as_slice(),[Action::SetLook(l)] if l.theme==Theme::Dark && !l.follow_system_theme)
    );
}

#[test]
fn setup_from_a_bridge_has_working_marks_keyboard_cancel_and_an_actual_try_request() {
    use bifrost_gui::view_model::alignment::Edit;
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        let mut doc = two_node_doc(15);
        let end = |node: &str, side: &str| {
            Some(ipc::EndpointView {
                node_id: node.into(),
                display_id: "auto".into(),
                edge: side.into(),
                ..Default::default()
            })
        };
        doc.links.push(ipc::LinkView {
            id: "cross".into(),
            from: end(SELF_NODE, "RIGHT"),
            to: end(PEER_NODE, "LEFT"),
            bidirectional: true,
            active: true,
            ..Default::default()
        });
        vm.apply(event(Msg::TopologyDoc(doc)));
        let mut harness = Harness::new();
        harness.ctx.enable_accesskit();
        let buttons = harness.settle(&vm, false).buttons;
        let bridge = buttons
            .iter()
            .find(|(_, s)| s.contains("Workstation") && s.contains("linux-box"))
            .expect("accessible bridge without any pointer event")
            .0;
        harness.frame(
            &vm,
            false,
            SIZE,
            vec![access_event(bridge, egui::accesskit::Action::Focus, None)],
        );
        harness.frame(&vm, false, SIZE, vec![key(egui::Key::Space)]);
        harness.settle(&vm, false);
        assert_eq!(
            harness.state.selected_bridge.as_deref(),
            Some(vm.map_model().links[0].bridge_id.as_str())
        );
        let at = text_position(
            &mut harness,
            &vm,
            ui_text::text(lang, ui_text::Key::AlignTransition),
        );
        let out = harness.frame(&vm, false, SIZE, click_at(at)).output;
        assert!(out
            .actions
            .contains(&Action::Align(Edit::Open("cross".into()))));
        for action in out.actions {
            vm.local(&action);
        }
        let small = egui::vec2(760.0, 520.0);
        harness.frame(&vm, false, small, vec![]);
        let frame = harness.frame(&vm, false, small, vec![]);
        use egui::accesskit::{Action as Access, ActionData};
        let slider = frame
            .sliders
            .iter()
            .find(|(_, s)| s == "Workstation")
            .unwrap()
            .0;
        for (mode, value, expected) in [
            (Access::SetValue, Some(ActionData::NumericValue(72.0)), 0.72),
            (Access::Decrement, None, 0.715),
            (Access::Increment, None, 0.72),
        ] {
            let out = harness
                .frame(&vm, false, small, vec![access_event(slider, mode, value)])
                .output;
            for action in out.actions {
                vm.local(&action);
            }
            assert!((vm.alignment.as_ref().unwrap().sides[0].mark - expected).abs() < 0.00001);
        }
        assert!(harness
            .frame(
                &vm,
                false,
                small,
                vec![access_event(
                    slider,
                    Access::SetValue,
                    Some(ActionData::NumericValue(f64::NAN))
                )]
            )
            .output
            .actions
            .is_empty());
        let apply = ui_text::text(lang, ui_text::Key::TryTransition);
        assert!(
            frame
                .visible_texts
                .iter()
                .any(|(s, r)| s == apply && r.bottom() <= small.y),
            "{:?}",
            frame.visible_texts
        );
        let at = frame
            .visible_texts
            .iter()
            .find(|(s, _)| s == "Workstation")
            .unwrap()
            .1
            .center()
            + egui::vec2(0.0, 28.0);
        let out = harness.frame(&vm, false, small, click_at(at)).output;
        for action in &out.actions {
            vm.local(action);
        }
        let mark = vm.alignment.as_ref().unwrap().sides[0].mark;
        assert!(mark > 0.5);
        let out = harness
            .frame(&vm, false, small, vec![key(egui::Key::ArrowUp)])
            .output;
        for action in &out.actions {
            vm.local(action);
        }
        assert!(vm.alignment.as_ref().unwrap().sides[0].mark < mark);
        let out = harness
            .frame(&vm, false, small, vec![key(egui::Key::Escape)])
            .output;
        assert!(out.actions.contains(&Action::Align(Edit::Close)));
        vm.local(&Action::Align(Edit::Close));
        assert!(vm.take_outgoing().is_empty());
        // A cooldown on another edge is not a permanent ban on this trial.
        vm.status.as_mut().unwrap().transition_disabled_reason = "another route".into();
        vm.local(&Action::Align(Edit::Open("cross".into())));
        harness.settle(&vm, false);
        let at = text_position(&mut harness, &vm, apply);
        let out = harness.frame(&vm, false, SIZE, click_at(at)).output;
        for action in out.actions {
            vm.local(&action);
        }
        assert!(matches!(
            vm.take_outgoing().as_slice(),
            [(_, Msg::TryTransition(_))]
        ));
    }
}

#[test]
fn dropping_on_a_monitor_only_stages_the_path_and_sends_to_the_reviewed_authenticated_peer() {
    use bifrost_gui::view_model::files::Edit;
    use ui_text::{text, Key};
    let mut vm = connected();
    vm.look.reduce_motion = true;
    vm.look.zoom_percent = 110;
    vm.look.pan_x = -25;
    let s = vm.status.as_mut().unwrap();
    s.files_enabled = true;
    s.members[1].files_enabled = true;
    let mut h = Harness::new();
    h.settle(&vm, false);
    let node = |id: &str| {
        h.ctx
            .read_response(egui::Id::new(("mon", &id.to_owned(), 0_usize)))
            .unwrap()
            .rect
            .center()
    };
    let (here, there) = (node(SELF_NODE), node(PEER_NODE));
    #[derive(Debug)]
    struct DropPath(std::path::PathBuf);
    impl egui::DroppedFile for DropPath {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            panic!("a drop must not read file content ahead of explicit send")
        }
    }
    let path = std::env::temp_dir().join("Отчёт 1.pdf");
    let drop_at = |h: &mut Harness, vm: &ViewModel, p: egui::Pos2, count| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE)),
            events: vec![egui::Event::PointerMoved(p)],
            dropped_files: vec![
                std::sync::Arc::new(DropPath(path.clone()))
                    as egui::DroppedFileHandle;
                count
            ],
            ..Default::default()
        };
        let mut actions = vec![];
        let result = h.ctx.run_ui(input, |ui| {
            actions = ui::draw(
                ui,
                vm,
                &mut h.state,
                Env {
                    now: h.now,
                    animate: false,
                },
            )
            .actions;
        });
        result.drop_without_applying_deltas();
        assert!(actions.iter().all(|a| a.wire().is_none()));
        actions
            .into_iter()
            .find(|a| matches!(a, Action::File(_)))
            .unwrap()
    };
    assert!(matches!(
        drop_at(&mut h, &vm, here, 1),
        Action::File(Edit::Review { target: None, .. })
    ));
    assert_eq!(
        drop_at(&mut h, &vm, there, 2),
        Action::File(Edit::InvalidDrop)
    );
    let stage = drop_at(&mut h, &vm, there, 1);
    vm.local(&stage);
    assert_eq!(vm.settings.files.peer.as_deref(), Some(PEER_NODE));
    assert_eq!(vm.modal, Some(Modal::Files));
    h.settle(&vm, false);
    let send = text_position(&mut h, &vm, text(vm.look.language, Key::SendFile));
    let out = h.frame(&vm, false, SIZE, click_at(send));
    assert!(out.output.actions.iter().any(|a|matches!(a.wire(),Some((_,Msg::SendFile(f))) if f.path==path.to_str().unwrap() && f.peer_node_id==config::node_id_from_hex(PEER_NODE).unwrap())));
    vm.on_disconnected("closed".into());
    assert!(vm.settings.files.path.is_empty() && vm.settings.files.peer.is_none());
    assert!(!shows(
        &h.settle(&vm, false),
        text(vm.look.language, Key::SendFile)
    ));
}

#[test]
fn file_drag_requires_a_fresh_primary_gesture_on_a_saved_local_file() {
    use bifrost_gui::view_model::files::Edit;
    use ui_text::{text, Key};
    let mut vm = connected();
    vm.look.reduce_motion = true;
    vm.modal = Some(Modal::Files);
    let mut s = status_with("LOCAL");
    s.files_enabled = true;
    s.backend = "platform-x11".into();
    s.file_transfer = Some(ipc::FileTransfer {
        handle: vec![8; 16],
        name: "report.txt".into(),
        peer_node_id: PEER_NODE.into(),
        incoming: true,
        phase: ipc::FilePhase::Receiving as i32,
        size: 100,
        ..Default::default()
    });
    vm.apply(event(Msg::Status(s.clone())));
    let hint = text(vm.look.language, Key::DragSavedFile);
    let mut h = Harness::new();
    assert!(!shows(&h.settle(&vm, false), hint));
    s.file_transfer.as_mut().unwrap().phase = ipc::FilePhase::Saved as i32;
    s.backend = "platform-wayland".into();
    vm.apply(event(Msg::Status(s.clone())));
    assert!(!shows(&h.settle(&vm, false), hint));
    s.backend = "platform-win".into();
    vm.apply(event(Msg::Status(s)));
    assert!(shows(&h.settle(&vm, false), hint));
    let p = text_position(&mut h, &vm, "report.txt");
    let press = egui::Event::PointerButton {
        pos: p,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    };
    let down = h.frame(&vm, false, SIZE, vec![egui::Event::PointerMoved(p), press]);
    assert!(down.output.actions.is_empty());
    let gesture = h.frame(
        &vm,
        false,
        SIZE,
        vec![egui::Event::PointerMoved(p + egui::vec2(30., 15.))],
    );
    assert_eq!(
        gesture.output.actions,
        vec![Action::File(Edit::Drag(vec![8; 16]))]
    );
    assert!(gesture.output.actions[0].wire().is_none());
}

#[test]
fn file_clipboard_is_review_only_and_a_late_path_cannot_reopen_the_dialog() {
    use bifrost_gui::view_model::{files::Edit, Request};
    use ui_text::{text, Key};
    let mut vm = connected();
    vm.look.reduce_motion = true;
    vm.status.as_mut().unwrap().files_enabled = true;
    vm.local(&Action::ToggleModal(Modal::Files));
    let mut h = Harness::new();
    h.settle(&vm, false);
    let at = text_position(&mut h, &vm, text(vm.look.language, Key::FromFileClipboard));
    let stage = h.frame(&vm, false, SIZE, click_at(at)).output.actions;
    assert_eq!(stage, vec![Action::File(Edit::FromClipboard)]);
    let request = stage[0].wire().unwrap();
    assert!(
        matches!(request,(Request::ReadFile,Msg::FileClipboardRequest(ref q)) if q.saved_handle.is_empty())
    );
    let sample = std::env::temp_dir().join("report.txt");
    let selected = || {
        Msg::FileSelection(ipc::FileSelection {
            path: sample.to_str().unwrap().into(),
        })
    };
    vm.local(&stage[0]);
    let id = vm.begin_request(request.0, h.now);
    vm.apply(support::answer(id, selected()));
    assert_eq!(vm.settings.files.name(), Some("report.txt"));
    assert!(vm
        .take_outgoing()
        .iter()
        .all(|(_, m)| !matches!(m, Msg::SendFile(_))));
    vm.local(&stage[0]);
    let id = vm.begin_request(request.0, h.now);
    vm.local(&Action::CloseModal);
    vm.apply(support::answer(id, selected()));
    assert!(vm.settings.files.path.is_empty() && vm.modal.is_none());
    let mut s = status_with("LOCAL");
    s.files_enabled = true;
    s.file_transfer = Some(ipc::FileTransfer {
        handle: vec![9; 16],
        name: "report.txt".into(),
        peer_node_id: PEER_NODE.into(),
        incoming: true,
        phase: ipc::FilePhase::Saved as i32,
        size: 100,
        ..Default::default()
    });
    vm.apply(event(Msg::Status(s)));
    vm.local(&Action::ToggleModal(Modal::Files));
    h.settle(&vm, false);
    let at = text_position(&mut h, &vm, text(vm.look.language, Key::CopyReceivedFile));
    let actions = h.frame(&vm, false, SIZE, click_at(at)).output.actions;
    assert!(
        matches!(actions[0].wire(),Some((Request::CopyFile,Msg::FileClipboardRequest(c))) if c.saved_handle==vec![9;16])
    );
    vm.status.as_mut().unwrap().file_clipboard = false;
    assert!(!shows(
        &h.settle(&vm, false),
        text(vm.look.language, Key::CopyReceivedFile)
    ));
}

#[test]
fn incoming_file_is_never_accepted_by_the_status_notification_or_escape() {
    use ui_text::{text, Key};
    for (lang, theme) in [
        (ui_text::Lang::En, Theme::Light),
        (ui_text::Lang::Ru, Theme::Dark),
    ] {
        let mut vm = connected();
        vm.look.theme = theme;
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        let mut s = status_with("LOCAL");
        s.files_enabled = true;
        s.file_transfer = Some(ipc::FileTransfer {
            handle: vec![9; 16],
            name: "report.bin".into(),
            peer_node_id: PEER_NODE.into(),
            incoming: true,
            phase: ipc::FilePhase::Incoming as i32,
            size: 45000,
            ..Default::default()
        });
        vm.apply(event(Msg::Status(s.clone())));
        assert_eq!(vm.modal, Some(Modal::Files));
        assert!(vm
            .take_outgoing()
            .iter()
            .all(|(_, m)| !matches!(m, Msg::FileDecision(_))));
        let mut h = Harness::new();
        let frame = h.settle(&vm, false);
        expect(
            &frame,
            &[
                "linux-box",
                "report.bin",
                text(lang, Key::FileAccept),
                text(lang, Key::FileDecline),
            ],
        );
        let esc = h.frame(&vm, false, SIZE, vec![key(egui::Key::Escape)]);
        assert!(esc.output.actions.iter().all(|a| a.wire().is_none()));
        for a in esc.output.actions {
            vm.local(&a);
        }
        vm.apply(event(Msg::Status(s)));
        assert_eq!(vm.modal, None);
        vm.local(&Action::ToggleModal(Modal::Files));
        h.settle(&vm, false);
        for (button, choice) in [
            (Key::FileDecline, ipc::FileChoice::Decline),
            (Key::FileAccept, ipc::FileChoice::Accept),
        ] {
            let at = text_position(&mut h, &vm, text(lang, button));
            let actions = h.frame(&vm, false, SIZE, click_at(at)).output.actions;
            assert!(actions.iter().any(|a|matches!(a.wire(),Some((_,Msg::FileDecision(d))) if d.handle==vec![9;16] && d.choice()==choice)));
        }
    }
}

#[test]
fn a_monitor_opens_its_details_without_covering_the_map_even_in_the_smallest_window() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        for size in [egui::vec2(760.0, 520.0), SIZE] {
            let mut harness = Harness::new();
            let id = egui::Id::new(("mon", &SELF_NODE.to_owned(), 0_usize));
            harness.frame(&vm, false, size, vec![]);
            let frame = harness.frame(&vm, false, size, vec![]);
            for section in Modal::ALL {
                let name = section.title(lang);
                let caption = frame
                    .visible_texts
                    .iter()
                    .find(|(t, _)| t == name)
                    .unwrap_or_else(|| panic!("missing navigation: {name}"))
                    .1;
                assert!(
                    caption.right() <= size.x && caption.bottom() <= size.y,
                    "{caption:?}"
                );
            }
            let screen = harness.ctx.read_response(id).unwrap().rect;
            let original_width = screen.width();
            assert!(
                screen.width() > size.x * 0.215,
                "the map should use the available width"
            );
            harness.frame(&vm, false, size, click_at(screen.center()));
            // The context exposes the last completed hit pass after run_ui. Resolve it
            // against the same split layout as the painted text, not the pre-click map.
            harness.frame(&vm, false, size, vec![]);
            let frame = harness.frame(&vm, false, size, vec![]);
            let screen = harness.ctx.read_response(id).unwrap().rect;
            let resolution = frame
                .visible_texts
                .iter()
                .find(|(label, _)| label.contains("1920×1080"))
                .expect("resolution in inspector")
                .1;
            let number = frame
                .visible_texts
                .iter()
                .find(|(label, _)| label == "01")
                .expect("the selected monitor remains visible")
                .1;
            assert!(
                screen.contains(number.center()),
                "{size:?}: hit {screen:?} number {number:?}"
            );
            assert!(
                if size.x < 960.0 {
                    resolution.top() >= screen.bottom()
                } else {
                    resolution.left() >= screen.right()
                },
                "{size:?}: inspector {resolution:?} overlaps hit {screen:?}"
            );
            assert!(frame
                .visible_texts
                .iter()
                .any(|(label, _)| label.contains(&vm.config.listen_address)));
            assert!(harness.ctx.memory(|m| m.top_modal_layer().is_none()));
            harness.frame(&vm, false, size, vec![key(egui::Key::Escape)]);
            harness.frame(&vm, false, size, vec![]);
            harness.frame(&vm, false, size, vec![]);
            assert_eq!(
                harness.ctx.read_response(id).unwrap().rect.width(),
                original_width
            );
        }
    }
}

#[test]
fn display_properties_use_only_the_selected_computers_current_report() {
    use ui_text::{text, Key, Lang};
    for lang in [Lang::Ru, Lang::En] {
        for theme in [Theme::Light, Theme::Dark] {
            let mut vm = connected();
            vm.look.language = lang;
            vm.look.theme = theme;
            vm.pairing.expanded = false;
            let mut h = Harness::new();
            h.state.selected_display = Some((PEER_NODE.into(), "eDP-1".into()));
            let heading = text(lang, Key::AdvertisedSupport);
            assert!(!shows(&h.settle(&vm, false), heading), "legacy core");

            let status = vm.status.as_mut().unwrap();
            status.platform_support = Some(ipc::PlatformSupport {
                capture: true,
                image_clipboard: true,
                ..Default::default()
            });
            status.members[1].platform_support = Some(ipc::PlatformSupport {
                receive: true,
                text_clipboard: true,
                ..Default::default()
            });
            let check = |frame: &Frame, label, answer| {
                let pos = frame
                    .visible_texts
                    .iter()
                    .find(|(t, _)| t == text(lang, label))
                    .expect("visible capability")
                    .1;
                assert!(
                    frame.visible_texts.iter().any(|(t, r)| {
                        t == text(lang, answer)
                            && r.left() > pos.right()
                            && (r.center().y - pos.center().y).abs() < 4.0
                    }),
                    "{label:?} should say {answer:?}"
                );
            };
            let remote = h.settle(&vm, false);
            check(&remote, Key::SupportsCapture, Key::No);
            check(&remote, Key::SupportsReceive, Key::Yes);
            check(&remote, Key::SupportClipboardText, Key::Yes);
            check(&remote, Key::SupportClipboardImage, Key::No);
            vm.status.as_mut().unwrap().members[1].online = false;
            assert!(!shows(&h.settle(&vm, false), heading));

            h.state.selected_display = Some((SELF_NODE.into(), r"\\.\DISPLAY1".into()));
            let local = h.settle(&vm, false);
            check(&local, Key::SupportsCapture, Key::Yes);
            check(&local, Key::SupportClipboardImage, Key::Yes);
            let local_heading = text(lang, Key::PlatformSupport);
            expect(&local, &[local_heading]);
            vm.silent = true;
            assert!(!shows(&h.settle(&vm, false), local_heading));
            vm.status.as_mut().unwrap().members[1].online = true;
            vm.on_disconnected("service stopped".into());
            assert!(!shows(&h.settle(&vm, false), local_heading));
            vm.on_connected("new service");
            assert!(!shows(&h.settle(&vm, false), local_heading));
            h.state.selected_display = Some((PEER_NODE.into(), "eDP-1".into()));
            assert!(!shows(&h.settle(&vm, false), heading));
            vm.apply(event(Msg::Status(status_with("LOCAL"))));
            assert!(!shows(&h.settle(&vm, false), heading));
        }
    }
}

#[test]
fn collapsed_pairing_keeps_only_its_clear_expand_handle() {
    let mut vm = connected();
    vm.pairing.expanded = false;
    let mut harness = Harness::new();
    let frame = harness.settle(&vm, false);
    expect(&frame, &["Добавить компьютер"]);
    assert!(!shows(&frame, "Открыть окно сопряжения"));
    let at = text_position(&mut harness, &vm, "Добавить компьютер");
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(frame.output.actions.contains(&Action::ToggleDock));
}

#[test]
fn opening_pairing_from_modal_keeps_root_viewport_and_expands_dock() {
    let mut vm = connected();
    vm.pairing.expanded = false;
    vm.local(&Action::ToggleModal(Modal::Pairs));
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    harness.now += Duration::from_secs(1);
    harness.settle(&vm, false);
    let at = text_position(&mut harness, &vm, "Открыть окно сопряжения");
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(frame
        .output
        .actions
        .contains(&Action::StartPairing { window_s: 120 }));
    for action in frame.output.actions {
        vm.local(&action);
    }
    assert!(vm.pairing.expanded);
    assert_eq!(vm.modal, None);
    for _ in 0..20 {
        harness.now += Duration::from_millis(16);
        let frame = harness.frame(&vm, false, SIZE, Vec::new());
        assert!(!frame.texts.is_empty());
    }
}

#[test]
fn both_themes_draw_the_same_window() {
    let mut vm = connected();
    for theme in [Theme::Light, Theme::Dark] {
        vm.look = Look {
            theme,
            ..Look::default()
        };
        let mut harness = Harness::new();
        let frame = harness.settle(&vm, false);
        expect(&frame, &["BIFROST", "2 компьютера · 2 экрана"]);
    }
}

#[test]
fn a_window_with_no_service_says_so_and_offers_to_start_it() {
    let mut vm = view();
    vm.on_disconnected("no core".to_owned());
    let mut harness = Harness::new();
    let frame = harness.settle(&vm, false);
    expect(
        &frame,
        &["Служба не запущена", "Запустить", "Нет данных от службы"],
    );
    assert!(!shows(&frame, "Служба работает"));
}

/// How many of the service banner's buttons a frame drew: there is only ever one.
fn banner_buttons(frame: &Frame) -> usize {
    frame
        .texts
        .iter()
        .filter(|(drawn, _)| matches!(drawn.as_str(), "Запустить" | "Ещё раз"))
        .count()
}

/// One button in every state of the banner: «Запустить» and off while a start is in flight,
/// «Ещё раз» with the reason once a start has failed.
#[test]
fn the_service_banner_offers_one_button_whatever_it_says() {
    let mut vm = view();
    vm.on_disconnected("no core".to_owned());
    let mut harness = Harness::new();
    let frame = harness.settle(&vm, false);
    expect(&frame, &["Служба не запущена", "Запустить"]);
    assert_eq!(banner_buttons(&frame), 1, "{:?}", frame.texts);
    let at = text_position(&mut harness, &vm, "Запустить");
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(
        frame.output.actions.contains(&Action::StartCore),
        "{:?}",
        frame.output.actions
    );

    // A start in flight: the same button, drawn disabled, and no second one beside it.
    let now = Instant::now();
    let mut waiting = vm.clone();
    waiting.begin_service_start(now);
    let mut harness = Harness::new();
    let frame = harness.settle(&waiting, false);
    expect(&frame, &["Служба не запущена", "Запустить"]);
    assert_eq!(banner_buttons(&frame), 1, "{:?}", frame.texts);
    let at = text_position(&mut harness, &waiting, "Запустить");
    let frame = harness.frame(&waiting, false, SIZE, click_at(at));
    assert!(
        !frame.output.actions.contains(&Action::StartCore),
        "the button is off while a start is in flight: {:?}",
        frame.output.actions
    );

    // The start failed: the reason is on screen and the button asks for another try.
    let mut failed = waiting.clone();
    failed.tick(now + SERVICE_START_TIMEOUT);
    let mut harness = Harness::new();
    let frame = harness.settle(&failed, false);
    expect(
        &frame,
        &[
            "Служба не запущена",
            "Ещё раз",
            "Служба не ответила за 15 с",
        ],
    );
    assert_eq!(banner_buttons(&frame), 1, "{:?}", frame.texts);
    let at = text_position(&mut harness, &failed, "Ещё раз");
    let frame = harness.frame(&failed, false, SIZE, click_at(at));
    assert!(
        frame.output.actions.contains(&Action::StartCore),
        "{:?}",
        frame.output.actions
    );
}

#[test]
fn settings_version_is_a_padded_bottom_row_in_both_languages_and_themes() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for theme in [Theme::Dark, Theme::Light] {
            for size in [egui::vec2(1280.0, 720.0), egui::vec2(1745.0, 1091.0)] {
                let mut vm = connected();
                vm.look.language = lang;
                vm.look.theme = theme;
                vm.local(&Action::ToggleModal(Modal::Settings));
                let mut harness = Harness::new();
                harness.frame(&vm, false, size, Vec::new());
                harness.now += Duration::from_millis(500);
                harness.frame(&vm, false, size, Vec::new());
                let frame = harness.frame(&vm, false, size, Vec::new());
                let bounds = |needle: &str| {
                    frame
                        .texts
                        .iter()
                        .find(|(text, _)| text == needle)
                        .unwrap_or_else(|| panic!("missing {needle:?}"))
                        .1
                };
                let (version_label, language_label, stop) = match lang {
                    ui_text::Lang::Ru => ("ВЕРСИЯ", "ЯЗЫК", "Остановить"),
                    ui_text::Lang::En => ("VERSION", "LANGUAGE", "Stop"),
                };
                let label = bounds(version_label);
                let language = bounds(language_label);
                let value = bounds(concat!("Bifrost ", env!("CARGO_PKG_VERSION")));
                // These are glyph-ink bounds, not the shared galley origin.
                assert!(
                    (label.left() - language.left()).abs() < 6.0,
                    "version label {label:?}, language label {language:?}"
                );
                assert!(label.top() > bounds(stop).bottom());
                assert!(value.left() > label.right());
                let check = bounds(ui_text::text(lang, ui_text::Key::CheckUpdates));
                assert!((value.center().y - check.center().y).abs() < 3.0);
                assert!(check.left() > value.right());
                assert!(
                    frame.rects.iter().any(|rect| {
                        (rect.height() - 44.0).abs() < 1.0 && rect.contains_rect(check)
                    }),
                    "the update check must have the same filled button frame as service controls"
                );
                assert!(value.bottom() < size.y - 16.0);
            }
        }
    }
}

#[test]
fn editing_shortcuts_are_addressed_by_identity_and_reflect_only_confirmed_mappings() {
    use ui_text::{text, Key};
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.reduce_motion = true;
        vm.look.language = lang;
        vm.modal = Some(Modal::Keys);
        let mut s = status_with("LOCAL");
        s.features
            .retain(|v| *v != ipc::GuiFeature::EditingShortcuts as i32);
        vm.apply(event(Msg::Status(s.clone())));
        let mut h = Harness::new();
        assert!(!shows(
            &h.settle(&vm, false),
            text(lang, Key::EditingChoose)
        ));
        s.features.push(ipc::GuiFeature::EditingShortcuts as i32);
        vm.apply(event(Msg::Status(s.clone())));
        let frame = h.settle(&vm, false);
        assert!(shows(&frame, text(lang, Key::EditingChoose)));
        // The same name is also on the background map under the scrim.
        let pos = frame
            .visible_texts
            .iter()
            .rev()
            .find(|(t, _)| t == "linux-box")
            .expect("visible destination in Keys")
            .1
            .center();
        let actions = h.frame(&vm, false, SIZE, click_at(pos)).output.actions;
        assert_eq!(
            actions,
            vec![Action::ChooseEditingPeer(Some(PEER_NODE.into()))]
        );
        vm.local(&actions[0]);
        h.settle(&vm, false);
        let at = text_position(&mut h, &vm, "Ctrl+V → Ctrl+Shift+V");
        let actions = h.frame(&vm, false, SIZE, click_at(at)).output.actions;
        assert_eq!(actions.len(), 1);
        let Some((_, Msg::SetEditingShortcuts(set))) = actions[0].wire() else {
            panic!("expected a local shortcut change")
        };
        assert_eq!(
            set.peer_node_id,
            config::node_id_from_hex(PEER_NODE).unwrap()
        );
        assert_eq!(
            set.rules.unwrap().paste,
            ipc::ShortcutDirection::AddShift as i32
        );
        assert!(vm.status.as_ref().unwrap().members[1]
            .editing_shortcuts
            .is_none());
        s.members[1].editing_shortcuts = set.rules;
        s.members[1].editing_conflict = true;
        vm.apply(event(Msg::Status(s.clone())));
        assert!(shows(
            &h.settle(&vm, false),
            text(lang, Key::EditingConflict)
        ));
        s.members[1].node_id = "cc".repeat(32);
        vm.apply(event(Msg::Status(s)));
        assert!(vm.settings.editing_peer.is_none());
        assert!(!shows(
            &h.settle(&vm, false),
            text(lang, Key::EditingConflict)
        ));
    }
}

#[test]
fn keyboard_preferences_are_local_and_sharing_never_enables_locks_by_default() {
    use ui_text::{text, Key};
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        vm.local(&Action::ToggleModal(Modal::Keys));
        let mut h = Harness::new();
        let frame = h.settle(&vm, false);
        assert!(!shows(&frame, text(lang, Key::ShareLockState)));
        let at = text_position(&mut h, &vm, text(lang, Key::ShareLanguage));
        let request = protocol::ipc::KeyboardPreference {
            mode: "share".into(),
            locks: false,
        };
        assert_eq!(
            h.frame(&vm, false, SIZE, click_at(at)).output.actions,
            vec![Action::SetKeyboard(request.clone())]
        );
        let status = vm.status.as_mut().unwrap();
        status.keyboard = Some(request);
        status.keyboard_locks_available = true;
        assert!(shows(
            &h.settle(&vm, false),
            text(lang, Key::ShareLockState)
        ));
        vm.status.as_mut().unwrap().keyboard_available = false;
        let frame = h.settle(&vm, false);
        assert!(shows(&frame, text(lang, Key::LanguageUnavailable)));
        assert!(!shows(&frame, text(lang, Key::ShareLockState)));
    }
}

#[test]
fn activity_mode_needs_a_capable_source_and_an_explicit_action() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        vm.local(&Action::ToggleModal(Modal::Keys));
        let mut h = Harness::new();
        h.settle(&vm, false);
        let label = ui_text::text(lang, ui_text::Key::ActivityAuto);
        let pos = text_position(&mut h, &vm, label);
        let frame = h.frame(&vm, false, SIZE, click_at(pos));
        assert_eq!(
            frame.output.actions,
            vec![Action::SetActivityOwnership(true)]
        );
        vm.status.as_mut().unwrap().activity_available = false;
        let frame = h.settle(&vm, false);
        assert!(!frame.texts.iter().any(|(s, _)| s == label));
        assert!(frame
            .texts
            .iter()
            .any(|(s, _)| s == ui_text::text(lang, ui_text::Key::ActivityBlocked)));
        vm.status.as_mut().unwrap().follow_activity = true;
        h.settle(&vm, false);
        let pos = text_position(
            &mut h,
            &vm,
            ui_text::text(lang, ui_text::Key::ActivityManual),
        );
        assert_eq!(
            h.frame(&vm, false, SIZE, click_at(pos)).output.actions,
            vec![Action::SetActivityOwnership(false)]
        );
    }
}

#[test]
fn application_rules_show_the_last_app_without_saving_it_on_sight_and_hide_for_unsupported_desktops(
) {
    use ui_text::{text, Key};
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.reduce_motion = true;
        vm.look.language = lang;
        let mut s = status_with("LOCAL");
        s.game_guard_last_app = "Editor.EXE".into();
        s.game_guard_signals = Some(ipc::GameGuardSignals {
            available: true,
            ..Default::default()
        });
        vm.apply(event(Msg::Status(s.clone())));
        vm.settings.game_guard_apps_open = true;
        vm.modal = Some(Modal::Settings);
        let mut h = Harness::new();
        let _ = h.settle(&vm, false);
        let last = text_position(&mut h, &vm, text(lang, Key::AppUseLast));
        let actions = h.frame(&vm, false, SIZE, click_at(last)).output.actions;
        assert!(actions.is_empty());
        let shown = h.settle(&vm, false);
        assert!(shows(&shown, "Editor.EXE"));
        let apply = text_position(&mut h, &vm, text(lang, Key::Apply));
        let actions = h.frame(&vm, false, SIZE, click_at(apply)).output.actions;
        assert!(
            matches!(actions.as_slice(),[Action::SetAppEdge(r)] if r.app=="editor.exe" && r.mode=="smart")
        );
        assert!(vm.status.as_ref().unwrap().app_edges.is_empty());
        s.game_guard_signals = None;
        vm.apply(event(Msg::Status(s.clone())));
        assert!(shows(
            &h.settle(&vm, false),
            text(lang, Key::AppNotDetected)
        ));
        s.backend = "platform-wayland".into();
        vm.apply(event(Msg::Status(s.clone())));
        assert!(!shows(&h.settle(&vm, false), text(lang, Key::AppCrossings)));
        s.backend = "platform-x11".into();
        s.features.clear();
        vm.apply(event(Msg::Status(s)));
        assert!(!shows(&h.settle(&vm, false), text(lang, Key::AppCrossings)));
    }
}

#[test]
fn resume_crossings_is_available_without_altering_game_mode() {
    for lang in [ui_text::Lang::En, ui_text::Lang::Ru] {
        let mut vm = connected();
        vm.look.language = lang;
        let status = vm.status.as_mut().unwrap();
        status.edge_pause_minutes = 14;
        status.game_guard_mode = "always".into();
        vm.local(&Action::ToggleModal(Modal::Settings));
        let mut h = Harness::new();
        h.frame(&vm, false, SIZE, Vec::new());
        h.now += Duration::from_millis(500);
        h.settle(&vm, false);
        let at = text_position(
            &mut h,
            &vm,
            ui_text::text(lang, ui_text::Key::ResumeCrossings),
        );
        let out = h.frame(&vm, false, SIZE, click_at(at)).output;
        assert!(out.actions.contains(&Action::PauseEdges(0)));
        assert!(!out
            .actions
            .iter()
            .any(|a| matches!(a, Action::SetGameGuard(_))));
    }
}

#[test]
fn settings_discovery_and_pairing_toggles_have_independent_stable_interactions() {
    for theme in [Theme::Dark, Theme::Light] {
        let mut vm = connected();
        vm.look.theme = theme;
        vm.status.as_mut().unwrap().discovery_enabled = true;
        vm.status.as_mut().unwrap().accept_pairing_requests = true;
        vm.local(&Action::ToggleModal(Modal::Settings));
        let mut harness = Harness::new();
        for lang in [ui_text::Lang::En, ui_text::Lang::Ru] {
            vm.look.language = lang;
            harness.frame(&vm, false, SIZE, Vec::new());
            harness.now += Duration::from_millis(500);
            let frame = harness.frame(&vm, false, SIZE, Vec::new());
            assert!(
                !frame
                    .texts
                    .iter()
                    .any(|(text, _)| text.contains("widget ID")),
                "settings must not show egui duplicate-ID diagnostics: {:?}",
                frame.texts
            );
            for (label_key, expected) in [
                (ui_text::Key::LanDiscovery, Action::SetDiscovery(false)),
                (
                    ui_text::Key::PairingRequests,
                    Action::SetPairingRequests(false),
                ),
            ] {
                let label = frame
                    .texts
                    .iter()
                    .find(|(text, _)| text == &ui_text::text(lang, label_key).to_uppercase())
                    .expect("visible setting label")
                    .1;
                let off = frame
                    .texts
                    .iter()
                    .find(|(text, rect)| {
                        text == ui_text::text(lang, ui_text::Key::Off)
                            && rect.left() > label.right()
                            && (rect.center().y - label.center().y).abs() < 20.0
                    })
                    .expect("visible independent off option")
                    .1;
                let clicked = harness.frame(&vm, false, SIZE, click_at(off.center()));
                assert_eq!(clicked.output.actions, vec![expected]);
            }
        }
    }
}

#[test]
fn pairing_request_setting_keeps_its_label_clear_of_the_toggle() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for theme in [Theme::Dark, Theme::Light] {
            for size in [egui::vec2(1280.0, 720.0), egui::vec2(1745.0, 1091.0)] {
                let mut vm = connected();
                vm.look.language = lang;
                vm.look.theme = theme;
                vm.status.as_mut().unwrap().accept_pairing_requests = true;
                vm.local(&Action::ToggleModal(Modal::Settings));
                let mut harness = Harness::new();
                harness.frame(&vm, false, size, Vec::new());
                harness.now += Duration::from_millis(500);
                let frame = harness.frame(&vm, false, size, Vec::new());
                let label_text = ui_text::text(lang, ui_text::Key::PairingRequests).to_uppercase();
                let label = frame
                    .texts
                    .iter()
                    .find(|(text, _)| text == &label_text)
                    .expect("pairing request setting label")
                    .1;
                let control = |key| {
                    frame
                        .texts
                        .iter()
                        .find(|(text, rect)| {
                            text == ui_text::text(lang, key)
                                && rect.left() > label.left()
                                && (rect.center().y - label.center().y).abs() < 20.0
                        })
                        .expect("pairing request setting toggle")
                        .1
                };
                assert!(
                    label.right() < control(ui_text::Key::On).left(),
                    "setting label overlaps the toggle: {label:?}"
                );
                let off = control(ui_text::Key::Off);
                let clicked = harness.frame(&vm, false, size, click_at(off.center()));
                assert!(
                    clicked
                        .output
                        .actions
                        .contains(&Action::SetPairingRequests(false)),
                    "{:?}",
                    clicked.output.actions
                );
            }
        }
    }
}

#[test]
fn a_timed_out_external_restart_allows_checking_again_but_not_while_waiting() {
    use bifrost_gui::updater::{Action as Update, State};
    let mut vm = connected();
    vm.modal = Some(Modal::Settings);
    let status = vm.status.as_mut().unwrap();
    status.update_notice = "restart-gui-core:0.6.1".into();
    status.update_nodes.push(ipc::NodeUpdate {
        status: "restarting".into(),
        ..Default::default()
    });
    vm.on_disconnected("service restart".into());
    vm.look.reduce_motion = true;
    let check = ui_text::text(vm.look.language, ui_text::Key::CheckUpdates);
    let click_check = |vm: &ViewModel| {
        let mut h = Harness::new();
        h.frame(vm, false, SIZE, Vec::new());
        h.now += Duration::from_millis(500);
        let frame = h.settle(vm, false);
        let button = frame.texts.iter().find(|(t, _)| t == check).unwrap().1;
        h.frame(vm, false, SIZE, click_at(button.center()))
            .output
            .actions
    };
    vm.update = State::Restarting;
    assert!(click_check(&vm).is_empty());
    vm.update =
        State::Error(ui_text::text(vm.look.language, ui_text::Key::UpdateCoreTimeout).into());
    assert_eq!(click_check(&vm), vec![Action::Update(Update::Check)]);
    // An ordinary active batch still blocks a new check, even if its owner is offline.
    vm.status.as_mut().unwrap().update_notice.clear();
    assert!(click_check(&vm).is_empty());

    let mut h = Harness::new();
    h.settle(&vm, false);
    let outside = h.frame(&vm, false, SIZE, click_at(egui::pos2(60.0, 100.0)));
    assert_eq!(outside.output.actions, vec![Action::CloseModal]);
}

#[test]
fn ineligible_installs_explain_the_refusal_instead_of_offering_an_update() {
    use bifrost_gui::updater::State;
    use ui_text::{text, Key, Lang};

    for lang in [Lang::En, Lang::Ru] {
        for theme in [Theme::Light, Theme::Dark] {
            let mut vm = connected();
            vm.look.language = lang;
            vm.look.theme = theme;
            vm.look.reduce_motion = true;
            vm.modal = Some(Modal::Settings);
            vm.settings.tray_warning = Some(Key::TrayMissing);
            // A previously checked release must not re-enable a missing updater.
            vm.checked_release =
                Some(serde_json::from_str(include_str!("fixtures/latest-release.json")).unwrap());
            let mut h = Harness::new();
            for (detail, reason) in [
                (
                    bifrost_desktop::update::UNSUPPORTED,
                    text(lang, Key::UpdateUnsupported).to_owned(),
                ),
                (
                    "package-managed",
                    text(lang, Key::UpdateWithManager).to_owned(),
                ),
                (
                    "package-managed:deb",
                    ui_text::fill(lang, Key::UpdatePackageManaged, &[&"deb"]),
                ),
            ] {
                vm.update = State::Unavailable(detail.to_owned());
                vm.update_all_confirm = detail == "package-managed";
                let frame = h.settle(&vm, false);
                expect(
                    &frame,
                    &[
                        &reason,
                        text(lang, Key::TrayMissing),
                        text(lang, Key::AllowRemoteUpdates),
                    ],
                );
                // The LAN refresh button above Version is also «Обновить».
                let version = text(lang, Key::Version).to_uppercase();
                let row = frame
                    .texts
                    .iter()
                    .rposition(|(label, _)| label == &version)
                    .unwrap();
                for key in [
                    Key::CheckUpdates,
                    Key::InstallUpdate,
                    Key::UpdateAllComputers,
                ] {
                    assert!(
                        !frame.texts[row + 1..]
                            .iter()
                            .any(|(label, _)| label == text(lang, key)),
                        "{key:?}"
                    );
                }
                assert!(!shows(
                    &frame,
                    &text(lang, Key::StartupUpdates).to_uppercase()
                ));
            }
        }
    }
}

#[test]
fn updater_uses_a_startup_segment_and_aligned_release_actions() {
    use bifrost_gui::updater::{Action as Update, Release, State};
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for theme in [Theme::Light, Theme::Dark] {
            let mut vm = connected();
            vm.look.language = lang;
            vm.look.theme = theme;
            vm.modal = Some(Modal::Settings);
            let mut release: Release =
                serde_json::from_str(include_str!("fixtures/latest-release.json")).unwrap();
            release.tag_name = "v0.1.4".into();
            release.body = Some("First line\nSecond line\nThird line\nFourth line".into());
            vm.update = State::Available(release);
            let mut harness = Harness::new();
            harness.frame(&vm, false, SIZE, Vec::new());
            harness.now += Duration::from_millis(500);
            let frame = harness.settle(&vm, false);
            let bounds = |needle: &str| {
                // The map behind the dialog can carry the same Update label.
                frame
                    .visible_texts
                    .iter()
                    .rfind(|(text, _)| text == needle)
                    .unwrap_or_else(|| panic!("missing {needle}"))
                    .1
            };
            let startup = bounds(&ui_text::text(lang, ui_text::Key::StartupUpdates).to_uppercase());
            let version = bounds(&ui_text::text(lang, ui_text::Key::Version).to_uppercase());
            let off = frame
                .texts
                .iter()
                .find(|(text, rect)| {
                    text == ui_text::text(lang, ui_text::Key::Off)
                        && rect.top() > startup.top()
                        && rect.bottom() < version.top()
                })
                .expect("startup preference uses the existing on/off segmented switch")
                .1;
            let startup_on = frame
                .texts
                .iter()
                .find(|(text, rect)| {
                    text == ui_text::text(lang, ui_text::Key::On)
                        && rect.top() > startup.top()
                        && rect.bottom() < version.top()
                })
                .unwrap()
                .1;
            let autostart = bounds(&ui_text::text(lang, ui_text::Key::Autostart).to_uppercase());
            let discovery = bounds(&ui_text::text(lang, ui_text::Key::LanDiscovery).to_uppercase());
            let autostart_off = frame
                .texts
                .iter()
                .find(|(text, rect)| {
                    text == ui_text::text(lang, ui_text::Key::Off)
                        && rect.top() > autostart.top()
                        && rect.bottom() < discovery.top()
                })
                .unwrap()
                .1;
            for selected in [startup_on, autostart_off] {
                assert!(
                    frame.rects.iter().any(|rect| {
                        (rect.height() - 38.0).abs() < 1.0 && rect.contains_rect(selected)
                    }),
                    "the startup and login segments must keep independent selected pills"
                );
            }
            let details = bounds(ui_text::text(lang, ui_text::Key::UpdateDetails));
            assert!(discovery.top() >= 0.0 && discovery.bottom() < details.top());
            assert!(
                details.bottom() < SIZE.y - 16.0,
                "settings rows must not push release actions out of view: {details:?}"
            );
            let update = bounds(ui_text::text(lang, ui_text::Key::InstallUpdate));
            assert!((details.center().y - update.center().y).abs() < 4.0);
            assert!(update.left() > details.right());
            assert!(
                frame.rects.iter().any(|rect| {
                    (rect.height() - 44.0).abs() < 1.0 && rect.contains_rect(update)
                }),
                "the primary update action must have a filled button frame"
            );
            let click = harness.frame(&vm, false, SIZE, click_at(update.center()));
            assert_eq!(click.output.actions, vec![Action::Update(Update::Confirm)]);
            let frame = harness.frame(&vm, false, SIZE, click_at(off.center()));
            assert_eq!(
                frame.output.actions,
                vec![Action::Update(Update::Startup(false))]
            );
        }
    }
}

#[test]
fn pairing_displays_the_bound_endpoint_without_persisting_an_override_or_a_stale_ip() {
    use ui_text::{text, Key, Lang};
    for (lang, theme) in [(Lang::En, Theme::Light), (Lang::Ru, Theme::Dark)] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.theme = theme;
        vm.look.reduce_motion = true;
        let mut status = status_with("LOCAL");
        status.local_listener = Some(ipc::LocalListener {
            address: "192.168.1.90".into(),
            port: 47905,
            ..Default::default()
        });
        vm.apply(event(Msg::Status(status.clone())));
        vm.local(&Action::ToggleDock);
        vm.apply(event(Msg::PairingWindow(ipc::PairingWindow {
            open: true,
            address: "192.168.1.24:47901".into(),
            seconds_remaining: 60,
            ..Default::default()
        })));
        let mut h = Harness::new();
        let frame = h.settle(&vm, false);
        expect(&frame, &["192.168.1.90:47905"]);
        assert!(!shows(&frame, "192.168.1.24"));
        assert_eq!(vm.config.listen_address, "192.168.1.24");
        status.connected = false;
        status.members.clear();
        status.local_listener = Some(ipc::LocalListener {
            waiting_for_adapter: true,
            follows_profile: true,
            ..Default::default()
        });
        vm.apply(event(Msg::PairingWindow(ipc::PairingWindow::default())));
        vm.apply(event(Msg::Status(status.clone())));
        vm.local(&Action::ToggleDock);
        vm.local(&Action::ToggleDock);
        let frame = h.settle(&vm, false);
        expect(
            &frame,
            &[
                text(lang, Key::SelectedNetworkWaiting),
                text(lang, Key::NetworkWaiting),
            ],
        );
        assert!(!shows(&frame, "192.168.1.24") && !shows(&frame, "192.168.1.90"));
        assert!(!shows(&frame, text(lang, Key::GuideManual)));
        status.local_listener = Some(ipc::LocalListener {
            address: "192.168.1.37".into(),
            port: 47901,
            follows_profile: true,
            ..Default::default()
        });
        vm.apply(event(Msg::Status(status)));
        let ready = h.settle(&vm, false);
        assert!(shows(&ready, text(lang, Key::GuideManual)));
        assert_eq!(vm.config.listen_address, "192.168.1.37");
    }
}

#[test]
fn settings_offer_a_fresh_network_scan_without_forgetting_a_disconnected_selection() {
    use ui_text::{text, Key, Lang};
    for (lang, theme) in [(Lang::En, Theme::Dark), (Lang::Ru, Theme::Light)] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.theme = theme;
        vm.look.reduce_motion = true;
        vm.local(&Action::ToggleModal(Modal::Settings));
        vm.settings.lan.replace(support::networks(&["192.168.1.7"]));
        vm.local(&Action::SelectLanAddress("192.168.1.7".into()));
        let mut h = Harness::new();
        h.settle(&vm, false);
        let pos = text_position(&mut h, &vm, text(lang, Key::Refresh));
        assert_eq!(
            h.frame(&vm, false, SIZE, click_at(pos)).output.actions,
            [Action::RefreshLan]
        );
        vm.settings.lan.replace(support::networks(&["192.168.1.8"]));
        let frame = h.settle(&vm, false);
        expect(&frame, &["192.168.1.7", text(lang, Key::LanChoiceChanged)]);
        assert!(!vm.settings.lan.available("192.168.1.7"));
        vm.local(&Action::SelectLanAddress("192.168.1.8".into()));
        let frame = h.settle(&vm, false);
        expect(&frame, &["192.168.1.8", "LAN 1"]);
        assert!(!shows(&frame, text(lang, Key::LanChoiceChanged)));
    }
}

#[test]
fn automatic_lan_keeps_the_choice_localized_across_themes() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for theme in [Theme::Light, Theme::Dark] {
            let mut vm = connected();
            vm.look.language = lang;
            vm.look.theme = theme;
            vm.config.automatic_lan = true;
            vm.local(&Action::ToggleModal(Modal::Settings));
            let mut harness = Harness::new();
            harness.frame(&vm, false, SIZE, Vec::new());
            harness.now += Duration::from_millis(500);
            let frame = harness.settle(&vm, false);
            let auto = ui_text::text(lang, ui_text::Key::AutomaticLan);
            assert!(
                frame.visible_texts.iter().any(|(label, _)| label == auto),
                "{lang:?} {theme:?}: {:?}",
                frame.texts
            );
        }
    }
}

#[test]
fn diagnostics_give_actions_without_exposing_technical_details_or_stale_controls() {
    use ui_text::{text, Key, Lang};
    for (lang, theme) in [(Lang::Ru, Theme::Light), (Lang::En, Theme::Dark)] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.theme = theme;
        vm.look.reduce_motion = true;
        vm.local(&Action::ToggleModal(Modal::Diag));
        let mut harness = Harness::new();
        let here = vm.status.as_mut().unwrap();
        here.capabilities_unavailable
            .push("EMERGENCY_HOTKEY".into());
        here.transition_disabled_reason = "fixture-detail".into();
        here.game_guard_reason = "fullscreen".into();
        let frame = harness.settle(&vm, false);
        expect(
            &frame,
            &[
                text(lang, Key::AdviceEmergency),
                text(lang, Key::AdviceFullscreen),
                text(lang, Key::AdviceNoLink),
            ],
        );
        assert!(!shows(&frame, "fixture-detail"));
        let change = text_position(&mut harness, &vm, text(lang, Key::Change));
        assert!(harness
            .frame(&vm, false, SIZE, click_at(change))
            .output
            .actions
            .contains(&Action::ToggleModal(Modal::Keys)));
        vm.on_disconnected("fixture-detail".into());
        let frame = harness.settle(&vm, false);
        assert!(
            !shows(&frame, text(lang, Key::AdviceEmergency)) && !shows(&frame, "fixture-detail")
        );
        let check = text_position(&mut harness, &vm, text(lang, Key::CheckComputer));
        assert!(harness
            .frame(&vm, false, SIZE, click_at(check))
            .output
            .actions
            .contains(&Action::Diagnose));
        let expand = text_position(&mut harness, &vm, text(lang, Key::ScanDetails));
        harness.frame(&vm, false, SIZE, click_at(expand));
        let frame = harness.settle(&vm, false);
        expect(&frame, &["fixture-detail"]);
    }
}

#[test]
fn workday_records_user_marks_for_the_displayed_report_only_and_hides_legacy_controls() {
    use ui_text::{text, Key, Lang};
    for lang in [Lang::Ru, Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        vm.local(&Action::ToggleModal(Modal::Diag));
        let mut harness = Harness::new();
        assert!(!shows(
            &harness.settle(&vm, false),
            text(lang, Key::WorkdayBegin)
        ));
        vm.status
            .as_mut()
            .unwrap()
            .features
            .push(ipc::GuiFeature::Workday as i32);
        let click = |h: &mut Harness, vm: &ViewModel, key: Key| {
            h.settle(vm, false);
            let pos = text_position(h, vm, text(lang, key));
            h.frame(vm, false, SIZE, click_at(pos)).output.actions
        };
        let command = |revision, action: ipc::WorkdayAction| {
            Action::Workday(ipc::EditWorkday {
                revision,
                action: action as i32,
            })
        };
        assert!(click(&mut harness, &vm, Key::WorkdayBegin)
            .contains(&command(0, ipc::WorkdayAction::Start)));
        vm.status.as_mut().unwrap().workday = Some(ipc::WorkdayReport {
            revision: 14,
            running: true,
            ..Default::default()
        });
        assert!(!click(&mut harness, &vm, Key::WorkdayMark)
            .iter()
            .any(|a| matches!(a, Action::Workday(_))));
        vm.status
            .as_mut()
            .unwrap()
            .workday
            .as_mut()
            .unwrap()
            .crossings = 2;
        assert!(click(&mut harness, &vm, Key::WorkdayMark)
            .contains(&command(14, ipc::WorkdayAction::Unwanted)));
        assert!(click(&mut harness, &vm, Key::WorkdayMarkStuck)
            .contains(&command(14, ipc::WorkdayAction::Stuck)));
        vm.status
            .as_mut()
            .unwrap()
            .workday
            .as_mut()
            .unwrap()
            .running = false;
        let frame = harness.settle(&vm, false);
        assert!(frame.texts.iter().all(|(label, _)| {
            label != text(lang, Key::WorkdayMarkStuck) && label != text(lang, Key::WorkdayMark)
        }));
        assert!(click(&mut harness, &vm, Key::WorkdayClear)
            .contains(&command(14, ipc::WorkdayAction::Clear)));
        vm.on_disconnected("fixture".into());
        assert!(!shows(
            &harness.settle(&vm, false),
            text(lang, Key::WorkdayClear)
        ));
    }
}

#[test]
fn diagnostics_calculate_motion_from_camera_frames_not_rtt_and_forget_the_input_on_close() {
    use ui_text::{text, Key, Lang};
    for (lang, theme, result) in [
        (Lang::En, Theme::Light, "p95 ≈ 29.2 ms"),
        (Lang::Ru, Theme::Dark, "p95 ≈ 29,2 мс"),
    ] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.theme = theme;
        vm.look.reduce_motion = true;
        vm.status.as_mut().unwrap().rtt_p95_us = 55_000;
        vm.local(&Action::ToggleModal(Modal::Diag));
        let mut h = Harness::new();
        h.settle(&vm, false);
        let pos = text_position(&mut h, &vm, text(lang, Key::VideoTitle));
        h.frame(&vm, false, SIZE, click_at(pos));
        h.settle(&vm, false);
        for (field, input) in [
            ("recording-fps", "240".to_owned()),
            ("frame-gaps", "7 ".repeat(20)),
        ] {
            h.ctx.memory_mut(|m| m.request_focus(egui::Id::new(field)));
            let frame = h.frame(&vm, false, SIZE, vec![egui::Event::Text(input)]);
            assert!(frame.output.actions.is_empty(), "the scratchpad is local");
        }
        expect(
            &h.settle(&vm, false),
            &[result, text(lang, Key::VideoIntersects)],
        );
        vm.local(&Action::CloseModal);
        h.settle(&vm, false);
        vm.local(&Action::ToggleModal(Modal::Diag));
        let frame = h.settle(&vm, false);
        assert!(!shows(&frame, result));
        assert!(shows(&frame, text(lang, Key::VideoGaps)));
    }
}

#[test]
fn diagnostics_offer_a_real_crossing_for_an_unlinked_pair_on_each_side() {
    use bifrost_gui::view_model::Side;
    use ui_text::{text, Key};
    for side in Side::ALL {
        let mut vm = connected();
        vm.look.reduce_motion = true;
        vm.local(&Action::ToggleModal(Modal::Diag));
        let mut harness = Harness::new();
        harness.settle(&vm, false);
        let expand = text_position(
            &mut harness,
            &vm,
            text(vm.look.language, Key::AlignTransition),
        );
        harness.frame(&vm, false, SIZE, click_at(expand));
        harness.settle(&vm, false);
        let button = text_position(&mut harness, &vm, side.label(vm.look.language));
        let output = harness.frame(&vm, false, SIZE, click_at(button)).output;
        for action in &output.actions {
            vm.local(action);
        }
        assert!(vm.modal.is_none());
        let sent = vm.editor.save.sent.as_ref().expect("one layout proposal");
        assert_eq!(sent.base_revision, 14);
        assert_eq!(sent.links.len(), 1);
        let link = &sent.links[0];
        assert!(link.bidirectional);
        let local = if link.from.node.ends_with(SELF_NODE) {
            link.from.edge
        } else {
            link.to.edge
        };
        assert_eq!(local, side.edges().0);
    }
}

#[test]
fn every_modal_shows_its_own_real_data() {
    let mut vm = connected();
    vm.settings
        .lan
        .replace(support::networks(&["192.168.1.24", "10.0.0.5"]));
    let cases: [(Modal, &[&str]); 5] = [
        (
            Modal::Pairs,
            &["Пары", "linux-box", "BB22·BB22", "в сети", "Удалить"],
        ),
        (
            Modal::Keys,
            // The emergency chord is the one `Status` carries, key by key.
            &["Клавиши", "АВАРИЙНАЯ", "F12", "Shift", "ЯЗЫК ВВОДА"],
        ),
        (Modal::Clip, &["Буфер обмена", "Включён", "Только текст"]),
        (
            Modal::Diag,
            &[
                "Диагностика",
                "Проверить этот компьютер",
                "Сохранить диагностику",
                "Отчёт ещё не сохранялся",
            ],
        ),
        (
            Modal::Settings,
            &["Настройки", "АДРЕС В LAN", "Перезапустить", "Остановить"],
        ),
    ];
    for (modal, needles) in cases {
        vm.local(&Action::CloseModal);
        vm.local(&Action::ToggleModal(modal));
        let mut harness = Harness::new();
        // The reveal takes 0.32 s of the window's clock; step past it.
        let size = egui::vec2(1280.0, 720.0);
        harness.frame(&vm, false, size, Vec::new());
        harness.now += Duration::from_millis(500);
        harness.frame(&vm, false, size, Vec::new());
        let frame = harness.frame(&vm, false, size, Vec::new());
        expect(&frame, needles);
        if modal == Modal::Keys {
            for absent in [
                "ПЕРЕКЛЮЧЕНИЕ",
                "ВЗЯТЬ УПРАВЛЕНИЕ",
                "F11",
                "ИСТОЧНИК",
                "config.toml · секци",
            ] {
                assert!(!shows(&frame, absent), "unexpected {absent:?}");
            }
        }
    }
}

#[test]
fn the_pairing_dock_shows_the_real_window_countdown_and_the_real_code() {
    let mut vm = connected();
    vm.apply(event(Msg::PairingWindow(protocol::ipc::PairingWindow {
        open: true,
        address: "192.168.1.24:47901".to_owned(),
        seconds_remaining: 90,
        attempt_id: support::attempt_id(),
    })));
    let mut harness = Harness::new();
    let frame = harness.settle(&vm, false);
    expect(
        &frame,
        &[
            "192.168.1.24:47901",
            "Ждём, пока другой компьютер подключится…",
        ],
    );
    assert!(
        frame
            .texts
            .iter()
            .any(|(t, _)| t.starts_with('[') || t.contains("] ")),
        "the bar: {:?}",
        frame.texts
    );
    assert!(frame
        .texts
        .iter()
        .any(|(t, _)| t.contains(" с") && t.contains(']')));

    vm.apply(event(Msg::PairingPrompt(pairing_prompt())));
    vm.local(&Action::ToggleDetails(true));
    let frame = harness.settle(&vm, false);
    expect(
        &frame,
        &[
            "подключается — коды совпадают?",
            "4",
            "8",
            "2",
            "9",
            "1",
            "3",
            "Да, совпадают",
            "Нет",
            "Свернуть",
            "D4:E5:F6",
            "A1:B2:C3",
        ],
    );
}

/// The resource contract: what the window asks for when nothing happens.
#[test]
fn an_idle_window_asks_for_no_frame_and_an_animated_one_for_thirty_a_second() {
    let mut vm = connected();
    let mut harness = Harness::new();

    assert_eq!(vm.look.field, FieldMode::Attract);
    let frame = harness.settle(&vm, true);
    assert_eq!(
        frame.output.repaint_after, None,
        "an idle window must not repaint on a timer"
    );

    // The field moves: 30 fps, and not faster.
    vm.look.field = FieldMode::Repel;
    let frame = harness.frame(
        &vm,
        true,
        SIZE,
        vec![egui::Event::PointerMoved(egui::pos2(400.0, 300.0))],
    );
    assert_eq!(frame.output.repaint_after, Some(ui::FIELD_FRAME));
    assert!(ui::FIELD_FRAME >= Duration::from_millis(33));

    // The pointer stays where it is: the particles keep the state it put them in — five
    // seconds of a still pointer is not a reset — and the frames stop once they have settled.
    let mut frames = 0;
    while harness
        .frame(&vm, true, SIZE, Vec::new())
        .output
        .repaint_after
        .is_some()
    {
        harness.now += ui::FIELD_FRAME;
        frames += 1;
        assert!(frames < 200, "the field never settles");
    }
    assert!(frames > 1, "a pointer on the map moves the field");
    assert!(
        harness.state.field.displacement() > 20.0,
        "the particles hold the state the pointer put them in: {}",
        harness.state.field.displacement()
    );
    // A frame that some other event causes draws the same settled state and asks for nothing.
    harness.now += ui::FIELD_FRAME;
    let frame = harness.frame(&vm, true, SIZE, Vec::new());
    assert_eq!(frame.output.repaint_after, None);
    assert!(harness.state.field.displacement() > 20.0);

    // The window is hidden, minimised or unfocused: no animation frame at all.
    let frame = harness.settle(&vm, false);
    assert_eq!(frame.output.repaint_after, None);

    // A modal covers the map: the field behind it does not animate either.
    vm.local(&Action::ToggleModal(Modal::Keys));
    let frame = harness.settle(&vm, true);
    assert_eq!(frame.output.repaint_after, None);
    assert!(
        harness.state.field.displacement() > 20.0,
        "a covered map freezes"
    );
}

#[test]
fn an_open_pairing_window_ticks_once_a_second_and_nothing_faster() {
    let mut vm = connected();
    vm.apply(event(Msg::PairingWindow(protocol::ipc::PairingWindow {
        open: true,
        address: "192.168.1.24:47901".to_owned(),
        seconds_remaining: 120,
        attempt_id: support::attempt_id(),
    })));
    let mut harness = Harness::new();
    let frame = harness.settle(&vm, true);
    assert_eq!(frame.output.repaint_after, Some(Duration::from_secs(1)));
    // With the field moving too, the faster of the two wins — never a sum of both.
    vm.look.field = FieldMode::Attract;
    let frame = harness.frame(
        &vm,
        true,
        SIZE,
        vec![egui::Event::PointerMoved(egui::pos2(400.0, 300.0))],
    );
    assert_eq!(frame.output.repaint_after, Some(ui::FIELD_FRAME));
}

fn click_at(pos: egui::Pos2) -> Vec<egui::Event> {
    let button = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    vec![egui::Event::PointerMoved(pos), button(true), button(false)]
}

#[test]
fn clicking_the_rail_opens_a_section_and_the_theme_button_asks_for_the_other_theme() {
    let vm = connected();
    let mut harness = Harness::new();
    harness.settle(&vm, false);

    // Both the icon and the adjacent title activate the section.
    let frame = harness.frame(
        &vm,
        false,
        SIZE,
        click_at(egui::pos2(SIZE.x - 60.0, 60.0 + 12.0 + 22.0)),
    );
    assert!(
        frame
            .output
            .actions
            .contains(&Action::ToggleModal(Modal::Pairs)),
        "{:?}",
        frame.output.actions
    );

    // Appearance follows the service sections, including Audio.
    let at = egui::pos2(
        SIZE.x - 60.0,
        60.0 + 12.0 + Modal::ALL.len() as f32 * 62.0 + 22.0,
    );
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(frame.output.actions.contains(&Action::ToggleAppearance));
    let audio_slot = Modal::ALL
        .iter()
        .position(|modal| *modal == Modal::Audio)
        .unwrap();
    let at = egui::pos2(SIZE.x - 60.0, 60.0 + 12.0 + audio_slot as f32 * 62.0 + 22.0);
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(frame
        .output
        .actions
        .contains(&Action::ToggleModal(Modal::Audio)));
    let at = egui::pos2(
        SIZE.x - 60.0,
        60.0 + 12.0 + (Modal::ALL.len() + 1) as f32 * 62.0 + 22.0,
    );
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(frame.output.actions.contains(&Action::OpenAudioPlayer));
    // Nothing sits at the bottom of the rail any more.
    let frame = harness.frame(
        &vm,
        false,
        SIZE,
        click_at(egui::pos2(SIZE.x - 60.0, SIZE.y - 40.0)),
    );
    assert!(
        frame.output.actions.is_empty(),
        "{:?}",
        frame.output.actions
    );
}

#[test]
fn the_dial_button_sends_the_typed_address_and_map_commands_are_absent() {
    let mut vm = connected();
    vm.local(&Action::ToggleDock);
    vm.pairing.address = "192.168.1.10:47901".to_owned();
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    // Buttons are found by what they drew: click the centre of the text of each.
    let find = |harness: &mut Harness, vm: &ViewModel, label: &str| -> egui::Pos2 {
        let mut input = egui::RawInput::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE);
        input.screen_rect = Some(rect);
        let env = Env {
            now: harness.now,
            animate: false,
        };
        let state = &mut harness.state;
        let mut found = None;
        let output = harness.ctx.run_ui(input, |ui| {
            let _ = ui::draw(ui, vm, state, env);
        });
        fn walk(shape: &Shape, label: &str, found: &mut Option<egui::Pos2>) {
            match shape {
                Shape::Text(text) if text.galley.text() == label => {
                    *found = Some(text.pos + text.galley.size() / 2.0);
                }
                Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, label, found)),
                _ => {}
            }
        }
        for clipped in &output.shapes {
            walk(&clipped.shape, label, &mut found);
        }
        output.drop_without_applying_deltas();
        found.unwrap_or_else(|| panic!("{label} was not drawn"))
    };

    let at = find(&mut harness, &vm, "Подключиться");
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(
        frame
            .output
            .actions
            .contains(&Action::PairWith("192.168.1.10:47901".to_owned())),
        "{:?}",
        frame.output.actions
    );

    for removed in ["↔ Передать ввод → linux-box", "Применить", "Авто"]
    {
        assert!(!shows(&frame, removed), "{removed} must not be drawn");
    }
}

#[test]
fn a_narrow_window_folds_the_dock_into_two_rows_and_keeps_every_cell() {
    let mut vm = connected();
    vm.local(&Action::ToggleDock);
    let mut harness = Harness::new();
    let narrow = egui::vec2(1000.0, 800.0);
    harness.frame(&vm, false, narrow, Vec::new());
    let frame = harness.frame(&vm, false, narrow, Vec::new());
    expect(
        &frame,
        &[
            "ЭТОТ КОМПЬЮТЕР",
            "ОКНО СОПРЯЖЕНИЯ",
            "ПОДКЛЮЧИТЬСЯ ПО АДРЕСУ",
            "КОД СОПРЯЖЕНИЯ",
        ],
    );
}

fn text_position(harness: &mut Harness, vm: &ViewModel, label: &str) -> egui::Pos2 {
    fn find(shape: &Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            Shape::Text(text) if text.galley.text() == label => {
                Some(text.pos + text.galley.size() / 2.0)
            }
            Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, label)),
            _ => None,
        }
    }
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE)),
        ..Default::default()
    };
    let output = harness.ctx.run_ui(input, |ui| {
        let _ = ui::draw(
            ui,
            vm,
            &mut harness.state,
            Env {
                now: harness.now,
                animate: false,
            },
        );
    });
    let at = output
        .shapes
        .iter()
        .find_map(|shape| find(&shape.shape, label));
    output.drop_without_applying_deltas();
    at.unwrap_or_else(|| panic!("{label:?} was not drawn"))
}

fn key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn dry_bridge() -> bifrost_gui::view_model::Bridge {
    use bifrost_gui::view_model::{Bridge, GuiClient, Launch};
    // No endpoint: this cannot reach the user's running service or launch a core.
    Bridge::new(
        connected(),
        GuiClient::start(None, Launch::with_flags(Vec::new())),
    )
}

fn dispatch_frame(bridge: &mut bifrost_gui::view_model::Bridge, frame: Frame, now: Instant) {
    for action in frame.output.actions {
        bridge.dispatch(action, now);
    }
}

fn assert_no_layout_requests(bridge: &bifrost_gui::view_model::Bridge) {
    use bifrost_gui::view_model::Request;
    assert!(
        bridge
            .view()
            .inflight
            .iter()
            .all(|request| !matches!(request.request, Request::UpdateTopology)),
        "{:?}",
        bridge.view().inflight
    );
}

#[test]
fn map_drag_frames_focus_loss_modal_close_and_reconnect_never_save() {
    let mut bridge = dry_bridge();
    // Explicitly touch the pair: the right-arrow step must overlap the peer.
    // A keyboard edit is otherwise valid in the new free-placement map, including
    // gaps and disconnected computers.
    let editor = &mut bridge.view_mut().editor;
    let local = editor
        .nodes
        .iter()
        .position(|node| node.node_id == SELF_NODE)
        .unwrap();
    let peer = editor
        .nodes
        .iter()
        .position(|node| node.node_id == PEER_NODE)
        .unwrap();
    editor.placement[local].x = editor.placement[peer].x - editor.shapes[local].w;
    editor.placement[local].y = editor.placement[peer].y;
    editor.baseline.clone_from(&editor.placement);
    let mut harness = Harness::new();
    harness.settle(bridge.view(), false);

    // Real map widget focus and its arrow-key handler, not Action::wire in isolation.
    let monitor = egui::Id::new(("mon", &SELF_NODE.to_owned(), 0_usize));
    harness
        .ctx
        .memory_mut(|memory| memory.request_focus(monitor));
    let frame = harness.frame(bridge.view(), false, SIZE, vec![key(egui::Key::ArrowRight)]);
    assert!(frame
        .output
        .actions
        .iter()
        .any(|action| matches!(action, Action::NudgeNode { .. })));
    dispatch_frame(&mut bridge, frame, harness.now);
    assert!(
        !bridge.view().editor.dirty(),
        "an invalid keyboard drop rolls back"
    );
    assert_no_layout_requests(&bridge);

    // Drag the rendered monitor. Start the drag on one frame and move again on another,
    // because egui records the grab point when the drag threshold is first crossed.
    let at = harness.ctx.read_response(monitor).unwrap().rect.center();
    let press = egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::NONE,
    };
    let mut moved = false;
    for events in [
        vec![egui::Event::PointerMoved(at), press],
        vec![egui::Event::PointerMoved(at + egui::vec2(24.0, 0.0))],
        vec![egui::Event::PointerMoved(at + egui::vec2(72.0, 0.0))],
    ] {
        let frame = harness.frame(bridge.view(), false, SIZE, events);
        moved |= frame
            .output
            .actions
            .iter()
            .any(|action| matches!(action, Action::MoveNode { .. }));
        dispatch_frame(&mut bridge, frame, harness.now);
    }
    assert!(moved, "the real map drag must produce a local move");
    let frame = harness.frame(
        bridge.view(),
        false,
        SIZE,
        vec![
            egui::Event::PointerButton {
                pos: at + egui::vec2(72.0, 0.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerGone,
            egui::Event::WindowFocused(false),
        ],
    );
    dispatch_frame(&mut bridge, frame, harness.now);
    assert_no_layout_requests(&bridge);

    bridge.dispatch(Action::ToggleModal(Modal::Keys), harness.now);
    harness.settle(bridge.view(), false);
    let frame = harness.frame(bridge.view(), false, SIZE, vec![key(egui::Key::Escape)]);
    assert!(frame.output.actions.contains(&Action::CloseModal));
    dispatch_frame(&mut bridge, frame, harness.now);
    assert_no_layout_requests(&bridge);

    bridge
        .view_mut()
        .on_disconnected("dry reconnect".to_owned());
    bridge.view_mut().on_connected("endpoint");
    bridge
        .view_mut()
        .apply(event(Msg::TopologyDoc(two_node_doc(13))));
    bridge.view_mut().tick(harness.now);
    bridge.pump();
    let frame = harness.settle(bridge.view(), false);
    dispatch_frame(&mut bridge, frame, harness.now);
    assert_no_layout_requests(&bridge);
}

#[test]
fn enter_in_the_dial_field_only_pairs_even_with_a_dirty_layout() {
    use bifrost_gui::view_model::Request;
    let mut bridge = dry_bridge();
    let address = "192.168.1.10:47901";
    bridge.view_mut().local(&Action::ToggleDock);
    bridge.view_mut().pairing.address = address.to_owned();
    let peer = bridge
        .view()
        .editor
        .nodes
        .iter()
        .position(|node| node.node_id == PEER_NODE)
        .unwrap();
    let at = bridge.view().editor.placement[peer];
    bridge.dispatch(
        Action::MoveNode {
            node_id: PEER_NODE.to_owned(),
            x: at.x + 16.0,
            y: at.y,
        },
        Instant::now(),
    );
    let mut harness = Harness::new();
    harness.settle(bridge.view(), false);
    let at = text_position(&mut harness, bridge.view(), address);
    let frame = harness.frame(bridge.view(), false, SIZE, click_at(at));
    dispatch_frame(&mut bridge, frame, harness.now);
    let frame = harness.frame(bridge.view(), false, SIZE, vec![key(egui::Key::Enter)]);
    assert_eq!(
        frame.output.actions,
        vec![Action::PairWith(address.to_owned())]
    );
    dispatch_frame(&mut bridge, frame, harness.now);
    assert_no_layout_requests(&bridge);
    assert_eq!(bridge.view().inflight.len(), 1);
    assert_eq!(bridge.view().inflight[0].request, Request::PairWith);

    // Closing a dirty window drops only its client; it has no save-on-drop action.
    // Keep the request ledger outside the bridge to make the final state observable.
    let final_requests = bridge.view().inflight.clone();
    drop(bridge);
    assert_eq!(final_requests.len(), 1);
    assert_eq!(final_requests[0].request, Request::PairWith);
}

#[test]
fn map_zoom_buttons_and_wheel_only_change_gui_local_look() {
    let mut vm = connected();
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    let percent = text_position(&mut harness, &vm, "100%");
    let frame = harness.frame(&vm, false, SIZE, click_at(percent + egui::vec2(48.0, 0.0)));
    let wanted = frame
        .output
        .actions
        .iter()
        .find_map(|action| match action {
            Action::SetLook(look) => Some(look.clone()),
            _ => None,
        })
        .expect("the + button changes local zoom");
    assert_eq!(wanted.zoom_percent, 110);
    assert!(frame
        .output
        .actions
        .iter()
        .all(|action| action.wire().is_none()));
    vm.local(&Action::SetLook(wanted));
    let wheel = |y| {
        vec![
            egui::Event::PointerMoved(egui::pos2(250.0, 230.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, y),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };
    let frame = harness.frame(&vm, false, SIZE, wheel(-32.0));
    assert!(frame.output.actions.contains(&Action::SetLook(Look {
        zoom_percent: 100,
        ..vm.look.clone()
    })));
    vm.look.zoom_percent = 300;
    let frame = harness.frame(&vm, false, SIZE, wheel(32.0));
    assert!(!frame
        .output
        .actions
        .iter()
        .any(|action| matches!(action, Action::SetLook(_))));
    vm.modal = Some(Modal::Keys);
    let frame = harness.frame(&vm, false, SIZE, wheel(-32.0));
    assert!(!frame
        .output
        .actions
        .iter()
        .any(|action| matches!(action, Action::SetLook(_))));
}

#[test]
fn theme_wave_finishes_reverses_and_skips_unfocused_windows() {
    fn settle_theme(harness: &mut Harness, vm: &ViewModel) {
        for _ in 0..2 {
            let started = Instant::now();
            harness.frame(vm, true, SIZE, vec![]);
            harness.now += started.elapsed() + Duration::from_millis(16);
        }
    }
    for source in [Theme::Light, Theme::Dark] {
        let mut vm = connected();
        vm.look.theme = source;
        vm.look.field = FieldMode::Off;
        vm.look.link_style = bifrost_gui::gui_settings::LinkStyle::Line;
        let mut harness = Harness::new();
        harness.settle(&vm, true);
        let button = egui::pos2(SIZE.x - 26.0, 30.0);
        let frame = harness.frame(&vm, true, SIZE, click_at(button));
        let look = frame
            .output
            .actions
            .iter()
            .find_map(|action| match action {
                Action::SetLook(look) => Some(look.clone()),
                _ => None,
            })
            .expect("topbar theme action");
        assert_eq!(look.theme, source.toggled());
        assert_eq!(frame.output.repaint_after, Some(Duration::from_millis(16)));
        vm.look = look;
        settle_theme(&mut harness, &vm);
        harness.now += Duration::from_millis(200);
        let frame = harness.frame(&vm, true, SIZE, vec![]);
        assert_eq!(frame.output.repaint_after, Some(Duration::from_millis(16)));
        // Reverse from the current front, not a new full-window flash.
        let frame = harness.frame(&vm, true, SIZE, click_at(button));
        for action in &frame.output.actions {
            vm.local(action);
        }
        assert_eq!(vm.look.theme, source);
        settle_theme(&mut harness, &vm);
        harness.now += Duration::from_millis(500);
        let frame = harness.frame(&vm, true, SIZE, vec![]);
        assert_ne!(frame.output.repaint_after, Some(Duration::from_millis(16)));
        let frame = harness.frame(&vm, true, SIZE, click_at(button));
        for action in &frame.output.actions {
            vm.local(action);
        }
        settle_theme(&mut harness, &vm);
        harness.now += Duration::from_millis(500);
        let frame = harness.frame(&vm, true, SIZE, vec![]);
        assert_ne!(frame.output.repaint_after, Some(Duration::from_millis(16)));
        let frame = harness.frame(&vm, false, SIZE, click_at(button));
        assert_ne!(frame.output.repaint_after, Some(Duration::from_millis(16)));
    }
}

#[test]
fn less_motion_skips_theme_and_panel_animations_but_keeps_all_controls() {
    for from_os in [true, false] {
        let mut vm = connected();
        vm.look.reduce_motion = !from_os;
        vm.settings.system_reduced_motion = from_os;
        vm.look.follow_system_theme = true;
        let mut harness = Harness::new();
        harness.settle(&vm, true);
        let frame = harness.frame(&vm, true, SIZE, click_at(egui::pos2(SIZE.x - 26., 30.)));
        assert_eq!(frame.output.repaint_after, None);
        assert!(frame.output.actions.iter().any(
            |a| matches!(a,Action::SetLook(l) if l.theme!=vm.look.theme && !l.follow_system_theme)
        ));
        vm.appearance_open = true;
        harness.settle(&vm, true);
        let opened = harness.frame(&vm, true, SIZE, vec![]);
        let key = if from_os {
            ui_text::Key::SystemReducesMotion
        } else {
            ui_text::Key::ReduceMotion
        };
        expect(&opened, &[ui_text::text(vm.look.language, key)]);
        assert_eq!(opened.output.repaint_after, None);
    }
}

#[test]
fn appearance_theme_row_starts_the_same_wave() {
    let mut vm = connected();
    vm.appearance_open = true;
    let mut harness = Harness::new();
    harness.settle(&vm, true);
    harness.now += Duration::from_millis(500);
    harness.frame(&vm, true, SIZE, vec![]);
    let at = text_position(&mut harness, &vm, "Тёмная");
    let frame = harness.frame(&vm, true, SIZE, click_at(at));
    assert!(frame
        .output
        .actions
        .iter()
        .any(|action| matches!(action, Action::SetLook(look) if look.theme == Theme::Dark)));
    assert_eq!(frame.output.repaint_after, Some(Duration::from_millis(16)));
}

#[test]
fn appearance_modal_has_localized_rows_and_shared_escape_in_both_themes() {
    for theme in [Theme::Light, Theme::Dark] {
        for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
            let mut vm = connected();
            vm.look.theme = theme;
            vm.look.language = lang;
            vm.appearance_open = true;
            let mut harness = Harness::new();
            harness.settle(&vm, false);
            let frame = harness.frame(&vm, false, SIZE, vec![]);
            let labels = if lang == ui_text::Lang::Ru {
                ["Внешний вид", "ТЕМА", "СВЯЗИ", "ОБЛАКА", "КУРСОР"]
            } else {
                ["Appearance", "THEME", "LINKS", "CLOUDS", "CURSOR"]
            };
            expect(&frame, &labels);
            let frame = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Escape)]);
            assert!(frame.output.actions.contains(&Action::CloseModal));
        }
    }
}

/// Appearance uses the shared settings modal and preserves the other service-owned value.
#[test]
fn the_appearance_switches_show_what_the_service_reports() {
    let mut vm = connected();
    assert!(
        vm.status.as_ref().expect("status").edge_effects,
        "the fixture's service has the edge effects on"
    );
    vm.appearance_open = true;
    assert!(vm.can_set_appearance(), "{:?}", vm.inflight);
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    harness.now += Duration::from_millis(500);
    let frame = harness.frame(&vm, false, SIZE, vec![]);
    expect(
        &frame,
        &["Внешний вид", "ТЕМА", "СВЯЗИ", "ОБЛАКА", "КУРСОР"],
    );
    let at = frame
        .texts
        .iter()
        .filter(|(label, _)| label == "Выключен")
        .max_by(|(_, a), (_, b)| a.center().y.total_cmp(&b.center().y))
        .expect("cursor off segment")
        .1
        .center();
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(
        frame.output.actions.contains(&Action::SetAppearance {
            edge_effects: true,
            hide_remote_cursor: false,
        }),
        "{:?}",
        frame.output.actions
    );
}

/// The window speaks the language it is given, the switch hands it over, and the choice is
/// what `gui.toml` keeps.
#[test]
fn the_language_switch_changes_the_window_and_is_stored() {
    let mut vm = connected();
    vm.look.language = ui_text::Lang::En;
    let mut harness = Harness::new();
    let frame = harness.settle(&vm, false);
    expect(
        &frame,
        &["BIFROST", "Add computer", "2 computers · 2 displays"],
    );
    assert!(!shows(&frame, "Добавить компьютер"));

    // The row in Settings: RU | EN, in the shared rounded style.
    vm.look.language = ui_text::Lang::Ru;
    vm.local(&Action::ToggleModal(Modal::Settings));
    let size = egui::vec2(1280.0, 720.0);
    harness.frame(&vm, false, size, Vec::new());
    harness.now += Duration::from_millis(500);
    harness.frame(&vm, false, size, Vec::new());
    let frame = harness.frame(&vm, false, size, Vec::new());
    expect(&frame, &["ЯЗЫК", "RU", "EN"]);
    let at = text_position(&mut harness, &vm, "EN");
    let frame = harness.frame(&vm, false, size, click_at(at));
    assert_eq!(
        frame.output.actions,
        vec![Action::SetLook(Look {
            language: ui_text::Lang::En,
            ..vm.look.clone()
        })],
        "the switch asks for English"
    );

    // And that is the value the window writes to its own file.
    let dir = std::env::temp_dir().join(format!("bifrost-gui-language-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = bifrost_gui::gui_settings::path_in(&dir);
    let mut look = vm.look.clone();
    look.language = ui_text::Lang::En;
    bifrost_gui::gui_settings::save(&path, &look).expect("the directory is created");
    assert_eq!(
        bifrost_gui::gui_settings::load(&path).language,
        ui_text::Lang::En
    );
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.contains("language = \"en\""), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_registration_never_promises_a_working_emergency_shortcut() {
    use ui_text::{text, Key, Lang};
    for lang in [Lang::En, Lang::Ru] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        vm.modal = Some(Modal::Keys);
        let mut h = Harness::new();
        let promise = text(
            lang,
            Key::AlwaysGivesTheMouseAndKeyboardBackToThisComputerEvenIfTheServiceIsStuck,
        );
        assert!(shows(&h.settle(&vm, false), promise));
        vm.on_disconnected("service stopped".into());
        vm.on_connected("new service");
        let frame = h.settle(&vm, false);
        assert!(!shows(&frame, promise));
        expect(&frame, &[text(lang, Key::WaitingForTheServiceStatus)]);
    }
}

#[test]
fn unsupported_images_are_explained_even_before_text_sharing_is_enabled() {
    use ui_text::{text, Key, Lang};
    for lang in [Lang::En, Lang::Ru] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        vm.modal = Some(Modal::Clip);
        let status = vm.status.as_mut().unwrap();
        status.clipboard_enabled = false;
        status.clipboard_images_supported = false;
        let mut h = Harness::new();
        let reason = text(lang, Key::ThisSystemCannotSendImages);
        expect(&h.settle(&vm, false), &[reason]);
        vm.on_disconnected("service stopped".into());
        assert!(!shows(&h.settle(&vm, false), reason));
        vm.on_connected("new service");
        let pending = h.settle(&vm, false);
        assert!(!shows(&pending, reason));
        expect(&pending, &[text(lang, Key::WaitingForTheServiceStatus)]);
    }
}

#[test]
fn portal_text_consent_explains_the_direction_and_requires_a_deliberate_choice() {
    use ui_text::{text, Key, Lang};
    let size = egui::vec2(1280.0, 720.0);
    for lang in [Lang::Ru, Lang::En] {
        for theme in [Theme::Light, Theme::Dark] {
            let mut vm = connected();
            vm.look.language = lang;
            vm.look.theme = theme;
            vm.local(&Action::ToggleModal(Modal::Clip));
            let mut harness = Harness::new();
            harness.frame(&vm, false, size, Vec::new());
            harness.now += Duration::from_millis(500);
            let legacy = harness.frame(&vm, false, size, Vec::new());
            assert!(!shows(&legacy, text(lang, Key::PortalClipboardRisk)));
            for (allow, sharing) in [(false, true), (true, true), (false, false), (true, false)] {
                let status = vm.status.as_mut().unwrap();
                status.clipboard_enabled = sharing;
                status.clipboard_images_supported = false;
                status.allow_unclassified_portal_text = Some(allow);
                harness.frame(&vm, false, size, Vec::new());
                let frame = harness.frame(&vm, false, size, Vec::new());
                let label = text(
                    lang,
                    if allow {
                        Key::BlockPortalText
                    } else {
                        Key::AllowPortalText
                    },
                );
                expect(
                    &frame,
                    &[
                        text(lang, Key::PortalClipboardRisk),
                        text(lang, Key::ThisSystemCannotSendImages),
                        label,
                    ],
                );
                assert_eq!(
                    shows(&frame, text(lang, Key::PortalClipboardRestricted)),
                    sharing && !allow
                );
                let button = frame
                    .visible_texts
                    .iter()
                    .find(|(t, _)| t == label)
                    .expect("consent control is visible")
                    .1;
                let clicked = harness.frame(&vm, false, size, click_at(button.center()));
                let request =
                    clicked
                        .output
                        .actions
                        .iter()
                        .find_map(|action| match action.wire() {
                            Some((_, Msg::SetPortalClipboardText(settings))) => {
                                Some(settings.allow_unclassified)
                            }
                            _ => None,
                        });
                assert_eq!(request, (sharing || allow).then_some(!allow));
            }
        }
    }
}

/// A backend that cannot deliver the clipboard says so, and the window does not offer a switch
/// that could not do anything.
#[test]
fn a_backend_that_cannot_deliver_the_clipboard_offers_no_switch() {
    let mut vm = connected();
    vm.status
        .as_mut()
        .expect("a connected window has a status")
        .capabilities_unavailable = vec!["TEXT_CLIPBOARD".to_owned()];
    vm.local(&Action::ToggleModal(Modal::Clip));
    let mut harness = Harness::new();
    let size = egui::vec2(1280.0, 720.0);
    // The reveal takes 0.32 s of the window's clock; step past it.
    harness.frame(&vm, false, size, Vec::new());
    harness.now += Duration::from_millis(500);
    harness.frame(&vm, false, size, Vec::new());
    let frame = harness.frame(&vm, false, size, Vec::new());
    expect(
        &frame,
        &[
            "не может передавать содержимое буфера обмена",
            "общий буфер обмена недоступен",
        ],
    );
    // Clicking the switch where it is drawn sends nothing: it is drawn disabled.
    let at = text_position(&mut harness, &vm, "Выключен");
    let frame = harness.frame(&vm, false, size, click_at(at));
    assert!(
        !frame
            .output
            .actions
            .iter()
            .any(|action| matches!(action, Action::SetClipboard(_))),
        "{:?}",
        frame.output.actions
    );
}

#[test]
fn link_review_previews_the_entire_address_before_sending_or_opening_and_never_uses_an_old_confirmation(
) {
    use bifrost_gui::view_model::web_links::Edit;
    use ui_text::{text, Key};
    for lang in [ui_text::Lang::En, ui_text::Lang::Ru] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        vm.modal = Some(Modal::Clip);
        let mut s = status_with("LOCAL");
        s.members[1].link_review = true;
        s.members[1].clipboard_enabled = Some(true);
        let receipt = ipc::LinkReview {
            entry_id: 6,
            peer_node_id: config::node_id_from_hex(PEER_NODE).unwrap().to_vec(),
        };
        s.link_review = Some(receipt.clone());
        vm.apply(event(Msg::Status(s.clone())));
        let mut h = Harness::new();
        let _ = h.settle(&vm, false);
        let review = text_position(&mut h, &vm, text(lang, Key::LinkReview));
        let result = h.frame(&vm, false, SIZE, click_at(review));
        assert_eq!(
            result.output.actions,
            [Action::WebLink(Edit::ReviewReceived)]
        );
        vm.local(&result.output.actions[0]);
        let (id, Msg::GetClipboardHistoryItem(get)) = vm.take_outgoing().pop().unwrap() else {
            panic!("preview requests exact history item")
        };
        assert_eq!(get.id, 6);
        assert!(!get.copy_to_local);
        let link = format!("https://example.org/{}final-name", "a".repeat(130));
        vm.apply(support::answer(
            id,
            Msg::ClipboardHistoryItem(ipc::ClipboardHistoryItem {
                id: 6,
                text: link.clone(),
                chunk_index: 0,
                chunk_count: 1,
            }),
        ));
        let frame = h.settle(&vm, false);
        assert!(shows(&frame, &link));
        assert!(vm.take_outgoing().is_empty());
        let button = text_position(&mut h, &vm, text(lang, Key::LinkOpenHere));
        let confirm = h.frame(&vm, false, SIZE, click_at(button)).output.actions;
        assert_eq!(confirm, [Action::WebLink(Edit::Confirm)]);
        s.link_review.as_mut().unwrap().entry_id = 7;
        vm.apply(event(Msg::Status(s.clone())));
        vm.local(&confirm[0]);
        assert!(vm.take_outgoing().is_empty());
        s.link_review = None;
        vm.apply(event(Msg::Status(s.clone())));
        vm.apply(event(Msg::ClipboardHistory(ipc::ClipboardHistory {
            items: vec![ipc::ClipboardHistoryEntry {
                id: 12,
                size_bytes: link.len() as u64,
                preview: link[..120].to_owned(),
                ..Default::default()
            }],
        })));
        vm.local(&Action::WebLink(Edit::Inspect {
            entry: 12,
            peer: PEER_NODE.into(),
        }));
        let (id, Msg::GetClipboardHistoryItem(_)) = vm.take_outgoing().pop().unwrap() else {
            panic!("must request sender preview")
        };
        vm.apply(support::answer(
            id,
            Msg::ClipboardHistoryItem(ipc::ClipboardHistoryItem {
                id: 12,
                text: link.clone(),
                chunk_index: 0,
                chunk_count: 1,
            }),
        ));
        let frame = h.settle(&vm, false);
        assert!(shows(&frame, &link));
        assert!(shows(&frame, text(lang, Key::LinkAsk)));
        assert!(vm.take_outgoing().is_empty());
        vm.local(&Action::WebLink(Edit::Confirm));
        let (_, Msg::SendLink(sent)) = vm.take_outgoing().pop().unwrap() else {
            panic!("must send only the approved entry")
        };
        assert_eq!(sent.id, 12);
        assert_eq!(sent.peer_node_id, receipt.peer_node_id);
    }
}

#[test]
fn clipboard_search_uses_fresh_matching_ids_not_preview_text_and_enter_copies_only_the_selected_item(
) {
    use bifrost_gui::view_model::Request;
    let mut vm = connected();
    vm.look.reduce_motion = true;
    vm.local(&Action::ToggleModal(Modal::Clip));
    let entry = |id, preview: &str| ipc::ClipboardHistoryEntry {
        id,
        preview: preview.into(),
        direction: ipc::ClipboardHistoryDirection::Received as i32,
        peer_name: "LAPTOP".into(),
        ..Default::default()
    };
    vm.apply(event(Msg::ClipboardHistory(ipc::ClipboardHistory {
        items: vec![entry(9, "first"), entry(8, "second"), entry(7, "third")],
    })));
    let mut h = Harness::new();
    h.settle(&vm, false);
    let search = egui::Id::new("history-find");
    h.ctx.memory_mut(|m| m.request_focus(search));
    let query = "beyond-preview";
    let frame = h.frame(&vm, false, SIZE, vec![egui::Event::Text(query.into())]);
    assert!(!shows(&frame, "first"));
    let outgoing = (0..20)
        .find_map(|_| {
            h.frame(&vm, false, SIZE, Vec::new())
                .output
                .actions
                .into_iter()
                .find(|action| matches!(action, Action::SearchHistory(_)))
        })
        .expect("the debounced search runs");
    assert!(!format!("{outgoing:?}").contains(query));
    let Some((Request::SearchHistory, Msg::SearchClipboardHistory(find))) = outgoing.wire() else {
        panic!("query not routed to core")
    };
    assert_eq!(find.query, query);
    vm.local(&outgoing);
    let id = vm.begin_request(Request::SearchHistory, Instant::now());
    let found = |ids| Msg::ClipboardMatches(ipc::ClipboardMatches { ids });
    vm.apply(support::answer(id + 1, found(vec![8])));
    assert!(!shows(&h.settle(&vm, false), "second"));
    vm.apply(support::answer(id, found(vec![9, 7])));
    let visible = h.settle(&vm, false);
    expect(&visible, &["first", "third"]);
    assert!(!shows(&visible, "second"));
    h.frame(&vm, false, SIZE, vec![key(egui::Key::ArrowDown)]);
    let copy = h.frame(&vm, false, SIZE, vec![key(egui::Key::Enter)]);
    assert_eq!(copy.output.actions, [Action::CopyClipboardHistory(7)]);
    vm.apply(event(Msg::ClipboardHistory(
        ipc::ClipboardHistory::default(),
    )));
    vm.apply(support::answer(id, found(vec![7])));
    let cleared = h.settle(&vm, false);
    assert!(!shows(&cleared, "third") && !shows(&cleared, query));
}

/// One history row is the metadata line (with a human size), the flat one-line
/// preview and «Копировать»; «Обновить» is gone, and clearing asks first.
#[test]
fn a_history_row_is_compact_and_clearing_asks_first() {
    let mut vm = connected();
    vm.local(&Action::ToggleModal(Modal::Clip));
    let age_ms: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past 1970")
        .as_millis()
        .try_into()
        .expect("the clock fits in u64 milliseconds");
    vm.apply(event(Msg::ClipboardHistory(ipc::ClipboardHistory {
        items: vec![ipc::ClipboardHistoryEntry {
            id: 7,
            direction: ipc::ClipboardHistoryDirection::Received as i32,
            peer_name: "linux-box".to_owned(),
            time_unix_ms: age_ms - 5_000,
            size_bytes: 1_048_576,
            preview: "первая строка\nвторая строка".to_owned(),
        }],
    })));
    let mut harness = Harness::new();
    // The reveal takes 0.32 s of the window's clock; step past it.
    harness.frame(&vm, false, SIZE, Vec::new());
    harness.now += Duration::from_millis(500);
    let frame = harness.frame(&vm, false, SIZE, Vec::new());
    expect(
        &frame,
        &[
            "Получено",
            "linux-box",
            "· 1 МиБ",
            "первая строка вторая строка",
            "Копировать",
            "Очистить историю",
        ],
    );
    assert!(
        !shows(&frame, "Обновить"),
        "the history refreshes by itself"
    );

    // The first click only asks; the same spot now draws the confirmation.
    let at = text_position(&mut harness, &vm, "Очистить историю");
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(
        !frame
            .output
            .actions
            .contains(&Action::ClearClipboardHistory),
        "{:?}",
        frame.output.actions
    );
    let frame = harness.frame(&vm, false, SIZE, Vec::new());
    expect(&frame, &["Очистить историю на этом компьютере?", "Отмена"]);

    // «Отмена» puts the question away without clearing anything.
    let at = text_position(&mut harness, &vm, "Отмена");
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(!frame
        .output
        .actions
        .contains(&Action::ClearClipboardHistory));
    let frame = harness.frame(&vm, false, SIZE, Vec::new());
    assert!(!shows(&frame, "Очистить историю на этом компьютере?"));

    // Asking again and confirming is what sends the clear.
    let at = text_position(&mut harness, &vm, "Очистить историю");
    harness.frame(&vm, false, SIZE, click_at(at));
    let at = text_position(&mut harness, &vm, "Очистить историю");
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert!(
        frame
            .output
            .actions
            .contains(&Action::ClearClipboardHistory),
        "{:?}",
        frame.output.actions
    );
}

/// Every square badge of a frame and the glyph painted inside it: the four letters of the dock's
/// cells, the six boxes of a pairing code. A badge is one of the sizes below and its glyph is
/// painted inside it, which is enough to tell them apart from the window's other rectangles.
fn badges(frame: &Frame) -> Vec<(&str, egui::Rect, egui::Rect)> {
    /// A letter of the dock, a digit of the code.
    const SIZES: [egui::Vec2; 2] = [egui::vec2(20.0, 20.0), egui::vec2(34.0, 46.0)];
    let mut found = Vec::new();
    for (text, ink) in &frame.texts {
        if text.chars().count() != 1 {
            continue;
        }
        let badge = frame
            .rects
            .iter()
            .filter(|rect| SIZES.contains(&rect.size()))
            .filter(|rect| rect.expand(2.0).contains(ink.center()))
            .min_by(|a, b| {
                (a.center() - ink.center())
                    .length_sq()
                    .total_cmp(&(b.center() - ink.center()).length_sq())
            });
        if let Some(badge) = badge {
            found.push((text.as_str(), *badge, *ink));
        }
    }
    found
}

/// The owner's complaint: the letter of a badge sat low and to the left, because the glyph was
/// centred by the box the font measures rather than by the ink it paints.
#[test]
fn every_badge_centres_its_glyph_on_its_own_square() {
    let mut vm = connected();
    vm.apply(event(Msg::PairingWindow(protocol::ipc::PairingWindow {
        open: true,
        address: "192.168.1.24:47901".to_owned(),
        seconds_remaining: 90,
        attempt_id: support::attempt_id(),
    })));
    vm.apply(event(Msg::PairingPrompt(pairing_prompt())));
    vm.local(&Action::ToggleModal(Modal::Pairs));
    let mut harness = Harness::new();
    // The reveal takes 0.32 s of the window's clock; step past it.
    harness.frame(&vm, false, SIZE, Vec::new());
    harness.now += Duration::from_millis(500);
    let frame = harness.frame(&vm, false, SIZE, Vec::new());
    let mut letters: Vec<&str> = badges(&frame).iter().map(|(text, ..)| *text).collect();
    letters.sort_unstable();
    assert_eq!(
        letters,
        ["1", "2", "3", "4", "8", "9", "A", "B", "C", "D"],
        "the badges of the dock"
    );
    for (text, badge, ink) in badges(&frame) {
        let off = ink.center() - badge.center();
        assert!(
            off.x.abs() <= 1.0 && off.y.abs() <= 1.0,
            "«{text}» is painted at {ink:?}, {off:?} from the centre of {badge:?}"
        );
    }
}

/// The clipboard rows say how long ago in words, and the frame that draws them is the one due
/// when the soonest of them changes — a minute away, not a second.
#[test]
fn a_history_row_says_how_long_ago_in_words_and_asks_for_the_next_minute() {
    let mut vm = connected();
    vm.local(&Action::ToggleModal(Modal::Clip));
    let now_ms: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past 1970")
        .as_millis()
        .try_into()
        .expect("the clock fits in u64 milliseconds");
    let entry = |id: u64, age_ms: u64| ipc::ClipboardHistoryEntry {
        id,
        direction: ipc::ClipboardHistoryDirection::Received as i32,
        peer_name: "linux-box".to_owned(),
        time_unix_ms: now_ms - age_ms,
        size_bytes: 56,
        preview: "текст".to_owned(),
    };
    vm.apply(event(Msg::ClipboardHistory(ipc::ClipboardHistory {
        items: vec![
            // 20 s into the eleventh minute: forty seconds to «12 минут назад».
            entry(1, 11 * 60_000 + 20_000),
            // A minute into the fifth hour: fifty-nine minutes to «5 часов назад».
            entry(2, 4 * 3_600_000 + 60_000),
        ],
    })));
    let mut harness = Harness::new();
    harness.frame(&vm, false, SIZE, Vec::new());
    harness.now += Duration::from_millis(500);
    let frame = harness.frame(&vm, false, SIZE, Vec::new());
    expect(&frame, &["· 11 минут назад ·", "· 4 часа назад ·"]);
    assert!(
        !shows(&frame, " с назад"),
        "a row must not count seconds: {:?}",
        frame.texts
    );
    let wait = frame
        .output
        .repaint_after
        .expect("the rows are counted in minutes, so a frame is due");
    assert!(
        (Duration::from_secs(35)..=Duration::from_secs(45)).contains(&wait),
        "the next frame is the one that relabels the oldest row: {wait:?}"
    );
}

#[test]
fn clipboard_send_result_stays_above_scrolling_history_in_both_languages_and_themes() {
    let bounds = |frame: &Frame, needle: &str| {
        frame
            .texts
            .iter()
            .find(|(value, _)| value == needle)
            .unwrap_or_else(|| panic!("missing {needle:?}"))
            .1
    };
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        for theme in [Theme::Dark, Theme::Light] {
            for ok in [true, false] {
                for size in [egui::vec2(1280.0, 720.0), egui::vec2(1745.0, 1091.0)] {
                    let mut vm = connected();
                    vm.look.language = lang;
                    vm.look.theme = theme;
                    vm.local(&Action::ToggleModal(Modal::Clip));
                    vm.apply(event(Msg::ClipboardHistory(ipc::ClipboardHistory {
                        items: (1..=30)
                            .map(|id| ipc::ClipboardHistoryEntry {
                                id,
                                direction: ipc::ClipboardHistoryDirection::Copied as i32,
                                peer_name: "source".to_owned(),
                                time_unix_ms: 0,
                                size_bytes: 16,
                                preview: format!("history item {id}"),
                            })
                            .collect(),
                    })));
                    let request = vm.begin_clipboard_send(PEER_NODE, Instant::now());
                    vm.apply(ipc::GuiFrame {
                        request_id: request,
                        ..event(Msg::OpResult(ipc::OpResult {
                            ok,
                            error_code: "offline".to_owned(),
                        }))
                    });
                    let expected = vm.outcome.as_ref().unwrap().text.as_str();
                    let first_preview = vm.clipboard_history.first().unwrap().preview.as_str();
                    let mut harness = Harness::new();
                    harness.frame(&vm, false, size, Vec::new());
                    harness.now += Duration::from_millis(500);
                    harness.frame(&vm, false, size, Vec::new());
                    let frame = harness.frame(&vm, false, size, Vec::new());
                    let result = bounds(&frame, expected);
                    let shared = bounds(
                        &frame,
                        &ui_text::text(lang, ui_text::Key::SharedClipboard).to_uppercase(),
                    );
                    assert!(result.top() > 16.0 && result.bottom() < shared.top());
                    assert!(result.left() > 16.0 && result.right() < size.x - 16.0);
                    assert_eq!(
                        frame
                            .texts
                            .iter()
                            .filter(|(value, _)| value.contains(expected))
                            .count(),
                        1,
                        "feedback belongs to the dialog, not a toast behind its scrim"
                    );
                    let first = bounds(&frame, first_preview);
                    harness.frame(
                        &vm,
                        false,
                        size,
                        vec![
                            egui::Event::PointerMoved(egui::pos2(size.x / 2.0, size.y / 2.0)),
                            egui::Event::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: egui::vec2(0.0, -1500.0),
                                phase: egui::TouchPhase::Move,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                    );
                    harness.now += Duration::from_millis(500);
                    let scrolled = harness.frame(&vm, false, size, Vec::new());
                    let after = bounds(&scrolled, expected);
                    assert!((after.top() - result.top()).abs() < 1.0);
                    assert!(
                        scrolled
                            .texts
                            .iter()
                            .find(|(value, _)| value == first_preview)
                            .is_none_or(|(_, rect)| rect.top() < first.top() - 50.0),
                        "the history scrolled while its result stayed visible"
                    );
                }
            }
        }
    }
}

fn cancelled_pairing(lang: ui_text::Lang, theme: Theme) -> ViewModel {
    let mut vm = connected();
    vm.look.language = lang;
    vm.look.theme = theme;
    vm.pairing.expanded = true;
    vm.apply(event(Msg::PairingPrompt(pairing_prompt())));
    vm.apply(event(Msg::PairingResult(ipc::PairingResult {
        outcome: ipc::PairingOutcome::Rejected as i32,
        ceremony_id: vec![0x42; 16],
        error_code: "PAIRING_CANCELLED".into(),
        ..Default::default()
    })));
    vm
}

#[test]
fn cancelled_pairing_shows_localized_status_without_the_old_code() {
    for lang in [ui_text::Lang::En, ui_text::Lang::Ru] {
        for theme in [Theme::Light, Theme::Dark] {
            let vm = cancelled_pairing(lang, theme);
            let mut harness = Harness::new();
            let frame = harness.settle(&vm, false);
            expect(
                &frame,
                &[ui_text::text(lang, ui_text::Key::PairingCancelled)],
            );
            assert!(frame
                .texts
                .iter()
                .any(|(line, _)| line == ui_text::text(lang, ui_text::Key::PairingCancelled)));
            assert!(!shows(&frame, "482 913"));
            assert!(!shows(
                &frame,
                ui_text::text(lang, ui_text::Key::YesTheyMatch)
            ));
        }
    }
}

#[test]
fn optional_cancelled_pairing_pngs() {
    let Some(dir) = std::env::var_os("BIFROST_PAIRING_SHOTS") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (lang, language) in [(ui_text::Lang::En, "en"), (ui_text::Lang::Ru, "ru")] {
        for (theme, theme_name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
            let vm = cancelled_pairing(lang, theme);
            let now = Instant::now();
            let mut state = UiState::new(now);
            let mut harness = egui_kittest::Harness::builder()
                .with_size(SIZE)
                .wgpu()
                .build_ui(move |ui| {
                    ui::draw(
                        ui,
                        &vm,
                        &mut state,
                        Env {
                            now,
                            animate: false,
                        },
                    );
                });
            harness.run_steps(3);
            harness
                .render()
                .unwrap()
                .save(dir.join(format!("pairing-cancelled-{language}-{theme_name}.png")))
                .unwrap();
        }
    }
}

#[test]
fn audio_sidebar_destinations_have_distinct_accessible_names_and_tooltips() {
    for lang in [ui_text::Lang::En, ui_text::Lang::Ru] {
        let mut vm = connected();
        vm.look.language = lang;
        let settings = Modal::Audio.title(lang);
        let player = ui_text::text(lang, ui_text::Key::AudioPlayer);
        assert_ne!(settings, player);
        let ctx = egui::Context::default();
        ui::install_fonts(&ctx);
        ctx.enable_accesskit();
        let now = Instant::now();
        let mut state = UiState::new(now);
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE)),
                ..Default::default()
            },
            |ui| {
                ui::draw(
                    ui,
                    &vm,
                    &mut state,
                    Env {
                        now,
                        animate: false,
                    },
                );
            },
        );
        output.textures_delta.clear();
        let tree = output.platform_output.accesskit_update.unwrap();
        for label in [settings, player] {
            assert!(tree
                .nodes
                .iter()
                .any(|(_, node)| node.role() == egui::accesskit::Role::Button
                    && node.label() == Some(label)));
        }
        let mut harness = Harness::new();
        harness.settle(&vm, false);
        let settings_slot = Modal::ALL
            .iter()
            .position(|modal| *modal == Modal::Audio)
            .unwrap();
        for (slot, label) in [(settings_slot, settings), (Modal::ALL.len() + 1, player)] {
            let at = egui::pos2(SIZE.x - 60.0, 60.0 + 12.0 + slot as f32 * 62.0 + 22.0);
            let frame = harness.frame(&vm, false, SIZE, vec![egui::Event::PointerMoved(at)]);
            expect(&frame, &[label]);
        }
    }
}

#[test]
fn modal_keyboard_focus_stays_on_its_layer_and_returns_to_the_invoker() {
    let mut vm = connected();
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    let slot = Modal::ALL
        .iter()
        .position(|modal| *modal == Modal::Pairs)
        .unwrap();
    let launcher = egui::pos2(SIZE.x - 60.0, 60.0 + 12.0 + slot as f32 * 62.0 + 22.0);
    let frame = harness.frame(&vm, false, SIZE, click_at(launcher));
    assert!(frame
        .output
        .actions
        .contains(&Action::ToggleModal(Modal::Pairs)));
    let invoker = harness
        .ctx
        .memory(|memory| memory.focused())
        .expect("the activated navigation control owns focus");
    vm.local(&Action::ToggleModal(Modal::Pairs));
    harness.settle(&vm, false);
    harness.now += Duration::from_secs(1);
    harness.frame(&vm, false, SIZE, Vec::new());
    let close = harness
        .ctx
        .memory(|memory| memory.focused())
        .expect("opening a modal focuses its Close control");

    let mut reverse_tab = key(egui::Key::Tab);
    if let egui::Event::Key { modifiers, .. } = &mut reverse_tab {
        modifiers.shift = true;
    }
    harness.frame(&vm, false, SIZE, vec![reverse_tab]);
    let frame = harness.frame(&vm, false, SIZE, Vec::new());
    let focus = harness
        .ctx
        .memory(|memory| memory.focused())
        .expect("reverse traversal wraps to a visible modal action");
    let response = harness.ctx.read_response(focus).unwrap();
    assert_ne!(focus, close);
    assert_eq!(
        Some(response.layer_id),
        harness.ctx.memory(|memory| memory.top_modal_layer())
    );
    assert!(
        frame.visible_texts.iter().any(|(text, bounds)| {
            text == ui_text::text(vm.look.language, ui_text::Key::OpenThePairingWindow2)
                && response.rect.contains(bounds.center())
        }),
        "the focused modal action must have a fully painted label, not the matching underlay label"
    );
    let frame = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Enter)]);
    assert!(frame
        .output
        .actions
        .contains(&Action::StartPairing { window_s: 120 }));

    harness.frame(&vm, false, SIZE, vec![key(egui::Key::Tab)]);
    harness.frame(&vm, false, SIZE, Vec::new());
    assert_eq!(harness.ctx.memory(|memory| memory.focused()), Some(close));
    let frame = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Escape)]);
    assert!(frame.output.actions.contains(&Action::CloseModal));
    vm.local(&Action::CloseModal);
    harness.frame(&vm, false, SIZE, Vec::new());
    assert_eq!(harness.ctx.memory(|memory| memory.focused()), Some(invoker));
    harness.frame(&vm, false, SIZE, Vec::new());
    assert_eq!(harness.ctx.memory(|memory| memory.focused()), Some(invoker));
}

#[test]
fn escape_dismisses_display_properties_before_the_open_pairing_window() {
    let mut vm = connected();
    vm.apply(event(Msg::PairingWindow(ipc::PairingWindow {
        open: true,
        address: "192.168.1.24:47901".into(),
        seconds_remaining: 120,
        attempt_id: vec![1; 16],
    })));
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    let node = &vm.editor.nodes[0];
    harness.state.selected_display = Some((node.node_id.clone(), node.displays[0].id.clone()));
    harness.settle(&vm, false);
    let first = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Escape)]);
    assert!(harness.state.selected_display.is_none());
    assert!(!first.output.actions.contains(&Action::ClosePairingWindow));
    let second = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Escape)]);
    assert!(second.output.actions.contains(&Action::ClosePairingWindow));
}

#[test]
fn popup_escape_does_not_also_dismiss_its_containing_dialog() {
    let mut vm = connected();
    vm.modal = Some(Modal::Audio);
    vm.audio.available = true;
    vm.audio.status = Some(ipc::AudioStatus {
        revision: 1,
        config: Some(vm.audio.draft.clone()),
        ..Default::default()
    });
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    harness.now += Duration::from_secs(1);
    harness.settle(&vm, false);
    let at = text_position(
        &mut harness,
        &vm,
        ui_text::text(vm.look.language, ui_text::Key::AudioNoTarget),
    );
    harness.frame(&vm, false, SIZE, click_at(at));
    assert!(egui::Popup::is_any_open(&harness.ctx));
    let frame = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Escape)]);
    assert!(!frame.output.actions.contains(&Action::CloseModal));
    assert!(!egui::Popup::is_any_open(&harness.ctx));
}

#[test]
fn reverse_tab_reveals_the_scrolled_audio_checkbox() {
    let mut vm = connected();
    vm.modal = Some(Modal::Audio);
    vm.audio.available = true;
    vm.audio.status = Some(ipc::AudioStatus {
        revision: 1,
        config: Some(vm.audio.draft.clone()),
        ..Default::default()
    });
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    harness.now += Duration::from_secs(1);
    harness.settle(&vm, false);
    let close = harness.ctx.memory(|memory| memory.focused()).unwrap();
    let advanced = text_position(
        &mut harness,
        &vm,
        ui_text::text(vm.look.language, ui_text::Key::AudioAdvanced),
    );
    harness.frame(&vm, false, SIZE, click_at(advanced));
    for _ in 0..20 {
        harness.frame(&vm, false, SIZE, Vec::new());
    }
    // Start from the actual Close response captured on opening, not a fabricated ID.
    harness.ctx.memory_mut(|memory| memory.request_focus(close));
    let frame = harness.frame(&vm, false, SIZE, Vec::new());
    let label = ui_text::text(vm.look.language, ui_text::Key::AudioAllowDefaultMic);
    assert!(!frame.visible_texts.iter().any(|(text, _)| text == label));

    let mut reverse_tab = key(egui::Key::Tab);
    if let egui::Event::Key { modifiers, .. } = &mut reverse_tab {
        modifiers.shift = true;
    }
    harness.frame(&vm, false, SIZE, vec![reverse_tab]);
    let mut frame = harness.frame(&vm, false, SIZE, Vec::new());
    for _ in 0..24 {
        frame = harness.frame(&vm, false, SIZE, Vec::new());
    }
    let focused = harness.ctx.memory(|memory| memory.focused()).unwrap();
    let response = harness.ctx.read_response(focused).unwrap();
    assert!(
        frame
            .visible_texts
            .iter()
            .any(|(text, bounds)| { text == label && response.rect.contains(bounds.center()) }),
        "reverse traversal must reveal the focused checkbox without manual scrolling"
    );
}

#[test]
fn compact_pairing_preserves_readable_map_and_navigation_captions() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.pairing.expanded = true;
        vm.config.display_name = "REVIEW-WORKSTATION".into();
        let mut doc = two_node_doc(15);
        doc.members[0]
            .display_name
            .clone_from(&vm.config.display_name);
        vm.apply(event(Msg::TopologyDoc(doc)));
        let mut status = status_with("LOCAL");
        status.members[0]
            .display_name
            .clone_from(&vm.config.display_name);
        vm.apply(event(Msg::Status(status)));
        let mut harness = Harness::new();
        let size = egui::vec2(960.0, 720.0);
        harness.frame(&vm, false, size, Vec::new());
        harness.now += Duration::from_secs(1);
        let frame = harness.frame(&vm, false, size, Vec::new());
        let model = vm.map_model();
        for node in &model.nodes {
            assert!(
                frame
                    .visible_texts
                    .iter()
                    .any(|(text, bounds)| text == &node.name && bounds.bottom() < 400.0),
                "computer-name glyphs remain unelided and unclipped in the compact map"
            );
        }
        assert!(frame
            .rects
            .iter()
            .any(|rect| rect.width() >= 90.0 && rect.height() >= 45.0 && rect.bottom() < 400.0));
        for modal in Modal::ALL {
            assert!(frame
                .texts
                .iter()
                .any(|(label, bounds)| label == modal.title(lang)
                    && bounds.left() >= 816.0
                    && bounds.right() <= 960.0));
        }
    }
}

#[test]
fn compact_pairing_close_is_reachable_by_scrolling_without_resizing() {
    let mut vm = connected();
    vm.pairing.expanded = true;
    vm.config.listen_address = "0.0.0.0".into();
    vm.apply(event(Msg::PairingWindow(ipc::PairingWindow {
        open: true,
        address: "0.0.0.0:47901".into(),
        seconds_remaining: 120,
        attempt_id: vec![1; 16],
    })));
    let size = egui::vec2(960.0, 720.0);
    let mut harness = Harness::new();
    harness.frame(&vm, false, size, Vec::new());
    let mut frame = harness.frame(&vm, false, size, Vec::new());
    let label = ui_text::text(vm.look.language, ui_text::Key::ClosePairingWindow);
    let mut close_at = None;
    for _ in 0..12 {
        if let Some((_, bounds)) = frame.visible_texts.iter().find(|(text, _)| text == label) {
            close_at = Some(bounds.center());
            break;
        }
        harness.frame(
            &vm,
            false,
            size,
            vec![
                egui::Event::PointerMoved(egui::pos2(size.x / 2.0, size.y - 70.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -120.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        for _ in 0..8 {
            frame = harness.frame(&vm, false, size, Vec::new());
        }
    }
    let close_at = close_at.expect("Close becomes fully visible without changing window size");
    let frame = harness.frame(&vm, false, size, click_at(close_at));
    assert!(frame.output.actions.contains(&Action::ClosePairingWindow));
}

#[test]
fn pairing_close_and_rename_are_real_discoverable_actions() {
    let mut vm = connected();
    vm.apply(event(Msg::PairingWindow(ipc::PairingWindow {
        open: true,
        address: "192.168.1.24:47901".into(),
        seconds_remaining: 120,
        attempt_id: vec![1; 16],
    })));
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    for (key, action) in [
        (ui_text::Key::ClosePairingWindow, Action::ClosePairingWindow),
        (
            ui_text::Key::RenameComputer,
            Action::EditName(Some(vm.this_name())),
        ),
    ] {
        let at = text_position(&mut harness, &vm, ui_text::text(vm.look.language, key));
        let frame = harness.frame(&vm, false, SIZE, click_at(at));
        assert!(frame.output.actions.contains(&action));
    }
}

#[test]
fn double_clicking_the_local_caption_selects_the_name_and_enter_submits_only_the_edit() {
    let mut vm = connected();
    let mut harness = Harness::new();
    harness.settle(&vm, false);
    let at = text_position(&mut harness, &vm, "Workstation");
    harness.frame(&vm, false, SIZE, click_at(at));
    let frame = harness.frame(&vm, false, SIZE, click_at(at));
    assert_eq!(
        frame.output.actions,
        [Action::EditName(Some("Workstation".into()))]
    );
    vm.local(&frame.output.actions[0]);
    harness.settle(&vm, false);
    let frame = harness.frame(&vm, false, SIZE, vec![egui::Event::Text("Ноутбук".into())]);
    assert_eq!(
        frame.output.actions,
        [Action::EditName(Some("Ноутбук".into()))]
    );
    vm.local(&frame.output.actions[0]);
    let frame = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Enter)]);
    assert_eq!(
        frame.output.actions,
        [Action::RenameComputer("Ноутбук".into())]
    );
    assert_eq!(
        vm.this_name(),
        "Workstation",
        "waiting for the actual core acknowledgement"
    );
    let frame = harness.frame(&vm, false, SIZE, vec![key(egui::Key::Escape)]);
    assert!(frame.output.actions.contains(&Action::EditName(None)));
    assert!(
        harness.state.selected_display.is_some(),
        "escape cancels the draft first"
    );
}

#[test]
fn paused_clipboard_can_resume_without_opting_in_or_sending_to_a_stale_target() {
    use ui_text::{text, Key, Lang};
    for (lang, remaining) in [(Lang::En, Some(15)), (Lang::Ru, Some(0))] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.reduce_motion = true;
        vm.local(&Action::ToggleModal(Modal::Clip));
        let mut status = status_with("LOCAL");
        status.clipboard_enabled = false;
        status.clipboard_pause_minutes = remaining;
        vm.apply(event(Msg::Status(status.clone())));
        assert_eq!(vm.clipboard_targets().count(), 0);
        let mut h = Harness::new();
        let frame = h.settle(&vm, false);
        expect(
            &frame,
            &[
                text(lang, Key::ResumeClipboard),
                text(lang, Key::DisableClipboard),
            ],
        );
        assert!(!shows(&frame, text(lang, Key::TheSharedClipboardIsOff)));
        let resume = text_position(&mut h, &vm, text(lang, Key::ResumeClipboard));
        let clicked = h.frame(&vm, false, SIZE, click_at(resume));
        assert_eq!(clicked.output.actions, [Action::PauseClipboard(0)]);
        status.clipboard_pause_minutes = None;
        status.features.clear();
        vm.apply(event(Msg::Status(status)));
        assert!(!shows(
            &h.settle(&vm, false),
            text(lang, Key::ResumeClipboard)
        ));
    }
}

#[test]
fn clipboard_port_conflict_keeps_input_and_local_history_separate_from_remote_delivery() {
    use ui_text::{text, Key, Lang};
    for (lang, theme) in [(Lang::En, Theme::Light), (Lang::Ru, Theme::Dark)] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.look.theme = theme;
        vm.look.reduce_motion = true;
        vm.local(&Action::ToggleModal(Modal::Clip));
        let mut harness = Harness::new();
        assert_eq!(vm.clipboard_targets().count(), 1);
        vm.status.as_mut().unwrap().local_listener = Some(ipc::LocalListener {
            address: "192.168.1.11".into(),
            port: 47901,
            clipboard_waiting: true,
            ..Default::default()
        });
        let frame = harness.settle(&vm, false);
        expect(&frame, &[text(lang, Key::ClipboardPortWaiting)]);
        assert!(!shows(&frame, text(lang, Key::TheSharedClipboardIsOff)));
        assert!(vm.workspace().unwrap().network_issue().is_none());
        assert_eq!(vm.clipboard_targets().count(), 0);
        vm.status
            .as_mut()
            .unwrap()
            .local_listener
            .as_mut()
            .unwrap()
            .clipboard_waiting = false;
        assert_eq!(vm.clipboard_targets().count(), 1);
        assert!(!shows(
            &harness.settle(&vm, false),
            text(lang, Key::ClipboardPortWaiting)
        ));
    }
}

#[test]
fn clipboard_advice_needs_a_live_peer_report_not_an_old_core_default() {
    for lang in [ui_text::Lang::Ru, ui_text::Lang::En] {
        let mut vm = connected();
        vm.look.language = lang;
        vm.local(&Action::ToggleModal(Modal::Clip));
        let mut harness = Harness::new();
        harness.settle(&vm, false);
        harness.now += Duration::from_secs(1);
        let line = ui_text::fill(lang, ui_text::Key::EnablePeerClipboard, &[&"linux-box"]);
        for (online, enabled) in [
            (true, None),
            (true, Some(false)),
            (false, Some(false)),
            (true, Some(true)),
        ] {
            let peer = &mut vm.status.as_mut().unwrap().members[1];
            peer.online = online;
            peer.clipboard_enabled = enabled;
            let frame = harness.settle(&vm, false);
            assert_eq!(shows(&frame, &line), online && enabled == Some(false));
            assert_eq!(
                vm.clipboard_targets().count(),
                usize::from(online && enabled != Some(false))
            );
        }
    }
}

#[test]
fn cached_map_reuses_stable_presentation_without_stale_focus_language_or_drag() {
    let mut vm = connected();
    let mut cache = bifrost_gui::view_model::layout::MapCache::default();
    let nodes = cache.get(&vm).nodes.as_ptr();
    assert_eq!(
        nodes,
        cache.get(&vm).nodes.as_ptr(),
        "stable paints reuse node labels and links"
    );
    for change in [
        "focus",
        "language",
        "drag",
        "guard",
        "pause",
        "version",
        "disconnect",
    ] {
        match change {
            "focus" => vm.status = Some(status_with("REMOTE")),
            "language" => vm.look.language = ui_text::Lang::En,
            "drag" => vm.editor.placement[0].x += 30.0,
            "guard" => vm.status.as_mut().unwrap().game_guard_reason = "fullscreen".into(),
            "pause" => vm.status.as_mut().unwrap().edge_pause_minutes = 5,
            "version" => {
                vm.app_versions.insert(PEER_NODE.into(), "999.0.0".into());
            }
            _ => vm.on_disconnected("fixture".into()),
        }
        assert_eq!(
            cache.get(&vm),
            &vm.map_model(),
            "{change} must invalidate independently of topology revision"
        );
    }
}
