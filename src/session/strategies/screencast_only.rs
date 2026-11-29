//! ScreenCast-Only Strategy (View-Only Mode)
//!
//! Uses Portal ScreenCast without RemoteDesktop to provide view-only
//! RDP sessions. Applicable when:
//! - User explicitly requests view-only mode via config (`server.view_only = true`)
//! - Running in Flatpak where sandbox blocks direct protocols and RemoteDesktop is unavailable
//! - Compositor has no Portal RemoteDesktop (wlroots without portal-wlr)
//! - All other input strategies have been exhausted (last-resort fallback)
//!
//! The resulting session has video and audio but no input injection or clipboard.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::{
    PersistMode,
    screencast::{CursorMode, Screencast, SourceType},
};
use async_trait::async_trait;
use tracing::{info, warn};

use crate::{
    health::HealthReporter,
    session::strategy::{PipeWireAccess, SessionHandle, SessionStrategy, SessionType, StreamInfo},
};

/// Session handle for ScreenCast-only (view-only) mode
pub struct ScreenCastOnlySessionHandle {
    pipewire_fd: i32,
    streams: Vec<StreamInfo>,
    health_reporter: Arc<std::sync::OnceLock<HealthReporter>>,
    /// The task that owns the portal session and listens for its Closed signal.
    closed_listener: Option<tokio::task::AbortHandle>,
}

#[async_trait]
impl SessionHandle for ScreenCastOnlySessionHandle {
    fn set_health_reporter(&self, reporter: HealthReporter) {
        let _ = self.health_reporter.set(reporter);
    }

    fn pipewire_access(&self) -> PipeWireAccess {
        PipeWireAccess::FileDescriptor(self.pipewire_fd)
    }

    /// Let the session go before a new one replaces it: The listener task owns it, so stopping
    /// the task drops it, and the Closed it would see isn't taken for a stop at the host.
    async fn close_capture(&self) -> Result<()> {
        if let Some(listener) = &self.closed_listener {
            listener.abort();
        }
        Ok(())
    }

    fn streams(&self) -> Vec<StreamInfo> {
        self.streams.clone()
    }

    fn session_type(&self) -> SessionType {
        SessionType::ScreenCastOnly
    }

    async fn notify_keyboard_keycode(&self, _keycode: i32, _pressed: bool) -> Result<()> {
        Err(anyhow!("Input not available in view-only mode"))
    }

    async fn notify_pointer_motion_absolute(
        &self,
        _stream_id: u32,
        _x: f64,
        _y: f64,
    ) -> Result<()> {
        Err(anyhow!("Input not available in view-only mode"))
    }

    async fn notify_pointer_button(&self, _button: i32, _pressed: bool) -> Result<()> {
        Err(anyhow!("Input not available in view-only mode"))
    }

    async fn notify_pointer_axis(&self, _dx: f64, _dy: f64) -> Result<()> {
        Err(anyhow!("Input not available in view-only mode"))
    }

    fn clipboard_source(&self) -> crate::session::strategy::ClipboardSource {
        crate::session::strategy::ClipboardSource::None
    }
}

/// ScreenCast-only strategy for view-only Flatpak sessions on wlroots
pub struct ScreenCastOnlyStrategy {
    /// Cursor modes the portal actually supports (from capability detection).
    /// Empty means unknown — defaults to Metadata for backward compat.
    available_cursor_modes: Vec<crate::compositor::CursorMode>,
    /// How the settings ask the capture to carry the pointer.
    preferred: crate::session::strategy::CursorMode,
    /// Where the portal's permission is kept between starts, so a portal that can restore it
    /// (GNOME's with "remember", xdg-desktop-portal-wlr with XDPW_PERSIST_MODE) shows its dialog
    /// or chooser only once. None keeps nothing.
    tokens: Option<Arc<crate::session::Tokens>>,
}

/// Name of the stored ScreenCast permission, apart from the RemoteDesktop one.
pub const SCREENCAST_TOKEN: &str = "screencast-only";

impl Default for ScreenCastOnlyStrategy {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenCastOnlyStrategy {
    /// The strategy's name, which the attach also uses to tell when it is the fallback already.
    pub const NAME: &'static str = "ScreenCast-only (view-only)";

    pub fn new() -> Self {
        Self {
            available_cursor_modes: Vec::new(),
            preferred: crate::session::strategy::CursorMode::Metadata,
            tokens: None,
        }
    }

    pub fn with_cursor_modes(available_cursor_modes: Vec<crate::compositor::CursorMode>) -> Self {
        Self {
            available_cursor_modes,
            preferred: crate::session::strategy::CursorMode::Metadata,
            tokens: None,
        }
    }

    /// Keep the portal's permission in `tokens` between starts.
    #[must_use]
    pub fn with_tokens(mut self, tokens: Arc<crate::session::Tokens>) -> Self {
        self.tokens = Some(tokens);
        self
    }

    /// How the capture carries the pointer (`CursorMode::from_settings`).
    #[must_use]
    pub fn with_capture_cursor(mut self, mode: crate::session::strategy::CursorMode) -> Self {
        self.preferred = mode;
        self
    }

    /// The preferred cursor mode if the portal offers it, else the best it does offer
    /// (metadata, then embedded, then hidden). Nothing known about the portal: as preferred.
    fn best_cursor_mode(&self) -> CursorMode {
        use crate::compositor::CursorMode as CompCursorMode;

        if self.available_cursor_modes.is_empty() {
            return self.preferred.to_portal();
        }
        let offers = |m| self.available_cursor_modes.contains(&m);
        self.preferred
            .choose(
                crate::session::strategy::OfferedCursorModes {
                    embedded: offers(CompCursorMode::Embedded),
                    metadata: offers(CompCursorMode::Metadata),
                    hidden: offers(CompCursorMode::Hidden),
                },
                false,
            )
            .to_portal()
    }

    /// Check if ScreenCast portal is available (without requiring RemoteDesktop)
    pub async fn is_available() -> bool {
        match Screencast::new().await {
            Ok(_) => true,
            Err(e) => {
                warn!("ScreenCast portal not available: {}", e);
                false
            }
        }
    }
}

#[async_trait]
impl SessionStrategy for ScreenCastOnlyStrategy {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn requires_initial_setup(&self) -> bool {
        true // Requires user to approve screen sharing
    }

    fn supports_unattended_restore(&self) -> bool {
        self.tokens.is_some()
    }

    async fn create_session(&self) -> Result<Arc<dyn SessionHandle>> {
        info!("Creating ScreenCast-only session (view-only mode)");
        let stored = match &self.tokens {
            Some(tokens) => tokens
                .load_token(SCREENCAST_TOKEN)
                .await
                .unwrap_or_else(|e| {
                    warn!("Couldn't load the stored ScreenCast permission ({e:#}); asking again");
                    None
                }),
            None => None,
        };
        let (handle, token) = match self.open(stored.as_deref()).await {
            // A stored permission the portal no longer takes: ask again, once. A person who
            // answered No has answered.
            Err(e) if stored.is_some() && !crate::server::permission_declined(&e) => {
                warn!("The stored ScreenCast permission didn't restore ({e:#}); asking again");
                self.open(None).await?
            }
            other => other?,
        };
        if let (Some(tokens), Some(token)) = (&self.tokens, token) {
            match tokens.save_token(SCREENCAST_TOKEN, &token).await {
                Ok(()) => info!("ScreenCast permission stored for the next start"),
                Err(e) => warn!("Couldn't store the ScreenCast permission: {e:#}"),
            }
        }
        Ok(handle)
    }

    async fn cleanup(&self, _session: &dyn SessionHandle) -> Result<()> {
        info!("ScreenCast-only session cleanup");
        Ok(())
    }
}

impl ScreenCastOnlyStrategy {
    /// Open the ScreenCast session, restoring `restore` where given. Returns the session and the
    /// token the portal gave for next time, if it gave one.
    async fn open(
        &self,
        restore: Option<&str>,
    ) -> Result<(Arc<dyn SessionHandle>, Option<String>)> {
        let screencast = Screencast::new()
            .await
            .context("Failed to connect to ScreenCast portal")?;

        let session = screencast
            .create_session(ashpd::desktop::CreateSessionOptions::default())
            .await
            .context("Failed to create ScreenCast session")?;

        let cursor_mode = self.best_cursor_mode();
        info!("ScreenCast cursor mode: {:?}", cursor_mode);

        use ashpd::desktop::screencast::SelectSourcesOptions;
        screencast
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(cursor_mode)
                    .set_sources(SourceType::MONITOR)
                    .set_multiple(false)
                    .set_persist_mode(if self.tokens.is_some() {
                        PersistMode::ExplicitlyRevoked
                    } else {
                        PersistMode::DoNot
                    })
                    .set_restore_token(restore),
            )
            .await
            .context("Failed to select ScreenCast sources")?;

        let response = screencast
            .start(
                &session,
                None,
                ashpd::desktop::screencast::StartCastOptions::default(),
            )
            .await
            .context("Failed to start ScreenCast")?
            .response()
            .context("ScreenCast start rejected by user")?;

        let token = response.restore_token().map(ToOwned::to_owned);
        let portal_streams = response.streams();
        if portal_streams.is_empty() {
            return Err(anyhow!("No streams available from ScreenCast"));
        }

        let streams: Vec<StreamInfo> = portal_streams
            .iter()
            .map(|s| {
                let (width, height) = s.size().unwrap_or((0, 0));
                let (x, y) = s.position().unwrap_or((0, 0));
                StreamInfo {
                    node_id: s.pipe_wire_node_id(),
                    width: width as u32,
                    height: height as u32,
                    position_x: x,
                    position_y: y,
                    pipewire_serial: s.pipewire_serial(),
                }
            })
            .collect();

        info!("ScreenCast session started: {} stream(s)", streams.len());
        for stream in &streams {
            info!(
                "  Stream: node_id={}, {}x{} at ({},{})",
                stream.node_id, stream.width, stream.height, stream.position_x, stream.position_y
            );
        }

        let fd = screencast
            .open_pipe_wire_remote(
                &session,
                ashpd::desktop::screencast::OpenPipeWireRemoteOptions::default(),
            )
            .await
            .context("Failed to open PipeWire remote")?;

        use std::os::fd::AsRawFd;
        let raw_fd = fd.as_raw_fd();

        // Leak the OwnedFd to keep it alive for the session duration.
        // The FD is closed when the server shuts down.
        std::mem::forget(fd);

        info!("PipeWire FD: {}", raw_fd);

        let health_reporter: Arc<std::sync::OnceLock<HealthReporter>> =
            Arc::new(std::sync::OnceLock::new());
        // The portal closes the session when someone at the computer stops the share (GNOME's
        // sharing indicator); the stream only pauses, so without this the client would keep a
        // frozen picture. A portal that crashes sends nothing.
        let closed_reporter = Arc::clone(&health_reporter);
        let closed_listener = tokio::spawn(async move {
            use futures_util::StreamExt;
            let Ok(closed) = session.receive_closed().await else {
                warn!("ScreenCast: couldn't subscribe to the session's Closed signal");
                return;
            };
            futures_util::pin_mut!(closed);
            if closed.next().await.is_some() {
                warn!("ScreenCast: the portal closed the session");
                crate::session::strategy::session_closed_unasked().await;
                if let Some(reporter) = closed_reporter.get() {
                    reporter.report(crate::health::HealthEvent::SessionInvalidated {
                        reason: "the portal closed the ScreenCast session".into(),
                    });
                }
            }
        });

        let handle = ScreenCastOnlySessionHandle {
            pipewire_fd: raw_fd,
            streams,
            health_reporter,
            closed_listener: Some(closed_listener.abort_handle()),
        };

        Ok((Arc::new(handle), token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--clear-tokens` clears the names in that list only.
    #[test]
    fn the_screencast_permission_is_cleared_with_the_others() {
        assert!(crate::session::RESTORE_TOKEN_NAMES.contains(&SCREENCAST_TOKEN));
    }

    #[test]
    fn test_session_type() {
        let handle = ScreenCastOnlySessionHandle {
            pipewire_fd: 0,
            streams: vec![],
            health_reporter: Arc::new(std::sync::OnceLock::new()),
            closed_listener: None,
        };
        assert_eq!(handle.session_type(), SessionType::ScreenCastOnly);
    }

    #[test]
    fn test_no_clipboard() {
        let handle = ScreenCastOnlySessionHandle {
            pipewire_fd: 0,
            streams: vec![],
            health_reporter: Arc::new(std::sync::OnceLock::new()),
            closed_listener: None,
        };
        assert!(matches!(
            handle.clipboard_source(),
            crate::session::strategy::ClipboardSource::None
        ));
    }

    #[test]
    fn test_best_cursor_mode_prefers_metadata() {
        use crate::compositor::CursorMode as CompCursorMode;

        // All modes available: pick Metadata
        let strategy = ScreenCastOnlyStrategy::with_cursor_modes(vec![
            CompCursorMode::Hidden,
            CompCursorMode::Embedded,
            CompCursorMode::Metadata,
        ]);
        assert_eq!(strategy.best_cursor_mode(), CursorMode::METADATA);
    }

    #[test]
    fn test_best_cursor_mode_falls_back_to_embedded() {
        use crate::compositor::CursorMode as CompCursorMode;

        // Hyprland/Sway: only Hidden + Embedded
        let strategy = ScreenCastOnlyStrategy::with_cursor_modes(vec![
            CompCursorMode::Hidden,
            CompCursorMode::Embedded,
        ]);
        assert_eq!(strategy.best_cursor_mode(), CursorMode::EMBEDDED);
    }

    #[test]
    fn test_best_cursor_mode_hidden_only() {
        use crate::compositor::CursorMode as CompCursorMode;

        let strategy = ScreenCastOnlyStrategy::with_cursor_modes(vec![CompCursorMode::Hidden]);
        assert_eq!(strategy.best_cursor_mode(), CursorMode::HIDDEN);
    }

    #[test]
    fn test_best_cursor_mode_empty_defaults_metadata() {
        let strategy = ScreenCastOnlyStrategy::new();
        assert_eq!(strategy.best_cursor_mode(), CursorMode::METADATA);
    }

    #[tokio::test]
    async fn test_input_rejected() {
        let handle = ScreenCastOnlySessionHandle {
            pipewire_fd: 0,
            streams: vec![],
            health_reporter: Arc::new(std::sync::OnceLock::new()),
            closed_listener: None,
        };
        assert!(handle.notify_keyboard_keycode(42, true).await.is_err());
        assert!(
            handle
                .notify_pointer_motion_absolute(0, 100.0, 100.0)
                .await
                .is_err()
        );
        assert!(handle.notify_pointer_button(1, true).await.is_err());
        assert!(handle.notify_pointer_axis(0.0, 1.0).await.is_err());
    }
}
