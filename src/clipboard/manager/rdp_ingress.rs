//! RDP-ingress clipboard handlers (CLIPRDR -> orchestrator)
//!
//! Split out of `manager/mod.rs` (architecture audit M3). These `impl`
//! blocks contribute to the same `ClipboardOrchestrator` type; `use super::*`
//! inherits the parent module's imports and private-field access.

use std::{collections::HashMap, sync::Arc};

use lamco_clipboard_core::{
    ClipboardFormat, FormatConverter, TransferEngine,
    formats::{CF_DIB, CF_DIBV5},
    sanitize::{sanitize_text_for_linux, sanitize_text_for_windows},
};
use tokio::sync::RwLock;
use tracing::{debug, error, info, trace, warn};

use super::{
    ClipboardOrchestrator, ClipboardOrchestratorConfig, LocalOffer, PendingPortalRequests,
    ServerEventSender, SharedClipboardProvider,
};
use crate::clipboard::{
    FormatConverterExt,
    error::{ClipboardError, Result},
    sync::SyncManager,
};

/// Last provider read failure, its first occurrence, and how many identical
/// failures have followed it.
///
/// Clients retry a failed `FormatDataRequest` in a tight burst: a single broken
/// paste on GNOME 50.4 produced 64 requests about 10ms apart, and each one
/// logged a full ERROR with the same D-Bus message. Collapsing the repeats
/// keeps the one line that carries information visible in the log.
static READ_FAILURE_LOG: std::sync::Mutex<Option<(String, std::time::Instant, u32)>> =
    std::sync::Mutex::new(None);

/// Window within which an identical failure counts as a repeat of the burst
/// rather than a new event.
const READ_FAILURE_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

impl ClipboardOrchestrator {
    /// Handle RDP format list announcement
    #[expect(
        clippy::too_many_arguments,
        reason = "orchestrator handler with shared state refs"
    )]
    pub(super) async fn handle_rdp_format_list(
        formats: Vec<ClipboardFormat>,
        converter: &FormatConverter,
        sync_manager: &Arc<RwLock<SyncManager>>,
        clipboard_provider: &SharedClipboardProvider,
        current_rdp_formats: &Arc<RwLock<Vec<ClipboardFormat>>>,
        config: &ClipboardOrchestratorConfig,
        klipper_info: &Arc<RwLock<crate::clipboard::klipper::KlipperInfo>>,
        cooperation_coordinator: &Arc<
            RwLock<Option<crate::clipboard::KlipperCooperationCoordinator>>,
        >,
        local_advertised_formats: &Arc<RwLock<LocalOffer>>,
        remote_owns_selection: &Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        debug!("RDP format list received: {:?}", formats);

        // Registered format IDs vary per session, store for later lookup
        {
            let mut stored_formats = current_rdp_formats.write().await;
            stored_formats.clone_from(&formats);
            debug!(
                "Stored {} RDP formats for format ID lookup",
                stored_formats.len()
            );
        }

        {
            let coordinator_opt = cooperation_coordinator.read().await;
            if let Some(ref coordinator) = *coordinator_opt {
                coordinator.update_rdp_formats(formats.clone()).await;
                debug!(
                    "Updated cooperation coordinator with {} RDP formats",
                    formats.len()
                );
            }
        }

        let should_sync = {
            let mut mgr = sync_manager.write().await;
            mgr.handle_rdp_formats(formats.clone())
        };

        if !should_sync {
            debug!("Skipping RDP format list due to loop detection");
            return Ok(());
        }

        let mut mime_types = converter.rdp_to_mime_types(&formats)?;

        debug!("Converted to MIME types: {:?}", mime_types);

        if mime_types.is_empty() {
            debug!("Empty format list from RDP client (handshake only, no clipboard content)");
            return Ok(());
        }

        // The remote now owns the Linux selection: its formats are about to be
        // announced to the compositor, superseding whatever a local app last
        // offered. Drop the stale local advertisement so a later RdpReady
        // re-announce can't claim we still hold formats the live selection no
        // longer has — that mismatch made SelectionRead fail and mstsc
        // retry-loop. A fresh local copy repopulates this via handle_portal_formats.
        *local_advertised_formats.write().await = LocalOffer::default();

        if config.kde_syncselection_hint {
            let klipper_detected = {
                let info = klipper_info.read().await;
                info.detected && info.responsive
            };

            if klipper_detected {
                warn!("⚠️  EXPERIMENTAL: Adding x-kde-syncselection hint");
                warn!("   This tells Klipper to completely ignore our clipboard");
                warn!("   This MIME type is intended for Klipper's internal use only");

                const KDE_SYNCSELECTION: &str = "application/x-kde-syncselection";

                if !mime_types.contains(&KDE_SYNCSELECTION.to_string()) {
                    mime_types.push(KDE_SYNCSELECTION.to_string());
                    debug!("   Added {} to MIME types", KDE_SYNCSELECTION);
                }
            } else {
                debug!("kde_syncselection_hint enabled but Klipper not detected - skipping hint");
            }
        }

        debug!("Final MIME types for SetSelection: {:?}", mime_types);

        // Delayed rendering: announce format availability WITHOUT transferring data
        info!("┌─ SetSelection (RDP → Provider) ──────────────────────────────");
        info!(
            "│ Announcing {} MIME types: {:?}",
            mime_types.len(),
            mime_types
        );
        info!(
            "│ Echo protection window starts NOW ({}ms)",
            2000 // ECHO_PROTECTION_WINDOW_MS from sync.rs
        );
        info!("│ Any SelectionOwnerChanged within this window will be blocked");
        info!("└────────────────────────────────────────────────────────────────");

        // Announce via clipboard provider
        let provider_opt = clipboard_provider.read().await;
        if let Some(ref provider) = *provider_opt {
            provider
                .announce_formats(mime_types.clone())
                .await
                .map_err(|e| {
                    ClipboardError::PortalError(format!("Provider announce_formats failed: {e}"))
                })?;
            // We are the selection owner from here. A compositor will refuse to
            // let an owner read its own selection, so Linux→Windows requests
            // must be served from what the remote gave us until a local
            // application takes ownership back.
            remote_owns_selection.store(true, std::sync::atomic::Ordering::SeqCst);
            debug!(
                "RDP clipboard formats announced via {} provider",
                provider.name()
            );
        } else {
            // Before the desktop attaches there's no provider yet; after it, a session may have
            // none at all (the attach logs why, at WARN). Either way this copy goes nowhere.
            debug!("No clipboard provider: the client's copy doesn't reach the desktop");
        }

        Ok(())
    }

    /// Log a provider read failure, collapsing an identical retry burst.
    ///
    /// The first failure logs in full at ERROR. Identical failures inside the
    /// window drop to DEBUG, with a periodic WARN carrying the running count so
    /// the burst is still visible without repeating its text.
    fn log_read_failure(provider_name: &str, message: &str) {
        let mut last = READ_FAILURE_LOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let repeat = match last.as_mut() {
            Some((prev, first, count))
                if prev == message && first.elapsed() < READ_FAILURE_WINDOW =>
            {
                *count += 1;
                Some(*count)
            }
            _ => {
                *last = Some((message.to_owned(), std::time::Instant::now(), 1));
                None
            }
        };
        drop(last);

        match repeat {
            None => error!("Failed to read from {provider_name} provider: {message}"),
            Some(count) if count.is_multiple_of(32) => warn!(
                "Failed to read from {provider_name} provider: same failure {count} times in this burst"
            ),
            Some(_) => debug!("Failed to read from {provider_name} provider (repeat): {message}"),
        }
    }

    /// Handle RDP data request (Linux → Windows paste)
    #[expect(
        clippy::too_many_arguments,
        reason = "orchestrator handler with shared state refs"
    )]
    pub(super) async fn handle_rdp_data_request(
        format_id: u32,
        converter: &FormatConverter,
        _sync_manager: &Arc<RwLock<SyncManager>>,
        clipboard_provider: &SharedClipboardProvider,
        server_event_sender: &ServerEventSender,
        local_advertised_formats: &Arc<RwLock<LocalOffer>>,
        file_transfer_backend: &Arc<
            tokio::sync::RwLock<Box<dyn crate::clipboard::file_transfer::FileTransferBackend>>,
        >,
        cooperation_content_cache: &Arc<RwLock<Option<Vec<u8>>>>,
        transfer_data_cache: &Arc<RwLock<HashMap<String, Vec<u8>>>>,
        remote_owns_selection: &Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        info!(
            "RDP data request for format ID: {} (Linux → Windows paste)",
            format_id
        );

        // PRIORITY 1: Check cooperation content cache (from Klipper sync)
        // If we recently synced from Klipper, serve that content
        if let Some(cached_data) = cooperation_content_cache.read().await.as_ref() {
            // Check if format_id matches what we cached (CF_UNICODETEXT=13 or CF_TEXT=1)
            if format_id == 13 || format_id == 1 {
                info!(
                    "✅ Serving from cooperation cache: {} bytes (Klipper sync)",
                    cached_data.len()
                );

                let sender_opt = server_event_sender.read().await.clone();
                if let Some(sender) = sender_opt {
                    use ironrdp_cliprdr::{backend::ClipboardMessage, pdu::FormatDataResponse};
                    use ironrdp_pdu::IntoOwned;

                    let data_to_send = if format_id == 1 {
                        // CF_TEXT: client wants ANSI text, cache is UTF-16LE
                        let text = ironrdp_pdu::utils::from_utf16_bytes(cached_data);
                        let trimmed = text.trim_end_matches('\0');
                        let mut bytes = trimmed.as_bytes().to_vec();
                        bytes.push(0); // CF_TEXT null terminator
                        debug!(
                            "Converted cooperation cache UTF-16LE ({} bytes) to CF_TEXT ({} bytes)",
                            cached_data.len(),
                            bytes.len()
                        );
                        bytes
                    } else {
                        // CF_UNICODETEXT: cache is already UTF-16LE
                        cached_data.clone()
                    };

                    let response = FormatDataResponse::new_data(data_to_send.clone());
                    let owned_response = response.into_owned();

                    if sender
                        .send(ironrdp_server::ServerEvent::Clipboard(
                            ClipboardMessage::SendFormatData(owned_response),
                        ))
                        .is_ok()
                    {
                        info!(
                            "Sent {} bytes from cooperation cache to RDP client",
                            data_to_send.len()
                        );
                        return Ok(());
                    }
                } else {
                    warn!("ServerEvent sender not available");
                }
            }
        }

        // Normal path: read from Portal clipboard
        let advertised = local_advertised_formats.read().await;
        let format_name = advertised
            .formats
            .iter()
            .find(|f| f.id == format_id || (format_id == 0 && f.name.is_some()))
            .and_then(|f| f.name.clone());
        let offered_image = image_source_mime(&advertised.mime_types).map(str::to_owned);
        drop(advertised);

        if let Some(ref name) = format_name
            && name == "FileGroupDescriptorW"
        {
            debug!(
                "Windows requests FileGroupDescriptorW - sending file list from Linux clipboard"
            );
            return Self::handle_file_descriptor_request(
                clipboard_provider,
                server_event_sender,
                file_transfer_backend,
            )
            .await;
        }

        let mime_type = match converter.format_id_to_mime(format_id) {
            Ok(m) => m,
            Err(e) => {
                // Format ID 0 is not a valid standard clipboard format; some
                // KDE/KWin clients request it anyway. Benign, so debug not warn.
                if format_id == 0 {
                    debug!("Ignoring data request for format ID 0 (not a data format)");
                } else {
                    warn!("Unknown format ID {}: {:?}", format_id, e);
                }
                Self::send_format_data_error(server_event_sender).await;
                return Ok(());
            }
        };
        // CF_DIB/CF_DIBV5 map to image/png by default, but the local selection
        // may only offer JPEG or BMP; read what it actually has.
        let mime_type = match offered_image {
            Some(source) if format_id == CF_DIB || format_id == CF_DIBV5 => source,
            _ => mime_type,
        };
        debug!("Format {} maps to MIME: {}", format_id, mime_type);

        // Check the cache first, regardless of `remote_owns_selection`: if we
        // have a recent copy of exactly what's being asked for, serving it is
        // both faster and immune to that flag's own state-tracking races
        // (e.g. a SelectionOwnerChanged landing right as this request
        // arrives). This matters because asking the compositor to read back
        // a selection this session itself just gave it is not just
        // wasteful, it is refused: Mutter answers "Tried to read own
        // selection", and this session is the only source of truth for data
        // it cached itself either way.
        if let Some(data) = transfer_data_cache.read().await.get(&mime_type).cloned() {
            info!(
                "Serving {} bytes from the remote's own copy ({}): cached from a recent RDP copy",
                data.len(),
                mime_type
            );
            return Self::send_converted_format_data(
                format_id,
                &mime_type,
                data,
                converter,
                server_event_sender,
            )
            .await;
        }

        if remote_owns_selection.load(std::sync::atomic::Ordering::SeqCst) {
            // The selection is ours because the remote copied, and nothing
            // is cached for this exact format. Reading it back from the
            // compositor would just be refused the same way.
            debug!(
                "Client asked for {mime_type} back, but the selection is ours and nothing was cached for it"
            );
            Self::send_format_data_error(server_event_sender).await;
            return Ok(());
        }

        let portal_data = {
            let provider_opt = clipboard_provider.read().await;
            if let Some(ref provider) = *provider_opt {
                match provider.read_data(&mime_type).await {
                    Ok(data) => {
                        info!(
                            "Read {} bytes from {} provider ({})",
                            data.len(),
                            provider.name(),
                            mime_type
                        );
                        data
                    }
                    Err(e) => {
                        Self::log_read_failure(provider.name(), &format!("{e:#}"));
                        Self::send_format_data_error(server_event_sender).await;
                        return Ok(());
                    }
                }
            } else {
                warn!("No clipboard provider available for RDP data request");
                Self::send_format_data_error(server_event_sender).await;
                return Ok(());
            }
        };

        Self::send_converted_format_data(
            format_id,
            &mime_type,
            portal_data,
            converter,
            server_event_sender,
        )
        .await
    }

    /// Convert Linux clipboard bytes to the format the RDP client asked for and
    /// send them as a `FormatDataResponse`.
    ///
    /// Shared by the normal compositor-read path and the path that serves the
    /// remote its own content back when this session owns the selection.
    async fn send_converted_format_data(
        format_id: u32,
        mime_type: &str,
        portal_data: Vec<u8>,
        converter: &FormatConverter,
        server_event_sender: &ServerEventSender,
    ) -> Result<()> {
        let rdp_data = match convert_for_rdp(format_id, mime_type, portal_data, converter) {
            Ok(data) => data,
            Err(e) => {
                // The remote is waiting on this request; answer it rather
                // than leave it to time out.
                warn!("Cannot convert {mime_type} to RDP format {format_id}: {e}");
                Self::send_format_data_error(server_event_sender).await;
                return Ok(());
            }
        };

        let data_len = rdp_data.len();
        debug!("Converted to RDP format: {} bytes", data_len);

        let sender_opt = server_event_sender.read().await.clone();
        if let Some(sender) = sender_opt {
            use ironrdp_cliprdr::{backend::ClipboardMessage, pdu::FormatDataResponse};
            use ironrdp_pdu::IntoOwned;

            let response = FormatDataResponse::new_data(rdp_data);
            let owned_response = response.into_owned();

            match sender.send(ironrdp_server::ServerEvent::Clipboard(
                ClipboardMessage::SendFormatData(owned_response),
            )) {
                Err(e) => {
                    error!("Failed to send FormatDataResponse via ServerEvent: {:?}", e);
                }
                _ => {
                    info!(
                        "Sent {} bytes to RDP client for format {} (Linux → Windows)",
                        data_len, format_id
                    );
                }
            }
        } else {
            warn!("ServerEvent sender not available - cannot send clipboard data to RDP");
        }

        Ok(())
    }

    /// The remote's file list ([MS-RDPECLIP] 2.2.5.2), surfaced via IronRDP's
    /// `on_remote_file_list`, is the answer to our pending FileGroupDescriptorW
    /// request: IronRDP delivers it here, not as a FormatDataResponse. Stages
    /// the files and answers that request; returns whether it answered one.
    pub(super) async fn handle_rdp_remote_file_list(
        files: Vec<lamco_rdp_clipboard::RemoteFileMetadata>,
        clip_data_id: Option<u32>,
        clipboard_provider: &SharedClipboardProvider,
        pending_portal_requests: &PendingPortalRequests,
        file_transfer_backend: &Arc<
            tokio::sync::RwLock<Box<dyn crate::clipboard::file_transfer::FileTransferBackend>>,
        >,
        server_event_sender: &ServerEventSender,
        transfer_data_cache: &Arc<RwLock<HashMap<String, Vec<u8>>>>,
    ) -> Result<bool> {
        let Some(provider) = clipboard_provider.read().await.clone() else {
            return Ok(false);
        };
        if files.is_empty() {
            return Ok(false);
        }

        let request = {
            let mut pending = pending_portal_requests.write().await;
            let wants_files = pending.front().is_some_and(|(_, mime, _)| {
                mime == "text/uri-list" || mime == "x-special/gnome-copied-files"
            });
            if wants_files {
                pending.pop_front()
            } else {
                None
            }
        };
        let Some((serial, requested_mime, _)) = request else {
            return Ok(false);
        };

        use lamco_clipboard_core::sanitize::sanitize_filename_for_linux;

        use crate::clipboard::file_transfer::TransferFileDescriptor;

        let transfer_descriptors: Vec<TransferFileDescriptor> = files
            .iter()
            .enumerate()
            .map(|(idx, f)| TransferFileDescriptor {
                filename: sanitize_filename_for_linux(&f.name),
                size: f.size.unwrap_or(0),
                file_index: idx as u32,
                clip_data_id: clip_data_id.unwrap_or(1),
            })
            .collect();

        stage_remote_files(
            transfer_descriptors,
            serial,
            &requested_mime,
            Some(&provider),
            pending_portal_requests,
            file_transfer_backend,
            server_event_sender,
            transfer_data_cache,
        )
        .await?;
        Ok(true)
    }

    /// Handle FileGroupDescriptorW request from Windows (Linux → Windows file transfer)
    ///
    /// Reads file URIs from Portal clipboard and converts to Windows FILEDESCRIPTORW format.
    async fn handle_file_descriptor_request(
        clipboard_provider: &SharedClipboardProvider,
        server_event_sender: &ServerEventSender,
        file_transfer_backend: &Arc<
            tokio::sync::RwLock<Box<dyn crate::clipboard::file_transfer::FileTransferBackend>>,
        >,
    ) -> Result<()> {
        // Read file URIs: prefer x-special/gnome-copied-files, fall back to text/uri-list
        let uri_data = {
            let provider_opt = clipboard_provider.read().await;
            if let Some(ref provider) = *provider_opt {
                match provider.read_data("x-special/gnome-copied-files").await {
                    Ok(data) if !data.is_empty() => {
                        info!(
                            "Read {} bytes from {} provider (x-special/gnome-copied-files)",
                            data.len(),
                            provider.name()
                        );
                        data
                    }
                    _ => match provider.read_data("text/uri-list").await {
                        Ok(data) => {
                            info!(
                                "Read {} bytes from {} provider (text/uri-list)",
                                data.len(),
                                provider.name()
                            );
                            data
                        }
                        Err(e) => {
                            error!(
                                "Failed to read file URIs from {} provider: {:#}",
                                provider.name(),
                                e
                            );
                            Self::send_format_data_error(server_event_sender).await;
                            return Ok(());
                        }
                    },
                }
            } else {
                warn!("No clipboard provider available for file descriptor request");
                Self::send_format_data_error(server_event_sender).await;
                return Ok(());
            }
        };

        let crate::clipboard::file_transfer::ResolvedFileUris {
            paths: file_paths,
            dead_fuse,
        } = crate::clipboard::file_transfer::resolve_file_uris(&uri_data);
        if dead_fuse > 0 {
            debug!(
                "Dropped {dead_fuse} FUSE path(s) that are gone (another server instance, or already cleared)"
            );
        }

        for path in &file_paths {
            trace!("Found file: {:?}", path);
        }

        if file_paths.is_empty() {
            warn!("No valid file paths found in clipboard");
            Self::send_format_data_error(server_event_sender).await;
            return Ok(());
        }

        {
            use crate::clipboard::file_transfer::OutgoingFileInfo;

            let outgoing: Vec<OutgoingFileInfo> = file_paths
                .iter()
                .enumerate()
                .filter_map(|(idx, path)| {
                    std::fs::metadata(path).ok().map(|metadata| {
                        let filename = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("unknown")
                            .to_string();
                        OutgoingFileInfo {
                            list_index: idx as u32,
                            path: path.clone(),
                            size: metadata.len(),
                            filename,
                        }
                    })
                })
                .collect();

            let count = outgoing.len();
            let backend = file_transfer_backend.read().await;
            backend.set_outgoing_files(outgoing);
            info!("Stored {} outgoing files for transfer", count);
        }

        let descriptor_data = match lamco_rdp_clipboard::build_file_group_descriptor_w(&file_paths)
        {
            Ok(data) => {
                info!(
                    "Built FileGroupDescriptorW ({} bytes) for {} files",
                    data.len(),
                    file_paths.len()
                );
                data
            }
            Err(e) => {
                error!("Failed to build FileGroupDescriptorW: {:?}", e);
                Self::send_format_data_error(server_event_sender).await;
                return Ok(());
            }
        };

        let sender_opt = server_event_sender.read().await.clone();
        if let Some(sender) = sender_opt {
            use ironrdp_cliprdr::{backend::ClipboardMessage, pdu::FormatDataResponse};
            use ironrdp_pdu::IntoOwned;

            let response = FormatDataResponse::new_data(descriptor_data);
            let owned_response = response.into_owned();

            match sender.send(ironrdp_server::ServerEvent::Clipboard(
                ClipboardMessage::SendFormatData(owned_response),
            )) {
                Err(e) => {
                    error!("Failed to send FileGroupDescriptorW response: {:?}", e);
                }
                _ => {
                    debug!(" Sent FileGroupDescriptorW to Windows (Linux → Windows file transfer)");
                }
            }
        }

        Ok(())
    }

    /// Handle RDP data response (Windows → Linux paste completion)
    #[expect(
        clippy::too_many_arguments,
        reason = "orchestrator handler with shared state refs"
    )]
    #[expect(
        clippy::expect_used,
        reason = "provider existence verified by caller before this path"
    )]
    pub(super) async fn handle_rdp_data_response(
        data: Vec<u8>,
        converter: &FormatConverter,
        sync_manager: &Arc<RwLock<SyncManager>>,
        _transfer_engine: &TransferEngine,
        clipboard_provider: &SharedClipboardProvider,
        pending_portal_requests: &PendingPortalRequests,
        file_transfer_backend: &Arc<
            tokio::sync::RwLock<Box<dyn crate::clipboard::file_transfer::FileTransferBackend>>,
        >,
        server_event_sender: &ServerEventSender,
        transfer_data_cache: &Arc<RwLock<HashMap<String, Vec<u8>>>>,
    ) -> Result<()> {
        debug!("RDP data response received: {} bytes", data.len());

        let should_transfer = sync_manager.write().await.check_content(&data, true);
        if !should_transfer {
            debug!("Skipping RDP data due to content loop detection");
            return Ok(());
        }

        let provider_opt = clipboard_provider.read().await.clone();
        if provider_opt.is_none() {
            warn!("No clipboard provider available - cannot deliver clipboard data");
            return Ok(());
        }

        // Get FIRST pending request (FIFO order)
        // IronRDP doesn't correlate requests/responses, so we use FIFO queue
        let mut pending = pending_portal_requests.write().await;
        let request_opt = pending.pop_front();
        drop(pending);

        let (serial, requested_mime, _request_time) = match request_opt {
            Some(req) => req,
            None => {
                warn!("No pending request - FormatDataResponse arrived with no matching request");
                return Ok(());
            }
        };

        info!(
            "Matched FormatDataResponse to serial {} (FIFO queue)",
            serial
        );
        debug!(
            "Requested MIME: {}, received {} bytes from Windows",
            requested_mime,
            data.len()
        );

        // Special handling for file transfer formats
        if requested_mime == "text/uri-list" || requested_mime == "x-special/gnome-copied-files" {
            info!(
                "Received FileGroupDescriptorW data ({} bytes) - parsing file list",
                data.len()
            );

            match lamco_rdp_clipboard::FileDescriptor::parse_list(&data) {
                Ok(descriptors) => {
                    info!(
                        "Parsed {} file descriptor(s) from Windows",
                        descriptors.len()
                    );

                    for (idx, desc) in descriptors.iter().enumerate() {
                        info!(
                            "  File {}: {} ({} bytes)",
                            idx,
                            desc.name,
                            desc.size.unwrap_or(0)
                        );
                    }

                    use lamco_clipboard_core::sanitize::sanitize_filename_for_linux;

                    use crate::clipboard::file_transfer::TransferFileDescriptor;

                    let transfer_descriptors: Vec<TransferFileDescriptor> = descriptors
                        .iter()
                        .enumerate()
                        .map(|(idx, d)| TransferFileDescriptor {
                            filename: sanitize_filename_for_linux(&d.name),
                            size: d.size.unwrap_or(0),
                            file_index: idx as u32,
                            clip_data_id: 1,
                        })
                        .collect();

                    return stage_remote_files(
                        transfer_descriptors,
                        serial,
                        &requested_mime,
                        provider_opt.as_ref(),
                        pending_portal_requests,
                        file_transfer_backend,
                        server_event_sender,
                        transfer_data_cache,
                    )
                    .await;
                }
                Err(e) => {
                    error!("Failed to parse FileGroupDescriptorW: {:?}", e);
                    // Fall through to generic handling
                }
            }
        }

        let portal_data = if requested_mime.starts_with("image/png")
            || requested_mime.starts_with("image/jpeg")
            || requested_mime.starts_with("image/bmp")
            || requested_mime.starts_with("image/x-bmp")
        {
            client_image_as(&requested_mime, &data).map_err(|e| {
                error!("Converting the client's image to {requested_mime} failed: {e}");
                ClipboardError::Core(e)
            })?
        } else if requested_mime == "text/rtf" || requested_mime == "application/rtf" {
            // RTF is plain ASCII/Latin-1 text, NOT UTF-16
            // Windows CF_RTF sends raw RTF markup as bytes
            debug!(
                "RTF format detected ({} bytes) - passing through with line ending conversion",
                data.len()
            );

            // Convert to string (lossy for any invalid UTF-8, though RTF should be ASCII)
            let text = String::from_utf8_lossy(&data);

            // Sanitize for Linux: CRLF → LF, remove null bytes
            let sanitized = sanitize_text_for_linux(&text);
            let rtf_bytes = sanitized.as_bytes().to_vec();

            debug!(
                "RTF: {} raw bytes → {} bytes after line ending conversion",
                data.len(),
                rtf_bytes.len()
            );
            if !rtf_bytes.is_empty() {
                let preview_len = rtf_bytes.len().min(80);
                debug!(
                    "RTF preview: {:?}",
                    String::from_utf8_lossy(&rtf_bytes[..preview_len])
                );
            }
            rtf_bytes
        } else if requested_mime.starts_with("text/html") {
            // CF_HTML ("HTML Format") is UTF-8 text with an ASCII offset header
            // (StartFragment/EndFragment byte offsets into the same payload),
            // not UTF-16 — decoding it as CF_UNICODETEXT produces mojibake.
            match converter.cf_html_to_html(&data) {
                Ok(html) => {
                    let sanitized = sanitize_text_for_linux(&html);
                    let utf8_bytes = sanitized.as_bytes().to_vec();
                    debug!(
                        "Decoded CF_HTML: {} bytes → {} UTF-8 bytes with LF line endings",
                        data.len(),
                        utf8_bytes.len()
                    );
                    utf8_bytes
                }
                Err(e) => {
                    warn!("Failed to decode CF_HTML, passing through raw bytes: {e}");
                    data
                }
            }
        } else if requested_mime.starts_with("text/plain") && data.len() >= 2 {
            // text/plain from Windows is UTF-16LE (CF_UNICODETEXT).
            // MIME may have charset suffix like "text/plain;charset=utf-8"
            // Convert UTF-16LE to UTF-8 with line ending conversion
            let utf16_data: Vec<u16> = data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                .take_while(|&c| c != 0) // Stop at null terminator
                .collect();

            // Use lossy conversion to handle malformed UTF-16
            // This handles invalid surrogates and replaces them with U+FFFD
            let text = String::from_utf16_lossy(&utf16_data);

            // Sanitize for Linux: CRLF → LF, remove null bytes
            let sanitized = sanitize_text_for_linux(&text);
            let utf8_bytes = sanitized.as_bytes().to_vec();

            debug!(
                "Converted UTF-16 to UTF-8: {} UTF-16 chars ({} bytes) → {} UTF-8 bytes with LF line endings",
                utf16_data.len(),
                data.len(),
                utf8_bytes.len()
            );
            if !sanitized.is_empty() {
                debug!("Text preview: {:?}", char_preview(&sanitized, 50));
            }
            utf8_bytes
        } else {
            // Unknown format or too small - pass through
            debug!(
                "Unknown format or small data, using raw {} bytes",
                data.len()
            );
            data
        };

        // Deliver converted data via clipboard provider
        let provider = provider_opt.as_ref().expect("provider checked above");

        match provider
            .complete_transfer(serial, &requested_mime, portal_data.clone(), true)
            .await
        {
            Ok(()) => {
                info!(
                    "Clipboard data delivered via {} provider (serial {})",
                    provider.name(),
                    serial
                );

                // Cache the delivered data so subsequent SelectionTransfer requests
                // for the same MIME type can be served without re-fetching from RDP client
                transfer_data_cache
                    .write()
                    .await
                    .insert(requested_mime.clone(), portal_data);

                if provider.wants_every_offered_format() {
                    return Ok(());
                }

                // Cancel unfulfilled requests (apps send multiple MIME requests per paste)
                let mut pending = pending_portal_requests.write().await;
                let unfulfilled: Vec<(u32, String)> = pending
                    .iter()
                    .filter(|(s, _, _)| *s != serial)
                    .map(|(s, m, _)| (*s, m.clone()))
                    .collect();
                pending.clear();
                drop(pending);

                for (unfulfilled_serial, mime) in &unfulfilled {
                    if let Err(e) = provider
                        .complete_transfer(*unfulfilled_serial, mime, vec![], false)
                        .await
                    {
                        warn!("Failed to cancel serial {}: {}", unfulfilled_serial, e);
                    }
                }
            }
            Err(e) => {
                error!("Failed to deliver clipboard data via provider: {:#}", e);
                pending_portal_requests
                    .write()
                    .await
                    .retain(|(s, _, _)| *s != serial);
            }
        }

        Ok(())
    }

    /// Provider-based data response handler
    ///
    /// Called when clipboard_provider is set but legacy Portal is unavailable.
    /// Mirrors the logic of handle_rdp_data_response but uses the provider's
    /// complete_transfer() API instead of Portal's write_selection_data/selection_write_done.
    /// Handle RDP data error (must notify clipboard provider to prevent retry crash)
    ///
    /// This is called when the RDP client responds with FormatDataResponse(error=true),
    /// which is normal protocol behavior when the client doesn't have the requested format.
    /// Per MS-RDPECLIP, this is expected and not an error condition.
    pub(super) async fn handle_rdp_data_error(
        clipboard_provider: &SharedClipboardProvider,
        pending_portal_requests: &PendingPortalRequests,
    ) -> Result<()> {
        debug!("RDP FormatDataResponse: format not available, notifying clipboard backend");

        let pending = pending_portal_requests.read().await;
        let entries: Vec<(u32, String)> = pending.iter().map(|(s, m, _)| (*s, m.clone())).collect();
        drop(pending);

        match *clipboard_provider.read().await {
            Some(ref provider) => {
                for (serial, mime_type) in &entries {
                    debug!(
                        "Notifying {} provider of transfer failure (serial {})",
                        provider.name(),
                        serial
                    );
                    if let Err(e) = provider
                        .complete_transfer(*serial, mime_type, vec![], false)
                        .await
                    {
                        // A client that answers after the compositor gave up on
                        // the transfer (a refused 1 MB paste can take 20 s) finds
                        // the serial already gone. Mutter only says so in the
                        // D-Bus error text; nothing is left to fail.
                        let e = format!("{e:#}");
                        if e.contains("doesn't match any transfer request") {
                            debug!("Transfer {serial} already abandoned by the compositor: {e}");
                        } else {
                            warn!("Failed to notify provider of transfer failure: {e}");
                        }
                    }
                }
            }
            _ => {
                warn!("No clipboard provider available to notify of transfer failure");
            }
        }

        pending_portal_requests.write().await.clear();
        Ok(())
    }
}

/// Truncate `s` to its first `max_chars` Unicode scalar values for a debug-log preview.
///
/// Must truncate by char count, not byte offset: pasted text routinely contains
/// multi-byte UTF-8 (accented letters, curly quotes, em-dashes from Windows-side
/// autocorrect). A fixed byte-offset slice (`&s[..N]`) panics with "byte index N
/// is not a char boundary" whenever that offset lands mid-character. That panic
/// previously killed the clipboard event-processor task outright (bare
/// `tokio::spawn`, no panic hook, no stored `JoinHandle`), permanently breaking
/// clipboard for the rest of the session: the task's `event_rx` was dropped, so
/// every later provider event forwarded into it failed with "channel closed".
fn char_preview(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// The richest image type the local selection offers, for a CF_DIB/CF_DIBV5
/// request. `None` when it offers no image type we can convert.
fn image_source_mime(offered: &[String]) -> Option<&str> {
    const PREFERENCE: [&str; 5] = [
        "image/png",
        "image/jpeg",
        "image/bmp",
        "image/x-bmp",
        "image/gif",
    ];
    PREFERENCE
        .into_iter()
        .find_map(|wanted| offered.iter().find(|m| m.as_str() == wanted))
        .map(String::as_str)
}

/// Convert Linux clipboard bytes to the RDP format the remote asked for.
fn convert_for_rdp(
    format_id: u32,
    mime_type: &str,
    portal_data: Vec<u8>,
    converter: &FormatConverter,
) -> Result<Vec<u8>> {
    let rdp_data = if mime_type.starts_with("text/html") {
        // "HTML Format" is a registered format with a session-assigned id,
        // so match on the MIME. Clients parse the CF_HTML header offsets
        // and reject bare HTML.
        wrap_cf_html(converter, portal_data)?
    } else if format_id == 13 {
        // CF_UNICODETEXT - Convert UTF-8 to UTF-16LE with line ending conversion
        let text = String::from_utf8_lossy(&portal_data);
        // Sanitize text for Windows: LF → CRLF, remove null bytes
        let sanitized = sanitize_text_for_windows(&text);
        let utf16: Vec<u16> = sanitized.encode_utf16().collect();
        let mut bytes = Vec::with_capacity(utf16.len() * 2 + 2);
        for c in utf16 {
            bytes.extend_from_slice(&c.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 0]); // Null terminator
        debug!(
            "Converted UTF-8 ({} bytes) to UTF-16LE ({} bytes) with CRLF line endings",
            portal_data.len(),
            bytes.len()
        );
        bytes
    } else if format_id == 8 {
        // CF_DIB - Windows wants DIB, Portal has image format
        if mime_type.starts_with("image/png") {
            trace!(" Converting PNG to DIB for Windows");
            lamco_clipboard_core::image::png_to_dib(&portal_data).map_err(ClipboardError::Core)?
        } else if mime_type.starts_with("image/jpeg") {
            trace!(" Converting JPEG to DIB for Windows");
            lamco_clipboard_core::image::jpeg_to_dib(&portal_data).map_err(ClipboardError::Core)?
        } else if mime_type.starts_with("image/bmp") || mime_type.starts_with("image/x-bmp") {
            trace!(" Converting BMP to DIB for Windows");
            lamco_clipboard_core::image::bmp_to_dib(&portal_data).map_err(ClipboardError::Core)?
        } else {
            debug!("Image MIME {mime_type} has no dedicated DIB path, detecting from content");
            lamco_clipboard_core::image::any_to_dib(&portal_data).map_err(ClipboardError::Core)?
        }
    } else if format_id == 17 {
        // CF_DIBV5 - Windows wants DIBV5 with alpha channel support
        if mime_type.starts_with("image/png") {
            trace!(" Converting PNG to DIBV5 for Windows (with alpha)");
            lamco_clipboard_core::image::png_to_dibv5(&portal_data).map_err(ClipboardError::Core)?
        } else if mime_type.starts_with("image/jpeg") {
            trace!(" Converting JPEG to DIBV5 for Windows");
            lamco_clipboard_core::image::jpeg_to_dibv5(&portal_data)
                .map_err(ClipboardError::Core)?
        } else {
            debug!("Image MIME {mime_type} has no dedicated DIBV5 path, detecting from content");
            lamco_clipboard_core::image::any_to_dibv5(&portal_data).map_err(ClipboardError::Core)?
        }
    } else if format_id == 0xD011 {
        // CF_PNG - Windows wants PNG
        if mime_type.starts_with("image/png") {
            debug!("PNG to PNG - pass through");
            portal_data
        } else {
            debug!("Unsupported conversion to PNG from {}", mime_type);
            portal_data
        }
    } else {
        debug!(
            "Format {} - pass through {} bytes",
            format_id,
            portal_data.len()
        );
        portal_data
    };
    Ok(rdp_data)
}

/// Wraps Linux `text/html` in the CF_HTML header Windows clipboard readers
/// expect. Data that already carries the header passes through unchanged.
fn wrap_cf_html(converter: &FormatConverter, html: Vec<u8>) -> Result<Vec<u8>> {
    if html.starts_with(b"Version:") {
        return Ok(html);
    }
    let text = String::from_utf8_lossy(&html);
    converter
        .html_to_cf_html(&text)
        .map_err(ClipboardError::Core)
}

#[cfg(test)]
mod char_preview_tests {
    use super::char_preview;

    #[test]
    fn truncates_by_char_count() {
        assert_eq!(char_preview("hello world", 5), "hello");
    }

    #[test]
    fn shorter_than_limit_is_returned_whole() {
        assert_eq!(char_preview("hi", 50), "hi");
    }

    #[test]
    fn multibyte_char_straddling_the_old_byte_offset_does_not_panic() {
        // 49 ASCII bytes, then a 3-byte char (an em-dash) whose byte range is
        // 49..52 -- straddling the old fixed byte-offset-50 slice exactly the
        // way live Windows-clipboard text did. The old `&s[..s.len().min(50)]`
        // panicked here with "byte index 50 is not a char boundary".
        let s = format!("{}—{}", "a".repeat(49), "more text after the dash");
        let preview = char_preview(&s, 50);
        assert_eq!(preview.chars().count(), 50);
        assert!(preview.starts_with(&"a".repeat(49)));
    }
}

#[cfg(test)]
mod cf_html_tests {
    use lamco_clipboard_core::FormatConverter;

    use super::wrap_cf_html;

    #[test]
    fn bare_html_gets_a_header_whose_fragment_is_the_original() {
        let converter = FormatConverter::new();
        let html = b"<b>MARK</b> text".to_vec();
        let wrapped = wrap_cf_html(&converter, html.clone()).unwrap();
        assert!(wrapped.starts_with(b"Version:0.9\r\nStartHTML:"));
        let fragment = converter.cf_html_to_html(&wrapped).unwrap();
        assert_eq!(fragment.as_bytes(), html.as_slice());
    }

    #[test]
    fn existing_cf_html_is_not_wrapped_twice() {
        let converter = FormatConverter::new();
        let once = converter.html_to_cf_html("<i>x</i>").unwrap();
        assert_eq!(wrap_cf_html(&converter, once.clone()).unwrap(), once);
    }
}

/// Answer a paste of the client's files with their local paths, and every
/// other pending file-MIME request with the same data.
///
/// GNOME announces both text/uri-list and x-special/gnome-copied-files and its
/// clipboard-manager poll loop fires SelectionTransfers that race the user's
/// actual paste. Answering only the serial that triggered the RDP fetch left
/// the paste's serial unanswered, so Files pasted nothing. Both variants are
/// cached for GNOME's later requests. The FUSE backend's paths come straight
/// from `prepare_files`; the staging backend's come with its FilesReady event
/// once the files are downloaded.
pub(super) async fn answer_file_paste(
    paths: &[std::path::PathBuf],
    serial: u32,
    requested_mime: &str,
    provider_opt: Option<&Arc<dyn crate::clipboard::provider::ClipboardProvider>>,
    pending_portal_requests: &PendingPortalRequests,
    transfer_data_cache: &Arc<RwLock<HashMap<String, Vec<u8>>>>,
) -> Result<()> {
    use crate::clipboard::file_transfer::{
        generate_gnome_copied_files_content, generate_uri_list_content,
    };
    let gnome_bytes = generate_gnome_copied_files_content(paths).into_bytes();
    let urilist_bytes = generate_uri_list_content(paths).into_bytes();
    let content_for = |mime: &str| match mime {
        "text/uri-list" => Some(urilist_bytes.clone()),
        "x-special/gnome-copied-files" => Some(gnome_bytes.clone()),
        _ => None,
    };

    if let Some(provider) = provider_opt {
        let first = content_for(requested_mime).unwrap_or_else(|| gnome_bytes.clone());
        provider
            .complete_transfer(serial, requested_mime, first, true)
            .await?;

        let others: Vec<(u32, String)> = {
            let mut pending = pending_portal_requests.write().await;
            let drained = pending
                .iter()
                .filter(|(s, _, _)| *s != serial)
                .map(|(s, m, _)| (*s, m.clone()))
                .collect();
            pending.clear();
            drained
        };
        for (other_serial, other_mime) in others {
            let result = match content_for(&other_mime) {
                Some(bytes) => {
                    provider
                        .complete_transfer(other_serial, &other_mime, bytes, true)
                        .await
                }
                None => {
                    provider
                        .complete_transfer(other_serial, &other_mime, vec![], false)
                        .await
                }
            };
            if let Err(e) = result {
                warn!("Failed to answer pending serial {other_serial}: {e}");
            }
        }
    }

    let mut cache = transfer_data_cache.write().await;
    cache.insert("x-special/gnome-copied-files".to_string(), gnome_bytes);
    cache.insert("text/uri-list".to_string(), urilist_bytes);
    Ok(())
}

/// Stage a remote file list for local paste (FUSE or staging backend) and
/// answer every pending file-MIME request from it.
#[expect(
    clippy::too_many_arguments,
    reason = "orchestrator dispatches with shared state refs"
)]
async fn stage_remote_files(
    transfer_descriptors: Vec<crate::clipboard::file_transfer::TransferFileDescriptor>,
    serial: u32,
    requested_mime: &str,
    provider_opt: Option<&Arc<dyn crate::clipboard::provider::ClipboardProvider>>,
    pending_portal_requests: &PendingPortalRequests,
    file_transfer_backend: &Arc<
        tokio::sync::RwLock<Box<dyn crate::clipboard::file_transfer::FileTransferBackend>>,
    >,
    server_event_sender: &ServerEventSender,
    transfer_data_cache: &Arc<RwLock<HashMap<String, Vec<u8>>>>,
) -> Result<()> {
    use crate::clipboard::file_transfer::PrepareResult;

    let sender = match server_event_sender.read().await.as_ref() {
        Some(s) => s.clone(),
        None => {
            error!("ServerEvent sender not available");
            if let Some(provider) = provider_opt {
                let _ = provider
                    .complete_transfer(serial, requested_mime, vec![], false)
                    .await;
            }
            return Ok(());
        }
    };

    let backend = file_transfer_backend.read().await;
    match backend
        .prepare_files(&transfer_descriptors, serial, &sender)
        .await?
    {
        PrepareResult::Ready(paths) => {
            answer_file_paste(
                &paths,
                serial,
                requested_mime,
                provider_opt,
                pending_portal_requests,
                transfer_data_cache,
            )
            .await?;
        }
        PrepareResult::Pending => {
            // The staging backend downloads in the background and reports the
            // result as a FileTransfer event, which answers this paste; it needs
            // the MIME type the paste asked for to do so.
            backend.note_requested_mime(serial, requested_mime);
        }
        PrepareResult::Failed(reason) => {
            error!("File transfer backend failed: {}", reason);
            if let Some(provider) = provider_opt {
                let _ = provider
                    .complete_transfer(serial, requested_mime, vec![], false)
                    .await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod image_source_tests {
    use super::image_source_mime;

    fn offer(types: &[&str]) -> Vec<String> {
        types.iter().map(|t| (*t).to_string()).collect()
    }

    #[test]
    fn prefers_png_when_several_image_types_are_offered() {
        let offered = offer(&["text/plain", "image/jpeg", "image/png"]);
        assert_eq!(image_source_mime(&offered), Some("image/png"));
    }

    #[test]
    fn jpeg_only_selection_is_read_as_jpeg() {
        assert_eq!(
            image_source_mime(&offer(&["image/jpeg"])),
            Some("image/jpeg")
        );
    }

    #[test]
    fn bmp_only_selection_is_read_as_bmp() {
        assert_eq!(image_source_mime(&offer(&["image/bmp"])), Some("image/bmp"));
    }

    #[test]
    fn no_image_type_offered() {
        assert_eq!(
            image_source_mime(&offer(&["text/plain", "image/webp"])),
            None
        );
    }
}

/// The image a client sent for a paste, in the form the desktop asked for.
///
/// A client answers with a device-independent bitmap (CF_DIB or CF_DIBV5) or, where it
/// registered "image/png" or "image/jpeg" as formats of its own (FreeRDP and Remmina do), with
/// the encoded file itself. Which of them arrived is read from the data: Taking a JPEG file
/// for a bitmap because JPEG was asked for failed with "DIB header larger than data" (GitHub
/// issue #85).
///
/// Only a 124-byte header goes to the DIBV5 parser. Every other size is a plain bitmap header
/// with fields added after the first 40 bytes (Remmina sends the 108-byte BITMAPV4HEADER), which
/// the DIB parser reads and the DIBV5 parser refused.
fn client_image_as(
    requested_mime: &str,
    data: &[u8],
) -> std::result::Result<Vec<u8>, lamco_clipboard_core::ClipboardError> {
    use lamco_clipboard_core::image as bitmap;

    const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    const JPEG_SIGNATURE: &[u8] = &[0xFF, 0xD8, 0xFF];
    const DIBV5_HEADER_SIZE: u32 = 124;

    let wants_png = requested_mime.starts_with("image/png");
    let wants_jpeg = requested_mime.starts_with("image/jpeg");
    let sent_png = data.starts_with(PNG_SIGNATURE);
    let sent_jpeg = data.starts_with(JPEG_SIGNATURE);

    if (sent_png && wants_png) || (sent_jpeg && wants_jpeg) {
        return Ok(data.to_vec());
    }
    if sent_png || sent_jpeg {
        let dib = bitmap::any_to_dib(data)?;
        return if wants_png {
            bitmap::dib_to_png(&dib)
        } else if wants_jpeg {
            bitmap::dib_to_jpeg(&dib)
        } else {
            bitmap::dib_to_bmp(&dib)
        };
    }

    let Some(header_size) = data.first_chunk::<4>().map(|b| u32::from_le_bytes(*b)) else {
        return Err(lamco_clipboard_core::ClipboardError::ImageDecode(
            "Data too small for bitmap".to_string(),
        ));
    };
    match (wants_png, wants_jpeg, header_size) {
        (true, _, DIBV5_HEADER_SIZE) => bitmap::dibv5_to_png(data),
        (true, _, _) => bitmap::dib_to_png(data),
        (_, true, DIBV5_HEADER_SIZE) => bitmap::dibv5_to_jpeg(data),
        (_, true, _) => bitmap::dib_to_jpeg(data),
        _ => bitmap::dib_to_bmp(data),
    }
}

#[cfg(test)]
mod client_image_tests {
    use super::client_image_as;

    const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn two_by_two_png() -> Vec<u8> {
        let pixels = image::RgbaImage::from_fn(2, 2, |x, y| {
            image::Rgba([(x * 200) as u8, (y * 200) as u8, 40, 255])
        });
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(pixels)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode test PNG");
        png
    }

    /// A bitmap as Remmina sends it: the 40-byte header's fields, then 68 more header bytes.
    fn dib_with_v4_header() -> Vec<u8> {
        let dib = lamco_clipboard_core::image::png_to_dib(&two_by_two_png()).expect("PNG to DIB");
        assert_eq!(u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]), 40);
        let mut v4 = Vec::with_capacity(dib.len() + 68);
        v4.extend_from_slice(&108u32.to_le_bytes());
        v4.extend_from_slice(&dib[4..40]);
        v4.extend_from_slice(&[0u8; 68]);
        v4.extend_from_slice(&dib[40..]);
        v4
    }

    #[test]
    fn a_bitmap_with_a_108_byte_header_becomes_a_png() {
        let png = client_image_as("image/png", &dib_with_v4_header()).expect("V4 DIB to PNG");
        assert!(png.starts_with(PNG_SIGNATURE));
        let decoded = image::load_from_memory(&png).expect("decode").to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.get_pixel(1, 1).0[..3], [200, 200, 40]);
    }

    #[test]
    fn a_png_file_asked_for_as_png_is_passed_on_unchanged() {
        let png = two_by_two_png();
        assert_eq!(client_image_as("image/png", &png).expect("pass on"), png);
    }

    #[test]
    fn a_jpeg_file_asked_for_as_jpeg_is_not_taken_for_a_bitmap() {
        let jpeg = client_image_as("image/jpeg", &two_by_two_png()).expect("PNG to JPEG");
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
        assert_eq!(client_image_as("image/jpeg", &jpeg).expect("pass on"), jpeg);
    }

    #[test]
    fn fewer_than_four_bytes_is_an_error_not_a_panic() {
        assert!(client_image_as("image/png", &[40, 0]).is_err());
    }
}
