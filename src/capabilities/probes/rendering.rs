//! GUI rendering capability probe
//!
//! This probe detects GPU availability and determines whether the GUI can
//! be rendered using hardware acceleration, software rendering, or not at all.
//!
//! # Critical for VM Support
//!
//! VMs without GPU passthrough typically have virtual GPUs (virtio-gpu, QXL)
//! that don't support the advanced shader features required by wgpu/iced.
//! This probe detects such situations and recommends software rendering.
#![expect(
    unsafe_code,
    reason = "DRM_IOCTL_VIRTGPU_GETPARAM for Venus capset detection"
)]

use std::path::Path;

use serde::{Deserialize, Serialize};
#[cfg(feature = "gui")]
use tracing::warn;
use tracing::{debug, info, trace};

use super::environment::{
    DisplayServer, VirtualizationType, detect_display_server, detect_virtualization, run_command,
};
use crate::capabilities::state::ServiceLevel;

/// Rendering capabilities
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderingCapabilities {
    /// Is a GPU available?
    pub gpu_available: bool,

    // TODO: Support multiple GPUs with role tracking (display vs compute vs offload).
    // Currently probe_gpu() returns only the compositor's active GPU via glxinfo.
    // Systems with GPU passthrough (e.g., virgl display + AMD compute) need per-GPU
    // identity to make correct decisions downstream (buffer transforms, encoding offload).
    /// GPU information if available (compositor's active GPU only)
    pub gpu_info: Option<GpuInfo>,

    /// Is wgpu supported on this system?
    pub wgpu_supported: bool,

    /// Is software rendering available?
    pub software_available: bool,

    /// Detected virtualization
    pub virtualization: Option<VirtualizationType>,

    /// Detected display server
    pub display_server: Option<DisplayServer>,

    /// Overall service level
    pub service_level: ServiceLevel,

    /// Recommendation for rendering approach
    pub recommendation: RenderingRecommendation,

    /// Reason for fallback (if applicable)
    pub fallback_reason: Option<String>,
}

/// GPU information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    /// GPU name/description (OpenGL renderer string)
    pub name: String,
    /// GPU vendor
    pub vendor: GpuVendor,
    /// Driver version
    pub driver: Option<String>,
    /// Is this a virtual GPU (virtio, QXL, virgl, llvmpipe, etc)?
    pub is_virtual: bool,
}

impl GpuInfo {
    /// Check if this is a virgl GPU (virtio-gpu with GL acceleration).
    ///
    /// virgl proxies GL commands to the host GPU through QEMU/KVM.
    /// KWin's screencast plugin has a known issue where it produces
    /// 180-rotated MemFd buffers on virgl because grabTexture()
    /// mishandles the GL Y-axis convention. Same class as KDE Bug 485827.
    pub fn is_virgl(&self) -> bool {
        self.name.to_lowercase().starts_with("virgl")
    }
}

/// Check if the compositor's display GPU is virtio-gpu (virgl) via sysfs.
///
/// This is independent of the GL context environment — the server process
/// may force llvmpipe for its own rendering while the compositor uses virgl.
/// We check DRM cards with active connectors to find the display GPU.
pub fn is_display_gpu_virgl() -> bool {
    let drm_path = std::path::Path::new("/sys/class/drm");
    let Ok(entries) = std::fs::read_dir(drm_path) else {
        return false;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Look for connector entries (e.g., "card0-Virtual-1", "card0-HDMI-A-1")
        // A connected connector means this card drives a display
        if !name_str.contains('-') || name_str.starts_with("render") {
            continue;
        }

        // Check if this connector is active
        let status_path = entry.path().join("status");
        let status = std::fs::read_to_string(&status_path).unwrap_or_default();
        if !status.trim().eq_ignore_ascii_case("connected") {
            continue;
        }

        // Extract the card name (e.g., "card0" from "card0-Virtual-1")
        let card_name = name_str.split('-').next().unwrap_or("");
        let driver_link = drm_path.join(card_name).join("device/driver");

        if let Ok(target) = std::fs::read_link(&driver_link) {
            let driver = target
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if driver == "virtio-pci" || driver == "virtio-gpu" {
                tracing::debug!(
                    "Display GPU is virtio ({}) via connector {}",
                    driver,
                    name_str
                );
                return true;
            }
        }
    }

    false
}

/// Raw kernel UAPI layout for `DRM_IOCTL_VIRTGPU_GETPARAM`.
///
/// Matches `struct drm_virtgpu_getparam` in `linux/drm/virtgpu_drm.h` exactly
/// (two `__u64` fields, no padding needed).
#[repr(C)]
struct DrmVirtgpuGetparam {
    param: u64,
    value: u64,
}

/// `VIRTGPU_PARAM_SUPPORTED_CAPSET_IDs` — asks the driver for the bitmask of
/// capset IDs the host virtio-gpu backend advertised at probe time.
/// (`linux/drm/virtgpu_drm.h`)
const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;

/// Capset ID for Venus (Vulkan-over-virtio), used as a bit position in the
/// mask returned above. (`linux/virtio_gpu.h`: `VIRTIO_GPU_CAPSET_VENUS`)
const VIRTIO_GPU_CAPSET_VENUS: u64 = 4;

// DRM_IOCTL_VIRTGPU_GETPARAM = DRM_IOWR(DRM_COMMAND_BASE + DRM_VIRTGPU_GETPARAM, ...)
// DRM_IOCTL_BASE = 'd', DRM_COMMAND_BASE = 0x40, DRM_VIRTGPU_GETPARAM = 0x03.
nix::ioctl_readwrite!(virtgpu_getparam_ioctl, b'd', 0x43, DrmVirtgpuGetparam);

/// Check whether a specific `/dev/dri/renderD*` node's virtio-gpu backing
/// actually advertises Venus capability, via a single `GETPARAM` ioctl.
///
/// This queries a bitmask the kernel driver populates once at device probe
/// time from the host's `VIRTIO_GPU_CMD_GET_CAPSET_INFO` handshake — no host
/// round-trip, microseconds. Returns `None` if the node can't be opened or
/// the ioctl fails (e.g. not a virtio-gpu device at all).
fn query_venus_capset(render_node: &Path) -> Option<bool> {
    use std::os::fd::AsRawFd;

    let file = std::fs::File::open(render_node).ok()?;

    // `value` is NOT a scalar output slot despite the flat two-`__u64`
    // struct shape — the kernel's virtio_gpu_getparam_ioctl() ends every
    // branch with `copy_to_user(u64_to_user_ptr(param->value), &value,
    // sizeof(int))`, so `value` must hold the ADDRESS of a caller-owned
    // 4-byte (`int`-sized) output buffer, not the result itself. Leaving it
    // 0 makes the kernel copy_to_user(NULL, ...), which unconditionally
    // faults regardless of param ID. Mesa's virgl_drm_winsys.c uses this
    // exact out-param pattern.
    let mut out_value: i32 = 0;
    let mut arg = DrmVirtgpuGetparam {
        param: VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS,
        value: (&raw mut out_value) as u64,
    };
    // SAFETY: `arg` is a valid, correctly-sized `drm_virtgpu_getparam` for
    // the duration of this call, and `arg.value` points at `out_value`,
    // which outlives the call. The DRM driver reads `param` and writes 4
    // bytes to the address in `value`, matching DRM_IOCTL_VIRTGPU_GETPARAM's
    // documented contract; `file` stays open (and the fd valid) throughout.
    unsafe { virtgpu_getparam_ioctl(file.as_raw_fd(), &raw mut arg) }.ok()?;

    Some(u64::from(out_value as u32) & (1 << VIRTIO_GPU_CAPSET_VENUS) != 0)
}

/// Resolve a `/sys/class/drm/<node>` entry's bound kernel driver name (e.g.
/// `virtio-gpu`, `xe`, `amdgpu`) by reading its `device/driver` symlink
/// target's basename. Works for a `cardN` or a `renderDN` node alike -- both
/// carry their own `device` symlink to the same underlying PCI device.
fn driver_name_for_drm_node(drm_path: &Path, node_name: &str) -> Option<String> {
    let driver_link = drm_path.join(node_name).join("device/driver");
    let target = std::fs::read_link(&driver_link).ok()?;
    target.file_name().map(|n| n.to_string_lossy().to_string())
}

/// What a DRM card's kernel driver says about its GPU. The virtual ones are the display devices
/// hypervisors give a guest; none of them runs the shaders iced's GPU renderer needs.
fn gpu_info_for_kernel_driver(driver: &str) -> GpuInfo {
    let (vendor, is_virtual) = match driver {
        "virtio-pci" | "virtio-gpu" | "virtio_gpu" => (GpuVendor::VirtIO, true),
        "qxl" => (GpuVendor::Qxl, true),
        "bochs" | "bochs-drm" | "cirrus" | "cirrus-qemu" | "vmwgfx" | "vboxvideo"
        | "hyperv_drm" | "simpledrm" => (GpuVendor::Other(driver.to_string()), true),
        "i915" | "xe" => (GpuVendor::Intel, false),
        "amdgpu" | "radeon" => (GpuVendor::Amd, false),
        "nvidia" | "nvidia-drm" | "nouveau" => (GpuVendor::Nvidia, false),
        other => (GpuVendor::Other(other.to_string()), false),
    };
    GpuInfo {
        name: format!("{driver} (kernel driver)"),
        vendor,
        driver: None,
        is_virtual,
    }
}

/// Find the render node paired with a connected virtio-gpu display card.
///
/// `cardN`'s connector directories live directly under `/sys/class/drm/`,
/// but the render node shares `cardN`'s `device/drm/` parent — walk that to
/// find the sibling `renderD*` entry.
fn connected_virtio_render_node() -> Option<std::path::PathBuf> {
    let drm_path = Path::new("/sys/class/drm");
    let entries = std::fs::read_dir(drm_path).ok()?;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if !name_str.contains('-') || name_str.starts_with("render") {
            continue;
        }

        let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        if !status.trim().eq_ignore_ascii_case("connected") {
            continue;
        }

        let card_name = name_str.split('-').next().unwrap_or("");
        let Some(driver) = driver_name_for_drm_node(drm_path, card_name) else {
            continue;
        };
        if driver != "virtio-pci" && driver != "virtio-gpu" {
            continue;
        }

        let render_dir = drm_path.join(card_name).join("device/drm");
        let Ok(render_entries) = std::fs::read_dir(&render_dir) else {
            continue;
        };
        for render_entry in render_entries.flatten() {
            let render_name = render_entry.file_name();
            let render_name_str = render_name.to_string_lossy();
            if render_name_str.starts_with("render") {
                return Some(Path::new("/dev/dri").join(render_name_str.as_ref()));
            }
        }
    }

    None
}

/// Find the render node paired with whatever card is currently driving a
/// connected display, regardless of vendor or driver.
///
/// Same connector walk as `connected_virtio_render_node`, generalized: any
/// connected card's sibling render node, not only virtio's.
fn connected_display_render_node() -> Option<std::path::PathBuf> {
    let drm_path = Path::new("/sys/class/drm");
    let entries = std::fs::read_dir(drm_path).ok()?;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if !name_str.contains('-') || name_str.starts_with("render") {
            continue;
        }

        let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        if !status.trim().eq_ignore_ascii_case("connected") {
            continue;
        }

        let card_name = name_str.split('-').next().unwrap_or("");
        let render_dir = drm_path.join(card_name).join("device/drm");
        let Ok(render_entries) = std::fs::read_dir(&render_dir) else {
            continue;
        };
        for render_entry in render_entries.flatten() {
            let render_name = render_entry.file_name();
            let render_name_str = render_name.to_string_lossy();
            if render_name_str.starts_with("render") {
                return Some(Path::new("/dev/dri").join(render_name_str.as_ref()));
            }
        }
    }

    None
}

/// Resolve a `/dev/dri/{card,render}N` node to the canonical sysfs path of
/// its underlying physical device, so a card node and a render node for the
/// same GPU compare equal regardless of which kind of node each one is.
fn physical_device_path(dri_node: &Path) -> Option<std::path::PathBuf> {
    let name = dri_node.file_name()?.to_string_lossy().to_string();
    std::fs::canonicalize(Path::new("/sys/class/drm").join(name).join("device")).ok()
}

/// Check whether the GPU selected for hardware video encoding is a
/// *different physical device* than the one actually driving the desktop
/// being shared.
///
/// That split is legitimate on its own (a media-capable-only device
/// alongside the real display GPU, e.g. an SR-IOV VF passed through
/// specifically for encode offload) and never affects the RDP encode path
/// itself, which talks to the device directly through VA-API, not through
/// Mesa's GL stack. But it is also the exact precondition for a narrow, real
/// hazard on some driver/hardware combinations: the encoding GPU's Mesa 3D
/// support can lag its video support, and any GTK/Wayland desktop client
/// that ends up trying to hardware-accelerate against it can crash. That
/// crash is not a lamco-rdp-server defect and not fixable here -- it's a
/// driver-support gap in the desktop's own toolkit stack -- so this check
/// exists to name the mismatch, not to resolve it.
///
/// Returns `Some((encoding_gpu, display_gpu))` (sysfs paths, for the log
/// line) when they differ; `None` when they're the same device or either
/// side can't be resolved.
pub fn encoding_gpu_differs_from_display(
    encoding_device: &str,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let encoding_physical = physical_device_path(Path::new(encoding_device))?;
    let display_node = connected_display_render_node()?;
    let display_physical = physical_device_path(&display_node)?;

    (encoding_physical != display_physical).then_some((encoding_physical, display_physical))
}

/// Check whether the connected display's virtio-gpu backing actually has
/// Venus (Vulkan-over-virtio) capability, rather than treating every
/// virtio-gpu driver match the same way. Plain 2D or virgl-3D-without-Venus
/// virtio-gpu genuinely can't back CPU-readable DMA-BUF export; Venus-capable
/// setups (`venus=on,blob=on` on the host) can. Unlike `is_display_gpu_virgl`
/// (kept as-is for its original GUI wgpu-probe-skip use), this queries the
/// kernel's real capset bitmask instead of matching on driver name alone.
pub fn is_display_gpu_venus_capable() -> bool {
    let Some(render_node) = connected_virtio_render_node() else {
        return false;
    };
    let capable = query_venus_capset(&render_node).unwrap_or(false);
    tracing::debug!(
        "Venus capset check on {}: {}",
        render_node.display(),
        capable
    );
    capable
}

/// Compositors whose open render nodes say which GPU they draw on.
const COMPOSITOR_PROCESSES: &[&str] = &[
    "gnome-shell",
    "kwin_wayland",
    "sway",
    "Hyprland",
    "labwc",
    "wayfire",
    "river",
    "niri",
    "cosmic-comp",
    "weston",
];

/// Kernel drivers of the DRM render nodes this user's compositor has open. When the desktop is
/// scanned out through virtio-gpu but the compositor renders on a passed-through GPU (mutter's
/// preferred-primary GPU, for one), the display node alone says nothing about how it renders.
fn compositor_render_drivers() -> Vec<String> {
    let uid = std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m));
    let Ok(uid) = uid else {
        return Vec::new();
    };
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut drivers = Vec::new();
    for proc in procs.filter_map(Result::ok) {
        let dir = proc.path();
        let owned =
            std::fs::metadata(&dir).is_ok_and(|m| std::os::unix::fs::MetadataExt::uid(&m) == uid);
        let is_compositor = std::fs::read_to_string(dir.join("comm"))
            .is_ok_and(|c| COMPOSITOR_PROCESSES.contains(&c.trim()));
        if !owned || !is_compositor {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(dir.join("fd")) else {
            continue;
        };
        for fd in fds.filter_map(Result::ok) {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let Some(node) = target.file_name().map(|n| n.to_string_lossy().to_string()) else {
                continue;
            };
            if !node.starts_with("renderD") || !target.starts_with("/dev/dri") {
                continue;
            }
            if let Some(driver) = driver_name_for_drm_node(Path::new("/sys/class/drm"), &node) {
                drivers.push(driver);
            }
        }
    }
    drivers
}

/// Check whether the desktop compositor actually driving the shared session
/// is rendering through real GPU acceleration, or has fallen back to Mesa's
/// software rasterizer (`kms_swrast`/llvmpipe).
///
/// This is deliberately distinct from `RenderingProbe::check_software_rendering`,
/// which probes *this server process's own* rendering context (relevant to the
/// GUI's wgpu backend) via `glxinfo`. Neither that probe nor `glxinfo` says
/// anything about the compositor's (e.g. Mutter's) own EGL context -- a
/// separate process with its own driver-negotiation path. A software-composited
/// desktop still looks perfectly "healthy" by every existing liveness check
/// (frames keep flowing, just far more slowly), so nothing previously
/// distinguished it from a normal, GPU-accelerated session.
///
/// v1 scope: detects the one concretely-observed, well-evidenced case -- a
/// virtio-gpu display backing without Venus/VirGL acceleration, which forces
/// the compositor onto `kms_swrast`, confirmed live via the compositor's own
/// log output on real hardware during the B60 SR-IOV validation battery
/// (2026-09-20). A real passthrough GPU driver (`xe`, `amdgpu`, `i915`,
/// `nvidia`, ...) being bound is treated as accelerated; Mesa failing to get a
/// hardware EGL context on a real GPU for some other reason is a narrower,
/// harder-to-detect-from-outside case not covered here. A compositor that holds a
/// real GPU's render node open while scanning out through virtio-gpu (H4 in the
/// v1.4.6 GPU matrix) is treated as accelerated too.
///
/// Returns `Some(reason)` when software rendering is detected, `None` when
/// the display appears hardware-accelerated (including when nothing about
/// the display could be resolved at all -- absence of evidence here should
/// not read as a degradation).
/// Whether the machine has a GPU render node (`/dev/dri/renderD*`). A display-only
/// driver (Hyper-V's hyperv_drm, bochs, simpledrm) has none, and a compositor on it
/// renders in software, so a DMA-BUF it hands out isn't a GPU buffer worth importing
/// and may not be CPU-readable.
pub fn has_render_node() -> bool {
    std::fs::read_dir("/dev/dri").is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("renderD"))
    })
}

pub fn compositor_uses_software_rendering() -> Option<String> {
    let render_node = connected_display_render_node()?;
    let node_name = render_node.file_name()?.to_string_lossy().to_string();
    let driver = driver_name_for_drm_node(Path::new("/sys/class/drm"), &node_name)?;
    trace!(
        render_node = %render_node.display(),
        driver = %driver,
        "Checking compositor rendering mode"
    );

    if driver != "virtio-pci" && driver != "virtio-gpu" {
        trace!(
            driver = %driver,
            "Real GPU driver bound to the display -- assuming compositor is hardware-accelerated"
        );
        return None;
    }

    if compositor_render_drivers()
        .iter()
        .any(|d| d != "virtio-pci" && d != "virtio-gpu")
    {
        trace!("Compositor renders on a real GPU and only scans out through virtio-gpu");
        return None;
    }

    if is_display_gpu_venus_capable() {
        trace!(
            "virtio-gpu display is Venus-capable -- compositor should be \
             hardware-accelerated via VirGL/Venus"
        );
        return None;
    }

    Some(format!(
        "Display is backed by virtio-gpu ({}) without Venus/VirGL acceleration \
         -- the desktop compositor almost certainly fell back to Mesa's software \
         rasterizer (kms_swrast), which is severely CPU-bound for the whole \
         session, not just RDP encoding",
        render_node.display()
    ))
}

/// GPU vendor identification
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuVendor {
    /// Intel integrated/discrete
    Intel,
    /// AMD/ATI
    Amd,
    /// NVIDIA
    Nvidia,
    /// VirtIO virtual GPU
    VirtIO,
    /// QXL virtual GPU
    Qxl,
    /// Other/unknown
    Other(String),
}

/// Rendering recommendation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RenderingRecommendation {
    /// Use GPU-accelerated rendering
    UseGpu {
        /// Why GPU is recommended
        reason: String,
    },
    /// Use software rendering
    UseSoftware {
        /// Why software rendering is needed
        reason: String,
    },
    /// Don't attempt GUI
    NoGui {
        /// Why GUI is unavailable
        reason: String,
        /// Suggestion for the user
        suggestion: String,
    },
}

/// Rendering probe
pub struct RenderingProbe;

impl RenderingProbe {
    pub async fn probe() -> RenderingCapabilities {
        info!("Probing rendering capabilities...");

        let display_server = detect_display_server();
        debug!("Display server: {:?}", display_server);

        let virtualization = {
            let v = detect_virtualization();
            if v == VirtualizationType::None {
                None
            } else {
                Some(v)
            }
        };
        debug!("Virtualization: {:?}", virtualization);

        let (gpu_available, gpu_info) = Self::probe_gpu();
        debug!("GPU available: {}, info: {:?}", gpu_available, gpu_info);

        let software_available = Self::check_software_rendering();
        debug!("Software rendering available: {}", software_available);

        let wgpu_supported =
            if display_server.is_some() && !gpu_info.as_ref().is_some_and(|g| g.is_virtual) {
                Self::test_wgpu_compatibility().await
            } else {
                // A virtual display GPU (virtio/QXL/llvmpipe) can't drive wgpu
                // hardware rendering; skip the adapter probe, which otherwise
                // re-initializes a GLES context before failing (slow GUI start on
                // VMs). Go straight to the software recommendation.
                false
            };
        debug!("wgpu supported: {}", wgpu_supported);

        let (recommendation, fallback_reason) = Self::determine_recommendation(
            display_server.as_ref(),
            virtualization.as_ref(),
            gpu_available,
            wgpu_supported,
            software_available,
            gpu_info.as_ref(),
        );

        let service_level = match &recommendation {
            RenderingRecommendation::UseGpu { .. } => ServiceLevel::Full,
            RenderingRecommendation::UseSoftware { .. } => ServiceLevel::Fallback,
            RenderingRecommendation::NoGui { .. } => ServiceLevel::Unavailable,
        };

        info!(
            "Rendering service level: {:?}, recommendation: {:?}",
            service_level, recommendation
        );

        RenderingCapabilities {
            gpu_available,
            gpu_info,
            wgpu_supported,
            software_available,
            virtualization,
            display_server,
            service_level,
            recommendation,
            fallback_reason,
        }
    }

    fn probe_gpu() -> (bool, Option<GpuInfo>) {
        if !Path::new("/dev/dri").exists() {
            debug!("No /dev/dri - no GPU available");
            return (false, None);
        }

        if let Ok(output) = run_command("glxinfo", &["-B"])
            && let Some(info) = Self::parse_glxinfo(&output)
        {
            return (true, Some(info));
        }

        if let Ok(output) = run_command("lspci", &[]) {
            for line in output.lines() {
                if line.contains("VGA") || line.contains("3D") || line.contains("Display") {
                    let vendor = Self::parse_gpu_vendor(line);
                    let is_virtual = line.to_lowercase().contains("virtio")
                        || line.to_lowercase().contains("qxl")
                        || line.to_lowercase().contains("cirrus")
                        || line.to_lowercase().contains("bochs");

                    return (
                        true,
                        Some(GpuInfo {
                            name: line.to_string(),
                            vendor,
                            driver: None,
                            is_virtual,
                        }),
                    );
                }
            }
        }

        // Neither tool is installed, as on NixOS by default (nixos-plasma-280, 2026-11-28), where
        // an unnamed virtio GPU got GPU rendering and the GUI failed at its first shader. The DRM
        // card's kernel driver still says what the GPU is.
        if let Some(info) = Self::gpu_from_drm_driver() {
            return (true, Some(info));
        }

        // /dev/dri exists but can't identify GPU
        (true, None)
    }

    fn gpu_from_drm_driver() -> Option<GpuInfo> {
        let drm_path = Path::new("/sys/class/drm");
        let mut cards: Vec<String> = std::fs::read_dir(drm_path)
            .ok()?
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with("card") && !name.contains('-'))
            .collect();
        cards.sort();
        let driver = cards
            .iter()
            .find_map(|card| driver_name_for_drm_node(drm_path, card))?;
        Some(gpu_info_for_kernel_driver(&driver))
    }

    fn parse_glxinfo(output: &str) -> Option<GpuInfo> {
        let mut name = None;
        let mut vendor = GpuVendor::Other("Unknown".into());
        let mut driver = None;

        for line in output.lines() {
            if line.contains("OpenGL renderer string:") {
                name = line.split(':').nth(1).map(|s| s.trim().to_string());
            }

            if line.contains("OpenGL vendor string:") {
                let vendor_str = line.split(':').nth(1).map(|s| s.trim().to_lowercase());
                vendor = match vendor_str.as_deref() {
                    Some(v) if v.contains("intel") => GpuVendor::Intel,
                    Some(v) if v.contains("amd") || v.contains("ati") => GpuVendor::Amd,
                    Some(v) if v.contains("nvidia") => GpuVendor::Nvidia,
                    Some(v) => GpuVendor::Other(v.to_string()),
                    None => GpuVendor::Other("Unknown".into()),
                };
            }

            if line.contains("OpenGL version string:") {
                driver = line.split(':').nth(1).map(|s| s.trim().to_string());
            }
        }

        let is_virtual = name.as_ref().is_some_and(|n| {
            let n = n.to_lowercase();
            n.contains("llvmpipe")
                || n.contains("softpipe")
                || n.contains("virtio")
                || n.contains("virgl")
                || n.contains("qxl")
                || n.contains("swrast")
        });

        name.map(|name| GpuInfo {
            name,
            vendor,
            driver,
            is_virtual,
        })
    }

    fn parse_gpu_vendor(line: &str) -> GpuVendor {
        let line_lower = line.to_lowercase();
        if line_lower.contains("intel") {
            GpuVendor::Intel
        } else if line_lower.contains("amd")
            || line_lower.contains("ati")
            || line_lower.contains("radeon")
        {
            GpuVendor::Amd
        } else if line_lower.contains("nvidia") {
            GpuVendor::Nvidia
        } else if line_lower.contains("virtio") {
            GpuVendor::VirtIO
        } else if line_lower.contains("qxl") {
            GpuVendor::Qxl
        } else {
            GpuVendor::Other("Unknown".into())
        }
    }

    fn check_software_rendering() -> bool {
        if let Ok(output) = run_command("glxinfo", &["-B"])
            && (output.contains("llvmpipe")
                || output.contains("softpipe")
                || output.contains("swrast"))
        {
            return true;
        }

        if Path::new("/usr/lib/x86_64-linux-gnu/dri").exists()
            || Path::new("/usr/lib64/dri").exists()
            || Path::new("/usr/lib/dri").exists()
        {
            return true;
        }

        // Mesa is almost always present on modern Linux
        true
    }

    async fn test_wgpu_compatibility() -> bool {
        // Lightweight heuristic -- no window created, just adapter availability
        #[cfg(feature = "gui")]
        {
            use std::time::Duration;

            let result = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::task::spawn_blocking(|| {
                    if std::env::var("LIBGL_ALWAYS_SOFTWARE").is_ok() {
                        return true;
                    }

                    let has_dri = Path::new("/dev/dri/card0").exists()
                        || Path::new("/dev/dri/renderD128").exists();

                    if !has_dri {
                        return false;
                    }

                    if let Ok(output) = run_command("lspci", &[]) {
                        let lower = output.to_lowercase();
                        if lower.contains("vga")
                            || lower.contains("3d")
                            || lower.contains("display")
                        {
                            if lower.contains("virtio")
                                || lower.contains("qxl")
                                || lower.contains("cirrus")
                                || lower.contains("bochs")
                            {
                                return false;
                            }
                            return true;
                        }
                    }

                    true
                })
                .await
                .unwrap_or(false)
            })
            .await;

            match result {
                Ok(supported) => supported,
                Err(_) => {
                    warn!("wgpu compatibility check timed out");
                    false
                }
            }
        }

        #[cfg(not(feature = "gui"))]
        {
            false
        }
    }

    fn determine_recommendation(
        display_server: Option<&DisplayServer>,
        virtualization: Option<&VirtualizationType>,
        gpu_available: bool,
        wgpu_supported: bool,
        software_available: bool,
        gpu_info: Option<&GpuInfo>,
    ) -> (RenderingRecommendation, Option<String>) {
        if display_server.is_none() {
            return (
                RenderingRecommendation::NoGui {
                    reason: "No display server available (DISPLAY/WAYLAND_DISPLAY not set)".into(),
                    suggestion: "Run in a graphical session or use CLI: lamco-rdp-server".into(),
                },
                None,
            );
        }

        let is_virtual_gpu = gpu_info.is_some_and(|g| g.is_virtual);

        if let Some(virt) = virtualization
            && (!wgpu_supported || is_virtual_gpu)
        {
            if software_available {
                let reason = format!(
                    "Virtual machine ({:?}) with virtual GPU ({:?})",
                    virt,
                    gpu_info.map_or(&"unknown".to_string(), |g| &g.name)
                );
                return (
                    RenderingRecommendation::UseSoftware {
                        reason: reason.clone(),
                    },
                    Some(reason),
                );
            } else {
                return (
                        RenderingRecommendation::NoGui {
                            reason: format!(
                                "Virtual machine ({virt:?}) without GPU passthrough or software rendering"
                            ),
                            suggestion: "Enable 3D acceleration in VM settings, install mesa-dri-drivers, or use CLI".into(),
                        },
                        None,
                    );
            }
        }

        if gpu_available && wgpu_supported && !is_virtual_gpu {
            return (
                RenderingRecommendation::UseGpu {
                    reason: format!(
                        "Hardware GPU available: {}",
                        gpu_info.map_or("Unknown", |g| g.name.as_str())
                    ),
                },
                None,
            );
        }

        if gpu_available && !wgpu_supported && software_available {
            return (
                RenderingRecommendation::UseSoftware {
                    reason: "GPU available but not compatible with wgpu; using software rendering"
                        .into(),
                },
                Some("GPU present but wgpu incompatible".into()),
            );
        }

        if !gpu_available && software_available {
            return (
                RenderingRecommendation::UseSoftware {
                    reason: "No GPU detected; using software rendering".into(),
                },
                Some("No GPU detected".into()),
            );
        }

        (
            RenderingRecommendation::NoGui {
                reason: "No GPU and no software rendering available".into(),
                suggestion:
                    "Install mesa-dri-drivers for software rendering or use CLI: lamco-rdp-server"
                        .into(),
            },
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drm_virtgpu_getparam_matches_kernel_uapi_layout() {
        // struct drm_virtgpu_getparam { __u64 param; __u64 value; } — two
        // u64s, no padding. A mismatch here means the ioctl call would read
        // or write past the kernel's expected struct bounds.
        assert_eq!(std::mem::size_of::<DrmVirtgpuGetparam>(), 16);
        assert_eq!(std::mem::align_of::<DrmVirtgpuGetparam>(), 8);
    }

    #[test]
    fn venus_capable_check_does_not_panic_without_virtio_gpu() {
        // Dev machines and CI runners have no virtio-gpu render node; this
        // must degrade to `false`, never panic.
        let _ = is_display_gpu_venus_capable();
    }

    #[test]
    fn encoding_gpu_mismatch_check_does_not_panic_on_a_bogus_device() {
        // A nonexistent encoding device (dev machines, CI runners, or a
        // machine with only one GPU) must resolve to "can't tell" (None),
        // never panic and never false-positive a mismatch.
        assert!(encoding_gpu_differs_from_display("/dev/dri/renderD999999").is_none());
    }

    #[test]
    fn physical_device_path_rejects_a_node_with_no_device_symlink() {
        assert!(physical_device_path(Path::new("/dev/dri/renderD999999")).is_none());
    }

    // oracle: reference the Linux kernel's DRM driver names (drivers/gpu/drm/*: virtio_gpu bound
    // through virtio-pci, qxl, bochs, cirrus-qemu, vmwgfx, vboxvideo, hyperv_drm, simpledrm, i915,
    // xe, amdgpu, nouveau)
    #[test]
    fn a_hypervisor_display_driver_is_a_virtual_gpu() {
        for driver in [
            "virtio-pci",
            "virtio_gpu",
            "qxl",
            "bochs-drm",
            "cirrus-qemu",
            "vmwgfx",
            "vboxvideo",
            "hyperv_drm",
            "simpledrm",
        ] {
            assert!(gpu_info_for_kernel_driver(driver).is_virtual, "{driver}");
        }
        assert_eq!(
            gpu_info_for_kernel_driver("virtio-pci").vendor,
            GpuVendor::VirtIO
        );
    }

    #[test]
    fn a_real_gpu_driver_is_not_virtual() {
        for driver in [
            "i915",
            "xe",
            "amdgpu",
            "nouveau",
            "nvidia-drm",
            "some-new-driver",
        ] {
            assert!(!gpu_info_for_kernel_driver(driver).is_virtual, "{driver}");
        }
        assert_eq!(gpu_info_for_kernel_driver("amdgpu").vendor, GpuVendor::Amd);
    }

    #[test]
    fn driver_name_for_drm_node_rejects_a_missing_node() {
        assert!(driver_name_for_drm_node(Path::new("/sys/class/drm"), "renderD999999").is_none());
    }

    #[test]
    fn compositor_software_rendering_check_does_not_panic_when_nothing_resolves() {
        // On a dev machine or CI runner this may legitimately find a real,
        // accelerated display (None) or no connected display at all (also
        // None) -- either way it must never panic, and must never claim
        // software rendering without actually resolving a virtio-gpu display
        // that fails the Venus check.
        let _ = compositor_uses_software_rendering();
    }

    #[test]
    fn compositor_render_drivers_never_panics_and_names_only_bound_drivers() {
        for driver in compositor_render_drivers() {
            assert!(!driver.is_empty());
        }
    }
}
