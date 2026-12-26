//! Real dry-core policy and recovered-configuration smoke; no desktop input or clipboard.
mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use protocol::ipc::{self, gui_frame::Msg};

struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        if std::thread::panicking() || std::env::var_os("BIFROST_KEEP_ROOTS").is_some() {
            eprintln!("core policy smoke root retained: {}", self.0.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

struct Core {
    root: PathBuf,
    child: Child,
}
impl Core {
    fn start(root: &Path) -> Self {
        let log = std::fs::File::create(root.join("core.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_bifrost"))
            .arg("--root")
            .arg(root)
            .args([
                "run",
                "--dry-inject",
                "--dry-input-events",
                "0",
                "--dry-displays",
            ])
            .env("BIFROST_DRY_HOTKEY_FILE", root.join("run/hotkey-dry"))
            .env_remove("BIFROST_DRY_CONTROL_DIR")
            .env_remove("BIFROST_DRY_EMERGENCY_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        Self {
            root: root.to_owned(),
            child,
        }
    }
    fn command(&self, command: &str) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_bifrost"))
            .arg("--root")
            .arg(&self.root)
            .arg(command)
            .output()
            .unwrap()
    }
    fn status(&self) -> Option<String> {
        let result = self.command("status");
        result
            .status
            .success()
            .then(|| String::from_utf8_lossy(&result.stdout).into_owned())
    }
    fn gui(&self, message: Msg) -> Msg {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let endpoint = common::gui_endpoint_of(&self.root);
            let stream = ::ipc::transport::connect(&endpoint).await.unwrap();
            let mut link = ::ipc::GuiLink::new(stream);
            link.send(1, message).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let frame = link.recv().await.unwrap();
                    if frame.request_id == 1 {
                        return frame.msg.unwrap();
                    }
                }
            })
            .await
            .expect("GUI response")
        })
    }
    fn stop(&mut self) {
        assert!(
            matches!(self.gui(Msg::Shutdown(ipc::Shutdown {})), Msg::OpResult(result) if result.ok)
        );
        self.wait_for_exit();
    }
    fn wait_for_exit(&mut self) {
        wait_for("clean core shutdown", || {
            self.child
                .try_wait()
                .unwrap()
                .map(|status| assert!(status.success()))
        });
    }
}
impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn configuration(root: &Path, can_own: bool, corrupt_primary: bool) {
    let directory = root.join("config");
    identity::atomic::create_private_dir(&directory).unwrap();
    let mut config = config::Config::default();
    config.node.can_own = can_own;
    config.node.claim_on_startup = false;
    config.workspace.claim_grant_timeout_ms = 600;
    config.input.require_emergency_hotkey = false;
    config.discovery.enabled = false;
    config.clipboard.enabled = false;
    config.network.listen_address = "127.0.0.1".into();
    config.network.port_input = common::free_port();
    config.network.port_clipboard = loop {
        let port = common::free_port();
        if port != config.network.port_input {
            break port;
        }
    };
    config.save(directory.join("config.toml")).unwrap();
    if corrupt_primary {
        std::fs::copy(
            directory.join("config.toml"),
            directory.join("config.toml.bak"),
        )
        .unwrap();
        std::fs::write(directory.join("config.toml"), b"invalid = [").unwrap();
    }
}

#[test]
fn quit_rejects_extra_arguments_and_drains_a_blocked_ownership_write() {
    let root = Root(common::unique_dir("policy-quit"));
    identity::atomic::create_private_dir(&root.0).unwrap();
    configuration(&root.0, true, false);
    let mut core = Core::start(&root.0);
    wait_for("ready dry agent", || {
        core.status().filter(|line| line.contains("agent=ready"))
    });

    // A misplaced --root must not stop whichever profile happens to be selected.
    let bad = Command::new(env!("CARGO_BIN_EXE_bifrost"))
        .arg("--root")
        .arg(&root.0)
        .args(["quit", "--root", "wrong"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let path = root.0.join("config/config.toml");
    let lock = config::FileLock::acquire(&path).unwrap();
    assert!(core.command("claim").status.success());
    let grant = wait_for("ownership grant", || {
        core.status().filter(|line| line.contains("role=owner"))
    });
    let reply = core.command("quit");
    assert!(reply.status.success());
    assert_eq!(String::from_utf8_lossy(&reply.stdout).trim(), "OK stopping");
    assert!(core.child.try_wait().unwrap().is_none());
    drop(lock);
    core.wait_for_exit();

    let saved = config::Config::load(&path).unwrap().workspace;
    let field = |key| {
        grant
            .split_whitespace()
            .find_map(|value| value.strip_prefix(key))
            .unwrap()
    };
    assert_eq!(
        saved.owner_node_id.replace(['-', ':'], "").to_lowercase(),
        field("owner=")
    );
    assert_eq!(
        saved.owner_claim_serial,
        field("serial=").parse::<u64>().unwrap()
    );
}

#[test]
fn dry_core_enforces_claim_policy_and_uses_recovered_configuration() {
    for can_own in [false, true] {
        let root = Root(common::unique_dir(if can_own {
            "policy-enabled"
        } else {
            "policy-disabled"
        }));
        identity::atomic::create_private_dir(&root.0).unwrap();
        configuration(&root.0, can_own, can_own);
        let mut core = Core::start(&root.0);
        let initial = wait_for("ready dry agent", || {
            core.status().filter(|line| line.contains("agent=ready"))
        });
        assert!(
            initial.contains("role=follower") && initial.contains("owner=-"),
            "{initial}"
        );
        // A successful status is not proof startup refrained from claiming: wait
        // beyond the 600 ms self-grant deadline before sending any request.
        let startup_deadline = Instant::now() + Duration::from_millis(900);
        while Instant::now() < startup_deadline {
            let status = core.status().expect("core status");
            assert!(
                status.contains("role=follower")
                    && status.contains("owner=-")
                    && status.contains("serial=0"),
                "{status}"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        let claim = core.command("claim");
        let reply = format!(
            "{}{}",
            String::from_utf8_lossy(&claim.stdout),
            String::from_utf8_lossy(&claim.stderr)
        );
        if !can_own {
            assert!(
                !claim.status.success()
                    && reply.contains("CLAIM_REFUSED")
                    && reply.contains("CannotOwn"),
                "{reply}"
            );
            let result = core.gui(Msg::ClaimOwnership(ipc::ClaimOwnership {}));
            assert!(
                matches!(result, Msg::OpResult(result) if !result.ok && result.error_code == "CLAIM_REFUSED")
            );
            let log_offset = std::fs::metadata(root.0.join("core.log")).unwrap().len() as usize;
            let marker = root.0.join("run/hotkey-dry");
            std::fs::write(
                &marker,
                (ipc::HotkeyAction::ClaimOwnership as i32).to_string(),
            )
            .unwrap();
            wait_for("dry hotkey consumed", || (!marker.exists()).then_some(()));
            wait_for("hotkey refusal warning", || {
                let log = std::fs::read_to_string(root.0.join("core.log")).ok()?;
                log.get(log_offset..)?
                    .lines()
                    .any(|line| {
                        line.contains("WARN")
                            && line.contains("CLAIM_REFUSED")
                            && line.contains("CannotOwn")
                    })
                    .then_some(())
            });
            let until = Instant::now() + Duration::from_millis(900);
            while Instant::now() < until {
                let status = core.status().expect("core status");
                assert!(
                    status.contains("role=follower")
                        && status.contains("owner=-")
                        && status.contains("serial=0"),
                    "{status}"
                );
                std::thread::sleep(Duration::from_millis(30));
            }
        } else {
            assert!(claim.status.success(), "{reply}");
            wait_for("ownership grant", || {
                core.status().filter(|line| line.contains("role=owner"))
            });
            assert!(
                matches!(core.gui(Msg::AbandonOwnership(ipc::AbandonOwnership {})), Msg::OpResult(result) if result.ok)
            );
            wait_for("GUI abandonment", || {
                core.status().filter(|line| line.contains("role=follower"))
            });
            assert!(
                matches!(core.gui(Msg::ClaimOwnership(ipc::ClaimOwnership {})), Msg::OpResult(result) if result.ok)
            );
            wait_for("GUI ownership grant", || {
                core.status().filter(|line| line.contains("role=owner"))
            });
            assert!(
                matches!(core.gui(Msg::AbandonOwnership(ipc::AbandonOwnership {})), Msg::OpResult(result) if result.ok)
            );
            wait_for("second GUI abandonment", || {
                core.status().filter(|line| line.contains("role=follower"))
            });
            let marker = root.0.join("run/hotkey-dry");
            std::fs::write(
                &marker,
                (ipc::HotkeyAction::ClaimOwnership as i32).to_string(),
            )
            .unwrap();
            wait_for("dry hotkey consumed", || (!marker.exists()).then_some(()));
            wait_for("hotkey ownership grant", || {
                core.status().filter(|line| line.contains("role=owner"))
            });
            wait_for("ownership persistence", || {
                let text = std::fs::read_to_string(root.0.join("config/config.toml")).ok()?;
                let saved = config::Config::from_str(&text).ok()?;
                (saved.workspace.owner_claim_serial > 0).then_some(())
            });
        }
        core.stop();
        if can_own {
            for file in ["config.toml", "config.toml.bak"] {
                let text = std::fs::read_to_string(root.0.join("config").join(file)).unwrap();
                config::Config::from_str(&text).unwrap().validate().unwrap();
            }
        }
    }
}
