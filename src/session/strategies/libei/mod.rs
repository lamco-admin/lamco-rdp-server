//! libei/EIS Strategy: Flatpak-Compatible wlroots Input
//!
//! This module implements input injection using the libei (Emulated Input) protocol via
//! Portal RemoteDesktop.ConnectToEIS(), providing Flatpak-compatible wlroots support.
//!
//! # Overview
//!
//! The libei strategy uses the Portal RemoteDesktop interface to obtain an EIS (Emulated
//! Input Server) socket, then communicates via the EI protocol using the `reis` crate.
//!
//! # Architecture
//!
//! ```text
//! lamco-rdp-server (Flatpak or native)
//!   | D-Bus
//! Portal RemoteDesktop
//!   +- CreateSession()
//!   +- SelectDevices(keyboard, pointer, touchscreen)
//!   +- Start() -> user approves if needed
//!   +- ConnectToEIS() -> Unix socket FD
//!       |
//! EIS Protocol (via reis crate)
//!   +- Handshake (version, capabilities)
//!   +- Seat discovery
//!   +- Device creation (keyboard, pointer, touchscreen)
//!   +- Event streaming (key, motion, button, scroll, touch)
//!       |
//! Portal backend (xdg-desktop-portal-wlr, hyprland, etc.)
//!   +- Compositor protocols (zwp_virtual_keyboard, zwlr_virtual_pointer)
//! ```
//!
//! # Compatibility
//!
//! **Works with:**
//! - xdg-desktop-portal-wlr with PR #359 (InputCapture + RemoteDesktop/ConnectToEIS)
//! - xdg-desktop-portal-hyprland with ConnectToEIS support
//! - Any portal backend implementing RemoteDesktop v2+ with ConnectToEIS
//!
//! **Flatpak compatible:** Yes (Portal provides socket FD across sandbox boundary)

use std::{collections::HashMap, os::unix::net::UnixStream, sync::Arc};

use anyhow::{Context as AnyhowContext, Result};
use ashpd::desktop::{
    PersistMode,
    remote_desktop::{DeviceType, RemoteDesktop},
    screencast::{CursorMode, Screencast, SourceType as ScSourceType},
};
use async_trait::async_trait;
use futures::stream::StreamExt;
use reis::{PendingRequestResult, ei};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, error, info, warn};

use super::{
    eis_common::{self, DeviceData, EisDevices},
    eis_stream::{EisEventStream, HANDSHAKE_TIMEOUT, ei_handshake},
};
use crate::{
    health::{HealthEvent, HealthReporter},
    session::{
        Tokens,
        strategy::{PipeWireAccess, SessionHandle, SessionStrategy, SessionType, StreamInfo},
    },
};

/// libei/EIS strategy implementation
///
/// Provides input injection via Portal RemoteDesktop + EIS protocol.
pub struct LibeiStrategy {
    #[expect(dead_code, reason = "retained for future EIS session recovery")]
    portal_manager: Option<Arc<lamco_portal::PortalManager>>,
    token_manager: Option<Arc<Tokens>>,
    /// Whether touch input is on (`input.enable_touch`), so the EIS seat's
    /// touchscreen is bound.
    touch: bool,
    /// How the capture carries the pointer.
    capture_cursor: crate::session::strategy::CursorMode,
}

impl LibeiStrategy {
    pub fn new(
        portal_manager: Option<Arc<lamco_portal::PortalManager>>,
        token_manager: Option<Arc<Tokens>>,
    ) -> Self {
        Self {
            portal_manager,
            token_manager,
            touch: false,
            capture_cursor: crate::session::strategy::CursorMode::Metadata,
        }
    }

    /// Bind the EIS seat's touchscreen, for touch input.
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

    pub async fn is_available() -> bool {
        match RemoteDesktop::new().await {
            Ok(_rd) => {
                debug!("[libei] Portal RemoteDesktop proxy created successfully");
                true
            }
            Err(e) => {
                debug!("[libei] Portal RemoteDesktop not available: {}", e);
                false
            }
        }
    }
}

impl Default for LibeiStrategy {
    fn default() -> Self {
        Self::new(None, None)
    }
}

#[async_trait]
impl SessionStrategy for LibeiStrategy {
    fn name(&self) -> &'static str {
        "libei"
    }

    fn requires_initial_setup(&self) -> bool {
        true
    }

    fn supports_unattended_restore(&self) -> bool {
        true
    }

    async fn create_session(&self) -> Result<Arc<dyn SessionHandle>> {
        let mut use_restore_token = true;
        let mut asked_for_screen = false;
        loop {
            match Box::pin(self.open_session(use_restore_token)).await {
                // COSMIC's dialog grants remote control with Always allow or Allow once even when
                // no screen was picked in it, and the session then has no stream (COSMIC 1.11,
                // 2026-11-22). The person meant to allow it, so ask once more, saying to pick the
                // screen, rather than fall back to a view-only share.
                Err(e) if e.is::<NoScreenChosen>() && !asked_for_screen => {
                    warn!("{e}: asking again for a screen");
                    asked_for_screen = true;
                    crate::login::gate().show_notice(crate::login::Notice {
                        title: format!("Pick a screen on {}'s screen", crate::login::host_name()),
                        lines: vec![
                            "Remote control was allowed without a screen to share. Someone at \
                             the computer must pick the screen in the dialog, then allow it \
                             again."
                                .to_string(),
                        ],
                    });
                }
                Err(e) if e.is::<StaleRestoreToken>() && use_restore_token => {
                    warn!(
                        "libei: The stored restore token produced a session with no streams and \
                         was deleted; starting again without it (the portal will ask for \
                         permission)"
                    );
                    use_restore_token = false;
                }
                Err(e) if e.is::<UnansweredStart>() => warn!("{e}; asking again"),
                result => return result,
            }
        }
    }

    async fn cleanup(&self, _session: &dyn SessionHandle) -> Result<()> {
        info!("libei: Session cleanup complete");
        Ok(())
    }
}

/// A restored portal session came back without any ScreenCast stream, which
/// means the stored selection is empty or no longer valid.
#[derive(Debug)]
struct StaleRestoreToken;

impl std::fmt::Display for StaleRestoreToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("libei: restored RemoteDesktop session returned no ScreenCast streams")
    }
}

impl std::error::Error for StaleRestoreToken {}

/// A permission dialog was answered without a screen picked: The session has input but no stream.
#[derive(Debug)]
struct NoScreenChosen;

impl std::fmt::Display for NoScreenChosen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "libei: the permission was given without a screen to share (no ScreenCast stream)",
        )
    }
}

impl std::error::Error for NoScreenChosen {}

/// How long the portal's Start may take before the session is closed and the
/// permission dialog asked for again. Someone has to read the dialog, so it's
/// generous; it has an end because xdg-desktop-portal-gnome 50 and earlier
/// never answer a dialog confirmed with no screen selected (GNOME work item 189,
/// fixed in 51 by MR 267, which answers with no streams instead).
pub(crate) const PORTAL_START_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

/// The portal's Start didn't answer within [`PORTAL_START_LIMIT`].
#[derive(Debug)]
pub(crate) struct UnansweredStart;

impl std::fmt::Display for UnansweredStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The portal didn't answer its permission dialog within {} s: it's still open, or it \
             was confirmed with no screen selected, which GNOME's portal before version 51 never \
             answers",
            PORTAL_START_LIMIT.as_secs()
        )
    }
}

impl std::error::Error for UnansweredStart {}

/// Closes the portal requests this process still has open, which ends their
/// dialogs. Closing the session doesn't: xdg-desktop-portal-gnome 50 left the
/// abandoned dialog up until the server exited, so every new attempt stacked
/// another one. ashpd hands back a Request only once the portal answers, but
/// every request lives at request/<unique name>/<token> on the shared
/// connection lamco-portal uses too, and introspecting that node lists those
/// still waiting.
pub(crate) async fn close_pending_portal_requests() {
    let close_all = async {
        let portal = RemoteDesktop::new().await.ok()?;
        let connection = portal.connection();
        let unique = connection.unique_name()?;
        let base = format!(
            "/org/freedesktop/portal/desktop/request/{}",
            unique.trim_start_matches(':').replace('.', "_")
        );
        let xml = zbus::fdo::IntrospectableProxy::builder(connection)
            .destination("org.freedesktop.portal.Desktop")
            .path(base.as_str())
            .build()
            .await
            .ok()?
            .introspect()
            .await
            .ok()?;
        let tokens = xml
            .split("<node name=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .filter(|token| !token.contains('/'));
        for token in tokens {
            let path = format!("{base}/{token}");
            match connection
                .call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    path.as_str(),
                    Some("org.freedesktop.portal.Request"),
                    "Close",
                    &(),
                )
                .await
            {
                Ok(_) => info!("Closed the unanswered portal request {path}"),
                Err(e) => debug!("Couldn't close portal request {path}: {e}"),
            }
        }
        Some(())
    };
    // A wedged portal mustn't hold up the next attempt.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), close_all).await;
}

/// How long a capture rebuild waits for the portal's Start. A rebuild only runs with a stored
/// permission, which the portal answers without a dialog; a portal that asks again anyway has put up a
/// dialog nobody can see, since the capture is what is being rebuilt.
const REBUILD_START_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

/// A portal RemoteDesktop session with its ScreenCast attached, and the PipeWire connection opened
/// on it.
struct PortalCapture {
    session: ashpd::desktop::Session<RemoteDesktop>,
    remote_desktop: RemoteDesktop,
    cursor_mode: CursorMode,
    streams: Vec<StreamInfo>,
    video_fd: std::os::fd::RawFd,
    session_tag: String,
    /// The token the portal's Start handed back. The portal took the one this capture was opened
    /// with, so this is the only one that can open the next capture without a dialog.
    restore_token: Option<String>,
}

/// What [`open_portal_capture`] opens a capture for.
enum CaptureOpen {
    /// The session at startup: The stored permission if the portal still takes it, otherwise the
    /// portal's dialog, waited for up to [`PORTAL_START_LIMIT`].
    Startup {
        use_restore_token: bool,
        /// How the settings ask the capture to carry the pointer.
        preferred: crate::session::strategy::CursorMode,
    },
    /// A replacement for a capture that can't follow an output change (bug 74), or whose session
    /// was lost (bug 47): With the token the previous capture's Start handed back, which the session
    /// keeps in memory so a token store that failed to save it can't hand back a used one, and with
    /// the cursor mode the first capture had.
    Rebuild {
        restore_token: String,
        cursor_mode: CursorMode,
    },
}

/// Open a portal RemoteDesktop session with a ScreenCast of one monitor attached, start it, store
/// the restore token it hands back, and open the PipeWire connection on it.
async fn open_portal_capture(
    token_manager: Option<&Arc<Tokens>>,
    purpose: CaptureOpen,
) -> Result<PortalCapture> {
    let use_restore_token = match &purpose {
        CaptureOpen::Startup {
            use_restore_token, ..
        } => *use_restore_token,
        CaptureOpen::Rebuild { .. } => true,
    };
    {
        let remote_desktop = RemoteDesktop::new()
            .await
            .context("Failed to create RemoteDesktop proxy")?;

        let session = remote_desktop
            .create_session(ashpd::desktop::CreateSessionOptions::default())
            .await
            .context("Failed to create RemoteDesktop session")?;

        // Tag this Portal session for log correlation across multi-session setups
        // (KDE+libei creates 3 sessions: this libei one, ScreenCast for video,
        // and a duplicate combined session for clipboard via server/mod.rs).
        let session_tag = format!("libei-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        info!(
            session_tag = %session_tag,
            "[libei] Portal RemoteDesktop session created"
        );

        // Load restore token from previous session (avoids permission dialog)
        let restore_token = if let CaptureOpen::Rebuild { restore_token, .. } = &purpose {
            Some(restore_token.clone())
        } else if !use_restore_token {
            None
        } else if let Some(tm) = token_manager {
            match tm.load_token("libei-default").await {
                Ok(Some(token)) => {
                    info!("libei: Loaded restore token ({} chars)", token.len());
                    Some(token)
                }
                Ok(None) => {
                    info!("libei: No restore token found, permission dialog will appear");
                    None
                }
                Err(e) => {
                    warn!("libei: Failed to load restore token: {}", e);
                    None
                }
            }
        } else {
            None
        };

        use ashpd::desktop::remote_desktop::SelectDevicesOptions;
        remote_desktop
            .select_devices(
                &session,
                SelectDevicesOptions::default()
                    .set_devices(
                        DeviceType::KEYBOARD | DeviceType::POINTER | DeviceType::TOUCHSCREEN,
                    )
                    .set_restore_token(restore_token.as_deref())
                    .set_persist_mode(PersistMode::ExplicitlyRevoked),
            )
            .await
            .context("Failed to select input devices")?;

        info!("libei: Selected keyboard, pointer, and touchscreen devices");

        // Attach ScreenCast video to the SAME RemoteDesktop session (issue #51):
        // one portal session, one permission dialog, and the video grant persists
        // under the same restore token as input. Replaces the former standalone
        // ScreenCast session (server/mod.rs) that hardcoded PersistMode::DoNot and
        // re-prompted for screen sharing on every start.
        let screencast = Screencast::new()
            .await
            .context("Failed to create ScreenCast proxy for libei video")?;
        let cursor_mode = match &purpose {
            CaptureOpen::Rebuild { cursor_mode, .. } => *cursor_mode,
            CaptureOpen::Startup { preferred, .. } => {
                let available = screencast
                    .available_cursor_modes()
                    .await
                    .context("Failed to query ScreenCast cursor modes")?;
                let compositor = crate::compositor::identify_compositor().to_string();
                // The first-ever connection to an uncalibrated compositor takes Embedded
                // under a metadata preference: orientation self-calibration
                // (display_handler.rs) needs the cursor baked into the pixels to detect a
                // flip, which Metadata never provides. Later connections read as calibrated.
                let calibrating =
                    !crate::server::orientation_calibration::is_calibrated(&compositor);
                preferred
                    .choose(
                        crate::session::strategy::OfferedCursorModes {
                            embedded: available.contains(CursorMode::EMBEDDED),
                            metadata: available.contains(CursorMode::METADATA),
                            hidden: available.contains(CursorMode::HIDDEN),
                        },
                        calibrating,
                    )
                    .to_portal()
            }
        };
        // Persistence for the combined session is owned once, at the
        // RemoteDesktop::select_devices() call above — this attached
        // ScreenCast inherits it and must not set its own persist_mode.
        // Newer xdg-desktop-portal-kde builds (6.6.4, Fedora 44 beta) reject
        // a redundant persist_mode here with "Remote desktop sessions cannot
        // persist"; 6.6.3 (the version #51 was fixed against) tolerated it.
        use ashpd::desktop::screencast::SelectSourcesOptions;
        screencast
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(cursor_mode)
                    .set_sources(ScSourceType::MONITOR)
                    .set_multiple(false),
            )
            .await
            .context("Failed to select ScreenCast sources on libei session")?;

        // Without a restore token the portal shows a permission dialog here and
        // Start() does not return until someone answers it. The RDP listener is
        // not bound yet, so from outside the process this looks like a hang with
        // no output at all: say what is being waited on before blocking.
        info!(
            "libei: Requesting portal session start{}",
            if restore_token.is_some() {
                " (restore token present; the portal asks again only if it no longer accepts it)"
            } else {
                " (no restore token: the portal will prompt on the session's display and this call blocks until it is answered)"
            }
        );

        // A portal can discard a stored token (COSMIC did across a distribution
        // upgrade) and prompt anyway, and then nothing says why every client is
        // refused. Say so once the wait outlasts an unattended start.
        const DIALOG_HINT_AFTER: std::time::Duration = std::time::Duration::from_secs(10);
        let start_limit = match &purpose {
            CaptureOpen::Startup { .. } => PORTAL_START_LIMIT,
            CaptureOpen::Rebuild { .. } => REBUILD_START_LIMIT,
        };
        let response = {
            let start = remote_desktop.start(
                &session,
                None,
                ashpd::desktop::remote_desktop::StartOptions::default(),
            );
            tokio::pin!(start);
            tokio::select! {
                r = &mut start => r,
                () = tokio::time::sleep(DIALOG_HINT_AFTER) => {
                    warn!(
                        "libei: The portal hasn't started the session after {} s: a permission \
                         dialog is probably open on the desktop. Clients that sign in see a waiting \
                         screen until it's answered.",
                        DIALOG_HINT_AFTER.as_secs()
                    );
                    crate::startup_notice::waiting_for_permission().await;
                    let answer =
                        tokio::time::timeout(start_limit.saturating_sub(DIALOG_HINT_AFTER), &mut start)
                            .await;
                    crate::startup_notice::permission_answered();
                    let Ok(answer) = answer else {
                        close_pending_portal_requests().await;
                        let _ = session.close().await;
                        return Err(anyhow::Error::new(UnansweredStart));
                    };
                    answer
                }
            }
        }
        .context("Failed to start RemoteDesktop session")?;

        // Extract and save restore token for future sessions
        let selected = response.response()?;
        let new_token = selected.restore_token().map(ToString::to_string);

        // Phase 1 complete: Portal session has permissions.
        // EIS activation (ConnectToEIS) is deferred until the first
        // RDP client connects, preventing compositor idle timeout.
        info!("libei: Portal session ready (EIS deferred until client connects)");

        // Video streams from the same session (ScreenCast sources selected above).
        let video_streams: Vec<StreamInfo> = selected
            .streams()
            .iter()
            .map(|s| {
                let (w, h) = s.size().unwrap_or((0, 0));
                let (x, y) = s.position().unwrap_or((0, 0));
                StreamInfo {
                    node_id: s.pipe_wire_node_id(),
                    width: w as u32,
                    height: h as u32,
                    position_x: x,
                    position_y: y,
                    pipewire_serial: s.pipewire_serial(),
                }
            })
            .collect();
        if video_streams.is_empty() {
            // The portal restores a stored selection without asking, so a
            // token that holds an empty selection reproduces this on every
            // start. Remove it rather than keep restoring it.
            let _ = session.close().await;
            if restore_token.is_some() {
                if let Some(tm) = token_manager
                    && let Err(e) = tm.delete_token("libei-default").await
                {
                    warn!("libei: Failed to delete the stale restore token: {}", e);
                }
                return Err(anyhow::Error::new(StaleRestoreToken));
            }
            return Err(anyhow::Error::new(NoScreenChosen));
        }

        // The stream is opened straight after Start, before anything else is awaited. On COSMIC
        // (Pop!_OS 26.04, xdg-desktop-portal 1.21.1, PipeWire 1.6.11) a call that reached the
        // portal a tenth of a second after Start, which is what writing the restore token to an
        // unlocked GNOME Keyring first cost, found the portal waiting on itself: PipeWire's
        // real-time module, inside the portal, asks the portal's own Realtime interface for
        // three properties and waits 2 s for each, with the portal's main thread held meanwhile.
        // OpenPipeWireRemote then took 6.03 s, 19 to 23 times in 30 capture rebuilds, and a client
        // that waits 3 s for its resize reconnected. Called first it took 8 ms, 30 times in 30.
        let video_fd = {
            use std::os::fd::AsRawFd;
            let fd = screencast
                .open_pipe_wire_remote(
                    &session,
                    ashpd::desktop::screencast::OpenPipeWireRemoteOptions::default(),
                )
                .await
                .context("Failed to open PipeWire remote for libei video")?;
            let raw = fd.as_raw_fd();
            // Ownership transfers to the display pipeline downstream (from_raw_fd);
            // forget here so this scope does not close it.
            std::mem::forget(fd);
            raw
        };
        // Saved only now: a token from a session that produced no streams must
        // never be stored, or the next start restores that same empty selection.
        if let Some(ref token) = new_token {
            info!("libei: Received restore token ({} chars)", token.len());
            if let Some(tm) = token_manager
                && let Err(e) = tm.save_token("libei-default", token).await
            {
                warn!("libei: Failed to save restore token: {}", e);
            }
        } else {
            debug!("[libei] No restore token in response (portal may not support persistence)");
        }
        info!(
            fd = video_fd,
            streams = video_streams.len(),
            "libei: acquired video via ScreenCast on the RemoteDesktop session"
        );

        Ok(PortalCapture {
            session,
            remote_desktop,
            cursor_mode,
            streams: video_streams,
            video_fd,
            session_tag,
            restore_token: new_token,
        })
    }
}

impl LibeiStrategy {
    async fn open_session(&self, use_restore_token: bool) -> Result<Arc<dyn SessionHandle>> {
        info!("libei: Creating session with Portal RemoteDesktop + EIS");
        let capture = Box::pin(open_portal_capture(
            self.token_manager.as_ref(),
            CaptureOpen::Startup {
                use_restore_token,
                preferred: self.capture_cursor,
            },
        ))
        .await?;

        let handle = Arc::new_cyclic(|self_ref| LibeiSessionHandleImpl {
            self_ref: self_ref.clone(),
            eis_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            emulation_sequence: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            portal_session: Arc::new(RwLock::new(Arc::new(capture.session))),
            session_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            closed_watch: std::sync::Mutex::new(None),
            remote_desktop: Arc::new(capture.remote_desktop),
            token_manager: self.token_manager.clone(),
            restore_token: std::sync::Mutex::new(capture.restore_token),
            context: Arc::new(RwLock::new(None)),
            connection: Arc::new(Mutex::new(None)),
            seats: Arc::new(Mutex::new(HashMap::new())),
            devices: Arc::new(EisDevices::new(0)),
            streams: Arc::new(Mutex::new(capture.streams)),
            video_fd: std::sync::atomic::AtomicI32::new(capture.video_fd),
            portal_cursor_mode: capture.cursor_mode,
            capture_cursor_mode: capture.cursor_mode.into(),
            health_reporter: Arc::new(std::sync::OnceLock::new()),
            eis_activated: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            activating: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            activation_wait_expired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            touch: self.touch,
        });
        handle.watch_session_closed(capture.session_tag).await;

        Ok(handle as Arc<dyn SessionHandle>)
    }
}

impl LibeiSessionHandleImpl {
    /// Listen for the portal closing the current session.
    ///
    /// Without this, when the portal backend (kwin/mutter/wlr) decides to kill the session, we keep
    /// using a dead handle and the cascade surfaces ~7s later as mstsc TCP RST or PipeWire stream
    /// death with no visible cause in our logs. The listener belongs to one session: A capture
    /// rebuild closes that session on purpose, bumps `session_generation` and stops the listener, and
    /// a Closed that still arrives from it is not a failure. The health reporter is shared with the
    /// listener because the server sets it only after the session is created.
    async fn watch_session_closed(&self, session_tag: String) {
        let session = Arc::clone(&*self.portal_session.read().await);
        let generation = self
            .session_generation
            .load(std::sync::atomic::Ordering::Acquire);
        let current_generation = Arc::clone(&self.session_generation);
        let closed_reporter = Arc::clone(&self.health_reporter);
        let task = tokio::spawn(async move {
            let mut closed_stream = match session.receive_closed().await {
                Ok(s) => s,
                Err(e) => {
                    warn!(
                        session_tag = %session_tag,
                        error = %e,
                        "[libei] Failed to subscribe to Session.Closed signal"
                    );
                    return;
                }
            };
            info!(
                session_tag = %session_tag,
                "[libei] Subscribed to Portal Session.Closed signal"
            );
            match closed_stream.next().await {
                Some(_)
                    if current_generation.load(std::sync::atomic::Ordering::Acquire)
                        != generation =>
                {
                    debug!(session_tag = %session_tag, "[libei] A replaced portal session closed");
                }
                Some(payload) => {
                    error!(
                        session_tag = %session_tag,
                        payload = ?payload,
                        "[libei] PORTAL SESSION CLOSED by backend — input/EIS path is now dead"
                    );
                    // The portal is still there to send this, so the session was ended on
                    // purpose: someone at the computer stopped it (KDE's Remote Control
                    // indicator, End). It must not be restored with the stored token without
                    // asking, unless the desktop locked. A crashed portal sends nothing; its bus
                    // name goes instead.
                    crate::session::strategy::session_closed_unasked().await;
                    if let Some(reporter) = closed_reporter.get() {
                        reporter.report(HealthEvent::SessionInvalidated {
                            reason: "the portal closed the libei session".into(),
                        });
                    }
                }
                None => {
                    warn!(
                        session_tag = %session_tag,
                        "[libei] Portal Session.Closed stream ended without a Closed event (D-Bus connection lost?)"
                    );
                }
            }
        });
        if let Some(previous) = self
            .closed_watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(task.abort_handle())
        {
            previous.abort();
        }
    }

    /// Forget the EIS connection on purpose, so the next activation connects to the current portal
    /// session. Bumping the generation keeps the old connection's event pump from reporting it lost.
    async fn drop_eis(&self) {
        use std::sync::atomic::Ordering;

        self.eis_generation.fetch_add(1, Ordering::AcqRel);
        self.eis_activated.store(false, Ordering::Release);
        self.devices.clear().await;
        self.seats.lock().await.clear();
        *self.context.write().await = None;
        *self.connection.lock().await = None;
    }
}

/// Read EIS events for the lifetime of one EIS connection, after the setup
/// burst. Ends when the handle is dropped, or when the server disconnects or
/// the stream ends, which marks that connection lost.
async fn pump_eis_events(
    handle: std::sync::Weak<LibeiSessionHandleImpl>,
    mut events: EisEventStream,
    generation: u64,
) {
    let reason = loop {
        let Some(item) = events.next().await else {
            break "EIS event stream ended".to_string();
        };
        let Some(this) = handle.upgrade() else {
            return;
        };
        // A capture rebuild retires the connection on purpose (drop_eis bumps the generation and
        // forgets its seats); what the compositor still sends on it is the teardown of devices the
        // handle no longer has.
        if this
            .eis_generation
            .load(std::sync::atomic::Ordering::Acquire)
            != generation
        {
            return;
        }
        match item {
            Ok(PendingRequestResult::Request(event)) => {
                debug!("[libei] EIS event: {event:?}");
                if let ei::Event::Connection(
                    _,
                    ei::connection::Event::Disconnected {
                        reason,
                        explanation,
                        ..
                    },
                ) = &event
                {
                    break format!(
                        "server disconnected ({reason:?}{})",
                        explanation
                            .as_deref()
                            .map(|e| format!(": {e}"))
                            .unwrap_or_default()
                    );
                }
                if let Err(e) = this.handle_event(event).await {
                    warn!("[libei] Failed to handle EIS event: {e:#}");
                }
            }
            Ok(PendingRequestResult::ParseError(msg)) => {
                warn!("[libei] EIS parse error: {msg}");
            }
            Ok(PendingRequestResult::InvalidObject(id)) => {
                debug!("[libei] EIS event for invalid object {id}");
            }
            Err(e) => break format!("EIS event stream error: {e}"),
        }
    };
    if let Some(this) = handle.upgrade() {
        this.mark_eis_lost(generation, reason).await;
    }
}

/// Seat data for EIS seats
#[derive(Default)]
struct SeatData {
    name: Option<String>,
    capabilities: HashMap<String, u64>,
}

/// libei session handle implementation
///
/// Implements SessionHandle trait using event-driven EIS protocol.
/// The context and devices are behind RwLock to allow replacement
/// during EIS session recovery (when the EIS socket dies due to
/// compositor idle timeout).
pub struct LibeiSessionHandleImpl {
    /// Portal session (alive for server lifetime, holds permissions); replaced only by a capture
    /// rebuild
    portal_session: Arc<RwLock<Arc<ashpd::desktop::Session<RemoteDesktop>>>>,
    /// Bumped when a capture rebuild closes the portal session on purpose
    session_generation: Arc<std::sync::atomic::AtomicU64>,
    /// The current session's Closed listener, stopped when the session is replaced
    closed_watch: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    /// RemoteDesktop proxy for calling ConnectToEIS; the proxy isn't tied to one session
    remote_desktop: Arc<RemoteDesktop>,
    /// Where the restore token lives, for reopening the capture without the portal's dialog
    token_manager: Option<Arc<Tokens>>,
    /// The token the current capture's Start handed back, the one a rebuild opens the next capture
    /// with. None when the portal gave none or a rebuild used it up without a new one: Then the
    /// capture can't be rebuilt, and nothing is closed for one.
    restore_token: std::sync::Mutex<Option<String>>,
    /// EIS context — None until activate_input() is called
    context: Arc<RwLock<Option<ei::Context>>>,
    /// EIS connection — None until activated
    connection: Arc<Mutex<Option<ei::Connection>>>,
    /// Seat tracking (populated by event loop after activation)
    seats: Arc<Mutex<HashMap<ei::Seat, SeatData>>>,
    /// Input devices (populated by event loop after activation)
    devices: Arc<EisDevices>,
    /// Video streams from ScreenCast on this same RemoteDesktop session (#51)
    streams: Arc<Mutex<Vec<StreamInfo>>>,
    /// PipeWire FD for the video streams, opened on this session (#51)
    video_fd: std::sync::atomic::AtomicI32,
    /// Cursor mode the attached ScreenCast was asked for, as the portal names it, so a rebuilt
    /// capture asks for the same one
    portal_cursor_mode: CursorMode,
    health_reporter: Arc<std::sync::OnceLock<HealthReporter>>,
    /// Whether EIS has been activated (ConnectToEIS called)
    eis_activated: Arc<std::sync::atomic::AtomicBool>,
    /// Prevent concurrent activation
    activating: Arc<std::sync::atomic::AtomicBool>,
    /// Set when an input event gave up waiting for activation; cleared when
    /// an activation succeeds.
    activation_wait_expired: Arc<std::sync::atomic::AtomicBool>,
    /// Cursor mode the attached ScreenCast was asked for.
    capture_cursor_mode: crate::session::strategy::CursorMode,
    /// Lets the post-setup event pump reach the handle without keeping it alive.
    self_ref: std::sync::Weak<LibeiSessionHandleImpl>,
    /// Bumped on every activation, so a pump left over from a previous EIS
    /// connection cannot mark the current one lost when its stream ends.
    eis_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Sequence number for start_emulating; libei's own client increments
    /// it on every call.
    emulation_sequence: Arc<std::sync::atomic::AtomicU32>,
    /// Whether touch input is on, so the seat's touchscreen is bound.
    touch: bool,
}

/// Longest an input event waits for EIS activation to finish on connect.
const ACTIVATION_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

impl LibeiSessionHandleImpl {
    /// Wait briefly for EIS activation before injecting.
    ///
    /// The display pipeline starts activation when a client connects, but the
    /// client sends its first input (typically the lock-key sync) within a
    /// few milliseconds, sometimes before activation has begun. Without this,
    /// those events failed as "not ready", were lost, and counted toward the
    /// input handler's recovery threshold. Activation normally completes in
    /// ~10-20 ms, so the wait is bounded; it never starts an activation
    /// itself, so a session whose activation keeps failing cannot turn every
    /// input event into a new ConnectToEIS attempt. After one wait runs out it
    /// stops waiting until an activation succeeds.
    async fn wait_for_activation(&self) {
        use std::sync::atomic::Ordering;

        if self.eis_activated.load(Ordering::Acquire)
            || self.activation_wait_expired.load(Ordering::Acquire)
        {
            return;
        }
        let deadline = tokio::time::Instant::now() + ACTIVATION_WAIT;
        while !self.eis_activated.load(Ordering::Acquire) {
            if tokio::time::Instant::now() >= deadline {
                self.activation_wait_expired.store(true, Ordering::Release);
                debug!(wait = ?ACTIVATION_WAIT, "[libei] Input arrived and EIS is still not active; injecting without waiting further");
                return;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
        }
    }

    /// Activate EIS: call ConnectToEIS, handshake, and set up devices.
    ///
    /// Called on-demand when the first RDP client connects (via activate_input).
    /// This prevents the EIS socket from dying due to compositor idle timeout.
    async fn activate_eis(&self) -> Result<()> {
        // Prevent concurrent activation
        if self
            .activating
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            // Another task is already activating — wait for it
            while self.activating.load(std::sync::atomic::Ordering::Acquire) {
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }
            return Ok(());
        }

        struct ActivationGuard(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for ActivationGuard {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _guard = ActivationGuard(Arc::clone(&self.activating));

        if self
            .eis_activated
            .load(std::sync::atomic::Ordering::Acquire)
        {
            // Check if socket is still alive
            let ctx = self.context.read().await;
            if let Some(ref c) = *ctx {
                if c.flush().is_ok() {
                    return Ok(());
                }
                warn!("[libei] EIS socket dead on reactivation, creating new session");
            }
            drop(ctx);
            // Socket is dead — reset state for fresh activation
            self.devices.clear().await;
            self.seats.lock().await.clear();
            self.eis_activated
                .store(false, std::sync::atomic::Ordering::Release);
        }

        info!("[libei] Activating EIS — calling ConnectToEIS");

        let session = self.portal_session.read().await;
        let fd = self
            .remote_desktop
            .connect_to_eis(
                &session,
                ashpd::desktop::remote_desktop::ConnectToEISOptions::default(),
            )
            .await
            .context("ConnectToEIS failed")?;
        drop(session);

        let stream = UnixStream::from(fd);
        let context = ei::Context::new(stream).context("Failed to create EIS context")?;

        let mut events =
            EisEventStream::new(context.clone()).context("Failed to create EIS event stream")?;

        let handshake_resp = ei_handshake(&mut events, "lamco-rdp-server", HANDSHAKE_TIMEOUT)
            .await
            .context("EIS handshake failed")?;

        info!("[libei] EIS handshake complete");

        if let Err(e) = context.flush() {
            warn!("[libei] Context flush after handshake failed: {}", e);
        }

        // Store context
        {
            let mut ctx = self.context.write().await;
            *ctx = Some(context);
        }
        *self.connection.lock().await = Some(handshake_resp.connection);
        *self.devices.last_serial.lock().await = handshake_resp.serial;
        self.devices.device_version.store(
            handshake_resp
                .negotiated_interfaces
                .get("ei_device")
                .copied()
                .unwrap_or(0),
            std::sync::atomic::Ordering::Relaxed,
        );

        // Process the seat+device setup burst, ending on a deterministic
        // barrier rather than a quiet-time guess. `seat.done` issues bind +
        // connection.sync(); per the EI protocol the server emits its
        // ei_callback.done only after every event resulting from those prior
        // requests (the whole seat/device/resumed burst) has been sent, so the
        // callback.done is our reliable "setup drained" signal regardless of how
        // long the burst takes. The per-event timeout is a 3s failsafe only (the
        // old 500ms quiet-timeout could cut off a slow burst — the suspected
        // cause of the GNOME 46 zero-devices failure).
        loop {
            match tokio::time::timeout(tokio::time::Duration::from_secs(3), events.next()).await {
                Ok(Some(Ok(PendingRequestResult::Request(event)))) => {
                    let sync_barrier_reached = matches!(
                        &event,
                        ei::Event::Callback(_, ei::callback::Event::Done { .. })
                    );
                    self.handle_event(event).await?;
                    if sync_barrier_reached {
                        debug!("[libei] setup sync barrier reached — device burst drained");
                        break;
                    }
                }
                Ok(Some(Ok(PendingRequestResult::ParseError(msg)))) => {
                    warn!("[libei] EIS parse error during setup: {}", msg);
                }
                Ok(Some(Ok(PendingRequestResult::InvalidObject(id)))) => {
                    debug!("[libei] Invalid object during setup: {}", id);
                }
                Ok(Some(Err(e))) => {
                    error!("[libei] EIS event stream error during setup: {}", e);
                    return Err(e.into());
                }
                Ok(None) => {
                    // Stream EOF — setup complete
                    debug!("[libei] Event stream EOF during setup");
                    break;
                }
                Err(_) => {
                    warn!("[libei] setup barrier failsafe timeout (3s) — sync never completed");
                    break;
                }
            }
        }

        info!("[libei] EIS setup complete — devices ready for input injection");
        self.eis_activated
            .store(true, std::sync::atomic::Ordering::Release);
        self.activation_wait_expired
            .store(false, std::sync::atomic::Ordering::Release);

        if let Some(r) = self.health_reporter.get() {
            r.report(HealthEvent::EisStreamRecovered);
        }

        // The server keeps talking after setup: it pings, pauses and resumes
        // devices, and can destroy a device and offer a replacement (KWin
        // does this on the first pointer move of a session). Unread, those
        // events left injection aimed at a destroyed device, which KWin
        // ignores ("Event for destroyed device").
        let generation = self
            .eis_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        tokio::spawn(pump_eis_events(self.self_ref.clone(), events, generation));

        Ok(())
    }

    /// The EIS connection is gone: forget its devices so the next input
    /// event reactivates EIS instead of writing to a dead socket. Ignored
    /// when `generation` belongs to an older activation.
    async fn mark_eis_lost(&self, generation: u64, reason: String) {
        use std::sync::atomic::Ordering;

        if self.eis_generation.load(Ordering::Acquire) != generation {
            return;
        }
        warn!("[libei] EIS connection lost: {reason}");
        self.eis_activated.store(false, Ordering::Release);
        self.devices.clear().await;
        self.seats.lock().await.clear();
        if let Some(r) = self.health_reporter.get() {
            r.report(HealthEvent::EisStreamEnded { reason });
        }
    }

    async fn handle_event(&self, event: ei::Event) -> Result<()> {
        match event {
            ei::Event::Connection(_connection, request) => match request {
                ei::connection::Event::Seat { seat } => {
                    debug!("[libei] Seat added");
                    let mut seats = self.seats.lock().await;
                    seats.insert(seat, SeatData::default());
                }
                ei::connection::Event::Ping { ping } => {
                    ping.done(0);
                    if let Some(ref ctx) = *self.context.read().await {
                        let _ = ctx.flush();
                    }
                }
                _ => {}
            },

            ei::Event::Seat(seat, ei::seat::Event::Destroyed { serial }) => {
                *self.devices.last_serial.lock().await = serial;
                self.seats.lock().await.remove(&seat);
                info!("[libei] Seat destroyed by the server");
            }

            ei::Event::Seat(seat, request) => {
                let mut seats = self.seats.lock().await;
                let Some(data) = seats.get_mut(&seat) else {
                    warn!("[libei] Received event for unknown seat, ignoring");
                    return Ok(());
                };

                match request {
                    ei::seat::Event::Name { name } => {
                        data.name = Some(name.clone());
                        debug!("[libei] Seat name: {}", name);
                    }
                    ei::seat::Event::Capability { mask, interface } => {
                        data.capabilities.insert(interface.clone(), mask);
                        debug!("[libei] Seat capability: {} (mask: {})", interface, mask);
                    }
                    ei::seat::Event::Done => {
                        let caps = eis_common::seat_bind_mask(&data.capabilities, self.touch);
                        seat.bind(caps);
                        if let Some(ref conn) = *self.connection.lock().await {
                            conn.sync(1);
                        }
                        if let Some(ref ctx) = *self.context.read().await {
                            let _ = ctx.flush();
                        }

                        info!(
                            "libei: Seat '{}' ready with capabilities: {:?}",
                            data.name.as_deref().unwrap_or("unknown"),
                            data.capabilities.keys().collect::<Vec<_>>()
                        );
                    }
                    ei::seat::Event::Device { device } => {
                        debug!("[libei] Device added to seat");
                        let mut devs = self.devices.all.lock().await;
                        devs.insert(
                            device,
                            DeviceData {
                                seat: Some(seat.clone()),
                                ..Default::default()
                            },
                        );
                    }
                    _ => {}
                }
            }

            // Frames carry the serial of the last server event, whichever
            // event that was (KWin sends keyboard modifiers with one).
            ei::Event::Keyboard(_, ei::keyboard::Event::Modifiers { serial, .. }) => {
                *self.devices.last_serial.lock().await = serial;
            }

            ei::Event::Device(device, ei::device::Event::Destroyed { serial }) => {
                *self.devices.last_serial.lock().await = serial;
                let removed = self.devices.remove_device(&device).await;
                info!(
                    "[libei] Device '{}' destroyed by the server",
                    removed.and_then(|d| d.name).as_deref().unwrap_or("unknown")
                );
            }

            ei::Event::Device(device, request) => {
                let mut devs = self.devices.all.lock().await;
                let Some(data) = devs.get_mut(&device) else {
                    warn!("[libei] Received event for unknown device, ignoring");
                    return Ok(());
                };

                match request {
                    ei::device::Event::Name { name } => {
                        data.name = Some(name.clone());
                        debug!("[libei] Device name: {}", name);
                    }
                    ei::device::Event::DeviceType { device_type } => {
                        data.device_type = Some(device_type);
                        debug!("[libei] Device type: {:?}", device_type);
                    }
                    ei::device::Event::Interface { object } => {
                        let interface_name = object.interface().to_owned();
                        data.interfaces.insert(interface_name.clone(), object);
                        info!("[libei] Device interface: {}", interface_name);
                    }
                    ei::device::Event::Region {
                        offset_x,
                        offset_y,
                        width,
                        hight,
                        scale,
                    } => {
                        info!(
                            "[libei] Device region: {}x{} at ({},{}) scale={}",
                            width, hight, offset_x, offset_y, scale
                        );
                        data.regions.push(eis_common::DeviceRegion {
                            x: offset_x,
                            y: offset_y,
                            width,
                            height: hight,
                            scale,
                        });
                    }
                    ei::device::Event::Done => {
                        // Assign device roles (keyboard, pointer, touch).
                        // start_emulating is called in Resumed, not here --
                        // calling it in Done + Resumed causes KWin to reject
                        // the second call with "Invalid device state 3"
                        // and disconnect the client.
                        eis_common::assign_device_roles(&device, data, &self.devices).await;
                        // v3 devices require ready() after done before the
                        // server will emit resumed (and thus start_emulating).
                        if eis_common::eis_device_ready(&self.devices, &device)
                            && let Some(ref ctx) = *self.context.read().await
                        {
                            let _ = ctx.flush();
                        }
                        info!(
                            "[libei] Device '{}' setup complete",
                            data.name.as_deref().unwrap_or("unknown"),
                        );
                    }
                    ei::device::Event::Resumed { serial } => {
                        *self.devices.last_serial.lock().await = serial;
                        // start_emulating(last_serial, sequence): the serial
                        // of the last server event, and a counter of our own.
                        let sequence = self
                            .emulation_sequence
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            .wrapping_add(1);
                        device.start_emulating(serial, sequence);
                        if let Some(ref ctx) = *self.context.read().await {
                            let _ = ctx.flush();
                        }
                        info!("[libei] Device resumed and emulating (serial={})", serial);
                    }
                    ei::device::Event::Paused { serial } => {
                        // The server drops events for a paused device; the
                        // next Resumed restarts emulation.
                        *self.devices.last_serial.lock().await = serial;
                        info!(
                            "[libei] Device '{}' paused by the server (serial={})",
                            data.name.as_deref().unwrap_or("unknown"),
                            serial
                        );
                    }
                    _ => {}
                }
            }

            // Response to `connection.sync()`. We do not yet gate readiness on
            // it (see the reis/EIS roadmap), but consuming it explicitly makes
            // the handshake sequence observable rather than swallowed.
            ei::Event::Callback(_callback, ei::callback::Event::Done { callback_data }) => {
                tracing::debug!("[libei] sync callback done (data={callback_data})");
            }

            _ => {}
        }

        Ok(())
    }
}

#[async_trait]
impl SessionHandle for LibeiSessionHandleImpl {
    fn set_health_reporter(&self, reporter: HealthReporter) {
        let _ = self.health_reporter.set(reporter);
    }

    fn pipewire_access(&self) -> PipeWireAccess {
        // Video is acquired via ScreenCast on this same RemoteDesktop session (#51).
        PipeWireAccess::FileDescriptor(self.video_fd.load(std::sync::atomic::Ordering::Acquire))
    }

    fn can_rebuild_capture(&self) -> bool {
        self.restore_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    async fn close_capture(&self) -> Result<()> {
        self.session_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if let Some(watch) = self
            .closed_watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            watch.abort();
        }
        self.drop_eis().await;
        let session = Arc::clone(&*self.portal_session.read().await);
        info!("[libei] Closing the portal session");
        session
            .close()
            .await
            .context("Failed to close the portal session for a capture rebuild")
    }

    async fn reopen_capture(&self) -> Result<crate::session::strategy::RebuiltCapture> {
        // Taken, not copied: The portal takes a token when it's presented, so whatever happens to
        // this attempt it can't open another capture.
        let restore_token = self
            .restore_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .context("libei: No restore token to rebuild the capture with")?;
        let capture = Box::pin(open_portal_capture(
            self.token_manager.as_ref(),
            CaptureOpen::Rebuild {
                restore_token,
                cursor_mode: self.portal_cursor_mode,
            },
        ))
        .await?;
        *self
            .restore_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = capture.restore_token;
        *self.portal_session.write().await = Arc::new(capture.session);
        *self.streams.lock().await = capture.streams.clone();
        self.video_fd
            .store(capture.video_fd, std::sync::atomic::Ordering::Release);
        self.watch_session_closed(capture.session_tag).await;
        info!("[libei] Capture rebuilt on a new portal session");
        Ok(crate::session::strategy::RebuiltCapture {
            pipewire_fd: capture.video_fd,
            streams: capture.streams,
        })
    }

    fn streams(&self) -> Vec<StreamInfo> {
        futures::executor::block_on(async { self.streams.lock().await.clone() })
    }

    async fn update_streams(&self, streams: Vec<StreamInfo>) {
        *self.streams.lock().await = streams;
    }

    fn session_type(&self) -> SessionType {
        SessionType::Libei
    }

    fn capture_cursor_mode(&self) -> Option<crate::session::strategy::CursorMode> {
        Some(self.capture_cursor_mode)
    }

    async fn activate_input(&self) -> Result<()> {
        self.activate_eis().await
    }

    async fn notify_keyboard_keycode(&self, keycode: i32, pressed: bool) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_keyboard_keycode(&self.context, &self.devices, keycode, pressed).await
    }

    async fn notify_keyboard_keysym(&self, keysym: u32, pressed: bool) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_text_keysym(&self.context, &self.devices, keysym, pressed).await
    }

    async fn notify_pointer_motion_absolute(&self, stream_id: u32, x: f64, y: f64) -> Result<()> {
        self.wait_for_activation().await;
        let stream_offset = self
            .streams
            .lock()
            .await
            .iter()
            .find(|s| s.node_id == stream_id)
            .map(|s| (s.position_x as f64, s.position_y as f64));
        eis_common::eis_pointer_motion_absolute(&self.context, &self.devices, x, y, stream_offset)
            .await
    }

    async fn notify_pointer_button(&self, button: i32, pressed: bool) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_pointer_button(&self.context, &self.devices, button, pressed).await
    }

    async fn notify_pointer_axis(&self, dx: f64, dy: f64) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_pointer_axis(&self.context, &self.devices, dx, dy).await
    }

    async fn notify_pointer_axis_discrete(&self, dx: i32, dy: i32) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_pointer_axis_discrete(&self.context, &self.devices, dx, dy).await
    }

    async fn notify_pointer_motion_relative(&self, dx: f64, dy: f64) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_pointer_motion_relative(&self.context, &self.devices, dx, dy).await
    }

    async fn stage_pointer_motion_relative(&self, dx: f64, dy: f64) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::stage_pointer_motion_relative(&self.devices, dx, dy).await
    }

    async fn stage_pointer_button(&self, button: i32, pressed: bool) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::stage_pointer_button(&self.devices, button, pressed).await
    }

    async fn stage_pointer_axis(&self, dx: f64, dy: f64) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::stage_pointer_axis(&self.devices, dx, dy).await
    }

    async fn stage_pointer_axis_discrete(&self, dx_120: i32, dy_120: i32) -> Result<()> {
        self.wait_for_activation().await;
        // dx_120/dy_120 are already in 120-units-per-detent -- the same
        // convention ei_scroll.scroll_discrete uses, passed straight
        // through (mirrors notify_pointer_axis_discrete above).
        eis_common::stage_pointer_axis_discrete(&self.devices, dx_120, dy_120).await
    }

    async fn commit_input_batch(&self) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::commit_pointer_frame(&self.context, &self.devices).await
    }

    async fn notify_touch_down(&self, _stream_id: u32, slot: u32, x: f64, y: f64) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_touch_down(&self.context, &self.devices, slot, x, y).await
    }

    async fn notify_touch_motion(&self, _stream_id: u32, slot: u32, x: f64, y: f64) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_touch_motion(&self.context, &self.devices, slot, x, y).await
    }

    async fn notify_touch_up(&self, slot: u32) -> Result<()> {
        self.wait_for_activation().await;
        eis_common::eis_touch_up(&self.context, &self.devices, slot).await
    }

    fn clipboard_source(&self) -> crate::session::strategy::ClipboardSource {
        crate::session::strategy::ClipboardSource::None
    }

    #[cfg(feature = "wl-clipboard")]
    async fn build_clipboard(
        &self,
        _portal_fallback: Option<crate::session::strategy::ClipboardComponents>,
    ) -> Option<std::sync::Arc<dyn crate::clipboard::provider::ClipboardProvider>> {
        // Wayland data-control clipboard (wl-clipboard-rs) — no second Portal
        // session, so libei keeps EIS input without the duplicate-session
        // permission prompt / input-routing coupling.
        Some(std::sync::Arc::new(
            crate::clipboard::providers::WlClipboardProvider::new(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "Requires Portal RemoteDesktop"]
    async fn test_libei_availability() {
        let available = LibeiStrategy::is_available().await;
        println!("libei available: {available}");
    }

    #[tokio::test]
    #[ignore = "Requires active Portal session and user approval"]
    async fn test_create_session() {
        if !LibeiStrategy::is_available().await {
            println!("Skipping: libei not available");
            return;
        }

        let strategy = LibeiStrategy::new(None, None);
        match strategy.create_session().await {
            Ok(session) => {
                assert_eq!(session.session_type(), SessionType::Libei);
                println!("libei session created successfully");

                // Give event loop time to discover devices
                tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            }
            Err(e) => {
                println!("libei session creation failed: {e}");
            }
        }
    }
}
