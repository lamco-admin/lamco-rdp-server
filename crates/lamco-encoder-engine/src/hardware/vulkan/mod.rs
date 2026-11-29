//! Vulkan Video encoder backend (cross-vendor)
//!
//! Uses VK_KHR_video_encode_h264 via the gpu-video crate for GPU-accelerated
//! H.264 encoding on NVIDIA, Intel, and AMD GPUs.
//!
//! # Supported Hardware
//!
//! Any GPU with Vulkan 1.3+ and VK_KHR_video_encode_h264 extension:
//! - NVIDIA Turing+ (RTX 20 series and newer)
//! - Intel Arc (DG2+)
//! - AMD RDNA 3+ (RX 7000 series)
//!
//! # Architecture
//!
//! ```text
//! GPU buffer (DMA-BUF)          BGRA pixels            NV12 pixels
//!       |                            |                      |
//!       v                            v                      |
//! wgpu texture (imported)   CPU BGRA->NV12 (SIMD)          |
//!       |                            |                      |
//!       v                            v                      v
//! render passes (BT.709)        NV12 wgpu texture (uploaded)
//!       |                            |
//!       +-------------+--------------+
//!                     v
//!     gpu-video wgpu textures encoder (GPU H.264 encode)
//!                     |
//!                     v
//!           H.264 NAL units (Annex B)
//! ```
//!
//! The encoder lives on a wgpu device gpu-video opened with its video queue
//! (specification 02 section 5): a DMA-BUF is imported as a texture by wgpu's
//! Vulkan layer ([`import`]) and converted on the GPU ([`convert`]); CPU
//! pictures are uploaded into the same NV12 textures.

use std::sync::Arc;

use gpu_video::{
    InputFrame, VideoAdapterExt, VideoDeviceExt, WgpuTexturesEncoderH264,
    parameters::{
        ColorRange as VkColorRange, ColorSpace as VkColorSpace, EncoderParametersH264,
        EncoderPreset, EncoderUsage, H264Profile, RateControl, Rational, VideoDeviceDescriptor,
        VideoParameters,
    },
};
use tracing::{debug, info, warn};

use super::{
    EncodeTimer, H264Frame, HardwareEncoder, HardwareEncoderError, HardwareEncoderResult,
    HardwareEncoderStats, QualityPreset, error::VulkanVideoError,
};
use crate::{
    config::HardwareEncodingConfig,
    h264::color_space::{ColorRange, ColorSpaceConfig, ColourPrimaries},
};

mod convert;
mod import;

/// NV12 textures in rotation: one being encoded while the next is written.
const INPUT_TEXTURES: usize = 3;

/// Maps our colour primaries to gpu-video's `ColorSpace`, which combines
/// primaries/transfer/matrix into one enum with no BT.2020 variant (unlike
/// our own `ColourPrimaries`, shared with NVENC/VA-API's fuller VUI mapping).
/// Anything without a direct match falls back to `Unspecified` rather than
/// asserting an incorrect primary.
fn to_vk_color_space(primaries: ColourPrimaries) -> VkColorSpace {
    match primaries {
        ColourPrimaries::BT709 => VkColorSpace::BT709,
        ColourPrimaries::BT601NTSC => VkColorSpace::BT601Ntsc,
        ColourPrimaries::BT601PAL => VkColorSpace::BT601Pal,
        ColourPrimaries::Unspecified | ColourPrimaries::BT2020 => VkColorSpace::Unspecified,
    }
}

/// Maps our colour range to gpu-video's `ColorRange` (same two variants, but a
/// distinct type from the same-named `ColorRange` in gpu_video::parameters).
fn to_vk_color_range(range: ColorRange) -> VkColorRange {
    match range {
        ColorRange::Full => VkColorRange::Full,
        ColorRange::Limited => VkColorRange::Limited,
    }
}

/// The one Vulkan instance the whole process uses. Each encoder used to create its own, which
/// loads the driver's Vulkan library again every time; after about 33 sessions on an RTX 4060 the
/// loader stopped finding any device and every later session fell back to software.
///
/// It must be released explicitly before the process exits ([`release_shared_instance`]): the
/// NVIDIA driver joins its worker threads from a library destructor at exit, and with a live
/// instance that join never returns, so the server would hang after "Server shut down".
static SHARED_INSTANCE: std::sync::Mutex<Option<wgpu::Instance>> = std::sync::Mutex::new(None);

fn shared_instance() -> wgpu::Instance {
    let mut slot = SHARED_INSTANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(instance) = slot.as_ref() {
        return instance.clone();
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    *slot = Some(instance.clone());
    instance
}

/// Drops the shared Vulkan instance. Call once at shutdown, after the last encoder is gone.
pub fn release_shared_instance() {
    SHARED_INSTANCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
}

/// What `vulkan_device` can match on, copied out of an adapter's info.
struct AdapterFacts {
    name: String,
    vendor: String,
    driver: String,
    device: String,
    /// `DiscreteGpu`, `IntegratedGpu`, `VirtualGpu`, `Cpu` or `Other`
    kind: String,
}

impl AdapterFacts {
    fn summary(&self) -> String {
        format!("{} ({}, {})", self.name, self.kind, self.driver)
    }
}

fn adapter_facts(adapter: &wgpu::Adapter) -> AdapterFacts {
    let info = adapter.get_info();
    AdapterFacts {
        name: info.name,
        vendor: format!("{:#06x}", info.vendor),
        driver: info.driver,
        device: format!("{:#06x}", info.device),
        // wgpu's DeviceType Debug names are stable enough to match on.
        kind: format!("{:?}", info.device_type),
    }
}

/// The adapters of the process's instance that encode H.264, in the loader's
/// order, and the facts of those that do not (for the error message).
fn encoding_adapters(instance: &wgpu::Instance) -> (Vec<wgpu::Adapter>, Vec<AdapterFacts>) {
    let mut with = Vec::new();
    let mut without = Vec::new();
    for adapter in pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN)) {
        let encodes = adapter
            .video_adapter_info()
            .is_some_and(|info| info.encode_capabilities.h264.is_some());
        if encodes {
            with.push(adapter);
        } else {
            without.push(adapter_facts(&adapter));
        }
    }
    (with, without)
}

/// The adapter `vulkan_device` names among those that encode.
fn pick_adapter(config: &HardwareEncodingConfig) -> Result<wgpu::Adapter, VulkanVideoError> {
    let instance = shared_instance();
    let (mut adapters, without_encode) = encoding_adapters(&instance);
    if adapters.is_empty() {
        return Err(no_encode_queue(
            &without_encode,
            super::factory::intel_gpu_present(),
        ));
    }
    let facts: Vec<AdapterFacts> = adapters.iter().map(adapter_facts).collect();
    for (i, f) in facts.iter().enumerate() {
        debug!("Vulkan Video encode adapter [{i}]: {}", f.summary());
    }
    let chosen = choose_adapter(&facts, &config.vulkan_device)?;
    Ok(adapters.swap_remove(chosen))
}

/// What a render node's Vulkan driver offers, learned without building an
/// encoder: the adapter, whether it imports GPU buffers, and its render node.
pub(crate) struct Capabilities {
    pub adapter: String,
    pub driver: String,
    pub imports: Vec<(u32, Vec<u64>)>,
    pub device: Option<nix::libc::dev_t>,
}

/// The inventory's probe (specification 02 section 4.4): `None` when no
/// adapter encodes H.264 or none matches `vulkan_device`.
pub(crate) fn probe(config: &HardwareEncodingConfig) -> Option<Capabilities> {
    let adapter = match pick_adapter(config) {
        Ok(adapter) => adapter,
        Err(e) => {
            debug!("Vulkan Video: {e}");
            return None;
        }
    };
    let info = adapter.get_info();
    let imports = if import::adapter_imports(&adapter) {
        import::adapter_import_formats(&adapter)
    } else {
        debug!(adapter = %info.name, "Vulkan Video without DMA-BUF import");
        Vec::new()
    };
    Some(Capabilities {
        adapter: info.name,
        driver: format!("{} ({})", info.driver, info.driver_info),
        imports,
        device: import::render_device(&adapter),
    })
}

/// The error for a machine whose Vulkan drivers expose no adapter that can encode, with the one
/// cause worth naming: Mesa ANV only implements H.264 encode up to DG2, so Battlemage (Arc B-series,
/// Pro B60) never exposes it and VA-API is the Intel hardware path there. The Vulkan loader lists
/// nothing at all in that case (the adapter has no video queue), so an Intel GPU behind a render
/// node is what triggers the hint when `seen` is empty.
fn no_encode_queue(seen: &[AdapterFacts], intel_gpu_present: bool) -> VulkanVideoError {
    let intel_anv = intel_gpu_present
        || seen
            .iter()
            .any(|a| a.driver.to_lowercase().contains("intel") && a.kind != "Cpu");
    VulkanVideoError::NoEncodeQueue {
        seen: if seen.is_empty() {
            "none with a video queue".to_string()
        } else {
            seen.iter()
                .map(AdapterFacts::summary)
                .collect::<Vec<_>>()
                .join("; ")
        },
        hint: if intel_anv {
            ". Mesa's Intel driver (ANV) offers Vulkan Video encode only on Gen12/DG2 and only with \
             ANV_DEBUG=video-encode; Arc B-series (Battlemage) has none, so use the vaapi backend"
                .to_string()
        } else {
            String::new()
        },
    }
}

/// Pick the encode-capable adapter a `vulkan_device` setting names. "auto" (or empty) is the first
/// one; "discrete" and "integrated" match the device type; a plain number indexes the encode-capable
/// adapters in the order the log lists them; anything else matches, case-insensitively, part of the
/// adapter's name, vendor, driver or device string.
fn choose_adapter(adapters: &[AdapterFacts], wanted: &str) -> Result<usize, VulkanVideoError> {
    let want = wanted.trim().to_lowercase();
    let found = || {
        adapters
            .iter()
            .map(AdapterFacts::summary)
            .collect::<Vec<_>>()
            .join("; ")
    };
    let missing = || VulkanVideoError::DeviceNotFound {
        wanted: wanted.to_string(),
        found: found(),
    };
    if adapters.is_empty() {
        return Err(VulkanVideoError::NoDevice);
    }
    if want.is_empty() || want == "auto" {
        return Ok(0);
    }
    let by_kind = |kind: &str| adapters.iter().position(|a| a.kind == kind);
    match want.as_str() {
        "discrete" => return by_kind("DiscreteGpu").ok_or_else(missing),
        "integrated" => return by_kind("IntegratedGpu").ok_or_else(missing),
        _ => {}
    }
    if let Ok(index) = want.parse::<usize>() {
        return if index < adapters.len() {
            Ok(index)
        } else {
            Err(missing())
        };
    }
    adapters
        .iter()
        .position(|a| {
            [&a.name, &a.vendor, &a.driver, &a.device]
                .iter()
                .any(|field| field.to_lowercase().contains(&want))
        })
        .ok_or_else(missing)
}

/// Vulkan Video H.264 encoder
///
/// Cross-vendor GPU-accelerated encoding via VK_KHR_video_encode_h264. Takes
/// a GPU buffer (imported and converted on the GPU), NV12 pixels (uploaded)
/// or BGRA pixels (converted on the CPU, then uploaded).
pub struct VulkanVideoEncoder {
    /// gpu-video's encoder over wgpu textures.
    encoder: WgpuTexturesEncoderH264,
    device: Arc<wgpu::Device>,
    queue: wgpu::Queue,
    /// The NV12 pictures the encoder reads, in rotation.
    inputs: Vec<convert::Nv12Target>,
    next_input: usize,
    /// The GPU conversion for imported buffers.
    converter: convert::Converter,
    /// What this device imports; empty without the DMA-BUF feature.
    imports: Vec<(u32, Vec<u64>)>,
    /// The adapter's render node, from `VK_EXT_physical_device_drm`.
    render_node: Option<nix::libc::dev_t>,

    /// Vulkan driver name, from the adapter.
    driver_name: String,

    /// Frame dimensions
    width: u32,
    height: u32,

    /// Quality preset
    #[expect(
        dead_code,
        reason = "captured at setup; the reconfigure path is not wired yet"
    )]
    preset: QualityPreset,

    /// Frame counter
    frame_count: u64,

    /// Force next frame to be IDR
    force_idr: bool,

    /// Encoder statistics
    stats: HardwareEncoderStats,

    /// Cached SPS/PPS for prepending to P-frames
    cached_sps_pps: Option<Vec<u8>>,

    /// What the encoding session was made with, for making it again at
    /// another bitrate (see `set_bitrate`).
    params: EncoderParametersH264,
    /// The session's bitrate.
    bitrate_kbps: u32,
    /// When the session was last made again for a new bitrate.
    last_rate_session: Option<std::time::Instant>,
    /// Whether AVC444 feeds this encoder its main and aux views.
    carries_avc444: bool,

    /// Color space used for both VUI signaling and BGRA->NV12 conversion,
    /// resolved once at construction from the frame resolution (matching
    /// NVENC/VA-API's own auto-select via `ColorSpaceConfig::from_resolution`).
    color_space: ColorSpaceConfig,
    /// The NV12 form of the frame being encoded, kept between frames (see `bgra_to_nv12_into`).
    nv12_scratch: Vec<u8>,
}

impl VulkanVideoEncoder {
    /// Create a new Vulkan Video encoder.
    ///
    /// Picks the GPU `vulkan_device` names among those with
    /// VK_KHR_video_encode_h264, opens a wgpu device on it with the video
    /// queue (and DMA-BUF import where the driver has it), and initializes an
    /// H.264 encoding session.
    pub fn new(
        config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
        preset: QualityPreset,
    ) -> HardwareEncoderResult<Self> {
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: "NV12 needs even dimensions".into(),
            });
        }
        let adapter = pick_adapter(config)?;
        let adapter_info = adapter.get_info();
        info!(
            "Vulkan Video adapter: {} ({:?}), driver: {} ({})",
            adapter_info.name,
            adapter_info.device_type,
            adapter_info.driver,
            adapter_info.driver_info
        );
        let driver_name = adapter_info.driver.clone();
        let render_node = import::render_device(&adapter);
        let imports_dmabuf = import::adapter_imports(&adapter);
        let import_list = if imports_dmabuf {
            import::adapter_import_formats(&adapter)
        } else {
            Vec::new()
        };
        if !imports_dmabuf {
            info!(
                adapter = %adapter_info.name,
                "Vulkan Video without DMA-BUF import: GPU buffers take the nominal path"
            );
        }

        let device_desc = VideoDeviceDescriptor {
            wgpu_features: if imports_dmabuf {
                wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF
            } else {
                wgpu::Features::empty()
            },
            ..Default::default()
        };
        let (device, queue) = adapter
            .request_device_with_video_support(&device_desc)
            .map_err(|e| VulkanVideoError::EncoderFailed(format!("device creation: {e}")))?;
        let video = device
            .video()
            .map_err(|e| VulkanVideoError::EncoderFailed(format!("video device: {e}")))?;
        let encode_capabilities = video.encode_capabilities();
        let device = Arc::new(device);

        // gpu-video (formerly vk-video) 0.3 split EncoderParameters into nested
        // input/output parameter structs; the post-0.4.0 API overhaul further split
        // per-codec create/parameter methods (H264 vs H265) and renamed the encoder
        // tuning field from `tuning_mode: Option<EncoderTuningMode>` (a bitflag-style
        // constant) to `preset: EncoderPreset` (a plain 3-way enum: LowLatency,
        // Balanced, HighQuality). VideoParameters itself is unchanged: dimensions +
        // target_framerate only; encoding-side knobs (rate_control, idr_period,
        // profile, preset, usage_flags, color_space, color_range,
        // inline_stream_params, etc.) live on EncoderOutputParameters.
        //
        // We start from device-tuned defaults (encoder_output_parameters_h264_high_quality /
        // _low_latency, depending on preset) so device-specific max_references / usage
        // flags stay correct, then override the fields we care about.
        let width_nz = std::num::NonZeroU32::new(width).ok_or_else(|| {
            HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: "width must be non-zero".into(),
            }
        })?;
        let height_nz = std::num::NonZeroU32::new(height).ok_or_else(|| {
            HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: "height must be non-zero".into(),
            }
        })?;

        let rate_control = RateControl::ConstantBitrate {
            bitrate: u64::from(preset.bitrate_kbps()) * 1000,
            // The engine's rate buffer; the two seconds this had measured
            // the same on the RTX 4060.
            virtual_buffer_size: std::time::Duration::from_millis(u64::from(
                crate::config::RATE_BUFFER_MS,
            )),
        };

        let mut output_parameters = match preset {
            QualityPreset::Speed | QualityPreset::Balanced => video
                .encoder_output_parameters_h264_low_latency(rate_control)
                .map_err(|e| VulkanVideoError::EncoderFailed(format!("output parameters: {e}")))?,
            QualityPreset::Quality => video
                .encoder_output_parameters_h264_high_quality(rate_control)
                .map_err(|e| VulkanVideoError::EncoderFailed(format!("output parameters: {e}")))?,
        };

        // encode_capabilities() is new in the post-0.4.0 API: query what the
        // device actually supports instead of hardcoding H264Profile::High
        // and letting an unsupported-profile device fail at encoder creation
        // with a less specific error.
        let h264_caps = encode_capabilities.h264.ok_or_else(|| {
            VulkanVideoError::EncoderFailed("device reports no H.264 encode capability".into())
        })?;
        let profile = h264_caps.max_profile().ok_or_else(|| {
            VulkanVideoError::EncoderFailed("device has no supported H.264 profile".into())
        })?;
        if !matches!(profile, H264Profile::High) {
            warn!(
                "Vulkan Video device only supports H.264 {profile:?} profile; \
                 MS-RDPEGFX AVC420/AVC444 typically expects High"
            );
        }

        // Override the few fields RDP cares about regardless of device defaults.
        // IDR placement is ours alone: encode_bgra follows the preset GOP and encode_nv12 (AVC444
        // main and aux views) takes the decision per frame. An encoder-side period would insert
        // IDRs on its own schedule and desynchronise the two views' shared DPB.
        output_parameters.idr_period = std::num::NonZeroU32::new(u32::MAX);
        output_parameters.profile = profile;
        output_parameters.preset = match preset {
            QualityPreset::Speed => EncoderPreset::LowLatency,
            // EncoderPreset::Balanced didn't exist under the old EncoderTuningMode
            // bitflags (only Ultra-low-latency/Low-latency/High-quality); Balanced
            // used to share the Low-latency tuning with Speed. Now it gets its own.
            QualityPreset::Balanced => EncoderPreset::Balanced,
            QualityPreset::Quality => EncoderPreset::HighQuality,
        };
        // New in the post-0.4.0 API: a content-usage hint alongside the
        // performance preset above. Real-time interactive desktop sharing is
        // continuous single-direction video, which is what "Streaming" names
        // here (as opposed to "Conferencing", "Recording", or "Default").
        output_parameters.usage_flags = Some(EncoderUsage::Streaming);
        output_parameters.inline_stream_params = Some(true);

        // Full-range BT.709, the colour space MS-RDPEGFX 3.3.8.3.1 defines for H.264 over
        // EGFX. The same value drives the VUI signalling below and the BGRA->NV12 math in
        // encode_bgra (shared with VA-API and NVENC in hardware::nv12), so the two cannot
        // disagree. Resolution must not pick the matrix or the range: clients decode every
        // AVC stream as full-range BT.709.
        let color_space_config = ColorSpaceConfig::BT709_FULL;
        output_parameters.color_space = Some(to_vk_color_space(color_space_config.primaries));
        output_parameters.color_range = Some(to_vk_color_range(color_space_config.range));

        let params = EncoderParametersH264 {
            input_parameters: VideoParameters {
                width: width_nz,
                height: height_nz,
                target_framerate: Rational::from(30),
            },
            output_parameters,
        };

        let encoder = video
            .create_wgpu_textures_encoder_h264(&queue, params)
            .map_err(|e| VulkanVideoError::EncoderFailed(format!("{e}")))?;
        let inputs = (0..INPUT_TEXTURES)
            .map(|_| convert::Nv12Target::new(&device, width, height))
            .collect();
        let converter = convert::Converter::new(&device);

        info!(
            "Vulkan Video encoder initialized: {}x{}, preset={}, key frames on request, \
             imports_dmabuf={}",
            width, height, preset, imports_dmabuf
        );

        Ok(Self {
            encoder,
            device,
            queue,
            inputs,
            next_input: 0,
            converter,
            imports: import_list,
            render_node,
            driver_name,
            width,
            height,
            preset,
            frame_count: 0,
            force_idr: true, // First frame is always IDR
            stats: HardwareEncoderStats::new("vulkan-video", preset.bitrate_kbps()),
            cached_sps_pps: None,
            color_space: color_space_config,
            nv12_scratch: Vec::new(),
            params,
            bitrate_kbps: preset.bitrate_kbps(),
            last_rate_session: None,
            carries_avc444: false,
        })
    }

    /// The next NV12 texture in the rotation.
    fn next_input(&mut self) -> usize {
        let index = self.next_input;
        self.next_input = (self.next_input + 1) % INPUT_TEXTURES;
        index
    }

    /// Upload packed NV12 pixels into input `index`, plane by plane.
    fn upload_nv12(&self, index: usize, nv12: &[u8]) {
        let (width, height) = (self.width, self.height);
        let luma = (width * height) as usize;
        let texture = &self.inputs[index].texture;
        let plane = |aspect, data: &[u8], plane_width, plane_height, bytes_per_row| {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect,
                },
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(plane_height),
                },
                wgpu::Extent3d {
                    width: plane_width,
                    height: plane_height,
                    depth_or_array_layers: 1,
                },
            );
        };
        plane(
            wgpu::TextureAspect::Plane0,
            &nv12[..luma],
            width,
            height,
            width,
        );
        plane(
            wgpu::TextureAspect::Plane1,
            &nv12[luma..],
            width / 2,
            height / 2,
            width,
        );
    }

    /// Reject a picture of another size than the session's.
    fn check_size(&self, width: u32, height: u32) -> HardwareEncoderResult<()> {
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

impl HardwareEncoder for VulkanVideoEncoder {
    fn encode_bgra(
        &mut self,
        bgra_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        self.check_size(width, height)?;
        // Convert BGRA to NV12 on the CPU; the GPU conversion serves imported buffers.
        let mut nv12 = std::mem::take(&mut self.nv12_scratch);
        super::nv12::bgra_to_nv12_into(
            bgra_data,
            width as usize,
            height as usize,
            &self.color_space,
            &mut nv12,
        );
        // A key frame only when asked, as every backend makes them: The preset's
        // 30-frame cadence cost a 200 KB frame a second on a page of text
        // (lamco-admin measurements/2026-10-23-rate-buffer).
        let force_keyframe = self.force_idr || self.frame_count == 0;
        let timer = EncodeTimer::start();
        let index = self.next_input();
        self.upload_nv12(index, &nv12);
        self.nv12_scratch = nv12;
        self.encode_input(index, timestamp_ms, force_keyframe, timer)
    }

    fn encode_nv12(
        &mut self,
        nv12_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
        force_keyframe: bool,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        self.check_size(width, height)?;
        let expected = (width * height * 3 / 2) as usize;
        if nv12_data.len() != expected {
            return Err(HardwareEncoderError::InvalidDimensions {
                width,
                height,
                reason: format!(
                    "NV12 buffer is {} bytes, expected {expected}",
                    nv12_data.len()
                ),
            });
        }
        // AVC444 issues the main and aux views back to back and decides each IDR itself, so
        // there is no GOP counter here.
        self.carries_avc444 = true;
        let force = force_keyframe || self.force_idr;
        let timer = EncodeTimer::start();
        let index = self.next_input();
        self.upload_nv12(index, nv12_data);
        self.encode_input(index, timestamp_ms, force, timer)
    }

    fn imports(&self) -> Vec<(u32, Vec<u64>)> {
        self.imports.clone()
    }

    fn device(&self) -> Option<nix::libc::dev_t> {
        self.render_node
    }

    /// The import route: the buffer becomes a texture on this device, the
    /// GPU converts it into the next NV12 input, and that input is encoded.
    /// The imported texture is released once the encode has returned, which
    /// is after the GPU has read it.
    fn encode_dmabuf(
        &mut self,
        desc: &crate::frame::DmabufDesc,
        timestamp_ms: u64,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        if self.imports.is_empty() {
            return Err(HardwareEncoderError::UnsupportedConfig(
                "Vulkan Video import unavailable on this device".to_string(),
            ));
        }
        self.check_size(desc.width, desc.height)?;
        let timer = EncodeTimer::start();
        let index = self.next_input();
        let source = import::texture_from_dmabuf(&self.device, desc)
            .map_err(|e| HardwareEncoderError::EncodeFailed(format!("DMA-BUF import: {e}")))?;
        let mut commands = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("lamco bgra to nv12"),
            });
        self.converter
            .record(&mut commands, &source, &self.inputs[index]);
        self.queue.submit([commands.finish()]);
        let force_keyframe = self.force_idr || self.frame_count == 0;
        let frame = self.encode_input(index, timestamp_ms, force_keyframe, timer);
        drop(source);
        frame
    }

    fn supports_nv12(&self) -> bool {
        true // encode_nv12 above is a real implementation, not the trait default
    }

    fn force_keyframe(&mut self) {
        self.force_idr = true;
    }

    /// gpu-video sets rate control when it makes the encoding session and has
    /// no way to change it on a running one, so a new bitrate means a new
    /// session, which starts with an IDR. That's worth it for a move of a third
    /// or more, at most every few seconds (sooner for a cut, which answers
    /// congestion, than for a rise), and only for AVC420: AVC444's main and aux
    /// views share one session's references and choose their own IDRs.
    fn set_bitrate(&mut self, bitrate_kbps: u32) -> HardwareEncoderResult<()> {
        const CUT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
        const RISE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);

        if self.carries_avc444 {
            return Err(HardwareEncoderError::LiveRateControlNotSupported {
                backend: self.backend_name(),
            });
        }
        let current = self.bitrate_kbps;
        if bitrate_kbps.abs_diff(current).saturating_mul(3) < current {
            return Ok(());
        }
        let interval = if bitrate_kbps < current {
            CUT_INTERVAL
        } else {
            RISE_INTERVAL
        };
        if self
            .last_rate_session
            .is_some_and(|at| at.elapsed() < interval)
        {
            return Ok(());
        }

        let mut params = self.params;
        params.output_parameters.rate_control = RateControl::ConstantBitrate {
            bitrate: u64::from(bitrate_kbps) * 1000,
            virtual_buffer_size: std::time::Duration::from_millis(u64::from(
                crate::config::RATE_BUFFER_MS,
            )),
        };
        let video = self
            .device
            .video()
            .map_err(|e| VulkanVideoError::EncoderFailed(format!("video device: {e}")))?;
        self.encoder = video
            .create_wgpu_textures_encoder_h264(&self.queue, params)
            .map_err(|e| VulkanVideoError::EncoderFailed(format!("{e}")))?;
        self.params = params;
        self.bitrate_kbps = bitrate_kbps;
        self.last_rate_session = Some(std::time::Instant::now());
        self.force_idr = true;
        self.cached_sps_pps = None;
        info!("Vulkan Video: new encoding session at {bitrate_kbps} kbit/s (was {current})");
        Ok(())
    }

    fn stats(&self) -> HardwareEncoderStats {
        let mut s = self.stats.clone();
        s.uptime = s.created_at.elapsed();
        s
    }

    fn backend_name(&self) -> &'static str {
        "vulkan-video"
    }

    fn driver_name(&self) -> Option<&str> {
        Some(&self.driver_name)
    }
}

impl VulkanVideoEncoder {
    /// Encode input `index`; `force_keyframe` is the caller's IDR decision.
    /// `timer` was started when the picture started its way in, so the
    /// recorded time covers the upload or the import and conversion too.
    fn encode_input(
        &mut self,
        index: usize,
        timestamp_ms: u64,
        force_keyframe: bool,
        timer: EncodeTimer,
    ) -> HardwareEncoderResult<Option<H264Frame>> {
        let input = InputFrame {
            data: self.inputs[index].texture.clone(),
            pts: Some(timestamp_ms),
        };

        let chunk = self
            .encoder
            .encode(input, force_keyframe)
            .map_err(|e| VulkanVideoError::EncodeFailed(format!("{e}")))?;

        self.force_idr = false;
        self.frame_count += 1;

        let is_keyframe = chunk.is_keyframe;
        let data = chunk.data;
        let size = data.len();

        self.stats
            .record_frame(timer.elapsed_ms(), size, is_keyframe);

        if is_keyframe {
            // Cache real SPS/PPS NAL units for potential later use, via
            // gpu-video's post-0.4.0 sps()/pps() accessors (new: vk-video 0.3
            // had no equivalent, so this used to clone the whole IDR payload
            // instead, mislabeling it as "SPS/PPS" - matches VA-API's
            // extract_sps_pps concatenation shape, VA-API's own field being
            // similarly unread today).
            if let (Ok(sps), Ok(pps)) = (self.encoder.sps(), self.encoder.pps()) {
                let mut sps_pps = sps;
                sps_pps.extend_from_slice(&pps);
                self.cached_sps_pps = Some(sps_pps);
            }
        }

        Ok(Some(H264Frame::new(data, is_keyframe, timestamp_ms)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bgra_to_nv12_dimensions() {
        let width = 4u32;
        let height = 4u32;
        let bgra = vec![0u8; (width * height * 4) as usize];
        let config = ColorSpaceConfig::BT709_LIMITED;
        let nv12 =
            super::super::nv12::bgra_to_nv12(&bgra, width as usize, height as usize, &config);
        // NV12: Y plane (w*h) + UV plane (w*h/2)
        assert_eq!(nv12.len(), (width * height + width * height / 2) as usize);
    }

    #[test]
    fn test_bgra_to_nv12_white_limited_range() {
        // White pixel: BGRA = (255, 255, 255, 255)
        let width = 2u32;
        let height = 2u32;
        let bgra = vec![255u8; (width * height * 4) as usize];
        let config = ColorSpaceConfig::BT709_LIMITED;
        let nv12 =
            super::super::nv12::bgra_to_nv12(&bgra, width as usize, height as usize, &config);
        // White in BT.709 limited range: Y=235 (max), U=128, V=128 (neutral chroma)
        assert_eq!(nv12[0], 235); // Y
        let uv_offset = (width * height) as usize;
        assert_eq!(nv12[uv_offset], 128); // U
        assert_eq!(nv12[uv_offset + 1], 128); // V
    }

    #[test]
    fn test_bgra_to_nv12_black_limited_range() {
        // Black pixel: BGRA = (0, 0, 0, 255)
        let width = 2u32;
        let height = 2u32;
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        // Set alpha to 255
        for i in (3..(width * height * 4) as usize).step_by(4) {
            bgra[i] = 255;
        }
        let config = ColorSpaceConfig::BT709_LIMITED;
        let nv12 =
            super::super::nv12::bgra_to_nv12(&bgra, width as usize, height as usize, &config);
        // Black in BT.709 limited range: Y=16 (min), U=128, V=128
        assert_eq!(nv12[0], 16); // Y
        let uv_offset = (width * height) as usize;
        assert_eq!(nv12[uv_offset], 128); // U
        assert_eq!(nv12[uv_offset + 1], 128); // V
    }

    #[test]
    fn test_bgra_to_nv12_range_is_config_driven() {
        // The bug this fixes: pixel math used to be hardcoded full-range
        // BT.709 regardless of what the VUI signaled. White under a Full
        // config must now hit the top of the full 0-255 range, distinctly
        // from the Limited-range case above (235), proving the range comes
        // from `config`, not a hardcoded constant.
        let width = 2u32;
        let height = 2u32;
        let bgra = vec![255u8; (width * height * 4) as usize];
        let config = ColorSpaceConfig::BT709_FULL;
        let nv12 =
            super::super::nv12::bgra_to_nv12(&bgra, width as usize, height as usize, &config);
        assert_eq!(nv12[0], 255); // Y: full range, white maps to 255
    }

    fn adapter(name: &str, vendor: &str, kind: &str) -> AdapterFacts {
        AdapterFacts {
            name: name.into(),
            vendor: vendor.into(),
            driver: format!("{vendor} proprietary"),
            device: "0000".into(),
            kind: kind.into(),
        }
    }

    #[test]
    fn vulkan_device_selects_by_auto_index_kind_and_name() {
        let two = [
            adapter("Intel(R) Graphics (BMG G21)", "Intel", "DiscreteGpu"),
            adapter("NVIDIA GeForce RTX 4060", "NVIDIA", "DiscreteGpu"),
        ];
        assert_eq!(choose_adapter(&two, "auto").unwrap(), 0);
        assert_eq!(choose_adapter(&two, "").unwrap(), 0);
        assert_eq!(choose_adapter(&two, "1").unwrap(), 1);
        assert_eq!(choose_adapter(&two, "rtx 4060").unwrap(), 1);
        assert_eq!(choose_adapter(&two, "INTEL").unwrap(), 0);
        assert_eq!(choose_adapter(&two, "discrete").unwrap(), 0);
        let mixed = [
            adapter("Virtio", "Red Hat", "VirtualGpu"),
            adapter("AMD Radeon 780M", "AMD", "IntegratedGpu"),
        ];
        assert_eq!(choose_adapter(&mixed, "integrated").unwrap(), 1);
    }

    #[test]
    fn vulkan_device_that_matches_nothing_is_an_error_not_a_guess() {
        let one = [adapter("NVIDIA GeForce RTX 4060", "NVIDIA", "DiscreteGpu")];
        for wanted in ["9", "Intel", "integrated"] {
            assert!(
                matches!(
                    choose_adapter(&one, wanted),
                    Err(VulkanVideoError::DeviceNotFound { .. })
                ),
                "{wanted:?} must not fall back to the only adapter"
            );
        }
        assert!(matches!(
            choose_adapter(&[], "auto"),
            Err(VulkanVideoError::NoDevice)
        ));
    }

    #[test]
    fn no_encode_queue_names_the_adapters_and_points_intel_at_vaapi() {
        let mut anv = adapter(
            "Intel(R) Arc(tm) Pro B60 Graphics (BMG G21)",
            "Intel",
            "IntegratedGpu",
        );
        anv.driver = "Intel open-source Mesa driver".into();
        let text = no_encode_queue(&[anv], false).to_string();
        assert!(text.contains("Pro B60"), "{text}");
        assert!(text.contains("use the vaapi backend"), "{text}");

        let other = adapter("llvmpipe", "Mesa", "Cpu");
        let text = no_encode_queue(&[other], false).to_string();
        assert!(
            text.contains("llvmpipe") && !text.contains("vaapi"),
            "{text}"
        );
    }
}
