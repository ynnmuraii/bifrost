//! Local settings work must also run when the core has no usable address.
use std::net::Ipv4Addr;

use config::first_run::{self, Candidate, AUTO_ADAPTER};
use ui_text::{fill, text, Key};

use super::{short_error, Bridge, Command, Events, GuiEvent, Outcome, Paths, ViewModel};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub ip: String,
    pub name: String,
    id: Option<String>,
    index: u32,
}

impl Address {
    fn same_link(&self, other: &Self) -> bool {
        self.ip == other.ip
            && self.id == other.id
            && (self.id.is_some() || (self.index == other.index && self.name == other.name))
    }
}

fn addresses(interfaces: Vec<Candidate>) -> Vec<Address> {
    let mut list = Vec::with_capacity(interfaces.len());
    for c in interfaces {
        list.push(Address {
            ip: c.address.to_string(),
            name: c.name,
            id: c.adapter_id,
            index: c.index,
        });
    }
    list
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lan {
    pub candidates: Vec<Address>,
    pub choice: Option<String>,
    pub applied: Option<Outcome>,
    pub scanning: bool,
    pub saving: bool,
    stale: bool,
}

impl Lan {
    pub fn replace(&mut self, interfaces: Vec<Candidate>) {
        self.install(addresses(interfaces));
    }

    fn install(&mut self, incoming: Vec<Address>) {
        if let Some(ip) = self.choice.as_deref().filter(|ip| *ip != AUTO_ADAPTER) {
            self.stale |= !self
                .address(ip)
                .zip(unique(&incoming, ip))
                .is_some_and(|(a, b)| a.same_link(b));
        }
        self.candidates = incoming;
        self.scanning = false;
    }

    pub(super) fn select(&mut self, ip: &str) {
        if !self.saving && !self.scanning {
            self.choice = Some(ip.to_owned());
            self.stale = false;
            self.applied = None;
        }
    }

    pub fn address(&self, ip: &str) -> Option<&Address> {
        unique(&self.candidates, ip)
    }

    pub fn available(&self, ip: &str) -> bool {
        !self.stale
            && (ip == AUTO_ADAPTER || (super::is_lan_address(ip) && self.address(ip).is_some()))
    }

    pub fn options(&self, current: &str) -> Vec<String> {
        let mut options = Vec::with_capacity(self.candidates.len() + 2);
        for c in &self.candidates {
            if super::is_lan_address(&c.ip) && self.address(&c.ip).is_some() {
                options.push(c.ip.clone());
            }
        }
        if super::is_lan_address(current) && !options.iter().any(|ip| ip == current) {
            options.push(current.to_owned());
        }
        options
    }

    pub fn selected<'a>(&'a self, current: &'a str) -> Option<&'a str> {
        if let Some(choice) = self.choice.as_deref() {
            // Never silently substitute a different address for a stale selection.
            return Some(choice);
        }
        if current == AUTO_ADAPTER || super::is_lan_address(current) {
            return Some(current);
        }
        if current.is_empty() {
            return None;
        }
        self.candidates
            .iter()
            .map(|c| c.ip.as_str())
            .find(|ip| super::is_lan_address(ip) && self.address(ip).is_some())
    }
}

fn unique<'a>(candidates: &'a [Address], ip: &str) -> Option<&'a Address> {
    let mut matches = candidates.iter().filter(|c| c.ip == ip);
    let one = matches.next()?;
    matches.next().is_none().then_some(one)
}

#[derive(Debug)]
pub enum Job {
    Scan,
    Save(Box<Paths>, Option<Address>), // None is an explicit Auto selection
}

#[derive(Debug)]
pub enum Reply {
    Scanned(Vec<Candidate>),
    Saved { ip: Ipv4Addr, automatic: bool },
    Changed(Vec<Address>),
    Failed(String),
}

impl Job {
    /// Recheck the selection on the worker, never on the renderer thread.
    pub fn run(self, enumerate: impl FnOnce() -> Vec<Candidate>) -> Reply {
        let Self::Save(paths, selected) = self else {
            return Reply::Scanned(enumerate());
        };
        let result = if let Some(selected) = selected {
            let current = addresses(enumerate());
            if !unique(&current, &selected.ip).is_some_and(|c| selected.same_link(c)) {
                return Reply::Changed(current);
            }
            let address = selected.ip.parse().expect("address generated from IPv4");
            first_run::save_listener(&paths, address, selected.id.as_deref(), None)
                .map(|()| (address, false))
        } else {
            first_run::set_automatic_listener(&paths).map(|ip| (ip, true))
        };
        match result {
            Ok((ip, automatic)) => Reply::Saved { ip, automatic },
            Err(error) => Reply::Failed(error),
        }
    }

    pub(super) fn start(self, events: &Events) {
        let events = events.clone();
        tokio::spawn(async move {
            let result =
                tokio::task::spawn_blocking(move || self.run(first_run::lan_interfaces)).await;
            let _ = events.send(GuiEvent::Lan(result.ok())).await;
        });
    }
}

impl ViewModel {
    pub fn can_apply_lan(&self, selected: &str) -> bool {
        let lan = &self.settings.lan;
        let unconfirmed = lan.choice.is_none()
            && selected != AUTO_ADAPTER
            && self
                .workspace()
                .is_some_and(|w| w.network_issue() == Some(Key::SelectedNetworkWaiting));
        !unconfirmed && lan.available(selected)
    }

    pub fn lan_job(&self) -> Result<Job, Key> {
        let selected = self
            .selected_listener()
            .ok_or(Key::NoAddressIsSelectedPickOneInTheListAndPressApplyAgain)?;
        if !self.can_apply_lan(selected) {
            return Err(Key::LanChoiceChanged);
        }
        let paths = self
            .config
            .paths
            .as_ref()
            .ok_or(Key::TheSettingsDirectoriesAreUnknownRestartTheWindowWithoutSpecialFlags)?;
        Ok(Job::Save(
            Box::new(paths.clone()),
            self.settings.lan.address(selected).cloned(),
        ))
    }

    /// Only a completed save can authorize the caller to restart the service.
    pub fn lan_reply(&mut self, reply: Option<Reply>) -> bool {
        let lang = self.look.language;
        let lan = &mut self.settings.lan;
        lan.scanning = false;
        lan.saving = false;
        match reply {
            Some(Reply::Scanned(devices)) => lan.replace(devices),
            Some(Reply::Changed(devices)) => {
                lan.install(devices);
                lan.stale = true;
                lan.applied = None;
            }
            Some(Reply::Saved { ip, automatic }) => {
                self.config.listen_address = ip.to_string();
                self.config.automatic_lan = automatic;
                lan.choice = None;
                lan.applied = Some(Outcome::done(text(lang, Key::TheAddressIsSaved)));
                return true;
            }
            Some(Reply::Failed(error)) => {
                lan.applied = Some(Outcome::failed(fill(
                    lang,
                    Key::TheAddressWasNotSaved,
                    &[&short_error(&error)],
                )))
            }
            None => lan.applied = Some(Outcome::failed(text(lang, Key::LanCheckFailed))),
        }
        false
    }
}

impl Bridge {
    pub(super) fn lan_request(&mut self, save: bool) {
        let state = &self.view.settings;
        if state.lan.scanning
            || state.lan.saving
            || state.service.restart.is_some()
            || state.service.stopping.is_some()
        {
            return;
        }
        let job = if save {
            self.view.lan_job()
        } else {
            Ok(Job::Scan)
        };
        let lan = &mut self.view.settings.lan;
        match job {
            Err(key) => lan.applied = Some(Outcome::failed(text(self.view.look.language, key))),
            Ok(job) => {
                if self
                    .client
                    .commands
                    .as_ref()
                    .is_some_and(|tx| tx.try_send(Command::Lan(job)).is_ok())
                {
                    lan.scanning = !save;
                    lan.saving = save;
                    lan.applied = None;
                } else {
                    lan.applied = Some(Outcome::failed(text(
                        self.view.look.language,
                        Key::GuiQueueFull,
                    )));
                }
            }
        }
    }
}
