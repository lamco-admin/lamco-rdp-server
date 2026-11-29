//! Video encoding capability probe
//!
//! Detects available video encoders including hardware (VA-API, NVENC) and
//! software (OpenH264) options.

use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

const INTEL_PCI_VENDOR: u32 = 0x8086;
const AMD_PCI_VENDOR: u32 = 0x1002;

use super::environment::run_command;
use crate::capabilities::{fallback::AttemptResult, state::ServiceLevel};

/// Encoding capabilities
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodingCapabilities {
    /// All detected encoder backends
    pub backends: Vec<EncoderBackend>,

    /// Selected backend for use
    pub selected: Option<EncoderBackend>,

    /// Is software encoding available?
    pub software_available: bool,

    /// Is hardware encoding available?
    pub hardware_available: bool,

    /// Overall service level
    pub service_level: ServiceLevel,

    /// Fallback chain attempts
    pub fallback_chain: Vec<AttemptResult>,
}

/// An encoder backend
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderBackend {
    /// Type of encoder
    pub backend_type: EncoderBackendType,
    /// Device path if applicable
    pub device: Option<String>,
    /// Encoding capabilities
    pub capabilities: EncoderCapabilities,
    /// Service level this backend provides
    pub service_level: ServiceLevel,
}

/// Type of encoder backend
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderBackendType {
    /// VA-API hardware encoder
    VaApi {
        /// VA-API driver name
        driver: String,
    },
    /// NVIDIA NVENC hardware encoder
    Nvenc {
        /// GPU name
        gpu: String,
    },
    /// OpenH264 software encoder
    OpenH264,
}

impl EncoderBackendType {
    pub fn name(&self) -> &str {
        match self {
            Self::VaApi { .. } => "VA-API",
            Self::Nvenc { .. } => "NVENC",
            Self::OpenH264 => "OpenH264",
        }
    }

    pub fn is_hardware(&self) -> bool {
        matches!(self, Self::VaApi { .. } | Self::Nvenc { .. })
    }
}

/// Encoder capabilities
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EncoderCapabilities {
    /// Supports H.264 encoding
    pub h264: bool,
    /// Supported H.264 profiles
    pub h264_profiles: Vec<String>,
    /// Supports HEVC/H.265 encoding
    pub hevc: bool,
    /// Supports AV1 encoding
    pub av1: bool,
    /// Maximum supported resolution
    pub max_resolution: (u32, u32),
    /// Maximum supported frame rate
    pub max_fps: u32,
}

/// Encoding probe
pub struct EncodingProbe;

impl EncodingProbe {
    pub async fn probe() -> EncodingCapabilities {
        info!("Probing encoding capabilities...");

        let mut backends = Vec::new();
        let mut fallback_chain = Vec::new();

        let (vaapi_result, vaapi_attempt) = Self::probe_vaapi();
        fallback_chain.push(vaapi_attempt);
        if let Some(vaapi) = vaapi_result {
            backends.push(vaapi);
        }

        let (nvenc_result, nvenc_attempt) = Self::probe_nvenc();
        fallback_chain.push(nvenc_attempt);
        if let Some(nvenc) = nvenc_result {
            backends.push(nvenc);
        }

        let (openh264_result, openh264_attempt) = Self::probe_openh264();
        fallback_chain.push(openh264_attempt);
        if let Some(openh264) = openh264_result {
            backends.push(openh264);
        }

        let hardware_available = backends.iter().any(|b| b.backend_type.is_hardware());

        let software_available = backends
            .iter()
            .any(|b| matches!(b.backend_type, EncoderBackendType::OpenH264));

        let selected = backends.first().cloned();

        let service_level = if hardware_available {
            ServiceLevel::Full
        } else if software_available {
            ServiceLevel::Fallback
        } else {
            ServiceLevel::Unavailable
        };

        info!(
            "Encoding service level: {:?}, backends: {}, hardware: {}, software: {}",
            service_level,
            backends.len(),
            hardware_available,
            software_available
        );

        EncodingCapabilities {
            backends,
            selected,
            software_available,
            hardware_available,
            service_level,
            fallback_chain,
        }
    }

    fn probe_vaapi() -> (Option<EncoderBackend>, AttemptResult) {
        let start = Instant::now();

        // Track why detection failed so the startup log can name the specific
        // cause, and its fix, rather than a generic "not found".
        let mut render_node_present = false;
        let mut vainfo_missing = false;
        // The GPU vendor and driver of the first device whose driver lacks H.264 encode, so the
        // advice can name the package that has it.
        let mut driver_lacks_h264: Option<(Option<u32>, String)> = None;
        // Install advice only helps where VA-API encode can exist: an Intel or
        // AMD GPU. A virtual GPU (virtio, QXL, bochs) has none whatever is installed.
        let mut encode_capable_gpu = false;

        for i in 128..=135 {
            let device = format!("/dev/dri/renderD{i}");
            if !Path::new(&device).exists() {
                continue;
            }
            render_node_present = true;
            encode_capable_gpu |= matches!(
                Self::render_node_vendor(i),
                Some(INTEL_PCI_VENDOR | AMD_PCI_VENDOR)
            );

            match run_command("vainfo", &["--display", "drm", "--device", &device]) {
                Ok(output) => {
                    let driver = Self::parse_vaapi_driver(&output);
                    let caps = Self::parse_vaapi_caps(&output);

                    if caps.h264 {
                        info!("VA-API H.264 encode available on {device} (driver: {driver})");
                        return (
                            Some(EncoderBackend {
                                backend_type: EncoderBackendType::VaApi {
                                    driver: driver.clone(),
                                },
                                device: Some(device),
                                capabilities: caps,
                                service_level: ServiceLevel::Full,
                            }),
                            AttemptResult {
                                strategy_name: "VA-API".into(),
                                success: true,
                                error: None,
                                duration_ms: start.elapsed().as_millis() as u64,
                            },
                        );
                    }

                    // vainfo ran but this device exposes no H.264 encode entrypoint.
                    if driver_lacks_h264.is_none() {
                        driver_lacks_h264 = Some((Self::render_node_vendor(i), driver.clone()));
                    }
                    debug!("VA-API on {device} (driver: {driver}) has no H.264 encode entrypoint");
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // The device node exists (checked above), so this NotFound is
                    // the `vainfo` binary itself being absent, not the device.
                    vainfo_missing = true;
                    debug!("vainfo (libva-utils) not installed; cannot probe {device}");
                }
                Err(e) => {
                    debug!("vainfo failed for {device}: {e}");
                }
            }
        }

        // Emit one categorized line naming the actual blocker and its fix. The
        // probe runs more than once per start (capabilities, then compositor
        // probing), so only the first run says it.
        static REASON_LOGGED: AtomicBool = AtomicBool::new(false);
        let first = !REASON_LOGGED.swap(true, Ordering::Relaxed);
        let reason = if !render_node_present {
            if first {
                info!("No GPU render node (/dev/dri/renderD12x) found; using software encoding.");
            }
            "no GPU render node present"
        } else if !encode_capable_gpu {
            if first {
                // Not "using software encoding": NVENC and Vulkan Video are tried when a client
                // connects, and on ubu26-gnome-129 (virtio-gpu display, RTX 4060) NVENC encoded
                // the whole session after this line had said software (2026-11-28).
                info!(
                    "The GPU render node is a virtual or unsupported GPU with no VA-API encode. \
                     A client still gets NVENC or Vulkan Video where the build and GPU have them, \
                     and software encoding otherwise."
                );
            }
            "no VA-API encode on this GPU"
        } else if vainfo_missing {
            if first {
                // Not "using software encoding": The encoder opens VA-API itself when a client
                // connects, whatever this probe could see. On COSMIC with an Intel Arc function
                // and no vainfo it encoded on the GPU after this line had said it wouldn't
                // (2026-11-27).
                warn!(
                    "A GPU that may encode H.264 is present, but 'vainfo' (libva-utils) is not \
                     installed, so the server can't tell at start whether it does. The encoder \
                     still tries VA-API when a client connects and uses software encoding if \
                     that fails. Install libva-utils to have the answer at start."
                );
            }
            "vainfo (libva-utils) not installed"
        } else if let Some((vendor, driver)) = driver_lacks_h264 {
            if first {
                // Fedora builds both drivers without H.264 and HEVC; RPM Fusion has the full ones.
                // Fedora's libva-intel-media-driver 26.3.5 lists only AV1 on an Arc Pro B60, where
                // RPM Fusion's intel-media-driver lists H.264 and HEVC encode (2026-11-17).
                let fedora_fix = match vendor {
                    Some(INTEL_PCI_VENDOR) => {
                        " On Fedora, replace libva-intel-media-driver with intel-media-driver from \
                         RPM Fusion: dnf swap libva-intel-media-driver intel-media-driver \
                         --allowerasing."
                    }
                    Some(AMD_PCI_VENDOR) => {
                        " On Fedora, install mesa-va-drivers-freeworld from RPM Fusion."
                    }
                    _ => "",
                };
                warn!(
                    "VA-API is present but the driver ({driver}) exposes no H.264 encode \
                     entrypoint. A client still gets NVENC or Vulkan Video where the build and \
                     GPU have them, and software encoding otherwise.{fedora_fix}"
                );
            }
            "VA-API driver has no H.264 encode entrypoint"
        } else {
            "No VA-API devices with H.264 encoding support found"
        };

        (
            None,
            AttemptResult {
                strategy_name: "VA-API".into(),
                success: false,
                error: Some(reason.into()),
                duration_ms: start.elapsed().as_millis() as u64,
            },
        )
    }

    /// PCI vendor of the GPU behind `/dev/dri/renderD{node}`, from sysfs.
    fn render_node_vendor(node: u32) -> Option<u32> {
        let vendor =
            std::fs::read_to_string(format!("/sys/class/drm/renderD{node}/device/vendor")).ok()?;
        u32::from_str_radix(vendor.trim().trim_start_matches("0x"), 16).ok()
    }

    fn parse_vaapi_driver(output: &str) -> String {
        // The line reads "vainfo: Driver version: Intel iHD driver ... - 26.2.4 ()"; the
        // driver name itself can contain colons, so split on the label, not on ':'.
        output
            .lines()
            .find_map(|line| line.split_once("Driver version:"))
            .map_or_else(
                || "unknown".to_string(),
                |(_, driver)| driver.trim().to_string(),
            )
    }

    fn parse_vaapi_caps(output: &str) -> EncoderCapabilities {
        let mut caps = EncoderCapabilities {
            max_resolution: (4096, 4096),
            max_fps: 60,
            ..EncoderCapabilities::default()
        };

        let _output_lower = output.to_lowercase();

        for line in output.lines() {
            let line_lower = line.to_lowercase();

            // Only match encode entrypoints, not decode
            if (line_lower.contains("h264") || line_lower.contains("h.264"))
                && (line_lower.contains("encslice") || line_lower.contains("enc"))
            {
                caps.h264 = true;

                if line_lower.contains("main") && !caps.h264_profiles.contains(&"main".to_string())
                {
                    caps.h264_profiles.push("main".into());
                }
                if line_lower.contains("high") && !caps.h264_profiles.contains(&"high".to_string())
                {
                    caps.h264_profiles.push("high".into());
                }
                if (line_lower.contains("baseline") || line_lower.contains("constrained"))
                    && !caps.h264_profiles.contains(&"baseline".to_string())
                {
                    caps.h264_profiles.push("baseline".into());
                }
            }

            if (line_lower.contains("hevc") || line_lower.contains("h.265"))
                && (line_lower.contains("encslice") || line_lower.contains("enc"))
            {
                caps.hevc = true;
            }

            if line_lower.contains("av1") && line_lower.contains("enc") {
                caps.av1 = true;
            }
        }

        // Default profiles if H.264 detected but no profiles parsed
        if caps.h264 && caps.h264_profiles.is_empty() {
            caps.h264_profiles = vec!["baseline".into(), "main".into(), "high".into()];
        }

        caps
    }

    fn probe_nvenc() -> (Option<EncoderBackend>, AttemptResult) {
        let start = Instant::now();

        if !Path::new("/dev/nvidia0").exists() {
            return (
                None,
                AttemptResult {
                    strategy_name: "NVENC".into(),
                    success: false,
                    error: Some("No NVIDIA device (/dev/nvidia0 not found)".into()),
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            );
        }

        match run_command(
            "nvidia-smi",
            &["--query-gpu=name,driver_version", "--format=csv,noheader"],
        ) {
            Ok(output) => {
                let gpu_name = output
                    .lines()
                    .next()
                    .unwrap_or("Unknown NVIDIA GPU")
                    .trim()
                    .to_string();

                debug!("NVENC found: {}", gpu_name);

                (
                    Some(EncoderBackend {
                        backend_type: EncoderBackendType::Nvenc { gpu: gpu_name },
                        device: Some("/dev/nvidia0".into()),
                        capabilities: EncoderCapabilities {
                            h264: true,
                            h264_profiles: vec!["baseline".into(), "main".into(), "high".into()],
                            hevc: true,
                            av1: false, // Depends on GPU generation
                            max_resolution: (8192, 8192),
                            max_fps: 120,
                        },
                        service_level: ServiceLevel::Full,
                    }),
                    AttemptResult {
                        strategy_name: "NVENC".into(),
                        success: true,
                        error: None,
                        duration_ms: start.elapsed().as_millis() as u64,
                    },
                )
            }
            Err(e) => (
                None,
                AttemptResult {
                    strategy_name: "NVENC".into(),
                    success: false,
                    error: Some(format!("nvidia-smi failed: {e}")),
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            ),
        }
    }

    fn probe_openh264() -> (Option<EncoderBackend>, AttemptResult) {
        let start = Instant::now();

        #[cfg(feature = "h264")]
        {
            // Runtime verification: actually load the library, don't just check the feature flag.
            // The library is cached in OnceLock for reuse at encoder creation time.
            match crate::egfx::encoder::openh264_runtime() {
                Ok(caps_str) => {
                    info!("OpenH264 runtime library verified: {caps_str}");
                    (
                        Some(EncoderBackend {
                            backend_type: EncoderBackendType::OpenH264,
                            device: Some(caps_str),
                            capabilities: EncoderCapabilities {
                                h264: true,
                                h264_profiles: vec![
                                    "baseline".into(),
                                    "main".into(),
                                    "high".into(),
                                ],
                                hevc: false,
                                av1: false,
                                max_resolution: (4096, 4096),
                                max_fps: 60,
                            },
                            service_level: ServiceLevel::Fallback,
                        }),
                        AttemptResult {
                            strategy_name: "OpenH264".into(),
                            success: true,
                            error: None,
                            duration_ms: start.elapsed().as_millis() as u64,
                        },
                    )
                }
                Err(e) => {
                    info!("OpenH264 runtime library not available: {e}");
                    (
                        None,
                        AttemptResult {
                            strategy_name: "OpenH264".into(),
                            success: false,
                            error: Some(format!("{e}")),
                            duration_ms: start.elapsed().as_millis() as u64,
                        },
                    )
                }
            }
        }

        #[cfg(not(feature = "h264"))]
        {
            (
                None,
                AttemptResult {
                    strategy_name: "OpenH264".into(),
                    success: false,
                    error: Some("h264 feature not compiled in".into()),
                    duration_ms: start.elapsed().as_millis() as u64,
                },
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vaapi_driver_name_comes_from_the_driver_version_line() {
        let vainfo = "Trying display: drm\n\
                      vainfo: VA-API version: 1.24 (libva 2.24.0)\n\
                      vainfo: Driver version: Intel iHD driver for Intel(R) Gen Graphics - 26.2.4 ()\n\
                      vainfo: Supported profile and entrypoints\n";
        assert_eq!(
            EncodingProbe::parse_vaapi_driver(vainfo),
            "Intel iHD driver for Intel(R) Gen Graphics - 26.2.4 ()"
        );
        assert_eq!(
            EncodingProbe::parse_vaapi_driver("vainfo: VA-API version: 1.24\n"),
            "unknown"
        );
    }
}
