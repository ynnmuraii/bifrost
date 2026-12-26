//! Input injection: `org.freedesktop.portal.RemoteDesktop` plus the EIS sender
//! (KVM-016).
//!
//! Flow: `CreateSession` -> `SelectDevices(POINTER|KEYBOARD, persist_mode=2)` ->
//! `Start` -> `ConnectToEIS` -> EIS handshake as `Sender` -> bind seat capabilities ->
//! answer `ei_device.done` with `ei_device.ready` (required from `ei_device` version 3)
//! -> wait for the device to be *resumed* -> emulate. After `ConnectToEIS` the portal's
//! `Notify*` methods are never used again: input goes over the EIS file descriptor.
//!
//! Two things are deliberately unlike other libei clients here:
//!
//! * Absolute pointer input needs a region. The EIS server discards absolute events
//!   outside its regions silently, so this backend validates absolute positions instead
//!   of pretending delivery. Relative motion is supported as an explicit event; the
//!   agent may use it with its bounded cursor estimate when absolute regions are absent.
//! * The device must be resumed before anything may be emulated (a freshly advertised
//!   device is paused). [`WaylandInjector::pump`] keeps that state current, and
//!   [`WaylandInjector::inject`] refuses to emit on a paused device.

use std::os::unix::net::UnixStream;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use ashpd::desktop::remote_desktop::{
    ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions,
    StartOptions as PortalStartOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};
use ashpd::enumflags2::BitFlags;
use futures_util::stream::StreamExt;
use futures_util::Stream;
use input_model::{hid_key_to_evdev, InputEvent, KeyState, Position};
use reis::ei;
use reis::event::{self, DeviceCapability, EiEvent};

use crate::capture::portal_versions;
use crate::compositor::{compositor_signature, portal_interfaces, Compositor, PortalVersions};
use crate::grant::PortalGrant;
use crate::relative::RelativeCursor;
use crate::{map_portal_error, BackendInfo, WaylandError, REMOTE_DESKTOP_INTERFACE};

/// `ConnectToEIS` requires version 2 of the RemoteDesktop interface.
const REMOTE_DESKTOP_V2: u32 = 2;
/// Handshake name the compositor logs for this client.
const HANDSHAKE_NAME: &str = "Bifrost";
/// How long to wait for the EIS server to resume the device we asked for.
const DEVICE_RESUME_TIMEOUT: Duration = Duration::from_secs(10);
/// Collects companion devices arriving shortly after the first device resumes.
const DEVICE_DISCOVERY_QUIET: Duration = Duration::from_millis(50);
/// From this `ei_device` version on, a sender must answer `ei_device.done` with
/// `ei_device.ready`, otherwise the EIS server may never send `ei_device.resumed` and
/// nothing may be emulated.
const DEVICE_READY_VERSION: u32 = 3;
/// One wheel detent, the unit of [`InputEvent::Scroll`].
const DETENT_UNITS: i32 = 120;

type EiStream = Pin<Box<dyn Stream<Item = Result<EiEvent, reis::Error>>>>;

/// Where the EIS file descriptor came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectSource {
    /// A `RemoteDesktop` portal session (permission dialog, restore token).
    Portal,
    /// A compositor-provided EI socket (`LIBEI_SOCKET`), no portal involved: this is the
    /// `--direct` spike path.
    Direct,
}

/// One EIS region, in the compositor's private "region" coordinate space.
///
/// Regions are the areas the EIS server accepts input for. The compositor may publish a
/// region that does not match the real desktop size (for example a 1920x1080 region for
/// a 4K output), so the region is what the spike has to print in order to judge
/// fractional scaling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Region {
    /// X offset in logical pixels.
    pub x: u32,
    /// Y offset in logical pixels.
    pub y: u32,
    /// Width in logical pixels.
    pub width: u32,
    /// Height in logical pixels.
    pub height: u32,
    /// Physical scale the compositor applies for this region.
    pub scale: f32,
}

impl Region {
    /// Copies the region an EIS server advertised.
    #[must_use]
    pub fn from_ei(region: &event::Region) -> Self {
        Self {
            x: region.x,
            y: region.y,
            width: region.width,
            height: region.height,
            scale: region.scale,
        }
    }

    /// `true` when `position` lies inside this region.
    ///
    /// The upper/right edges are exclusive; EIS rejects points outside its regions.
    #[must_use]
    pub fn contains(&self, position: Position) -> bool {
        let x = position.x;
        let y = position.y;
        x >= f64::from(self.x)
            && x < f64::from(self.x) + f64::from(self.width)
            && y >= f64::from(self.y)
            && y < f64::from(self.y) + f64::from(self.height)
    }
}

/// What the injector can actually do on this compositor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WaylandCapabilities {
    /// Absolute pointer injection is possible: `ei_pointer_absolute` plus a region.
    pub has_absolute_injection: bool,
    /// Relative pointer injection is possible.
    pub has_relative_injection: bool,
    /// `ei_keyboard` is available.
    pub has_keyboard: bool,
    /// `ei_button` is available.
    pub has_buttons: bool,
    /// `ei_scroll` is available.
    pub has_scroll: bool,
}

/// Result of one [`WaylandInjector::inject`] batch.
#[derive(Debug)]
pub struct InjectOutcome {
    /// How many events were queued before the first failure; not a compositor ACK.
    pub applied_count: usize,
    /// Key releases confirmed by the EIS connection during `release_all`.
    pub released_keys: usize,
    /// Button releases confirmed by the EIS connection during `release_all`.
    pub released_buttons: usize,
    /// The failure that stopped the batch, if any.
    pub os_error: Option<WaylandError>,
    /// The last absolute position in a successfully flushed batch.
    pub actual: Option<Position>,
}

impl InjectOutcome {
    fn ok() -> Self {
        Self {
            applied_count: 0,
            released_keys: 0,
            released_buttons: 0,
            os_error: None,
            actual: None,
        }
    }

    /// `true` when no queue or connection error was reported.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.os_error.is_none()
    }
}

/// Per-device protocol state needed to maintain independent EIS serials and frames.
struct SenderDevice {
    device: event::Device,
    last_serial: u32,
    sequence: u32,
    emulating: bool,
    resumed: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct DeviceOffer {
    absolute_with_region: bool,
    relative_pointer: bool,
    keyboard: bool,
    button: bool,
    scroll: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DeviceSelection {
    absolute: Option<usize>,
    relative: Option<usize>,
    pointer: Option<usize>,
    keyboard: Option<usize>,
    button: Option<usize>,
    scroll: Option<usize>,
}

fn select_devices(offers: &[DeviceOffer]) -> DeviceSelection {
    let absolute = offers.iter().position(|offer| offer.absolute_with_region);
    let relative = offers.iter().position(|offer| offer.relative_pointer);
    let pointer = absolute.or(relative);
    let keyboard = offers.iter().position(|offer| offer.keyboard);
    let button = pointer
        .filter(|index| offers[*index].button)
        .or_else(|| offers.iter().position(|offer| offer.button));
    let scroll = pointer
        .filter(|index| offers[*index].scroll)
        .or_else(|| offers.iter().position(|offer| offer.scroll));
    DeviceSelection {
        absolute,
        relative,
        pointer,
        keyboard,
        button,
        scroll,
    }
}
fn route_event(selection: DeviceSelection, event: InputEvent) -> Option<usize> {
    match event {
        InputEvent::PointerAbsolute(_) => selection.absolute,
        InputEvent::PointerRelative { .. } => selection.relative,
        InputEvent::Key { .. } => selection.keyboard,
        InputEvent::Button { .. } => selection.button,
        InputEvent::Scroll { .. } => selection.scroll,
    }
}

/// Queued ups are not evidence of delivery until the entire socket flush succeeds.
#[derive(Default)]
struct InjectionLedger {
    held: input_model::PressedState,
    queued_ups: input_model::PressedState,
}

impl InjectionLedger {
    fn remember_releases(&mut self, events: &[InputEvent]) {
        for event in events {
            match *event {
                InputEvent::Key {
                    key,
                    state: KeyState::Up,
                } => {
                    self.held.keys.insert(key);
                }
                InputEvent::Button {
                    button,
                    state: KeyState::Up,
                } => {
                    self.held.buttons.insert(button);
                }
                _ => {}
            }
        }
    }

    fn queued(&mut self, event: InputEvent) {
        match event {
            InputEvent::Key { key, state } => {
                self.held.keys.insert(key);
                if state.is_down() {
                    self.queued_ups.keys.remove(&key);
                } else {
                    self.queued_ups.keys.insert(key);
                }
            }
            InputEvent::Button { button, state } => {
                self.held.buttons.insert(button);
                if state.is_down() {
                    self.queued_ups.buttons.remove(&button);
                } else {
                    self.queued_ups.buttons.insert(button);
                }
            }
            _ => {}
        }
    }

    fn flushed(&mut self, succeeded: bool) {
        if succeeded {
            self.held
                .keys
                .retain(|key| !self.queued_ups.keys.contains(key));
            self.held
                .buttons
                .retain(|button| !self.queued_ups.buttons.contains(button));
        }
        self.queued_ups.keys.clear();
        self.queued_ups.buttons.clear();
    }

    fn paused(&mut self, selection: DeviceSelection, index: usize) {
        if selection.keyboard == Some(index) {
            self.held.keys.clear();
            self.queued_ups.keys.clear();
        }
        if selection.button == Some(index) {
            self.held.buttons.clear();
            self.queued_ups.buttons.clear();
        }
    }

    fn holds_on(&self, selection: DeviceSelection, index: usize) -> bool {
        (selection.keyboard == Some(index) && !self.held.keys.is_empty())
            || (selection.button == Some(index) && !self.held.buttons.is_empty())
    }

    fn releases(&self) -> Vec<InputEvent> {
        self.held
            .keys
            .iter()
            .map(|key| InputEvent::Key {
                key: *key,
                state: KeyState::Up,
            })
            .chain(self.held.buttons.iter().map(|button| InputEvent::Button {
                button: *button,
                state: KeyState::Up,
            }))
            .collect()
    }
}

/// EIS sender that merges independently advertised interfaces from one seat.
pub struct WaylandInjector {
    /// Shared with the portal clipboard stream ([`crate::portal_clipboard`]), which addresses
    /// the same session handle; `disconnect` still closes it exactly once.
    session: Option<Arc<Session<RemoteDesktop>>>,
    /// Whether `Clipboard.RequestClipboard` was accepted before `Start` (diagnostics only).
    clipboard_requested: bool,
    /// The portal's own answer from `Start`: `clipboard_enabled`.
    clipboard_enabled: bool,
    connection: event::Connection,
    events: Option<EiStream>,
    devices: Vec<SenderDevice>,
    selection: DeviceSelection,
    active_device: Option<usize>,
    device_name: Option<String>,
    device_type: ei::device::DeviceType,
    keyboard: Option<ei::Keyboard>,
    pointer: Option<ei::Pointer>,
    pointer_absolute: Option<ei::PointerAbsolute>,
    button: Option<ei::Button>,
    scroll: Option<ei::Scroll>,
    regions: Vec<Region>,
    dimensions: Option<(u32, u32)>,
    source: InjectSource,
    compositor: Option<Compositor>,
    versions: PortalVersions,
    restore_token: Option<String>,
    ledger: InjectionLedger,
    release_target_lost: bool,
    scroll_remainder: (i32, i32),
    cursor: Option<Position>,
    started: Instant,
    ei_error: Option<reis::Error>,
    last_inject_report: Option<Instant>,
    applied_edges: input_model::EdgeCounters,
}

enum PortalUse<'a> {
    Runtime(Option<&'a PortalGrant>),
    InputProbe,
}

impl WaylandInjector {
    /// Opens a `RemoteDesktop` portal session and connects to EIS through it.
    ///
    /// `grant` is a stored token (KVM-017); it is only sent when it belongs to this
    /// compositor and these portal versions.
    pub async fn connect(
        compositor: Option<Compositor>,
        versions: PortalVersions,
        grant: Option<&PortalGrant>,
    ) -> Result<Self, WaylandError> {
        Self::connect_portal(compositor, versions, PortalUse::Runtime(grant)).await
    }

    /// Request input for this session only, with no clipboard or stored grant.
    pub async fn connect_input_probe(
        compositor: Option<Compositor>,
        versions: PortalVersions,
    ) -> Result<Self, WaylandError> {
        Self::connect_portal(compositor, versions, PortalUse::InputProbe).await
    }

    async fn connect_portal(
        compositor: Option<Compositor>,
        versions: PortalVersions,
        purpose: PortalUse<'_>,
    ) -> Result<Self, WaylandError> {
        let remote_desktop = RemoteDesktop::new()
            .await
            .map_err(|error| map_portal_error(REMOTE_DESKTOP_INTERFACE, error))?;
        let portal_version = remote_desktop.version();
        if portal_version < REMOTE_DESKTOP_V2 {
            return Err(WaylandError::PortalTooOld {
                portal_interface: REMOTE_DESKTOP_INTERFACE,
                required: REMOTE_DESKTOP_V2,
                found: portal_version,
            });
        }

        let (grant, persist, request_clipboard) = match purpose {
            PortalUse::Runtime(grant) => (grant, PersistMode::ExplicitlyRevoked, true),
            PortalUse::InputProbe => (None, PersistMode::DoNot, false),
        };
        let restore_token = grant
            .filter(|grant| {
                grant.portal_interface == REMOTE_DESKTOP_INTERFACE
                    && portal_version == versions.remote_desktop
                    && compositor.as_ref().is_some_and(|name| {
                        grant.compositor_signature == compositor_signature(name, &versions)
                    })
            })
            .map(|grant| grant.token().to_owned());

        let session = remote_desktop
            .create_session(CreateSessionOptions::default())
            .await
            .map_err(|error| map_portal_error(REMOTE_DESKTOP_INTERFACE, error))?;
        let select = SelectDevicesOptions::default()
            .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
            .set_persist_mode(persist)
            .set_restore_token(restore_token.as_deref());
        remote_desktop
            .select_devices(&session, select)
            .await
            .and_then(|request| request.response())
            .map_err(|error| map_portal_error(REMOTE_DESKTOP_INTERFACE, error))?;
        // `org.freedesktop.portal.Clipboard` extends an existing session and «must be made
        // before the session starts», so the request belongs here and nowhere else. It can
        // only ever *add* a capability: a refused or absent clipboard portal leaves the
        // injection session exactly as it was, and the answer that decides the capability is
        // `clipboard_enabled` in the `Start` response below.
        let clipboard_requested =
            request_clipboard && crate::portal_clipboard::request(&session).await;
        let selected = remote_desktop
            .start(&session, None, PortalStartOptions::default())
            .await
            .map_err(|error| map_portal_error(REMOTE_DESKTOP_INTERFACE, error))?
            .response()
            .map_err(|error| map_portal_error(REMOTE_DESKTOP_INTERFACE, error))?;
        // The portal's own answer, and the only source for `BackendInfo.has_portal_clipboard`.
        let clipboard_enabled = selected.is_clipboard_enabled();
        // The portal issues a fresh token for this endpoint; a token we sent in is only
        // an input to the dialog.
        let fresh_token = selected.restore_token().map(ToOwned::to_owned);

        let fd = remote_desktop
            .connect_to_eis(&session, ConnectToEISOptions::default())
            .await
            .map_err(|error| map_portal_error(REMOTE_DESKTOP_INTERFACE, error))?;
        let context = ei::Context::new(UnixStream::from(fd))?;
        context.flush().map_err(std::io::Error::from)?;

        let mut injector = Self::attach(
            context,
            InjectSource::Portal,
            compositor,
            versions,
            fresh_token,
            Some(session),
        )
        .await?;
        // The portal's two clipboard answers are recorded after the handshake, so the
        // direct-socket path and every existing caller of `attach` are untouched.
        injector.clipboard_requested = clipboard_requested;
        injector.clipboard_enabled = clipboard_enabled;
        Ok(injector)
    }

    /// Connects to a compositor-provided EI socket (`LIBEI_SOCKET`) without a portal
    /// session, so no permission dialog appears.
    ///
    /// This is spike question 4; it is opt-in (`--direct`) and never the default,
    /// because the socket is only handed to clients the compositor launched itself.
    pub async fn connect_direct() -> Result<Self, WaylandError> {
        let Some(context) = ei::Context::connect_to_env()? else {
            return Err(WaylandError::EiSocketUnavailable);
        };
        context.flush().map_err(std::io::Error::from)?;
        let compositor = Compositor::detect().ok();
        let versions = portal_versions().await;
        Self::attach(
            context,
            InjectSource::Direct,
            compositor,
            versions,
            None,
            None,
        )
        .await
    }

    async fn attach(
        context: ei::Context,
        source: InjectSource,
        compositor: Option<Compositor>,
        versions: PortalVersions,
        restore_token: Option<String>,
        portal_session: Option<Session<RemoteDesktop>>,
    ) -> Result<Self, WaylandError> {
        let (connection, mut events) = context
            .handshake_tokio(HANDSHAKE_NAME, ei::handshake::ContextType::Sender)
            .await?;
        let mut devices = Vec::new();

        let handshake = tokio::time::timeout(DEVICE_RESUME_TIMEOUT, async {
            let mut any_resumed = false;
            loop {
                let event = if any_resumed {
                    match tokio::time::timeout(DEVICE_DISCOVERY_QUIET, events.next()).await {
                        Ok(event) => event,
                        Err(_) => break,
                    }
                } else {
                    events.next().await
                };
                let Some(event) = event else {
                    return Err(WaylandError::EiDisconnected);
                };
                match event? {
                    EiEvent::SeatAdded(seat_added) => {
                        tracing::debug!(
                            seat = ?seat_added.seat.name(),
                            requested_capabilities = ?seat_capabilities(),
                            "EIS seat advertised; binding requested capabilities"
                        );
                        seat_added.seat.bind_capabilities(seat_capabilities());
                        connection.flush().map_err(std::io::Error::from)?;
                    }
                    EiEvent::DeviceAdded(added) => {
                        log_device("done", &added.device);
                        declare_device_ready(&added.device);
                        if !devices
                            .iter()
                            .any(|state: &SenderDevice| state.device == added.device)
                        {
                            devices.push(SenderDevice {
                                device: added.device,
                                last_serial: connection.serial(),
                                sequence: 0,
                                emulating: false,
                                resumed: false,
                            });
                        }
                    }
                    EiEvent::DeviceResumed(resumed) => {
                        log_device("resumed", &resumed.device);
                        let Some(device) = devices
                            .iter_mut()
                            .find(|state| state.device == resumed.device)
                        else {
                            continue;
                        };
                        device.last_serial = resumed.serial;
                        device.resumed = true;
                        any_resumed = true;
                    }
                    EiEvent::DevicePaused(paused) => {
                        if let Some(device) = devices
                            .iter_mut()
                            .find(|state| state.device == paused.device)
                        {
                            device.resumed = false;
                        }
                        any_resumed = devices.iter().any(|device| device.resumed);
                    }
                    EiEvent::DeviceRemoved(removed) => {
                        devices.retain(|state| state.device != removed.device);
                        any_resumed = devices.iter().any(|device| device.resumed);
                    }
                    EiEvent::Disconnected(_) => return Err(WaylandError::EiDisconnected),
                    _ => {}
                }
            }
            if any_resumed {
                Ok(())
            } else {
                Err(WaylandError::NoEiDevice)
            }
        })
        .await;
        match handshake {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_elapsed) => {
                return Err(WaylandError::DeviceNotResumed {
                    seconds: DEVICE_RESUME_TIMEOUT.as_secs(),
                });
            }
        }
        let mut injector = Self {
            session: portal_session.map(Arc::new),
            // No portal session means no clipboard answer; `connect` records the real ones.
            clipboard_requested: false,
            clipboard_enabled: false,
            connection,
            events: Some(Box::pin(events)),
            devices,
            selection: DeviceSelection::default(),
            active_device: None,
            device_name: None,
            device_type: ei::device::DeviceType::Virtual,
            keyboard: None,
            pointer: None,
            pointer_absolute: None,
            button: None,
            scroll: None,
            regions: Vec::new(),
            dimensions: None,
            source,
            compositor,
            versions,
            restore_token,
            ledger: InjectionLedger::default(),
            release_target_lost: false,
            scroll_remainder: (0, 0),
            cursor: None,
            started: Instant::now(),
            ei_error: None,
            last_inject_report: None,
            applied_edges: input_model::EdgeCounters::default(),
        };
        injector.refresh_selection();
        injector.log_selection();
        let _ = injector.connection.flush();
        Ok(injector)
    }

    /// Processes every EIS event that is already available.
    ///
    /// Call this before [`WaylandInjector::inject`] so a `paused`/`resumed` transition,
    /// or a device replacement, is not missed. Returns how many events were handled.
    pub async fn pump(&mut self) -> usize {
        let mut processed = 0;
        while let Some(events) = self.events.as_mut() {
            // Even a zero-duration Tokio timer can wait until the next clock tick.
            match futures_util::poll!(events.next()) {
                Poll::Pending => break,
                Poll::Ready(Some(Ok(event))) => {
                    processed += 1;
                    self.handle_event(event);
                }
                Poll::Ready(Some(Err(error))) => {
                    self.ei_error = Some(error);
                    self.end_stream();
                }
                Poll::Ready(None) => self.end_stream(),
            }
        }
        processed
    }

    /// Edges encoded into EIS frames for the current injection lease.
    pub fn applied_edges(&self) -> input_model::EdgeCounters {
        self.applied_edges
    }

    /// Check the actual receiver devices before acknowledging a lease. An unrelated
    /// resumed keyboard is not proof that the absolute pointer can accept motion.
    pub async fn prepare_inject(&mut self) -> Result<(), WaylandError> {
        self.pump().await;
        if self.release_target_lost || !self.is_connected() {
            return Err(WaylandError::EiDisconnected);
        }
        let selected = self.selection;
        if selected.absolute.is_none() {
            return Err(WaylandError::NoAbsoluteRegion);
        }
        if [
            selected.absolute,
            selected.keyboard,
            selected.button,
            selected.scroll,
        ]
        .into_iter()
        .flatten()
        .any(|i| !self.device_ready(i))
        {
            return Err(WaylandError::DevicePaused);
        }
        self.applied_edges = input_model::EdgeCounters::default();
        Ok(())
    }

    /// The sender socket has not ended or received a protocol disconnect.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.events.is_some() && self.connection.connection().is_alive()
    }

    fn end_stream(&mut self) {
        self.events = None;
        self.release_target_lost |= !self.ledger.held.is_empty();
        self.active_device = None;
        self.cursor = None;
        self.devices.clear();
        self.refresh_selection();
    }

    fn device_ready(&self, index: usize) -> bool {
        let state = &self.devices[index];
        state.resumed && state.device.device().is_alive()
    }

    /// Emulates a batch of events, each committed in its own `ei_device.frame`.
    ///
    /// One frame per event keeps the events in order and satisfies the protocol's
    /// "at most one absolute motion / one scroll per frame" rules by construction.
    ///
    /// `applied_count` counts queued events, not compositor acknowledgements. A failed
    /// flush may have delivered a prefix; synthetic holds remain conservative until a
    /// later successful release flush or an observed protocol-neutralizing pause.
    pub fn inject(&mut self, events: &[InputEvent]) -> InjectOutcome {
        self.inject_with_flush(events, None, event::Connection::flush)
    }

    /// Convert absolute positions on a relative-only device in queue order.
    /// The caller must reset its estimate after a failed batch.
    pub fn inject_relative(
        &mut self,
        events: &[InputEvent],
        cursor: &mut RelativeCursor,
    ) -> InjectOutcome {
        self.inject_with_flush(events, Some(cursor), event::Connection::flush)
    }

    fn inject_with_flush(
        &mut self,
        events: &[InputEvent],
        mut cursor: Option<&mut RelativeCursor>,
        flush: impl FnOnce(&event::Connection) -> Result<(), rustix::io::Errno>,
    ) -> InjectOutcome {
        let mut outcome = InjectOutcome::ok();
        self.ledger.remember_releases(events);
        if self.release_target_lost || !self.is_connected() {
            outcome.os_error = Some(WaylandError::EiDisconnected);
            return outcome;
        }
        for &event in events {
            let (mapped, estimate) = match (event, cursor.as_deref_mut()) {
                (InputEvent::PointerAbsolute(position), Some(cursor)) => {
                    let motion = cursor.move_to(position);
                    (
                        InputEvent::PointerRelative {
                            dx: motion.dx,
                            dy: motion.dy,
                        },
                        Some(cursor.position()),
                    )
                }
                _ => (event, None),
            };
            match self.queue_event(mapped) {
                Ok(actual) => {
                    outcome.applied_count += 1;
                    outcome.actual = actual.or(estimate).or(outcome.actual);
                }
                Err(error) => {
                    outcome.os_error = Some(error);
                    break;
                }
            }
        }
        let flushed = flush(&self.connection);
        self.ledger.flushed(flushed.is_ok());
        if let Err(error) = flushed {
            outcome.os_error = Some(WaylandError::Io(error.into()));
        } else {
            for event in events.iter().take(outcome.applied_count) {
                self.applied_edges.record(event);
            }
        }
        if outcome.os_error.is_some() && cursor.is_some() {
            outcome.actual = None;
        }
        let now = Instant::now();
        if tracing::enabled!(tracing::Level::INFO)
            && self
                .last_inject_report
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
        {
            self.last_inject_report = Some(now);
            let mut keys = 0;
            let mut pointers = 0;
            let mut buttons = 0;
            let mut scrolls = 0;
            for event in events {
                match event {
                    InputEvent::Key { .. } => keys += 1,
                    InputEvent::PointerAbsolute(_) | InputEvent::PointerRelative { .. } => {
                        pointers += 1;
                    }
                    InputEvent::Button { .. } => buttons += 1,
                    InputEvent::Scroll { .. } => scrolls += 1,
                }
            }
            tracing::info!(
                events = events.len(),
                keys,
                pointers,
                buttons,
                scrolls,
                applied = outcome.applied_count,
                os_error = outcome.os_error.is_some(),
                "EIS injection summary"
            );
        }
        outcome
    }

    /// Releases every key and button this injector still holds down.
    ///
    /// Only a successful release flush or an observed pause can retire native holds.
    /// An unconfirmed release stays retryable.
    pub fn release_all(&mut self) -> InjectOutcome {
        self.release_all_with_flush(event::Connection::flush)
    }

    fn release_all_with_flush(
        &mut self,
        flush: impl FnOnce(&event::Connection) -> Result<(), rustix::io::Errno>,
    ) -> InjectOutcome {
        let mut outcome = InjectOutcome::ok();
        if self.release_target_lost || !self.is_connected() {
            if self.release_target_lost || !self.ledger.held.is_empty() {
                outcome.os_error = Some(WaylandError::EiDisconnected);
            }
            return outcome;
        }
        for event in self.ledger.releases() {
            match self.queue_event(event) {
                Ok(_) => {
                    outcome.applied_count += 1;
                    match event {
                        InputEvent::Key { .. } => outcome.released_keys += 1,
                        InputEvent::Button { .. } => outcome.released_buttons += 1,
                        _ => {}
                    }
                }
                Err(error) => {
                    // A missing keyboard must not prevent releasing a live pointer.
                    outcome.os_error.get_or_insert(error);
                }
            }
        }
        let flushed = flush(&self.connection);
        self.ledger.flushed(flushed.is_ok());
        if let Err(error) = flushed {
            outcome.released_keys = 0;
            outcome.released_buttons = 0;
            outcome.os_error = Some(WaylandError::Io(error.into()));
        }
        if outcome.os_error.is_none() {
            self.scroll_remainder = (0, 0);
        }
        outcome
    }

    /// Closes the EIS connection and the portal session.
    ///
    /// Explicit release runs first. Stop-emulating and disconnect requests are not
    /// neutral-state acknowledgements, so their best-effort delivery never erases a
    /// failed release. The socket is closed when this value is dropped.
    pub async fn disconnect(&mut self) -> Result<(), WaylandError> {
        let release = self.release_all();
        for device in &mut self.devices {
            if device.emulating {
                device.device.device().stop_emulating(device.last_serial);
                device.emulating = false;
            }
            device.resumed = false;
        }
        if self.is_connected() {
            let _ = self.connection.flush();
            self.connection.connection().disconnect();
            let _ = self.connection.flush();
        }
        self.end_stream();
        if let Some(session) = self.session.take() {
            // The clipboard stream may still hold a clone; closing is the session's own
            // `Close`, which the portal applies to the session, not to one handle.
            session
                .close()
                .await
                .map_err(|error| map_portal_error(REMOTE_DESKTOP_INTERFACE, error))?;
        }
        match release.os_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// The first region the EIS server advertised, if any.
    #[must_use]
    pub fn absolute_region(&self) -> Option<Region> {
        self.regions.first().copied()
    }

    /// Every region the EIS server advertised.
    #[must_use]
    pub fn regions(&self) -> &[Region] {
        &self.regions
    }

    /// Physical device dimensions in millimetres, for physical devices only.
    #[must_use]
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.dimensions
    }

    /// What this injector can do.
    #[must_use]
    pub fn capabilities(&self) -> WaylandCapabilities {
        WaylandCapabilities {
            has_absolute_injection: self.selection.absolute.is_some(),
            has_relative_injection: self.selection.relative.is_some(),
            has_keyboard: self.selection.keyboard.is_some(),
            has_buttons: self.selection.button.is_some(),
            has_scroll: self.selection.scroll.is_some(),
        }
    }

    /// Whether the EIS descriptor came from a portal session or from `LIBEI_SOCKET`.
    #[must_use]
    pub fn source(&self) -> InjectSource {
        self.source
    }

    /// The portal's own answer from this session's `Start` response: `clipboard_enabled`.
    ///
    /// This is the real portal answer, and the only source for
    /// `BackendInfo.has_portal_clipboard`. A `RemoteDesktop` session carries no activation
    /// restriction (`crate::clipboard::SessionKind::RemoteDesktop`).
    #[must_use]
    pub fn clipboard_enabled(&self) -> bool {
        self.clipboard_enabled
    }

    /// Whether `Clipboard.RequestClipboard` was accepted before this session was started.
    ///
    /// Diagnostics only; [`WaylandInjector::clipboard_enabled`] decides the capability.
    #[must_use]
    pub fn clipboard_requested(&self) -> bool {
        self.clipboard_requested
    }

    /// The portal session this injector drives, for the clipboard stream to attach to.
    #[must_use]
    pub fn session(&self) -> Option<Arc<Session<RemoteDesktop>>> {
        self.session.clone()
    }

    /// The compositor, when it could be detected.
    #[must_use]
    pub fn compositor(&self) -> Option<&Compositor> {
        self.compositor.as_ref()
    }

    /// The name the EIS server gave the device.
    #[must_use]
    pub fn device_name(&self) -> Option<&str> {
        self.device_name.as_deref()
    }

    /// Whether the device is a virtual or a physical one.
    #[must_use]
    pub fn device_type(&self) -> ei::device::DeviceType {
        self.device_type
    }

    /// The last serial on the selected pointer device, or another selected device.
    #[must_use]
    pub fn last_serial(&self) -> u32 {
        self.selection
            .pointer
            .or(self.selection.keyboard)
            .and_then(|index| self.devices.get(index))
            .map_or(0, |device| device.last_serial)
    }

    /// Whether the selected pointer (or keyboard on a keyboard-only seat) is resumed.
    #[must_use]
    pub fn is_resumed(&self) -> bool {
        self.is_connected()
            && self
                .selection
                .pointer
                .or(self.selection.keyboard)
                .is_some_and(|index| self.device_ready(index))
    }

    /// The last absolute position in a successfully flushed batch.
    #[must_use]
    pub fn cursor(&self) -> Option<Position> {
        self.cursor
    }

    /// Maps a logical position onto EIS region coordinates.
    ///
    /// EIS region coordinates are the compositor's private layout, so for the common
    /// single-region case this is the identity; the value is rejected when
    /// `position` is not inside any region, because the EIS server would silently
    /// discard an event that lands outside them.
    #[must_use]
    pub fn resolve_absolute(&self, position: Position) -> Option<(f32, f32)> {
        let inside = self.regions.iter().any(|region| region.contains(position));
        inside.then_some((position.x as f32, position.y as f32))
    }

    /// A fresh restore token for this endpoint (KVM-017), if the portal issued one.
    #[must_use]
    pub fn grant(&self) -> Option<PortalGrant> {
        let token = self.restore_token.clone()?;
        let compositor = self.compositor.as_ref()?;
        Some(PortalGrant::new(
            REMOTE_DESKTOP_INTERFACE,
            token,
            compositor_signature(compositor, &self.versions),
        ))
    }

    /// The negotiated `ei_connection` protocol version.
    #[must_use]
    pub fn ei_protocol_version(&self) -> Option<u32> {
        self.is_connected()
            .then(|| self.connection.connection().version())
    }

    /// The portal versions observed when the session was created.
    #[must_use]
    pub fn versions(&self) -> PortalVersions {
        self.versions
    }

    /// The last EIS error the event stream produced, if any.
    pub fn take_ei_error(&mut self) -> Option<reis::Error> {
        self.ei_error.take()
    }

    /// `docs/ipc.proto` `BackendInfo`, filled in from what this injector observed.
    #[must_use]
    pub fn backend_info(&self) -> BackendInfo {
        BackendInfo {
            backend: BackendInfo::BACKEND.to_owned(),
            compositor: self
                .compositor
                .as_ref()
                .map_or("unknown", |compositor| compositor.as_str())
                .to_owned(),
            portals: portal_interfaces(&self.versions),
            // A portal version is neither a registered shortcut nor physical takeover.
            has_emergency_hotkey: false,
            has_portal_persistence: self.compositor.is_some() && self.restore_token.is_some(),
            has_receiver_takeover: false,
            has_absolute_injection: self.capabilities().has_absolute_injection,
        }
    }

    fn handle_event(&mut self, event: EiEvent) {
        match event {
            EiEvent::SeatAdded(seat_added) => {
                tracing::debug!(
                    seat = ?seat_added.seat.name(),
                    requested_capabilities = ?seat_capabilities(),
                    "EIS seat added"
                );
                seat_added.seat.bind_capabilities(seat_capabilities());
                let _ = self.connection.flush();
            }
            EiEvent::DeviceAdded(added) => {
                log_device("done", &added.device);
                declare_device_ready(&added.device);
                if !self
                    .devices
                    .iter()
                    .any(|state| state.device == added.device)
                {
                    self.devices.push(SenderDevice {
                        device: added.device,
                        last_serial: self.connection.serial(),
                        sequence: 0,
                        emulating: false,
                        resumed: false,
                    });
                }
                let previous = self.selection;
                self.refresh_selection();
                self.release_target_lost |= (previous.keyboard != self.selection.keyboard
                    && !self.ledger.held.keys.is_empty())
                    || (previous.button != self.selection.button
                        && !self.ledger.held.buttons.is_empty());
                self.log_selection();
            }
            EiEvent::DeviceResumed(resumed) => {
                log_device("resumed", &resumed.device);
                if let Some(state) = self.devices.iter_mut().find(|s| s.device == resumed.device) {
                    state.last_serial = resumed.serial;
                    state.resumed = true;
                    state.emulating = false;
                }
            }
            EiEvent::DevicePaused(paused) => {
                if let Some(index) = self.devices.iter().position(|s| s.device == paused.device) {
                    let state = &mut self.devices[index];
                    state.resumed = false;
                    state.emulating = false;
                    self.ledger.paused(self.selection, index);
                    if self.selection.scroll == Some(index) {
                        self.scroll_remainder = (0, 0);
                    }
                }
            }
            EiEvent::DeviceRemoved(removed) => {
                if let Some(index) = self.devices.iter().position(|s| s.device == removed.device) {
                    // Destroyed is not a neutral-state acknowledgement in the EI contract.
                    self.release_target_lost |= self.ledger.holds_on(self.selection, index);
                }
                self.devices.retain(|s| s.device != removed.device);
                self.refresh_selection();
                self.log_selection();
            }
            EiEvent::Disconnected(_) => self.end_stream(),
            _ => {}
        }
    }

    fn refresh_selection(&mut self) {
        let offers: Vec<_> = self
            .devices
            .iter()
            .map(|state| DeviceOffer {
                absolute_with_region: state.device.interface::<ei::PointerAbsolute>().is_some()
                    && state
                        .device
                        .regions()
                        .iter()
                        .any(|r| r.width > 0 && r.height > 0),
                relative_pointer: state.device.interface::<ei::Pointer>().is_some(),
                keyboard: state.device.interface::<ei::Keyboard>().is_some(),
                button: state.device.interface::<ei::Button>().is_some(),
                scroll: state.device.interface::<ei::Scroll>().is_some(),
            })
            .collect();
        self.selection = select_devices(&offers);
        let selection = self.selection;
        let metadata_device = selection.pointer.or(selection.keyboard);
        self.device_name = metadata_device
            .and_then(|index| self.devices[index].device.name().map(ToOwned::to_owned));
        self.device_type = metadata_device
            .map(|index| self.devices[index].device.device_type())
            .unwrap_or(ei::device::DeviceType::Virtual);
        self.pointer_absolute = selection
            .absolute
            .and_then(|i| self.devices[i].device.interface::<ei::PointerAbsolute>());
        self.pointer = selection
            .relative
            .and_then(|i| self.devices[i].device.interface::<ei::Pointer>());
        self.keyboard = selection
            .keyboard
            .and_then(|i| self.devices[i].device.interface::<ei::Keyboard>());
        self.button = selection
            .button
            .and_then(|i| self.devices[i].device.interface::<ei::Button>());
        self.scroll = selection
            .scroll
            .and_then(|i| self.devices[i].device.interface::<ei::Scroll>());
        self.regions = selection
            .absolute
            .map(|i| {
                self.devices[i]
                    .device
                    .regions()
                    .iter()
                    .map(Region::from_ei)
                    .collect()
            })
            .unwrap_or_default();
        self.dimensions = metadata_device.and_then(|i| self.devices[i].device.dimensions());
    }

    fn log_selection(&self) {
        let selected_name =
            |index: Option<usize>| index.and_then(|index| self.devices[index].device.name());
        tracing::info!(
            pointer = ?selected_name(self.selection.pointer),
            absolute_pointer = ?selected_name(self.selection.absolute),
            relative_pointer = ?selected_name(self.selection.relative),
            keyboard = ?selected_name(self.selection.keyboard),
            buttons = ?selected_name(self.selection.button),
            scroll = ?selected_name(self.selection.scroll),
            "EIS injection devices selected"
        );
    }

    fn device_for_event(&self, event: InputEvent) -> Option<usize> {
        route_event(self.selection, event)
    }

    fn queue_event(&mut self, event: InputEvent) -> Result<Option<Position>, WaylandError> {
        self.active_device = self.device_for_event(event);
        if let Some(index) = self.active_device {
            if !self.ensure_emulating(index) {
                return Err(WaylandError::DevicePaused);
            }
        }
        let actual = self.apply(event)?;
        self.ledger.queued(event);
        Ok(actual)
    }

    fn ensure_emulating(&mut self, index: usize) -> bool {
        if !self.device_ready(index) {
            return false;
        }
        let state = &mut self.devices[index];
        if !state.emulating {
            state.sequence = state.sequence.wrapping_add(1);
            state
                .device
                .device()
                .start_emulating(state.last_serial, state.sequence);
            state.emulating = true;
            tracing::info!(
                device = index,
                name = ?state.device.name(),
                sequence = state.sequence,
                "EIS device emulation started"
            );
        }
        true
    }

    fn apply(&mut self, event: InputEvent) -> Result<Option<Position>, WaylandError> {
        match event {
            InputEvent::PointerAbsolute(position) => {
                let pointer = match (self.pointer_absolute.as_ref(), self.regions.is_empty()) {
                    (_, true) => return Err(WaylandError::NoAbsoluteRegion),
                    (None, false) => {
                        return Err(WaylandError::MissingInterface {
                            interface: "ei_pointer_absolute",
                        });
                    }
                    (Some(pointer), false) => pointer,
                };
                let (x, y) =
                    self.resolve_absolute(position)
                        .ok_or(WaylandError::PositionOutOfRegion {
                            x: position.x,
                            y: position.y,
                        })?;
                pointer.motion_absolute(x, y);
                self.cursor = Some(position);
                self.commit_frame();
                Ok(Some(position))
            }
            InputEvent::Key { key, state } => {
                let code = hid_key_to_evdev(key).ok_or(WaylandError::UnmappedUsage)?;
                let keyboard = self
                    .keyboard
                    .as_ref()
                    .ok_or(WaylandError::MissingInterface {
                        interface: "ei_keyboard",
                    })?;
                if !keyboard.is_alive() {
                    return Err(WaylandError::MissingInterface {
                        interface: "ei_keyboard",
                    });
                }
                keyboard.key(u32::from(code), key_state(state));
                self.commit_frame();
                Ok(None)
            }
            InputEvent::Button { button, state } => {
                let code = button.evdev_code();
                let interface = self.button.as_ref().ok_or(WaylandError::MissingInterface {
                    interface: "ei_button",
                })?;
                if !interface.is_alive() {
                    return Err(WaylandError::MissingInterface {
                        interface: "ei_button",
                    });
                }
                interface.button(u32::from(code), button_state(state));
                self.commit_frame();
                Ok(None)
            }
            InputEvent::Scroll { h120, v120 } => {
                let scroll = self.scroll.as_ref().ok_or(WaylandError::MissingInterface {
                    interface: "ei_scroll",
                })?;
                let units_x = discrete_units(h120, &mut self.scroll_remainder.0);
                let units_y = discrete_units(v120, &mut self.scroll_remainder.1);
                if units_x != 0 || units_y != 0 {
                    // Sending whole *detents* here (`1`) instead of 120ths is what made the
                    // wheel do nothing on a KDE/KWin receiver: KWin reads the request as
                    // `value * 15/120` degrees, so one detent arrived as 0.125 degrees and
                    // rounded away to no scroll at all. `ei-scroll.xml` says the same in
                    // words: "The value for one scroll unit is 120" — mutter divides by 120.
                    //
                    // The vertical sign also belongs to this boundary: `ei_scroll` follows
                    // `wl_pointer`/libinput, where positive `y` is *down*, while the wire —
                    // like Windows `WHEEL_DELTA` and X11 buttons 4/5 — counts positive as
                    // *up*. Horizontal keeps its sign: positive is right on both sides.
                    scroll.scroll_discrete(units_x, units_y.saturating_neg());
                    self.commit_frame();
                }
                Ok(None)
            }
            InputEvent::PointerRelative { dx, dy } => {
                let pointer = self
                    .pointer
                    .as_ref()
                    .ok_or(WaylandError::MissingInterface {
                        interface: "ei_pointer",
                    })?;
                pointer.motion_relative(dx as f32, dy as f32);
                self.commit_frame();
                Ok(None)
            }
        }
    }

    fn commit_frame(&mut self) {
        if let Some(index) = self.active_device {
            let timestamp = self.timestamp_us();
            let state = &self.devices[index];
            if state.emulating {
                state.device.device().frame(state.last_serial, timestamp);
            }
        }
    }
    fn timestamp_us(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
}

/// Records the completed capability set at `ei_device.done` and `resumed`. In reis,
/// regions and interface objects are complete before `done` is surfaced.
fn log_device(stage: &str, device: &event::Device) {
    tracing::debug!(
        stage,
        seat = ?device.seat().name(),
        name = ?device.name(),
        device_type = ?device.device_type(),
        pointer = device.has_capability(DeviceCapability::Pointer),
        pointer_absolute = device.has_capability(DeviceCapability::PointerAbsolute),
        button = device.has_capability(DeviceCapability::Button),
        scroll = device.has_capability(DeviceCapability::Scroll),
        keyboard = device.has_capability(DeviceCapability::Keyboard),
        dimensions = ?device.dimensions(),
        regions = ?device.regions(),
        "EIS device capabilities"
    );
}

/// The capabilities we bind on every seat: the product needs pointer, absolute pointer,
/// keyboard, buttons and wheel.
fn seat_capabilities() -> BitFlags<DeviceCapability> {
    DeviceCapability::Pointer
        | DeviceCapability::PointerAbsolute
        | DeviceCapability::Keyboard
        | DeviceCapability::Button
        | DeviceCapability::Scroll
}

/// Answers a sender's `ei_device.done` with `ei_device.ready`.
///
/// From `ei_device` version 3 on the EIS server may hold back `ei_device.resumed` until
/// the client declares the device configuration complete; without this, a sender on
/// such a server would wait forever for a resume and could never emulate anything. It
/// is a protocol violation to send it more than once per device, and it must only be
/// sent by a sender, which is what this crate is.
fn declare_device_ready(device: &event::Device) {
    let protocol = device.device();
    if protocol.version() >= DEVICE_READY_VERSION {
        protocol.ready();
    }
}

/// The whole detents in `value` (in 120ths), as the units `ei_scroll.scroll_discrete`
/// counts, keeping the sub-detent remainder in `remainder` for the next event.
///
/// One detent is 120 on both sides of this boundary (`DETENT_UNITS`), so the returned value
/// is `steps * 120` and never a step count: `1` per detent is what a receiver rounds away.
/// It saturates at the `i32` limits — `|total| <= 2 * i32::MAX`, and only the multiply can
/// leave the range (the previous `i32` implementation instead *lost* units at the limits: a
/// remainder of `i32::MAX` plus a positive value saturated instead of carrying the excess
/// into the next event, which broke the conservation invariant
/// `units + remainder == value + previous_remainder`).
pub(crate) fn discrete_units(value: i32, remainder: &mut i32) -> i32 {
    // `i64` accumulator on purpose: the sum of two `i32` cannot overflow it.
    let total = i64::from(value) + i64::from(*remainder);
    let steps = total / i64::from(DETENT_UNITS);
    *remainder = (total - steps * i64::from(DETENT_UNITS)) as i32;
    (steps * i64::from(DETENT_UNITS)).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn key_state(state: KeyState) -> ei::keyboard::KeyState {
    if state.is_down() {
        ei::keyboard::KeyState::Press
    } else {
        ei::keyboard::KeyState::Released
    }
}

fn button_state(state: KeyState) -> ei::button::ButtonState {
    if state.is_down() {
        ei::button::ButtonState::Press
    } else {
        ei::button::ButtonState::Released
    }
}

#[cfg(test)]
mod tests {

    use super::{discrete_units, route_event, select_devices, DeviceOffer, DeviceSelection};
    use input_model::{HidKey, InputEvent, KeyState, MouseButton, Position};

    #[derive(Clone, Debug, PartialEq)]
    enum DiagnosticValue {
        Number(i128),
        Bool(bool),
        Debug(String),
    }

    #[derive(Clone, Debug)]
    struct DiagnosticEvent {
        emitter: std::thread::ThreadId,
        fields: std::collections::BTreeMap<&'static str, DiagnosticValue>,
    }

    impl tracing::field::Visit for DiagnosticEvent {
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.fields
                .insert(field.name(), DiagnosticValue::Number(value.into()));
        }

        fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
            self.fields
                .insert(field.name(), DiagnosticValue::Number(value.into()));
        }

        fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
            self.fields
                .insert(field.name(), DiagnosticValue::Bool(value));
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.fields
                .insert(field.name(), DiagnosticValue::Debug(format!("{value:?}")));
        }
    }

    #[derive(Clone, Default)]
    struct CapturedDiagnostics(std::sync::Arc<std::sync::Mutex<Vec<DiagnosticEvent>>>);

    thread_local! {
        static ACTIVE_DIAGNOSTICS: std::cell::RefCell<Option<CapturedDiagnostics>> =
            const { std::cell::RefCell::new(None) };
    }

    struct ResetDiagnostics(Option<CapturedDiagnostics>);

    impl Drop for ResetDiagnostics {
        fn drop(&mut self) {
            ACTIVE_DIAGNOSTICS.with(|active| active.replace(self.0.take()));
        }
    }

    impl CapturedDiagnostics {
        fn capture(&self, action: impl FnOnce()) {
            static INSTALL: std::sync::Once = std::sync::Once::new();
            INSTALL.call_once(|| {
                // Interest must be stable across every test thread sharing the
                // injection callsite. Route events locally, never filter locally.
                tracing::subscriber::set_global_default(DiagnosticSubscriber)
                    .expect("one process-wide test diagnostic subscriber");
                tracing::callsite::rebuild_interest_cache();
            });
            let previous = ACTIVE_DIAGNOSTICS.with(|active| active.replace(Some(self.clone())));
            let _reset = ResetDiagnostics(previous);
            action();
        }
    }

    struct DiagnosticSubscriber;

    impl tracing::Subscriber for DiagnosticSubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::INFO
        }

        fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
            Some(tracing::level_filters::LevelFilter::INFO)
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let Some(destination) = ACTIVE_DIAGNOSTICS.with(|active| active.borrow().clone())
            else {
                return;
            };
            let mut captured = DiagnosticEvent {
                emitter: std::thread::current().id(),
                fields: std::collections::BTreeMap::new(),
            };
            event.record(&mut captured);
            destination.0.lock().unwrap().push(captured);
        }
    }

    #[tokio::test]
    async fn eis_click_frames_and_lease_end_release_every_held_button() {
        use super::{InjectSource, PortalVersions, UnixStream, WaylandInjector};
        use reis::request::{EisRequest, EisRequestConverter};
        use reis::{eis, handshake::EisHandshaker};

        // An in-process EIS server, never a desktop or portal connection.
        let (client, server) = UnixStream::pair().expect("socket pair");
        let server = tokio::spawn(async move {
            let context = eis::Context::new(server).expect("server context");
            let mut handshake = EisHandshaker::new(&context, 1);
            let mut converter: Option<EisRequestConverter> = None;
            let mut buttons = Vec::new();
            let mut frames = 0;
            while frames < 19 {
                context.read().expect("read client requests");
                while let Some(request) = context.pending_request() {
                    let reis::PendingRequestResult::Request(request) = request else {
                        panic!("invalid EIS request");
                    };
                    if let Some(converter) = converter.as_mut() {
                        converter.handle_request(request).expect("convert request");
                        while let Some(request) = converter.next_request() {
                            match request {
                                EisRequest::Bind(bind) => {
                                    let device = bind.seat.add_device(
                                        Some("test buttons"),
                                        eis::device::DeviceType::Virtual,
                                        reis::request::DeviceCapability::Button.into(),
                                        |_| {},
                                    );
                                    device.resumed();
                                }
                                EisRequest::Ready(ready) => ready.device.resumed(),
                                EisRequest::Button(button) => {
                                    buttons.push((button.button, button.state));
                                }
                                EisRequest::Frame(_) => frames += 1,
                                _ => {}
                            }
                        }
                    } else if let Some(response) =
                        handshake.handle_request(request).expect("handshake")
                    {
                        let requests = EisRequestConverter::new(&context, response, 1);
                        let _ = requests.handle().add_seat(
                            Some("test seat"),
                            reis::request::DeviceCapability::Button.into(),
                        );
                        converter = Some(requests);
                    }
                }
                context.flush().expect("flush server");
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            buttons
        });
        let mut injector = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            WaylandInjector::attach(
                reis::ei::Context::new(client).expect("client context"),
                InjectSource::Direct,
                None,
                PortalVersions::default(),
                None,
                None,
            ),
        )
        .await
        .expect("bounded handshake")
        .expect("attach test injector");
        // Exercise both a mapped key and an unmapped usage without a real keyboard.
        // Neither path emits an EIS frame on this button-only device.
        let diagnostics = CapturedDiagnostics::default();
        let capture_thread = std::thread::current().id();
        diagnostics.capture(|| {
            for key in [
                HidKey::keyboard(0x04),
                HidKey {
                    page: 0xffed,
                    usage: 0xabcd,
                },
            ] {
                injector.last_inject_report = None;
                let outcome = injector.inject(&[InputEvent::Key {
                    key,
                    state: KeyState::Down,
                }]);
                assert!(outcome.os_error.is_some());
            }
        });
        let captured = diagnostics.0.lock().unwrap().clone();
        assert_eq!(captured.len(), 2, "both key failures emit real diagnostics");
        for event in &captured {
            assert_eq!(event.emitter, capture_thread);
            for (field, expected) in [
                ("events", 1),
                ("keys", 1),
                ("pointers", 0),
                ("buttons", 0),
                ("scrolls", 0),
                ("applied", 0),
            ] {
                assert_eq!(
                    event.fields.get(field),
                    Some(&DiagnosticValue::Number(expected))
                );
            }
            assert_eq!(
                event.fields.get("os_error"),
                Some(&DiagnosticValue::Bool(true))
            );
            assert!(event.fields.keys().all(|field| matches!(
                *field,
                "message"
                    | "events"
                    | "keys"
                    | "pointers"
                    | "buttons"
                    | "scrolls"
                    | "applied"
                    | "os_error"
            )));
        }
        let output = format!("{captured:?}");
        for private in [
            "first_key_mapping",
            "page",
            "usage",
            "evdev",
            "HidKey",
            "65517",
            "43981",
            "Some((7, 4, Some(30)))",
        ] {
            assert!(
                !output.contains(private),
                "private key diagnostic: {private}"
            );
        }
        let edge = |button, state| InputEvent::Button { button, state };
        let click = [
            edge(MouseButton::Left, KeyState::Down),
            edge(MouseButton::Left, KeyState::Up),
        ];
        let outcome = injector.inject(&click);
        assert!(outcome.os_error.is_none());
        assert_eq!(outcome.applied_count, 2);
        assert_eq!(injector.applied_edges().buttons_down, 1);
        assert_eq!(injector.applied_edges().buttons_up, 1);
        let outcome = injector.inject(&[
            edge(MouseButton::Left, KeyState::Down),
            edge(MouseButton::Right, KeyState::Down),
            edge(MouseButton::Middle, KeyState::Down),
        ]);
        assert!(outcome.os_error.is_none());
        assert_eq!(outcome.applied_count, 3);
        let failed = injector.release_all_with_flush(|_| Err(rustix::io::Errno::AGAIN));
        assert!(failed.os_error.is_some());
        assert_eq!(
            failed.applied_count, 3,
            "ups were queued before flush failed"
        );
        assert_eq!(injector.ledger.held.buttons.len(), 3);
        let released = injector.release_all();
        assert!(released.os_error.is_none());
        assert_eq!(released.applied_count, 3);
        assert_eq!((released.released_keys, released.released_buttons), (0, 3));
        assert_eq!(injector.release_all().applied_count, 0);
        assert!(injector
            .inject(&[edge(MouseButton::Left, KeyState::Down)])
            .is_ok());
        let missing_keyboard = injector.inject(&[InputEvent::Key {
            key: HidKey::keyboard(0x04),
            state: KeyState::Up,
        }]);
        assert!(missing_keyboard.os_error.is_some());
        let partial = injector.release_all();
        assert!(partial.os_error.is_some());
        assert_eq!(partial.applied_count, 1, "available button still releases");
        assert_eq!((partial.released_keys, partial.released_buttons), (0, 1));
        assert!(injector.ledger.held.buttons.is_empty());
        assert_eq!(injector.ledger.held.keys.len(), 1);
        let retry = injector.release_all();
        assert!(
            retry.os_error.is_some(),
            "unavailable keyboard is never empty success"
        );
        assert_eq!(retry.applied_count, 0);
        assert_eq!((retry.released_keys, retry.released_buttons), (0, 0));
        // The missing-keyboard scenario is complete; the flush-retry scenario below starts
        // from a clean key ledger, so its own assertions are about the flush path alone.
        injector.ledger.held.keys.clear();
        // A failed client flush may have sent any prefix; retrying release must
        // still queue an Up. `applied_count` stays the queued prefix; only the
        // release counters require a successful flush.
        let failed = injector.inject_with_flush(&click, None, |_| Err(rustix::io::Errno::AGAIN));
        assert_eq!(
            failed.applied_count, 2,
            "both edges were queued before flush failed"
        );
        assert!(failed.os_error.is_some());
        assert_eq!(injector.ledger.held.buttons.len(), 1);
        let retried = injector.release_all();
        assert!(retried.os_error.is_none());
        assert_eq!(retried.applied_count, 1);
        assert_eq!((retried.released_keys, retried.released_buttons), (0, 1));
        assert!(injector
            .inject(&[edge(MouseButton::Left, KeyState::Down)])
            .is_ok());
        let failed_release = injector.release_all_with_flush(|_| Err(rustix::io::Errno::AGAIN));
        assert!(failed_release.os_error.is_some());
        assert_eq!(
            failed_release.applied_count, 1,
            "the up was queued before flush failed"
        );
        assert_eq!(
            (
                failed_release.released_keys,
                failed_release.released_buttons
            ),
            (0, 0)
        );
        assert_eq!(injector.ledger.held.buttons.len(), 1);
        let retried_release = injector.release_all();
        assert!(retried_release.os_error.is_none());
        assert_eq!(
            (
                retried_release.released_keys,
                retried_release.released_buttons
            ),
            (0, 1)
        );
        let buttons = tokio::time::timeout(std::time::Duration::from_secs(3), server)
            .await
            .expect("bounded server observation")
            .expect("server task");
        use eis::button::ButtonState::{Press, Released};
        assert_eq!(
            buttons,
            [
                (272, Press),
                (272, Released),
                (272, Press),
                (273, Press),
                (274, Press),
                (272, Released),
                (273, Released),
                (274, Released),
                (272, Released),
                (273, Released),
                (274, Released),
                (272, Press),
                (272, Released),
                (272, Press),
                (272, Released),
                (272, Released),
                (272, Press),
                (272, Released),
                (272, Released)
            ]
        );
    }

    /// A wheel on the wire reaches the device that carries `ei_scroll`, as whole detents of
    /// 120 in the protocol's own vertical sign, each one inside its own frame.
    ///
    /// This is the receiver end of the "the wheel does nothing on the other computer" bug:
    /// the request used to carry whole *detents* (`1`) instead of the 120ths
    /// `ei_scroll.scroll_discrete` counts, which KWin turns into `1 * 15/120` degrees — a
    /// scroll too small to become a step.
    #[tokio::test]
    async fn eis_scroll_goes_to_the_scroll_device_in_120ths_with_a_frame_each() {
        use super::{InjectSource, PortalVersions, UnixStream, WaylandInjector};
        use reis::request::{DeviceCapability, EisRequest, EisRequestConverter};
        use reis::{eis, handshake::EisHandshaker};

        // An in-process EIS server, never a desktop or portal connection. Device 0 has the
        // scroll interface, device 1 is the keyboard: a request on device 1 would be the
        // "wrong device" failure this test also guards.
        let (client, server) = UnixStream::pair().expect("socket pair");
        let server = tokio::spawn(async move {
            let context = eis::Context::new(server).expect("server context");
            let mut handshake = EisHandshaker::new(&context, 1);
            let mut converter: Option<EisRequestConverter> = None;
            let mut scroll_device = None;
            let mut keys = Vec::new();
            let mut scrolls: Vec<(bool, i32, i32)> = Vec::new();
            let mut motions = Vec::new();
            let mut frames = 0usize;
            while scrolls.len() < 4 || keys.len() < 7 || motions.len() < 2 || frames < 13 {
                context.read().expect("read client requests");
                while let Some(request) = context.pending_request() {
                    let reis::PendingRequestResult::Request(request) = request else {
                        panic!("invalid EIS request");
                    };
                    if let Some(converter) = converter.as_mut() {
                        converter.handle_request(request).expect("convert request");
                        while let Some(request) = converter.next_request() {
                            match request {
                                EisRequest::Bind(bind) => {
                                    let pointer = bind.seat.add_device(
                                        Some("test pointer"),
                                        eis::device::DeviceType::Virtual,
                                        DeviceCapability::Pointer
                                            | DeviceCapability::PointerAbsolute
                                            | DeviceCapability::Button
                                            | DeviceCapability::Scroll,
                                        |dev| dev.device().region(0, 0, 100, 80, 1.0),
                                    );
                                    scroll_device = Some(pointer.clone());
                                    pointer.resumed();
                                    let keyboard = bind.seat.add_device(
                                        Some("test keyboard"),
                                        eis::device::DeviceType::Virtual,
                                        DeviceCapability::Keyboard.into(),
                                        |_| {},
                                    );
                                    keyboard.resumed();
                                }
                                EisRequest::Ready(ready) => ready.device.resumed(),
                                EisRequest::KeyboardKey(key) => keys.push((key.key, key.state)),
                                EisRequest::PointerMotion(motion) => motions.push((motion.dx,motion.dy)),
                                EisRequest::ScrollDiscrete(scroll) => scrolls.push((
                                    Some(&scroll.device) == scroll_device.as_ref(),
                                    scroll.discrete_dx,
                                    scroll.discrete_dy,
                                )),
                                EisRequest::ScrollDelta(discrete) => panic!(
                                    "a wheel must be injected discretely, not smoothly: {discrete:?}"
                                ),
                                EisRequest::Frame(_) => frames += 1,
                                _ => {}
                            }
                        }
                    } else if let Some(response) =
                        handshake.handle_request(request).expect("handshake")
                    {
                        let requests = EisRequestConverter::new(&context, response, 1);
                        let _ = requests.handle().add_seat(
                            Some("test seat"),
                            DeviceCapability::Pointer
                                | DeviceCapability::PointerAbsolute
                                | DeviceCapability::Keyboard
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll,
                        );
                        converter = Some(requests);
                    }
                }
                context.flush().expect("flush server");
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            (scrolls, keys, motions, frames)
        });
        let mut injector = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            WaylandInjector::attach(
                reis::ei::Context::new(client).expect("client context"),
                InjectSource::Direct,
                None,
                PortalVersions::default(),
                None,
                None,
            ),
        )
        .await
        .expect("bounded handshake")
        .expect("attach test injector");
        assert_eq!(
            injector.device_for_event(InputEvent::Scroll { h120: 0, v120: 120 }),
            Some(0),
            "the scroll-capable pointer device is the one to emulate"
        );
        assert!(
            futures_util::poll!(std::pin::pin!(injector.pump())).is_ready(),
            "idle pumping must not sleep"
        );
        injector.prepare_inject().await.expect("active receiver");
        injector.devices[0].resumed = false;
        assert!(!injector.is_resumed(), "the keyboard alone is insufficient");
        assert!(matches!(
            injector.prepare_inject().await,
            Err(super::WaylandError::DevicePaused)
        ));
        injector.devices[0].resumed = true;
        injector.prepare_inject().await.expect("pointer resumed");
        // One detent up, then two half detents (one detent), then a detent right, then one
        // detent down: four requests, each in its own frame.
        for event in [
            InputEvent::Scroll { h120: 0, v120: 120 },
            InputEvent::Scroll { h120: 0, v120: 60 },
            InputEvent::Scroll { h120: 0, v120: 60 },
            InputEvent::Scroll { h120: 120, v120: 0 },
            InputEvent::Scroll {
                h120: 0,
                v120: -120,
            },
        ] {
            let outcome = injector.inject(&[event]);
            assert!(outcome.os_error.is_none(), "{outcome:?}");
            assert_eq!(outcome.applied_count, 1);
        }
        // The last stage of the counter chain: the wheel the injector actually applied.
        assert_eq!(injector.applied_edges().wheel_v, 4);
        assert_eq!(injector.applied_edges().wheel_h, 1);
        // A separate keyboard device loses its flush after Down+Up. The
        // conservative ledger must queue another Up on the same connection.
        let key = |state| InputEvent::Key {
            key: HidKey::keyboard(4),
            state,
        };
        let failed =
            injector.inject_with_flush(&[key(KeyState::Down), key(KeyState::Up)], None, |_| {
                Err(rustix::io::Errno::AGAIN)
            });
        assert_eq!(
            failed.applied_count, 2,
            "edges were queued before flush failed"
        );
        assert!(failed.os_error.is_some());
        assert_eq!(injector.ledger.held.keys.len(), 1);
        let retried = injector.release_all();
        assert!(retried.os_error.is_none());
        assert_eq!((retried.released_keys, retried.released_buttons), (1, 0));
        assert!(injector.inject(&[key(KeyState::Down)]).is_ok());
        assert!(injector
            .inject(&[key(KeyState::Up), key(KeyState::Down)])
            .is_ok());
        let released = injector.release_all();
        assert!(released.os_error.is_none());
        assert_eq!((released.released_keys, released.released_buttons), (1, 0));
        let (mut cursor, _) = crate::RelativeCursor::enter(crate::RelativeBounds {
            x: -20,
            y: 0,
            width: 100,
            height: 80,
        });
        let result = injector.inject_relative(
            &[
                InputEvent::PointerAbsolute(Position::new(0.0, 10.0)),
                InputEvent::PointerAbsolute(Position::new(110.0, 6.0)),
            ],
            &mut cursor,
        );
        assert!(result.is_ok());
        assert_eq!(result.actual, Some(Position::new(79.0, 6.0)));
        let (scrolls, keys, motions, frames) =
            tokio::time::timeout(std::time::Duration::from_secs(3), server)
                .await
                .expect("bounded server observation")
                .expect("server task");
        assert_eq!(
            scrolls,
            [
                // Positive wire units are *up*; `ei_scroll` counts positive as down.
                (true, 0, -120),
                // Two halves were accumulated, not dropped, and not sent twice.
                (true, 0, -120),
                // Horizontal keeps its sign: positive is right on both sides.
                (true, 120, 0),
                (true, 0, 120),
            ]
        );
        use eis::keyboard::KeyState::{Press, Released};
        assert_eq!(
            keys,
            [
                (30, Press),
                (30, Released),
                (30, Released),
                (30, Press),
                (30, Released),
                (30, Press),
                (30, Released),
            ]
        );
        assert_eq!(motions, [(20.0, 10.0), (79.0, -4.0)]);
        assert_eq!(
            frames, 13,
            "each emulated scroll, key edge and translated motion has its own frame"
        );
        // The socket closed without an explicit Disconnected. Never re-poll its EOF or
        // acknowledge a new lease on the strength of the last DeviceResumed.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while injector.is_connected() {
                injector.pump().await;
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("EIS server closure must reach the sender");
        assert!(!injector.is_resumed());
        assert_eq!(injector.ei_protocol_version(), None);
        assert!(matches!(
            injector.prepare_inject().await,
            Err(super::WaylandError::EiDisconnected)
        ));
        assert_eq!(injector.pump().await, 0);
        assert!(injector.release_all().is_ok(), "no holds were outstanding");
        let attempted = injector.inject(&[key(KeyState::Up)]);
        assert_eq!(attempted.applied_count, 0);
        assert!(matches!(
            attempted.os_error,
            Some(super::WaylandError::EiDisconnected)
        ));
        assert!(
            !injector.release_all().is_ok(),
            "unconfirmed recovery must stay failed"
        );
    }

    /// One detent in, one detent out: the whole unit chain this backend owns, with the wire's
    /// 120 per detent as the only unit in the middle.
    ///
    /// The chain is: a Windows hook reports one physical notch as `WHEEL_DELTA` = 120 in
    /// `Scroll.v120` (positive is up), the agent, the core, the router and the transport copy
    /// that field unchanged (`transport/tests/convert.rs` round-trips it, and the two-core
    /// harness sees one event per detent), and this crate turns it into
    /// `ei_scroll.scroll_discrete`, which counts 120 per detent too. So exactly one division by
    /// 120 and one multiplication by 120 may exist on this path, and for a whole detent they
    /// are the identity: `1` (a detent count) or `14400` (a double multiply) at the EIS socket
    /// are both bugs, and the first one is the one the owner saw (browsers rounded 1 * 15/120
    /// degrees away to nothing, smooth surfaces scrolled a sliver).
    #[test]
    fn a_detent_is_120_at_the_eis_output_and_120_on_the_wire_back() {
        // The value the hook produces for one physical notch, and the wire value for it.
        const WHEEL_DELTA: i32 = 120;
        let mut remainder = 0;
        assert_eq!(
            discrete_units(WHEEL_DELTA, &mut remainder),
            WHEEL_DELTA,
            "one detent down the wire is one detent at the EIS socket"
        );
        assert_eq!(remainder, 0, "a whole detent leaves no remainder");
        assert_eq!(discrete_units(-WHEEL_DELTA, &mut remainder), -WHEEL_DELTA);
        assert_eq!(remainder, 0);

        // The other direction, through the same two units: the compositor's own detent reaches
        // EIS as `ei_scroll.scroll_discrete` = 120 per detent (`ei-scroll.xml`), and must come
        // back out as one detent, not 120 of them (down, down, in EIS' sign on both ends).
        for detent in [-1_i32, 1] {
            let (h120, v120) = crate::capture::discrete_scroll(0, detent * WHEEL_DELTA);
            assert_eq!(
                v120,
                -detent * WHEEL_DELTA,
                "the wire sign flips, the unit stays"
            );
            assert_eq!(
                eis_units_of(v120),
                detent * WHEEL_DELTA,
                "the same detent must come back out, not a multiple of it"
            );
            assert_eq!(h120, 0);
        }
        // A high-resolution compositor fraction stays a fraction on the wire.
        assert_eq!(crate::capture::discrete_scroll(0, 30), (0, -30));
        assert_eq!(crate::capture::discrete_scroll(120, 0), (120, 0));
    }

    /// The value the injector puts on the EIS socket for a wire `v120`: the 120ths the wire
    /// carries, with the EIS vertical sign applied.
    fn eis_units_of(v120: i32) -> i32 {
        let mut remainder = 0;
        let units = discrete_units(v120, &mut remainder);
        assert_eq!(remainder, 0);
        units.saturating_neg()
    }

    #[test]
    fn selects_absolute_pointer_over_relative_and_keeps_keyboard() {
        let selection = select_devices(&[
            DeviceOffer {
                absolute_with_region: true,
                button: true,
                scroll: true,
                ..DeviceOffer::default()
            },
            DeviceOffer {
                relative_pointer: true,
                keyboard: true,
                button: true,
                scroll: true,
                ..DeviceOffer::default()
            },
        ]);
        assert_eq!(selection.pointer, Some(0));
        assert_eq!(selection.absolute, Some(0));
        assert_eq!(selection.relative, Some(1));
        assert_eq!(selection.keyboard, Some(1));
        assert_eq!(selection.button, Some(0));
        assert_eq!(selection.scroll, Some(0));
        assert_eq!(
            route_event(selection, InputEvent::PointerRelative { dx: -7, dy: 12 }),
            Some(1),
            "Remote deltas must use the relative device despite absolute preference"
        );
        assert_eq!(
            route_event(
                selection,
                InputEvent::PointerAbsolute(Position::new(1.0, 2.0))
            ),
            Some(0)
        );
    }

    #[test]
    fn relative_pointer_is_fallback_and_keyboard_only_is_degraded() {
        let relative = select_devices(&[
            DeviceOffer {
                relative_pointer: true,
                ..DeviceOffer::default()
            },
            DeviceOffer {
                keyboard: true,
                ..DeviceOffer::default()
            },
        ]);
        assert_eq!(relative.pointer, Some(0));
        assert_eq!(relative.absolute, None);
        assert_eq!(relative.keyboard, Some(1));

        let keyboard_only = select_devices(&[DeviceOffer {
            keyboard: true,
            ..DeviceOffer::default()
        }]);
        assert_eq!(keyboard_only.pointer, None);
        assert_eq!(keyboard_only.keyboard, Some(0));
        let key = InputEvent::Key {
            key: HidKey { page: 7, usage: 4 },
            state: KeyState::Down,
        };
        assert_eq!(route_event(keyboard_only, key), Some(0));
        assert_eq!(
            route_event(
                keyboard_only,
                InputEvent::PointerAbsolute(Position::new(0.0, 0.0))
            ),
            None
        );
    }

    #[test]
    fn routes_each_event_to_its_selected_device() {
        let selection = DeviceSelection {
            absolute: Some(0),
            relative: Some(1),
            pointer: Some(0),
            keyboard: Some(2),
            button: Some(0),
            scroll: Some(1),
        };
        for (event, expected) in [
            (
                InputEvent::PointerAbsolute(Position::new(1.0, 2.0)),
                Some(0),
            ),
            (InputEvent::PointerRelative { dx: 1, dy: 2 }, Some(1)),
            (
                InputEvent::Key {
                    key: HidKey { page: 7, usage: 4 },
                    state: KeyState::Down,
                },
                Some(2),
            ),
            (
                InputEvent::Button {
                    button: MouseButton::Left,
                    state: KeyState::Down,
                },
                Some(0),
            ),
            (InputEvent::Scroll { h120: 0, v120: 120 }, Some(1)),
        ] {
            assert_eq!(route_event(selection, event), expected);
        }
    }
    #[test]
    fn detents_truncate_toward_zero_and_keep_signed_remainders() {
        for (input, units, leftover) in [
            (-121, -120, -1),
            (-120, -120, 0),
            (-119, 0, -119),
            (0, 0, 0),
            (119, 0, 119),
            (120, 120, 0),
            (121, 120, 1),
            (i32::MAX, 2147483640, 7),
            (i32::MIN, -2147483640, -8),
        ] {
            let mut remainder = 0;
            assert_eq!(discrete_units(input, &mut remainder), units);
            assert_eq!(remainder, leftover);
        }
        // The unit is the protocol's (`ei_scroll.scroll_discrete` counts 120 per detent);
        // a whole step is never `1` here.
        let mut remainder = 0;
        assert_eq!(discrete_units(120, &mut remainder), 120);
    }

    #[test]
    fn detent_streams_conserve_units_across_direction_changes() {
        let mut remainder = 0;
        let mut input_sum = 0_i64;
        let mut output_sum = 0_i64;
        for delta in [119, 1, -40, -40, -41, 2, 239, -119, -121, 0] {
            input_sum += i64::from(delta);
            output_sum += i64::from(discrete_units(delta, &mut remainder));
            assert_eq!(output_sum + i64::from(remainder), input_sum);
            assert!(remainder.abs() < 120);
        }
    }

    #[test]
    fn detents_saturate_at_the_integer_limits_instead_of_wrapping() {
        // `|value + remainder|` is at most `2 * i32::MAX`, which does not fit the 120ths
        // `scroll_discrete` takes; the excess is clamped, and the remainder keeps the
        // sub-detent part so the stream stays signed.
        for (input, previous, units, leftover) in
            [(i32::MAX, 119, i32::MAX, 6), (i32::MIN, -119, i32::MIN, -7)]
        {
            let mut remainder = previous;
            assert_eq!(discrete_units(input, &mut remainder), units);
            assert_eq!(remainder, leftover);
        }
    }
}

#[cfg(test)]
mod release_tests {
    use super::{DeviceSelection, InjectionLedger};
    use input_model::{HidKey, InputEvent, KeyState, MouseButton};

    fn key(state: KeyState) -> InputEvent {
        InputEvent::Key {
            key: HidKey::keyboard(0x04),
            state,
        }
    }

    fn button(state: KeyState) -> InputEvent {
        InputEvent::Button {
            button: MouseButton::Left,
            state,
        }
    }

    #[test]
    fn queued_release_flush_failure_keeps_native_retry_nonempty() {
        let mut ledger = InjectionLedger::default();
        ledger.queued(key(KeyState::Down));
        ledger.queued(button(KeyState::Down));
        ledger.flushed(true);
        let releases = ledger.releases();
        assert_eq!(releases, [key(KeyState::Up), button(KeyState::Up)]);
        ledger.remember_releases(&releases);
        for event in &releases {
            ledger.queued(*event);
        }
        ledger.flushed(false);
        assert_eq!(
            ledger.releases(),
            releases,
            "no empty-success second release"
        );
        let retry = ledger.releases();
        ledger.remember_releases(&retry);
        for event in retry {
            ledger.queued(event);
        }
        ledger.flushed(true);
        assert!(ledger.releases().is_empty());
    }

    #[test]
    fn partial_recovery_only_retires_the_successfully_flushed_prefix() {
        let mut ledger = InjectionLedger::default();
        let releases = [key(KeyState::Up), button(KeyState::Up)];
        ledger.remember_releases(&releases);
        ledger.queued(releases[0]);
        ledger.flushed(true);
        assert_eq!(ledger.releases(), [releases[1]]);
        ledger.queued(releases[1]);
        ledger.flushed(false);
        assert_eq!(ledger.releases(), [releases[1]]);
        ledger.queued(releases[1]);
        ledger.flushed(true);
        assert!(ledger.releases().is_empty());
    }

    #[test]
    fn unqueued_recovery_and_unmapped_keys_cannot_turn_into_empty_success() {
        let mut ledger = InjectionLedger::default();
        let unmapped = InputEvent::Key {
            key: HidKey {
                page: 0xffed,
                usage: 0xabcd,
            },
            state: KeyState::Up,
        };
        let releases = [unmapped, button(KeyState::Up)];
        // A paused device or an encoding failure queues nothing.
        ledger.remember_releases(&releases);
        ledger.flushed(true);
        assert_eq!(ledger.releases(), releases);
        ledger.remember_releases(&releases);
        ledger.flushed(false);
        assert_eq!(ledger.releases(), releases);
    }

    #[test]
    fn successful_exact_release_preserves_later_downs_and_unrequested_holds() {
        let mut ledger = InjectionLedger::default();
        ledger.queued(button(KeyState::Down));
        ledger.flushed(true);
        let events = [key(KeyState::Down), key(KeyState::Up), key(KeyState::Down)];
        ledger.remember_releases(&events);
        for event in events {
            ledger.queued(event);
        }
        ledger.flushed(true);
        assert_eq!(ledger.releases(), [key(KeyState::Up), button(KeyState::Up)]);
        ledger.queued(key(KeyState::Up));
        ledger.flushed(true);
        assert_eq!(ledger.releases(), [button(KeyState::Up)]);
    }

    #[test]
    fn only_the_observed_paused_device_neutralizes_its_own_holds() {
        let mut ledger = InjectionLedger::default();
        let selection = DeviceSelection {
            keyboard: Some(1),
            button: Some(0),
            ..DeviceSelection::default()
        };
        ledger.remember_releases(&[key(KeyState::Up), button(KeyState::Up)]);
        ledger.paused(selection, 2);
        assert_eq!(ledger.releases().len(), 2, "unrelated pause is no proof");
        assert!(
            ledger.holds_on(selection, 0),
            "removal must preserve uncertainty"
        );
        ledger.paused(selection, 0);
        assert_eq!(ledger.releases(), [key(KeyState::Up)]);
        assert!(!ledger.holds_on(selection, 0));
        assert!(ledger.holds_on(selection, 1));
        ledger.paused(selection, 1);
        assert!(ledger.releases().is_empty());
    }
}
