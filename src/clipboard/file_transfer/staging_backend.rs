//! Staging File Transfer Backend
//!
//! Downloads all clipboard files from Windows upfront to a temp directory,
//! then announces the file paths via the clipboard provider. Works in all
//! deployment contexts including Flatpak sandboxes.
//!
//! # Download Flow
//!
//! 1. `prepare_files()` creates temp files and sends FileContentsRequest for each
//! 2. `deliver_file_data()` writes chunks, sends continuation requests for large files
//! 3. When all files complete: emits `FileTransferEvent::FilesReady`
//! 4. Orchestrator announces paths via `text/uri-list` + `gnome-copied-files`

use std::{
    collections::HashMap,
    fs::File,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

use async_trait::async_trait;
use ironrdp_cliprdr::{
    backend::ClipboardMessage,
    pdu::{
        FileContentsFlags, FileContentsRequest as CliprdrFileContentsRequest, FileContentsResponse,
    },
};
use ironrdp_server::ServerEvent;
use parking_lot::RwLock;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use super::{
    FileTransferBackend, FileTransferEvent, OutgoingFileInfo, PrepareResult,
    TransferFileDescriptor, retention::PasteStore,
};
use crate::clipboard::error::{ClipboardError, Result};

/// Maximum bytes per FileContentsRequest chunk (64 MB)
const MAX_CHUNK_SIZE: u64 = 64 * 1024 * 1024;

/// A file being received from Windows (download in progress).
#[derive(Debug)]
struct IncomingFile {
    #[expect(dead_code, reason = "mirrors HashMap key for Debug output")]
    stream_id: u32,
    filename: String,
    total_size: u64,
    received_size: u64,
    temp_path: PathBuf,
    file_handle: File,
    /// Index in the FileGroupDescriptorW list (for continuation requests)
    file_index: u32,
    /// Clipboard data lock ID. Upstream Cliprdr auto-fills `data_id` from
    /// `current_lock_id` on continuation requests, so we no longer pass this
    /// explicitly; kept for Debug output and future lock-aware diagnostics.
    #[expect(
        dead_code,
        reason = "Cliprdr auto-fills data_id from current_lock_id; field retained for Debug"
    )]
    clip_data_id: u32,
}

/// The files a paste asked for, by name and size.
type FileOffer = Vec<(String, u64)>;

/// Internal transfer state for the staging backend.
#[derive(Debug)]
struct StagingState {
    /// Incoming files being downloaded (stream_id → state)
    incoming_files: HashMap<u32, IncomingFile>,
    /// Outgoing files (Linux → Windows)
    outgoing_files: Vec<OutgoingFileInfo>,
    /// Download directory for completed files
    download_dir: PathBuf,
    /// Portal serial for the current incoming transfer
    portal_serial: Option<u32>,
    /// The MIME type that transfer's paste asked for
    requested_mime: Option<String>,
    /// Completed file paths (after rename from temp)
    completed_files: Vec<PathBuf>,
    /// Where the current transfer's files go: its own paste folder with a store, else download_dir.
    paste_dir: PathBuf,
    /// The files the current transfer was asked for, by name and size.
    offer: FileOffer,
    /// The last finished transfer: what it was asked for and where its files are. A paste asking
    /// for the same files again (desktops ask more than once) is answered from these.
    last_offer: Option<(FileOffer, Vec<PathBuf>)>,
    /// Files to answer the current paste with once its MIME type is known (a repeat request).
    repeat_paths: Option<Vec<PathBuf>>,
    /// Server event sender for continuation requests
    /// Stored during prepare_files so deliver_file_data can send followups
    server_event_sender: Option<mpsc::UnboundedSender<ServerEvent>>,
}

impl StagingState {
    fn new(download_dir: PathBuf) -> Self {
        Self {
            incoming_files: HashMap::new(),
            outgoing_files: Vec::new(),
            download_dir: download_dir.clone(),
            portal_serial: None,
            requested_mime: None,
            completed_files: Vec::new(),
            paste_dir: download_dir.clone(),
            offer: Vec::new(),
            last_offer: None,
            repeat_paths: None,
            server_event_sender: None,
        }
    }

    fn clear_incoming(&mut self) {
        self.incoming_files.clear();
        self.portal_serial = None;
        self.requested_mime = None;
        self.completed_files.clear();
        self.repeat_paths = None;
    }
}

/// Staging file transfer backend.
///
/// Downloads all clipboard files from Windows immediately, stores them
/// in the configured download directory, and emits `FileTransferEvent::FilesReady`
/// when all files are complete.
pub struct StagingFileTransfer {
    state: RwLock<StagingState>,
    next_stream_id: AtomicU32,
    event_tx: mpsc::UnboundedSender<FileTransferEvent>,
    event_rx: parking_lot::Mutex<Option<mpsc::UnboundedReceiver<FileTransferEvent>>>,
    /// The server's own pasted-file folders (every sandboxed package, and native when FUSE can't
    /// mount). None stages straight into download_dir and keeps everything.
    store: Option<PasteStore>,
    /// The age sweep of the store's folders.
    sweeper: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl StagingFileTransfer {
    pub fn new(download_dir: PathBuf) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            state: RwLock::new(StagingState::new(download_dir)),
            next_stream_id: AtomicU32::new(1),
            event_tx,
            event_rx: parking_lot::Mutex::new(Some(event_rx)),
            store: None,
            sweeper: parking_lot::Mutex::new(None),
        }
    }

    /// Staging in the server's own pasted-file folders: each transfer in a folder of its own, kept
    /// for the configured time and never deleted when the client leaves or a new paste replaces it
    /// (see `retention`).
    pub fn with_store(store: PasteStore) -> Self {
        Self {
            store: Some(store.clone()),
            ..Self::new(store.root().to_path_buf())
        }
    }
}

#[async_trait]
impl FileTransferBackend for StagingFileTransfer {
    fn name(&self) -> &'static str {
        "Staging Download"
    }

    fn requires_eager_download(&self) -> bool {
        true
    }

    async fn initialize(&mut self) -> Result<()> {
        let state = self.state.read();
        if let Err(e) = std::fs::create_dir_all(&state.download_dir) {
            warn!(
                "Failed to create download directory '{}': {}",
                state.download_dir.display(),
                e
            );
        }
        if let Some(store) = &self.store {
            store.prepare();
            *self.sweeper.lock() = store.spawn_sweeper(|_| {});
        }
        info!(
            "Staging file transfer initialized (download_dir={})",
            state.download_dir.display()
        );
        Ok(())
    }

    async fn prepare_files(
        &self,
        descriptors: &[TransferFileDescriptor],
        portal_serial: u32,
        server_event_sender: &mpsc::UnboundedSender<ServerEvent>,
    ) -> Result<PrepareResult> {
        info!(
            "Staging: preparing {} file(s) for download",
            descriptors.len()
        );

        let mut state = self.state.write();
        state.clear_incoming();
        state.portal_serial = Some(portal_serial);
        state.server_event_sender = Some(server_event_sender.clone());

        // The desktop asking again for the files it was just given (GNOME asks for each MIME type,
        // and again on a second paste) gets the finished copies, not a second download. The answer
        // waits for note_requested_mime, which says which MIME type this request wants.
        let offer: FileOffer = descriptors
            .iter()
            .map(|d| (d.filename.clone(), d.size))
            .collect();
        if let Some((last, paths)) = &state.last_offer
            && *last == offer
            && paths.iter().all(|p| p.exists())
        {
            debug!(
                "Staging: the same {} file(s) again; answering from the finished paste",
                paths.len()
            );
            state.repeat_paths = Some(paths.clone());
            return Ok(PrepareResult::Pending);
        }
        state.offer = offer;

        state.paste_dir = match &self.store {
            Some(store) => {
                let bytes = descriptors.iter().map(|d| d.size).sum();
                match store.new_paste(bytes) {
                    Some(dir) => dir.path,
                    None => {
                        let reason = format!(
                            "no room to keep {bytes} bytes of pasted files in {}",
                            store.root().display()
                        );
                        warn!("Staging: {reason}");
                        return Ok(PrepareResult::Failed(reason));
                    }
                }
            }
            None => state.download_dir.clone(),
        };

        // Lock emission removed (D.4.1, 2026-05-16). Upstream IronRDP's #1166 made
        // Lock/Unlock automatic: Cliprdr emits LockData inside handle_format_list()
        // immediately after sending FormatListResponse when the format list contains
        // FileGroupDescriptorW, and Unlock is emitted by expire_all_locks() on the
        // configured lock timeout (see Cliprdr::with_lock_timeouts). The auto-assigned
        // clip_data_id is tracked as Cliprdr::current_lock_id and auto-injected into
        // FileContentsRequest.data_id by request_file_contents() when the caller passes
        // data_id: None. We do that in the SendFileContentsRequest call sites below.
        info!("Cliprdr now manages Lock/Unlock automatically; no explicit emission needed");

        if let Err(e) = std::fs::create_dir_all(&state.paste_dir) {
            error!("Failed to create download directory: {}", e);
            return Ok(PrepareResult::Failed(format!(
                "Cannot create download dir: {e}"
            )));
        }

        for desc in descriptors {
            let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);

            info!(
                "Requesting file: '{}' ({} bytes, stream_id={})",
                desc.filename, desc.size, stream_id
            );

            let temp_path = state
                .paste_dir
                .join(format!(".{}.{stream_id}.tmp", desc.filename));

            let file_handle = match File::create(&temp_path) {
                Ok(f) => f,
                Err(e) => {
                    error!(
                        "Failed to create temp file '{}': {}",
                        temp_path.display(),
                        e
                    );
                    continue;
                }
            };

            let incoming = IncomingFile {
                stream_id,
                filename: desc.filename.clone(),
                total_size: desc.size,
                received_size: 0,
                temp_path,
                file_handle,
                file_index: desc.file_index,
                clip_data_id: desc.clip_data_id,
            };
            state.incoming_files.insert(stream_id, incoming);

            let request_size = if desc.size > 0 {
                desc.size.min(MAX_CHUNK_SIZE) as u32
            } else {
                MAX_CHUNK_SIZE as u32
            };

            match server_event_sender.send(ServerEvent::Clipboard(
                ClipboardMessage::SendFileContentsRequest(CliprdrFileContentsRequest {
                    stream_id,
                    // IronRDP changed index from u32 to i32 to match MS-RDPECLIP
                    // 2.2.5.3 (signed 32-bit lindex). Our internal file_index is
                    // u32; cast at the boundary since values originated from
                    // FileGroupDescriptor parsing which already validates non-negative.
                    index: desc.file_index as i32,
                    // IronRDP renamed FileContentsFlags::DATA to RANGE
                    // (same value 0x0000_0002) for spec alignment in #1166.
                    flags: FileContentsFlags::RANGE,
                    position: 0,
                    requested_size: request_size,
                    // data_id: None tells IronRDP's request_file_contents() to
                    // auto-fill from current_lock_id (the auto-emitted Lock from
                    // handle_format_list when the file format was detected).
                    // Our previous desc.clip_data_id was a downstream guess at
                    // the lock id; upstream-tracked value is authoritative.
                    data_id: None,
                }),
            )) {
                Err(e) => {
                    error!(
                        "Failed to send FileContentsRequest for '{}': {:?}",
                        desc.filename, e
                    );
                }
                _ => {
                    info!(
                        "Sent FileContentsRequest for '{}' (stream={}, {} bytes)",
                        desc.filename, stream_id, request_size
                    );
                }
            }
        }

        info!(
            "Initiated staging transfer for {} file(s), waiting for responses...",
            state.incoming_files.len()
        );

        Ok(PrepareResult::Pending)
    }

    async fn deliver_file_data(&self, stream_id: u32, data: Vec<u8>, is_error: bool) -> Result<()> {
        if is_error {
            warn!("FileContentsResponse ERROR: stream={}", stream_id);
            let mut state = self.state.write();
            if let Some(file) = state.incoming_files.remove(&stream_id) {
                info!("Cleaning up failed transfer: {}", file.filename);
                let _ = std::fs::remove_file(&file.temp_path);
            }

            if let Some(serial) = state.portal_serial.take() {
                let _ = self.event_tx.send(FileTransferEvent::TransferFailed {
                    reason: format!("RDP error on stream {stream_id}"),
                    portal_serial: serial,
                    requested_mime: state.requested_mime.take(),
                });
            }
            return Ok(());
        }

        info!(
            "FileContentsResponse: stream={}, {} bytes",
            stream_id,
            data.len()
        );

        let mut state = self.state.write();
        let download_dir = state.paste_dir.clone();

        let file = match state.incoming_files.get_mut(&stream_id) {
            Some(f) => f,
            None => {
                warn!(
                    "Received FileContentsResponse for unknown stream {}",
                    stream_id
                );
                return Ok(());
            }
        };

        file.file_handle.write_all(&data).map_err(|e| {
            error!(
                "Failed to write {} bytes to '{}': {}",
                data.len(),
                file.temp_path.display(),
                e
            );
            ClipboardError::FileIoError(format!("File write failed: {e}"))
        })?;

        file.received_size += data.len() as u64;

        let percent = if file.total_size > 0 {
            (file.received_size as f64 / file.total_size as f64) * 100.0
        } else {
            100.0
        };
        info!(
            "Progress: '{}' - {}/{} bytes ({:.1}%)",
            file.filename,
            file.received_size,
            if file.total_size > 0 {
                file.total_size
            } else {
                file.received_size
            },
            percent
        );

        let file_complete = file.total_size > 0 && file.received_size >= file.total_size;

        if file_complete {
            debug!("File transfer complete: '{}'", file.filename);

            file.file_handle
                .flush()
                .map_err(|e| ClipboardError::FileIoError(format!("Failed to flush file: {e}")))?;

            let temp_path = file.temp_path.clone();
            let filename = file.filename.clone();
            let final_path = download_dir.join(&filename);
            state.completed_files.push(final_path.clone());
            state.incoming_files.remove(&stream_id);

            let all_complete = state.incoming_files.is_empty();
            let portal_serial = state.portal_serial;
            let requested_mime = state.requested_mime.clone();
            let completed_files = state.completed_files.clone();

            // Release lock before file rename
            drop(state);

            std::fs::rename(&temp_path, &final_path).map_err(|e| {
                error!(
                    "Failed to move '{}' to '{}': {}",
                    temp_path.display(),
                    final_path.display(),
                    e
                );
                ClipboardError::FileIoError(format!("Failed to finalize file: {e}"))
            })?;

            info!("Saved file to: {}", final_path.display());

            if all_complete {
                debug!(
                    "All {} file(s) transferred successfully",
                    completed_files.len()
                );

                if let Some(serial) = portal_serial {
                    let _ = self.event_tx.send(FileTransferEvent::FilesReady {
                        paths: completed_files,
                        portal_serial: serial,
                        requested_mime,
                    });
                }

                let mut state = self.state.write();
                let offer = std::mem::take(&mut state.offer);
                let finished = std::mem::take(&mut state.completed_files);
                state.last_offer = Some((offer, finished));
                state.portal_serial = None;
                state.requested_mime = None;
            }
        } else if file.total_size > 0 {
            // Request next chunk
            let remaining = file.total_size - file.received_size;
            let next_chunk_size = remaining.min(MAX_CHUNK_SIZE) as u32;
            let position = file.received_size;
            let file_index = file.file_index;
            let filename = file.filename.clone();
            let sender = state.server_event_sender.clone();

            // Release lock before sending
            drop(state);

            if let Some(ref sender) = sender {
                info!(
                    "Requesting next chunk for '{}' (pos={}, size={}, remaining={})",
                    filename, position, next_chunk_size, remaining
                );

                if let Err(e) = sender.send(ServerEvent::Clipboard(
                    ClipboardMessage::SendFileContentsRequest(CliprdrFileContentsRequest {
                        stream_id,
                        index: file_index as i32,
                        flags: FileContentsFlags::RANGE,
                        position,
                        requested_size: next_chunk_size,
                        // None → upstream auto-fills from current_lock_id.
                        // Continuation requests within the same paste belong to
                        // the same lock, so the auto-fill is correct.
                        data_id: None,
                    }),
                )) {
                    error!("Failed to send continuation FileContentsRequest: {:?}", e);
                }
            } else {
                error!("ServerEvent sender not available for chunk continuation");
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
        info!(
            "FileContentsRequest: stream={}, index={}, pos={}, size={}, size_req={}",
            stream_id, list_index, position, requested_size, is_size_request
        );

        let state = self.state.read();
        let file_info = state
            .outgoing_files
            .get(list_index as usize)
            .ok_or_else(|| {
                error!(
                    "Invalid file list index: {} (have {} files)",
                    list_index,
                    state.outgoing_files.len()
                );
                ClipboardError::InvalidState(format!("File index {list_index} not found"))
            })?;

        if is_size_request {
            info!(
                "Returning file size: {} bytes for '{}'",
                file_info.size, file_info.filename
            );

            let response = FileContentsResponse::new_size_response(stream_id, file_info.size);
            if let Err(e) = server_event_sender.send(ServerEvent::Clipboard(
                ClipboardMessage::SendFileContentsResponse(response),
            )) {
                error!("Failed to send FileContentsResponse: {:?}", e);
            }
        } else {
            let path = file_info.path.clone();
            let file_size = file_info.size;
            drop(state);

            match super::read_file_chunk(&path, position, requested_size) {
                Ok(data) => {
                    info!(
                        "Read {} bytes from '{}' at offset {} (file size: {})",
                        data.len(),
                        path.display(),
                        position,
                        file_size
                    );

                    let response = FileContentsResponse::new_data_response(stream_id, data.clone());
                    if let Err(e) = server_event_sender.send(ServerEvent::Clipboard(
                        ClipboardMessage::SendFileContentsResponse(response),
                    )) {
                        error!("Failed to send FileContentsResponse: {:?}", e);
                    }
                }
                Err(e) => {
                    error!("Failed to read file '{}': {}", path.display(), e);
                    let response = FileContentsResponse::new_error(stream_id);
                    if let Err(e) = server_event_sender.send(ServerEvent::Clipboard(
                        ClipboardMessage::SendFileContentsResponse(response),
                    )) {
                        error!("Failed to send FileContentsResponse error: {:?}", e);
                    }
                }
            }
        }

        Ok(())
    }

    fn set_outgoing_files(&self, files: Vec<OutgoingFileInfo>) {
        let mut state = self.state.write();
        state.outgoing_files = files;
        info!(
            "Set {} outgoing file(s) for Linux → Windows transfer",
            state.outgoing_files.len()
        );
    }

    fn note_requested_mime(&self, portal_serial: u32, mime: &str) {
        let mut state = self.state.write();
        if state.portal_serial != Some(portal_serial) {
            return;
        }
        if let Some(paths) = state.repeat_paths.take() {
            state.portal_serial = None;
            let _ = self.event_tx.send(FileTransferEvent::FilesReady {
                paths,
                portal_serial,
                requested_mime: Some(mime.to_string()),
            });
            return;
        }
        state.requested_mime = Some(mime.to_string());
    }

    fn remote_clipboard_changed(&self) {
        self.state.write().last_offer = None;
    }

    fn release_incoming_files(&self) {
        // The client that offered these files is gone. The files it pasted stay (an app may still
        // point at them), but a new client's files of the same names and sizes are other files.
        self.state.write().last_offer = None;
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
        let state = self.state.read();
        if !state.download_dir.exists() {
            return Err(ClipboardError::FileTransferError(format!(
                "Download directory does not exist: {}",
                state.download_dir.display()
            )));
        }
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        info!("Staging file transfer shutting down");
        let mut state = self.state.write();

        // Clean up any in-progress temp files
        for file in state.incoming_files.values() {
            info!("Cleaning up incomplete transfer: {}", file.filename);
            let _ = std::fs::remove_file(&file.temp_path);
        }
        state.incoming_files.clear();
        state.portal_serial = None;
        state.completed_files.clear();
        if let Some(sweeper) = self.sweeper.lock().take() {
            sweeper.abort();
        }
        state.server_event_sender = None;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_staging_new() {
        let backend = StagingFileTransfer::new(PathBuf::from("/tmp/test-staging"));
        assert_eq!(backend.name(), "Staging Download");
        assert!(backend.requires_eager_download());
    }

    #[test]
    fn test_allocate_stream_id_increments() {
        let backend = StagingFileTransfer::new(PathBuf::from("/tmp/test"));
        let id1 = backend.allocate_stream_id();
        let id2 = backend.allocate_stream_id();
        assert_eq!(id2, id1 + 1);
    }

    /// Downloads one file through the backend and returns its staged path.
    async fn stage_one(backend: &StagingFileTransfer, name: &str, serial: u32) -> PathBuf {
        let (server_tx, _server_rx) = mpsc::unbounded_channel();
        let descriptors = vec![TransferFileDescriptor {
            filename: name.to_string(),
            size: 2,
            file_index: 0,
            clip_data_id: 1,
        }];
        backend
            .prepare_files(&descriptors, serial, &server_tx)
            .await
            .unwrap();
        let stream_id = *backend.state.read().incoming_files.keys().next().unwrap();
        backend
            .deliver_file_data(stream_id, b"ok".to_vec(), false)
            .await
            .unwrap();
        backend.state.read().paste_dir.join(name)
    }

    fn store_at(name: &str) -> (PathBuf, PasteStore) {
        let root =
            std::env::temp_dir().join(format!("lamco-staging-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = PasteStore::at(root.clone(), crate::config::PastedFileStorage::Session, 24);
        (root, store)
    }

    /// With a store, each paste has its own folder and nothing is deleted when a new paste comes,
    /// when the client leaves or when the server stops: an app may still point at any of them.
    #[tokio::test]
    async fn pasted_files_survive_a_new_paste_the_client_leaving_and_a_stop() {
        let (root, store) = store_at("kept");
        let mut backend = StagingFileTransfer::with_store(store);
        backend.initialize().await.unwrap();

        let first = stage_one(&backend, "report.txt", 1).await;
        // The client copies another file of the same name.
        backend.remote_clipboard_changed();
        let second = stage_one(&backend, "report.txt", 2).await;
        assert_ne!(
            first.parent(),
            second.parent(),
            "each paste has its own folder"
        );
        assert!(
            first.exists() && second.exists(),
            "a same-named paste doesn't replace the first"
        );

        backend.release_incoming_files();
        backend.shutdown().await.unwrap();
        assert!(first.exists() && second.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A paste asking again for the files it was just given is answered from the finished copies,
    /// with the MIME type the repeat asked for, and starts no download.
    #[tokio::test]
    async fn a_repeated_request_is_answered_from_the_finished_paste() {
        let (root, store) = store_at("repeat");
        let mut backend = StagingFileTransfer::with_store(store);
        backend.initialize().await.unwrap();
        let mut events = backend.subscribe();
        let first = stage_one(&backend, "a.txt", 1).await;
        let _ = events.try_recv(); // the first paste's FilesReady (no serial noted, so none) or nothing

        let (server_tx, mut server_rx) = mpsc::unbounded_channel();
        let descriptors = vec![TransferFileDescriptor {
            filename: "a.txt".to_string(),
            size: 2,
            file_index: 0,
            clip_data_id: 1,
        }];
        let result = backend
            .prepare_files(&descriptors, 9, &server_tx)
            .await
            .unwrap();
        assert!(matches!(result, PrepareResult::Pending));
        assert!(server_rx.try_recv().is_err(), "no download requested");
        backend.note_requested_mime(9, "x-special/gnome-copied-files");
        match events.try_recv().unwrap() {
            FileTransferEvent::FilesReady {
                paths,
                portal_serial,
                requested_mime,
            } => {
                assert_eq!(paths, vec![first]);
                assert_eq!(portal_serial, 9);
                assert_eq!(
                    requested_mime.as_deref(),
                    Some("x-special/gnome-copied-files")
                );
            }
            other => panic!("expected FilesReady, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Without a store the staging directory is the user's Downloads: nothing is deleted.
    #[tokio::test]
    async fn a_shared_staging_dir_keeps_every_file() {
        let dir = std::env::temp_dir().join(format!("lamco-staging-shared-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("users-own.txt"), b"x").unwrap();
        let mut backend = StagingFileTransfer::new(dir.clone());
        backend.initialize().await.unwrap();
        let first = stage_one(&backend, "first.txt", 1).await;
        stage_one(&backend, "second.txt", 2).await;
        backend.release_incoming_files();
        assert!(dir.join("users-own.txt").exists());
        assert!(first.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_finished_download_reports_its_paste_and_mime() {
        let dir = std::env::temp_dir().join(format!("lamco-staging-test-{}", std::process::id()));
        let mut backend = StagingFileTransfer::new(dir.clone());
        backend.initialize().await.unwrap();
        let mut events = backend.subscribe();
        let (server_tx, _server_rx) = mpsc::unbounded_channel();
        let descriptors = vec![TransferFileDescriptor {
            filename: "staged.txt".to_string(),
            size: 5,
            file_index: 0,
            clip_data_id: 1,
        }];

        let result = backend
            .prepare_files(&descriptors, 7, &server_tx)
            .await
            .unwrap();
        assert!(matches!(result, PrepareResult::Pending));
        backend.note_requested_mime(7, "x-special/gnome-copied-files");
        let stream_id = *backend.state.read().incoming_files.keys().next().unwrap();
        backend
            .deliver_file_data(stream_id, b"hello".to_vec(), false)
            .await
            .unwrap();

        match events.try_recv().unwrap() {
            FileTransferEvent::FilesReady {
                paths,
                portal_serial,
                requested_mime,
            } => {
                assert_eq!(portal_serial, 7);
                assert_eq!(
                    requested_mime.as_deref(),
                    Some("x-special/gnome-copied-files")
                );
                assert_eq!(paths, vec![dir.join("staged.txt")]);
                assert_eq!(std::fs::read(&paths[0]).unwrap(), b"hello");
            }
            other => panic!("expected FilesReady, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
