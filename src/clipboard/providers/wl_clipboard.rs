//! Standalone Wayland Data-Control Clipboard Provider
//!
//! Owns an ext-data-control-v1 (or wlr-data-control-v1) device and source on
//! its own Wayland connection, so it composes with any session strategy.
//! Unlike the `DataControlClipboardProvider` (which wraps portal-generic's
//! `ClipboardBackend`), it needs no portal-generic session.
//!
//! # Delayed rendering
//!
//! MS-RDPECLIP sends clipboard data "only if a paste operation is executed"
//! (§1.3.1.4). A data-control source answers a paste by writing to the fd it
//! is handed in `send`, and nothing in the protocol requires that write to be
//! immediate. So a remote copy is announced as formats only; a local paste
//! parks its fd and raises one `SelectionTransfer`, and the answer from the
//! RDP client is written to every fd waiting on that format. UTF-8 text is
//! the one format fetched right away: Klipper and KSystemClipboard read every
//! new text selection synchronously, so a round trip at that moment would
//! stall plasmashell. Images, HTML and files cross the network only when
//! something pastes them.
//!
//! # Clipboard change detection
//!
//! The same connection receives the device's `selection` events. Our own
//! offers carry a private marker type; an unmarked selection whose bytes
//! equal what we delivered is a clipboard manager re-offering it. Without a
//! usable data-control global the provider falls back to polling
//! `wl-paste` for changes and cannot set the selection.

use std::{
    collections::{HashMap, HashSet},
    io::Read,
    os::fd::OwnedFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use wl_clipboard_rs::paste as wl_paste;

use crate::clipboard::{
    error::{ClipboardError, Result},
    provider::{ClipboardProvider, ClipboardProviderEvent, OwnerChangeOrigin},
};

/// Polling interval of the fallback change detector.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Private MIME type carried by every selection the server sets. A local copy
/// can offer exactly the types we last set (a VM HTML copy after a client HTML
/// copy), so the type set alone cannot tell our own offer from a new one.
const OWN_SELECTION_MARKER: &str = "application/x-lamco-rdp-server-selection";

/// How long the owner of an unmarked selection gets to hand over its bytes
/// when checking whether it is re-offering what we set.
const ECHO_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// The text format the clipboard manager announces for CF_UNICODETEXT.
const UTF8_TEXT: &str = "text/plain;charset=utf-8";

/// Text targets Wayland and XWayland apps ask for, all served from the
/// UTF-8 text.
const TEXT_ALIASES: [&str; 4] = ["text/plain", "UTF8_STRING", "STRING", "TEXT"];

/// Bytes delivered per format, shared with the change detector.
type Delivered = Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>;

/// Whether a selection is one we set (directly, or re-offered unchanged by a
/// clipboard manager) or a new local copy.
fn selection_is_ours(
    types: &HashSet<String>,
    delivered: &Mutex<HashMap<String, Arc<Vec<u8>>>>,
) -> bool {
    if types.contains(OWN_SELECTION_MARKER) {
        return true;
    }
    let candidate = {
        let guard = delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        types.iter().find_map(|mime| {
            guard
                .get(mime)
                .map(|bytes| (mime.clone(), Arc::clone(bytes)))
        })
    };
    let Some((mime, ours)) = candidate else {
        return false;
    };
    read_selection_bounded(mime).is_some_and(|bytes| bytes == *ours)
}

/// Read the current selection in `mime` on a helper thread, so an owner that
/// never writes cannot stall the caller.
fn read_selection_bounded(mime: String) -> Option<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("wl-clipboard-echo-read".into())
        .spawn(move || {
            let bytes = wl_paste::get_contents(
                wl_paste::ClipboardType::Regular,
                wl_paste::Seat::Unspecified,
                wl_paste::MimeType::Specific(&mime),
            )
            .ok()
            .and_then(|(mut pipe, _)| {
                let mut buf = Vec::new();
                pipe.read_to_end(&mut buf).ok().map(|_| buf)
            });
            let _ = tx.send(bytes);
        })
        .ok()?;
    rx.recv_timeout(ECHO_READ_TIMEOUT).ok().flatten()
}

/// The format a paste request is served from: text aliases share the UTF-8
/// text.
fn canonical_mime(mime: &str) -> &str {
    if TEXT_ALIASES.contains(&mime) {
        UTF8_TEXT
    } else {
        mime
    }
}

/// Everything our source offers for an announced format list: the formats
/// themselves, the text aliases when UTF-8 text is among them, and the marker.
fn offered_mimes(announced: &[String]) -> Vec<String> {
    let mut offered: Vec<String> = Vec::with_capacity(announced.len() + TEXT_ALIASES.len() + 1);
    for mime in announced {
        if !offered.contains(mime) {
            offered.push(mime.clone());
        }
    }
    if announced.iter().any(|m| m == UTF8_TEXT) {
        for alias in TEXT_ALIASES {
            if !offered.iter().any(|m| m == alias) {
                offered.push(alias.to_string());
            }
        }
    }
    offered.push(OWN_SELECTION_MARKER.to_string());
    offered
}

/// Work for the clipboard thread, which owns every Wayland object.
enum Command {
    /// Take the selection with these formats.
    SetSelection { mime_types: Vec<String> },
    /// The answer to a `SelectionTransfer`; `None` means no data.
    Complete { serial: u32, data: Option<Vec<u8>> },
    /// The RDP client is gone: give up the selection and waiting pastes.
    Release,
}

/// Command channel plus a pipe that wakes the thread out of `poll`.
struct CommandSender {
    tx: std::sync::mpsc::Sender<Command>,
    wake: OwnedFd,
}

impl CommandSender {
    fn send(&self, command: Command) -> Result<()> {
        self.tx
            .send(command)
            .map_err(|_| ClipboardError::PortalError("wl-clipboard thread has exited".into()))?;
        // A full pipe already holds a pending wake-up.
        let _ = nix::unistd::write(&self.wake, &[1]);
        Ok(())
    }
}

/// Standalone data-control clipboard provider.
pub struct WlClipboardProvider {
    event_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<ClipboardProviderEvent>>>,
    shutdown: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    commands: CommandSender,
    /// Set once the thread holds a data-control device; without one the
    /// selection cannot be set.
    can_own_selection: Arc<AtomicBool>,
}

impl Default for WlClipboardProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl WlClipboardProvider {
    #[expect(
        clippy::expect_used,
        reason = "pipe creation fails only on fd exhaustion at startup"
    )]
    pub fn new() -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let can_own_selection = Arc::new(AtomicBool::new(false));
        let (command_tx, command_rx) = std::sync::mpsc::channel();
        let (wake_rx, wake_tx) =
            nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK | nix::fcntl::OFlag::O_CLOEXEC)
                .expect("wl-clipboard wake pipe");

        let thread_shutdown = Arc::clone(&shutdown);
        let thread_can_own = Arc::clone(&can_own_selection);
        let thread = std::thread::Builder::new()
            .name("wl-clipboard".into())
            .spawn(move || {
                clipboard_thread(
                    thread_shutdown,
                    event_tx,
                    command_rx,
                    wake_rx,
                    thread_can_own,
                );
            })
            .ok();

        info!(
            "wl-clipboard clipboard provider created (WAYLAND_DISPLAY={:?})",
            std::env::var("WAYLAND_DISPLAY").unwrap_or_default()
        );

        Self {
            event_rx: std::sync::Mutex::new(Some(event_rx)),
            shutdown,
            thread: Mutex::new(thread),
            commands: CommandSender {
                tx: command_tx,
                wake: wake_tx,
            },
            can_own_selection,
        }
    }
}

fn clipboard_thread(
    shutdown: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<ClipboardProviderEvent>,
    commands: std::sync::mpsc::Receiver<Command>,
    wake: OwnedFd,
    can_own_selection: Arc<AtomicBool>,
) {
    let delivered: Delivered = Arc::default();

    #[cfg(feature = "wayland")]
    match data_control::Session::connect(events.clone(), Arc::clone(&delivered)) {
        Some(session) => {
            can_own_selection.store(true, Ordering::Relaxed);
            info!("wl-clipboard: data-control device ready");
            session.run(&shutdown, &commands, &wake);
            can_own_selection.store(false, Ordering::Relaxed);
            debug!("wl-clipboard thread exiting");
            return;
        }
        None => info!("wl-clipboard: no data-control device; polling for changes only"),
    }

    #[cfg(not(feature = "wayland"))]
    let _ = (&commands, &wake, &can_own_selection);

    poll_for_changes(&shutdown, &events, &delivered);
}

// ─── Data-control session (requires `wayland` feature) ─────────────────────

#[cfg(feature = "wayland")]
mod data_control {
    use std::{
        collections::HashMap,
        io::Write,
        os::fd::{AsFd, OwnedFd},
        sync::{Arc, atomic::AtomicBool},
    };

    use nix::poll::{PollFd, PollFlags, PollTimeout};
    use tokio::sync::mpsc;
    use wayland_client::{
        Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child,
        globals::{GlobalListContents, registry_queue_init},
        protocol::{wl_registry::WlRegistry, wl_seat::WlSeat},
    };
    use wayland_protocols::ext::data_control::v1::client::{
        ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
        ext_data_control_manager_v1::ExtDataControlManagerV1,
        ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
        ext_data_control_source_v1::{self, ExtDataControlSourceV1},
    };
    use wayland_protocols_wlr::data_control::v1::client::{
        zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
        zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
        zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
    };

    use super::{
        ClipboardProviderEvent, Command, Delivered, HashSet, OwnerChangeOrigin, UTF8_TEXT,
        canonical_mime, debug, info, offered_mimes, selection_is_ours, warn,
    };

    enum Manager {
        Ext(ExtDataControlManagerV1),
        Wlr(ZwlrDataControlManagerV1),
    }

    enum Device {
        Ext(ExtDataControlDeviceV1),
        Wlr(ZwlrDataControlDeviceV1),
    }

    enum Source {
        Ext(ExtDataControlSourceV1),
        Wlr(ZwlrDataControlSourceV1),
    }

    impl Source {
        fn offer(&self, mime: String) {
            match self {
                Self::Ext(s) => s.offer(mime),
                Self::Wlr(s) => s.offer(mime),
            }
        }

        fn destroy(&self) {
            match self {
                Self::Ext(s) => s.destroy(),
                Self::Wlr(s) => s.destroy(),
            }
        }

        fn id(&self) -> wayland_client::backend::ObjectId {
            match self {
                Self::Ext(s) => s.id(),
                Self::Wlr(s) => s.id(),
            }
        }
    }

    /// A format being fetched from the RDP client and the pastes waiting on it.
    struct Fetch {
        serial: u32,
        waiters: Vec<OwnedFd>,
    }

    pub(super) struct State {
        manager: Manager,
        device: Device,
        events: mpsc::UnboundedSender<ClipboardProviderEvent>,
        delivered: Delivered,
        next_serial: u32,

        // Our selection
        source: Option<Source>,
        offered: Vec<String>,
        cache: HashMap<String, Arc<Vec<u8>>>,
        fetches: HashMap<String, Fetch>,

        // The compositor's selection
        wlr_offers: HashMap<ZwlrDataControlOfferV1, Vec<String>>,
        ext_offers: HashMap<ExtDataControlOfferV1, Vec<String>>,
        current_mime_types: HashSet<String>,
        selection_changed: bool,
    }

    impl State {
        fn set_selection(&mut self, mime_types: &[String], qh: &QueueHandle<Self>) {
            let source = match &self.manager {
                Manager::Ext(m) => Source::Ext(m.create_data_source(qh, ())),
                Manager::Wlr(m) => Source::Wlr(m.create_data_source(qh, ())),
            };
            let offered = offered_mimes(mime_types);
            for mime in &offered {
                source.offer(mime.clone());
            }
            match (&self.device, &source) {
                (Device::Ext(d), Source::Ext(s)) => d.set_selection(Some(s)),
                (Device::Wlr(d), Source::Wlr(s)) => d.set_selection(Some(s)),
                _ => unreachable!("source and device come from the same manager"),
            }
            // Replace, then destroy: destroying the current source first would
            // leave an empty clipboard for a moment, which Klipper answers by
            // re-offering its last history item.
            self.forget_selection();
            self.source = Some(source);
            self.offered = offered;

            if mime_types.iter().any(|m| m == UTF8_TEXT) {
                let serial = self.request(UTF8_TEXT.to_string(), Vec::new());
                debug!("wl-clipboard: fetching the text up front (serial {serial})");
            }
        }

        /// Drop our selection state. Waiting pastes see end-of-file.
        fn forget_selection(&mut self) {
            if let Some(old) = self.source.take() {
                old.destroy();
            }
            self.offered.clear();
            self.cache.clear();
            self.fetches.clear();
            self.delivered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }

        /// Ask the manager for `mime` from the RDP client.
        fn request(&mut self, mime: String, waiters: Vec<OwnedFd>) -> u32 {
            let serial = self.next_serial;
            self.next_serial = self.next_serial.wrapping_add(1);
            self.fetches.insert(mime.clone(), Fetch { serial, waiters });
            let _ = self.events.send(ClipboardProviderEvent::SelectionTransfer {
                serial,
                mime_type: mime,
            });
            serial
        }

        fn on_send(&mut self, mime: &str, fd: OwnedFd) {
            if !self.offered.iter().any(|m| m == mime) {
                debug!("wl-clipboard: paste asked for {mime}, which we do not offer");
                return;
            }
            let format = canonical_mime(mime).to_string();
            if let Some(bytes) = self.cache.get(&format) {
                write_in_background(fd, Arc::clone(bytes));
            } else if let Some(fetch) = self.fetches.get_mut(&format) {
                fetch.waiters.push(fd);
            } else {
                let serial = self.request(format.clone(), vec![fd]);
                info!(
                    "wl-clipboard: paste of {format} requested from the client (serial {serial})"
                );
            }
        }

        fn complete(&mut self, serial: u32, data: Option<Vec<u8>>) {
            let Some(format) = self
                .fetches
                .iter()
                .find(|(_, fetch)| fetch.serial == serial)
                .map(|(format, _)| format.clone())
            else {
                debug!(
                    "wl-clipboard: answer for serial {serial} arrived after its selection was replaced"
                );
                return;
            };
            let Some(fetch) = self.fetches.remove(&format) else {
                return;
            };
            let Some(data) = data.filter(|d| !d.is_empty()) else {
                debug!(
                    "wl-clipboard: no {format} from the client; {} paste(s) get nothing",
                    fetch.waiters.len()
                );
                return;
            };
            let bytes = Arc::new(data);
            debug!(
                "wl-clipboard: {} bytes of {format} for {} waiting paste(s)",
                bytes.len(),
                fetch.waiters.len()
            );
            for fd in fetch.waiters {
                write_in_background(fd, Arc::clone(&bytes));
            }
            self.delivered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(format.clone(), Arc::clone(&bytes));
            self.cache.insert(format, bytes);
        }

        fn on_cancelled(&mut self, id: &wayland_client::backend::ObjectId) {
            if self.source.as_ref().is_some_and(|s| s.id() == *id) {
                debug!("wl-clipboard: another client took the selection");
                self.forget_selection();
            }
        }

        fn apply(&mut self, command: Command, qh: &QueueHandle<Self>) {
            match command {
                Command::SetSelection { mime_types } => self.set_selection(&mime_types, qh),
                Command::Complete { serial, data } => self.complete(serial, data),
                Command::Release => {
                    if self.source.is_some() {
                        debug!("wl-clipboard: RDP client gone, releasing the selection");
                    }
                    self.forget_selection();
                }
            }
        }

        fn on_selection(&mut self, types: HashSet<String>) {
            // A new copy can offer the same types as the last one (VM text
            // after VM text), so every Selection event counts.
            self.current_mime_types = types;
            self.selection_changed = true;
        }

        fn report_selection_change(&mut self) {
            if !std::mem::take(&mut self.selection_changed) {
                return;
            }
            let current = &self.current_mime_types;
            if current.is_empty() {
                debug!("wl-clipboard: clipboard cleared");
            } else if selection_is_ours(current, &self.delivered) {
                debug!(
                    "wl-clipboard: selection change is ours ({} types)",
                    current.len()
                );
            } else {
                info!(
                    "wl-clipboard: selection changed ({} types: {:?})",
                    current.len(),
                    current
                );
                let _ = self.events.send(ClipboardProviderEvent::SelectionChanged {
                    mime_types: current.iter().cloned().collect(),
                    origin: OwnerChangeOrigin::ConfirmedForeign,
                });
            }
        }
    }

    /// Answer a paste without holding up the Wayland thread; a 16 MB image
    /// into a slow reader would otherwise block every other event.
    fn write_in_background(fd: OwnedFd, bytes: Arc<Vec<u8>>) {
        let spawned = std::thread::Builder::new()
            .name("wl-clipboard-send".into())
            .spawn(move || {
                let mut file = std::fs::File::from(fd);
                if let Err(e) = file.write_all(&bytes) {
                    debug!("wl-clipboard: paste reader went away: {e}");
                }
            });
        if let Err(e) = spawned {
            warn!("wl-clipboard: could not start a paste writer: {e}");
        }
    }

    pub(super) struct Session {
        queue: EventQueue<State>,
        state: State,
    }

    impl Session {
        pub(super) fn connect(
            events: mpsc::UnboundedSender<ClipboardProviderEvent>,
            delivered: Delivered,
        ) -> Option<Self> {
            let conn = Connection::connect_to_env()
                .map_err(|e| warn!("wl-clipboard: Wayland connection failed: {e}"))
                .ok()?;
            let (globals, mut queue) = registry_queue_init::<State>(&conn)
                .map_err(|e| warn!("wl-clipboard: registry init failed: {e}"))
                .ok()?;
            let qh = queue.handle();

            let registry = globals.registry();
            let seat: Option<WlSeat> = globals.contents().with_list(|list| {
                list.iter()
                    .find(|g| g.interface == WlSeat::interface().name && g.version >= 2)
                    .map(|g| registry.bind(g.name, 2, &qh, ()))
            });
            let Some(seat) = seat else {
                warn!("wl-clipboard: no seat found");
                return None;
            };

            // Prefer the standardized ext-data-control-v1; KWin exposes only
            // ext-, wlroots compositors may expose only wlr-.
            let (manager, device) = if let Ok(m) =
                globals.bind::<ExtDataControlManagerV1, _, _>(&qh, 1..=1, ())
            {
                let device = m.get_data_device(&seat, &qh, ());
                debug!("wl-clipboard: bound ext-data-control-v1");
                (Manager::Ext(m), Device::Ext(device))
            } else if let Ok(m) = globals.bind::<ZwlrDataControlManagerV1, _, _>(&qh, 1..=2, ()) {
                let device = m.get_data_device(&seat, &qh, ());
                debug!("wl-clipboard: bound wlr-data-control-v1");
                (Manager::Wlr(m), Device::Wlr(device))
            } else {
                warn!("wl-clipboard: compositor lacks ext-data-control-v1 and wlr-data-control-v1");
                return None;
            };

            let mut state = State {
                manager,
                device,
                events,
                delivered,
                next_serial: 1,
                source: None,
                offered: Vec::new(),
                cache: HashMap::new(),
                fetches: HashMap::new(),
                wlr_offers: HashMap::new(),
                ext_offers: HashMap::new(),
                current_mime_types: HashSet::new(),
                selection_changed: false,
            };
            // The first roundtrip delivers the selection current at startup.
            queue
                .roundtrip(&mut state)
                .map_err(|e| warn!("wl-clipboard: initial roundtrip failed: {e}"))
                .ok()?;
            Some(Self { queue, state })
        }

        pub(super) fn run(
            mut self,
            shutdown: &AtomicBool,
            commands: &std::sync::mpsc::Receiver<Command>,
            wake: &OwnedFd,
        ) {
            let qh = self.queue.handle();
            while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                if let Err(e) = self.queue.dispatch_pending(&mut self.state) {
                    warn!("wl-clipboard: dispatch failed: {e}");
                    break;
                }
                drain_wake_pipe(wake);
                while let Ok(command) = commands.try_recv() {
                    self.state.apply(command, &qh);
                }
                self.state.report_selection_change();
                if let Err(e) = self.queue.flush() {
                    warn!("wl-clipboard: flush failed: {e}");
                    break;
                }

                // Events already queued: dispatch them before sleeping.
                let Some(guard) = self.queue.prepare_read() else {
                    continue;
                };
                let (wayland_ready, error) = {
                    let mut fds = [
                        PollFd::new(guard.connection_fd(), PollFlags::POLLIN),
                        PollFd::new(wake.as_fd(), PollFlags::POLLIN),
                    ];
                    match nix::poll::poll(&mut fds, PollTimeout::from(500u16)) {
                        Ok(_) => (fds[0].revents().is_some_and(|r| !r.is_empty()), None),
                        Err(nix::errno::Errno::EINTR) => (false, None),
                        Err(e) => (false, Some(e)),
                    }
                };
                if let Some(e) = error {
                    warn!("wl-clipboard: poll failed: {e}");
                    break;
                }
                if wayland_ready {
                    if let Err(e) = guard.read() {
                        warn!("wl-clipboard: reading Wayland events failed: {e}");
                        break;
                    }
                } else {
                    drop(guard);
                }
            }
            self.state.forget_selection();
            let _ = self.queue.flush();
        }
    }

    fn drain_wake_pipe(wake: &OwnedFd) {
        let mut buf = [0u8; 64];
        while matches!(nix::unistd::read(wake, &mut buf), Ok(n) if n > 0) {}
    }

    impl Dispatch<WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<WlSeat, ()> for State {
        fn event(
            _: &mut Self,
            _: &WlSeat,
            _: <WlSeat as Proxy>::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ExtDataControlManagerV1, ()> for State {
        fn event(
            _: &mut Self,
            _: &ExtDataControlManagerV1,
            _: <ExtDataControlManagerV1 as Proxy>::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZwlrDataControlManagerV1, ()> for State {
        fn event(
            _: &mut Self,
            _: &ZwlrDataControlManagerV1,
            _: <ZwlrDataControlManagerV1 as Proxy>::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ExtDataControlDeviceV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &ExtDataControlDeviceV1,
            event: ext_data_control_device_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                ext_data_control_device_v1::Event::DataOffer { id } => {
                    state.ext_offers.insert(id, Vec::new());
                }
                ext_data_control_device_v1::Event::Selection { id } => {
                    let types = match id {
                        Some(offer) => {
                            let types = state.ext_offers.remove(&offer).unwrap_or_default();
                            // Only the types are needed; contents are read over
                            // wl-paste's own connection.
                            offer.destroy();
                            types.into_iter().collect()
                        }
                        None => HashSet::new(),
                    };
                    for (stale, _) in state.ext_offers.drain() {
                        stale.destroy();
                    }
                    state.on_selection(types);
                }
                ext_data_control_device_v1::Event::Finished => {
                    warn!("wl-clipboard: data-control device finished (compositor restarted?)");
                }
                _ => {}
            }
        }

        event_created_child!(State, ExtDataControlDeviceV1, [
            ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
        ]);
    }

    impl Dispatch<ZwlrDataControlDeviceV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &ZwlrDataControlDeviceV1,
            event: zwlr_data_control_device_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_data_control_device_v1::Event::DataOffer { id } => {
                    state.wlr_offers.insert(id, Vec::new());
                }
                zwlr_data_control_device_v1::Event::Selection { id } => {
                    let types = match id {
                        Some(offer) => {
                            let types = state.wlr_offers.remove(&offer).unwrap_or_default();
                            offer.destroy();
                            types.into_iter().collect()
                        }
                        None => HashSet::new(),
                    };
                    for (stale, _) in state.wlr_offers.drain() {
                        stale.destroy();
                    }
                    state.on_selection(types);
                }
                zwlr_data_control_device_v1::Event::Finished => {
                    warn!("wl-clipboard: data-control device finished (compositor restarted?)");
                }
                _ => {}
            }
        }

        event_created_child!(State, ZwlrDataControlDeviceV1, [
            zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
        ]);
    }

    impl Dispatch<ExtDataControlOfferV1, ()> for State {
        fn event(
            state: &mut Self,
            proxy: &ExtDataControlOfferV1,
            event: ext_data_control_offer_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let ext_data_control_offer_v1::Event::Offer { mime_type } = event
                && let Some(types) = state.ext_offers.get_mut(proxy)
            {
                types.push(mime_type);
            }
        }
    }

    impl Dispatch<ZwlrDataControlOfferV1, ()> for State {
        fn event(
            state: &mut Self,
            proxy: &ZwlrDataControlOfferV1,
            event: zwlr_data_control_offer_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event
                && let Some(types) = state.wlr_offers.get_mut(proxy)
            {
                types.push(mime_type);
            }
        }
    }

    impl Dispatch<ExtDataControlSourceV1, ()> for State {
        fn event(
            state: &mut Self,
            proxy: &ExtDataControlSourceV1,
            event: ext_data_control_source_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                    state.on_send(&mime_type, fd);
                }
                ext_data_control_source_v1::Event::Cancelled => {
                    state.on_cancelled(&proxy.id());
                    proxy.destroy();
                }
                _ => {}
            }
        }
    }

    impl Dispatch<ZwlrDataControlSourceV1, ()> for State {
        fn event(
            state: &mut Self,
            proxy: &ZwlrDataControlSourceV1,
            event: zwlr_data_control_source_v1::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                    state.on_send(&mime_type, fd);
                }
                zwlr_data_control_source_v1::Event::Cancelled => {
                    state.on_cancelled(&proxy.id());
                    proxy.destroy();
                }
                _ => {}
            }
        }
    }
}

/// Fallback change detector for compositors without a data-control global
/// we can bind. Each poll opens a new Wayland connection through
/// `wl_paste::get_mime_types`, so a new offer with the same types as the
/// last one goes unseen.
fn poll_for_changes(
    shutdown: &AtomicBool,
    tx: &mpsc::UnboundedSender<ClipboardProviderEvent>,
    delivered: &Mutex<HashMap<String, Arc<Vec<u8>>>>,
) {
    let mut last_mime_types: HashSet<String> = HashSet::new();
    let mut error_streak: u32 = 0;

    while !shutdown.load(Ordering::Relaxed) {
        std::thread::sleep(POLL_INTERVAL);

        let current = match wl_paste::get_mime_types(
            wl_paste::ClipboardType::Regular,
            wl_paste::Seat::Unspecified,
        ) {
            Ok(types) => {
                error_streak = 0;
                types
            }
            Err(wl_paste::Error::ClipboardEmpty | wl_paste::Error::NoSeats) => {
                error_streak = 0;
                HashSet::new()
            }
            Err(e) => {
                error_streak += 1;
                if error_streak == 20 {
                    warn!("wl-clipboard poll: {error_streak} consecutive errors, latest: {e}");
                }
                continue;
            }
        };

        if current == last_mime_types {
            continue;
        }
        if !current.is_empty() && !selection_is_ours(&current, delivered) {
            info!(
                "wl-clipboard poll: selection changed ({} types: {:?})",
                current.len(),
                current
            );
            let _ = tx.send(ClipboardProviderEvent::SelectionChanged {
                mime_types: current.iter().cloned().collect(),
                origin: OwnerChangeOrigin::ConfirmedForeign,
            });
        }
        last_mime_types = current;
    }
}

#[async_trait]
impl ClipboardProvider for WlClipboardProvider {
    fn name(&self) -> &'static str {
        "wl-clipboard"
    }

    fn supports_file_transfer(&self) -> bool {
        // data-control supports arbitrary MIME types including text/uri-list
        true
    }

    fn wants_every_offered_format(&self) -> bool {
        // Each transfer request is a paste in its own right (Klipper reading
        // the text, an app pasting the HTML), not an alternative of one paste.
        true
    }

    async fn announce_formats(&self, mime_types: Vec<String>) -> Result<()> {
        if mime_types.is_empty() {
            return Ok(());
        }
        if !self.can_own_selection.load(Ordering::Relaxed) {
            return Err(ClipboardError::PortalError(
                "wl-clipboard has no data-control device; cannot take the selection".into(),
            ));
        }
        debug!("wl-clipboard: announcing {} formats", mime_types.len());
        self.commands.send(Command::SetSelection { mime_types })
    }

    async fn on_remote_gone(&self) -> Result<()> {
        // Nothing but the client can supply formats not fetched yet, so the
        // selection it owned goes too. Klipper keeps the text it already read
        // and re-offers it when the clipboard empties.
        self.commands.send(Command::Release)
    }

    async fn read_data(&self, mime_type: &str) -> Result<Vec<u8>> {
        let mime_owned = mime_type.to_string();

        tokio::task::spawn_blocking(move || {
            let result = wl_paste::get_contents(
                wl_paste::ClipboardType::Regular,
                wl_paste::Seat::Unspecified,
                wl_paste::MimeType::Specific(&mime_owned),
            );

            match result {
                Ok((mut pipe, _actual_mime)) => {
                    let mut data = Vec::new();
                    pipe.read_to_end(&mut data).map_err(|e| {
                        ClipboardError::PortalError(format!("wl-clipboard read failed: {e}"))
                    })?;
                    debug!("wl-clipboard: read {} bytes for {}", data.len(), mime_owned);
                    Ok(data)
                }
                Err(wl_paste::Error::ClipboardEmpty | wl_paste::Error::NoMimeType) => {
                    warn!("wl-clipboard: no data available for {}", mime_owned);
                    Ok(Vec::new())
                }
                Err(e) => Err(ClipboardError::PortalError(format!(
                    "wl-clipboard get_contents failed: {e}"
                ))),
            }
        })
        .await
        .map_err(|e| ClipboardError::PortalError(format!("read_data task panicked: {e}")))?
    }

    async fn complete_transfer(
        &self,
        serial: u32,
        _mime_type: &str,
        data: Vec<u8>,
        success: bool,
    ) -> Result<()> {
        self.commands.send(Command::Complete {
            serial,
            data: success.then_some(data),
        })
    }

    #[expect(
        clippy::expect_used,
        reason = "subscribe() is a one-shot initialization call"
    )]
    fn subscribe(&self) -> mpsc::UnboundedReceiver<ClipboardProviderEvent> {
        self.event_rx
            .lock()
            .expect("subscribe called from single thread")
            .take()
            .expect("subscribe() called more than once")
    }

    async fn health_check(&self) -> Result<()> {
        tokio::task::spawn_blocking(|| {
            // Attempt to query MIME types — validates the Wayland connection
            match wl_paste::get_mime_types(
                wl_paste::ClipboardType::Regular,
                wl_paste::Seat::Unspecified,
            ) {
                Ok(_) | Err(wl_paste::Error::ClipboardEmpty | wl_paste::Error::NoSeats) => {
                    debug!("wl-clipboard health check: OK");
                    Ok(())
                }
                Err(e) => Err(ClipboardError::PortalError(format!(
                    "wl-clipboard health check failed: {e}"
                ))),
            }
        })
        .await
        .map_err(|e| ClipboardError::PortalError(format!("health_check task panicked: {e}")))?
    }

    async fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = nix::unistd::write(&self.commands.wake, &[1]);

        if let Ok(mut guard) = self.thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }

        debug!("wl-clipboard provider shut down");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provider_name_compiles() {
        fn assert_provider<T: ClipboardProvider>() {}
        assert_provider::<WlClipboardProvider>();
    }

    fn types(list: &[&str]) -> HashSet<String> {
        list.iter().map(|t| (*t).to_string()).collect()
    }

    #[test]
    fn marked_selection_is_ours_whatever_its_types() {
        let delivered = Mutex::new(HashMap::new());
        assert!(selection_is_ours(
            &types(&["text/html", OWN_SELECTION_MARKER]),
            &delivered
        ));
    }

    #[test]
    fn unmarked_selection_sharing_no_format_with_ours_is_foreign() {
        // Same shape as our last copy would once have been judged ours by
        // type set alone; without the marker and with nothing to compare it
        // is a new local copy.
        let delivered = Mutex::new(HashMap::from([(
            "image/png".to_string(),
            Arc::new(vec![1, 2, 3]),
        )]));
        assert!(!selection_is_ours(&types(&["text/html"]), &delivered));
        assert!(!selection_is_ours(
            &types(&["text/html"]),
            &Mutex::new(HashMap::new())
        ));
    }

    #[test]
    fn text_is_offered_under_every_alias_and_served_from_one_format() {
        let offered = offered_mimes(&[UTF8_TEXT.to_string(), "text/html".to_string()]);
        for alias in TEXT_ALIASES {
            assert!(offered.iter().any(|m| m == alias), "{alias} not offered");
            assert_eq!(canonical_mime(alias), UTF8_TEXT);
        }
        assert!(offered.iter().any(|m| m == OWN_SELECTION_MARKER));
        assert_eq!(canonical_mime("text/html"), "text/html");
    }

    #[test]
    fn an_image_only_copy_offers_no_text_aliases() {
        let offered = offered_mimes(&["image/png".to_string()]);
        assert_eq!(
            offered,
            vec!["image/png".to_string(), OWN_SELECTION_MARKER.to_string()]
        );
    }
}
