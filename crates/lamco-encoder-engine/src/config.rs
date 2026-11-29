//! The engine's configuration types, shared by every product's config file.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The rate buffer every backend gets (SDS 03 section 11), in milliseconds
/// at the target bitrate: One second. Measured 2026-10-23 on a page of text
/// at 5,000 kbps (lamco-admin measurements/2026-10-23-rate-buffer): A
/// one-frame buffer can't hold a key frame of it, the B60's H.264 crushing
/// it to 18.6 dB and repaying that over the next second. At one second every
/// H.264 encoder's key frame came out sharper (the B60's 38 dB against 26 at
/// 133 ms, NVENC's 34 against 23 and Vulkan Video's 38 against 20 at 125
/// ms) and so did its steady frames. Vulkan Video's two seconds measured the
/// same as one. NVENC's 125 ms moved to one second once it made P frames
/// (lamco-rdp-server bug 40); NVENC ignores a buffer under one frame.
pub const RATE_BUFFER_MS: u32 = 1_000;

/// Hardware encoding configuration
///
/// Supports multiple GPU backends:
/// - Vulkan Video: cross-vendor (NVIDIA, Intel, AMD) via VK_KHR_video_encode_h264
/// - NVENC: NVIDIA GPUs via Video Codec SDK
/// - VA-API: Intel (iHD/i965) and AMD (radeonsi) GPUs
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HardwareEncodingConfig {
    /// Enable hardware-accelerated encoding
    pub enabled: bool,

    /// VA-API device path (for Intel/AMD GPUs), or "auto" (default) for the
    /// render node the startup probe found with H.264 encode. On a host with
    /// a virtual display GPU the encoder is often not renderD128.
    pub vaapi_device: PathBuf,

    /// Fallback to software encoding if hardware fails
    pub fallback_to_software: bool,

    /// Encoder quality preset: "speed", "balanced", "quality"
    /// - speed: Low latency, lower quality (3 Mbps)
    /// - balanced: Good balance of quality and latency (5 Mbps)
    /// - quality: Best quality, higher latency (10 Mbps)
    pub quality_preset: String,

    /// Legacy: nothing reads it any more; `backend_priority` decides the
    /// order. Kept so existing config files still load.
    #[serde(default = "default_prefer_nvenc")]
    pub prefer_nvenc: bool,

    /// Backend priority order. First available backend wins.
    /// Valid values: "vulkan-video", "nvenc", "vaapi"
    /// When empty or absent the order is automatic: the encoder of the GPU vendor found
    /// is tried first (NVIDIA nvenc, Intel vaapi, AMD vulkan-video). The list older
    /// versions saved as their default, vulkan-video, nvenc, vaapi, is treated as automatic.
    #[serde(default)]
    pub backend_priority: Vec<String>,

    /// Vulkan Video device selection: "auto" (default, the first adapter that can
    /// encode), "discrete", "integrated", a number (index among the encode-capable
    /// adapters, in the order the debug log lists them), or part of the adapter's
    /// name, vendor or driver (e.g. "RTX 4060"). A value that matches nothing fails
    /// this backend, so the next one in `backend_priority` is tried.
    #[serde(default = "default_vulkan_device")]
    pub vulkan_device: String,
}

fn default_prefer_nvenc() -> bool {
    true
}

fn default_vulkan_device() -> String {
    "auto".to_string()
}

/// `vaapi_device` value that defers to the startup encoding probe.
pub const VAAPI_DEVICE_AUTO: &str = "auto";

impl HardwareEncodingConfig {
    pub fn vaapi_device_is_auto(&self) -> bool {
        self.vaapi_device.as_os_str() == VAAPI_DEVICE_AUTO
    }
}

impl Default for HardwareEncodingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            vaapi_device: PathBuf::from(VAAPI_DEVICE_AUTO),
            fallback_to_software: true,
            quality_preset: "balanced".to_string(),
            prefer_nvenc: true,
            backend_priority: Vec::new(),
            vulkan_device: default_vulkan_device(),
        }
    }
}

/// Whether this process runs inside a Flatpak sandbox, where the GPU
/// device nodes NVENC needs are not reachable.
pub fn is_flatpak() -> bool {
    // FLATPAK_ID is set by the Flatpak runtime; /.flatpak-info exists in
    // every Flatpak sandbox.
    std::env::var("FLATPAK_ID").is_ok() || std::path::Path::new("/.flatpak-info").exists()
}
