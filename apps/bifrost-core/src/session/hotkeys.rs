use super::{fr, Session};
use protocol::ipc::{self, agent_frame::Msg};

pub(super) struct Pending {
    request: crate::gui::Request,
    wanted: config::HotkeyBindings,
    rollback: bool,
}

pub(crate) fn bindings(config: &config::HotkeyBindings) -> Vec<ipc::HotkeyBinding> {
    config
        .iter()
        .map(|(action, chord)| ipc::HotkeyBinding {
            action: action.ipc() as i32,
            chord: chord.to_owned(),
            available: false,
            detail: "Awaiting agent registration".to_owned(),
        })
        .collect()
}

impl Session {
    pub(super) async fn hotkeys_agent_lost(&mut self) {
        for binding in &mut self.hotkey_status {
            binding.available = false;
            binding.detail = "Agent disconnected".to_owned();
        }
        if let Some(pending) = self.hotkey_pending.take() {
            self.hotkey_answer(
                pending.request,
                false,
                "Agent disconnected; saved bindings unchanged",
            )
            .await;
        }
        while let Some(request) = self.hotkey_queue.pop_front() {
            self.hotkey_answer(request, false, "Agent disconnected")
                .await;
        }
    }
    pub fn set_hotkeys_source(&mut self, hotkeys: config::HotkeyBindings) {
        self.hotkey_status = bindings(&hotkeys);
        self.shortcuts.reserve(&hotkeys);
        self.hotkeys = hotkeys.clone();
        #[cfg(feature = "audio")]
        if let Some(audio) = &self.audio {
            audio.hotkeys(&self.hotkeys);
        }
        self.agent.set_hotkeys(hotkeys);
    }

    pub(super) async fn queue_hotkey(&mut self, request: crate::gui::Request) {
        self.hotkey_queue.push_back(request);
        self.start_hotkey_update().await;
    }

    fn agent_bindings(&self, wanted: &config::HotkeyBindings) -> Vec<ipc::HotkeyBinding> {
        let mut result = bindings(wanted);
        result.retain(|b| {
            b.action <= ipc::HotkeyAction::GameGuardToggle as i32
                || self
                    .hotkey_status
                    .iter()
                    .any(|known| known.action == b.action)
        });
        result
    }

    async fn start_hotkey_update(&mut self) {
        if self
            .hotkey_status
            .iter()
            .any(|binding| binding.detail == "Awaiting agent registration")
        {
            return;
        }
        while self.hotkey_pending.is_none() {
            let Some(request) = self.hotkey_queue.pop_front() else {
                break;
            };
            let ipc::gui_frame::Msg::SetHotkey(set) = &request.message else {
                continue;
            };
            let Some(action) = config::HotkeyAction::from_ipc(set.action)
                .filter(|_| self.hotkey_status.iter().any(|b| b.action == set.action))
            else {
                self.hotkey_answer(request, false, "Unknown hotkey action")
                    .await;
                continue;
            };
            let mut wanted = self.hotkeys.clone();
            wanted.set(action, set.chord.clone());
            if let Err(error) = wanted.validate() {
                self.hotkey_answer(request, false, &error.to_string()).await;
                continue;
            }
            if self.appearance_path.is_none() {
                self.hotkey_answer(request, false, "Configuration path unavailable")
                    .await;
                continue;
            }
            if let Err(error) = self
                .agent
                .send(Msg::SetHotkeys(ipc::SetHotkeys {
                    bindings: self.agent_bindings(&wanted),
                }))
                .await
            {
                self.hotkey_answer(request, false, &error).await;
                continue;
            }
            self.hotkey_pending = Some(Pending {
                request,
                wanted,
                rollback: false,
            });
        }
    }

    pub(super) async fn on_hotkeys_result(&mut self, result: ipc::HotkeysResult) {
        let Some(mut pending) = self.hotkey_pending.take() else {
            self.hotkey_status = if result.bindings.is_empty() {
                bindings(&self.hotkeys)
                    .into_iter()
                    .map(|mut binding| {
                        binding.detail = result.detail.clone();
                        binding
                    })
                    .collect()
            } else {
                result.bindings
            };
            self.start_hotkey_update().await;
            return;
        };
        if pending.rollback {
            if result.success {
                self.hotkey_status = result.bindings;
            } else {
                self.agent.stop().await;
            }
            let detail = if result.success {
                "Configuration write failed; bindings restored"
            } else {
                "Configuration write failed; rollback failed, agent stopped"
            };
            self.hotkey_answer(pending.request, false, detail).await;
        } else if !result.success {
            self.hotkey_answer(pending.request, false, &result.detail)
                .await;
        } else {
            let path = self
                .appearance_path
                .clone()
                .expect("validated configuration path");
            let wanted = pending.wanted.clone();
            let saved = tokio::task::spawn_blocking(move || {
                config::lock::update_locked(&path, |config| config.input.hotkeys = wanted)
            })
            .await;
            if matches!(saved, Ok(Ok(()))) {
                self.hotkeys = pending.wanted;
                self.shortcuts.reserve(&self.hotkeys);
                self.edges.cancel();
                #[cfg(feature = "audio")]
                if let Some(audio) = &self.audio {
                    audio.hotkeys(&self.hotkeys);
                }
                self.emergency_hotkey = self.hotkeys.emergency_release.clone();
                self.agent.set_hotkeys(self.hotkeys.clone());
                self.hotkey_status = result.bindings;
                self.hotkey_answer(pending.request, true, &result.detail)
                    .await;
            } else {
                pending.rollback = true;
                if self
                    .agent
                    .send(Msg::SetHotkeys(ipc::SetHotkeys {
                        bindings: self.agent_bindings(&self.hotkeys),
                    }))
                    .await
                    .is_ok()
                {
                    self.hotkey_pending = Some(pending);
                    return;
                }
                self.agent.stop().await;
                self.hotkey_answer(
                    pending.request,
                    false,
                    "Configuration write failed; agent stopped to restore saved bindings",
                )
                .await;
            }
        }
        self.start_hotkey_update().await;
    }

    async fn hotkey_answer(&self, request: crate::gui::Request, success: bool, detail: &str) {
        let frame = (
            request.request_id,
            ipc::gui_frame::Msg::HotkeysResult(ipc::HotkeysResult {
                success,
                detail: detail.to_owned(),
                bindings: self.hotkey_status.clone(),
            }),
        );
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            request.out.send(frame),
        )
        .await;
    }

    pub(super) async fn dispatch_hotkey(&mut self, action: i32) {
        match ipc::HotkeyAction::try_from(action) {
            Ok(ipc::HotkeyAction::FindCursor) => self.find_cursor(None).await,
            Ok(ipc::HotkeyAction::QuickClipboard)
                if !self.hotkeys.quick_clipboard.is_empty()
                    && self.router.focus() == fr::FocusState::Local
                    && self.now_ms() >= self.next_clipboard_panel_ms =>
            {
                self.next_clipboard_panel_ms = self.now_ms().saturating_add(500);
                let paths = self.paths.clone();
                // No text, addresses or results in argv. A launched child attaches
                // to this same service and cannot grant clipboard sharing.
                tokio::task::spawn_blocking(move || {
                    let mut flags = Vec::new();
                    for (flag, dir) in [
                        ("--config-dir", Some(paths.config_dir())),
                        ("--data-dir", Some(paths.data_dir())),
                        ("--state-dir", Some(paths.state_dir())),
                        ("--runtime-dir", paths.runtime_dir()),
                    ] {
                        if let Some(dir) = dir {
                            flags.push(flag.into());
                            flags.push(dir.as_os_str().to_owned());
                        }
                    }
                    if let Err(error) = bifrost_desktop::show_clipboard(&flags) {
                        tracing::warn!(%error,"cannot open clipboard panel");
                    }
                });
            }
            Ok(ipc::HotkeyAction::ArmEdge) if !self.hotkeys.arm_edge.is_empty() => {
                self.edges.released_chord(self.now_ms())
            }
            Ok(ipc::HotkeyAction::GameGuardToggle) => {
                let mode = if self.game_guard.mode == config::game_guard::Mode::Always {
                    "auto"
                } else {
                    "always"
                };
                self.set_game_guard(ipc::SetGameGuard {
                    mode: mode.to_owned(),
                    block_apps: self.game_guard.block_apps.clone(),
                    allow_apps: self.game_guard.allow_apps.clone(),
                })
                .await;
            }
            Ok(ipc::HotkeyAction::ClaimOwnership) => {
                // A hotkey has no request/response channel, so the FSM's own verdict is
                // the only place a refusal can surface. `Claimed` is the accepted-async
                // answer ("handed to the FSM"), not proof of ownership; a refusal
                // (`CANNOT_OWN`) must not pass silently and look like a claim that is
                // merely still in flight.
                if let crate::ctl::Response::Error { code, detail } = self.claim().await {
                    tracing::warn!(
                        code = code.as_str(),
                        detail = detail.as_str(),
                        "claim hotkey refused"
                    );
                }
            }
            Ok(ipc::HotkeyAction::EmergencyRelease) => {
                self.release_source_local_sound();
                self.feed(fr::Input::Local(fr::LocalInput::Emergency)).await;
            }
            Ok(ipc::HotkeyAction::ReturnLocal) => {
                self.switch_direction(None).await;
            }
            Ok(ipc::HotkeyAction::SwitchNext) if self.router.focus() == fr::FocusState::Local => {
                let mut peers = self.manager.members().await;
                peers.sort();
                if let Some(peer) = peers.first() {
                    self.switch_to(&crate::command::PeerRef::new(crate::command::node_id_hex(
                        peer,
                    )))
                    .await;
                }
            }
            _ => {}
        }
    }
}
