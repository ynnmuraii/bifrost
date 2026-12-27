//! One real `Session` for sibling tests.
//!
//! This is the production wiring — real `LinkManager`, real local IPC endpoints, the dry
//! supervisor, real stores on an isolated temporary root — with no replacement of the
//! interfaces the session uses. It exists so a test can drive the *actual* loop methods
//! (`on_pairing_event`, `on_clipboard_route`, ...) and observe the frames a GUI would see.
//!
//! # Using it from a sibling test
//!
//! ```ignore
//! // `build`/`build_live` own nothing: a layout edit has no coordinator and is queued.
//! // `build_coordinator` restores a valid local ownership pair, so the edit is applied.
//! let mut fixture = super::test_support::build_coordinator("pairing").await;
//! // Forget a peer first, so the durable pairing has a tombstone to clear.
//! crate::topology::forget_node(&mut fixture.session.layout, peer);
//! let (ceremony_id, _answer) = fixture.session.pairing.begin();
//! fixture
//!     .session
//!     .on_pairing_event(pairing::Event::Finished {
//!         ceremony_id,
//!         outcome: pairing::Outcome::Paired(Box::new(peer_record)),
//!     })
//!     .await;
//! // The manager's request channel is closed by `build_coordinator`, so a durable pairing
//! // reports `Paired` with `LINK_START`; the trust file is readable at `fixture.trust_path()`.
//! // The rejoin is applied through the canonical install path, so the applied revision and
//! // its author come from there — the test reads them back, it does not restore them.
//! fixture.close().await;
//! ```
//!
//! Cleanup is the fixture's: `close().await` stops the workers and removes the temporary
//! root, and `Drop` repeats the stop without the await for a test that panics first.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use identity::{IdentityPaths, NodeIdentity, TrustStore};
use protocol::wire;
use tokio::sync::{broadcast, mpsc};

use super::Session;
use crate::ids;
use crate::layout_store::LayoutStore;
use crate::ownership_store::OwnershipStore;

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A real session and the handles a test needs beside it.
pub(super) struct SessionFixture {
    /// The loop itself.
    pub(super) session: Session,
    /// The isolated root; teardown removes it.
    pub(super) root: PathBuf,
    /// This node's identity, for building peers and expected fingerprints.
    pub(super) identity: Arc<NodeIdentity>,
    /// The link manager, running for [`build_live`] and closed for [`build`].
    pub(super) manager: Arc<transport::LinkManager>,
    /// Pushed GUI frames, subscribed before the first event is published.
    pub(super) events: broadcast::Receiver<crate::gui::Outgoing>,
    /// The running manager, when the fixture was built with one.
    manager_task: Option<tokio::task::JoinHandle<()>>,
    /// Whether [`SessionFixture::close`] already drained and removed the root.
    closed: bool,
}

impl SessionFixture {
    /// Where the durable trust store lives.
    pub(super) fn trust_path(&self) -> PathBuf {
        self.session.paths.trust_file()
    }

    /// Stops the session's workers before the temporary root disappears.
    ///
    /// A test that built a fixture must call this and await it: the persistence worker is
    /// shut down and the manager task is aborted **and awaited**, so nothing is still running
    /// when the root is removed. Every spawn the fixture made is reaped here.
    pub(super) async fn close(mut self) {
        let _ = self.session.persistence.shutdown();
        if let Some(task) = self.manager_task.take() {
            task.abort();
            // A panicking task still ends the same job: reap it, never leave it running.
            let _ = task.await;
        }
        let _ = std::fs::remove_dir_all(&self.root);
        self.closed = true;
    }

    /// Drop cannot await; it stops the worker and aborts the manager task so a panicking
    /// test leaves no process touching a deleted directory. Tests that need the task really
    /// reaped must call [`SessionFixture::close`].
    fn cleanup(&mut self) {
        if self.closed {
            return;
        }
        // A failed write during teardown is not the test's subject; the worker still stops.
        let _ = self.session.persistence.shutdown();
        if let Some(task) = self.manager_task.take() {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(&self.root);
        self.closed = true;
    }

    /// Reload the trust store from disk, exactly as a restart would.
    pub(super) fn reload_trust(&self) -> TrustStore {
        match TrustStore::load(&self.trust_path()) {
            Ok(identity::atomic::LoadResult::Loaded(store))
            | Ok(identity::atomic::LoadResult::Recovered { value: store, .. }) => store,
            other => panic!("a committed trust store must load: {other:?}"),
        }
    }
}

impl Drop for SessionFixture {
    /// Drains the persistence worker before the root goes, even when a test panics before
    /// calling [`SessionFixture::close`]; the guard makes the two paths shut down once.
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Builds one real session on a fresh temporary root.
///
/// The manager's `run` future is polled once and dropped, which takes its message receiver
/// with it: from then on `LinkManager::add_peer` fails, which is how a test observes the
/// "durable trust committed, link did not start" path without a network fault.
pub(super) async fn build(label: &str) -> SessionFixture {
    build_inner(label, false, false, None).await
}

/// Builds one real session whose link manager keeps running.
///
/// Provided for sibling tests that need a live manager (a trusted link, `add_peer`
/// succeeding); [`build`] is the closed-channel variant that makes `add_peer` fail.
pub(super) async fn build_live(label: &str) -> SessionFixture {
    build_inner(label, true, false, None).await
}

/// A fixture that restores a valid local ownership pair, so it is the layout coordinator.
///
/// The pair comes from the same configuration it writes before the session starts — the
/// restart path — never from a claim and never from an invented capability.
pub(super) async fn build_coordinator(label: &str) -> SessionFixture {
    build_inner(label, false, true, None).await
}

/// The coordinator with a running link manager.
///
/// Use it when a test needs both a valid local ownership pair and live peers: the layout
/// edit is applied as the coordinator, and `LinkManager::add_peer`/`handle` work because the
/// manager task keeps running.
pub(super) async fn build_live_coordinator(label: &str) -> SessionFixture {
    build_inner(label, true, true, None).await
}

/// One pinned inbound peer and no outgoing dial. A persistence test must
/// observe the same authenticated channel before and after the write.
pub(super) async fn listening_coordinator(label: &str, peer: &NodeIdentity) -> SessionFixture {
    build_inner(label, true, true, Some(peer)).await
}

async fn build_inner(
    label: &str,
    live_manager: bool,
    owner: bool,
    peer: Option<&NodeIdentity>,
) -> SessionFixture {
    let root = std::env::temp_dir().join(format!(
        "bifrost-session-fixture-{}-{}-{label}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("temporary root");
    let paths = config::Paths::new(
        root.join("config"),
        root.join("data"),
        root.join("state"),
        Some(root.join("run")),
    );

    let identity_paths = IdentityPaths {
        data_dir: paths.data_dir().to_path_buf(),
        key_file: paths.identity_file(),
        trust_file: paths.trust_file(),
    };
    let identity = Arc::new(
        NodeIdentity::load_or_create(&identity_paths)
            .expect("an identity on the temporary root")
            .0,
    );
    let node_id = identity.node_id();
    let mut trust = TrustStore::new();
    if let Some(peer) = peer {
        trust.trust(identity::TrustedPeer::paired(
            peer.node_id(),
            "LAPTOP",
            None,
            0,
        ));
    }

    let mut config = config::Config::default();
    config.node.display_name = "WORKSTATION".to_owned();
    config.network.listen_address = "127.0.0.1".to_owned();
    config.network.port_input = 47901;
    config.network.port_clipboard = 47902;
    // The fixture resumes an existing local ownership pair, the same persisted state a
    // restarted coordinator has. Nothing here invents a capture capability or weakens the
    // claim policy: the FSM restores what the configuration already says.
    if owner {
        config.workspace.owner_claim_serial = 1;
        config.workspace.owner_node_id = identity::fingerprint(&node_id);
    } else {
        config.workspace.owner_claim_serial = 0;
        config.workspace.owner_node_id = String::new();
    }

    let capabilities = platform_probe::Capabilities {
        capture: false,
        inject: false,
        absolute_pointer: false,
        physical_hid_keys: false,
        text_clipboard: false,
        image_clipboard: false,
        native_repeat: false,
        software_repeat: false,
        receiver_takeover: false,
        displays_changed: false,
        emergency_hotkey: false,
    };
    let fsm_capabilities = focus_router::Capabilities::default();
    let listen: SocketAddr = "127.0.0.1:0".parse().expect("a loopback listen address");

    let local_hello = crate::routing::hello(
        node_id,
        config.node.display_name.as_str(),
        false,
        capabilities,
        wire::SessionKind::X11,
        crate::routing::Gossip::default(),
    );
    let pairing_gate = transport::PairingGate::closed();
    let (manager, link_events) = transport::LinkManager::new(transport::ManagerConfig {
        identity: Arc::clone(&identity),
        trust: trust.clone(),
        local_hello: local_hello.clone(),
        listen,
        peers: Vec::new(),
        max_members: 3,
        queue_capacity: 64,
        liveness: transport::LinkLiveness {
            ping_ms: 1_000,
            offline_ms: 3_000,
        },
        backoff: transport::BackoffBounds::default(),
        pairing: pairing_gate.clone(),
    })
    .expect("the link manager builds without sockets");
    manager
        .load_pending_unpairs(&paths.state_dir().join("pending-unpairs.toml"))
        .await
        .expect("an empty pending-unpair queue");
    let manager = Arc::new(manager);
    let manager_task = if live_manager {
        let runner = Arc::clone(&manager);
        Some(tokio::spawn(async move {
            let _ = runner.run().await;
        }))
    } else {
        // Poll `run` once and drop it: the receiver goes with it, so `add_peer` fails later.
        let _ = tokio::time::timeout(Duration::from_millis(1), manager.run()).await;
        None
    };

    let (_clipboard_tx, clipboard_events) = mpsc::channel(1);
    let private_root = crate::private_root(&paths)
        .expect("private root")
        .to_path_buf();
    let ctl_endpoint = crate::ctl::endpoint(&private_root).expect("ctl endpoint");
    let ctl_server = crate::ctl::Server::bind(&ctl_endpoint).expect("the control endpoint binds");
    let gui_endpoint = ipc::transport::gui_endpoint(&paths).expect("GUI endpoint");
    let gui_server = crate::gui::Server::bind(&gui_endpoint).expect("the GUI endpoint binds");

    let supervisor = crate::agent::Supervisor::new(
        PathBuf::from("bifrost-dry"),
        private_root.clone(),
        private_root,
        paths.logs_dir(),
        true,
        0,
        true,
        true,
        false,
        config.input.hotkeys.emergency_release.clone(),
        protocol::ipc::BackendKind::Auto,
        false,
        config.timing.agent_core_silence_ms,
        crate::portal::PortalGrants::load(paths.portal_restore_file()),
        crate::agent::TakeoverSettings {
            detection: protocol::ipc::TakeoverDetection::Off,
            threshold_px: 0,
        },
        protocol::ipc::RepeatMode::ReceiverSoftware,
    )
    .with_appearance(config.appearance);

    // A validator-valid topology document: one display for this node. Without a display or a
    // link the rejoin document would be refused as an empty topology, which is a property of
    // the fixture, not of the pairing.
    config.topology.displays.push(config::DisplayConfig {
        node: "self".to_owned(),
        id: "fixture-panel".to_owned(),
        logical: [0.0, 0.0, 1920.0, 1080.0],
        primary: true,
    });
    // A real configuration file on the temporary root: the persistence worker and the
    // ownership store then have something valid to write to, as a restarted core does.
    config
        .save(paths.config_file())
        .expect("a valid configuration for the temporary root");

    let router = crate::ids::Router::new(
        node_id,
        focus_router::Timing {
            prepare_timeout_ms: u64::from(config.timing.prepare_timeout_ms),
            lease_ttl_ms: u64::from(config.timing.lease_ttl_ms),
            claim_grant_timeout_ms: u64::from(config.workspace.claim_grant_timeout_ms),
        },
        ids::RandomIds::new().expect("system entropy"),
        fsm_capabilities,
    );
    let router = if owner {
        router.with_persisted_ownership(1, Some((1, node_id)))
    } else {
        router
    };

    let session = Session::new(
        router,
        Arc::clone(&manager),
        link_events,
        supervisor,
        ctl_server,
        node_id,
        local_hello,
        "platform-x11".to_owned(),
        trust,
        config.topology.clone(),
        config.input.pointer_gain,
        f64::from(config.input.edge_hysteresis_px),
        OwnershipStore::new(paths.config_file(), &config),
        LayoutStore::new(paths.config_file(), &config, node_id),
        None,
        clipboard_events,
        crate::clipboard::Settings::from_config(&config.clipboard),
        SocketAddr::new(listen.ip(), config.network.port_clipboard),
        gui_server,
        Arc::clone(&identity),
        paths,
        listen,
        config.node.display_name.clone(),
        config.input.hotkeys.emergency_release.clone(),
        capabilities,
        false,
        pairing_gate,
    );
    // Ownership comes from the persisted pair, never from a faked capability or a weakened
    // claim policy: an owning fixture resumes it, a follower has none.
    assert_eq!(
        session.router.ownership().is_owner(),
        owner,
        "the restored ownership matches the fixture's role"
    );
    let events = session.gui_events.subscribe();
    SessionFixture {
        session,
        root,
        identity,
        manager,
        events,
        manager_task,
        closed: false,
    }
}
