//! The engine: one per process. It probes the host once into an
//! [`Inventory`], and opens [`Stream`]s, one codec at one size each, that
//! take [`Frame`]s and give [`EncodedFrame`]s (specification 02 sections 4.3
//! to 4.5 and 4.8).
//!
//! Selection, for a stream: a backend that imports GPU buffers before one
//! that does not, within the configured order; a backend that only takes
//! CPU pixels only when the configuration allows the nominal path, and then
//! said once in the log.

use std::time::Instant;

use thiserror::Error;
use tracing::{info, warn};

use crate::{
    backend::{BackendInfo, EncodeParams, LatencyClass},
    config::HardwareEncodingConfig,
    frame::{Buffer, Frame, Rect},
    h264::{
        avc444_encoder::Avc444Encoder,
        encoder::{Avc420Encoder, EncoderConfig, EncoderError, align_to_16},
    },
    output::{Codec, EncodeReport, EncodedFrame, EncodedRegion, Payload},
};

/// What the engine is told at process start.
#[derive(Debug, Clone, Default)]
pub struct EngineConfig {
    /// Bitrate, frame rate, content mode, QP bounds and colour space for
    /// the H.264 streams.
    pub h264: EncoderConfig,
    /// Which GPU encoders to try, and in what order.
    pub hardware: HardwareEncodingConfig,
    /// The nominal path: Allow a backend that cannot import, with the engine
    /// mapping each GPU buffer and converting on the CPU. Off, a stream with
    /// no importing backend fails to open.
    pub allow_cpu: bool,
}

/// Errors of the engine.
#[derive(Debug, Error)]
pub enum EngineError {
    /// No backend could open for the stream.
    #[error("no backend for {codec:?} at {width}x{height}: {reason}")]
    NoBackend {
        codec: Codec,
        width: u32,
        height: u32,
        reason: String,
    },
    /// The hardware has no session left.
    #[error("the hardware encoder has no session left")]
    Exhausted,
    /// The backend failed on a frame.
    #[error(transparent)]
    Encoder(#[from] EncoderError),
    /// The frame is not the stream's size.
    #[error("frame is {width}x{height}, the stream is {stream_width}x{stream_height}")]
    SizeMismatch {
        width: u32,
        height: u32,
        stream_width: u32,
        stream_height: u32,
    },
}

/// What is on this host: every backend that passed the cheap probes, in
/// the order streams try them.
#[derive(Debug, Clone, Default)]
pub struct Inventory {
    pub backends: Vec<BackendInfo>,
}

impl Inventory {
    /// Probe the host for `config`: the device nodes and libraries the
    /// backends need, in the configured order, then the software encoder.
    /// Nothing is opened; the capability tier (what a backend imports) is
    /// learned when a backend is built, and recorded on the stream.
    pub fn probe(config: &EngineConfig) -> Self {
        let mut backends = Vec::new();
        #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
        if config.hardware.enabled {
            for name in crate::hardware::effective_backend_order(&config.hardware) {
                if let Some(info) = probe_hardware(&name, &config.hardware) {
                    backends.push(info);
                }
            }
        }
        #[cfg(feature = "h264")]
        if let Ok(runtime) = crate::h264::encoder::openh264_runtime() {
            info!("inventory: openh264 ({runtime})");
            backends.push(BackendInfo {
                name: "openh264",
                codecs: vec![Codec::Avc420, Codec::Avc444],
                imports: Vec::new(),
                device: None,
                takes_nv12: false,
                latency: LatencyClass::Standard,
                session_limit: None,
                aligned: None,
            });
        }
        #[cfg(not(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video")))]
        let _ = config;
        Self { backends }
    }

    /// The union of the formats the backends import, for a frame source's
    /// capabilities (SDS 01 `ConsumerCaps`).
    pub fn imports(&self) -> Vec<(u32, Vec<u64>)> {
        let mut out: Vec<(u32, Vec<u64>)> = Vec::new();
        for info in &self.backends {
            for (fourcc, modifiers) in &info.imports {
                match out.iter_mut().find(|(f, _)| f == fourcc) {
                    Some((_, have)) => {
                        for m in modifiers {
                            if !have.contains(m) {
                                have.push(*m);
                            }
                        }
                    }
                    None => out.push((*fourcc, modifiers.clone())),
                }
            }
        }
        out
    }

    /// Whether any backend imports GPU buffers.
    pub fn imports_dmabuf(&self) -> bool {
        self.backends.iter().any(BackendInfo::imports_dmabuf)
    }

    pub fn has(&self, name: &str) -> bool {
        self.backends.iter().any(|b| b.name == name)
    }
}

/// The cheap tiers of a hardware backend's probe: Is it compiled in, are
/// its device nodes there. The library tier is the driver loading, which
/// happens when the backend is built.
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
fn probe_hardware(
    name: &str,
    #[cfg_attr(
        not(any(feature = "vaapi", feature = "vulkan-video")),
        expect(unused_variables, reason = "only the VA-API and Vulkan probes read it")
    )]
    hardware: &HardwareEncodingConfig,
) -> Option<BackendInfo> {
    let present = match name {
        #[cfg(feature = "vaapi")]
        "vaapi" => return probe_vaapi(hardware),
        #[cfg(feature = "nvenc")]
        "nvenc" => return probe_nvenc(),
        #[cfg(feature = "vulkan-video")]
        "vulkan-video" => return probe_vulkan(hardware),
        _ => false,
    };
    if !present {
        return None;
    }
    let name: &'static str = match name {
        "vaapi" => "vaapi",
        "nvenc" => "nvenc",
        "vulkan-video" => "vulkan-video",
        _ => return None,
    };
    info!("inventory: {name} (device present)");
    Some(BackendInfo {
        name,
        codecs: vec![Codec::Avc420],
        imports: Vec::new(),
        device: None,
        takes_nv12: name != "vulkan-video",
        latency: LatencyClass::LowMs,
        session_limit: None,
        aligned: None,
    })
}

/// The NVENC tier of the probe: the NVIDIA device nodes, and whether NVIDIA's
/// EGL imports GPU buffers for CUDA device 0 (the route NVENC imports by).
/// No CUDA context is created.
#[cfg(feature = "nvenc")]
fn probe_nvenc() -> Option<BackendInfo> {
    if !crate::hardware::nvenc::is_nvidia_available() {
        return None;
    }
    let import = crate::hardware::nvenc::probe_import();
    info!(
        imports = import.is_some(),
        node = ?import.as_ref().map(|(node, _)| node),
        "inventory: nvenc"
    );
    let (imports, device) = match import {
        Some((node, formats)) => (
            formats,
            std::fs::metadata(node)
                .ok()
                .map(|m| std::os::unix::fs::MetadataExt::rdev(&m)),
        ),
        None => (Vec::new(), None),
    };
    Some(BackendInfo {
        name: "nvenc",
        codecs: vec![Codec::Avc420, Codec::Avc444],
        imports,
        device,
        takes_nv12: true,
        latency: LatencyClass::LowMs,
        session_limit: None,
        aligned: None,
    })
}

/// The Vulkan Video tier of the probe: the adapter `vulkan_device` names
/// among those that encode H.264, whether it imports GPU buffers, and the
/// render node it is. No device is opened.
#[cfg(feature = "vulkan-video")]
fn probe_vulkan(hardware: &HardwareEncodingConfig) -> Option<BackendInfo> {
    let caps = crate::hardware::vulkan::probe(hardware)?;
    info!(
        adapter = %caps.adapter,
        driver = %caps.driver,
        imports = !caps.imports.is_empty(),
        "inventory: vulkan-video"
    );
    Some(BackendInfo {
        name: "vulkan-video",
        codecs: vec![Codec::Avc420, Codec::Avc444],
        imports: caps.imports,
        device: caps.device,
        takes_nv12: true,
        latency: LatencyClass::LowMs,
        session_limit: None,
        aligned: None,
    })
}

/// The VA-API tier of the probe: the configured render node, or the first
/// one whose driver encodes H.264, with what it imports. A display is
/// opened and asked; no encoder is built.
#[cfg(feature = "vaapi")]
fn probe_vaapi(hardware: &HardwareEncodingConfig) -> Option<BackendInfo> {
    for device in vaapi_devices(hardware) {
        let Some(caps) = crate::hardware::vaapi::probe(&device) else {
            continue;
        };
        let node = std::fs::metadata(&device)
            .ok()
            .map(|m| std::os::unix::fs::MetadataExt::rdev(&m));
        info!(
            device = %device.display(),
            driver = %caps.driver,
            imports = !caps.imports.is_empty(),
            "inventory: vaapi"
        );
        return Some(BackendInfo {
            name: "vaapi",
            codecs: vec![Codec::Avc420, Codec::Avc444],
            imports: caps.imports,
            device: node,
            takes_nv12: true,
            latency: LatencyClass::LowMs,
            session_limit: None,
            aligned: None,
        });
    }
    None
}

/// The engine: the configuration and what the host has.
#[derive(Debug, Clone)]
pub struct Engine {
    config: EngineConfig,
    inventory: Inventory,
}

/// One stream to open.
#[derive(Debug, Clone, Copy)]
pub struct StreamSpec {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// The frames will be GPU buffers (a compositor that renders into them):
    /// a backend that imports is tried before the others, each group in the
    /// configured order (specification 02 section 4.5). False keeps the
    /// configured order as it is, for a source of CPU pixels.
    pub gpu_frames: bool,
}

impl Engine {
    /// Probe once and keep the result.
    pub fn new(config: EngineConfig) -> Self {
        let inventory = Inventory::probe(&config);
        Self { config, inventory }
    }

    pub fn inventory(&self) -> &Inventory {
        &self.inventory
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Open a stream of one codec at one size, on the first backend in order
    /// that opens; the software encoder only when `allow_cpu`.
    pub fn open(&self, spec: StreamSpec) -> Result<Stream, EngineError> {
        let mut config = self.config.h264.clone();
        config.width = Some(spec.width as u16);
        config.height = Some(spec.height as u16);
        config.color_space = None;
        let kind = match spec.codec {
            Codec::Avc420 => {
                StreamKind::Avc420(open_avc420(&self.config, &self.inventory, config, spec)?)
            }
            Codec::Avc444 => StreamKind::Avc444(Box::new(open_avc444(&self.config, config, spec)?)),
            other => {
                return Err(EngineError::NoBackend {
                    codec: other,
                    width: spec.width,
                    height: spec.height,
                    reason: "no backend for this codec yet".to_string(),
                });
            }
        };
        Ok(Stream {
            engine: self.config.clone(),
            inventory: self.inventory.clone(),
            spec,
            kind,
            nominal_logged: false,
        })
    }
}

/// Open an AVC420 encoder the way the products did before the engine: the
/// hardware backends in order, each VA-API render node in turn under
/// "auto", then software when the nominal path is allowed.
fn open_avc420(
    engine: &EngineConfig,
    inventory: &Inventory,
    config: EncoderConfig,
    spec: StreamSpec,
) -> Result<Avc420Encoder, EngineError> {
    let no_backend = |reason: String| EngineError::NoBackend {
        codec: spec.codec,
        width: spec.width,
        height: spec.height,
        reason,
    };
    #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
    if spec.gpu_frames
        && let Some(importers) = importing_order(&engine.hardware, inventory)
    {
        let preferring = EngineConfig {
            hardware: HardwareEncodingConfig {
                backend_priority: importers.clone(),
                ..engine.hardware.clone()
            },
            ..engine.clone()
        };
        match open_hardware_avc420(&preferring, &config) {
            Ok(Some(encoder)) => return Ok(encoder),
            Ok(None) => {}
            Err(e) => tracing::debug!(
                ?importers,
                "no backend that imports opened ({e}); trying the configured order"
            ),
        }
    }
    #[cfg(not(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video")))]
    let _ = inventory;
    let hardware_error = match open_hardware_avc420(engine, &config) {
        Ok(Some(encoder)) => return Ok(encoder),
        Ok(None) => None,
        Err(e) => Some(e),
    };
    if !engine.allow_cpu {
        return Err(no_backend(format!(
            "hardware encoding unavailable ({}) and the CPU path is not allowed",
            hardware_error.unwrap_or_else(|| "hardware encoding disabled".to_string())
        )));
    }
    if let Some(e) = hardware_error {
        warn!("Hardware encoding unavailable ({e}); encoding in software");
    }
    Avc420Encoder::new(config).map_err(|e| no_backend(e.to_string()))
}

/// `Ok(None)` when hardware is off; `Err` with every backend's reason when
/// none opened.
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
fn open_hardware_avc420(
    engine: &EngineConfig,
    config: &EncoderConfig,
) -> Result<Option<Avc420Encoder>, String> {
    if !engine.hardware.enabled {
        return Ok(None);
    }
    let mut aligned = config.clone();
    let size = (
        align_to_16(u32::from(config.width.unwrap_or(0))),
        align_to_16(u32::from(config.height.unwrap_or(0))),
    );
    aligned.width = Some(size.0 as u16);
    aligned.height = Some(size.1 as u16);
    let mut errors = Vec::new();
    for device in vaapi_devices(&engine.hardware) {
        let hw = HardwareEncodingConfig {
            vaapi_device: device.clone(),
            ..engine.hardware.clone()
        };
        match Avc420Encoder::new_hardware(aligned.clone(), &hw) {
            Ok(encoder) => {
                info!(
                    "H.264 on {} ({}) at {}x{}",
                    encoder
                        .info()
                        .device
                        .and_then(render_node_path)
                        .map_or_else(|| "its own device".to_string(), |p| p.display().to_string()),
                    encoder.backend_name(),
                    size.0,
                    size.1
                );
                return Ok(Some(encoder));
            }
            Err(e) => errors.push(format!("{}: {e:?}", device.display())),
        }
    }
    Err(if errors.is_empty() {
        "no GPU render node".to_string()
    } else {
        errors.join("; ")
    })
}

/// The backends of the configured order that import GPU buffers, by the
/// inventory, in that order; `None` when none does.
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
fn importing_order(
    hardware: &HardwareEncodingConfig,
    inventory: &Inventory,
) -> Option<Vec<String>> {
    let importers: Vec<String> = crate::hardware::effective_backend_order(hardware)
        .into_iter()
        .filter(|name| {
            inventory
                .backends
                .iter()
                .any(|b| b.name == name.as_str() && b.imports_dmabuf())
        })
        .collect();
    (!importers.is_empty()).then_some(importers)
}

/// The `/dev/dri/renderD*` whose device number is `device`.
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
fn render_node_path(device: nix::libc::dev_t) -> Option<std::path::PathBuf> {
    (128..=135)
        .map(|n| std::path::PathBuf::from(format!("/dev/dri/renderD{n}")))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| std::os::unix::fs::MetadataExt::rdev(&m) == device)
        })
}

#[cfg(not(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video")))]
fn open_hardware_avc420(
    engine: &EngineConfig,
    _config: &EncoderConfig,
) -> Result<Option<Avc420Encoder>, String> {
    if engine.hardware.enabled {
        Err("this build has no hardware encoder".to_string())
    } else {
        Ok(None)
    }
}

/// The VA-API devices to try: the configured one, or every render node.
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub(crate) fn vaapi_devices(hardware: &HardwareEncodingConfig) -> Vec<std::path::PathBuf> {
    if hardware.vaapi_device_is_auto() {
        let nodes = crate::hardware::render_nodes();
        if nodes.is_empty() {
            // NVENC and Vulkan Video need no render node of ours; let the
            // factory try them once with the configured device as is.
            vec![hardware.vaapi_device.clone()]
        } else {
            nodes
        }
    } else {
        vec![hardware.vaapi_device.clone()]
    }
}

fn open_avc444(
    engine: &EngineConfig,
    config: EncoderConfig,
    spec: StreamSpec,
) -> Result<Avc444Encoder, EngineError> {
    let no_backend = |reason: String| EngineError::NoBackend {
        codec: spec.codec,
        width: spec.width,
        height: spec.height,
        reason,
    };
    // Each render node in turn when the device is "auto", as for AVC420:
    // The factory takes the setting as a path.
    #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
    if engine.hardware.enabled {
        let mut aligned = config.clone();
        aligned.width = Some(align_to_16(spec.width) as u16);
        aligned.height = Some(align_to_16(spec.height) as u16);
        let mut errors = Vec::new();
        for device in vaapi_devices(&engine.hardware) {
            let hw = HardwareEncodingConfig {
                vaapi_device: device.clone(),
                ..engine.hardware.clone()
            };
            match Avc444Encoder::new_hardware(aligned.clone(), &hw) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => errors.push(format!("{}: {e}", device.display())),
            }
        }
        let reason = errors.join("; ");
        if !engine.allow_cpu {
            return Err(no_backend(reason));
        }
        warn!("Hardware AVC444 unavailable ({reason}); encoding in software");
    }
    if !engine.allow_cpu {
        return Err(no_backend("the CPU path is not allowed".to_string()));
    }
    Avc444Encoder::new(config).map_err(|e| no_backend(e.to_string()))
}

enum StreamKind {
    Avc420(Avc420Encoder),
    // Boxed: the AVC444 encoder carries two views and their threads.
    Avc444(Box<Avc444Encoder>),
}

/// One codec at one size: frames in, encoded regions out.
pub struct Stream {
    engine: EngineConfig,
    /// What the engine found, for a reopen at a new size to choose the same way.
    inventory: Inventory,
    spec: StreamSpec,
    kind: StreamKind,
    nominal_logged: bool,
}

impl Stream {
    pub fn codec(&self) -> Codec {
        self.spec.codec
    }

    pub fn width(&self) -> u32 {
        self.spec.width
    }

    pub fn height(&self) -> u32 {
        self.spec.height
    }

    /// The backend's name.
    pub fn backend(&self) -> &'static str {
        match &self.kind {
            StreamKind::Avc420(e) => e.backend_name(),
            StreamKind::Avc444(e) => e.backend_name(),
        }
    }

    /// Whether the backend imports GPU buffers.
    pub fn imports_dmabuf(&self) -> bool {
        match &self.kind {
            StreamKind::Avc420(e) => e.imports_dmabuf(),
            StreamKind::Avc444(_) => false,
        }
    }

    /// The DRM formats and modifiers the backend imports on this stream, for
    /// the frame source's capabilities (SDS 01 `ConsumerCaps`): empty for a
    /// backend that cannot import, and once import has been disabled.
    pub fn imports(&self) -> Vec<(u32, Vec<u64>)> {
        match &self.kind {
            StreamKind::Avc420(e) if e.imports_dmabuf() => e.info().imports.clone(),
            _ => Vec::new(),
        }
    }

    /// The render node the backend encodes on, when it knows.
    pub fn device(&self) -> Option<nix::libc::dev_t> {
        match &self.kind {
            StreamKind::Avc420(e) => e.info().device,
            StreamKind::Avc444(_) => None,
        }
    }

    /// The AVC420 encoder underneath, for the policy knobs the products
    /// still turn directly (periodic IDR, diagnostics).
    pub fn avc420_mut(&mut self) -> Option<&mut Avc420Encoder> {
        match &mut self.kind {
            StreamKind::Avc420(e) => Some(e),
            _ => None,
        }
    }

    /// Encode one frame. `None` when the backend skipped it.
    pub fn encode(
        &mut self,
        frame: &Frame<'_>,
        params: EncodeParams,
    ) -> Result<Option<EncodedFrame>, EngineError> {
        if (frame.width, frame.height) != (self.spec.width, self.spec.height) {
            return Err(EngineError::SizeMismatch {
                width: frame.width,
                height: frame.height,
                stream_width: self.spec.width,
                stream_height: self.spec.height,
            });
        }
        if params.force_keyframe {
            self.request_keyframe();
        }
        let started = Instant::now();
        let (width, height, timestamp_ms) = (frame.width, frame.height, frame.timestamp_ms);
        let packed;
        let bgra: Option<&[u8]> = match frame.buffer {
            Buffer::Cpu { data, stride } => {
                if stride == width * 4 {
                    Some(data)
                } else {
                    packed = pack_rows(data, stride, width, height);
                    Some(&packed)
                }
            }
            Buffer::Dmabuf(_) => None,
        };

        let allow_cpu = self.engine.allow_cpu;
        let backend = self.backend();
        let (payload, keyframe, imported) = match (&mut self.kind, frame.buffer, bgra) {
            (StreamKind::Avc420(encoder), Buffer::Dmabuf(desc), _) => {
                let h264 = match encoder.encode_dmabuf(desc, timestamp_ms) {
                    Ok(h264) => h264,
                    // Specification 02 section 7: an import that fails on a
                    // live frame ends import for this stream. The frame is
                    // taken again through the nominal path when that is
                    // allowed; otherwise the error reaches the product.
                    Err(e) if encoder.imports_dmabuf() && allow_cpu => {
                        warn!(
                            backend,
                            error = %e,
                            "importing a GPU buffer failed; this stream maps from now on"
                        );
                        encoder.disable_import();
                        encoder.encode_dmabuf(desc, timestamp_ms)?
                    }
                    Err(e) => return Err(e.into()),
                };
                let Some(h264) = h264 else {
                    return Ok(None);
                };
                (
                    Payload::H264(h264.data),
                    h264.is_keyframe,
                    encoder.last_imported(),
                )
            }
            (StreamKind::Avc420(encoder), _, Some(data)) => {
                let Some(h264) = encoder.encode_bgra(data, width, height, timestamp_ms)? else {
                    return Ok(None);
                };
                (Payload::H264(h264.data), h264.is_keyframe, false)
            }
            (StreamKind::Avc444(encoder), Buffer::Dmabuf(desc), _) => {
                // AVC444's dual-view packing is a CPU algorithm: the nominal
                // path, always.
                let mapped = crate::map::map_dmabuf(desc)?;
                let Some(f) = encoder.encode_bgra(&mapped.data, width, height, timestamp_ms)?
                else {
                    return Ok(None);
                };
                // A chroma-only frame needs aux omission, which the engine
                // never turns on, so the first view is always the main view.
                debug_assert!(!f.chroma_only);
                (
                    Payload::H264Dual {
                        main: f.stream1_data,
                        aux: f.stream2_data,
                    },
                    f.is_keyframe,
                    false,
                )
            }
            (StreamKind::Avc444(encoder), _, Some(data)) => {
                let Some(f) = encoder.encode_bgra(data, width, height, timestamp_ms)? else {
                    return Ok(None);
                };
                debug_assert!(!f.chroma_only);
                (
                    Payload::H264Dual {
                        main: f.stream1_data,
                        aux: f.stream2_data,
                    },
                    f.is_keyframe,
                    false,
                )
            }
            (_, _, None) => unreachable!("a CPU frame always has pixels"),
        };
        if let (Buffer::Dmabuf(desc), false, false) = (frame.buffer, imported, self.nominal_logged)
        {
            self.nominal_logged = true;
            let imports = self.imports();
            info!(
                backend = self.backend(),
                fourcc = format!("{:#010x}", desc.fourcc),
                modifier = format!("{:#018x}", desc.modifier),
                width = desc.width,
                height = desc.height,
                planes = desc.planes.len(),
                imports = ?imports,
                "GPU buffers reach this stream through the nominal path: mapped and converted on the CPU"
            );
        }
        let bytes = payload.len();
        Ok(Some(EncodedFrame {
            regions: vec![EncodedRegion {
                codec: self.spec.codec,
                rects: vec![Rect::whole(width, height)],
                payload,
                keyframe,
            }],
            report: EncodeReport {
                backend: self.backend(),
                imported,
                encode_time: started.elapsed(),
                bytes,
            },
        }))
    }

    /// The next picture is a keyframe.
    pub fn request_keyframe(&mut self) {
        match &mut self.kind {
            StreamKind::Avc420(e) => e.request_idr(),
            StreamKind::Avc444(e) => e.request_idr(),
        }
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        match &mut self.kind {
            StreamKind::Avc420(e) => e.set_bitrate_kbps(kbps),
            StreamKind::Avc444(e) => e.set_bitrate_kbps(kbps),
        }
    }

    pub fn set_qp_floor(&mut self, floor: Option<u32>) {
        match &mut self.kind {
            StreamKind::Avc420(e) => e.set_qp_floor(floor),
            StreamKind::Avc444(e) => e.set_qp_floor(floor),
        }
    }

    /// A new picture size. A hardware backend is reopened when its aligned
    /// size changes; a software one takes the new size on the next frame.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), EngineError> {
        if (width, height) == (self.spec.width, self.spec.height) {
            return Ok(());
        }
        let reopen = match &self.kind {
            StreamKind::Avc420(e) => e
                .info()
                .aligned
                .is_some_and(|a| a != (align_to_16(width), align_to_16(height))),
            StreamKind::Avc444(e) => e.backend_name() != "openh264",
        };
        self.spec.width = width;
        self.spec.height = height;
        if reopen {
            info!(
                width,
                height, "reopening the hardware stream at the new size"
            );
            let engine = Engine {
                config: self.engine.clone(),
                inventory: self.inventory.clone(),
            };
            let fresh = engine.open(self.spec)?;
            self.kind = fresh.kind;
        }
        Ok(())
    }
}

/// Copy `height` rows of `width` BGRA pixels, `stride` bytes apart, into a
/// packed buffer.
fn pack_rows(src: &[u8], stride: u32, width: u32, height: u32) -> Vec<u8> {
    let row = width as usize * 4;
    let mut out = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        let start = y * stride as usize;
        let end = (start + row).min(src.len());
        if start >= src.len() {
            out.resize(row * height as usize, 0);
            break;
        }
        out.extend_from_slice(&src[start..end]);
        if end - start < row {
            out.resize(out.len() + row - (end - start), 0);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_packed_and_short_rows_padded() {
        // Two rows of two pixels, with a stride of 12 bytes (one spare pixel).
        let src: Vec<u8> = (1..=24).collect();
        let packed = pack_rows(&src, 12, 2, 2);
        assert_eq!(
            packed,
            [1, 2, 3, 4, 5, 6, 7, 8, 13, 14, 15, 16, 17, 18, 19, 20]
        );
        // A source shorter than the picture is padded with zeros.
        let short = pack_rows(&src[..20], 12, 2, 2);
        assert_eq!(short.len(), 16);
        assert_eq!(&short[8..], [13, 14, 15, 16, 17, 18, 19, 20]);
        let missing_row = pack_rows(&src[..8], 12, 2, 2);
        assert_eq!(missing_row.len(), 16);
        assert_eq!(&missing_row[8..], [0; 8]);
    }

    #[test]
    fn the_inventory_unions_the_importers_formats() {
        let mut inventory = Inventory::default();
        let mut a = BackendInfo {
            name: "a",
            codecs: vec![Codec::Avc420],
            imports: vec![(1, vec![0, 5])],
            device: None,
            takes_nv12: false,
            latency: LatencyClass::LowMs,
            session_limit: None,
            aligned: None,
        };
        inventory.backends.push(a.clone());
        a.name = "b";
        a.imports = vec![(1, vec![5, 7]), (2, vec![0])];
        inventory.backends.push(a);
        assert_eq!(inventory.imports(), vec![(1, vec![0, 5, 7]), (2, vec![0])]);
        assert!(inventory.imports_dmabuf());
        assert!(inventory.has("b"));
        assert!(!inventory.has("c"));
    }

    #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
    #[test]
    fn a_stream_of_gpu_buffers_tries_the_importers_first_in_the_configured_order() {
        let backend = |name: &'static str, imports: bool| BackendInfo {
            name,
            codecs: vec![Codec::Avc420],
            imports: if imports {
                vec![(crate::frame::FOURCC_ARGB8888, vec![0])]
            } else {
                Vec::new()
            },
            device: None,
            takes_nv12: true,
            latency: LatencyClass::LowMs,
            session_limit: None,
            aligned: None,
        };
        let hardware = HardwareEncodingConfig {
            backend_priority: vec!["nvenc".into(), "vaapi".into(), "vulkan-video".into()],
            ..HardwareEncodingConfig::default()
        };
        let inventory = Inventory {
            backends: vec![
                backend("nvenc", false),
                backend("vulkan-video", true),
                backend("vaapi", true),
            ],
        };
        assert_eq!(
            importing_order(&hardware, &inventory),
            Some(vec!["vaapi".to_string(), "vulkan-video".to_string()])
        );
        let none = Inventory {
            backends: vec![backend("nvenc", false)],
        };
        assert_eq!(importing_order(&hardware, &none), None);
    }

    #[test]
    fn a_stream_needs_a_backend_for_its_codec() {
        let engine = Engine {
            config: EngineConfig::default(),
            inventory: Inventory::default(),
        };
        let err = engine
            .open(StreamSpec {
                codec: Codec::RfxProgressive,
                width: 64,
                height: 64,
                gpu_frames: false,
            })
            .err()
            .expect("no stream backend for RemoteFX Progressive");
        assert!(matches!(
            err,
            EngineError::NoBackend {
                codec: Codec::RfxProgressive,
                ..
            }
        ));
    }
}
