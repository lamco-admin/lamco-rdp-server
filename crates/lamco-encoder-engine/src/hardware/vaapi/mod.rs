//! VA-API hardware encoder backend
//!
//! This module provides H.264 encoding using the Video Acceleration API (VA-API)
//! for Intel and AMD GPUs on Linux.
//!
//! # Supported Hardware
//!
//! - Intel Gen7+ (Haswell and newer) via iHD or i965 driver
//! - AMD GCN+ via radeonsi driver
//!
//! # Architecture
//!
//! ```text
//! BGRA Frame (PipeWire)                 GPU buffer (DMA-BUF)
//!       │                                     │
//!       ▼                                     ▼
//! bgra_to_nv12 (SIMD-optimized           DRM PRIME 2 import as an RGB
//! color conversion)                      surface, video processing into
//!       │                                the NV12 input surface (import.rs)
//!       ▼                                     │
//! Image::create_from (upload NV12 to surface) │
//!       │                                     │
//!       ▼                                     ▼
//! Picture (typestate: New → Begin → Render → End → Sync)
//!       │
//!       ▼
//! MappedCodedBuffer (read H.264 NAL units)
//! ```
//!
//! # Reference Frame Management
//!
//! The encoder maintains a separate set of reconstructed surfaces for
//! reference frame tracking. P-frames reference the most recently
//! encoded frame via the Decoded Picture Buffer (DPB), enabling true
//! inter-frame prediction for better compression.
//!
//! # Thread Safety
//!
//! VA-API encoders are NOT thread-safe. The encoder must be created and used
//! on the same thread. For async usage, run encoding on a dedicated thread.

use std::{path::Path, rc::Rc};

use cros_libva::{
    self as libva, BufferType, Context, Display, EncCodedBuffer, EncMiscParameter,
    EncMiscParameterFrameRate, EncMiscParameterHRD, EncMiscParameterRateControl,
    EncPackedHeaderParameter, EncPackedHeaderType, EncPictureParameter, EncSequenceParameter,
    EncSliceParameter, MappedCodedBuffer, Picture, RcFlags, Surface, UsageHint, VA_INVALID_ID,
    VA_INVALID_SURFACE, VA_PICTURE_H264_INVALID, VA_PICTURE_H264_SHORT_TERM_REFERENCE,
    VA_RT_FORMAT_YUV420, VAEntrypoint, VAImageFormat, VAProfile,
};
use tracing::{debug, info, warn};

use super::{
    EncodeTimer, H264Frame, HardwareEncoder, HardwareEncoderError, HardwareEncoderResult,
    HardwareEncoderStats, QualityPreset, VideoCodec, error::VaapiError, nv12::bgra_to_nv12_into,
};
use crate::{config::HardwareEncodingConfig, h264::color_space::ColorSpaceConfig};

mod h264_headers;
mod import;

pub(crate) use import::probe;

/// Number of surfaces in the input pool for triple buffering
const INPUT_SURFACE_POOL_SIZE: usize = 3;

/// Number of reconstructed surfaces for reference frame tracking.
/// We only need 2: one "current" being encoded, one "previous" as reference.
const RECON_SURFACE_POOL_SIZE: usize = 2;

/// Number of coded output buffers for pipelining. Reusing pooled
/// VAEncCodedBufferType VABufferIDs across encode operations was
/// investigated as a possible cause of self-test decode failures and ruled
/// out empirically (widening this pool, then eliminating reuse entirely via
/// per-frame create/destroy, did not change the failure pattern); the real
/// cause was an upstream OpenH264 decoder bug (cisco/openh264#3872),
/// unrelated to VA-API buffer management. Pooling is the pattern used by
/// reference VA-API encoders (libva-utils' h264encode.c, FFmpeg's
/// vaapi_encode.c) and avoids a vaCreateBuffer/vaDestroyBuffer pair every
/// frame for no benefit.
const CODED_BUFFER_COUNT: usize = 3;

/// H.264 slice type constants
const SLICE_TYPE_I: u8 = 2;
const SLICE_TYPE_P: u8 = 0;

/// The intra period the sequence parameters give the drivers' rate control,
/// which budgets for a key frame that often: Key frames come only on request
/// ([`VaapiEncoder::is_idr_frame`]), so it's the longest Intel's 16-bit GOP
/// size holds. Not 0: Mesa reads 0 as 30 frames.
const INTRA_PERIOD_HINT: u32 = 65_535;

/// `VACodedBufferSegment::status` bits (va.h). Not exposed by cros-libva's
/// generated bindings (they're plain `#define`s bindgen doesn't allowlist),
/// so mirrored here from the header directly.
mod coded_buf_status {
    /// At least one slice exceeded the maximum slice size specified.
    pub(super) const SLICE_OVERFLOW: u32 = 0x200;
    /// The peak bitrate was exceeded for this frame.
    pub(super) const BITRATE_OVERFLOW: u32 = 0x400;
    /// Encoded frame size exceeded `VAEncMiscParameterTypeMaxFrameSize`.
    pub(super) const FRAME_SIZE_OVERFLOW: u32 = 0x1000;
    /// The driver itself considers the bitstream bad or corrupt.
    pub(super) const BAD_BITSTREAM: u32 = 0x8000;
}

/// Metadata for a reconstructed reference frame in the DPB
#[derive(Clone)]
struct DpbEntry {
    /// VA surface ID of the reconstructed picture
    surface_id: u32,
    /// H.264 frame_num
    frame_num: u16,
    /// Picture Order Count
    poc: i32,
}

/// VA-API H.264 encoder
///
/// Provides GPU-accelerated H.264 encoding for Intel and AMD GPUs.
/// Uses surface pooling and image upload for color conversion.
///
/// # Reference Frame Tracking
///
/// Maintains a Decoded Picture Buffer (DPB) with the last reconstructed
/// frame as a short-term reference. P-frames predict from this reference,
/// enabling true temporal compression.
///
/// # Thread Safety
///
/// This encoder is NOT `Send` due to VA-API's thread-local design.
/// Create and use on the same thread.
pub struct VaapiEncoder {
    /// The display the surfaces and contexts belong to.
    display: Rc<Display>,

    /// Encode context
    context: Rc<Context>,

    /// The video processor for the import route (specification 02
    /// section 5), when the device has one; `None` means this encoder
    /// imports nothing and the engine maps.
    vpp: Option<import::Vpp>,

    /// Input surfaces (NV12 format, for uploading BGRA→NV12 data)
    input_surfaces: Vec<Surface<()>>,

    /// Reconstructed surfaces (separate from input, used for reference frames)
    recon_surfaces: Vec<Surface<()>>,

    /// Current input surface index (round-robin)
    current_input_surface: usize,

    /// Current reconstructed surface index (alternates 0/1)
    current_recon_surface: usize,

    /// Coded buffers for output (pooled, round-robin)
    coded_buffers: Vec<EncCodedBuffer>,

    /// Capacity of each coded buffer, in bytes.
    coded_buffer_size: usize,

    /// Current coded buffer index (round-robin)
    current_coded_buffer: usize,

    /// Decoded Picture Buffer: last reconstructed frame used as reference
    last_ref: Option<DpbEntry>,

    /// Cached SPS/PPS from last IDR frame
    cached_sps_pps: Option<Vec<u8>>,

    /// Frame dimensions
    width: u32,
    height: u32,

    /// Quality preset
    preset: QualityPreset,

    /// Frame counter
    frame_count: u64,

    /// `frame_count` value at the most recent IDR. H.264 requires an IDR
    /// picture's `frame_num` to be exactly 0 (spec 7.4.3); `frame_num` is
    /// derived as `frame_count - idr_base_frame_count` so it resets to 0 on
    /// every IDR instead of counting up for the whole encoder lifetime.
    idr_base_frame_count: u64,

    /// H.264 `idr_pic_id` (spec 7.4.3) for the next IDR slice. Must not
    /// repeat between consecutive IDR pictures in the coded video sequence
    /// -- unlike `frame_num`, which is intentionally always 0 on IDR.
    /// Incremented (mod 65536) each time an IDR is emitted.
    idr_pic_id_counter: u16,

    /// Force next frame to be IDR
    force_idr: bool,

    /// Bitrate or QP floor changed; the rate control goes out with the next
    /// picture, IDR or not.
    rate_control_changed: bool,

    /// Encoder statistics
    stats: HardwareEncoderStats,

    /// VA driver name (e.g., "iHD", "i965", "radeonsi")
    driver_name: String,

    /// Negotiated H.264 profile_idc (100=High, 77=Main), needed to build the
    /// packed SPS/PPS headers this encoder submits on every IDR frame.
    profile_idc: u8,

    /// Target bitrate in bits per second
    bitrate_bps: u32,

    /// Minimum QP raised by encoding adaptation while the client is
    /// backlogged; applied with the next picture's rate control.
    qp_floor: Option<u32>,

    /// NV12 image format for uploads
    nv12_format: VAImageFormat,

    /// Color space configuration for conversion and VUI
    color_space: ColorSpaceConfig,
    /// The NV12 form of the frame being encoded, kept between frames (see `bgra_to_nv12_into`).
    nv12_scratch: Vec<u8>,

    /// H.264 slices carry a packed slice header ([`h264_packed_headers`]).
    pack_slice_header: bool,
}

/// What the driver offers for an encode config attribute of `profile`, as
/// its bit mask; `None` when it can't say or offers nothing.
fn offered(
    display: &Display,
    profile: VAProfile::Type,
    attribute: libva::VAConfigAttribType::Type,
) -> Option<u32> {
    let mut query = [libva::VAConfigAttrib {
        type_: attribute,
        value: 0,
    }];
    display
        .get_config_attributes(profile, VAEntrypoint::VAEntrypointEncSlice, &mut query)
        .ok()?;
    let [libva::VAConfigAttrib { value, .. }] = query;
    (value != libva::VA_ATTRIB_NOT_SUPPORTED && value != 0).then_some(value)
}

/// The packed H.264 headers this encoder writes: SPS and PPS always (Intel's
/// driver writes neither), and the slice header only for Mesa, which writes
/// none of its own (see h264_headers.rs). The config declares what's offered
/// of those; the result says whether slice headers go out.
fn h264_packed_headers(
    display: &Display,
    profile: VAProfile::Type,
    vendor_string: &str,
) -> (Option<u32>, bool) {
    let mut wanted = libva::VA_ENC_PACKED_HEADER_SEQUENCE | libva::VA_ENC_PACKED_HEADER_PICTURE;
    if packs_slice_header(vendor_string) {
        wanted |= libva::VA_ENC_PACKED_HEADER_SLICE;
    }
    let offered = offered(
        display,
        profile,
        libva::VAConfigAttribType::VAConfigAttribEncPackedHeaders,
    )
    .map(|offered| offered & wanted)
    .filter(|declared| *declared != 0);
    let slices = offered.is_some_and(|declared| declared & libva::VA_ENC_PACKED_HEADER_SLICE != 0);
    (offered, slices)
}

/// Whether the slice header is packed here rather than left to the driver:
/// Only on Mesa's Gallium drivers, which write no slice header of their own
/// since 24.3 (bug 39). Intel's iHD writes its own when none is packed, as
/// it did for 1.4.5, and offers to take one; given ours it escaped the
/// already escaped header a second time, so an IDR whose `idr_pic_id` put
/// `00 00 03` in its header (31, 47, 63, ...) came out undecodable and mstsc
/// stopped acknowledging frames (bug d26eb3eb, from de28c2922 packing it on
/// every driver that offered it).
fn packs_slice_header(vendor_string: &str) -> bool {
    vendor_string.starts_with("Mesa Gallium driver ")
}

/// The rate control mode an encode config asks for: Variable bitrate capped
/// at the target (`VA_RC_VBR`; the rate control buffer's target percentage
/// of 100 makes the target the cap) where the driver offers it, else
/// constant bitrate, else none and the driver's default. Without one,
/// Intel's H.264 driver picks a mode the rate control buffers don't steer:
/// the import test's stream came out byte for byte the same at 5,000 and at
/// 150 kbps, 529 kbps (lamco-rdp-server bug 38). Variable over constant:
/// Both hold the cap on the B60 (188 and 192 kbps on a 150 kbps target), but
/// constant spends the target whether the picture needs it or not (4,020
/// kbps at 5,000 against variable's 1,137 on that pattern).
fn rate_control_mode(display: &Display, profile: VAProfile::Type) -> Option<u32> {
    let Some(offered) = offered(
        display,
        profile,
        libva::VAConfigAttribType::VAConfigAttribRateControl,
    ) else {
        warn!("VA-API rate control modes unreadable or none; the driver's default applies");
        return None;
    };
    let mode = [libva::VA_RC_VBR, libva::VA_RC_CBR]
        .into_iter()
        .find(|mode| offered & mode != 0);
    if mode.is_none() {
        warn!(
            "VA-API driver offers neither variable nor constant bitrate ({offered:#x}); \
             the driver's default applies and bitrate changes may not reach it"
        );
    }
    mode
}

/// Parses a VA-API vendor string for a Mesa RadeonSI (AMD) version, returning
/// `Some((major, minor, patch))` only when it falls in the 26.0.0-26.2.0 range
/// that corrupts VA-API H.264/HEVC encode output (bisected upstream to a
/// gallium-frontend regression, fixed in 26.2.1, 2026-08-20). Vendor string
/// format: "Mesa Gallium driver X.Y.Z for AMD ...". Intel's iHD driver is a
/// separate codebase and unaffected, so this only matches "for AMD".
fn broken_mesa_amd_encode_version(vendor_string: &str) -> Option<(u32, u32, u32)> {
    let after = vendor_string.strip_prefix("Mesa Gallium driver ")?;
    if !after.contains("for AMD") {
        return None;
    }
    let version = after.split_whitespace().next()?;
    let mut parts = version.split('.').filter_map(|p| p.parse::<u32>().ok());
    let (major, minor, patch) = (parts.next()?, parts.next()?, parts.next()?);
    let broken = major == 26 && (minor == 0 || minor == 1 || (minor == 2 && patch == 0));
    broken.then_some((major, minor, patch))
}

/// Warn once at encoder init if [`broken_mesa_amd_encode_version`] matches.
fn warn_if_broken_mesa_amd_encode(vendor_string: &str) {
    if let Some((major, minor, patch)) = broken_mesa_amd_encode_version(vendor_string) {
        warn!(
            "Mesa {major}.{minor}.{patch} has a known VA-API H.264/HEVC encode \
             corruption bug on AMD (radeonsi), fixed in Mesa 26.2.1 (2026-08-20). \
             Encoded video may be corrupted; update Mesa or switch to a different \
             hardware-encoding backend (nvenc, vulkan-video) or software encoding."
        );
    }
}

impl VaapiEncoder {
    /// An H.264 encoder.
    pub fn new(
        hw_config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
        preset: QualityPreset,
    ) -> HardwareEncoderResult<Self> {
        Self::new_for(hw_config, width, height, preset, VideoCodec::H264)
    }

    /// An encoder of `codec`.
    pub fn new_for(
        hw_config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
        preset: QualityPreset,
        codec: VideoCodec,
    ) -> HardwareEncoderResult<Self> {
        // Validate dimensions (must be even for H.264)
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: "dimensions must be non-zero and even".to_string(),
            });
        }

        let device_path = hw_config.vaapi_device.to_string_lossy().to_string();

        // Check if device exists
        if !Path::new(&device_path).exists() {
            return Err(HardwareEncoderError::from(VaapiError::DeviceOpenFailed {
                path: hw_config.vaapi_device.clone(),
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "Device not found"),
            }));
        }

        info!(
            "Initializing VA-API encoder: {}x{}, preset={}, device={}",
            width, height, preset, device_path
        );

        // Open VA display from DRM device
        let display = Display::open_drm_display(Path::new(&device_path))
            .map_err(|e| VaapiError::DisplayInitFailed(format!("{e:?}")))?;

        // Get driver info
        let driver_name = display
            .query_vendor_string()
            .unwrap_or_else(|_| "unknown".to_string());
        debug!("VA-API vendor: {}", driver_name);
        warn_if_broken_mesa_amd_encode(&driver_name);

        // Check for H.264 encode support
        let profiles = display
            .query_config_profiles()
            .map_err(|e| VaapiError::ProfileQueryFailed(e.to_string()))?;

        // H.264: High, else Main.
        let h264_profile = match codec {
            VideoCodec::H264 if profiles.contains(&VAProfile::VAProfileH264High) => {
                VAProfile::VAProfileH264High
            }
            VideoCodec::H264 if profiles.contains(&VAProfile::VAProfileH264Main) => {
                VAProfile::VAProfileH264Main
            }
            VideoCodec::H264 => {
                return Err(HardwareEncoderError::from(VaapiError::H264NotSupported));
            }
        };
        // ITU-T H.264 Table 6-1 profile_idc values, needed verbatim in the
        // packed SPS this encoder builds (see h264_headers.rs).
        let profile_idc = match h264_profile {
            VAProfile::VAProfileH264High => h264_headers::PROFILE_IDC_HIGH,
            _ => 77, // VAProfileH264Main
        };

        debug!("Using H.264 profile: {:?}", h264_profile);

        // Check for encode entrypoint
        let entrypoints = display
            .query_config_entrypoints(h264_profile)
            .map_err(|e| VaapiError::EntrypointQueryFailed(e.to_string()))?;

        if !entrypoints.contains(&VAEntrypoint::VAEntrypointEncSlice) {
            return Err(HardwareEncoderError::from(VaapiError::EncodeNotSupported));
        }

        // Create encode config: The rate control mode of
        // [`rate_control_mode`], and the packed headers this encoder supplies,
        // for H.264 those of [`h264_packed_headers`].
        let rate_control = rate_control_mode(&display, h264_profile);
        let (packed_headers, pack_slice_header) = match codec {
            VideoCodec::H264 => h264_packed_headers(&display, h264_profile, &driver_name),
        };
        let mut attributes = Vec::with_capacity(2);
        if let Some(mode) = rate_control {
            attributes.push(libva::VAConfigAttrib {
                type_: libva::VAConfigAttribType::VAConfigAttribRateControl,
                value: mode,
            });
        }
        if let Some(headers) = packed_headers {
            attributes.push(libva::VAConfigAttrib {
                type_: libva::VAConfigAttribType::VAConfigAttribEncPackedHeaders,
                value: headers,
            });
        }
        let config = display
            .create_config(attributes, h264_profile, VAEntrypoint::VAEntrypointEncSlice)
            .map_err(|e| VaapiError::ConfigCreateFailed(e.to_string()))?;

        // Create input surfaces (for uploading NV12 data)
        let input_surfaces = display
            .create_surfaces(
                VA_RT_FORMAT_YUV420,
                Some(u32::from_ne_bytes(*b"NV12")),
                width,
                height,
                Some(UsageHint::USAGE_HINT_ENCODER),
                vec![(); INPUT_SURFACE_POOL_SIZE],
            )
            .map_err(|e| VaapiError::SurfaceCreateFailed(e.to_string()))?;

        // Create reconstructed surfaces (separate pool for reference tracking)
        let recon_surfaces = display
            .create_surfaces(
                VA_RT_FORMAT_YUV420,
                Some(u32::from_ne_bytes(*b"NV12")),
                width,
                height,
                Some(UsageHint::USAGE_HINT_ENCODER),
                vec![(); RECON_SURFACE_POOL_SIZE],
            )
            .map_err(|e| VaapiError::SurfaceCreateFailed(format!("reconstructed surfaces: {e}")))?;

        info!(
            "Created {} input + {} reconstructed surfaces",
            input_surfaces.len(),
            recon_surfaces.len()
        );

        // Create encode context. Surfaces are already allocated; passing None is
        // valid since the context will bind to surfaces during picture creation.
        let context = display
            .create_context(
                &config,
                width,
                height,
                None::<&Vec<Surface<()>>>,
                true, // progressive
            )
            .map_err(|e| VaapiError::ContextCreateFailed(e.to_string()))?;

        // The import route needs the device's video processor; without it
        // the encoder still works, on uploaded NV12 only.
        let vpp = match import::Vpp::open(&display, width, height) {
            Ok(vpp) => Some(vpp),
            Err(e) => {
                info!("VA-API import unavailable on {device_path}: {e}");
                None
            }
        };

        // Query NV12 image format
        let image_formats = display.query_image_formats().map_err(|e| {
            HardwareEncoderError::EncodeFailed(format!("Failed to query image formats: {e}"))
        })?;

        let nv12_format = image_formats
            .iter()
            .find(|f| f.fourcc == u32::from_ne_bytes(*b"NV12"))
            .copied()
            .ok_or_else(|| {
                HardwareEncoderError::EncodeFailed("NV12 format not supported".to_string())
            })?;

        // Coded buffer size: raw-frame-sized (1.5x for NV12) was tight enough
        // to have zero headroom for anything beyond slice data -- notably the
        // packed SPS/PPS headers this encoder submits on every IDR (see
        // add_packed_headers) were never budgeted for. Match FFmpeg's
        // vaapi_encode.c sizing (3*w*h + 65536), which is what every other
        // reference VA-API H.264 encoder we compared against uses -- roughly
        // double our previous allocation.
        let coded_buffer_size = (3 * width * height + 65536) as usize;

        // Create pooled coded output buffers
        let mut coded_buffers = Vec::with_capacity(CODED_BUFFER_COUNT);
        for i in 0..CODED_BUFFER_COUNT {
            let coded_buffer = context.create_enc_coded(coded_buffer_size).map_err(|e| {
                HardwareEncoderError::EncodeFailed(format!(
                    "Failed to create coded buffer {i}: {e}"
                ))
            })?;
            coded_buffers.push(coded_buffer);
        }

        // Calculate bitrate based on preset
        let bitrate_kbps = preset.bitrate_kbps();
        let bitrate_bps = bitrate_kbps * 1000;

        let stats = HardwareEncoderStats::new("vaapi", bitrate_kbps);

        // MS-RDPEGFX 3.3.8.3.1 mandates full-range BT.709 for AVC420/AVC444
        // color conversion unconditionally (no resolution carve-out) — see
        // ColorSpaceConfig::from_config's "auto" arm, which the software
        // AVC420/AVC444 encoders already default to. The previous
        // OpenH264-compatible (BT.601 limited) choice here was inconsistent
        // with that and, since real RDP clients commonly don't honor the VUI
        // range flag for AVC420, rendered visibly washed out/low-contrast.
        let color_space = ColorSpaceConfig::BT709_FULL;

        info!(
            "VA-API encoder initialized: {}x{}, {}kbps {}, key frames on request, \
             color_space={}, {} coded buffers of {} bytes",
            width,
            height,
            bitrate_kbps,
            match rate_control {
                Some(libva::VA_RC_VBR) => "capped variable bitrate",
                Some(_) => "constant bitrate",
                None => "in the driver's default rate control",
            },
            color_space.description(),
            coded_buffers.len(),
            coded_buffer_size
        );

        Ok(Self {
            display,
            context,
            vpp,
            input_surfaces,
            recon_surfaces,
            current_input_surface: 0,
            current_recon_surface: 0,
            coded_buffers,
            coded_buffer_size,
            current_coded_buffer: 0,
            last_ref: None,
            cached_sps_pps: None,
            width,
            height,
            preset,
            frame_count: 0,
            idr_base_frame_count: 0,
            idr_pic_id_counter: 0,
            force_idr: true, // First frame is always IDR
            rate_control_changed: false,
            stats,
            driver_name,
            profile_idc,
            bitrate_bps,
            qp_floor: None,
            nv12_format,
            color_space,
            nv12_scratch: Vec::new(),
            pack_slice_header,
        })
    }

    /// `pic_init_qp` per quality preset. Shared by the picture-parameter
    /// buffer sent to the driver and the packed PPS we build ourselves, so
    /// the two can never disagree about the initial QP.
    fn pic_init_qp(&self) -> u8 {
        match self.preset {
            QualityPreset::Speed => 28,
            QualityPreset::Balanced => 23,
            QualityPreset::Quality => 18,
        }
    }

    /// A key frame only when asked: The first picture, `force_keyframe` and
    /// `request_keyframe`, as every backend now makes them. The preset's
    /// 30-frame cadence made a key frame a second on Balanced, which on a
    /// page of text was a 305 KB frame on the B60, half a second of a 5 Mbps
    /// link each second (lamco-admin measurements/2026-10-23-rate-buffer).
    /// The AVC444 encoder's own five-second refresh is the caller's and stays.
    fn is_idr_frame(&self) -> bool {
        self.force_idr || self.frame_count == 0
    }

    /// The next input surface in the pool, round robin.
    fn next_input_surface(&mut self) -> usize {
        let input_idx = self.current_input_surface;
        self.current_input_surface = (self.current_input_surface + 1) % self.input_surfaces.len();
        input_idx
    }

    /// Upload one NV12 picture into the input surface at `input_idx`.
    fn upload_nv12(
        &mut self,
        input_idx: usize,
        nv12_data: &[u8],
        width: u32,
        height: u32,
    ) -> HardwareEncoderResult<()> {
        let mut image = libva::Image::create_from(
            &self.input_surfaces[input_idx],
            self.nv12_format,
            (width, height),
            (width, height),
        )
        .map_err(|e| HardwareEncoderError::EncodeFailed(format!("Failed to create image: {e}")))?;

        // The driver decides where each plane starts and how long its rows
        // are (iHD aligns the surface height, so the UV plane does not start
        // at width * height). nv12_data is tightly packed, so copy it plane by
        // plane and row by row into the layout the VAImage describes.
        let offsets = image.image().offsets;
        let pitches = image.image().pitches;
        let w = width as usize;
        let h = height as usize;
        let uv_rows = h.div_ceil(2);
        let image_data = image.as_mut();
        let y_end = offsets[0] as usize + (h.saturating_sub(1)) * pitches[0] as usize + w;
        let uv_end = offsets[1] as usize + (uv_rows.saturating_sub(1)) * pitches[1] as usize + w;
        if nv12_data.len() < w * h + w * uv_rows
            || (pitches[0] as usize) < w
            || (pitches[1] as usize) < w
            || y_end > image_data.len()
            || uv_end > image_data.len()
        {
            warn!(
                frame_count = self.frame_count,
                nv12_len = nv12_data.len(),
                image_len = image_data.len(),
                ?offsets,
                ?pitches,
                "vaapi diag: NV12 frame does not fit the VA image layout, frame skipped"
            );
            return Err(HardwareEncoderError::EncodeFailed(
                "NV12 frame does not fit the VA image layout".to_string(),
            ));
        }
        let (y_src, uv_src) = nv12_data.split_at(w * h);
        for row in 0..h {
            let d = offsets[0] as usize + row * pitches[0] as usize;
            image_data[d..d + w].copy_from_slice(&y_src[row * w..row * w + w]);
        }
        for row in 0..uv_rows {
            let d = offsets[1] as usize + row * pitches[1] as usize;
            image_data[d..d + w].copy_from_slice(&uv_src[row * w..row * w + w]);
        }
        // Image dropped here, which triggers vaPutImage to upload to surface
        Ok(())
    }

    /// Shared VA-API encode core: upload one NV12 frame and encode it with the
    /// supplied IDR decision. Both `encode_bgra` and `encode_nv12` funnel
    /// through here so picture/slice/rate-control setup and DPB tracking live in
    /// one place. The caller owns the IDR decision and the force_idr flag reset.
    fn encode_nv12_core(
        &mut self,
        nv12_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
        is_idr: bool,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        let timer = EncodeTimer::start();
        let input_idx = self.next_input_surface();
        self.upload_nv12(input_idx, nv12_data, width, height)?;
        self.encode_input(input_idx, width, height, timestamp_ms, is_idr, timer)
    }

    /// Encode the picture already in the input surface at `input_idx`,
    /// whether uploaded or converted there from an imported buffer. `timer`
    /// started when the caller began preparing the picture, so the encode
    /// time counts the upload or the conversion.
    fn encode_input(
        &mut self,
        input_idx: usize,
        width: u32,
        height: u32,
        timestamp_ms: u64,
        is_idr: bool,
        timer: EncodeTimer,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        // Get next reconstructed surface (alternates between 2)
        let recon_idx = self.current_recon_surface;
        self.current_recon_surface = (self.current_recon_surface + 1) % self.recon_surfaces.len();

        // Get next coded buffer
        let coded_idx = self.current_coded_buffer;
        self.current_coded_buffer = (self.current_coded_buffer + 1) % self.coded_buffers.len();

        debug!(
            frame_count = self.frame_count,
            is_idr,
            input_idx,
            input_surface_id = self.input_surfaces[input_idx].id(),
            recon_idx,
            recon_surface_id = self.recon_surfaces[recon_idx].id(),
            coded_idx,
            coded_buffer_id = self.coded_buffers[coded_idx].id(),
            "vaapi diag: surface/buffer IDs for this frame"
        );

        // Build encoding parameters
        let mb_width = width.div_ceil(16);
        let mb_height = height.div_ceil(16);
        let num_macroblocks = mb_width * mb_height;

        // Create Picture from the INPUT surface (data source)
        let mut picture = Picture::new(
            timestamp_ms,
            Rc::clone(&self.context),
            &self.input_surfaces[input_idx],
        );

        // IDR frames: submit SPS + rate control parameters
        if is_idr {
            // Reset DPB and frame_num baseline on IDR
            self.last_ref = None;
            self.idr_base_frame_count = self.frame_count;
            // idr_pic_id must not repeat between consecutive IDR pictures
            // (spec 7.4.3); frame_num is always 0 on IDR so it can't serve
            // this purpose. Advance a dedicated counter instead.
            self.idr_pic_id_counter = self.idr_pic_id_counter.wrapping_add(1);

            let seq_param = self.build_sequence_params(mb_width as u16, mb_height as u16);
            let seq_buffer = self
                .context
                .create_buffer(BufferType::EncSequenceParameter(
                    EncSequenceParameter::H264(seq_param),
                ))
                .map_err(|e| {
                    HardwareEncoderError::EncodeFailed(format!("Failed to create seq buffer: {e}"))
                })?;
            picture.add_buffer(seq_buffer);

            // Explicitly submit SPS/PPS as packed headers. This driver does
            // not auto-generate parameter sets into the coded output from
            // the EncSequenceParameter/EncPictureParameter buffers alone —
            // see h264_headers.rs for the full story.
            self.add_packed_headers(&mut picture, mb_width as u16, mb_height as u16)?;
        }

        // The driver keeps rate control until it is sent again, and takes a
        // new one on any picture (as Chromium's encoder does on every frame),
        // so a bitrate or QP floor change needs no keyframe.
        if is_idr || self.rate_control_changed {
            for rc_buf_type in self.build_rate_control_buffers() {
                let buf = self.context.create_buffer(rc_buf_type).map_err(|e| {
                    HardwareEncoderError::EncodeFailed(format!(
                        "Failed to create rate control buffer: {e}"
                    ))
                })?;
                picture.add_buffer(buf);
            }
            self.rate_control_changed = false;
        }

        // Build picture params with reference frame tracking.
        // CurrPic uses the RECONSTRUCTED surface (where the encoder writes its output).
        // reference_frames contains the previous reconstructed frame for P-frame prediction.
        let frame_num = ((self.frame_count - self.idr_base_frame_count)
            % (1 << h264_headers::LOG2_MAX_FRAME_NUM)) as u16;
        // POC counts frames since the last IDR, one per frame. An IDR must
        // have POC 0, and OpenH264 (the IronRDP clients' decoder) outputs a
        // non-baseline frame only once its POC is at most one past the last
        // output, so a step of 2 made it hold every frame until its picture
        // pool ran out.
        let poc = (self.frame_count - self.idr_base_frame_count) as i32;

        let pic_param = self.build_picture_params(
            self.recon_surfaces[recon_idx].id(),
            self.coded_buffers[coded_idx].id(),
            is_idr,
            frame_num,
            poc,
        );
        let pic_buffer = self
            .context
            .create_buffer(BufferType::EncPictureParameter(EncPictureParameter::H264(
                pic_param,
            )))
            .map_err(|e| {
                HardwareEncoderError::EncodeFailed(format!("Failed to create pic buffer: {e}"))
            })?;
        picture.add_buffer(pic_buffer);

        // The packed slice header goes before its parameters, as FFmpeg sends
        // them; Mesa reads the picture type from the picture parameters to
        // parse it.
        let one_reference = !is_idr && self.last_ref.is_some();
        if self.pack_slice_header {
            let (header, bits) = h264_headers::build_slice_header_nal(&h264_headers::SliceHeader {
                idr: is_idr,
                frame_num,
                idr_pic_id: self.idr_pic_id_counter,
                pic_order_cnt_lsb: (poc & ((1 << h264_headers::LOG2_MAX_POC_LSB) - 1)) as u16,
                one_reference,
            });
            self.add_packed_header(&mut picture, EncPackedHeaderType::Slice, header, bits)?;
        }

        // Build slice params with reference list
        let slice_param =
            self.build_slice_params(num_macroblocks, is_idr, self.idr_pic_id_counter, poc);
        let slice_buffer = self
            .context
            .create_buffer(BufferType::EncSliceParameter(EncSliceParameter::H264(
                slice_param,
            )))
            .map_err(|e| {
                HardwareEncoderError::EncodeFailed(format!("Failed to create slice buffer: {e}"))
            })?;
        picture.add_buffer(slice_buffer);

        // Execute encoding pipeline: begin -> render -> end -> sync
        let picture = picture.begin().map_err(|e| {
            HardwareEncoderError::EncodeFailed(format!("vaBeginPicture failed: {e}"))
        })?;
        let picture = picture.render().map_err(|e| {
            HardwareEncoderError::EncodeFailed(format!("vaRenderPicture failed: {e}"))
        })?;
        let picture = picture
            .end()
            .map_err(|e| HardwareEncoderError::EncodeFailed(format!("vaEndPicture failed: {e}")))?;
        let _picture = picture.sync().map_err(|(e, _)| {
            HardwareEncoderError::EncodeFailed(format!("vaSyncSurface failed: {e}"))
        })?;

        // DIAGNOSTIC (temporary): confirm the recon surface the driver just
        // wrote is actually idle post-sync. vaSyncSurface is called on the
        // INPUT surface (cros-libva syncs whatever Picture was constructed
        // from -- see Picture::sync's doc comment: "safe to use the render
        // target for a different picture" upon return); this directly checks
        // whether that guarantee actually extends to the separate recon
        // surface on this driver. (query_error() was tried too but this
        // driver doesn't support vaQuerySurfaceError for encode surfaces --
        // always "invalid VAContextID" -- so it's dropped rather than log
        // noise on every frame.)
        {
            let recon = &self.recon_surfaces[recon_idx];
            let status = recon.query_status();
            debug!(
                frame_count = self.frame_count,
                recon_surface_id = recon.id(),
                ?status,
                prev_ref_surface_id = self.last_ref.as_ref().map(|r| r.surface_id),
                prev_ref_frame_num = self.last_ref.as_ref().map(|r| r.frame_num),
                "vaapi diag: post-sync recon surface state"
            );
        }

        // Update DPB: this reconstructed surface becomes the reference for the next P-frame
        self.last_ref = Some(DpbEntry {
            surface_id: self.recon_surfaces[recon_idx].id(),
            frame_num,
            poc,
        });

        // Read encoded data from coded buffer
        let mapped = MappedCodedBuffer::new(&self.coded_buffers[coded_idx]).map_err(|e| {
            HardwareEncoderError::EncodeFailed(format!("Failed to map coded buffer: {e}"))
        })?;

        let mut encoded_data = Vec::new();
        let mut status_bits = 0u32;
        for segment in mapped.iter() {
            status_bits |= segment.status;
            encoded_data.extend_from_slice(segment.buf);
        }
        if status_bits
            & (coded_buf_status::SLICE_OVERFLOW
                | coded_buf_status::BITRATE_OVERFLOW
                | coded_buf_status::FRAME_SIZE_OVERFLOW
                | coded_buf_status::BAD_BITSTREAM)
            != 0
        {
            warn!(
                frame_count = self.frame_count,
                is_idr,
                coded_buffer_id = self.coded_buffers[coded_idx].id(),
                status_bits = format_args!("{status_bits:#x}"),
                slice_overflow = status_bits & coded_buf_status::SLICE_OVERFLOW != 0,
                bitrate_overflow = status_bits & coded_buf_status::BITRATE_OVERFLOW != 0,
                frame_size_overflow = status_bits & coded_buf_status::FRAME_SIZE_OVERFLOW != 0,
                bad_bitstream = status_bits & coded_buf_status::BAD_BITSTREAM != 0,
                coded_buffer_capacity = self.coded_buffer_size,
                encoded_len = encoded_data.len(),
                "vaapi diag: driver flagged coded buffer segment"
            );
        }

        // Cache SPS/PPS from IDR frames
        if is_idr && let Some(sps_pps) = Self::extract_sps_pps(&encoded_data) {
            self.cached_sps_pps = Some(sps_pps);
        }

        // Update statistics
        let encode_time_ms = timer.elapsed_ms();
        self.stats
            .record_frame(encode_time_ms, encoded_data.len(), is_idr);

        let frame_size = encoded_data.len();
        self.frame_count += 1;

        Ok(Some(H264Frame {
            data: encoded_data,
            is_keyframe: is_idr,
            timestamp_ms,
            size: frame_size,
        }))
    }

    /// Submit SPS then PPS as packed headers (parameter buffer immediately
    /// followed by its data buffer, per driver pairing convention) to a
    /// `Picture` that hasn't called `begin()` yet.
    fn add_packed_headers<T>(
        &self,
        picture: &mut Picture<libva::PictureNew, T>,
        mb_width: u16,
        mb_height: u16,
    ) -> HardwareEncoderResult<()> {
        let sps_nal = h264_headers::build_sps_nal(
            self.profile_idc,
            self.get_h264_level(),
            mb_width,
            mb_height,
            self.width,
            self.height,
            &self.color_space,
        );
        let pps_nal = h264_headers::build_pps_nal(self.profile_idc, self.pic_init_qp());

        for (header_type, nal) in [
            (EncPackedHeaderType::Sequence, sps_nal),
            (EncPackedHeaderType::Picture, pps_nal),
        ] {
            let bits = (nal.len() * 8) as u32;
            self.add_packed_header(picture, header_type, nal, bits)?;
        }

        Ok(())
    }

    /// One packed header of `bits` bits, emulation prevention already in.
    fn add_packed_header<T>(
        &self,
        picture: &mut Picture<libva::PictureNew, T>,
        header_type: EncPackedHeaderType,
        data: Vec<u8>,
        bits: u32,
    ) -> HardwareEncoderResult<()> {
        let param = EncPackedHeaderParameter::new(header_type, bits, true);
        let param_buf = self
            .context
            .create_buffer(BufferType::EncPackedHeaderParameter(param))
            .map_err(|e| {
                HardwareEncoderError::EncodeFailed(format!(
                    "Failed to create packed header parameter buffer: {e}"
                ))
            })?;
        picture.add_buffer(param_buf);
        let data_buf = self
            .context
            .create_buffer(BufferType::EncPackedHeaderData(data))
            .map_err(|e| {
                HardwareEncoderError::EncodeFailed(format!(
                    "Failed to create packed header data buffer: {e}"
                ))
            })?;
        picture.add_buffer(data_buf);
        Ok(())
    }

    fn get_h264_level(&self) -> u8 {
        let macroblocks = (self.width / 16) * (self.height / 16);
        let macroblocks_per_sec = macroblocks * 30; // Assume 30fps

        // Select level based on macroblock count and rate
        if macroblocks_per_sec <= 40500 {
            30 // Level 3.0 - up to 720p30
        } else if macroblocks_per_sec <= 108000 {
            31 // Level 3.1 - up to 720p60 or 1080p30
        } else if macroblocks_per_sec <= 245760 {
            40 // Level 4.0 - up to 1080p30
        } else if macroblocks_per_sec <= 589824 {
            41 // Level 4.1 - up to 1080p60
        } else if macroblocks_per_sec <= 983040 {
            50 // Level 5.0 - up to 1080p120 or 4K30
        } else {
            51 // Level 5.1 - up to 4K60
        }
    }

    fn extract_sps_pps(data: &[u8]) -> Option<Vec<u8>> {
        let mut sps_pps = Vec::new();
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

            let nal_type = data[nal_start] & 0x1F;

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

            // NAL type 7 = SPS, NAL type 8 = PPS
            if nal_type == 7 || nal_type == 8 {
                sps_pps.extend_from_slice(&data[i..nal_end]);
            }

            i = nal_end;
            if i == data.len() {
                break;
            }
        }

        if sps_pps.is_empty() {
            None
        } else {
            Some(sps_pps)
        }
    }

    /// The preset's H.264 QP bounds.
    fn preset_qp_bounds(&self) -> (u32, u32) {
        match self.preset {
            QualityPreset::Speed => (20, 45),
            QualityPreset::Balanced => (18, 40),
            QualityPreset::Quality => (15, 35),
        }
    }

    /// Build rate control misc parameter buffers.
    ///
    /// The target bitrate in the config's mode ([`rate_control_mode`]), with
    /// HRD/VBV and framerate. Submitted on each IDR and after a change (the
    /// driver keeps them until then).
    fn build_rate_control_buffers(&self) -> Vec<BufferType> {
        let mut buffers = Vec::with_capacity(3);

        // Rate control: The target, which VBR takes as its cap, with
        // per-preset QP bounds
        let (preset_min_qp, max_qp) = self.preset_qp_bounds();
        let min_qp = self
            .qp_floor
            .map_or(preset_min_qp, |floor| floor.max(preset_min_qp))
            .min(max_qp);

        let rc = EncMiscParameterRateControl::new(
            self.bitrate_bps,                        // bits_per_second
            100,                                     // target_percentage (VBR's target is the cap)
            1000,                                    // window_size (1 second)
            0,                                       // initial_qp (driver decides)
            min_qp,                                  // min_qp
            0,                                       // basic_unit_size (unused)
            RcFlags::new(0, 1, 0, 0, 0, 0, 0, 0, 0), // disable_frame_skip=1
            0,                                       // icq_quality_factor
            max_qp,                                  // max_qp
            0,                                       // quality_factor
            0,                                       // target_frame_size
        );
        buffers.push(BufferType::EncMiscParameter(EncMiscParameter::RateControl(
            rc,
        )));

        // HRD (Hypothetical Reference Decoder) for VBV compliance: The
        // engine's rate buffer, starting half full.
        let buffer = u32::try_from(
            u64::from(self.bitrate_bps) * u64::from(crate::config::RATE_BUFFER_MS) / 1000,
        )
        .unwrap_or(u32::MAX);
        let hrd = EncMiscParameterHRD::new(
            buffer / 2, // initial_buffer_fullness (bits)
            buffer,     // buffer_size (bits)
        );
        buffers.push(BufferType::EncMiscParameter(EncMiscParameter::HRD(hrd)));

        // Framerate: 30 fps, the denominator written out in the top half. va.h
        // reads a zero denominator as one, but not every driver does.
        let fr = EncMiscParameterFrameRate::new((1 << 16) | 0x1e, 0); // 30 over 1
        buffers.push(BufferType::EncMiscParameter(EncMiscParameter::FrameRate(
            fr,
        )));

        buffers
    }
}

impl HardwareEncoder for VaapiEncoder {
    fn encode_bgra(
        &mut self,
        bgra_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        // Validate dimensions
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

        let is_idr = self.is_idr_frame();
        let mut nv12_data = std::mem::take(&mut self.nv12_scratch);
        bgra_to_nv12_into(
            bgra_data,
            width as usize,
            height as usize,
            &self.color_space,
            &mut nv12_data,
        );
        let encoded = self.encode_nv12_core(&nv12_data, width, height, timestamp_ms, is_idr);
        self.nv12_scratch = nv12_data;
        let frame = encoded?;
        if self.force_idr {
            self.force_idr = false;
        }
        Ok(frame)
    }

    fn encode_nv12(
        &mut self,
        nv12_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
        force_keyframe: bool,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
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

        let expected_size = (width as usize) * (height as usize) * 3 / 2;
        if nv12_data.len() < expected_size {
            return Err(HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: format!(
                    "NV12 buffer too small: {} < {} bytes",
                    nv12_data.len(),
                    expected_size
                ),
            });
        }

        // The AVC444 dual-view caller owns the IDR cadence; still honor a
        // pending force_keyframe() and always open the stream with an IDR.
        let is_idr = force_keyframe || self.force_idr || self.frame_count == 0;
        let frame = self.encode_nv12_core(nv12_data, width, height, timestamp_ms, is_idr)?;
        if self.force_idr {
            self.force_idr = false;
        }
        Ok(frame)
    }

    fn force_keyframe(&mut self) {
        debug!("VA-API: Forcing IDR on next frame");
        self.force_idr = true;
    }

    fn stats(&self) -> HardwareEncoderStats {
        self.stats.clone()
    }

    fn backend_name(&self) -> &'static str {
        "vaapi"
    }

    fn driver_name(&self) -> Option<&str> {
        Some(&self.driver_name)
    }

    fn supports_dynamic_resolution(&self) -> bool {
        false // VA-API requires context recreation for resolution change
    }

    fn supports_nv12(&self) -> bool {
        true // encode_nv12 above is a real implementation, not the trait default
    }

    fn imports(&self) -> Vec<(u32, Vec<u64>)> {
        if self.vpp.is_some() {
            import::import_formats(&self.driver_name)
        } else {
            Vec::new()
        }
    }

    /// The import route: the buffer becomes an RGB surface on this device
    /// through a DRM PRIME 2 descriptor, the video processor converts it
    /// into the next NV12 input surface, and that surface is encoded. The
    /// producer's buffer is released once the conversion has completed.
    fn encode_dmabuf(
        &mut self,
        desc: &crate::frame::DmabufDesc,
        timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        if self.vpp.is_none() {
            return Err(HardwareEncoderError::UnsupportedConfig(
                "VA-API import unavailable on this device".to_string(),
            ));
        }
        if desc.width != self.width || desc.height != self.height {
            return Err(HardwareEncoderError::InvalidDimensions {
                width: desc.width,
                height: desc.height,
                reason: format!(
                    "resolution mismatch: encoder configured for {}x{}",
                    self.width, self.height
                ),
            });
        }
        let timer = EncodeTimer::start();
        let input_idx = self.next_input_surface();
        {
            let source = import::import_surface(&self.display, desc)
                .map_err(|e| HardwareEncoderError::EncodeFailed(format!("DMA-BUF import: {e}")))?;
            let Some(vpp) = &self.vpp else {
                unreachable!("checked above");
            };
            vpp.convert(&source, &self.input_surfaces[input_idx], timestamp_ms)
                .map_err(|e| {
                    HardwareEncoderError::EncodeFailed(format!("DMA-BUF conversion: {e}"))
                })?;
            // `source` drops here, after the conversion completed: the
            // driver lets go of the producer's buffer.
        }
        let is_idr = self.is_idr_frame();
        let frame = self.encode_input(
            input_idx,
            self.width,
            self.height,
            timestamp_ms,
            is_idr,
            timer,
        )?;
        if self.force_idr {
            self.force_idr = false;
        }
        Ok(frame)
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> HardwareEncoderResult<()> {
        let bitrate_bps = bitrate_kbps.saturating_mul(1000);
        if bitrate_bps == self.bitrate_bps {
            return Ok(());
        }
        self.bitrate_bps = bitrate_bps;
        self.rate_control_changed = true;
        Ok(())
    }

    fn set_qp_floor(&mut self, floor: Option<u32>) -> HardwareEncoderResult<()> {
        if floor == self.qp_floor {
            return Ok(());
        }
        self.qp_floor = floor;
        self.rate_control_changed = true;
        Ok(())
    }
}

impl VaapiEncoder {
    fn build_sequence_params(
        &self,
        mb_width: u16,
        mb_height: u16,
    ) -> libva::EncSequenceParameterBufferH264 {
        use libva::{EncSequenceParameterBufferH264, H264EncSeqFields, H264VuiFields};

        let seq_fields = H264EncSeqFields::new(
            1, // chroma_format_idc (1 = 4:2:0)
            1, // frame_mbs_only_flag
            0, // mb_adaptive_frame_field_flag
            0, // seq_scaling_matrix_present_flag
            1, // direct_8x8_inference_flag
            h264_headers::LOG2_MAX_FRAME_NUM - 4,
            0, // pic_order_cnt_type
            h264_headers::LOG2_MAX_POC_LSB - 4,
            0, // delta_pic_order_always_zero_flag
        );

        let vui_fields = H264VuiFields::new(
            0,  // aspect_ratio_info_present_flag
            1,  // timing_info_present_flag
            0,  // bitstream_restriction_flag
            16, // log2_max_mv_length_horizontal
            16, // log2_max_mv_length_vertical
            0,  // fixed_frame_rate_flag
            0,  // low_delay_hrd_flag
            1,  // motion_vectors_over_pic_boundaries_flag
        );

        EncSequenceParameterBufferH264::new(
            0,                     // seq_parameter_set_id
            self.get_h264_level(), // level_idc
            INTRA_PERIOD_HINT,     // intra_period
            INTRA_PERIOD_HINT,     // intra_idr_period
            1,                     // ip_period
            self.bitrate_bps,      // bits_per_second
            1,                     // max_num_ref_frames
            mb_width,              // picture_width_in_mbs
            mb_height,             // picture_height_in_mbs
            &seq_fields,
            0,                // bit_depth_luma_minus8
            0,                // bit_depth_chroma_minus8
            0,                // num_ref_frames_in_pic_order_cnt_cycle
            0,                // offset_for_non_ref_pic
            0,                // offset_for_top_to_bottom_field
            [0; 256],         // offset_for_ref_frame
            None,             // frame_crop
            Some(vui_fields), // vui_fields
            0,                // aspect_ratio_idc
            1,                // sar_width
            1,                // sar_height
            1,                // num_units_in_tick
            30,               // time_scale (30 fps)
        )
    }

    fn build_picture_params(
        &self,
        recon_surface_id: u32,
        coded_buf_id: u32,
        is_idr: bool,
        frame_num: u16,
        poc: i32,
    ) -> libva::EncPictureParameterBufferH264 {
        use libva::{EncPictureParameterBufferH264, H264EncPicFields, PictureH264};

        // CurrPic: the reconstructed output surface
        let curr_pic = PictureH264::new(
            recon_surface_id,
            frame_num as u32,
            VA_PICTURE_H264_SHORT_TERM_REFERENCE,
            poc,
            poc,
        );

        // Build reference_frames (Decoded Picture Buffer)
        let mut reference_frames: [PictureH264; 16] = std::array::from_fn(|_| {
            PictureH264::new(VA_INVALID_SURFACE, 0, VA_PICTURE_H264_INVALID, 0, 0)
        });

        // For P-frames, populate slot 0 with the previous reconstructed frame
        let num_ref_l0 = if !is_idr {
            if let Some(ref entry) = self.last_ref {
                reference_frames[0] = PictureH264::new(
                    entry.surface_id,
                    entry.frame_num as u32,
                    VA_PICTURE_H264_SHORT_TERM_REFERENCE,
                    entry.poc,
                    entry.poc,
                );
                1u8
            } else {
                0u8
            }
        } else {
            0u8
        };

        let pic_fields = H264EncPicFields::new(
            if is_idr { 1 } else { 0 }, // idr_pic_flag
            1,                          // reference_pic_flag
            1,                          // entropy_coding_mode_flag (CABAC)
            0,                          // weighted_pred_flag
            0,                          // weighted_bipred_idc
            0,                          // constrained_intra_pred_flag
            1,                          // transform_8x8_mode_flag
            1,                          // deblocking_filter_control_present_flag
            0,                          // redundant_pic_cnt_present_flag
            0,                          // pic_order_present_flag
            0,                          // pic_scaling_matrix_present_flag
        );

        // QP based on preset (used as pic_init_qp, rate control overrides per-MB)
        let qp = self.pic_init_qp();

        EncPictureParameterBufferH264::new(
            curr_pic,
            reference_frames,
            coded_buf_id,
            0,                                               // pic_parameter_set_id
            0,                                               // seq_parameter_set_id
            0,                                               // last_picture
            frame_num,                                       // frame_num
            qp,                                              // pic_init_qp
            if num_ref_l0 > 0 { num_ref_l0 - 1 } else { 0 }, // num_ref_idx_l0_active_minus1
            0,                                               // num_ref_idx_l1_active_minus1
            0,                                               // chroma_qp_index_offset
            0,                                               // second_chroma_qp_index_offset
            &pic_fields,
        )
    }

    fn build_slice_params(
        &self,
        num_macroblocks: u32,
        is_idr: bool,
        idr_pic_id: u16,
        poc: i32,
    ) -> libva::EncSliceParameterBufferH264 {
        use libva::{EncSliceParameterBufferH264, PictureH264};

        let slice_type = if is_idr { SLICE_TYPE_I } else { SLICE_TYPE_P };

        // Build reference picture list 0 (forward references for P-frames)
        let mut ref_pic_list_0: [PictureH264; 32] = std::array::from_fn(|_| {
            PictureH264::new(VA_INVALID_SURFACE, 0, VA_PICTURE_H264_INVALID, 0, 0)
        });
        let ref_pic_list_1: [PictureH264; 32] = std::array::from_fn(|_| {
            PictureH264::new(VA_INVALID_SURFACE, 0, VA_PICTURE_H264_INVALID, 0, 0)
        });

        let (num_ref_override, num_ref_l0) = if !is_idr {
            if let Some(ref entry) = self.last_ref {
                ref_pic_list_0[0] = PictureH264::new(
                    entry.surface_id,
                    entry.frame_num as u32,
                    VA_PICTURE_H264_SHORT_TERM_REFERENCE,
                    entry.poc,
                    entry.poc,
                );
                (1u8, 0u8) // override=1, l0_active_minus1=0 (one ref)
            } else {
                (0u8, 0u8)
            }
        } else {
            (0u8, 0u8)
        };

        let pic_order_cnt_lsb = (poc & ((1 << h264_headers::LOG2_MAX_POC_LSB) - 1)) as u16;

        EncSliceParameterBufferH264::new(
            0,                 // macroblock_address
            num_macroblocks,   // num_macroblocks
            VA_INVALID_ID,     // macroblock_info (not used)
            slice_type,        // slice_type
            0,                 // pic_parameter_set_id
            idr_pic_id,        // idr_pic_id
            pic_order_cnt_lsb, // pic_order_cnt_lsb
            0,                 // delta_pic_order_cnt_bottom
            [0, 0],            // delta_pic_order_cnt
            0,                 // direct_spatial_mv_pred_flag
            num_ref_override,  // num_ref_idx_active_override_flag
            num_ref_l0,        // num_ref_idx_l0_active_minus1
            0,                 // num_ref_idx_l1_active_minus1
            ref_pic_list_0,    // ref_pic_list_0
            ref_pic_list_1,    // ref_pic_list_1
            0,                 // luma_log2_weight_denom
            0,                 // chroma_log2_weight_denom
            0,                 // luma_weight_l0_flag
            [0; 32],           // luma_weight_l0
            [0; 32],           // luma_offset_l0
            0,                 // chroma_weight_l0_flag
            [[0; 2]; 32],      // chroma_weight_l0
            [[0; 2]; 32],      // chroma_offset_l0
            0,                 // luma_weight_l1_flag
            [0; 32],           // luma_weight_l1
            [0; 32],           // luma_offset_l1
            0,                 // chroma_weight_l1_flag
            [[0; 2]; 32],      // chroma_weight_l1
            [[0; 2]; 32],      // chroma_offset_l1
            0,                 // cabac_init_idc
            0,                 // slice_qp_delta
            0,                 // disable_deblocking_filter_idc
            0,                 // slice_alpha_c0_offset_div2
            0,                 // slice_beta_offset_div2
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mesa needs the slice header packed (bug 39); Intel's iHD writes its
    /// own and garbled ours (bug d26eb3eb).
    #[test]
    fn only_mesa_gets_a_packed_slice_header() {
        assert!(packs_slice_header(
            "Mesa Gallium driver 25.0.7-2+deb13u1 for AMD Radeon Graphics (radeonsi, raphael_mendocino, LLVM 19.1.7, DRM 3.61, 6.17.2-1-pve)"
        ));
        assert!(!packs_slice_header(
            "Intel iHD driver for Intel(R) Gen Graphics - 26.2.4 ()"
        ));
        assert!(!packs_slice_header("unknown"));
    }

    #[test]
    fn test_broken_mesa_amd_encode_version_in_range() {
        for vendor in [
            "Mesa Gallium driver 26.0.0 for AMD Radeon RX 7900 XTX (radeonsi, navi31, LLVM 19.1.0, DRM 3.63)",
            "Mesa Gallium driver 26.1.4 for AMD Radeon Graphics (renoir, LLVM 19.1.0, DRM 3.60)",
            "Mesa Gallium driver 26.2.0 for AMD Radeon RX 7600 (radeonsi, navi33, LLVM 19.1.0, DRM 3.63)",
        ] {
            assert!(
                broken_mesa_amd_encode_version(vendor).is_some(),
                "expected broken range match for {vendor:?}"
            );
        }
    }

    #[test]
    fn test_broken_mesa_amd_encode_version_out_of_range() {
        for vendor in [
            "Mesa Gallium driver 26.2.1 for AMD Radeon RX 7900 XTX (radeonsi, navi31, LLVM 19.1.0, DRM 3.63)",
            "Mesa Gallium driver 25.2.3 for AMD Radeon Graphics (renoir, LLVM 19.1.0, DRM 3.60)",
            "Mesa Gallium driver 27.0.0 for AMD Radeon RX 7900 XTX (radeonsi, navi31, LLVM 19.1.0, DRM 3.63)",
        ] {
            assert!(
                broken_mesa_amd_encode_version(vendor).is_none(),
                "expected no match outside the broken range for {vendor:?}"
            );
        }
    }

    #[test]
    fn test_broken_mesa_amd_encode_version_non_amd_or_non_mesa_unaffected() {
        for vendor in [
            "Intel iHD driver for Intel(R) Gen Graphics - 26.1.0 ()",
            "Mesa Gallium driver 26.1.0 for Intel(R) UHD Graphics 630 (CFL GT2)",
            "unknown",
            "",
        ] {
            assert!(
                broken_mesa_amd_encode_version(vendor).is_none(),
                "expected no match for non-AMD/non-Mesa vendor string {vendor:?}"
            );
        }
    }

    #[test]
    fn test_extract_sps_pps() {
        // Sample SPS + PPS in Annex B format
        let data = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1e, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80, // PPS
        ];

        let sps_pps = VaapiEncoder::extract_sps_pps(&data);
        assert!(sps_pps.is_some());

        let extracted = sps_pps.unwrap();
        assert_eq!(extracted.len(), 16);
    }

    #[test]
    fn test_dpb_entry_clone() {
        let entry = DpbEntry {
            surface_id: 42,
            frame_num: 7,
            poc: 14,
        };
        let cloned = entry.clone();
        assert_eq!(cloned.surface_id, 42);
        assert_eq!(cloned.frame_num, 7);
        assert_eq!(cloned.poc, 14);
    }
}
