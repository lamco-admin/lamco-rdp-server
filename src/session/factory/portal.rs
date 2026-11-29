//! Portal-based Session Factory
//!
//! Implements SessionFactory using XDG Portals for session creation.
//! Handles all quirks related to Portal-based session strategies.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tracing::{debug, info, trace, warn};

use super::{
    SessionFactory, SessionFactoryCapabilities,
    quirks::{InitQuirk, InitQuirkRegistry, SessionStrategyType},
    state::SessionCreationFailure,
};
use crate::{
    portal::PortalManager,
    services::{ServiceId, ServiceRegistry},
    session::{
        DeploymentContext, Tokens,
        strategies::PortalSessionHandleImpl,
        strategy::{SessionHandle, SessionType, StreamInfo},
    },
};

/// Portal-based session factory
///
/// Creates sessions using XDG Portals with proper quirk handling for
/// different deployment contexts (Flatpak, native, systemd).
pub struct PortalSessionFactory {
    /// Service registry for capability queries
    registry: Arc<ServiceRegistry>,

    /// Token manager for persistence
    token_manager: Arc<Tokens>,

    /// Quirks that apply to this deployment/compositor combination
    quirks: Vec<InitQuirk>,

    /// Maximum retry attempts
    #[expect(
        dead_code,
        reason = "configurable retry limit for portal session creation"
    )]
    max_retries: u32,

    /// How the capture carries the pointer.
    capture_cursor: crate::session::strategy::CursorMode,
}

impl PortalSessionFactory {
    /// How the capture carries the pointer (`CursorMode::from_settings`).
    pub fn set_capture_cursor(&mut self, mode: crate::session::strategy::CursorMode) {
        self.capture_cursor = mode;
    }
    pub fn new(registry: Arc<ServiceRegistry>, token_manager: Arc<Tokens>) -> Self {
        let caps = registry.compositor_capabilities();
        let quirks = InitQuirkRegistry::quirks_for(
            caps.deployment,
            &caps.compositor,
            SessionStrategyType::PortalToken,
        );

        info!(
            "PortalSessionFactory created with {} quirks: {:?}",
            quirks.len(),
            quirks
                .iter()
                .map(super::quirks::InitQuirk::name)
                .collect::<Vec<_>>()
        );

        Self {
            registry,
            token_manager,
            quirks,
            max_retries: 2,
            capture_cursor: crate::session::strategy::CursorMode::Metadata,
        }
    }

    fn expects_persistence_rejection(&self) -> bool {
        false // Persistence rejection is handled gracefully in error recovery
    }

    /// Asks again whenever the dialog goes unanswered. The retry without
    /// persistence needs this as much as the first attempt: GNOME refuses
    /// persistence for remote desktop, so a Snap or Flatpak there always ends
    /// up in the retry, and an unanswered retry failed the server's start.
    async fn attempt_until_answered(
        &self,
        with_persistence: bool,
    ) -> Result<(
        lamco_portal::PortalSessionHandle,
        Option<String>,
        Arc<PortalManager>,
        Option<Arc<lamco_portal::ClipboardManager>>,
    )> {
        loop {
            match Box::pin(self.attempt_session(with_persistence)).await {
                Err(e) if e.is::<crate::session::strategies::libei::UnansweredStart>() => {
                    warn!("{e}; asking again");
                }
                result => return result,
            }
        }
    }

    /// Attempt to create a session with the given configuration
    ///
    /// Creates a fresh ClipboardManager for each attempt to ensure it shares
    /// the same D-Bus context as the PortalManager. This is critical because
    /// the Portal backend (especially in Flatpak) requires the clipboard's
    /// D-Bus proxy to be associated with the current session's context.
    async fn attempt_session(
        &self,
        with_persistence: bool,
    ) -> Result<(
        lamco_portal::PortalSessionHandle,
        Option<String>,
        Arc<PortalManager>,
        Option<Arc<lamco_portal::ClipboardManager>>,
    )> {
        let attempt_type = if with_persistence {
            "first (with persistence)"
        } else {
            "retry (no persistence)"
        };
        info!(
            attempt = attempt_type,
            deployment = ?self.registry.compositor_capabilities().deployment,
            "Starting session attempt"
        );

        let restore_token = if with_persistence {
            // A token that can't be read costs a permission prompt, never the session.
            match self.token_manager.load_token("default").await {
                Ok(token) => token,
                Err(e) => {
                    warn!(
                        "Couldn't load the stored restore token ({e:#}); asking for permission again"
                    );
                    None
                }
            }
        } else {
            None
        };

        if let Some(ref token) = restore_token {
            info!("Using restore token ({} chars)", token.len());
        } else if with_persistence {
            info!("No restore token, permission dialog will appear");
        }

        let portal_config = lamco_portal::PortalConfig {
            restore_token,
            persist_mode: if with_persistence {
                lamco_portal::PortalConfig::default().persist_mode
            } else {
                ashpd::desktop::PersistMode::DoNot
            },
            // The portal takes the mode as asked; every desktop portal offers all three.
            cursor_mode: self.capture_cursor.to_portal(),
            ..lamco_portal::PortalConfig::default()
        };

        debug!(
            persist_mode = ?portal_config.persist_mode,
            has_token = portal_config.restore_token.is_some(),
            "Portal configuration"
        );

        trace!("Creating PortalManager (new D-Bus connection)");
        let portal_manager = Arc::new(
            PortalManager::new(portal_config)
                .await
                .context("Failed to create Portal manager")?,
        );
        trace!("PortalManager created successfully");

        // CRITICAL: Check service registry FIRST to enforce clipboard availability decisions
        //
        // The service registry sets the clipboard's service level from the portal's
        // support and the compositor's quirks. If clipboard is marked Unavailable, we
        // MUST NOT create a ClipboardManager - doing so would bypass that decision.
        let clipboard_enabled = self
            .registry
            .service_level(ServiceId::Clipboard)
            .is_usable();

        if !clipboard_enabled {
            info!("Clipboard disabled by service registry - skipping ClipboardManager creation");
        }

        // Every attempt gets its own ClipboardManager, unless the service registry
        // has ruled clipboard out (e.g. KDE portal instability).
        //
        // This used to skip the first attempt: lamco-portal before 0.5.1 also asked
        // for persistence on ScreenCast.SelectSources, which the portal refuses for a
        // remote desktop session, so the first attempt always failed, and a manager
        // made for it left proxy state GNOME answered the retry's manager with
        // "Invalid state". Since 0.5.1 the first attempt succeeds, and skipping it
        // meant no Portal + Token session had a clipboard at all (bug 84's fix,
        // found by the Snap leg on 2026-11-18). A retry now happens only when a
        // portal refuses persistence on SelectDevices too, and if GNOME then turns
        // the second manager away, lamco-portal logs it and the session goes on
        // without clipboard.
        let clipboard_mgr = if clipboard_enabled {
            debug!(
                attempt = attempt_type,
                "Creating ClipboardManager for this attempt"
            );
            match lamco_portal::ClipboardManager::new().await {
                Ok(mgr) => {
                    info!(
                        attempt = attempt_type,
                        "ClipboardManager created - will request clipboard access"
                    );
                    Some(Arc::new(mgr))
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        "ClipboardManager creation failed - clipboard not available"
                    );
                    None
                }
            }
        } else {
            None
        };

        let session_id = format!("lamco-rdp-{}", uuid::Uuid::new_v4());
        trace!(
            session_id = %session_id,
            has_clipboard = clipboard_mgr.is_some(),
            "Calling portal_manager.create_session()"
        );

        // The portal's Start blocks on a permission dialog, also when it discards
        // a stored token, and the listener isn't bound meanwhile. Say why once the
        // wait outlasts an unattended start.
        const DIALOG_HINT_AFTER: std::time::Duration = std::time::Duration::from_secs(10);
        let result = {
            let create = portal_manager.create_session(
                session_id.clone(),
                clipboard_mgr.as_ref().map(std::convert::AsRef::as_ref),
            );
            tokio::pin!(create);
            tokio::select! {
                r = &mut create => r,
                () = tokio::time::sleep(DIALOG_HINT_AFTER) => {
                    warn!(
                        "The portal hasn't started the session after {} s: a permission dialog \
                         is probably open on the desktop. Clients that sign in see a waiting screen \
                         until it's answered.",
                        DIALOG_HINT_AFTER.as_secs()
                    );
                    crate::startup_notice::waiting_for_permission().await;
                    // Dropping the call drops this attempt's PortalManager and
                    // its session with it; the caller asks again.
                    let limit = crate::session::strategies::libei::PORTAL_START_LIMIT
                        .saturating_sub(DIALOG_HINT_AFTER);
                    let answer = tokio::time::timeout(limit, &mut create).await;
                    crate::startup_notice::permission_answered();
                    let Ok(answer) = answer else {
                        crate::session::strategies::libei::close_pending_portal_requests().await;
                        return Err(anyhow::Error::new(
                            crate::session::strategies::libei::UnansweredStart,
                        ));
                    };
                    answer
                }
            }
        }?;

        info!(
            session_id = %session_id,
            streams = result.0.streams().len(),
            has_restore_token = result.1.is_some(),
            "Session created successfully"
        );

        Ok((result.0, result.1, portal_manager, clipboard_mgr))
    }

    fn parse_failure(&self, error: &anyhow::Error) -> SessionCreationFailure {
        let msg = format!("{error:#}");

        if msg.contains("cannot persist") || msg.contains("InvalidArgument") {
            SessionCreationFailure::PersistenceRejected { error_message: msg }
        } else if msg.contains("source") || msg.contains("Source") {
            SessionCreationFailure::SourceSelectionFailed { error_message: msg }
        } else if msg.contains("device") || msg.contains("Device") {
            SessionCreationFailure::DeviceSelectionFailed { error_message: msg }
        } else if msg.contains("clipboard") || msg.contains("Clipboard") {
            SessionCreationFailure::ClipboardRequestFailed { error_message: msg }
        } else {
            SessionCreationFailure::Other { error_message: msg }
        }
    }
}

#[async_trait]
impl SessionFactory for PortalSessionFactory {
    async fn create_session(&self) -> Result<Arc<dyn SessionHandle>> {
        info!("PortalSessionFactory: Creating session");
        info!(
            "  Quirks: {:?}",
            self.quirks
                .iter()
                .map(super::quirks::InitQuirk::name)
                .collect::<Vec<_>>()
        );

        // Two-attempt flow: try with persistence first, retry without on rejection.
        // Persistence rejection is handled gracefully in error recovery.
        // Clipboard is created inside attempt_session, in the same D-Bus context
        let first_result = self.attempt_until_answered(true).await;

        let (portal_handle, new_token, active_manager, clipboard_mgr) = match first_result {
            Ok(result) => result,
            Err(e) => {
                let failure = self.parse_failure(&e);
                warn!("First session attempt failed: {}", failure.message());

                if !failure.should_retry_without_persistence() {
                    return Err(e).context("Session creation failed");
                }

                info!("Retrying without persistence");

                // Wait for Portal backend to clean up the failed session
                // The AsyncSessionCleanup quirk indicates sessions need time to release resources
                // INVESTIGATION: Increased from 100ms to 500ms to test if first session cleanup affects second
                if self.quirks.contains(&InitQuirk::AsyncSessionCleanup) {
                    let delay_ms = 500;
                    info!(
                        delay_ms = delay_ms,
                        quirk = "AsyncSessionCleanup",
                        "Waiting for session cleanup before retry"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    trace!("Cleanup delay complete, proceeding with retry");
                }

                // Retry creates a fresh PortalManager AND fresh ClipboardManager
                // Both in the same D-Bus context - this is the key fix
                trace!("Starting retry attempt with fresh D-Bus state");

                self.attempt_until_answered(false)
                    .await
                    .context("Session creation failed (retry without persistence)")?
            }
        };

        if let Some(ref token) = new_token {
            info!("Received restore token, saving...");
            self.token_manager
                .save_token("default", token)
                .await
                .context("Failed to save restore token")?;
            info!("Restore token saved");
        }

        let pipewire_fd = portal_handle.pipewire_fd();
        let streams: Vec<StreamInfo> = portal_handle
            .streams()
            .iter()
            .map(|s| StreamInfo {
                node_id: s.node_id,
                width: s.size.0,
                height: s.size.1,
                position_x: s.position.0,
                position_y: s.position.1,
                pipewire_serial: s.pipewire_serial,
            })
            .collect();

        // The Clipboard portal refuses every call on a session started without clipboard
        // access ("Clipboard not enabled"), so don't wire it: say why once instead of
        // failing on every copy. A restored grant keeps what it was made with, so one made
        // without the clipboard (the user turned it off, or an older build didn't ask)
        // stays that way until it's cleared and the dialog asked again.
        let clipboard_mgr = if clipboard_mgr.is_some() && !portal_handle.clipboard_enabled() {
            warn!(
                "The screen-sharing permission doesn't include the clipboard, so the clipboard \
                 is off for this session. To share it, run lamco-rdp-server --clear-tokens and \
                 allow the clipboard when the permission dialog appears at the next start."
            );
            None
        } else {
            clipboard_mgr
        };

        // The same holds for input: A permission without an input device has every key and
        // pointer event refused ("Session is not allowed to call NotifyPointer methods"), and it
        // is restored that way at every start until it's cleared.
        let input_granted = portal_handle
            .granted_devices()
            .map(|devices| !devices.is_empty());
        if input_granted == Some(false) {
            warn!(
                "The screen-sharing permission doesn't include the keyboard and pointer, so this \
                 session can be watched but not controlled. To control the desktop, run \
                 lamco-rdp-server --clear-tokens and leave remote interaction on when the \
                 permission dialog appears at the next start."
            );
        }

        let session = portal_handle.session;

        let handle = PortalSessionHandleImpl {
            pipewire_fd,
            streams,
            remote_desktop: active_manager.remote_desktop().clone(),
            session: Arc::new(tokio::sync::RwLock::new(session)),
            clipboard_manager: clipboard_mgr,
            session_type: SessionType::Portal,
            session_valid: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            stream_active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            health_reporter: Arc::new(std::sync::OnceLock::new()),
            capture_cursor_mode: Some(self.capture_cursor),
            input_granted,
            closed_listener: parking_lot::Mutex::new(None),
        };

        // Start listening for Portal Closed signal (proactive session death detection)
        handle.start_closed_listener().await;

        info!("Session created successfully via PortalSessionFactory");
        Ok(Arc::new(handle))
    }

    fn capabilities(&self) -> SessionFactoryCapabilities {
        let caps = self.registry.compositor_capabilities();

        // CRITICAL: Use service registry for clipboard, NOT raw portal capabilities
        // The service registry folds compositor quirks (ClipboardExtraHandshake, for one)
        // into service levels. Raw caps.portal.supports_clipboard ignores these quirks.
        let clipboard_usable = self
            .registry
            .service_level(ServiceId::Clipboard)
            .is_usable();

        SessionFactoryCapabilities {
            supports_clipboard: clipboard_usable,
            supports_persistence: self.registry.supports_session_persistence()
                && !self.expects_persistence_rejection(),
            supports_input_injection: caps.portal.supports_remote_desktop,
            supports_multi_monitor: true,
            requires_permission_dialog: !self.registry.supports_session_persistence(),
            strategy_type: SessionStrategyType::PortalToken,
        }
    }

    fn deployment_context(&self) -> DeploymentContext {
        self.registry.compositor_capabilities().deployment
    }

    fn quirks(&self) -> &[InitQuirk] {
        &self.quirks
    }

    fn name(&self) -> &'static str {
        "Portal Session Factory"
    }
}

// Make PortalSessionHandleImpl fields pub(crate) for factory access
// This is needed because the factory creates the handle directly
#[expect(
    dead_code,
    reason = "constructor for PortalSessionHandleImpl used in alternative creation paths"
)]
impl PortalSessionHandleImpl {
    pub(crate) fn new(
        pipewire_fd: i32,
        streams: Vec<StreamInfo>,
        remote_desktop: Arc<lamco_portal::RemoteDesktopManager>,
        session: ashpd::desktop::Session<ashpd::desktop::remote_desktop::RemoteDesktop>,
        clipboard_manager: Option<Arc<lamco_portal::ClipboardManager>>,
    ) -> Self {
        Self {
            pipewire_fd,
            streams,
            remote_desktop,
            session: Arc::new(tokio::sync::RwLock::new(session)),
            clipboard_manager,
            session_type: SessionType::Portal,
            session_valid: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            stream_active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            health_reporter: Arc::new(std::sync::OnceLock::new()),
            capture_cursor_mode: None,
            input_granted: None,
            closed_listener: parking_lot::Mutex::new(None),
        }
    }
}
