//! Hardware-accelerated video encoding abstraction
//!
//! This module provides a unified interface for GPU-accelerated H.264 encoding,
//! supporting multiple backends:
//!
//! - **Vulkan Video** (`vulkan-video` feature): cross-vendor, any GPU with
//!   `VK_KHR_video_encode_h264`
//! - **VA-API** (`vaapi` feature): Intel and AMD GPUs on Linux
//! - **NVENC** (`nvenc` feature): NVIDIA GPUs via Video Codec SDK
//!
//! VA-API and NVENC implement `encode_nv12` (see `HardwareEncoder::supports_nv12`), so
//! hardware-accelerated AVC444 (premium 4:4:4 chroma) runs on those two; Vulkan Video
//! serves AVC420 hardware encoding only.
//!
//! Every backend takes NV12 from the shared full-range BT.709 conversion in `nv12`
//! (MS-RDPEGFX 3.3.8.3.1); none lets the GPU convert RGB itself.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────┐
//! │              HardwareEncoder Trait                   │
//! │  encode_bgra() | force_keyframe() | stats()          │
//! └─────────────────────────────────────────────────────┘
//!                          │
//!          ┌───────────────┼───────────────┐
//!          ▼               ▼               ▼
//!    ┌──────────┐   ┌──────────┐   ┌──────────────┐
//!    │  Vulkan  │   │  NVENC   │   │    VAAPI     │
//!    │  Video   │   │ Encoder  │   │   Encoder    │
//!    └──────────┘   └──────────┘   └──────────────┘
//!          │               │               │
//!          ▼               ▼               ▼
//!     Any vendor      NVIDIA GPU     Intel/AMD GPU
//! ```
//!
//! # Usage
//!
//! ```rust,ignore
//! use lamco_rdp_server::egfx::hardware::{create_hardware_encoder, HardwareEncoder};
//!
//! // Create encoder with automatic backend selection
//! let mut encoder = create_hardware_encoder(&config, 1920, 1080)?;
//!
//! // Encode frames
//! if let Some(frame) = encoder.encode_bgra(&bgra_data, 1920, 1080, timestamp)? {
//!     // Send frame.data to RDP client
//! }
//! ```
//!
//! # Feature Flags
//!
//! - `vulkan-video`: Enable Vulkan Video backend (cross-vendor)
//! - `vaapi`: Enable VA-API backend (Intel/AMD)
//! - `nvenc`: Enable NVENC backend (NVIDIA)
//! - `hardware-encoding`: Enable all three backends

mod error;
mod factory;
mod stats;

#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
mod encoder_thread;

#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub(crate) use crate::nv12;

#[cfg(feature = "vaapi")]
pub mod vaapi;

#[cfg(feature = "nvenc")]
pub mod nvenc;

#[cfg(feature = "vulkan-video")]
pub mod vulkan;

// Re-exports
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub use encoder_thread::HardwareEncoderThread;
#[cfg(feature = "nvenc")]
pub use error::NvencError;
#[cfg(feature = "vaapi")]
pub use error::VaapiError;
#[cfg(feature = "vulkan-video")]
pub use error::VulkanVideoError;
pub use error::{HardwareEncoderError, HardwareEncoderResult};
pub(crate) use factory::effective_backend_order;
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub(crate) use factory::render_nodes;
pub use factory::{
    create_hardware_encoder, create_hardware_encoder_for, create_hardware_encoder_nv12,
};

/// The codec a hardware backend encodes. Every codec shares a backend's
/// device, import route and colour conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
}
pub use stats::{EncodeTimer, HardwareEncoderStats};
#[cfg(feature = "vulkan-video")]
pub use vulkan::release_shared_instance;

/// Encoded H.264 frame from hardware encoder
///
/// Contains the encoded bitstream in Annex B format, ready for
/// transmission via EGFX AVC420/AVC444 codec.
#[derive(Debug, Clone)]
pub struct H264Frame {
    /// Encoded NAL units in Annex B format (with start codes)
    ///
    /// Includes SPS/PPS for keyframes, prepended for P-frames
    pub data: Vec<u8>,

    /// Whether this is a keyframe (IDR)
    pub is_keyframe: bool,

    /// Frame timestamp in milliseconds
    pub timestamp_ms: u64,

    /// Encoded frame size in bytes
    pub size: usize,
}

impl H264Frame {
    pub fn new(data: Vec<u8>, is_keyframe: bool, timestamp_ms: u64) -> Self {
        let size = data.len();
        Self {
            data,
            is_keyframe,
            timestamp_ms,
            size,
        }
    }
}

/// Unified hardware encoder interface
///
/// This trait defines the common API for all hardware encoding backends.
/// Implementations handle:
/// - Color conversion (BGRA → NV12)
/// - H.264 encoding
/// - SPS/PPS management
/// - Rate control
///
/// # Thread Safety
///
/// Implementations are NOT required to be `Send`. Hardware encoders typically
/// use thread-local resources (VA display handles, CUDA contexts) that cannot
/// be safely moved between threads. The encoder should be created and used
/// on the same thread.
///
/// For async usage, wrap the encoder in a dedicated encoding thread and
/// communicate via channels.
///
/// # Error Handling
///
/// All operations return `HardwareEncoderResult` which wraps backend-specific
/// errors into a unified error type.
pub trait HardwareEncoder {
    /// # Performance
    ///
    /// This method performs:
    /// 1. BGRA → NV12 color conversion (full-range BT.709, SIMD on the CPU)
    /// 2. H.264 encoding (GPU-accelerated)
    /// 3. SPS/PPS extraction/caching for IDR frames
    /// 4. SPS/PPS prepending for P-frames
    ///
    /// Typical latency: 1-5ms for 1080p depending on GPU
    fn encode_bgra(
        &mut self,
        bgra_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>>;

    /// Encode a pre-formed NV12 frame with explicit keyframe control.
    ///
    /// The AVC444 dual-view path packs one video frame into two YUV420 subframes
    /// (main and aux) and drives the IDR decision itself per MS-RDPEGFX
    /// § 3.3.8.3.2, so it needs an entry point that skips BGRA conversion and
    /// takes the keyframe decision as a parameter. Backends that cannot accept
    /// pre-formed NV12 return `UnsupportedConfig`; the caller then falls back to
    /// the software AVC444 encoder.
    fn encode_nv12(
        &mut self,
        _nv12_data: &[u8],
        _width: u32,
        _height: u32,
        _timestamp_ms: u64,
        _force_keyframe: bool,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        Err(HardwareEncoderError::UnsupportedConfig(
            "encode_nv12 not implemented for this backend".to_string(),
        ))
    }

    /// Force the next frame to be a keyframe (IDR)
    ///
    /// Called when:
    /// - Client requests refresh
    /// - Resolution changes
    /// - Long time since last keyframe
    /// - Error recovery needed
    fn force_keyframe(&mut self);

    /// Get encoder statistics
    ///
    /// Returns cumulative statistics since encoder creation.
    /// Statistics are updated after each `encode_bgra()` call.
    fn stats(&self) -> HardwareEncoderStats;

    /// Get the backend name for logging
    ///
    /// Returns a static string identifying the backend:
    /// - `"vaapi"` for VA-API
    /// - `"nvenc"` for NVENC
    fn backend_name(&self) -> &'static str;

    /// Check if encoder supports dynamic resolution changes
    ///
    /// Most hardware encoders require recreation for resolution changes.
    /// Returns `false` by default.
    fn supports_dynamic_resolution(&self) -> bool {
        false
    }

    /// Reconfigure encoder for new resolution
    ///
    /// Only valid if `supports_dynamic_resolution()` returns `true`.
    /// Otherwise returns `ReconfigureNotSupported` error.
    ///
    /// # Arguments
    ///
    /// * `width` - New frame width
    /// * `height` - New frame height
    fn reconfigure(&mut self, _width: u32, _height: u32) -> HardwareEncoderResult<()> {
        Err(HardwareEncoderError::ReconfigureNotSupported {
            backend: self.backend_name(),
        })
    }

    /// Apply a new target bitrate (kbps) without a resolution change.
    ///
    /// Backends that can update rate control on the next keyframe without a
    /// full context recreation should implement this; others get the default
    /// `LiveRateControlNotSupported`, which the caller (a fire-and-forget
    /// message on the encoder thread) logs once and otherwise ignores.
    fn set_bitrate(&mut self, _bitrate_kbps: u32) -> HardwareEncoderResult<()> {
        Err(HardwareEncoderError::LiveRateControlNotSupported {
            backend: self.backend_name(),
        })
    }

    /// Raise the minimum QP while the client is backlogged (`None` restores
    /// the backend's own bound). Same support rules as `set_bitrate`.
    fn set_qp_floor(&mut self, _floor: Option<u32>) -> HardwareEncoderResult<()> {
        Err(HardwareEncoderError::LiveRateControlNotSupported {
            backend: self.backend_name(),
        })
    }

    /// Get the VA-API driver name (VA-API only)
    ///
    /// Returns `None` for non-VA-API backends.
    fn driver_name(&self) -> Option<&str> {
        None
    }

    /// The render node this backend encodes on, when it knows (`st_rdev` of
    /// its `/dev/dri/renderD*`), for selection by the producer's device
    /// (specification 02 section 4.5).
    fn device(&self) -> Option<nix::libc::dev_t> {
        None
    }

    /// DRM formats and modifiers this backend imports on the GPU, without a
    /// CPU copy. Empty for a backend that cannot import (the default): the
    /// engine then maps the buffer itself, on the nominal path, and counts
    /// the copy (specification 02 sections 4.6 and 5).
    fn imports(&self) -> Vec<(u32, Vec<u64>)> {
        Vec::new()
    }

    /// Encode directly from a DMA-BUF descriptor: the zero-copy path, a
    /// duty of every backend whose `imports` lists the buffer's format. A
    /// backend that lists nothing is never asked.
    fn encode_dmabuf(
        &mut self,
        _desc: &crate::frame::DmabufDesc,
        _timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        Err(HardwareEncoderError::UnsupportedConfig(format!(
            "{} does not import DMA-BUFs",
            self.backend_name()
        )))
    }

    /// Whether this backend imports any DMA-BUF format.
    fn supports_dmabuf_import(&self) -> bool {
        !self.imports().is_empty()
    }

    /// Whether `encode_nv12` is a real implementation rather than the trait
    /// default's `UnsupportedConfig` error.
    ///
    /// The AVC444 dual-view path requires this: it drives its own IDR cadence
    /// and needs to skip BGRA conversion, so it can only build a hardware
    /// backend that actually implements `encode_nv12`. Checked at construction
    /// time so an unsupported backend falls back to software AVC444 cleanly
    /// instead of failing on the first frame.
    fn supports_nv12(&self) -> bool {
        false
    }

    /// Flush pending frames from encoder
    ///
    /// Called before encoder destruction or when switching modes.
    /// Default implementation does nothing.
    fn flush(&mut self) -> HardwareEncoderResult<()> {
        Ok(())
    }
}

/// Quality preset for hardware encoding
///
/// Maps to backend-specific encoder configurations
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityPreset {
    /// Fastest encoding, lowest quality
    /// - VAAPI: QP 20-40, GOP 60
    /// - NVENC: P2, UltraLowLatency tuning
    Speed,

    /// Balanced quality and performance (default)
    /// - VAAPI: QP 18-36, GOP 30
    /// - NVENC: P4, LowLatency tuning
    #[default]
    Balanced,

    /// Highest quality, slower encoding
    /// - VAAPI: QP 15-30, GOP 15
    /// - NVENC: P6, Default tuning
    Quality,
}

impl QualityPreset {
    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "speed" | "fast" => Some(Self::Speed),
            "balanced" | "default" | "medium" => Some(Self::Balanced),
            "quality" | "slow" | "high" => Some(Self::Quality),
            _ => None,
        }
    }

    pub fn bitrate_kbps(&self) -> u32 {
        match self {
            Self::Speed => 3000,
            Self::Balanced => 5000,
            Self::Quality => 10000,
        }
    }

    pub fn gop_size(&self) -> u32 {
        match self {
            Self::Speed => 60,
            Self::Balanced => 30,
            Self::Quality => 15,
        }
    }
}

impl std::fmt::Display for QualityPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Speed => write!(f, "speed"),
            Self::Balanced => write!(f, "balanced"),
            Self::Quality => write!(f, "quality"),
        }
    }
}

#[inline]
pub const fn is_hardware_encoding_available() -> bool {
    cfg!(any(
        feature = "vaapi",
        feature = "nvenc",
        feature = "vulkan-video"
    ))
}

#[expect(
    clippy::vec_init_then_push,
    reason = "each push is cfg-gated on a different feature, which a vec! literal cannot express"
)]
pub fn available_backends() -> Vec<&'static str> {
    let mut backends = Vec::new();

    #[cfg(feature = "vaapi")]
    backends.push("vaapi");

    #[cfg(feature = "nvenc")]
    backends.push("nvenc");

    #[cfg(feature = "vulkan-video")]
    backends.push("vulkan-video");

    backends
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quality_preset_from_str() {
        assert_eq!(
            QualityPreset::from_name("speed"),
            Some(QualityPreset::Speed)
        );
        assert_eq!(
            QualityPreset::from_name("BALANCED"),
            Some(QualityPreset::Balanced)
        );
        assert_eq!(
            QualityPreset::from_name("Quality"),
            Some(QualityPreset::Quality)
        );
        assert_eq!(QualityPreset::from_name("invalid"), None);
    }

    #[test]
    fn test_quality_preset_bitrate() {
        assert_eq!(QualityPreset::Speed.bitrate_kbps(), 3000);
        assert_eq!(QualityPreset::Balanced.bitrate_kbps(), 5000);
        assert_eq!(QualityPreset::Quality.bitrate_kbps(), 10000);
    }

    #[test]
    fn test_h264_frame_new() {
        let data = vec![0x00, 0x00, 0x00, 0x01, 0x67];
        let frame = H264Frame::new(data.clone(), true, 1000);
        assert_eq!(frame.size, 5);
        assert!(frame.is_keyframe);
        assert_eq!(frame.timestamp_ms, 1000);
    }

    #[test]
    fn test_available_backends() {
        let backends = available_backends();
        // Empty with no hardware features enabled, up to all 3 backends
        // (vaapi, nvenc, vulkan-video) under `--features hardware-encoding`.
        // Was `<= 2`, stale since before all three backends became reachable
        // together (2026-09-07, Tier 0 item 1) - never caught because each
        // backend had only been feature-tested individually until now.
        assert!(backends.len() <= 3);
    }
}
