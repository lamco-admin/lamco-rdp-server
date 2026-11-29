//! Attaching the desktop session to a server that is already built, and listening.
//!
//! The server binds its listener before it asks the desktop for anything: A portal's permission
//! dialog can wait for someone at the host for minutes, and a client refused at TCP meanwhile
//! can't tell a busy server from a broken one. So `LamcoRdpServer::new` builds everything that
//! doesn't need the session (the display, input and clipboard handlers with nothing behind them,
//! TLS, the RDP server itself), and this step runs beside the accept loop: It loads the restore
//! token, picks the strategy, creates the session (where the dialog appears), and hands the
//! capture, input and clipboard to the handlers. Until it's done the login gate shows a signed-in
//! client a notice saying what the server waits for.

use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use super::{
    LamcoDisplayHandler, LamcoInputHandler, capture_uses_dmabuf,
    display_handler::{self, CaptureSource},
    offers_display_control, orientation_calibration, permission_declined, spawn_session_loss_watch,
};
use crate::{
    clipboard::ClipboardOrchestrator,
    config::{Config, is_flatpak},
    dbus::events::ServerEvent,
    health::{HealthReporter, HealthSubscriber},
    login::Notice,
    services::ServiceRegistry,
    session::{LateSession, PipeWireAccess, SessionStrategySelector, SessionType},
};

/// The Portal RemoteDesktop session the server closes when it stops.
pub(super) type PortalSession = Arc<
    tokio::sync::RwLock<ashpd::desktop::Session<ashpd::desktop::remote_desktop::RemoteDesktop>>,
>;

/// Everything the attach step needs from the server it attaches to. Cloned to attach again when
/// the session is lost and can be opened anew with the stored permission.
#[derive(Clone)]
pub(super) struct AttachContext {
    pub config: Arc<Config>,
    pub capabilities: crate::compositor::CompositorCapabilities,
    pub service_registry: Arc<ServiceRegistry>,
    pub health_reporter: HealthReporter,
    pub health_subscriber: HealthSubscriber,
    pub shutdown_broadcast: Arc<tokio::sync::broadcast::Sender<()>>,
    pub event_tx: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
    pub rdp_events: tokio::sync::mpsc::UnboundedSender<ironrdp_server::ServerEvent>,
    pub display_handler: Arc<LamcoDisplayHandler>,
    pub input_handler: LamcoInputHandler,
    pub late_session: Arc<LateSession>,
    pub clipboard_manager: Option<Arc<Mutex<ClipboardOrchestrator>>>,
    pub portal_session: Arc<parking_lot::Mutex<Option<PortalSession>>>,
    /// Why the desktop can't be served, for run() to stop with: A decline, a failure, or the
    /// remote desktop stopped at the host.
    pub failure: Arc<parking_lot::Mutex<Option<anyhow::Error>>>,
    pub client_active: Arc<std::sync::atomic::AtomicBool>,
    pub output_control: bool,
    #[cfg(feature = "wayland")]
    pub compositor_probe: Option<crate::compositor::CompositorProbe>,
    /// When the session was lost and rebuilt or opened anew, kept across attaches so a portal
    /// that keeps dying is given up on.
    pub recoveries: Arc<parking_lot::Mutex<std::collections::VecDeque<std::time::Instant>>>,
    /// Tasks that belong to the current session (its Closed listeners), stopped before a new
    /// session replaces it.
    pub session_tasks: Arc<parking_lot::Mutex<Vec<tokio::task::AbortHandle>>>,
    /// The current session's loss watch, stopped when the session is let go on purpose.
    pub loss_watch: Arc<parking_lot::Mutex<Option<tokio::task::AbortHandle>>>,
    /// The stored-permission store, made at the first attach and kept for the ones after (a lost
    /// session opened anew, a session asked for again after it was let go): Making it asks the
    /// Secret portal, which waits 5 s where the wallet is locked.
    pub tokens: Arc<tokio::sync::OnceCell<Arc<crate::session::Tokens>>>,
}

/// The notice for the few seconds a session normally takes.
pub(super) fn starting_notice() -> Notice {
    Notice {
        title: "Starting the remote desktop".to_string(),
        lines: vec![format!(
            "The server is connecting to the desktop on {}. This takes a few seconds.",
            crate::login::host_name()
        )],
    }
}

/// The notice once the session has taken long enough that a permission dialog is probably open
/// on the host's screen, with what someone there has to do on this desktop.
pub(super) fn waiting_notice(compositor: &crate::compositor::CompositorType) -> Notice {
    use crate::compositor::CompositorType;
    let instruction = match compositor {
        CompositorType::Gnome { .. } => {
            "Someone at the computer must allow remote desktop in the dialog on its screen, and \
             leave remembering on so it isn't asked again."
        }
        CompositorType::Kde { .. } => {
            "Someone at the computer must choose Approve in the Remote Control dialog on its \
             screen, with Allow restoring on future sessions ticked so it isn't asked again."
        }
        CompositorType::Cosmic => {
            "Someone at the computer must pick the screen in the Allow remote control dialog on \
             its screen, then choose Always allow. Allow once lasts only until the server stops."
        }
        CompositorType::Hyprland { .. } => {
            "Someone at the computer must pick the screen to share in Hyprland's share picker."
        }
        _ => {
            "Someone at the computer must answer the screen-sharing dialog on its screen, or pick \
             the screen to share in its chooser."
        }
    };
    Notice {
        title: format!(
            "Waiting for permission on {}'s screen",
            crate::login::host_name()
        ),
        lines: vec![
            instruction.to_string(),
            "This screen changes to the desktop as soon as it's allowed.".to_string(),
        ],
    }
}

/// The notice while the desktop is locked: GNOME closes the remote desktop as it locks and allows
/// none until it's unlocked.
pub(super) fn locked_notice(unlocks_at_sign_in: bool) -> Notice {
    let how = if unlocks_at_sign_in {
        "Reconnect and sign in to unlock it, or unlock it at the computer."
    } else {
        "It comes back here when someone unlocks it at the computer."
    };
    Notice {
        title: format!("The desktop on {} is locked", crate::login::host_name()),
        lines: vec![
            "The screen locked, and the desktop doesn't share its screen while it's locked."
                .to_string(),
            how.to_string(),
        ],
    }
}

/// The notice while the desktop's session isn't the one on screen ("Switch user"): GNOME paints
/// nothing for it then. `brings_back_at_sign_in` is whether a client's sign-in switches back to it,
/// which it does only from a login screen.
pub(super) fn off_screen_notice(brings_back_at_sign_in: bool) -> Notice {
    let how = if brings_back_at_sign_in {
        "Reconnect and sign in to switch back to it, or switch back to it at the computer."
    } else {
        "It comes back here when someone switches back to it at the computer."
    };
    Notice {
        title: format!(
            "The desktop on {} isn't on screen",
            crate::login::host_name()
        ),
        lines: vec![
            "Someone switched to another session at the computer, and the desktop doesn't share \
             its screen while another session is showing."
                .to_string(),
            how.to_string(),
        ],
    }
}

/// Wait until the desktop can be shared, showing clients why it can't meanwhile: locked, or not
/// on screen.
pub(crate) async fn wait_for_desktop() {
    let unlocks = crate::session::desktop_lock::unlocks_at_sign_in();
    crate::session::desktop_lock::wait_ready(|state| {
        use crate::session::desktop_lock::Readiness;
        let notice = match state {
            Readiness::OffScreen { greeter } => off_screen_notice(unlocks && greeter),
            _ => locked_notice(unlocks),
        };
        crate::login::gate().show_notice(notice);
    })
    .await;
}

/// The notice while a lost capture is rebuilt in this server.
pub(super) fn reconnecting_notice() -> Notice {
    Notice {
        title: "Reconnecting to the desktop".to_string(),
        lines: vec![format!(
            "The connection to the desktop on {} was lost, and the server is opening it again. \
             The desktop comes back here in a few seconds.",
            crate::login::host_name()
        )],
    }
}

/// The notice after someone at the host stopped the remote desktop while it was in use.
pub(super) fn ended_notice() -> Notice {
    Notice {
        title: format!(
            "Remote desktop was stopped on {}'s screen",
            crate::login::host_name()
        ),
        lines: vec![
            "Someone at the computer ended remote control, so this connection closes.".to_string(),
            "The server asks again only when it's started again.".to_string(),
        ],
    }
}

/// The notice after someone at the host declined.
pub(super) fn declined_notice() -> Notice {
    Notice {
        title: format!(
            "Remote desktop was declined on {}'s screen",
            crate::login::host_name()
        ),
        lines: vec![
            "Someone at the computer said no to remote control, so this connection closes."
                .to_string(),
            "The server asks again only when it's started again.".to_string(),
        ],
    }
}

/// The notice when the desktop's capture stream and the server share no picture format.
pub(super) fn no_common_format_notice() -> Notice {
    Notice {
        title: "The desktop's screen can't be shown".to_string(),
        lines: vec![format!(
            "The desktop on {} shares its screen in no picture format this server can take on \
             this machine. The server's log says which formats were offered.",
            crate::login::host_name()
        )],
    }
}

/// The notice when the session couldn't be created at all.
pub(super) fn failed_notice() -> Notice {
    Notice {
        title: "The remote desktop couldn't start".to_string(),
        lines: vec![format!(
            "The server couldn't get the desktop on {}. The server's log says why, and the \
             connection closes.",
            crate::login::host_name()
        )],
    }
}

/// Load the restore token, pick the strategy and create the session: The part of starting that
/// can raise a permission dialog and wait on it.
async fn create_session(
    ctx: &AttachContext,
) -> Result<(
    Arc<dyn crate::session::strategy::SessionHandle>,
    Arc<crate::session::Tokens>,
)> {
    let config = &ctx.config;
    let capabilities = &ctx.capabilities;

    let token_manager = Arc::clone(
        ctx.tokens
            .get_or_try_init(|| async {
                info!("Detecting deployment context and credential storage...");
                let deployment = crate::session::detect_deployment_context();
                info!("📦 Deployment: {}", deployment);

                let (storage_method, encryption, accessible) =
                    crate::session::detect_credential_storage(&deployment).await;
                info!(
                    "🔐 Credential Storage: {} (encryption: {}, accessible: {})",
                    storage_method, encryption, accessible
                );
                crate::session::Tokens::with_secret_portal(
                    storage_method,
                    config.security.secret_portal,
                )
                .await
                .map(Arc::new)
                .context("Failed to create Tokens")
            })
            .await?,
    );

    // A token that can't be read costs a permission prompt, never the start.
    let restore_token = match token_manager.load_token("default").await {
        Ok(token) => token,
        Err(e) => {
            warn!("Couldn't load the stored restore token ({e:#}); asking for permission again");
            None
        }
    };

    // The strategy isn't chosen yet. This is the portal-token route's stored permission; libei and
    // the ScreenCast routes keep their own and say what they found, and Mutter Direct needs none.
    if let Some(ref token) = restore_token {
        info!(
            "🎫 Stored permission for the portal-token route: present ({} chars)",
            token.len()
        );
    } else {
        info!("🎫 Stored permission for the portal-token route: none");
    }

    let cursor_mode = crate::session::strategy::CursorMode::from_settings(
        &config.video.cursor_mode,
        &config.cursor.mode,
    );

    // A desktop with nothing to capture through is told so in one sentence before any strategy
    // is tried. On Cinnamon the attempts used to end in "Mutter Direct API only available on
    // GNOME", on a desktop the same log had named GNOME.
    if capabilities.compositor.has_no_capture_interface()
        && !capabilities.portal.supports_screencast
        && !capabilities.portal.supports_remote_desktop
    {
        return Err(crate::server::DesktopNotShareable(
            capabilities.compositor.no_capture_message(),
        )
        .into());
    }

    // View-only mode: bypass strategy selector and use ScreenCast-only directly
    let strategy: Box<dyn crate::session::SessionStrategy> = if config.server.view_only {
        info!("View-only mode requested via configuration");
        Box::new(
            crate::session::strategies::ScreenCastOnlyStrategy::with_cursor_modes(
                capabilities.portal.available_cursor_modes.clone(),
            )
            .with_capture_cursor(cursor_mode)
            .with_tokens(Arc::clone(&token_manager)),
        )
    } else {
        info!("Selecting session strategy based on detected capabilities");

        // Resolve input protocol preference from config + compositor type
        let prefers_libei = config
            .input
            .resolve_for_compositor(&capabilities.compositor);
        info!(
            "Input protocol: {} (config={}, compositor={})",
            if prefers_libei {
                "libei/EIS"
            } else {
                "wlr-virtual-input"
            },
            config.input.effective_protocol(),
            capabilities.compositor,
        );

        // Capture-request pacing ceiling for the portal-generic strategy: the higher of the two
        // fps knobs the GUI exposes, so capture pacing never becomes the bottleneck below
        // whichever one the downstream frame-rate regulation actually wants to use.
        let capture_pacing_fps = config
            .video
            .target_fps
            .max(config.performance.adaptive_fps.max_fps);

        let configured_record_mode = crate::mutter::session_manager::RecordMode::from_config(
            &config.capture.gnome_record_mode,
        );
        let record_mode = configured_record_mode.resolve(capabilities.compositor.version());
        if configured_record_mode == crate::mutter::session_manager::RecordMode::Auto
            && matches!(
                capabilities.compositor,
                crate::compositor::CompositorType::Gnome { .. }
            )
        {
            info!(
                "GNOME record mode: auto -> {record_mode:?} (GNOME Shell {}; monitor needs \
                 Mutter 50.5+ or 51 for the mutter#3903 scanout fix)",
                capabilities.compositor.version().unwrap_or("unknown")
            );
        }

        SessionStrategySelector::with_keyboard_layout(
            Arc::clone(&ctx.service_registry),
            Arc::clone(&token_manager),
            config.input.keyboard_layout.clone(),
        )
        .with_input_protocol(prefers_libei)
        .with_capture_pacing_fps(capture_pacing_fps)
        .with_record_mode(record_mode)
        .with_virtual_is_platform(config.capture.gnome_virtual_is_platform)
        .with_touch(config.input.enable_touch)
        .with_prefer_no_dialog(config.server.prefer_no_dialog)
        .with_capture_cursor(cursor_mode)
        .select_strategy()
        .await
        .context("Failed to select session strategy")?
    };

    info!("🎯 Selected strategy: {}", strategy.name());

    info!("Creating session via selected strategy");
    // A view-only ScreenCast start with no stored permission asks the person, so an AccessDenied
    // there is their closing the picker (PickerClosed); anywhere else it stays a failure.
    let asks_person = strategy.name() == crate::session::strategies::ScreenCastOnlyStrategy::NAME
        && token_manager
            .load_token(crate::session::strategies::screencast_only::SCREENCAST_TOKEN)
            .await
            .ok()
            .flatten()
            .is_none();
    let created = strategy
        .create_session()
        .await
        .map_err(|e| crate::session::strategy::picker_closed_if_asked(e, asks_person));
    // GNOME refuses a new session while the screen is locked or another session is on screen
    // ("Session creation inhibited") and allows one again once that's over. Falling back to a
    // view-only share then left its dialog waiting behind the lock, and after the unlock, a share
    // with no keyboard or mouse; a client's sign-in unlocked the desktop for nothing (a start on
    // the locked arm64-desktop, 2026-11-29). Wait for the desktop as a session lost to a lock
    // does, showing clients why, and try the selected route once more.
    let created = match created {
        Err(e)
            if !permission_declined(&e)
                && crate::session::desktop_lock::readiness().await
                    != crate::session::desktop_lock::Readiness::Ready =>
        {
            info!(
                "The desktop is locked or not on screen, and '{}' didn't start ({e:#}): Waiting \
                 for the desktop, then trying it again",
                strategy.name()
            );
            wait_for_desktop().await;
            strategy
                .create_session()
                .await
                .map_err(|e| crate::session::strategy::picker_closed_if_asked(e, asks_person))
        }
        other => other,
    };
    let session = match created {
        Ok(handle) => handle,
        // Asking a person who just said no to remote control for a view-only share instead
        // doesn't take the answer (design 16).
        Err(declined) if permission_declined(&declined) => {
            return Err(declined)
                .context("The remote desktop permission was declined on the desktop");
        }
        Err(primary_err) => {
            // niri offers the RemoteDesktop portal's interface through xdg-desktop-portal-gnome
            // with nothing behind it (26.04; its pull request 1966 would add it), and hides its
            // own capture and input protocols from Flatpak's sandbox. The Flatpak there can only
            // watch, which is niri's state and not a fault of this start.
            let niri_flatpak = matches!(
                capabilities.compositor,
                crate::compositor::CompositorType::Niri { .. }
            ) && matches!(
                capabilities.deployment,
                crate::session::DeploymentContext::Flatpak
            );
            if niri_flatpak {
                info!(
                    "niri gives a Flatpak no remote control in this version: the portal's \
                     session didn't start ({primary_err:#}). The desktop can be shown but not \
                     controlled; a native install uses niri's own protocols and can do both"
                );
            } else {
                warn!(
                    "Primary strategy '{}' failed: {:#}",
                    strategy.name(),
                    primary_err
                );
            }

            use crate::session::{
                strategies::ScreenCastOnlyStrategy, strategy::SessionStrategy as _,
            };
            // The view-only session is the fallback, so when it was the primary there's nothing
            // to fall back to: Asking for it again repeats the same request. On Hyprland that
            // reopened the share picker the person had just closed, again and again (1.4.6
            // release testing, archie's Flatpak).
            if strategy.name() == ScreenCastOnlyStrategy::NAME {
                return Err(primary_err).context(
                    "The view-only ScreenCast session didn't start, and it is the fallback already",
                );
            }
            if !niri_flatpak {
                warn!("Attempting ScreenCast-only fallback (view-only mode)");
            }
            if ScreenCastOnlyStrategy::is_available().await {
                info!("Falling back to a view-only ScreenCast session");
                ScreenCastOnlyStrategy::with_cursor_modes(
                    capabilities.portal.available_cursor_modes.clone(),
                )
                .with_capture_cursor(cursor_mode)
                .with_tokens(Arc::clone(&token_manager))
                .create_session()
                .await
                .context("ScreenCast-only fallback also failed")?
            } else {
                return Err(primary_err)
                    .context("Primary strategy failed and ScreenCast-only unavailable");
            }
        }
    };
    info!(
        "✅ Session created successfully ({})",
        session.session_type()
    );
    Ok((session, token_manager))
}

/// wlr-direct has input through the compositor's own protocols and no capture: Its video comes
/// from a standalone ScreenCast portal session, which shows the portal's chooser.
async fn wlr_direct_capture(
    ctx: &AttachContext,
    session: &Arc<dyn crate::session::strategy::SessionHandle>,
    tokens: &crate::session::Tokens,
) -> Result<(CaptureSource, Vec<crate::portal::StreamInfo>)> {
    // The chooser's answer is kept between starts, so a portal that can restore it
    // (xdg-desktop-portal-wlr with XDPW_PERSIST_MODE) shows the chooser once. A stored answer it
    // no longer takes costs one more chooser.
    let stored = tokens
        .load_token(crate::session::strategies::screencast_only::SCREENCAST_TOKEN)
        .await
        .unwrap_or_default();
    // Without a stored answer the chooser asks the person, so an AccessDenied then is their closing
    // it (PickerClosed); with one, it's a stored permission that didn't restore.
    use crate::session::strategy::picker_closed_if_asked;
    match open_wlr_direct_capture(ctx, session, stored.as_deref(), tokens).await {
        Err(e) if stored.is_some() && !permission_declined(&e) => {
            warn!("The stored ScreenCast permission didn't restore ({e:#}); asking again");
            open_wlr_direct_capture(ctx, session, None, tokens)
                .await
                .map_err(|e| picker_closed_if_asked(e, true))
        }
        other => other.map_err(|e| picker_closed_if_asked(e, stored.is_none())),
    }
}

async fn open_wlr_direct_capture(
    ctx: &AttachContext,
    session: &Arc<dyn crate::session::strategy::SessionHandle>,
    restore: Option<&str>,
    tokens: &crate::session::Tokens,
) -> Result<(CaptureSource, Vec<crate::portal::StreamInfo>)> {
    use ashpd::desktop::{
        PersistMode,
        screencast::{Screencast, SelectSourcesOptions, SourceType as ScSourceType},
    };

    info!(
        "{}: acquiring video via standalone Portal ScreenCast",
        session.session_type()
    );
    let config = &ctx.config;
    let capabilities = &ctx.capabilities;

    let screencast = Screencast::new()
        .await
        .context("Failed to connect to ScreenCast portal for input-only video")?;
    let sc_session = screencast
        .create_session(ashpd::desktop::CreateSessionOptions::default())
        .await
        .context("Failed to create ScreenCast session for input-only video")?;

    // Pick best available cursor mode from what the portal actually supports. Hyprland's portal
    // only offers Hidden+Embedded (no Metadata).
    //
    // Prefer Embedded on the first-ever connection to an uncalibrated compositor: orientation
    // self-calibration (display_handler.rs) needs the cursor actually baked into pixels to detect
    // a flip via a before/after diff, which Metadata mode never provides. Every connection after
    // the first (this run or a future one, via the on-disk cache) reads as calibrated and gets the
    // normal Metadata mode.
    let compositor_for_calibration = crate::compositor::identify_compositor().to_string();
    let offers = |m| capabilities.portal.available_cursor_modes.contains(&m);
    let cursor_mode = crate::session::strategy::CursorMode::from_settings(
        &config.video.cursor_mode,
        &config.cursor.mode,
    )
    .choose(
        crate::session::strategy::OfferedCursorModes {
            embedded: offers(crate::compositor::CursorMode::Embedded),
            metadata: offers(crate::compositor::CursorMode::Metadata),
            hidden: offers(crate::compositor::CursorMode::Hidden),
        },
        !orientation_calibration::is_calibrated(&compositor_for_calibration),
    )
    .to_portal();
    debug!("Using cursor mode {:?} for ScreenCast", cursor_mode);

    screencast
        .select_sources(
            &sc_session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor_mode)
                .set_sources(ScSourceType::MONITOR)
                .set_multiple(false)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(restore),
        )
        .await
        .context("Failed to select ScreenCast sources for input-only video")?;

    let response = screencast
        .start(
            &sc_session,
            None,
            ashpd::desktop::screencast::StartCastOptions::default(),
        )
        .await
        .context("Failed to start ScreenCast for input-only video")?
        .response()
        .context("ScreenCast start rejected by user")?;

    if let Some(token) = response.restore_token() {
        match tokens
            .save_token(
                crate::session::strategies::screencast_only::SCREENCAST_TOKEN,
                token,
            )
            .await
        {
            Ok(()) => info!("ScreenCast permission stored for the next start"),
            Err(e) => warn!("Couldn't store the ScreenCast permission: {e:#}"),
        }
    }
    let portal_streams = response.streams();
    if portal_streams.is_empty() {
        return Err(anyhow::anyhow!(
            "No streams from ScreenCast for input-only video"
        ));
    }

    let streams: Vec<crate::portal::StreamInfo> = portal_streams
        .iter()
        .map(|s| {
            let (width, height) = s.size().unwrap_or((0, 0));
            let (x, y) = s.position().unwrap_or((0, 0));
            crate::portal::StreamInfo {
                node_id: s.pipe_wire_node_id(),
                position: (x, y),
                size: (width as u32, height as u32),
                source_type: crate::portal::SourceType::Monitor,
                // Portal ScreenCast >= 5 only. Carried through so a stream can later be matched to
                // the EIS device for the same monitor; nothing consumes it yet.
                mapping_id: s.mapping_id().map(ToOwned::to_owned),
                pipewire_serial: s.pipewire_serial(),
            }
        })
        .collect();

    info!("ScreenCast started with {} stream(s)", streams.len());
    for stream in &streams {
        info!(
            "  Stream: node_id={}, {}x{} at ({},{})",
            stream.node_id, stream.size.0, stream.size.1, stream.position.0, stream.position.1
        );
    }

    let fd = screencast
        .open_pipe_wire_remote(
            &sc_session,
            ashpd::desktop::screencast::OpenPipeWireRemoteOptions::default(),
        )
        .await
        .context("Failed to open PipeWire remote for input-only video")?;

    // The portal closes the session when someone at the computer stops the share; the stream only
    // pauses. A portal that crashes sends nothing.
    let closed_reporter = ctx.health_reporter.clone();
    let closed_listener = tokio::spawn(async move {
        use futures_util::StreamExt;
        let Ok(closed) = sc_session.receive_closed().await else {
            warn!("ScreenCast: couldn't subscribe to the session's Closed signal");
            return;
        };
        futures_util::pin_mut!(closed);
        if closed.next().await.is_some() {
            warn!("ScreenCast: the portal closed the session");
            crate::session::strategy::session_closed_unasked().await;
            closed_reporter.report(crate::health::HealthEvent::SessionInvalidated {
                reason: "the portal closed the ScreenCast session".into(),
            });
        }
    });
    ctx.session_tasks
        .lock()
        .push(closed_listener.abort_handle());
    info!("PipeWire FD: {:?}", fd);

    // Provide stream dimensions to the session handle so pointer coordinate transformation uses
    // the real resolution.
    session.set_streams(
        streams
            .iter()
            .map(|s| crate::session::strategy::StreamInfo {
                node_id: s.node_id,
                width: s.size.0,
                height: s.size.1,
                position_x: s.position.0,
                position_y: s.position.1,
                pipewire_serial: s.pipewire_serial,
            })
            .collect(),
    );

    Ok((
        CaptureSource::PipeWire {
            fd,
            use_dmabuf: capture_uses_dmabuf(capabilities, config),
        },
        streams,
    ))
}

/// Where the session's capture comes from, and its outputs.
fn session_capture(
    ctx: &AttachContext,
    session: &Arc<dyn crate::session::strategy::SessionHandle>,
) -> Result<(CaptureSource, Vec<crate::portal::StreamInfo>)> {
    let streams: Vec<crate::portal::StreamInfo> = session
        .streams()
        .iter()
        .map(|s| crate::portal::StreamInfo {
            node_id: s.node_id,
            position: (s.position_x, s.position_y),
            size: (s.width, s.height),
            source_type: crate::portal::SourceType::Monitor,
            // The strategy-level StreamInfo these come from does not carry a mapping id: the
            // non-portal backends (Mutter direct, wlr) have no portal stream to read one from.
            mapping_id: None,
            // A portal session's serial; None from the other backends.
            pipewire_serial: s.pipewire_serial,
        })
        .collect();
    let use_dmabuf = capture_uses_dmabuf(&ctx.capabilities, &ctx.config);
    let fd = match session.pipewire_access() {
        PipeWireAccess::FileDescriptor(fd) => {
            info!("Using Portal-provided PipeWire file descriptor: {}", fd);
            fd
        }
        PipeWireAccess::NodeId(node_id) => {
            info!("Using Mutter-provided PipeWire node ID: {}", node_id);
            let fd = crate::mutter::get_pipewire_fd_for_mutter()
                .context("Failed to connect to PipeWire daemon for Mutter")?;
            info!("Connected to PipeWire daemon, FD: {}", fd);
            fd
        }
        PipeWireAccess::DirectChannel(rx) => {
            info!("Using direct frame channel (bypassing PipeWire transport)");
            return Ok((CaptureSource::Direct(rx), streams));
        }
    };
    info!(
        "Buffer type: {:?} (use_dmabuf={})",
        ctx.capabilities.profile.recommended_buffer_type, use_dmabuf
    );
    // SAFETY: The fd comes from the XDG Desktop Portal or the PipeWire daemon, and nothing else
    // owns it: This is the only place it becomes an OwnedFd.
    let fd = unsafe {
        use std::os::fd::FromRawFd;
        std::os::fd::OwnedFd::from_raw_fd(fd)
    };
    Ok((CaptureSource::PipeWire { fd, use_dmabuf }, streams))
}

/// Say at WARN that the session has no clipboard and what that means for the person using it,
/// with what the registry knows about data-control. Until 1.4.6 this was an INFO line, and each
/// copy dropped afterwards was logged as normal during startup (COSMIC's Flatpak, where neither
/// data-control nor the portal's clipboard is reachable).
fn warn_no_clipboard(ctx: &AttachContext, session_type: &str) {
    use crate::services::ServiceId;
    let data_control = ctx
        .service_registry
        .get_service(ServiceId::ClipboardDataControl)
        .and_then(|service| service.notes.clone())
        .unwrap_or_else(|| {
            format!(
                "{:?}",
                ctx.service_registry
                    .service_level(ServiceId::ClipboardDataControl)
            )
        });
    warn!(
        session = session_type,
        data_control = %data_control,
        "This desktop session has no clipboard: Copy and paste between the client and the \
         desktop won't work in either direction, though the client still shows a clipboard. \
         The session brings no clipboard of its own and data-control isn't in use"
    );
}

/// The clipboard behind a session that brings its own: Portal-generic's embedded data-control
/// backend, wlr-direct's wl-clipboard.
async fn wire_self_sufficient_clipboard(
    ctx: &AttachContext,
    session: &Arc<dyn crate::session::strategy::SessionHandle>,
) -> bool {
    let Some(manager) = &ctx.clipboard_manager else {
        return false;
    };
    match session.build_clipboard(None).await {
        Some(provider) => {
            manager.lock().await.set_clipboard_provider(provider).await;
            info!("Clipboard provider wired from strategy");
            true
        }
        None => {
            warn_no_clipboard(ctx, &session.session_type().to_string());
            false
        }
    }
}

/// The clipboard for the portal, Mutter and libei sessions: The provider the clipboard
/// integration mode picks, its health check with the portal as a fallback, and Klipper
/// cooperation on KDE.
async fn wire_session_clipboard(
    ctx: &AttachContext,
    session: &Arc<dyn crate::session::strategy::SessionHandle>,
) -> Result<()> {
    use crate::session::strategy::ClipboardSource;

    // Strategies that bundle their own clipboard (Portal, Mutter, DataControl) need no extra
    // Portal session.
    let (portal_clipboard_manager, portal_clipboard_session, portal_session_valid) =
        match session.clipboard_source() {
            ClipboardSource::Portal(components) => {
                info!("Strategy provides Portal clipboard directly");
                (
                    components.manager,
                    Some(components.session),
                    components.session_valid,
                )
            }
            _ => {
                // Self-sufficient: Mutter (native clipboard), libei (data-control clipboard + EIS
                // input), ScreenCast (view-only). The clipboard provider is built via
                // build_clipboard(). No separate Portal session.
                info!(
                    "Strategy '{}' is self-sufficient — no separate Portal session",
                    session.session_type()
                );
                (
                    None,
                    None,
                    Arc::new(std::sync::atomic::AtomicBool::new(true)),
                )
            }
        };
    ctx.portal_session
        .lock()
        .clone_from(&portal_clipboard_session);

    let Some(manager) = &ctx.clipboard_manager else {
        info!("Clipboard disabled by configuration");
        return Ok(());
    };
    let config = &ctx.config;
    let mut clipboard_mgr = manager.lock().await;

    // Select clipboard strategy first — it drives provider choice. KDE Bug 515465 (Portal
    // clipboard crash) is handled by ClipboardIntegrationMode::select().
    let clipboard_strategy = crate::clipboard::ClipboardIntegrationMode::select(
        &ctx.service_registry,
        &config.clipboard,
        is_flatpak(),
    );

    // Build the clipboard provider from the strategy's own source. The WaylandDataControlMode
    // IntegrationMode forces wl-clipboard (data-control) regardless of the strategy's native
    // source.
    let uses_data_control = matches!(
        clipboard_strategy,
        crate::clipboard::ClipboardIntegrationMode::WaylandDataControlMode { .. }
    );

    let provider: Option<Arc<dyn crate::clipboard::provider::ClipboardProvider>> =
        if uses_data_control {
            #[cfg(feature = "wl-clipboard")]
            {
                info!("Clipboard provider: wl-clipboard-rs (data-control override)");
                Some(
                    Arc::new(crate::clipboard::providers::WlClipboardProvider::new())
                        as Arc<dyn crate::clipboard::provider::ClipboardProvider>,
                )
            }
            #[cfg(not(feature = "wl-clipboard"))]
            {
                session.build_clipboard(None).await
            }
        } else {
            session.build_clipboard(None).await
        };

    match provider {
        Some(p) => {
            clipboard_mgr.set_clipboard_provider(p).await;
            info!("Clipboard provider wired from strategy build_clipboard()");
        }
        None => warn_no_clipboard(ctx, &session.session_type().to_string()),
    }

    // Runtime health check: verify the data-control provider works. Fall back to Portal if it
    // fails and fallback_to_portal is enabled.
    if let crate::clipboard::ClipboardIntegrationMode::WaylandDataControlMode {
        fallback_to_portal,
        ..
    } = &clipboard_strategy
        && let Err(e) = clipboard_mgr.health_check_provider().await
    {
        warn!("Data-control clipboard health check failed: {e}");
        if *fallback_to_portal {
            warn!("Falling back to Portal clipboard provider");
            if let (Some(portal_manager), Some(portal)) =
                (&portal_clipboard_manager, &portal_clipboard_session)
            {
                let provider = crate::clipboard::providers::PortalClipboardProvider::new(
                    Arc::clone(portal_manager),
                    Arc::clone(portal),
                    Arc::clone(&portal_session_valid),
                )
                .await;
                clipboard_mgr
                    .set_clipboard_provider(Arc::new(provider))
                    .await;
                info!("Clipboard provider: Portal (fallback after health check failure)");
            }
        }
    }

    let session_connection = if clipboard_strategy.uses_klipper_cooperation() {
        match zbus::Connection::session().await {
            Ok(conn) => {
                info!("D-Bus session connection established for Klipper cooperation");
                Some(conn)
            }
            Err(e) => {
                warn!("Failed to get D-Bus session connection: {}", e);
                warn!("Klipper cooperation will be disabled, falling back to Tier 3");
                None
            }
        }
    } else {
        None
    };

    if let Err(e) = clipboard_mgr
        .initialize_strategy(clipboard_strategy, session_connection)
        .await
    {
        warn!("Failed to initialize clipboard strategy: {:#}", e);
        warn!("Clipboard may use default strategy");
    }
    drop(clipboard_mgr);

    // The display handler clears the Portal clipboard when a client reconnects, so KDE's portal
    // doesn't crash on the stale offer (Bug 515465).
    ctx.display_handler
        .set_clipboard_manager(Arc::clone(manager))
        .await;
    Ok(())
}

/// Create the desktop session and attach it to the running server. Returns when the desktop is
/// shown to clients, or with the reason it can't be.
pub(super) async fn attach_desktop(ctx: AttachContext) -> Result<()> {
    let (session, tokens) = create_session(&ctx).await?;
    let session_type = session.session_type();
    // A lost session that can't rebuild its own capture in place is opened anew through this same
    // path, with the stored permission: The portal-token, view-only and wlr-direct sessions.
    // libei rebuilds in place, Mutter direct is opened per connection, and the generic portal is
    // part of this process.
    let reattach = (matches!(
        session_type,
        SessionType::Portal | SessionType::ScreenCastOnly | SessionType::WlrDirect
    ) && !session.can_rebuild_capture())
    .then(|| ctx.clone());

    // Wire health reporter so session handles report lifecycle events
    session.set_health_reporter(ctx.health_reporter.clone());

    // Watch for compositor D-Bus name disappearance (crash/restart detection)
    if let Some(watcher) = crate::health::compositor_watcher::start_compositor_watcher(
        session.session_type(),
        ctx.health_reporter.clone(),
        ctx.shutdown_broadcast.subscribe(),
    )
    .await
    {
        ctx.session_tasks.lock().push(watcher.abort_handle());
    }
    // A portal's ScreenCast backend can die without its bus name being visible (inside a Flatpak
    // or Snap) or without any Closed signal, so a capture stream from one that stops for good is
    // taken for a lost session. Mutter direct streams end with each connection, and the generic
    // portal's are this process's own.
    ctx.health_reporter
        .report(crate::health::HealthEvent::CaptureAttached {
            producer_watched: matches!(
                session_type,
                SessionType::Portal
                    | SessionType::ScreenCastOnly
                    | SessionType::WlrDirect
                    | SessionType::Libei
            ),
        });

    let (source, stream_info) = if session_type == SessionType::WlrDirect {
        wlr_direct_capture(&ctx, &session, &tokens).await?
    } else {
        session_capture(&ctx, &session)?
    };

    let self_sufficient = matches!(
        session_type,
        SessionType::ScreenCastOnly | SessionType::WlrDirect | SessionType::PortalGeneric
    );
    match session_type {
        SessionType::PortalGeneric => {
            info!(
                "PORTAL-GENERIC MODE (embedded wlroots backend): native Wayland video, input \
                   and clipboard; no external Portal daemon required"
            );
        }
        SessionType::WlrDirect => {
            info!(
                "WLR-DIRECT MODE: video via Portal ScreenCast, input via wlr \
                   virtual-keyboard/pointer"
            );
        }
        SessionType::ScreenCastOnly => {
            info!(
                "VIEW-ONLY MODE (ScreenCast-only): video streaming enabled, input and \
                   clipboard disabled"
            );
        }
        _ => {}
    }
    info!("Session started with {} streams", stream_info.len());

    // Wire stream active flag for Portal input coupling
    if let Some(flag) = session.stream_active_flag() {
        ctx.display_handler.set_stream_active_flag(flag);
    }
    ctx.display_handler
        .set_offers_display_control(offers_display_control(session.as_ref(), ctx.output_control));

    ctx.display_handler
        .attach_capture(source, stream_info.clone())
        .await
        .context("Failed to attach the desktop capture")?;

    let primary_stream_id = stream_info.first().map_or(0, |s| s.node_id);
    info!(
        "Using PipeWire stream node ID {} for input injection",
        primary_stream_id
    );
    // A connection already open presents the primary output only (see attach_capture).
    let presented = if ctx.client_active.load(std::sync::atomic::Ordering::Acquire) {
        &stream_info[..1]
    } else {
        &stream_info[..]
    };
    ctx.input_handler
        .attach_outputs(
            display_handler::input_monitors(presented),
            primary_stream_id,
        )
        .await
        .context("Failed to map input to the desktop's outputs")?;
    ctx.late_session.attach(Arc::clone(&session));

    // Set at every attach: A session opened anew can take input where a view-only one couldn't.
    let input_withheld = session.input_granted() == Some(false);
    crate::login::gate()
        .set_accepts_input(session_type != SessionType::ScreenCastOnly && !input_withheld);
    if input_withheld {
        // The person at the desktop left input out of the permission: watched only, by choice,
        // which is not a degraded session.
        ctx.health_reporter
            .report(crate::health::HealthEvent::SubsystemNotAvailable {
                subsystem: "input".into(),
            });
    }
    if self_sufficient {
        let has_clipboard = session_type != SessionType::ScreenCastOnly
            && wire_self_sufficient_clipboard(&ctx, &session).await;
        if session_type == SessionType::ScreenCastOnly {
            // A view-only server has no input path, so it offers no login form (one couldn't be
            // filled in); the gate was told so above.
            ctx.health_reporter
                .report(crate::health::HealthEvent::SubsystemNotAvailable {
                    subsystem: "input".into(),
                });
        }
        if !has_clipboard {
            ctx.health_reporter
                .report(crate::health::HealthEvent::SubsystemNotAvailable {
                    subsystem: "clipboard".into(),
                });
        }
    } else {
        wire_session_clipboard(&ctx, &session).await?;
    }
    // Every session but the embedded generic portal's comes from a portal or Mutter, which can
    // lose it or have it stopped at the host.
    if session_type != SessionType::PortalGeneric {
        spawn_session_loss_watch(ctx.clone(), reattach);
    }

    let _ = ctx.event_tx.send(ServerEvent::SessionTypeChanged {
        session_type: session_type.to_string(),
    });

    // cosmic-comp keeps an output capture at the size it started with until
    // pop-os/cosmic-comp#3085, so on COSMIC an output change goes around a capture rebuild.
    #[cfg(feature = "wayland")]
    ctx.display_handler.set_capture_rebuild(
        Arc::clone(&session),
        !matches!(
            ctx.capabilities.compositor,
            crate::compositor::CompositorType::Cosmic
        ),
    );

    // A client that connected while the session was being created had its input activated
    // against nothing; activate it now (libei connects EIS here).
    if ctx.client_active.load(std::sync::atomic::Ordering::Acquire)
        && let Err(e) = ctx.input_handler.activate_input().await
    {
        warn!("Failed to activate input for the connected client: {e:#}");
    }

    crate::login::gate().show_desktop();
    info!(
        "Desktop attached: {} server serving the desktop",
        session_type
    );
    Ok(())
}
