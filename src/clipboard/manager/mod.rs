//! Clipboard Orchestrator
//!
//! **Execution Path:** ClipboardProvider trait + optional Klipper D-Bus cooperation
//! **Status:** Active (v1.0.0+)
//! **Platform:** Universal (Flatpak + Native)
//!
//! Main clipboard synchronization coordinator that manages bidirectional
//! clipboard sharing between RDP client and Wayland compositor.
//!
//! # Architecture
//!
//! The orchestrator uses library types from the lamco crate ecosystem:
//! - `lamco-clipboard-core` - Format conversion, transfer engine
//! - `ClipboardProvider` trait - Backend-agnostic clipboard access
//!
//! Server-specific types from this crate:
//! - `SyncManager` - State machine with echo protection
//! - `ClipboardEvent` - Server event routing
//!
//! # See Also
//!
//! - [`ClipboardIntegrationMode`] - Strategy selection
//! - [`KlipperCooperationCoordinator`] - KDE-specific integration

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use lamco_clipboard_core::{
    ClipboardFormat, FormatConverter, LoopDetectionConfig, TransferConfig, TransferEngine,
    formats::{CF_DIB, CF_DIBV5},
};
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, error, info, warn};

use crate::clipboard::{
    error::{ClipboardError, Result},
    provider::OwnerChangeOrigin,
    sync::{PortalSyncDecision, SyncManager},
};

/// Shared clipboard provider reference (used by multiple handlers)
type SharedClipboardProvider =
    Arc<RwLock<Option<Arc<dyn crate::clipboard::provider::ClipboardProvider>>>>;

/// Pending portal request queue (format_id, mime_type, timestamp)
type PendingPortalRequests =
    Arc<RwLock<std::collections::VecDeque<(u32, String, std::time::Instant)>>>;

/// Keeps one Format Data Request outstanding at a time. Responses carry no
/// format id and are matched to requests in order, and FreeRDP answers only
/// the latest of several requests sent back to back, so a second request sent
/// before the first was answered made that answer land on the wrong request
/// (an HTML payload decoded as a bitmap).
#[derive(Debug, Default)]
pub(super) struct PasteGate {
    in_flight_since: Option<std::time::Instant>,
    deferred: std::collections::VecDeque<String>,
}

/// A client that never answers must not hold every later paste.
const PASTE_ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PasteClaim {
    /// A request is outstanding; queue this one.
    Busy,
    Claimed,
    /// The previous request went unanswered past the timeout. Its pending
    /// entry is still first in line and must be dropped, or every later
    /// answer is matched to the request before it.
    ClaimedOverUnanswered,
}

impl PasteGate {
    fn try_start(&mut self) -> PasteClaim {
        let claim = match self.in_flight_since {
            Some(since) if since.elapsed() < PASTE_ANSWER_TIMEOUT => return PasteClaim::Busy,
            Some(_) => PasteClaim::ClaimedOverUnanswered,
            None => PasteClaim::Claimed,
        };
        self.in_flight_since = Some(std::time::Instant::now());
        claim
    }

    fn defer(&mut self, mime_type: String) {
        self.deferred.push_back(mime_type);
    }

    /// The outstanding request was answered. Returns the next queued MIME
    /// type, already marked as in flight.
    fn finish(&mut self) -> Option<String> {
        self.in_flight_since = None;
        let next = self.deferred.pop_front();
        if next.is_some() {
            self.in_flight_since = Some(std::time::Instant::now());
        }
        next
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

type SharedPasteGate = Arc<tokio::sync::Mutex<PasteGate>>;

/// Server event sender for RDP clipboard messages
type ServerEventSender = Arc<RwLock<Option<mpsc::UnboundedSender<ironrdp_server::ServerEvent>>>>;

/// Runtime configuration for the clipboard orchestrator
///
/// This is the internal implementation config, separate from the user-facing
/// `crate::config::types::ClipboardConfig` which defines what users can configure.
/// The server maps user settings to this runtime config at startup.
#[derive(Debug, Clone)]
pub struct ClipboardOrchestratorConfig {
    /// Maximum data size in bytes
    pub max_data_size: usize,

    /// The kinds of content `clipboard.allowed_types` lets through, both ways.
    pub type_filter: crate::clipboard::type_filter::TypeFilter,

    /// Chunk size for transfers
    pub chunk_size: usize,

    /// Transfer timeout in milliseconds
    pub timeout_ms: u64,

    /// Loop detection window in milliseconds
    pub loop_detection_window_ms: u64,

    /// Minimum milliseconds between forwarded clipboard events (rate limiting)
    /// Prevents rapid-fire D-Bus signals from overwhelming Portal. Set to 0 to disable.
    pub rate_limit_ms: u64,

    /// [EXPERIMENTAL] Include x-kde-syncselection hint for Klipper
    ///
    /// See `crate::config::types::ClipboardConfig::kde_syncselection_hint` for details.
    /// Default: false (disabled)
    pub kde_syncselection_hint: bool,

    /// Where files pasted from the client are kept (`clipboard.pasted_files`).
    pub pasted_files: crate::config::PastedFileStorage,

    /// Hours a pasted file is kept (`clipboard.pasted_file_hours`).
    pub pasted_file_hours: u32,
}

impl Default for ClipboardOrchestratorConfig {
    fn default() -> Self {
        Self {
            max_data_size: 16 * 1024 * 1024, // 16MB
            type_filter: crate::clipboard::type_filter::TypeFilter::allow_all(),
            chunk_size: 64 * 1024, // 64KB chunks
            timeout_ms: 5000,
            loop_detection_window_ms: 500,
            rate_limit_ms: 200,            // Max 5 events/second
            kde_syncselection_hint: false, // Disabled by default
            pasted_files: crate::config::PastedFileStorage::Session,
            pasted_file_hours: crate::config::DEFAULT_PASTED_FILE_HOURS,
        }
    }
}

/// `clipboard.rate_limit_ms` for the desktop's clipboard changes, whichever provider reports them.
///
/// A change inside the window isn't dropped, which could leave the client with a clipboard the
/// desktop no longer has: the newest one is held and forwarded when the window ends, so a burst
/// of copies reaches the client as its last copy.
struct SelectionRateLimit {
    window: std::time::Duration,
    last_sent: Option<std::time::Instant>,
    held: Option<(Vec<String>, OwnerChangeOrigin)>,
}

impl SelectionRateLimit {
    fn new(rate_limit_ms: u64) -> Self {
        Self {
            window: std::time::Duration::from_millis(rate_limit_ms),
            last_sent: None,
            held: None,
        }
    }

    /// The change to forward now, or None when it is held for later.
    fn offer(
        &mut self,
        mime_types: Vec<String>,
        origin: OwnerChangeOrigin,
        now: std::time::Instant,
    ) -> Option<(Vec<String>, OwnerChangeOrigin)> {
        let open = self.window.is_zero()
            || self
                .last_sent
                .is_none_or(|sent| now.duration_since(sent) >= self.window);
        if open && self.held.is_none() {
            self.last_sent = Some(now);
            return Some((mime_types, origin));
        }
        self.held = Some((mime_types, origin));
        None
    }

    /// When the held change is due.
    fn deadline(&self) -> Option<std::time::Instant> {
        self.held.as_ref()?;
        Some(
            self.last_sent
                .map_or_else(std::time::Instant::now, |s| s + self.window),
        )
    }

    /// The held change, once its window has passed.
    fn release(&mut self, now: std::time::Instant) -> Option<(Vec<String>, OwnerChangeOrigin)> {
        let held = self.held.take()?;
        self.last_sent = Some(now);
        Some(held)
    }

    async fn due(deadline: Option<std::time::Instant>) {
        if let Some(at) = deadline {
            tokio::time::sleep_until(at.into()).await;
        }
    }
}

/// The local clipboard as last announced to the remote: the RDP formats sent,
/// and the MIME types the local selection offered when they were derived.
#[derive(Debug, Default)]
pub(super) struct LocalOffer {
    formats: Vec<ClipboardFormat>,
    mime_types: Vec<String>,
}

/// Response callback for sending data back to RDP
pub type RdpResponseCallback = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// Clipboard events from RDP or Portal
#[derive(Clone)]
pub enum ClipboardEvent {
    /// RDP clipboard channel is ready - should re-announce Linux clipboard
    RdpReady,

    /// RDP client disconnected — release local ownership and drop session state
    RdpDisconnect,

    /// Offer the cached local clipboard to the client. Raised by the event
    /// loop once the client's initial format list shows an empty clipboard
    /// (or never arrives), never directly by a backend.
    AnnounceLocalOffer,

    /// RDP client announced available formats
    RdpFormatList(Vec<ClipboardFormat>),

    /// RDP client requests data in specific format (with callback to send response)
    RdpDataRequest(u32, Option<RdpResponseCallback>),

    /// RDP client provides requested data
    RdpDataResponse(Vec<u8>),

    /// RDP client returned error for data request (need to cancel Portal transfer)
    RdpDataError,

    /// RDP client requests file contents (Windows wants file from Linux)
    RdpFileContentsRequest {
        stream_id: u32,
        /// File index (lindex). Per [MS-RDPECLIP] 2.2.5.3, lindex is a signed
        /// 32-bit integer; negative values are rejected at decode time, so
        /// downstream code can treat this as a valid non-negative index.
        list_index: i32,
        position: u64,
        size: u32,
        is_size_request: bool,
    },

    /// RDP client provides file contents (Linux receives file from Windows)
    RdpFileContentsResponse {
        stream_id: u32,
        data: Vec<u8>,
        is_error: bool,
    },

    /// The file transfer backend finished (or failed) the download behind a
    /// paste it answered with `PrepareResult::Pending` (the staging backend).
    FileTransfer(crate::clipboard::file_transfer::FileTransferEvent),

    /// RDP client sent the remote file list (FileGroupDescriptorW metadata) in
    /// response to our FileGroupDescriptorW request.
    RdpRemoteFileList {
        files: Vec<lamco_rdp_clipboard::RemoteFileMetadata>,
        clip_data_id: Option<u32>,
    },

    /// Portal announced available MIME types
    PortalFormatsAvailable(Vec<String>, OwnerChangeOrigin),

    /// Portal requests data in specific MIME type
    PortalDataRequest(String),

    /// Portal provides requested data
    PortalDataResponse(Vec<u8>),
}

impl std::fmt::Debug for ClipboardEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RdpReady => write!(f, "RdpReady"),
            Self::RdpDisconnect => write!(f, "RdpDisconnect"),
            Self::AnnounceLocalOffer => write!(f, "AnnounceLocalOffer"),
            Self::RdpFormatList(formats) => write!(f, "RdpFormatList({} formats)", formats.len()),
            Self::RdpDataRequest(id, _) => write!(f, "RdpDataRequest({id})"),
            Self::RdpDataResponse(data) => write!(f, "RdpDataResponse({} bytes)", data.len()),
            Self::RdpDataError => write!(f, "RdpDataError"),
            Self::RdpFileContentsRequest {
                stream_id,
                list_index,
                size,
                is_size_request,
                ..
            } => {
                write!(
                    f,
                    "RdpFileContentsRequest(stream={stream_id}, index={list_index}, size={size}, size_req={is_size_request})"
                )
            }
            Self::RdpFileContentsResponse {
                stream_id,
                data,
                is_error,
            } => {
                write!(
                    f,
                    "RdpFileContentsResponse(stream={}, {} bytes, error={})",
                    stream_id,
                    data.len(),
                    is_error
                )
            }
            Self::FileTransfer(event) => write!(f, "FileTransfer({event:?})"),
            Self::RdpRemoteFileList { files, .. } => {
                write!(f, "RdpRemoteFileList({} files)", files.len())
            }
            Self::PortalFormatsAvailable(mimes, origin) => {
                write!(f, "PortalFormatsAvailable({mimes:?}, {origin:?})")
            }
            Self::PortalDataRequest(mime) => write!(f, "PortalDataRequest({mime})"),
            Self::PortalDataResponse(data) => write!(f, "PortalDataResponse({} bytes)", data.len()),
        }
    }
}

/// Clipboard manager coordinates all clipboard operations
/// Coordinates bidirectional clipboard sync between RDP client and system clipboard
///
/// **Role:** Primary clipboard orchestrator for the server
/// **Integrates:** IronRDP (RDP side), Portal/Klipper (system side), format conversion
/// **Not to be confused with:** `DetectedSystemClipboardManager` (detection metadata)
///
/// # Architecture
///
/// Routes clipboard events between:
/// - RDP client (via `LamcoCliprdrFactory`)
/// - System clipboard (via `ClipboardProvider` trait)
/// - Klipper (via `KlipperCooperationCoordinator` when detected)
///
/// # See Also
///
/// - [`ClipboardIntegrationMode`] - Strategy selection
/// - [`KlipperCooperationCoordinator`] - KDE-specific integration
pub struct ClipboardOrchestrator {
    /// Configuration
    config: ClipboardOrchestratorConfig,

    /// Format converter
    converter: Arc<FormatConverter>,

    /// Transfer engine
    transfer_engine: Arc<TransferEngine>,

    /// Synchronization manager
    sync_manager: Arc<RwLock<SyncManager>>,

    /// Event sender
    event_tx: mpsc::Sender<ClipboardEvent>,

    /// Shutdown signal (mpsc for single event processor task)
    shutdown_tx: Option<mpsc::Sender<()>>,

    /// Shutdown broadcast (for all other async tasks)
    shutdown_broadcast: Arc<tokio::sync::broadcast::Sender<()>>,

    /// Task handles (for cleanup verification)
    task_handles: Arc<tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,

    /// The task forwarding the current provider's events. A provider set again (the desktop
    /// session was opened anew) stops the previous one's, so its events aren't handled twice.
    provider_forwarder: Option<tokio::task::AbortHandle>,

    /// Pending Portal SelectionTransfer requests (FIFO queue)
    /// Each entry: (serial, mime_type, request_time)
    /// Used to correlate SelectionTransfer signals with RDP FormatDataResponse in order
    pending_portal_requests:
        Arc<RwLock<std::collections::VecDeque<(u32, String, std::time::Instant)>>>,

    /// Server event sender for sending clipboard requests to IronRDP
    /// Set by LamcoCliprdrFactory after ServerEvent sender is available
    server_event_sender: Arc<RwLock<Option<mpsc::UnboundedSender<ironrdp_server::ServerEvent>>>>,

    /// Clipboard provider (trait-abstracted backend).
    clipboard_provider: Arc<RwLock<Option<Arc<dyn crate::clipboard::provider::ClipboardProvider>>>>,

    /// Current RDP format list from Windows (for format ID lookup)
    /// Windows registered format IDs (like FileGroupDescriptorW) vary per session,
    /// so we store the actual list to look up the correct ID when requesting data.
    current_rdp_formats: Arc<RwLock<Vec<ClipboardFormat>>>,

    /// Formats we've advertised TO Windows (for Linux → Windows data requests)
    /// When Windows requests data by format ID, we look up the format name here.
    local_advertised_formats: Arc<RwLock<LocalOffer>>,

    /// Klipper (KDE clipboard manager) info for compositor-aware behavior
    klipper_info: Arc<RwLock<crate::clipboard::klipper::KlipperInfo>>,

    /// Guard: timestamp of last reannounce operation (Klipper mitigation)
    /// Used to prevent rapid reannouncement loops
    last_reannounce_time: Arc<RwLock<Option<std::time::SystemTime>>>,

    /// Guard: count reannouncements per RDP format list (prevent loops)
    /// Key: sorted format IDs, Value: reannounce count
    /// Used to limit reannouncements to max 2 per RDP copy operation
    reannounce_count: Arc<RwLock<HashMap<Vec<u32>, u32>>>,

    /// Cache of last successful clipboard data per MIME type (RDP -> Linux direction).
    /// When Mutter sends multiple SelectionTransfer requests for the same paste,
    /// subsequent requests can be served from cache without re-fetching from the RDP client.
    transfer_data_cache: Arc<RwLock<HashMap<String, Vec<u8>>>>,

    /// Health reporter for clipboard subsystem events
    health_reporter: Option<crate::health::HealthReporter>,

    /// Clipboard integration strategy (determined from service registry)
    ///
    /// Determines how we interact with clipboard manager (if any).
    /// Selected at initialization based on compositor, manager, deployment mode.
    strategy: crate::clipboard::ClipboardIntegrationMode,

    /// Klipper cooperation coordinator (Tier 2 strategy)
    ///
    /// When strategy is KlipperCooperationMode, this handles bidirectional
    /// sync with Klipper clipboard manager. None for other strategies.
    cooperation_coordinator: Arc<RwLock<Option<crate::clipboard::KlipperCooperationCoordinator>>>,

    /// Cooperation content cache
    ///
    /// Stores content received from Klipper cooperation mode.
    /// When KlipperContentUpdated fires, we store the text here.
    /// When client requests data, we serve from this cache.
    cooperation_content_cache: Arc<RwLock<Option<Vec<u8>>>>,

    /// File transfer backend (FUSE, Staging, or Portal).
    ///
    /// Abstracts file materialization for clipboard file transfer.
    /// Selected at initialization based on deployment mode and config.
    file_transfer_backend:
        Arc<tokio::sync::RwLock<Box<dyn crate::clipboard::file_transfer::FileTransferBackend>>>,

    /// Latch: the RDP CLIPRDR channel has reached the Ready state for the live
    /// connection (the client sent its first Format List). Server-initiated
    /// pulls (`SendInitiatePaste`, file-contents requests) are illegal before
    /// Ready — IronRDP rejects them with "clipboard channel is not in Ready
    /// state", and that error propagates out of the client run-loop and drops
    /// the connection. Set on `RdpReady` / first Format List, cleared on
    /// connect-start and `RdpDisconnect`. Announces (`SendInitiateCopy`) are
    /// always legal and are never gated on this.
    rdp_ready: Arc<AtomicBool>,

    /// One Format Data Request in flight at a time (see `PasteGate`).
    paste_gate: SharedPasteGate,

    /// True while the Linux selection belongs to us because the remote copied.
    ///
    /// Announcing the remote's formats makes this process the selection owner,
    /// and a compositor will not let an owner read its own selection back:
    /// Mutter answers `SelectionRead` with "Tried to read own selection". So a
    /// Linux→Windows data request while this is set must be served from what
    /// the remote gave us, never by asking the compositor. Ownership persists
    /// until a local application copies something, which arrives as
    /// `PortalFormatsAvailable` and clears this.
    remote_owns_selection: Arc<AtomicBool>,
}

// File transfer state (FileTransferState, IncomingFile, OutgoingFile) has been
// extracted to src/clipboard/file_transfer/staging_backend.rs as part of the
// file transfer backend refactoring. The staging backend owns all download
// tracking state; the FUSE backend manages its own virtual file state.

/// Client clipboard events held while the login screen is up.
///
/// Before login nothing from the desktop's clipboard may reach the client and
/// nothing from the client's may reach the desktop. The channel's Ready and
/// the client's latest format list are kept and replayed once someone signs
/// in, so the clipboard works from then on without the client copying again.
/// Desktop-side offers pass through (they are only cached while the channel
/// is not Ready); every other client event is dropped.
#[derive(Default)]
struct HeldUntilLogin {
    ready: bool,
    formats: Option<Vec<ClipboardFormat>>,
}

impl HeldUntilLogin {
    fn admit(&mut self, event: ClipboardEvent, open: bool) -> Vec<ClipboardEvent> {
        if open {
            return vec![event];
        }
        match event {
            ClipboardEvent::RdpReady => self.ready = true,
            ClipboardEvent::RdpFormatList(formats) => self.formats = Some(formats),
            ClipboardEvent::RdpDisconnect => {
                *self = Self::default();
                return vec![ClipboardEvent::RdpDisconnect];
            }
            // Copies on the desktop are still tracked; with the channel not
            // Ready they are only cached, and announced after login.
            event @ (ClipboardEvent::PortalFormatsAvailable(..)
            | ClipboardEvent::PortalDataResponse(_)) => return vec![event],
            other => debug!("Clipboard event before login dropped: {other:?}"),
        }
        Vec::new()
    }

    fn release(&mut self) -> Vec<ClipboardEvent> {
        let held = std::mem::take(self);
        let mut events = Vec::new();
        if held.ready {
            events.push(ClipboardEvent::RdpReady);
        }
        if let Some(formats) = held.formats {
            events.push(ClipboardEvent::RdpFormatList(formats));
        }
        events
    }
}

/// How long the client has to send its initial format list after the
/// channel is Ready. MS-RDPECLIP 1.3.2.1 has it follow Ready directly, so this
/// only matters for a client that never sends one.
const INITIAL_FORMAT_LIST_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Decides whose clipboard wins when a client connects.
///
/// Both sides may hold something: the client sends its format list as part of
/// channel setup, and the desktop may have copied something earlier. The
/// connecting client wins, as it does against a Windows server: its list is
/// what the user just copied. The desktop's offer goes to the client only if
/// the client's clipboard is empty, or if no list arrives. Announcing both
/// made each side believe the other owned the clipboard, and every paste on
/// either side failed for the whole session.
#[derive(Default)]
struct ConnectOffer {
    awaiting_until: Option<tokio::time::Instant>,
    /// The client has sent a format list on this connection, so its
    /// clipboard is already decided, even if Ready is reported after it.
    client_listed: bool,
}

impl ConnectOffer {
    fn admit(&mut self, event: ClipboardEvent, now: tokio::time::Instant) -> Vec<ClipboardEvent> {
        match event {
            ClipboardEvent::RdpReady => {
                if !self.client_listed {
                    self.awaiting_until = Some(now + INITIAL_FORMAT_LIST_WAIT);
                }
                vec![ClipboardEvent::RdpReady]
            }
            ClipboardEvent::RdpFormatList(formats) if !self.client_listed => {
                self.client_listed = true;
                self.awaiting_until = None;
                if formats.is_empty() {
                    debug!("Client clipboard is empty at connect: offering the desktop's");
                    vec![ClipboardEvent::AnnounceLocalOffer]
                } else {
                    debug!("Client clipboard has content at connect: it wins");
                    vec![ClipboardEvent::RdpFormatList(formats)]
                }
            }
            ClipboardEvent::RdpDisconnect => {
                *self = Self::default();
                vec![ClipboardEvent::RdpDisconnect]
            }
            other => vec![other],
        }
    }

    async fn deadline(&self) {
        match self.awaiting_until {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    }

    fn expire(&mut self) -> Vec<ClipboardEvent> {
        self.awaiting_until = None;
        debug!("No client format list after Ready: offering the desktop's clipboard");
        vec![ClipboardEvent::AnnounceLocalOffer]
    }
}

/// Look up the actual RDP format ID for a MIME type from the stored format list.
///
/// Windows registered format IDs (like FileGroupDescriptorW) vary per session,
/// so we need to look them up from the actual format list sent by Windows.
fn lookup_format_id_for_mime(formats: &[ClipboardFormat], mime_type: &str) -> Option<u32> {
    use super::format_name_to_mime;

    // For text/plain, prefer CF_UNICODETEXT (13) over CF_TEXT (1)
    // CF_UNICODETEXT is UTF-16LE (full Unicode), CF_TEXT is ANSI (limited to Windows-1252)
    if mime_type == "text/plain;charset=utf-8" || mime_type == "text/plain" {
        if formats.iter().any(|f| f.id == 13) {
            debug!(
                "Preferring CF_UNICODETEXT (13) for {} (full Unicode support)",
                mime_type
            );
            return Some(13);
        }
        // Fall back to CF_TEXT if CF_UNICODETEXT not available
        if formats.iter().any(|f| f.id == 1) {
            debug!("Using CF_TEXT (1) for {} (ANSI fallback)", mime_type);
            return Some(1);
        }
    }

    // BMP is the DIB plus a file header; a V5 header is valid BMP too.
    if mime_type == "image/bmp" || mime_type == "image/x-bmp" {
        return [CF_DIB, CF_DIBV5]
            .into_iter()
            .find(|id| formats.iter().any(|f| f.id == *id));
    }

    // For all other MIME types, use normal lookup
    for format in formats {
        // First check if this format's ID maps to the requested MIME type
        if let Some(mapped_mime) = super::lib_rdp_format_to_mime(format.id)
            && mapped_mime == mime_type
        {
            return Some(format.id);
        }

        // For registered formats, check by name
        if let Some(ref name) = format.name
            && let Some(mapped_mime) = format_name_to_mime(name)
        {
            // Direct match
            if mapped_mime == mime_type {
                debug!(
                    "Found format ID {} for MIME {} via format name {:?}",
                    format.id, mime_type, name
                );
                return Some(format.id);
            }
            // For file formats: x-special/gnome-copied-files and text/uri-list are equivalent
            // GNOME Nautilus requests gnome-copied-files, but RDP file formats map to uri-list
            if mapped_mime == "text/uri-list" && mime_type == "x-special/gnome-copied-files" {
                debug!(
                    "Found format ID {} for MIME {} via equivalent file format {:?}",
                    format.id, mime_type, name
                );
                return Some(format.id);
            }
        }
    }

    None
}

impl std::fmt::Debug for ClipboardOrchestrator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardOrchestrator")
            .field("config", &self.config)
            .field(
                "has_clipboard_provider",
                &self
                    .clipboard_provider
                    .try_read()
                    .is_ok_and(|g| g.is_some()),
            )
            .finish_non_exhaustive()
    }
}

mod portal_ingress;
mod rdp_ingress;

impl ClipboardOrchestrator {
    pub async fn new(config: ClipboardOrchestratorConfig) -> Result<Self> {
        let converter = Arc::new(FormatConverter::new());

        let transfer_config = TransferConfig {
            chunk_size: config.chunk_size,
            max_size: config.max_data_size,
            timeout_ms: config.timeout_ms,
            verify_integrity: true,
        };
        let transfer_engine = Arc::new(TransferEngine::with_config(transfer_config));

        let loop_config = LoopDetectionConfig {
            window_ms: config.loop_detection_window_ms,
            max_history: 10,
            enable_content_hashing: true,
            rate_limit_ms: if config.rate_limit_ms > 0 {
                Some(config.rate_limit_ms)
            } else {
                None
            },
        };
        let sync_manager = Arc::new(RwLock::new(SyncManager::with_config(loop_config)));

        let (event_tx, event_rx) = mpsc::channel(100);

        // File transfer backend: select based on deployment mode and config. Pasted files go to the
        // server's own folders (retention::PasteStore), kept for the configured time and storage.
        // Only when no such folder exists does staging fall back to ~/Downloads, keeping everything.
        let paste_store = crate::clipboard::file_transfer::retention::PasteStore::for_install(
            config.pasted_files,
            config.pasted_file_hours,
        );
        if paste_store.is_none() {
            warn!(
                "No folder for pasted files ({} storage); pasted files go to ~/Downloads and are kept",
                config.pasted_files
            );
        }
        let download_dir = std::env::var("HOME").ok().map_or_else(
            || PathBuf::from("/tmp"),
            |h| PathBuf::from(h).join("Downloads"),
        );
        let new_staging = |dir: PathBuf| match &paste_store {
            Some(store) => {
                crate::clipboard::file_transfer::staging_backend::StagingFileTransfer::with_store(
                    store.clone(),
                )
            }
            None => crate::clipboard::file_transfer::staging_backend::StagingFileTransfer::new(dir),
        };

        let file_transfer_backend = {
            use crate::clipboard::file_transfer::{
                FileTransferBackend, fuse_backend::FuseFileTransfer, strategy::FileTransferMode,
            };

            // A Snap can't mount FUSE either: snapd's fuse-support interface states that
            // unprivileged FUSE mounts aren't supported, and the mount fails with EPERM.
            // Both sandboxes go straight to staging instead of warning on every start.
            let in_sandbox = crate::config::is_sandboxed();
            let mode = FileTransferMode::select(in_sandbox, None);

            let backend: Box<dyn FileTransferBackend> = match mode {
                FileTransferMode::Fuse => {
                    let mut fuse = paste_store
                        .clone()
                        .map_or_else(FuseFileTransfer::new, FuseFileTransfer::with_store);
                    match fuse.initialize().await {
                        Ok(()) => {
                            info!("File transfer backend: FUSE on-demand");
                            Box::new(fuse)
                        }
                        Err(e) => {
                            warn!("FUSE init failed ({}), falling back to staging", e);
                            let mut staging = new_staging(download_dir.clone());
                            let _ = staging.initialize().await;
                            Box::new(staging)
                        }
                    }
                }
                FileTransferMode::Staging | FileTransferMode::Portal => {
                    let mut staging = new_staging(download_dir.clone());
                    if let Err(e) = staging.initialize().await {
                        warn!("Staging init failed: {:?}", e);
                    }
                    info!("File transfer backend: Staging download");
                    Box::new(staging)
                }
            };

            Arc::new(tokio::sync::RwLock::new(backend))
        };

        let klipper_info = crate::clipboard::klipper::KlipperMonitor::detect().await;
        // Klipper's clear-after-takeover behavior is KDE-only; tell the sync state
        // machine whether Klipper actually runs so it doesn't treat a normal empty
        // selection (e.g. on COSMIC data-control) as a Klipper clear.
        sync_manager
            .write()
            .await
            .set_klipper_present(klipper_info.detected);
        let klipper_info = Arc::new(RwLock::new(klipper_info));

        let (shutdown_broadcast, _) = tokio::sync::broadcast::channel(16);
        let shutdown_broadcast = Arc::new(shutdown_broadcast);

        let task_handles = Arc::new(tokio::sync::Mutex::new(Vec::new()));

        let mut manager = Self {
            config,
            converter,
            transfer_engine,
            sync_manager,
            event_tx,
            shutdown_tx: None,
            pending_portal_requests: Arc::new(RwLock::new(std::collections::VecDeque::new())),
            server_event_sender: Arc::new(RwLock::new(None)), // Set by WrdCliprdrFactory
            clipboard_provider: Arc::new(RwLock::new(None)),
            current_rdp_formats: Arc::new(RwLock::new(Vec::new())),
            local_advertised_formats: Arc::new(RwLock::new(LocalOffer::default())),
            klipper_info,
            last_reannounce_time: Arc::new(RwLock::new(None)),
            reannounce_count: Arc::new(RwLock::new(HashMap::new())),
            transfer_data_cache: Arc::new(RwLock::new(HashMap::new())),
            strategy: crate::clipboard::ClipboardIntegrationMode::PortalDirect, // Default, will be set by initialize_strategy
            health_reporter: None,
            cooperation_coordinator: Arc::new(RwLock::new(None)),
            cooperation_content_cache: Arc::new(RwLock::new(None)),
            shutdown_broadcast: Arc::clone(&shutdown_broadcast),
            task_handles: Arc::clone(&task_handles),
            provider_forwarder: None,
            file_transfer_backend,
            rdp_ready: Arc::new(AtomicBool::new(false)),
            paste_gate: Arc::new(tokio::sync::Mutex::new(PasteGate::default())),
            remote_owns_selection: Arc::new(AtomicBool::new(false)),
        };

        manager.start_event_processor(event_rx);
        manager.forward_file_transfer_events().await;

        debug!("Clipboard manager initialized");

        Ok(manager)
    }

    pub fn event_sender(&self) -> mpsc::Sender<ClipboardEvent> {
        self.event_tx.clone()
    }

    /// Feed the file transfer backend's events into the event loop. The
    /// staging backend (the Snap and the Flatpak) downloads a pasted file list
    /// in the background and reports when it's done; the paste waiting for
    /// the files is answered from that report. Nothing listened for it from the
    /// backend refactor (b17fef28b) on, so a client's files never reached a
    /// paste in either sandbox.
    async fn forward_file_transfer_events(&self) {
        let mut backend_rx = self.file_transfer_backend.read().await.subscribe();
        let event_tx = self.event_tx.clone();
        let mut shutdown_rx = self.shutdown_broadcast.subscribe();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(event) = backend_rx.recv() => {
                        if event_tx.send(ClipboardEvent::FileTransfer(event)).await.is_err() {
                            break;
                        }
                    }
                    _ = shutdown_rx.recv() => break,
                    else => break,
                }
            }
        });
        self.task_handles.lock().await.push(handle);
    }

    /// Initialize clipboard strategy and cooperation mode
    ///
    /// Should be called after `new()` once environment detection is complete.
    pub async fn initialize_strategy(
        &mut self,
        strategy: crate::clipboard::ClipboardIntegrationMode,
        session_connection: Option<zbus::Connection>,
    ) -> Result<()> {
        info!("═══════════════════════════════════════════════════════════════");
        info!("  Initializing Clipboard Strategy");
        info!("═══════════════════════════════════════════════════════════════");
        info!("  Strategy: {}", strategy.name());

        self.strategy = strategy.clone();

        if strategy.uses_klipper_cooperation() {
            info!("  Klipper cooperation mode ENABLED");

            // Klipper is the desktop's, not the session's: A coordinator from an earlier session
            // of this server still watches it.
            if self.cooperation_coordinator.read().await.is_some() {
                info!("  Cooperation coordinator already running");
            } else if let Some(conn) = session_connection {
                let (coordinator, event_rx) =
                    crate::clipboard::KlipperCooperationCoordinator::new(conn, 1000).await?;

                coordinator.start_monitoring().await?;
                *self.cooperation_coordinator.write().await = Some(coordinator);

                self.start_cooperation_event_handler(event_rx).await;

                info!("  ✅ Cooperation coordinator active and monitoring");
            } else {
                warn!("  ⚠️  No D-Bus connection - cooperation disabled");
                warn!("     Falling back to Tier 3 (re-announce) strategy");
            }
        } else {
            info!("  Standard strategy - no cooperation needed");
        }

        info!("═══════════════════════════════════════════════════════════════");

        Ok(())
    }

    /// Handle cooperation events from Klipper coordinator
    ///
    /// Spawns a task that processes cooperation events and syncs content
    /// between Klipper and RDP client.
    ///
    /// # Phase 2: Shutdown Signal
    ///
    /// Task subscribes to shutdown broadcast and exits cleanly when signaled.
    async fn start_cooperation_event_handler(
        &self,
        mut event_rx: tokio::sync::mpsc::UnboundedReceiver<crate::clipboard::CooperationEvent>,
    ) {
        let _converter = Arc::clone(&self.converter);
        let server_event_sender = Arc::clone(&self.server_event_sender);
        let sync_manager = Arc::clone(&self.sync_manager);
        let cooperation_content_cache = Arc::clone(&self.cooperation_content_cache);
        let transfer_data_cache = Arc::clone(&self.transfer_data_cache);

        let mut shutdown_rx = self.shutdown_broadcast.subscribe();

        let handle = tokio::spawn(async move {
            info!("🎧 Cooperation event handler started");

            loop {
                tokio::select! {
                    Some(event) = event_rx.recv() => {
                match event {
                    crate::clipboard::CooperationEvent::KlipperContentUpdated {
                        content,
                        timestamp_ms,
                    } => {
                        debug!("📨 Cooperation: Klipper content updated ({}ms)", timestamp_ms);
                        // Nothing of the desktop's clipboard goes to a client
                        // that has not signed in.
                        if !crate::login::gate().is_open() {
                            continue;
                        }

                        // Klipper's D-Bus API only provides text
                        let formats = [
                            ClipboardFormat {
                                id: 13, // CF_UNICODETEXT
                                name: None,
                            },
                            ClipboardFormat {
                                id: 1, // CF_TEXT
                                name: None,
                            },
                        ];

                        // Klipper hands over the content itself, so an echo of
                        // what we wrote for the client can be told from a new
                        // copy by comparing it, instead of by how soon it came.
                        let origin = if klipper_content_is_ours(
                            &content,
                            &*transfer_data_cache.read().await,
                        ) {
                            OwnerChangeOrigin::Authoritative
                        } else {
                            OwnerChangeOrigin::ConfirmedForeign
                        };
                        let decision = {
                            let mut mgr = sync_manager.write().await;
                            mgr.handle_portal_formats(vec!["text/plain".to_string()], origin)
                        };

                        // While RDP owns the clipboard — e.g. a Windows→Linux file
                        // transfer just staged its FileGroupDescriptorW — Klipper
                        // re-represents that content as text and fires this update.
                        // Re-announcing it to the client signals that Linux took
                        // ownership, so the client releases its FileContents and the
                        // pending paste fails with CB_RESPONSE_FAIL. Honor the
                        // echo-protection decision and skip the re-announce.
                        if decision == PortalSyncDecision::Block {
                            debug!(
                                "Cooperation: suppressing Klipper text re-announce (sync decision=Block; RDP owns clipboard)"
                            );
                            continue;
                        }

                        match *server_event_sender.read().await { Some(ref sender) => {
                            use ironrdp_cliprdr::backend::ClipboardMessage;

                            let ironrdp_formats: Vec<ironrdp_cliprdr::pdu::ClipboardFormat> =
                                formats
                                    .iter()
                                    .map(|f| {
                                        ironrdp_cliprdr::pdu::ClipboardFormat {
                                            id: ironrdp_cliprdr::pdu::ClipboardFormatId(f.id),
                                            name: None,
                                        }
                                    })
                                    .collect();

                            if sender
                                .send(ironrdp_server::ServerEvent::Clipboard(
                                    ClipboardMessage::SendInitiateCopy(ironrdp_formats),
                                ))
                                .is_ok()
                            {
                                info!("✅ Cooperation: Sent FormatList to client (text from Klipper)");

                                // Convert to UTF-16 for CF_UNICODETEXT format
                                let utf16_data: Vec<u16> = content
                                    .encode_utf16()
                                    .chain(std::iter::once(0)) // Null terminator
                                    .collect();
                                let bytes: Vec<u8> = utf16_data
                                    .iter()
                                    .flat_map(|&c| c.to_le_bytes())
                                    .collect();

                                *cooperation_content_cache.write().await = Some(bytes.clone());
                                debug!(
                                    "Stored {} bytes in cooperation cache (UTF-16 text)",
                                    bytes.len()
                                );
                            } else {
                                warn!("Cooperation: Failed to send FormatList (channel closed)");
                            }
                        } _ => {
                            debug!("Cooperation: No server event sender (not ready yet)");
                        }}
                    }

                    crate::clipboard::CooperationEvent::CooperationFailed { reason, retry } => {
                        if retry {
                            warn!("⚠️  Cooperation failed (retrying): {}", reason);
                        } else {
                            error!("❌ Cooperation failed (permanent): {}", reason);
                            error!("   Falling back to Tier 3 (re-announce) strategy");
                        }
                    }
                }
                    }

                    // Shutdown signal received
                    _ = shutdown_rx.recv() => {
                        info!("🛑 Cooperation event handler received shutdown signal");
                        break;
                    }
                }
            }

            info!("Cooperation event handler stopped");
        });

        self.task_handles.lock().await.push(handle);
    }

    /// Set server event sender (called by LamcoCliprdrFactory after initialization)
    pub async fn set_server_event_sender(
        &self,
        sender: mpsc::UnboundedSender<ironrdp_server::ServerEvent>,
    ) {
        *self.server_event_sender.write().await = Some(sender);
        debug!(" ServerEvent sender registered with clipboard manager");
    }

    /// Wire a health reporter so clipboard operations emit health events.
    pub fn set_health_reporter(&mut self, reporter: crate::health::HealthReporter) {
        self.health_reporter = Some(reporter);
    }

    /// Set the clipboard provider (trait-abstracted backend).
    ///
    /// The provider manages its own listener tasks internally; this method
    /// subscribes to the provider's event stream and forwards events to
    /// the orchestrator's main event channel.
    pub async fn set_clipboard_provider(
        &mut self,
        provider: Arc<dyn crate::clipboard::provider::ClipboardProvider>,
    ) {
        info!("Setting clipboard provider: {}", provider.name());

        if let Some(previous) = self.provider_forwarder.take() {
            previous.abort();
            info!("Replaced the previous clipboard provider");
        }
        *self.clipboard_provider.write().await = Some(Arc::clone(&provider));

        // Subscribe to provider events and forward to our event channel
        let mut provider_rx = provider.subscribe();
        let event_tx = self.event_tx.clone();
        let pending_requests = Arc::clone(&self.pending_portal_requests);
        let mut shutdown_rx = self.shutdown_broadcast.subscribe();
        let health_reporter = self.health_reporter.clone();
        let mut limiter = SelectionRateLimit::new(self.config.rate_limit_ms);

        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    // A change held back by clipboard.rate_limit_ms, now due.
                    () = SelectionRateLimit::due(limiter.deadline()), if limiter.deadline().is_some() => {
                        if let Some((mime_types, origin)) = limiter.release(std::time::Instant::now())
                            && let Err(e) = event_tx
                                .send(ClipboardEvent::PortalFormatsAvailable(mime_types, origin))
                                .await
                        {
                            error!("Failed to forward SelectionChanged to orchestrator: {e}");
                            break;
                        }
                    }
                    Some(event) = provider_rx.recv() => {
                        match event {
                            crate::clipboard::provider::ClipboardProviderEvent::SelectionChanged {
                                mime_types,
                                origin,
                            } => {
                                let Some((mime_types, origin)) =
                                    limiter.offer(mime_types, origin, std::time::Instant::now())
                                else {
                                    continue;
                                };
                                if let Err(e) = event_tx
                                    .send(ClipboardEvent::PortalFormatsAvailable(mime_types, origin))
                                    .await
                                {
                                    error!("Failed to forward SelectionChanged to orchestrator: {e}");
                                    break;
                                }
                            }
                            crate::clipboard::provider::ClipboardProviderEvent::SelectionTransfer {
                                serial,
                                mime_type,
                            } => {
                                // Track in pending requests queue for FIFO correlation
                                pending_requests.write().await.push_back((
                                    serial,
                                    mime_type.clone(),
                                    std::time::Instant::now(),
                                ));

                                if let Err(e) = event_tx
                                    .send(ClipboardEvent::PortalDataRequest(mime_type))
                                    .await
                                {
                                    error!("Failed to forward SelectionTransfer to orchestrator: {e}");
                                    break;
                                }
                            }
                            crate::clipboard::provider::ClipboardProviderEvent::ListenerHealth {
                                healthy,
                                reason,
                            } => {
                                // Surface signal-listener liveness to the health
                                // monitor so a listener stranded on a dead session
                                // shows up instead of falsely reading healthy.
                                if let Some(ref reporter) = health_reporter {
                                    if healthy {
                                        reporter.report(crate::health::HealthEvent::ClipboardRecovered);
                                    } else {
                                        reporter.report(crate::health::HealthEvent::ClipboardFailed {
                                            reason,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    _ = shutdown_rx.recv() => {
                        info!("Provider event forwarder received shutdown");
                        break;
                    }
                }
            }
        });

        self.provider_forwarder = Some(handle.abort_handle());
        self.task_handles.lock().await.push(handle);

        debug!("Clipboard provider event forwarder started");
    }

    /// Run a health check on the active clipboard provider.
    ///
    /// Returns Ok if provider is healthy or no provider is set.
    /// Returns Err if the provider's health check fails.
    pub async fn health_check_provider(&self) -> crate::clipboard::error::Result<()> {
        let provider_opt = self.clipboard_provider.read().await;
        if let Some(ref provider) = *provider_opt {
            provider.health_check().await
        } else {
            Ok(())
        }
    }

    /// Start event processing loop
    fn start_event_processor(&mut self, mut event_rx: mpsc::Receiver<ClipboardEvent>) {
        let converter = self.converter.clone();
        let sync_manager = self.sync_manager.clone();
        let transfer_engine = self.transfer_engine.clone();
        let config = self.config.clone();
        let clipboard_provider = Arc::clone(&self.clipboard_provider);
        let pending_portal_requests = Arc::clone(&self.pending_portal_requests);
        let server_event_sender = Arc::clone(&self.server_event_sender);
        let current_rdp_formats = Arc::clone(&self.current_rdp_formats);
        let local_advertised_formats = Arc::clone(&self.local_advertised_formats);
        let last_reannounce_time = Arc::clone(&self.last_reannounce_time);
        let reannounce_count = Arc::clone(&self.reannounce_count);
        let klipper_info = Arc::clone(&self.klipper_info);
        let cooperation_coordinator = Arc::clone(&self.cooperation_coordinator);
        let cooperation_content_cache = Arc::clone(&self.cooperation_content_cache);
        let file_transfer_backend = Arc::clone(&self.file_transfer_backend);
        let transfer_data_cache = Arc::clone(&self.transfer_data_cache);
        let rdp_ready = Arc::clone(&self.rdp_ready);
        let paste_gate = Arc::clone(&self.paste_gate);
        let remote_owns_selection = Arc::clone(&self.remote_owns_selection);
        let health_reporter = self.health_reporter.clone();

        let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
        self.shutdown_tx = Some(shutdown_tx);

        tokio::spawn(async move {
            let mut consecutive_errors: u32 = 0;
            let mut login = crate::login::gate().subscribe();
            let mut held = HeldUntilLogin::default();
            let mut connect = ConnectOffer::default();

            loop {
                let events = tokio::select! {
                    Some(event) = event_rx.recv() => held.admit(event, *login.borrow()),
                    Ok(()) = login.changed() => {
                        if *login.borrow_and_update() { held.release() } else { Vec::new() }
                    }
                    () = connect.deadline() => connect.expire(),
                    _ = shutdown_rx.recv() => {
                        debug!("Clipboard manager shutting down");
                        break;
                    }
                };
                let events: Vec<_> = events
                    .into_iter()
                    .flat_map(|event| connect.admit(event, tokio::time::Instant::now()))
                    .collect();
                for event in events {
                    if let Err(e) = Self::handle_event(
                        event,
                        &converter,
                        &sync_manager,
                        &transfer_engine,
                        &config,
                        &clipboard_provider,
                        &pending_portal_requests,
                        &server_event_sender,
                        &current_rdp_formats,
                        &local_advertised_formats,
                        &last_reannounce_time,
                        &reannounce_count,
                        &klipper_info,
                        &cooperation_coordinator,
                        &cooperation_content_cache,
                        &file_transfer_backend,
                        &transfer_data_cache,
                        &rdp_ready,
                        &remote_owns_selection,
                        &paste_gate,
                    )
                    .await
                    {
                        let err_msg = format!("{e}");
                        error!("Error handling clipboard event: {err_msg}");
                        consecutive_errors += 1;

                        // Session-invalid errors are fatal — report immediately
                        let is_session_invalid = err_msg.contains("session invalid")
                            || err_msg.contains("Session invalid");
                        if (is_session_invalid || consecutive_errors >= 3)
                            && let Some(ref reporter) = health_reporter
                        {
                            reporter.report(crate::health::HealthEvent::ClipboardFailed {
                                reason: format!("{consecutive_errors} consecutive errors: {e}"),
                            });
                        }
                    } else if consecutive_errors > 0 {
                        // Recovered after errors
                        if consecutive_errors >= 3
                            && let Some(ref reporter) = health_reporter
                        {
                            reporter.report(crate::health::HealthEvent::ClipboardRecovered);
                        }
                        consecutive_errors = 0;
                    }
                }
            }
        });
    }

    /// Cancel the oldest pending request, the one the client never answered.
    /// The request being started is already queued behind it, so a queue of
    /// one holds only that and is left alone.
    async fn drop_unanswered_request(
        pending_portal_requests: &PendingPortalRequests,
        clipboard_provider: &SharedClipboardProvider,
    ) {
        let lost = {
            let mut pending = pending_portal_requests.write().await;
            if pending.len() > 1 {
                pending.pop_front()
            } else {
                None
            }
        };
        let Some((serial, mime_type, _)) = lost else {
            return;
        };
        warn!("The client never answered the request for {mime_type}; dropping it");
        if let Some(provider) = clipboard_provider.read().await.as_ref() {
            let _ = provider
                .complete_transfer(serial, &mime_type, Vec::new(), false)
                .await;
        }
    }

    /// Release the paste gate after an answer and send the next queued
    /// request, if any.
    ///
    /// A queued request whose pending entry was cancelled meanwhile (the
    /// answer to a sibling MIME type satisfied the paste) is dropped: its
    /// answer would match nothing, or worse, the next paste's entry.
    async fn send_next_deferred_paste(
        paste_gate: &SharedPasteGate,
        pending_portal_requests: &PendingPortalRequests,
        converter: &FormatConverter,
        sync_manager: &Arc<RwLock<SyncManager>>,
        server_event_sender: &ServerEventSender,
        current_rdp_formats: &Arc<RwLock<Vec<ClipboardFormat>>>,
    ) {
        let mime_type = loop {
            let Some(mime_type) = paste_gate.lock().await.finish() else {
                return;
            };
            let still_pending = pending_portal_requests
                .read()
                .await
                .iter()
                .any(|(_, m, _)| *m == mime_type);
            if still_pending {
                break mime_type;
            }
            debug!("Dropping the deferred request for {mime_type}: it was cancelled");
        };
        if let Err(e) = Self::handle_portal_data_request(
            mime_type.clone(),
            converter,
            sync_manager,
            server_event_sender,
            current_rdp_formats,
        )
        .await
        {
            warn!("Failed to send the deferred request for {mime_type}: {e}");
        }
    }

    /// Handle a clipboard event
    #[expect(
        clippy::too_many_arguments,
        reason = "orchestrator dispatches with shared state refs"
    )]
    async fn handle_event(
        event: ClipboardEvent,
        converter: &FormatConverter,
        sync_manager: &Arc<RwLock<SyncManager>>,
        transfer_engine: &TransferEngine,
        orchestrator_config: &ClipboardOrchestratorConfig,
        clipboard_provider: &SharedClipboardProvider,
        pending_portal_requests: &PendingPortalRequests,
        server_event_sender: &ServerEventSender,
        current_rdp_formats: &Arc<RwLock<Vec<ClipboardFormat>>>,
        local_advertised_formats: &Arc<RwLock<LocalOffer>>,
        last_reannounce_time: &Arc<RwLock<Option<std::time::SystemTime>>>,
        reannounce_count: &Arc<RwLock<HashMap<Vec<u32>, u32>>>,
        klipper_info: &Arc<RwLock<crate::clipboard::klipper::KlipperInfo>>,
        cooperation_coordinator: &Arc<
            RwLock<Option<crate::clipboard::KlipperCooperationCoordinator>>,
        >,
        cooperation_content_cache: &Arc<RwLock<Option<Vec<u8>>>>,
        file_transfer_backend: &Arc<
            tokio::sync::RwLock<Box<dyn crate::clipboard::file_transfer::FileTransferBackend>>,
        >,
        transfer_data_cache: &Arc<RwLock<HashMap<String, Vec<u8>>>>,
        rdp_ready: &Arc<AtomicBool>,
        remote_owns_selection: &Arc<AtomicBool>,
        paste_gate: &SharedPasteGate,
    ) -> Result<()> {
        match event {
            ClipboardEvent::RdpReady => {
                // The CLIPRDR channel is now Ready for the live connection.
                // Server-initiated pulls become legal from here.
                rdp_ready.store(true, Ordering::SeqCst);

                // Let the active backend re-arm for the freshly-connected remote.
                if let Some(provider) = clipboard_provider.read().await.as_ref()
                    && let Err(e) = provider.on_remote_ready().await
                {
                    warn!("Provider on_remote_ready failed: {e}");
                }
                Ok(())
            }

            ClipboardEvent::AnnounceLocalOffer => {
                // The desktop's clipboard as it was before this client connected.
                let advertised = local_advertised_formats.read().await;
                if !advertised.formats.is_empty() {
                    info!(
                        "Re-announcing {} cached Linux clipboard formats to RDP",
                        advertised.formats.len()
                    );
                    let formats_to_send = advertised.formats.clone();
                    drop(advertised);

                    let sender_opt = server_event_sender.read().await.clone();
                    if let Some(sender) = sender_opt {
                        use ironrdp_cliprdr::backend::ClipboardMessage;

                        let rdp_formats: Vec<ironrdp_cliprdr::pdu::ClipboardFormat> =
                            formats_to_send
                                .iter()
                                .map(|f| {
                                    let name = f.name.as_ref().map(|n| {
                                        ironrdp_cliprdr::pdu::ClipboardFormatName::new(n.clone())
                                    });
                                    ironrdp_cliprdr::pdu::ClipboardFormat {
                                        id: ironrdp_cliprdr::pdu::ClipboardFormatId(f.id),
                                        name,
                                    }
                                })
                                .collect();

                        // File-aware re-announce: if the cached offer includes a file
                        // descriptor, re-register the files and send
                        // SendInitiateFileCopy (now legal — channel is Ready) so a file
                        // copy made before Ready still pastes as files instead of
                        // degrading to a plain copy ("no file list available"). Else a
                        // plain SendInitiateCopy.
                        let has_files = rdp_formats.iter().any(|f| {
                            f.name
                                .as_ref()
                                .is_some_and(|n| n.value() == "FileGroupDescriptorW")
                        });
                        let message = if has_files {
                            match Self::prepare_outgoing_file_copy(
                                clipboard_provider,
                                file_transfer_backend,
                                true,
                            )
                            .await
                            {
                                Some(files) => ClipboardMessage::SendInitiateFileCopy(files),
                                None => {
                                    // The cached offer can name files that are gone by now
                                    // (a file list the desktop clipboard kept from an
                                    // earlier transfer). Announcing the file format without
                                    // a list would make every paste fail on the client.
                                    let formats = Self::without_file_formats(rdp_formats);
                                    if formats.is_empty() {
                                        debug!(
                                            "Cached Linux clipboard offer was only files that \
                                             are gone: nothing to announce"
                                        );
                                        return Ok(());
                                    }
                                    ClipboardMessage::SendInitiateCopy(formats)
                                }
                            }
                        } else {
                            ClipboardMessage::SendInitiateCopy(rdp_formats)
                        };

                        info!("Re-announcing cached Linux clipboard formats to RDP client");
                        if let Err(e) = sender.send(ironrdp_server::ServerEvent::Clipboard(message))
                        {
                            error!("Failed to re-send FormatList: {:?}", e);
                        }
                    }
                } else {
                    debug!("No cached Linux clipboard formats to announce");
                }
                Ok(())
            }

            ClipboardEvent::RdpDisconnect => {
                paste_gate.lock().await.reset();
                // Idempotent teardown. A single disconnect drives
                // perform_disconnect_cleanup from two paths (on_disconnect + the
                // connection-handler closure), and the connect-start reset
                // re-emits defensively — swap(false) collapses all of them to a
                // single teardown, since only the true→false transition has work
                // to do. (A disconnect before the channel ever reached Ready has
                // nothing to release: no FormatList, no ownership, empty caches.)
                if !rdp_ready.swap(false, Ordering::SeqCst) {
                    return Ok(());
                }
                info!(
                    "RDP clipboard disconnect — releasing local ownership and clearing session state"
                );

                // Release ownership on the active backend so local apps stop
                // trying to paste from a remote that is gone. Local change
                // listeners stay alive for the next client.
                if let Some(provider) = clipboard_provider.read().await.as_ref()
                    && let Err(e) = provider.on_remote_gone().await
                {
                    warn!("Provider on_remote_gone failed: {e}");
                }

                // Drop per-connection state. `local_advertised_formats` is left
                // intact — it mirrors the live local clipboard, which the next
                // client's RdpReady re-announces.
                current_rdp_formats.write().await.clear();
                pending_portal_requests.write().await.clear();
                transfer_data_cache.write().await.clear();
                file_transfer_backend.read().await.release_incoming_files();
                reannounce_count.write().await.clear();
                *cooperation_content_cache.write().await = None;
                Ok(())
            }

            ClipboardEvent::RdpFormatList(formats) => {
                // A Format List means the channel is Ready by definition; latch
                // it so this path never races ahead of the bridge's Ready event.
                rdp_ready.store(true, Ordering::SeqCst);
                let offered = formats.len();
                let formats = orchestrator_config.type_filter.retain_formats(formats);
                if formats.len() < offered {
                    debug!(
                        "clipboard.allowed_types kept {} of the client's {offered} formats",
                        formats.len()
                    );
                }
                // Clear transfer data cache: new copy operation from RDP client
                transfer_data_cache.write().await.clear();
                file_transfer_backend
                    .read()
                    .await
                    .remote_clipboard_changed();
                Self::handle_rdp_format_list(
                    formats,
                    converter,
                    sync_manager,
                    clipboard_provider,
                    current_rdp_formats,
                    orchestrator_config,
                    klipper_info,
                    cooperation_coordinator,
                    local_advertised_formats,
                    remote_owns_selection,
                )
                .await
            }

            ClipboardEvent::RdpDataRequest(format_id, _response_callback) => {
                // A client asks only for what was announced, but nothing stops it asking for
                // more; a kind the settings keep out isn't read from the desktop at all.
                if orchestrator_config.type_filter.restricts() {
                    let name = local_advertised_formats
                        .read()
                        .await
                        .formats
                        .iter()
                        .find(|f| f.id == format_id)
                        .and_then(|f| f.name.clone());
                    if !orchestrator_config
                        .type_filter
                        .allows_rdp(format_id, name.as_deref())
                    {
                        info!(
                            "Refusing the client's request for clipboard format {format_id}: \
                             clipboard.allowed_types doesn't allow it"
                        );
                        Self::send_format_data_error(server_event_sender).await;
                        return Ok(());
                    }
                }
                Self::handle_rdp_data_request(
                    format_id,
                    converter,
                    sync_manager,
                    clipboard_provider,
                    server_event_sender,
                    local_advertised_formats,
                    file_transfer_backend,
                    cooperation_content_cache,
                    transfer_data_cache,
                    remote_owns_selection,
                )
                .await
            }

            ClipboardEvent::RdpDataResponse(data) => {
                let result = Self::handle_rdp_data_response(
                    data,
                    converter,
                    sync_manager,
                    transfer_engine,
                    clipboard_provider,
                    pending_portal_requests,
                    file_transfer_backend,
                    server_event_sender,
                    transfer_data_cache,
                )
                .await;
                Self::send_next_deferred_paste(
                    paste_gate,
                    pending_portal_requests,
                    converter,
                    sync_manager,
                    server_event_sender,
                    current_rdp_formats,
                )
                .await;
                result
            }

            ClipboardEvent::RdpDataError => {
                let result =
                    Self::handle_rdp_data_error(clipboard_provider, pending_portal_requests).await;
                Self::send_next_deferred_paste(
                    paste_gate,
                    pending_portal_requests,
                    converter,
                    sync_manager,
                    server_event_sender,
                    current_rdp_formats,
                )
                .await;
                result
            }

            ClipboardEvent::RdpFileContentsRequest {
                stream_id,
                list_index,
                position,
                size,
                is_size_request,
            } => {
                // Route through file transfer backend
                let sender = match server_event_sender.read().await.as_ref() {
                    Some(s) => s.clone(),
                    None => {
                        return Err(ClipboardError::NotInitialized);
                    }
                };
                let backend = file_transfer_backend.read().await;
                backend
                    .handle_outgoing_request(
                        stream_id,
                        // list_index is i32 (signed lindex per MS-RDPECLIP 2.2.5.3);
                        // negative values are rejected by IronRDP at decode time, so
                        // the as-cast to u32 is safe at this boundary. Backend signatures
                        // kept on u32 because the value is used as a Vec index.
                        list_index as u32,
                        position,
                        size,
                        is_size_request,
                        &sender,
                    )
                    .await
            }

            ClipboardEvent::RdpFileContentsResponse {
                stream_id,
                data,
                is_error,
            } => {
                let backend = file_transfer_backend.read().await;
                backend.deliver_file_data(stream_id, data, is_error).await
            }

            ClipboardEvent::FileTransfer(event) => {
                use crate::clipboard::file_transfer::FileTransferEvent;
                let provider = clipboard_provider.read().await.clone();
                match event {
                    FileTransferEvent::FilesReady {
                        paths,
                        portal_serial,
                        requested_mime,
                    } => {
                        let mime = requested_mime.as_deref().unwrap_or("text/uri-list");
                        info!(
                            "{} staged file(s) ready; answering the paste (serial {portal_serial}, {mime})",
                            paths.len()
                        );
                        // In the Flatpak the desktop reads the files through the Documents portal.
                        // If the portal refuses, the staged paths still work for host apps: the
                        // Flatpak's paste folders are the same path outside the sandbox.
                        let paths = if crate::config::is_flatpak() {
                            use crate::clipboard::file_transfer::documents_portal;
                            let persistent = orchestrator_config.pasted_files
                                == crate::config::PastedFileStorage::Disk;
                            match documents_portal::export_for_host(&paths, persistent).await {
                                Ok(exported) => {
                                    info!(
                                        "Exported {} file(s) through the Documents portal",
                                        exported.len()
                                    );
                                    exported
                                }
                                Err(e) => {
                                    warn!(
                                        "The Documents portal didn't export the staged files ({e:#}); \
                                         handing over their paths in the Flatpak's paste folder"
                                    );
                                    paths
                                }
                            }
                        } else {
                            paths
                        };
                        rdp_ingress::answer_file_paste(
                            &paths,
                            portal_serial,
                            mime,
                            provider.as_ref(),
                            pending_portal_requests,
                            transfer_data_cache,
                        )
                        .await
                    }
                    FileTransferEvent::TransferFailed {
                        reason,
                        portal_serial,
                        requested_mime,
                    } => {
                        warn!("Staged file transfer failed: {reason}");
                        if let Some(provider) = provider {
                            let mime = requested_mime.as_deref().unwrap_or("text/uri-list");
                            let _ = provider
                                .complete_transfer(portal_serial, mime, vec![], false)
                                .await;
                        }
                        Ok(())
                    }
                }
            }

            ClipboardEvent::RdpRemoteFileList {
                files,
                clip_data_id,
            } => {
                let answered = Self::handle_rdp_remote_file_list(
                    files,
                    clip_data_id,
                    clipboard_provider,
                    pending_portal_requests,
                    file_transfer_backend,
                    server_event_sender,
                    transfer_data_cache,
                )
                .await;
                // Only a list that answered one of our gated requests frees the
                // gate; a list nobody asked for leaves the outstanding one alone.
                if matches!(answered, Ok(true)) {
                    Self::send_next_deferred_paste(
                        paste_gate,
                        pending_portal_requests,
                        converter,
                        sync_manager,
                        server_event_sender,
                        current_rdp_formats,
                    )
                    .await;
                }
                answered.map(|_| ())
            }

            ClipboardEvent::PortalFormatsAvailable(mime_types, origin) => {
                let offered = mime_types.len();
                let mime_types = orchestrator_config.type_filter.retain_mimes(mime_types);
                if mime_types.len() < offered {
                    debug!(
                        "clipboard.allowed_types kept {} of the desktop's {offered} MIME types",
                        mime_types.len()
                    );
                }
                Self::handle_portal_formats(
                    mime_types,
                    origin,
                    converter,
                    sync_manager,
                    server_event_sender,
                    local_advertised_formats,
                    current_rdp_formats,
                    clipboard_provider,
                    last_reannounce_time,
                    reannounce_count,
                    file_transfer_backend,
                    rdp_ready,
                    remote_owns_selection,
                    transfer_data_cache,
                )
                .await
            }

            ClipboardEvent::PortalDataRequest(mime_type) => {
                // Check cache first: if we already have data for this MIME type
                // from a recent successful transfer, serve it directly.
                // This handles Mutter's double-request pattern where it sends
                // multiple SelectionTransfer signals for one paste operation.
                let cached = transfer_data_cache.read().await.get(&mime_type).cloned();
                if let Some(cached_data) = cached {
                    debug!(
                        "Serving {} bytes from transfer cache for MIME: {}",
                        cached_data.len(),
                        mime_type
                    );
                    if let Some(ref provider) = *clipboard_provider.read().await {
                        let serial = {
                            let mut pending = pending_portal_requests.write().await;
                            pending.pop_front().map(|(s, _, _)| s)
                        };
                        if let Some(serial) = serial {
                            let _ = provider
                                .complete_transfer(serial, &mime_type, cached_data, true)
                                .await;
                        }
                    }
                    Ok(())
                } else if !rdp_ready.load(Ordering::SeqCst) {
                    // RDP clipboard isn't Ready: dispatching SendInitiatePaste now
                    // would crash the connection. The forwarder already pushed this
                    // request's serial onto the FIFO (the oldest unfulfilled entry),
                    // so pop it and cancel the compositor transfer with empty data —
                    // keeping the 1-push/1-pop correlation balanced and giving the
                    // local paste a definitive empty result instead of a hang that
                    // also desyncs the next paste.
                    let entry = pending_portal_requests.write().await.pop_front();
                    if let (Some((serial, m, _)), Some(provider)) =
                        (entry, clipboard_provider.read().await.as_ref())
                    {
                        let _ = provider
                            .complete_transfer(serial, &m, Vec::new(), false)
                            .await;
                    }
                    warn!(
                        "Portal data request for {mime_type} but RDP clipboard not Ready — \
                         suppressing pull (local paste gets no data)"
                    );
                    Ok(())
                } else {
                    let claim = {
                        let mut gate = paste_gate.lock().await;
                        let claim = gate.try_start();
                        if claim == PasteClaim::Busy {
                            gate.defer(mime_type.clone());
                        }
                        claim
                    };
                    match claim {
                        PasteClaim::Busy => {
                            debug!(
                                "Deferring the request for {mime_type} until the client answers the outstanding one"
                            );
                            return Ok(());
                        }
                        PasteClaim::ClaimedOverUnanswered => {
                            Self::drop_unanswered_request(
                                pending_portal_requests,
                                clipboard_provider,
                            )
                            .await;
                        }
                        PasteClaim::Claimed => {}
                    }
                    Self::handle_portal_data_request(
                        mime_type,
                        converter,
                        sync_manager,
                        server_event_sender,
                        current_rdp_formats,
                    )
                    .await
                }
            }

            ClipboardEvent::PortalDataResponse(_) => {
                // PortalDataResponse is unused — data flows through
                // handle_rdp_data_request → Portal read_data → SendFormatData
                Ok(())
            }
        }
    }

    /// Send error response for FormatDataRequest
    async fn send_format_data_error(server_event_sender: &ServerEventSender) {
        let sender_opt = server_event_sender.read().await.clone();
        if let Some(sender) = sender_opt {
            use ironrdp_cliprdr::{backend::ClipboardMessage, pdu::FormatDataResponse};
            use ironrdp_pdu::IntoOwned;

            let response = FormatDataResponse::new_error();
            let owned_response = response.into_owned();

            match sender.send(ironrdp_server::ServerEvent::Clipboard(
                ClipboardMessage::SendFormatData(owned_response),
            )) {
                Err(e) => {
                    error!("Failed to send error FormatDataResponse: {:?}", e);
                }
                _ => {
                    debug!("Sent error FormatDataResponse to RDP client");
                }
            }
        }
    }

    // PortalDataResponse handler removed — nothing sends this event variant.
    // Data flows directly: handle_rdp_data_request → Portal read_data → SendFormatData.

    /// Shutdown the clipboard manager
    ///
    /// Sends a shutdown signal to the event loop if it's running.
    /// If the event loop hasn't been started, this is a no-op.
    /// Clear Portal clipboard selection
    ///
    /// Calls Portal SetSelection with empty MIME types to clear clipboard.
    /// This cancels pending clipboard operations and prevents callbacks
    /// from firing after disconnect.
    ///
    /// # Use Cases
    ///
    /// - On RDP disconnect: Prevents stale clipboard operations
    /// - Before shutdown: Cleans up Portal state
    /// - On reconnect: Resets clipboard for new session
    ///
    /// # Errors
    ///
    /// Returns error if Portal not available or SetSelection fails.
    /// Non-fatal - continue shutdown even if this fails.
    pub async fn shutdown(&mut self) -> Result<()> {
        info!("Clipboard orchestrator shutdown starting");

        // Shut down the clipboard provider
        if let Some(provider) = self.clipboard_provider.read().await.as_ref() {
            provider.shutdown().await;
            info!("Clipboard provider shut down");
        }

        // The file-transfer backend deletes what it staged in a directory it owns (the Flatpak's
        // cache folder) and any half-received files. Nothing called this before, so a stop left
        // them for the next start to clear. Bounded: the FUSE backend waits for its request
        // task, and a stop mustn't hang on a stuck file read.
        let backend_shutdown = async { self.file_transfer_backend.write().await.shutdown().await };
        match tokio::time::timeout(std::time::Duration::from_secs(5), backend_shutdown).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("File transfer backend shutdown failed: {e}"),
            Err(_) => warn!("File transfer backend didn't shut down within 5 s; going on"),
        }

        if let Some(ref tx) = self.shutdown_tx
            && let Err(e) = tx.send(()).await
        {
            warn!("Failed to send shutdown signal to event processor: {}", e);
        }

        let _ = self.shutdown_broadcast.send(());

        let task_count = {
            let handles = self.task_handles.lock().await;
            handles.len()
        };

        if task_count > 0 {
            let timeout = tokio::time::Duration::from_secs(5);
            let mut handles = self.task_handles.lock().await;

            for (i, handle) in handles.drain(..).enumerate() {
                match tokio::time::timeout(timeout, handle).await {
                    Ok(Ok(())) => {
                        debug!("Task {} finished cleanly", i + 1);
                    }
                    Ok(Err(e)) => {
                        warn!("Task {} panicked: {:?}", i + 1, e);
                    }
                    Err(_) => {
                        warn!("Task {} timed out, aborting", i + 1);
                    }
                }
            }
        }

        if let Some(coord) = self.cooperation_coordinator.write().await.take() {
            drop(coord);
            info!("Cooperation coordinator stopped");
        }

        self.shutdown_tx = None;

        info!("Clipboard orchestrator shutdown complete");

        Ok(())
    }
}

/// Whether Klipper's text is our own write coming back rather than a new
/// copy: either the data we delivered for the client, or the `file://` URIs
/// of the client's files on our clipboard mount (Klipper re-represents a
/// Windows-to-Linux file transfer as text; re-announcing that would cancel
/// the transfer).
fn klipper_content_is_ours(content: &str, delivered: &HashMap<String, Vec<u8>>) -> bool {
    fn normalize(text: &str) -> String {
        text.replace("\r\n", "\n").trim_end().to_string()
    }
    let content = normalize(content);
    if delivered
        .values()
        .filter_map(|bytes| std::str::from_utf8(bytes).ok())
        .any(|text| normalize(text) == content)
    {
        return true;
    }
    let mount = format!(
        "file://{}",
        crate::clipboard::fuse::get_mount_point().display()
    );
    let mut lines = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .peekable();
    lines.peek().is_some() && lines.all(|line| line.starts_with(&mount))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_of_copies_reaches_the_client_as_its_last_copy() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut limit = SelectionRateLimit::new(200);
        let change = |m: &str| (vec![m.to_string()], OwnerChangeOrigin::Authoritative);

        let (m, o) = change("first");
        assert!(
            limit.offer(m, o, t0).is_some(),
            "the first change goes at once"
        );
        let (m, o) = change("second");
        assert!(limit.offer(m, o, t0 + Duration::from_millis(50)).is_none());
        let (m, o) = change("third");
        assert!(limit.offer(m, o, t0 + Duration::from_millis(90)).is_none());
        assert_eq!(limit.deadline(), Some(t0 + Duration::from_millis(200)));

        let (released, _) = limit.release(t0 + Duration::from_millis(200)).unwrap();
        assert_eq!(
            released,
            vec!["third".to_string()],
            "the newest held change wins"
        );
        assert_eq!(limit.deadline(), None);

        let (m, o) = change("later");
        assert!(limit.offer(m, o, t0 + Duration::from_millis(450)).is_some());
    }

    #[test]
    fn a_zero_limit_holds_nothing() {
        let now = std::time::Instant::now();
        let mut limit = SelectionRateLimit::new(0);
        for _ in 0..3 {
            assert!(
                limit
                    .offer(
                        vec!["text/plain".into()],
                        OwnerChangeOrigin::Authoritative,
                        now
                    )
                    .is_some()
            );
        }
        assert_eq!(limit.deadline(), None);
    }

    fn names(events: &[ClipboardEvent]) -> Vec<String> {
        events.iter().map(|e| format!("{e:?}")).collect()
    }

    fn text_list() -> Vec<ClipboardFormat> {
        vec![ClipboardFormat { id: 13, name: None }]
    }

    #[test]
    fn a_connecting_client_with_content_wins_over_the_desktop() {
        let now = tokio::time::Instant::now();
        let mut offer = ConnectOffer::default();
        assert_eq!(
            names(&offer.admit(ClipboardEvent::RdpReady, now)),
            ["RdpReady"]
        );
        assert!(offer.awaiting_until.is_some());
        assert_eq!(
            names(&offer.admit(ClipboardEvent::RdpFormatList(text_list()), now)),
            ["RdpFormatList(1 formats)"]
        );
        assert!(offer.awaiting_until.is_none());
        // Later copies on the client pass through as usual.
        assert_eq!(
            names(&offer.admit(ClipboardEvent::RdpFormatList(Vec::new()), now)),
            ["RdpFormatList(0 formats)"]
        );
    }

    #[test]
    fn an_empty_client_clipboard_gets_the_desktops_offer() {
        let now = tokio::time::Instant::now();
        let mut offer = ConnectOffer::default();
        offer.admit(ClipboardEvent::RdpReady, now);
        assert_eq!(
            names(&offer.admit(ClipboardEvent::RdpFormatList(Vec::new()), now)),
            ["AnnounceLocalOffer"]
        );
    }

    #[test]
    fn no_client_list_times_out_to_the_desktops_offer() {
        let now = tokio::time::Instant::now();
        let mut offer = ConnectOffer::default();
        offer.admit(ClipboardEvent::RdpReady, now);
        assert_eq!(names(&offer.expire()), ["AnnounceLocalOffer"]);
        assert!(offer.awaiting_until.is_none());
    }

    #[test]
    fn a_list_before_ready_is_not_overridden_and_disconnect_resets() {
        let now = tokio::time::Instant::now();
        let mut offer = ConnectOffer::default();
        offer.admit(ClipboardEvent::RdpFormatList(text_list()), now);
        offer.admit(ClipboardEvent::RdpReady, now);
        assert!(offer.awaiting_until.is_none());
        offer.admit(ClipboardEvent::RdpDisconnect, now);
        offer.admit(ClipboardEvent::RdpReady, now);
        assert!(offer.awaiting_until.is_some());
    }

    fn delivered(pairs: &[(&str, &str)]) -> HashMap<String, Vec<u8>> {
        pairs
            .iter()
            .map(|(mime, text)| ((*mime).to_string(), text.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn client_bitmap_is_offered_and_fetched_as_bmp() {
        use crate::clipboard::FormatConverterExt;

        let formats = vec![ClipboardFormat::new(CF_DIBV5), ClipboardFormat::new(CF_DIB)];
        let mimes = FormatConverter::new().rdp_to_mime_types(&formats).unwrap();
        assert!(mimes.iter().any(|m| m == "image/png"));
        assert_eq!(mimes.iter().filter(|m| *m == "image/bmp").count(), 1);

        assert_eq!(
            lookup_format_id_for_mime(&formats, "image/bmp"),
            Some(CF_DIB)
        );
        let v5_only = vec![ClipboardFormat::new(CF_DIBV5)];
        assert_eq!(
            lookup_format_id_for_mime(&v5_only, "image/bmp"),
            Some(CF_DIBV5)
        );
    }

    #[test]
    fn second_paste_request_waits_for_the_first_answer() {
        let mut gate = PasteGate::default();
        assert_eq!(gate.try_start(), PasteClaim::Claimed);
        assert_eq!(gate.try_start(), PasteClaim::Busy);
        gate.defer("text/html".to_string());
        assert_eq!(gate.finish().as_deref(), Some("text/html"));
        // The deferred request is now the one in flight.
        assert_eq!(gate.try_start(), PasteClaim::Busy);
        assert_eq!(gate.finish(), None);
        assert_eq!(gate.try_start(), PasteClaim::Claimed);
    }

    #[test]
    fn unanswered_paste_request_stops_blocking_after_the_timeout() {
        let mut gate = PasteGate {
            in_flight_since: std::time::Instant::now().checked_sub(PASTE_ANSWER_TIMEOUT),
            deferred: std::collections::VecDeque::new(),
        };
        assert_eq!(gate.try_start(), PasteClaim::ClaimedOverUnanswered);
    }

    #[test]
    fn disconnect_drops_queued_paste_requests() {
        let mut gate = PasteGate::default();
        assert_eq!(gate.try_start(), PasteClaim::Claimed);
        gate.defer("image/png".to_string());
        gate.reset();
        assert_eq!(gate.try_start(), PasteClaim::Claimed);
        assert_eq!(gate.finish(), None);
    }

    #[test]
    fn klipper_echo_of_delivered_text_is_ours() {
        let cache = delivered(&[("text/plain;charset=utf-8", "CLIENT-0.5\n")]);
        assert!(klipper_content_is_ours("CLIENT-0.5", &cache));
        assert!(klipper_content_is_ours("CLIENT-0.5\r\n", &cache));
    }

    #[test]
    fn new_vm_copy_right_after_a_client_copy_is_not_ours() {
        let cache = delivered(&[("text/plain;charset=utf-8", "CLIENT-0.5")]);
        assert!(!klipper_content_is_ours("VM-FAST-0.5", &cache));
        assert!(!klipper_content_is_ours("VM-FAST-0.5", &HashMap::new()));
    }

    #[test]
    fn client_files_on_our_mount_are_ours() {
        let mount = crate::clipboard::fuse::get_mount_point();
        let uris = format!(
            "file://{}/report.pdf\nfile://{}/notes.txt",
            mount.display(),
            mount.display()
        );
        assert!(klipper_content_is_ours(&uris, &HashMap::new()));
        assert!(!klipper_content_is_ours(
            "file:///home/greg/report.pdf",
            &HashMap::new()
        ));
    }

    #[tokio::test]
    async fn test_clipboard_orchestrator_creation() {
        let config = ClipboardOrchestratorConfig::default();
        let manager = ClipboardOrchestrator::new(config).await.unwrap();

        assert!(manager.event_tx.capacity() > 0);
    }

    #[tokio::test]
    async fn test_rdp_format_list_handling() {
        let config = ClipboardOrchestratorConfig::default();
        let manager = ClipboardOrchestrator::new(config).await.unwrap();

        let formats = vec![ClipboardFormat::with_name(13, "CF_UNICODETEXT")];
        let event = ClipboardEvent::RdpFormatList(formats);
        manager.event_tx.send(event).await.unwrap();
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    async fn test_shutdown() {
        let config = ClipboardOrchestratorConfig::default();
        let mut manager = ClipboardOrchestrator::new(config).await.unwrap();
        manager.shutdown().await.unwrap();
    }

    fn rdp_format(id: u32, name: &'static str) -> ironrdp_cliprdr::pdu::ClipboardFormat {
        ironrdp_cliprdr::pdu::ClipboardFormat {
            id: ironrdp_cliprdr::pdu::ClipboardFormatId(id),
            name: Some(ironrdp_cliprdr::pdu::ClipboardFormatName::new(name)),
        }
    }

    #[test]
    fn unresolved_files_drop_the_file_formats_and_keep_the_rest() {
        let offer = vec![
            rdp_format(49406, "FileGroupDescriptorW"),
            rdp_format(49405, "Preferred DropEffect"),
            ironrdp_cliprdr::pdu::ClipboardFormat {
                id: ironrdp_cliprdr::pdu::ClipboardFormatId(13),
                name: None,
            },
        ];

        let kept = ClipboardOrchestrator::without_file_formats(offer);

        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id.0, 13);
    }

    #[test]
    fn an_offer_of_only_files_is_empty_once_the_files_are_unresolved() {
        let offer = vec![
            rdp_format(49406, "FileGroupDescriptorW"),
            rdp_format(49405, "Preferred DropEffect"),
        ];

        assert!(ClipboardOrchestrator::without_file_formats(offer).is_empty());
    }
}
