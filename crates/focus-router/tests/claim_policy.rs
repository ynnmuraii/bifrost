//! The effective `can_own` predicate: the configured `node.can_own` policy AND the
//! current source capability.
//!
//! `Hello.can_own` is `policy && capture && (!require_emergency_hotkey ||
//! emergency_hotkey)`; the local claim must use exactly the same predicate, computed
//! from the live capabilities rather than stored as a snapshot, or a capability that
//! is lost and regained would never restore it (a cumulative AND).

mod common;
use common::*;
use focus_router::*;

fn local(timing: Timing, capabilities: Capabilities) -> FocusRouter<SequentialIds> {
    FocusRouter::new(LOCAL, timing, SequentialIds::default(), capabilities)
}

fn no_capture() -> Capabilities {
    let mut capabilities = capabilities();
    capabilities.capture = false;
    capabilities
}

fn assert_refused(outputs: &[Output], router: &FocusRouter<SequentialIds>) {
    assert!(
        outputs.contains(&notice(Notice::ClaimRefused {
            code: Some(ErrorCode::CannotOwn)
        })),
        "claim must be refused as CANNOT_OWN: {outputs:?}"
    );
    assert!(
        !outputs.iter().any(|output| matches!(
            output,
            Output::Broadcast(Message::OwnerClaim { .. })
                | Output::ArmTimer {
                    timer: Timer::ClaimGrant,
                    ..
                }
        )),
        "a refused claim must not broadcast or arm a self-grant: {outputs:?}"
    );
    assert!(!router.is_owner());
    assert!(!router.effective_can_own());
}

#[test]
fn configured_policy_and_live_capability_are_one_claim_gate() {
    // The configured policy allows owning, but the adapter cannot capture.
    let mut router = local(Timing::default(), no_capture());
    assert!(!router.effective_can_own());
    let out = router.handle(1, claim());
    assert_refused(&out, &router);
    assert_eq!(
        router.ownership().state(),
        OwnershipState::Follower,
        "a refused claim leaves no Claiming state behind"
    );
    assert!(router.ownership().pending_claim().is_none());

    // The user disabled owning: a capable adapter is still refused.
    let mut router = local(Timing::default(), capabilities()).with_configured_can_own(false);
    let out = router.handle(1, claim());
    assert_refused(&out, &router);

    // Policy and capability both on: the ordinary claim path.
    let mut router = local(Timing::default(), capabilities());
    assert!(router.effective_can_own());
    let out = router.handle(1, claim());
    assert!(out.contains(&Output::Broadcast(Message::OwnerClaim {
        serial: 1,
        reason: ClaimReason::User,
    })));
}

#[test]
fn a_capability_that_returns_restores_the_claim_without_a_cumulative_and() {
    let mut router = local(Timing::default(), no_capture());
    let out = router.handle(1, claim());
    assert_refused(&out, &router);

    // The adapter reports capture again: the same configured policy must recover.
    router.set_capabilities(capabilities());
    assert!(router.effective_can_own());
    let out = router.handle(2, claim());
    assert!(out.contains(&Output::Broadcast(Message::OwnerClaim {
        serial: 1,
        reason: ClaimReason::User,
    })));
    assert_eq!(router.ownership().state(), OwnershipState::Claiming);
}

#[test]
fn the_emergency_hotkey_requirement_is_part_of_the_same_predicate() {
    let mut capabilities = capabilities();
    capabilities.emergency_hotkey = false;
    let mut router = local(Timing::default(), capabilities).with_require_emergency_hotkey(true);
    let out = router.handle(1, claim());
    assert_refused(&out, &router);

    // Without the requirement the same adapter may own.
    let mut router = local(Timing::default(), capabilities).with_require_emergency_hotkey(false);
    assert!(router.effective_can_own());
    assert!(router
        .handle(1, claim())
        .contains(&Output::Broadcast(Message::OwnerClaim {
            serial: 1,
            reason: ClaimReason::User,
        })));
}

#[test]
fn startup_claims_obey_the_same_gate() {
    for capabilities in [no_capture(), capabilities()] {
        let mut router = local(Timing::default(), capabilities)
            .with_configured_can_own(false)
            .with_claim_on_startup(true);
        let out = router.on_start(10);
        assert_refused(&out, &router);
        assert!(router.ownership().pending_claim().is_none());
    }
}

#[test]
fn a_refused_claim_does_not_depend_on_any_peer_answering() {
    // No peers, a live peer and an offline peer all end the same way: the gate runs
    // before the broadcast, so the refusal cannot be outsourced to the network.
    let mut none = local(Timing::default(), no_capture());

    let mut live = local(Timing::default(), no_capture());
    live.handle(0, hello(PEER, PEER, 1));

    let mut offline = local(Timing::default(), no_capture());
    offline.handle(0, hello(PEER, PEER, 1));
    offline.handle(1, Input::LinkDown { peer: PEER });

    for router in [&mut none, &mut live, &mut offline] {
        let out = router.handle(2, claim());
        assert_refused(&out, router);
    }
}

#[test]
fn every_claim_reason_passes_through_the_same_gate() {
    // CLI, GUI and hotkey map to `User`; startup to `Startup`; a physical takeover to
    // `Takeover`. None of them may bypass the predicate.
    for reason in [
        ClaimReason::User,
        ClaimReason::Startup,
        ClaimReason::Takeover,
    ] {
        let mut router = local(Timing::default(), no_capture());
        let out = router.handle(1, Input::Local(LocalInput::Claim { reason }));
        assert_refused(&out, &router);
    }
}

#[test]
fn a_node_that_may_not_own_still_receives_leases_and_returns_local() {
    let mut router = local(Timing::default(), no_capture())
        .with_configured_can_own(false)
        .with_persisted_ownership(1, Some((1, PEER)));
    router.handle(0, hello(PEER, PEER, 1));
    router.handle(10, net(prepare(L, 1)));
    router.handle(11, Input::Agent(AgentEvent::Ready { lease_id: L }));
    router.handle(12, net(Message::EnterCommit { lease_id: L }));
    assert_eq!(router.focus(), FocusState::Remote);

    let out = router.handle(20, Input::Local(LocalInput::Emergency));
    assert!(out.contains(&release(L)));
    assert_eq!(router.focus(), FocusState::Local);

    let mut router = local(Timing::default(), no_capture())
        .with_configured_can_own(false)
        .with_persisted_ownership(1, Some((1, PEER)));
    router.handle(0, hello(PEER, PEER, 1));
    router.handle(10, net(prepare(L, 1)));
    router.handle(11, Input::Agent(AgentEvent::Ready { lease_id: L }));
    router.handle(12, net(Message::EnterCommit { lease_id: L }));
    let out = router.handle(
        20,
        Input::Agent(AgentEvent::LocalInputDetected { lease_id: L }),
    );
    assert!(out.contains(&leave(L, LeaveReason::ReceiverLocalInput)));
    assert_eq!(router.focus(), FocusState::Releasing);
}

#[test]
fn a_claim_in_flight_when_capability_is_lost_is_not_self_granted() {
    let mut router = local(Timing::default(), capabilities());
    router.handle(1, claim());
    assert_eq!(router.ownership().state(), OwnershipState::Claiming);

    router.set_capabilities(no_capture());
    let out = router.handle(601, Input::TimerExpired(Timer::ClaimGrant));
    assert!(out.contains(&notice(Notice::ClaimRefused {
        code: Some(ErrorCode::CannotOwn)
    })));
    assert!(!out.iter().any(|output| matches!(
        output,
        Output::Broadcast(Message::OwnerState { granted: true, .. })
    )));
    assert!(!router.is_owner());
    assert!(router.ownership().pending_claim().is_none());
}

#[test]
fn a_refused_claim_does_not_block_claims_from_peers() {
    let mut router = local(Timing::default(), no_capture())
        .with_configured_can_own(false)
        .with_persisted_ownership(1, Some((1, PEER)));
    router.handle(0, hello(PEER, PEER, 1));
    let out = router.handle(
        2,
        net(Message::OwnerClaim {
            serial: 2,
            reason: ClaimReason::User,
        }),
    );
    assert!(!out.iter().any(|output| matches!(
        output,
        Output::Send {
            message: Message::ProtocolError {
                code: ErrorCode::CannotOwn,
                ..
            },
            ..
        }
    )));
    assert_eq!(router.max_seen_serial(), 2);
}

fn peer_hello(can_own: bool, capabilities: Capabilities) -> Input {
    Input::Hello {
        peer: PEER,
        hello: PeerHello {
            can_own,
            capabilities,
            owner_serial: 1,
            owner: Some(PEER),
        },
    }
}

fn peer_claim_refused(outputs: &[Output]) -> bool {
    outputs.iter().any(|output| {
        matches!(
            output,
            Output::Send {
                message: Message::ProtocolError {
                    code: ErrorCode::CannotOwn,
                    ..
                },
                ..
            }
        )
    })
}

fn router_with_peer(can_own: bool, capabilities: Capabilities) -> FocusRouter<SequentialIds> {
    let mut router =
        local(Timing::default(), capabilities).with_persisted_ownership(1, Some((1, PEER)));
    router.handle(0, peer_hello(can_own, capabilities));
    router
}

#[test]
fn live_capabilities_do_not_survive_link_loss_or_a_replacement_hello() {
    let mut router = router_with_peer(true, capabilities());
    router.set_peer_capabilities(PEER, no_capture());
    assert_eq!(router.live_capabilities(&PEER), Some(no_capture()));
    router.handle(1, Input::LinkDown { peer: PEER });
    assert_eq!(router.live_capabilities(&PEER), None);
    router.handle(2, peer_hello(false, capabilities()));
    assert_eq!(router.live_capabilities(&PEER), Some(capabilities()));
}

fn peer_claim(router: &mut FocusRouter<SequentialIds>, now: u64, serial: u64) -> Vec<Output> {
    router.handle(
        now,
        net(Message::OwnerClaim {
            serial,
            reason: ClaimReason::User,
        }),
    )
}

#[test]
fn a_peer_that_advertised_can_own_keeps_eligibility_across_capability_loss_and_recovery() {
    let mut router = router_with_peer(true, capabilities());
    assert!(!peer_claim_refused(&peer_claim(&mut router, 2, 2)));

    // The live adapter loses capture: `Hello.can_own` is a snapshot, so eligibility
    // has to drop with the capability, before any fresh Hello can arrive.
    let mut router = router_with_peer(true, capabilities());
    router.set_peer_capabilities(PEER, no_capture());
    assert!(peer_claim_refused(&peer_claim(&mut router, 2, 2)));

    // Capture returns and the advertisement still says `true`: eligible again without
    // a fresh Hello.
    router.set_peer_capabilities(PEER, capabilities());
    assert!(!peer_claim_refused(&peer_claim(&mut router, 3, 3)));
    assert_eq!(router.max_seen_serial(), 3);
}

#[test]
fn a_peer_that_advertised_false_is_not_unlocked_by_a_returning_capability() {
    // `Hello.can_own = false` while capture is lost is ambiguous: it can mean "may not
    // own" or "could not capture when the Hello was written". Guessing is not allowed,
    // so a returning capability must not unlock it.
    let mut router = router_with_peer(false, no_capture());
    router.set_peer_capabilities(PEER, capabilities());
    assert!(peer_claim_refused(&peer_claim(&mut router, 2, 2)));

    // A fresh Hello that is still `false` is authoritative: capability updates alone
    // never override it.
    router.handle(3, peer_hello(false, capabilities()));
    router.set_peer_capabilities(PEER, no_capture());
    router.set_peer_capabilities(PEER, capabilities());
    assert!(peer_claim_refused(&peer_claim(&mut router, 4, 2)));
    assert_eq!(router.max_seen_serial(), 1);

    // Only a fresh `Hello` with `can_own = true` restores eligibility.
    router.handle(5, peer_hello(true, capabilities()));
    assert!(!peer_claim_refused(&peer_claim(&mut router, 6, 2)));
}

#[test]
fn a_peer_false_advertisement_from_a_missing_emergency_policy_stays_conservative() {
    // The peer's advertised bit is its *effective* answer: `policy && capture &&
    // emergency`. A `false` bit with capture live therefore cannot be distinguished
    // from "its emergency policy is off"; only its own next Hello can say otherwise.
    let mut router = router_with_peer(false, capabilities());
    router.set_peer_capabilities(PEER, no_capture());
    router.set_peer_capabilities(PEER, capabilities());
    assert!(peer_claim_refused(&peer_claim(&mut router, 2, 2)));

    router.handle(3, peer_hello(true, capabilities()));
    assert!(!peer_claim_refused(&peer_claim(&mut router, 4, 2)));
}

#[test]
fn a_fresh_hello_false_revokes_a_previous_true() {
    let mut router = router_with_peer(true, capabilities());
    assert!(!peer_claim_refused(&peer_claim(&mut router, 2, 2)));

    // An authoritative downgrade must never be ignored, even with capture still live.
    router.handle(3, peer_hello(false, capabilities()));
    assert!(peer_claim_refused(&peer_claim(&mut router, 4, 3)));
    assert_eq!(router.max_seen_serial(), 2);
}
