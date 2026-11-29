//! Loopback pairing with the real TLS stack: one ceremony end to end, the pin on the
//! input channel, revoke, and the policy/ALPN invariant.
//!
//! Everything runs against `127.0.0.1` with identities and trust stores in temp
//! directories, so no user file is ever touched.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use geometry::NodeId;
use identity::{
    accept_one, bind, client_config, dial, open_window, pairing_client_config, server_config,
    trusted_client_config, trusted_server_config, IdentityPaths, NodeIdentity, PairError,
    TrustPolicy, TrustStore, LINK_ALPN,
};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

static COUNTER: AtomicU32 = AtomicU32::new(0);

const DIAL_TIMEOUT: Duration = Duration::from_secs(20);

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bifrost-identity-tls-{}-{}-{label}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temporary directory");
    dir
}

fn identity_at(root: &Path, name: &str) -> NodeIdentity {
    NodeIdentity::load_or_create(&IdentityPaths::rooted_at(root.join(name)))
        .expect("identity")
        .0
}

/// Attempts the input handshake and reports whether the peer refused us.
///
/// TLS 1.3 verifies the client certificate on the *server* side, so a refused client may
/// see either an immediate handshake error (the alert arrived in time) or a connection
/// that completes and is then torn down. Both are a refusal; what must never happen is
/// application data arriving.
async fn refused(
    address: std::net::SocketAddr,
    identity: &NodeIdentity,
    trust: &TrustStore,
) -> bool {
    use tokio::io::AsyncReadExt;

    let config = trusted_client_config(identity, trust).expect("client config");
    let connector = TlsConnector::from(Arc::new(config));
    let Ok(tcp) = TcpStream::connect(address).await else {
        return true;
    };
    let Ok(mut stream) = connector
        .connect(identity::server_name(address.ip()), tcp)
        .await
    else {
        return true;
    };

    // The stream exists, so the proof is that the peer hangs up without data.
    let mut byte = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut byte)).await {
        Ok(Ok(0)) | Ok(Err(_)) => true,
        Ok(Ok(_)) => false,
        Err(_) => false,
    }
}

async fn dial_input(
    address: std::net::SocketAddr,
    identity: &NodeIdentity,
    trust: &TrustStore,
) -> Result<(), std::io::Error> {
    let config = trusted_client_config(identity, trust).expect("client config");
    let connector = TlsConnector::from(Arc::new(config));
    let tcp = TcpStream::connect(address).await?;
    connector
        .connect(identity::server_name(address.ip()), tcp)
        .await
        .map(|_| ())
}

async fn accept_input_once(
    listener: &TcpListener,
    identity: &NodeIdentity,
    trust: &TrustStore,
) -> Result<(), std::io::Error> {
    let acceptor = TlsAcceptor::from(Arc::new(
        trusted_server_config(identity, trust).expect("server config"),
    ));
    let (tcp, _) = listener.accept().await?;
    acceptor.accept(tcp).await.map(|_| ())
}

#[tokio::test(flavor = "current_thread")]
async fn overlapping_dials_cancel_on_either_endpoint_and_newest_can_pair() {
    for cancel_opener in [false, true] {
        let root = temp_dir("overlapping");
        let a = identity_at(&root, "node-a");
        let b = identity_at(&root, "node-b");
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut window = open_window(0).unwrap();
        let (first_opener, first_dialer) = tokio::join!(
            accept_one(&listener, &a, &mut window, 0, 47901, "WORKSTATION"),
            dial(address, &b, DIAL_TIMEOUT, 47901, "LAPTOP"),
        );
        let mut first_opener = first_opener.unwrap();
        let mut first_dialer = first_dialer.unwrap();
        let (second_opener, second_dialer) = tokio::join!(
            accept_one(&listener, &a, &mut window, 1, 47901, "WORKSTATION"),
            dial(address, &b, DIAL_TIMEOUT, 47901, "LAPTOP"),
        );
        let mut second_opener = second_opener.unwrap();
        let mut second_dialer = second_dialer.unwrap();
        let (opener_answer, opener_decision) = tokio::sync::oneshot::channel();
        let (dialer_answer, dialer_decision) = tokio::sync::oneshot::channel();
        let (cancel, stale_answer) = if cancel_opener {
            (opener_answer, dialer_answer)
        } else {
            (dialer_answer, opener_answer)
        };
        cancel.send(false).unwrap();
        // The opposite endpoint has not answered: rejection must still arrive immediately.
        let (opener, dialer) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                first_opener.decide(opener_decision),
                first_dialer.decide(dialer_decision),
            )
        })
        .await
        .expect("cancellation does not wait for stale user input");
        assert!(matches!(opener, Err(identity::PairError::Rejected(_))));
        assert!(matches!(dialer, Err(identity::PairError::Rejected(_))));
        // An answer held by the old prompt can no longer enter either ceremony.
        assert!(stale_answer.send(true).is_err());
        let (opener_answer, opener_decision) = tokio::sync::oneshot::channel();
        let (dialer_answer, dialer_decision) = tokio::sync::oneshot::channel();
        opener_answer.send(true).unwrap();
        dialer_answer.send(true).unwrap();
        let (opener, dialer) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                second_opener.decide(opener_decision),
                second_dialer.decide(dialer_decision),
            )
        })
        .await
        .expect("the newest ceremony completes");
        assert_eq!(opener.unwrap().node_id, b.node_id());
        assert_eq!(dialer.unwrap().node_id, a.node_id());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_loopback_pairing_commits_on_both_sides_with_one_code() {
    let root = temp_dir("pair");
    let a = Arc::new(identity_at(&root, "node-a"));
    let b = identity_at(&root, "node-b");

    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("local address");

    let opener_identity = Arc::clone(&a);
    let opener = tokio::spawn(async move {
        let mut window = open_window(0).expect("window");
        accept_one(&listener, &opener_identity, &mut window, 0, 47901, "node-a")
            .await
            .expect("the opener's half of the ceremony")
    });

    let dialer = dial(address, &b, DIAL_TIMEOUT, 47901, "node-b")
        .await
        .expect("the dialer's half of the ceremony");
    let opener = opener.await.expect("the opener task");

    // Both sides derive the code from their own exporter, and they must agree.
    assert_eq!(opener.sas(), dialer.sas());
    assert_eq!(
        opener.sas_ceremony_version(),
        identity::sas::COMMITMENT_VERSION
    );
    assert_eq!(
        dialer.sas_ceremony_version(),
        identity::sas::COMMITMENT_VERSION
    );
    assert_eq!(opener.peer_node_id(), &b.node_id());
    assert_eq!(dialer.peer_node_id(), &a.node_id());
    // `PairHello.display_name` carries the *configured* name of the sender, which is the only
    // name a human on the other side ever sees: each side reads the name it was handed, not a
    // constant.
    assert_eq!(opener.peer_display_name(), "node-b");
    assert_eq!(dialer.peer_display_name(), "node-a");
    assert_eq!(
        opener.peer_fingerprint(),
        identity::fingerprint_grouped(&b.node_id())
    );
    assert_eq!(opener.state(), identity::PairingState::Comparing);

    // Both users approve; the decision exchange needs both halves at once.
    let (opener_paired, dialer_paired) = tokio::join!(opener.approve(), dialer.approve());
    let opener_paired = opener_paired.expect("the opener commits");
    let dialer_paired = dialer_paired.expect("the dialer commits");

    assert_eq!(opener_paired.node_id, b.node_id());
    assert_eq!(dialer_paired.node_id, a.node_id());
    assert_eq!(opener_paired.sas, dialer_paired.sas);
    assert_eq!(
        opener_paired.fingerprint,
        identity::fingerprint(&b.node_id())
    );

    // The record the caller persists makes the peer pinnable.
    let mut trust_a = TrustStore::new();
    trust_a.trust(opener_paired.trusted_peer(identity::now_unix_ms(), Some(address.to_string())));
    let mut trust_b = TrustStore::new();
    trust_b.trust(dialer_paired.trusted_peer(identity::now_unix_ms(), None));

    assert!(trust_a.is_trusted(&b.node_id()));
    assert!(trust_b.is_trusted(&a.node_id()));
    assert_eq!(trust_a.pinned(), [b.node_id()].into_iter().collect());

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "current_thread")]
async fn an_unpinned_peer_cannot_finish_the_input_handshake() {
    let root = temp_dir("unknown");
    let a = Arc::new(identity_at(&root, "node-a"));
    let b = identity_at(&root, "node-b");
    let c = identity_at(&root, "node-c");

    // `a` knows only `b`.
    let mut trust_a = TrustStore::new();
    trust_a.trust(identity::TrustedPeer::paired(
        b.node_id(),
        "node-b",
        None,
        1,
    ));
    let mut trust_b = TrustStore::new();
    trust_b.trust(identity::TrustedPeer::paired(
        a.node_id(),
        "node-a",
        None,
        1,
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server_identity = Arc::clone(&a);

    // The unknown peer is refused by the pin, before any application data.
    let server = {
        let listener = listener;
        let trust = trust_a.clone();
        tokio::spawn(async move { accept_input_once(&listener, &server_identity, &trust).await })
    };
    assert!(
        refused(address, &c, &TrustStore::new()).await,
        "an unknown peer must not get a usable connection"
    );
    assert!(
        server.await.expect("server task").is_err(),
        "the pinned server must refuse the handshake"
    );

    // The pinned peer does complete it, which proves the refusal was about the pin.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server = {
        let listener = listener;
        let identity = Arc::clone(&a);
        let trust = trust_a.clone();
        tokio::spawn(async move { accept_input_once(&listener, &identity, &trust).await })
    };
    dial_input(address, &b, &trust_b)
        .await
        .expect("a pinned peer must be accepted");
    server
        .await
        .expect("server task")
        .expect("the server side must also succeed");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "current_thread")]
async fn revoking_a_peer_makes_the_next_handshake_fail() {
    let root = temp_dir("revoke");
    let a = Arc::new(identity_at(&root, "node-a"));
    let b = identity_at(&root, "node-b");

    let mut trust_a = TrustStore::new();
    trust_a.trust(identity::TrustedPeer::paired(
        b.node_id(),
        "node-b",
        None,
        1,
    ));
    let mut trust_b = TrustStore::new();
    trust_b.trust(identity::TrustedPeer::paired(
        a.node_id(),
        "node-a",
        None,
        1,
    ));

    // First handshake: accepted.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server = {
        let listener = listener;
        let identity = Arc::clone(&a);
        let trust = trust_a.clone();
        tokio::spawn(async move { accept_input_once(&listener, &identity, &trust).await })
    };
    dial_input(address, &b, &trust_b).await.expect("accepted");
    server.await.expect("server task").expect("server side");

    // «Отзыв доверия ... запрещает reconnect»: the pin loses the peer, so the next
    // handshake cannot get past the verifier.
    assert!(trust_a.revoke(&b.node_id(), 2));
    assert!(trust_a.pinned().is_empty());

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server = {
        let listener = listener;
        let identity = Arc::clone(&a);
        let trust = trust_a.clone();
        tokio::spawn(async move { accept_input_once(&listener, &identity, &trust).await })
    };
    assert!(
        refused(address, &b, &trust_b).await,
        "a revoked peer must not get a usable connection"
    );
    assert!(
        server.await.expect("server task").is_err(),
        "the server must refuse a revoked peer"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "current_thread")]
async fn two_independent_sessions_do_not_agree_on_a_code() {
    let root = temp_dir("sessions");
    let a = Arc::new(identity_at(&root, "node-a"));
    let b = identity_at(&root, "node-b");

    let mut codes = Vec::new();
    for round in 0..2u64 {
        let listener = bind("127.0.0.1:0".parse().expect("address"))
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let opener_identity = Arc::clone(&a);
        let opener = tokio::spawn(async move {
            let mut window = open_window(round * 1_000).expect("window");
            accept_one(
                &listener,
                &opener_identity,
                &mut window,
                round * 1_000,
                47901,
                "node-a",
            )
            .await
            .expect("opener")
        });
        let dialer = dial(address, &b, DIAL_TIMEOUT, 47901, "node-b")
            .await
            .expect("dialer");
        let opener = opener.await.expect("task");
        assert_eq!(
            opener.sas(),
            dialer.sas(),
            "within one session the codes agree"
        );
        codes.push(dialer.sas());
    }

    // Different sessions (different exporter contexts) must not produce the same code;
    // a MITM would have to make two independent sessions collide.
    assert_ne!(codes[0], codes[1]);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_pairing_policy_and_the_pairing_channel_require_each_other() {
    let root = temp_dir("policy");
    let a = identity_at(&root, "node-a");
    let pair_alpn = [protocol::limits::ALPN_PAIR];

    // An unknown peer may only ever appear on the pairing channel.
    assert!(
        client_config(&a, TrustPolicy::Pairing, &LINK_ALPN).is_err(),
        "the pairing policy must not be usable on the input/clipboard channels"
    );
    assert!(
        server_config(&a, TrustPolicy::Pairing, &LINK_ALPN).is_err(),
        "and not on a server that speaks the runtime channels either"
    );

    // Conversely the pairing channel exists to meet an unknown peer, so a pinned policy
    // there would be a contradiction.
    let empty: BTreeSet<NodeId> = BTreeSet::new();
    assert!(client_config(&a, TrustPolicy::Pinned(empty.clone()), &pair_alpn).is_err());
    assert!(server_config(&a, TrustPolicy::Pinned(empty), &pair_alpn).is_err());

    // The two correct combinations are accepted.
    assert!(client_config(&a, TrustPolicy::Pairing, &pair_alpn).is_ok());
    assert!(pairing_client_config(&a).is_ok());
    assert!(identity::pairing_server_config(&a).is_ok());

    // A node that has paired with nobody can still build a runtime configuration; it will
    // simply refuse every peer at the handshake.
    assert!(trusted_client_config(&a, &TrustStore::new()).is_ok());
    assert!(trusted_server_config(&a, &TrustStore::new()).is_ok());

    let _ = std::fs::remove_dir_all(&root);
}

async fn legacy_read(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> protocol::wire::PairingEnvelope {
    use tokio::io::AsyncReadExt;
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix).await.expect("frame prefix");
    let length = u32::from_be_bytes(prefix) as usize;
    assert!((1..=protocol::limits::MAX_FRAME_PAIRING).contains(&length));
    let mut framed = vec![0; 4 + length];
    framed[..4].copy_from_slice(&prefix);
    stream
        .read_exact(&mut framed[4..])
        .await
        .expect("frame body");
    protocol::frame::decode_message(protocol::frame::Channel::Pairing, &framed)
        .expect("decode")
        .expect("frame")
}

async fn legacy_write(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    node: NodeId,
    attempt: Vec<u8>,
) {
    use tokio::io::AsyncWriteExt;
    let hello = protocol::wire::PairingEnvelope {
        seq: 1,
        major: protocol::limits::PROTOCOL_MAJOR,
        minor: protocol::limits::PROTOCOL_MINOR,
        attempt_id: attempt,
        payload: Some(protocol::wire::pairing_envelope::Payload::Hello(
            protocol::wire::PairHello {
                node_id: node.as_bytes().to_vec(),
                display_name: "WORKSTATION".into(),
                supports_sas: true,
                ..Default::default()
            },
        )),
    };
    let bytes =
        protocol::frame::encode_message(protocol::frame::Channel::Pairing, &hello).expect("encode");
    stream.write_all(&bytes).await.expect("write");
}

#[tokio::test]
async fn new_dialer_explicitly_negotiates_legacy_opener() {
    let root = temp_dir("legacy-opener");
    let a = identity_at(&root, "WORKSTATION");
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let opener = tokio::spawn(async move {
        let acceptor = TlsAcceptor::from(Arc::new(
            identity::pairing_server_config(&a).expect("config"),
        ));
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut stream = acceptor.accept(tcp).await.expect("TLS");
        let attempt = vec![1; 16];
        legacy_write(&mut stream, a.node_id(), attempt.clone()).await;
        let reply = legacy_read(&mut stream).await;
        let Some(protocol::wire::pairing_envelope::Payload::Hello(hello)) = reply.payload else {
            panic!("legacy Hello reply");
        };
        assert_eq!(hello.sas_ceremony_version, 0);
        assert!(hello.sas_commitment.is_empty());
        identity::SasCode::from_exporter_bytes(
            stream
                .get_ref()
                .1
                .export_keying_material([0; 4], identity::EXPORTER_LABEL, Some(&attempt))
                .expect("exporter"),
        )
    });
    let driver = dial(address, &b, DIAL_TIMEOUT, 47901, "LAPTOP")
        .await
        .expect("legacy fallback");
    assert_eq!(driver.sas_ceremony_version(), 0);
    assert_eq!(driver.sas(), opener.await.expect("opener"));
    drop(driver);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn new_opener_explicitly_negotiates_legacy_dialer() {
    let root = temp_dir("legacy-dialer");
    let a = identity_at(&root, "WORKSTATION");
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let opener = tokio::spawn(async move {
        let mut window = open_window(0).expect("window");
        accept_one(&listener, &a, &mut window, 0, 47901, "WORKSTATION")
            .await
            .expect("legacy fallback")
    });
    let connector = TlsConnector::from(Arc::new(pairing_client_config(&b).expect("config")));
    let tcp = TcpStream::connect(address).await.expect("connect");
    let mut stream = connector
        .connect(identity::server_name(address.ip()), tcp)
        .await
        .expect("TLS");
    let hello = legacy_read(&mut stream).await;
    let Some(protocol::wire::pairing_envelope::Payload::Hello(remote)) = &hello.payload else {
        panic!("new opener Hello");
    };
    assert_eq!(
        remote.sas_ceremony_version,
        identity::sas::COMMITMENT_VERSION
    );
    assert_eq!(remote.sas_commitment.len(), 32);
    legacy_write(&mut stream, b.node_id(), hello.attempt_id.clone()).await;
    let expected = identity::SasCode::from_exporter_bytes(
        stream
            .get_ref()
            .1
            .export_keying_material([0; 4], identity::EXPORTER_LABEL, Some(&hello.attempt_id))
            .expect("exporter"),
    );
    let driver = opener.await.expect("opener");
    assert_eq!(driver.sas_ceremony_version(), 0);
    assert_eq!(driver.sas(), expected);
    drop(driver);
    drop(stream);
    let _ = std::fs::remove_dir_all(root);
}

/// `dial`'s deadline covers configuration, TCP, TLS and the ceremony, so every stage below
/// is proven against the same bound.
const DIAL_BOUND: Duration = Duration::from_millis(100);

/// The dial's own deadline, far inside the external cutoff that would otherwise hang the
/// suite: `Elapsed` from the cutoff means the dial never bounded the stage under test.
async fn assert_dial_times_out(address: std::net::SocketAddr, identity: &NodeIdentity) {
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        dial(address, identity, DIAL_BOUND, 47901, "LAPTOP"),
    )
    .await
    .expect("dial must bound its own wait, not the caller's");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the dial returned only because the external cutoff fired"
    );
    match result {
        Err(PairError::Timeout) => {}
        Ok(_) => panic!("a stalled pairing cannot complete a ceremony"),
        Err(error) => panic!("a stalled pairing is the dial's timeout, got {error}"),
    }
}

/// A listener that accepts the TCP connection and never answers the TLS handshake used to
/// stall the dialer forever: the timeout only wrapped the ceremony. The bound must be
/// `dial`'s own and it must surface as `PairError::Timeout`; the outer cutoff below is only
/// a safety net that turns a missing bound into a failed test instead of a hung suite.
#[tokio::test(flavor = "current_thread")]
async fn dial_bounds_the_tls_handshake_inside_its_own_timeout() {
    let root = temp_dir("dial-stalled-tls");
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let silent = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        // Accept TCP, never answer TLS: the dialer must not wait for this.
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(tcp);
    });

    assert_dial_times_out(address, &b).await;
    silent.abort();
    let _ = std::fs::remove_dir_all(root);
}

/// A refused connection stays the real error; the dial deadline must not relabel it.
#[tokio::test(flavor = "current_thread")]
async fn dial_reports_a_refused_connection_instead_of_a_timeout() {
    let root = temp_dir("dial-refused");
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);

    match dial(address, &b, DIAL_TIMEOUT, 47901, "LAPTOP").await {
        Err(PairError::Io(_)) => {}
        Ok(_) => panic!("nothing is listening, so no ceremony can complete"),
        Err(error) => panic!("a refused connect is an I/O error, got {error}"),
    }
    let _ = std::fs::remove_dir_all(root);
}

/// Handshakes that never became a ceremony keep no slot and spend no attempt.
///
/// `PairingWindow::admit` counts `pending + attempts` against one budget, so a leaked
/// pending slot is a locked pairing window: three connect-and-close dialers would refuse
/// every later admission.
#[tokio::test(flavor = "current_thread")]
async fn failed_pairing_handshakes_release_the_window_slot() {
    let root = temp_dir("accept-pending");
    let a = Arc::new(identity_at(&root, "WORKSTATION"));
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let mut window = open_window(0).expect("window");

    for handshake in 1..=3 {
        let client = tokio::spawn(async move {
            // TCP only: the TLS handshake never starts.
            let stream = TcpStream::connect(address).await.expect("connect");
            drop(stream);
        });
        let result = accept_one(&listener, &a, &mut window, 0, 47901, "WORKSTATION").await;
        assert!(
            result.is_err(),
            "handshake {handshake} cannot become a ceremony"
        );
        client.await.expect("client task");
        assert_eq!(window.pending(), 0, "an abandoned handshake keeps no slot");
        assert_eq!(
            window.attempts(),
            0,
            "a failed TLS handshake is not an attempt"
        );
    }

    let (opener, dialer) = tokio::join!(
        accept_one(&listener, &a, &mut window, 0, 47901, "WORKSTATION"),
        dial(address, &b, DIAL_TIMEOUT, 47901, "LAPTOP"),
    );
    let opener = opener.expect("the window still admits a ceremony");
    let dialer = dialer.expect("the dialer's half of the ceremony");
    assert_eq!(opener.sas(), dialer.sas());
    assert_eq!(window.attempts(), 1, "a started ceremony is an attempt");
    assert_eq!(window.pending(), 0, "the concluded ceremony released it");
    let _ = std::fs::remove_dir_all(root);
}

/// A cancelled accept (the caller dropped the future) releases the slot it admitted.
#[tokio::test(flavor = "current_thread")]
async fn a_cancelled_accept_releases_the_pending_slot() {
    let root = temp_dir("accept-cancelled");
    let a = Arc::new(identity_at(&root, "WORKSTATION"));
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let mut window = open_window(0).expect("window");

    let cancelled = tokio::time::timeout(
        Duration::from_millis(50),
        accept_one(&listener, &a, &mut window, 0, 47901, "WORKSTATION"),
    )
    .await;
    assert!(cancelled.is_err(), "no dialer connects inside the cutoff");
    assert_eq!(window.pending(), 0, "the dropped accept released its slot");
    assert_eq!(window.attempts(), 0);

    let (opener, dialer) = tokio::join!(
        accept_one(&listener, &a, &mut window, 0, 47901, "WORKSTATION"),
        dial(address, &b, DIAL_TIMEOUT, 47901, "LAPTOP"),
    );
    let opener = opener.expect("the window still admits a ceremony");
    let dialer = dialer.expect("the dialer's half of the ceremony");
    assert_eq!(opener.sas(), dialer.sas());
    let _ = std::fs::remove_dir_all(root);
}

/// A `PairHello` advertising the commitment ceremony, so the next thing the dialer expects
/// is a Reveal.
fn commitment_hello(node: NodeId, attempt_id: Vec<u8>) -> protocol::wire::PairingEnvelope {
    protocol::wire::PairingEnvelope {
        seq: 1,
        major: protocol::limits::PROTOCOL_MAJOR,
        minor: protocol::limits::PROTOCOL_MINOR,
        attempt_id,
        payload: Some(protocol::wire::pairing_envelope::Payload::Hello(
            protocol::wire::PairHello {
                node_id: node.as_bytes().to_vec(),
                display_name: "WORKSTATION".into(),
                supports_sas: true,
                sas_ceremony_version: identity::sas::COMMITMENT_VERSION,
                sas_commitment: vec![9; 32],
                ..Default::default()
            },
        )),
    }
}

async fn write_object(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    envelope: &protocol::wire::PairingEnvelope,
) {
    use tokio::io::AsyncWriteExt;
    let bytes = protocol::frame::encode_message(protocol::frame::Channel::Pairing, envelope)
        .expect("encode");
    stream.write_all(&bytes).await.expect("write pairing frame");
}

/// The opener completed TLS and then said nothing: the dial must still end on its own bound.
#[tokio::test(flavor = "current_thread")]
async fn dial_bounds_a_silent_opener_after_a_successful_tls_handshake() {
    let root = temp_dir("dial-stalled-hello");
    let a = Arc::new(identity_at(&root, "WORKSTATION"));
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let silent = tokio::spawn(async move {
        let acceptor = TlsAcceptor::from(Arc::new(
            identity::pairing_server_config(&a).expect("config"),
        ));
        let (tcp, _) = listener.accept().await.expect("accept");
        let stream = acceptor.accept(tcp).await.expect("TLS");
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(stream);
    });

    assert_dial_times_out(address, &b).await;
    silent.abort();
    let _ = std::fs::remove_dir_all(root);
}

/// The opener promoted the commitment ceremony and then never sent its Reveal.
#[tokio::test(flavor = "current_thread")]
async fn dial_bounds_a_silent_opener_between_hello_and_reveal() {
    let root = temp_dir("dial-stalled-reveal");
    let a = Arc::new(identity_at(&root, "WORKSTATION"));
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let silent = tokio::spawn(async move {
        let acceptor = TlsAcceptor::from(Arc::new(
            identity::pairing_server_config(&a).expect("config"),
        ));
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut stream = acceptor.accept(tcp).await.expect("TLS");
        write_object(&mut stream, &commitment_hello(a.node_id(), vec![5; 16])).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(stream);
    });

    assert_dial_times_out(address, &b).await;
    silent.abort();
    let _ = std::fs::remove_dir_all(root);
}

/// One dialer that completes TLS, sends its `PairHello`, and then waits for a Reveal that
/// never comes. `begun` fires once the opener's own Hello arrived, which proves the opener
/// is inside the ceremony rather than merely admitted.
async fn stalled_dialer(
    address: std::net::SocketAddr,
    identity: Arc<NodeIdentity>,
    attempt: [u8; 16],
    begun: tokio::sync::oneshot::Sender<()>,
) {
    let connector = TlsConnector::from(Arc::new(
        pairing_client_config(&identity).expect("client config"),
    ));
    let tcp = TcpStream::connect(address).await.expect("connect");
    let mut stream = connector
        .connect(identity::server_name(address.ip()), tcp)
        .await
        .expect("TLS");
    write_object(
        &mut stream,
        &commitment_hello(identity.node_id(), attempt.to_vec()),
    )
    .await;
    let _ = legacy_read(&mut stream).await;
    let _ = begun.send(());
    tokio::time::sleep(Duration::from_secs(30)).await;
}

/// A ceremony that has begun is an attempt even when its caller drops the future: the
/// window budget (`pending + attempts`) must stay bounded, not hand slots back mid-ceremony.
#[tokio::test(flavor = "current_thread")]
async fn cancelling_a_running_ceremony_spends_its_attempt() {
    let root = temp_dir("accept-ceremony-cancel");
    let a = Arc::new(identity_at(&root, "WORKSTATION"));
    let b = Arc::new(identity_at(&root, "LAPTOP"));
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let mut window = open_window(0).expect("window");
    let attempt = *window.attempt_id();

    for spent in 1..=3 {
        let (begun, begun_rx) = tokio::sync::oneshot::channel::<()>();
        let (cancel, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let dialer = {
            let b = Arc::clone(&b);
            tokio::spawn(async move { stalled_dialer(address, b, attempt, begun).await })
        };
        tokio::spawn(async move {
            let _ = begun_rx.await;
            let _ = cancel.send(());
        });

        let accepted = tokio::select! {
            result = accept_one(&listener, &a, &mut window, 0, 47901, "WORKSTATION") => Some(result),
            _ = cancel_rx => None,
        };
        assert!(
            accepted.is_none(),
            "the ceremony was cancelled, not completed"
        );
        dialer.abort();
        assert_eq!(
            window.pending(),
            0,
            "the cancelled ceremony released its pending slot"
        );
        assert_eq!(
            window.attempts(),
            spent,
            "a begun ceremony is spent even when cancelled"
        );
    }
    assert!(
        window.admit(0).is_err(),
        "three begun ceremonies use the window's budget"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// A `PairDecision` envelope with the given sequence, attempt and major version.
fn decision_object(
    seq: u64,
    attempt_id: &[u8],
    major: u32,
    addressee: NodeId,
) -> protocol::wire::PairingEnvelope {
    protocol::wire::PairingEnvelope {
        seq,
        attempt_id: attempt_id.to_vec(),
        major,
        minor: protocol::limits::PROTOCOL_MINOR,
        payload: Some(protocol::wire::pairing_envelope::Payload::Decision(
            protocol::wire::PairDecision {
                approved: true,
                peer_node_id: addressee.as_bytes().to_vec(),
            },
        )),
    }
}

/// One real opener approval against a hand-driven dialer.
///
/// The dialer sets the opener up through the legacy Hello exchange (`legacy_write`), waits
/// for the opener's own `PairDecision`, and then answers with `answer` instead of a valid
/// decision. `answer` is the only variable: a valid one must complete the ceremony, a
/// forged one must be refused before the caller could persist any trust.
async fn approve_against(
    listener: &TcpListener,
    address: std::net::SocketAddr,
    opener: &NodeIdentity,
    dialer: &NodeIdentity,
    answer: impl FnOnce(Vec<u8>) -> protocol::wire::PairingEnvelope,
) -> Result<identity::PairedPeer, PairError> {
    let mut window = open_window(0).expect("window");
    let opener_half = async {
        let driver = accept_one(listener, opener, &mut window, 0, 47901, "WORKSTATION").await?;
        driver.approve().await
    };
    let dialer_half = async {
        let connector = TlsConnector::from(Arc::new(
            pairing_client_config(dialer).expect("client config"),
        ));
        let tcp = TcpStream::connect(address).await.expect("connect");
        let mut stream = connector
            .connect(identity::server_name(address.ip()), tcp)
            .await
            .expect("TLS");
        // The opener sends its Hello first; replying with a legacy Hello reaches `Comparing`
        // without the commitment ceremony, which none of these cases exercise.
        let hello = legacy_read(&mut stream).await;
        legacy_write(&mut stream, dialer.node_id(), hello.attempt_id.clone()).await;
        let _opener_decision = legacy_read(&mut stream).await;
        write_object(&mut stream, &answer(hello.attempt_id)).await;
    };
    let (opener_result, ()) = tokio::join!(opener_half, dialer_half);
    opener_result
}

/// The decision the deployed ceremony writes — `seq = 1`, its own attempt, this node as the
/// addressee — completes a real approval. This is the control: the fixture can succeed, so
/// the refusals below are the guard and not a broken ceremony.
#[tokio::test(flavor = "current_thread")]
async fn the_shipped_decision_shape_completes_a_real_approval() {
    let root = temp_dir("decision-control");
    let a = identity_at(&root, "WORKSTATION");
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let paired = approve_against(&listener, address, &a, &b, |attempt| {
        decision_object(1, &attempt, protocol::limits::PROTOCOL_MAJOR, a.node_id())
    })
    .await
    .expect("the deployed decision shape is accepted");
    assert_eq!(paired.node_id, b.node_id());
    let _ = std::fs::remove_dir_all(root);
}

/// A decision whose envelope does not belong to this ceremony never reaches the FSM, so no
/// caller can commit trust on it.
#[tokio::test(flavor = "current_thread")]
async fn a_decision_outside_the_ceremony_is_refused_before_trust() {
    let root = temp_dir("decision-forged");
    let a = identity_at(&root, "WORKSTATION");
    let b = identity_at(&root, "LAPTOP");
    for case in [
        "reveal-sequence",
        "zero-sequence",
        "foreign-attempt",
        "wrong-major",
    ] {
        let listener = bind("127.0.0.1:0".parse().expect("address"))
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let result = approve_against(&listener, address, &a, &b, |attempt| match case {
            // The Reveal's sequence number is not a decision.
            "reveal-sequence" => {
                decision_object(2, &attempt, protocol::limits::PROTOCOL_MAJOR, a.node_id())
            }
            "zero-sequence" => {
                decision_object(0, &attempt, protocol::limits::PROTOCOL_MAJOR, a.node_id())
            }
            "foreign-attempt" => {
                let mut foreign = attempt;
                foreign[0] ^= 1;
                decision_object(1, &foreign, protocol::limits::PROTOCOL_MAJOR, a.node_id())
            }
            "wrong-major" => decision_object(
                1,
                &attempt,
                protocol::limits::PROTOCOL_MAJOR + 1,
                a.node_id(),
            ),
            other => panic!("unknown case {other}"),
        })
        .await;
        match result {
            Err(PairError::Protocol(_)) => {}
            Ok(_) => panic!("{case}: a forged decision was accepted"),
            Err(error) => panic!("{case}: expected a protocol refusal, got {error}"),
        }
    }
    let _ = std::fs::remove_dir_all(root);
}

/// A Decision sent where the reply Hello belongs is refused by the ceremony's phase check.
#[tokio::test(flavor = "current_thread")]
async fn a_decision_before_the_hello_is_refused() {
    let root = temp_dir("decision-phase");
    let a = identity_at(&root, "WORKSTATION");
    let b = identity_at(&root, "LAPTOP");
    let listener = bind("127.0.0.1:0".parse().expect("address"))
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let mut window = open_window(0).expect("window");
    let opener_half =
        async { accept_one(&listener, &a, &mut window, 0, 47901, "WORKSTATION").await };
    let dialer_half = async {
        let connector =
            TlsConnector::from(Arc::new(pairing_client_config(&b).expect("client config")));
        let tcp = TcpStream::connect(address).await.expect("connect");
        let mut stream = connector
            .connect(identity::server_name(address.ip()), tcp)
            .await
            .expect("TLS");
        let hello = legacy_read(&mut stream).await;
        write_object(
            &mut stream,
            &decision_object(
                1,
                &hello.attempt_id,
                protocol::limits::PROTOCOL_MAJOR,
                a.node_id(),
            ),
        )
        .await;
    };
    let (result, ()) = tokio::join!(opener_half, dialer_half);
    match result {
        Err(PairError::Protocol(_)) => {}
        Ok(_) => panic!("a Decision cannot stand in for the reply Hello"),
        Err(error) => panic!("expected a protocol refusal, got {error}"),
    }
    let _ = std::fs::remove_dir_all(root);
}
