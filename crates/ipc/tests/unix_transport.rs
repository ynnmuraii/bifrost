#![cfg(unix)]
//! Unix transport: owner-only directory and socket modes, `SO_PEERCRED` as the
//! identity check, stale-socket handling and the `socketpair` of the agent
//! channel.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ipc::peer::{CredentialSource, SameUser};
use ipc::transport::{self, Endpoint};
use ipc::{AgentLink, IpcError};
use protocol::ipc::{agent_frame, AgentAttach, AgentMode, Ping, Pong};

static NEXT: AtomicU64 = AtomicU64::new(1);

/// A socket in its own directory, removed when the test ends.
struct TempSocket {
    dir: PathBuf,
    endpoint: Endpoint,
}

impl TempSocket {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "bifrost-ipc-test-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        Self {
            endpoint: Endpoint::socket(dir.join("gui.sock")),
            dir,
        }
    }
}

impl Drop for TempSocket {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .permissions()
        .mode()
        & 0o777
}

#[tokio::test]
async fn the_socket_and_its_directory_are_owner_only() {
    let temp = TempSocket::new("modes");
    assert!(!temp.dir.exists());

    let listener = transport::listen(&temp.endpoint).expect("binding");
    assert_eq!(mode(&temp.dir), 0o700, "the runtime directory must be 0700");
    assert_eq!(mode(temp.endpoint.path()), 0o600, "the socket must be 0600");
    assert_eq!(
        listener.socket_mode().expect("mode"),
        0o600,
        "GuiListener must report the same mode it set"
    );
}

#[tokio::test]
async fn an_owned_runtime_directory_is_repaired_and_listener_drop_removes_socket() {
    let temp = TempSocket::new("repair");
    fs::create_dir(&temp.dir).expect("directory");
    fs::set_permissions(&temp.dir, fs::Permissions::from_mode(0o755)).expect("mode");
    let listener = transport::listen(&temp.endpoint).expect("binding");
    assert_eq!(mode(&temp.dir), 0o700);
    drop(listener);
    assert!(!temp.endpoint.path().exists());
}

#[tokio::test]
async fn a_symlink_runtime_directory_is_rejected() {
    let temp = TempSocket::new("symlink");
    let target = TempSocket::new("symlink-target");
    fs::create_dir(&target.dir).expect("target");
    std::os::unix::fs::symlink(&target.dir, &temp.dir).expect("symlink");
    assert!(transport::listen(&temp.endpoint).is_err());
}

#[tokio::test]
async fn a_runtime_directory_owned_by_another_uid_is_rejected() {
    let temp = TempSocket::new("foreign-owner");
    fs::create_dir(&temp.dir).expect("directory");
    fs::set_permissions(&temp.dir, fs::Permissions::from_mode(0o755)).expect("mode");
    let uid = ipc::peer::current_uid().expect("uid");
    if uid != 0 {
        return; // Changing ownership requires root; the Linux Docker gate runs as root.
    }
    std::os::unix::fs::chown(&temp.dir, Some(1), None).expect("chown");
    assert!(transport::listen(&temp.endpoint).is_err());
    assert_eq!(mode(&temp.dir), 0o755, "foreign permissions are untouched");
}

#[tokio::test]
async fn a_live_socket_is_reported_and_a_stale_one_is_replaced() {
    let temp = TempSocket::new("stale");
    let listener = transport::listen(&temp.endpoint).expect("first bind");

    // A second core must not steal a live socket.
    let error = transport::listen(&temp.endpoint).unwrap_err();
    assert!(
        matches!(error, IpcError::AlreadyRunning { .. }),
        "{error:?}"
    );

    // Simulate a crash: a raw listener leaves a stale path, unlike orderly Drop.
    drop(listener);
    drop(std::os::unix::net::UnixListener::bind(temp.endpoint.path()).expect("crash fixture"));
    let listener = transport::listen(&temp.endpoint).expect("stale socket replaced");
    assert_eq!(listener.socket_mode().expect("mode"), 0o600);
}

#[tokio::test]
async fn so_peercred_is_the_check_and_it_reports_the_real_uid() {
    let temp = TempSocket::new("peercred");
    let uid = ipc::peer::current_uid().expect("unix uid");
    let mut listener = transport::listen(&temp.endpoint).expect("binding");

    // A peer check for somebody else must refuse the connection and say who it
    // actually saw.
    let connecting = tokio::spawn({
        let endpoint = temp.endpoint.clone();
        async move { transport::connect(&endpoint).await }
    });
    let error = listener
        .accept(&SameUser::for_uid(uid.wrapping_add(1)))
        .await
        .unwrap_err();
    match error {
        IpcError::PeerRejected(rejected) => {
            assert_eq!(rejected.peer.source, CredentialSource::PeerCred);
            assert_eq!(rejected.peer.uid, Some(uid));
            assert!(
                rejected.expected.contains(&uid.wrapping_add(1).to_string()),
                "{}",
                rejected.expected
            );
        }
        other => panic!("expected a peer rejection, got {other:?}"),
    }
    assert!(connecting.await.expect("client task").is_ok());

    // The real owner is served, and the accepted stream carries the channel.
    let connecting = tokio::spawn({
        let endpoint = temp.endpoint.clone();
        async move {
            let stream = transport::connect(&endpoint).await?;
            let mut link = AgentLink::new(stream, 0, 3);
            link.attach(AgentAttach {
                core_silence_ms: 250,
                ..Default::default()
            })
            .await?;
            Ok::<(), IpcError>(())
        }
    });
    let stream = listener.accept(&SameUser::current()).await.expect("accept");
    let mut link = AgentLink::new(stream, 0, 3);
    let frame = link.recv().await.expect("AgentAttach");
    let attach =
        ipc::agent::expect_attach(frame.msg.as_ref().expect("payload")).expect("attach payload");
    assert_eq!(attach.core_silence_ms, 250);
    assert_eq!(frame.seq, 1);
    connecting
        .await
        .expect("client task")
        .expect("client sends");
}

#[tokio::test]
async fn the_agent_pair_is_a_connected_socketpair() {
    let (core, agent) = transport::agent_pair().await.expect("agent pair");
    let mut core = AgentLink::new(core, 0, 3);
    let mut agent = AgentLink::new(agent, 0, 3);

    core.send(agent_frame::Msg::Ping(Ping { nonce: 4 }))
        .await
        .expect("Ping");
    let frame = agent.recv().await.expect("Ping frame");
    assert_eq!(frame.seq, 1);
    assert!(matches!(frame.msg, Some(agent_frame::Msg::Ping(ping)) if ping.nonce == 4));

    agent
        .send(agent_frame::Msg::Pong(Pong { nonce: 4 }))
        .await
        .expect("Pong");
    assert_eq!(core.recv().await.expect("Pong frame").seq, 1);
}

/// The `socketpair` of the agent channel is inherited, never connected to, so
/// there is no peer to authenticate; what it must carry is the channel itself,
/// including the `RECOVERY` rule of rule 7.
#[tokio::test]
async fn recovery_mode_over_a_live_agent_pair() {
    let (core, agent) = transport::agent_pair().await.expect("agent pair");
    let mut core = AgentLink::new(core, 0, 3);
    let mut agent = AgentLink::new(agent, 0, 3);

    core.attach(AgentAttach {
        launch_token: vec![1u8; ipc::agent::LAUNCH_TOKEN_LEN],
        mode: AgentMode::Recovery as i32,
        core_silence_ms: 200,
        ..Default::default()
    })
    .await
    .expect("Attach");

    let frame = agent.recv().await.expect("Attach frame");
    let attach = ipc::agent::expect_attach(frame.msg.as_ref().expect("payload")).expect("attach");
    assert_eq!(attach.mode, AgentMode::Recovery as i32);
    assert_eq!(attach.core_silence_ms, 200);
    // Rule 7 over a live channel, not just as a predicate.
    let capture = agent_frame::Msg::BeginCapture(protocol::ipc::BeginCapture::default());
    assert!(!ipc::agent::mode_allows(attach.mode, &capture));
    assert!(ipc::agent::mode_allows(
        attach.mode,
        &agent_frame::Msg::ReleaseKeys(protocol::ipc::ReleaseKeys::default())
    ));
}

/// A cancelled `accept` must keep a client that connects while it was pending.
///
/// Windows needed `PendingInstance` for exactly this (`ipc::transport::windows.rs`, «# Cancel
/// safety»): core polls `GuiListener::accept` as one branch of a `select!`, so a connection
/// usually arrives while an earlier `accept` is cancelled and dropped, and an implementation
/// that had already taken the pending instance closed the connection under that client. On Unix
/// the accept is a single `poll_read_io` that either registers a waker or performs `accept4(2)`,
/// so nothing can be lost — this test pins that property, and it fails the day the Unix path
/// grows the Windows window.
#[tokio::test]
async fn a_cancelled_accept_keeps_the_client_that_connects_while_it_waits() {
    use std::future::Future;
    use std::task::Context;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let socket = TempSocket::new("cancel");
    let mut listener = transport::listen(&socket.endpoint).expect("listening");
    // Bound outside the braces: the future borrows it, so a temporary would be dropped
    // while borrowed.
    let check = SameUser::current();

    // The cancel window: one poll with nothing pending, then drop the future.
    {
        let mut pending = std::pin::pin!(listener.accept(&check));
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        assert!(
            pending.as_mut().poll(&mut context).is_pending(),
            "nothing has connected yet"
        );
    }

    // A client that connects *after* that cancellation is still served.
    let endpoint = socket.endpoint.clone();
    let client = tokio::spawn(async move {
        transport::connect(&endpoint)
            .await
            .expect("connecting to the GUI socket")
    });
    let mut accepted = listener
        .accept(&check)
        .await
        .expect("accepting the queued client");
    let mut client = client.await.expect("the client task");

    // One byte each way proves the accepted end is that connection.
    client.write_all(b"q").await.expect("writing one byte");
    let mut byte = [0u8; 1];
    accepted.read_exact(&mut byte).await.expect("reading it");
    assert_eq!(&byte, b"q");
}

/// A waker that never wakes anything: this test drives one poll by hand.
fn noop_waker() -> std::task::Waker {
    use std::task::{RawWaker, RawWakerVTable, Waker};
    const VTABLE: RawWakerVTable = RawWakerVTable::new(
        |_| RawWaker::new(std::ptr::null(), &VTABLE),
        |_| {},
        |_| {},
        |_| {},
    );
    // SAFETY: every callback is a no-op on a null pointer, which is the documented contract
    // for a waker that never wakes.
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

// ---------------------------------------------------------------------------------------
// The one runtime-directory resolver (`config::paths::runtime_base_from`), driven through
// injected candidates so every step of the chain is exercised without touching the real
// `/run/user` or `/tmp`. The Unix socket path is what it decides, so the checks live here
// next to the transport that binds it.
// ---------------------------------------------------------------------------------------

/// A private scratch root for the resolver tests, removed when the test ends.
///
/// `run-user` and `tmp` stand in for the real `/run/user` and `/tmp`; both exist, exactly as
/// the production parents do, so the resolver's non-recursive `0700` create is exercised as
/// it really runs.
struct ResolverRoot {
    root: PathBuf,
    run_user_root: PathBuf,
    tmp_root: PathBuf,
}

impl ResolverRoot {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "bifrost-ipc-resolver-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let run_user_root = root.join("run-user");
        let tmp_root = root.join("tmp");
        fs::create_dir_all(&run_user_root).expect("run/user root");
        fs::create_dir_all(&tmp_root).expect("tmp root");
        ResolverRoot {
            root,
            run_user_root,
            tmp_root,
        }
    }

    fn run_user(&self, uid: u32) -> PathBuf {
        self.run_user_root.join(uid.to_string())
    }

    fn private_tmp(&self, uid: u32) -> PathBuf {
        self.tmp_root.join(format!("bifrost-{uid}"))
    }

    fn candidates<'a>(
        &'a self,
        xdg: Option<&'a Path>,
        uid: u32,
    ) -> config::paths::RuntimeCandidates<'a> {
        config::paths::RuntimeCandidates {
            xdg_runtime_dir: xdg,
            run_user_root: &self.run_user_root,
            tmp_root: &self.tmp_root,
            uid,
        }
    }
}

impl Drop for ResolverRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// `$XDG_RUNTIME_DIR` wins whenever it is set, and it is used exactly as named.
#[test]
fn xdg_runtime_dir_is_used_verbatim_when_set() {
    let scratch = ResolverRoot::new("xdg");
    let uid = ipc::peer::current_uid().expect("uid");
    let xdg = scratch.root.join("xdg-runtime");
    fs::create_dir_all(&xdg).expect("xdg directory");

    let base = config::paths::runtime_base_from(&scratch.candidates(Some(xdg.as_path()), uid))
        .expect("XDG_RUNTIME_DIR is used");
    assert_eq!(
        base, xdg,
        "the environment value is not rewritten or prefixed"
    );
    assert!(
        !scratch.private_tmp(uid).exists(),
        "step 1 must not create the private fallback"
    );

    // An empty value is not a directory name; the chain moves on.
    let empty = PathBuf::new();
    let base = config::paths::runtime_base_from(&scratch.candidates(Some(empty.as_path()), uid))
        .expect("the chain resolves");
    assert_eq!(
        base,
        scratch.private_tmp(uid),
        "an empty XDG_RUNTIME_DIR must not be used as a directory"
    );
}

/// `/run/user/<uid>` is used only when it is a real, private directory of this uid.
#[test]
fn run_user_is_used_only_when_it_is_a_private_directory_of_this_uid() {
    let scratch = ResolverRoot::new("run-user");
    let uid = ipc::peer::current_uid().expect("uid");
    let run_user = scratch.run_user(uid);
    fs::create_dir_all(&run_user).expect("run/user directory");
    fs::set_permissions(&run_user, fs::Permissions::from_mode(0o700)).expect("mode");

    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid))
        .expect("a private /run/user/<uid> is used");
    assert_eq!(base, run_user);

    // Group- or world-**writable**: refused, and the chain falls through to the private
    // `/tmp` base. Readable/executable-only modes (`0755`) stay trusted, because the
    // documented rule for `/run/user/<uid>` is "not group/world-writable", not "0700".
    for wide in [0o770, 0o707, 0o722, 0o776] {
        fs::set_permissions(&run_user, fs::Permissions::from_mode(wide)).expect("mode");
        let base = config::paths::runtime_base_from(&scratch.candidates(None, uid))
            .expect("the chain still resolves");
        assert_ne!(
            base, run_user,
            "mode {wide:o} is group- or world-writable and must not be trusted"
        );
        assert_eq!(
            base,
            scratch.private_tmp(uid),
            "the private /tmp fallback is the next step"
        );
    }

    // `0755` carries no write bit for anybody else, so it is still a usable base.
    fs::set_permissions(&run_user, fs::Permissions::from_mode(0o755)).expect("mode");
    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid))
        .expect("the chain resolves");
    assert_eq!(base, run_user, "a non-writable /run/user/<uid> is trusted");

    // A symlink in place of the directory: never followed.
    fs::remove_dir_all(&run_user).expect("remove");
    let target = scratch.root.join("run-user-target");
    fs::create_dir_all(&target).expect("target");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).expect("mode");
    std::os::unix::fs::symlink(&target, &run_user).expect("symlink");
    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid))
        .expect("the chain still resolves");
    assert_ne!(base, run_user, "a symlink must never be adopted");
    assert_ne!(base, target, "and its target must not be adopted either");
}

/// The private `/tmp/bifrost-<uid>` is created `0700` and re-verified on every use.
#[test]
fn the_private_tmp_fallback_is_created_owner_only_and_reverified() {
    let scratch = ResolverRoot::new("tmp");
    let uid = ipc::peer::current_uid().expect("uid");
    let private = scratch.private_tmp(uid);

    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid))
        .expect("the chain resolves");
    assert_eq!(base, private, "the documented private fallback is used");
    assert_eq!(mode(&private), 0o700, "the fallback is created 0700");

    // Re-verified on every call: a directory somebody widened afterwards is refused.
    fs::set_permissions(&private, fs::Permissions::from_mode(0o755)).expect("mode");
    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid));
    assert_ne!(
        base.as_deref(),
        Some(private.as_path()),
        "a widened fallback directory must not be used again"
    );

    // A symlink in place of the private directory is refused too.
    fs::remove_dir_all(&private).expect("remove");
    let target = scratch.root.join("tmp-target");
    fs::create_dir_all(&target).expect("target");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).expect("mode");
    std::os::unix::fs::symlink(&target, &private).expect("symlink");
    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid));
    assert_ne!(base.as_deref(), Some(private.as_path()));
    assert_ne!(base.as_deref(), Some(target.as_path()));
}

/// A directory owned by another uid is never trusted, at any step of the chain.
#[test]
fn a_directory_owned_by_another_uid_is_never_trusted() {
    let scratch = ResolverRoot::new("foreign");
    let uid = ipc::peer::current_uid().expect("uid");
    if uid != 0 {
        return; // Changing ownership requires root; the Linux Docker gate runs as root.
    }
    let run_user = scratch.run_user(uid);
    fs::create_dir_all(&run_user).expect("run/user directory");
    fs::set_permissions(&run_user, fs::Permissions::from_mode(0o700)).expect("mode");
    std::os::unix::fs::chown(&run_user, Some(1), None).expect("chown");

    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid))
        .expect("the chain still resolves");
    assert_ne!(base, run_user, "a foreign owner is refused");

    let private = scratch.private_tmp(uid);
    fs::create_dir_all(&private).expect("private directory");
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).expect("mode");
    std::os::unix::fs::chown(&private, Some(1), None).expect("chown");
    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid));
    assert_ne!(
        base.as_deref(),
        Some(private.as_path()),
        "a foreign-owned private fallback is refused"
    );
}

/// The bound path has exactly one `bifrost` level, and `listen` re-verifies the directory
/// it is given.
#[tokio::test]
async fn the_bound_path_is_the_documented_single_level_one() {
    let scratch = ResolverRoot::new("path");
    let uid = ipc::peer::current_uid().expect("uid");
    let base = config::paths::runtime_base_from(&scratch.candidates(None, uid)).expect("base");
    let runtime_dir = base.join(config::paths::APP_DIR);

    let socket = transport::gui_socket_path(&runtime_dir);
    assert_eq!(
        socket,
        runtime_dir.join(config::paths::GUI_SOCKET_FILE),
        "the application directory must not be appended twice"
    );
    assert_eq!(
        socket.file_name().and_then(|name| name.to_str()),
        Some("gui.sock")
    );
    assert!(
        !socket.to_string_lossy().contains("bifrost/bifrost"),
        "{} still carries two levels",
        socket.display()
    );

    // `listen` creates the directory 0700 and refuses anything that is not a real
    // directory of this uid. It binds a `tokio::net::UnixListener`, so it needs a reactor.
    let endpoint = Endpoint::socket(&socket);
    let listener = transport::listen(&endpoint).expect("binding the documented path");
    assert_eq!(mode(&runtime_dir), 0o700);
    assert_eq!(mode(&socket), 0o600);
    drop(listener);
    assert!(!socket.exists(), "dropping the listener removes the socket");
}
