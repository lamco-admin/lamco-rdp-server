//! AVC444 H.264 4:4:4 Encoder
//!
//! Encodes BGRA frames to dual YUV420 H.264 bitstreams for AVC444 transmission.
//!
//! # Architecture
//!
//! AVC444 encoding works by splitting YUV444 into two YUV420 streams:
//!
//! ```text
//! BGRA Frame
//!     │
//!     ▼
//! ┌────────────────────┐
//! │ BGRA → YUV444      │  (color_convert.rs)
//! │ BT.709 or BT.601   │
//! └────────────────────┘
//!     │
//!     ▼
//! ┌────────────────────┐
//! │ YUV444 → Dual      │  (yuv444_packing.rs)
//! │   YUV420 Views     │
//! └────────────────────┘
//!     │         │
//!     ▼         ▼
//! ┌───────┐ ┌───────┐
//! │ Main  │ │ Aux   │
//! │ View  │ │ View  │
//! └───────┘ └───────┘
//!     │         │
//!     ▼         ▼
//! ┌───────┐ ┌───────┐
//! │OpenH264│ │OpenH264│  (dual encoders)
//! └───────┘ └───────┘
//!     │         │
//!     ▼         ▼
//! Stream 1   Stream 2
//! (Main)     (Auxiliary)
//! ```
//!
//! # Memory Usage
//!
//! - Two OpenH264 encoder instances: ~10-20MB each
//! - YUV444 buffers: ~6MB per 1080p frame
//! - Total: ~30-40MB for 1080p encoding
//!
//! # Performance
//!
//! With SIMD color conversion and optimized packing:
//! - 1080p: ~15-25ms total encode time
//! - 720p: ~8-12ms total encode time
//!
//! # MS-RDPEGFX Reference
//!
//! See MS-RDPEGFX Section 3.3.8.3.2 for the AVC444 specification.

#[cfg(feature = "h264")]
use tracing::{debug, info, trace, warn};

#[cfg(feature = "h264")]
use super::openh264_compat;
use super::{
    color_convert::ColorMatrix,
    color_space::ColorSpaceConfig,
    encoder::{EncoderConfig, EncoderError, EncoderResult},
};
#[cfg(feature = "h264")]
use super::{
    color_convert::{Yuv444Frame, bgra_to_yuv444_into},
    yuv444_packing::{Yuv420Frame, pack_dual_views_into},
};

/// AVC444 encoded frame (dual H.264 bitstreams)
///
/// # Auxiliary view omission
///
/// The auxiliary view is left out of a frame whose chroma detail hasn't
/// changed enough to be worth its bandwidth, and the frame goes out with LC=1
/// (luma only). A conforming client does not reuse an earlier auxiliary view
/// for it: MS-RDPEGFX 3.3.8.3.2 has it convert the updated macroblocks as
/// 4:2:0 from the main view alone. Once the picture holds still the encoder
/// sends the auxiliary view on its own, LC=2 (`chroma_only`), which the client
/// combines with the luma it already has and so gets full chroma back.
#[derive(Debug)]
pub struct Avc444Frame {
    /// Main view bitstream (full luma + subsampled chroma), or the auxiliary
    /// view alone when `chroma_only` is set.
    pub stream1_data: Vec<u8>,

    /// Auxiliary view bitstream (the chroma detail 4:2:0 leaves out)
    ///
    /// - `Some(data)`: Both views are present (LC=0)
    /// - `None`: The main view alone (LC=1), or with `chroma_only` the
    ///   auxiliary view alone in `stream1_data` (LC=2)
    pub stream2_data: Option<Vec<u8>>,

    /// `stream1_data` is the auxiliary view of the picture whose main view
    /// was sent last, to go out with LC=2 (MS-RDPEGFX 2.2.4.5).
    pub chroma_only: bool,

    /// Whether this is a keyframe (IDR): of the main view, or of the
    /// auxiliary view in a `chroma_only` frame.
    pub is_keyframe: bool,

    /// Frame timestamp in milliseconds
    pub timestamp_ms: u64,

    /// Total encoded size (stream1 + stream2 if present)
    ///
    /// When stream2 is omitted, this only reflects main stream size,
    /// providing accurate bandwidth measurement
    pub total_size: usize,

    /// Encoding time breakdown (for performance monitoring)
    pub timing: Avc444Timing,
}

/// Timing breakdown for AVC444 encoding
#[derive(Debug, Clone, Default)]
pub struct Avc444Timing {
    /// Time for BGRA → YUV444 conversion (ms)
    pub color_convert_ms: f32,
    /// Time for YUV444 → dual YUV420 packing (ms)
    pub packing_ms: f32,
    /// Time for dual H.264 encoding (ms)
    pub encoding_ms: f32,
    /// Total time (ms)
    pub total_ms: f32,
}

/// AVC444 encoder statistics
#[derive(Debug, Clone)]
pub struct Avc444Stats {
    /// Total AVC444 frames produced
    pub frames_encoded: u64,
    /// Total bytes encoded (both streams)
    pub bytes_encoded: u64,
    /// Average encoding time (ms)
    pub avg_encode_time_ms: f32,
    /// Configured bitrate (kbps)
    pub bitrate_kbps: u32,
    /// Color matrix in use
    pub color_matrix: ColorMatrix,
}

/// AVC444 Encoder
///
/// Encodes BGRA frames to dual YUV420 H.264 bitstreams for AVC444 transmission.
///
/// # Usage
///
/// ```rust,ignore
/// use lamco_rdp_server::egfx::{Avc444Encoder, EncoderConfig};
///
/// let config = EncoderConfig::default();
/// let mut encoder = Avc444Encoder::new(config)?;
///
/// let frame = encoder.encode_bgra(&bgra_data, 1920, 1080, timestamp)?;
/// if let Some(frame) = frame {
///     // Send frame.stream1_data and frame.stream2_data via EGFX
/// }
/// ```
/// Send-safe proxy to the VA-API AVC444 encoder running on its own thread.
///
/// `VaapiEncoder` is `!Send` (thread-affine VA handles), but the display
/// pipeline is a `tokio::spawn`'d future that must be `Send`, so the encoder
/// lives on a dedicated thread behind [`HardwareEncoderThread`]. Main and aux
/// subframes are issued back to back on that one thread, preserving the
/// single-encoder unified DPB that MS-RDPEGFX § 3.3.8.3.2 requires.
#[cfg(all(
    feature = "h264",
    any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video")
))]
struct HardwareBackendProxy {
    thread: crate::hardware::HardwareEncoderThread,
    /// Macroblock-aligned encode dimensions. The VA-API backend signals no
    /// frame cropping, so each view is edge-padded to these before upload.
    aligned_width: u32,
    aligned_height: u32,
    /// Set by `force_keyframe`; folded into the next (main) subframe's IDR flag.
    pending_idr: bool,
}

#[cfg(all(
    feature = "h264",
    any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video")
))]
impl HardwareBackendProxy {
    fn encode_view(
        &mut self,
        view: &Yuv420Frame,
        timestamp_ms: i64,
        force_idr: bool,
    ) -> EncoderResult<(Vec<u8>, bool)> {
        // Both views are the same size, so the buffer that carried the last one carries this one.
        let mut nv12 = self.thread.take_spare();
        i420_to_nv12_into(
            view,
            self.aligned_width as usize,
            self.aligned_height as usize,
            &mut nv12,
        );
        let force = force_idr || std::mem::take(&mut self.pending_idr);
        match self.thread.encode_nv12(
            nv12,
            self.aligned_width,
            self.aligned_height,
            timestamp_ms as u64,
            force,
        ) {
            Ok(Some(result)) => Ok(result),
            // An encoder skip (rate control) is reported as an empty subframe;
            // the caller treats that as an omitted aux.
            Ok(None) => Ok((Vec::new(), false)),
            Err(msg) => Err(EncoderError::EncodeFailed(format!(
                "hardware encode failed: {msg}"
            ))),
        }
    }
}

/// H.264 backend for the AVC444 dual-view encoder.
///
/// Both subframes MUST be encoded by the same encoder (MS-RDPEGFX § 3.3.8.3.2),
/// so a single backend instance encodes Main then Aux sequentially, sharing one
/// DPB. The software backend is OpenH264; the hardware backend is a single
/// VA-API encoder driven, on its own thread, through its NV12 entry point.
#[cfg(feature = "h264")]
enum Avc444Backend {
    Software(openh264_compat::VersionedEncoder),
    #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
    Hardware(HardwareBackendProxy),
}

#[cfg(feature = "h264")]
impl Avc444Backend {
    /// Encode one YUV420 subframe. `force_idr` requests an IDR for this
    /// subframe. Returns `(bitstream, is_keyframe)`; an empty bitstream means the
    /// encoder skipped the frame (rate control), which the caller treats as an
    /// omitted aux so encoder and decoder DPBs stay in sync.
    fn encode_view(
        &mut self,
        view: &Yuv420Frame,
        w: i32,
        h: i32,
        timestamp_ms: i64,
        force_idr: bool,
    ) -> EncoderResult<(Vec<u8>, bool)> {
        match self {
            Avc444Backend::Software(encoder) => {
                if force_idr {
                    encoder.force_intra_frame();
                }
                let strides = view.strides();
                let encoded = encoder
                    .encode(
                        view.y_plane(),
                        view.u_plane(),
                        view.v_plane(),
                        strides.0 as i32,
                        strides.1 as i32,
                        strides.2 as i32,
                        w,
                        h,
                        timestamp_ms,
                    )
                    .map_err(|e| {
                        EncoderError::EncodeFailed(format!("subframe encoding failed: {e}"))
                    })?;
                Ok((encoded.to_vec(), encoded.is_keyframe()))
            }
            #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
            Avc444Backend::Hardware(proxy) => proxy.encode_view(view, timestamp_ms, force_idr),
        }
    }

    fn force_keyframe(&mut self) {
        match self {
            Avc444Backend::Software(encoder) => encoder.force_intra_frame(),
            #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
            Avc444Backend::Hardware(proxy) => proxy.pending_idr = true,
        }
    }

    /// Apply a new target bitrate without a resolution change. No-op if the
    /// value hasn't actually changed (software path); hardware forwards to
    /// its dedicated thread on a best-effort basis.
    fn set_bitrate_bps(&mut self, bitrate_bps: u32) {
        match self {
            Avc444Backend::Software(encoder) => {
                if let Err(e) = encoder.set_bitrate_bps(bitrate_bps) {
                    warn!("Failed to apply adapted bitrate to software AVC444 encoder: {e}");
                }
            }
            #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
            Avc444Backend::Hardware(proxy) => proxy.thread.set_bitrate(bitrate_bps / 1000),
        }
    }

    fn set_qp_floor(&mut self, floor: Option<u32>) {
        match self {
            Avc444Backend::Software(encoder) => {
                let floor = floor.map(|qp| i32::try_from(qp).unwrap_or(i32::MAX));
                if let Err(e) = encoder.set_qp_floor(floor) {
                    warn!("Failed to apply adapted QP floor to software AVC444 encoder: {e}");
                }
            }
            #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
            Avc444Backend::Hardware(proxy) => proxy.thread.set_qp_floor(floor),
        }
    }
}

/// Repack planar I420 into contiguous NV12 (Y plane then interleaved UV),
/// edge-padding to `(dst_w, dst_h)` when the source is smaller. The VA-API
/// backend signals no frame cropping, so encode dimensions are macroblock
/// aligned and the last valid row/column is replicated into the padding to
/// avoid hard edges the encoder would otherwise spend bits on.
#[cfg(all(
    feature = "h264",
    any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video")
))]
fn i420_to_nv12_into(view: &Yuv420Frame, dst_w: usize, dst_h: usize, nv12: &mut Vec<u8>) {
    let (src_w, src_h) = view.dimensions();
    let (y_stride, u_stride, v_stride) = view.strides();
    let y = view.y_plane();
    let u = view.u_plane();
    let v = view.v_plane();

    let cw = dst_w / 2;
    let ch = dst_h / 2;
    let src_cw = src_w / 2;
    let src_ch = src_h / 2;
    // Every byte of both planes is written below, so a kept buffer of the right size is used as it is.
    let nv12_len = dst_w * dst_h + 2 * cw * ch;
    if nv12.len() != nv12_len {
        nv12.clear();
        nv12.resize(nv12_len, 0);
    }

    for row in 0..dst_h {
        let src_row = row.min(src_h - 1);
        let src = &y[src_row * y_stride..src_row * y_stride + src_w];
        let dst = &mut nv12[row * dst_w..row * dst_w + dst_w];
        dst[..src_w].copy_from_slice(src);
        let last = src[src_w - 1];
        for px in &mut dst[src_w..] {
            *px = last;
        }
    }

    let uv_off = dst_w * dst_h;
    for row in 0..ch {
        let src_row = row.min(src_ch - 1);
        let u_row = &u[src_row * u_stride..src_row * u_stride + src_cw];
        let v_row = &v[src_row * v_stride..src_row * v_stride + src_cw];
        let dst = &mut nv12[uv_off + row * cw * 2..uv_off + row * cw * 2 + cw * 2];
        for col in 0..cw {
            let sc = col.min(src_cw - 1);
            dst[col * 2] = u_row[sc];
            dst[col * 2 + 1] = v_row[sc];
        }
    }
}

/// The frame's planes, kept between frames: its 4:4:4 conversion and the two 4:2:0 views
/// packed from it. They are megabytes each, and allocated per frame they stay in glibc's
/// arena for the thread that encoded the frame.
#[cfg(feature = "h264")]
struct Avc444Planes {
    yuv444: Yuv444Frame,
    main: Yuv420Frame,
    aux: Yuv420Frame,
}

#[cfg(feature = "h264")]
impl Default for Avc444Planes {
    fn default() -> Self {
        Self {
            yuv444: Yuv444Frame::new(0, 0),
            main: Yuv420Frame::new(0, 0),
            aux: Yuv420Frame::new(0, 0),
        }
    }
}

#[cfg(feature = "h264")]
pub struct Avc444Encoder {
    /// The planes of the frame being encoded (see [`Avc444Planes`]).
    planes: Avc444Planes,

    /// SINGLE H.264 encoder for BOTH Main and Aux subframes
    ///
    /// MS-RDPEGFX spec requirement: "The two subframe bitstreams MUST be
    /// encoded using the same H.264 encoder" (Section 3.3.8.3.2)
    ///
    /// This ensures unified DPB (Decoded Picture Buffer) timeline between
    /// Main and Aux, preventing cross-stream reference corruption.
    backend: Avc444Backend,

    /// Configuration
    config: EncoderConfig,

    /// Color space configuration (includes matrix + VUI parameters)
    color_space: ColorSpaceConfig,

    /// Color matrix for RGB→YUV conversion (derived from color_space)
    color_matrix: ColorMatrix,

    /// Frame counter
    frame_count: u64,

    /// Total bytes encoded
    bytes_encoded: u64,

    /// Sum of encoding times (for average calculation)
    total_encode_time_ms: f64,

    /// Current H.264 level
    current_level: Option<super::h264_level::H264Level>,

    // === DIAGNOSTIC FLAGS ===
    /// Force all frames to be keyframes (disable P-frames)
    /// Set to true to diagnose P-frame specific color issues
    force_all_keyframes: bool,

    // === PHASE 1: AUX OMISSION (BANDWIDTH OPTIMIZATION) ===
    /// Per-block signatures of the last encoded auxiliary frame, for change
    /// detection. None = no aux encoded yet.
    last_aux_blocks: Option<Vec<u64>>,

    /// Number of frames since last auxiliary update
    /// Used to enforce max_aux_interval refresh policy
    frames_since_aux: u32,

    /// See `aux_refresh_pending`.
    aux_stale: bool,

    /// A frame went out without its auxiliary view since the last one that
    /// had it, so the client shows that picture at 4:2:0. See
    /// `chroma_refresh_pending`.
    chroma_owed: bool,

    /// Signature of the BGRA picture whose main view was encoded last, to
    /// tell when the picture is still the one the client has the luma of.
    last_main_signature: Option<u64>,

    /// Maximum frames between auxiliary updates (forced refresh)
    /// Default: 30 frames (1 second @ 30fps)
    /// Range: 1-120 frames
    /// - Lower (10-20): Higher quality, more bandwidth, responsive to color changes
    /// - Medium (30-40): Balanced, recommended for most content
    /// - Higher (60-120): Lower bandwidth, acceptable for static/slow-changing content
    max_aux_interval: u32,

    /// Threshold for detecting auxiliary content changes (0.0-1.0)
    /// Fraction of 16x16 aux blocks that must differ to trigger an aux update
    /// - 0.0: Any change triggers update (highest quality, most bandwidth)
    /// - 0.05: 5% of the frame changed (balanced, recommended)
    /// - 0.1: 10% of the frame changed (aggressive omission, lowest bandwidth)
    aux_change_threshold: f32,

    /// Force auxiliary stream to IDR when reintroducing after omission
    /// Default: true (safe mode - prevents aux P-frames from referencing stale frames)
    /// - true: Always IDR when aux returns (robust, recommended)
    /// - false: Allow aux P-frames (experimental, may reduce quality)
    force_aux_idr_on_return: bool,

    /// Enable auxiliary stream omission (LC field optimization)
    /// Default: false initially (for gradual rollout)
    /// When true: implements FreeRDP-proven bandwidth optimization
    /// When false: always sends both streams (current all-I behavior)
    enable_aux_omission: bool,

    // === PERIODIC IDR (ARTIFACT RECOVERY) ===
    /// Time of last IDR keyframe (for periodic forced IDR)
    last_idr_time: std::time::Instant,

    /// Interval in seconds for forced IDR keyframes (0 = disabled)
    /// Forces full IDR at regular intervals to clear accumulated artifacts.
    /// Recommended: 5-10 seconds for VDI, 2-3 for unreliable networks.
    periodic_idr_interval_secs: u32,

    /// Flag to force next frame as IDR (set by client PLI or periodic timer)
    force_next_idr: bool,

    /// Flag to force aux inclusion on next frame (set when periodic IDR fires)
    /// This bypasses aux omission to ensure BOTH streams refresh together
    force_aux_on_next_frame: bool,

    /// Optional diagnostics — TRACE NAL hex dump (always-on within encoder),
    /// H.264 file dump (config-gated), and decoder self-test (config-gated).
    /// None when both opt-in flags are off (zero per-frame cost).
    diagnostics: Option<std::sync::Arc<super::encode_diagnostics::EncodeDiagnostics>>,
}

/// Derive the H.264 VUI signaling from a `ColorSpaceConfig`.
///
/// `full_range` is derived from `color_space.matrix.is_limited_range()`,
/// the matrix's actual pixel-math behavior, NOT from `color_space.range`.
/// `color_convert::bgra_to_yuv444` only produces limited-range output for
/// `ColorMatrix::OpenH264`; `BT601`/`BT709` are always full-range regardless
/// of what `range` a caller sets on `ColorSpaceConfig` (`BT709_LIMITED`/
/// `BT601_LIMITED` request a combination the software conversion path
/// cannot actually produce). Signaling VUI from the field a caller can
/// freely mismatch, rather than from what the encoder actually emits,
/// would tell a spec-conformant decoder to apply the wrong inverse
/// transform.
#[cfg(feature = "h264")]
pub(crate) fn vui_from_color_space(color_space: &ColorSpaceConfig) -> openh264_compat::VuiConfig {
    openh264_compat::VuiConfig {
        enabled: true,
        full_range: !color_space.matrix.is_limited_range(),
        colour_primaries: color_space.vui_colour_primaries(),
        transfer_characteristics: color_space.vui_transfer_characteristics(),
        matrix_coefficients: color_space.vui_matrix_coefficients(),
    }
}

#[cfg(feature = "h264")]
impl Avc444Encoder {
    pub fn new(config: EncoderConfig) -> EncoderResult<Self> {
        // Determine color space configuration: use explicit config if
        // provided, otherwise fall back to the spec-mandated default.
        // MS-RDPEGFX 3.3.8.3.1 mandates full-range BT.709 for AVC420/AVC444
        // color conversion unconditionally; there is no resolution-based
        // carve-out to make here regardless of whether dimensions are known.
        let color_space = config.color_space.unwrap_or(ColorSpaceConfig::BT709_FULL);
        let color_matrix = color_space.matrix;

        // Calculate appropriate H.264 level if dimensions provided
        let level = config
            .width
            .zip(config.height)
            .map(|(w, h)| super::h264_level::H264Level::for_config(w, h, config.max_fps));

        // Build VuiConfig from ColorSpaceConfig for H.264 SPS signaling
        let vui = vui_from_color_space(&color_space);

        // High complexity for better text sharpness, scene change detect disabled
        // so IDRs come from our periodic-IDR scheduler rather than OpenH264's heuristic.
        let compat_config = openh264_compat::EncoderConfig {
            bitrate_bps: config.bitrate_kbps * 1000,
            max_frame_rate: config.max_fps,
            usage_type: config.content_mode.usage_type(),
            num_threads: config.encoder_threads,
            enable_skip_frame: config.enable_skip_frame,
            max_qp: config.qp_max as i32,
            min_qp: config.qp_min as i32,
            complexity: openh264_compat::HIGH_COMPLEXITY,
            enable_scene_change_detect: false,
            level_idc: level.map(|l| l.to_openh264_level_idc()),
            vui,
            ..openh264_compat::EncoderConfig::default()
        };

        info!(
            "AVC444: High complexity, QP [{}, {}], VUI enabled, content mode {:?}",
            config.qp_min, config.qp_max, config.content_mode
        );

        // Create SINGLE encoder for both Main and Aux (MS-RDPEGFX spec compliant)
        let api = super::encoder::load_openh264_api()?;
        info!("AVC444: {}", api.capabilities);
        let encoder = openh264_compat::VersionedEncoder::new(api, compat_config).map_err(|e| {
            EncoderError::InitFailed(format!("AVC444 single encoder init failed: {e}"))
        })?;

        debug!(
            "Created AVC444 SINGLE encoder: {} color space, {}kbps, level={:?}",
            color_space.description(),
            config.bitrate_kbps,
            level
        );
        info!(
            "AVC444: VUI enabled ({}, primaries={}, transfer={}, matrix={})",
            if color_matrix.is_limited_range() {
                "limited range"
            } else {
                "full range"
            },
            color_space.vui_colour_primaries(),
            color_space.vui_transfer_characteristics(),
            color_space.vui_matrix_coefficients()
        );

        Ok(Self::assemble(
            config,
            color_space,
            color_matrix,
            level,
            Avc444Backend::Software(encoder),
        ))
    }

    /// Assemble the encoder around a chosen backend. Shared by `new` (OpenH264)
    /// and `new_hardware` (VA-API) so the field defaults live in one place.
    fn assemble(
        config: EncoderConfig,
        color_space: ColorSpaceConfig,
        color_matrix: ColorMatrix,
        level: Option<super::h264_level::H264Level>,
        backend: Avc444Backend,
    ) -> Self {
        Self {
            planes: Avc444Planes::default(),
            backend,
            config,
            color_space,
            color_matrix,
            frame_count: 0,
            bytes_encoded: 0,
            total_encode_time_ms: 0.0,
            current_level: level,
            // DIAGNOSTIC FLAG: Force all keyframes to disable P-frame inter-prediction
            force_all_keyframes: false,
            // Phase 1: Aux omission defaults, overridden by configure_aux_omission()
            last_aux_blocks: None,
            frames_since_aux: 0,
            aux_stale: false,
            chroma_owed: false,
            last_main_signature: None,
            max_aux_interval: 30,
            aux_change_threshold: 0.05,
            force_aux_idr_on_return: false,
            enable_aux_omission: false,
            // Periodic IDR defaults, overridden by configure_periodic_idr()
            last_idr_time: std::time::Instant::now(),
            periodic_idr_interval_secs: 5,
            force_next_idr: false,
            force_aux_on_next_frame: false,
            diagnostics: None,
        }
    }

    /// Create an AVC444 encoder backed by a single hardware H.264 encoder.
    ///
    /// Both subframes run through this one encoder (MS-RDPEGFX § 3.3.8.3.2). It
    /// is built at the config's macroblock-aligned dimensions with no frame
    /// cropping (see `pad_bgra_edge` in `encoder.rs`). AVC444 drives the IDR
    /// cadence itself and needs pre-formed NV12, so it requires a backend with
    /// a real `encode_nv12` — VA-API is the only one today (see
    /// `HardwareEncoder::supports_nv12`). Any backend without it is rejected
    /// so the caller falls back to software AVC444 rather than failing
    /// mid-stream.
    #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
    pub fn new_hardware(
        config: EncoderConfig,
        hw_config: &crate::config::HardwareEncodingConfig,
    ) -> EncoderResult<Self> {
        let width = config.width.ok_or_else(|| {
            EncoderError::InitFailed("hardware AVC444 requires known dimensions".to_string())
        })?;
        let height = config.height.ok_or_else(|| {
            EncoderError::InitFailed("hardware AVC444 requires known dimensions".to_string())
        })?;

        let w32 = u32::from(width);
        let h32 = u32::from(height);

        // The encoder is built on its own thread (hardware handles are !Send).
        // spawn() blocks until construction succeeds or fails, so a failure
        // falls back to software here rather than mid-stream.
        let thread = crate::hardware::HardwareEncoderThread::spawn_nv12(hw_config, w32, h32)
            .map_err(EncoderError::InitFailed)?;

        // Full-range BT.709 at every resolution, as the software encoder does (MS-RDPEGFX
        // 3.3.8.3.1 has no resolution carve-out and clients decode with that fixed matrix).
        let color_space = config.color_space.unwrap_or(ColorSpaceConfig::BT709_FULL);
        let color_matrix = color_space.matrix;
        let level = config
            .width
            .zip(config.height)
            .map(|(w, h)| super::h264_level::H264Level::for_config(w, h, config.max_fps));

        info!(
            "AVC444: {} hardware encoder at {}×{}, QP [{}, {}]",
            thread.backend_name(),
            width,
            height,
            config.qp_min,
            config.qp_max
        );

        Ok(Self::assemble(
            config,
            color_space,
            color_matrix,
            level,
            Avc444Backend::Hardware(HardwareBackendProxy {
                thread,
                aligned_width: w32,
                aligned_height: h32,
                pending_idr: false,
            }),
        ))
    }

    /// Attach encoder diagnostics. Called once after construction by the
    /// display handler when the operator has enabled diagnostics in config.
    /// Name of the active encode backend, for telemetry.
    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            Avc444Backend::Software(_) => "openh264",
            #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
            Avc444Backend::Hardware(proxy) => proxy.thread.backend_name(),
        }
    }

    /// Mirrors `Avc420Encoder::set_diagnostics` so both encoders share the
    /// same opt-in surface from the caller's perspective.
    pub fn set_diagnostics(
        &mut self,
        diagnostics: Option<std::sync::Arc<super::encode_diagnostics::EncodeDiagnostics>>,
    ) {
        self.diagnostics = diagnostics;
    }

    /// Create encoder with specific color matrix
    ///
    /// **Deprecated**: Use `EncoderConfig::with_color_space()` instead for full VUI support.
    /// This method only affects the conversion matrix, not VUI signaling.
    #[deprecated(note = "Use EncoderConfig::with_color_space() for full VUI support")]
    pub fn with_color_matrix(config: EncoderConfig, matrix: ColorMatrix) -> EncoderResult<Self> {
        let mut encoder = Self::new(config)?;
        encoder.color_matrix = matrix;
        Ok(encoder)
    }

    pub fn with_color_space(
        mut config: EncoderConfig,
        color_space: ColorSpaceConfig,
    ) -> EncoderResult<Self> {
        config.color_space = Some(color_space);
        Self::new(config)
    }

    /// Configure Phase 1 auxiliary omission parameters
    ///
    /// Call this after `new()` to apply configuration from EgfxConfig.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let mut encoder = Avc444Encoder::new(config)?;
    /// encoder.configure_aux_omission(true, 30, 0.05, true);
    /// ```
    pub fn configure_aux_omission(
        &mut self,
        enable: bool,
        max_interval: u32,
        change_threshold: f32,
        force_idr_on_return: bool,
    ) {
        self.enable_aux_omission = enable;
        self.max_aux_interval = max_interval.clamp(1, 120);
        self.aux_change_threshold = change_threshold.clamp(0.0, 1.0);
        self.force_aux_idr_on_return = force_idr_on_return;

        debug!(
            "AVC444 aux omission configured: enabled={}, max_interval={}, threshold={:.2}, force_idr={}",
            enable, self.max_aux_interval, self.aux_change_threshold, force_idr_on_return
        );

        if enable {
            info!(
                "🎬 Phase 1 AUX OMISSION ENABLED: max_interval={}frames, force_idr_on_return={}",
                self.max_aux_interval, force_idr_on_return
            );
        }
    }

    /// Shrink the aux-omission interval temporarily for stress recovery.
    ///
    /// AVC444's aux-stream omission saves bandwidth when consecutive frames
    /// have similar chroma — by default we omit aux for up to `max_aux_interval`
    /// frames. Under load this delays full-chroma refresh, increasing the
    /// window during which a decoder error in main can persist.
    ///
    /// Under detected stress (called from the display loop's stress-IDR
    /// trigger path), shrink the effective interval so aux refreshes more
    /// frequently. The cap is the original configured value — we never
    /// extend, only shrink.
    ///
    /// Returns the previous interval so the caller can restore later.
    pub fn set_aux_max_interval(&mut self, max_interval: u32) -> u32 {
        let prev = self.max_aux_interval;
        self.max_aux_interval = max_interval.clamp(1, 120);
        if self.max_aux_interval != prev {
            debug!(
                from = prev,
                to = self.max_aux_interval,
                "AVC444: aux max_interval changed"
            );
        }
        prev
    }

    /// Current aux-omission interval (frames). Used by stress logic to decide
    /// whether to shrink or restore.
    pub fn aux_max_interval(&self) -> u32 {
        self.max_aux_interval
    }

    /// Elapsed time since the last IDR, in milliseconds.
    ///
    /// Used by display-loop stress detection to decide whether an early-IDR
    /// request is worthwhile (vs. one already pending or just-emitted).
    pub fn ms_since_last_idr(&self) -> u64 {
        self.last_idr_time.elapsed().as_millis() as u64
    }

    /// Configure periodic IDR keyframe insertion
    ///
    /// Forces a full IDR keyframe at regular intervals to clear accumulated
    /// compression artifacts. This is especially important for VDI where
    /// artifacts from window movement can persist.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let mut encoder = Avc444Encoder::new(config)?;
    /// encoder.configure_periodic_idr(5); // Force IDR every 5 seconds
    /// ```
    pub fn configure_periodic_idr(&mut self, interval_secs: u32) {
        self.periodic_idr_interval_secs = interval_secs;
        self.last_idr_time = std::time::Instant::now();

        if interval_secs > 0 {
            info!(
                "🎬 Periodic IDR ENABLED: interval={}s (clears artifacts automatically)",
                interval_secs
            );
        } else {
            debug!("Periodic IDR disabled");
        }
    }

    /// Request immediate IDR keyframe (for client PLI - Picture Loss Indication)
    ///
    /// Called when the client reports visual artifacts or packet loss.
    /// The next encoded frame will be a full IDR keyframe.
    pub fn request_idr(&mut self) {
        self.force_next_idr = true;
        debug!("IDR requested (PLI or manual trigger)");
    }

    /// Check if periodic IDR is due (non-consuming check)
    ///
    /// This allows callers to know if the next encode will trigger a periodic IDR
    /// WITHOUT actually triggering it. Useful for forcing full-frame damage when
    /// periodic IDR is about to fire, ensuring the entire screen gets refreshed.
    pub fn is_periodic_idr_due(&self) -> bool {
        if self.force_next_idr {
            return true;
        }
        if self.periodic_idr_interval_secs > 0 {
            let elapsed = self.last_idr_time.elapsed();
            return elapsed
                >= std::time::Duration::from_secs(self.periodic_idr_interval_secs as u64);
        }
        false
    }

    /// Check if we should force an IDR frame due to periodic interval or PLI
    ///
    /// When this returns true, it also sets `force_aux_on_next_frame` to ensure
    /// BOTH streams (Main + Aux) get refreshed. This is critical for clearing
    /// artifacts - if we only IDR the Main stream while omitting Aux, the client
    /// reuses its cached aux which may contain artifacts.
    fn should_force_idr(&mut self) -> bool {
        // Check PLI request first
        if self.force_next_idr {
            self.force_next_idr = false;
            self.force_aux_on_next_frame = true; // Force aux to clear ALL artifacts
            self.last_idr_time = std::time::Instant::now();
            info!("Forcing IDR (client PLI request) - both Main and Aux will refresh");
            return true;
        }

        // Check periodic interval. The timer is GATED on a frame arriving at
        // the encoder — if the pipeline is backpressured or PipeWire pauses,
        // the next "fire" only happens when the next frame comes through.
        // Log the delta between configured interval and actual elapsed so
        // operators can tell "5s timer fired late" from "5s timer broken."
        if self.periodic_idr_interval_secs > 0 {
            let elapsed = self.last_idr_time.elapsed();
            let target = std::time::Duration::from_secs(self.periodic_idr_interval_secs as u64);
            if elapsed >= target {
                let drift_ms = elapsed.saturating_sub(target).as_millis();
                self.last_idr_time = std::time::Instant::now();
                self.force_aux_on_next_frame = true; // Force aux to clear ALL artifacts
                info!(
                    "Forcing periodic IDR (elapsed={}ms, target={}ms, drift={}ms over schedule) — BOTH Main and Aux refreshing",
                    elapsed.as_millis(),
                    target.as_millis(),
                    drift_ms,
                );
                return true;
            }
        }

        false
    }

    pub fn encode_bgra(
        &mut self,
        bgra_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> EncoderResult<Option<Avc444Frame>> {
        // The planes leave the encoder for the length of the call, so the encode can borrow
        // them beside `&mut self`, and go back whatever the outcome.
        let mut planes = std::mem::take(&mut self.planes);
        let encoded = self.encode_planes(&mut planes, bgra_data, width, height, timestamp_ms);
        self.planes = planes;
        encoded
    }

    #[expect(clippy::unwrap_used, reason = "timing subtraction is always valid")]
    fn encode_planes(
        &mut self,
        planes: &mut Avc444Planes,
        bgra_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> EncoderResult<Option<Avc444Frame>> {
        let start = std::time::Instant::now();

        // Validate dimensions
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

        // Step 1: BGRA → YUV444
        bgra_to_yuv444_into(
            bgra_data,
            width as usize,
            height as usize,
            self.color_matrix,
            &mut planes.yuv444,
        );
        let convert_time = start.elapsed();

        // Step 2: YUV444 → Dual YUV420
        pack_dual_views_into(&planes.yuv444, &mut planes.main, &mut planes.aux);
        let (main_yuv420, aux_yuv420) = (&planes.main, &planes.aux);
        let pack_time = start.elapsed().checked_sub(convert_time).unwrap();

        // Step 3: Encode both views using direct YUV input via version-aware FFI
        //
        // NOTE: We use logical dimensions (width x height) not actual buffer dimensions.
        // The YUV420 frames may have padded chroma planes for macroblock alignment,
        // but OpenH264 expects logical dimensions and will do its own padding internally.
        let (w, h) = (width as i32, height as i32);

        // The client has this picture's luma but not its chroma detail: send
        // the auxiliary view alone (LC=2) rather than the main view again. A
        // due IDR takes the normal path, which sends both views.
        let signature = self
            .enable_aux_omission
            .then(|| Self::picture_signature(&bgra_data[..expected_size]));
        if self.chroma_owed
            && signature.is_some()
            && signature == self.last_main_signature
            && !self.force_all_keyframes
            && !self.is_periodic_idr_due()
        {
            return self.encode_chroma_only(
                aux_yuv420,
                w,
                h,
                timestamp_ms,
                start,
                convert_time,
                pack_time,
            );
        }

        // === IDR DECISION FOR MAIN (periodic/PLI, or diagnostic all-keyframes) ===
        // should_force_idr() is called exactly once (it advances the periodic
        // timer); OR in the diagnostic all-keyframes flag.
        let force_main_idr = self.should_force_idr() || self.force_all_keyframes;
        if self.force_all_keyframes && self.frame_count == 0 {
            debug!("DIAGNOSTIC: force_all_keyframes=true - All frames will be IDR");
        }

        // === SINGLE ENCODER: SEQUENTIAL ENCODING (FreeRDP Pattern) ===
        //
        // MS-RDPEGFX Section 3.3.8.3.2: "The two subframe bitstreams MUST be
        // encoded using the same H.264 encoder". Main is encoded first and
        // updates the unified DPB that Aux then references. This holds for both
        // backends: the OpenH264 single encoder and a single VA-API encoder.
        //
        // 1. Encode Main subframe -> Updates unified DPB
        // 2. Encode Aux subframe -> SAME DPB, sequential call

        // Encode Main subframe FIRST (luma + subsampled chroma)
        let (stream1_data, main_is_keyframe) =
            self.backend
                .encode_view(main_yuv420, w, h, timestamp_ms as i64, force_main_idr)?;
        let main_frame_type_str = if main_is_keyframe { "IDR" } else { "P" };

        // === PHASE 1: AUXILIARY STREAM (CONDITIONALLY ENCODED) ===
        //
        // CRITICAL IMPLEMENTATION: "Don't encode what you don't send"
        //
        // This is the FreeRDP-proven bandwidth optimization pattern.
        // If aux hasn't changed, we:
        // 1. Don't encode it at all (skip encoder call entirely)
        // 2. Send LC=1 (luma only) to client, which shows the picture at
        //    4:2:0 (MS-RDPEGFX 3.3.8.3.2) until the auxiliary view follows,
        //    with the next frame that has it or alone once the picture is
        //    still (encode_chroma_only)
        //
        // This keeps encoder and decoder DPB timelines synchronized!
        //
        // Why this matters:
        // - If we encoded but didn't send: Encoder DPB contains frame decoder never saw
        // - Next aux P-frame would reference missing frame → corruption
        // - By not encoding: Both DPBs stay perfectly in sync

        let aux_blocks = if self.enable_aux_omission {
            Self::aux_block_signatures(aux_yuv420)
        } else {
            Vec::new()
        };
        let should_send_aux = self.should_send_aux(&aux_blocks, main_is_keyframe);

        // Only meaningful when the aux subframe is actually sent.
        let mut aux_is_keyframe = false;
        let stream2_data_opt = if should_send_aux {
            // Force aux IDR to stay in lockstep with a main IDR (both streams
            // refresh together, clearing artifacts), or when reintroducing aux
            // after omission so it does not reference frames the decoder evicted.
            let force_aux_idr = if main_is_keyframe {
                debug!("Forcing aux IDR to sync with main IDR (artifact clearing)");
                true
            } else if self.force_aux_idr_on_return && self.frames_since_aux > 0 {
                debug!(
                    "Forcing aux IDR on reintroduction (omitted for {} frames)",
                    self.frames_since_aux
                );
                true
            } else {
                false
            };

            // Encode Aux subframe SECOND with the SAME encoder (sequential
            // call), maintaining the unified DPB shared with Main.
            let (aux_data, aux_kf) =
                self.backend
                    .encode_view(aux_yuv420, w, h, timestamp_ms as i64, force_aux_idr)?;

            // A zero-byte result means the encoder skipped the frame (rate
            // control, common right after a main IDR). Treat it as omitted so
            // encoder and decoder DPBs stay in sync.
            if aux_data.is_empty() {
                trace!("Aux encoder skipped frame (rate control) - treating as omitted");
                self.frames_since_aux += 1;
                self.aux_stale = true;
                None
            } else {
                aux_is_keyframe = aux_kf;
                self.last_aux_blocks = Some(aux_blocks);
                self.frames_since_aux = 0;
                self.aux_stale = false;
                Some(aux_data)
            }
        } else {
            // === AUX OMITTED: Don't encode at all! ===
            // This keeps DPB synchronized with decoder
            self.frames_since_aux += 1;
            self.aux_stale = self.enable_aux_omission
                && self.last_aux_blocks.as_deref().is_some_and(|sent| {
                    // Any difference: a small coloured change (a red error
                    // line) stays under aux_change_threshold but is still
                    // wrong on the client until aux goes out.
                    Self::changed_block_fraction(sent, &aux_blocks) > 0.0
                });
            None
        };

        let encode_time = start
            .elapsed()
            .checked_sub(convert_time)
            .and_then(|d| d.checked_sub(pack_time))
            .unwrap_or_default();

        // Handle empty main bitstream (encoder skip)
        if stream1_data.is_empty() {
            trace!("AVC444 encoder skipped frame (main stream empty)");
            return Ok(None);
        }

        self.last_main_signature = signature;
        self.chroma_owed = self.enable_aux_omission && stream2_data_opt.is_none();

        // Diagnostic logging for bandwidth analysis
        if let Some(ref aux_data) = stream2_data_opt {
            let aux_type_str = if aux_is_keyframe { "IDR" } else { "P" };
            debug!(
                "[AVC444 Frame #{}] Main: {} ({}B), Aux: {} ({}B) [BOTH SENT]",
                self.frame_count,
                main_frame_type_str,
                stream1_data.len(),
                aux_type_str,
                aux_data.len()
            );
        } else {
            debug!(
                "[AVC444 Frame #{}] Main: {} ({}B), Aux: OMITTED (LC=1) [BANDWIDTH SAVE]",
                self.frame_count,
                main_frame_type_str,
                stream1_data.len()
            );
        }

        // Option A — always-on per-NAL hex dump at TRACE. Main and Aux both
        // get dumped so SPS/PPS differences between the two are visible.
        super::encode_diagnostics::log_nal_hex_dump(
            stream1_data.as_slice(),
            self.frame_count,
            "AVC444-Main",
        );
        if let Some(ref aux_data) = stream2_data_opt {
            super::encode_diagnostics::log_nal_hex_dump(aux_data, self.frame_count, "AVC444-Aux");
        }

        // Options B + D — config-gated dump file + decoder self-test. Main
        // and Aux are two separate H.264 streams (Aux carries the remaining
        // chroma planes packed as luma), so each goes to its own dump file:
        // Interleaving them would make neither decodable.
        if let Some(d) = &self.diagnostics {
            d.dump_frame(stream1_data.as_slice());
            d.self_test(stream1_data.as_slice(), "AVC444-Main");
            if let Some(ref aux_data) = stream2_data_opt {
                d.dump_aux_frame(aux_data);
                d.self_test(aux_data, "AVC444-Aux");
            }
        }

        // SPS/PPS handling: IDR frames contain SPS/PPS as part of Annex B bitstream.
        // Do NOT prepend SPS/PPS to P-frames: MSTSC's MFT decoder interprets
        // unexpected SPS/PPS as parameter changes requiring reinitialization,
        // causing DVC Close during rapid frame sequences (window drag).
        // Aux stream also keeps its own SPS/PPS intact per ITU-H.264 Annex B.
        // See docs/bugs/AVC444-V140-REGRESSION.md for full analysis.

        // Update statistics
        self.frame_count += 1;
        let total_size =
            stream1_data.len() + stream2_data_opt.as_ref().map_or(0, std::vec::Vec::len);
        self.bytes_encoded += total_size as u64;

        let total_time = start.elapsed();
        self.total_encode_time_ms += total_time.as_secs_f64() * 1000.0;

        let timing = Avc444Timing {
            color_convert_ms: convert_time.as_secs_f32() * 1000.0,
            packing_ms: pack_time.as_secs_f32() * 1000.0,
            encoding_ms: encode_time.as_secs_f32() * 1000.0,
            total_ms: total_time.as_secs_f32() * 1000.0,
        };

        // Periodic logging with omission statistics
        if self.frame_count.is_multiple_of(30) {
            let aux_size_display = stream2_data_opt.as_ref().map_or(0, std::vec::Vec::len);
            let omission_status = if stream2_data_opt.is_some() {
                "sent"
            } else {
                "omitted"
            };

            debug!(
                "AVC444 frame {}: {}×{} → {}b (main: {}b, aux: {}b [{}]) in {:.1}ms",
                self.frame_count,
                width,
                height,
                total_size,
                stream1_data.len(),
                aux_size_display,
                omission_status,
                timing.total_ms,
            );
        }

        Ok(Some(Avc444Frame {
            stream1_data,
            stream2_data: stream2_data_opt, // Now Option<Vec<u8>>
            chroma_only: false,
            is_keyframe: main_is_keyframe,
            timestamp_ms,
            total_size,
            timing,
        }))
    }

    /// Encode the auxiliary view alone, of the picture whose main view went
    /// out last without it, as a `chroma_only` frame for LC=2.
    ///
    /// The main view isn't encoded again, so encoder and decoder see the same
    /// pictures in the same order (the DPB argument in `encode_bgra`).
    #[expect(
        clippy::too_many_arguments,
        reason = "the views and the timings encode_bgra has already taken"
    )]
    fn encode_chroma_only(
        &mut self,
        aux_yuv420: &Yuv420Frame,
        w: i32,
        h: i32,
        timestamp_ms: u64,
        start: std::time::Instant,
        convert_time: std::time::Duration,
        pack_time: std::time::Duration,
    ) -> EncoderResult<Option<Avc444Frame>> {
        let force_aux_idr = self.force_aux_idr_on_return && self.frames_since_aux > 0;
        let (aux_data, aux_is_keyframe) =
            self.backend
                .encode_view(aux_yuv420, w, h, timestamp_ms as i64, force_aux_idr)?;
        // Skipped by rate control: no picture reached the DPB, the chroma is
        // still owed, and the next still frame asks again.
        if aux_data.is_empty() {
            trace!("Aux encoder skipped the chroma-only frame (rate control)");
            return Ok(None);
        }

        self.last_aux_blocks = Some(Self::aux_block_signatures(aux_yuv420));
        self.frames_since_aux = 0;
        self.aux_stale = false;
        self.chroma_owed = false;
        self.frame_count += 1;
        self.bytes_encoded += aux_data.len() as u64;

        debug!(
            "[AVC444 Frame #{}] Aux alone: {} ({}B) [LC=2, chroma of the last main view]",
            self.frame_count,
            if aux_is_keyframe { "IDR" } else { "P" },
            aux_data.len()
        );
        super::encode_diagnostics::log_nal_hex_dump(&aux_data, self.frame_count, "AVC444-Aux");
        if let Some(d) = &self.diagnostics {
            d.dump_aux_frame(&aux_data);
            d.self_test(&aux_data, "AVC444-Aux");
        }

        let total_time = start.elapsed();
        self.total_encode_time_ms += total_time.as_secs_f64() * 1000.0;
        Ok(Some(Avc444Frame {
            total_size: aux_data.len(),
            stream1_data: aux_data,
            stream2_data: None,
            chroma_only: true,
            is_keyframe: aux_is_keyframe,
            timestamp_ms,
            timing: Avc444Timing {
                color_convert_ms: convert_time.as_secs_f32() * 1000.0,
                packing_ms: pack_time.as_secs_f32() * 1000.0,
                encoding_ms: total_time
                    .saturating_sub(convert_time + pack_time)
                    .as_secs_f32()
                    * 1000.0,
                total_ms: total_time.as_secs_f32() * 1000.0,
            },
        }))
    }

    /// Handle SPS/PPS for main stream (cache on IDR, prepend on P-frame)
    ///
    /// Force next frame to be a keyframe (IDR) in both subframes
    ///
    /// With single encoder, this affects the next encode() call.
    /// Since we encode Main first, then Aux, this will make both IDR.
    pub fn force_keyframe(&mut self) {
        self.backend.force_keyframe();
        debug!("Forced keyframe for next encode (affects both Main and Aux)");
    }

    /// Apply a new target bitrate to both subframes' shared encoder, without
    /// a resolution change. No-op if the bitrate hasn't actually moved.
    pub fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.config.bitrate_kbps = kbps;
        self.backend.set_bitrate_bps(kbps.saturating_mul(1000));
    }

    /// Raise the shared encoder's minimum QP while the client is backlogged
    /// (`None` restores the configured bound). Applies with the next IDR.
    pub fn set_qp_floor(&mut self, floor: Option<u32>) {
        self.backend.set_qp_floor(floor);
    }

    /// One signature per 16x16 block of the aux luma plane (which carries the
    /// chroma detail), so a change anywhere in the frame is seen and its area
    /// can be compared with `aux_change_threshold`.
    fn aux_block_signatures(frame: &super::yuv444_packing::Yuv420Frame) -> Vec<u64> {
        const BLOCK: usize = 16;
        let (width, height) = (frame.width, frame.height);
        let y_plane = frame.y_plane();
        if width == 0 || height == 0 || y_plane.len() < width * height {
            return Vec::new();
        }

        let blocks_x = width.div_ceil(BLOCK);
        let blocks_y = height.div_ceil(BLOCK);
        let mut signatures = vec![0u64; blocks_x * blocks_y];
        for (row_index, row) in y_plane.chunks_exact(width).take(height).enumerate() {
            let block_row = &mut signatures[(row_index / BLOCK) * blocks_x..][..blocks_x];
            for (signature, span) in block_row.iter_mut().zip(row.chunks(BLOCK)) {
                for word in span.chunks(8) {
                    let mut bytes = [0u8; 8];
                    bytes[..word.len()].copy_from_slice(word);
                    // xor, odd multiply and rotate are each bijective, so a
                    // change to any one word always changes the signature.
                    *signature = (*signature ^ u64::from_le_bytes(bytes))
                        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                        .rotate_left(29);
                }
            }
        }
        signatures
    }

    /// One signature of a whole BGRA picture, to tell an unchanged picture
    /// from a changed one without keeping a copy of it.
    fn picture_signature(bgra: &[u8]) -> u64 {
        let (words, rest) = bgra.as_chunks::<8>();
        let mut tail = [0u8; 8];
        tail[..rest.len()].copy_from_slice(rest);
        // The same bijective steps as aux_block_signatures, so one changed
        // word always changes the signature.
        words
            .iter()
            .map(|word| u64::from_le_bytes(*word))
            .chain(std::iter::once(u64::from_le_bytes(tail)))
            .fold(bgra.len() as u64, |signature, word| {
                (signature ^ word)
                    .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    .rotate_left(29)
            })
    }

    /// Fraction of blocks whose signature differs; 1.0 when the layouts differ.
    fn changed_block_fraction(previous: &[u64], current: &[u64]) -> f32 {
        if previous.len() != current.len() || current.is_empty() {
            return 1.0;
        }
        let changed = previous
            .iter()
            .zip(current)
            .filter(|(before, after)| before != after)
            .count();
        changed as f32 / current.len() as f32
    }

    /// The client's chroma is behind the picture: the aux view was left
    /// out (rate limit, or the encoder skipped it) while it had changed.
    /// The caller keeps producing frames until it goes out, since on a still
    /// screen nothing else would, and colours would stay wrong.
    pub fn aux_refresh_pending(&self) -> bool {
        self.aux_stale
    }

    /// The last frame went out without its auxiliary view, so the client
    /// shows it at 4:2:0 even where the chroma detail didn't change. Encoding
    /// that same picture again sends its auxiliary view alone (LC=2), so the
    /// caller offers one more frame once the screen holds still.
    pub fn chroma_refresh_pending(&self) -> bool {
        self.chroma_owed
    }

    /// Determine if auxiliary stream should be encoded and sent
    ///
    /// Implements FreeRDP-style change detection with configurable thresholds.
    ///
    /// # Decision Logic
    ///
    /// Aux is sent when ANY of these conditions are true:
    /// 1. **Omission disabled** - always send (backward compatible)
    /// 2. **First aux frame** - initial frame always sent
    /// 3. **Forced refresh** - exceeded max_aux_interval
    /// 4. **Content changed** - hash differs from previous aux
    ///
    /// # CRITICAL: Main IDR does NOT trigger aux send!
    ///
    /// Previously, we sent aux whenever main was IDR ("sync required"). This
    /// created a FEEDBACK LOOP that prevented P-frames:
    ///
    /// 1. Main IDR → send aux → DPB contains Aux
    /// 2. Next Main references Aux (different content) → forced IDR
    /// 3. Main IDR → send aux → DPB contains Aux
    /// 4. ... loop continues indefinitely
    ///
    /// By NOT sending aux on Main IDR, we break this loop:
    /// 1. Aux refresh (max_interval) → Main becomes IDR (unavoidable)
    /// 2. Next Main: we DON'T send aux → DPB = Main
    /// 3. Next Main: references Main → P-frame works!
    ///
    /// A main IDR sent without the aux view goes out with LC=1, which the
    /// client shows at 4:2:0 until the aux view follows.
    fn should_send_aux(
        &mut self, // Changed to &mut self to clear force flag
        aux_blocks: &[u64],
        _main_is_keyframe: bool, // IGNORED: See feedback loop documentation above
    ) -> bool {
        // CRITICAL: Forced aux for artifact clearing (periodic IDR or PLI)
        // This bypasses ALL omission logic to ensure client gets fresh aux stream
        if self.force_aux_on_next_frame {
            self.force_aux_on_next_frame = false; // Consume the flag
            info!("Sending aux: FORCED for artifact clearing (bypassing omission)");
            return true;
        }

        // If omission disabled, always send (backward compatible behavior)
        if !self.enable_aux_omission {
            return true;
        }

        // REMOVED: "main_is_keyframe → send aux" rule
        // This was causing a feedback loop that prevented ALL P-frames!
        // See docs/AVC444-AUX-OMISSION-CRITICAL-FINDING.md for details.

        // First aux frame must always be sent
        let Some(previous_blocks) = self.last_aux_blocks.as_deref() else {
            trace!("Sending aux: first frame");
            return true;
        };

        // Enforce maximum interval (forced refresh for quality)
        if self.frames_since_aux >= self.max_aux_interval {
            debug!(
                "Sending aux: forced refresh ({} frames since last, max={})",
                self.frames_since_aux, self.max_aux_interval
            );
            return true;
        }

        // CRITICAL: Enforce MINIMUM interval between aux sends to prevent DPB pollution!
        // Without this, rapid content changes cause aux on every frame → feedback loop.
        // This ensures Main stream has time to establish P-frame chains between aux refreshes.
        const MIN_AUX_INTERVAL: u32 = 10; // At least 10 frames between aux sends
        if self.frames_since_aux < MIN_AUX_INTERVAL {
            trace!(
                "Skipping aux: rate limited ({} frames since last, min={})",
                self.frames_since_aux, MIN_AUX_INTERVAL
            );
            return false;
        }

        let changed_fraction = Self::changed_block_fraction(previous_blocks, aux_blocks);
        let changed = changed_fraction > self.aux_change_threshold;

        if changed {
            trace!(
                changed_fraction,
                threshold = self.aux_change_threshold,
                "Sending aux: content changed"
            );
        } else {
            trace!(
                changed_fraction,
                threshold = self.aux_change_threshold,
                "Skipping aux: change below threshold (frame {} since last)",
                self.frames_since_aux
            );
        }

        changed
    }

    pub fn stats(&self) -> Avc444Stats {
        Avc444Stats {
            frames_encoded: self.frame_count,
            bytes_encoded: self.bytes_encoded,
            avg_encode_time_ms: if self.frame_count > 0 {
                (self.total_encode_time_ms / self.frame_count as f64) as f32
            } else {
                0.0
            },
            bitrate_kbps: self.config.bitrate_kbps * 2, // Two streams
            color_matrix: self.color_matrix,
        }
    }

    pub fn color_matrix(&self) -> ColorMatrix {
        self.color_matrix
    }

    pub fn color_space(&self) -> &ColorSpaceConfig {
        &self.color_space
    }

    pub fn level(&self) -> Option<super::h264_level::H264Level> {
        self.current_level
    }
}

// Stub implementation when h264 feature is disabled
#[cfg(not(feature = "h264"))]
pub struct Avc444Encoder;

#[cfg(not(feature = "h264"))]
impl Avc444Encoder {
    pub fn new(_config: EncoderConfig) -> EncoderResult<Self> {
        Err(EncoderError::FeatureDisabled)
    }

    pub fn encode_bgra(
        &mut self,
        _bgra_data: &[u8],
        _width: u32,
        _height: u32,
        _timestamp_ms: u64,
    ) -> EncoderResult<Option<Avc444Frame>> {
        Err(EncoderError::FeatureDisabled)
    }

    pub fn force_keyframe(&mut self) {}

    pub fn set_bitrate_kbps(&mut self, _kbps: u32) {}
    pub fn set_qp_floor(&mut self, _floor: Option<u32>) {}

    pub fn aux_refresh_pending(&self) -> bool {
        false
    }

    pub fn chroma_refresh_pending(&self) -> bool {
        false
    }

    pub fn stats(&self) -> Avc444Stats {
        Avc444Stats {
            frames_encoded: 0,
            bytes_encoded: 0,
            avg_encode_time_ms: 0.0,
            bitrate_kbps: 0,
            color_matrix: ColorMatrix::BT709,
        }
    }

    pub fn color_matrix(&self) -> ColorMatrix {
        ColorMatrix::BT709
    }

    pub fn color_space(&self) -> &ColorSpaceConfig {
        // Return a static reference for the stub
        &ColorSpaceConfig::BT709_FULL
    }

    pub fn level(&self) -> Option<super::h264_level::H264Level> {
        None
    }

    pub fn configure_aux_omission(
        &mut self,
        _enable: bool,
        _max_interval: u32,
        _change_threshold: f32,
        _force_idr_on_return: bool,
    ) {
    }
    pub fn request_idr(&mut self) {}
    pub fn is_periodic_idr_due(&self) -> bool {
        false
    }
    pub fn configure_periodic_idr(&mut self, _interval_frames: u32) {}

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

    pub fn aux_max_interval(&self) -> u32 {
        0
    }

    pub fn set_aux_max_interval(&mut self, _max_interval: u32) -> u32 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "h264")]
    #[test]
    fn aux_change_is_measured_over_the_whole_frame() {
        use super::super::yuv444_packing::Yuv420Frame;

        let mut frame = Yuv420Frame::new(1920, 1088);
        let before = Avc444Encoder::aux_block_signatures(&frame);
        assert_eq!(before.len(), 120 * 68);

        // One pixel near the bottom right, far below what a prefix sample sees.
        let last_row = 1087 * 1920;
        frame.y[last_row + 1900] = 200;
        let after = Avc444Encoder::aux_block_signatures(&frame);
        let fraction = Avc444Encoder::changed_block_fraction(&before, &after);
        assert!((fraction - 1.0 / (120.0 * 68.0)).abs() < 1e-6);

        // A quarter of the frame changed.
        for row in frame.y.as_chunks_mut::<1920>().0.iter_mut().take(544) {
            row[..960].fill(90);
        }
        let quarter = Avc444Encoder::aux_block_signatures(&frame);
        let fraction = Avc444Encoder::changed_block_fraction(&before, &quarter);
        assert!(fraction > 0.24 && fraction < 0.26, "{fraction}");

        assert!(Avc444Encoder::changed_block_fraction(&before, &before) < f32::EPSILON);
        assert!(Avc444Encoder::changed_block_fraction(&before, &[]) > 1.0 - f32::EPSILON);
    }

    /// Try to create an encoder, returning early if OpenH264 library is not installed.
    /// Tests that require the library call this instead of unwrap() so CI environments
    /// without the Cisco binary skip gracefully rather than failing.
    #[cfg(feature = "h264")]
    macro_rules! require_openh264 {
        ($expr:expr) => {
            match $expr {
                Ok(enc) => enc,
                Err(crate::h264::encoder::EncoderError::InitFailed(_)) => return,
                Err(e) => panic!("unexpected encoder error: {e:?}"),
            }
        };
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_vui_from_color_space_matches_actual_pixel_range() {
        // OPENH264_COMPATIBLE (matrix: OpenH264) is the one preset whose
        // pixel math is genuinely limited-range; VUI must say so.
        let vui = vui_from_color_space(&ColorSpaceConfig::OPENH264_COMPATIBLE);
        assert!(!vui.full_range);

        // BT709_FULL (matrix: BT709, range: Full): consistent by
        // construction, VUI must say full-range.
        let vui = vui_from_color_space(&ColorSpaceConfig::BT709_FULL);
        assert!(vui.full_range);

        // BT709_LIMITED (matrix: BT709, range: Limited) requests a
        // combination the software conversion path cannot produce
        // (`ColorMatrix::BT709` is always full-range): VUI must reflect
        // what the pixels actually are, not the field's claim, so it must
        // still say full-range despite `range` being `Limited`.
        let vui = vui_from_color_space(&ColorSpaceConfig::BT709_LIMITED);
        assert!(
            vui.full_range,
            "VUI must match the matrix's actual output, not the (inconsistent) range field"
        );

        // Same story for BT601_LIMITED (matrix: BT601, also always
        // full-range in practice).
        let vui = vui_from_color_space(&ColorSpaceConfig::BT601_LIMITED);
        assert!(vui.full_range);
    }

    #[test]
    fn test_avc444_timing_default() {
        let timing = Avc444Timing::default();
        assert_eq!(timing.color_convert_ms, 0.0);
        assert_eq!(timing.packing_ms, 0.0);
        assert_eq!(timing.encoding_ms, 0.0);
        assert_eq!(timing.total_ms, 0.0);
    }

    #[test]
    fn test_avc444_stats_default() {
        let stats = Avc444Stats {
            frames_encoded: 0,
            bytes_encoded: 0,
            avg_encode_time_ms: 0.0,
            bitrate_kbps: 5000,
            color_matrix: ColorMatrix::BT709,
        };
        assert_eq!(stats.frames_encoded, 0);
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_avc444_encoder_creation() {
        let config = EncoderConfig::default();
        let _encoder = require_openh264!(Avc444Encoder::new(config));
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_avc444_encoder_with_resolution() {
        let config = EncoderConfig {
            width: Some(1920),
            height: Some(1080),
            ..Default::default()
        };
        let encoder = require_openh264!(Avc444Encoder::new(config));
        assert_eq!(encoder.color_matrix(), ColorMatrix::BT709);
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_avc444_encoder_sd_resolution() {
        // MS-RDPEGFX 3.3.8.3.1 mandates full-range BT.709 unconditionally;
        // SD content gets no carve-out to a different matrix or range.
        let config = EncoderConfig {
            width: Some(640),
            height: Some(480),
            ..Default::default()
        };
        let encoder = require_openh264!(Avc444Encoder::new(config));
        assert_eq!(encoder.color_matrix(), ColorMatrix::BT709);
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_encode_black_frame() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc444Encoder::new(config));

        let width = 64u32;
        let height = 64u32;
        let bgra_data = vec![0u8; (width * height * 4) as usize];

        let result = encoder.encode_bgra(&bgra_data, width, height, 0);
        assert!(result.is_ok(), "Encoding failed: {:?}", result.err());

        if let Ok(Some(frame)) = result {
            assert!(!frame.stream1_data.is_empty(), "Stream 1 is empty");
            // stream2_data is Option<Vec<u8>> - may be None with aux omission
            if let Some(ref stream2) = frame.stream2_data {
                assert!(!stream2.is_empty(), "Stream 2 is empty");
                assert_eq!(frame.total_size, frame.stream1_data.len() + stream2.len());
            }
        }
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_encode_colored_frame() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc444Encoder::new(config));

        let width = 64u32;
        let height = 64u32;
        let mut bgra_data = vec![0u8; (width * height * 4) as usize];

        // Create a gradient pattern
        for y in 0..height {
            for x in 0..width {
                let idx = ((y * width + x) * 4) as usize;
                bgra_data[idx] = ((x * 4) % 256) as u8; // B
                bgra_data[idx + 1] = ((y * 4) % 256) as u8; // G
                bgra_data[idx + 2] = 128; // R
                bgra_data[idx + 3] = 255; // A
            }
        }

        let result = encoder.encode_bgra(&bgra_data, width, height, 0);
        assert!(result.is_ok());
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_invalid_dimensions() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc444Encoder::new(config));

        // Odd width
        let bgra_data = vec![0u8; 63 * 64 * 4];
        let result = encoder.encode_bgra(&bgra_data, 63, 64, 0);
        assert!(matches!(
            result,
            Err(EncoderError::InvalidDimensions { .. })
        ));

        // Odd height
        let bgra_data = vec![0u8; 64 * 63 * 4];
        let result = encoder.encode_bgra(&bgra_data, 64, 63, 0);
        assert!(matches!(
            result,
            Err(EncoderError::InvalidDimensions { .. })
        ));

        // Zero dimension
        let result = encoder.encode_bgra(&[], 0, 64, 0);
        assert!(matches!(
            result,
            Err(EncoderError::InvalidDimensions { .. })
        ));
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_buffer_too_small() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc444Encoder::new(config));

        // Buffer smaller than expected
        let bgra_data = vec![0u8; 64 * 32 * 4]; // Only half the expected size
        let result = encoder.encode_bgra(&bgra_data, 64, 64, 0);
        assert!(matches!(result, Err(EncoderError::EncodeFailed(_))));
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_force_keyframe() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc444Encoder::new(config));

        // Should not panic
        encoder.force_keyframe();
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_stats() {
        let config = EncoderConfig {
            bitrate_kbps: 5000,
            ..Default::default()
        };
        let encoder = require_openh264!(Avc444Encoder::new(config));
        let stats = encoder.stats();

        assert_eq!(stats.frames_encoded, 0);
        assert_eq!(stats.bytes_encoded, 0);
        assert_eq!(stats.bitrate_kbps, 10000); // 2× for dual streams
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_multiple_frames() {
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc444Encoder::new(config));

        let width = 64u32;
        let height = 64u32;
        let bgra_data = vec![128u8; (width * height * 4) as usize];

        // Encode multiple frames
        for i in 0..5 {
            let result = encoder.encode_bgra(&bgra_data, width, height, i * 33);
            assert!(result.is_ok(), "Frame {} failed: {:?}", i, result.err());
        }

        let stats = encoder.stats();
        assert!(stats.frames_encoded >= 1, "No frames encoded");
    }

    /// A luma ramp moved by `shift`, with colour that changes every pixel, so
    /// the auxiliary view has detail of its own.
    #[cfg(feature = "h264")]
    fn coloured_ramp(width: usize, height: usize, shift: usize) -> Vec<u8> {
        let mut bgra = vec![0u8; width * height * 4];
        for (i, pixel) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (row, col) = (i / width, i % width);
            let luma = (64 + (row + col + shift) % 128) as u8;
            let red = if col % 2 == 0 { luma / 2 } else { luma };
            let blue = if row % 2 == 0 { luma } else { luma / 2 };
            pixel.copy_from_slice(&[blue, luma, red, 255]);
        }
        bgra
    }

    #[cfg(feature = "h264")]
    fn omitting_encoder() -> Option<Avc444Encoder> {
        let config = EncoderConfig {
            enable_skip_frame: false,
            ..Default::default()
        };
        let mut encoder = Avc444Encoder::new(config).ok()?;
        encoder.configure_aux_omission(true, 30, 0.05, false);
        Some(encoder)
    }

    #[cfg(feature = "h264")]
    #[test]
    fn a_still_picture_after_a_luma_only_frame_sends_its_chroma_alone() {
        let Some(mut encoder) = omitting_encoder() else {
            eprintln!("skipping: OpenH264 not available");
            return;
        };
        let (first, second) = (coloured_ramp(64, 64, 0), coloured_ramp(64, 64, 7));

        let frame = encoder.encode_bgra(&first, 64, 64, 0).unwrap().unwrap();
        assert!(frame.stream2_data.is_some() && !frame.chroma_only);
        assert!(!encoder.chroma_refresh_pending());

        // Within ten frames of the last auxiliary view it's left out.
        let frame = encoder.encode_bgra(&second, 64, 64, 33).unwrap().unwrap();
        assert!(frame.stream2_data.is_none() && !frame.chroma_only);
        assert!(encoder.chroma_refresh_pending());

        let frame = encoder.encode_bgra(&second, 64, 64, 66).unwrap().unwrap();
        assert!(
            frame.chroma_only,
            "the same picture again sends its auxiliary view alone"
        );
        assert!(frame.stream2_data.is_none() && !frame.stream1_data.is_empty());
        assert_eq!(frame.total_size, frame.stream1_data.len());
        assert!(!encoder.chroma_refresh_pending());
    }

    #[cfg(feature = "h264")]
    #[test]
    fn a_changed_picture_is_never_sent_as_chroma_alone() {
        let Some(mut encoder) = omitting_encoder() else {
            eprintln!("skipping: OpenH264 not available");
            return;
        };
        for (shift, timestamp) in [(0, 0), (7, 33), (14, 66)] {
            let frame = encoder
                .encode_bgra(&coloured_ramp(64, 64, shift), 64, 64, timestamp)
                .unwrap()
                .unwrap();
            assert!(!frame.chroma_only);
        }
        assert!(encoder.chroma_refresh_pending());
    }

    #[cfg(feature = "h264")]
    #[test]
    fn without_omission_no_chroma_is_owed() {
        let config = EncoderConfig {
            enable_skip_frame: false,
            ..Default::default()
        };
        let mut encoder = require_openh264!(Avc444Encoder::new(config));
        let still = coloured_ramp(64, 64, 0);
        for timestamp in [0, 33, 66] {
            let frame = encoder
                .encode_bgra(&still, 64, 64, timestamp)
                .unwrap()
                .unwrap();
            assert!(frame.stream2_data.is_some() && !frame.chroma_only);
            assert!(!encoder.chroma_refresh_pending());
        }
    }

    #[cfg(feature = "h264")]
    #[test]
    fn a_picture_signature_sees_one_changed_byte() {
        // 13 bytes leaves a partial last word, which must count too.
        let picture = vec![7u8; 4 * 1024 + 13];
        let signature = Avc444Encoder::picture_signature(&picture);
        assert_eq!(
            signature,
            Avc444Encoder::picture_signature(&picture.clone())
        );
        for at in [0, 1000, picture.len() - 1] {
            let mut changed = picture.clone();
            changed[at] ^= 1;
            assert_ne!(
                signature,
                Avc444Encoder::picture_signature(&changed),
                "byte {at}"
            );
        }
    }

    #[cfg(feature = "h264")]
    #[test]
    fn test_variable_frame_sizes() {
        // Test that encoder handles different frame sizes correctly
        let config = EncoderConfig::default();
        let mut encoder = require_openh264!(Avc444Encoder::new(config));

        let test_sizes = [(64, 64), (128, 128), (256, 256), (320, 240)];

        for (width, height) in test_sizes {
            let bgra_data = vec![128u8; (width * height * 4) as usize];
            let result = encoder.encode_bgra(&bgra_data, width as u32, height as u32, 0);
            assert!(
                result.is_ok(),
                "Encoding {}×{} failed: {:?}",
                width,
                height,
                result.err()
            );
        }
    }

    #[test]
    fn test_avc444_frame_debug() {
        // Test that Avc444Frame derives Debug
        let frame = Avc444Frame {
            stream1_data: vec![1, 2, 3],
            stream2_data: Some(vec![4, 5, 6]), // Option<Vec<u8>> for aux omission
            chroma_only: false,
            is_keyframe: true,
            timestamp_ms: 100,
            total_size: 6,
            timing: Avc444Timing::default(),
        };
        let debug_str = format!("{frame:?}");
        assert!(debug_str.contains("Avc444Frame"));
        assert!(debug_str.contains("is_keyframe: true"));
    }

    #[test]
    fn test_avc444_timing_clone() {
        let timing = Avc444Timing {
            color_convert_ms: 1.5,
            packing_ms: 2.5,
            encoding_ms: 10.0,
            total_ms: 14.0,
        };
        let cloned = timing.clone();
        assert_eq!(cloned.color_convert_ms, 1.5);
        assert_eq!(cloned.packing_ms, 2.5);
        assert_eq!(cloned.encoding_ms, 10.0);
        assert_eq!(cloned.total_ms, 14.0);
    }

    #[test]
    fn test_avc444_stats_clone() {
        let stats = Avc444Stats {
            frames_encoded: 100,
            bytes_encoded: 50000,
            avg_encode_time_ms: 15.5,
            bitrate_kbps: 5000,
            color_matrix: ColorMatrix::BT709,
        };
        let cloned = stats.clone();
        assert_eq!(cloned.frames_encoded, 100);
        assert_eq!(cloned.bytes_encoded, 50000);
        assert_eq!(cloned.avg_encode_time_ms, 15.5);
        assert_eq!(cloned.color_matrix, ColorMatrix::BT709);
    }

    /// NV12 for the hardware path: the luma rows, then U and V interleaved, each padded to the
    /// encode size by repeating the last column and the last row.
    #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
    #[test]
    fn nv12_into_a_stale_buffer_pads_the_edges_and_leaves_nothing_behind() {
        // 1920x1080 pads rows to 1088, 30x20 pads both ways to 32x32, 1280x800 pads nothing.
        for (width, height, dst_w, dst_h) in [
            (1920usize, 1080usize, 1920usize, 1088usize),
            (30, 20, 32, 32),
            (1280, 800, 1280, 800),
        ] {
            let mut view = Yuv420Frame::new(width, height);
            for (i, px) in view.y.iter_mut().enumerate() {
                *px = (i.wrapping_mul(37) ^ (i >> 2)) as u8;
            }
            for (i, px) in view.u.iter_mut().enumerate() {
                *px = (i.wrapping_mul(41) ^ (i >> 3)) as u8;
            }
            for (i, px) in view.v.iter_mut().enumerate() {
                *px = (i.wrapping_mul(43) ^ (i >> 1)) as u8;
            }

            let (cw, ch, src_cw, src_ch) = (dst_w / 2, dst_h / 2, width / 2, height / 2);
            let mut expected = Vec::with_capacity(dst_w * dst_h + 2 * cw * ch);
            for row in 0..dst_h {
                for col in 0..dst_w {
                    expected.push(view.y[row.min(height - 1) * width + col.min(width - 1)]);
                }
            }
            for row in 0..ch {
                for col in 0..cw {
                    let at = row.min(src_ch - 1) * src_cw + col.min(src_cw - 1);
                    expected.push(view.u[at]);
                    expected.push(view.v[at]);
                }
            }

            // A kept buffer that is larger, smaller, and the same size, full of stale bytes.
            for kept_len in [expected.len() + 64, 1, expected.len()] {
                let mut nv12 = vec![0xAA; kept_len];
                i420_to_nv12_into(&view, dst_w, dst_h, &mut nv12);
                assert!(
                    nv12 == expected,
                    "{width}x{height} from {kept_len} stale bytes"
                );
            }
        }
    }
}
