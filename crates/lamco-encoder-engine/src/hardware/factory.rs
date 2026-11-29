//! Hardware encoder factory with automatic backend selection
//!
//! This module provides the `create_hardware_encoder()` function which
//! automatically selects and initializes the best available hardware
//! encoding backend based on system capabilities and configuration.
//!
//! # Backend Priority
//!
//! Selection is driven by `HardwareEncodingConfig::backend_priority`, an ordered
//! list of backend names tried in turn. An empty list (the default) means automatic:
//! the order follows the GPU vendors found on the DRM render nodes, so the vendor's
//! own encoder is tried first (see [`auto_backend_order`]). The list
//! `["vulkan-video", "nvenc", "vaapi"]`, which older versions wrote into saved
//! configs as their default, is treated as automatic as well.
//! `HardwareEncodingConfig::prefer_nvenc` is a legacy field and nothing reads it.
//!
//! # Fallback Behavior
//!
//! If a backend fails to initialize (e.g., no GPU, driver issues),
//! the factory tries the next available backend. If all backends fail,
//! an error is returned describing why each failed.

use tracing::{debug, info, warn};

#[cfg(feature = "vaapi")]
use super::VaapiError;
#[cfg(feature = "nvenc")]
use super::nvenc::NvencEncoder;
#[cfg(feature = "vaapi")]
use super::vaapi::VaapiEncoder;
#[cfg(feature = "vulkan-video")]
use super::vulkan::VulkanVideoEncoder;
use super::{HardwareEncoder, HardwareEncoderError, HardwareEncoderResult, QualityPreset};
use crate::config::HardwareEncodingConfig;

/// Create a hardware encoder with automatic backend selection
///
/// Tries available backends in priority order and returns the first
/// one that successfully initializes. Returns an error if no backend
/// is available or all backends fail.
///
/// # Priority Order
///
/// 1. NVENC (if `prefer_nvenc` is true or VA-API unavailable)
/// 2. VA-API
/// 3. NVENC (fallback if VA-API preferred but failed)
///
/// # Example
///
/// ```rust,ignore
/// use lamco_rdp_server::config::HardwareEncodingConfig;
/// use lamco_rdp_server::egfx::hardware::create_hardware_encoder;
///
/// let config = HardwareEncodingConfig::default();
/// let encoder = create_hardware_encoder(&config, 1920, 1080)?;
/// println!("Using {} backend", encoder.backend_name());
/// ```
pub fn create_hardware_encoder(
    config: &HardwareEncodingConfig,
    width: u32,
    height: u32,
) -> HardwareEncoderResult<Box<dyn HardwareEncoder>> {
    create_encoder(config, width, height, false, super::VideoCodec::H264)
}

/// Like [`create_hardware_encoder`], for `codec`: A backend without that
/// codec is skipped for the next in the list.
pub fn create_hardware_encoder_for(
    config: &HardwareEncodingConfig,
    width: u32,
    height: u32,
    codec: super::VideoCodec,
) -> HardwareEncoderResult<Box<dyn HardwareEncoder>> {
    create_encoder(config, width, height, false, codec)
}

/// Like [`create_hardware_encoder`], but only accepts a backend that implements `encode_nv12`,
/// which hardware AVC444 needs (main and aux views are fed as pre-formed NV12). A backend that
/// builds but cannot do that is skipped and the next one in the priority list is tried, so
/// AVC444 is not lost to a first choice that only serves AVC420.
pub fn create_hardware_encoder_nv12(
    config: &HardwareEncodingConfig,
    width: u32,
    height: u32,
) -> HardwareEncoderResult<Box<dyn HardwareEncoder>> {
    create_encoder(config, width, height, true, super::VideoCodec::H264)
}

/// GPU vendors that decide which encoder backend suits a machine best.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuVendor {
    Nvidia,
    Intel,
    Amd,
}

/// The vendors among PCI vendor ids, in the order NVIDIA, Intel, AMD, each once. Other ids
/// (virtio-gpu, for one) are ignored.
fn vendors_from_pci_ids(ids: impl IntoIterator<Item = u32>) -> Vec<GpuVendor> {
    let ids: Vec<u32> = ids.into_iter().collect();
    [
        (0x10de, GpuVendor::Nvidia),
        (0x8086, GpuVendor::Intel),
        (0x1002, GpuVendor::Amd),
    ]
    .into_iter()
    .filter(|(id, _)| ids.contains(id))
    .map(|(_, vendor)| vendor)
    .collect()
}

/// Whether an Intel GPU sits behind one of the DRM render nodes.
#[cfg(feature = "vulkan-video")]
pub(super) fn intel_gpu_present() -> bool {
    detect_gpu_vendors().contains(&GpuVendor::Intel)
}

/// The DRM render nodes present, in node order.
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub(crate) fn render_nodes() -> Vec<std::path::PathBuf> {
    (128..=135)
        .map(|n| std::path::PathBuf::from(format!("/dev/dri/renderD{n}")))
        .filter(|p| p.exists())
        .collect()
}

/// Vendors of the GPUs behind the DRM render nodes.
fn detect_gpu_vendors() -> Vec<GpuVendor> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let ids = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        .filter_map(|e| std::fs::read_to_string(e.path().join("device/vendor")).ok())
        .filter_map(|v| u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok());
    vendors_from_pci_ids(ids)
}

/// The order backends are tried in when `backend_priority` is left automatic.
///
/// Each present vendor's own encoder goes first, in the order NVIDIA, Intel, AMD, then Vulkan
/// Video, then the rest:
/// - NVIDIA: NVENC. Lowest latency, live bitrate changes, and hardware AVC444.
/// - Intel: VA-API (iHD). Mature; Vulkan Video does not enumerate Intel on Mesa 26.0.
/// - AMD: Vulkan Video (RADV). VA-API encode is corrupt on Mesa 26.0.0 to 26.2.0.
///
/// A machine with no recognised GPU gets Vulkan Video, VA-API, NVENC.
fn auto_backend_order(vendors: &[GpuVendor]) -> Vec<String> {
    let native = |v: &GpuVendor| match v {
        GpuVendor::Nvidia => "nvenc",
        GpuVendor::Intel => "vaapi",
        GpuVendor::Amd => "vulkan-video",
    };
    let mut order: Vec<String> = Vec::new();
    for name in vendors
        .iter()
        .map(native)
        .chain(["vulkan-video", "vaapi", "nvenc"])
    {
        if !order.iter().any(|have| have == name) {
            order.push(name.to_string());
        }
    }
    order
}

/// The list older versions wrote into saved configs as their default.
fn is_legacy_default_order(list: &[String]) -> bool {
    list == ["vulkan-video", "nvenc", "vaapi"]
}

/// The backend order to use: the configured list, or the vendor-aware order when it is empty
/// or still the legacy default.
pub(crate) fn effective_backend_order(config: &HardwareEncodingConfig) -> Vec<String> {
    let list = &config.backend_priority;
    if list.is_empty() || is_legacy_default_order(list) {
        auto_backend_order(&detect_gpu_vendors())
    } else {
        list.clone()
    }
}

/// Keeps a built encoder unless the caller needs `encode_nv12` and this backend lacks it.
fn usable(
    encoder: Box<dyn HardwareEncoder>,
    need_nv12: bool,
    name: &str,
    errors: &mut Vec<String>,
) -> Option<Box<dyn HardwareEncoder>> {
    if need_nv12 && !encoder.supports_nv12() {
        debug!("{name} has no encode_nv12, trying the next backend");
        errors.push(format!("{name}: no encode_nv12 (needed for AVC444)"));
        return None;
    }
    Some(encoder)
}

fn create_encoder(
    config: &HardwareEncodingConfig,
    width: u32,
    height: u32,
    need_nv12: bool,
    codec: super::VideoCodec,
) -> HardwareEncoderResult<Box<dyn HardwareEncoder>> {
    // Check compile-time feature availability
    #[cfg(not(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video")))]
    {
        return Err(HardwareEncoderError::NoBackendAvailable {
            reason: "No hardware encoding features enabled at compile time. \
                     Enable 'vaapi', 'nvenc', and/or 'vulkan-video' features."
                .to_string(),
        });
    }

    // Parse quality preset
    let preset = QualityPreset::from_name(&config.quality_preset).unwrap_or_else(|| {
        warn!(
            "Invalid quality preset '{}', using 'balanced'",
            config.quality_preset
        );
        QualityPreset::Balanced
    });

    debug!(
        "Creating hardware encoder: {}x{}, preset={}, configured backends={:?}",
        width, height, preset, config.backend_priority
    );

    let mut errors: Vec<String> = Vec::new();

    let order = effective_backend_order(config);
    debug!("Hardware backend order: {order:?}");

    for backend in &order {
        match backend.as_str() {
            #[cfg(feature = "vulkan-video")]
            "vulkan-video" => match try_vulkan_video(config, width, height, preset) {
                Ok(encoder) => {
                    if let Some(e) = usable(encoder, need_nv12, "Vulkan Video", &mut errors) {
                        return Ok(e);
                    }
                }
                Err(e) => {
                    debug!("Vulkan Video initialization failed: {}", e);
                    errors.push(format!("Vulkan Video: {e}"));
                }
            },
            #[cfg(feature = "nvenc")]
            "nvenc" => match try_nvenc(config, width, height, preset, codec) {
                Ok(encoder) => {
                    if let Some(e) = usable(encoder, need_nv12, "NVENC", &mut errors) {
                        return Ok(e);
                    }
                }
                Err(e) => {
                    debug!("NVENC initialization failed: {}", e);
                    errors.push(format!("NVENC: {e}"));
                }
            },
            #[cfg(feature = "vaapi")]
            "vaapi" => match try_vaapi(config, width, height, preset, codec) {
                Ok(encoder) => {
                    if let Some(e) = usable(encoder, need_nv12, "VA-API", &mut errors) {
                        return Ok(e);
                    }
                }
                Err(e) => {
                    debug!("VA-API initialization failed: {}", e);
                    errors.push(format!("VA-API: {e}"));
                }
            },
            other => {
                // Reached for a name with no arm (a typo) and, in a build without the matching
                // feature, for a real backend that is not compiled in.
                if matches!(other, "vulkan-video" | "nvenc" | "vaapi") {
                    debug!("Backend '{other}' is not built into this binary, skipping");
                } else {
                    debug!("Unknown backend '{other}' in priority list, skipping");
                }
            }
        }
    }

    // All backends failed
    let reason = if errors.is_empty() {
        "No hardware encoding features enabled".to_string()
    } else {
        errors.join("; ")
    };

    Err(HardwareEncoderError::NoBackendAvailable { reason })
}

/// Try to create a VA-API encoder
///
/// `vaapi_device = "auto"` is a setting, not a path. When the startup probe
/// found no encoder it is still "auto" here, so each render node is tried in
/// turn, as the engine does for its own streams; a node can have VA-API
/// although the probe couldn't see it (no vainfo installed).
#[cfg(feature = "vaapi")]
fn try_vaapi(
    config: &HardwareEncodingConfig,
    width: u32,
    height: u32,
    preset: QualityPreset,
    codec: super::VideoCodec,
) -> HardwareEncoderResult<Box<dyn HardwareEncoder>> {
    if !config.vaapi_device_is_auto() {
        return try_vaapi_on(config, width, height, preset, codec);
    }
    let mut last_error = HardwareEncoderError::from(VaapiError::NoRenderNode);
    for node in render_nodes() {
        let on_node = HardwareEncodingConfig {
            vaapi_device: node.clone(),
            ..config.clone()
        };
        match try_vaapi_on(&on_node, width, height, preset, codec) {
            Ok(encoder) => return Ok(encoder),
            Err(e) => {
                debug!("VA-API on {}: {e}", node.display());
                last_error = e;
            }
        }
    }
    Err(last_error)
}

#[cfg(feature = "vaapi")]
fn try_vaapi_on(
    config: &HardwareEncodingConfig,
    width: u32,
    height: u32,
    preset: QualityPreset,
    codec: super::VideoCodec,
) -> HardwareEncoderResult<Box<dyn HardwareEncoder>> {
    info!(
        "Attempting VA-API encoder: {}x{}, device={:?}",
        width, height, config.vaapi_device
    );

    let encoder = VaapiEncoder::new_for(config, width, height, preset, codec)?;

    info!(
        "✅ VA-API encoder initialized: driver={}, {}x{}",
        encoder.driver_name().unwrap_or("unknown"),
        width,
        height
    );

    Ok(Box::new(encoder))
}

/// Try to create an NVENC encoder
#[cfg(feature = "nvenc")]
fn try_nvenc(
    config: &HardwareEncodingConfig,
    width: u32,
    height: u32,
    preset: QualityPreset,
    codec: super::VideoCodec,
) -> HardwareEncoderResult<Box<dyn HardwareEncoder>> {
    info!("Attempting NVENC encoder: {:?} {}x{}", codec, width, height);

    let encoder = NvencEncoder::new_for(config, width, height, preset, codec)?;

    info!(
        "NVENC encoder initialized: {:?} {}x{}",
        codec, width, height
    );

    Ok(Box::new(encoder))
}

/// Try to create a Vulkan Video encoder
#[cfg(feature = "vulkan-video")]
fn try_vulkan_video(
    config: &HardwareEncodingConfig,
    width: u32,
    height: u32,
    preset: QualityPreset,
) -> HardwareEncoderResult<Box<dyn HardwareEncoder>> {
    info!("Attempting Vulkan Video encoder: {}x{}", width, height);

    let encoder = VulkanVideoEncoder::new(config, width, height, preset)?;

    info!("Vulkan Video encoder initialized: {}x{}", width, height);

    Ok(Box::new(encoder))
}

#[cfg(test)]
mod tests {
    #[cfg(not(any(feature = "vaapi", feature = "nvenc")))]
    use std::path::PathBuf;

    use super::*;

    #[cfg(not(any(feature = "vaapi", feature = "nvenc")))]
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
    #[cfg(not(any(feature = "vaapi", feature = "nvenc")))]
    fn test_no_backend_error() {
        let config = test_config();
        let result = create_hardware_encoder(&config, 1920, 1080);
        assert!(matches!(
            result,
            Err(HardwareEncoderError::NoBackendAvailable { .. })
        ));
    }

    #[test]
    fn test_quality_preset_parsing() {
        assert_eq!(
            QualityPreset::from_name("speed"),
            Some(QualityPreset::Speed)
        );
        assert_eq!(QualityPreset::from_name("invalid"), None);
    }

    /// A backend that builds but cannot take pre-formed NV12, like Vulkan Video used to be.
    struct NoNv12;

    impl HardwareEncoder for NoNv12 {
        fn encode_bgra(
            &mut self,
            _: &[u8],
            _: u32,
            _: u32,
            _: u64,
        ) -> HardwareEncoderResult<Option<super::super::H264Frame>> {
            Ok(None)
        }
        fn force_keyframe(&mut self) {}
        fn stats(&self) -> super::super::HardwareEncoderStats {
            super::super::HardwareEncoderStats::new("mock", 0)
        }
        fn backend_name(&self) -> &'static str {
            "mock"
        }
    }

    #[test]
    fn a_backend_without_nv12_is_skipped_only_when_nv12_is_needed() {
        let mut errors = Vec::new();
        assert!(usable(Box::new(NoNv12), false, "mock", &mut errors).is_some());
        assert!(errors.is_empty());
        assert!(usable(Box::new(NoNv12), true, "mock", &mut errors).is_none());
        assert_eq!(
            errors.len(),
            1,
            "the skip is recorded as this backend's error"
        );
    }

    fn names(order: Vec<String>) -> Vec<&'static str> {
        let all = ["vulkan-video", "vaapi", "nvenc"];
        order
            .iter()
            .map(|o| *all.iter().find(|a| **a == o).expect("known backend"))
            .collect()
    }

    #[test]
    fn automatic_order_puts_the_vendors_own_encoder_first() {
        use GpuVendor::{Amd, Intel, Nvidia};
        assert_eq!(
            names(auto_backend_order(&[Nvidia])),
            ["nvenc", "vulkan-video", "vaapi"]
        );
        assert_eq!(
            names(auto_backend_order(&[Intel])),
            ["vaapi", "vulkan-video", "nvenc"]
        );
        assert_eq!(
            names(auto_backend_order(&[Amd])),
            ["vulkan-video", "vaapi", "nvenc"]
        );
        assert_eq!(
            names(auto_backend_order(&[])),
            ["vulkan-video", "vaapi", "nvenc"]
        );
        // Two vendors: both natives lead, NVIDIA first, and every backend appears once.
        assert_eq!(
            names(auto_backend_order(&[Nvidia, Intel])),
            ["nvenc", "vaapi", "vulkan-video"]
        );
        assert_eq!(
            names(auto_backend_order(&[Nvidia, Amd])),
            ["nvenc", "vulkan-video", "vaapi"]
        );
    }

    #[test]
    fn pci_ids_map_to_vendors_and_ignore_virtual_gpus() {
        use GpuVendor::{Amd, Intel, Nvidia};
        assert_eq!(
            vendors_from_pci_ids([0x1af4, 0x10de, 0x8086, 0x10de]),
            [Nvidia, Intel]
        );
        assert_eq!(vendors_from_pci_ids([0x1002]), [Amd]);
        assert!(vendors_from_pci_ids([0x1af4]).is_empty());
    }

    #[test]
    fn configured_order_is_used_as_written_but_the_old_default_means_automatic() {
        let mut config = HardwareEncodingConfig::default();
        config.backend_priority = vec!["vaapi".into(), "nvenc".into()];
        assert_eq!(effective_backend_order(&config), ["vaapi", "nvenc"]);

        let legacy: Vec<String> = ["vulkan-video", "nvenc", "vaapi"]
            .map(String::from)
            .to_vec();
        assert!(is_legacy_default_order(&legacy));
        config.backend_priority = legacy;
        let order = effective_backend_order(&config);
        assert_eq!(order.len(), 3, "automatic order lists every backend once");
        config.backend_priority = Vec::new();
        assert_eq!(effective_backend_order(&config), order);
    }
}
