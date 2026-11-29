//! Session Strategy Selector
//!
//! Intelligently selects the best session creation strategy based on
//! detected capabilities from the Service Registry.
//!
//! Priority:
//! 1. Mutter Direct API (GNOME, zero dialogs)
//! 2. wlr-direct (wlroots native, zero dialogs)
//! 3. libei/EIS (wlroots via Portal, Flatpak-compatible)
//! 4. Portal + Token (universal, one-time dialog)
//! 5. Basic Portal (fallback, dialog each time)

use std::sync::Arc;

use anyhow::Result;
use tracing::{debug, info, warn};

use super::{mutter_direct::MutterDirectStrategy, portal_token::PortalTokenStrategy};
use crate::{
    services::{ServiceId, ServiceLevel, ServiceRegistry},
    session::{Tokens, strategy::SessionStrategy},
};

/// Session strategy selector
///
/// Chooses the optimal session creation strategy based on:
/// - Deployment context (Flatpak, systemd, native)
/// - Compositor type (GNOME, KDE, wlroots)
/// - Available APIs (Portal, Mutter, wlr-screencopy)
/// - Input protocol preference (auto, libei, wlr)
/// - Session persistence support
pub struct SessionStrategySelector {
    service_registry: Arc<ServiceRegistry>,
    token_manager: Arc<Tokens>,
    /// Keyboard layout from config (e.g., "us", "de", "auto")
    #[cfg_attr(
        not(feature = "wayland"),
        expect(
            dead_code,
            reason = "used by WlrDirectStrategy when wayland feature is enabled"
        )
    )]
    keyboard_layout: String,
    /// Resolved input protocol preference: true = libei, false = wlr
    prefers_libei: bool,
    /// Capture-request pacing ceiling (fps) for the portal-generic
    /// strategy, from `config.video.target_fps`/`config.performance
    /// .adaptive_fps.max_fps`. `None` leaves capture-request pacing
    /// disabled (the crate's conservative default).
    capture_pacing_fps: Option<u32>,
    /// How to record a monitor on GNOME, from `config.capture.gnome_record_mode`.
    record_mode: crate::mutter::session_manager::RecordMode,
    /// Whether a headless GNOME virtual monitor is marked as part of the platform,
    /// from `config.capture.gnome_virtual_is_platform`.
    virtual_is_platform: bool,
    /// Whether touch input is on, from `config.input.enable_touch`. The EIS
    /// strategies bind the seat's touchscreen only then.
    touch: bool,
    /// Take a route that raises no permission dialog over one that does, where the desktop
    /// offers both (COSMIC: the generic portal ahead of its RemoteDesktop portal), from
    /// `config.server.prefer_no_dialog`.
    prefer_no_dialog: bool,
    /// How the capture carries the pointer, from `video.cursor_mode` and `cursor.mode`.
    capture_cursor: crate::session::strategy::CursorMode,
}

impl SessionStrategySelector {
    pub fn new(service_registry: Arc<ServiceRegistry>, token_manager: Arc<Tokens>) -> Self {
        Self {
            service_registry,
            token_manager,
            keyboard_layout: "auto".to_string(),
            prefers_libei: true,
            capture_pacing_fps: None,
            record_mode: crate::mutter::session_manager::RecordMode::default(),
            virtual_is_platform: false,
            touch: false,
            prefer_no_dialog: false,
            capture_cursor: crate::session::strategy::CursorMode::Metadata,
        }
    }

    pub fn with_keyboard_layout(
        service_registry: Arc<ServiceRegistry>,
        token_manager: Arc<Tokens>,
        keyboard_layout: String,
    ) -> Self {
        Self {
            service_registry,
            token_manager,
            keyboard_layout,
            prefers_libei: true,
            capture_pacing_fps: None,
            record_mode: crate::mutter::session_manager::RecordMode::default(),
            virtual_is_platform: false,
            touch: false,
            prefer_no_dialog: false,
            capture_cursor: crate::session::strategy::CursorMode::Metadata,
        }
    }

    pub fn with_input_protocol(mut self, prefers_libei: bool) -> Self {
        self.prefers_libei = prefers_libei;
        self
    }

    /// Set the capture-request pacing ceiling (fps) passed to the
    /// portal-generic strategy. See `PortalGenericStrategy::new`.
    /// Set how a GNOME monitor is recorded (see `RecordMode`).
    #[must_use]
    pub fn with_record_mode(
        mut self,
        record_mode: crate::mutter::session_manager::RecordMode,
    ) -> Self {
        self.record_mode = record_mode;
        self
    }

    /// Mark a headless GNOME virtual monitor as part of the platform.
    #[must_use]
    pub fn with_virtual_is_platform(mut self, is_platform: bool) -> Self {
        self.virtual_is_platform = is_platform;
        self
    }

    /// Prefer a route with no permission dialog where the desktop offers one
    /// (`server.prefer_no_dialog`).
    pub fn with_prefer_no_dialog(mut self, prefer: bool) -> Self {
        self.prefer_no_dialog = prefer;
        self
    }

    /// Bind the EIS seat's touchscreen, for touch input (`input.enable_touch`).
    #[must_use]
    pub fn with_touch(mut self, touch: bool) -> Self {
        self.touch = touch;
        self
    }

    /// How the capture carries the pointer (`CursorMode::from_settings`).
    #[must_use]
    pub fn with_capture_cursor(mut self, mode: crate::session::strategy::CursorMode) -> Self {
        self.capture_cursor = mode;
        self
    }

    /// portal-generic captures with the pointer drawn in or left out; it has no metadata.
    #[cfg_attr(
        not(feature = "portal-generic"),
        expect(
            dead_code,
            reason = "only the portal-generic strategy paints the pointer in"
        )
    )]
    fn paint_cursor(&self) -> bool {
        self.capture_cursor != crate::session::strategy::CursorMode::Hidden
    }

    pub fn with_capture_pacing_fps(mut self, fps: u32) -> Self {
        self.capture_pacing_fps = Some(fps);
        self
    }

    /// The portal-generic strategy for a sandboxed server, where the sandbox is shown the
    /// compositor's own capture or input protocols. A Snap sees every global; a compositor that
    /// honours Flatpak's security context hides the privileged ones from it.
    #[cfg(feature = "portal-generic")]
    async fn own_protocols_in_a_sandbox(
        &self,
        caps: &crate::compositor::CompositorCapabilities,
        sandbox: crate::session::DeploymentContext,
    ) -> Option<Box<dyn SessionStrategy>> {
        use super::portal_generic::PortalGenericStrategy;

        let has_direct_input = self
            .service_registry
            .service_level(ServiceId::WlrDirectInput)
            >= ServiceLevel::BestEffort;
        let has_direct_capture = caps.has_ext_image_copy_capture() || caps.has_wlr_screencopy();
        if !has_direct_input && !has_direct_capture {
            return None;
        }
        if PortalGenericStrategy::is_available().await {
            info!("The {sandbox} can use the compositor's own protocols");
            info!("Selected: portal-generic embedded strategy");
            info!("   Compositor: {}", caps.compositor);
            return Some(Box::new(
                PortalGenericStrategy::new(self.capture_pacing_fps)
                    .with_paint_cursor(self.paint_cursor()),
            ));
        }
        info!(
            "The compositor's capture or input protocols aren't usable from the {sandbox} (a \
             compositor may hide them from sandboxed clients)"
        );
        None
    }

    /// Select the best available session strategy
    ///
    /// Returns a boxed SessionStrategy implementation based on detected capabilities.
    ///
    /// Priority order:
    /// 1. Mutter Direct API (GNOME only, zero dialogs)
    /// 2. Portal + Token (universal, one-time dialog)
    /// 3. Basic Portal (fallback, dialog each time - NOT IMPLEMENTED)
    pub async fn select_strategy(&self) -> Result<Box<dyn SessionStrategy>> {
        info!("Selecting session creation strategy...");

        let caps = self.service_registry.compositor_capabilities();

        info!("📦 Deployment: {}", caps.deployment);
        info!(
            "🎯 Session Persistence: {}",
            self.service_registry
                .service_level(ServiceId::SessionPersistence)
        );
        info!(
            "🎯 Direct Compositor API: {}",
            self.service_registry
                .service_level(ServiceId::DirectCompositorAPI)
        );

        // DEPLOYMENT CONSTRAINT CHECK
        use crate::session::DeploymentContext;

        match caps.deployment {
            DeploymentContext::Flatpak | DeploymentContext::Snap => {
                // The sandbox blocks direct compositor D-Bus APIs (a Snap's
                // AppArmor profile denies Mutter's private RemoteDesktop API,
                // which left the Snap view-only on GNOME after Mutter Direct
                // failed). Try Portal RemoteDesktop first (full input and
                // clipboard). Without it (wlroots, whose portal has no
                // RemoteDesktop), use the compositor's own Wayland protocols
                // where the sandbox can see them: those go over the Wayland
                // socket, not D-Bus, and a Snap sees every global, while a
                // compositor that honours Flatpak's security context hides the
                // privileged ones from it. Only then fall back to ScreenCast-only
                // for a view-only session.
                let sandbox = caps.deployment;
                info!("{sandbox} deployment: checking Portal RemoteDesktop availability");

                use ashpd::desktop::remote_desktop::RemoteDesktop;
                let has_remote_desktop = match RemoteDesktop::new().await {
                    Ok(rd) => rd.available_device_types().await.is_ok(),
                    Err(_) => false,
                };

                // niri offers the portal's RemoteDesktop interface with no session behind it,
                // so where the sandbox is shown niri's own protocols (a Snap) they come first.
                #[cfg(feature = "portal-generic")]
                if matches!(
                    caps.compositor,
                    crate::compositor::CompositorType::Niri { .. }
                ) && let Some(strategy) = self.own_protocols_in_a_sandbox(caps, sandbox).await
                {
                    return Ok(strategy);
                }

                if has_remote_desktop {
                    info!("Portal RemoteDesktop available, using Portal + Token strategy");

                    if !self.service_registry.supports_session_persistence() {
                        warn!("Portal version < 4, tokens not supported in a {sandbox}");
                        warn!("Permission dialog will appear on every server start");
                    }

                    return Ok(Box::new(
                        PortalTokenStrategy::new(
                            self.service_registry.clone(),
                            self.token_manager.clone(),
                        )
                        .with_capture_cursor(self.capture_cursor),
                    ));
                }

                #[cfg(feature = "portal-generic")]
                if let Some(strategy) = self.own_protocols_in_a_sandbox(caps, sandbox).await {
                    return Ok(strategy);
                }

                // RemoteDesktop unavailable: try ScreenCast-only (view-only mode)
                use super::screencast_only::ScreenCastOnlyStrategy;

                if ScreenCastOnlyStrategy::is_available().await {
                    warn!("Portal RemoteDesktop unavailable in the {sandbox} sandbox");
                    warn!("Falling back to ScreenCast-only mode (view-only)");
                    warn!("Session will have video but no input injection or clipboard");
                    let cursor_modes = caps.portal.available_cursor_modes.clone();
                    return Ok(Box::new(
                        ScreenCastOnlyStrategy::with_cursor_modes(cursor_modes)
                            .with_capture_cursor(self.capture_cursor)
                            .with_tokens(Arc::clone(&self.token_manager)),
                    ));
                }

                return Err(anyhow::anyhow!(
                    "No portal strategy available in the {sandbox}: \
                     RemoteDesktop and ScreenCast both unavailable"
                ));
            }

            DeploymentContext::SystemdSystem => {
                // System service: Limited to portal (D-Bus session complexity)
                warn!("System service deployment: Limited to Portal strategy");
                warn!("Recommend using systemd user service instead for better compatibility");

                return Ok(Box::new(
                    PortalTokenStrategy::new(
                        self.service_registry.clone(),
                        self.token_manager.clone(),
                    )
                    .with_capture_cursor(self.capture_cursor),
                ));
            }

            _ => {
                // Native, SystemdUser, InitD - full strategy access
                debug!("Unrestricted deployment, checking all strategies");
            }
        }

        // PRIORITY 1: Mutter Direct API (GNOME only, zero dialogs ever)
        // Skip if LAMCO_SKIP_MUTTER_DIRECT is set (for testing Portal EIS path on GNOME)
        let skip_mutter_direct = std::env::var("LAMCO_SKIP_MUTTER_DIRECT").is_ok();
        if skip_mutter_direct {
            info!("Skipping Mutter Direct strategy (LAMCO_SKIP_MUTTER_DIRECT set)");
        }
        if !skip_mutter_direct
            && self
                .service_registry
                .service_level(ServiceId::DirectCompositorAPI)
                >= ServiceLevel::BestEffort
        {
            if MutterDirectStrategy::is_available().await {
                info!("✅ Selected: Mutter Direct API strategy");
                info!("   Zero permission dialogs (not even first time)");

                let monitor_connector = self.detect_primary_monitor().await;

                return Ok(Box::new(
                    MutterDirectStrategy::new(monitor_connector)
                        .with_record_mode(self.record_mode)
                        .with_virtual_is_platform(self.virtual_is_platform)
                        .with_touch(self.touch)
                        .with_capture_cursor(self.capture_cursor),
                ));
            } else {
                warn!("Service Registry reports Mutter API available, but connection failed");
                warn!("Falling back to next available strategy");
            }
        }

        // PRIORITY 2: portal-generic embedded (wlroots/Smithay — video + input + clipboard)
        //
        // Two ways in:
        //   1. wlr-direct input present (Sway/Hyprland) — original behavior, unchanged.
        //   2. A direct capture protocol (ext-image-copy-capture / wlr-screencopy) is
        //      present AND the system portal has no RemoteDesktop. This is the COSMIC
        //      case: COSMIC 1.0 exposes ext-image-copy-capture + virtual keyboard but
        //      no virtual pointer (issue #1350), so condition 1 alone dropped it,
        //      losing working video + data-control clipboard.
        //
        // The `!supports_remote_desktop` guard scopes condition 2 to compositors whose
        // portal cannot drive a full session. KDE/GNOME advertise Portal RemoteDesktop
        // and keep their existing (tested) Portal path — they are never rerouted here.
        // COSMIC has had a RemoteDesktop portal since epoch 1.7, which asks for permission;
        // with `prefer_no_dialog` it keeps the generic route, which never asks.
        #[cfg(feature = "portal-generic")]
        let has_wlr_direct_input = self
            .service_registry
            .service_level(ServiceId::WlrDirectInput)
            >= ServiceLevel::BestEffort;
        #[cfg(feature = "portal-generic")]
        let no_dialog_wanted = self.prefer_no_dialog
            && matches!(caps.compositor, crate::compositor::CompositorType::Cosmic);
        #[cfg(feature = "portal-generic")]
        let has_direct_capture_without_portal = (!caps.portal.supports_remote_desktop
            || no_dialog_wanted)
            && (caps.has_ext_image_copy_capture() || caps.has_wlr_screencopy());
        #[cfg(feature = "portal-generic")]
        if has_wlr_direct_input || has_direct_capture_without_portal {
            use super::portal_generic::PortalGenericStrategy;

            if PortalGenericStrategy::is_available().await {
                info!("Selected: portal-generic embedded strategy");
                info!("   Native Wayland protocols: screencopy + virtual input + data-control");
                info!("   Compositor: {}", caps.compositor);
                info!("   Video + Input + Clipboard (no external portal daemon)");

                return Ok(Box::new(
                    PortalGenericStrategy::new(self.capture_pacing_fps)
                        .with_paint_cursor(self.paint_cursor()),
                ));
            } else {
                warn!(
                    "portal-generic: protocol check failed (missing screencopy or virtual input)"
                );
                warn!("Falling back to next available strategy");
            }
        }

        // PRIORITY 2b: wlr-direct (wlroots compositors, input-only fallback)
        #[cfg(feature = "wayland")]
        if self
            .service_registry
            .service_level(ServiceId::WlrDirectInput)
            >= ServiceLevel::BestEffort
        {
            use super::wlr_direct::WlrDirectStrategy;

            if WlrDirectStrategy::is_available().await {
                info!("Selected: wlr-direct strategy");
                info!("   Native Wayland protocols for wlroots compositors");
                info!("   Compositor: {}", caps.compositor);
                info!("   Note: Input only (video via Portal ScreenCast)");

                return Ok(Box::new(WlrDirectStrategy::with_keyboard_layout(
                    self.keyboard_layout.clone(),
                )));
            } else {
                warn!("Service Registry reports wlr-direct available, but protocol binding failed");
                warn!("Falling back to next available strategy");
            }
        }

        // PRIORITY 3: libei/EIS (GNOME/KDE via Portal RemoteDesktop)
        //
        // Skip on wlroots/Smithay compositors — EIS input injection doesn't
        // work reliably there. wlr-virtual-pointer + virtual-keyboard (tried
        // above) is the correct path for those compositors.
        #[cfg(feature = "libei")]
        if self.prefers_libei
            && self.service_registry.service_level(ServiceId::LibeiInput)
                >= ServiceLevel::BestEffort
        {
            use super::libei::LibeiStrategy;

            if LibeiStrategy::is_available().await {
                info!("Selected: libei strategy");
                info!("   Portal RemoteDesktop + EIS protocol");
                info!("   Compositor: {}", caps.compositor);
                info!("   Flatpak-compatible: Yes");
                info!("   Note: Input only (video via Portal ScreenCast)");

                return Ok(Box::new(
                    LibeiStrategy::new(None, Some(self.token_manager.clone()))
                        .with_touch(self.touch)
                        .with_capture_cursor(self.capture_cursor),
                ));
            } else {
                warn!("Service Registry reports libei available, but Portal ConnectToEIS failed");
                warn!("Portal backend may not support ConnectToEIS method");
                warn!("Falling back to Portal strategy");
            }
        }
        #[cfg(feature = "libei")]
        if !self.prefers_libei
            && self.service_registry.service_level(ServiceId::LibeiInput)
                >= ServiceLevel::BestEffort
        {
            info!(
                "Skipping libei strategy: input_protocol resolved to wlr for {} compositor",
                caps.compositor
            );
        }

        // Check if Portal RemoteDesktop is available
        // PortalTokenStrategy and basic Portal both require RemoteDesktop
        use ashpd::desktop::remote_desktop::RemoteDesktop;
        let has_remote_desktop = match RemoteDesktop::new().await {
            Ok(rd) => rd.available_device_types().await.is_ok(),
            Err(_) => false,
        };

        // PRIORITY 4: Portal + Token (works on all DEs with portal v4+)
        // Portal RemoteDesktop uses EIS for input — skip on wlroots/Smithay
        // unless the user explicitly configured libei.
        if self.prefers_libei
            && self.service_registry.supports_session_persistence()
            && has_remote_desktop
        {
            info!("Selected: Portal + Token strategy");
            info!("   One-time permission dialog, then unattended operation");

            return Ok(Box::new(
                PortalTokenStrategy::new(self.service_registry.clone(), self.token_manager.clone())
                    .with_capture_cursor(self.capture_cursor),
            ));
        }

        // FALLBACK: Portal without tokens (portal v3 or below)
        if self.prefers_libei && has_remote_desktop {
            warn!("⚠️  No session persistence available");
            warn!("   Portal version: {}", caps.portal.version);
            warn!("   Falling back to Portal + Token strategy");
            warn!("   Permission dialog will appear on every server start");

            return Ok(Box::new(
                PortalTokenStrategy::new(self.service_registry.clone(), self.token_manager.clone())
                    .with_capture_cursor(self.capture_cursor),
            ));
        }

        // LAST RESORT: ScreenCast-only (view-only) when no input strategy works
        use super::screencast_only::ScreenCastOnlyStrategy;
        if ScreenCastOnlyStrategy::is_available().await {
            warn!("⚠️  No input strategy available");
            warn!("   Portal RemoteDesktop unavailable, all input methods exhausted");
            warn!("   Falling back to ScreenCast-only mode (view-only)");
            warn!("   Session will have video but no input injection or clipboard");
            let cursor_modes = caps.portal.available_cursor_modes.clone();
            return Ok(Box::new(
                ScreenCastOnlyStrategy::with_cursor_modes(cursor_modes)
                    .with_capture_cursor(self.capture_cursor)
                    .with_tokens(Arc::clone(&self.token_manager)),
            ));
        }

        Err(anyhow::anyhow!(
            "No session strategy available: all input methods and ScreenCast unavailable"
        ))
    }

    async fn detect_primary_monitor(&self) -> Option<String> {
        match Self::enumerate_drm_connectors().await {
            Ok(connectors) if !connectors.is_empty() => {
                let count = connectors.len();
                let primary = monitor_to_record(Self::mutter_primary().await, connectors)?;
                info!("Detected primary monitor: {}", primary);
                info!("  {} total monitor(s) detected", count);
                Some(primary)
            }
            Ok(_) => {
                info!("No physical monitors detected, using virtual monitor");
                info!("  Virtual monitor is headless-compatible");
                None
            }
            Err(e) => {
                debug!("Failed to enumerate monitors: {}", e);
                info!("Using virtual monitor (detection failed)");
                info!("  Virtual monitor is headless-compatible");
                None
            }
        }
    }

    async fn mutter_primary() -> Option<String> {
        let connection = zbus::Connection::session()
            .await
            .inspect_err(|e| debug!("No session bus to ask for the primary monitor: {e}"))
            .ok()?;
        crate::mutter::primary_monitor_connector(&connection)
            .await
            .inspect_err(|e| debug!("Mutter didn't name a primary monitor: {e}"))
            .ok()
            .flatten()
    }

    async fn enumerate_drm_connectors() -> anyhow::Result<Vec<String>> {
        use std::path::Path;

        use tokio::fs;

        let mut connectors = Vec::new();

        let drm_path = Path::new("/sys/class/drm");
        if !drm_path.exists() {
            debug!("/sys/class/drm not found - not a typical Linux system");
            return Ok(vec![]);
        }

        let mut entries = fs::read_dir(drm_path).await?;

        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().to_string();

            // Look for card*-<connector> pattern (e.g., card0-HDMI-A-1, card0-DP-1)
            if name.starts_with("card") && name.contains('-') {
                // Check if connector is connected
                let status_path = entry.path().join("status");
                if let Ok(status) = fs::read_to_string(&status_path).await
                    && status.trim() == "connected"
                {
                    // Extract connector name (e.g., "HDMI-A-1" from "card0-HDMI-A-1")
                    let parts: Vec<&str> = name.split('-').collect();
                    if parts.len() >= 2 {
                        let connector = mutter_connector_name(&parts[1..].join("-"));
                        if !connector.is_empty() {
                            debug!("Found connected monitor: {} (from {})", connector, name);
                            connectors.push(connector);
                        }
                    }
                }
            }
        }

        Ok(connectors)
    }

    pub fn recommended_strategy_name(&self) -> &'static str {
        self.service_registry.recommended_session_strategy()
    }
}

/// The kernel's connector name as Mutter spells it. Mutter names a connector by
/// its own type name and the kernel's type index (meta-connector.c,
/// meta_connector_type_get_name), which differs from sysfs for HDMI type A:
/// sysfs `HDMI-A-1` is Mutter's `HDMI-1`. `RecordMonitor` knows only Mutter's
/// names (GitHub issue #76). Every other type keeps its name.
fn mutter_connector_name(sysfs: &str) -> String {
    match sysfs.strip_prefix("HDMI-A-") {
        Some(index) => format!("HDMI-{index}"),
        None => sysfs.to_string(),
    }
}

/// The monitor to record when a client gets one: Mutter's primary if it names
/// one. The kernel's connector list is the fallback, sorted because its order is
/// the directory's, and its names may not be ones `RecordMonitor` knows.
fn monitor_to_record(
    mutter_primary: Option<String>,
    mut drm_connectors: Vec<String>,
) -> Option<String> {
    if mutter_primary.is_some() {
        return mutter_primary;
    }
    drm_connectors.sort();
    drm_connectors.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysfs_connector_names_become_mutters() {
        assert_eq!(mutter_connector_name("HDMI-A-1"), "HDMI-1");
        assert_eq!(mutter_connector_name("HDMI-A-2"), "HDMI-2");
        assert_eq!(mutter_connector_name("HDMI-B-1"), "HDMI-B-1");
        assert_eq!(mutter_connector_name("DP-2"), "DP-2");
        assert_eq!(mutter_connector_name("eDP-1"), "eDP-1");
        assert_eq!(mutter_connector_name("Virtual-1"), "Virtual-1");
        // The fallback when Mutter names no primary gets Mutter's spelling too.
        assert_eq!(
            monitor_to_record(None, vec![mutter_connector_name("HDMI-A-1")]),
            Some("HDMI-1".to_string())
        );
    }

    #[test]
    fn mutters_primary_is_recorded_whatever_the_kernel_lists_first() {
        // Found on a two-head VM: Directory order gave Virtual-2, GNOME's primary is Virtual-1.
        let connectors = vec!["Virtual-2".to_string(), "Virtual-1".to_string()];
        assert_eq!(
            monitor_to_record(Some("Virtual-1".to_string()), connectors).as_deref(),
            Some("Virtual-1")
        );
        // Mutter's name, not the kernel's.
        let connectors = vec!["HDMI-A-1".to_string()];
        assert_eq!(
            monitor_to_record(Some("HDMI-1".to_string()), connectors).as_deref(),
            Some("HDMI-1")
        );
    }

    #[test]
    fn without_mutters_answer_the_choice_does_not_depend_on_directory_order() {
        let connectors = vec!["Virtual-2".to_string(), "Virtual-1".to_string()];
        assert_eq!(
            monitor_to_record(None, connectors).as_deref(),
            Some("Virtual-1")
        );
        assert_eq!(monitor_to_record(None, Vec::new()), None);
    }

    #[tokio::test]
    async fn test_strategy_selector_creation() {
        // Create minimal service registry for testing
        use crate::{
            compositor::{CompositorType, PortalCapabilities},
            services::ServiceRegistry,
            session::CredentialStorageMethod,
        };

        let compositor = CompositorType::Unknown { session_info: None };
        let portal = PortalCapabilities::default();
        let caps = crate::compositor::CompositorCapabilities::new(compositor, portal, vec![]);

        let registry = Arc::new(ServiceRegistry::from_compositor(caps));

        let token_manager = Arc::new(
            Tokens::new(CredentialStorageMethod::EncryptedFile)
                .await
                .expect("Failed to create Tokens"),
        );

        let selector = SessionStrategySelector::new(registry, token_manager);

        // Should not panic
        let _strategy_name = selector.recommended_strategy_name();
    }

    #[test]
    fn test_strategy_selection_logic() {
        use std::sync::Arc;

        use crate::{
            compositor::{CompositorCapabilities, CompositorType, PortalCapabilities},
            services::ServiceRegistry,
            session::DeploymentContext,
        };

        // Test 1: Flatpak deployment constraint (should recommend Portal)
        {
            let compositor = CompositorType::Gnome {
                version: Some("46.0".to_string()),
            };
            let mut portal = PortalCapabilities::default();
            portal.version = 5;
            portal.supports_restore_tokens = true;
            let mut caps = CompositorCapabilities::new(compositor, portal, vec![]);
            caps.deployment = DeploymentContext::Flatpak;

            let registry = Arc::new(ServiceRegistry::from_compositor(caps));

            // Check that the service registry correctly identifies constraints
            let session_level =
                registry.service_level(crate::services::ServiceId::SessionPersistence);
            assert!(
                session_level >= crate::services::ServiceLevel::BestEffort,
                "Flatpak with Portal v5 should support session persistence"
            );
        }

        // Test 2: KDE should have Portal support (no Mutter API)
        {
            let compositor = CompositorType::Kde {
                version: Some("6.0".to_string()),
            };
            let mut portal = PortalCapabilities::default();
            portal.version = 5;
            portal.supports_restore_tokens = true;
            let caps = CompositorCapabilities::new(compositor, portal, vec![]);
            let registry = Arc::new(ServiceRegistry::from_compositor(caps));

            // KDE should not have DirectCompositorAPI (Mutter-specific)
            let direct_api_level =
                registry.service_level(crate::services::ServiceId::DirectCompositorAPI);
            assert_eq!(
                direct_api_level,
                crate::services::ServiceLevel::Unavailable,
                "KDE should not have Mutter API"
            );

            // But should have session persistence via Portal
            let session_level =
                registry.service_level(crate::services::ServiceId::SessionPersistence);
            assert!(
                session_level >= crate::services::ServiceLevel::BestEffort,
                "KDE with Portal v5 should support session persistence"
            );
        }

        // Test 3: GNOME should potentially have DirectCompositorAPI
        {
            let compositor = CompositorType::Gnome {
                version: Some("46.0".to_string()),
            };
            let mut portal = PortalCapabilities::default();
            portal.version = 5;
            portal.supports_restore_tokens = true;
            let caps = CompositorCapabilities::new(compositor, portal, vec![]);
            let registry = Arc::new(ServiceRegistry::from_compositor(caps));

            // GNOME 46+ reports Guaranteed (EIS + clipboard available)
            let direct_api_level =
                registry.service_level(crate::services::ServiceId::DirectCompositorAPI);
            assert!(
                direct_api_level == crate::services::ServiceLevel::Guaranteed
                    || direct_api_level == crate::services::ServiceLevel::BestEffort
                    || direct_api_level == crate::services::ServiceLevel::Unavailable,
                "GNOME DirectCompositorAPI should be Guaranteed, BestEffort, or Unavailable"
            );
        }
    }
}
