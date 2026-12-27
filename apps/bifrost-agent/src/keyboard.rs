//! Language negotiation is advisory. No input event waits for this worker.
use crate::backend::{Backend, Ready};
use input_model::language::{KeyboardState, Language, Locks};
use protocol::{
    ipc::{KeyboardCommand, KeyboardReading},
    wire::{KeyboardHint, KeyboardIntent},
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::task::JoinHandle;

#[derive(Clone, Copy)]
pub(crate) enum Driver {
    #[cfg(windows)]
    Win,
    #[cfg(target_os = "linux")]
    X11,
    #[cfg(target_os = "linux")]
    Kwin,
}

impl Driver {
    pub fn select(backend: &Backend, ready: &Ready) -> Option<Self> {
        let _ = ready;
        match backend {
            #[cfg(windows)]
            Backend::Win(_) => Some(Self::Win),
            #[cfg(target_os = "linux")]
            Backend::X11(_) => Some(Self::X11),
            #[cfg(target_os = "linux")]
            Backend::Wayland(_) if ready.backend.compositor == "kwin" => Some(Self::Kwin),
            _ => None,
        }
    }

    pub fn advertise(self, ready: &mut Ready) {
        ready
            .capabilities
            .push(ipc::agent::KEYBOARD_LANGUAGE.into());
        #[cfg(target_os = "linux")]
        if matches!(self, Self::X11) {
            ready.capabilities.push(ipc::agent::KEYBOARD_LOCKS.into());
        }
    }

    async fn run(self, wanted: Option<KeyboardState>, permit: Permit) -> Option<KeyboardState> {
        #[cfg(target_os = "linux")]
        if matches!(self, Self::Kwin) {
            let keyboard = platform_wayland::language::Keyboard::open().await?;
            return match wanted {
                Some(target) => keyboard.align(target, || permit.live()).await,
                None => keyboard.state().await,
            };
        }
        tokio::task::spawn_blocking(move || {
            if !permit.live() {
                return None;
            }
            #[cfg(windows)]
            let keyboard = platform_win::language::Keyboard::open()?;
            #[cfg(target_os = "linux")]
            let keyboard = platform_x11::language::Keyboard::open()?;
            match wanted {
                Some(target) => keyboard.align(target, || permit.live()),
                None => keyboard.state(),
            }
        })
        .await
        .ok()?
    }
}

#[derive(Clone, Debug)]
struct Permit {
    until: u64,
    cancelled: Arc<AtomicBool>,
}
impl Permit {
    fn live(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire)
            && ipc::clock::host_monotonic_us().is_some_and(|now| now < self.until)
    }
}

#[derive(Debug)]
pub(crate) struct Result {
    pub reading: KeyboardReading,
    pub different_on: Option<String>,
}

#[derive(Debug)]
struct Pending {
    permit: Permit,
    handle: JoinHandle<Option<Result>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        // Blocking native queries cannot be aborted, but a permission check
        // immediately before applying prevents a late query switching a new lease.
        self.permit.cancelled.store(true, Ordering::Release);
        self.handle.abort();
    }
}

#[derive(Default, Debug)]
pub(crate) struct Operation {
    closed: bool,
    pending: Option<Pending>,
}

impl Operation {
    pub fn stop(&mut self) {
        self.closed = true;
        self.pending = None;
    }

    pub fn start(&mut self, driver: Driver, command: KeyboardCommand, receiving: bool) {
        if self.closed || !admitted(&command, receiving, ipc::clock::host_monotonic_us()) {
            return;
        }
        self.closed = true;
        let permit = Permit {
            until: command.deadline_us,
            cancelled: Arc::default(),
        };
        let worker = permit.clone();
        let handle = tokio::spawn(async move {
            let wanted = command.hint.as_ref().and_then(alignment);
            let state = driver.run(wanted, worker).await?;
            Some(outcome(command, state))
        });
        self.pending = Some(Pending { permit, handle });
    }

    pub fn running(&self) -> bool {
        self.pending.is_some()
    }

    pub async fn finished(&mut self) -> Option<Result> {
        let job = self.pending.as_mut()?;
        let result = (&mut job.handle).await.ok().flatten();
        let live = job.permit.live();
        self.pending = None;
        if live {
            result
        } else {
            None
        }
    }
}

fn admitted(c: &KeyboardCommand, receiving: bool, now: Option<u64>) -> bool {
    now.is_some_and(|t| {
        c.deadline_us.saturating_sub(t) > 0 && c.deadline_us.saturating_sub(t) <= 250_000
    }) && c.lease_id.len() == 16
        && c.lease_id.iter().any(|b| *b != 0)
        && match &c.hint {
            None => !receiving && c.display_id.is_empty(),
            Some(h) => {
                receiving
                    && !c.read_locks
                    && protocol::valid_keyboard_hint(h)
                    && h.intent() != KeyboardIntent::Actual
            }
        }
}

fn alignment(h: &KeyboardHint) -> Option<KeyboardState> {
    if h.intent() != KeyboardIntent::Align {
        return None;
    }
    let language = match h.language.as_str() {
        "ru" => Language::Russian,
        "en" => Language::English,
        _ => return None,
    };
    Some(KeyboardState {
        language,
        locks: h.locks.map(|bits| Locks {
            caps: bits & 1 != 0,
            num: bits & 2 != 0,
        }),
    })
}

fn outcome(c: KeyboardCommand, state: KeyboardState) -> Result {
    let language = state.language.code();
    let different_on = c
        .hint
        .is_some_and(|hint| hint.language != language)
        .then_some(c.display_id);
    let locks = state
        .locks
        .filter(|_| c.read_locks)
        .map(|l| u32::from(l.caps) | (u32::from(l.num) << 1));
    Result {
        reading: KeyboardReading {
            lease_id: c.lease_id,
            language: language.into(),
            locks,
        },
        different_on,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_never_modifies_on_a_comparison_or_echoes_locks_back() {
        let mut c = KeyboardCommand {
            lease_id: vec![1; 16],
            deadline_us: 500_000,
            display_id: "one".into(),
            hint: Some(KeyboardHint {
                intent: KeyboardIntent::Compare as i32,
                language: "en".into(),
                locks: None,
            }),
            read_locks: false,
        };
        assert!(admitted(&c, true, Some(300_000)));
        for now in [None, Some(100), Some(500_000), Some(600_000)] {
            assert!(!admitted(&c, true, now));
        }
        assert!(!admitted(&c, false, Some(300_000)));
        assert_eq!(alignment(c.hint.as_ref().unwrap()), None);
        let state = KeyboardState {
            language: Language::Russian,
            locks: Some(Locks {
                caps: true,
                num: false,
            }),
        };
        let result = outcome(c.clone(), state);
        assert_eq!(result.different_on.as_deref(), Some("one"));
        assert_eq!(result.reading.locks, None);
        let hint = c.hint.as_mut().unwrap();
        hint.language = "ru".into();
        hint.intent = KeyboardIntent::Align as i32;
        hint.locks = Some(1);
        assert_eq!(alignment(hint), Some(state));
        assert_eq!(outcome(c, state).different_on, None);
    }
}
