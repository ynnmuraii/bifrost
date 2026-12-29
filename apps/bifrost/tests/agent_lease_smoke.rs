//! Dry agent process: an expired lease cannot be revived by a delayed frame.
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use ::ipc::peer::SameUser;
use ::ipc::transport::{self, Endpoint};
use ::ipc::AgentLink;
use protocol::ipc::{self, agent_frame::Msg};

struct AgentProcess(Child);
impl Drop for AgentProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct TempRoot(std::path::PathBuf);
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.join("launch-token"));
        if std::thread::panicking() || std::env::var_os("BIFROST_KEEP_ROOTS").is_some() {
            eprintln!("agent smoke root kept at {}", self.0.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn with_dry_agent(tag: &str, scenario: impl AsyncFnOnce(&mut AgentLink<transport::ClientStream>)) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "bifrost-agent-{tag}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir(&dir).unwrap();
            let root = TempRoot(dir);
            let dir = &root.0;
            identity::atomic::create_private_dir(dir).unwrap();
            #[cfg(unix)]
            let endpoint = Endpoint::socket(dir.join("agent.sock"));
            #[cfg(windows)]
            let endpoint = Endpoint::pipe(format!(
                "{}-agent-{tag}-{}",
                transport::gui_pipe_name(&transport::current_user_sid_string().unwrap()),
                std::process::id()
            ));
            let mut listener = transport::listen(&endpoint).unwrap();
            let token = [0x53u8; 32];
            let token_file = dir.join("launch-token");
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&token_file).unwrap();
            file.write_all(&token).unwrap();
            file.sync_all().unwrap();
            drop(file);
            let child = Command::new(env!("CARGO_BIN_EXE_bifrost"))
                .arg("agent")
                .arg("--ipc-endpoint")
                .arg(endpoint.describe())
                .arg("--token-file")
                .arg(&token_file)
                .arg("--dry-inject")
                .arg("--logs-dir")
                .arg(dir)
                .env_remove("BIFROST_DRY_CONTROL_DIR")
                .env_remove("BIFROST_DRY_EMERGENCY_FILE")
                .env_remove("BIFROST_DRY_HOTKEY_FILE")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut child = AgentProcess(child);
            let stream = tokio::time::timeout(
                Duration::from_secs(10),
                listener.accept(&SameUser::current()),
            )
            .await
            .unwrap()
            .unwrap();
            let mut link = AgentLink::new(
                stream,
                protocol::limits::PROTOCOL_MAJOR,
                protocol::limits::PROTOCOL_MINOR,
            );
            link.attach(ipc::AgentAttach {
                launch_token: token.to_vec(),
                mode: ipc::AgentMode::Normal as i32,
                core_silence_ms: 300,
                ..Default::default()
            })
            .await
            .unwrap();
            receive_until(&mut link, |msg| matches!(msg, Msg::Ready(_))).await;
            scenario(&mut link).await;
            link.send(Msg::Shutdown(ipc::AgentShutdown {}))
                .await
                .unwrap();
            let status = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(status) = child.0.try_wait().unwrap() {
                        break status;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(status.success());
            drop(listener);
        });
}

#[test]
fn expired_dry_lease_rejects_late_input_and_allows_fresh_entry() {
    with_dry_agent("inject", async |link| {
        let old = vec![1; 16];
        link.send(Msg::PrepareInject(ipc::PrepareInject {
            lease_id: old.clone(),
            issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
        }))
        .await
        .unwrap();
        receive_until(link, |msg| matches!(msg, Msg::Ready(_))).await;
        // `ipc.proto`: `ArmDeadline.deadline_us` is an ABSOLUTE same-host monotonic
        // deadline, «never reset on delivery» — the old relative `remaining_ms` is gone.
        // The intent was «expire after 1 ms», so the absolute value is the shared host
        // monotonic reading plus 1 ms.
        link.send(Msg::ArmDeadline(ipc::ArmDeadline {
            lease_id: old.clone(),
            deadline_us: ::ipc::clock::host_monotonic_us().unwrap() + 1_000,
        }))
        .await
        .unwrap();
        receive_until(
            link,
            |msg| matches!(msg, Msg::DeadlineExpired(expired) if expired.lease_id == old),
        )
        .await;
        link.send(Msg::Inject(ipc::Inject {
            lease_id: old.clone(),
            input_batch_seq: 1,
            events: vec![pointer()],
        }))
        .await
        .unwrap();
        let Msg::InjectResult(result) =
            receive_until(link, |msg| matches!(msg, Msg::InjectResult(_))).await
        else {
            unreachable!()
        };
        assert_eq!(result.lease_id, old);
        assert_eq!(result.input_batch_seq, 1);
        assert_eq!(result.applied_count, 0);
        assert!(!result.os_error.is_empty());
        let fresh = vec![2; 16];
        link.send(Msg::PrepareInject(ipc::PrepareInject {
            lease_id: fresh.clone(),
            issued_at_us: ::ipc::clock::host_monotonic_us().unwrap(),
        }))
        .await
        .unwrap();
        receive_until(link, |msg| matches!(msg, Msg::Ready(_))).await;
        // Conformance to the real protocol, not a scenario choice: core always arms the
        // deadline before the first `Inject` (`focus-router` pushes `ArmDeadline` before
        // the lease becomes Active, and `on_input_batch` refuses a lease that is not
        // Active), and `input_batch_seq` is the transport envelope sequence, which starts
        // at 1. The shape matches `Harness::receiver` in `apps/bifrost-agent/src/session.rs`.
        link.send(Msg::ArmDeadline(ipc::ArmDeadline {
            lease_id: fresh.clone(),
            deadline_us: ::ipc::clock::host_monotonic_us().unwrap() + 900_000,
        }))
        .await
        .unwrap();
        link.send(Msg::Inject(ipc::Inject {
            lease_id: fresh.clone(),
            input_batch_seq: 1,
            events: vec![pointer()],
        }))
        .await
        .unwrap();
        let Msg::InjectResult(result) =
            receive_until(link, |msg| matches!(msg, Msg::InjectResult(_))).await
        else {
            unreachable!()
        };
        assert_eq!(result.lease_id, fresh);
        assert_eq!(result.input_batch_seq, 1);
        assert_eq!(result.applied_count, 1);
    });
}

#[test]
fn a_cold_capture_and_fresh_retry_survive_expired_and_replayed_commands() {
    with_dry_agent("capture", async |link| {
        // Both processes must use the same monotonic epoch, even on the first
        // command after startup. Reissuing a retired id must not grant a new lease.
        for (id, expired, accepted) in [
            (1, false, true),
            (2, true, false),
            (1, false, false),
            (3, false, true),
        ] {
            let issued = ::ipc::clock::host_monotonic_us().unwrap();
            let lease_id = vec![id; 16];
            let kind = ipc::CaptureKind::Temporary as i32;
            link.send(Msg::BeginCapture(ipc::BeginCapture {
                kind,
                lease_id: lease_id.clone(),
                issued_at_us: issued,
                self_deadline_us: if expired { issued } else { issued + 500_000 },
                dev_capture_injected: false,
            }))
            .await
            .unwrap();
            let response = receive_until(link, |msg| {
                matches!(msg, Msg::CaptureReady(_) | Msg::Error(_))
            })
            .await;
            if !accepted {
                assert!(
                    matches!(response, Msg::Error(e) if e.code == "CAPTURE_FAILED" && e.lease_id == lease_id)
                );
                continue;
            }
            assert!(
                matches!(response, Msg::CaptureReady(r) if r.kind == kind && r.lease_id == lease_id)
            );
            link.send(Msg::EndCapture(ipc::EndCapture {
                lease_id: lease_id.clone(),
                replay_buffered_locally: true,
            }))
            .await
            .unwrap();
            let reply =
                receive_until(link, |msg| matches!(msg, Msg::Released(_) | Msg::Error(_))).await;
            assert!(
                matches!(reply, Msg::Released(r) if r.lease_id == lease_id && r.keys_released == 0 && r.buttons_released == 0)
            );
        }
    });
}

fn pointer() -> ipc::LocalEvent {
    ipc::LocalEvent {
        ev: Some(ipc::local_event::Ev::Pointer(ipc::PointerAbs {
            display_id: String::new(),
            x: 10.0,
            y: 20.0,
        })),
        ..Default::default()
    }
}

async fn receive_until<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    link: &mut AgentLink<S>,
    predicate: impl Fn(&Msg) -> bool,
) -> Msg {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msg = link.recv().await.unwrap().msg.unwrap();
            if predicate(&msg) {
                return msg;
            }
        }
    })
    .await
    .expect("agent response timed out")
}
