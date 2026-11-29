//! H.264/AVC420 Encoder for EGFX
//!
//! This module provides H.264 encoding using OpenH264 for use with the
//! EGFX AVC420 codec. OpenH264 handles color conversion internally.
//!
//! # MS-RDPEGFX Compliance
//!
//! MS-RDPEGFX Section 2.2.4.4 requires H.264 data "conforming to the byte stream
//! format specified in [ITU-H.264-201201] Annex B" (start code prefixed NAL units).
//! OpenH264 outputs Annex B natively, so no format conversion is needed.
//!
//! # OpenH264 Licensing
//!
//! OpenH264 is loaded dynamically at runtime via `libloading`. For patent
//! compliance, the loaded binary must be Cisco's precompiled release,
//! downloaded separately to the device. Compiling from source provides
//! zero patent coverage. See `docs/decisions/H264-CODEC-STRATEGY.md`.
//!
//! # Performance Notes
//!
//! - Hardware encoding (VAAPI/NVENC) is preferred over software OpenH264
//! - Target 30 FPS for typical desktop sharing scenarios

use thiserror::Error;
#[cfg(feature = "h264")]
use tracing::{debug, info, trace, warn};

use super::color_space::ColorSpaceConfig;
#[cfg(feature = "h264")]
use super::openh264_compat;
#[cfg(feature = "h264")]
use crate::backend::{Backend, BackendInfo, EncodeParams, Input, LatencyClass};

/// Errors that can occur during H.264 encoding
#[derive(Debug, Error)]
pub enum EncoderError {
    #[error("Encoder initialization failed: {0}")]
    InitFailed(String),

    #[error("Encoding failed: {0}")]
    EncodeFailed(String),

    #[error("Invalid frame dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },

    #[error("H.264 feature not enabled")]
    FeatureDisabled,
}

/// Result type for encoder operations
pub type EncoderResult<T> = Result<T, EncoderError>;

/// Encoder configuration
#[derive(Debug, Clone)]
pub struct EncoderConfig {
    /// OpenH264 content tuning, see [`H264ContentMode`].
    pub content_mode: H264ContentMode,

    /// Target bitrate in kbps (default: 5000)
    pub bitrate_kbps: u32,

    /// Maximum frame rate (default: 30)
    pub max_fps: f32,

    /// Enable frame skipping for rate control (default: true)
    pub enable_skip_frame: bool,

    /// Resolution for level calculation (optional, auto-detected on first frame)
    pub width: Option<u16>,

    /// Resolution for level calculation (optional, auto-detected on first frame)
    pub height: Option<u16>,

    /// Color space configuration for VUI signaling and conversion matrix
    ///
    /// When set, the encoder will:
    /// 1. Use the specified color matrix for RGB→YUV conversion
    /// 2. Signal the color space via H.264 VUI (Video Usability Information)
    ///
    /// VUI ensures the decoder interprets colors correctly by embedding
    /// color primaries, transfer characteristics, and matrix coefficients
    /// in the SPS (Sequence Parameter Set).
    ///
    /// Default: None (uses OpenH264-compatible limited range for AVC420,
    /// BT.709 for AVC444)
    pub color_space: Option<ColorSpaceConfig>,

    /// Minimum QP value (default: 0, range 0-51)
    /// Lower = better quality, larger frames
    pub qp_min: u8,

    /// Maximum QP value (default: 51, range 0-51)
    /// Higher = worse quality, smaller frames
    pub qp_max: u8,

    /// Number of encoder threads (default: 0 = auto)
    /// OpenH264 will use this for slice-based parallelism
    /// 0 = auto-detect based on CPU cores
    /// 1 = single-threaded
    /// >1 = fixed number of threads
    pub encoder_threads: u16,
}

/// Which content OpenH264 tunes its encoding for (`egfx.h264_content_mode`).
///
/// Screen mode favours sharp text, but it codes an IDR whenever the picture
/// changes wholesale, which in AVC444 is every switch between the main and
/// aux pictures sharing the one encoder. Camera mode predicts across those
/// switches, so they stay P-frames. Hardware encoders ignore this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264ContentMode {
    Screen,
    Camera,
}

impl H264ContentMode {
    /// Parses the config value; `None` for anything but "screen" or "camera".
    pub fn from_config(value: &str) -> Option<Self> {
        match value {
            "screen" => Some(Self::Screen),
            "camera" => Some(Self::Camera),
            _ => None,
        }
    }

    #[cfg(feature = "h264")]
    pub(crate) fn usage_type(self) -> openh264_compat::ffi_types::EUsageType {
        match self {
            Self::Screen => openh264_compat::ffi_types::SCREEN_CONTENT_REAL_TIME,
            Self::Camera => openh264_compat::ffi_types::CAMERA_VIDEO_REAL_TIME,
        }
    }
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            content_mode: H264ContentMode::Screen,
            bitrate_kbps: 5000,
            max_fps: 30.0,
            enable_skip_frame: true,
            width: None,
            height: None,
            color_space: None,  // Encoder-specific default
            qp_min: 0,          // OpenH264 default
            qp_max: 51,         // OpenH264 default
            encoder_threads: 0, // Auto-detect
        }
    }
}

impl EncoderConfig {
    pub fn for_resolution(width: u16, height: u16) -> Self {
        Self {
            width: Some(width),
            height: Some(height),
            ..Default::default()
        }
    }

    pub fn high_quality() -> Self {
        Self {
            bitrate_kbps: 10000,
            max_fps: 30.0,
            enable_skip_frame: false,
            qp_min: 10, // Better quality range
            qp_max: 25,
            ..Default::default()
        }
    }

    /// Create config for high performance mode (60fps)
    ///
    /// Optimized for powerful systems with hardware encoding:
    /// - 60 FPS for smooth motion
    /// - Higher bitrate to maintain quality at higher framerate
    /// - Requires VAAPI/NVENC for best results
    pub fn high_performance() -> Self {
        Self {
            bitrate_kbps: 8000,
            max_fps: 60.0,
            enable_skip_frame: true,
            ..Default::default()
        }
    }

    pub fn low_bandwidth() -> Self {
        Self {
            bitrate_kbps: 1000,
            max_fps: 15.0,
            enable_skip_frame: true,
            qp_min: 20, // Allow more compression
            qp_max: 45,
            ..Default::default()
        }
    }

    /// Set color space configuration
    ///
    /// This enables VUI signaling in the H.264 stream, ensuring
    /// decoders correctly interpret the color space.
    pub fn with_color_space(mut self, config: ColorSpaceConfig) -> Self {
        self.color_space = Some(config);
        self
    }
}

/// Convert H.264 Annex B format to AVC length-prefixed format
///
/// **DEPRECATED - DO NOT USE FOR MS-RDPEGFX!**
///
/// MS-RDPEGFX specification (Section 2.2.4.4) requires Annex B format (start codes),
/// NOT AVC format (length prefixes). This function was incorrectly used in the past.
///
/// OpenH264 outputs Annex B format, which should be used directly for RDP.
///
/// # Format Conversion (for reference only)
///
/// - **Annex B input**: `[0x00 0x00 0x00 0x01][NAL]` or `[0x00 0x00 0x01][NAL]`
/// - **AVC output**: `[4-byte big-endian length][NAL]`
///
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "kept as reference — MS-RDPEGFX uses Annex B directly"
    )
)]
#[deprecated(note = "MS-RDPEGFX requires Annex B, not AVC. Use Annex B format directly.")]
pub(super) fn annex_b_to_avc(annex_b_data: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(annex_b_data.len());
    let mut i = 0;

    while i < annex_b_data.len() {
        // Find start code (0x00 0x00 0x01 or 0x00 0x00 0x00 0x01)
        let start_code_len = if i + 4 <= annex_b_data.len()
            && annex_b_data[i] == 0x00
            && annex_b_data[i + 1] == 0x00
            && annex_b_data[i + 2] == 0x00
            && annex_b_data[i + 3] == 0x01
        {
            4
        } else if i + 3 <= annex_b_data.len()
            && annex_b_data[i] == 0x00
            && annex_b_data[i + 1] == 0x00
            && annex_b_data[i + 2] == 0x01
        {
            3
        } else {
            // Not at a start code, skip byte
            i += 1;
            continue;
        };

        // Move past start code
        let nal_start = i + start_code_len;

        // Find next start code or end of data
        let mut nal_end = annex_b_data.len();
        let mut j = nal_start;
        while j + 3 <= annex_b_data.len() {
            if annex_b_data[j] == 0x00
                && annex_b_data[j + 1] == 0x00
                && (annex_b_data[j + 2] == 0x01
                    || (j + 3 < annex_b_data.len()
                        && annex_b_data[j + 2] == 0x00
                        && annex_b_data[j + 3] == 0x01))
            {
                nal_end = j;
                break;
            }
            j += 1;
        }

        // Extract NAL unit
        let nal_data = &annex_b_data[nal_start..nal_end];

        if !nal_data.is_empty() {
            // Write 4-byte big-endian length prefix
            let nal_len = nal_data.len() as u32;
            output.extend_from_slice(&nal_len.to_be_bytes());
            // Write NAL unit data
            output.extend_from_slice(nal_data);
        }

        i = nal_end;
    }

    output
}

/// Encoded H.264 frame
#[derive(Debug)]
pub struct H264Frame {
    /// Encoded NAL units in Annex B format (start code prefixed)
    pub data: Vec<u8>,

    /// Whether this is a keyframe (IDR)
    pub is_keyframe: bool,

    /// Frame timestamp in milliseconds
    pub timestamp_ms: u64,

    /// Encoded frame size in bytes
    pub size: usize,
}

// Note: Avc420Region and create_avc420_bitmap_stream are provided by ironrdp-egfx
// See: ironrdp_egfx::pdu::Avc420Region and ironrdp_egfx::pdu::encode_avc420_bitmap_stream

/// Align dimension to multiple of 16 as required by MS-RDPEGFX
///
/// MS-RDPEGFX requires bitmap dimensions to be aligned to 16-pixel boundaries.
/// The encoded area is then cropped to the actual target region.
#[inline]
pub fn align_to_16(dimension: u32) -> u32 {
    (dimension + 15) & !15
}

/// Edge-pad a BGRA frame from `(src_w, src_h)` up to `(dst_w, dst_h)` by
/// replicating the last column and row. The VA-API AVC420 path encodes at
/// macroblock-aligned dimensions with no frame cropping.
#[cfg(feature = "h264")]
pub(crate) fn pad_bgra_edge(
    bgra: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return bgra[..src_w * src_h * 4].to_vec();
    }
    let mut out = vec![0u8; dst_w * dst_h * 4];
    for row in 0..dst_h {
        let src_row = row.min(src_h - 1);
        let src_off = src_row * src_w * 4;
        let dst_off = row * dst_w * 4;
        out[dst_off..dst_off + src_w * 4].copy_from_slice(&bgra[src_off..src_off + src_w * 4]);
        let last = &bgra[src_off + (src_w - 1) * 4..src_off + src_w * 4];
        for col in src_w..dst_w {
            let o = dst_off + col * 4;
            out[o..o + 4].copy_from_slice(last);
        }
    }
    out
}

/// H.264 encoder using OpenH264
///
/// # Feature Gate
///
/// Requires the `h264` feature to be enabled.
#[cfg(feature = "h264")]
/// The AVC420 stream over one [`Backend`]: the keyframe policy (requests
/// and the periodic interval), padding to a hardware backend's aligned size,
/// the nominal path's mapping of a GPU buffer the backend cannot import,
/// and the diagnostics.
#[cfg(feature = "h264")]
pub struct Avc420Encoder {
    backend: Box<dyn Backend>,
    config: EncoderConfig,
    frame_count: u64,
    /// Current H.264 level (determined from resolution)
    #[expect(dead_code, reason = "used when level-based bitrate scaling is enabled")]
    current_level: Option<super::h264_level::H264Level>,
    /// Time the last IDR was emitted, for periodic-IDR scheduling.
    last_idr_time: std::time::Instant,
    /// Periodic IDR interval in seconds (0 = disabled).
    periodic_idr_interval_secs: u32,
    /// Set by `request_idr`; consumed (and cleared) by the next encode.
    force_next_idr: bool,
    /// Optional diagnostics. None when both diagnostics flags are off (zero cost).
    diagnostics: Option<std::sync::Arc<super::encode_diagnostics::EncodeDiagnostics>>,
    /// The last picture was taken from a GPU buffer without a CPU copy.
    last_imported: bool,
    /// Import ended for this stream after a failed import on a live frame
    /// (specification 02 section 7): GPU buffers are mapped from then on.
    import_disabled: bool,
}

/// Cached OpenH264 API handle, populated at probe time and reused by encoder creation.
#[cfg(feature = "h264")]
static OPENH264_API_CACHE: std::sync::OnceLock<
    Result<std::sync::Arc<openh264_compat::OpenH264Api>, String>,
> = std::sync::OnceLock::new();

/// Load the OpenH264 library with version detection and caching.
///
/// First call loads the library via `openh264_compat::load_openh264()`,
/// detects the runtime version, selects the correct ABI generation,
/// and caches the result. Subsequent calls return the cached handle.
#[cfg(feature = "h264")]
/// Whether Cisco's OpenH264 binary loads on this host, and what it reports
/// (version, ABI generation, path), for the products' capability probe and
/// GUI. The loaded library is cached for the encoders.
#[cfg(feature = "h264")]
pub fn openh264_runtime() -> EncoderResult<String> {
    load_openh264_api().map(|api| format!("{}", api.capabilities))
}

/// Where the OpenH264 runtime was loaded from, for a decoder built on the
/// same library (the crate's import test).
#[cfg(feature = "h264")]
pub fn openh264_library_path() -> EncoderResult<String> {
    load_openh264_api().map(|api| api.capabilities.library_path.clone())
}

/// Load the OpenH264 library with version detection and caching: the first
/// call loads it, detects the runtime version, selects the ABI generation
/// and caches the handle; later calls return the cached handle.
#[cfg(feature = "h264")]
pub(crate) fn load_openh264_api() -> EncoderResult<std::sync::Arc<openh264_compat::OpenH264Api>> {
    let result = OPENH264_API_CACHE
        .get_or_init(|| openh264_compat::load_openh264().map(std::sync::Arc::new));

    match result {
        Ok(api) => Ok(api.clone()),
        Err(e) => Err(EncoderError::InitFailed(e.clone())),
    }
}

#[cfg(feature = "h264")]
impl Avc420Encoder {
    // extract_sps_pps and SPS/PPS prepending REMOVED.
    // SPS/PPS is part of IDR frames in Annex B bitstream.
    // Prepending to P-frames caused MSTSC DVC Close.
    // See docs/bugs/AVC444-V140-REGRESSION.md.

    /// Log detailed NAL unit structure for debugging
    fn log_nal_structure(data: &[u8], frame_num: u64, is_keyframe: bool) {
        let mut nal_types = Vec::new();
        let mut i = 0;

        while i < data.len() {
            // Find start code
            let start_code_len =
                if i + 4 <= data.len() && data[i..i + 4] == [0x00, 0x00, 0x00, 0x01] {
                    4
                } else if i + 3 <= data.len() && data[i..i + 3] == [0x00, 0x00, 0x01] {
                    3
                } else {
                    i += 1;
                    continue;
                };

            let nal_start = i + start_code_len;
            if nal_start >= data.len() {
                break;
            }

            let nal_header = data[nal_start];
            let nal_type = nal_header & 0x1F;
            let _ = (nal_header >> 5) & 0x03; // nal_ref_idc, parsed but unused

            // Find next start code
            let mut nal_end = data.len();
            let mut j = nal_start + 1;
            while j + 2 < data.len() {
                if (data[j..j + 3] == [0x00, 0x00, 0x01])
                    || (j + 3 < data.len() && data[j..j + 4] == [0x00, 0x00, 0x00, 0x01])
                {
                    nal_end = j;
                    break;
                }
                j += 1;
            }

            let nal_size = nal_end - nal_start;
            let type_name = match nal_type {
                1 => "P-slice",
                2 => "B-slice",
                5 => "IDR",
                6 => "SEI",
                7 => "SPS",
                8 => "PPS",
                9 => "AU-delim",
                _ => "Other",
            };

            nal_types.push(format!("{type_name}({nal_size}b)"));

            i = nal_end;
            if i == data.len() {
                break;
            }
        }

        debug!(
            "📦 Frame {}: {} | NALs: [{}] | Total: {}b",
            frame_num,
            if is_keyframe { "IDR" } else { "P" },
            nal_types.join(", "),
            data.len()
        );
    }

    /// An AVC420 stream on OpenH264 in software.
    pub fn new(config: EncoderConfig) -> EncoderResult<Self> {
        let backend = super::software::OpenH264Backend::new(&config)?;
        Self::with_backend(Box::new(backend), config)
    }

    /// An AVC420 stream on a hardware encoder (VA-API, NVENC or Vulkan Video,
    /// whichever the factory's `backend_priority` selects), built at the
    /// config's macroblock-aligned dimensions; pictures are edge-padded to
    /// them (see `pad_bgra_edge`) and a GPU buffer of exactly that size is
    /// imported when the backend can.
    #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
    pub fn new_hardware(
        config: EncoderConfig,
        hw_config: &crate::config::HardwareEncodingConfig,
    ) -> EncoderResult<Self> {
        let width = config.width.ok_or_else(|| {
            EncoderError::InitFailed("hardware AVC420 requires known dimensions".to_string())
        })?;
        let height = config.height.ok_or_else(|| {
            EncoderError::InitFailed("hardware AVC420 requires known dimensions".to_string())
        })?;
        let thread = crate::hardware::HardwareEncoderThread::spawn(
            hw_config,
            u32::from(width),
            u32::from(height),
        )
        .map_err(EncoderError::InitFailed)?;
        info!(
            "AVC420: {} hardware encoder at {}×{}",
            thread.backend_name(),
            width,
            height
        );
        Self::with_backend(Box::new(thread), config)
    }

    /// An AVC420 stream on any backend.
    pub fn with_backend(backend: Box<dyn Backend>, config: EncoderConfig) -> EncoderResult<Self> {
        let level = config
            .width
            .zip(config.height)
            .map(|(w, h)| super::h264_level::H264Level::for_config(w, h, config.max_fps));
        Ok(Self {
            backend,
            config,
            frame_count: 0,
            current_level: level,
            last_idr_time: std::time::Instant::now(),
            periodic_idr_interval_secs: 0,
            force_next_idr: false,
            diagnostics: None,
            last_imported: false,
            import_disabled: false,
        })
    }

    /// Attach encoder diagnostics (TRACE NAL hex dump, H.264 file dump, decode
    /// self-test). Called once after construction by the display handler when
    /// the operator has enabled diagnostics in config.
    pub fn set_diagnostics(
        &mut self,
        diagnostics: Option<std::sync::Arc<super::encode_diagnostics::EncodeDiagnostics>>,
    ) {
        self.diagnostics = diagnostics;
    }

    /// What the backend is and takes.
    pub fn info(&self) -> &BackendInfo {
        self.backend.info()
    }

    /// Encode BGRA rows (tightly packed, `width * 4` bytes each).
    pub fn encode_bgra(
        &mut self,
        bgra_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> EncoderResult<Option<H264Frame>> {
        // Validate dimensions (must be multiples of 2 for YUV420)
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(EncoderError::InvalidDimensions { width, height });
        }

        let expected_size = (width * height * 4) as usize;
        if bgra_data.len() < expected_size {
            return Err(EncoderError::EncodeFailed(format!(
                "BGRA buffer too small: {} < {}",
                bgra_data.len(),
                expected_size
            )));
        }

        // should_force_idr() is called exactly once per frame (it consumes a
        // pending PLI request and advances the periodic-IDR timer), mirroring
        // Avc444Encoder's own IDR scheduling.
        let force_idr = self.should_force_idr();

        // A hardware backend encodes at its aligned size with no cropping:
        // pad the picture to it.
        if let Some((aligned_w, aligned_h)) = self.backend.info().aligned
            && (aligned_w, aligned_h) != (width, height)
        {
            let padded = pad_bgra_edge(
                bgra_data,
                width as usize,
                height as usize,
                aligned_w as usize,
                aligned_h as usize,
            );
            return self.encode_with(
                Input::Bgra {
                    data: &padded,
                    width: aligned_w,
                    height: aligned_h,
                },
                timestamp_ms,
                force_idr,
            );
        }
        self.encode_with(
            Input::Bgra {
                data: bgra_data,
                width,
                height,
            },
            timestamp_ms,
            force_idr,
        )
    }

    /// Encode from a GPU buffer. A backend that imports the buffer's format
    /// at the buffer's size takes it without a copy; otherwise this is the
    /// nominal path: the engine maps the buffer once (`crate::map`) and the
    /// picture goes in as BGRA, with `last_imported` false.
    pub fn encode_dmabuf(
        &mut self,
        desc: &crate::frame::DmabufDesc,
        timestamp_ms: u64,
    ) -> EncoderResult<Option<H264Frame>> {
        let info = self.backend.info();
        let fits = info
            .aligned
            .is_none_or(|(w, h)| desc.width == w && desc.height == h);
        if !self.import_disabled && info.imports(desc.fourcc, desc.modifier) && fits {
            let force_idr = self.should_force_idr();
            return self.encode_with(Input::Dmabuf(desc), timestamp_ms, force_idr);
        }
        let mapped = crate::map::map_dmabuf(desc)?;
        self.encode_bgra(&mapped.data, mapped.width, mapped.height, timestamp_ms)
    }

    /// One picture through the backend, then the bookkeeping every path
    /// shares: the frame count, the NAL log, the diagnostics.
    fn encode_with(
        &mut self,
        input: Input<'_>,
        timestamp_ms: u64,
        force_idr: bool,
    ) -> EncoderResult<Option<H264Frame>> {
        let params = EncodeParams {
            force_keyframe: force_idr,
        };
        let Some(bitstream) = self.backend.encode(input, timestamp_ms, &params)? else {
            return Ok(None);
        };
        if bitstream.data.is_empty() {
            warn!("Encoded bitstream is empty");
            return Ok(None);
        }
        self.last_imported = bitstream.imported;
        self.frame_count += 1;

        // MS-RDPEGFX requires Annex B (ITU-H.264 Annex B with start codes); every
        // backend emits it as is. SPS/PPS are part of IDR frames and are never
        // prepended to P-frames: MSTSC's MFT decoder reads an unexpected SPS/PPS
        // as a parameter change and closes the channel under rapid frames.
        let label = if self.backend.info().latency == LatencyClass::Standard {
            "AVC420"
        } else {
            "AVC420-HW"
        };
        let data = bitstream.data;
        let is_keyframe = bitstream.keyframe;
        Self::log_nal_structure(&data, self.frame_count, is_keyframe);
        super::encode_diagnostics::log_nal_hex_dump(&data, self.frame_count, label);
        if let Some(d) = &self.diagnostics {
            d.dump_frame(&data);
            d.self_test(&data, label);
        }
        trace!(
            "Encoded frame {}: {} bytes (Annex B format), keyframe={}",
            self.frame_count,
            data.len(),
            is_keyframe
        );

        Ok(Some(H264Frame {
            size: data.len(),
            data,
            is_keyframe,
            timestamp_ms,
        }))
    }

    /// Whether the backend imports GPU buffers on this stream.
    pub fn imports_dmabuf(&self) -> bool {
        !self.import_disabled && self.backend.info().imports_dmabuf()
    }

    /// Stop importing on this stream: after a failed import on a live
    /// frame (specification 02 section 7), GPU buffers are mapped instead.
    pub fn disable_import(&mut self) {
        self.import_disabled = true;
    }

    /// Whether the last picture was taken from a GPU buffer without a copy.
    pub fn last_imported(&self) -> bool {
        self.last_imported
    }

    /// Name of the active encode backend, for telemetry.
    pub fn backend_name(&self) -> &'static str {
        self.backend.info().name
    }

    /// Elapsed time since the last IDR, in milliseconds.
    ///
    /// Used by display-loop stress detection to decide whether an early-IDR
    /// request is worthwhile (vs. one already pending or just-emitted).
    pub fn ms_since_last_idr(&self) -> u64 {
        self.last_idr_time.elapsed().as_millis() as u64
    }

    /// Configure periodic IDR keyframe insertion.
    ///
    /// Forces a full IDR keyframe at regular intervals to clear accumulated
    /// compression artifacts, matching `Avc444Encoder::configure_periodic_idr`.
    pub fn configure_periodic_idr(&mut self, interval_secs: u32) {
        self.periodic_idr_interval_secs = interval_secs;
        self.last_idr_time = std::time::Instant::now();

        if interval_secs > 0 {
            info!("AVC420: periodic IDR enabled: interval={interval_secs}s");
        } else {
            debug!("AVC420: periodic IDR disabled");
        }
    }

    /// Request an immediate IDR keyframe (client PLI, or re-armed after a
    /// send failure). The next encoded frame will be a full IDR keyframe.
    pub fn request_idr(&mut self) {
        self.force_next_idr = true;
        debug!("AVC420: IDR requested (PLI or manual trigger)");
    }

    /// Whether the next encode will trigger a periodic or requested IDR,
    /// without consuming it. Lets callers force full-frame damage ahead of
    /// an IDR that's about to fire.
    pub fn is_periodic_idr_due(&self) -> bool {
        if self.force_next_idr {
            return true;
        }
        if self.periodic_idr_interval_secs > 0 {
            return self.last_idr_time.elapsed()
                >= std::time::Duration::from_secs(u64::from(self.periodic_idr_interval_secs));
        }
        false
    }

    /// Check (and consume) whether this frame must be forced to an IDR,
    /// due to a pending PLI request or the periodic interval elapsing.
    /// Called exactly once per `encode_bgra`, mirroring
    /// `Avc444Encoder::should_force_idr`.
    fn should_force_idr(&mut self) -> bool {
        if self.force_next_idr {
            self.force_next_idr = false;
            self.last_idr_time = std::time::Instant::now();
            info!("AVC420: forcing IDR (client PLI request)");
            return true;
        }

        if self.periodic_idr_interval_secs > 0 {
            let elapsed = self.last_idr_time.elapsed();
            let target = std::time::Duration::from_secs(u64::from(self.periodic_idr_interval_secs));
            if elapsed >= target {
                self.last_idr_time = std::time::Instant::now();
                info!(
                    "AVC420: forcing periodic IDR (elapsed={}ms, target={}ms)",
                    elapsed.as_millis(),
                    target.as_millis(),
                );
                return true;
            }
        }

        false
    }

    /// Apply a new target bitrate to the active encoder without a resolution
    /// change. Software re-applies OpenH264 rate-control params and forces an
    /// IDR (no-op if the bitrate hasn't actually moved); hardware backends
    /// that support a live bitrate update do the same on their own thread.
    pub fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.config.bitrate_kbps = kbps;
        if let Err(e) = self.backend.set_bitrate(kbps) {
            warn!("Failed to apply adapted bitrate: {e}");
        }
    }

    /// Raise the encoder's minimum QP while the client is backlogged
    /// (`None` restores the configured bound). Applies with the next IDR.
    pub fn set_qp_floor(&mut self, floor: Option<u32>) {
        if let Err(e) = self.backend.set_qp_floor(floor) {
            warn!("Failed to apply adapted QP floor: {e}");
        }
    }

    pub fn stats(&self) -> EncoderStats {
        EncoderStats {
            frames_encoded: self.frame_count,
            bitrate_kbps: self.config.bitrate_kbps,
        }
    }
}

/// Encoder statistics
#[derive(Debug, Clone)]
pub struct EncoderStats {
    /// Total frames encoded
    pub frames_encoded: u64,
    /// Configured bitrate in kbps
    pub bitrate_kbps: u32,
}

// Stub implementation when h264 feature is disabled
#[cfg(not(feature = "h264"))]
pub struct Avc420Encoder;

#[cfg(not(feature = "h264"))]
impl Avc420Encoder {
    pub fn new(_config: EncoderConfig) -> EncoderResult<Self> {
        Err(EncoderError::FeatureDisabled)
    }

    pub fn encode_bgra(
        &mut self,
        _bgra_data: &[u8],
        _width: u32,
        _height: u32,
        _timestamp_ms: u64,
    ) -> EncoderResult<Option<H264Frame>> {
        Err(EncoderError::FeatureDisabled)
    }

    pub fn encode_dmabuf(
        &mut self,
        _desc: &crate::frame::DmabufDesc,
        _timestamp_ms: u64,
    ) -> EncoderResult<Option<H264Frame>> {
        Err(EncoderError::FeatureDisabled)
    }

    pub fn imports_dmabuf(&self) -> bool {
        false
    }

    pub fn last_imported(&self) -> bool {
        false
    }

    pub fn request_idr(&mut self) {}
    pub fn is_periodic_idr_due(&self) -> bool {
        false
    }
    pub fn configure_periodic_idr(&mut self, _interval_secs: u32) {}

    pub fn set_bitrate_kbps(&mut self, _kbps: u32) {}
    pub fn set_qp_floor(&mut self, _floor: Option<u32>) {}

    pub fn backend_name(&self) -> &'static str {
        "none"
    }

    pub fn ms_since_last_idr(&self) -> u64 {
        0
    }

    pub fn set_diagnostics(
        &mut self,
        _diagnostics: Option<std::sync::Arc<super::encode_diagnostics::EncodeDiagnostics>>,
    ) {
    }

    pub fn stats(&self) -> EncoderStats {
        EncoderStats {
            frames_encoded: 0,
            bitrate_kbps: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Try to create an encoder, returning early if OpenH264 library is not installed.
    /// Tests that require the library call this instead of unwrap() so CI environments
    /// without the Cisco binary skip gracefully rather than failing.
    #[cfg(feature = "h264")]
    macro_rules! require_openh264 {
        ($expr:expr) => {
            match $expr {
                Ok(enc) => enc,
                Err(EncoderError::InitFailed(_)) => return,
                Err(e) => panic!("unexpected encoder error: {e:?}"),
            }
        };
    }

    #[test]
    fn test_encoder_config_defaults() {
        let config = EncoderConfig::default();
        assert_eq!(config.bitrate_kbps, 5000);
        assert!((config.max_fps - 30.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_encoder_config_presets() {
        let hq = EncoderConfig::high_quality();
        assert_eq!(hq.bitrate_kbps, 10000);

        let lb = EncoderConfig::low_bandwidth();
        assert_eq!(lb.bitrate_kbps, 1000);
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_encoder_creation() {
        let config = EncoderConfig::default();
        let _encoder = require_openh264!(Avc420Encoder::new(config));
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_encode_small_frame() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc420Encoder::new(config));

        // Create a 64x64 black BGRA frame
        let width = 64u32;
        let height = 64u32;
        let bgra_data = vec![0u8; (width * height * 4) as usize];

        let result = encoder.encode_bgra(&bgra_data, width, height, 0);
        assert!(result.is_ok());
    }

    /// A bitrate change, up or down, applies without restarting the stream:
    /// the frames after it are still P-frames. It used to re-apply the whole parameter
    /// set, which forced an IDR on every adaptive-bitrate step.
    #[cfg(feature = "h264")]
    #[test]
    fn bitrate_change_keeps_the_stream_going() {
        let mut encoder = require_openh264!(Avc420Encoder::new(EncoderConfig::default()));
        let (width, height) = (320u32, 192u32);
        let mut frame = vec![0u8; (width * height * 4) as usize];
        let mut keyframes = Vec::new();
        for n in 0..12u64 {
            // Something moves every frame so none is skipped.
            let x = (n as usize * 8) % width as usize;
            for y in 0..16usize {
                let at = (y * width as usize + x) * 4;
                frame[at..at + 32].fill(0xff);
            }
            if n == 6 {
                encoder.set_bitrate_kbps(9000);
            }
            if n == 9 {
                encoder.set_bitrate_kbps(3000);
            }
            if let Some(out) = encoder.encode_bgra(&frame, width, height, n * 33).unwrap() {
                keyframes.push((n, out.is_keyframe));
            }
        }
        assert!(
            keyframes.first().is_some_and(|&(_, idr)| idr),
            "{keyframes:?}"
        );
        assert!(
            keyframes
                .iter()
                .filter(|&&(n, _)| n >= 6)
                .all(|&(_, idr)| !idr),
            "a keyframe after the bitrate change: {keyframes:?}"
        );
    }

    /// Before periodic-IDR support existed for AVC420, this codec never
    /// participated in the artifact-recovery path `Avc444Encoder` already
    /// had: `is_periodic_idr_due()` always returned `false` and
    /// `ms_since_last_idr()` always returned `u64::MAX`. Verifies the new
    /// state machine actually tracks and fires, mirroring
    /// `Avc444Encoder`'s equivalent behavior.
    #[cfg(feature = "h264")]
    #[test]
    fn test_avc420_periodic_idr_state_machine() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc420Encoder::new(config));

        // Disabled by default: never due, regardless of elapsed time.
        assert!(!encoder.is_periodic_idr_due());

        // A request fires exactly once, on the very next encode.
        encoder.request_idr();
        assert!(encoder.is_periodic_idr_due());

        let width = 16u32;
        let height = 16u32;
        let bgra_data = vec![0u8; (width * height * 4) as usize];
        encoder
            .encode_bgra(&bgra_data, width, height, 0)
            .expect("encode should succeed");
        assert!(
            !encoder.is_periodic_idr_due(),
            "a one-shot IDR request must be consumed by the next encode, not persist"
        );

        // A short periodic interval fires once elapsed, without an explicit request.
        encoder.configure_periodic_idr(1);
        assert!(
            !encoder.is_periodic_idr_due(),
            "the timer was just reset by configure_periodic_idr"
        );
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(encoder.is_periodic_idr_due());
        assert!(encoder.ms_since_last_idr() >= 1000);

        encoder
            .encode_bgra(&bgra_data, width, height, 1)
            .expect("encode should succeed");
        assert!(
            encoder.ms_since_last_idr() < 1000,
            "encoding while due must reset the periodic timer"
        );

        // Disabling (interval 0) clears any due state.
        encoder.configure_periodic_idr(0);
        assert!(!encoder.is_periodic_idr_due());
    }

    /// MS-RDPEGFX 3.3.8.3.1 mandates full-range BT.709; before this fix,
    /// `encode_bgra` fed raw BGRA to `YUVBuffer::from_bgra8_source`, which
    /// hardcodes openh264's limited-range BT.601 matrix internally (luma
    /// clamped to 16-235). Round-trips a near-white frame through the real
    /// encoder and an independently-constructed decoder: the old, buggy
    /// conversion compresses luma 245 down to the 235 ceiling, while the
    /// fix keeps it close to 245, so staying clearly above 235 discriminates
    /// the fix from the bug it replaces.
    #[cfg(feature = "h264")]
    #[test]
    #[expect(
        unsafe_code,
        reason = "DynamicAPI::from_blob_path_unchecked is unsafe by design (cannot verify a \
                  dynamically-loaded shared library matches the bindings); mirrors the same \
                  precedent and justification as encode_diagnostics::self_test::Decoder::new"
    )]
    fn test_encode_bgra_preserves_full_luma_range() {
        use openh264::{
            decoder::{Decoder, DecoderConfig},
            formats::YUVSource,
        };
        use openh264_sys2::DynamicAPI;

        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc420Encoder::new(config));

        let width = 16u32;
        let height = 16u32;
        let mut bgra_data = vec![245u8; (width * height * 4) as usize];
        for px in bgra_data.as_chunks_mut::<4>().0 {
            px[3] = 255; // opaque alpha
        }

        let frame = require_openh264!(encoder.encode_bgra(&bgra_data, width, height, 0))
            .expect("first frame is an IDR and must produce output");

        // Independently-constructed decoder, deliberately not sharing any
        // state with the encoder, so this is a genuine round trip rather
        // than checking the encoder's own assumptions about itself.
        const CANDIDATES: &[&str] = &[
            "/usr/lib64/libopenh264.so",
            "/usr/lib/x86_64-linux-gnu/libopenh264.so",
            "/usr/lib/libopenh264.so",
            "/usr/lib64/libopenh264.so.7",
            "/usr/lib/x86_64-linux-gnu/libopenh264.so.7",
        ];
        let mut decoder = None;
        for path in CANDIDATES {
            // SAFETY: only tried against well-known system OpenH264 install
            // paths; any ABI mismatch surfaces as an init error here, not as
            // UB later, since the first call validates against the OpenH264
            // ABI. Mirrors `encode_diagnostics::self_test::Decoder::new`.
            let api = match unsafe { DynamicAPI::from_blob_path_unchecked(path) } {
                Ok(api) => api,
                Err(_) => continue,
            };
            if let Ok(d) = Decoder::with_api_config(api, DecoderConfig::new()) {
                decoder = Some(d);
                break;
            }
        }
        let Some(mut decoder) = decoder else {
            // No system OpenH264 available for the decode side; the encode
            // side already ran above, so skip the round-trip rather than
            // failing an environment that can encode but not decode.
            return;
        };

        let picture = decoder
            .decode(&frame.data)
            .expect("decoder should accept the encoder's own output")
            .expect("first frame is an IDR and must decode to a picture");

        let (y_stride, _, _) = picture.strides();
        let (w, h) = picture.dimensions();
        // Input luma is 245. A limited-range forward conversion (the bug)
        // compresses this toward the encoder's 16-235 ceiling; a full-range
        // conversion (the fix) keeps it close to the original 245. 240 sits
        // cleanly between the two, so it discriminates the bug from the fix
        // without being tight enough to flake on ordinary codec noise.
        for row in 0..h {
            for col in 0..w {
                let y = picture.y()[row * y_stride + col];
                assert!(
                    y > 240,
                    "luma at ({col},{row}) = {y}, compressed toward the limited-range ceiling (235)"
                );
            }
        }
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_invalid_dimensions() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc420Encoder::new(config));

        // Odd dimensions should fail
        let bgra_data = vec![0u8; 63 * 64 * 4];
        let result = encoder.encode_bgra(&bgra_data, 63, 64, 0);
        assert!(matches!(
            result,
            Err(EncoderError::InvalidDimensions { .. })
        ));
    }

    #[test]
    #[expect(
        deprecated,
        reason = "tests cover the deprecated annex_b_to_avc shim until callers migrate"
    )]
    fn test_annex_b_to_avc_4byte_start_code() {
        // Single NAL with 4-byte start code: 0x00 0x00 0x00 0x01 + NAL data
        let annex_b = vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1e];
        let avc = annex_b_to_avc(&annex_b);

        // Expected: 4-byte length (4) + NAL data
        assert_eq!(avc.len(), 8);
        // Length prefix: 0x00 0x00 0x00 0x04
        assert_eq!(&avc[0..4], &[0x00, 0x00, 0x00, 0x04]);
        // NAL data unchanged
        assert_eq!(&avc[4..8], &[0x67, 0x42, 0x00, 0x1e]);
    }

    #[test]
    #[expect(
        deprecated,
        reason = "tests cover the deprecated annex_b_to_avc shim until callers migrate"
    )]
    fn test_annex_b_to_avc_3byte_start_code() {
        // Single NAL with 3-byte start code: 0x00 0x00 0x01 + NAL data
        let annex_b = vec![0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80];
        let avc = annex_b_to_avc(&annex_b);

        // Expected: 4-byte length (4) + NAL data
        assert_eq!(avc.len(), 8);
        assert_eq!(&avc[0..4], &[0x00, 0x00, 0x00, 0x04]);
        assert_eq!(&avc[4..8], &[0x68, 0xce, 0x3c, 0x80]);
    }

    #[test]
    #[expect(
        deprecated,
        reason = "tests cover the deprecated annex_b_to_avc shim until callers migrate"
    )]
    fn test_annex_b_to_avc_multiple_nals() {
        // Two NALs: SPS + PPS typical pattern
        // Note: NAL data must not contain sequences that look like start codes
        let annex_b = vec![
            // NAL 1: 4-byte start code + 3 bytes data (no 0x00 0x00 sequences)
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x1e,
            // NAL 2: 3-byte start code + 2 bytes data
            0x00, 0x00, 0x01, 0x68, 0xce,
        ];
        let avc = annex_b_to_avc(&annex_b);

        // First NAL: length 3 + data
        assert_eq!(&avc[0..4], &[0x00, 0x00, 0x00, 0x03]);
        assert_eq!(&avc[4..7], &[0x67, 0x42, 0x1e]);

        // Second NAL: length 2 + data
        assert_eq!(&avc[7..11], &[0x00, 0x00, 0x00, 0x02]);
        assert_eq!(&avc[11..13], &[0x68, 0xce]);
    }

    #[test]
    #[expect(
        deprecated,
        reason = "tests cover the deprecated annex_b_to_avc shim until callers migrate"
    )]
    fn test_annex_b_to_avc_empty() {
        let annex_b: Vec<u8> = vec![];
        let avc = annex_b_to_avc(&annex_b);
        assert!(avc.is_empty());
    }

    #[test]
    #[expect(
        deprecated,
        reason = "tests cover the deprecated annex_b_to_avc shim until callers migrate"
    )]
    fn test_annex_b_to_avc_no_start_code() {
        // Data without start code should produce empty output
        let annex_b = vec![0x67, 0x42, 0x00, 0x1e];
        let avc = annex_b_to_avc(&annex_b);
        assert!(avc.is_empty());
    }

    #[test]
    fn test_align_to_16() {
        assert_eq!(align_to_16(0), 0);
        assert_eq!(align_to_16(1), 16);
        assert_eq!(align_to_16(15), 16);
        assert_eq!(align_to_16(16), 16);
        assert_eq!(align_to_16(17), 32);
        assert_eq!(align_to_16(1920), 1920); // Already aligned
        assert_eq!(align_to_16(1080), 1088); // Needs padding
        assert_eq!(align_to_16(1921), 1936);
    }

    // Note: Avc420Region and create_avc420_bitmap_stream tests are in ironrdp-egfx
}
