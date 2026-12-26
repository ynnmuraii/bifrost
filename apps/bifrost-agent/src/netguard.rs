//! The agent's no-network rule, checked at run time.
//!
//! `docs/03-architecture.md`, agent rule 1: the agent owns no network sockets. While the
//! agent was its own executable the Windows build proved it at link time (no Winsock import
//! in the file). With one executable for every role that proof is gone — the binary links
//! Winsock for the core — so the rule is now held by three independent checks:
//!
//! 1. **Dependencies** (`tests/no_network.rs`, CI): this crate's `cargo tree` must not
//!    contain the transport, TLS or identity crates, nor any source line that names a TCP/UDP
//!    socket type.
//! 2. **This module, at start**: the process must own no TCP, UDP or raw socket — which also
//!    catches anything inherited from the parent.
//! 3. **This module, while running**: the same check every [`PERIOD`]. A violation is a bug or
//!    an attack; the agent exits with [`EXIT_CODE`], which releases the input hooks (the core
//!    sees the process end and restarts it in `RECOVERY`).
//!
//! Local IPC (named pipe, unix-domain socket, the display server's own unix socket) is not
//! a network socket and is not reported. The check asks the OS about this process's own
//! sockets: `/proc` on Linux, the extended TCP/UDP tables (`iphlpapi`) on Windows.

use std::time::Duration;

/// How often the running agent re-checks.
const PERIOD: Duration = Duration::from_secs(2);

/// The exit code of an agent that found a network socket of its own.
pub const EXIT_CODE: u8 = 70;

/// Checks once, then keeps checking on a thread of its own.
///
/// `Err` carries the reason and means the agent must not start.
pub fn start() -> Result<(), String> {
    check()?;
    std::thread::Builder::new()
        .name("net-guard".to_owned())
        .spawn(|| loop {
            std::thread::sleep(PERIOD);
            if let Err(violation) = check() {
                tracing::error!(%violation, "agent network guard fired; exiting");
                eprintln!("bifrost agent: {violation}");
                std::process::exit(i32::from(EXIT_CODE));
            }
        })
        .map(|_| ())
        .map_err(|error| format!("cannot start the network guard thread: {error}"))
}

/// `Err` names the first network socket this process owns, or says the check cannot run.
fn check() -> Result<(), String> {
    match find_network_socket()? {
        None => Ok(()),
        Some(socket) => Err(format!(
            "the agent must own no network sockets (rule 1), but this process owns {socket}"
        )),
    }
}

/// A description of one network socket (TCP, UDP or raw) owned by this process, if any.
pub fn find_network_socket() -> Result<Option<String>, String> {
    imp::find_network_socket()
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::HashSet;
    use std::io::{BufRead, BufReader};

    /// The `/proc/net` tables whose rows carry a socket inode.
    const TABLES: [&str; 6] = ["tcp", "tcp6", "udp", "udp6", "raw", "raw6"];

    pub fn find_network_socket() -> Result<Option<String>, String> {
        let mut inodes = HashSet::new();
        let descriptors = std::fs::read_dir("/proc/self/fd")
            .map_err(|error| format!("cannot list /proc/self/fd: {error}"))?;
        for entry in descriptors.flatten() {
            // A descriptor can close between the listing and the read; that is not an error.
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let target = target.to_string_lossy();
            if let Some(inode) = target
                .strip_prefix("socket:[")
                .and_then(|rest| rest.strip_suffix(']'))
                .and_then(|inode| inode.parse::<u64>().ok())
            {
                inodes.insert(inode);
            }
        }
        if inodes.is_empty() {
            return Ok(None);
        }
        // Stream system-wide tables instead of retaining a copy of every row.
        let mut row = String::new();
        for table in TABLES {
            let path = format!("/proc/self/net/{table}");
            let read_error = |error| format!("cannot read {path}: {error}");
            let file = std::fs::File::open(&path).map_err(read_error)?;
            let mut reader = BufReader::with_capacity(4096, file);
            reader.skip_until(b'\n').map_err(read_error)?;
            loop {
                row.clear();
                if reader.read_line(&mut row).map_err(read_error)? == 0 {
                    break;
                }
                // `sl local rem st tx:rx tr:when retrnsmt uid timeout inode …`.
                let inode = row
                    .split_ascii_whitespace()
                    .nth(9)
                    .and_then(|field| field.parse::<u64>().ok());
                if let Some(inode) = inode.filter(|inode| inodes.contains(inode)) {
                    return Ok(Some(format!("a {table} socket (inode {inode})")));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
        MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL, UDP_TABLE_OWNER_PID,
    };

    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const NO_ERROR: u32 = 0;

    /// One extended-table query: how to call it and how wide its rows are.
    struct Table {
        name: &'static str,
        family: u32,
        row_size: usize,
        tcp: bool,
    }

    pub fn find_network_socket() -> Result<Option<String>, String> {
        let tables = [
            Table {
                name: "TCP/IPv4",
                family: AF_INET,
                row_size: size_of::<MIB_TCPROW_OWNER_PID>(),
                tcp: true,
            },
            Table {
                name: "TCP/IPv6",
                family: AF_INET6,
                row_size: size_of::<MIB_TCP6ROW_OWNER_PID>(),
                tcp: true,
            },
            Table {
                name: "UDP/IPv4",
                family: AF_INET,
                row_size: size_of::<MIB_UDPROW_OWNER_PID>(),
                tcp: false,
            },
            Table {
                name: "UDP/IPv6",
                family: AF_INET6,
                row_size: size_of::<MIB_UDP6ROW_OWNER_PID>(),
                tcp: false,
            },
        ];
        let pid = std::process::id().to_ne_bytes();
        // One growing scratch buffer for all four tables. Subsequent queries
        // usually fit without another trip through the OS size probe.
        let mut buffer = vec![0u8; 4096];
        for table in &tables {
            let bytes = query(table, &mut buffer)?;
            let Some((count, rows)) = bytes.split_first_chunk::<4>() else {
                return Err(format!("missing {} socket table header", table.name));
            };
            let count = u32::from_ne_bytes(*count) as usize;
            if count > rows.len() / table.row_size {
                return Err(format!("incomplete {} socket table", table.name));
            }
            // The PID is the final DWORD of every OWNER_PID row.
            if rows
                .chunks_exact(table.row_size)
                .take(count)
                .any(|row| row.ends_with(&pid))
            {
                return Ok(Some(format!("a {} socket", table.name)));
            }
        }
        Ok(None)
    }

    /// The raw table, grown until the OS stops asking for more room (sockets come and go
    /// between the size probe and the read).
    fn query<'a>(table: &Table, buffer: &'a mut Vec<u8>) -> Result<&'a [u8], String> {
        for _ in 0..8 {
            let mut size = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
            let data = buffer.as_mut_ptr().cast();
            // SAFETY: the initialized scratch buffer owns at least `size` writable bytes.
            let status = unsafe {
                if table.tcp {
                    GetExtendedTcpTable(
                        data,
                        &mut size,
                        0,
                        table.family,
                        TCP_TABLE_OWNER_PID_ALL,
                        0,
                    )
                } else {
                    GetExtendedUdpTable(data, &mut size, 0, table.family, UDP_TABLE_OWNER_PID, 0)
                }
            };
            match status {
                NO_ERROR => {
                    return buffer
                        .get(..size as usize)
                        .ok_or_else(|| format!("invalid {} socket table length", table.name))
                }
                ERROR_INSUFFICIENT_BUFFER => buffer.resize(size.saturating_add(4096) as usize, 0),
                other => {
                    return Err(format!(
                        "cannot read the {} socket table (error {other})",
                        table.name
                    ))
                }
            }
        }
        Err(format!(
            "the {} socket table kept growing while it was read",
            table.name
        ))
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    pub fn find_network_socket() -> Result<Option<String>, String> {
        Err("no socket inspection for this platform".to_owned())
    }
}
