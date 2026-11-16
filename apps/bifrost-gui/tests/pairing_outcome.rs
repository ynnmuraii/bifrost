mod support;

use std::time::Instant;

use bifrost_gui::view_model::Request;
use protocol::ipc::gui_frame::Msg;
use support::{answer, event, pairing_prompt, view};

#[test]
fn audit_unstructured_pairing_ack_is_not_trust_confirmation() {
    let mut vm = view();
    vm.apply(event(Msg::PairingPrompt(pairing_prompt())));
    let id = vm.begin_request(Request::PairingAnswer, Instant::now());
    vm.apply(answer(
        id,
        Msg::OpResult(protocol::ipc::OpResult {
            ok: true,
            error_code: String::new(),
        }),
    ));
    assert!(
        vm.pairing.paired.is_none(),
        "a processed rejection is not pairing"
    );
    assert!(
        vm.outcome.is_none(),
        "no generic success for pairing answers"
    );
    assert!(!vm.log.iter().any(|line| line.contains("сопряжён")));
}

#[test]
fn audit_only_a_committed_pairing_outcome_shows_success() {
    use protocol::ipc::{PairingOutcome, PairingResult};
    for outcome in [
        PairingOutcome::Paired,
        PairingOutcome::Rejected,
        PairingOutcome::Failed,
        PairingOutcome::Unspecified,
    ] {
        let mut vm = view();
        vm.apply(event(Msg::PairingPrompt(pairing_prompt())));
        let id = vm.begin_request(Request::PairingAnswer, Instant::now());
        let result = PairingResult {
            outcome: outcome as i32,
            peer_name: "LAPTOP".into(),
            ceremony_id: pairing_prompt().attempt_id,
            ..Default::default()
        };
        let bytes = protocol::encode_message(protocol::Channel::Ipc, &result).unwrap();
        let decoded = protocol::decode_message::<PairingResult>(protocol::Channel::Ipc, &bytes)
            .unwrap()
            .unwrap();
        vm.apply(event(Msg::PairingResult(decoded)));
        vm.apply(answer(
            id,
            Msg::OpResult(protocol::ipc::OpResult {
                ok: outcome != PairingOutcome::Failed,
                error_code: String::new(),
            }),
        ));
        assert_eq!(
            vm.pairing.paired.as_deref(),
            (outcome == PairingOutcome::Paired).then_some("LAPTOP")
        );
        assert_eq!(
            vm.outcome.as_ref().is_some_and(|result| result.ok),
            outcome == PairingOutcome::Paired
        );
        assert!(vm.pairing.prompt.is_none());
        assert!(!vm.pairing.dialing);
    }
}

#[test]
fn paired_link_failure_is_visible_in_both_languages_and_reply_orders() {
    for lang in [ui_text::Lang::En, ui_text::Lang::Ru] {
        for result_first in [false, true] {
            let mut vm = view();
            vm.look.language = lang;
            let prompt = pairing_prompt();
            vm.apply(event(Msg::PairingPrompt(prompt.clone())));
            let id = vm.begin_request(Request::PairingAnswer, Instant::now());
            let result = Msg::PairingResult(protocol::ipc::PairingResult {
                outcome: protocol::ipc::PairingOutcome::Paired as i32,
                peer_name: prompt.peer_name,
                ceremony_id: prompt.attempt_id,
                error_code: "LINK_START".into(),
            });
            let ack = Msg::OpResult(protocol::ipc::OpResult {
                ok: true,
                error_code: String::new(),
            });
            if result_first {
                vm.apply(event(result));
                vm.apply(answer(id, ack));
            } else {
                vm.apply(answer(id, ack));
                vm.apply(event(result));
            }
            let outcome = vm.outcome.as_ref().expect("pairing outcome is visible");
            assert!(outcome.ok, "trust was committed");
            assert_eq!(
                outcome.text,
                ui_text::text(lang, ui_text::Key::PairingSavedLinkFailed)
            );
            assert!(vm.pairing.paired.is_some());
        }
    }
}

#[test]
fn completed_answer_does_not_clear_a_newer_ceremony_prompt() {
    for result_first in [false, true] {
        let mut vm = view();
        let a = pairing_prompt();
        vm.apply(event(Msg::PairingPrompt(a.clone())));
        let a_request = vm.begin_request(Request::PairingAnswer, Instant::now());
        let mut b = pairing_prompt();
        b.attempt_id = vec![0x24; 16];
        b.peer_name = "WORKSTATION".into();
        vm.apply(event(Msg::PairingPrompt(b.clone())));
        let b_request = vm.begin_request(Request::PairingAnswer, Instant::now());
        vm.apply(event(Msg::PairingWindow(protocol::ipc::PairingWindow {
            open: false,
            ..Default::default()
        })));
        assert_eq!(
            vm.pairing.prompt.as_ref().map(|p| &p.attempt_id),
            Some(&b.attempt_id)
        );
        let a_result = Msg::PairingResult(protocol::ipc::PairingResult {
            outcome: protocol::ipc::PairingOutcome::Rejected as i32,
            peer_name: a.peer_name,
            ceremony_id: a.attempt_id,
            error_code: String::new(),
        });
        let a_ack = Msg::OpResult(protocol::ipc::OpResult {
            ok: true,
            error_code: String::new(),
        });
        if result_first {
            vm.apply(event(a_result));
            vm.apply(answer(a_request, a_ack));
        } else {
            vm.apply(answer(a_request, a_ack));
            vm.apply(event(a_result));
        }
        assert_eq!(
            vm.pairing.prompt.as_ref().map(|p| &p.attempt_id),
            Some(&b.attempt_id)
        );
        assert_eq!(
            vm.outcome.as_ref().unwrap().text,
            ui_text::text(vm.look.language, ui_text::Key::PairingRejected)
        );
        vm.apply(event(Msg::PairingResult(protocol::ipc::PairingResult {
            outcome: protocol::ipc::PairingOutcome::Paired as i32,
            peer_name: b.peer_name.clone(),
            ceremony_id: b.attempt_id.clone(),
            error_code: String::new(),
        })));
        vm.apply(answer(
            b_request,
            Msg::OpResult(protocol::ipc::OpResult {
                ok: true,
                error_code: String::new(),
            }),
        ));
        assert_eq!(vm.pairing.paired.as_deref(), Some("WORKSTATION"));
        assert!(vm.outcome.as_ref().unwrap().ok);
    }
}

#[test]
fn rejected_and_failed_results_remain_visible_in_either_order() {
    for lang in [ui_text::Lang::En, ui_text::Lang::Ru] {
        for result_first in [false, true] {
            for (outcome, key) in [
                (
                    protocol::ipc::PairingOutcome::Rejected,
                    ui_text::Key::PairingRejected,
                ),
                (
                    protocol::ipc::PairingOutcome::Failed,
                    ui_text::Key::PairingFailed,
                ),
            ] {
                let mut vm = view();
                vm.look.language = lang;
                let prompt = pairing_prompt();
                vm.apply(event(Msg::PairingPrompt(prompt.clone())));
                let id = vm.begin_request(Request::PairingAnswer, Instant::now());
                let terminal = Msg::PairingResult(protocol::ipc::PairingResult {
                    outcome: outcome as i32,
                    peer_name: prompt.peer_name,
                    ceremony_id: prompt.attempt_id,
                    error_code: String::new(),
                });
                let ack = Msg::OpResult(protocol::ipc::OpResult {
                    ok: false,
                    error_code: "PAIRING_FAILED".into(),
                });
                if result_first {
                    vm.apply(event(terminal));
                    vm.apply(answer(id, ack));
                } else {
                    vm.apply(answer(id, ack));
                    vm.apply(event(terminal));
                }
                assert_eq!(vm.outcome.as_ref().unwrap().text, ui_text::text(lang, key));
                assert!(!vm.outcome.as_ref().unwrap().ok);
            }
        }
    }
}

#[test]
fn stale_answer_error_is_visible_without_clearing_another_prompt() {
    let mut vm = view();
    let a = pairing_prompt();
    vm.apply(event(Msg::PairingPrompt(a)));
    let id = vm.begin_request(Request::PairingAnswer, Instant::now());
    let mut b = pairing_prompt();
    b.attempt_id = vec![0x24; 16];
    vm.apply(event(Msg::PairingPrompt(b.clone())));
    vm.apply(answer(
        id,
        Msg::OpResult(protocol::ipc::OpResult {
            ok: false,
            error_code: "UNKNOWN_ATTEMPT".into(),
        }),
    ));
    assert_eq!(
        vm.pairing.prompt.as_ref().map(|p| &p.attempt_id),
        Some(&b.attempt_id)
    );
    assert!(!vm.outcome.as_ref().unwrap().ok);
    assert_eq!(
        vm.outcome.as_ref().unwrap().text,
        ui_text::text(
            vm.look.language,
            ui_text::Key::ThisPairingIsNoLongerWaitingForAnAnswer
        )
    );
}

#[test]
fn legacy_result_is_visible_but_does_not_guess_which_prompt_it_ended() {
    let mut vm = view();
    let prompt = pairing_prompt();
    vm.apply(event(Msg::PairingPrompt(prompt.clone())));
    let id = vm.begin_request(Request::PairingAnswer, Instant::now());
    vm.apply(event(Msg::PairingResult(protocol::ipc::PairingResult {
        outcome: protocol::ipc::PairingOutcome::Paired as i32,
        peer_name: "same label is not an identity".into(),
        ..Default::default()
    })));
    assert!(vm.outcome.as_ref().unwrap().ok);
    assert_eq!(
        vm.pairing.prompt.as_ref().map(|p| &p.attempt_id),
        Some(&prompt.attempt_id)
    );
    vm.apply(answer(
        id,
        Msg::OpResult(protocol::ipc::OpResult {
            ok: true,
            error_code: String::new(),
        }),
    ));
    assert!(
        vm.pairing.prompt.is_none(),
        "the correlated answer can retire its prompt"
    );
}

#[test]
fn unknown_pairing_outcome_does_not_finish_the_live_ceremony() {
    let mut vm = view();
    let prompt = pairing_prompt();
    vm.apply(event(Msg::PairingPrompt(prompt.clone())));
    vm.apply(event(Msg::PairingResult(protocol::ipc::PairingResult {
        outcome: protocol::ipc::PairingOutcome::Unspecified as i32,
        ceremony_id: prompt.attempt_id.clone(),
        ..Default::default()
    })));
    assert_eq!(
        vm.pairing.prompt.as_ref().map(|p| &p.attempt_id),
        Some(&prompt.attempt_id)
    );
    assert!(vm.pairing.paired.is_none());
    assert!(vm.outcome.is_none());
}
