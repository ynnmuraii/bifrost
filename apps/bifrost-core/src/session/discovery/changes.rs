//! A change only invalidates a snapshot. Never take an address or grant
//! permission from a notification: the normal adapter policy selects again.
use std::io;

#[cfg(target_os = "linux")]
pub(super) struct Watch(std::fs::File);

#[cfg(target_os = "linux")]
impl Watch {
    pub fn new() -> io::Result<Self> {
        use std::os::fd::FromRawFd;

        // SAFETY: socket returns a newly owned descriptor on success. CLOEXEC
        // keeps this core-only subscription out of agents and other children.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is valid, exclusively owned and not wrapped elsewhere.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        // SAFETY: sockaddr_nl has only integers and reserved zero padding.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as _;
        addr.nl_groups = (libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_LINK) as u32;
        // SAFETY: addr is initialized and lives through bind; the kernel
        // assigns a port id and subscribes only to link and IPv4 notices.
        let rc = unsafe {
            libc::bind(
                fd,
                std::ptr::from_ref(&addr).cast(),
                std::mem::size_of_val(&addr) as _,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(file))
    }

    pub fn changed(&mut self) -> io::Result<bool> {
        use std::io::Read;
        // A short read discards the rest of a datagram. Bound even an
        // uninterrupted stream so the session still services input deadlines.
        for n in 0..16 {
            match self.0.read(&mut [0]) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(n > 0),
                Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => return Ok(true),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }
}

#[cfg(windows)]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(windows)]
use windows_sys::Win32::NetworkManagement::IpHelper;

// No pointer into a session crosses the callback boundary. A change to the
// host's addresses invalidates every local view, not only the first reader.
#[cfg(windows)]
static REVISION: AtomicUsize = AtomicUsize::new(0);

#[cfg(windows)]
unsafe extern "system" fn invalidate(
    _: *const core::ffi::c_void,
    _: *const IpHelper::MIB_UNICASTIPADDRESS_ROW,
    _: IpHelper::MIB_NOTIFICATION_TYPE,
) {
    REVISION.fetch_add(1, Ordering::Relaxed);
}

#[cfg(windows)]
pub(super) struct Watch {
    registration: usize,
    seen: usize,
}

#[cfg(windows)]
impl Watch {
    pub fn new() -> io::Result<Self> {
        Self::register(false)
    }

    fn register(initial: bool) -> io::Result<Self> {
        let mut handle = std::ptr::null_mut();
        let seen = REVISION.load(Ordering::Relaxed);
        // SAFETY: static callback, no borrowed context. The API initializes
        // the opaque registration on success; cancellation belongs to Drop.
        let error = unsafe {
            IpHelper::NotifyUnicastIpAddressChange(
                windows_sys::Win32::Networking::WinSock::AF_INET,
                Some(invalidate),
                std::ptr::null(),
                initial,
                &mut handle,
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok(Self {
            registration: handle as usize,
            seen,
        })
    }

    pub fn changed(&mut self) -> io::Result<bool> {
        let revision = REVISION.load(Ordering::Relaxed);
        Ok(std::mem::replace(&mut self.seen, revision) != revision)
    }
}

#[cfg(windows)]
impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: sole owner, outside the callback and without locks it needs.
        unsafe { IpHelper::CancelMibChangeNotify2(self.registration as _) };
    }
}

#[cfg(windows)]
#[test]
fn initial_ip_helper_notification_invalidates_a_snapshot_without_changing_system_addresses() {
    let mut watch = Watch::register(true).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !watch.changed().unwrap() {
        assert!(
            std::time::Instant::now() < deadline,
            "IP Helper did not call back"
        );
        std::thread::yield_now();
    }
}
