//! Discovery has no authority: only a verified expected-peer TLS route can change last_address.
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use geometry::NodeId;
use tokio::sync::{mpsc, watch};

use super::Session;
use crate::discovery::{Advertisement, Beacon, Received, Table};

struct Runtime {
    state: watch::Sender<Advertisement>,
    events: mpsc::Receiver<Received>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Refresh {
    task: tokio::task::JoinHandle<()>,
    result: mpsc::Receiver<(
        NodeId,
        SocketAddr,
        Result<transport::manager::DiscoveryRoute, transport::manager::DiscoveryRouteError>,
    )>,
}

impl Drop for Refresh {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Scan = tokio::task::JoinHandle<Result<Vec<config::Candidate>, String>>;
const SCAN_INTERVAL: Duration = Duration::from_secs(5);
const MISSING_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Discovery {
    pub enabled: bool,
    advertise: bool,
    network: Option<Arc<config::NetworkConfig>>,
    follow_dhcp: bool,
    pub waiting: bool,
    scan: Option<Scan>,
    saving: Option<tokio::task::JoinHandle<Result<Ipv4Addr, String>>>,
    adapters: Vec<config::first_run::Candidate>,
    next_adapter_scan: Option<Instant>,
    next_service: Option<Instant>,
    runtime: Option<Runtime>,
    pub table: Table,
    refresh: Option<Refresh>,
    // Only trusted ids enter this map, so a forged stream cannot allocate arbitrary state.
    attempts: BTreeMap<NodeId, Instant>,
    last_warning: Option<Instant>,
}

impl Discovery {
    pub(super) fn follows_profile(&self) -> bool {
        self.follow_dhcp
    }

    pub(super) fn rescan(&mut self) {
        self.next_adapter_scan = None;
        self.next_service = None;
        self.table.clear();
        self.refresh = None;
        self.attempts.clear();
        self.runtime = None;
    }
}
impl Session {
    pub fn set_discovery_source(
        &mut self,
        settings: config::DiscoveryConfig,
        network: config::NetworkConfig,
        follow_dhcp: bool,
    ) {
        self.discovery.follow_dhcp = follow_dhcp && network.listen_adapter.is_some();
        self.discovery.waiting = self.discovery.follow_dhcp && self.listen.ip().is_loopback();
        self.discovery.enabled = settings.enabled;
        self.discovery.advertise = settings.advertise;
        self.discovery.network = Some(Arc::new(network));
        self.discovery.rescan();
    }

    fn discovery_advertisement(&self) -> Advertisement {
        Advertisement {
            enabled: self.discovery.enabled,
            advertise: self.discovery.advertise,
            beacon: Beacon {
                format: 1,
                node_id: crate::command::node_id_hex(&self.node_id),
                display_name: protocol::sanitize_system_name(&self.display_name),
                port: self.listen.port(),
                protocol_version: protocol::PROTOCOL_MAJOR,
                pairing_open: self.pairing.window().is_some(),
                system_name: protocol::sanitize_system_name(&self.local_hello.system_name),
                supports_pairing_requests: true,
            },
        }
    }

    pub(super) fn refresh_discovery_name(&self) {
        if let Some(runtime) = &self.discovery.runtime {
            let name = protocol::sanitize_system_name(&self.display_name);
            runtime.state.send_if_modified(|current| {
                if current.beacon.display_name == name {
                    return false;
                }
                current.beacon.display_name = name;
                true
            });
        }
    }

    fn start_discovery(&mut self) {
        self.discovery.runtime = None;
        if !self.discovery.enabled {
            return;
        }
        let interfaces: Vec<_> = self
            .discovery
            .adapters
            .iter()
            .map(|interface| {
                let mask = if interface.prefix_len == 0 {
                    0
                } else {
                    u32::MAX << (32 - interface.prefix_len)
                };
                (interface.address, Ipv4Addr::from(mask))
            })
            .collect();
        if interfaces.is_empty() {
            tracing::warn!("LAN discovery: no eligible configured IPv4 adapter");
            return;
        }
        match crate::discovery::spawn(interfaces, self.discovery_advertisement()) {
            Ok((state, events, task)) => {
                self.discovery.runtime = Some(Runtime {
                    state,
                    events,
                    task,
                });
                tracing::info!(port = crate::discovery::PORT, "LAN discovery started");
            }
            Err(error) => {
                tracing::warn!(%error, "LAN discovery unavailable; manual pairing remains available")
            }
        }
    }

    /// Adapter selection also governs TCP when multicast is disabled. Neither
    /// OS enumeration, a busy manager nor the config file lock may stall input.
    async fn poll_adapters(&mut self, now: Instant) {
        if let Some(task) = &self.discovery.saving {
            if !task.is_finished() {
                return;
            }
            let saved = self.discovery.saving.take().expect("finished write").await;
            match saved {
                Ok(Ok(ip)) => {
                    if let Some(network) = &mut self.discovery.network {
                        Arc::make_mut(network).listen_address = ip.to_string();
                    }
                }
                _ => tracing::warn!("cannot persist selected adapter DHCP address"),
            }
        }
        if let Some(task) = &self.discovery.scan {
            if !task.is_finished() {
                return;
            }
            match self.discovery.scan.take().expect("finished scan").await {
                Ok(Ok(adapters)) => self.install_adapters(adapters).await,
                Ok(Err(error)) => tracing::warn!(%error, "cannot follow the selected LAN adapter"),
                Err(error) => tracing::warn!(%error, "adapter scan failed"),
            }
            if self.discovery.waiting {
                self.discovery.next_adapter_scan = Some(now + MISSING_INTERVAL);
            }
            return;
        }
        let Some(network) = &self.discovery.network else {
            return;
        };
        let follow = self.discovery.follow_dhcp;
        if (!self.discovery.enabled && !follow)
            || self
                .discovery
                .next_adapter_scan
                .is_some_and(|due| now < due)
            || self.listen.is_ipv6()
            || (!follow && self.listen.ip().is_loopback())
        {
            return;
        }
        self.discovery.next_adapter_scan = Some(now + SCAN_INTERVAL);
        let network = Arc::clone(network);
        let manager = Arc::clone(&self.manager);
        let listen = self.listen;
        self.discovery.scan = Some(tokio::spawn(async move {
            let adapters = tokio::task::spawn_blocking(move || {
                if follow {
                    let stored = network
                        .listen_address
                        .parse()
                        .expect("validated IPv4 selection");
                    follow_selected_adapters(
                        stored,
                        config::first_run::lan_interfaces(),
                        network.listen_adapter.as_deref(),
                    )
                } else {
                    config::discoverable_interfaces(&network)
                }
            })
            .await
            .map_err(|error| error.to_string())?;
            if let Some(selected) = adapters.first().filter(|_| follow) {
                let address = SocketAddr::new(selected.address.into(), listen.port());
                if address != listen {
                    manager
                        .rebind_listener(address)
                        .await
                        .map_err(|error| error.to_string())?;
                }
            }
            Ok(adapters)
        }));
    }

    async fn install_adapters(&mut self, adapters: Vec<config::Candidate>) {
        if adapters.is_empty() && self.discovery.follow_dhcp && !self.discovery.waiting {
            self.interrupt_pairing();
        }
        self.discovery.waiting = adapters.is_empty() && self.discovery.follow_dhcp;
        if adapters != self.discovery.adapters {
            // Stop advertising the old selection even if the secondary
            // clipboard port is temporarily unavailable on the new one.
            self.discovery.runtime = None;
            self.discovery.adapters.clear();
            self.discovery.table.clear();
            self.discovery.refresh = None;
        } else if !self.discovery.enabled || self.discovery.runtime.is_some() {
            return;
        }
        if adapters.is_empty() {
            return;
        }
        if self.discovery.follow_dhcp {
            let selected = adapters[0].address;
            let (address, clipboard_address) =
                selected_listener_addresses(selected, self.listen, self.clipboard_listen);
            if address != self.listen {
                // The manager already bound this address before returning the scan.
                self.listen = address;
                #[cfg(feature = "audio")]
                if let Some(audio) = &self.audio {
                    audio.listener_changed(address);
                }
                let network = Arc::clone(self.discovery.network.as_ref().expect("configured scan"));
                if network.listen_address.parse::<Ipv4Addr>() != Ok(selected) {
                    let paths = self.paths.clone();
                    self.discovery.saving = Some(tokio::task::spawn_blocking(move || {
                        let pin = network.listen_adapter.as_deref();
                        config::first_run::save_listener(
                            &paths,
                            selected,
                            pin,
                            Some((&network.listen_address, pin)),
                        )?;
                        Ok(selected)
                    }));
                }
            }
            if clipboard_address != self.clipboard_listen {
                if let Some(clipboard) = self.clipboard.as_mut() {
                    match clipboard.rebind_listener(clipboard_address).await {
                        Ok(events) => self.clipboard_events = events,
                        Err(error) => {
                            tracing::warn!(%error, "cannot rebind clipboard to selected DHCP adapter");
                            return;
                        }
                    }
                    let mut out = clipboard
                        .set_local_image_support(self.capabilities.image_clipboard)
                        .await;
                    for (&peer, &(parent, version, supported, image_supported, remote, epoch)) in
                        &self.clipboard_links
                    {
                        clipboard.set_peer_session(peer, parent, epoch);
                        out.extend(
                            clipboard
                                .on_link_up(peer, parent, version, supported, remote)
                                .await,
                        );
                        out.extend(
                            clipboard
                                .set_peer_image_support(peer, image_supported)
                                .await,
                        );
                    }
                    self.apply_clipboard(out).await;
                }
                self.clipboard_listen = clipboard_address;
            }
        }
        self.discovery.adapters = adapters;
        self.start_discovery();
    }

    pub(super) async fn set_discovery(&mut self, enabled: bool) -> protocol::ipc::OpResult {
        let path = self.paths.config_file();
        let saved = tokio::task::spawn_blocking(move || {
            config::lock::update_locked(&path, |config| config.discovery.enabled = enabled)
        })
        .await;
        if !matches!(saved, Ok(Ok(()))) {
            return protocol::ipc::OpResult {
                ok: false,
                error_code: "DISCOVERY_WRITE".into(),
            };
        }
        self.discovery.enabled = enabled;
        self.discovery.rescan();
        protocol::ipc::OpResult {
            ok: true,
            error_code: String::new(),
        }
    }

    pub(super) async fn service_discovery(&mut self) {
        let now = Instant::now();
        if self.discovery.next_service.is_some_and(|due| now < due) {
            return;
        }
        self.discovery.next_service = Some(now + Duration::from_millis(50));
        self.poll_adapters(now).await;
        if !self.discovery.enabled {
            return;
        }
        self.discovery.table.expire(now);
        let pairing_open = self.pairing.window().is_some();
        if let Some(runtime) = self.discovery.runtime.as_ref() {
            runtime.state.send_if_modified(|current| {
                if current.beacon.pairing_open == pairing_open {
                    false
                } else {
                    current.beacon.pairing_open = pairing_open;
                    true
                }
            });
        }
        let result = self
            .discovery
            .refresh
            .as_mut()
            .and_then(|refresh| refresh.result.try_recv().ok());
        if let Some((peer, address, result)) = result {
            self.discovery.refresh = None;
            match result {
                Ok(
                    transport::manager::DiscoveryRoute::Verified
                    | transport::manager::DiscoveryRoute::Unchanged,
                ) if self.trust.is_trusted(&peer) => {
                    let mut updated = self.trust.clone();
                    updated.set_last_address(&peer, address.to_string());
                    match updated.save(&self.paths.trust_file()) {
                        Ok(_) => {
                            self.trust = updated;
                            tracing::info!(%peer, %address, "LAN discovery authenticated new peer route");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "cannot persist authenticated discovery route")
                        }
                    }
                }
                Err(error) if warning_due(self.discovery.last_warning, now) => {
                    tracing::warn!(%peer, %address, %error, "LAN discovery route rejected; trust and last_address unchanged");
                    self.discovery.last_warning = Some(now);
                }
                _ => {}
            }
        }
        self.discovery.attempts.retain(|peer, at| {
            self.trust.is_trusted(peer)
                && now.saturating_duration_since(*at) < Duration::from_secs(30)
        });
        for _ in 0..32 {
            let received = self
                .discovery
                .runtime
                .as_mut()
                .and_then(|runtime| runtime.events.try_recv().ok());
            let Some(received) = received else {
                break;
            };
            let Some(peer) = self.discovery.table.insert(self.node_id, &received, now) else {
                continue;
            };
            let Some(record) = self.trust.get(&peer).filter(|record| record.is_active()) else {
                continue;
            };
            if self.discovery.refresh.is_some()
                || record
                    .last_address
                    .as_deref()
                    .and_then(|address| address.parse::<SocketAddr>().ok())
                    == Some(received.address)
                || self.discovery.attempts.contains_key(&peer)
                || self.manager.members().await.contains(&peer)
            {
                continue;
            }
            self.discovery.attempts.insert(peer, now);
            let manager = std::sync::Arc::clone(&self.manager);
            let address = received.address;
            let (tx, result) = mpsc::channel(1);
            let task = tokio::spawn(async move {
                let outcome = manager.refresh_discovered_route(peer, address).await;
                let _ = tx.send((peer, address, outcome)).await;
            });
            self.discovery.refresh = Some(Refresh { task, result });
        }
    }
}

fn warning_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(30))
}

fn selected_listener_addresses(
    selected: Ipv4Addr,
    input: SocketAddr,
    clipboard: SocketAddr,
) -> (SocketAddr, SocketAddr) {
    (
        SocketAddr::new(selected.into(), input.port()),
        SocketAddr::new(selected.into(), clipboard.port()),
    )
}

fn follow_selected_adapters(
    stored: Ipv4Addr,
    mut available: Vec<config::Candidate>,
    pin: Option<&str>,
) -> Vec<config::Candidate> {
    let address = match config::heal_listen_address(stored, pin, &available) {
        config::ListenHeal::BindAsConfigured => stored,
        config::ListenHeal::Adopted(address) => address,
        config::ListenHeal::Unavailable => return Vec::new(),
    };
    available.retain(|c| c.address == address);
    available
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_listener_and_unselected_loopback_do_not_follow_other_adapters() {
        let saved = "192.168.1.5".parse().unwrap();
        let wifi = config::Candidate {
            index: 1,
            name: "Wi-Fi".into(),
            adapter_id: Some("WIFI".into()),
            address: "192.168.1.6".parse().unwrap(),
            prefix_len: 24,
            is_up: true,
            has_default_route: true,
        };
        assert!(follow_selected_adapters(saved, vec![wifi.clone()], None).is_empty());
        assert!(follow_selected_adapters(Ipv4Addr::LOCALHOST, vec![wifi.clone()], None).is_empty());
        assert!(follow_selected_adapters(saved, vec![wifi.clone(), wifi], Some("WIFI")).is_empty());
    }

    #[tokio::test]
    async fn dhcp_continues_without_multicast_and_the_file_lock_does_not_stop_the_session() {
        let mut fixture = super::super::test_support::build_live("dhcp-no-discovery").await;
        let s = &mut fixture.session;
        let path = s.paths.config_file();
        let mut config = config::Config::load(&path).unwrap();
        config.network.listen_address = "192.168.1.5".into();
        config.network.listen_adapter = Some("LAN".into());
        config.discovery.enabled = false;
        config.save(&path).unwrap();
        s.listen = "192.168.1.5:47901".parse().unwrap();
        s.clipboard_listen = "192.168.1.5:47902".parse().unwrap();
        s.set_discovery_source(config.discovery, config.network, true);
        let held = config::FileLock::acquire(&path).unwrap();
        // Supply already completed OS-enumeration / manager-bind results only.
        for adapters in [
            vec![],
            vec![config::Candidate {
                index: 3,
                name: "Ethernet".into(),
                adapter_id: Some("LAN".into()),
                address: "192.168.1.6".parse().unwrap(),
                prefix_len: 24,
                is_up: true,
                has_default_route: true,
            }],
        ] {
            let missing = adapters.is_empty();
            s.discovery.scan = Some(tokio::spawn(async move { Ok(adapters) }));
            s.discovery.next_service = None;
            tokio::time::timeout(Duration::from_secs(2), async {
                while s.discovery.scan.is_some() {
                    s.service_discovery().await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(s.discovery.waiting, missing);
            assert!(s.discovery.runtime.is_none());
        }
        assert_eq!(s.listen, "192.168.1.6:47901".parse().unwrap());
        assert_eq!(s.clipboard_listen, "192.168.1.6:47902".parse().unwrap());
        assert_eq!(
            config::Config::load(&path).unwrap().network.listen_address,
            "192.168.1.5"
        );
        drop(held);
        s.discovery.saving.take().unwrap().await.unwrap().unwrap();
        let saved = config::Config::load(&path).unwrap();
        assert_eq!(saved.network.listen_address, "192.168.1.6");
        assert_eq!(saved.network.listen_adapter.as_deref(), Some("LAN"));
        assert!(!saved.discovery.enabled);
        fixture.close().await;
    }

    #[test]
    fn selected_dhcp_address_moves_both_listeners_and_preserves_their_ports() {
        let old_input = "192.168.1.5:47901".parse().unwrap();
        let old_clipboard = "192.168.1.5:47902".parse().unwrap();
        let (input, clipboard) =
            selected_listener_addresses("192.168.1.6".parse().unwrap(), old_input, old_clipboard);
        assert_eq!(input, "192.168.1.6:47901".parse().unwrap());
        assert_eq!(clipboard, "192.168.1.6:47902".parse().unwrap());
    }

    #[test]
    fn rejected_route_warns_once_per_thirty_seconds() {
        let now = Instant::now();
        assert!(warning_due(None, now));
        assert!(!warning_due(Some(now), now));
        assert!(!warning_due(Some(now), now + Duration::from_secs(29)));
        assert!(warning_due(Some(now), now + Duration::from_secs(30)));
    }

    #[test]
    fn dhcp_follows_only_the_selected_adapter_and_keeps_an_existing_address() {
        let candidate = |index, name: &str, address: &str| config::Candidate {
            index,
            name: name.into(),
            adapter_id: Some(name.into()),
            address: address.parse().unwrap(),
            prefix_len: 24,
            is_up: true,
            has_default_route: true,
        };
        let old = candidate(2, "Ethernet", "192.168.1.5");
        let new = candidate(2, "Ethernet", "192.168.1.6");
        let vpn = candidate(3, "WireGuard", "10.0.0.2");
        assert_eq!(
            follow_selected_adapters(
                old.address,
                vec![vpn.clone(), new.clone()],
                Some("Ethernet")
            ),
            vec![new.clone()]
        );
        assert_eq!(
            follow_selected_adapters(old.address, vec![new, old.clone()], Some("Ethernet")),
            vec![old.clone()]
        );
        let wifi = candidate(2, "Wi-Fi", "192.168.1.7");
        assert!(
            follow_selected_adapters(old.address, vec![wifi.clone()], Some("Ethernet")).is_empty()
        );
        assert_eq!(
            follow_selected_adapters(
                old.address,
                vec![wifi.clone()],
                Some(config::first_run::AUTO_ADAPTER)
            ),
            vec![wifi.clone()]
        );
        assert!(follow_selected_adapters(old.address, vec![vpn], Some("Ethernet")).is_empty());
    }
}
