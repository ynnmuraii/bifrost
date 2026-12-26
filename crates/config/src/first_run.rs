//! First run: the configuration file exists before anything reads it.
//!
//! `bifrost-core run` used to die on a missing `config.toml`, and the owner of the
//! machine is not a developer — AC-16 («настройка пары без CLI ≤3 мин») leaves no
//! room for editing TOML by hand. So the first `run` writes a valid file itself,
//! from the schema defaults plus what this host can say about its own network,
//! and `bifrost-gui` edits one field of it (`set_listen_address`) from its settings
//! screen.
//!
//! What the first run writes — every value documented in
//! `docs/config.example.toml` / `crates/config/examples-data/config.example.toml`:
//!
//! | key | value |
//! |---|---|
//! | `config_version` | [`SUPPORTED_CONFIG_VERSION`](crate::SUPPORTED_CONFIG_VERSION) |
//! | `node.display_name` | the hostname, trimmed |
//! | `node.can_own` | `true` |
//! | `node.claim_on_startup` | `true` on Windows, `false` elsewhere — the example's own comment, «Windows: true, ноутбуки: false» |
//! | `network.listen_address` | best active non-overlay LAN address, or loopback until one is selected |
//! | `network.listen_adapter` | local OS identity of that adapter, when available |
//! | everything else | the schema defaults, with clipboard sharing off |
//!
//! VPNs remain available for explicit selection. An empty LAN list is not
//! permission to listen on every interface.
//!
//! The chooser is pure ([`choose`], [`Candidate`]); only the enumeration knows a
//! platform. `bifrost-gui` calls [`lan_addresses`] and [`set_listen_address`];
//! `bifrost-core` calls [`ensure_config`].
//! A DHCP lease can also change while the app is off. [`heal_listen_address`] is the
//! pure restart decision: a matching subnet is not proof of adapter identity.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};

use crate::schema::{Config, NetworkConfig, NodeConfig};
use crate::Paths;

/// Explicitly allow a change of LAN adapter, never automatic VPN selection.
pub const AUTO_ADAPTER: &str = "auto";

/// One address the platform offered, with what is known about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The adapter name as the platform reports it: `Ethernet`, `wlan0`,
    /// `vEthernet (Default Switch)`, `VirtualBox Host-Only Network`.
    pub name: String,
    /// Local only. Interface indices may be reused across boots.
    pub adapter_id: Option<String>,
    /// The IPv4 address that adapter carries.
    pub address: Ipv4Addr,
    /// OS interface index for multicast membership and outgoing-interface selection.
    pub index: u32,
    /// IPv4 on-link subnet prefix length, used to reject off-LAN discovery hints.
    pub prefix_len: u8,
    /// The address the kernel would use to reach the internet, marked by the route
    /// probe ([`default_route_address`]) after the enumeration.
    pub has_default_route: bool,
    /// The interface reports itself up: `OperStatus = up` on Windows, `IFF_UP` on
    /// Unix.
    pub is_up: bool,
}

/// Adapter-name fragments that are never the LAN this node listens on.
///
/// Matched case-insensitively with `contains` against the platform's own name for
/// the interface, which is how each of them shows up in practice:
/// `vEthernet (Default Switch)` and other Hyper-V virtual adapters, `docker0`,
/// `WSL` (`vEthernet (WSL (Hyper-V firewall))`), `VirtualBox Host-Only Network` /
/// `vboxnet0`, `VMware Network Adapter VMnet8` / `vmnet1`, `loopback` /
/// the `lo`-named interface, `Bluetooth Network Connection`, the Npcap loopback and
/// the Radmin adapters. A physical `Ethernet`, `enp3s0` or `wlan0` never contains one
/// of these fragments.
///
/// VPN and overlay interfaces are **not** on this list: people do run Bifrost over
/// WireGuard, Tailscale and ZeroTier, so those are offered and remain selectable in the
/// settings screen. They are only *ranked* below the physical LAN ([`is_overlay`]), which
/// keeps the default address on the cable.
///
/// The match is a *name* rule and nothing more: an adapter whose name carries none
/// of these fragments — a proxy client's own tunnel, say — is offered by
/// [`lan_addresses`] like any other, which is why the GUI pins the address it
/// wants through [`set_listen_address`] instead of trusting the head of the list.
const VIRTUAL_ADAPTERS: &[&str] = &[
    "vethernet",
    "hyper-v",
    "docker",
    "wsl",
    "virtualbox",
    "vbox",
    "vmware",
    "vmnet",
    "loopback",
    "bluetooth",
    "npcap",
    "radmin",
];

/// Adapter-name prefixes of the bridges and veth pairs Linux creates: `br-1a2b3c`,
/// `veth9f0d`, `virbr0`. Matched as prefixes because the random suffix is what follows.
const VIRTUAL_PREFIXES: &[&str] = &["br-", "veth", "virbr"];

/// Adapter-name prefixes of VPN and overlay interfaces, matched as tokens (see
/// [`starts_with_token`]): WireGuard (`wg0`), OpenVPN (`tun0`, `tap0`), macOS/UTUN
/// (`utun3`), Tailscale (`tailscale0`, the FriendlyName `Tailscale`), ZeroTier (`zt…`
/// and `ZeroTier One [<node id>]`).
///
/// These are kept — a mesh is a working transport for Bifrost — but [`rank`] puts every
/// physical interface above them, so a laptop with both an Ethernet cable and Tailscale
/// still listens on the LAN by default.
const OVERLAY_PREFIXES: &[&str] = &[
    "tailscale",
    "wireguard",
    "zerotier",
    "wg",
    "utun",
    "tun",
    "tap",
    "zt",
];

/// The address the route probe "connects" to: `192.0.2.1` is TEST-NET-1
/// (RFC 5737), reserved for documentation and never routed, and port 9 is
/// discard. Nothing leaves the machine either way.
const PROBE_ADDRESS: &str = "192.0.2.1:9";

/// The machine's LAN IPv4 addresses, best candidate first.
///
/// Loopback, unspecified, link-local, multicast and virtual-adapter addresses are
/// left out by the same rules [`choose`] uses; VPN and overlay interfaces stay, below the
/// physical ones. When nothing qualifies the vector is empty and the caller's own fallback
/// applies.
pub fn lan_addresses() -> Vec<Ipv4Addr> {
    let mut offered = platform_candidates();
    mark_default_route(&mut offered, default_route_address());
    ranked_addresses(&offered)
}

/// Eligible, up LAN IPv4 interfaces in the same preference order as [`lan_addresses`].
///
/// Preserves each address, OS interface index and adapter name for multicast
/// discovery. No extra enumeration dependency is needed; unavailable indices and
/// down interfaces cannot join a group and are omitted.
pub fn lan_interfaces() -> Vec<Candidate> {
    let mut offered = platform_candidates();
    mark_default_route(&mut offered, default_route_address());
    offered.retain(|candidate| {
        candidate.is_up
            && candidate.index != 0
            && candidate.prefix_len <= 32
            && qualifies(&candidate)
    });
    offered.sort_by_key(|candidate| core::cmp::Reverse(rank(candidate)));
    offered
}

/// What a core start should do with a stored listen address that may be stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenHeal {
    /// The stored address is still usable: bind it without changing the config.
    BindAsConfigured,
    /// One safe replacement under the configured policy: bind and persist it.
    Adopted(Ipv4Addr),
    /// No safe replacement: report the candidates to the user rather than guessing.
    Unavailable,
}

/// Never pick a VPN implicitly, even on a machine with no other interface.
/// `lan_interfaces` is already ranked, with the default route first.
pub fn automatic_address(interfaces: &[Candidate]) -> Option<Ipv4Addr> {
    interfaces
        .iter()
        .find(|c| {
            !is_overlay(&c.name)
                && unique(interfaces.iter().filter(|other| other.address == c.address)).is_some()
        })
        .map(|c| c.address)
}

fn unique<'a>(mut candidates: impl Iterator<Item = &'a Candidate>) -> Option<&'a Candidate> {
    let candidate = candidates.next()?;
    candidates.next().is_none().then_some(candidate)
}

/// A legacy profile can learn its pin only while the original address exists.
pub fn adapter_for(address: Ipv4Addr, candidates: &[Candidate]) -> Option<&str> {
    unique(candidates.iter().filter(|c| c.address == address))?
        .adapter_id
        .as_deref()
}

/// `candidates` comes from `lan_interfaces`. Without a pin, a stale address is
/// ambiguous even if exactly one other computer interface shares its /24.
pub fn heal_listen_address(
    stored: Ipv4Addr,
    adapter: Option<&str>,
    candidates: &[Candidate],
) -> ListenHeal {
    if stored.is_unspecified() || stored.is_loopback() {
        return ListenHeal::BindAsConfigured;
    }
    let mut current = candidates.iter().filter(|c| c.address == stored);
    if let Some(live) = current.next() {
        if current.next().is_some() {
            return ListenHeal::Unavailable;
        }
        let matches = match adapter {
            None => true,
            Some(AUTO_ADAPTER) => !is_overlay(&live.name),
            Some(pin) => live.adapter_id.as_deref() == Some(pin),
        };
        return if matches {
            ListenHeal::BindAsConfigured
        } else {
            ListenHeal::Unavailable
        };
    }
    let replacement = match adapter {
        Some(AUTO_ADAPTER) => automatic_address(candidates),
        Some(pin) => unique(candidates.iter().filter(|c| {
            c.adapter_id.as_deref() == Some(pin)
                && c.address.octets()[..3] == stored.octets()[..3]
                && !is_overlay(&c.name)
        }))
        .map(|c| c.address),
        None => None,
    };
    match replacement {
        Some(ip) if unique(candidates.iter().filter(|c| c.address == ip)).is_some() => {
            ListenHeal::Adopted(ip)
        }
        _ => ListenHeal::Unavailable,
    }
}

/// Discovery is restricted to the same selection as the input/control listener.
pub fn discoverable_interfaces(network: &NetworkConfig) -> Vec<Candidate> {
    let Ok(listen) = network.listen_address.parse::<Ipv4Addr>() else {
        return Vec::new();
    };
    if listen.is_loopback() || (listen.is_unspecified() && !network.allow_any_interface) {
        return Vec::new();
    }
    let mut interfaces = lan_interfaces();
    interfaces.retain(|candidate| {
        if listen.is_unspecified() {
            return !is_overlay(&candidate.name);
        }
        candidate.address == listen
            && match network.listen_adapter.as_deref() {
                Some(AUTO_ADAPTER) => !is_overlay(&candidate.name),
                Some(pin) => candidate.adapter_id.as_deref() == Some(pin),
                None => true,
            }
    });
    interfaces
}

/// [`lan_addresses`]'s pure half: `candidates` filtered and ordered, best first.
///
/// The same list the settings screen offers, so a test can assert the order — and that an
/// overlay is still on it — without a network.
pub fn ranked_addresses(candidates: &[Candidate]) -> Vec<Ipv4Addr> {
    let ranked = ranked(candidates);
    // The same address on two adapters (a reconnected VPN, a stale tunnel) is one
    // address; the better position of the two wins.
    let mut addresses = Vec::with_capacity(ranked.len());
    for candidate in ranked {
        if !addresses.contains(&candidate.address) {
            addresses.push(candidate.address);
        }
    }
    addresses
}

/// The best LAN address of `candidates`, or `None` when none qualifies.
///
/// Pure — no platform calls, no clock, no I/O — so the rules are testable without
/// a network. The filters, in order:
///
/// 1. drop loopback (`127.0.0.0/8`), unspecified (`0.0.0.0`), link-local
///    (`169.254.0.0/16`), multicast, and RFC 2544 benchmarking (`198.18.0.0/15`)
///    addresses: they are not addresses another node on the LAN could dial;
/// 2. drop candidates whose name contains a virtual-adapter fragment
///    ([`VIRTUAL_ADAPTERS`]) or starts with a bridge/veth prefix: a Hyper-V switch or a
///    Docker bridge is not an address another computer reaches this one on;
/// 3. what is left ranks a physical interface above a VPN/overlay one ([`is_overlay`]),
///    and inside those two classes `has_default_route` above `is_up` — the address the
///    kernel already uses for the default route is the one the peers can reach — and the
///    first of the highest rank wins.
pub fn choose(candidates: &[Candidate]) -> Option<Ipv4Addr> {
    candidates
        .iter()
        .filter(qualifies)
        .min_by_key(|candidate| core::cmp::Reverse(rank(candidate)))
        .map(|candidate| candidate.address)
}

/// Restores a missing `config.toml` from its backup, or creates first-run defaults.
///
/// `Ok(true)` means it created defaults; `Ok(false)` means the primary already
/// existed or a validated backup was restored. An unusable backup is an error.
/// The written document passes [`Config::validate`]:
/// `config_version = 2`, a non-empty `display_name`, a non-empty
/// `listen_address`, `can_own = true`, `claim_on_startup` by host (see the module
/// docs) and the schema defaults everywhere else.
pub fn ensure_config(paths: &Paths) -> Result<bool, String> {
    let path = paths.config_file();
    if path.exists() {
        return Ok(false);
    }
    let interfaces = lan_interfaces();
    let listen = automatic_address(&interfaces);
    if listen.is_none() {
        eprintln!("warning: no active LAN adapter; listening locally until an address is selected");
    }
    // The directory first (the lock file lives in it, and the permission policy is this
    // function's job), then the lock: two first runs (two CLIs, a CLI racing a core's first
    // persistence) must not both decide the file is missing and write their own copy over the
    // other's (audit F17). The existence check is repeated inside the lock for that reason.
    create_config_dir(&path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    let _lock = crate::lock::FileLock::acquire(&path).map_err(|error| error.to_string())?;
    if path.exists() {
        return Ok(false);
    }
    // An interrupted older save may have left only the backup. Restore it
    // before first-run defaults can overwrite the user's configuration.
    if paths.config_backup_file().exists() {
        let recovered = Config::load(&path).map_err(|error| error.to_string())?;
        recovered.save(&path).map_err(|error| error.to_string())?;
        return Ok(false);
    }
    let mut config = default_config(listen);
    config.network.listen_adapter = listen
        .and_then(|ip| adapter_for(ip, &interfaces))
        .map(str::to_owned);
    config
        .save(&path)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(true)
}

/// Replaces `[network] listen_address` in the existing configuration and saves it
/// atomically.
///
/// A missing or damaged configuration is an error, not a silent reset — only
/// [`ensure_config`] creates one.
pub fn set_listen_address(paths: &Paths, address: Ipv4Addr) -> Result<(), String> {
    let candidates = lan_interfaces();
    save_listener(paths, address, adapter_for(address, &candidates), None)
}

/// Saves explicit consent to choose another physical LAN at startup.
pub fn set_automatic_listener(paths: &Paths) -> Result<Ipv4Addr, String> {
    let address = automatic_address(&lan_interfaces()).ok_or("no active LAN adapter")?;
    save_listener(paths, address, Some(AUTO_ADAPTER), None)?;
    Ok(address)
}

/// An automatic refresh must not overwrite a concurrent manual selection.
pub fn save_listener(
    paths: &Paths,
    address: Ipv4Addr,
    adapter: Option<&str>,
    expected: Option<(&str, Option<&str>)>,
) -> Result<(), String> {
    let path = paths.config_file();
    let _lock = crate::lock::FileLock::acquire(&path).map_err(|error| error.to_string())?;
    let mut config = Config::load(&path).map_err(|error| error.to_string())?;
    if let Some((old_address, old_adapter)) = expected {
        if config.network.listen_address != old_address
            || config.network.listen_adapter.as_deref() != old_adapter
        {
            return Err("listener selection changed while refreshing the adapter".to_owned());
        }
    }
    config.network.listen_address = address.to_string();
    config.network.listen_adapter = adapter.map(str::to_owned);
    if address.is_unspecified() {
        // `NetworkConfig::validate` refuses an unspecified address without the
        // explicit flag («только с явным `allow_any_interface = true`»); a flag the
        // file already carries is never taken away here.
        config.network.allow_any_interface = true;
    }
    config
        .save(&path)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// `candidates` after the filters, ordered best-first.
///
/// The single source of the preference order, shared by [`choose`] and
/// [`lan_addresses`] so the head of the list is always what [`choose`] picks.
fn ranked(candidates: &[Candidate]) -> Vec<&Candidate> {
    let mut kept: Vec<&Candidate> = candidates.iter().filter(qualifies).collect();
    // A stable sort, so equal ranks keep the platform's own order.
    kept.sort_by_key(|candidate| core::cmp::Reverse(rank(candidate)));
    kept
}

/// The filters of [`choose`], as one predicate.
fn qualifies(candidate: &&Candidate) -> bool {
    let address = candidate.address;
    !address.is_loopback()
        && !address.is_unspecified()
        && !address.is_link_local()
        && !address.is_multicast()
        && !is_benchmarking(address)
        && !is_virtual(&candidate.name)
}

/// RFC 2544 reserves 198.18.0.0/15 for benchmarking, not peer-reachable LAN use.
fn is_benchmarking(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    octets[0] == 198 && (18..=19).contains(&octets[1])
}

/// The preference score of one qualifying candidate: higher is better.
///
/// A physical interface outranks every overlay, however the overlay is routed: a laptop
/// with a cable and a WireGuard tunnel listens on the cable by default, and the tunnel
/// address stays offered one position down. Inside each class `has_default_route`
/// outranks `is_up`: an up interface the kernel refuses to route through is still
/// unreachable, and a route the platform cannot see as up (a tunnel mid-handshake) still
/// carries the traffic. Equal scores are left to the platform's own order by the stable
/// sort in [`ranked`].
fn rank(candidate: &Candidate) -> u8 {
    let mut score = if is_overlay(&candidate.name) {
        0
    } else {
        0b100
    };
    if candidate.has_default_route {
        score |= 0b10;
    }
    if candidate.is_up {
        score |= 0b01;
    }
    score
}

/// Whether `name` is an interface nothing outside this machine can reach through:
/// loopback, a Hyper-V/WSL/VirtualBox/VMware switch, or a Linux bridge/veth pair.
fn is_virtual(name: &str) -> bool {
    let lowered = name.trim().to_lowercase();
    lowered == "lo"
        || VIRTUAL_ADAPTERS
            .iter()
            .any(|fragment| lowered.contains(*fragment))
        || VIRTUAL_PREFIXES
            .iter()
            .any(|prefix| lowered.starts_with(*prefix))
}

/// Whether `name` is a VPN or overlay interface: kept, but ranked below physical ones.
fn is_overlay(name: &str) -> bool {
    let name = name.trim();
    OVERLAY_PREFIXES
        .iter()
        .any(|prefix| starts_with_token(name, prefix))
}

/// Whether `name` starts with the ASCII `token` as a whole word.
///
/// The substring rule this replaces matched `tun` inside `Ethernet (Tuning)` and `wg`
/// inside `enp3s0_wg`. A token is the word itself (`Tailscale`), the word and a number
/// (`wg0`, `tun0`, `utun3`, `tailscale0`), ZeroTier's `zt` followed by its hex network id,
/// or the word and a separator (`WireGuard Tunnel`, `ZeroTier One [<node id>]`). Anything
/// else is a different word: `tuning` is not `tun`.
fn starts_with_token(name: &str, token: &str) -> bool {
    let Some((prefix, rest)) = name.split_at_checked(token.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(token) {
        return false;
    }
    match rest.chars().next() {
        None => true,
        Some(c) if c.is_ascii_digit() => true,
        Some(c) if token == "zt" && c.is_ascii_hexdigit() => true,
        Some(c) => !c.is_alphanumeric(),
    }
}

/// The first-run document: the documented ownership defaults and the schema
/// defaults everywhere else.
fn default_config(listen: Option<Ipv4Addr>) -> Config {
    Config {
        config_version: crate::SUPPORTED_CONFIG_VERSION,
        node: NodeConfig {
            display_name: hostname(),
            can_own: true,
            // «Windows: true, ноутбуки: false» — the example's own comment. A Windows
            // desktop is the machine the user is sitting at; a laptop joining somebody
            // else's workspace must not claim ownership of it on every start.
            claim_on_startup: cfg!(windows),
        },
        network: NetworkConfig {
            listen_address: listen.unwrap_or(Ipv4Addr::LOCALHOST).to_string(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The hostname, trimmed; the schema's own default when the platform will not
/// say — an empty `display_name` is a useless label in the GUI.
fn hostname() -> String {
    platform_hostname().unwrap_or_else(|| NodeConfig::default().display_name)
}

/// The hostname from the operating system, when it has one.
#[cfg(unix)]
fn platform_hostname() -> Option<String> {
    // The kernel's own name first: `$HOSTNAME` is a shell variable and is absent
    // from a systemd service environment.
    let kernel = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let trimmed = kernel.trim();
    if !trimmed.is_empty() {
        return Some(trimmed.to_owned());
    }
    std::env::var("HOSTNAME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// The hostname from the environment: Windows always exports `COMPUTERNAME` to
/// every process, which is the same string `GetComputerNameExW` would return for
/// the `ComputerNameDnsHostname` flavour the GUI shows next to an address.
#[cfg(windows)]
fn platform_hostname() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// Neither documented platform: no hostname, so the schema's own default label.
#[cfg(not(any(windows, unix)))]
fn platform_hostname() -> Option<String> {
    None
}

/// The directory that will hold `config.toml`, owner-only.
///
/// `docs/03-architecture.md`, «Файлы и пути»: «Каталоги создаются с правами
/// только для пользователя: ACL на текущий SID в Windows, 0700 в Linux». On Unix
/// this crate sets `0700` itself — it owns the documented paths and makes no
/// platform calls of its own. On Windows the owner-only ACL is `identity`'s
/// business (`identity::acl`, for keys; `identity::atomic::create_private_dir`,
/// which `bifrost-core` runs over these very directories before it reads the
/// configuration), so this only creates the directory — the same thing
/// [`crate::save_atomic`] would do, made explicit so the permission does not depend on
/// the caller's umask.
#[cfg(unix)]
fn create_config_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let directory = config_dir_of(path);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&directory)?;
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
}

/// Windows: create the directory, ACL left to the identity layer (see the Unix
/// twin and [`crate::save_atomic`]).
#[cfg(windows)]
fn create_config_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(config_dir_of(path))
}

#[cfg(not(any(windows, unix)))]
fn create_config_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(config_dir_of(path))
}

/// The directory of `config.toml`, never empty (a bare file name means "here").
fn config_dir_of(path: &Path) -> PathBuf {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// What this host's OS says about its interfaces; empty when the call fails.
///
/// `has_default_route` is left `false` here: the route probe is the same on every
/// platform and marks it in [`mark_default_route`].
#[cfg(windows)]
fn platform_candidates() -> Vec<Candidate> {
    win32::candidates()
}

#[cfg(unix)]
fn platform_candidates() -> Vec<Candidate> {
    posix::candidates()
}

/// Neither documented platform: no interface enumeration, which is an empty list,
/// which is the documented fallback — never a panic.
#[cfg(not(any(windows, unix)))]
fn platform_candidates() -> Vec<Candidate> {
    Vec::new()
}

/// The address the kernel would use for the default route — without a packet
/// leaving the machine.
///
/// A connected UDP socket transmits nothing until it is written to, so binding
/// `0.0.0.0:0` and connecting to a documentation address asks the routing table
/// which source it would pick. `None` when there is no route at all, which is the
/// host that gets the fallback.
fn default_route_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(PROBE_ADDRESS).ok()?;
    match socket.local_addr() {
        Ok(SocketAddr::V4(address)) => Some(*address.ip()),
        // A v6-only route (or nothing at all) leaves this node with no candidate
        // the chooser can use.
        _ => None,
    }
}

/// `has_default_route` on whichever candidate holds the probe's answer.
///
/// The probe can name an address the platform list does not have — a route through
/// a tunnel the enumeration skipped — and an address without a name cannot be
/// filtered for virtual adapters, so none is invented here.
fn mark_default_route(candidates: &mut [Candidate], probe: Option<Ipv4Addr>) {
    let Some(probe) = probe else {
        return;
    };
    for candidate in candidates.iter_mut() {
        if candidate.address == probe {
            candidate.has_default_route = true;
        }
    }
}

/// Win32 interface enumeration for [`platform_candidates`].
///
/// `GetAdaptersAddresses` is the only source that carries both halves the chooser
/// needs: the friendly name, which is what makes the virtual-adapter filter
/// possible, and `OperStatus`, the `is_up` of the tie-break.
#[cfg(windows)]
#[allow(unsafe_code)]
mod win32 {
    use std::mem::size_of;
    use std::net::Ipv4Addr;

    use super::Candidate;
    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper;
    use windows_sys::Win32::NetworkManagement::Ndis;
    use windows_sys::Win32::Networking::WinSock;

    /// Every unicast IPv4 address this host's adapters carry.
    ///
    /// Anycast, multicast and DNS entries are skipped with the flags; link-local
    /// addresses are still offered here and dropped by the chooser, so no rule
    /// lives in two places.
    pub(super) fn candidates() -> Vec<Candidate> {
        let Some(adapters) = adapters() else {
            return Vec::new();
        };
        let mut found = Vec::new();
        // SAFETY: `adapters.ptr` is the linked list the API built inside the memory
        // `adapters` owns, which stays alive for the whole walk because `adapters`
        // lives to the end of this function.
        unsafe {
            let mut adapter = adapters.ptr;
            while !adapter.is_null() {
                let name = wide_text((*adapter).FriendlyName);
                // GetAdaptersAddresses supplies a stable, NUL-terminated adapter name
                // independent of the translatable FriendlyName and transient IfIndex.
                let id = (*adapter).AdapterName;
                let adapter_id = if id.is_null() {
                    None
                } else {
                    std::ffi::CStr::from_ptr(id.cast())
                        .to_str()
                        .ok()
                        .filter(|value| !value.is_empty())
                        .map(|value| format!("win:{value}"))
                };
                let is_up = (*adapter).OperStatus == Ndis::IfOperStatusUp;
                let mut address = (*adapter).FirstUnicastAddress;
                while !address.is_null() {
                    if let Some(ipv4) = sockaddr_ipv4((*address).Address) {
                        found.push(Candidate {
                            name: name.clone(),
                            adapter_id: adapter_id.clone(),
                            address: ipv4,
                            index: (*adapter).Anonymous1.Anonymous.IfIndex,
                            prefix_len: (*address).OnLinkPrefixLength,
                            has_default_route: false,
                            is_up,
                        });
                    }
                    address = (*address).Next;
                }
                adapter = (*adapter).Next;
            }
        }
        found
    }

    /// The adapter list together with the memory it points into.
    struct Adapt {
        /// Kept alive so the linked list stays valid; the pointer into it is `ptr`.
        _words: Vec<u64>,
        ptr: *mut IpHelper::IP_ADAPTER_ADDRESSES_LH,
    }

    /// The two-call pattern `GetAdaptersAddresses` documents: measure, then fill.
    ///
    /// `None` means the call itself failed — the caller then has no addresses, which
    /// is the same answer as an empty list, and never a panic. An empty answer
    /// (no adapters at all) arrives as a null pointer, handled like a failure.
    fn adapters() -> Option<Adapt> {
        let flags = IpHelper::GAA_FLAG_SKIP_ANYCAST | IpHelper::GAA_FLAG_SKIP_MULTICAST;
        let mut size = 0u32;
        // SAFETY: the measuring call writes only `size`; the null buffer is what asks
        // for the size, and a null address pointer is what asks for that buffer.
        let measured = unsafe {
            IpHelper::GetAdaptersAddresses(
                WinSock::AF_INET as u32,
                flags,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if measured == 0 {
            return Some(Adapt {
                _words: Vec::new(),
                ptr: std::ptr::null_mut(),
            });
        }
        if measured != ERROR_BUFFER_OVERFLOW {
            return None;
        }
        // The linked-list structs are 8-byte aligned, so the buffer is allocated in
        // `u64` words rather than bytes.
        let words = usize::try_from(size)
            .ok()?
            .div_ceil(size_of::<u64>())
            .max(1);
        let mut words = vec![0u64; words];
        let ptr = words
            .as_mut_ptr()
            .cast::<IpHelper::IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the buffer is at least `size` bytes and aligned for the structs the
        // API writes into it; the API writes nothing beyond the size it was given.
        let written = unsafe {
            IpHelper::GetAdaptersAddresses(
                WinSock::AF_INET as u32,
                flags,
                std::ptr::null(),
                ptr,
                &mut size,
            )
        };
        if written != 0 {
            return None;
        }
        Some(Adapt { _words: words, ptr })
    }

    /// The IPv4 address inside a `SOCKET_ADDRESS`, or `None` for anything else.
    fn sockaddr_ipv4(address: WinSock::SOCKET_ADDRESS) -> Option<Ipv4Addr> {
        let minimum = i32::try_from(size_of::<WinSock::SOCKADDR_IN>()).unwrap_or(i32::MAX);
        if address.lpSockaddr.is_null() || address.iSockaddrLength < minimum {
            return None;
        }
        // SAFETY: the API reports at least `SOCKADDR_IN` bytes at this pointer, and
        // the family is checked before the cast that reads the wider struct.
        unsafe {
            if (*address.lpSockaddr).sa_family != WinSock::AF_INET {
                return None;
            }
            let inet = &*address.lpSockaddr.cast::<WinSock::SOCKADDR_IN>();
            // `S_addr` holds the address in network byte order *in memory*, so the
            // register value is byte-swapped on a little-endian machine — and
            // `Ipv4Addr::from` reads the unswapped (first octet in the most
            // significant byte) integer.
            Some(Ipv4Addr::from(u32::from_be(inet.sin_addr.S_un.S_addr)))
        }
    }

    /// A `PWSTR` as a Rust `String`, for the adapter names the filter reads.
    fn wide_text(pointer: windows_sys::core::PWSTR) -> String {
        if pointer.is_null() {
            return String::new();
        }
        // SAFETY: `pointer` is a live NUL-terminated wide string — either the
        // adapter's `FriendlyName`, or the empty string.
        let length = unsafe { wide_length(pointer) };
        // SAFETY: `pointer` is a NUL-terminated wide string, so the `length` code
        // units before its terminator are initialized UTF-16.
        let units = unsafe { std::slice::from_raw_parts(pointer, length) };
        String::from_utf16_lossy(units)
    }

    /// The length of a NUL-terminated wide string, in code units.
    ///
    /// # Safety
    /// `pointer` must be a readable, NUL-terminated `*const u16`.
    unsafe fn wide_length(pointer: *const u16) -> usize {
        let mut length = 0;
        // SAFETY: the NUL terminator guaranteed by the caller stops the scan inside
        // the same allocation the string lives in.
        while unsafe { *pointer.add(length) } != 0 {
            length += 1;
        }
        length
    }
}

/// Unix interface enumeration for [`platform_candidates`].
///
/// `getifaddrs` is the portable answer to the same two questions Win32 answers:
/// the interface name and the `IFF_UP` flag. Each entry of the list carries one
/// address, so there is no inner loop to walk.
#[cfg(unix)]
#[allow(unsafe_code)]
mod posix {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;

    use super::Candidate;

    /// Every unicast IPv4 address this host's interfaces carry.
    ///
    /// Down interfaces are offered too, with `is_up = false`: the chooser decides.
    pub(super) fn candidates() -> Vec<Candidate> {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: `getifaddrs` writes exactly this one pointer, and returns non-zero
        // (leaving it null) on any failure, which is the empty answer.
        if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
            return Vec::new();
        }
        let mut found = Vec::new();
        #[cfg(target_os = "linux")]
        let mut links = std::collections::BTreeMap::new();
        // SAFETY: the call above succeeded, so `head` starts a `Next`-terminated list
        // that nothing mutates and that `freeifaddrs`, at the end of this block,
        // releases as the list the API allocated.
        unsafe {
            let mut adapter = head;
            while !adapter.is_null() {
                // `ifa_flags` is `c_uint` on Linux and `c_int` on the BSDs, so the
                // comparison is made in one unsigned type.
                let is_up = ((*adapter).ifa_flags as u32 & libc::IFF_UP as u32) != 0;
                let address = (*adapter).ifa_addr;
                #[cfg(target_os = "linux")]
                if !address.is_null() && (*address).sa_family == libc::AF_PACKET as _ {
                    // Linux getifaddrs supplies a sockaddr_ll for each link. A changed
                    // or randomized address requires explicit reselection, never a guess.
                    let link = &*address.cast::<libc::sockaddr_ll>();
                    if link.sll_halen == 6 && link.sll_ifindex > 0 && link.sll_addr[..6] != [0; 6] {
                        links.insert(link.sll_ifindex as u32, link.sll_addr);
                    }
                }
                if let Some(ipv4) = sockaddr_ipv4(address) {
                    found.push(Candidate {
                        name: name_of((*adapter).ifa_name),
                        adapter_id: None,
                        address: ipv4,
                        prefix_len: sockaddr_ipv4((*adapter).ifa_netmask)
                            .and_then(|mask| {
                                let mask = u32::from(mask);
                                let prefix = mask.leading_ones();
                                (mask == u32::MAX.checked_shl(32 - prefix).unwrap_or(0))
                                    .then_some(prefix as u8)
                            })
                            .unwrap_or(33),
                        // SAFETY: the live `ifaddrs` entry owns a NUL-terminated name.
                        index: libc::if_nametoindex((*adapter).ifa_name),
                        has_default_route: false,
                        is_up,
                    });
                }
                adapter = (*adapter).ifa_next;
            }
            libc::freeifaddrs(head);
        }
        #[cfg(target_os = "linux")]
        for candidate in &mut found {
            if let Some([a, b, c, d, e, f, _, _]) = links.get(&candidate.index) {
                candidate.adapter_id =
                    Some(format!("linux:{a:02x}{b:02x}{c:02x}{d:02x}{e:02x}{f:02x}"));
            }
        }
        found
    }

    /// An interface name as a Rust `String` (`lo`, `eth0`, `enp3s0`).
    fn name_of(pointer: *mut libc::c_char) -> String {
        if pointer.is_null() {
            return String::new();
        }
        // SAFETY: `ifa_name` is a NUL-terminated string the list owns.
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }

    /// The IPv4 address inside an `ifa_addr`, or `None` for anything else.
    fn sockaddr_ipv4(pointer: *mut libc::sockaddr) -> Option<Ipv4Addr> {
        if pointer.is_null() {
            return None;
        }
        // SAFETY: the pointer comes from a live `ifaddrs` entry, and the family is
        // checked before the cast that reads the wider struct the entry points at.
        unsafe {
            if (*pointer).sa_family != libc::AF_INET as libc::sa_family_t {
                return None;
            }
            let inet = &*pointer.cast::<libc::sockaddr_in>();
            // `s_addr` holds the address in network byte order *in memory*, so the
            // register value is byte-swapped on a little-endian machine — and
            // `Ipv4Addr::from` reads the unswapped (first octet in the most
            // significant byte) integer.
            Some(Ipv4Addr::from(u32::from_be(inet.sin_addr.s_addr)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An up LAN candidate. `lan_interfaces` has already applied the platform
    /// filters before the heal sees this list.
    fn candidate(name: &str, address: Ipv4Addr) -> Candidate {
        Candidate {
            name: name.to_owned(),
            adapter_id: Some(name.to_owned()),
            address,
            index: 1,
            prefix_len: 24,
            is_up: true,
            has_default_route: false,
        }
    }

    #[test]
    fn a_dead_stored_address_adopts_the_only_replacement_on_its_lan() {
        let stored = Ipv4Addr::new(192, 168, 31, 37);
        let replacement = Ipv4Addr::new(192, 168, 31, 38);
        let candidates = [
            candidate("Tailscale", Ipv4Addr::new(100, 105, 129, 122)),
            candidate("Ethernet 6", replacement),
        ];

        assert_eq!(
            heal_listen_address(stored, Some("Ethernet 6"), &candidates),
            ListenHeal::Adopted(replacement)
        );
    }

    #[test]
    fn an_address_that_is_still_live_binds_as_configured() {
        let stored = Ipv4Addr::new(192, 168, 31, 38);
        let candidates = [
            candidate("Ethernet 6", stored),
            candidate("wlan0", Ipv4Addr::new(192, 168, 31, 39)),
        ];

        assert_eq!(
            heal_listen_address(stored, Some("Ethernet 6"), &candidates),
            ListenHeal::BindAsConfigured
        );
    }

    #[test]
    fn an_unspecified_listener_binds_as_configured() {
        let candidates = [candidate("Ethernet", Ipv4Addr::new(192, 168, 31, 38))];

        assert_eq!(
            heal_listen_address(Ipv4Addr::UNSPECIFIED, None, &candidates),
            ListenHeal::BindAsConfigured
        );
    }

    #[test]
    fn a_loopback_listener_binds_as_configured() {
        // Every integration test binds 127.0.0.1; discovery no-ops there too.
        let candidates = [candidate("Ethernet", Ipv4Addr::new(127, 0, 0, 2))];

        assert_eq!(
            heal_listen_address(Ipv4Addr::LOCALHOST, None, &candidates),
            ListenHeal::BindAsConfigured
        );
    }

    #[test]
    fn an_overlay_on_the_same_subnet_is_not_a_replacement() {
        let stored = Ipv4Addr::new(192, 168, 31, 37);
        let candidates = [candidate("tailscale0", Ipv4Addr::new(192, 168, 31, 38))];

        assert_eq!(
            heal_listen_address(stored, Some("Ethernet 6"), &candidates),
            ListenHeal::Unavailable
        );
    }

    #[test]
    fn two_replacements_on_the_same_pinned_adapter_are_ambiguous() {
        let stored = Ipv4Addr::new(192, 168, 31, 37);
        let candidates = [
            candidate("Ethernet 6", Ipv4Addr::new(192, 168, 31, 38)),
            candidate("Ethernet 6", Ipv4Addr::new(192, 168, 31, 39)),
        ];

        assert_eq!(
            heal_listen_address(stored, Some("Ethernet 6"), &candidates),
            ListenHeal::Unavailable
        );
    }

    #[test]
    fn only_explicit_auto_can_switch_adapters_and_never_chooses_a_vpn() {
        let old = Ipv4Addr::new(192, 168, 1, 10);
        let other = candidate("Wi-Fi", Ipv4Addr::new(192, 168, 1, 11));
        let vpn = candidate("wg0", Ipv4Addr::new(192, 168, 1, 12));
        let available = [vpn, other.clone()];
        for pin in [None, Some("Ethernet")] {
            assert_eq!(
                heal_listen_address(old, pin, &available),
                ListenHeal::Unavailable
            );
        }
        assert_eq!(
            heal_listen_address(other.address, Some("Ethernet"), &available),
            ListenHeal::Unavailable
        );
        assert_eq!(
            heal_listen_address(old, Some(AUTO_ADAPTER), &available),
            ListenHeal::Adopted(other.address)
        );
        assert_eq!(automatic_address(&available[..1]), None);
        let offline = default_config(None);
        assert_eq!(offline.network.listen_address, "127.0.0.1");
        assert!(!offline.network.allow_any_interface);
    }

    #[test]
    fn dhcp_uses_identity_not_interface_name_index_or_subnet_alone() {
        let old = Ipv4Addr::new(192, 168, 1, 10);
        let mut renamed = candidate("renamed", Ipv4Addr::new(192, 168, 1, 11));
        renamed.index = 9;
        renamed.adapter_id = Some("original".into());
        let impostor = candidate("Ethernet", Ipv4Addr::new(192, 168, 1, 12));
        assert_eq!(
            heal_listen_address(old, Some("original"), &[impostor, renamed.clone()]),
            ListenHeal::Adopted(renamed.address)
        );
        assert_eq!(
            heal_listen_address(old, Some("original"), &[renamed.clone(), renamed]),
            ListenHeal::Unavailable
        );
    }

    #[test]
    fn a_replacement_on_another_subnet_is_not_adopted() {
        let stored = Ipv4Addr::new(192, 168, 31, 37);
        let candidates = [
            candidate("Ethernet 6", Ipv4Addr::new(192, 168, 32, 38)),
            candidate("wlan0", Ipv4Addr::new(10, 0, 0, 4)),
        ];

        assert_eq!(
            heal_listen_address(stored, Some("Ethernet 6"), &candidates),
            ListenHeal::Unavailable
        );
    }
}
