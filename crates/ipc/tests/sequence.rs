//! `seq` and frame-version handling of the two link types.
//!
//! The documents make a sequence break lethal for the channel and, for the agent,
//! a reason to release: «Свой `seq` в каждом направлении; при разрыве
//! последовательности соединение закрывается». The three ways to break it are
//! distinguished here — a first frame that is not 1, a repeat, and a gap.

use ipc::{AgentLink, Framed, GuiLink, IpcError};
use protocol::ipc::{agent_frame, gui_frame, AgentFrame, GetStatus, GuiFrame, Ping, Pong};
use protocol::SeqError;
use tokio::io::{AsyncWriteExt, DuplexStream};

fn duplex() -> (DuplexStream, DuplexStream) {
    tokio::io::duplex(64 * 1024)
}

fn ping(nonce: u64) -> AgentFrame {
    AgentFrame {
        major: 0,
        minor: 3,
        seq: nonce,
        msg: Some(agent_frame::Msg::Ping(Ping { nonce })),
    }
}

#[tokio::test]
async fn each_direction_starts_at_one_and_is_stamped() {
    let (core_io, agent_io) = duplex();
    let mut core = AgentLink::new(core_io, 0, 3);
    let mut agent = AgentLink::new(agent_io, 0, 3);

    assert_eq!(core.outbound_next(), 1);
    assert_eq!(core.inbound_expected(), 1);
    assert_eq!(core.version(), (0, 3));

    core.send(agent_frame::Msg::Ping(Ping { nonce: 11 }))
        .await
        .unwrap();
    assert_eq!(
        core.outbound_next(),
        2,
        "sending advances only the outbound side"
    );

    let frame = agent.recv().await.unwrap();
    assert_eq!(frame.seq, 1);
    assert_eq!(frame.major, 0);
    assert_eq!(frame.minor, 3);
    assert_eq!(agent.inbound_expected(), 2);
    assert_eq!(
        agent.outbound_next(),
        1,
        "receiving does not advance the outbound side"
    );

    // The reply direction has its own counter, also starting at 1.
    agent
        .send(agent_frame::Msg::Pong(Pong { nonce: 11 }))
        .await
        .unwrap();
    let reply = core.recv().await.unwrap();
    assert_eq!(reply.seq, 1);
    assert!(matches!(reply.msg, Some(agent_frame::Msg::Pong(pong)) if pong.nonce == 11));

    // ... and the next frames are 2 in both directions.
    core.send(agent_frame::Msg::Ping(Ping { nonce: 12 }))
        .await
        .unwrap();
    assert_eq!(agent.recv().await.unwrap().seq, 2);
}

#[tokio::test]
async fn a_first_frame_that_is_not_seq_one_is_not_started() {
    let (writer, reader) = duplex();
    let mut raw = Framed::ipc(writer);
    raw.send(&ping(5)).await.unwrap();

    let mut link = AgentLink::new(reader, 0, 3);
    let error = link.recv().await.unwrap_err();
    assert!(
        matches!(error, IpcError::Sequence(SeqError::NotStarted { got: 5 })),
        "{error:?}"
    );
    assert_eq!(
        link.inbound_expected(),
        1,
        "a rejected frame advances nothing"
    );
}

#[tokio::test]
async fn replays_and_gaps_are_distinguished_and_recoverable() {
    let (writer, reader) = duplex();
    let mut raw = Framed::ipc(writer);
    let mut link = AgentLink::new(reader, 0, 3);

    raw.send(&ping(1)).await.unwrap();
    assert_eq!(link.recv().await.unwrap().seq, 1);
    assert_eq!(link.inbound_expected(), 2);

    raw.send(&ping(1)).await.unwrap();
    let error = link.recv().await.unwrap_err();
    assert!(
        matches!(
            error,
            IpcError::Sequence(SeqError::Replay {
                expected: 2,
                got: 1
            })
        ),
        "{error:?}"
    );
    assert_eq!(link.inbound_expected(), 2);

    raw.send(&ping(4)).await.unwrap();
    let error = link.recv().await.unwrap_err();
    assert!(
        matches!(
            error,
            IpcError::Sequence(SeqError::Gap {
                expected: 2,
                got: 4
            })
        ),
        "{error:?}"
    );
    assert_eq!(link.inbound_expected(), 2);

    // The expected number is a strict state, not a watermark: the frame that was
    // due is still accepted.
    raw.send(&ping(2)).await.unwrap();
    assert_eq!(link.recv().await.unwrap().seq, 2);
    assert_eq!(link.inbound_expected(), 3);
}

#[tokio::test]
async fn a_frame_major_mismatch_is_a_protocol_error() {
    let (writer, reader) = duplex();
    let mut raw = Framed::ipc(writer);
    let mut foreign = ping(1);
    foreign.major = 1;
    raw.send(&foreign).await.unwrap();

    let mut link = AgentLink::new(reader, 0, 3);
    let error = link.recv().await.unwrap_err();
    assert!(matches!(error, IpcError::Protocol { .. }), "{error:?}");
    assert_eq!(
        link.inbound_expected(),
        1,
        "the version is checked before seq, so seq did not advance"
    );
}

#[tokio::test]
async fn a_rejected_prefix_is_never_consumed_and_resynchronisation_is_impossible() {
    // An invalid length prefix cannot be skipped: the stream has no frame
    // boundaries to resynchronise on, so the channel must be closed — which is
    // what the documents prescribe for a broken channel.
    let (mut writer, reader) = duplex();
    let mut link = AgentLink::new(reader, 0, 3);

    writer.write_all(&65_537u32.to_be_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    for attempt in 0..2 {
        let error = link.recv().await.unwrap_err();
        assert!(matches!(error, IpcError::Framing(_)), "{error:?}");
        assert_eq!(link.inbound_expected(), 1, "nothing was ever accepted");
        assert_eq!(
            link.framed().buffered_len(),
            4,
            "attempt {attempt}: the rejected prefix stays exactly where it is"
        );
    }

    // Even a well-formed frame behind it does not help: the prefix is still first.
    let frame = protocol::frame::encode_message(protocol::Channel::Ipc, &ping(1)).unwrap();
    writer.write_all(&frame).await.unwrap();
    writer.flush().await.unwrap();
    let error = link.recv().await.unwrap_err();
    assert!(matches!(error, IpcError::Framing(_)), "{error:?}");
    assert_eq!(link.inbound_expected(), 1);
}

#[tokio::test]
async fn gui_frames_stamp_seq_and_pass_the_request_id_through() {
    let (core_io, gui_io) = duplex();
    let mut core = GuiLink::new(core_io);
    let mut gui = GuiLink::new(gui_io);

    assert_eq!(core.outbound_next(), 1);
    core.send(7, gui_frame::Msg::GetStatus(GetStatus {}))
        .await
        .unwrap();
    assert_eq!(core.outbound_next(), 2);

    let frame = gui.recv().await.unwrap();
    assert_eq!(frame.seq, 1);
    assert_eq!(frame.request_id, 7);
    assert_eq!(gui.inbound_expected(), 2);

    // Events carry request_id 0 and are not confused with responses.
    gui.send(0, gui_frame::Msg::GetStatus(GetStatus {}))
        .await
        .unwrap();
    assert_eq!(core.recv().await.unwrap().request_id, 0);
}

// Full discovery table with 32 four-byte characters per name.
fn discovery_hints() -> Vec<protocol::ipc::DiscoveredPeer> {
    use protocol::ipc::DiscoveredPeer;
    (100..228)
        .map(|id| DiscoveredPeer {
            node_id: format!("{id:064x}"),
            display_name: "𠀀".repeat(32),
            system_name: "𠀀".repeat(32),
            address: "192.168.1.100:47901".into(),
            pairing_open: true,
            protocol_version: protocol::PROTOCOL_MAJOR,
            supports_pairing_requests: true,
        })
        .collect()
}

#[tokio::test]
async fn a_legacy_window_and_service_exchange_status_without_guessing_platform_support() {
    use prost::Message;
    use protocol::ipc::{MemberStatus, PlatformSupport, Status};

    // The part understood by both windows. Unknown fields have to be skipped at
    // both nesting levels without losing the enclosing message or its request id.
    #[derive(Clone, PartialEq, Message)]
    struct OldMember {
        #[prost(string, tag = "1")]
        node_id: String,
        #[prost(bool, tag = "3")]
        online: bool,
    }
    #[derive(Clone, PartialEq, Message)]
    struct OldStatus {
        #[prost(bool, tag = "4")]
        connected: bool,
        #[prost(message, repeated, tag = "16")]
        members: Vec<OldMember>,
    }
    #[derive(Clone, PartialEq, Message)]
    struct OldFrame {
        #[prost(uint64, tag = "1")]
        seq: u64,
        #[prost(uint64, tag = "2")]
        request_id: u64,
        #[prost(message, optional, tag = "40")]
        status: Option<OldStatus>,
    }

    let support = PlatformSupport {
        capture: true,
        receive: true,
        emergency_hotkey: true,
        text_clipboard: true,
        image_clipboard: true,
    };
    let mut status = Status {
        connected: true,
        platform_support: Some(support),
        members: (1..=protocol::N_MAX)
            .map(|id| MemberStatus {
                node_id: format!("{id:064x}"),
                display_name: "LAPTOP".into(),
                online: true,
                platform_support: Some(support),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let peers = discovery_hints();
    status.set_discovered_peers(peers.iter());
    assert_eq!(status.discovered_peers, peers);
    let (a, b) = duplex();
    let mut current = GuiLink::new(a);
    let mut legacy = Framed::ipc(b);
    let frame = GuiFrame {
        seq: 1,
        request_id: 7,
        msg: Some(gui_frame::Msg::Status(status)),
    };
    let size = frame.encoded_len();
    assert!(size <= protocol::MAX_FRAME_IPC, "GUI status: {size} bytes");
    let (sent, received) = tokio::join!(
        current.send(7, frame.msg.unwrap()),
        legacy.recv::<OldFrame>()
    );
    sent.unwrap();
    let old = received.unwrap();
    let report = old.status.as_ref().unwrap();
    assert!(report.connected && report.members[0].online);
    assert_eq!(report.members[0].node_id, format!("{:064x}", 1));
    legacy.send(&old).await.unwrap();
    let reply = current.recv().await.unwrap();
    assert_eq!(reply.request_id, 7);
    let Some(gui_frame::Msg::Status(report)) = reply.msg else {
        panic!("lost status in the legacy reply");
    };
    assert!(report.connected && report.platform_support.is_none());
    assert!(report.members[0].online && report.members[0].platform_support.is_none());
}

#[tokio::test]
async fn dense_status_keeps_service_fields_and_only_whole_discovery_hints() {
    use prost::Message;
    use protocol::ipc::{AppEdge, PendingUnpairNotice, PlatformSupport, Status};

    let hints = discovery_hints();
    let mut status = Status {
        game_guard_block_apps: (0..64).map(|id| format!("b{id:0127}")).collect(),
        game_guard_allow_apps: (0..64).map(|id| format!("a{id:0127}")).collect(),
        app_edges: (0..16)
            .map(|id| AppEdge {
                app: format!("e{id:0127}"),
                mode: "block".into(),
            })
            .collect(),
        pending_unpairs: (0..16)
            .map(|id| PendingUnpairNotice {
                node_id: format!("{id:064x}"),
                created_unix_secs: 1_800_000_000,
            })
            .collect(),
        platform_support: Some(PlatformSupport {
            receive: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let service = status.clone();
    status.set_discovered_peers(hints.iter());
    let count = status.discovered_peers.len();
    assert!((1..hints.len()).contains(&count));
    assert_eq!(status.discovered_peers, hints[..count]);
    let mut frame = GuiFrame {
        seq: u64::MAX,
        request_id: u64::MAX,
        msg: Some(gui_frame::Msg::Status(status)),
    };
    assert!(frame.encoded_len() <= protocol::MAX_FRAME_IPC);
    let Some(gui_frame::Msg::Status(large)) = &mut frame.msg else {
        unreachable!()
    };
    large.discovered_peers.push(hints[count].clone());
    assert!(frame.encoded_len() > protocol::MAX_FRAME_IPC);
    let Some(gui_frame::Msg::Status(mut status)) = frame.msg else {
        unreachable!()
    };
    status.set_discovered_peers(hints.iter());
    let (a, b) = duplex();
    let (mut core, mut gui) = (GuiLink::new(a), GuiLink::new(b));
    let (sent, received) = tokio::join!(
        core.send(u64::MAX, gui_frame::Msg::Status(status)),
        gui.recv()
    );
    sent.unwrap();
    let received = received.unwrap();
    assert_eq!((received.seq, received.request_id), (1, u64::MAX));
    let Some(gui_frame::Msg::Status(mut report)) = received.msg else {
        panic!("lost status")
    };
    assert_eq!(std::mem::take(&mut report.discovered_peers), hints[..count]);
    assert_eq!(report, service);
    core.send(0, gui_frame::Msg::GetStatus(GetStatus {}))
        .await
        .unwrap();
    assert_eq!(gui.recv().await.unwrap().seq, 2);
}

#[tokio::test]
async fn gui_seq_violations_are_reported_as_sequence_errors() {
    let (writer, reader) = duplex();
    let mut raw = Framed::ipc(writer);
    raw.send(&GuiFrame {
        seq: 5,
        request_id: 0,
        msg: Some(gui_frame::Msg::GetStatus(GetStatus {})),
    })
    .await
    .unwrap();

    let mut gui = GuiLink::new(reader);
    let error = gui.recv().await.unwrap_err();
    assert!(
        matches!(error, IpcError::Sequence(SeqError::NotStarted { got: 5 })),
        "{error:?}"
    );
}

/// A pairing outcome whose ceremony id is neither absent nor exactly 16 bytes is refused by
/// the GUI link's own receive path, before any consumer compares it against a prompt.
#[tokio::test]
async fn gui_pairing_result_ceremony_ids_are_validated_on_receive() {
    use protocol::ipc::{PairingOutcome, PairingResult};

    fn result(attempt_id: Vec<u8>) -> GuiFrame {
        GuiFrame {
            seq: 1,
            request_id: 0,
            msg: Some(gui_frame::Msg::PairingResult(PairingResult {
                outcome: PairingOutcome::Paired as i32,
                peer_name: "LAPTOP".into(),
                ceremony_id: attempt_id,
                error_code: "LINK_START".into(),
            })),
        }
    }

    for (label, attempt_id, accepted) in [
        ("legacy", Vec::new(), true),
        ("ceremony", vec![7; 16], true),
        ("short", vec![7; 15], false),
        ("long", vec![7; 17], false),
    ] {
        let (writer, reader) = duplex();
        let mut raw = Framed::ipc(writer);
        raw.send(&result(attempt_id)).await.unwrap();
        let mut gui = GuiLink::new(reader);
        match (gui.recv().await, accepted) {
            (Ok(frame), true) => {
                let Some(gui_frame::Msg::PairingResult(result)) = frame.msg else {
                    panic!("{label}: a PairingResult stays one");
                };
                assert!(!result.peer_name.is_empty());
            }
            (Err(IpcError::Protocol { .. }), false) => {}
            (Ok(_), false) => panic!("{label}: a broken ceremony id was accepted"),
            (Err(error), true) => panic!("{label}: a valid ceremony id was refused: {error}"),
            (Err(error), false) => {
                panic!("{label}: refused for the wrong reason: {error}")
            }
        }
    }
}
