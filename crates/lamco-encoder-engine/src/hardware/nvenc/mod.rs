//! NVENC hardware encoder backend
//!
//! This module provides H.264 encoding using NVIDIA's Video Codec SDK (NVENC)
//! for NVIDIA GPUs.
//!
//! # Supported Hardware
//!
//! - NVIDIA Kepler (GTX 600 series) and newer
//! - Turing+ GPUs support B-frames for better compression
//!
//! # Architecture
//!
//! ```text
//! GPU buffer (DMA-BUF)                  BGRA or NV12 pixels
//!       │                                       │
//!       ▼                                       ▼
//! EGLImage -> CUDA (EGL interop)        CPU BGRA->NV12 (SIMD)
//!       │                                       │
//!       ▼                                       ▼
//! CUDA kernel BGRA->NV12 (BT.709 full)  NVENC input buffer (locked, written)
//!       │                                       │
//!       ▼                                       │
//! registered CUDA NV12 buffer                   │
//!       └──────────────┬────────────────────────┘
//!                      ▼
//!          NVENC H.264 encode -> bitstream (Annex B)
//! ```
//!
//! The import route is in [`import`]; it opens when NVIDIA's EGL imports
//! DMA-BUFs for the encoder's CUDA device, and the encoder lists no import
//! formats otherwise.
//!
//! # Usage
//!
//! ```rust,ignore
//! use lamco_rdp_server::egfx::hardware::nvenc::NvencEncoder;
//!
//! let encoder = NvencEncoder::new(&config, 1920, 1080, QualityPreset::Balanced)?;
//! let frame = encoder.encode_bgra(&bgra_data, 1920, 1080, timestamp)?;
//! ```
//!
//! # Presets
//!
//! NVENC uses P1-P7 presets with tuning modes:
//! - P1-P3: Fast/low-latency
//! - P4: Balanced (default)
//! - P5-P7: Quality/slow
#![expect(
    unsafe_code,
    reason = "CUDA/NVENC FFI: buffer lifetime erasure, union access, Send impl"
)]

use cudarc::driver::CudaContext;
use nvidia_video_codec_sdk::{
    Bitstream, Buffer, EncodePictureParams, Encoder, EncoderInitParams, EncoderInput,
    RegisteredResource, Session,
    sys::nvEncodeAPI::{
        GUID, NV_ENC_BUFFER_FORMAT, NV_ENC_CODEC_H264_GUID, NV_ENC_CONFIG, NV_ENC_CONFIG_VER,
        NV_ENC_H264_PROFILE_HIGH_GUID, NV_ENC_INPUT_RESOURCE_TYPE, NV_ENC_PIC_TYPE,
        NV_ENC_PRESET_P1_GUID, NV_ENC_PRESET_P2_GUID, NV_ENC_PRESET_P3_GUID, NV_ENC_PRESET_P4_GUID,
        NV_ENC_PRESET_P5_GUID, NV_ENC_PRESET_P6_GUID, NV_ENC_PRESET_P7_GUID, NV_ENC_TUNING_INFO,
        NV_ENC_VUI_COLOR_PRIMARIES, NV_ENC_VUI_MATRIX_COEFFS, NV_ENC_VUI_TRANSFER_CHARACTERISTIC,
        NVENC_INFINITE_GOPLENGTH,
    },
};
use tracing::{debug, info, warn};

mod import;
pub(crate) use import::probe as probe_import;

use super::{
    EncodeTimer, H264Frame, HardwareEncoder, HardwareEncoderError, HardwareEncoderResult,
    HardwareEncoderStats, QualityPreset, VideoCodec, error::NvencError, nv12::bgra_to_nv12_into,
};
use crate::{
    config::HardwareEncodingConfig,
    h264::color_space::{
        ColorRange, ColorSpaceConfig, ColourPrimaries, MatrixCoefficients, TransferCharacteristics,
    },
};

/// Number of input/output buffers for pipelining
const NUM_BUFFERS: usize = 3;

/// NVENC preset (P1-P7)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvencPreset {
    /// Fastest encoding, lowest quality
    P1,
    /// Fast
    P2,
    /// Medium-fast
    P3,
    /// Balanced (default)
    P4,
    /// Medium-slow
    P5,
    /// Slow, high quality
    P6,
    /// Slowest, highest quality
    P7,
}

impl NvencPreset {
    pub fn from_quality_preset(preset: QualityPreset) -> Self {
        match preset {
            QualityPreset::Speed => Self::P2,
            QualityPreset::Balanced => Self::P4,
            QualityPreset::Quality => Self::P6,
        }
    }

    fn to_guid(self) -> GUID {
        match self {
            Self::P1 => NV_ENC_PRESET_P1_GUID,
            Self::P2 => NV_ENC_PRESET_P2_GUID,
            Self::P3 => NV_ENC_PRESET_P3_GUID,
            Self::P4 => NV_ENC_PRESET_P4_GUID,
            Self::P5 => NV_ENC_PRESET_P5_GUID,
            Self::P6 => NV_ENC_PRESET_P6_GUID,
            Self::P7 => NV_ENC_PRESET_P7_GUID,
        }
    }
}

/// NVENC tuning mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NvencTuning {
    /// Balanced quality and performance
    #[default]
    Default,
    /// Low latency for real-time streaming
    LowLatency,
    /// Ultra-low latency for gaming/interactive
    UltraLowLatency,
    /// High quality for offline encoding
    HighQuality,
    /// Lossless mode (highest quality)
    Lossless,
}

impl NvencTuning {
    pub fn from_quality_preset(preset: QualityPreset) -> Self {
        match preset {
            QualityPreset::Speed => Self::UltraLowLatency,
            QualityPreset::Balanced => Self::LowLatency,
            QualityPreset::Quality => Self::Default,
        }
    }

    fn to_nvenc_tuning(self) -> NV_ENC_TUNING_INFO {
        match self {
            Self::Default => NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_HIGH_QUALITY,
            Self::LowLatency => NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY,
            Self::UltraLowLatency => NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
            Self::HighQuality => NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_HIGH_QUALITY,
            Self::Lossless => NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOSSLESS,
        }
    }
}

/// The import route's state: NV12 pictures in device memory, registered
/// with the session as CUDA input, and the interop that fills them. Field
/// order is drop order: the registrations go before the memory they name
/// (each holds its buffer), and both before the interop.
struct ImportState {
    inputs: Vec<Option<Box<RegisteredResource<'static, import::DeviceNv12>>>>,
    /// Each input's device pointer and pitch, for the kernel.
    targets: Vec<(u64, usize)>,
    interop: import::Interop,
}

/// NVENC H.264 encoder
///
/// Provides GPU-accelerated H.264 encoding for NVIDIA GPUs.
/// Accepts BGRA input directly (NVENC handles color conversion internally).
///
/// IMPORTANT: All NVENC types (Session, Buffer, Bitstream) are wrapped in Box
/// to prevent move-invalidation. The nvidia-video-codec-sdk types contain internal
/// pointers that become invalid when the struct is moved in memory. Boxing prevents
/// this by keeping them at a stable heap address.
///
/// Field order matters for drop safety - buffers must be dropped BEFORE session.
pub struct NvencEncoder {
    /// Input buffers (triple buffered) - Option<Box> for explicit drop control
    /// Must drop before session since they reference the encoder.
    input_buffers: Vec<Option<Box<Buffer<'static>>>>,

    /// Output bitstreams (triple buffered) - Option<Box> for explicit drop control
    /// Must drop before session since they reference the encoder.
    output_bitstreams: Vec<Option<Box<Bitstream<'static>>>>,

    /// CUDA context - needed to bind before NVENC operations
    cuda_ctx: std::sync::Arc<cudarc::driver::CudaContext>,

    /// Current buffer index
    current_buffer: usize,

    /// The codec; everything but the configuration and the output's framing
    /// is shared.
    codec: VideoCodec,

    /// Frame dimensions
    width: u32,
    height: u32,

    /// NVENC preset (P1-P7)
    nvenc_preset: NvencPreset,

    /// NVENC tuning mode
    tuning: NvencTuning,

    /// Frame counter
    frame_count: u64,

    /// Force next frame to be IDR
    force_idr: bool,

    /// Encoder statistics
    stats: HardwareEncoderStats,

    /// The encode configuration the session was started with. Kept so a live
    /// bitrate change can rebuild the init parameters around a modified copy
    /// (`nvEncReconfigureEncoder`) without recreating the session.
    encode_config: Box<NV_ENC_CONFIG>,

    /// Current target bitrate in kbps
    bitrate_kbps: u32,

    /// Row stride of the NVENC input buffers, in bytes. The driver may pad rows
    /// beyond the frame width.
    input_pitch: u32,

    /// Scratch buffer for repacking NV12 into the driver's pitch when it differs
    /// from the frame width (empty when the pitch equals the width).
    pitched: Vec<u8>,

    /// Color space configuration for VUI signaling
    color_space: ColorSpaceConfig,
    /// The NV12 form of the frame being encoded, kept between frames (see `bgra_to_nv12_into`).
    nv12_scratch: Vec<u8>,

    /// The import route, when NVIDIA's EGL and CUDA interop opened. Must
    /// drop before the session: its registrations reference the encoder.
    import: Option<Box<ImportState>>,

    /// NVENC session (owns the encoder) - Boxed to prevent move-invalidation.
    /// MUST BE LAST for drop order safety - buffers reference the encoder.
    session: Box<Session>,
}

/// Map ColorSpaceConfig colour primaries to NVENC VUI enum
fn map_colour_primaries(primaries: ColourPrimaries) -> NV_ENC_VUI_COLOR_PRIMARIES {
    match primaries {
        ColourPrimaries::BT709 => NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709,
        ColourPrimaries::Unspecified => {
            NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_UNSPECIFIED
        }
        ColourPrimaries::BT601NTSC => {
            NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_SMPTE170M
        }
        ColourPrimaries::BT601PAL => NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT470BG,
        ColourPrimaries::BT2020 => NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT2020,
    }
}

/// Map ColorSpaceConfig transfer characteristics to NVENC VUI enum
fn map_transfer_characteristics(
    transfer: TransferCharacteristics,
) -> NV_ENC_VUI_TRANSFER_CHARACTERISTIC {
    match transfer {
        TransferCharacteristics::BT709 => {
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709
        }
        TransferCharacteristics::Unspecified => {
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_UNSPECIFIED
        }
        TransferCharacteristics::BT601 => {
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SMPTE170M
        }
        TransferCharacteristics::SRGB => {
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB
        }
        TransferCharacteristics::BT2020_10 => {
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT2020_10
        }
        TransferCharacteristics::BT2020_12 => {
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT2020_12
        }
    }
}

/// Map ColorSpaceConfig matrix coefficients to NVENC VUI enum
fn map_matrix_coefficients(matrix: MatrixCoefficients) -> NV_ENC_VUI_MATRIX_COEFFS {
    match matrix {
        MatrixCoefficients::BT709 => NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709,
        MatrixCoefficients::Unspecified => {
            NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_UNSPECIFIED
        }
        MatrixCoefficients::BT601 => NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_SMPTE170M,
        MatrixCoefficients::BT2020NCL => {
            NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT2020_NCL
        }
    }
}

// SAFETY: NVENC handles are safe to send between threads.
// The nvidia-video-codec-sdk marks Buffer and Bitstream as Send.
// Session contains Encoder which contains raw pointers, but the NVENC API
// allows calling from different threads as long as calls are serialized.
unsafe impl Send for NvencEncoder {}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        // CRITICAL: Rebind CUDA context before dropping NVENC resources.
        // CUDA contexts are thread-local, and between the last encode_bgra call
        // and this drop, the context may have been unbound. The Buffer and Bitstream
        // types need a valid CUDA context to destroy their GPU resources.
        if let Err(e) = self.cuda_ctx.bind_to_thread() {
            warn!(
                "Failed to bind CUDA context during NvencEncoder drop: {:?}. \
                 GPU resources may leak.",
                e
            );
            return; // Don't try to drop buffers if context binding failed
        }

        // Explicitly drop buffers BEFORE session by setting Options to None.
        // This ensures proper cleanup order: buffers reference the session's encoder,
        // so they must be destroyed first.
        for buf in &mut self.input_buffers {
            *buf = None;
        }
        for buf in &mut self.output_bitstreams {
            *buf = None;
        }
        self.import = None;
        // session drops automatically when this function returns
    }
}

/// The NVENC encode GUID of `codec`.
fn codec_guid(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
    }
}

impl NvencEncoder {
    /// An H.264 encoder.
    pub fn new(
        config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
        preset: QualityPreset,
    ) -> HardwareEncoderResult<Self> {
        Self::new_for(config, width, height, preset, VideoCodec::H264)
    }

    /// An encoder of `codec`.
    pub fn new_for(
        _config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
        preset: QualityPreset,
        codec: VideoCodec,
    ) -> HardwareEncoderResult<Self> {
        let guid = codec_guid(codec);
        // Validate dimensions
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: "dimensions must be non-zero and even".to_string(),
            });
        }

        let nvenc_preset = NvencPreset::from_quality_preset(preset);
        let tuning = NvencTuning::from_quality_preset(preset);
        info!(
            "Initializing NVENC encoder: {}x{}, preset={:?}, tuning={:?}, key frames on request",
            width, height, nvenc_preset, tuning
        );

        // libnvidia-encode is opened at runtime (the SDK's dynamic-loading feature), so a binary
        // built with `nvenc` starts on a machine without the NVIDIA driver. Say so here instead
        // of letting the first API call panic.
        nvidia_video_codec_sdk::library_available()
            .map_err(|e| HardwareEncoderError::from(NvencError::ApiInitFailed(e)))?;

        // Initialize CUDA context
        // CudaContext::new already returns Arc<CudaContext>
        let cuda_ctx = CudaContext::new(0).map_err(|e| {
            HardwareEncoderError::from(NvencError::CudaDeviceNotFound(format!(
                "Failed to create CUDA context: {e}"
            )))
        })?;

        // Clone the context Arc - we need to keep a reference for binding before operations
        let cuda_ctx_for_encoder = cuda_ctx.clone();

        // Create NVENC encoder with CUDA device
        let encoder = Encoder::initialize_with_cuda(cuda_ctx_for_encoder).map_err(|e| {
            HardwareEncoderError::from(NvencError::ApiInitFailed(format!(
                "Failed to initialize NVENC: {e}"
            )))
        })?;

        // Check H.264 encoding support
        let encode_guids = encoder.get_encode_guids().map_err(|e| {
            HardwareEncoderError::from(NvencError::ApiInitFailed(format!(
                "Failed to query encode GUIDs: {e}"
            )))
        })?;

        if !encode_guids.contains(&guid) {
            return Err(HardwareEncoderError::from(NvencError::CodecNotSupported {
                codec: format!("{codec:?}"),
                available: vec!["Unknown".to_string()],
            }));
        }

        // Check supported input formats
        let input_formats = encoder.get_supported_input_formats(guid).map_err(|e| {
            HardwareEncoderError::from(NvencError::ApiInitFailed(format!(
                "Failed to query input formats: {e}"
            )))
        })?;

        // NV12 in. The shared BGRA to NV12 conversion (hardware::nv12) produces the
        // full-range BT.709 that MS-RDPEGFX 3.3.8.3.1 defines and clients decode; handing
        // NVENC ARGB would let it convert internally, which is limited-range, and the
        // picture would show lifted blacks and dim whites in every client.
        let buffer_format = NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12;
        if !input_formats.contains(&buffer_format) {
            return Err(HardwareEncoderError::from(NvencError::ApiInitFailed(
                "NVENC does not accept NV12 input on this device".to_string(),
            )));
        }

        debug!("Using buffer format: {:?}", buffer_format);

        // Get preset config and modify as needed
        let preset_config = encoder
            .get_preset_config(guid, nvenc_preset.to_guid(), tuning.to_nvenc_tuning())
            .map_err(|e| {
                HardwareEncoderError::from(NvencError::ApiInitFailed(format!(
                    "Failed to get preset config: {e}"
                )))
            })?;

        // Customize encoder config
        let mut encode_config = preset_config.presetCfg;
        encode_config.version = NV_ENC_CONFIG_VER;
        // IDR placement is ours alone: The first picture and the ones asked for, and for
        // AVC444 (encode_nv12) the main and aux views' own decision per frame. An
        // encoder-side GOP would insert IDRs on its own schedule and desynchronise the two
        // views' DPB. The encoder decides the other pictures' type (enablePTD, below), so
        // with an infinite GOP and no B frames they're P frames.
        encode_config.gopLength = NVENC_INFINITE_GOPLENGTH;
        encode_config.frameIntervalP = 1; // No B-frames for low latency
        // The quality preset (P6 with default tuning) turns lookahead on, and with lookahead the
        // encoder holds frames back and answers NeedMoreInput until its look-ahead window fills.
        // A live capture never fills it, so every frame was dropped and the client saw nothing.
        encode_config.rcParams.set_enableLookahead(0);
        encode_config.rcParams.lookaheadDepth = 0;
        encode_config.rcParams.set_zeroReorderDelay(1);

        // Configure rate control for CBR
        encode_config.rcParams.averageBitRate = preset.bitrate_kbps() * 1000;
        encode_config.rcParams.maxBitRate = preset.bitrate_kbps() * 1500; // 1.5x headroom
        // The engine's rate buffer, in bits (kbps times ms).
        encode_config.rcParams.vbvBufferSize =
            preset.bitrate_kbps() * crate::config::RATE_BUFFER_MS;

        // H.264 High.
        encode_config.profileGUID = match codec {
            VideoCodec::H264 => NV_ENC_H264_PROFILE_HIGH_GUID,
        };

        // Full-range BT.709, as MS-RDPEGFX 3.3.8.3.1 defines for H.264 over EGFX. The VUI
        // below and the NV12 conversion in encode_bgra both come from this value.
        let color_space = ColorSpaceConfig::BT709_FULL;

        // Configure H.264 VUI parameters for proper color signaling
        // SAFETY: encodeCodecConfig is a union, we access h264Config for H.264 encoding
        if codec == VideoCodec::H264 {
            unsafe {
                let h264_config = &mut encode_config.encodeCodecConfig.h264Config;
                let vui = &mut h264_config.h264VUIParameters;

                h264_config.idrPeriod = NVENC_INFINITE_GOPLENGTH;

                // Enable video signal type and color description
                vui.videoSignalTypePresentFlag = 1;
                vui.colourDescriptionPresentFlag = 1;

                // Set color range (full or limited)
                vui.videoFullRangeFlag = if color_space.range == ColorRange::Full {
                    1
                } else {
                    0
                };

                // Set color primaries, transfer characteristics, and matrix coefficients
                vui.colourPrimaries = map_colour_primaries(color_space.primaries);
                vui.transferCharacteristics = map_transfer_characteristics(color_space.transfer);
                vui.colourMatrix = map_matrix_coefficients(color_space.matrix_coeff);
            }
        }

        info!(
            "🎨 NVENC VUI configured: primaries={:?}, transfer={:?}, matrix={:?}, range={:?}",
            color_space.primaries,
            color_space.transfer,
            color_space.matrix_coeff,
            color_space.range
        );

        // Initialize encoder params
        let mut init_params = EncoderInitParams::new(guid, width, height);
        init_params
            .preset_guid(nvenc_preset.to_guid())
            .tuning_info(tuning.to_nvenc_tuning())
            .framerate(30, 1)
            // The encoder decides each picture's type and keeps it as the next one's
            // reference. Without this every picture had to name its own type and none
            // was marked a reference, so NVENC coded each as an IDR: 60 IDRs in 60
            // frames, 5,085 kbps at 56.73 dB mean on the import test where it now makes
            // 2,050 kbps at 59.29 (lamco-rdp-server bug 40).
            .enable_picture_type_decision()
            .encode_config(&mut encode_config);

        // Start session - Box IMMEDIATELY to prevent move-invalidation
        // The nvidia-video-codec-sdk types contain internal pointers that become
        // invalid when moved. Boxing keeps them at a stable heap address.
        let session = Box::new(
            encoder
                .start_session(buffer_format, init_params)
                .map_err(|e| {
                    HardwareEncoderError::from(NvencError::SessionCreationFailed(format!(
                        "Failed to start session: {e}"
                    )))
                })?,
        );

        // Create input/output buffers - each wrapped in Option<Box> for move safety
        // SAFETY: We're extending the lifetime of buffers/bitstreams to 'static.
        // This is safe because we ensure they are dropped before the session.
        // The Session owns the Encoder, so the lifetime relationships are:
        // buffers/bitstreams <- session <- encoder
        let mut input_buffers = Vec::with_capacity(NUM_BUFFERS);
        let mut output_bitstreams = Vec::with_capacity(NUM_BUFFERS);

        for i in 0..NUM_BUFFERS {
            let input = session.create_input_buffer().map_err(|e| {
                HardwareEncoderError::from(NvencError::InputBufferError(format!(
                    "Failed to create input buffer {i}: {e}"
                )))
            })?;
            // SAFETY: Buffer<'a> borrows the Session. We erase the lifetime to
            // store it in the NvencEncoder struct alongside the Session it came
            // from. The Session field is never dropped before the buffers because
            // NvencEncoder::drop() releases buffers first (via input_buffers.clear()).
            // This transmute is necessary because cudarc's Buffer type captures a
            // lifetime parameter that prevents storing it next to its parent Session.
            let input: Buffer<'static> = unsafe { std::mem::transmute(input) };
            // Box to prevent move-invalidation
            input_buffers.push(Some(Box::new(input)));

            let output = session.create_output_bitstream().map_err(|e| {
                HardwareEncoderError::from(NvencError::BitstreamError(format!(
                    "Failed to create output bitstream {i}: {e}"
                )))
            })?;
            // SAFETY: Bitstream<'a> borrows the Session. Same lifetime erasure
            // rationale as Buffer above: the Session outlives these bitstreams
            // because NvencEncoder::drop() clears output_bitstreams before
            // dropping the Session.
            let output: Bitstream<'static> = unsafe { std::mem::transmute(output) };
            // Box to prevent move-invalidation
            output_bitstreams.push(Some(Box::new(output)));
        }

        info!(
            "✅ NVENC encoder initialized: {} input buffers, {} output bitstreams",
            input_buffers.len(),
            output_bitstreams.len()
        );

        // The driver may pad input rows. Learn the stride once by locking a buffer.
        let input_pitch = {
            let first = input_buffers[0].as_mut().ok_or_else(|| {
                HardwareEncoderError::from(NvencError::InputBufferError(
                    "input buffer 0 missing after creation".to_string(),
                ))
            })?;
            drop(first.lock().map_err(|e| {
                HardwareEncoderError::from(NvencError::InputBufferError(format!(
                    "Failed to lock input buffer to read its pitch: {e}"
                )))
            })?);
            first.pitch()
        };
        if input_pitch < width {
            return Err(HardwareEncoderError::from(NvencError::InputBufferError(
                format!("NVENC reports pitch {input_pitch} below the frame width {width}"),
            )));
        }
        debug!("NVENC input pitch: {input_pitch} for width {width}");

        let stats = HardwareEncoderStats::new("nvenc", preset.bitrate_kbps());

        let import = Self::open_import(&session, &cuda_ctx, width, height);

        Ok(Self {
            input_buffers,
            output_bitstreams,
            cuda_ctx,
            current_buffer: 0,
            codec,
            width,
            height,
            nvenc_preset,
            tuning,
            frame_count: 0,
            force_idr: true, // First frame is always IDR
            stats,
            color_space,
            nv12_scratch: Vec::new(),
            encode_config: Box::new(encode_config),
            bitrate_kbps: preset.bitrate_kbps(),
            input_pitch,
            pitched: Vec::new(),
            import,
            session, // MUST BE LAST for drop order safety
        })
    }

    /// The import route, or `None` (logged) when NVIDIA's EGL does not import
    /// DMA-BUFs for CUDA device 0 or a step of the setup fails.
    fn open_import(
        session: &Session,
        cuda_ctx: &std::sync::Arc<CudaContext>,
        width: u32,
        height: u32,
    ) -> Option<Box<ImportState>> {
        if let Err(e) = cuda_ctx.bind_to_thread() {
            info!("NVENC import unavailable: binding the CUDA context: {e:?}");
            return None;
        }
        let interop = match import::Interop::open(0) {
            Ok(interop) => interop,
            Err(e) => {
                info!("NVENC import unavailable: {e}");
                return None;
            }
        };
        let mut inputs = Vec::with_capacity(NUM_BUFFERS);
        let mut targets = Vec::with_capacity(NUM_BUFFERS);
        for _ in 0..NUM_BUFFERS {
            let picture = match interop.alloc_nv12(width, height) {
                Ok(picture) => picture,
                Err(e) => {
                    info!("NVENC import unavailable: {e}");
                    return None;
                }
            };
            let (ptr, pitch) = (picture.ptr, picture.pitch);
            let Ok(pitch32) = u32::try_from(pitch) else {
                info!("NVENC import unavailable: pitch {pitch} out of range");
                return None;
            };
            let registered = match session.register_generic_resource(
                picture,
                NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
                ptr as *mut std::ffi::c_void,
                pitch32,
            ) {
                Ok(registered) => registered,
                Err(e) => {
                    info!("NVENC import unavailable: registering a CUDA buffer: {e}");
                    return None;
                }
            };
            // SAFETY: as for the input buffers: the registration borrows the
            // boxed session, which outlives it (the import state drops first).
            let registered: RegisteredResource<'static, import::DeviceNv12> =
                unsafe { std::mem::transmute(registered) };
            inputs.push(Some(Box::new(registered)));
            targets.push((ptr, pitch));
        }
        info!(
            node = %interop.render_node().display(),
            "NVENC imports GPU buffers: EGL to CUDA, converted on the GPU"
        );
        Some(Box::new(ImportState {
            inputs,
            targets,
            interop,
        }))
    }

    /// Read the bitstream `buf_idx` just received and do the bookkeeping
    /// every encode shares.
    fn collect(
        &mut self,
        buf_idx: usize,
        timer: EncodeTimer,
        timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        let output_bitstream = self.output_bitstreams[buf_idx].as_mut().ok_or_else(|| {
            HardwareEncoderError::EncodeFailed("Output bitstream was dropped".to_string())
        })?;
        let (raw_data_copy, actual_is_idr) = {
            let lock = output_bitstream.lock().map_err(|e| {
                HardwareEncoderError::EncodeFailed(format!("Failed to lock output bitstream: {e}"))
            })?;

            let raw_data = lock.data().to_vec();
            let is_idr = matches!(
                lock.picture_type(),
                NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR | NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_I
            );
            (raw_data, is_idr)
        };

        // H.264 goes out as NVENC wrote it: An IDR carries its SPS and PPS
        // (OUTPUT_SPSPPS), a P frame none. mstsc's decoder reads parameter sets on a P
        // frame as a reinitialization and closes the graphics channel during a window
        // drag (the AVC444 encoder's rule, docs/bugs/AVC444-V140-REGRESSION.md).
        let encoded_data = raw_data_copy;

        let encode_time_ms = timer.elapsed_ms();
        self.stats
            .record_frame(encode_time_ms, encoded_data.len(), actual_is_idr);

        if self.force_idr {
            self.force_idr = false;
        }

        let frame_size = encoded_data.len();
        self.frame_count += 1;

        debug!(
            "NVENC: Encoded frame {} ({}) {} bytes in {:.2}ms",
            self.frame_count,
            if actual_is_idr { "IDR" } else { "P" },
            frame_size,
            encode_time_ms
        );

        Ok(Some(H264Frame {
            data: encoded_data,
            is_keyframe: actual_is_idr,
            timestamp_ms,
            size: frame_size,
        }))
    }

    fn picture_params(is_idr: bool, timestamp_ms: u64) -> EncodePictureParams {
        // The encoder decides picture types, so a key frame is forced by flag, with the
        // parameter sets in it; the picture type is only a hint.
        let flags = if is_idr {
            nvidia_video_codec_sdk::sys::nvEncodeAPI::NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32
                | nvidia_video_codec_sdk::sys::nvEncodeAPI::NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
                    as u32
        } else {
            0
        };
        EncodePictureParams {
            input_timestamp: timestamp_ms,
            picture_type: if is_idr {
                NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR
            } else {
                NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_P
            },
            codec_params: None,
            encode_pic_flags: flags,
        }
    }
}

impl NvencEncoder {
    /// Encode one NV12 frame laid out at the frame width. The caller decides `is_idr`.
    fn encode_frame(
        &mut self,
        nv12: &[u8],
        timestamp_ms: u64,
        is_idr: bool,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        let timer = EncodeTimer::start();

        // Bind CUDA context to this thread before NVENC operations
        // This is critical - CUDA contexts are thread-local and must be bound
        // before any NVENC API calls, including in Drop
        self.cuda_ctx.bind_to_thread().map_err(|e| {
            HardwareEncoderError::EncodeFailed(format!("Failed to bind CUDA context: {e:?}"))
        })?;

        // Get current buffer index
        let buf_idx = self.current_buffer;
        self.current_buffer = (self.current_buffer + 1) % NUM_BUFFERS;

        // Get buffer references - unwrap Option and deref Box
        let input_buffer = self.input_buffers[buf_idx].as_mut().ok_or_else(|| {
            HardwareEncoderError::EncodeFailed("Input buffer was dropped".to_string())
        })?;
        let output_bitstream = self.output_bitstreams[buf_idx].as_mut().ok_or_else(|| {
            HardwareEncoderError::EncodeFailed("Output bitstream was dropped".to_string())
        })?;

        // Lock the input buffer and write the frame at the driver's row stride
        {
            let mut lock = input_buffer.lock().map_err(|e| {
                HardwareEncoderError::EncodeFailed(format!("Failed to lock input buffer: {e}"))
            })?;
            let (w, h, pitch) = (
                self.width as usize,
                self.height as usize,
                self.input_pitch as usize,
            );
            if pitch == w {
                // SAFETY: nv12 is exactly w*h*3/2 bytes (checked by the callers) and the
                // buffer was created for a w x h NV12 frame with pitch == w.
                unsafe { lock.write(nv12) };
            } else {
                // Y rows at `pitch`, then the interleaved UV rows starting at pitch * height.
                self.pitched.resize(pitch * h * 3 / 2, 0);
                for row in 0..h {
                    self.pitched[row * pitch..row * pitch + w]
                        .copy_from_slice(&nv12[row * w..row * w + w]);
                }
                let (uv_src, uv_dst) = (w * h, pitch * h);
                for row in 0..h / 2 {
                    self.pitched[uv_dst + row * pitch..uv_dst + row * pitch + w]
                        .copy_from_slice(&nv12[uv_src + row * w..uv_src + row * w + w]);
                }
                // SAFETY: pitched holds pitch * h * 3 / 2 bytes, the size of the pitched NV12
                // input buffer.
                unsafe { lock.write(&self.pitched) };
            }
        }

        // Set up encode parameters
        self.session
            .encode_picture(
                &mut **input_buffer,
                &mut **output_bitstream,
                Self::picture_params(is_idr, timestamp_ms),
            )
            .map_err(|e| HardwareEncoderError::EncodeFailed(format!("NVENC encode failed: {e}")))?;

        self.collect(buf_idx, timer, timestamp_ms)
    }

    fn check_frame_size(&self, width: u32, height: u32) -> HardwareEncoderResult<()> {
        if width != self.width || height != self.height {
            return Err(HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: format!(
                    "resolution mismatch: encoder configured for {}x{}",
                    self.width, self.height
                ),
            });
        }
        Ok(())
    }
}

impl HardwareEncoder for NvencEncoder {
    fn encode_bgra(
        &mut self,
        bgra_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        self.check_frame_size(width, height)?;

        let expected_size = (width * height * 4) as usize;
        if bgra_data.len() < expected_size {
            return Err(HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: format!(
                    "buffer too small: {} < {} bytes",
                    bgra_data.len(),
                    expected_size
                ),
            });
        }

        let mut nv12 = std::mem::take(&mut self.nv12_scratch);
        bgra_to_nv12_into(
            bgra_data,
            width as usize,
            height as usize,
            &self.color_space,
            &mut nv12,
        );
        // A key frame only when asked, as every backend makes them (the AVC444 encoder's
        // five-second refresh is the caller's).
        let is_idr = self.force_idr || self.frame_count == 0;
        let encoded = self.encode_frame(&nv12, timestamp_ms, is_idr);
        self.nv12_scratch = nv12;
        encoded
    }

    fn encode_nv12(
        &mut self,
        nv12_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
        force_keyframe: bool,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        self.check_frame_size(width, height)?;

        let expected_size = (width * height * 3 / 2) as usize;
        if nv12_data.len() != expected_size {
            return Err(HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: format!(
                    "NV12 buffer is {} bytes, expected {}",
                    nv12_data.len(),
                    expected_size
                ),
            });
        }

        // AVC444 issues the main and aux views back to back and decides each IDR itself, so
        // there is no GOP counter here.
        let is_idr = force_keyframe || self.force_idr;
        self.encode_frame(nv12_data, timestamp_ms, is_idr)
    }

    fn imports(&self) -> Vec<(u32, Vec<u64>)> {
        self.import
            .as_ref()
            .map(|state| state.interop.formats())
            .unwrap_or_default()
    }

    fn device(&self) -> Option<nix::libc::dev_t> {
        let state = self.import.as_ref()?;
        std::fs::metadata(state.interop.render_node())
            .ok()
            .map(|m| std::os::unix::fs::MetadataExt::rdev(&m))
    }

    /// The import route: the buffer is converted on the GPU into the next
    /// registered NV12 picture, which NVENC then encodes. The producer's
    /// buffer is released once the conversion has finished.
    fn encode_dmabuf(
        &mut self,
        desc: &crate::frame::DmabufDesc,
        timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        if self.import.is_none() {
            return Err(HardwareEncoderError::UnsupportedConfig(
                "NVENC import unavailable on this device".to_string(),
            ));
        }
        self.check_frame_size(desc.width, desc.height)?;
        let timer = EncodeTimer::start();
        self.cuda_ctx.bind_to_thread().map_err(|e| {
            HardwareEncoderError::EncodeFailed(format!("Failed to bind CUDA context: {e:?}"))
        })?;
        let buf_idx = self.current_buffer;
        self.current_buffer = (self.current_buffer + 1) % NUM_BUFFERS;
        let is_idr = self.force_idr || self.frame_count == 0;
        let params = Self::picture_params(is_idr, timestamp_ms);
        let (width, height) = (self.width, self.height);
        {
            let Some(state) = self.import.as_mut() else {
                unreachable!("checked above");
            };
            let (ptr, pitch) = state.targets[buf_idx];
            let ImportState {
                inputs, interop, ..
            } = &mut **state;
            let target = inputs[buf_idx].as_mut().ok_or_else(|| {
                HardwareEncoderError::EncodeFailed("Import input was dropped".to_string())
            })?;
            interop
                .convert(desc, ptr, pitch, width, height)
                .map_err(|e| HardwareEncoderError::EncodeFailed(format!("DMA-BUF import: {e}")))?;
            let output = self.output_bitstreams[buf_idx].as_mut().ok_or_else(|| {
                HardwareEncoderError::EncodeFailed("Output bitstream was dropped".to_string())
            })?;
            self.session
                .encode_picture(&mut **target, &mut **output, params)
                .map_err(|e| {
                    HardwareEncoderError::EncodeFailed(format!("NVENC encode failed: {e}"))
                })?;
        }
        self.collect(buf_idx, timer, timestamp_ms)
    }

    fn force_keyframe(&mut self) {
        debug!("NVENC: Forcing IDR on next frame");
        self.force_idr = true;
    }

    fn stats(&self) -> HardwareEncoderStats {
        self.stats.clone()
    }

    fn backend_name(&self) -> &'static str {
        "nvenc"
    }

    fn supports_dynamic_resolution(&self) -> bool {
        false // NVENC requires session recreation for resolution change
    }

    fn supports_nv12(&self) -> bool {
        true // encode_nv12 above is a real implementation, not the trait default
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> HardwareEncoderResult<()> {
        if bitrate_kbps == self.bitrate_kbps {
            return Ok(());
        }

        self.cuda_ctx.bind_to_thread().map_err(|e| {
            HardwareEncoderError::EncodeFailed(format!("Failed to bind CUDA context: {e:?}"))
        })?;

        let mut config = *self.encode_config;
        config.rcParams.averageBitRate = bitrate_kbps * 1000;
        config.rcParams.maxBitRate = bitrate_kbps * 1500;
        config.rcParams.vbvBufferSize = bitrate_kbps * crate::config::RATE_BUFFER_MS;

        let mut init = EncoderInitParams::new(codec_guid(self.codec), self.width, self.height);
        init.preset_guid(self.nvenc_preset.to_guid())
            .tuning_info(self.tuning.to_nvenc_tuning())
            .framerate(30, 1)
            .enable_picture_type_decision()
            .encode_config(&mut config);

        // nvEncReconfigureEncoder without the reset or IDR flags: rate control changes on
        // the next frame and the stream keeps its reference frames.
        self.session.reconfigure(&mut init).map_err(|e| {
            HardwareEncoderError::EncodeFailed(format!("NVENC bitrate reconfigure failed: {e}"))
        })?;

        debug!(
            "NVENC: bitrate {} -> {} kbps without a keyframe",
            self.bitrate_kbps, bitrate_kbps
        );
        *self.encode_config = config;
        self.bitrate_kbps = bitrate_kbps;
        Ok(())
    }
}

pub fn is_nvidia_available() -> bool {
    use std::path::Path;

    // NVENC requires direct GPU access not available in Flatpak sandbox
    if crate::config::is_flatpak() {
        return false;
    }

    // Check for NVIDIA device nodes
    let nvidia_devices = ["/dev/nvidia0", "/dev/nvidiactl", "/dev/nvidia-uvm"];

    for device in &nvidia_devices {
        if Path::new(device).exists() {
            return true;
        }
    }

    Path::new("/proc/driver/nvidia/version").exists()
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "diagnostic utility for NVENC troubleshooting")
)]
fn get_nvidia_info() -> Option<(String, String)> {
    // Read driver version from /proc
    if let Ok(version) = std::fs::read_to_string("/proc/driver/nvidia/version") {
        // Parse version line like "NVRM version: NVIDIA UNIX x86_64 Kernel Module  535.154.05"
        if let Some(line) = version.lines().next()
            && let Some(ver_start) = line.find("Module")
        {
            let version_str = line[ver_start + 7..].trim().to_string();
            return Some(("NVIDIA GPU".to_string(), version_str));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn test_config() -> HardwareEncodingConfig {
        HardwareEncodingConfig {
            enabled: true,
            vaapi_device: PathBuf::from("/dev/dri/renderD128"),
            fallback_to_software: true,
            quality_preset: "balanced".to_string(),
            prefer_nvenc: true,
            ..HardwareEncodingConfig::default()
        }
    }

    #[test]
    fn test_nvenc_preset_from_quality() {
        assert_eq!(
            NvencPreset::from_quality_preset(QualityPreset::Speed),
            NvencPreset::P2
        );
        assert_eq!(
            NvencPreset::from_quality_preset(QualityPreset::Balanced),
            NvencPreset::P4
        );
        assert_eq!(
            NvencPreset::from_quality_preset(QualityPreset::Quality),
            NvencPreset::P6
        );
    }

    #[test]
    fn test_nvenc_tuning_from_quality() {
        assert_eq!(
            NvencTuning::from_quality_preset(QualityPreset::Speed),
            NvencTuning::UltraLowLatency
        );
        assert_eq!(
            NvencTuning::from_quality_preset(QualityPreset::Balanced),
            NvencTuning::LowLatency
        );
        assert_eq!(
            NvencTuning::from_quality_preset(QualityPreset::Quality),
            NvencTuning::Default
        );
    }

    #[test]
    fn test_nvidia_detection() {
        // This test may fail without actual hardware
        let available = is_nvidia_available();
        println!("NVIDIA available: {available}");

        if available && let Some((gpu, version)) = get_nvidia_info() {
            println!("GPU: {gpu}, Driver: {version}");
        }
    }

    #[test]
    #[ignore = "Requires NVIDIA GPU"]
    fn test_nvenc_encoder_creation() {
        let config = test_config();
        let result = NvencEncoder::new(&config, 1920, 1080, QualityPreset::Balanced);
        assert!(
            result.is_ok(),
            "Failed to create NVENC encoder: {:?}",
            result.err()
        );
    }
}
