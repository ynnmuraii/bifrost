//! Local opt-in on both sides. A language exchange observes a committed
//! transfer; it never creates a lease, delays input or triggers a retry.
use super::{fr, workspace::Edit, NodeId, Session};
use config::KeyboardMode;
use protocol::{
    ipc,
    wire::{self, KeyboardHint, KeyboardIntent},
};

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    SampleSource,
    AwaitReceiver,
    AwaitSource,
    SampleReceiver,
}

struct Exchange {
    lease: fr::LeaseId,
    until: u64,
    stage: Stage,
}

#[derive(Default)]
pub(super) struct Keyboard {
    mode: KeyboardMode,
    locks: bool,
    pub available: bool,
    pub locks_available: bool,
    display: Option<(fr::LeaseId, geometry::DisplayId)>,
    exchange: Option<Exchange>,
}

impl Keyboard {
    pub fn preference(&self) -> ipc::KeyboardPreference {
        ipc::KeyboardPreference {
            mode: self.mode.to_string(),
            locks: self.locks,
        }
    }

    pub fn edit(&self, pref: &ipc::KeyboardPreference) -> Option<Edit> {
        let mode = KeyboardMode::parse(&pref.mode).ok()?;
        if (mode != KeyboardMode::Independent && !self.available)
            || (pref.locks && (mode != KeyboardMode::Share || !self.locks_available))
        {
            return None;
        }
        Some(Edit::Keyboard(mode, pref.locks))
    }

    pub fn reset(&mut self) {
        self.exchange = None;
        self.display = None;
    }

    fn enabled(&self) -> bool {
        self.available && self.mode != KeyboardMode::Independent
    }

    pub fn publish(&self, capabilities: &mut Vec<i32>) {
        let cap = wire::Capability::KeyboardHint as i32;
        if !self.enabled() {
            capabilities.retain(|v| *v != cap);
        } else if !capabilities.contains(&cap) {
            capabilities.push(cap);
        }
    }

    pub fn entry(&mut self, input: &fr::Input) {
        if !self.enabled() {
            return;
        }
        if let fr::Input::Net {
            message:
                fr::Message::EnterPrepare {
                    lease_id, position, ..
                },
            ..
        } = input
        {
            self.display = Some((*lease_id, position.display_id.clone()));
        }
    }

    fn accepts(&self, lease: &fr::LeaseId, stage: Stage) -> bool {
        self.enabled()
            && self.exchange.as_ref().is_some_and(|e| {
                e.stage == stage
                    && &e.lease == lease
                    && ::ipc::clock::host_monotonic_us().is_some_and(|now| now < e.until)
            })
    }

    fn request(&self, mut hint: KeyboardHint) -> Option<KeyboardHint> {
        if !self.enabled()
            || hint.intent() == KeyboardIntent::Actual
            || !protocol::valid_keyboard_hint(&hint)
        {
            return None;
        }
        if self.mode != KeyboardMode::Share {
            hint.intent = KeyboardIntent::Compare as i32;
        }
        if !self.locks || !self.locks_available || hint.intent() != KeyboardIntent::Align {
            hint.locks = None;
        }
        Some(hint)
    }
}

impl Session {
    pub(crate) fn set_keyboard_source(&mut self, mode: KeyboardMode, locks: bool) {
        self.keyboard.mode = mode;
        self.keyboard.locks = mode == KeyboardMode::Share && locks;
        self.keyboard.reset();
        self.active_layout.clear();
    }

    pub(super) async fn keyboard_crossing(&mut self) {
        self.keyboard.exchange = None;
        self.active_layout.clear();
        if !self.keyboard.enabled() {
            return;
        }
        let Some(now) = ::ipc::clock::host_monotonic_us() else {
            return;
        };
        let until = now.saturating_add(250_000);
        if let Some((peer, lease)) = self.remote_input_lease() {
            if self.router.is_owner()
                && self
                    .manager
                    .handle(&peer)
                    .await
                    .is_some_and(|link| link.supports_keyboard())
                && self.agent.try_keyboard(ipc::KeyboardCommand {
                    lease_id: lease.to_vec(),
                    deadline_us: until,
                    read_locks: self.keyboard.locks && self.keyboard.locks_available,
                    ..Default::default()
                })
            {
                self.keyboard.exchange = Some(Exchange {
                    lease,
                    until,
                    stage: Stage::SampleSource,
                });
            }
        } else if let Some(receiver) = self
            .router
            .lease()
            .receiver()
            .filter(|r| r.state == fr::ReceiverState::Active)
        {
            self.keyboard.exchange = Some(Exchange {
                lease: receiver.lease_id,
                until,
                stage: Stage::AwaitSource,
            });
        }
    }

    fn keyboard_receiver(&self, lease: fr::LeaseId) -> Option<NodeId> {
        let r = self.router.lease().receiver()?;
        (r.lease_id == lease
            && r.state == fr::ReceiverState::Active
            && self.router.owner() == Some(&r.source)
            && !r.channel_gone
            && self.now_ms() < r.deadline_ms)
            .then_some(r.source)
    }

    pub(super) fn receive_keyboard(
        &mut self,
        peer: NodeId,
        lease: fr::LeaseId,
        hint: KeyboardHint,
    ) {
        if hint.intent() == KeyboardIntent::Actual {
            if self.keyboard.accepts(&lease, Stage::AwaitReceiver)
                && self.remote_input_lease() == Some((peer, lease))
                && self.router.is_owner()
            {
                self.active_layout = hint.language;
                self.keyboard.exchange = None;
            }
            return;
        }
        if !self.keyboard.accepts(&lease, Stage::AwaitSource)
            || self.keyboard_receiver(lease) != Some(peer)
        {
            return;
        }
        let Some(hint) = self.keyboard.request(hint) else {
            return;
        };
        let display_id = self
            .keyboard
            .display
            .as_ref()
            .filter(|(id, _)| *id == lease)
            .map(|(_, d)| d.to_string())
            .unwrap_or_default();
        if let Some(exchange) = self.keyboard.exchange.as_mut() {
            exchange.stage = Stage::SampleReceiver;
            self.agent.try_keyboard(ipc::KeyboardCommand {
                lease_id: lease.to_vec(),
                deadline_us: exchange.until,
                display_id,
                hint: Some(hint),
                read_locks: false,
            });
        }
    }

    pub(super) async fn keyboard_reading(&mut self, reading: &ipc::KeyboardReading) {
        let Ok(lease) = fr::LeaseId::try_from(reading.lease_id.as_slice()) else {
            return;
        };
        let (peer, intent, locks) = if self.keyboard.accepts(&lease, Stage::SampleSource) {
            let Some((peer, id)) = self.remote_input_lease() else {
                return;
            };
            if lease != id || !self.router.is_owner() {
                return;
            }
            if let Some(e) = &mut self.keyboard.exchange {
                e.stage = Stage::AwaitReceiver;
            }
            let intent = if self.keyboard.mode == KeyboardMode::Share {
                KeyboardIntent::Align
            } else {
                KeyboardIntent::Compare
            };
            (
                peer,
                intent,
                reading
                    .locks
                    .filter(|_| self.keyboard.locks && self.keyboard.locks_available),
            )
        } else if self.keyboard.accepts(&lease, Stage::SampleReceiver) {
            let Some(peer) = self.keyboard_receiver(lease) else {
                return;
            };
            self.keyboard.exchange = None;
            (peer, KeyboardIntent::Actual, None)
        } else {
            return;
        };
        if let Some(link) = self.manager.handle(&peer).await {
            let _ = link.send_keyboard(
                lease,
                KeyboardHint {
                    intent: intent as i32,
                    language: reading.language.clone(),
                    locks,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_hints_never_enlarge_receiver_permissions() {
        let mut k = Keyboard {
            available: true,
            locks_available: true,
            ..Default::default()
        };
        let align = KeyboardHint {
            intent: KeyboardIntent::Align as i32,
            language: "ru".into(),
            locks: Some(3),
        };
        assert_eq!(k.request(align.clone()), None);
        k.mode = KeyboardMode::Indicate;
        let hint = k.request(align.clone()).unwrap();
        assert_eq!(hint.intent(), KeyboardIntent::Compare);
        assert_eq!(hint.locks, None);
        k.mode = KeyboardMode::Share;
        assert_eq!(k.request(align.clone()).unwrap().locks, None);
        k.locks = true;
        assert_eq!(k.request(align.clone()), Some(align.clone()));
        k.locks_available = false;
        assert_eq!(k.request(align.clone()).unwrap().locks, None);
        k.available = false;
        assert_eq!(k.request(align), None);
        assert!(k
            .edit(&ipc::KeyboardPreference {
                mode: "share".into(),
                locks: false
            })
            .is_none());
        assert!(k
            .edit(&ipc::KeyboardPreference {
                mode: "independent".into(),
                locks: false
            })
            .is_some());
    }
}
