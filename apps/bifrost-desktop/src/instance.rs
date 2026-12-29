use std::ffi::OsString;
use std::io;
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Gui,
    Tray,
}
impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Gui => "gui",
            Self::Tray => "tray",
        }
    }
}

pub enum InstanceOutcome {
    Started(InstanceGuard),
    Existing,
}

/// Keep this guard alive for the entire role lifetime. OS locks survive neither
/// normal exit nor a crash; configuration paths never affect instance identity.
pub struct InstanceGuard {
    platform: platform::Guard,
    stop: Arc<AtomicBool>,
    listener: Mutex<Option<JoinHandle<()>>>,
}

/// An existing GUI is signalled to show before returning `Existing`.
pub fn acquire(role: Role) -> io::Result<InstanceOutcome> {
    // Clean cutover in 0.4.0: the namespace is the product name. A still-running
    // 0.3.x window (namespace `multideskflow`) is therefore not detected — close
    // it before installing 0.4.0. Two cores would conflict on the input port
    // anyway, and the self-updater stops the old process before the restart.
    acquire_named(role, "bifrost", true)
}
/// Serialize simultaneous login and explicit tray launches. This guard must
/// not take the window's show endpoint, or a manual launch could disappear.
pub fn acquire_launcher() -> io::Result<InstanceOutcome> {
    acquire_named(Role::Gui, "bifrost-launcher", false)
}

const CLIPBOARD_WINDOW: &str = "bifrost-clipboard";

/// The panel has no main window, service or tray of its own.
pub fn acquire_clipboard() -> io::Result<InstanceOutcome> {
    acquire_named(Role::Gui, CLIPBOARD_WINDOW, true)
}

pub fn show_clipboard(flags: &[OsString]) -> io::Result<()> {
    if platform::signal_role(CLIPBOARD_WINDOW, Role::Gui).is_ok() {
        return Ok(());
    }
    let mut args = Vec::with_capacity(flags.len() + 1);
    args.push(OsString::from("--clipboard"));
    args.extend_from_slice(flags);
    spawn_role(Role::Gui, &args)
}

fn acquire_named(role: Role, namespace: &str, signal: bool) -> io::Result<InstanceOutcome> {
    match platform::acquire(role, namespace)? {
        Some(platform) => Ok(InstanceOutcome::Started(InstanceGuard {
            platform,
            stop: Arc::new(AtomicBool::new(false)),
            listener: Mutex::new(None),
        })),
        None => {
            if role == Role::Gui && signal {
                signal_named(namespace)?;
            }
            Ok(InstanceOutcome::Existing)
        }
    }
}
impl InstanceGuard {
    /// Install once after creating the GUI context. The callback runs on a
    /// background thread and must dispatch focus/show commands to that context.
    pub fn set_show_handler(&self, callback: impl Fn() + Send + 'static) -> io::Result<()> {
        let mut listener = self
            .listener
            .lock()
            .map_err(|_| io::Error::other("show listener poisoned"))?;
        if listener.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "show handler already installed",
            ));
        }
        *listener = Some(self.platform.listen(self.stop.clone(), callback)?);
        Ok(())
    }
}
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.platform.wake();
        if let Ok(listener) = self.listener.get_mut() {
            if let Some(thread) = listener.take() {
                let _ = thread.join();
            }
        }
    }
}

/// The tray's "my icon is on screen" flag, raised by the tray itself once the desktop really
/// shows it (a StatusNotifierWatcher took the item, the taskbar accepted the icon) and lowered
/// when the icon goes away. A running tray process alone proves nothing: on a desktop whose
/// tray host is not up yet it runs and shows nothing.
#[derive(Clone)]
pub struct TrayReady(Arc<platform::Ready>);
impl TrayReady {
    pub fn set(&self, ready: bool) {
        self.0.set(ready);
    }
}
impl InstanceGuard {
    /// The readiness flag of a tray guard; `None` for any other role.
    pub fn tray_ready(&self) -> Option<TrayReady> {
        self.platform.ready().map(TrayReady)
    }
}

/// Whether a live tray of this user has its icon on screen right now.
/// An inaccessible marker is not evidence that the icon is missing. Launchers
/// still require a positive result before they can hide the existing window.
pub fn tray_is_ready() -> io::Result<bool> {
    platform::tray_is_ready("bifrost")
}

/// How long a launcher waits for the tray's icon before it tells the user it is missing.
pub const TRAY_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Makes sure the tray icon is on screen: starts the tray unless it is already showing, and
/// waits up to `timeout` for the icon. `Err` means there is no icon, and the caller must not
/// leave the user with nothing (keep its window, say why).
pub fn start_tray(args: &[OsString], timeout: Duration) -> io::Result<()> {
    start_tray_from(&std::env::current_exe()?, args, timeout)
}

/// Start the tray from a verified replacement path, even when the caller's image was unlinked.
pub fn start_tray_from(
    exe: &std::path::Path,
    args: &[OsString],
    timeout: Duration,
) -> io::Result<()> {
    if tray_is_ready().unwrap_or(false) {
        return Ok(());
    }
    if !tray_is_running() {
        spawn_role_from(exe, Role::Tray, args)?;
    }
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if tray_is_ready().unwrap_or(false) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "the tray icon did not appear",
    ))
}
/// Ask the old tray to remove its icon and exit before an updater restart.
pub fn stop_tray() -> io::Result<()> {
    platform::signal_role("bifrost", Role::Tray)
}
/// Probe the instance lock, not icon readiness: an icon can vanish before its process exits.
pub fn tray_is_running() -> bool {
    !matches!(platform::acquire(Role::Tray, "bifrost"), Ok(Some(_)))
}
/// Stop an existing tray and wait for its instance lock, not only its icon, to disappear.
pub fn stop_tray_and_wait(timeout: Duration) -> io::Result<bool> {
    if !tray_is_running() {
        return Ok(false);
    }
    if let Err(error) = stop_tray() {
        if tray_is_running() {
            return Err(error);
        }
    }
    let deadline = std::time::Instant::now() + timeout;
    while tray_is_running() {
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the old tray did not exit",
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(true)
}
fn signal_named(namespace: &str) -> io::Result<()> {
    // A second launch can acquire the existence result before the first launch
    // finishes publishing its endpoint. Bound that startup race to half a second.
    for attempt in 0..50 {
        match platform::signal_role(namespace, Role::Gui) {
            Ok(()) => return Ok(()),
            Err(error) if attempt == 49 => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    unreachable!()
}

/// Start another role of the current executable without inheriting stdio.
/// `args` are the original global arguments, not a role subcommand.
pub fn spawn_role(role: Role, args: &[OsString]) -> io::Result<()> {
    spawn_role_from(&std::env::current_exe()?, role, args)
}

fn role_command(exe: &std::path::Path, role: Role, args: &[OsString]) -> Command {
    let mut command = Command::new(exe);
    command.arg(role.name()).args(args);
    command
}

fn spawn_role_from(exe: &std::path::Path, role: Role, args: &[OsString]) -> io::Result<()> {
    let mut command = role_command(exe, role, args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: only async-signal-safe libc calls run in the forked child; no Rust state is touched.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                match libc::fork() {
                    -1 => Err(io::Error::last_os_error()),
                    0 => Ok(()),
                    // The role is adopted by init. The launching core may exec immediately,
                    // so it must not own a long-lived child or a Rust reaper thread.
                    _ => libc::_exit(0),
                }
            });
        }
    }
    let mut child = command.spawn()?;
    #[cfg(unix)]
    {
        let status = child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!("role launcher exited: {status}")));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = &mut child;
    }
    Ok(())
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    };
    use std::path::{Path, PathBuf};

    /// `$XDG_RUNTIME_DIR` (or its systemd default `/run/user/<uid>`) when it is there; `/tmp`
    /// only as the fallback. The runtime dir is private to the user and cleared at logout, so a
    /// stale lock or socket cannot outlive the session and nobody else can pre-create the name.
    fn instance_directory(namespace: &str, create: bool) -> io::Result<PathBuf> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                // SAFETY: geteuid has no preconditions.
                let uid = unsafe { libc::geteuid() };
                Some(PathBuf::from(format!("/run/user/{uid}")))
            });
        directory_in(runtime.as_deref(), Path::new("/tmp"), namespace, create)
    }

    pub(super) fn directory(namespace: &str) -> io::Result<PathBuf> {
        instance_directory(namespace, true)
    }

    // `gui.sock` belongs to core IPC, never a fallback for the instance protocol.
    fn signal_path(directory: &Path, role: Role) -> PathBuf {
        directory.join(format!("{}-instance.sock", role.name()))
    }

    /// A runtime directory is trusted only when it is an absolute, real directory that this
    /// user owns and nobody else can enter; it is never created here.
    fn trusted_runtime_dir(path: &Path, uid: u32) -> bool {
        path.is_absolute()
            && fs::symlink_metadata(path).is_ok_and(|metadata| {
                metadata.is_dir()
                    && metadata.uid() == uid
                    && metadata.permissions().mode() & 0o077 == 0
            })
    }

    pub(super) fn directory_in(
        runtime: Option<&Path>,
        fallback: &Path,
        namespace: &str,
        create: bool,
    ) -> io::Result<PathBuf> {
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let path = match runtime.filter(|runtime| trusted_runtime_dir(runtime, uid)) {
            Some(runtime) => runtime.join(namespace),
            None => fallback.join(format!("{namespace}-{uid}")),
        };
        if create {
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe instance directory",
            ));
        }
        Ok(path)
    }
    /// The published marker has a lock held only while the tray reports readiness.
    pub struct Ready {
        path: PathBuf,
        held: Mutex<Option<File>>,
    }
    impl Ready {
        pub fn set(&self, ready: bool) {
            let Ok(mut held) = self.held.lock() else {
                return;
            };
            if !ready {
                let _ = fs::remove_file(&self.path);
                *held = None;
                return;
            }
            if held.is_some() {
                return;
            }
            // Publish a new inode already locked. A reader probing a stale inode
            // cannot briefly take the instance lock or block a starting tray.
            let temporary = self.path.with_extension("ready.tmp");
            let Ok(mut file) = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&temporary)
            else {
                return;
            };
            // SAFETY: file owns this live descriptor and flock only borrows it.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return;
            }
            if write!(file, "{}", std::process::id())
                .and_then(|()| fs::rename(&temporary, &self.path))
                .is_ok()
            {
                *held = Some(file);
            } else {
                let _ = fs::remove_file(temporary);
            }
        }
    }
    pub struct Guard {
        lock: File,
        socket: Option<(UnixListener, PathBuf)>,
        ready: Option<Arc<Ready>>,
    }
    pub fn acquire(role: Role, namespace: &str) -> io::Result<Option<Guard>> {
        let directory = directory(namespace)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory.join(format!("{}.lock", role.name())))?;
        // SAFETY: the fd is live and flock borrows it only for this call.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(error);
        }
        let socket = {
            let path = signal_path(&directory, role);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let listener = UnixListener::bind(&path)?;
            Some((listener, path))
        };
        let ready = if role == Role::Tray {
            // Holding the lock, so whatever marker is here belongs to a dead tray.
            let ready = Ready {
                path: directory.join("tray.ready"),
                held: Mutex::new(None),
            };
            ready.set(false);
            Some(Arc::new(ready))
        } else {
            None
        };
        Ok(Some(Guard {
            lock,
            socket,
            ready,
        }))
    }
    impl Guard {
        pub fn ready(&self) -> Option<Arc<Ready>> {
            self.ready.clone()
        }
        pub fn wake(&self) {
            if let Some((listener, _)) = &self.socket {
                // SAFETY: the listener owns this live fd. Shutdown wakes blocking
                // accept on its cloned fd without queueing a synthetic show.
                unsafe {
                    libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR);
                }
            }
        }
        pub fn listen(
            &self,
            stop: Arc<AtomicBool>,
            callback: impl Fn() + Send + 'static,
        ) -> io::Result<JoinHandle<()>> {
            let listener = self
                .socket
                .as_ref()
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "tray has no show listener")
                })?
                .0
                .try_clone()?;
            thread::Builder::new()
                .name("gui-show".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                if stop.load(Ordering::Acquire) {
                                    break;
                                }
                                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                                let mut message = [0; 5];
                                if stream.read_exact(&mut message).is_ok() && &message == b"show\n"
                                {
                                    callback();
                                }
                            }
                            Err(_) => break,
                        }
                    }
                })
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(ready) = &self.ready {
                ready.set(false);
            }
            if let Some((listener, path)) = self.socket.take() {
                drop(listener);
                // Unlink while still holding the lock: a replacement must not
                // publish its socket before this guard removes the old one.
                let _ = fs::remove_file(path);
            }
            // A concurrent fork can retain this open file description until
            // exec despite O_CLOEXEC. Closing our fd alone would leave its
            // flock held by that child, so release the lock explicitly.
            // SAFETY: the guard owns this live fd and its exclusive flock.
            unsafe {
                libc::flock(self.lock.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
    /// An unlocked marker is stale, even if its old PID now names a live process.
    pub fn tray_is_ready(namespace: &str) -> io::Result<bool> {
        let path = instance_directory(namespace, false)?.join("tray.ready");
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        probe_marker(file)
    }

    pub(super) fn probe_marker(file: File) -> io::Result<bool> {
        // The tray holds an exclusive lock. Readers must not make a stale
        // marker look ready to another reader probing the same inode.
        match file.try_lock_shared() {
            Ok(()) => {
                // A concurrent fork may keep this open file description alive
                // until exec, so closing our descriptor alone is not enough.
                file.unlock()?;
                Ok(false)
            }
            Err(fs::TryLockError::WouldBlock) => Ok(true),
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }
    pub fn signal_role(namespace: &str, role: Role) -> io::Result<()> {
        let directory = instance_directory(namespace, false)?;
        UnixStream::connect(signal_path(&directory, role))?.write_all(b"show\n")
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER},
        System::Threading::{
            CreateEventW, CreateMutexW, GetCurrentProcess, OpenEventW, OpenProcessToken,
            ResetEvent, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
            SYNCHRONIZATION_SYNCHRONIZE,
        },
        UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY},
    };
    struct Handle(HANDLE);
    // SAFETY: these kernel handles can be waited/signalled/closed across threads.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    fn handle(raw: HANDLE) -> io::Result<Handle> {
        if raw.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Handle(raw))
        }
    }
    pub(super) fn name(namespace: &str, role: Role, suffix: &str) -> io::Result<Vec<u16>> {
        let mut token = null_mut();
        // SAFETY: output storage is valid and the current process pseudo-handle is valid.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = handle(token)?;
        let mut size = 0;
        unsafe {
            GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size);
        }
        // usize storage provides the alignment required by TOKEN_USER.
        let mut storage = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                storage.as_mut_ptr().cast(),
                size,
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let user = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() };
        let sid = unsafe {
            std::slice::from_raw_parts(
                user.User.Sid.cast::<u8>(),
                GetLengthSid(user.User.Sid) as usize,
            )
        };
        let mut identity = String::new();
        use std::fmt::Write;
        for byte in sid {
            let _ = write!(identity, "{byte:02x}");
        }
        Ok(
            format!("Local\\{namespace}-{identity}-{}-{suffix}", role.name())
                .encode_utf16()
                .chain(Some(0))
                .collect(),
        )
    }
    /// The tray's "icon is on screen" flag.
    pub struct Ready(Handle);
    impl Ready {
        pub fn set(&self, ready: bool) {
            // SAFETY: the handle is live for as long as the marker is.
            unsafe {
                if ready {
                    SetEvent(self.0 .0);
                } else {
                    ResetEvent(self.0 .0);
                }
            }
        }
    }
    pub struct Guard {
        _mutex: Handle,
        event: Option<Arc<Handle>>,
        ready: Option<Arc<Ready>>,
    }
    pub fn acquire(role: Role, namespace: &str) -> io::Result<Option<Guard>> {
        let mutex_name = name(namespace, role, "instance")?;
        let raw = unsafe { CreateMutexW(null(), 0, mutex_name.as_ptr()) };
        let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let mutex = handle(raw)?;
        if existing {
            return Ok(None);
        }
        let ready = if role == Role::Tray {
            // Manual reset: the tray raises it once its icon is on screen and lowers it when
            // the icon goes away; a launcher only ever looks at it.
            let ready_name = name(namespace, role, "ready")?;
            Some(Arc::new(Ready(handle(unsafe {
                CreateEventW(null(), 1, 0, ready_name.as_ptr())
            })?)))
        } else {
            None
        };
        let event = {
            let event_name = name(namespace, role, "show")?;
            Some(Arc::new(handle(unsafe {
                CreateEventW(null(), 0, 0, event_name.as_ptr())
            })?))
        };
        Ok(Some(Guard {
            _mutex: mutex,
            event,
            ready,
        }))
    }
    impl Guard {
        pub fn ready(&self) -> Option<Arc<Ready>> {
            self.ready.clone()
        }
        pub fn wake(&self) {
            if let Some(event) = &self.event {
                // SAFETY: the guard keeps the event handle live.
                unsafe {
                    SetEvent(event.0);
                }
            }
        }
        pub fn listen(
            &self,
            stop: Arc<AtomicBool>,
            callback: impl Fn() + Send + 'static,
        ) -> io::Result<JoinHandle<()>> {
            let event = self.event.clone().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "tray has no show listener")
            })?;
            thread::Builder::new()
                .name("gui-show".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        if unsafe { WaitForSingleObject(event.0, INFINITE) } != WAIT_OBJECT_0 {
                            break;
                        }
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        callback();
                    }
                })
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            // Clones of the marker outlive the guard (the tray keeps one inside its icon
            // service); the flag must not.
            if let Some(ready) = &self.ready {
                ready.set(false);
            }
        }
    }
    pub fn tray_is_ready(namespace: &str) -> io::Result<bool> {
        let name = name(namespace, Role::Tray, "ready")?;
        // The event dies with the tray process, so a crashed tray is never "ready".
        let raw = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        if raw.is_null() {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(error)
            };
        }
        let event = Handle(raw);
        match unsafe { WaitForSingleObject(event.0, 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
    pub fn signal_role(namespace: &str, role: Role) -> io::Result<()> {
        let name = name(namespace, role, "show")?;
        let event = handle(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) })?;
        // A foreground launcher can grant the existing GUI activation rights.
        // Background launches may lack those rights; showing still must work.
        // SAFETY: ASFW_ANY is a documented process-id sentinel.
        unsafe {
            AllowSetForegroundWindow(ASFW_ANY);
        }
        if unsafe { SetEvent(event.0) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn kernel_names_are_per_session_not_global() {
        // `Global\` would make a second logon session of the same user believe the first one's
        // window and tray are its own, and start nothing.
        let name = platform::name("bifrost", Role::Gui, "show").unwrap();
        let text = String::from_utf16(&name[..name.len() - 1]).unwrap();
        assert!(text.starts_with("Local\\bifrost-"), "{text}");
        assert!(text.ends_with("-gui-show"), "{text}");
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    fn scratch(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("bifrost-dir-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        path
    }

    #[test]
    fn dropping_a_guard_releases_the_lock_before_a_forked_child_execs() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        let namespace = format!("bifrost-fork-release-test-{}", std::process::id());
        let InstanceOutcome::Started(gui) = acquire_named(Role::Gui, &namespace, false).unwrap()
        else {
            panic!("first GUI must start");
        };
        gui.set_show_handler(|| {}).unwrap();
        let (parent, child) = UnixStream::pair().unwrap();
        // SAFETY: the child only calls async-signal-safe read and _exit before
        // exiting. Keep its inherited descriptors live until the parent probes.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let mut byte = 0u8;
            unsafe {
                libc::read(child.as_raw_fd(), (&mut byte as *mut u8).cast(), 1);
                libc::_exit(0);
            }
        }
        drop(gui);
        let socket_removed = !platform::directory(&namespace)
            .unwrap()
            .join("gui-instance.sock")
            .exists();
        let replacement = acquire_named(Role::Gui, &namespace, false);
        // Always release and reap the child, including when the assertion fails.
        use std::io::Write;
        (&parent).write_all(&[1]).unwrap();
        let mut status = 0;
        // SAFETY: pid is our live child and status is valid output storage.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(
            socket_removed,
            "the old socket must be removed before return"
        );
        assert!(matches!(replacement.unwrap(), InstanceOutcome::Started(_)));
    }

    #[test]
    fn the_instance_directory_lives_in_the_private_runtime_dir() {
        let runtime = scratch("runtime");
        let fallback = scratch("fallback-a");
        let dir = platform::directory_in(Some(&runtime), &fallback, "ns", true).unwrap();
        assert_eq!(dir, runtime.join("ns"));
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(std::fs::read_dir(&fallback).unwrap().next().is_none());
    }

    #[test]
    fn instance_signals_never_reach_or_remove_the_core_socket() {
        use std::os::unix::net::UnixListener;
        let ns = format!("bf-roles-{}", std::process::id());
        let dir = platform::directory(&ns).unwrap();
        let core = UnixListener::bind(dir.join("gui.sock")).unwrap();
        core.set_nonblocking(true).unwrap();
        for role in [Role::Gui, Role::Tray] {
            let InstanceOutcome::Started(guard) = acquire_named(role, &ns, false).unwrap() else {
                panic!("isolated role must be available");
            };
            let (send, receive) = std::sync::mpsc::channel();
            guard
                .set_show_handler(move || {
                    send.send(()).unwrap();
                })
                .unwrap();
            platform::signal_role(&ns, role).unwrap();
            receive.recv_timeout(Duration::from_secs(2)).unwrap();
            drop(guard);
            assert!(dir.join("gui.sock").exists());
            assert_eq!(core.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        }
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn readiness_probe_does_not_create_an_instance_directory() {
        let runtime = scratch("inspect");
        let target = runtime.join("absent");
        let result = platform::directory_in(Some(&runtime), &runtime, "absent", false);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(!target.exists());
        std::fs::remove_dir(runtime).unwrap();
    }

    #[test]
    fn concurrent_readers_do_not_make_a_stale_marker_look_ready() {
        let namespace = format!("bifrost-readers-{}", std::process::id());
        let marker = platform::directory(&namespace).unwrap().join("tray.ready");
        std::fs::write(&marker, std::process::id().to_string()).unwrap();
        let reader = std::fs::File::open(&marker).unwrap();
        reader.try_lock_shared().unwrap();
        assert!(!platform::tray_is_ready(&namespace).unwrap());
        reader.unlock().unwrap();
        std::fs::remove_file(marker).unwrap();
    }

    #[test]
    fn an_inherited_probe_descriptor_cannot_keep_a_stale_marker_locked() {
        let dir = scratch("probe");
        let marker = dir.join("tray.ready");
        std::fs::write(&marker, std::process::id().to_string()).unwrap();
        // Like fork, try_clone retains the same open file description.
        let inherited = std::fs::File::open(&marker).unwrap();
        assert!(!platform::probe_marker(inherited.try_clone().unwrap()).unwrap());
        let next = std::fs::File::open(&marker).unwrap();
        next.try_lock()
            .expect("an earlier probe must not retain a lock");
        assert!(platform::probe_marker(inherited).unwrap());
        drop(next);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reused_live_pid_without_a_ready_tray_is_not_readiness() {
        let namespace = format!("bifrost-stale-test-{}", std::process::id());
        let marker = platform::directory(&namespace).unwrap().join("tray.ready");
        // An unrelated live process may have reused the PID of a crashed tray.
        std::fs::write(&marker, std::process::id().to_string()).unwrap();
        assert!(!platform::tray_is_ready(&namespace).unwrap());
        use std::os::fd::AsRawFd;
        let stale_probe = std::fs::File::open(&marker).unwrap();
        // SAFETY: this descriptor belongs to the test and is held until after
        // the new marker is published.
        assert_eq!(
            unsafe { libc::flock(stale_probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let InstanceOutcome::Started(guard) = acquire_named(Role::Tray, &namespace, false).unwrap()
        else {
            panic!("the stale marker must not hold the tray lock");
        };
        let ready = guard.tray_ready().unwrap();
        ready.set(true);
        assert!(platform::tray_is_ready(&namespace).unwrap());
        drop(stale_probe);
        ready.set(false);
        assert!(!platform::tray_is_ready(&namespace).unwrap());
        drop(guard);
    }

    #[test]
    fn a_missing_or_untrusted_runtime_dir_falls_back_to_the_per_uid_tmp_directory() {
        let fallback = scratch("fallback-b");
        let missing = fallback.join("does-not-exist");
        let dir = platform::directory_in(Some(&missing), &fallback, "ns", true).unwrap();
        assert!(dir.starts_with(&fallback) && dir.file_name().unwrap() != "ns");
        assert!(!missing.exists(), "the runtime dir must never be created");

        let shared = scratch("shared");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dir = platform::directory_in(Some(&shared), &fallback, "ns", true).unwrap();
        assert!(
            dir.starts_with(&fallback),
            "a group/world-accessible dir is not trusted"
        );
        assert!(!shared.join("ns").exists());

        let none = platform::directory_in(None, Path::new(&fallback), "ns", true).unwrap();
        assert_eq!(none, dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacement_role_command_uses_verified_exe_and_preserves_path_arguments() {
        let exe = std::path::Path::new("new installation/bifrost");
        let args = [OsString::from("--root"), OsString::from("root folder")];
        let command = role_command(exe, Role::Tray, &args);
        assert_eq!(command.get_program(), exe.as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["tray", "--root", "root folder"]
        );
    }
    #[test]
    fn role_identity_and_existing_instance_decision() {
        assert_ne!(Role::Gui.name(), Role::Tray.name());
    }
    #[test]
    fn exclusive_roles_release_and_show_headlessly() {
        let namespace = format!("bifrost-instance-test-{}", std::process::id());
        let InstanceOutcome::Started(gui) = acquire_named(Role::Gui, &namespace, false).unwrap()
        else {
            panic!("first GUI must start")
        };
        assert!(matches!(
            acquire_named(Role::Gui, &namespace, false).unwrap(),
            InstanceOutcome::Existing
        ));
        let InstanceOutcome::Started(tray) = acquire_named(Role::Tray, &namespace, false).unwrap()
        else {
            panic!("roles must be independent")
        };
        let (send, receive) = std::sync::mpsc::channel();
        gui.set_show_handler(move || {
            send.send(()).unwrap();
        })
        .unwrap();
        assert!(matches!(
            acquire_named(Role::Gui, &namespace, true).unwrap(),
            InstanceOutcome::Existing
        ));
        receive.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(gui);
        assert!(matches!(
            acquire_named(Role::Gui, &namespace, false).unwrap(),
            InstanceOutcome::Started(_)
        ));
        drop(tray);
    }

    #[test]
    fn tray_readiness_means_an_icon_on_screen_and_dies_with_the_tray() {
        let namespace = format!("bifrost-ready-test-{}", std::process::id());
        assert!(
            !platform::tray_is_ready(&namespace).unwrap_or(false),
            "no tray, not ready"
        );
        let InstanceOutcome::Started(tray) = acquire_named(Role::Tray, &namespace, false).unwrap()
        else {
            panic!("the tray must start")
        };
        assert!(
            !platform::tray_is_ready(&namespace).unwrap(),
            "a running tray without an icon (no watcher, no taskbar yet) is not ready"
        );
        let ready = tray.tray_ready().expect("a tray guard carries the marker");
        ready.set(true);
        assert!(platform::tray_is_ready(&namespace).unwrap());
        ready.set(false);
        assert!(
            !platform::tray_is_ready(&namespace).unwrap(),
            "the watcher went away"
        );
        ready.set(true);
        drop(tray);
        assert!(
            !platform::tray_is_ready(&namespace).unwrap(),
            "a stopped tray is not ready"
        );
    }

    #[test]
    fn only_the_tray_carries_a_readiness_marker() {
        let namespace = format!("bifrost-ready-gui-test-{}", std::process::id());
        let InstanceOutcome::Started(gui) = acquire_named(Role::Gui, &namespace, false).unwrap()
        else {
            panic!("the GUI must start")
        };
        assert!(gui.tray_ready().is_none());
    }
}
