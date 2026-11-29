//! FUSE File Transfer Backend
//!
//! On-demand virtual filesystem for clipboard file transfer.
//! Files appear instantly as virtual entries; data is fetched from
//! Windows via RDP when a Linux application reads the file, and each file
//! is also copied into the pasted-file store so it outlives the client's offer.
//!
//! # FUSE Robustness
//!
//! - One stable mount point, `$XDG_RUNTIME_DIR/lamco-clipboard-fuse`, so a pasted file's path
//!   survives a server restart. A stale mount there (its server died) is unmounted; when another
//!   live server holds it, this one uses `lamco-clipboard-fuse-{PID}` instead.
//! - Stale PID-suffixed mounts are cleaned up on startup via `/proc/self/mountinfo`
//! - Automatic unmount on drop via fuser `BackgroundSession`
//! - Signal handler integration via server shutdown path
#![expect(unsafe_code, reason = "libc::getuid for FUSE mount path generation")]

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_server::ServerEvent;
use parking_lot::RwLock;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, trace, warn};

use super::{
    FileTransferBackend, FileTransferEvent, OutgoingFileInfo, PrepareResult,
    TransferFileDescriptor, retention::PasteStore,
};
use crate::clipboard::{
    error::{ClipboardError, Result},
    fuse::{
        FileContentsRequest, FileContentsResponse, FileCopy, FileDescriptor, FuseMount,
        VirtualFile, get_mount_point,
    },
};

/// How much the background copier asks the client for at a time.
const COPY_CHUNK: u64 = 256 * 1024;

/// Paste numbers used when the store can't give one, far above any the store hands out.
const OWN_NUMBERS_FROM: u64 = 1 << 32;

/// The files a paste offered, by name and size.
type FileOffer = Vec<(String, u64)>;

/// FUSE file transfer backend.
///
/// Creates a virtual FUSE filesystem where clipboard files appear as
/// regular files. When a Linux application reads a file, the read()
/// call blocks while we fetch the data from Windows via RDP.
pub struct FuseFileTransfer {
    /// The FUSE mount manager
    fuse_mount: Option<FuseMount>,

    /// Mount point path, chosen at `initialize()`
    mount_point: PathBuf,

    /// Where pasted files' copies are kept; None when there's nowhere to keep them, and the files
    /// are then served from the client only.
    store: Option<PasteStore>,

    /// Channel for sending file content requests from FUSE to async RDP
    fuse_request_tx: mpsc::Sender<FileContentsRequest>,

    /// Pending FUSE responses: stream_id → oneshot sender
    /// When FUSE read() triggers a FileContentsRequest, we store the
    /// response channel here. When the RDP response arrives, we send
    /// the data through the oneshot, unblocking the FUSE read().
    pending_fuse_responses: Arc<RwLock<HashMap<u32, oneshot::Sender<FileContentsResponse>>>>,

    /// Outgoing files (Linux → Windows)
    outgoing_files: RwLock<Vec<OutgoingFileInfo>>,

    /// Stream ID allocator, shared with the request handler so every request has its own id
    next_stream_id: Arc<AtomicU32>,

    /// Paste numbers when the store has none to give
    next_own_number: AtomicU64,

    /// The client's current offer and the paths it was given, so a desktop asking again for the
    /// same files gets the same paste rather than a second one.
    live_offer: parking_lot::Mutex<Option<(FileOffer, Vec<PathBuf>)>>,

    /// Pastes of the current offer, to drop from the store if nothing of them is kept.
    live_pastes: parking_lot::Mutex<Vec<u64>>,

    /// Copies the current offer's files in the background.
    copier: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,

    /// Removes pastes past the age limit.
    sweeper: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,

    /// Event channel (FUSE doesn't need async completion events,
    /// but the trait requires it)
    #[expect(
        dead_code,
        reason = "FUSE is synchronous; channel only kept alive so event_rx remains valid"
    )]
    event_tx: mpsc::UnboundedSender<FileTransferEvent>,
    event_rx: parking_lot::Mutex<Option<mpsc::UnboundedReceiver<FileTransferEvent>>>,

    /// Server event sender for FUSE request handler.
    ///
    /// `Arc<RwLock<…>>` so the request-handler task (spawned at `initialize()`,
    /// before any client) holds a live handle and observes the sender once
    /// `prepare_files` stores it on connect — a one-time clone would freeze
    /// `None` and make every on-demand read fail with "RDP not connected".
    server_event_sender: Arc<RwLock<Option<mpsc::UnboundedSender<ServerEvent>>>>,

    /// Handle to the FUSE request handler background task
    request_handler_handle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,

    /// Shutdown signal for the request handler
    shutdown_tx: tokio::sync::Mutex<Option<tokio::sync::broadcast::Sender<()>>>,
}

impl Default for FuseFileTransfer {
    fn default() -> Self {
        Self::new()
    }
}

impl FuseFileTransfer {
    /// A backend that serves pasted files from the client only, keeping no copies.
    pub fn new() -> Self {
        let (fuse_request_tx, _fuse_request_rx) = mpsc::channel::<FileContentsRequest>(32);
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        Self {
            fuse_mount: None,
            mount_point: get_mount_point(),
            store: None,
            fuse_request_tx,
            pending_fuse_responses: Arc::new(RwLock::new(HashMap::new())),
            outgoing_files: RwLock::new(Vec::new()),
            next_stream_id: Arc::new(AtomicU32::new(1)),
            next_own_number: AtomicU64::new(OWN_NUMBERS_FROM),
            live_offer: parking_lot::Mutex::new(None),
            live_pastes: parking_lot::Mutex::new(Vec::new()),
            copier: parking_lot::Mutex::new(None),
            sweeper: parking_lot::Mutex::new(None),
            event_tx,
            event_rx: parking_lot::Mutex::new(Some(event_rx)),
            server_event_sender: Arc::new(RwLock::new(None)),
            request_handler_handle: tokio::sync::Mutex::new(None),
            shutdown_tx: tokio::sync::Mutex::new(None),
        }
    }

    /// A backend that keeps each pasted file's copy in `store`, for as long as the store keeps it.
    pub fn with_store(store: PasteStore) -> Self {
        Self {
            store: Some(store),
            ..Self::new()
        }
    }

    /// The client stopped offering its files: stop copying them, keep the finished copies and drop
    /// the rest, and remove the store folders of pastes left with nothing.
    fn end_offer(&self) {
        if let Some(copier) = self.copier.lock().take() {
            copier.abort();
        }
        *self.live_offer.lock() = None;
        let pastes = std::mem::take(&mut *self.live_pastes.lock());
        let Some(fuse_mount) = &self.fuse_mount else {
            return;
        };
        fuse_mount.end_live_offer();
        if let Some(store) = &self.store {
            let tree = fuse_mount.tree();
            let tree = tree.read();
            for number in pastes.into_iter().filter(|n| !tree.has_paste(*n)) {
                store.remove(number);
            }
        }
    }

    /// Copies each file of the offer in the background, one chunk at a time, until it's complete or
    /// the offer ends.
    fn spawn_copier(&self, files: Vec<VirtualFile>) {
        let Some(fuse_mount) = &self.fuse_mount else {
            return;
        };
        let tree = fuse_mount.tree();
        let request_tx = self.fuse_request_tx.clone();
        let handle = tokio::spawn(async move {
            for file in files {
                let Some(copy) = file.copy.clone() else {
                    continue;
                };
                while let Some((start, end)) = copy.next_gap(COPY_CHUNK) {
                    if !tree.read().file(file.inode).is_some_and(|f| f.live) {
                        return;
                    }
                    let (response_tx, response_rx) = oneshot::channel();
                    let request = FileContentsRequest {
                        file_index: file.file_index,
                        offset: start,
                        size: u32::try_from(end - start).unwrap_or(u32::MAX),
                        clip_data_id: file.clip_data_id,
                        response_tx,
                    };
                    if request_tx.send(request).await.is_err() {
                        return;
                    }
                    match response_rx.await {
                        Ok(FileContentsResponse::Data(data)) if !data.is_empty() => {
                            copy.store(start, &data);
                        }
                        Ok(FileContentsResponse::Data(_)) => {
                            warn!(
                                "The client sent no data for '{}' at {start}; it isn't kept, and can be read only while the client offers it",
                                file.filename
                            );
                            break;
                        }
                        Ok(FileContentsResponse::Error(e)) => {
                            warn!(
                                "Couldn't copy '{}' from the client ({e}); it isn't kept, and can be read only while the client offers it",
                                file.filename
                            );
                            break;
                        }
                        // The client left; ending the offer handles what was copied.
                        Err(_) => return,
                    }
                }
                if copy.is_complete() {
                    info!("Kept a copy of '{}' ({} bytes)", file.filename, file.size);
                }
            }
        });
        if let Some(old) = self.copier.lock().replace(handle) {
            old.abort();
        }
    }

    fn next_number(&self) -> u64 {
        self.next_own_number.fetch_add(1, Ordering::Relaxed)
    }
}

/// Get a PID-unique mount point path.
///
/// Format: `$XDG_RUNTIME_DIR/lamco-clipboard-fuse-{PID}`
///
/// Used only when another live server holds the stable mount point.
fn get_pid_unique_mount_point() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    let pid = std::process::id();
    let runtime_dir =
        std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{uid}"));

    PathBuf::from(runtime_dir).join(format!("lamco-clipboard-fuse-{pid}"))
}

/// The mount points in this mount namespace.
fn mount_points() -> Vec<String> {
    match std::fs::read_to_string("/proc/self/mountinfo") {
        // mountinfo fields: mount_id parent_id major:minor root mount_point ...
        Ok(s) => s
            .lines()
            .filter_map(|line| line.split_whitespace().nth(4).map(String::from))
            .collect(),
        Err(e) => {
            debug!("Cannot read /proc/self/mountinfo: {}", e);
            Vec::new()
        }
    }
}

/// Unmounts a FUSE mount with `fusermount3`, or `fusermount` on FUSE 2.
fn unmount(mount_point: &str) -> bool {
    ["fusermount3", "fusermount"].iter().any(|tool| {
        std::process::Command::new(tool)
            .args(["-u", mount_point])
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

/// The stable mount point when it's free or held by a dead server's stale mount (which is
/// unmounted), otherwise a PID-unique one.
fn choose_mount_point() -> PathBuf {
    let stable = get_mount_point();
    let stable_str = stable.to_string_lossy().into_owned();
    if !mount_points().contains(&stable_str) {
        return stable;
    }
    // A mount whose server died answers ENOTCONN; a live one belongs to another server.
    match std::fs::metadata(&stable) {
        Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => {
            if unmount(&stable_str) {
                info!("Unmounted a stale clipboard filesystem at {stable_str}");
                return stable;
            }
            warn!("Couldn't unmount the stale clipboard filesystem at {stable_str}");
        }
        _ => info!(
            "Another server on this account serves pasted files at {stable_str}, so this one uses its own folder"
        ),
    }
    get_pid_unique_mount_point()
}

/// Clean up stale FUSE mounts from crashed server instances.
///
/// Reads `/proc/self/mountinfo` to find mounts matching our PID-suffixed
/// naming pattern, checks if the PID in the path is still alive, and calls
/// `fusermount3 -u` (or `fusermount -u`) on dead ones.
fn cleanup_stale_mounts() {
    let uid = unsafe { libc::getuid() };
    let runtime_dir =
        std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{uid}"));

    for mount_point in mount_points() {
        // Only process our mounts in the runtime dir
        if !mount_point.starts_with(&runtime_dir) {
            continue;
        }
        if !mount_point.contains("lamco-clipboard-fuse-") {
            continue;
        }

        // Extract PID from the suffix: lamco-clipboard-fuse-{PID}
        let Some(pid_str) = mount_point.rsplit('-').next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };

        // Skip our own PID
        if pid == std::process::id() {
            continue;
        }

        // Check if the process is still alive
        let proc_path = format!("/proc/{pid}");
        if Path::new(&proc_path).exists() {
            // PID exists — but is it actually our server? Check comm to guard
            // against PID recycling.
            let comm_path = format!("/proc/{pid}/comm");
            if let Ok(comm) = std::fs::read_to_string(&comm_path) {
                let comm = comm.trim();
                if comm.contains("lamco") || comm.contains("rdp-server") {
                    debug!(
                        "Stale mount check: PID {pid} is still a lamco process, skipping {mount_point}"
                    );
                    continue;
                }
                // PID recycled to a different process — this mount is stale
                info!("PID {pid} recycled (now '{comm}'), cleaning stale mount: {mount_point}");
            } else {
                // Can't read comm — process exists but we can't verify. Skip to be safe.
                debug!("Cannot read /proc/{pid}/comm, skipping stale check for {mount_point}");
                continue;
            }
        } else {
            info!("Cleaning up stale FUSE mount from dead PID {pid}: {mount_point}");
        }

        if !unmount(&mount_point) {
            warn!("Failed to unmount stale FUSE at {mount_point} — manual cleanup needed");
            continue;
        }
        info!("Unmounted stale FUSE: {mount_point}");

        // Remove the empty directory
        let _ = std::fs::remove_dir(&mount_point);
    }
}

#[async_trait]
impl FileTransferBackend for FuseFileTransfer {
    fn name(&self) -> &'static str {
        "FUSE On-Demand"
    }

    fn requires_eager_download(&self) -> bool {
        false
    }

    async fn initialize(&mut self) -> Result<()> {
        // Clean up stale mounts from crashed instances
        cleanup_stale_mounts();
        self.mount_point = choose_mount_point();

        // Create the request channel (we need both ends)
        let (fuse_request_tx, fuse_request_rx) = mpsc::channel::<FileContentsRequest>(32);
        self.fuse_request_tx = fuse_request_tx;

        // Create and mount the FUSE filesystem
        match FuseMount::with_mount_point(self.mount_point.clone(), self.fuse_request_tx.clone()) {
            Ok(mut fm) => {
                if let Err(e) = fm.mount() {
                    warn!("FUSE mount failed: {:?}", e);
                    return Err(ClipboardError::FuseError(format!("Mount failed: {e}")));
                }
                info!("FUSE file transfer initialized at {:?}", self.mount_point);
                self.fuse_mount = Some(fm);
            }
            Err(e) => {
                return Err(ClipboardError::FuseError(format!(
                    "FuseMount creation failed: {e}"
                )));
            }
        }

        // Bring back the pastes kept from an earlier run, at the same paths, and age them out.
        if let (Some(store), Some(fuse_mount)) = (&self.store, &self.fuse_mount) {
            store.prepare();
            let mut restored = 0;
            for (number, dir) in store.pastes() {
                if fuse_mount.restore_paste(number, &dir) {
                    restored += 1;
                } else {
                    store.remove(number);
                }
            }
            if restored > 0 {
                info!(
                    "{restored} earlier paste(s) available again under {}",
                    self.mount_point.display()
                );
            }
            let tree = fuse_mount.tree();
            *self.sweeper.lock() =
                store.spawn_sweeper(move |gone| tree.write().remove_pastes(&gone));
        }

        // Start the FUSE request handler background task
        let (shutdown_tx, _) = tokio::sync::broadcast::channel::<()>(1);
        *self.shutdown_tx.lock().await = Some(shutdown_tx.clone());

        self.start_fuse_request_handler(fuse_request_rx, shutdown_tx.subscribe())
            .await;

        Ok(())
    }

    fn remote_clipboard_changed(&self) {
        self.end_offer();
    }

    fn release_incoming_files(&self) {
        self.end_offer();
        // Dropping the senders fails any read still waiting on the old client.
        self.pending_fuse_responses.write().clear();
    }

    async fn prepare_files(
        &self,
        descriptors: &[TransferFileDescriptor],
        _portal_serial: u32,
        server_event_sender: &mpsc::UnboundedSender<ServerEvent>,
    ) -> Result<PrepareResult> {
        let fuse_mount = match &self.fuse_mount {
            Some(fm) if fm.is_mounted() => fm,
            _ => {
                return Ok(PrepareResult::Failed("FUSE not mounted".to_string()));
            }
        };

        // Store the server event sender for the request handler
        *self.server_event_sender.write() = Some(server_event_sender.clone());

        let offer: FileOffer = descriptors
            .iter()
            .map(|d| (d.filename.clone(), d.size))
            .collect();
        if let Some((live, paths)) = self.live_offer.lock().as_ref()
            && *live == offer
        {
            debug!("The desktop asked again for the files it was given; same paste");
            return Ok(PrepareResult::Ready(paths.clone()));
        }

        // Lock emission removed (D.4.1, 2026-05-16). Upstream IronRDP's #1166
        // moved Lock/Unlock into Cliprdr's automatic state machine — see the
        // parallel comment in staging_backend.rs::start_transfer for the full
        // contract. clip_data_id is still required for FUSE-internal file
        // tracking (independent of the wire Lock PDU).
        let clip_data_id = descriptors.first().map_or(1, |d| d.clip_data_id);
        debug!(
            clip_data_id,
            "FUSE transfer prepared; Cliprdr handles wire Lock/Unlock automatically"
        );

        // A folder in the store that the copies go in, when there's room; otherwise the files are
        // served from the client only.
        let total: u64 = descriptors.iter().map(|d| d.size).sum();
        let kept = self.store.as_ref().and_then(|s| s.new_paste(total));
        let number = match (&kept, &self.store) {
            (Some(dir), _) => dir.number,
            (None, Some(store)) => store
                .reserve_number()
                .map_or_else(|| self.next_number(), |d| d.number),
            (None, None) => self.next_number(),
        };
        if kept.is_none() {
            info!(
                "Paste {number}: no copy is kept, so its files can be read only while the client offers them"
            );
        }

        let files: Vec<(FileDescriptor, Option<Arc<FileCopy>>)> = descriptors
            .iter()
            .map(|d| {
                let copy = kept.as_ref().and_then(|dir| {
                    FileCopy::create(dir.path.join(&d.filename), d.size)
                        .map_err(|e| warn!("Couldn't start a copy of '{}': {e}", d.filename))
                        .ok()
                        .map(Arc::new)
                });
                (FileDescriptor::new(d.filename.clone(), d.size), copy)
            })
            .collect();

        let (paths, virtual_files) = fuse_mount.add_paste(number, files, Some(clip_data_id));
        if paths.is_empty() {
            return Ok(PrepareResult::Failed(
                "FUSE failed to create virtual files".to_string(),
            ));
        }
        self.live_pastes.lock().push(number);
        *self.live_offer.lock() = Some((offer, paths.clone()));
        if kept.is_some() {
            self.spawn_copier(virtual_files);
        }

        Ok(PrepareResult::Ready(paths))
    }

    async fn deliver_file_data(&self, stream_id: u32, data: Vec<u8>, is_error: bool) -> Result<()> {
        // Deliver to the pending FUSE read() via oneshot channel
        match self.pending_fuse_responses.write().remove(&stream_id) {
            Some(response_tx) => {
                let response = if is_error {
                    FileContentsResponse::Error("RDP error".to_string())
                } else {
                    FileContentsResponse::Data(data)
                };

                if response_tx.send(response).is_err() {
                    warn!("FUSE response channel closed for stream_id={}", stream_id);
                } else {
                    trace!("Delivered FUSE response for stream_id={}", stream_id);
                }
            }
            None => {
                trace!(
                    "No pending FUSE request for stream_id={} (may be non-FUSE transfer)",
                    stream_id
                );
            }
        }
        Ok(())
    }

    async fn handle_outgoing_request(
        &self,
        stream_id: u32,
        list_index: u32,
        position: u64,
        requested_size: u32,
        is_size_request: bool,
        server_event_sender: &mpsc::UnboundedSender<ServerEvent>,
    ) -> Result<()> {
        use ironrdp_cliprdr::pdu::FileContentsResponse as CliprdrFileContentsResponse;

        let outgoing = self.outgoing_files.read();
        let file_info = outgoing.get(list_index as usize).ok_or_else(|| {
            ClipboardError::InvalidState(format!("File index {list_index} not found"))
        })?;

        if is_size_request {
            let response =
                CliprdrFileContentsResponse::new_size_response(stream_id, file_info.size);
            let _ = server_event_sender.send(ServerEvent::Clipboard(
                ClipboardMessage::SendFileContentsResponse(response),
            ));
        } else {
            let path = file_info.path.clone();
            let name = file_info.filename.clone();
            let file_size = file_info.size;
            drop(outgoing);

            let response = match super::read_file_chunk(&path, position, requested_size) {
                Ok(data) => {
                    let end = position + data.len() as u64;
                    debug!(
                        "FileContents to client: '{name}' bytes {position}..{end} of {file_size} (stream={stream_id})"
                    );
                    if end >= file_size {
                        info!("Sent '{name}' to the client in full ({file_size} bytes)");
                    }
                    CliprdrFileContentsResponse::new_data_response(stream_id, data)
                }
                Err(e) => {
                    error!("Failed to read '{}' for the client: {e}", path.display());
                    CliprdrFileContentsResponse::new_error(stream_id)
                }
            };
            let _ = server_event_sender.send(ServerEvent::Clipboard(
                ClipboardMessage::SendFileContentsResponse(response),
            ));
        }

        Ok(())
    }

    fn set_outgoing_files(&self, files: Vec<OutgoingFileInfo>) {
        *self.outgoing_files.write() = files;
    }

    fn subscribe(&self) -> mpsc::UnboundedReceiver<FileTransferEvent> {
        #[expect(
            clippy::expect_used,
            reason = "single-subscribe contract; calling twice is a programmer error"
        )]
        self.event_rx
            .lock()
            .take()
            .expect("subscribe() called more than once")
    }

    fn allocate_stream_id(&self) -> u32 {
        self.next_stream_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn health_check(&self) -> Result<()> {
        if self.fuse_mount.as_ref().is_some_and(FuseMount::is_mounted) {
            Ok(())
        } else {
            Err(ClipboardError::FuseError("FUSE not mounted".to_string()))
        }
    }

    async fn shutdown(&mut self) -> Result<()> {
        info!("FUSE file transfer shutting down");

        self.end_offer();
        if let Some(sweeper) = self.sweeper.lock().take() {
            sweeper.abort();
        }

        // Signal the request handler to stop
        if let Some(tx) = self.shutdown_tx.lock().await.take() {
            let _ = tx.send(());
        }

        // Wait for the request handler task
        if let Some(handle) = self.request_handler_handle.lock().await.take() {
            let _ = handle.await;
        }

        // Unmount FUSE (BackgroundSession::drop does this, but be explicit)
        if let Some(mut fm) = self.fuse_mount.take()
            && let Err(e) = fm.unmount()
        {
            warn!("FUSE unmount error: {:?}", e);
        }

        // Remove the mount point directory
        let _ = std::fs::remove_dir(&self.mount_point);

        Ok(())
    }
}

impl FuseFileTransfer {
    /// Start the background task that bridges synchronous FUSE read()
    /// calls to async RDP FileContentsRequest/Response.
    async fn start_fuse_request_handler(
        &self,
        mut fuse_request_rx: mpsc::Receiver<FileContentsRequest>,
        mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
    ) {
        // Share the sender cell (not a snapshot) so the task reads it fresh per
        // request and picks up the sender prepare_files stores once a client
        // connects — the task starts at init, when the sender is still None.
        let server_event_sender = Arc::clone(&self.server_event_sender);
        let pending_fuse_responses = Arc::clone(&self.pending_fuse_responses);
        let next_stream_id = Arc::clone(&self.next_stream_id);

        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(request) = fuse_request_rx.recv() => {
                        // Read the live sender per request (clone out, drop the
                        // guard before any send): None only if no client is
                        // currently connected.
                        let sender = match server_event_sender.read().as_ref() {
                            Some(s) => s.clone(),
                            None => {
                                let _ = request.response_tx.send(
                                    FileContentsResponse::Error("RDP not connected".to_string())
                                );
                                continue;
                            }
                        };

                        // Each request has its own stream id: reads of one file, and the
                        // background copy, can be in flight together, and a shared id would
                        // hand one's answer to another.
                        let stream_id = next_stream_id.fetch_add(1, Ordering::Relaxed);
                        pending_fuse_responses.write().insert(stream_id, request.response_tx);

                        use ironrdp_cliprdr::pdu::{
                            FileContentsFlags,
                            FileContentsRequest as CliprdrRequest,
                        };

                        let _ = sender.send(ServerEvent::Clipboard(
                            ClipboardMessage::SendFileContentsRequest(CliprdrRequest {
                                stream_id,
                                index: request.file_index as i32,
                                flags: FileContentsFlags::RANGE,
                                position: request.offset,
                                requested_size: request.size,
                                // None → upstream auto-fills from current_lock_id.
                                // Cliprdr emits Lock automatically when the file
                                // format is detected; downstream no longer needs
                                // to track or supply clip_data_id.
                                data_id: None,
                            }),
                        ));
                    }
                    _ = shutdown_rx.recv() => {
                        info!("FUSE request handler received shutdown signal");
                        break;
                    }
                }
            }
            info!("FUSE request handler stopped");
        });

        *self.request_handler_handle.lock().await = Some(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read waiting on a client that has gone fails at once instead of
    /// waiting on, or being answered by, whoever connects next.
    #[tokio::test]
    async fn releasing_incoming_files_fails_a_pending_read() {
        let backend = FuseFileTransfer::new();
        let (tx, rx) = oneshot::channel();
        backend.pending_fuse_responses.write().insert(7, tx);

        backend.release_incoming_files();

        assert!(rx.await.is_err());
        assert!(backend.pending_fuse_responses.read().is_empty());
    }

    /// Two requests for the same file get different stream ids, so their answers can't cross.
    #[tokio::test]
    async fn requests_for_one_file_get_their_own_stream_ids() {
        let backend = FuseFileTransfer::new();
        let (request_tx, request_rx) = mpsc::channel(4);
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        *backend.server_event_sender.write() = Some(event_tx);
        backend
            .start_fuse_request_handler(request_rx, shutdown_tx.subscribe())
            .await;

        let mut answers = Vec::new();
        for offset in [0, 4096] {
            let (response_tx, response_rx) = oneshot::channel();
            request_tx
                .send(FileContentsRequest {
                    file_index: 0,
                    offset,
                    size: 4096,
                    clip_data_id: None,
                    response_tx,
                })
                .await
                .unwrap();
            answers.push(response_rx);
        }
        let mut ids = Vec::new();
        for _ in 0..2 {
            let Some(ServerEvent::Clipboard(ClipboardMessage::SendFileContentsRequest(r))) =
                event_rx.recv().await
            else {
                panic!("expected a FileContents request");
            };
            ids.push((r.stream_id, r.position));
        }
        assert_ne!(ids[0].0, ids[1].0);

        // Answer the second first: each read gets its own data.
        for (stream_id, position) in ids.iter().rev() {
            backend
                .deliver_file_data(*stream_id, vec![u8::from(*position == 0); 1], false)
                .await
                .unwrap();
        }
        let second = answers.pop().unwrap().await.unwrap();
        let first = answers.pop().unwrap().await.unwrap();
        assert!(matches!(first, FileContentsResponse::Data(d) if d == [1]));
        assert!(matches!(second, FileContentsResponse::Data(d) if d == [0]));
        let _ = shutdown_tx.send(());
    }

    #[test]
    fn test_pid_unique_mount_point_contains_pid() {
        let path = get_pid_unique_mount_point();
        let pid = std::process::id();
        assert!(
            path.to_string_lossy()
                .contains(&format!("lamco-clipboard-fuse-{pid}")),
            "Mount point should contain PID: {path:?}"
        );
    }

    #[test]
    fn test_pid_unique_mount_point_in_runtime_dir() {
        let path = get_pid_unique_mount_point();
        let path_str = path.to_string_lossy();
        assert!(
            path_str.contains("/run/user/") || path_str.contains("XDG_RUNTIME"),
            "Mount point should be in runtime dir: {path:?}"
        );
    }

    #[test]
    fn the_stable_mount_point_is_chosen_when_free() {
        if !mount_points().contains(&get_mount_point().to_string_lossy().into_owned()) {
            assert_eq!(choose_mount_point(), get_mount_point());
        }
    }

    #[test]
    fn test_fuse_backend_new() {
        let backend = FuseFileTransfer::new();
        assert_eq!(backend.name(), "FUSE On-Demand");
        assert!(!backend.requires_eager_download());
    }

    #[test]
    fn test_stale_cleanup_doesnt_panic() {
        // Just verify it runs without panicking
        // (won't actually find stale mounts in test environment)
        cleanup_stale_mounts();
    }
}
