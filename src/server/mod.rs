//! Server Implementation Module
//!
//! This module provides the main server implementation, orchestrating all subsystems
//! to provide complete RDP server functionality for Wayland desktops.
//!
//! # Architecture
//!
//! The server integrates multiple subsystems:
//!
//! ```text
//! WrdServer
//!   ├─> Portal Session (screen capture + input injection permissions)
//!   ├─> PipeWire Thread Manager (video frame capture)
//!   ├─> Display Handler (video streaming to RDP clients)
//!   ├─> Input Handler (keyboard/mouse from RDP clients)
//!   ├─> Clipboard Manager (bidirectional clipboard sync)
//!   └─> IronRDP Server (RDP protocol, TLS, RemoteFX encoding)
//! ```
//!
//! # Data Flow
//!
//! **Video Path:** Portal → PipeWire → Display Handler → IronRDP → Client
//!
//! **Input Path:** Client → IronRDP → Input Handler → Portal → Compositor
//!
//! **Clipboard Path:** Client ↔ IronRDP ↔ Clipboard Manager ↔ Portal ↔ Compositor
//!
//! # Threading Model
//!
//! - **Tokio async runtime:** Main server logic, Portal API calls, frame processing
//! - **PipeWire thread:** Dedicated thread for PipeWire MainLoop (handles non-Send types)
//! - **IronRDP threads:** Managed by IronRDP library for protocol handling
//!
//! # Example
//!
//! ```ignore
//! use lamco_rdp_server::config::Config;
//! use lamco_rdp_server::server::WrdServer;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let config = Config::load("config.toml")?;
//!     let server = WrdServer::new(config).await?;
//!     server.run().await?;
//!     Ok(())
//! }
//! ```
//!
//! # Security
//!
//! - TLS 1.3 mandatory for all connections
//! - Certificate-based authentication
//! - Portal-based authorization (user approves screen sharing)
//! - No direct Wayland protocol access
//!
//! # Performance
//!
//! - Target: <100ms end-to-end latency
//! - Target: 30-60 FPS video streaming
//! - RemoteFX compression for efficient bandwidth usage
#![expect(
    unsafe_code,
    reason = "OwnedFd::from_raw_fd for Portal/PipeWire file descriptors"
)]

mod attach;
mod deployment;
mod display_handler;
mod egfx_sender;
#[expect(dead_code, reason = "WIP: not yet integrated into the server pipeline")]
mod event_multiplexer;
mod frame_drops;
mod gfx_factory;
mod graphics_drain;
mod input_handler;
mod monitor_presentation;
#[expect(dead_code, reason = "WIP: not yet integrated into the server pipeline")]
mod multiplexer_loop;
pub(crate) mod orientation_calibration;
pub(crate) mod pipeline_decisions;
mod rdpei_factory;
mod uncompressed_region;

use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
pub use display_handler::LamcoDisplayHandler;
pub use egfx_sender::{EgfxFrameSender, SendError};
pub use gfx_factory::{LamcoGfxFactory, SharedHandlerState};

/// Whether to offer the Display Control channel. MS-RDPEDISP gives a server no way
/// to turn a layout down, so a client offered the channel on a capture that can't
/// follow it waits for a resize that never comes. The strategy has to allow a
/// resize, and something has to carry it out: the capture itself (Mutter's virtual
/// monitor) or the output observer changing the output's mode. Under the portal,
/// which the Snap and the Flatpak use, GNOME has neither: the Snap leg on
/// ubu26-gnome-129 offered the channel, renegotiated the stream at the client's
/// size and got the monitor's size back.
fn offers_display_control(
    session: &dyn crate::session::strategy::SessionHandle,
    output_control: bool,
) -> bool {
    session.supports_client_resize() && (session.capture_follows_resize_itself() || output_control)
}

/// The graphics pipeline factory to offer clients, or none when `egfx.enabled`
/// is off. IronRDP then leaves the pipeline out of every connection
/// (`DisplayContext::gfx_handle` is absent), and the display pipeline sends
/// bitmaps at once. The setting used to change only the startup banner while
/// every client was still offered the pipeline (bug 80).
fn offered_gfx_factory(
    enabled: bool,
    factory: LamcoGfxFactory,
) -> Option<Box<dyn ironrdp_server::GfxServerFactory>> {
    if !enabled {
        info!("Graphics pipeline (EGFX) off by configuration: clients get bitmap updates");
    }
    enabled.then(|| Box::new(factory) as Box<dyn ironrdp_server::GfxServerFactory>)
}

/// Interval between server-side NetworkAutoDetect RTT probes.
const AUTODETECT_RTT_PROBE_INTERVAL_MS: u64 = 250;

/// Drive server-side NetworkAutoDetect for the desktop path: fire an RTT probe
/// every [`AUTODETECT_RTT_PROBE_INTERVAL_MS`] while a client session is ready.
/// The server measures RTT from the client's responses and reports it back via a
/// Network Characteristics Result (upstream PR #1470). Gated on EGFX readiness so
/// probes are not queued between connections; the task exits when the server
/// event loop is gone or shutdown fires.
fn spawn_autodetect_probe(
    event_sender: tokio::sync::mpsc::UnboundedSender<ironrdp_server::ServerEvent>,
    handler_state: Arc<SharedHandlerState>,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(
            AUTODETECT_RTT_PROBE_INTERVAL_MS,
        ));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if handler_state.is_ready.load(std::sync::atomic::Ordering::Acquire)
                        && event_sender.send(ironrdp_server::ServerEvent::AutoDetectRttRequest).is_err()
                    {
                        break; // server event loop gone — connection ended
                    }
                }
                _ = shutdown_rx.recv() => break,
            }
        }
    });
}

/// Exit status when the capture session was lost: `EX_TEMPFAIL`, so the
/// packaged unit's `Restart=on-failure` and the GUI start a fresh server.
pub const EXIT_SESSION_LOST: i32 = 75;

/// Exit status when the portal's permission dialog was answered with Cancel:
/// `EX_NOPERM`. The packaged units list it in `RestartPreventExitStatus=`, so
/// the dialog isn't put back on the desktop that just declined it.
pub const EXIT_PERMISSION_DECLINED: i32 = 77;

/// Exit status when the configuration leaves no way for a client to sign in: `EX_CONFIG`. The
/// packaged units don't restart on it, since a start fails the same way until the configuration
/// changes.
pub const EXIT_CONFIG_REFUSED: i32 = 78;

/// What the server's log line on a failed start begins with. The GUI finds the reason after it,
/// since a refusal names the setting to change.
pub const START_FAILED: &str = "Server initialization failed: ";

/// Exit status when the desktop offers nothing to capture the screen through: `EX_UNAVAILABLE`.
/// The packaged units don't restart on it, since no restart changes the desktop.
pub const EXIT_DESKTOP_NOT_SHAREABLE: i32 = 69;

/// A desktop that can't be shared ([`EXIT_DESKTOP_NOT_SHAREABLE`]). The text is the whole message
/// for the person: which desktop, why, and what kind of desktop works.
#[derive(Debug)]
pub struct DesktopNotShareable(pub String);

impl std::fmt::Display for DesktopNotShareable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DesktopNotShareable {}

/// Whether `error` says the desktop can't be shared.
pub fn desktop_not_shareable(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<DesktopNotShareable>().is_some())
}

/// A start refused because of the configuration ([`EXIT_CONFIG_REFUSED`]).
#[derive(Debug)]
pub struct ConfigRefused(pub String);

impl std::fmt::Display for ConfigRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigRefused {}

/// Whether `error` comes from a portal permission dialog answered with Cancel:
/// ashpd's own answer on the strategies that call it, lamco-portal's
/// `PermissionDenied` on the Portal + Token path, and the portal's own
/// `org.freedesktop.portal.Error.Cancelled` given as a D-Bus error instead of a response.
///
/// A D-Bus `AccessDenied` counts only as `PickerClosed`, which the ScreenCast requests
/// that asked the person make of it: The same error comes from a stale restore token,
/// a sandbox permission or a session the compositor ended, and this test also decides
/// whether the server recovers or stops.
pub fn permission_declined(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<crate::session::strategy::EndedAtHost>()
            .is_some()
            || cause
                .downcast_ref::<crate::session::strategy::PickerClosed>()
                .is_some()
            || matches!(
                cause.downcast_ref::<ashpd::Error>(),
                Some(ashpd::Error::Response(
                    ashpd::desktop::ResponseError::Cancelled
                ))
            )
            || cause
                .downcast_ref::<ashpd::Error>()
                .is_some_and(portal_refused)
            || matches!(
                cause.downcast_ref::<lamco_portal::PortalError>(),
                Some(lamco_portal::PortalError::PermissionDenied)
            )
    })
}

/// A portal request cancelled with the portal's own Cancelled error.
fn portal_refused(error: &ashpd::Error) -> bool {
    matches!(
        error,
        ashpd::Error::Portal(ashpd::PortalError::Cancelled(_))
    )
}

/// Most recoveries allowed in [`RECOVERY_WINDOW`]; a portal that keeps dying gets the
/// fresh-server path instead.
const MAX_RECOVERIES: usize = 3;
const RECOVERY_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);
/// How long a recovery may take before the fresh-server path takes over.
const RECOVERY_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Watch for the capture session dying: its portal backend crashed, or the portal or compositor
/// closed it.
///
/// When only the portal side is gone and the session can open its capture again with the stored
/// permission, the primary pipeline rebuilds the capture in this process and a connected client
/// stays connected (bug 47). That needs the compositor the server started on to be there still
/// (`compositor_probe`): When the compositor died, every Wayland connection the server holds died
/// with it.
///
/// Otherwise, rather than leave a client on a frozen picture, close its connection; the
/// disconnect then stops the server (the transport handler's portal check), and `main` exits
/// with [`EXIT_SESSION_LOST`] so a supervisor starts a fresh one, which the stored restore token
/// makes dialog-free. With no client connected, stop at once.
///
/// The connection is closed without a reason on purpose, so the client takes it for a dropped
/// connection and reconnects to the fresh server by itself. `ServerEvent::Disconnect` sends a reason
/// and, since IronRDP #2385, a Disconnect Provider Ultimatum, which FreeRDP and Remmina read as a
/// deliberate end and stay disconnected.
///
/// `reattach` is the context to open a new session with, for a session that can't rebuild its
/// own capture (see `attach::attach_desktop`).
fn spawn_session_loss_watch(ctx: attach::AttachContext, reattach: Option<attach::AttachContext>) {
    let mut health = ctx.health_subscriber.clone();
    let client_active = Arc::clone(&ctx.client_active);
    let event_sender = ctx.rdp_events.clone();
    let shutdown = Arc::clone(&ctx.shutdown_broadcast);
    let display_handler = Arc::clone(&ctx.display_handler);
    let failure = Arc::clone(&ctx.failure);
    #[cfg(feature = "wayland")]
    let compositor_probe = ctx.compositor_probe.clone();
    let recoveries = Arc::clone(&ctx.recoveries);
    let loss_watch = Arc::clone(&ctx.loss_watch);
    let late_session = Arc::clone(&ctx.late_session);
    let health_reporter = ctx.health_reporter.clone();
    drop(ctx);
    let mut shutdown_rx = shutdown.subscribe();
    let watch = tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = health.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = shutdown_rx.recv() => return,
            }
            let state = health.current();
            if !state.session.is_failed() {
                continue;
            }
            // Someone at the computer stopped it: Respect that, as a decline is respected,
            // instead of reopening the session with the stored token.
            if crate::session::strategy::ended_at_host() {
                warn!("The remote desktop was stopped on the desktop; not restoring it");
                // Recorded first: The client's disconnect below can end the server before this
                // task runs again, and the server must stop for this reason, not as a lost session.
                *failure.lock() = Some(anyhow::Error::new(crate::session::strategy::EndedAtHost));
                crate::login::gate().show_notice(attach::ended_notice());
                if client_active.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::time::sleep(NOTICE_BEFORE_CLOSE).await;
                    use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
                    let _ = event_sender.send(ironrdp_server::ServerEvent::Disconnect(
                        ErrorInfo::ProtocolIndependentCode(
                            ProtocolIndependentCode::ServerDeniedConnection,
                        ),
                    ));
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                let _ = event_sender.send(ironrdp_server::ServerEvent::Quit(
                    "the remote desktop was stopped on the desktop".to_string(),
                ));
                let _ = shutdown.send(());
                return;
            }
            // The desktop locked, and GNOME closes every session then and allows none until it's
            // unlocked: Wait, telling the client why, then open the session again. Not counted as
            // a loss: A lock isn't the session failing.
            let after_lock = crate::session::desktop_lock::closed_by_lock();
            if after_lock {
                info!("The desktop is locked: The session opens again when it's unlocked");
                // The wait shows the client which notice applies: locked, or not on screen.
                tokio::select! {
                    () = attach::wait_for_desktop() => {}
                    _ = shutdown_rx.recv() => return,
                }
                crate::session::desktop_lock::clear_closed_by_lock();
                // A client that signed in to unlock it may already have its session open and the
                // desktop showing (GNOME's direct route opens it with the connection): Leave that
                // be, since a notice shown and taken down again leaves a still desktop unpainted.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if let Some(session) = late_session.get()
                    && session.lifecycle_policy()
                        == crate::session::strategy::SessionLifecyclePolicy::PerConnection
                    && crate::session::desktop_lock::take_opened_after_unlock()
                {
                    info!("The desktop is unlocked and the client's connection opened its session");
                    health_reporter.report(crate::health::HealthEvent::SessionRecovered);
                    settle_recovered(&mut health).await;
                    continue;
                }
                info!("The desktop is unlocked: Opening the desktop session again");
                crate::login::gate().show_notice(attach::reconnecting_notice());
                // GNOME's direct session is per connection: Open the connected client's again.
                if let Some(session) = late_session.get()
                    && session.lifecycle_policy()
                        == crate::session::strategy::SessionLifecyclePolicy::PerConnection
                {
                    if !client_active.load(std::sync::atomic::Ordering::Relaxed) {
                        // The next client's connection opens it.
                        health_reporter.report(crate::health::HealthEvent::SessionRecovered);
                        settle_recovered(&mut health).await;
                        crate::login::gate().show_desktop();
                        continue;
                    }
                    let old_node = session.streams().first().map_or(0, |s| s.node_id);
                    match session.establish_for_client().await {
                        Ok((streams, reestablished)) => {
                            if reestablished && let Some(s) = streams.first() {
                                display_handler
                                    .rebind_capture_node(
                                        old_node,
                                        s.node_id,
                                        s.pipewire_serial,
                                        s.width,
                                        s.height,
                                    )
                                    .await;
                            }
                            health_reporter.report(crate::health::HealthEvent::SessionRecovered);
                            settle_recovered(&mut health).await;
                            crate::login::gate().show_desktop();
                            info!("The desktop session is open again after the lock; carrying on");
                            continue;
                        }
                        Err(e) => warn!("Couldn't open the desktop session after the lock: {e:#}"),
                    }
                }
            }
            recoveries
                .lock()
                .retain(|at| at.elapsed() < RECOVERY_WINDOW);
            let recovered_lately = if after_lock {
                0
            } else {
                recoveries.lock().len()
            };
            if recovered_lately < MAX_RECOVERIES
                && let Some(answer) = recovery_attempt(
                    &display_handler,
                    #[cfg(feature = "wayland")]
                    compositor_probe.as_ref(),
                )
                .await
            {
                warn!(
                    "Capture session lost ({}): rebuilding the capture on a new session",
                    state.session
                );
                if !after_lock {
                    recoveries.lock().push_back(std::time::Instant::now());
                }
                // The client keeps its connection and is told why the picture stopped, and its
                // input goes nowhere meanwhile, as before the desktop was first attached.
                crate::login::gate().show_notice(attach::reconnecting_notice());
                let rebuilt = matches!(
                    tokio::time::timeout(RECOVERY_LIMIT, answer).await,
                    Ok(Ok(true))
                );
                if rebuilt {
                    crate::login::gate().show_desktop();
                    info!("Capture rebuilt after the session was lost; carrying on");
                    // The pipeline answers as soon as it has reported the recovery, and the health
                    // monitor applies that on its own task. Reading the state before then would
                    // find the old failure and rebuild a second time for the same loss.
                    let settled = async {
                        while health.current().session.is_failed() {
                            if health.changed().await.is_err() {
                                break;
                            }
                        }
                    };
                    if tokio::time::timeout(std::time::Duration::from_secs(5), settled)
                        .await
                        .is_err()
                    {
                        warn!("The health state still shows the session lost after the rebuild");
                    }
                    continue;
                }
                warn!("The capture couldn't be rebuilt; a fresh server takes over");
            } else if recovered_lately < MAX_RECOVERIES
                && let Some(ctx) = reattach.as_ref()
                && reattach_possible(&display_handler, ctx).await
            {
                warn!(
                    "Capture session lost ({}): opening a new desktop session with the stored \
                     permission",
                    state.session
                );
                if !after_lock {
                    recoveries.lock().push_back(std::time::Instant::now());
                }
                crate::login::gate().show_notice(attach::reconnecting_notice());
                match reattach_desktop(ctx, &mut health).await {
                    Ok(()) => {
                        info!(
                            "Desktop session opened anew after the session was lost; carrying on"
                        );
                        // The new session has its own watch.
                        return;
                    }
                    Err(e) if permission_declined(&e) => {
                        warn!("{e:#}: the remote desktop was declined when asked again");
                        *failure.lock() = Some(e);
                        crate::login::gate().show_notice(attach::declined_notice());
                        if client_active.load(std::sync::atomic::Ordering::Relaxed) {
                            tokio::time::sleep(NOTICE_BEFORE_CLOSE).await;
                            use ironrdp_pdu::rdp::server_error_info::{
                                ErrorInfo, ProtocolIndependentCode,
                            };
                            let _ = event_sender.send(ironrdp_server::ServerEvent::Disconnect(
                                ErrorInfo::ProtocolIndependentCode(
                                    ProtocolIndependentCode::ServerDeniedConnection,
                                ),
                            ));
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                        let _ = event_sender.send(ironrdp_server::ServerEvent::Quit(
                            "the remote desktop was declined".to_string(),
                        ));
                        let _ = shutdown.send(());
                        return;
                    }
                    Err(e) => {
                        // The desktop may simply not be able to give a session yet (a VT switched
                        // away, a portal still restarting): Keep trying for a while before a fresh
                        // server takes over, so a passing state doesn't end the server.
                        warn!(
                            "{e:#}; trying again every {} s",
                            REOPEN_RETRY_EVERY.as_secs()
                        );
                        let mut reopened = false;
                        let give_up = tokio::time::Instant::now() + REOPEN_RETRY_FOR;
                        while tokio::time::Instant::now() < give_up {
                            tokio::select! {
                                () = tokio::time::sleep(REOPEN_RETRY_EVERY) => {}
                                _ = shutdown_rx.recv() => return,
                            }
                            match reattach_desktop(ctx, &mut health).await {
                                Ok(()) => {
                                    reopened = true;
                                    break;
                                }
                                Err(e) if permission_declined(&e) => {
                                    warn!(
                                        "{e:#}: the remote desktop was declined when asked again"
                                    );
                                    break;
                                }
                                Err(e) => debug!("Opening the desktop session again: {e:#}"),
                            }
                        }
                        if reopened {
                            info!("Desktop session opened anew after retrying; carrying on");
                            return;
                        }
                        warn!(
                            "The desktop session couldn't be opened again in {} minutes; a fresh \
                             server takes over",
                            REOPEN_RETRY_FOR.as_secs() / 60
                        );
                    }
                }
            } else if MAX_RECOVERIES <= recovered_lately {
                warn!(
                    "The capture session was lost {MAX_RECOVERIES} times in {} minutes; a fresh \
                     server takes over",
                    RECOVERY_WINDOW.as_secs() / 60
                );
            }
            if client_active.load(std::sync::atomic::Ordering::Relaxed) {
                warn!(
                    "Capture session lost ({}): closing the client's connection so it \
                     reconnects to a fresh server",
                    state.session
                );
                // Inside a session, Quit ends only that connection, with a bare close.
                let _ = event_sender.send(ironrdp_server::ServerEvent::Quit(
                    "capture session lost".to_string(),
                ));
            } else {
                warn!(
                    "Capture session lost ({}) with no client connected: stopping so a fresh \
                     server can take over",
                    state.session
                );
                let _ = event_sender.send(ironrdp_server::ServerEvent::Quit(
                    "capture session lost".to_string(),
                ));
                let _ = shutdown.send(());
            }
            return;
        }
    });
    *loss_watch.lock() = Some(watch.abort_handle());
}
/// Wait for the health monitor to apply a reported recovery, so the loss watch doesn't read the old
/// failure again and close the connection it just restored.
async fn settle_recovered(health: &mut HealthSubscriber) {
    let settled = async {
        while health.current().session.is_failed() {
            if health.changed().await.is_err() {
                break;
            }
        }
        // Mark what's been seen, so the loop's next wait is for a new change.
        health.mark_seen();
    };
    if tokio::time::timeout(std::time::Duration::from_secs(5), settled)
        .await
        .is_err()
    {
        warn!("The health state still shows the session lost after the recovery");
    }
}

/// Unlock the desktop when a client signs in while it's locked (`server.unlock_on_sign_in`). Each
/// new signed-in connection counts once: A client already connected when the screen locked isn't
/// a new sign-in, so a lock made at the computer stays until that client signs in again.
fn spawn_unlock_at_sign_in(
    client_active: Arc<std::sync::atomic::AtomicBool>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    tokio::spawn(async move {
        let mut was_signed_in = false;
        loop {
            let signed_in = client_active.load(std::sync::atomic::Ordering::Acquire)
                && crate::login::gate().is_admitted();
            if signed_in && !was_signed_in {
                let _ = crate::session::desktop_lock::unlock_for_sign_in().await;
            }
            was_signed_in = signed_in;
            tokio::select! {
                () = tokio::time::sleep(std::time::Duration::from_millis(300)) => {}
                _ = shutdown.recv() => return,
            }
        }
    });
}

/// How often, and for how long, a failed reopen of a lost session is tried again before a fresh
/// server takes over.
const REOPEN_RETRY_EVERY: std::time::Duration = std::time::Duration::from_secs(10);
const REOPEN_RETRY_FOR: std::time::Duration = std::time::Duration::from_secs(300);

/// Whether a lost session can be replaced by a new one in this process: The compositor the server
/// started on is still there, and the capture had one output, so no output pipeline but the
/// primary one has to be taken down.
async fn reattach_possible(
    display_handler: &LamcoDisplayHandler,
    ctx: &attach::AttachContext,
) -> bool {
    #[cfg(feature = "wayland")]
    let same_compositor = match ctx.compositor_probe.as_ref() {
        Some(probe) => probe.same_compositor().await,
        None => false,
    };
    #[cfg(feature = "wayland")]
    if !same_compositor {
        info!(
            "The compositor this server started on is gone, so the desktop session can't be \
             opened anew in this server"
        );
        return false;
    }
    #[cfg(not(feature = "wayland"))]
    let _ = ctx;
    if display_handler.capture_outputs() != 1 {
        info!("The capture had several outputs; a fresh server opens the desktop session anew");
        return false;
    }
    true
}

/// Replace a lost desktop session with a new one, through the same attach as the first: The old
/// session is let go without its Closed listeners taking that for a stop at the host, the health
/// state is set back to healthy so the new session's watch doesn't take the old loss for a new
/// one, and the attach must finish within [`RECOVERY_LIMIT`].
async fn reattach_desktop(
    ctx: &attach::AttachContext,
    health: &mut HealthSubscriber,
) -> Result<()> {
    for task in ctx.session_tasks.lock().drain(..) {
        task.abort();
    }
    // The lost session's capture stream goes first, as at an idle release. Left connected, it
    // autoconnects to the new session's node when that comes up with the old node's number, and a
    // second consumer on its one capture makes xdg-desktop-portal-wlr fail Sway's image-copy
    // protocol ("session already has a frame object") and exit, which loses the new session too
    // (endeavouros-sway, xdpw 0.8.4, Sway 1.12).
    ctx.display_handler.release_capture().await;
    if let Some(old) = ctx.late_session.get()
        && let Err(e) = old.close_capture().await
    {
        debug!("The lost session didn't close: {e:#}");
    }
    ctx.health_reporter
        .report(crate::health::HealthEvent::SessionRecovered);
    let settled = async {
        while health.current().session.is_failed() {
            if health.changed().await.is_err() {
                break;
            }
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(5), settled)
        .await
        .is_err()
    {
        anyhow::bail!("The health state still showed the session lost");
    }
    tokio::time::timeout(
        RECOVERY_LIMIT,
        Box::pin(attach::attach_desktop(ctx.clone())),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "The new desktop session wasn't ready within {} s",
            RECOVERY_LIMIT.as_secs()
        )
    })?
}

/// Ask for the lost capture to be rebuilt in this process, when it can be: The session can reopen
/// its capture without a dialog, and the compositor that served the Wayland socket at start
/// still does.
async fn recovery_attempt(
    display_handler: &LamcoDisplayHandler,
    #[cfg(feature = "wayland")] compositor_probe: Option<&crate::compositor::CompositorProbe>,
) -> Option<tokio::sync::oneshot::Receiver<bool>> {
    #[cfg(feature = "wayland")]
    if !compositor_probe?.same_compositor().await {
        info!(
            "The compositor this server started on is gone, so the capture can't be rebuilt in \
             this server"
        );
        return None;
    }
    display_handler.request_capture_recovery()
}

pub use input_handler::{KeyboardLayoutConnectionHandler, LamcoInputHandler};
use ironrdp_graphics::zgfx::CompressionMode;
use ironrdp_pdu::rdp::capability_sets::server_codecs_capabilities;
use ironrdp_server::{ConnectionPolicy, RdpServer};
pub use rdpei_factory::LamcoRdpeiFactory;
use rdpei_factory::create_rdpei_factory;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::{
    audio::{
        factory::create_sound_factory,
        microphone::{ClientCapture, create_microphone_factory},
    },
    clipboard::{ClipboardOrchestrator, ClipboardOrchestratorConfig, LamcoCliprdrFactory},
    config::{Config, UdpTransportConfig},
    dbus::events::{self, ServerEvent},
    health::{HealthSubscriber, SessionHealthMonitor},
    security::TlsConfig,
    services::{ServiceId, ServiceLevel, ServiceRegistry},
};

/// Lamco RDP Server
///
/// Main server struct that orchestrates all subsystems and integrates
/// with IronRDP for RDP protocol handling.
pub struct LamcoRdpServer {
    /// Configuration (kept for future dynamic reconfiguration)
    config: Arc<Config>,

    /// IronRDP server instance
    rdp_server: RdpServer,

    /// The session handle the connection hooks hold: It forwards to the desktop session once
    /// that's attached. Its lifecycle policy drives per-connection establishment and release via
    /// the accept dispatcher (see `run`).
    session_handle: Arc<crate::session::LateSession>,

    /// Display handler (kept for lifecycle management)
    display_handler: Arc<LamcoDisplayHandler>,

    /// Clipboard manager (for cleanup on shutdown)
    clipboard_manager: Option<Arc<tokio::sync::Mutex<ClipboardOrchestrator>>>,

    /// Portal session for RemoteDesktop (for explicit close on shutdown), set when the desktop
    /// session is attached.
    portal_session: Arc<parking_lot::Mutex<Option<attach::PortalSession>>>,

    /// What attaches the desktop session; taken by `run`.
    pending_attach: Option<attach::AttachContext>,

    /// Why the desktop can't be served, set by the attach step or the session-loss watch; `run`
    /// stops with it.
    attach_failure: Arc<parking_lot::Mutex<Option<anyhow::Error>>>,

    /// Listening sockets systemd passed in (`app-io.lamco.rdp-server.socket`), used in place of
    /// binding `server.listen_addr`.
    activated_fds: Option<crate::transport::ActivatedFds>,

    /// Shutdown broadcast for coordinating async task shutdown
    shutdown_broadcast: Arc<tokio::sync::broadcast::Sender<()>>,

    /// Server event channel sender for D-Bus signal emission
    event_tx: tokio::sync::mpsc::UnboundedSender<ServerEvent>,

    /// Server event channel receiver (taken by caller to wire D-Bus relay)
    event_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ServerEvent>>,

    /// Session health subscriber (for health-aware decisions)
    health_subscriber: Option<HealthSubscriber>,

    /// Health monitor task handle
    #[expect(dead_code, reason = "Kept alive to run monitor background task")]
    health_monitor_handle: Option<tokio::task::JoinHandle<()>>,

    /// Core metrics collector (shared with EGFX handler and SnapshotCollector)
    metrics: Arc<crate::runtime::metrics::MetricsCollector>,

    /// Performance snapshot collector (aggregates all live data sources)
    snapshot_collector: Arc<crate::health::snapshot_collector::SnapshotCollector>,

    /// Prevents double cleanup (run() path + Drop safety net)
    cleanup_done: bool,
}

/// The command that stores the NLA password, as it's typed in this deployment: Inside the
/// Flatpak the binary is reached only through `flatpak run`.
fn set_nla_password_command() -> &'static str {
    if crate::config::is_flatpak() {
        "flatpak run --command=lamco-rdp-server io.lamco.rdp-server --set-nla-password"
    } else {
        "lamco-rdp-server --set-nla-password"
    }
}

/// Refuses a start in which nobody could sign in. Fail closed: Silently serving the desktop
/// without a password is worse than not starting, so running unauthenticated takes an explicit
/// `auth_method = "none"`. Runs before the session is created, so the refusal comes before any
/// permission dialog.
async fn refuse_unusable_sign_in(
    config: &Config,
    service_registry: &ServiceRegistry,
) -> Result<()> {
    info!("Checking that a client could sign in, before any desktop session is requested");
    if config.security.auth_method == "pam" && !service_registry.has_pam_auth() {
        let reason = service_registry
            .get_service(ServiceId::PamAuthentication)
            .and_then(|service| service.notes.clone())
            .unwrap_or_else(|| "PAM is not usable in this deployment".to_string());
        return Err(ConfigRefused(format!(
            "auth_method = \"pam\" but PAM cannot authenticate here: {reason}. \
             The server will not start without authentication unless \
             auth_method = \"none\" is set explicitly."
        ))
        .into());
    }

    // NLA with nothing to check a client against lets nobody in; say how to fix it instead of
    // listening for clients who can only fail. Never a fallback to no sign-in.
    if config.security.security_mode == "hybrid"
        && config.security.auth_method != "pam"
        && resolve_nla_credentials(config.security.credssp_credentials.as_ref())
            .await
            .is_none()
    {
        let command = set_nla_password_command();
        let refusal = match config.security.credssp_credentials.as_ref() {
            Some(configured) => format!(
                "Clients sign in with NLA as '{}', but no NLA password is stored, so nobody \
                 could sign in. Set the password in the GUI's Security tab, or run: {command}",
                configured.username
            ),
            None => format!(
                "Clients sign in with NLA, but no NLA username and password are set, so nobody \
                 could sign in. Set them in the GUI's Security tab, or set \
                 [security].credssp_credentials.username in the configuration and run: {command}"
            ),
        };
        return Err(ConfigRefused(refusal).into());
    }

    // Asking the desktop when a client connects puts a permission dialog on the host's screen
    // for whoever reaches the port, so it takes a sign-in unless only this machine can connect.
    if config.server.desktop_session == "on-connect"
        && config.security.auth_method == "none"
        && !(config.security.security_mode == "hybrid"
            && resolve_nla_credentials(config.security.credssp_credentials.as_ref())
                .await
                .is_some())
        && config
            .server
            .listen_addr
            .parse::<SocketAddr>()
            .is_ok_and(|addr| !addr.ip().is_loopback())
    {
        let remedy = if crate::transport::socket_activation::started_by_socket() {
            "Set auth_method = \"pam\" or an NLA password, or make the socket unit listen on \
             localhost (systemctl --user edit app-io.lamco.rdp-server.socket)."
        } else {
            "Set auth_method = \"pam\" or an NLA password, listen on localhost, or use \
             \"at-start\"."
        };
        return Err(ConfigRefused(format!(
            "The desktop is asked for permission when a client connects, and with no sign-in \
             anyone who can reach {} could raise that dialog. {remedy}",
            config.server.listen_addr
        ))
        .into());
    }
    Ok(())
}

impl LamcoRdpServer {
    pub async fn new(config: Config) -> Result<Self> {
        info!("Initializing server");
        let config = Arc::new(config);
        // Which process serves the Wayland socket, so a lost capture session can later be told
        // apart from a lost compositor (bug 47).
        #[cfg(feature = "wayland")]
        let compositor_probe = crate::compositor::CompositorProbe::open();

        info!("Probing compositor capabilities...");
        let capabilities = crate::compositor::probe_capabilities()
            .await
            .context("Failed to probe compositor capabilities")?;

        for quirk in &capabilities.profile.quirks {
            match quirk {
                crate::compositor::Quirk::RequiresWaylandSession => {
                    if !crate::compositor::is_wayland_session() {
                        warn!("⚠️  Not in Wayland session - may have issues");
                    }
                }
                crate::compositor::Quirk::SlowPortalPermissions => {
                    info!(
                        "📋 Slow portal permissions detected ({}ms timeout configured)",
                        capabilities.profile.portal_timeout_ms
                    );
                    // TODO: portal_timeout_ms not yet applied to Portal API calls
                }
                crate::compositor::Quirk::NeedsExplicitCursorComposite => {
                    info!("📋 Cursor compositing may be needed (no metadata cursor)");
                }
                crate::compositor::Quirk::RestartCaptureOnResize => {
                    info!("📋 Capture will restart on resolution changes");
                }
                crate::compositor::Quirk::MultiMonitorPositionQuirk => {
                    info!("📋 Multi-monitor positions may need adjustment");
                }
                _ => {
                    debug!("Applying quirk: {:?}", quirk);
                }
            }
        }

        info!(
            "✅ Compositor detection complete: {} (profile: {:?} capture, {:?} buffers)",
            capabilities.compositor,
            capabilities.profile.recommended_capture,
            capabilities.profile.recommended_buffer_type
        );

        // Wayland observers: color-management (per-output HDR/color state) and
        // output-management (wlroots, KWin or COSMIC outputs/modes + resolution
        // control). Each returns None when its protocol is absent, so they are
        // no-ops off the relevant compositors. cosmic-comp is Smithay-based, not
        // wlroots, but implements zwlr_output_manager_v1 (bug 74).
        #[cfg(feature = "wayland")]
        let color_observer = (config.display.color_management
            && capabilities.has_color_management())
        .then(crate::compositor::ColorObserver::spawn)
        .flatten();
        #[cfg(feature = "wayland")]
        // niri implements zwlr_output_management_v1 too (v4 in niri 26.04) and applies custom
        // modes once given a refresh rate, which the observer always sends; without the observer
        // there it offered Display Control and changed nothing.
        let output_observer = (config.display.output_management
            && (capabilities.compositor.is_wlroots_based()
                || matches!(
                    capabilities.compositor,
                    crate::compositor::CompositorType::Kde { .. }
                        | crate::compositor::CompositorType::Cosmic
                        | crate::compositor::CompositorType::Niri { .. }
                )))
        .then(crate::compositor::OutputObserver::spawn)
        .flatten();

        // Whether a client resize can change an output's mode: the output observer drives it
        // (wlroots or KWin output management) when resize_drives_output_mode allows.
        #[cfg(feature = "wayland")]
        let output_control = output_observer.is_some() && config.display.resize_drives_output_mode;
        #[cfg(not(feature = "wayland"))]
        let output_control = false;

        let mut service_registry = ServiceRegistry::from_compositor(capabilities.clone());
        // With clipboard turned off the portal session mustn't ask for clipboard access either: the
        // permission dialog would offer it and the portal would hold it for a session that never uses it.
        if !config.clipboard.enabled {
            service_registry = service_registry.disabled_by_config(
                ServiceId::Clipboard,
                "Disabled in the configuration (clipboard.enabled = false)",
            );
        }
        let service_registry = Arc::new(service_registry);
        service_registry.log_summary();

        let pam_level = service_registry.pam_auth_level();
        if pam_level >= ServiceLevel::BestEffort {
            info!("🔐 Authentication: PAM available ({:?})", pam_level);
        } else {
            info!("🔐 Authentication: PAM unavailable (see the PAM Authentication note above)");
            info!(
                "   Available methods: {:?}",
                service_registry.available_auth_methods()
            );
        }

        // Before any portal call: A start that would be refused mustn't put a permission dialog
        // on the host's screen first.
        refuse_unusable_sign_in(&config, &service_registry).await?;

        // A screen lock closes every session on GNOME: Know when the desktop is locked, and
        // unlock it for a client that signs in where the setup allows it. The wlroots-family
        // portals give nobody at the computer a way to stop the share, so a close there (a VT
        // switch on xdg-desktop-portal-wlr) is a lost session to restore; elsewhere, including a
        // desktop the probe couldn't name, a close with the screen unlocked is a stop.
        crate::session::desktop_lock::start_monitor();
        let clients_sign_in =
            config.security.auth_method == "pam" || config.security.security_mode == "hybrid";
        // A server that can't reach logind (a Snap whose logind interfaces aren't connected)
        // can't unlock, so it doesn't tell clients that signing in does.
        let can_unlock = config.server.unlock_on_sign_in
            && clients_sign_in
            && if crate::session::desktop_lock::logind_reachable().await {
                true
            } else {
                warn!(
                    "Can't reach logind, so a client's sign-in can't unlock the desktop or switch \
                     back to it after Switch user; clients are told to unlock it at the computer.{}",
                    crate::session::desktop_lock::snap_logind_hint()
                );
                false
            };
        crate::session::desktop_lock::set_unlock_at_sign_in(can_unlock);
        crate::session::desktop_lock::set_host_can_stop(!matches!(
            capabilities.compositor,
            crate::compositor::CompositorType::Sway { .. }
                | crate::compositor::CompositorType::Hyprland { .. }
                | crate::compositor::CompositorType::Niri { .. }
                | crate::compositor::CompositorType::Wlroots { .. }
                | crate::compositor::CompositorType::Weston
        ));

        let damage_level = service_registry.service_level(ServiceId::DamageTracking);
        let cursor_level = service_registry.service_level(ServiceId::MetadataCursor);
        let dmabuf_level = service_registry.service_level(ServiceId::DmaBufZeroCopy);

        info!("🎛️ Service-based feature configuration:");
        if damage_level >= ServiceLevel::BestEffort {
            info!(
                "   ✅ Damage tracking: {} - enabling adaptive FPS",
                damage_level
            );
        } else {
            info!(
                "   ⚠️ Damage tracking: {} - using frame diff fallback",
                damage_level
            );
        }

        if cursor_level >= ServiceLevel::BestEffort {
            info!(
                "   ✅ Metadata cursor: {} - client-side rendering",
                cursor_level
            );
        } else {
            info!(
                "   ⚠️ Metadata cursor: {} - painted cursor mode",
                cursor_level
            );
        }

        if dmabuf_level >= ServiceLevel::Guaranteed {
            info!("   ✅ DMA-BUF zero-copy: {} - optimal path", dmabuf_level);
        } else {
            info!("   ⚠️ DMA-BUF: {} - using memory copy path", dmabuf_level);
        }

        // Shared infrastructure created before session — used by all code paths
        let (shutdown_broadcast, _) = tokio::sync::broadcast::channel(16);
        let shutdown_broadcast = Arc::new(shutdown_broadcast);

        // Health monitor must exist before session creation so the reporter
        // can be wired into session handles for proactive death detection
        // Shared client-presence flag: the display handler flips it on client
        // connect/disconnect, and the health monitor reads it so a paused capture
        // stream between clients (PerConnection releases on disconnect) reads as
        // idle rather than degraded.
        let client_active_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (health_monitor, health_reporter, health_subscriber) = SessionHealthMonitor::new(
            shutdown_broadcast.subscribe(),
            Arc::clone(&client_active_flag),
        );
        let health_monitor_handle = tokio::spawn(health_monitor.run());

        let (event_tx, event_rx) = events::event_channel();

        // Core metrics collector — shared with EGFX handler and SnapshotCollector.
        // Instantiated early so all subsystems can record from startup.
        let metrics = Arc::new(crate::runtime::metrics::MetricsCollector::new());

        // Sensor registry for version-adaptive health monitoring.
        // Sensors are registered after protocol negotiation (EGFX, encoder, PipeWire).
        // The same Arc is shared with SnapshotCollector for snapshot aggregation.
        let sensor_registry = Arc::new(crate::health::sensors::registry::SensorRegistry::new());

        let snapshot_collector =
            Arc::new(crate::health::snapshot_collector::SnapshotCollector::new(
                Arc::clone(&metrics),
                Arc::clone(&sensor_registry),
            ));

        // Bridge health state changes to D-Bus signals so external consumers
        // (GUI, systemd, monitoring) see health transitions in real time
        let _health_bridge_handle = crate::health::start_health_dbus_bridge(
            health_subscriber.clone(),
            event_tx.clone(),
            shutdown_broadcast.subscribe(),
        );

        // Periodic performance snapshot emitter — pushes live metrics to D-Bus
        // subscribers (GUI, monitoring tools) at the configured interval
        if config.monitoring.enabled {
            let interval_secs = config.monitoring.snapshot_interval_secs;
            let perf_event_tx = event_tx.clone();
            let perf_snapshot = Arc::clone(&snapshot_collector);
            let perf_health_sub = health_subscriber.clone();
            let mut perf_shutdown = shutdown_broadcast.subscribe();
            tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(std::time::Duration::from_secs(u64::from(interval_secs)));
                // Skip the immediate first tick
                interval.tick().await;
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            let snap = perf_snapshot.snapshot();
                            let health = perf_health_sub.current();
                            let _ = perf_event_tx.send(ServerEvent::PerformanceUpdated {
                                fps: snap.fps.current_fps,
                                latency_ms: snap.egfx.frame_ack_rtt_ms,
                                queue_depth: snap.egfx.queue_depth,
                                encoder_backend: snap.encoder.as_ref()
                                    .map(|e| e.backend.clone())
                                    .unwrap_or_default(),
                                activity_level: snap.fps.activity_level.clone(),
                                current_qp: snap.encoder.as_ref()
                                    .and_then(|e| e.current_qp)
                                    .unwrap_or(0),
                                adaptation_enabled: snap.encoder.as_ref()
                                    .is_some_and(|e| e.adaptive_enabled),
                                damage_source: snap.fps.damage_source.clone(),
                                sensor_count: snap.sensor_snapshots.len() as u32,
                                bitrate_kbps: snap.encoder.as_ref()
                                    .map_or(0, |e| e.bitrate_kbps),
                                bandwidth_kbps_raw: snap.encoder.as_ref()
                                    .and_then(|e| e.bandwidth_kbps_raw)
                                    .unwrap_or(0),
                                bandwidth_kbps_filtered: snap.encoder.as_ref()
                                    .and_then(|e| e.bandwidth_kbps_filtered)
                                    .unwrap_or(0),
                                health_video: health.video.to_string(),
                                health_input: health.input.to_string(),
                                health_clipboard: health.clipboard.to_string(),
                                health_session: health.session.to_string(),
                            });
                        }
                        _ = perf_shutdown.recv() => break,
                    }
                }
            });
        }

        // Everything below is built before the desktop session exists, so the listener can open
        // while a permission dialog waits. A connection made before the session negotiates this
        // size; the capture's own follows with its first frame.
        // The host's primary output is the size the capture will most likely have.
        #[cfg(feature = "wayland")]
        let host_size =
            tokio::task::spawn_blocking(crate::compositor::output_size::primary_output_size)
                .await
                .ok()
                .flatten();
        #[cfg(not(feature = "wayland"))]
        let host_size: Option<(u32, u32)> = None;
        let (initial_width, initial_height) = host_size
            .and_then(|(w, h)| Some((u16::try_from(w).ok()?, u16::try_from(h).ok()?)))
            .filter(|&(w, h)| w >= 200 && h >= 200)
            .unwrap_or((1920, 1080));
        info!(
            "Desktop size until the session is attached: {initial_width}x{initial_height} ({})",
            if host_size.is_some() {
                "the primary output's"
            } else {
                "no output found; a stand-in"
            }
        );

        let (input_tx, input_rx) = tokio::sync::mpsc::channel(256); // Priority 1: Input - increased for mouse burst handling
        let (_control_tx, control_rx) = tokio::sync::mpsc::channel(16); // Priority 2: Control
        let (_clipboard_tx, clipboard_rx) = tokio::sync::mpsc::channel(8); // Priority 3: Clipboard
        let (graphics_tx, graphics_rx) = tokio::sync::mpsc::channel(64); // Priority 4: Graphics - increased for frame coalescing
        info!("📊 Full multiplexer queues created:");
        info!("   Input queue: 256 (Priority 1 - handles mouse bursts)");
        info!("   Control queue: 16 (Priority 2 - session critical)");
        info!("   Clipboard queue: 8 (Priority 3 - user operations)");
        info!("   Graphics queue: 64 (Priority 4 - damage region coalescing)");

        let compression_mode = match config.egfx.zgfx_compression.to_lowercase().as_str() {
            "auto" => CompressionMode::Auto,
            "always" => CompressionMode::Always,
            _ => CompressionMode::Never, // Default: no compression
        };
        info!("ZGFX compression mode: {:?}", compression_mode);

        let force_avc420_only = false;
        let mut gfx_factory = LamcoGfxFactory::with_config(
            initial_width,
            initial_height,
            force_avc420_only,
            config.egfx.max_frames_in_flight,
            compression_mode,
        );
        gfx_factory.set_monitoring(Arc::clone(&metrics), snapshot_collector.egfx_state());
        gfx_factory.set_health_reporter(health_reporter.clone());

        // Register EGFX sensor with base signals. Version-gated QoE signal becomes available
        // after on_ready() updates EgfxSnapshot.negotiated_version. The sensor reads live data
        // from the shared EgfxSnapshot state.
        sensor_registry.register(Arc::new(crate::health::sensors::egfx::EgfxSensor::new(
            "pending",
            snapshot_collector.egfx_state(),
        )));
        // Register encoder sensor — reads from the shared encoder state. Snapshot values populate
        // after encoder creation in the pipeline loop.
        sensor_registry.register(Arc::new(
            crate::health::sensors::encoder::EncoderSensor::new(
                "pending",
                snapshot_collector.encoder_state(),
            ),
        ));

        let gfx_handler_state = gfx_factory.handler_state();
        let gfx_server_handle = gfx_factory.server_handle();

        // NetworkAutoDetect measurements (RTT, bandwidth and its generation) reach
        // the display handler with each connection's DisplayContext.
        let autodetect_probe_state = Arc::clone(&gfx_handler_state);
        info!("EGFX factory created for H.264/AVC420+AVC444 streaming");

        let display_handler = Arc::new(LamcoDisplayHandler::new_detached(
            initial_width,
            initial_height,
            Some(graphics_tx),
            Some(gfx_server_handle),
            Some(gfx_handler_state),
            Arc::clone(&config),
            Arc::clone(&service_registry),
            Arc::clone(&client_active_flag),
        ));

        display_handler
            .set_health_reporter(health_reporter.clone())
            .await;
        display_handler
            .set_health_subscriber(health_subscriber.clone())
            .await;

        // Wire PipeWire sensor for version-adaptive health monitoring
        let pw_version = crate::runtime::diagnostics::get_pipewire_version()
            .and_then(|v| {
                let parts: Vec<&str> = v.split('.').collect();
                if parts.len() >= 3 {
                    Some((
                        parts[0].parse::<u32>().unwrap_or(0),
                        parts[1].parse::<u32>().unwrap_or(0),
                        parts[2].parse::<u32>().unwrap_or(0),
                    ))
                } else {
                    None
                }
            })
            .unwrap_or((0, 3, 0));
        let pw_sensor = Arc::new(crate::health::sensors::pipewire::PipeWireSensor::new(
            pw_version,
        ));
        sensor_registry
            .register(Arc::clone(&pw_sensor) as Arc<dyn crate::health::sensors::HealthSensor>);
        display_handler.set_pipewire_sensor(pw_sensor).await;

        // Wire EGFX snapshot for encoding adaptation feedback loop
        display_handler
            .set_egfx_snapshot(snapshot_collector.egfx_state())
            .await;

        // Wire FPS snapshot for D-Bus/GUI live-metrics reporting
        display_handler
            .set_fps_state(snapshot_collector.fps_state())
            .await;

        // Wire encoder-state sink so telemetry reports the active backend
        // (openh264/vaapi) once the pipeline creates the encoder.
        display_handler
            .set_encoder_state(snapshot_collector.encoder_state())
            .await;

        let update_sender = display_handler.get_update_sender();
        let _graphics_drain_handle =
            graphics_drain::start_graphics_drain_task(graphics_rx, update_sender);
        info!("Graphics drain task started");

        Arc::clone(&display_handler).start_pipeline();

        // Input goes through a handle that forwards to the desktop session once it's attached.
        let late_session = Arc::new(crate::session::LateSession::new());
        let input_handler = LamcoInputHandler::new(
            Arc::clone(&late_session) as Arc<dyn crate::session::strategy::SessionHandle>,
            display_handler::input_monitors(&[crate::portal::StreamInfo {
                node_id: 0,
                position: (0, 0),
                size: (u32::from(initial_width), u32::from(initial_height)),
                source_type: crate::portal::SourceType::Monitor,
                mapping_id: None,
                pipewire_serial: None,
            }]),
            0,
            input_tx.clone(), // Multiplexer input queue sender (for handler callbacks)
            input_rx,         // Multiplexer input queue receiver (for batching task)
            shutdown_broadcast.subscribe(), // Shutdown signal for batching task
            display_handler.frame_gate(),
        )
        .context("Failed to create input handler")?;

        // Set from each client's Client Info flags by the connection handler.
        let client_capture = ClientCapture::default();
        let keyboard_layout_handler = KeyboardLayoutConnectionHandler::new(
            Arc::clone(&input_handler.keyboard_handler),
            display_handler.client_monitors_cell(),
            display_handler.client_scale_request_cell(),
            client_capture.clone(),
        );
        type RdpeiFactory = Box<dyn ironrdp_server::RdpeiServerFactory>;
        let rdpei_factory: Option<RdpeiFactory> = config
            .input
            .enable_touch
            .then(|| Box::new(create_rdpei_factory(input_handler.input_sender())) as RdpeiFactory);

        info!("Input handler created successfully");

        display_handler
            .set_input_handler(Arc::new(input_handler.clone()))
            .await;

        // Input is handled by input_handler's batching task;
        // multiplexer loop handles control/clipboard priorities
        tokio::spawn(multiplexer_loop::run_multiplexer_drain_loop(
            control_rx,
            clipboard_rx,
        ));
        info!("🚀 Full multiplexer drain loop started (control + clipboard priorities)");

        info!("Setting up TLS");
        let tls_config = TlsConfig::from_files_with_options(
            &config.security.cert_path,
            &config.security.key_path,
            config.security.require_tls_13,
        )
        .context("Failed to load TLS certificates")?;

        let tls_acceptor = tokio_rustls::TlsAcceptor::from(tls_config.server_config());
        let tls_pub_key = tls_config.public_key().ok();
        if let Some(leaf) = tls_config.cert_chain_der().first() {
            crate::login::gate().set_certificate_fingerprint(certificate_fingerprint(leaf));
        }

        let codecs = server_codecs_capabilities(&["remotefx"])
            .map_err(|e| anyhow::anyhow!("Failed to create codec capabilities: {e}"))?;

        // The clipboard manager exists from the start, so every connection gets its channel;
        // the provider behind it comes with the desktop session.
        let clipboard_manager = if config.clipboard.enabled {
            info!("Initializing clipboard manager");
            let type_filter = crate::clipboard::type_filter::TypeFilter::from_allowed_types(
                &config.clipboard.allowed_types,
            );
            if type_filter.restricts() {
                info!(
                    "Clipboard: clipboard.allowed_types keeps out {:?}",
                    type_filter.refused()
                );
            }
            let clipboard_config = ClipboardOrchestratorConfig {
                max_data_size: config.clipboard.max_size,
                type_filter,
                rate_limit_ms: config.clipboard.rate_limit_ms,
                kde_syncselection_hint: config.clipboard.kde_syncselection_hint,
                pasted_files: config.clipboard.pasted_files,
                pasted_file_hours: config.clipboard.pasted_file_hours,
                ..ClipboardOrchestratorConfig::default()
            };
            match ClipboardOrchestrator::new(clipboard_config).await {
                Ok(mut clipboard_mgr) => {
                    clipboard_mgr.set_health_reporter(health_reporter.clone());
                    Some(Arc::new(Mutex::new(clipboard_mgr)))
                }
                Err(e) => {
                    warn!("Clipboard initialization failed, continuing without: {e}");
                    None
                }
            }
        } else {
            info!("Clipboard disabled by configuration");
            None
        };
        let clipboard_factory = clipboard_manager.as_ref().map(|manager| {
            Box::new(LamcoCliprdrFactory::new(Arc::clone(manager)))
                as Box<dyn ironrdp_server::CliprdrServerFactory>
        });

        // Audio capture targets the default sink monitor (desktop output),
        // which lamco-pipewire selects via stream.capture.sink=true when no node
        // is given. The ScreenCast video node is not an audio node, so it must
        // not be passed here.
        let sound_factory = create_sound_factory(&config.audio, None);
        let microphone_factory = create_microphone_factory(&config.audio_input, client_capture);
        let udp_bind_addr =
            resolve_udp_bind_addr(&config.udp_transport, &config.server.listen_addr);
        if config.audio.enabled {
            info!(
                "Audio support enabled: codec={}, sample_rate={}, channels={}",
                config.audio.codec, config.audio.sample_rate, config.audio.channels
            );
            // A host with no sink gets the server's own now, so applications
            // started before any client connects have somewhere to play.
            tokio::spawn(async { crate::audio::AudioRoute::Own.ensure_sink().await });
        } else {
            debug!("Audio support disabled by configuration");
        }

        info!("Building IronRDP server");
        let listen_addr: SocketAddr = config
            .server
            .listen_addr
            .parse()
            .context("Invalid listen address")?;

        let policy = connection_policy(
            &config.security.auth_method,
            hybrid_in_use(&config.security.security_mode, tls_pub_key.is_some()),
        );
        let addr_builder = RdpServer::builder().with_addr(listen_addr);
        let handler_builder = if is_standard_rdp_security(&config.security.security_mode) {
            warn!(
                "Security: Standard RDP Security (no TLS, no encryption) — accept only \
                 over hypervisor-isolated transports (vsock / Hyper-V ESM)"
            );
            addr_builder.with_no_security()
        } else if config.security.security_mode == "hybrid" {
            if let Some(pub_key) = tls_pub_key {
                info!("Configuring Hybrid security (NLA/CredSSP)");
                addr_builder.with_hybrid(tls_acceptor, pub_key)
            } else {
                warn!("Hybrid requested but public key extraction failed, using TLS");
                addr_builder.with_tls(tls_acceptor)
            }
        } else {
            addr_builder.with_tls(tls_acceptor)
        };
        let handler_builder = handler_builder
            .with_input_handler(input_handler.clone())
            .with_display_handler((*display_handler).clone())
            .with_bitmap_codecs(codecs)
            .with_cliprdr_factory(clipboard_factory)
            .with_gfx_factory(offered_gfx_factory(config.egfx.enabled, gfx_factory))
            .with_sound_factory(Some(Box::new(sound_factory)))
            .with_rdpei_factory(rdpei_factory)
            .with_rdpeai_factory(microphone_factory)
            .with_connection_policy(policy)
            .with_connection_handler(Some(Box::new(keyboard_layout_handler)))
            .with_auto_reconnect_on_request(true)
            // Told of the user's logon only once the login gate admits (MS-RDPBCGR 3.3.5.10.1).
            .with_logon_notification_on_request(true);
        let handler_builder = if let Some(udp_addr) = udp_bind_addr {
            handler_builder.with_udp_transport(udp_addr)
        } else {
            handler_builder
        };
        let mut rdp_server = handler_builder.build();
        crate::login::gate().set_auto_reconnect_issuer(rdp_server.auto_reconnect_cookie_handle());
        crate::login::gate().set_logon_notifier(rdp_server.handle().clone());

        display_handler
            .set_server_event_sender(rdp_server.event_sender().clone())
            .await;
        info!("Server event sender configured in display handler");

        // Phase 3: drive server-side auto-detect for this session.
        rdp_server.enable_autodetect();
        spawn_autodetect_probe(
            rdp_server.event_sender().clone(),
            autodetect_probe_state,
            shutdown_broadcast.subscribe(),
        );

        #[cfg(feature = "wayland")]
        display_handler.set_wayland_observers(color_observer.clone(), output_observer.clone());

        // Until the desktop session is attached, a client that signs in sees why there's no
        // desktop yet.
        crate::login::gate().show_notice(attach::starting_notice());

        let portal_session = Arc::new(parking_lot::Mutex::new(None));
        let attach_failure: Arc<parking_lot::Mutex<Option<anyhow::Error>>> = Arc::default();
        let pending_attach = attach::AttachContext {
            config: Arc::clone(&config),
            capabilities,
            service_registry,
            health_reporter,
            health_subscriber: health_subscriber.clone(),
            shutdown_broadcast: Arc::clone(&shutdown_broadcast),
            event_tx: event_tx.clone(),
            rdp_events: rdp_server.event_sender().clone(),
            display_handler: Arc::clone(&display_handler),
            input_handler,
            late_session: Arc::clone(&late_session),
            clipboard_manager: clipboard_manager.clone(),
            portal_session: Arc::clone(&portal_session),
            failure: Arc::clone(&attach_failure),
            client_active: client_active_flag,
            output_control,
            #[cfg(feature = "wayland")]
            compositor_probe,
            recoveries: Arc::default(),
            session_tasks: Arc::default(),
            loss_watch: Arc::default(),
            tokens: Arc::default(),
        };

        info!("Server built; the desktop session is attached once it's running");

        Ok(Self {
            config,
            rdp_server,
            display_handler,
            session_handle: late_session,
            clipboard_manager,
            portal_session,
            pending_attach: Some(pending_attach),
            attach_failure,
            activated_fds: None,
            shutdown_broadcast,
            event_tx,
            event_rx: Some(event_rx),
            health_subscriber: Some(health_subscriber),
            health_monitor_handle: Some(health_monitor_handle),
            metrics,
            snapshot_collector,
            cleanup_done: false,
        })
    }

    /// Create the desktop session and attach it now, without serving: For `--grant-permission`,
    /// which only wants the dialog answered and the token stored. `run` does this beside the
    /// accept loop.
    pub async fn attach_desktop_now(&mut self) -> Result<()> {
        match self.pending_attach.take() {
            Some(pending) => Box::pin(attach::attach_desktop(pending)).await,
            None => Ok(()),
        }
    }

    /// Get the performance snapshot collector for monitoring consumers.
    ///
    /// Returns an Arc that can be shared with D-Bus manager, HTTP metrics
    /// server, and other consumers that need performance data.
    pub fn snapshot_collector(&self) -> Arc<crate::health::snapshot_collector::SnapshotCollector> {
        Arc::clone(&self.snapshot_collector)
    }

    /// A handle to the RDP server, for requests from outside its loop (the management interface).
    pub fn rdp_handle(&self) -> ironrdp_server::RdpServerHandle {
        self.rdp_server.handle().clone()
    }

    /// Clone the health subscriber for external consumers (D-Bus manager).
    pub fn health_subscriber(&self) -> Option<HealthSubscriber> {
        self.health_subscriber.clone()
    }

    /// Get the core metrics collector for subsystems that need to record metrics.
    pub fn metrics(&self) -> Arc<crate::runtime::metrics::MetricsCollector> {
        Arc::clone(&self.metrics)
    }

    /// Run the server, blocking until shutdown.
    pub async fn run(mut self) -> Result<()> {
        let security_label = match self.config.security.security_mode.as_str() {
            "hybrid" => "Hybrid (NLA/CredSSP)",
            "auto" => "Auto",
            "rdp" | "none" => "Standard RDP (no TLS/encryption)",
            _ => "TLS",
        };

        if std::env::var("WAYLAND_DISPLAY").is_err() {
            warn!("WAYLAND_DISPLAY is not set - screen capture will not work");
            warn!(
                "Start the server from a Wayland graphical session or set WAYLAND_DISPLAY manually"
            );
        }

        info!("╔════════════════════════════════════════════════════════════╗");
        info!("║          Server Starting                                   ║");
        info!("╚════════════════════════════════════════════════════════════╝");
        info!("  Listen Address: {}", self.config.server.listen_addr);
        info!("  Security: {} (rustls 0.23)", security_label);
        let codec_label = if self.config.egfx.enabled {
            "EGFX (H.264 AVC420/AVC444; RemoteFX Progressive without H.264)"
        } else {
            "RemoteFX bitmaps"
        };
        info!("  Codec: {codec_label}");
        info!("  Max Connections: {}", self.config.server.max_connections);
        info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");

        // Emit running status
        let _ = self.event_tx.send(ServerEvent::StatusChanged {
            old: "starting".into(),
            new: "running".into(),
            message: format!("Listening on {}", self.config.server.listen_addr),
        });

        info!("Server is ready and listening for RDP connections");
        info!("Waiting for clients to connect...");

        let effective_auth_method = self.config.security.auth_method.as_str();

        // IronRDP needs credentials for the protocol handshake.
        // For Hybrid/NLA mode, CredSSP requires valid credentials to complete
        // the NTLM challenge-response exchange — the acceptor errors out with
        // "no credentials while doing credssp" if creds are None.
        // Credential resolution:
        //   credssp_credentials present → username from config, password from
        //     the secret store (required for hybrid without PAM)
        //   auth_method=pam → PamValidator (set below) handles validation post-CredSSP
        //   otherwise → None (only valid for tls-only mode)
        let initial_creds =
            resolve_nla_credentials(self.config.security.credssp_credentials.as_ref()).await;
        let use_hybrid = resolve_security_mode(
            &self.config.security.security_mode,
            effective_auth_method,
            initial_creds.is_some(),
        );
        let have_nla_credentials = initial_creds.is_some();
        self.rdp_server.set_credentials(initial_creds);

        // Set up PAM credential validator if auth_method=pam
        let pam_validator = if effective_auth_method == "pam" {
            let validator = std::sync::Arc::new(crate::security::PamValidator::new(None));
            validator.set_event_sender(self.event_tx.clone());
            self.rdp_server
                .set_credential_validator(Some(validator.clone()));
            info!("PAM credential validator attached to RDP server");
            // Clients that send no password get the server-drawn login
            // screen; until someone signs in, no connection sees the desktop.
            crate::login::gate()
                .require_login(validator.access(), self.rdp_server.event_sender().clone());
            Some(validator)
        } else {
            None
        };

        if use_hybrid {
            info!("Security mode: Hybrid (NLA/CredSSP)");
            if !have_nla_credentials && effective_auth_method != "pam" {
                warn!(
                    "Hybrid mode active but no NLA credentials are available — \
                     clients will fail with 'no credentials while doing credssp'. \
                     Set [security].credssp_credentials.username in config and store \
                     the password with --set-nla-password."
                );
            }
        } else if is_standard_rdp_security(&self.config.security.security_mode) {
            info!("Security mode: Standard RDP Security (no TLS/encryption)");
        } else {
            info!("Security mode: TLS");
        }

        if use_hybrid && have_nla_credentials && effective_auth_method == "none" {
            info!("Authentication: NLA, with the configured username and password");
        } else {
            info!("Authentication: {}", effective_auth_method);
        }

        // Exposure guard (defense-in-depth, mirrors the qemu console's startup
        // refusal): an unauthenticated listener on a routable address serves RDP
        // to anyone who can reach the port. The desktop product still gates
        // capture interactively via the Portal, so this warns loudly rather than
        // refusing — but auth_method=none on a non-loopback bind is rarely
        // intended outside a trusted network.
        // NLA with a configured password is a sign-in too, whatever auth_method says.
        if effective_auth_method == "none"
            && !(use_hybrid && have_nla_credentials)
            && let Ok(addr) = self.config.server.listen_addr.parse::<SocketAddr>()
            && !addr.ip().is_loopback()
        {
            warn!(
                "⚠️  Unauthenticated RDP (auth_method=none) on routable address {} — anyone who \
                 can reach this port can connect. Set auth_method=pam, configure \
                 credssp_credentials, or bind to localhost unless this is a trusted network.",
                addr
            );
        }

        // Phase 1 of the unified transport accept layer, retrofit 2026-05-16
        // to use the AcceptDeployment trait pattern.
        //
        // WlrDirectDeployment encapsulates the per-binary differences (TOML
        // transports config, mpsc D-Bus event sink, PAM validator, broadcast
        // shutdown, Portal-validity closure). AcceptDispatcher consumes the
        // trait and stays binary-agnostic.
        //
        // See:
        // - docs/design/transport/TRANSPORT-PHASE-1-SDS-2026-05-16.md
        // - docs/design/transport/TRANSPORT-PHASE-1-RETROFIT-SDS-2026-05-16.md
        let deployment = deployment::WlrDirectDeployment::new(
            self.config.clone(),
            self.display_handler.clone(),
            self.health_subscriber.clone(),
            self.event_tx.clone(),
            pam_validator.clone(),
            self.shutdown_broadcast.clone(),
            Arc::clone(&self.session_handle) as Arc<dyn crate::session::strategy::SessionHandle>,
        )
        .with_activated_fds(self.activated_fds.take().unwrap_or_default());

        // The desktop session is created beside the accept loop, so clients can connect while
        // its permission dialog waits; a decline or failure ends the server with its reason.
        let attach_failure = Arc::clone(&self.attach_failure);
        if let Some(pending) = self.pending_attach.take() {
            spawn_unlock_at_sign_in(
                Arc::clone(&pending.client_active),
                self.shutdown_broadcast.subscribe(),
            );
            let compositor = pending.capabilities.compositor.clone();
            let on_connect = self.config.server.desktop_session == "on-connect";
            let release_when_idle = on_connect && self.config.server.release_when_idle;
            let client_active = Arc::clone(&pending.client_active);
            let rdp_events = self.rdp_server.event_sender().clone();
            let shutdown = Arc::clone(&self.shutdown_broadcast);
            let failure = Arc::clone(&attach_failure);
            let event_tx = self.event_tx.clone();
            tokio::spawn(async move {
                if on_connect {
                    info!(
                        "The desktop session is requested when the first client has signed in \
                         (server.desktop_session = \"on-connect\")"
                    );
                    let _ = event_tx.send(ServerEvent::StatusChanged {
                        old: "starting".into(),
                        new: "listening".into(),
                        message: "No desktop session until a client signs in".into(),
                    });
                    crate::startup_notice::listening_without_desktop();
                    let mut stopping = shutdown.subscribe();
                    // A client is active once its connection is up, which NLA authenticates
                    // first; the login gate admits a PAM one.
                    loop {
                        if client_active.load(std::sync::atomic::Ordering::Acquire)
                            && crate::login::gate().is_admitted()
                        {
                            break;
                        }
                        tokio::select! {
                            () = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                            _ = stopping.recv() => return,
                        }
                    }
                    info!("A client has signed in: requesting the desktop session");
                }
                let idle = release_when_idle.then(|| pending.clone());
                let attached = Box::pin(run_attach(
                    pending,
                    compositor.clone(),
                    rdp_events.clone(),
                    Arc::clone(&shutdown),
                    Arc::clone(&failure),
                ))
                .await;
                if attached && let Some(ctx) = idle {
                    Box::pin(release_while_idle(
                        ctx, compositor, rdp_events, shutdown, failure,
                    ))
                    .await;
                }
            });
        }

        let mut result =
            crate::transport::AcceptDispatcher::run(deployment, &mut self.rdp_server).await;
        if let Some(failure) = attach_failure.lock().take() {
            result = Err(failure);
        }

        if let Err(ref e) = result {
            error!("Server stopped with error: {:#}", e);
            if self.config.notifications.on_error {
                crate::notify::send("server-error", "RDP Server Error", &format!("{e:#}"), true)
                    .await;
            }
        } else {
            info!("Server stopped gracefully");
        }

        info!("Performing post-run cleanup...");
        // Health return value is irrelevant here — we're shutting down regardless
        self.on_disconnect().await;

        if let Err(e) = self.cleanup_resources().await {
            warn!("Resource cleanup failed: {:#}", e);
        }

        result
    }

    /// Listen on the sockets systemd passed in rather than binding `server.listen_addr`.
    pub fn use_activated_fds(&mut self, fds: crate::transport::ActivatedFds) {
        self.activated_fds = Some(fds);
    }

    /// Take the server event receiver for D-Bus signal relay wiring.
    ///
    /// Call this before `run()` and pass the receiver to `dbus::events::start_signal_relay()`.
    /// If not taken, server events are silently dropped (no receiver on the channel).
    pub fn take_event_receiver(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<ServerEvent>> {
        self.event_rx.take()
    }

    /// Useful for signal handlers that need to trigger shutdown after `run()` consumes self.
    pub fn shutdown_sender(
        &self,
    ) -> tokio::sync::mpsc::UnboundedSender<ironrdp_server::ServerEvent> {
        self.rdp_server.event_sender().clone()
    }

    /// Broadcast sender for coordinating shutdown across all async tasks.
    /// Signal handlers should send on this AND on `shutdown_sender()` —
    /// IronRDP needs the Quit event to close the TLS connection gracefully,
    /// while the broadcast breaks our outer select loop and stops clipboard/PipeWire tasks.
    pub fn shutdown_broadcast(&self) -> Arc<tokio::sync::broadcast::Sender<()>> {
        Arc::clone(&self.shutdown_broadcast)
    }

    /// Signal graceful shutdown. Actual cleanup happens in cleanup_resources().
    pub fn signal_shutdown(&self) {
        info!("Initiating graceful shutdown");
        let _ = self
            .rdp_server
            .event_sender()
            .send(ironrdp_server::ServerEvent::Quit(
                "Shutdown requested".to_string(),
            ));
        let _ = self.shutdown_broadcast.send(());
    }

    /// Explicit cleanup preventing KDE Portal crashes during reconnect.
    /// Portal sessions must be closed and clipboard operations cancelled
    /// before resources are freed. See: docs/COMPREHENSIVE-CLEANUP-PLAN-2026-02-03.md Phase 1
    pub async fn cleanup_resources(&mut self) -> Result<()> {
        if self.cleanup_done {
            debug!("Cleanup already performed, skipping");
            return Ok(());
        }
        self.cleanup_done = true;

        info!("═══════════════════════════════════════════════════════════");
        info!("  Server Shutdown - Cleaning Resources");
        info!("═══════════════════════════════════════════════════════════");

        // Emit stopped status via D-Bus before tearing down subsystems
        let _ = self.event_tx.send(ServerEvent::StatusChanged {
            old: "running".into(),
            new: "stopped".into(),
            message: "Server shutting down".into(),
        });

        info!("  Broadcast shutdown signal to all subsystems...");
        let subscriber_count = self.shutdown_broadcast.receiver_count();
        info!("  Broadcasting to {} subscribers", subscriber_count);
        let _ = self.shutdown_broadcast.send(());
        info!("  ✅ Shutdown broadcast sent");

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        if let Some(clipboard_arc) = &self.clipboard_manager {
            info!("  Shutting down clipboard manager...");
            let mut clipboard = clipboard_arc.lock().await;
            clipboard.shutdown().await?;
            info!("  ✅ Clipboard manager stopped");
        }

        self.display_handler
            .restore_output_modes_before_exit()
            .await;

        // PipeWire is in Arc<Mutex<>> with references from spawned tasks;
        // explicit shutdown ensures immediate cleanup
        info!("  Shutting down PipeWire...");
        self.display_handler.shutdown_pipewire().await;

        let portal_session = self.portal_session.lock().clone();
        if let Some(session_arc) = &portal_session {
            info!("  Closing Portal session...");

            let session_guard = session_arc.read().await;

            match session_guard.close().await {
                Ok(()) => {
                    info!("  ✅ Portal session closed successfully");
                }
                Err(e) => {
                    warn!("  ⚠️  Portal session close failed: {}", e);
                    // Best effort cleanup
                }
            }
        }

        info!("  ═══════════════════════════════════════════════════════════");
        info!("  ✅ Server shutdown complete");
        info!("  ═══════════════════════════════════════════════════════════");

        Ok(())
    }

    /// Clears transient state without closing Portal session (reusable for reconnect).
    /// The Portal session, PipeWire stream, and input handler survive for the next client.
    ///
    /// Returns `true` if the server can accept another client. Video/input failures
    /// return `true` because the display pipeline reinitializes per-connection.
    /// Returns `false` only when the Portal session itself was destroyed by the
    /// compositor — the D-Bus session object is gone and can't be recreated.
    async fn on_disconnect(&self) -> bool {
        perform_disconnect_cleanup(&self.display_handler, self.health_subscriber.as_ref(), true)
            .await
    }
}

/// Standalone cleanup logic shared between `LamcoRdpServer::on_disconnect` and
/// the closure captured by `transport::LamcoConnectionHandler` (which needs to
/// call this without holding a reference to the full server struct).
///
/// Returns `false` only when the Portal session was destroyed by the compositor
/// — the D-Bus session object is gone and can't be recreated.
pub(crate) async fn perform_disconnect_cleanup(
    display_handler: &LamcoDisplayHandler,
    health_subscriber: Option<&HealthSubscriber>,
    served: bool,
) -> bool {
    if served {
        info!("Client disconnected - performing cleanup");

        // Stop the pipeline from encoding/sending frames to a dead channel.
        // PipeWire frames are still drained to keep the stream responsive,
        // but no CPU is wasted on encoding or queue pressure.
        display_handler.on_client_disconnect();
        display_handler.report_client_disconnected().await;

        // Drive the clipboard connection-lifecycle teardown: clear the Ready
        // latch, drop per-connection state, and release any local clipboard
        // ownership held on the now-gone remote's behalf.
        display_handler.notify_clipboard_disconnect().await;
    } else {
        // A connection that never served (a fast handshake-failure client probe)
        // must NOT pause the pipeline or tear down clipboard. The real client can
        // be actively served on an overlapping connection, and pausing it here is
        // exactly what left frame processing stuck (frames captured, none sent)
        // after a reconnect.
        debug!("Unserved/probe disconnect — skipping pipeline pause and clipboard teardown");
    }

    // Check health state to decide whether this server instance can accept
    // another client. Only session destruction (compositor closed the Portal
    // session) is truly fatal — the D-Bus session object is gone and can't be
    // recreated without user interaction. Video/input failures are recoverable:
    // a new client connection restarts the display pipeline.
    if let Some(subscriber) = health_subscriber {
        let mut health = subscriber.current();

        // A served disconnect has just reported ClientDisconnected, which clears
        // the degradation its own channel teardown caused; read before the
        // monitor applies it, every normal disconnect warned about it.
        // The clone inherits a stale "seen" version, so its first changed()
        // can return for an earlier update; keep waiting until the state moves
        // off Degraded or the deadline passes.
        if served && health.overall == crate::health::OverallHealth::Degraded {
            let mut settled = subscriber.clone();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
            while health.overall == crate::health::OverallHealth::Degraded {
                match tokio::time::timeout_at(deadline, settled.changed()).await {
                    Ok(Ok(())) => health = subscriber.current(),
                    _ => break,
                }
            }
        }

        if health.session.is_failed() && crate::session::desktop_lock::closed_by_lock() {
            // The desktop locked, which closes every session on GNOME: The session opens again
            // when it's unlocked, by the next client's sign-in or at the computer.
            info!("The session was closed by the desktop locking; still accepting clients");
            return true;
        }
        if health.session.is_failed() {
            // Session destroyed by compositor — irrecoverable without restart
            error!("Portal session destroyed — cannot accept new clients");
            error!("  session: {}", health.session);
            error!("  video: {}", health.video);
            error!("  input: {}", health.input);
            error!("  clipboard: {}", health.clipboard);
            return false;
        }

        match health.overall {
            crate::health::OverallHealth::Invalid => {
                // Subsystem failure (video/input) but session is alive.
                // The next client connection will reinitialize the display
                // pipeline, so we can accept another connection.
                warn!(
                    "Session health is invalid (subsystem failure) but Portal session is alive — accepting new clients"
                );
                warn!("  video: {}", health.video);
                warn!("  input: {}", health.input);
                warn!("  clipboard: {}", health.clipboard);
            }
            crate::health::OverallHealth::Degraded => {
                warn!("Session health is degraded — will accept new clients cautiously");
                warn!("  video: {}", health.video);
                warn!("  input: {}", health.input);
            }
            _ => {
                info!("Disconnect cleanup complete - ready for next connection");
            }
        }
    } else {
        info!("Disconnect cleanup complete - ready for next connection");
    }

    true
}

/// How long a client is shown the declined or failed notice before its connection closes.
const NOTICE_BEFORE_CLOSE: std::time::Duration = std::time::Duration::from_secs(5);
/// How long the session may take before the notice says a dialog is probably waiting.
const SESSION_WAIT_NOTICE: std::time::Duration = std::time::Duration::from_secs(10);

/// Attach the desktop session to the listening server. Shows the waiting notice once the session
/// has taken long enough that a dialog is probably open. On a decline or a failure the connected
/// client sees why, then gets a Set Error Info PDU with `ERRINFO_SERVER_DENIED_CONNECTION`
/// (MS-RDPBCGR 2.2.5.1.1; the server then disconnects it, 3.3.5.7.1), and the server stops with
/// the reason, which `main` turns into its exit status.
/// Returns whether the desktop was attached; otherwise the server is stopping, with the reason
/// recorded.
async fn run_attach(
    pending: attach::AttachContext,
    compositor: crate::compositor::CompositorType,
    rdp_events: tokio::sync::mpsc::UnboundedSender<ironrdp_server::ServerEvent>,
    shutdown: Arc<tokio::sync::broadcast::Sender<()>>,
    failure: Arc<parking_lot::Mutex<Option<anyhow::Error>>>,
) -> bool {
    let client_active = Arc::clone(&pending.client_active);
    let event_tx = pending.event_tx.clone();
    let mut attaching = Box::pin(attach::attach_desktop(pending));
    let outcome = tokio::select! {
        outcome = &mut attaching => outcome,
        () = tokio::time::sleep(SESSION_WAIT_NOTICE) => {
            use crate::session::desktop_lock::{self, Readiness};
            // A desktop that's locked or not on screen is the hold-up to name: A permission notice
            // over GNOME's lock sent the person looking for a dialog that wasn't there (a start on
            // a locked deb13-gnome-128, 2026-11-29), and nobody can answer one behind a lock.
            let notice = match desktop_lock::readiness().await {
                Readiness::Ready => {
                    info!(
                        "The desktop session is still being created; a permission dialog is \
                         probably open"
                    );
                    attach::waiting_notice(&compositor)
                }
                Readiness::Locked => {
                    info!("The desktop session is still being created: The desktop is locked");
                    attach::locked_notice(desktop_lock::unlocks_at_sign_in())
                }
                Readiness::OffScreen { greeter } => {
                    info!("The desktop session is still being created: The desktop isn't on screen");
                    attach::off_screen_notice(desktop_lock::unlocks_at_sign_in() && greeter)
                }
            };
            let _ = event_tx.send(ServerEvent::StatusChanged {
                old: "starting".into(),
                new: "waiting".into(),
                message: format!("{}. {}", notice.title, notice.lines.join(" ")),
            });
            crate::login::gate().show_notice(notice);
            attaching.await
        }
    };
    let Err(error) = outcome else {
        let _ = event_tx.send(ServerEvent::StatusChanged {
            old: "starting".into(),
            new: "running".into(),
            message: "Serving the desktop".into(),
        });
        crate::startup_notice::serving();
        return true;
    };
    let declined = permission_declined(&error);
    if declined {
        warn!(
            "The remote desktop was declined on the desktop: {}",
            error.root_cause()
        );
        crate::login::gate().show_notice(attach::declined_notice());
    } else {
        error!("The desktop session couldn't be created: {error:#}");
        crate::login::gate().show_notice(attach::failed_notice());
    }
    // Recorded before the client is disconnected, which can end the server.
    *failure.lock() = Some(error);
    if client_active.load(std::sync::atomic::Ordering::Acquire) {
        tokio::time::sleep(NOTICE_BEFORE_CLOSE).await;
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
        let _ = rdp_events.send(ironrdp_server::ServerEvent::Disconnect(
            ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerDeniedConnection),
        ));
        // The client is told before the server goes.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let _ = rdp_events.send(ironrdp_server::ServerEvent::Quit(
        "the desktop session couldn't be attached".to_string(),
    ));
    let _ = shutdown.send(());
    false
}

/// How long no client must be connected before the desktop session is let go
/// (`server.release_when_idle`): Long enough for a client that reconnects after a resize or a
/// dropped network, as RDP clients do on their own within seconds, to find the session still
/// there.
const IDLE_RELEASE_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// With `desktop_session = "on-connect"` and `release_when_idle`: Let the desktop session go when
/// no client has been connected for [`IDLE_RELEASE_AFTER`], and ask for it again, through the
/// same attach as the first time, when the next client has signed in. Ends when the server stops,
/// or when the session is one that isn't let go.
async fn release_while_idle(
    ctx: attach::AttachContext,
    compositor: crate::compositor::CompositorType,
    rdp_events: tokio::sync::mpsc::UnboundedSender<ironrdp_server::ServerEvent>,
    shutdown: Arc<tokio::sync::broadcast::Sender<()>>,
    failure: Arc<parking_lot::Mutex<Option<anyhow::Error>>>,
) {
    let mut stopping = shutdown.subscribe();
    let poll = std::time::Duration::from_millis(250);
    loop {
        let mut idle_since: Option<std::time::Instant> = None;
        loop {
            if ctx.client_active.load(std::sync::atomic::Ordering::Acquire) {
                idle_since = None;
            } else if idle_since
                .get_or_insert_with(std::time::Instant::now)
                .elapsed()
                >= IDLE_RELEASE_AFTER
            {
                break;
            }
            tokio::select! {
                () = tokio::time::sleep(poll) => {}
                _ = stopping.recv() => return,
            }
        }
        if failure.lock().is_some() || !release_desktop(&ctx).await {
            return;
        }
        loop {
            if ctx.client_active.load(std::sync::atomic::Ordering::Acquire)
                && crate::login::gate().is_admitted()
            {
                break;
            }
            tokio::select! {
                () = tokio::time::sleep(poll) => {}
                _ = stopping.recv() => return,
            }
        }
        info!("A client has signed in: asking the desktop for its session again");
        if !Box::pin(run_attach(
            ctx.clone(),
            compositor.clone(),
            rdp_events.clone(),
            Arc::clone(&shutdown),
            Arc::clone(&failure),
        ))
        .await
        {
            return;
        }
    }
}

/// Let the desktop session go while nobody's connected. Only a portal session is let go (libei,
/// portal-token, view-only), since those are what put a sharing indicator on the desktop, and only
/// with one output; GNOME's direct route is opened per connection already. Returns whether it was.
async fn release_desktop(ctx: &attach::AttachContext) -> bool {
    use crate::session::strategy::SessionType;
    let Some(session) = ctx.late_session.get() else {
        return false;
    };
    let session_type = session.session_type();
    if !matches!(
        session_type,
        SessionType::Libei | SessionType::Portal | SessionType::ScreenCastOnly
    ) {
        info!(
            "The {session_type} session is kept while nobody's connected: It isn't a portal session"
        );
        return false;
    }
    if ctx.display_handler.capture_outputs() != 1 {
        info!("The desktop session is kept while nobody's connected: It captures several outputs");
        return false;
    }
    info!(
        "No client for {} s: letting the desktop session go until a client signs in \
         (server.release_when_idle)",
        IDLE_RELEASE_AFTER.as_secs()
    );
    if let Some(watch) = ctx.loss_watch.lock().take() {
        watch.abort();
    }
    for task in ctx.session_tasks.lock().drain(..) {
        task.abort();
    }
    ctx.late_session.detach();
    ctx.display_handler.release_capture().await;
    if let Err(e) = session.close_capture().await {
        debug!("The desktop session didn't close: {e:#}");
    }
    crate::login::gate().show_notice(attach::starting_notice());
    let _ = ctx.event_tx.send(ServerEvent::StatusChanged {
        old: "running".into(),
        new: "listening".into(),
        message: "No client connected: the desktop session is let go until one signs in".into(),
    });
    crate::startup_notice::listening_without_desktop();
    true
}

impl Drop for LamcoRdpServer {
    fn drop(&mut self) {
        // run() cleans up on its way out; this is for a server dropped without
        // having run.
        if self.cleanup_done {
            return;
        }
        info!("LamcoRdpServer dropping - initiating cleanup");

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!("No tokio runtime available for cleanup - resources may leak");
            return;
        };
        // cleanup_resources() is async but Drop is sync. block_in_place panics
        // anywhere but a multi-thread runtime's worker; the main thread, where
        // main() drops the server, made every stop exit 101 with a panic (bug
        // 56). The server isn't Send, so no other thread can do it either.
        if std::thread::current().name() != Some("tokio-runtime-worker") {
            warn!("Server dropped off a runtime worker without cleanup - resources may leak");
            return;
        }
        tokio::task::block_in_place(|| {
            handle.block_on(async {
                match self.cleanup_resources().await {
                    Err(e) => error!("Error during cleanup: {:#}", e),
                    Ok(()) => info!("Cleanup completed successfully"),
                }
            });
        });
    }
}

/// Standard RDP Security ("rdp"/"none"): no TLS and no RDP-layer encryption.
///
/// Hyper-V Enhanced Session Mode requires this — VMConnect speaks plaintext RDP
/// (`PROTOCOL_RDP`) over the hypervisor-isolated vsock transport and never sends a
/// TLS ClientHello. Only safe on isolated transports (vsock) or loopback.
pub(crate) fn is_standard_rdp_security(security_mode: &str) -> bool {
    matches!(security_mode, "rdp" | "none")
}

/// Resolve the sideband UDP transport's bind address from config, or `None`
/// if disabled. `ironrdp-server` itself gates the actual offer on Enhanced
/// Security (TLS/Hybrid) per-connection, so this is safe to call regardless
/// of the configured security mode -- an address returned here for a
/// Standard RDP Security connection is simply never offered.
/// SHA-256 of a DER certificate as colon-separated hex, the form clients
/// show in their certificate dialogs.
pub(crate) fn certificate_fingerprint(der: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn resolve_udp_bind_addr(config: &UdpTransportConfig, listen_addr: &str) -> Option<SocketAddr> {
    if !config.enabled {
        return None;
    }

    let resolved = config.resolve_bind_addr(listen_addr);
    if resolved.is_none() {
        warn!(
            listen_addr,
            bind_addr = ?config.bind_addr,
            "UDP transport enabled but bind address failed to parse, continuing TCP-only"
        );
    }
    resolved
}

/// Resolve the effective security mode from config.
///
/// "auto" resolves to "hybrid" only when CredSSP credentials are pre-loaded,
/// "tls" otherwise. PAM never takes the hybrid path: CredSSP's NTLM exchange
/// needs the password up front, while PAM validates the plaintext password
/// that TLS mode receives in the Client Info PDU. Explicit "hybrid" or "tls"
/// pass through.
/// NLA credentials: the username from `config.toml`, the password from the
/// secret store (`--set-nla-password`). A password still written in the
/// config is used, with a warning, so existing setups keep working.
async fn resolve_nla_credentials(
    configured: Option<&crate::config::types::CredsspCredentials>,
) -> Option<ironrdp_server::Credentials> {
    let configured = configured?;
    let password = if configured.password.is_empty() {
        match crate::security::nla_password::load().await {
            Ok(Some(password)) => password.to_string(),
            Ok(None) => {
                warn!(
                    "NLA username '{}' is configured but no password is stored; run {}",
                    configured.username,
                    set_nla_password_command()
                );
                return None;
            }
            Err(e) => {
                warn!("Could not read the NLA password from the secret store: {e:#}");
                return None;
            }
        }
    } else {
        warn!(
            "The NLA password is stored in plain text in config.toml; move it to the \
             secret store with --set-nla-password and delete it from the config"
        );
        configured.password.clone()
    };
    info!("NLA credentials loaded (user: {})", configured.username);
    Some(ironrdp_server::Credentials {
        username: configured.username.clone(),
        password,
        domain: configured.domain.clone(),
    })
}

/// What happens to a connection that arrives while a session is live.
///
/// Without authentication a newcomer takes the desktop over, as on a Windows
/// console. Under NLA it takes over once it has authenticated, which IronRDP
/// checks before it ends the live session. With PAM the credentials arrive
/// only after the point where the live session would have to end, so the
/// newcomer is refused rather than allowed to knock the owner off.
fn connection_policy(auth_method: &str, hybrid_in_use: bool) -> ConnectionPolicy {
    if hybrid_in_use || auth_method == "none" {
        ConnectionPolicy::Preempt
    } else {
        ConnectionPolicy::Reject
    }
}

/// Whether the server is built with NLA, which depends on the same inputs the
/// builder chooses its security on.
fn hybrid_in_use(security_mode: &str, have_public_key: bool) -> bool {
    !is_standard_rdp_security(security_mode) && security_mode == "hybrid" && have_public_key
}

fn resolve_security_mode(
    security_mode: &str,
    effective_auth_method: &str,
    has_credssp_credentials: bool,
) -> bool {
    match security_mode {
        "hybrid" => true,
        "auto" => has_credssp_credentials && effective_auth_method != "pam",
        _ => false, // "tls" or unknown
    }
}

/// Check if a port is available before attempting to bind.
///
/// Uses a standard TCP connect probe and /proc/net/tcp inspection to detect
/// whether the port is already in use and, if possible, identify the process
/// holding it.
pub(crate) fn check_port_available(addr: &std::net::SocketAddr) {
    let port = addr.port();

    // Probe 1: Try connecting to the port to see if something is listening
    match std::net::TcpStream::connect_timeout(addr, std::time::Duration::from_millis(100)) {
        Ok(_) => {
            warn!(
                "Port {} is already in use: another service is accepting connections",
                port
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            // Port is free (connection refused = nothing listening)
            debug!("Port {} is available (connection refused on probe)", port);
            return;
        }
        Err(_) => {
            // Timeout or other error: port might be in use, continue checking
        }
    }

    // Probe 2: Check /proc/net/tcp for processes bound to this port
    // Format: local_address (hex ip:port), ... inode
    if let Ok(tcp_data) = std::fs::read_to_string("/proc/net/tcp") {
        let port_hex = format!("{port:04X}");
        for line in tcp_data.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 {
                continue;
            }
            let local_addr = fields[1];
            // local_addr format: "IIIIIIII:PPPP" (hex ip:port)
            if let Some(local_port) = local_addr.split(':').nth(1)
                && local_port == port_hex
            {
                let state = fields[3];
                let inode = fields[9];
                let state_name = match state {
                    "0A" => "LISTEN",
                    "01" => "ESTABLISHED",
                    "06" => "TIME_WAIT",
                    "08" => "CLOSE_WAIT",
                    _ => state,
                };

                // Try to find the process via /proc/*/fd -> socket inode
                let process_info = find_process_by_inode(inode);

                if let Some((pid, name)) = process_info {
                    error!(
                        "Port {} is held by process '{}' (PID {}) in state {}",
                        port, name, pid, state_name
                    );
                } else {
                    warn!(
                        "Port {} is in use (state: {}, inode: {})",
                        port, state_name, inode
                    );
                }
            }
        }
    }
}

/// Find a process by socket inode number via /proc/*/fd scanning.
///
/// Returns (pid, process_name) if found.
fn find_process_by_inode(inode: &str) -> Option<(u32, String)> {
    let target = format!("socket:[{inode}]");
    let proc_dir = match std::fs::read_dir("/proc") {
        Ok(d) => d,
        Err(_) => return None,
    };

    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let pid_str = name.to_string_lossy();
        let pid: u32 = match pid_str.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };

        let fd_dir = format!("/proc/{pid}/fd");
        if let Ok(fds) = std::fs::read_dir(&fd_dir) {
            for fd in fds.flatten() {
                if let Ok(link) = std::fs::read_link(fd.path())
                    && link.to_string_lossy() == target
                {
                    // Found the process - get its name
                    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    return Some((pid, comm));
                }
            }
        }
    }
    None
}

/// Set once a capture that had agreed on DMA-BUF delivered no frame at all.
///
/// COSMIC on an Intel GPU accepts the linear DMA-BUF layout the server asks for, reports the
/// stream as running, and never fills a buffer (GitHub issue #86). The display pipeline then
/// opens the capture again with memory buffers, and every later capture in this process asks
/// for them too: The desktop won't have changed.
static DMABUF_DELIVERED_NOTHING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn remember_dmabuf_delivered_nothing() {
    DMABUF_DELIVERED_NOTHING.store(true, std::sync::atomic::Ordering::Release);
}

/// Memory buffers delivered nothing either (a blanked display, for one), so DMA-BUF wasn't why.
pub(crate) fn forget_dmabuf_delivered_nothing() {
    DMABUF_DELIVERED_NOTHING.store(false, std::sync::atomic::Ordering::Release);
}

/// Whether capture asks PipeWire for DMA-BUF, or for memory buffers (MemFd) only.
///
/// MemFd when an earlier DMA-BUF capture delivered nothing; when the compositor's profile
/// recommends it; when the display is plain
/// virtio-gpu without Venus, whose DMA-BUF mmap reads back zeros because the GPU
/// memory is tiled; when the machine has no GPU render node at all (Hyper-V's
/// hyperv_drm and other display-only drivers, where KWin delivered no frames at
/// all through DMA-BUF, GitHub issue #75); and when `performance.zero_copy` is
/// off, which is how a user forces it.
fn capture_uses_dmabuf(
    capabilities: &crate::compositor::CompositorCapabilities,
    config: &Config,
) -> bool {
    use crate::capabilities::probes::rendering;
    let reason = if DMABUF_DELIVERED_NOTHING.load(std::sync::atomic::Ordering::Acquire) {
        Some("an earlier capture agreed on DMA-BUF and delivered no frames")
    } else if matches!(
        capabilities.profile.recommended_buffer_type,
        crate::compositor::BufferType::MemFd
    ) {
        Some("the compositor profile recommends memory buffers")
    } else if rendering::is_display_gpu_virgl() && !rendering::is_display_gpu_venus_capable() {
        Some("the display is virtio-gpu without Venus, whose DMA-BUF can't be read by the CPU")
    } else if !rendering::has_render_node() {
        Some("there's no GPU render node, so the compositor renders in software")
    } else if !config.performance.zero_copy {
        Some("performance.zero_copy is off")
    } else {
        None
    };
    match reason {
        Some(reason) => {
            info!("Capture uses memory buffers (MemFd): {reason}");
            false
        }
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context as _;

    use super::{permission_declined, resolve_nla_credentials, resolve_security_mode};
    use crate::config::types::CredsspCredentials;

    #[test]
    fn a_cancelled_dialog_is_found_under_the_strategies_context() {
        let cancelled: anyhow::Result<()> = Err(ashpd::Error::Response(
            ashpd::desktop::ResponseError::Cancelled,
        ))
        .context("Failed to start RemoteDesktop session");
        assert!(permission_declined(&cancelled.unwrap_err()));

        let other: anyhow::Result<()> =
            Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Other))
                .context("Failed to start RemoteDesktop session");
        assert!(!permission_declined(&other.unwrap_err()));
        assert!(!permission_declined(&anyhow::anyhow!(
            "Portal request was cancelled"
        )));

        // The Portal + Token path, as the factory wraps lamco-portal's error.
        let denied: anyhow::Result<()> = Err(lamco_portal::PortalError::PermissionDenied)
            .context("Session creation failed (retry without persistence)");
        assert!(permission_declined(&denied.unwrap_err()));

        // A portal's own Cancelled error, given instead of a response.
        let cancelled_error: anyhow::Result<()> = Err(ashpd::Error::Portal(
            ashpd::PortalError::Cancelled("cancelled".into()),
        ))
        .context("Failed to start ScreenCast");
        assert!(permission_declined(&cancelled_error.unwrap_err()));

        // A share picker closed at a request that asked the person is their answer.
        let closed = anyhow::Error::new(crate::session::strategy::PickerClosed(anyhow::anyhow!(
            "org.freedesktop.DBus.Error.AccessDenied: Invalid session"
        )))
        .context("Creating the view-only session");
        assert!(permission_declined(&closed));

        // xdg-desktop-portal-hyprland's refusal, as it arrives: An AccessDenied becomes the
        // person's answer when the request asked them, and stays a failure when it didn't.
        let refusal = || {
            anyhow::Error::new(ashpd::Error::Portal(ashpd::PortalError::ZBus(
                zbus::Error::FDO(Box::new(zbus::fdo::Error::AccessDenied(
                    "Invalid session".into(),
                ))),
            )))
            .context("Failed to start ScreenCast")
        };
        assert!(permission_declined(
            &crate::session::strategy::picker_closed_if_asked(refusal(), true)
        ));
        assert!(!permission_declined(
            &crate::session::strategy::picker_closed_if_asked(refusal(), false)
        ));

        // Only an AccessDenied becomes one, and only when the person was asked.
        let other = crate::session::strategy::picker_closed_if_asked(
            anyhow::Error::new(ashpd::Error::Portal(ashpd::PortalError::Failed(
                "no output".into(),
            ))),
            true,
        );
        assert!(!permission_declined(&other));

        // Other portal errors are failures, not answers.
        let failed: anyhow::Result<()> = Err(ashpd::Error::Portal(ashpd::PortalError::Failed(
            "no output".into(),
        )))
        .context("Failed to start ScreenCast");
        assert!(!permission_declined(&failed.unwrap_err()));
    }

    #[tokio::test]
    async fn nla_credentials_need_a_configured_username() {
        assert!(resolve_nla_credentials(None).await.is_none());
    }

    #[tokio::test]
    async fn a_password_left_in_the_config_still_works() {
        let configured = CredsspCredentials {
            username: "greg".to_string(),
            password: "legacy".to_string(),
            domain: None,
        };
        let creds = resolve_nla_credentials(Some(&configured)).await.unwrap();
        assert_eq!(creds.username, "greg");
        assert_eq!(creds.password, "legacy");
    }

    #[test]
    fn auto_security_is_hybrid_only_with_preloaded_credentials_and_no_pam() {
        assert!(!resolve_security_mode("auto", "pam", false));
        assert!(!resolve_security_mode("auto", "pam", true));
        assert!(!resolve_security_mode("auto", "none", false));
        assert!(resolve_security_mode("auto", "none", true));
        assert!(resolve_security_mode("hybrid", "none", false));
        assert!(!resolve_security_mode("tls", "none", true));
    }

    #[tokio::test]
    #[ignore = "Requires D-Bus and portal access"]
    async fn test_server_initialization() {
        // This test would require a full environment
        // For now, just verify compilation
    }
}
