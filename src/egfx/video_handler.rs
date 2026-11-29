//! EGFX Video Handler
//!
//! The product's adapter between a frame source and the encoder engine's
//! stream: it opens one AVC420 stream for the surface, hands it each frame
//! (CPU pixels from the console's framebuffer, or the session host's frame
//! as CPU pixels or a GPU buffer), keeps the encode statistics, and queues
//! the H.264 pictures for the EGFX sender.

use std::sync::Arc;
#[cfg(feature = "h264")]
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Instant,
};

#[cfg(feature = "h264")]
use tokio::sync::Mutex;
use tokio::sync::{RwLock, mpsc};
use tracing::warn;
#[cfg(feature = "h264")]
use tracing::{debug, error, info, trace};

use crate::egfx::encoder::{EncoderError, EncoderResult};
#[cfg(feature = "h264")]
use crate::egfx::{
    Codec, EncodeParams, Engine, EngineConfig, EngineError, Frame, Payload, Stream, StreamSpec,
};

/// Source-agnostic raw frame — produced by QEMU D-Bus framebuffer or any capture backend.
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub data: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

/// Configuration for EGFX video handling
#[derive(Debug, Clone)]
pub struct EgfxVideoConfig {
    pub bitrate_kbps: u32,
    pub max_fps: u32,
    pub enable_frame_skip: bool,
    pub quality_preset: u32,
    pub avc_444_mode: bool,
    /// Encode on the GPU when set and enabled. `vaapi_device` may be "auto",
    /// which tries each render node in turn.
    pub hardware: Option<crate::config::HardwareEncodingConfig>,
    /// The frames will be GPU buffers, so a backend that imports them is
    /// preferred (the VDI session host; specification 02 section 4.5).
    pub gpu_frames: bool,
}

impl Default for EgfxVideoConfig {
    fn default() -> Self {
        Self {
            bitrate_kbps: 5000,
            max_fps: 30,
            enable_frame_skip: true,
            quality_preset: 50,
            avc_444_mode: false,
            hardware: None,
            gpu_frames: false,
        }
    }
}

#[cfg(feature = "h264")]
impl EgfxVideoConfig {
    /// The engine's configuration for this handler.
    fn engine_config(&self) -> EngineConfig {
        let hardware =
            self.hardware
                .clone()
                .unwrap_or_else(|| crate::config::HardwareEncodingConfig {
                    enabled: false,
                    ..Default::default()
                });
        EngineConfig {
            h264: crate::egfx::EncoderConfig {
                bitrate_kbps: self.bitrate_kbps,
                max_fps: self.max_fps as f32,
                enable_skip_frame: self.enable_frame_skip,
                ..Default::default()
            },
            allow_cpu: hardware.fallback_to_software || !hardware.enabled,
            hardware,
        }
    }
}

/// Encoded frame ready for EGFX transmission
#[derive(Debug)]
pub struct EncodedFrame {
    pub h264_data: Vec<u8>,
    pub timestamp_ms: u64,
    pub is_keyframe: bool,
    pub width: u32,
    pub height: u32,
    pub encode_time_us: u64,
}

/// Statistics for video encoding
#[derive(Debug, Default, Clone)]
pub struct EncodingStats {
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub keyframes: u64,
    pub total_bytes: u64,
    pub avg_encode_time_us: u64,
    pub peak_encode_time_us: u64,
    /// Frames taken from a GPU buffer without a CPU copy.
    pub frames_imported: u64,
}

/// EGFX Video Handler
///
/// Receives raw frames and produces H.264 encoded data for EGFX transmission.
pub struct EgfxVideoHandler {
    #[cfg(feature = "h264")]
    stream: Mutex<Stream>,

    stats: RwLock<EncodingStats>,
    #[cfg(feature = "h264")]
    session_start: Instant,
    #[cfg(feature = "h264")]
    output_tx: mpsc::Sender<EncodedFrame>,
    #[cfg(feature = "h264")]
    frame_counter: AtomicU64,
    /// Whether the last frame was taken from a GPU buffer without a copy.
    #[cfg(feature = "h264")]
    last_imported: AtomicBool,
}

impl EgfxVideoHandler {
    /// Open the stream now, so a session that cannot encode (hardware
    /// encoding required but unavailable) fails at startup rather than
    /// serving clients a blank screen.
    #[cfg(feature = "h264")]
    pub fn new(
        config: EgfxVideoConfig,
        initial_width: u32,
        initial_height: u32,
        output_tx: mpsc::Sender<EncodedFrame>,
    ) -> EncoderResult<Self> {
        let engine = Engine::new(config.engine_config());
        let stream = engine
            .open(StreamSpec {
                codec: Codec::Avc420,
                width: initial_width,
                height: initial_height,
                gpu_frames: config.gpu_frames,
            })
            .map_err(engine_error)?;
        info!(
            backend = stream.backend(),
            imports_dmabuf = stream.imports_dmabuf(),
            width = initial_width,
            height = initial_height,
            "EGFX video stream open"
        );

        Ok(Self {
            stream: Mutex::new(stream),
            stats: RwLock::new(EncodingStats::default()),
            session_start: Instant::now(),
            output_tx,
            frame_counter: AtomicU64::new(0),
            last_imported: AtomicBool::new(false),
        })
    }

    #[cfg(not(feature = "h264"))]
    pub fn new(
        _config: EgfxVideoConfig,
        _initial_width: u32,
        _initial_height: u32,
        _output_tx: mpsc::Sender<EncodedFrame>,
    ) -> EncoderResult<Self> {
        Err(EncoderError::InitFailed(
            "H.264 support not compiled in (enable 'h264' feature)".to_string(),
        ))
    }

    /// Whether the stream's backend imports GPU buffers, so a producer that
    /// can render into one should.
    #[cfg(feature = "h264")]
    pub async fn imports_dmabuf(&self) -> bool {
        self.stream.lock().await.imports_dmabuf()
    }

    #[cfg(not(feature = "h264"))]
    pub async fn imports_dmabuf(&self) -> bool {
        false
    }

    /// The formats the stream's backend imports and the render node it
    /// encodes on, for the frame source's capabilities.
    #[cfg(feature = "h264")]
    pub async fn import_caps(&self) -> (Vec<(u32, Vec<u64>)>, Option<nix::libc::dev_t>) {
        let stream = self.stream.lock().await;
        (stream.imports(), stream.device())
    }

    #[cfg(not(feature = "h264"))]
    pub async fn import_caps(&self) -> (Vec<(u32, Vec<u64>)>, Option<nix::libc::dev_t>) {
        (Vec::new(), None)
    }

    /// Whether the last frame was taken from a GPU buffer without a copy.
    #[cfg(feature = "h264")]
    pub fn last_imported(&self) -> bool {
        self.last_imported.load(Ordering::Relaxed)
    }

    #[cfg(not(feature = "h264"))]
    pub fn last_imported(&self) -> bool {
        false
    }

    /// Encode a frame through the stream and return the H.264 picture
    /// without queueing it, for a caller that sends it itself (mixed
    /// frames). `None` when the encoder skipped the frame.
    #[cfg(feature = "h264")]
    async fn encode(&self, frame: &Frame<'_>) -> EncoderResult<Option<EncodedFrame>> {
        let (width, height) = (frame.width, frame.height);
        let encode_start = Instant::now();
        let encoded = {
            let mut stream = self.stream.lock().await;
            if (stream.width(), stream.height()) != (width, height) {
                info!(
                    "Surface resize: {}x{} -> {}x{}",
                    stream.width(),
                    stream.height(),
                    width,
                    height
                );
                stream.resize(width, height).map_err(engine_error)?;
            }
            stream
                .encode(frame, EncodeParams::default())
                .map_err(engine_error)?
        };
        let encode_time_us = encode_start.elapsed().as_micros() as u64;

        let mut stats = self.stats.write().await;
        stats.frames_encoded += 1;
        stats.peak_encode_time_us = stats.peak_encode_time_us.max(encode_time_us);
        let n = stats.frames_encoded as f64;
        stats.avg_encode_time_us =
            ((stats.avg_encode_time_us as f64 * (n - 1.0) + encode_time_us as f64) / n) as u64;

        let Some(encoded) = encoded else {
            return Ok(None);
        };
        self.last_imported
            .store(encoded.report.imported, Ordering::Relaxed);
        if encoded.report.imported {
            stats.frames_imported += 1;
        }
        let Some(region) = encoded.regions.into_iter().next() else {
            return Ok(None);
        };
        let Payload::H264(h264_data) = region.payload else {
            return Err(EncoderError::EncodeFailed(
                "the AVC420 stream produced a payload of another codec".to_string(),
            ));
        };
        if region.keyframe {
            stats.keyframes += 1;
        }
        stats.total_bytes += h264_data.len() as u64;

        Ok(Some(EncodedFrame {
            h264_data,
            timestamp_ms: frame.timestamp_ms,
            is_keyframe: region.keyframe,
            width,
            height,
            encode_time_us,
        }))
    }

    /// Encode `frame` and return the result instead of queueing it, for a
    /// caller that sends it itself (mixed-codec frames). `None` when the
    /// encoder skipped the frame.
    #[cfg(feature = "h264")]
    pub async fn encode_frame(&self, frame: &RawFrame) -> EncoderResult<Option<EncodedFrame>> {
        let timestamp_ms = self.session_start.elapsed().as_millis() as u64;
        let engine_frame = Frame::cpu(
            &frame.data,
            frame.width,
            frame.height,
            frame.stride,
            0,
            timestamp_ms,
        );
        self.encode(&engine_frame).await
    }

    #[cfg(not(feature = "h264"))]
    pub async fn encode_frame(&self, _frame: &RawFrame) -> EncoderResult<Option<EncodedFrame>> {
        Err(EncoderError::InitFailed(
            "H.264 support not compiled in".to_string(),
        ))
    }

    /// Queue an encoded frame for the sender; `Ok(false)` when it was
    /// dropped because the queue is full (the next frame starts from a
    /// keyframe).
    #[cfg(feature = "h264")]
    async fn queue(&self, encoded: Option<EncodedFrame>, frame_num: u64) -> EncoderResult<bool> {
        let Some(encoded_frame) = encoded else {
            trace!("Frame {} skipped by encoder", frame_num);
            return Ok(false);
        };
        let (encode_time_us, is_keyframe) =
            (encoded_frame.encode_time_us, encoded_frame.is_keyframe);
        match self.output_tx.try_send(encoded_frame) {
            Ok(()) => {
                if frame_num.is_multiple_of(30) {
                    debug!(
                        "Encoded frame {} in {}us, keyframe={}",
                        frame_num, encode_time_us, is_keyframe
                    );
                }
                Ok(true)
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.stats.write().await.frames_dropped += 1;
                warn!("EGFX output queue full - dropping frame {}", frame_num);
                // The next frame would predict from the one just dropped.
                self.force_keyframe().await;
                Ok(false)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                error!("EGFX output channel closed");
                Err(EncoderError::EncodeFailed(
                    "Output channel closed".to_string(),
                ))
            }
        }
    }

    /// Encode a CPU frame and queue it.
    #[cfg(feature = "h264")]
    pub async fn process_frame(&self, frame: RawFrame) -> EncoderResult<bool> {
        let frame_num = self.frame_counter.fetch_add(1, Ordering::Relaxed);
        let encoded = self.encode_frame(&frame).await?;
        self.queue(encoded, frame_num).await
    }

    #[cfg(not(feature = "h264"))]
    pub async fn process_frame(&self, _frame: RawFrame) -> EncoderResult<bool> {
        Err(EncoderError::InitFailed(
            "H.264 support not compiled in".to_string(),
        ))
    }

    /// Encode a frame handed over as a GPU buffer and queue it. `width` and
    /// `height` are the picture's size; the buffer may be larger.
    #[cfg(feature = "h264")]
    pub async fn process_dmabuf(
        &self,
        desc: &crate::egfx::DmabufDesc,
        width: u32,
        height: u32,
    ) -> EncoderResult<bool> {
        let frame_num = self.frame_counter.fetch_add(1, Ordering::Relaxed);
        let timestamp_ms = self.session_start.elapsed().as_millis() as u64;
        let engine_frame = Frame::dmabuf(desc, width, height, 0, timestamp_ms);
        let encoded = self.encode(&engine_frame).await?;
        self.queue(encoded, frame_num).await
    }

    #[cfg(not(feature = "h264"))]
    pub async fn process_dmabuf(
        &self,
        _desc: &crate::egfx::DmabufDesc,
        _width: u32,
        _height: u32,
    ) -> EncoderResult<bool> {
        Err(EncoderError::InitFailed(
            "H.264 support not compiled in".to_string(),
        ))
    }

    #[cfg(feature = "h264")]
    pub async fn force_keyframe(&self) {
        self.stream.lock().await.request_keyframe();
        debug!("Keyframe requested");
    }

    #[cfg(not(feature = "h264"))]
    pub async fn force_keyframe(&self) {}

    pub async fn get_stats(&self) -> EncodingStats {
        self.stats.read().await.clone()
    }

    pub async fn reset_stats(&self) {
        *self.stats.write().await = EncodingStats::default();
    }

    /// The picture size the stream is open at.
    #[cfg(feature = "h264")]
    pub async fn surface_size(&self) -> (u32, u32) {
        let stream = self.stream.lock().await;
        (stream.width(), stream.height())
    }

    #[cfg(not(feature = "h264"))]
    pub async fn surface_size(&self) -> (u32, u32) {
        (0, 0)
    }
}

pub(super) struct EgfxVideoHandlerFactory {
    #[cfg_attr(
        not(feature = "h264"),
        expect(dead_code, reason = "read only when building H.264 handlers")
    )]
    config: EgfxVideoConfig,
}

#[expect(
    dead_code,
    reason = "factory pattern for multi-monitor video handler creation"
)]
impl EgfxVideoHandlerFactory {
    pub(super) fn new(config: EgfxVideoConfig) -> Self {
        Self { config }
    }

    pub(super) fn build_handler(
        &self,
        #[cfg_attr(
            not(feature = "h264"),
            expect(unused_variables, reason = "only the H.264 handler uses the size")
        )]
        width: u32,
        #[cfg_attr(
            not(feature = "h264"),
            expect(unused_variables, reason = "only the H.264 handler uses the size")
        )]
        height: u32,
    ) -> Option<mpsc::Receiver<EncodedFrame>> {
        #[cfg(feature = "h264")]
        {
            let (tx, rx) = mpsc::channel(16);

            match EgfxVideoHandler::new(self.config.clone(), width, height, tx) {
                Ok(_handler) => {
                    info!(
                        "EGFX video handler created: {}x{}, {}kbps",
                        width, height, self.config.bitrate_kbps
                    );
                    Some(rx)
                }
                Err(e) => {
                    error!("Failed to create EGFX video handler: {:?}", e);
                    None
                }
            }
        }

        #[cfg(not(feature = "h264"))]
        {
            warn!("EGFX video handler unavailable: H.264 feature not enabled");
            None
        }
    }

    pub(super) fn is_available(&self) -> bool {
        cfg!(feature = "h264")
    }
}

#[cfg(feature = "h264")]
fn engine_error(e: EngineError) -> EncoderError {
    match e {
        EngineError::Encoder(e) => e,
        other => EncoderError::EncodeFailed(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_raw_frame_creation() {
        let data = vec![0u8; 1920 * 1080 * 4];
        let frame = RawFrame {
            data: Arc::new(data),
            width: 1920,
            height: 1080,
            stride: 1920 * 4,
        };
        assert_eq!(frame.width, 1920);
        assert_eq!(frame.height, 1080);
        assert_eq!(frame.data.len(), 1920 * 1080 * 4);
    }

    #[test]
    fn test_config_default() {
        let config = EgfxVideoConfig::default();
        assert_eq!(config.bitrate_kbps, 5000);
        assert_eq!(config.max_fps, 30);
        assert!(config.enable_frame_skip);
    }

    #[test]
    fn test_factory_availability() {
        let factory = EgfxVideoHandlerFactory::new(EgfxVideoConfig::default());
        #[cfg(feature = "h264")]
        assert!(factory.is_available());
        #[cfg(not(feature = "h264"))]
        assert!(!factory.is_available());
    }

    #[cfg(feature = "h264")]
    #[tokio::test]
    async fn test_handler_creation() {
        let (tx, _rx) = mpsc::channel(16);
        let config = EgfxVideoConfig::default();

        let handler = EgfxVideoHandler::new(config, 1920, 1080, tx);

        if let Ok(handler) = handler {
            let size = handler.surface_size().await;
            assert_eq!(size, (1920, 1080));
        }
    }

    #[tokio::test]
    async fn test_stats_tracking() {
        let stats = EncodingStats::default();
        assert_eq!(stats.frames_encoded, 0);
        assert_eq!(stats.frames_dropped, 0);
        assert_eq!(stats.frames_imported, 0);
    }
}
