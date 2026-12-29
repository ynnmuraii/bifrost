use protocol::{ipc, validate, wire, *};

/// The 0.4.0 identity: one major bump, names under `bifrost/…`. A drift here is a
/// silent interoperability break, so the literals are asserted, not derived.
#[test]
fn protocol_identity_is_bifrost_v1() {
    assert_eq!(PROTOCOL_MAJOR, 1);
    assert_eq!(PROTOCOL_MINOR, 0);
    assert_eq!(ALPN_INPUT, "bifrost/input/1");
    assert_eq!(ALPN_CLIPBOARD, "bifrost/clipboard/1");
    assert_eq!(Channel::Files.alpn(), Some("bifrost/files/1"));
    assert_eq!(ALPN_PAIR, "bifrost/pair/1");
    assert_eq!(ALPN_PAIR_REQUEST, "bifrost/pair-request/1");
}

#[test]
fn pairing_request_wire_and_ipc_round_trip_append_only_tags() {
    use prost::Message;

    let request = wire::PairRequest {
        requester_node_id: vec![1; 32],
        display_name: "WORKSTATION".into(),
        system_name: "Windows".into(),
        app_version: "0.3.1".into(),
    };
    let envelope = wire::PairingEnvelope {
        major: PROTOCOL_MAJOR,
        minor: PROTOCOL_MINOR,
        payload: Some(wire::pairing_envelope::Payload::Request(request)),
        ..Default::default()
    };
    // Existing hello/decision/error tags 10..12 remain untouched.
    assert!(envelope.encode_to_vec().contains(&0x6a));
    round_trip(Channel::Pairing, envelope);
    for status in [
        "pending", "accepted", "declined", "busy", "disabled", "timeout",
    ] {
        let ack = wire::PairingEnvelope {
            payload: Some(wire::pairing_envelope::Payload::RequestAck(
                wire::PairRequestAck {
                    status: status.into(),
                },
            )),
            ..Default::default()
        };
        assert_eq!(ack.encode_to_vec()[0], 0x72);
        round_trip(Channel::Pairing, ack);
    }
    let messages = [
        ipc::gui_frame::Msg::RequestPairing(ipc::RequestPairing {
            address: "192.168.1.2:47901".into(),
            node_id: "01".repeat(32),
            display_name: "LAPTOP".into(),
            supports_requests: true,
        }),
        ipc::gui_frame::Msg::AnswerPairingRequest(ipc::AnswerPairingRequest {
            requester_node_id: vec![1; 32],
            accept: true,
        }),
        ipc::gui_frame::Msg::CancelPairingRequest(ipc::CancelPairingRequest {}),
        ipc::gui_frame::Msg::SetPairingRequests(ipc::SetPairingRequests { enabled: false }),
        ipc::gui_frame::Msg::IncomingPairingRequest(ipc::IncomingPairingRequest {
            requester_node_id: vec![1; 32],
            display_name: "WORKSTATION".into(),
            system_name: "Windows".into(),
            fingerprint: "01".repeat(32),
            seconds_remaining: 60,
        }),
        ipc::gui_frame::Msg::OutgoingPairingRequest(ipc::OutgoingPairingRequest {
            node_id: "01".repeat(32),
            display_name: "LAPTOP".into(),
            state: "waiting".into(),
        }),
        ipc::gui_frame::Msg::MutePairingRequester(ipc::MutePairingRequester {
            node_id: "01".repeat(32),
        }),
    ];
    for (index, msg) in messages.into_iter().enumerate() {
        let frame = ipc::GuiFrame {
            msg: Some(msg),
            ..Default::default()
        };
        let tag = ((52 + index) << 3) | 2;
        assert_eq!(
            &frame.encode_to_vec()[..2],
            &[(tag as u8) | 0x80, (tag >> 7) as u8]
        );
        round_trip(Channel::Ipc, frame);
    }
    let status = ipc::Status {
        accept_pairing_requests: true,
        ..Default::default()
    };
    assert_eq!(status.encode_to_vec(), [0xe8, 0x02, 1]);
    round_trip(Channel::Ipc, status);
    let peer = ipc::DiscoveredPeer {
        supports_pairing_requests: true,
        ..Default::default()
    };
    assert_eq!(peer.encode_to_vec(), [0x38, 1]);
    round_trip(Channel::Ipc, peer);
}

#[test]
fn game_guard_ipc_round_trip_and_append_only_tags() {
    use prost::Message;
    let signals = ipc::GameGuardSignals {
        available: true,
        fullscreen: true,
        cursor_confined: true,
        presentation: true,
        app: "game.exe".into(),
    };
    let frame = ipc::AgentFrame {
        msg: Some(ipc::agent_frame::Msg::GameGuardSignals(signals.clone())),
        ..Default::default()
    };
    assert_eq!(&frame.encode_to_vec()[..2], &[0xd2, 0x03]);
    round_trip(Channel::Ipc, frame);
    round_trip(Channel::Ipc, signals.clone());
    let set = ipc::SetGameGuard {
        mode: "auto".into(),
        block_apps: vec!["game.exe".into()],
        allow_apps: vec!["player.exe".into()],
    };
    let frame = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::SetGameGuard(set)),
        ..Default::default()
    };
    assert_eq!(&frame.encode_to_vec()[..2], &[0x8a, 0x03]);
    round_trip(Channel::Ipc, frame);
    round_trip(
        Channel::Ipc,
        ipc::Status {
            game_guard_signals: Some(signals),
            game_guard_reason: "fullscreen".into(),
            game_guard_mode: "auto".into(),
            game_guard_last_app: "game.exe".into(),
            game_guard_block_apps: vec!["game.exe".into()],
            game_guard_allow_apps: vec![],
            ..Default::default()
        },
    );
    assert_eq!(ipc::HotkeyAction::GameGuardToggle as i32, 5);
    assert_eq!(ipc::HotkeyAction::FindCursor as i32, 6);
    assert_eq!(ipc::HotkeyAction::ArmEdge as i32, 7);
    assert_eq!(ipc::HotkeyAction::QuickClipboard as i32, 8);
    let extension = ipc::AgentAttach {
        extra_hotkeys: vec![ipc::HotkeyBinding {
            action: ipc::HotkeyAction::FindCursor as i32,
            chord: "Ctrl+Shift+F".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(extension.encode_to_vec()[0], 0x7a);
    round_trip(Channel::Ipc, extension);
}

#[test]
fn discovery_ipc_fields_use_append_only_numbers() {
    use prost::Message;

    let peer = ipc::DiscoveredPeer {
        node_id: "n".into(),
        display_name: "d".into(),
        address: "a".into(),
        system_name: "s".into(),
        pairing_open: true,
        protocol_version: 1,
        supports_pairing_requests: false,
    };
    assert_eq!(
        peer.encode_to_vec(),
        [10, 1, b'n', 18, 1, b'd', 26, 1, b'a', 34, 1, b's', 40, 1, 48, 1]
    );
    let status = ipc::Status {
        discovered_peers: vec![ipc::DiscoveredPeer::default()],
        discovery_enabled: true,
        ..Default::default()
    };
    // Status fields 29 (message) and 30 (bool); fields 26..28 already exist.
    assert_eq!(status.encode_to_vec(), [0xea, 0x01, 0, 0xf0, 0x01, 1]);
    let frame = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::SetDiscovery(ipc::SetDiscovery {
            enabled: true,
        })),
        ..Default::default()
    };
    // GuiFrame field 35, containing SetDiscovery.enabled at field 1.
    assert_eq!(frame.encode_to_vec(), [0x9a, 0x02, 2, 8, 1]);
    round_trip(Channel::Ipc, peer);
    round_trip(Channel::Ipc, status);
    round_trip(Channel::Ipc, frame);
}

#[test]
fn capability_refresh_is_append_only_and_preserves_optional_enum_numbers() {
    use prost::Message;
    let envelope = wire::Envelope {
        payload: Some(wire::envelope::Payload::CapabilitiesChanged(
            wire::CapabilitiesChanged {
                capabilities: vec![wire::Capability::TextClipboard as i32, 12345],
            },
        )),
        ..Default::default()
    };
    // Envelope field 41, wire type 2: the append-only payload number is contractual.
    assert_eq!(&envelope.encode_to_vec()[..2], &[0xca, 0x02]);
    round_trip(Channel::InputControl, envelope);
}

#[test]
fn framing_prefix_boundaries_on_every_channel() {
    for (channel, max) in [
        (Channel::InputControl, 65536),
        (Channel::Clipboard, 32768),
        (Channel::Files, 65536),
        (Channel::Pairing, 8192),
        (Channel::Ipc, 65536),
    ] {
        assert_eq!(channel.max_frame_len(), max);
        let decoder = FrameDecoder::new(channel);
        for len in [0, 1, max - 1, max, max + 1, u32::MAX as usize] {
            let prefix = (len as u32).to_be_bytes();
            let expected = if len == 0 {
                Err(FrameError::Empty)
            } else if len > max {
                Err(FrameError::TooLarge { len, max })
            } else {
                Ok(None)
            };
            assert_eq!(decoder.decode(&prefix), expected, "{channel:?}, {len}");
        }
    }
}

#[test]
fn file_controls_do_not_grant_authority_to_an_old_peer_or_an_old_window() {
    use prost::Message;
    assert_eq!(wire::Capability::FileTransfer as i32, 30);
    let old = ipc::Status::decode([0x28, 1].as_slice()).unwrap();
    assert!(old.clipboard_enabled && !old.files_enabled && old.file_transfer.is_none());
    let offer = wire::FileControl {
        offer_id: vec![6; 16],
        body: Some(wire::file_control::Body::Offer(wire::FileOffer {
            name: "notes.txt".into(),
            size: 32,
            sha256: vec![2; 32],
        })),
    };
    let envelope = wire::Envelope {
        payload: Some(wire::envelope::Payload::FileControl(offer)),
        ..Default::default()
    };
    assert_eq!(&envelope.encode_to_vec()[..2], &[0xfa, 3]);
    round_trip(Channel::InputControl, envelope);
    for msg in [
        ipc::gui_frame::Msg::SetFiles(ipc::SetFiles { enabled: true }),
        ipc::gui_frame::Msg::SendFile(ipc::SendFile {
            peer_node_id: vec![3; 32],
            path: "/in/test.txt".into(),
        }),
        ipc::gui_frame::Msg::FileDecision(ipc::FileDecision {
            handle: vec![5; 16],
            choice: ipc::FileChoice::Accept as i32,
        }),
    ] {
        round_trip(
            Channel::Ipc,
            ipc::GuiFrame {
                msg: Some(msg),
                ..Default::default()
            },
        );
    }
}

#[test]
fn file_clipboard_keeps_a_failed_read_distinct_from_a_completed_native_copy() {
    use prost::Message;
    assert!(
        !ipc::Status::decode([0x28, 1].as_slice())
            .unwrap()
            .file_clipboard
    );
    for path in [
        None,
        Some(String::new()),
        Some("/tmp/selected.txt".to_owned()),
    ] {
        round_trip(
            Channel::Ipc,
            ipc::AgentFrame {
                msg: Some(ipc::agent_frame::Msg::FileClipboardResult(
                    ipc::FileClipboardResult { id: 4, path },
                )),
                ..Default::default()
            },
        );
    }
    round_trip(
        Channel::Ipc,
        ipc::GuiFrame {
            msg: Some(ipc::gui_frame::Msg::FileClipboardRequest(
                ipc::FileClipboardRequest {
                    saved_handle: vec![8; 16],
                },
            )),
            ..Default::default()
        },
    );
}

#[test]
fn file_frames_carry_data_only_on_the_bounded_data_channel() {
    use wire::file_frame::Body;
    for body in [
        Body::Bind(wire::FileBind {
            parent_id: vec![1; 16],
            offer_id: vec![2; 16],
            proof: vec![3; 32],
        }),
        Body::Ready(true),
        Body::Data(vec![7; FILE_CHUNK]),
        Body::End(true),
        Body::Saved(true),
    ] {
        round_trip(
            Channel::Files,
            wire::FileFrame {
                seq: 1,
                body: Some(body),
            },
        );
    }
}

#[test]
fn fragmented_and_concatenated_frames_borrow_the_original_buffer() {
    let mut bytes = encode(Channel::InputControl, b"first").unwrap();
    encode_to(Channel::InputControl, b"second", &mut bytes).unwrap();
    let decoder = FrameDecoder::new(Channel::InputControl);
    for end in 0..9 {
        assert_eq!(decoder.decode(&bytes[..end]), Ok(None));
    }
    let first = decoder.decode(&bytes).unwrap().unwrap();
    assert_eq!(first.body(), b"first");
    assert_eq!(first.body().as_ptr(), bytes[4..].as_ptr());
    assert_eq!(first.len(), 5);
    assert!(!first.is_empty());
    assert_eq!(first.consumed_len(), 9);
    let second = decoder
        .decode(&bytes[first.consumed_len()..])
        .unwrap()
        .unwrap();
    assert_eq!(second.body(), b"second");
    assert_eq!(second.consumed_len(), 10);
}

#[test]
fn encoding_boundaries_and_errors_preserve_the_destination() {
    for channel in Channel::ALL {
        for len in [1, channel.max_frame_len()] {
            let body = vec![0x5a; len];
            let framed = encode(channel, &body).unwrap();
            assert_eq!(&framed[..4], &(len as u32).to_be_bytes());
            assert_eq!(
                FrameDecoder::new(channel)
                    .decode(&framed)
                    .unwrap()
                    .unwrap()
                    .body(),
                body
            );
        }
        for (body, error) in [
            (vec![], FrameError::Empty),
            (
                vec![0; channel.max_frame_len() + 1],
                FrameError::TooLarge {
                    len: channel.max_frame_len() + 1,
                    max: channel.max_frame_len(),
                },
            ),
        ] {
            let mut destination = vec![1, 2, 3];
            let capacity = destination.capacity();
            assert_eq!(encode_to(channel, &body, &mut destination), Err(error));
            assert_eq!(destination, [1, 2, 3]);
            assert_eq!(destination.capacity(), capacity);
        }
    }
}

fn round_trip<M: prost::Message + Default + PartialEq + std::fmt::Debug>(
    channel: Channel,
    message: M,
) {
    let bytes = encode_message(channel, &message).unwrap();
    for end in 0..bytes.len() {
        assert_eq!(decode_message::<M>(channel, &bytes[..end]), Ok(None));
    }
    assert_eq!(decode_message::<M>(channel, &bytes), Ok(Some(message)));
}

#[test]
fn generated_wire_and_ipc_messages_round_trip() {
    round_trip(Channel::InputControl, hello());
    round_trip(
        Channel::Pairing,
        wire::PairingEnvelope {
            seq: 1,
            ..Default::default()
        },
    );
    round_trip(
        Channel::Ipc,
        ipc::AgentFrame {
            seq: 1,
            ..Default::default()
        },
    );
    round_trip(
        Channel::Ipc,
        ipc::GuiFrame {
            seq: 1,
            ..Default::default()
        },
    );
    // The field the window needs to name this computer on a follower in a 3+ node mesh;
    // appended as number 28, so a core from before it still decodes every older field.
    round_trip(
        Channel::Ipc,
        ipc::Status {
            local_node_id: "aa11aa11".repeat(8),
            owner_node_id: "bb22bb22".repeat(8),
            is_owner: false,
            ..Default::default()
        },
    );
    assert_eq!(
        encode_message(Channel::InputControl, &wire::Envelope::default()),
        Err(FrameError::Empty)
    );
    let oversized = wire::Envelope {
        connection_id: vec![1; 65537],
        ..Default::default()
    };
    assert!(matches!(
        encode_message(Channel::InputControl, &oversized),
        Err(FrameError::TooLarge { max: 65536, .. })
    ));
}

#[test]
fn malformed_protobuf_is_distinct_from_incomplete_or_invalid_framing() {
    let bytes = [0, 0, 0, 1, 0x80];
    assert_eq!(
        decode_message::<wire::Envelope>(Channel::InputControl, &bytes[..4]),
        Ok(None)
    );
    assert_eq!(
        decode_message::<wire::Envelope>(Channel::InputControl, &bytes),
        Err(DecodeError::Malformed)
    );
    assert_eq!(
        decode_message::<wire::Envelope>(Channel::InputControl, &[0; 4]),
        Err(DecodeError::Frame(FrameError::Empty))
    );
}

#[test]
fn sequence_rejections_preserve_progress_and_channels_are_independent() {
    let mut seq = SeqValidator::new();
    for got in [0, 2, u64::MAX] {
        assert_eq!(seq.accept(got), Err(SeqError::NotStarted { got }));
        assert_eq!(seq.expected(), 1);
    }
    for accepted in 1..=128 {
        assert_eq!(seq.accept(accepted), Ok(()));
        let expected = accepted + 1;
        assert_eq!(
            seq.accept(accepted),
            Err(SeqError::Replay {
                expected,
                got: accepted
            })
        );
        assert_eq!(
            seq.accept(expected + 1),
            Err(SeqError::Gap {
                expected,
                got: expected + 1
            })
        );
        assert_eq!(seq.expected(), expected);
        assert!(!seq.is_exhausted());
    }
    let mut other_direction = SeqValidator::new();
    assert_eq!(other_direction.accept(1), Ok(()));
    assert_eq!(seq.expected(), 129);
}

fn hello() -> wire::Envelope {
    HelloHandshake::dialer(0, 3, [7; 16])
        .local_hello(wire::Hello {
            node_id: vec![1; 32],
            ..Default::default()
        })
        .unwrap()
}

#[test]
fn dialer_first_hello_negotiates_only_after_both_directions() {
    for (dialer_minor, acceptor_minor) in [(3, 1), (1, 3), (3, 3)] {
        let mut dialer = HelloHandshake::dialer(0, dialer_minor, [7; 16]);
        let mut acceptor = HelloHandshake::acceptor(0, acceptor_minor);
        assert_eq!(
            acceptor.local_hello(Default::default()),
            Err(HandshakeError::NotYourTurn)
        );
        let request = dialer.local_hello(Default::default()).unwrap();
        assert_eq!(request.seq, 1);
        assert!(!dialer.is_established());
        acceptor.on_remote_hello(&request, &[], &[]).unwrap();
        assert!(!acceptor.is_established());
        let reply = acceptor.local_hello(Default::default()).unwrap();
        assert_eq!(reply.seq, 1);
        assert_eq!(reply.connection_id, request.connection_id);
        assert!(acceptor.is_established());
        dialer.on_remote_hello(&reply, &[], &[]).unwrap();
        assert_eq!(
            dialer.negotiated(),
            Some(Negotiated {
                connection_id: [7; 16],
                major: 0,
                minor: dialer_minor.min(acceptor_minor)
            })
        );
        assert_eq!(dialer.negotiated(), acceptor.negotiated());
        assert_eq!(
            dialer.local_hello(Default::default()),
            Err(HandshakeError::AlreadySent)
        );
        assert_eq!(
            acceptor.on_remote_hello(&request, &[], &[]),
            Err(HandshakeError::NotHello)
        );
    }
}

#[test]
fn hello_rejects_wrong_sequence_ids_version_and_payload() {
    let base = hello();
    let mut cases = vec![];
    for seq in [0, 2, u64::MAX] {
        cases.push((
            wire::Envelope {
                seq,
                ..base.clone()
            },
            HandshakeError::BadSeq { got: seq },
        ));
    }
    for len in [0, 15, 17] {
        cases.push((
            wire::Envelope {
                connection_id: vec![7; len],
                ..base.clone()
            },
            HandshakeError::BadConnectionId,
        ));
    }
    cases.push((
        wire::Envelope {
            major: 1,
            ..base.clone()
        },
        HandshakeError::MajorMismatch {
            local: 0,
            remote: 1,
        },
    ));
    cases.push((
        wire::Envelope {
            payload: None,
            ..base.clone()
        },
        HandshakeError::NotHello,
    ));
    cases.push((
        wire::Envelope {
            payload: Some(wire::envelope::Payload::EnterCommit(Default::default())),
            ..base.clone()
        },
        HandshakeError::NotHello,
    ));
    for (message, expected) in cases {
        let mut acceptor = HelloHandshake::acceptor(0, 3);
        assert_eq!(acceptor.on_remote_hello(&message, &[], &[]), Err(expected));
        assert!(!acceptor.is_established());
    }
    assert_eq!(
        HelloHandshake::dialer(0, 3, [8; 16]).on_remote_hello(&base, &[], &[]),
        Err(HandshakeError::ConnectionIdMismatch)
    );
}

#[test]
fn rejected_remote_hello_does_not_unlock_acceptor_send() {
    for message in [
        wire::Envelope {
            major: 1,
            ..hello()
        },
        wire::Envelope {
            payload: None,
            ..hello()
        },
    ] {
        let mut acceptor = HelloHandshake::acceptor(0, 3);
        assert!(acceptor.on_remote_hello(&message, &[], &[]).is_err());
        assert_eq!(
            acceptor.local_hello(Default::default()),
            Err(HandshakeError::NotYourTurn)
        );
    }
}

#[test]
fn envelope_checks_payload_and_identifier_lengths_without_lease_policy() {
    assert_eq!(
        validate::envelope(&wire::Envelope {
            payload: None,
            ..hello()
        }),
        Err(Violation::EmptyPayload)
    );
    for len in [0, 15, 16, 17] {
        let value = wire::Envelope {
            connection_id: vec![0; len],
            ..hello()
        };
        assert_eq!(
            validate::envelope(&value),
            if len == 16 {
                Ok(())
            } else {
                Err(Violation::ConnectionIdLen { len })
            }
        );
        let value = wire::Envelope {
            lease_id: vec![0; len],
            ..hello()
        };
        assert_eq!(
            validate::envelope(&value),
            if len == 0 || len == 16 {
                Ok(())
            } else {
                Err(Violation::LeaseIdLen { len })
            }
        );
    }
}

#[test]
fn hello_capability_lists_are_bounded_before_membership_scans() {
    use protocol::limits::{MAX_HELLO_CAPABILITIES, MAX_REQUIRED_CAPABILITIES};
    use protocol::validate::Violation;

    let mut hello = wire::Hello {
        node_id: vec![1; 32],
        capabilities: vec![999; MAX_HELLO_CAPABILITIES],
        ..Default::default()
    };
    assert_eq!(validate::hello(&hello), Ok(()));
    assert_eq!(validate::capabilities(&hello.capabilities), Ok(()));
    hello.capabilities.push(999);
    assert_eq!(
        validate::hello(&hello),
        Err(Violation::TooManyCapabilities {
            got: MAX_HELLO_CAPABILITIES + 1
        })
    );
    let violation = validate::capabilities(&hello.capabilities).unwrap_err();
    assert_eq!(
        violation,
        Violation::TooManyCapabilities {
            got: MAX_HELLO_CAPABILITIES + 1
        }
    );
    assert_eq!(violation.error_code(), wire::ErrorCode::InvalidFrame);
    hello.capabilities.clear();
    hello.required_capabilities = vec![999; MAX_REQUIRED_CAPABILITIES];
    assert_eq!(
        validate::hello(&hello),
        Err(Violation::UnsupportedRequiredCapability { capability: 999 })
    );
    hello.required_capabilities.push(999);
    assert_eq!(
        validate::hello(&hello),
        Err(Violation::TooManyRequiredCapabilities {
            got: MAX_REQUIRED_CAPABILITIES + 1
        })
    );
    assert_eq!(
        Violation::TooManyCapabilities { got: 65 }.error_code(),
        wire::ErrorCode::InvalidFrame
    );
    assert_eq!(
        Violation::TooManyRequiredCapabilities { got: 33 }.error_code(),
        wire::ErrorCode::InvalidFrame
    );
}

#[test]
fn hello_requirements_are_enforced_on_both_handshake_sides() {
    use protocol::hello::{HandshakeError, HelloHandshake};
    use protocol::validate::Violation;

    let supported = wire::Capability::TextClipboard as i32;
    let unsupported = wire::Capability::Capture as i32;
    for (offered, required, expected) in [
        (vec![999], vec![], None),
        (vec![supported], vec![supported], None),
        (
            vec![999],
            vec![999],
            Some(Violation::UnsupportedRequiredCapability { capability: 999 }),
        ),
        (
            vec![unsupported],
            vec![unsupported],
            Some(Violation::UnsupportedRequiredCapability {
                capability: unsupported,
            }),
        ),
        (
            vec![],
            vec![supported],
            Some(Violation::InvalidRequiredCapability {
                capability: supported,
            }),
        ),
        (
            vec![0],
            vec![0],
            Some(Violation::InvalidRequiredCapability { capability: 0 }),
        ),
        (
            vec![supported],
            vec![supported, supported],
            Some(Violation::InvalidRequiredCapability {
                capability: supported,
            }),
        ),
    ] {
        let hello = wire::Hello {
            node_id: vec![1; 32],
            capabilities: offered,
            required_capabilities: required,
            ..Default::default()
        };
        let envelope = wire::Envelope {
            major: 1,
            minor: 0,
            connection_id: vec![2; 16],
            seq: 1,
            payload: Some(wire::envelope::Payload::Hello(hello.clone())),
            ..Default::default()
        };
        for mut handshake in [
            HelloHandshake::acceptor(1, 0),
            HelloHandshake::dialer(1, 0, [2; 16]),
        ] {
            let result = handshake.on_remote_hello(&envelope, &[supported], &[]);
            if let Some(violation) = expected {
                let error = HandshakeError::RequiredCapability(violation);
                assert_eq!(result, Err(error));
                assert_eq!(error.peer_error_code(), Some(violation.error_code()));
                assert!(!handshake.is_established());
                if handshake.side() == protocol::hello::HandshakeSide::Acceptor {
                    assert_eq!(handshake.connection_id(), None);
                }
            } else {
                assert!(result.is_ok());
                assert!(validate::hello(&hello).is_ok());
            }
        }
    }
    assert_eq!(
        Violation::UnsupportedRequiredCapability { capability: 999 }.error_code(),
        wire::ErrorCode::UnsupportedVersion
    );
    assert_eq!(
        Violation::InvalidRequiredCapability { capability: 0 }.error_code(),
        wire::ErrorCode::InvalidFrame
    );
}

#[test]
fn local_requirements_are_enforced_against_old_shaped_hello_on_both_sides() {
    let required = wire::Capability::ClipboardSession as i32;
    for offered in [
        vec![],
        vec![wire::Capability::TextClipboard as i32],
        vec![required],
    ] {
        let remote = wire::Hello {
            node_id: vec![1; 32],
            capabilities: offered.clone(),
            // 0.4.0 peers do not send required_capabilities.
            ..Default::default()
        };
        let envelope = wire::Envelope {
            major: 0,
            minor: 4,
            connection_id: vec![2; 16],
            seq: 1,
            payload: Some(wire::envelope::Payload::Hello(remote)),
            ..Default::default()
        };
        for mut handshake in [
            HelloHandshake::acceptor(0, 4),
            HelloHandshake::dialer(0, 4, [2; 16]),
        ] {
            let result = handshake.on_remote_hello(&envelope, &[required], &[required]);
            if offered.contains(&required) {
                assert!(result.is_ok());
                handshake
                    .local_hello(wire::Hello {
                        capabilities: vec![required],
                        required_capabilities: vec![required],
                        ..Default::default()
                    })
                    .unwrap();
                assert!(handshake.is_established());
            } else {
                let error =
                    HandshakeError::RequiredCapability(Violation::UnsupportedRequiredCapability {
                        capability: required,
                    });
                assert_eq!(result, Err(error));
                assert_eq!(
                    error.peer_error_code(),
                    Some(wire::ErrorCode::UnsupportedVersion)
                );
                assert!(!handshake.is_established());
                if handshake.side() == protocol::hello::HandshakeSide::Acceptor {
                    assert_eq!(handshake.connection_id(), None);
                    assert_eq!(
                        handshake.local_hello(Default::default()),
                        Err(HandshakeError::NotYourTurn)
                    );
                }
            }
        }
    }
}

#[test]
fn hello_limits_count_utf8_bytes_and_display_entries() {
    let base = wire::Hello {
        node_id: vec![0; 32],
        ..Default::default()
    };
    for len in [0, 31, 32, 33] {
        assert_eq!(
            validate::hello(&wire::Hello {
                node_id: vec![0; len],
                ..base.clone()
            }),
            if len == 32 {
                Ok(())
            } else {
                Err(Violation::NodeIdLen { len })
            }
        );
    }
    for (name, expected) in [
        ("é".repeat(64), Ok(())),
        (
            format!("{}a", "é".repeat(64)),
            Err(Violation::DisplayNameTooLong { len: 129 }),
        ),
    ] {
        assert_eq!(
            validate::hello(&wire::Hello {
                display_name: name,
                ..base.clone()
            }),
            expected
        );
    }
    for got in [0, 16, 17] {
        assert_eq!(
            validate::hello(&wire::Hello {
                displays: vec![Default::default(); got],
                ..base.clone()
            }),
            if got <= 16 {
                Ok(())
            } else {
                Err(Violation::TooManyDisplays { got })
            }
        );
    }
}

#[test]
fn input_and_clipboard_limits_cover_both_sides_of_each_boundary() {
    for got in [0, 1, 128, 129] {
        assert_eq!(
            validate::input_batch(&wire::InputBatch {
                events: vec![Default::default(); got]
            }),
            if (1..=128).contains(&got) {
                Ok(())
            } else {
                Err(Violation::InputBatchSize { got })
            }
        );
    }
    for got in [0, 1048576, 1048577] {
        assert_eq!(
            validate::clipboard_offer(&wire::ClipboardOffer {
                mime: "text/plain;charset=utf-8".into(),
                size_bytes: got,
                ..Default::default()
            }),
            if got <= 1048576 {
                Ok(())
            } else {
                Err(Violation::ClipboardPayloadTooLarge { got })
            }
        );
    }
    for count in [0, 1, 64, 65, 2048, 2049] {
        let data = wire::ClipboardData {
            chunk_count: count,
            ..Default::default()
        };
        assert_eq!(
            validate::clipboard_data(&data),
            if (1..=2048).contains(&count) {
                Ok(())
            } else {
                Err(Violation::ClipboardChunkCount { got: count })
            }
        );
    }
    for index in [0, 63, 64, 65] {
        let data = wire::ClipboardData {
            chunk_count: 64,
            chunk_index: index,
            ..Default::default()
        };
        assert_eq!(
            validate::clipboard_data(&data),
            if index < 64 {
                Ok(())
            } else {
                Err(Violation::ClipboardChunkIndex { index, count: 64 })
            }
        );
    }
    for got in [0, 16384, 16385] {
        let data = wire::ClipboardData {
            chunk_count: 1,
            data: vec![0; got],
            ..Default::default()
        };
        assert_eq!(
            validate::clipboard_data(&data),
            if got <= 16384 {
                Ok(())
            } else {
                Err(Violation::ClipboardChunkTooLarge { got })
            }
        );
    }
}

#[test]
fn typed_errors_map_to_documented_wire_codes() {
    for error in [
        FrameError::Empty,
        FrameError::TooLarge { len: 2, max: 1 },
        FrameError::EncodeFailed,
    ] {
        assert_eq!(error.error_code(), wire::ErrorCode::InvalidFrame);
        assert_eq!(
            DecodeError::from(error).error_code(),
            wire::ErrorCode::InvalidFrame
        );
    }
    assert_eq!(
        DecodeError::Malformed.error_code(),
        wire::ErrorCode::InvalidFrame
    );
    for error in [
        SeqError::NotStarted { got: 0 },
        SeqError::Replay {
            expected: 2,
            got: 1,
        },
        SeqError::Gap {
            expected: 2,
            got: 3,
        },
        SeqError::Exhausted,
    ] {
        assert_eq!(error.error_code(), wire::ErrorCode::InvalidSequence);
    }
    for error in [
        Violation::EmptyPayload,
        Violation::ConnectionIdLen { len: 0 },
        Violation::LeaseIdLen { len: 1 },
        Violation::NodeIdLen { len: 1 },
        Violation::DisplayNameTooLong { len: 129 },
        Violation::TooManyDisplays { got: 17 },
        Violation::InputBatchSize { got: 0 },
        Violation::ClipboardChunkCount { got: 0 },
        Violation::ClipboardChunkIndex { index: 1, count: 1 },
    ] {
        assert_eq!(error.error_code(), wire::ErrorCode::InvalidFrame);
    }
    for error in [
        Violation::ClipboardPayloadTooLarge { got: 1048577 },
        Violation::ClipboardChunkTooLarge { got: 16385 },
    ] {
        assert_eq!(error.error_code(), wire::ErrorCode::ClipboardTooLarge);
    }
    for (error, code) in [
        (HandshakeError::AlreadySent, None),
        (HandshakeError::NotYourTurn, None),
        (
            HandshakeError::BadSeq { got: 0 },
            Some(wire::ErrorCode::InvalidSequence),
        ),
        (
            HandshakeError::BadConnectionId,
            Some(wire::ErrorCode::InvalidFrame),
        ),
        (
            HandshakeError::ConnectionIdMismatch,
            Some(wire::ErrorCode::InvalidFrame),
        ),
        (
            HandshakeError::NotHello,
            Some(wire::ErrorCode::InvalidFrame),
        ),
        (
            HandshakeError::MajorMismatch {
                local: 0,
                remote: 1,
            },
            Some(wire::ErrorCode::UnsupportedVersion),
        ),
    ] {
        assert_eq!(error.peer_error_code(), code);
    }
}

#[test]
fn application_versions_are_strict_bounded_semver() {
    for version in ["0.1.6", "1.2.3-rc.1", "1.2.3+build.42"] {
        assert_eq!(protocol::sanitize_app_version(version), version);
    }
    for version in [
        "",
        "unknown",
        "v1.2.3",
        "1.2",
        "01.2.3",
        "1.2.3\n",
        " 1.2.3",
        "1.2.3-01",
        "https://example.org/1.2.3",
    ] {
        assert_eq!(protocol::sanitize_app_version(version), "", "{version:?}");
    }
    let boundary = format!("1.2.3+{}", "a".repeat(26));
    assert_eq!(boundary.len(), 32);
    assert_eq!(protocol::sanitize_app_version(&boundary), boundary);
    assert!(protocol::sanitize_app_version(&(boundary + "a")).is_empty());
    assert_eq!(
        protocol::app_version(),
        option_env!("BIFROST_SMOKE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn application_version_comparison_is_semantic_not_lexical() {
    use semver::Version;
    let ordered = [
        "1.2.3-alpha",
        "1.2.3-alpha.2",
        "1.2.3-alpha.10",
        "1.2.3-rc.1",
        "1.2.3",
        "1.2.10",
        "1.10.0",
        "2.0.0",
    ];
    for pair in ordered.windows(2) {
        assert!(Version::parse(pair[0]).unwrap() < Version::parse(pair[1]).unwrap());
    }
    assert_eq!(
        Version::parse("1.2.3+one")
            .unwrap()
            .cmp_precedence(&Version::parse("1.2.3+two").unwrap()),
        std::cmp::Ordering::Equal
    );
}

#[test]
fn a_screen_mark_is_optional_and_a_negative_receipt_survives_framing() {
    use prost::Message;
    let message = wire::Envelope {
        payload: Some(wire::envelope::Payload::ScreenCue(wire::ScreenCue {
            id: 1,
            body: Some(wire::screen_cue::Body::Submitted(false)),
        })),
        ..Default::default()
    };
    assert_eq!(&message.encode_to_vec()[..2], &[0xea, 3]);
    assert_eq!(wire::Capability::ScreenCue as i32, 28);
    round_trip(Channel::InputControl, message);
    for msg in [
        ipc::agent_frame::Msg::DisplayMark(ipc::DisplayMark {
            id: 3,
            display_id: "panel".into(),
            edge: ipc::PortalEdge::Right as i32,
            fraction: 0.2,
            locate: false,
        }),
        ipc::agent_frame::Msg::MarkResult(ipc::MarkResult {
            id: 3,
            submitted: false,
        }),
    ] {
        round_trip(
            Channel::Ipc,
            ipc::AgentFrame {
                msg: Some(msg),
                ..Default::default()
            },
        );
    }
    for msg in [
        ipc::gui_frame::Msg::ShowGuides(ipc::ShowGuides {
            link_id: "desk".into(),
            from_fraction: 0.1,
            to_fraction: 0.4,
            ..Default::default()
        }),
        ipc::gui_frame::Msg::FindCursor(ipc::FindCursor {}),
        ipc::gui_frame::Msg::GuideResult(ipc::GuideResult {
            local_submitted: false,
            peer_submitted: true,
        }),
    ] {
        round_trip(
            Channel::Ipc,
            ipc::GuiFrame {
                msg: Some(msg),
                ..Default::default()
            },
        );
    }
}

#[test]
fn pointer_preferences_are_optional_for_older_windows_and_only_in_local_ipc() {
    use prost::Message;
    let old = ipc::MemberStatus::decode([0x18, 1].as_slice()).unwrap();
    assert!(old.online && old.pointer_profile.is_none() && old.pointer_trial_s == 0);
    let profile = ipc::PointerProfile {
        motion_percent: 100,
        scroll_percent: 80,
        reverse_vertical: true,
        ..Default::default()
    };
    let request = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::SetPointer(ipc::SetPointer {
            peer_node_id: vec![0xab; 32],
            operation: ipc::PointerOperation::Try as i32,
            profile: Some(profile),
        })),
        ..Default::default()
    };
    assert_eq!(&request.encode_to_vec()[..2], &[0xa2, 5]);
    round_trip(Channel::Ipc, request);
    let member = ipc::MemberStatus {
        pointer_profile: Some(profile),
        pointer_trial_s: 45,
        ..Default::default()
    };
    assert_eq!(member.encode_to_vec()[0], 0x52);
    assert!(member.encode_to_vec().ends_with(&[0x58, 45]));
    round_trip(Channel::Ipc, member);
}

#[test]
fn link_review_is_opt_in_direct_bounded_and_absent_from_legacy_offers_and_debug() {
    use ipc::gui_frame::Msg;
    use prost::Message;
    let mut offer = wire::ClipboardOffer {
        origin_node_id: vec![7; 32],
        offer_id: vec![8; 16],
        origin_version: 1,
        mime: "text/plain;charset=utf-8".into(),
        size_bytes: 2048,
        sender_epoch: vec![9; 16],
        ..Default::default()
    };
    let old = offer.encode_to_vec();
    assert!(
        !wire::ClipboardOffer::decode(old.as_slice())
            .unwrap()
            .review_link
    );
    offer.review_link = true;
    assert_eq!(offer.encode_to_vec(), [old, vec![0x50, 1]].concat());
    assert!(validate::clipboard_offer(&offer).is_ok());
    for invalid in [
        wire::ClipboardOffer {
            relayed: true,
            ..offer.clone()
        },
        wire::ClipboardOffer {
            size_bytes: 2049,
            ..offer.clone()
        },
        wire::ClipboardOffer {
            secret_marked: true,
            ..offer.clone()
        },
        wire::ClipboardOffer {
            sender_epoch: vec![],
            ..offer.clone()
        },
        wire::ClipboardOffer {
            mime: "image/png".into(),
            ..offer.clone()
        },
    ] {
        assert_eq!(
            validate::clipboard_offer(&invalid),
            Err(validate::Violation::InvalidLinkReview)
        );
    }
    let legacy = ipc::Status::decode([0x20, 1].as_slice()).unwrap();
    assert!(
        legacy.link_review.is_none()
            && !legacy
                .features
                .contains(&(ipc::GuiFeature::LinkReview as i32))
    );
    for (tag, msg) in [
        (
            0xa2,
            Msg::SendLink(ipc::SendClipboardHistoryItem {
                id: 1,
                peer_node_id: vec![9; 32],
            }),
        ),
        (
            0xaa,
            Msg::ResolveLink(ipc::LinkReview {
                entry_id: 2,
                peer_node_id: vec![4; 32],
            }),
        ),
    ] {
        let frame = ipc::GuiFrame {
            msg: Some(msg),
            ..Default::default()
        };
        assert_eq!(&frame.encode_to_vec()[..2], &[tag, 6]);
        round_trip(Channel::Ipc, frame);
    }
    let secret = "https://example.org/private";
    for msg in [
        Msg::ClipboardHistoryItem(ipc::ClipboardHistoryItem {
            text: secret.into(),
            ..Default::default()
        }),
        Msg::ClipboardHistory(ipc::ClipboardHistory {
            items: vec![ipc::ClipboardHistoryEntry {
                preview: secret.into(),
                ..Default::default()
            }],
        }),
    ] {
        assert!(!format!("{msg:?}").contains(secret));
    }
}

#[test]
fn editing_shortcuts_are_absent_on_legacy_cores_and_local_to_the_sending_window() {
    use prost::Message;
    assert!(!ipc::Status::decode([0x20, 1].as_slice())
        .unwrap()
        .features
        .contains(&(ipc::GuiFeature::EditingShortcuts as i32)));
    let member = ipc::MemberStatus::decode([0x18, 1].as_slice()).unwrap();
    assert!(member.editing_shortcuts.is_none() && !member.editing_conflict);
    let rules = ipc::EditingShortcuts {
        copy: 1,
        paste: 2,
        redo: 0,
    };
    let request = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::SetEditingShortcuts(
            ipc::SetEditingShortcuts {
                peer_node_id: vec![0x11; 32],
                rules: Some(rules),
            },
        )),
        ..Default::default()
    };
    assert_eq!(&request.encode_to_vec()[..2], &[0x9a, 6]);
    round_trip(Channel::Ipc, request);
    let report = ipc::MemberStatus {
        editing_shortcuts: Some(rules),
        editing_conflict: true,
        ..Default::default()
    };
    assert_eq!(report.encode_to_vec()[0], 0x6a);
    assert!(report.encode_to_vec().ends_with(&[0x70, 1]));
    round_trip(Channel::Ipc, report);
}

#[test]
fn application_edges_stay_local_and_an_old_status_has_no_implicit_rule() {
    use prost::Message;
    let old = ipc::Status::decode([0x20, 1].as_slice()).unwrap();
    assert!(old.app_edges.is_empty());
    assert!(!old.features.contains(&(ipc::GuiFeature::AppEdges as i32)));
    let rule = ipc::AppEdge {
        app: "editor.exe".into(),
        mode: "smart".into(),
    };
    let request = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::SetAppEdge(rule.clone())),
        ..Default::default()
    };
    assert_eq!(&request.encode_to_vec()[..2], &[0x92, 6]);
    round_trip(Channel::Ipc, request);
    let report = ipc::Status {
        app_edges: vec![rule],
        ..Default::default()
    };
    assert_eq!(&report.encode_to_vec()[..2], &[0xea, 3]);
    round_trip(Channel::Ipc, report);
}

#[test]
fn edge_rules_and_local_pressure_require_new_endpoints_and_leave_old_defaults_alone() {
    use prost::Message;
    assert!(
        !ipc::AgentAttach::decode([0x10, 1].as_slice())
            .unwrap()
            .accept_edge_pressure
    );
    assert!(ipc::LinkView::decode([0x20, 1].as_slice())
        .unwrap()
        .policy
        .is_none());
    let motion = ipc::LocalEvent {
        monotonic_us: 0,
        ev: Some(ipc::local_event::Ev::Pressure(ipc::EdgePressure {
            dx: 3.,
            dy: -4.,
        })),
    };
    assert_eq!(motion.encode_to_vec()[0], 0x72);
    round_trip(Channel::Ipc, motion);
    let edit = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::SetEdgeRule(ipc::SetEdgeRule {
            link_id: "from-to".into(),
            revision: 1,
            author: vec![0x77; 32],
            policy: Some(ipc::EdgePolicy {
                mode: "smart".into(),
                ..Default::default()
            }),
        })),
        ..Default::default()
    };
    assert_eq!(&edit.encode_to_vec()[..2], &[0xaa, 5]);
    round_trip(Channel::Ipc, edit);
}

#[test]
fn local_history_search_returns_ids_only_and_needs_a_capable_service() {
    use ipc::gui_frame::Msg;
    use prost::Message;
    let legacy = ipc::Status::decode([0x20, 1].as_slice()).unwrap();
    assert!(!legacy
        .features
        .contains(&(ipc::GuiFeature::HistorySearch as i32)));
    for (tag, message) in [
        (
            0xca,
            Msg::SearchClipboardHistory(ipc::SearchClipboardHistory {
                query: "поиск".into(),
            }),
        ),
        (
            0xd2,
            Msg::ClipboardMatches(ipc::ClipboardMatches { ids: vec![4, 1] }),
        ),
    ] {
        let request = ipc::GuiFrame {
            msg: Some(message),
            ..Default::default()
        };
        assert_eq!(&request.encode_to_vec()[..2], &[tag, 5]);
        round_trip(Channel::Ipc, request);
    }
}

#[test]
fn keyboard_hints_and_affirmative_preferences_are_absent_on_old_peers() {
    use prost::Message;
    assert_eq!(wire::Capability::KeyboardHint as i32, 29);
    let hint = wire::KeyboardHint {
        intent: wire::KeyboardIntent::Align as i32,
        language: "ru".into(),
        locks: Some(0),
    };
    let data = wire::Envelope {
        payload: Some(wire::envelope::Payload::KeyboardHint(hint.clone())),
        ..Default::default()
    };
    assert_eq!(&data.encode_to_vec()[..2], &[0xf2, 3]);
    round_trip(
        Channel::InputControl,
        wire::Envelope {
            lease_id: vec![8; 16],
            ..data
        },
    );
    let old = ipc::Status::decode([0x20, 1].as_slice()).unwrap();
    assert!(old.keyboard.is_none() && !old.keyboard_available && !old.keyboard_locks_available);
    round_trip(
        Channel::Ipc,
        ipc::GuiFrame {
            msg: Some(ipc::gui_frame::Msg::SetKeyboard(ipc::KeyboardPreference {
                mode: "share".into(),
                locks: true,
            })),
            ..Default::default()
        },
    );
    for msg in [
        ipc::agent_frame::Msg::KeyboardCommand(ipc::KeyboardCommand {
            hint: Some(hint),
            lease_id: vec![8; 16],
            deadline_us: 9,
            display_id: "main".into(),
            read_locks: false,
        }),
        ipc::agent_frame::Msg::KeyboardReading(ipc::KeyboardReading {
            lease_id: vec![8; 16],
            language: "en".into(),
            locks: Some(0),
        }),
    ] {
        round_trip(
            Channel::Ipc,
            ipc::AgentFrame {
                msg: Some(msg),
                ..Default::default()
            },
        );
    }
}

#[test]
fn activity_ownership_has_no_implicit_authority_from_an_old_gui_or_agent() {
    use prost::Message;
    let old = ipc::Status::decode([0x20, 1].as_slice()).unwrap();
    assert!(!old.activity_available && !old.follow_activity);
    assert!(!old
        .features
        .contains(&(ipc::GuiFeature::ActivityOwnership as i32)));
    let command = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::SetActivityOwnership(
            ipc::SetActivityOwnership { enabled: true },
        )),
        ..Default::default()
    };
    assert_eq!(&command.encode_to_vec()[..2], &[0xda, 5]);
    round_trip(Channel::Ipc, command);
    for (tag, msg) in [
        (
            [0xea, 1],
            ipc::agent_frame::Msg::WatchActivity(ipc::WatchActivity {
                generation: 9,
                threshold_px: 12,
            }),
        ),
        (
            [0xf2, 3],
            ipc::agent_frame::Msg::LocalActivity(ipc::LocalActivity {
                generation: 9,
                observed_us: 10,
            }),
        ),
    ] {
        let frame = ipc::AgentFrame {
            msg: Some(msg),
            ..Default::default()
        };
        assert_eq!(&frame.encode_to_vec()[..2], &tag);
        round_trip(Channel::Ipc, frame);
    }
}

#[test]
fn platform_support_distinguishes_no_report_from_no_capabilities() {
    use prost::Message;
    for support in [
        ipc::PlatformSupport::default(),
        ipc::PlatformSupport {
            receive: true,
            text_clipboard: true,
            ..Default::default()
        },
    ] {
        let member = ipc::MemberStatus {
            platform_support: Some(support),
            ..Default::default()
        };
        let status = ipc::Status {
            platform_support: Some(support),
            ..Default::default()
        };
        assert_eq!(&member.encode_to_vec()[..2], &[0x82, 1]);
        assert_eq!(&status.encode_to_vec()[..2], &[0x8a, 4]);
        round_trip(Channel::Ipc, member);
        round_trip(Channel::Ipc, status);
    }
}

#[test]
fn local_listener_distinguishes_legacy_unavailable_and_an_explicit_override() {
    use prost::Message;
    assert!(ipc::Status::decode([0x20, 1].as_slice())
        .unwrap()
        .local_listener
        .is_none());
    for value in [
        ipc::LocalListener {
            waiting_for_adapter: true,
            follows_profile: true,
            ..Default::default()
        },
        ipc::LocalListener {
            address: "192.168.1.10".into(),
            port: 47905,
            clipboard_waiting: true,
            ..Default::default()
        },
    ] {
        let status = ipc::Status {
            local_listener: Some(value),
            ..Default::default()
        };
        assert_eq!(&status.encode_to_vec()[..2], &[0x82, 4]);
        round_trip(Channel::Ipc, status);
    }
}

#[test]
fn local_workday_counts_require_a_new_core_and_do_not_reuse_clipboard_commands() {
    use prost::Message;
    let old = ipc::Status::decode([0x20, 1].as_slice()).unwrap();
    assert!(old.workday.is_none());
    assert!(!old.features.contains(&(ipc::GuiFeature::Workday as i32)));
    let command = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::EditWorkday(ipc::EditWorkday {
            revision: 3,
            action: ipc::WorkdayAction::Unwanted as i32,
        })),
        ..Default::default()
    };
    assert_eq!(&command.encode_to_vec()[..2], &[0xb2, 6]);
    round_trip(Channel::Ipc, command);
    let report = ipc::Status {
        workday: Some(ipc::WorkdayReport {
            revision: 4,
            running: true,
            minutes: 45,
            crossings: 10,
            unwanted: 1,
            stuck: 0,
        }),
        ..Default::default()
    };
    assert_eq!(&report.encode_to_vec()[..2], &[0xfa, 3]);
    round_trip(Channel::Ipc, report);
}

#[test]
fn desktop_control_ipc_keeps_legacy_shutdown_separate_and_pause_off_by_default() {
    use ipc::gui_frame::Msg;
    use prost::Message;
    let paused = ipc::Status {
        clipboard_pause_minutes: Some(0),
        ..Default::default()
    };
    assert_eq!(paused.encode_to_vec(), [0xa0, 3, 0]);
    let old = ipc::Status::decode([0x20, 1].as_slice()).unwrap();
    assert_eq!(old.edge_pause_minutes, 0);
    assert_eq!(old.clipboard_pause_minutes, None);
    assert!(!old
        .features
        .contains(&(ipc::GuiFeature::PauseClipboard as i32)));
    round_trip(
        Channel::Ipc,
        ipc::Status {
            clipboard_pause_minutes: Some(0),
            ..Default::default()
        },
    );
    assert!(!old.features.contains(&(ipc::GuiFeature::HistoryAck as i32)));
    assert!(!old
        .features
        .contains(&(ipc::GuiFeature::DesktopControls as i32)));
    for (tag, command) in [
        (0xb2, Msg::PauseEdges(ipc::PauseEdges { minutes: 15 })),
        (0xba, Msg::QuitDesktop(ipc::QuitDesktop {})),
        (
            0xc2,
            Msg::PauseClipboard(ipc::PauseClipboard { minutes: 30 }),
        ),
    ] {
        let frame = ipc::GuiFrame {
            msg: Some(command),
            ..Default::default()
        };
        assert_eq!(&frame.encode_to_vec()[..2], &[tag, 5]);
        round_trip(Channel::Ipc, frame);
    }
}

#[test]
fn local_trial_features_are_absent_on_old_cores_and_progress_is_correlated() {
    use ipc::gui_frame::Msg;
    use prost::Message;
    let legacy = ipc::Status::decode([0x20, 1].as_slice()).unwrap();
    assert!(legacy.connected && legacy.features.is_empty());
    assert!(
        !ipc::TryTransition::decode([0x0a, 1, b'x'].as_slice())
            .unwrap()
            .observe_only
    );
    let observe = ipc::TryTransition {
        observe_only: true,
        ..Default::default()
    };
    assert_eq!(observe.encode_to_vec(), [0x30, 1]);
    round_trip(Channel::Ipc, observe);
    let current = ipc::Status {
        features: vec![
            ipc::GuiFeature::Rename as i32,
            ipc::GuiFeature::Alignment as i32,
        ],
        ..Default::default()
    };
    assert_eq!(current.encode_to_vec(), [0x92, 3, 2, 1, 2]);
    for (tag, message) in [
        (
            0xf2,
            Msg::TryTransition(ipc::TryTransition {
                link_id: "edge".into(),
                expected_revision: 2,
                expected_author: vec![7; 32],
                ..Default::default()
            }),
        ),
        (
            0xfa,
            Msg::FinishTransition(ipc::FinishTransition {
                trial_id: 99,
                keep: false,
            }),
        ),
        (
            0x82,
            Msg::TransitionProgress(ipc::TransitionProgress {
                trial_id: 99,
                stage: ipc::TrialStage::Returned as i32,
                remaining_ms: 10,
            }),
        ),
    ] {
        let frame = ipc::GuiFrame {
            msg: Some(message),
            ..Default::default()
        };
        assert_eq!(
            &frame.encode_to_vec()[..2],
            &[tag, if tag == 0x82 { 5 } else { 4 }]
        );
        round_trip(Channel::Ipc, frame);
    }
}

#[test]
fn live_names_have_no_identity_field_and_old_peers_report_unknown_clipboard() {
    use prost::Message;
    use wire::envelope::Payload;
    let rename = ipc::GuiFrame {
        msg: Some(ipc::gui_frame::Msg::RenameComputer(ipc::RenameComputer {
            display_name: "Левый экран".into(),
        })),
        ..Default::default()
    };
    assert_eq!(&rename.encode_to_vec()[..2], &[0xea, 4]);
    round_trip(Channel::Ipc, rename);
    let old = ipc::MemberStatus::decode([0x18, 1].as_slice()).unwrap();
    assert!(old.online);
    assert_eq!(old.clipboard_enabled, None);
    let disabled = ipc::MemberStatus {
        clipboard_enabled: Some(false),
        ..Default::default()
    };
    assert_eq!(disabled.encode_to_vec(), [0x48, 0]);
    round_trip(Channel::Ipc, disabled);
    let envelope = wire::Envelope {
        payload: Some(Payload::WorkspaceInfo(wire::WorkspaceInfo {
            display_name: "LAPTOP".into(),
            clipboard_enabled: Some(false),
        })),
        ..Default::default()
    };
    assert_eq!(&envelope.encode_to_vec()[..2], &[0xe2, 3]);
    assert_eq!(
        wire::Envelope::decode(envelope.encode_to_vec().as_slice()).unwrap(),
        envelope
    );
    assert_eq!(wire::Capability::WorkspaceInfo as i32, 27);
}

#[test]
fn remote_update_wire_tags_round_trip_and_old_hello_remains_readable() {
    use prost::Message;
    use wire::envelope::Payload;
    assert_eq!(wire::Capability::RemoteUpdate as i32, 11);
    let hello = wire::Hello {
        app_version: "1.2.3".into(),
        ..Default::default()
    };
    assert_eq!(hello.encode_to_vec(), b"\x7a\x051.2.3");
    assert_eq!(
        wire::Hello::decode(hello.encode_to_vec().as_slice()).unwrap(),
        hello
    );
    assert!(wire::Hello::decode(&[][..]).unwrap().app_version.is_empty());
    // A pre-version decoder ignores the new field and retains all fields it understands.
    #[derive(Clone, PartialEq, Message)]
    struct OldHello {
        #[prost(string, tag = "2")]
        display_name: String,
    }
    let current = wire::Hello {
        display_name: "desktop".into(),
        ..hello
    };
    let old = OldHello::decode(current.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old.display_name, "desktop");
    assert!(wire::Hello::decode(old.encode_to_vec().as_slice())
        .unwrap()
        .app_version
        .is_empty());

    for (payload, tag) in [
        (
            Payload::UpdateRequest(wire::UpdateRequest {
                target_version: "1.2.3".into(),
            }),
            [0xd2, 0x02],
        ),
        (
            Payload::UpdateResult(wire::UpdateResult {
                target_version: "1.2.3".into(),
                status: "downloading".into(),
                detail: "verified source".into(),
            }),
            [0xda, 0x02],
        ),
    ] {
        let envelope = wire::Envelope {
            payload: Some(payload),
            ..Default::default()
        };
        let bytes = envelope.encode_to_vec();
        assert_eq!(&bytes[..2], &tag);
        assert_eq!(wire::Envelope::decode(bytes.as_slice()).unwrap(), envelope);
        #[derive(Clone, PartialEq, Message)]
        struct OldEnvelope {
            #[prost(uint32, tag = "1")]
            major: u32,
        }
        assert_eq!(OldEnvelope::decode(bytes.as_slice()).unwrap().major, 0);
    }
    // Unknown field 4095 stays absent even as new payloads occupy the next append-only tags.
    let unknown = wire::Envelope::decode(&[0xfa, 0xff, 0x01, 0x00][..]).unwrap();
    assert!(unknown.payload.is_none());
}

#[test]
fn update_ipc_fields_are_append_only_and_round_trip() {
    use prost::Message;
    use protocol::ipc;
    let member = ipc::MemberStatus {
        app_version: "1.2.3".into(),
        remote_update: true,
        ..Default::default()
    };
    assert_eq!(member.encode_to_vec(), b"\x32\x051.2.3\x38\x01");
    assert_eq!(
        ipc::MemberStatus::decode(member.encode_to_vec().as_slice()).unwrap(),
        member
    );
    let old = ipc::MemberStatus::decode(&[][..]).unwrap();
    assert!(old.app_version.is_empty());
    assert!(!old.remote_update);
    let topology = ipc::MemberTopology {
        app_version: "1.2.3".into(),
        ..Default::default()
    };
    assert_eq!(topology.encode_to_vec(), b"\x32\x051.2.3");
    assert_eq!(
        ipc::MemberTopology::decode(topology.encode_to_vec().as_slice()).unwrap(),
        topology
    );
    let status = ipc::Status {
        allow_remote_update: true,
        update_nodes: vec![ipc::NodeUpdate {
            node_id: "node".into(),
            display_name: "desktop".into(),
            target_version: "1.2.3".into(),
            status: "pending".into(),
            detail: String::new(),
        }],
        update_notice: "update".into(),
        ..Default::default()
    };
    assert_eq!(
        ipc::Status::decode(status.encode_to_vec().as_slice()).unwrap(),
        status
    );
    let status_flag = ipc::Status {
        allow_remote_update: true,
        ..Default::default()
    };
    assert_eq!(status_flag.encode_to_vec(), [0xf8, 0x01, 0x01]);
    for (msg, tag) in [
        (
            ipc::gui_frame::Msg::UpdateAll(ipc::UpdateAll {
                target_version: "1.2.3".into(),
            }),
            [0xa2, 0x02],
        ),
        (
            ipc::gui_frame::Msg::SetRemoteUpdate(ipc::SetRemoteUpdate { enabled: true }),
            [0xaa, 0x02],
        ),
        (
            ipc::gui_frame::Msg::UpdateProgress(ipc::UpdateProgress {
                target_version: "1.2.3".into(),
                status: "downloading".into(),
                detail: String::new(),
            }),
            [0xb2, 0x02],
        ),
        (
            ipc::gui_frame::Msg::UpdateReady(ipc::UpdateReady {
                target_version: "1.2.3".into(),
            }),
            [0xba, 0x02],
        ),
    ] {
        let frame = ipc::GuiFrame {
            msg: Some(msg),
            ..Default::default()
        };
        let bytes = frame.encode_to_vec();
        assert_eq!(&bytes[..2], &tag);
        assert_eq!(ipc::GuiFrame::decode(bytes.as_slice()).unwrap(), frame);
    }
}

#[test]
fn portal_clipboard_consent_distinguishes_legacy_from_a_live_refusal() {
    use ipc::gui_frame::Msg;
    use prost::Message;

    let legacy = ipc::Status::decode([0x28, 1].as_slice()).unwrap();
    assert!(legacy.clipboard_enabled);
    assert_eq!(legacy.allow_unclassified_portal_text, None);
    for allow in [false, true] {
        let status = ipc::Status {
            allow_unclassified_portal_text: Some(allow),
            ..Default::default()
        };
        assert_eq!(status.encode_to_vec(), [0x88, 3, u8::from(allow)]);
        round_trip(Channel::Ipc, status);
        let frame = ipc::GuiFrame {
            msg: Some(Msg::SetPortalClipboardText(ipc::SetPortalClipboardText {
                allow_unclassified: allow,
            })),
            ..Default::default()
        };
        assert_eq!(&frame.encode_to_vec()[..2], &[0xe2, 4]);
        round_trip(Channel::Ipc, frame);
    }
    let copy = ipc::ClipboardChanged {
        portal_generation: 3,
        ..Default::default()
    };
    assert_eq!(copy.encode_to_vec(), [0x48, 3]);
    round_trip(Channel::Ipc, copy);
}

#[test]
fn clipboard_images_gui_fields_are_append_only_and_round_trip() {
    use ipc::gui_frame::Msg;
    use prost::Message;

    let images = ipc::SetClipboardImages { enabled: true };
    assert_eq!(images.encode_to_vec(), [8, 1]);
    let frame = ipc::GuiFrame {
        seq: 1,
        msg: Some(Msg::SetClipboardImages(images)),
        ..Default::default()
    };
    let bytes = frame.encode_to_vec();
    // GuiFrame field 60, containing SetClipboardImages.enabled at field 1.
    assert_eq!(&bytes[..3], &[0x08, 0x01, 0xe2]);
    assert_eq!(ipc::GuiFrame::decode(bytes.as_slice()).unwrap(), frame);
    round_trip(Channel::Ipc, frame);

    let status = ipc::Status {
        clipboard_images: true,
        clipboard_images_supported: true,
        ..Default::default()
    };
    assert_eq!(
        status.encode_to_vec(),
        [0xf8, 0x02, 1, 0x80, 0x03, 1],
        "Status.clipboard_images = 47, clipboard_images_supported = 48"
    );
    round_trip(Channel::Ipc, status);
}

#[test]
fn clipboard_routing_schema_tags_and_roundtrips_are_append_only() {
    use ipc::gui_frame::Msg;
    use prost::Message;
    use wire::envelope::Payload;

    assert_eq!(wire::Capability::ClipboardApplyAck as i32, 12);
    assert_eq!(protocol::limits::PROTOCOL_MINOR, 0);
    let ack = ipc::ClipboardApplied {
        origin_version: 7,
        sha256: vec![1],
        ok: true,
        detail: "d".into(),
    };
    let ack_bytes = [8, 7, 18, 1, 1, 24, 1, 34, 1, b'd'];
    assert_eq!(ack.encode_to_vec(), ack_bytes);
    let peer_ack = wire::ClipboardApplied {
        origin_version: ack.origin_version,
        sha256: ack.sha256.clone(),
        ok: ack.ok,
        detail: ack.detail.clone(),
    };
    assert_eq!(peer_ack.encode_to_vec(), ack_bytes);
    let agent = ipc::AgentFrame {
        msg: Some(ipc::agent_frame::Msg::ClipboardApplied(ack)),
        ..Default::default()
    };
    assert_eq!(&agent.encode_to_vec()[..2], &[0xda, 0x03]); // field 59
    round_trip(Channel::Ipc, agent);

    let send = ipc::SendClipboardHistoryItem {
        id: 7,
        peer_node_id: vec![1],
    };
    assert_eq!(send.encode_to_vec(), [8, 7, 18, 1, 1]);
    let policy = ipc::SetClipboardPolicy {
        policy: "follow".into(),
        settle_ms: 700,
    };
    assert_eq!(
        policy.encode_to_vec(),
        [10, 6, b'f', b'o', b'l', b'l', b'o', b'w', 16, 0xbc, 0x05]
    );
    for (msg, tag) in [
        (Msg::SendClipboardHistoryItem(send), [0x92, 0x03]),
        (Msg::SetClipboardPolicy(policy), [0x9a, 0x03]),
    ] {
        let frame = ipc::GuiFrame {
            msg: Some(msg),
            ..Default::default()
        };
        assert_eq!(&frame.encode_to_vec()[..2], &tag);
        round_trip(Channel::Ipc, frame);
    }
    let status = ipc::Status {
        clipboard_policy: "f".into(),
        clipboard_settle_ms: 700,
        ..Default::default()
    };
    assert_eq!(
        status.encode_to_vec(),
        [0xc2, 0x02, 1, b'f', 0xc8, 0x02, 0xbc, 0x05]
    );
    round_trip(Channel::Ipc, status);

    let route = wire::ClipboardRoute {
        action: "carry".into(),
        origin_node_id: vec![2],
        origin_version: 7,
        sha256: vec![3],
        target_node_id: vec![4],
    };
    assert_eq!(
        route.encode_to_vec(),
        [10, 5, b'c', b'a', b'r', b'r', b'y', 18, 1, 2, 24, 7, 34, 1, 3, 42, 1, 4]
    );
    for (payload, tag) in [
        (Payload::ClipboardApplied(peer_ack), [0xe2, 0x02]),
        (Payload::ClipboardRoute(route), [0xea, 0x02]),
    ] {
        let envelope = wire::Envelope {
            payload: Some(payload),
            ..Default::default()
        };
        assert_eq!(&envelope.encode_to_vec()[..2], &tag);
        round_trip(Channel::InputControl, envelope);
    }
}

#[test]
fn locally_copied_history_direction_is_append_only_and_round_trips() {
    use prost::Message;

    assert_eq!(ipc::ClipboardHistoryDirection::Sent as i32, 1);
    assert_eq!(ipc::ClipboardHistoryDirection::Received as i32, 2);
    assert_eq!(ipc::ClipboardHistoryDirection::Copied as i32, 3);
    let entry = ipc::ClipboardHistoryEntry {
        direction: ipc::ClipboardHistoryDirection::Copied as i32,
        ..Default::default()
    };
    assert_eq!(entry.encode_to_vec(), [16, 3]);
    round_trip(Channel::Ipc, entry);
}

#[test]
fn image_schema_is_append_only_and_old_ipc_defaults_are_unambiguous() {
    use prost::Message;
    assert_eq!(wire::Capability::TextClipboard as i32, 5);
    assert_eq!(wire::Capability::ClipboardSession as i32, 14);
    assert_eq!(wire::Capability::ClipboardImage as i32, 15);
    assert_eq!(protocol::limits::PROTOCOL_MINOR, 0);
    let old_set = [8, 1, 24, 1, 34, 1, b'x', 42, 1, 7];
    let set = ipc::SetClipboardText::decode(old_set.as_slice()).expect("old Set");
    assert!(set.mime.is_empty());
    assert_eq!(set.size_bytes, None);
    assert_eq!(set.encode_to_vec(), old_set);
    let old_changed = [8, 1, 24, 1, 34, 1, b'x', 40, 1, 58, 1, 7];
    let changed = ipc::ClipboardChanged::decode(old_changed.as_slice()).expect("old Changed");
    assert!(changed.mime.is_empty());
    assert_eq!(changed.encode_to_vec(), old_changed);
    let set = ipc::SetClipboardText {
        mime: "image/png".into(),
        size_bytes: Some(0),
        ..Default::default()
    };
    assert_eq!(
        set.encode_to_vec(),
        [50, 9, b'i', b'm', b'a', b'g', b'e', b'/', b'p', b'n', b'g', 56, 0]
    );
    let changed = ipc::ClipboardChanged {
        mime: "image/png".into(),
        ..Default::default()
    };
    assert_eq!(
        changed.encode_to_vec(),
        [66, 9, b'i', b'm', b'a', b'g', b'e', b'/', b'p', b'n', b'g']
    );
    for (msg, tag) in [
        (ipc::agent_frame::Msg::SetClipboardText(set), [0xba, 0x01]),
        (
            ipc::agent_frame::Msg::ClipboardChanged(changed),
            [0xb2, 0x03],
        ),
    ] {
        let frame = ipc::AgentFrame {
            msg: Some(msg),
            ..Default::default()
        };
        assert_eq!(&frame.encode_to_vec()[..2], &tag);
        round_trip(Channel::Ipc, frame);
    }
    let offer = wire::ClipboardOffer {
        offer_id: vec![1],
        origin_node_id: vec![2],
        origin_version: 3,
        mime: "image/png".into(),
        size_bytes: 8,
        secret_marked: true,
        sender_epoch: vec![4],
        relayed: true,
        review_link: false,
    };
    assert_eq!(
        offer.encode_to_vec(),
        [
            10, 1, 1, 18, 1, 2, 24, 3, 34, 9, b'i', b'm', b'a', b'g', b'e', b'/', b'p', b'n', b'g',
            40, 8, 56, 1, 66, 1, 4, 72, 1,
        ]
    );
}

#[test]
fn offer_limits_follow_exact_mime_and_not_the_stateless_chunk_ceiling() {
    for (mime, max) in [
        ("text/plain;charset=utf-8", 1_048_576),
        ("image/png", 33_554_432),
    ] {
        for size in [0, max, max + 1] {
            let result = validate::clipboard_offer(&wire::ClipboardOffer {
                mime: mime.into(),
                size_bytes: size,
                ..Default::default()
            });
            assert_eq!(
                result,
                if size <= max {
                    Ok(())
                } else {
                    Err(Violation::ClipboardPayloadTooLarge { got: size })
                }
            );
        }
    }
    for mime in [
        "",
        "image/jpeg",
        "Image/png",
        "image/png;charset=utf-8",
        "text/plain",
    ] {
        assert_eq!(
            validate::clipboard_offer(&wire::ClipboardOffer {
                mime: mime.into(),
                ..Default::default()
            }),
            Err(Violation::ClipboardMime)
        );
    }
}

/// `PairingResult.ceremony_id`/`error_code` are append-only local IPC fields: an older core's
/// message decodes as "uncorrelated", a current one round-trips its ceremony id and warning
/// code, and an older *decoder* must ignore the unknown fields instead of failing.
#[test]
fn pairing_result_ceremony_id_is_append_only_and_legacy_decodes_uncorrelated() {
    use ipc::{PairingOutcome, PairingResult};
    use prost::Message;

    /// The message as it existed before the fields were added: tags 1 and 2 only.
    #[derive(Clone, PartialEq, Message)]
    struct LegacyPairingResult {
        #[prost(enumeration = "PairingOutcome", tag = "1")]
        outcome: i32,
        #[prost(string, tag = "2")]
        peer_name: String,
    }

    assert_eq!(
        validate::ceremony_id(&[]),
        Ok(()),
        "an older core sends none"
    );
    assert_eq!(validate::ceremony_id(&[7; CEREMONY_ID_LEN]), Ok(()));
    for len in [1usize, CEREMONY_ID_LEN - 1, CEREMONY_ID_LEN + 1, 32] {
        assert_eq!(
            validate::ceremony_id(&vec![7; len]),
            Err(validate::CeremonyIdViolation::Length { len }),
            "a broken producer must be refused, not compared"
        );
    }

    let current = PairingResult {
        outcome: PairingOutcome::Paired as i32,
        peer_name: "LAPTOP".into(),
        ceremony_id: vec![9; CEREMONY_ID_LEN],
        error_code: "LINK_START".into(),
    };
    round_trip(Channel::Ipc, current.clone());

    // A legacy producer: only tags 1 and 2 on the wire, so the new fields keep their
    // protobuf defaults and the outcome is still readable.
    let legacy_bytes = encode_message(
        Channel::Ipc,
        &LegacyPairingResult {
            outcome: PairingOutcome::Paired as i32,
            peer_name: "LAPTOP".into(),
        },
    )
    .unwrap();
    let decoded = decode_message::<PairingResult>(Channel::Ipc, &legacy_bytes)
        .unwrap()
        .unwrap();
    assert_eq!(decoded.outcome, PairingOutcome::Paired as i32);
    assert!(decoded.ceremony_id.is_empty(), "no id means uncorrelated");
    assert!(
        decoded.error_code.is_empty(),
        "no warning means a plain outcome"
    );

    // The reverse direction: an older decoder reads a current message and ignores tags 3/4.
    let current_bytes = encode_message(Channel::Ipc, &current).unwrap();
    let old = decode_message::<LegacyPairingResult>(Channel::Ipc, &current_bytes)
        .expect("framing")
        .expect("an older decoder must skip the appended fields");
    assert_eq!(old.outcome, PairingOutcome::Paired as i32);
    assert_eq!(old.peer_name, "LAPTOP");
}
