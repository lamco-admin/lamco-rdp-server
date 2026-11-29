//! OpenH264 as a [`Backend`]: the nominal path's encoder. It never imports;
//! it takes BGRA rows and converts them itself, full-range BT.709 as
//! MS-RDPEGFX 3.3.8.3.1 mandates.

use tracing::{debug, info};

use super::{
    color_convert::{ColorMatrix, Yuv444Frame, bgra_to_yuv444_into, subsample_chroma_420_into},
    color_space::ColorSpaceConfig,
    encoder::{EncoderConfig, EncoderError, EncoderResult, load_openh264_api},
    openh264_compat,
};
use crate::{
    backend::{Backend, BackendInfo, Bitstream, EncodeParams, Input, LatencyClass, no_import},
    output::Codec,
};

/// Cisco's OpenH264, loaded at runtime, as one AVC420 backend.
pub struct OpenH264Backend {
    encoder: openh264_compat::VersionedEncoder,
    info: BackendInfo,
    /// The frame's 4:4:4 planes and its two subsampled chroma planes, kept between frames.
    /// OpenH264 reads the luma straight from `yuv444` and the chroma from these.
    yuv444: Yuv444Frame,
    chroma_u: Vec<u8>,
    chroma_v: Vec<u8>,
}

impl OpenH264Backend {
    /// Open an encoder for `config`. The H.264 level follows the configured
    /// size and frame rate when they are set.
    pub fn new(config: &EncoderConfig) -> EncoderResult<Self> {
        let level = config
            .width
            .zip(config.height)
            .map(|(w, h)| super::h264_level::H264Level::for_config(w, h, config.max_fps));

        // VUI (H.264 SPS color signaling), derived the same way Avc444Encoder
        // derives it: from the color matrix's actual pixel-math behavior, not
        // an independently-settable range field a caller could mismatch.
        // `encode` below always converts through `ColorMatrix::BT709`
        // full-range regardless of `config.color_space` (MS-RDPEGFX 3.3.8.3.1
        // mandates it unconditionally), so resolving the same default here
        // keeps VUI signaling honest about what the pixels actually are even
        // when a caller never sets `color_space` at all.
        let color_space = config.color_space.unwrap_or(ColorSpaceConfig::BT709_FULL);
        let vui = super::avc444_encoder::vui_from_color_space(&color_space);
        info!(
            "AVC420: VUI enabled ({}, primaries={}, transfer={}, matrix={})",
            if color_space.matrix.is_limited_range() {
                "limited range"
            } else {
                "full range"
            },
            color_space.vui_colour_primaries(),
            color_space.vui_transfer_characteristics(),
            color_space.vui_matrix_coefficients()
        );

        let compat_config = openh264_compat::EncoderConfig {
            bitrate_bps: config.bitrate_kbps * 1000,
            max_frame_rate: config.max_fps,
            usage_type: config.content_mode.usage_type(),
            num_threads: config.encoder_threads,
            enable_skip_frame: config.enable_skip_frame,
            max_qp: config.qp_max as i32,
            min_qp: config.qp_min as i32,
            level_idc: level.map(|l| l.to_openh264_level_idc()),
            vui,
            ..openh264_compat::EncoderConfig::default()
        };

        if let Some(level) = level {
            debug!(
                "Created H.264 encoder: bitrate={}kbps, max_fps={}, level={}",
                config.bitrate_kbps, config.max_fps, level
            );
        } else {
            debug!(
                "Created H.264 encoder: bitrate={}kbps, max_fps={} (level will be auto-detected)",
                config.bitrate_kbps, config.max_fps
            );
        }

        let api = load_openh264_api()?;
        info!("AVC420: {}", api.capabilities);
        let encoder = openh264_compat::VersionedEncoder::new(api, compat_config)
            .map_err(|e| EncoderError::InitFailed(format!("OpenH264 init failed: {e}")))?;

        Ok(Self {
            encoder,
            yuv444: Yuv444Frame::new(0, 0),
            chroma_u: Vec::new(),
            chroma_v: Vec::new(),
            info: BackendInfo {
                name: "openh264",
                codecs: vec![Codec::Avc420],
                imports: Vec::new(),
                device: None,
                takes_nv12: false,
                latency: LatencyClass::Standard,
                session_limit: None,
                aligned: None,
            },
        })
    }

    /// The ABI generation of the loaded library.
    pub fn abi(&self) -> openh264_compat::AbiGeneration {
        self.encoder.abi()
    }
}

impl Backend for OpenH264Backend {
    fn info(&self) -> &BackendInfo {
        &self.info
    }

    fn encode(
        &mut self,
        input: Input<'_>,
        timestamp_ms: u64,
        params: &EncodeParams,
    ) -> EncoderResult<Option<Bitstream>> {
        let (data, width, height) = match input {
            Input::Bgra {
                data,
                width,
                height,
            } => (data, width, height),
            Input::Nv12 { .. } => {
                return Err(EncoderError::EncodeFailed(
                    "openh264 takes BGRA, not NV12".to_string(),
                ));
            }
            Input::Dmabuf(_) => return Err(no_import("openh264")),
        };
        if params.force_keyframe {
            self.encoder.force_intra_frame();
        }

        // Color conversion: BGRA → YUV420, full-range BT.709 (pure Rust, no FFI).
        //
        // MS-RDPEGFX 3.3.8.3.1 mandates full-range BT.709 for AVC420/AVC444
        // color conversion unconditionally. openh264's own
        // `YUVBuffer::from_bgra8_source` hardcodes a limited-range BT.601
        // matrix internally (luma 16-235), so a spec-conformant decoder
        // reconstructs washed-out/crushed colors. The same conversion and
        // 4:2:0 packing `Avc444Encoder` uses for its main view, so both
        // encoders agree with each other and with the spec.
        //
        // The main view is the 4:4:4 luma as it is and the two chroma planes
        // subsampled (`pack_main_view`). It is built here in planes this
        // backend keeps, so a frame allocates nothing: the luma isn't copied,
        // and the chroma is subsampled into `chroma_u` and `chroma_v`.
        let (w, h) = (width as usize, height as usize);
        bgra_to_yuv444_into(data, w, h, ColorMatrix::BT709, &mut self.yuv444);
        subsample_chroma_420_into(&self.yuv444.u, w, h, &mut self.chroma_u);
        subsample_chroma_420_into(&self.yuv444.v, w, h, &mut self.chroma_v);

        let (y_stride, u_stride, v_stride) = (w, w / 2, w / 2);
        let encoded = self
            .encoder
            .encode(
                &self.yuv444.y,
                &self.chroma_u,
                &self.chroma_v,
                y_stride as i32,
                u_stride as i32,
                v_stride as i32,
                w as i32,
                h as i32,
                timestamp_ms as i64,
            )
            .map_err(|e| EncoderError::EncodeFailed(format!("OpenH264 encode failed: {e}")))?;

        // MS-RDPEGFX requires Annex B (start codes); OpenH264 emits it as is.
        let data = encoded.to_vec();
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(Bitstream {
            keyframe: encoded.is_keyframe(),
            data,
            imported: false,
        }))
    }

    fn request_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }

    fn set_bitrate(&mut self, kbps: u32) -> EncoderResult<()> {
        self.encoder
            .set_bitrate_bps(kbps.saturating_mul(1000))
            .map_err(EncoderError::EncodeFailed)
    }

    fn set_qp_floor(&mut self, floor: Option<u32>) -> EncoderResult<()> {
        let floor = floor.map(|qp| i32::try_from(qp).unwrap_or(i32::MAX));
        self.encoder
            .set_qp_floor(floor)
            .map_err(EncoderError::EncodeFailed)
    }
}
