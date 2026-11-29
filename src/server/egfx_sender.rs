//! EGFX Frame Sender
//!
//! Handles sending H.264 encoded frames through the EGFX channel.
//!
//! # Architecture
//!
//! This module bridges the H.264 encoder output to the IronRDP EGFX pipeline:
//!
//! ```text
//! H.264 NAL data (from Avc420Encoder)
//!        │
//!        ├─► EgfxFrameSender
//!        │     ├─► send_avc420_frame() on GraphicsPipelineServer
//!        │     ├─► drain_output() → Vec<DvcMessage>
//!        │     ├─► encode_dvc_messages() → Vec<SvcMessage>
//!        │     │
//!        │     ▼
//!        │   ServerEvent::Egfx(SendMessages)
//!        │     │
//!        ▼     ▼
//! IronRDP Server event loop → Wire → RDP Client
//! ```
//!
//! # API Boundaries
//!
//! This module uses IronRDP types internally but exposes a clean API.
//! The display handler doesn't need to know about EGFX protocol details.

use std::sync::Arc;

// IronRDP types - used internally only
use ironrdp_dvc::encode_dvc_messages;
use ironrdp_egfx::{
    pdu::{Avc420Region, Encoding},
    server::{Avc444Tile, FrameSubmissionError, MixedTilePayload},
};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_server::{EgfxServerMessage, GfxServerHandle, ServerEvent};
use ironrdp_svc::ChannelFlags;
use tokio::sync::mpsc;
use tracing::trace;

use crate::{
    damage::DamageRegion,
    multicodec::{LosslessTile, TileRect},
    server::gfx_factory::SharedHandlerState,
};

/// Result type for frame sending operations
pub(super) type SendResult<T> = Result<T, SendError>;

/// Errors that can occur when sending frames
#[derive(Debug)]
pub enum SendError {
    /// EGFX channel not ready (capability negotiation incomplete)
    NotReady,
    /// AVC420 codec not supported by client
    Avc420NotSupported,
    /// AVC444 codec not supported by client (V10+ required)
    Avc444NotSupported,
    /// No primary surface available
    NoSurface,
    /// Frame dropped because the client's acknowledgement window is full
    Backpressure,
    /// The frame broke an EGFX framing rule; resubmitting it will not help
    InvalidFrame,
    /// Server event channel closed
    ChannelClosed,
    /// DVC message encoding failed
    EncodingFailed(String),
    /// Lock acquisition failed
    LockFailed,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::NotReady => write!(f, "EGFX channel not ready"),
            SendError::Avc420NotSupported => write!(f, "AVC420 not supported by client"),
            SendError::Avc444NotSupported => write!(f, "AVC444 not supported by client"),
            SendError::NoSurface => write!(f, "No primary surface available"),
            SendError::Backpressure => write!(f, "Frame dropped due to backpressure"),
            SendError::InvalidFrame => write!(f, "Frame does not satisfy the EGFX framing rules"),
            SendError::ChannelClosed => write!(f, "Server event channel closed"),
            SendError::EncodingFailed(e) => write!(f, "DVC encoding failed: {e}"),
            SendError::LockFailed => write!(f, "Failed to acquire lock"),
        }
    }
}

impl std::error::Error for SendError {}

impl From<FrameSubmissionError> for SendError {
    fn from(error: FrameSubmissionError) -> Self {
        match error {
            FrameSubmissionError::NotReady => SendError::NotReady,
            FrameSubmissionError::Avc420Unsupported => SendError::Avc420NotSupported,
            FrameSubmissionError::Avc444Unsupported => SendError::Avc444NotSupported,
            FrameSubmissionError::Backpressured { .. } => SendError::Backpressure,
            FrameSubmissionError::UnknownSurface { .. } => SendError::NoSurface,
            FrameSubmissionError::InvalidFrame => SendError::InvalidFrame,
            // The enum is non_exhaustive; a rejection added upstream later is a
            // framing problem until this mapping learns it.
            _ => SendError::InvalidFrame,
        }
    }
}

/// EGFX Frame Sender
///
/// Sends H.264 encoded frames through the EGFX channel to RDP clients.
/// Supports both AVC420 and AVC444 codecs.
///
/// # Channel ID
///
/// The DVC channel_id is now stored in `GraphicsPipelineServer` and queried
/// at frame send time via `GfxServerHandle`. This eliminates the need for
/// external channel_id propagation.
///
/// # Codec Support
///
/// - **AVC420**: Single H.264 stream with 4:2:0 chroma (standard)
/// - **AVC444**: Dual H.264 streams with 4:4:4 chroma (premium)
///
/// # Usage
///
/// ```ignore
/// let sender = EgfxFrameSender::new(gfx_handle, handler_state, event_tx);
///
/// // Check if ready before sending
/// if sender.is_ready() {
///     // For AVC420
///     sender.send_frame_with_regions(&h264_data, width, height, &damage, timestamp_ms).await?;
///
///     // For AVC444 (the auxiliary stream may be omitted)
///     sender
///         .send_avc444_frame_with_regions(&stream1, Some(&stream2), width, height, &damage, timestamp_ms)
///         .await?;
/// }
/// ```
pub struct EgfxFrameSender {
    /// Handle to the GraphicsPipelineServer for sending frames
    /// Also used to query channel_id via server.channel_id()
    gfx_server: GfxServerHandle,

    /// Handler state for checking readiness (codec support, surface availability)
    handler_state: Arc<SharedHandlerState>,

    /// Fixed surface ID for a non-primary monitor (see `new_for_surface`).
    /// `None` for the original single/primary-surface behavior, which reads
    /// `handler_state.primary_surface_id` instead -- `on_surface_created`
    /// only ever latches the *first* surface it sees per connection, so that
    /// field reliably names the primary monitor's surface even when later
    /// monitors' surfaces are created afterward.
    surface_id_override: Option<u16>,

    /// Channel for sending server events (unbounded for backpressure-free EGFX)
    event_tx: mpsc::UnboundedSender<ServerEvent>,

    /// Frame counter for debugging
    frame_count: std::sync::atomic::AtomicU64,

    /// Current QP for encoding (set by EncodingAdaptation, default 22)
    current_qp: std::sync::atomic::AtomicU32,
}

impl EgfxFrameSender {
    pub fn new(
        gfx_server: GfxServerHandle,
        handler_state: Arc<SharedHandlerState>,
        event_tx: mpsc::UnboundedSender<ServerEvent>,
    ) -> Self {
        Self {
            gfx_server,
            handler_state,
            surface_id_override: None,
            event_tx,
            frame_count: std::sync::atomic::AtomicU64::new(0),
            current_qp: std::sync::atomic::AtomicU32::new(22),
        }
    }

    /// Create a sender bound to a specific, already-created surface rather
    /// than the connection's implicit primary surface.
    ///
    /// Used for every monitor beyond the first in a multi-monitor session:
    /// `handler_state.primary_surface_id` only ever names one surface, so a
    /// second independent surface needs its ID supplied directly instead of
    /// relying on that shared field.
    pub fn new_for_surface(
        gfx_server: GfxServerHandle,
        handler_state: Arc<SharedHandlerState>,
        event_tx: mpsc::UnboundedSender<ServerEvent>,
        surface_id: u16,
    ) -> Self {
        Self {
            gfx_server,
            handler_state,
            surface_id_override: Some(surface_id),
            event_tx,
            frame_count: std::sync::atomic::AtomicU64::new(0),
            current_qp: std::sync::atomic::AtomicU32::new(22),
        }
    }

    /// Resolve which surface this sender writes to: the fixed override if
    /// one was supplied, otherwise the connection's primary surface.
    fn surface_id(&self) -> SendResult<u16> {
        use std::sync::atomic::Ordering::Acquire;

        if let Some(id) = self.surface_id_override {
            return Ok(id);
        }
        if self.handler_state.has_surface.load(Acquire) {
            Ok(self.handler_state.primary_surface_id.load(Acquire))
        } else {
            Err(SendError::NoSurface)
        }
    }

    /// Set the current QP for encoding (called by EncodingAdaptation)
    pub fn set_qp(&self, qp: u32) {
        self.current_qp
            .store(qp, std::sync::atomic::Ordering::Relaxed);
    }

    /// Get the current QP
    fn qp(&self) -> u8 {
        self.current_qp.load(std::sync::atomic::Ordering::Relaxed) as u8
    }

    /// Check if EGFX is ready and AVC420 is supported
    pub fn is_ready(&self) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        self.handler_state.is_ready.load(Acquire)
            && self.handler_state.client_supports_avc420.load(Acquire)
    }

    /// Check if only EGFX is ready (regardless of codec)
    pub fn is_egfx_ready(&self) -> bool {
        self.handler_state
            .is_ready
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Would the next `send_*_frame_with_regions` call be rejected as
    /// backpressure right now?
    ///
    /// Callers MUST check this before encoding, not just before sending: the
    /// H.264 encoder's own reference/prediction state advances the moment it
    /// encodes a frame, regardless of whether that frame is ever delivered.
    /// Encoding a frame and then discarding it here on `SendError::Backpressure`
    /// leaves the client's decoder predicting against a reference picture it
    /// never received, corrupting every subsequent P-frame until the next IDR
    /// happens to land. Skipping the encode entirely when this returns `true`
    /// keeps the encoder's reference chain exactly in sync with what the
    /// client actually has.
    pub fn is_backpressured(&self) -> bool {
        self.gfx_server
            .lock()
            .is_ok_and(|server| server.should_backpressure())
    }

    /// Get this sender's surface ID
    pub fn primary_surface_id(&self) -> Option<u16> {
        self.surface_id().ok()
    }

    /// Check if AVC444 is supported by the client
    ///
    /// AVC444 requires V10+ EGFX capabilities. The handler negotiates this
    /// during the capability exchange and sets `is_avc444_enabled` in the
    /// shared state. Platform quirks (force_avc420_only) may suppress AVC444
    /// even when the client supports it.
    pub fn is_avc444_supported(&self) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        self.handler_state.is_ready.load(Acquire)
            && self.handler_state.is_avc444_enabled.load(Acquire)
    }

    /// Get number of frames sent
    pub fn frames_sent(&self) -> u64 {
        self.frame_count.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Send an uncompressed bitmap frame through EGFX for V8 clients
    ///
    /// Used when the client supports EGFX but not H.264 (AVC420/AVC444).
    /// Sends raw pixel data via WireToSurface1 with Codec1Type::Uncompressed.
    pub async fn send_uncompressed_frame(
        &self,
        bitmap_data: &[u8],
        width: u16,
        height: u16,
        timestamp_ms: u32,
    ) -> SendResult<u32> {
        let frame_id = self.queue_surface_update(|server, surface_id| {
            server
                .send_uncompressed_frame(surface_id, bitmap_data, width, height, timestamp_ms)
                .ok_or(SendError::Backpressure)
        })?;
        self.count_uncompressed(frame_id, width, height, bitmap_data.len());
        Ok(frame_id)
    }

    /// Send part of a frame uncompressed: `bitmap_data` holds the rows of
    /// `region` and nothing else, four bytes a pixel.
    pub async fn send_uncompressed_region(
        &self,
        bitmap_data: &[u8],
        region: ExclusiveRectangle,
        timestamp_ms: u32,
    ) -> SendResult<u32> {
        let frame_id = self.queue_surface_update(|server, surface_id| {
            Ok(server.try_send_uncompressed_region(
                surface_id,
                bitmap_data,
                region.clone(),
                timestamp_ms,
            )?)
        })?;
        self.count_uncompressed(
            frame_id,
            region.right - region.left,
            region.bottom - region.top,
            bitmap_data.len(),
        );
        Ok(frame_id)
    }

    /// Send an RDP 6.0 Planar stream (from [`crate::egfx::planar::encode_planar`])
    /// covering the `width` by `height` rectangle at the surface's top-left corner.
    pub async fn send_planar(
        &self,
        planar_data: &[u8],
        width: u16,
        height: u16,
        timestamp_ms: u32,
    ) -> SendResult<u32> {
        let frame_id = self.queue_surface_update(|server, surface_id| {
            server
                .send_planar_frame(surface_id, planar_data, width, height, timestamp_ms)
                .ok_or(SendError::Backpressure)
        })?;
        self.frame_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(frame_id)
    }

    /// Runs `submit` against the graphics server and queues what it produced
    /// for the client.
    fn queue_surface_update(
        &self,
        submit: impl FnOnce(&mut ironrdp_egfx::server::GraphicsPipelineServer, u16) -> SendResult<u32>,
    ) -> SendResult<u32> {
        use std::sync::atomic::Ordering::Acquire;

        if !self.handler_state.is_ready.load(Acquire) {
            return Err(SendError::NotReady);
        }

        let surface_id = self.surface_id()?;

        let (frame_id, dvc_messages, channel_id) = {
            let mut server = self.gfx_server.lock().map_err(|_| SendError::LockFailed)?;

            let channel_id = server.channel_id().ok_or(SendError::NotReady)?;

            let frame_id = submit(&mut server, surface_id)?;

            let messages = server.drain_output();

            (frame_id, messages, channel_id)
        };

        if !dvc_messages.is_empty() {
            let svc_messages =
                encode_dvc_messages(channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL)
                    .map_err(|e| SendError::EncodingFailed(e.to_string()))?;

            let event = ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                messages: svc_messages,
            });

            self.event_tx
                .send(event)
                .map_err(|_| SendError::ChannelClosed)?;
        }

        Ok(frame_id)
    }

    fn count_uncompressed(&self, frame_id: u32, width: u16, height: u16, bytes: usize) {
        let count = self
            .frame_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Every send is logged, not a sample: how small the regions are is the
        // point of sending them, and the VM tests read it from here.
        trace!(
            "EGFX Uncompressed: Sent frame {} (id={}, {}x{}, {}b)",
            count, frame_id, width, height, bytes
        );
    }

    /// Whether the client can decode RemoteFX Progressive (EGFX 8.1+).
    pub fn takes_progressive(&self) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        self.handler_state.is_ready.load(Acquire)
            && self.handler_state.client_takes_progressive.load(Acquire)
    }

    /// Send a RemoteFX Progressive stream (from
    /// [`crate::egfx::progressive::ProgressiveFrameEncoder`]) as one EGFX frame.
    pub async fn send_progressive_frame(
        &self,
        progressive_data: Vec<u8>,
        codec_context_id: u32,
        timestamp_ms: u32,
    ) -> SendResult<u32> {
        use std::sync::atomic::Ordering::Acquire;

        if !self.handler_state.is_ready.load(Acquire) {
            return Err(SendError::NotReady);
        }

        let surface_id = self.surface_id()?;
        let bytes = progressive_data.len();

        let (frame_id, dvc_messages, channel_id) = {
            let mut server = self.gfx_server.lock().map_err(|_| SendError::LockFailed)?;

            let channel_id = server.channel_id().ok_or(SendError::NotReady)?;

            let frame_id = server
                .send_remotefx_progressive_frame(
                    surface_id,
                    codec_context_id,
                    progressive_data,
                    timestamp_ms,
                )
                .ok_or(SendError::Backpressure)?;

            (frame_id, server.drain_output(), channel_id)
        };

        if !dvc_messages.is_empty() {
            let svc_messages =
                encode_dvc_messages(channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL)
                    .map_err(|e| SendError::EncodingFailed(e.to_string()))?;

            self.event_tx
                .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                    messages: svc_messages,
                }))
                .map_err(|_| SendError::ChannelClosed)?;
        }

        let count = self
            .frame_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if count.is_multiple_of(30) {
            trace!("EGFX Progressive: sent frame {count} (id={frame_id}, {bytes}b)");
        }

        Ok(frame_id)
    }

    /// Send an H.264 frame with specific damage regions
    ///
    /// Damage regions tell the client which areas changed, enabling partial rendering.
    /// Empty damage_regions = full frame update.
    pub async fn send_frame_with_regions(
        &self,
        h264_data: &[u8],
        display_width: u16,
        display_height: u16,
        _damage_regions: &[DamageRegion],
        timestamp_ms: u32,
    ) -> SendResult<u32> {
        use std::sync::atomic::Ordering::Acquire;

        if !self.handler_state.is_ready.load(Acquire) {
            return Err(SendError::NotReady);
        }

        if !self.handler_state.client_supports_avc420.load(Acquire) {
            return Err(SendError::Avc420NotSupported);
        }

        let surface_id = self.surface_id()?;

        // The bitstream contains a complete predictive H.264 picture: MS-RDPEGFX
        // 2.2.4.4 says the region mask crops what the client actually applies
        // from the decoded picture, and lossy predictive coding means pixels
        // outside a damage-derived rect can still have drifted since the last
        // frame. Advertise the whole encoded picture rather than a narrow
        // damage rect, or the client can retain stale pixels the compositor's
        // own damage hints under-reported (measured 48-85 percentage points
        // of divergence from real pixel-diff on affected sessions).
        let regions = full_frame_region(display_width, display_height, self.qp());

        let (frame_id, dvc_messages, channel_id) = {
            let mut server = self.gfx_server.lock().map_err(|_| SendError::LockFailed)?;
            let channel_id = server.channel_id().ok_or(SendError::NotReady)?;

            let frame_id =
                server.try_send_avc420_frame(surface_id, h264_data, &regions, timestamp_ms)?;

            let messages = server.drain_output();
            (frame_id, messages, channel_id)
        };

        if !dvc_messages.is_empty() {
            let svc_messages =
                encode_dvc_messages(channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL)
                    .map_err(|e| SendError::EncodingFailed(e.to_string()))?;

            let event = ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                messages: svc_messages,
            });

            self.event_tx
                .send(event)
                .map_err(|_| SendError::ChannelClosed)?;
        }

        self.frame_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        Ok(frame_id)
    }

    /// Send one frame that mixes codecs: an AVC420 picture of the whole
    /// surface painted only inside `h264`'s rectangles, then lossless
    /// ClearCodec tiles over it (MS-RDPEGFX 2.2.3.7; the caller checks the
    /// client negotiated 10.4 or later).
    pub async fn send_mixed_frame(
        &self,
        h264: Option<(&[u8], &[TileRect])>,
        lossless: &[LosslessTile],
        timestamp_ms: u32,
    ) -> SendResult<u32> {
        use std::sync::atomic::Ordering::Acquire;

        if !self.handler_state.is_ready.load(Acquire) {
            return Err(SendError::NotReady);
        }
        let surface_id = self.surface_id()?;

        let mut tiles = Vec::with_capacity(lossless.len() + 1);
        if let Some((h264_data, rects)) = h264 {
            if !self.handler_state.client_supports_avc420.load(Acquire) {
                return Err(SendError::Avc420NotSupported);
            }
            let qp = self.qp();
            let regions = rects
                .iter()
                .map(|r| Avc420Region::new(r.x, r.y, r.x + r.width, r.y + r.height, qp, 100))
                .collect();
            tiles.push(MixedTilePayload::Avc420 {
                regions,
                h264_data: h264_data.to_vec(),
            });
        }
        // After the H.264 tile, so they win where the two meet.
        tiles.extend(lossless.iter().map(|tile| MixedTilePayload::ClearCodec {
            destination: ExclusiveRectangle {
                left: tile.rect.x,
                top: tile.rect.y,
                right: tile.rect.x + tile.rect.width,
                bottom: tile.rect.y + tile.rect.height,
            },
            bitmap_data: tile.clearcodec.clone(),
        }));

        let (frame_id, dvc_messages, channel_id) = {
            let mut server = self.gfx_server.lock().map_err(|_| SendError::LockFailed)?;
            let channel_id = server.channel_id().ok_or(SendError::NotReady)?;
            let frame_id = server
                .send_mixed_frame(surface_id, tiles, timestamp_ms)
                .ok_or(SendError::Backpressure)?;
            let messages = server.drain_output();
            (frame_id, messages, channel_id)
        };

        if !dvc_messages.is_empty() {
            let svc_messages =
                encode_dvc_messages(channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL)
                    .map_err(|e| SendError::EncodingFailed(e.to_string()))?;
            self.event_tx
                .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                    messages: svc_messages,
                }))
                .map_err(|_| SendError::ChannelClosed)?;
        }

        self.frame_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(frame_id)
    }

    /// Send an AVC444 frame with specific damage regions
    ///
    /// Similar to `send_frame_with_regions` but for AVC444 dual-stream encoding.
    ///
    /// # Auxiliary view omission
    ///
    /// `stream2_data` is `None` when the encoder left the auxiliary view out,
    /// and IronRDP sends the frame with LC=1 (luma only). The client shows
    /// it at 4:2:0 (MS-RDPEGFX 3.3.8.3.2) until the auxiliary view follows,
    /// with a later frame or alone through `send_avc444_chroma_frame`.
    pub async fn send_avc444_frame_with_regions(
        &self,
        stream1_data: &[u8],
        stream2_data: Option<&[u8]>, // Now optional!
        display_width: u16,
        display_height: u16,
        _damage_regions: &[DamageRegion],
        timestamp_ms: u32,
    ) -> SendResult<u32> {
        use std::sync::atomic::Ordering::Acquire;

        if !self.handler_state.is_ready.load(Acquire) {
            return Err(SendError::NotReady);
        }

        if !self.handler_state.is_avc444_enabled.load(Acquire) {
            return Err(SendError::Avc444NotSupported);
        }

        let surface_id = self.surface_id()?;

        // See send_frame_with_regions: the same predictive-codec/damage-hint
        // drift argument applies identically to AVC444's main view.
        let regions = full_frame_region(display_width, display_height, self.qp());

        let (frame_id, dvc_messages, channel_id) = {
            let mut server = self.gfx_server.lock().map_err(|_| SendError::LockFailed)?;
            let channel_id = server.channel_id().ok_or(SendError::NotReady)?;

            // === PHASE 1: PASS OPTIONAL AUX TO IRONRDP ===
            let frame_id = server.try_send_avc444_frame(
                surface_id,
                stream1_data,
                &regions,
                stream2_data,
                stream2_data.map(|_| regions.as_slice()),
                timestamp_ms,
            )?;

            let messages = server.drain_output();

            (frame_id, messages, channel_id)
        };

        if !dvc_messages.is_empty() {
            let svc_messages =
                encode_dvc_messages(channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL)
                    .map_err(|e| SendError::EncodingFailed(e.to_string()))?;

            let event = ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                messages: svc_messages,
            });

            self.event_tx
                .send(event)
                .map_err(|_| SendError::ChannelClosed)?;
        }

        self.frame_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        Ok(frame_id)
    }

    /// Send AVC444's auxiliary view alone (LC=2), for the picture whose main
    /// view went out last without it.
    ///
    /// MS-RDPEGFX 3.3.8.3.2 has the client combine a chroma subframe with the
    /// Y, U and V of the last luma subframe for the same rectangles, which
    /// gives it back the full chroma a luma-only frame dropped. The region is
    /// the whole picture, as every AVC444 frame's is.
    ///
    /// IronRDP has no single-codec call for an AVC444 (v1) update with LC=2,
    /// so it goes out as a mixed frame of one AVC444 tile. The tiles are all
    /// one codec, so the mixed-frame capability floor doesn't apply.
    pub async fn send_avc444_chroma_frame(
        &self,
        aux_data: &[u8],
        display_width: u16,
        display_height: u16,
        timestamp_ms: u32,
    ) -> SendResult<u32> {
        use std::sync::atomic::Ordering::Acquire;

        if !self.handler_state.is_ready.load(Acquire) {
            return Err(SendError::NotReady);
        }
        if !self.handler_state.is_avc444_enabled.load(Acquire) {
            return Err(SendError::Avc444NotSupported);
        }
        let surface_id = self.surface_id()?;

        let tile = MixedTilePayload::Avc444(Avc444Tile {
            encoding: Encoding::CHROMA,
            stream1_regions: full_frame_region(display_width, display_height, self.qp()),
            stream1_data: aux_data.to_vec(),
            stream2: None,
        });

        let (frame_id, dvc_messages, channel_id) = {
            let mut server = self.gfx_server.lock().map_err(|_| SendError::LockFailed)?;
            let channel_id = server.channel_id().ok_or(SendError::NotReady)?;
            let frame_id = server
                .send_mixed_frame(surface_id, vec![tile], timestamp_ms)
                .ok_or(SendError::Backpressure)?;
            let messages = server.drain_output();
            (frame_id, messages, channel_id)
        };

        if !dvc_messages.is_empty() {
            let svc_messages =
                encode_dvc_messages(channel_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL)
                    .map_err(|e| SendError::EncodingFailed(e.to_string()))?;
            self.event_tx
                .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                    messages: svc_messages,
                }))
                .map_err(|_| SendError::ChannelClosed)?;
        }

        self.frame_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(frame_id)
    }
}

/// Build the region metadata for a complete AVC420/AVC444 predictive picture.
///
/// MS-RDPEGFX 2.2.4.4: the H.264 picture MUST be 16-aligned and MUST be
/// cropped by the region mask. The encoder pads the picture to a multiple of
/// 16; the mask is the surface's own (display) size, which crops the padding
/// back off. The surface is display-sized too (bug 79): on a 1088-row surface
/// over a 1080-row output, FreeRDP scaled every frame's 1088 rows into the
/// output's 1080.
///
/// Always the whole picture rather than a damage-derived rect: both codecs
/// are lossy predictive coding, so pixels outside a damage rect can still
/// have drifted since the last frame, and compositor damage hints have been
/// measured under-reporting real changes by 48-85 percentage points on some
/// sessions. Trusting a narrow region here left decoded content outside it
/// stale on the client, since a spec-conformant client crops to exactly what
/// the region mask says rather than blitting the whole decoded picture.
fn full_frame_region(display_width: u16, display_height: u16, qp: u8) -> Vec<Avc420Region> {
    vec![Avc420Region::full_frame(display_width, display_height, qp)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_send_error_display() {
        assert_eq!(SendError::NotReady.to_string(), "EGFX channel not ready");
        assert_eq!(
            SendError::Avc420NotSupported.to_string(),
            "AVC420 not supported by client"
        );
        assert_eq!(
            SendError::Avc444NotSupported.to_string(),
            "AVC444 not supported by client"
        );
        assert_eq!(
            SendError::Backpressure.to_string(),
            "Frame dropped due to backpressure"
        );
    }

    #[test]
    fn test_egfx_sender_readiness_from_shared_state() {
        use std::sync::{Arc, atomic::Ordering};

        use crate::server::gfx_factory::SharedHandlerState;

        let state = Arc::new(SharedHandlerState::new());

        // Not ready initially
        assert!(!state.is_ready.load(Ordering::Acquire));

        // Set ready + AVC420
        state.is_ready.store(true, Ordering::Release);
        state.client_supports_avc420.store(true, Ordering::Release);

        assert!(state.is_ready.load(Ordering::Acquire));
        assert!(state.client_supports_avc420.load(Ordering::Acquire));

        // Set AVC444
        state.is_avc444_enabled.store(true, Ordering::Release);
        assert!(state.is_avc444_enabled.load(Ordering::Acquire));

        // Surface
        state.has_surface.store(true, Ordering::Release);
        state.primary_surface_id.store(5, Ordering::Release);
        assert!(state.has_surface.load(Ordering::Acquire));
        assert_eq!(state.primary_surface_id.load(Ordering::Acquire), 5);
    }

    #[test]
    fn full_frame_region_crops_the_padding_to_the_display_size() {
        // 1920x1080 is encoded at 1920x1088; the mask is the display size,
        // which crops the 8 padding rows off (bug 79).
        let regions = full_frame_region(1920, 1080, 22);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].left, 0);
        assert_eq!(regions[0].top, 0);
        assert_eq!(regions[0].right, 1920);
        assert_eq!(regions[0].bottom, 1080);
        assert_eq!(regions[0].quantization_parameter, 22);
    }
}
