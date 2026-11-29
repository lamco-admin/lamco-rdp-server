//! Whether the desktop is locked, and unlocking it for a client that has signed in.
//!
//! GNOME closes every remote desktop and screen cast session the moment the screen locks, and
//! refuses new ones until it is unlocked: gnome-shell's `_sessionUpdated()` (js/ui/main.js) calls
//! `inhibit_remote_access()` whenever the session mode doesn't allow screencasts, which the lock
//! screen's doesn't, and mutter's `meta_dbus_session_manager_inhibit()` then closes each session
//! (since GNOME 3.38; nothing exempts a session but a headless shell). A user switch locks first.
//! Without this module that close read as someone at the computer stopping the remote desktop,
//! and the server stopped for good. KDE, COSMIC and Sway keep their streams through a lock (seen
//! 2026-11-22), and a client unlocks them by typing the password; COSMIC doesn't set LockedHint.
//!
//! The lock state comes from logind's `LockedHint` (native, and the Flatpak with its
//! `--system-talk-name=org.freedesktop.login1`), the Inhibit portal's session monitor (both
//! sandboxes; GNOME and KDE report it), or the ScreenSaver interfaces (native). Unlocking goes
//! through logind's `Session.Unlock`, which GNOME's and KDE's lock screens obey.
//!
//! "Switch user" locks the session and puts a login screen on the seat in its place. GNOME paints
//! nothing for a session that isn't on screen, so the session also has to be the seat's active one
//! (logind's `Active`) before it can be shared; a sign-in switches back to it with
//! `Session.Activate`, but only from a login screen, never from another person's session.

use std::{
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
    time::Duration,
};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use tracing::{debug, info, warn};
use zbus::OwnedObjectPath;

#[zbus::proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait LoginManager {
    fn get_user(&self, uid: u32) -> zbus::Result<OwnedObjectPath>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.User",
    default_service = "org.freedesktop.login1"
)]
trait LoginUser {
    #[zbus(property)]
    fn display(&self) -> zbus::Result<(String, OwnedObjectPath)>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1"
)]
trait LoginSession {
    #[zbus(property)]
    fn locked_hint(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn active(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn class(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn seat(&self) -> zbus::Result<(String, OwnedObjectPath)>;
    fn unlock(&self) -> zbus::Result<()>;
    fn activate(&self) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.login1.Seat",
    default_service = "org.freedesktop.login1"
)]
trait LoginSeat {
    #[zbus(property)]
    fn active_session(&self) -> zbus::Result<(String, OwnedObjectPath)>;
}

/// How long a close is given to show up as a lock: The session closes as the shield goes up, and
/// logind's hint and the screensaver state follow within moments.
const LOCK_SHOWS_WITHIN: Duration = Duration::from_secs(2);
/// No single source may hold up a lock check longer than this.
const SOURCE_TIMEOUT: Duration = Duration::from_millis(1500);

/// The last session close came from the desktop locking, not from someone stopping the share.
static CLOSED_BY_LOCK: AtomicBool = AtomicBool::new(false);
/// The Inhibit portal monitor's last report: 0 none yet, 1 unlocked, 2 locked.
static MONITOR_STATE: AtomicU8 = AtomicU8::new(0);
/// Whether someone at the computer can stop the share, so that a close with the desktop unlocked
/// means they did. xdg-desktop-portal-wlr has no such control and closes on a VT switch.
static HOST_CAN_STOP: AtomicBool = AtomicBool::new(true);

/// Whether a client's sign-in unlocks the desktop (`server.unlock_on_sign_in`, and clients sign in).
static UNLOCK_AT_SIGN_IN: AtomicBool = AtomicBool::new(false);

/// Record whether a client's sign-in may unlock the desktop.
pub fn set_unlock_at_sign_in(allowed: bool) {
    UNLOCK_AT_SIGN_IN.store(allowed, Ordering::Release);
}

/// Whether a client's sign-in unlocks the desktop.
pub fn unlocks_at_sign_in() -> bool {
    UNLOCK_AT_SIGN_IN.load(Ordering::Acquire)
}

/// A client has just signed in: Bring the desktop's session back on screen if only the login
/// screen holds the seat, and unlock it, where that's allowed. Returns whether the desktop is
/// ready afterwards (true when nothing stood in the way).
///
/// After "Switch user" the session is locked and in the background, and GNOME paints nothing for
/// a session that isn't on screen, so unlocking it alone left the client on an empty stream. The
/// session is switched back only when the seat shows a login screen: Switching away from another
/// person's session would take the screen from them, and unlocking a session nobody can see would
/// only leave it open for whoever switches to it next.
pub async fn unlock_for_sign_in() -> bool {
    if let Readiness::OffScreen { greeter } = readiness().await {
        if !unlocks_at_sign_in() {
            info!(
                "A client signed in while the desktop's session isn't on screen; unlocking at \
                 sign-in is off"
            );
            return false;
        }
        if !greeter {
            info!(
                "A client signed in while another session is on screen at the computer: Not \
                 switching away from it"
            );
            return false;
        }
        info!(
            "A client signed in while the login screen is showing: Switching back to the desktop"
        );
        if let Err(e) = bring_on_screen().await {
            warn!(
                "Couldn't switch back to the desktop's session for the client that signed in: {e:#}"
            );
            return false;
        }
    }
    if locked_now().await != Some(true) {
        return true;
    }
    if !unlocks_at_sign_in() {
        info!("A client signed in while the desktop is locked; unlocking at sign-in is off");
        return false;
    }
    info!("A client signed in while the desktop is locked: Unlocking it");
    match unlock().await {
        Ok(()) => true,
        Err(e) => {
            log_unlock_failure(&e);
            false
        }
    }
}

/// Record whether the desktop offers a way to stop the share from the computer.
pub fn set_host_can_stop(can: bool) {
    HOST_CAN_STOP.store(can, Ordering::Release);
}

/// A connection opened its session after the desktop was unlocked, since the last lock.
static OPENED_AFTER_UNLOCK: AtomicBool = AtomicBool::new(false);

/// A connection accepted while the desktop was locked has opened its session.
pub fn note_opened_after_unlock() {
    OPENED_AFTER_UNLOCK.store(true, Ordering::Release);
}

/// Whether a connection opened its session after the desktop was unlocked, since the last lock.
/// Clears the record.
pub fn take_opened_after_unlock() -> bool {
    OPENED_AFTER_UNLOCK.swap(false, Ordering::AcqRel)
}

/// Whether the last session close came from the desktop locking.
pub fn closed_by_lock() -> bool {
    CLOSED_BY_LOCK.load(Ordering::Acquire)
}

/// The session the lock closed has been replaced.
pub fn clear_closed_by_lock() {
    CLOSED_BY_LOCK.store(false, Ordering::Release);
}

/// What a session close the server didn't ask for means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCause {
    /// The desktop locked (GNOME closes every session then).
    Locked,
    /// Someone at the computer stopped the share.
    StoppedAtHost,
    /// The portal closed it on its own (a VT switch on xdg-desktop-portal-wlr): Restore it.
    Lost,
}

/// Decide what a session close means, waiting briefly for a lock to show. Records a lock for
/// [`closed_by_lock`].
pub async fn classify_close() -> CloseCause {
    let deadline = tokio::time::Instant::now() + LOCK_SHOWS_WITHIN;
    loop {
        if locked_now().await == Some(true) {
            info!("The session closed as the desktop locked: Not a stop at the computer");
            CLOSED_BY_LOCK.store(true, Ordering::Release);
            OPENED_AFTER_UNLOCK.store(false, Ordering::Release);
            return CloseCause::Locked;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if HOST_CAN_STOP.load(Ordering::Acquire) {
        CloseCause::StoppedAtHost
    } else {
        info!(
            "The portal closed the session with the desktop unlocked, and it has no stop control: \
             Restoring it"
        );
        CloseCause::Lost
    }
}

/// Whether the desktop is locked now, from the first source that answers. None when no source
/// can tell (a sandbox without the portal monitor on a desktop that reports nothing).
pub async fn locked_now() -> Option<bool> {
    if let Ok(Ok(locked)) = tokio::time::timeout(SOURCE_TIMEOUT, logind_locked()).await {
        return Some(locked);
    }
    match MONITOR_STATE.load(Ordering::Acquire) {
        1 => return Some(false),
        2 => return Some(true),
        _ => {}
    }
    if let Ok(Some(active)) = tokio::time::timeout(SOURCE_TIMEOUT, screensaver_active()).await {
        return Some(active);
    }
    None
}

/// What stands between a client and the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// Nothing: The desktop can be shared.
    Ready,
    /// The desktop is locked.
    Locked,
    /// The desktop's session isn't the one on screen (after "Switch user"). `greeter` is whether
    /// the seat shows a login screen rather than another person's session.
    OffScreen { greeter: bool },
}

/// What stands between a client and the desktop now. A source that can't tell counts as nothing
/// in the way: The session that opens next finds out.
pub async fn readiness() -> Readiness {
    if let Ok(Ok(false)) = tokio::time::timeout(SOURCE_TIMEOUT, on_screen()).await {
        let greeter = matches!(
            tokio::time::timeout(SOURCE_TIMEOUT, seat_shows_login_screen()).await,
            Ok(Ok(true))
        );
        return Readiness::OffScreen { greeter };
    }
    if locked_now().await == Some(true) {
        return Readiness::Locked;
    }
    Readiness::Ready
}

/// Wait until nothing stands between a client and the desktop, calling `changed` whenever what
/// does changes (and once at the start), so the client can be told.
pub async fn wait_ready(mut changed: impl FnMut(Readiness)) {
    let mut last = None;
    loop {
        let now = readiness().await;
        if now == Readiness::Ready {
            return;
        }
        if last != Some(now) {
            changed(now);
            last = Some(now);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Whether the desktop's session is the one on its seat's screen.
async fn on_screen() -> Result<bool> {
    Ok(display_session().await?.active().await?)
}

/// Whether the seat of the desktop's session shows a login screen (a greeter's session), or
/// nothing at all, rather than another session.
async fn seat_shows_login_screen() -> Result<bool> {
    let connection = zbus::Connection::system()
        .await
        .context("connecting to the system bus")?;
    let (_, seat_path) = display_session().await?.seat().await?;
    if seat_path.as_str() == "/" {
        anyhow::bail!("the desktop's session has no seat");
    }
    let (_, active) = LoginSeatProxy::builder(&connection)
        .path(seat_path)
        .build()
        .await?
        .active_session()
        .await?;
    if active.as_str() == "/" {
        return Ok(true);
    }
    let class = LoginSessionProxy::builder(&connection)
        .path(active)
        .build()
        .await?
        .class()
        .await?;
    Ok(class == "greeter")
}

/// Switch the seat to the desktop's session, and wait for it to be on screen. logind lets a
/// session's owner do that without a password.
async fn bring_on_screen() -> Result<()> {
    display_session()
        .await?
        .activate()
        .await
        .context("logind refused to switch to the session")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(true)) = tokio::time::timeout(SOURCE_TIMEOUT, on_screen()).await {
            info!("The desktop's session is on screen again");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("logind accepted the switch, but the session still isn't on screen")
}

/// Unlock the desktop through logind, and wait for it to report unlocked.
pub async fn unlock() -> Result<()> {
    let session = display_session().await?;
    session
        .unlock()
        .await
        .context("logind refused to unlock the session")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if locked_now().await != Some(true) {
            info!("The desktop is unlocked");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("logind accepted the unlock, but the desktop still reports locked")
}

/// Start following the Inhibit portal's session monitor, the lock state a sandbox can see. Does
/// nothing where the portal has no monitor (xdg-desktop-portal-wlr, COSMIC's).
pub fn start_monitor() {
    tokio::spawn(async move {
        if let Err(e) = run_monitor().await {
            debug!("No Inhibit portal session monitor: {e:#}");
        }
    });
}

async fn run_monitor() -> Result<()> {
    use ashpd::desktop::inhibit::{CreateMonitorOptions, InhibitProxy};
    let proxy = InhibitProxy::new().await.context("Inhibit portal")?;
    let mut states = proxy
        .receive_state_changed()
        .await
        .context("subscribing to StateChanged")?;
    let _monitor = proxy
        .create_monitor(None, CreateMonitorOptions::default())
        .await
        .context("CreateMonitor")?;
    debug!("Following the Inhibit portal's session monitor for the lock state");
    while let Some(state) = states.next().await {
        let locked = state.screensaver_active();
        debug!(locked, "Inhibit portal: session state changed");
        MONITOR_STATE.store(if locked { 2 } else { 1 }, Ordering::Release);
    }
    Ok(())
}

async fn display_session() -> Result<LoginSessionProxy<'static>> {
    let connection = zbus::Connection::system()
        .await
        .context("connecting to the system bus")?;
    let uid = nix::unistd::getuid().as_raw();
    let user_path = LoginManagerProxy::new(&connection)
        .await?
        .get_user(uid)
        .await
        .context("logind GetUser")?;
    let (_, session_path) = LoginUserProxy::builder(&connection)
        .path(user_path)
        .build()
        .await?
        .display()
        .await
        .context("logind User.Display")?;
    if session_path.as_str() == "/" {
        anyhow::bail!("logind names no graphical session for this user");
    }
    Ok(LoginSessionProxy::builder(&connection)
        .path(session_path)
        .build()
        .await?)
}

async fn logind_locked() -> Result<bool> {
    Ok(display_session().await?.locked_hint().await?)
}

async fn screensaver_active() -> Option<bool> {
    let connection = zbus::Connection::session().await.ok()?;
    for (service, path, interface) in [
        (
            "org.gnome.ScreenSaver",
            "/org/gnome/ScreenSaver",
            "org.gnome.ScreenSaver",
        ),
        (
            "org.freedesktop.ScreenSaver",
            "/ScreenSaver",
            "org.freedesktop.ScreenSaver",
        ),
    ] {
        let Ok(reply) = connection
            .call_method(Some(service), path, Some(interface), "GetActive", &())
            .await
        else {
            continue;
        };
        if let Ok(active) = reply.body().deserialize::<bool>() {
            return Some(active);
        }
    }
    None
}

/// Whether the server can read and act on the desktop's login session. A Snap reaches logind only
/// through snapd's `login-session-observe` and `login-session-control` interfaces, which don't
/// connect automatically; without them a sign-in can't unlock the desktop or switch back to it.
pub async fn logind_reachable() -> bool {
    matches!(
        tokio::time::timeout(SOURCE_TIMEOUT, logind_locked()).await,
        Ok(Ok(_))
    )
}

/// What a Snap user has to do so a sign-in can unlock the desktop, or nothing outside a Snap.
pub fn snap_logind_hint() -> String {
    match std::env::var("SNAP_INSTANCE_NAME").or_else(|_| std::env::var("SNAP_NAME")) {
        Ok(name) if !name.is_empty() => format!(
            " The Snap reaches logind through two interfaces, which have to be connected once: \
             sudo snap connect {name}:login-session-observe, then \
             sudo snap connect {name}:login-session-control"
        ),
        _ => String::new(),
    }
}

/// A failed unlock is told to the log, with the reason.
pub fn log_unlock_failure(e: &anyhow::Error) {
    warn!("Couldn't unlock the desktop for the client that signed in: {e:#}");
}
