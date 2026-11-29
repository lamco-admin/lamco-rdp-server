//! Display capability probe
//!
//! Detects compositor and portal capabilities for screen capture.

use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::capabilities::state::ServiceLevel;

/// Display capabilities
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayCapabilities {
    /// Compositor information
    pub compositor: CompositorInfo,
    /// Portal information
    pub portal: PortalInfo,
    /// Platform quirks that apply
    pub quirks: Vec<String>,
    /// Overall service level
    pub service_level: ServiceLevel,
    /// Reason for degradation (if applicable)
    pub degradation_reason: Option<String>,
    /// Reason for unavailability (if applicable)
    pub unavailable_reason: Option<String>,
}

/// Compositor information
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompositorInfo {
    /// Compositor name (e.g., "GNOME Shell", "KWin", "Sway")
    pub name: String,
    /// Version if available
    pub version: Option<String>,
    /// Compositor type
    pub compositor_type: String,
}

/// XDG Desktop Portal information
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PortalInfo {
    /// Portal version
    pub version: u32,
    /// Supports ScreenCast interface
    pub supports_screencast: bool,
    /// Supports RemoteDesktop interface
    pub supports_remote_desktop: bool,
    /// Supports clipboard in RemoteDesktop (v4+)
    pub supports_clipboard: bool,
    /// Supports restore tokens for session persistence (v4+)
    pub supports_restore_tokens: bool,
}

/// Display probe
pub struct DisplayProbe;

impl DisplayProbe {
    pub async fn probe() -> DisplayCapabilities {
        info!("Probing display capabilities...");

        let compositor = Self::detect_compositor();
        let portal = Self::probe_portal().await;
        let quirks = Self::detect_quirks(&compositor);
        // The compositor's own capture protocols, where this process can see them: the native
        // install on wlroots, niri and COSMIC captures through these, and so does a Flatpak or Snap
        // whose compositor doesn't hide them from the sandbox.
        let direct_capture = Self::direct_capture_visible();

        let (service_level, degradation_reason, unavailable_reason) =
            Self::determine_service_level(&portal, &quirks, direct_capture);

        debug!(
            "Display probe: compositor={}, portal_v{}, service_level={:?}",
            compositor.name, portal.version, service_level
        );

        DisplayCapabilities {
            compositor,
            portal,
            quirks,
            service_level,
            degradation_reason,
            unavailable_reason,
        }
    }

    fn detect_compositor() -> CompositorInfo {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();

        let (name, compositor_type) = if desktop.to_lowercase().contains("gnome") {
            ("GNOME Shell".into(), "mutter".into())
        } else if desktop.to_lowercase().contains("kde")
            || desktop.to_lowercase().contains("plasma")
        {
            ("KDE Plasma".into(), "kwin".into())
        } else if desktop.to_lowercase().contains("sway") {
            ("Sway".into(), "wlroots".into())
        } else if desktop.to_lowercase().contains("hyprland") {
            ("Hyprland".into(), "wlroots".into())
        } else if desktop.to_lowercase().contains("wlroots") {
            ("wlroots-based".into(), "wlroots".into())
        } else if session_type == "wayland" {
            ("Unknown Wayland".into(), "unknown".into())
        } else if session_type == "x11" {
            ("X11".into(), "x11".into())
        } else {
            ("Unknown".into(), "unknown".into())
        };

        CompositorInfo {
            name,
            version: None, // Would need D-Bus queries for version
            compositor_type,
        }
    }

    async fn probe_portal() -> PortalInfo {
        let connection = match zbus::Connection::session().await {
            Ok(connection) => connection,
            Err(e) => {
                debug!("Session bus unreachable ({e}); judging the portal from the environment");
                return Self::probe_portal_from_environment();
            }
        };

        // A portal without RemoteDesktop (xdg-desktop-portal-wlr and -hyprland have none) still
        // has ScreenCast, so each is asked for on its own. The bus answering at all is what
        // separates "no such interface" from "can't tell".
        let remote_desktop =
            Self::interface_version(&connection, "org.freedesktop.portal.RemoteDesktop").await;
        let screencast =
            Self::interface_version(&connection, "org.freedesktop.portal.ScreenCast").await;
        debug!(
            "Portal interfaces from D-Bus: RemoteDesktop {remote_desktop:?}, ScreenCast {screencast:?}"
        );

        match (remote_desktop, screencast) {
            (Some(version), screencast) => PortalInfo {
                version,
                supports_screencast: screencast.is_some(),
                supports_remote_desktop: true,
                // Version 2+ supports clipboard, 4+ restore tokens.
                supports_clipboard: version >= 2,
                supports_restore_tokens: version >= 4,
            },
            (None, Some(version)) => PortalInfo {
                version,
                supports_screencast: true,
                supports_remote_desktop: false,
                supports_clipboard: false,
                supports_restore_tokens: version >= 4,
            },
            (None, None) => PortalInfo {
                version: 0,
                supports_screencast: false,
                supports_remote_desktop: false,
                supports_clipboard: false,
                supports_restore_tokens: false,
            },
        }
    }

    /// The `version` property of a portal interface, or None when the portal doesn't offer it.
    async fn interface_version(connection: &zbus::Connection, interface: &str) -> Option<u32> {
        let message = connection
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(interface, "version"),
            )
            .await
            .ok()?;
        message
            .body()
            .deserialize::<zbus::OwnedVariant>()
            .ok()?
            .try_into()
            .ok()
    }

    /// Whether ext-image-copy-capture or wlr-screencopy is among the globals this process sees.
    fn direct_capture_visible() -> bool {
        crate::compositor::visible_wayland_globals()
            .iter()
            .any(|g| {
                g.interface == "ext_image_copy_capture_manager_v1"
                    || g.interface == "zwlr_screencopy_manager_v1"
            })
    }

    fn probe_portal_from_environment() -> PortalInfo {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase();

        // Reached only when the session bus can't be reached. A Flatpak reaches every portal over
        // that bus, so it then has none: guessing a modern portal here reported one on hosts whose
        // xdg-dbus-proxy turned the sandbox away (Ubuntu 24.04 with 1.4.6's first zbus 6 build).
        let is_flatpak =
            std::env::var("FLATPAK_ID").is_ok() || std::path::Path::new("/.flatpak-info").exists();
        if is_flatpak {
            debug!("Flatpak without a session bus: no portal is reachable");
            return PortalInfo {
                version: 0,
                supports_screencast: false,
                supports_remote_desktop: false,
                supports_clipboard: false,
                supports_restore_tokens: false,
            };
        }

        // GNOME 44+ and KDE 5.27+ have portal v4 with clipboard support
        let (version, supports_clipboard, supports_restore_tokens) = if desktop.contains("gnome") {
            // Modern GNOME likely has v4+
            (4, true, true)
        } else if desktop.contains("kde") || desktop.contains("plasma") {
            // Modern KDE likely has v4+
            (4, true, true)
        } else if desktop.is_empty() {
            // Unknown desktop but we're in a graphical session
            // Try optimistic approach - assume Portal v2 with clipboard
            debug!("Unknown desktop environment, assuming Portal v2 with clipboard");
            (2, true, false)
        } else {
            // Assume older portal for other desktops
            (1, false, false)
        };

        // Check for RHEL 9 which has portal quirks
        let is_rhel9 = Self::is_rhel9();
        let (version, supports_clipboard) = if is_rhel9 {
            // RHEL 9 has portal v1 without clipboard
            (1, false)
        } else {
            (version, supports_clipboard)
        };

        PortalInfo {
            version,
            supports_screencast: true, // Assume available if session is graphical
            supports_remote_desktop: true,
            supports_clipboard,
            supports_restore_tokens,
        }
    }

    fn is_rhel9() -> bool {
        if let Ok(release) = std::fs::read_to_string("/etc/os-release") {
            let release_lower = release.to_lowercase();
            if (release_lower.contains("rhel") || release_lower.contains("red hat"))
                && release_lower.contains("9.")
            {
                return true;
            }
            // Also check for RHEL 9 clones
            if (release_lower.contains("rocky") || release_lower.contains("alma"))
                && release_lower.contains("9.")
            {
                return true;
            }
        }
        false
    }

    fn detect_quirks(compositor: &CompositorInfo) -> Vec<String> {
        let mut quirks = Vec::new();

        if Self::is_rhel9() {
            quirks.push("rhel9_portal_v1".into());
            quirks.push("no_clipboard".into());
        }

        match compositor.compositor_type.as_str() {
            "mutter" => {
                // GNOME/Mutter specific quirks would go here
            }
            "kwin" => {
                // KDE/KWin specific quirks would go here
            }
            "wlroots" => {
                quirks.push("wlr_screencopy".into());
            }
            _ => {}
        }

        quirks
    }

    fn determine_service_level(
        portal: &PortalInfo,
        quirks: &[String],
        direct_capture: bool,
    ) -> (ServiceLevel, Option<String>, Option<String>) {
        // The compositor's own capture protocol serves the screen without any portal
        // (portal-generic on wlroots, niri and COSMIC).
        if direct_capture && !portal.supports_remote_desktop {
            return (ServiceLevel::Full, None, None);
        }

        if !portal.supports_screencast {
            return (
                ServiceLevel::Unavailable,
                None,
                Some(
                    "Neither the ScreenCast portal nor a capture protocol \
                     (ext-image-copy-capture, wlr-screencopy) is available"
                        .into(),
                ),
            );
        }

        if !portal.supports_remote_desktop {
            return (
                ServiceLevel::Degraded,
                Some("RemoteDesktop portal not available: the screen is shared view-only".into()),
                None,
            );
        }

        if quirks.contains(&"no_clipboard".to_string()) {
            return (
                ServiceLevel::Degraded,
                Some("Clipboard not available (Portal v1)".into()),
                None,
            );
        }

        if !portal.supports_clipboard {
            return (
                ServiceLevel::Degraded,
                Some("Clipboard requires Portal v4+".into()),
                None,
            );
        }

        (ServiceLevel::Full, None, None)
    }
}
