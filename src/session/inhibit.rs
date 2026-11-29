//! Keeps the desktop from suspending, idling or locking for idleness while an RDP client is connected.
//!
//! Through the Inhibit portal, so it works the same natively, in the Snap and in the Flatpak (the portal
//! is the sandbox's way to ask; the Snap's screen-inhibit-control plug grants the D-Bus access a native
//! inhibitor would need, but the portal needs none). Idle is inhibited as well as suspend: GNOME closes
//! every remote desktop session when the screen locks and refuses new ones until it's unlocked, so an
//! idle lock while a remote user reads or steps away would end their access (an injected key or
//! pointer event resets idleness, but only while they type or move). Measured on Fedora 44's GNOME
//! 2026-11-22: with an idle inhibitor held, a 20 s idle delay didn't lock in 60 s; without it, the
//! session locked at about 30 s. Once the last client leaves, the desktop idles and locks as its user
//! set it, and the next client to sign in unlocks it (`session::desktop_lock`).
//!
//! The portal answers a request before its backend has acted on it, and says nothing if the backend
//! then registers no inhibitor. Debian 13's does exactly that (GNOME 48.7 with xdg-desktop-portal-gtk
//! 1.15.3, 2026-11-26): every request is accepted and GNOME's session manager shows none, so the
//! desktop idle-locked under a connected client while the log said it couldn't. On GNOME the session
//! manager is therefore asked whether an inhibitor arrived, and where none did the server takes
//! GNOME's own.

use std::time::Duration;

use ashpd::desktop::{
    Request,
    inhibit::{InhibitFlags, InhibitOptions, InhibitProxy},
};
use tracing::{debug, info, warn};

const REASON: &str = "A remote desktop client is connected";
const SESSION_MANAGER: &str = "org.gnome.SessionManager";
const SESSION_MANAGER_PATH: &str = "/org/gnome/SessionManager";
/// GNOME's session manager flags for suspend (4) and idle (8).
const GNOME_SUSPEND_AND_IDLE: u32 = 4 | 8;
/// How long the portal's backend gets to register its inhibitor with GNOME before it counts as missing.
const REGISTRATION_WAIT: Duration = Duration::from_millis(500);

/// A held suspend and idle inhibit. Release it with [`SuspendInhibit::release`]: the portal ties the inhibit to
/// the request, not to this value, so dropping it without releasing keeps the inhibit until the process
/// exits.
pub struct SuspendInhibit {
    request: Request<()>,
    /// GNOME's own inhibitor, held where the portal's request registered none there.
    gnome: Option<GnomeInhibitor>,
}

/// An inhibitor held with GNOME's session manager directly. The session manager drops it when the
/// connection that asked for it goes away, so the connection is kept beside the cookie.
struct GnomeInhibitor {
    connection: zbus::Connection,
    cookie: u32,
}

/// What GNOME's session manager shows once the portal has taken the request.
enum AtGnome {
    /// No GNOME session manager answered: another desktop, or a sandbox that can't reach it.
    NotAsked,
    Registered,
    TakenDirectly(GnomeInhibitor),
    /// The portal registered nothing, and GNOME refused a direct request as well.
    Missing(zbus::Error),
}

/// How many inhibitors GNOME's session manager holds, or `None` where none answers.
async fn gnome_inhibitor_count(connection: &zbus::Connection) -> Option<usize> {
    let reply = connection
        .call_method(
            Some(SESSION_MANAGER),
            SESSION_MANAGER_PATH,
            Some(SESSION_MANAGER),
            "GetInhibitors",
            &(),
        )
        .await
        .ok()?;
    let inhibitors = reply
        .body()
        .deserialize::<Vec<zbus::OwnedObjectPath>>()
        .ok()?;
    Some(inhibitors.len())
}

/// Waits for the portal's inhibitor to show at GNOME, and takes GNOME's own where it doesn't.
async fn settle_with_gnome(connection: zbus::Connection, before: usize) -> AtGnome {
    let deadline = tokio::time::Instant::now() + REGISTRATION_WAIT;
    loop {
        match gnome_inhibitor_count(&connection).await {
            None => return AtGnome::NotAsked,
            Some(now) if now > before => return AtGnome::Registered,
            Some(_) if tokio::time::Instant::now() >= deadline => break,
            Some(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let asked = connection
        .call_method(
            Some(SESSION_MANAGER),
            SESSION_MANAGER_PATH,
            Some(SESSION_MANAGER),
            "Inhibit",
            &("io.lamco.rdp-server", 0u32, REASON, GNOME_SUSPEND_AND_IDLE),
        )
        .await;
    match asked.and_then(|reply| reply.body().deserialize::<u32>()) {
        Ok(cookie) => AtGnome::TakenDirectly(GnomeInhibitor { connection, cookie }),
        Err(e) => AtGnome::Missing(e),
    }
}

impl GnomeInhibitor {
    async fn release(self) {
        let released = self
            .connection
            .call_method(
                Some(SESSION_MANAGER),
                SESSION_MANAGER_PATH,
                Some(SESSION_MANAGER),
                "Uninhibit",
                &(self.cookie),
            )
            .await;
        match released {
            Ok(_) => debug!("GNOME's inhibitor released"),
            Err(e) => debug!("Couldn't release GNOME's inhibitor: {e}"),
        }
    }
}

impl SuspendInhibit {
    /// Asks the portal to inhibit suspend and idle. Returns `None`, logged, where the desktop's portal backend has
    /// no Inhibit implementation (xdg-desktop-portal-wlr has none) or refuses.
    pub async fn acquire() -> Option<Self> {
        // Counted before the request, so an inhibitor some other program holds isn't taken for ours.
        let session_bus = zbus::Connection::session().await.ok();
        let before = match &session_bus {
            Some(connection) => gnome_inhibitor_count(connection).await,
            None => None,
        };
        let attempt = async {
            let proxy = InhibitProxy::new().await?;
            proxy
                .inhibit(
                    None,
                    InhibitFlags::SUSPEND | InhibitFlags::IDLE,
                    InhibitOptions::default().set_reason(REASON),
                )
                .await
        };
        // The portal answers at once; the bound only keeps a wedged backend from holding up a connection.
        match tokio::time::timeout(Duration::from_secs(5), attempt).await {
            Ok(Ok(request)) => {
                let at_gnome = match (session_bus, before) {
                    (Some(connection), Some(before)) => tokio::time::timeout(
                        Duration::from_secs(3),
                        settle_with_gnome(connection, before),
                    )
                    .await
                    .unwrap_or(AtGnome::NotAsked),
                    _ => AtGnome::NotAsked,
                };
                let gnome = match at_gnome {
                    AtGnome::NotAsked | AtGnome::Registered => {
                        info!(
                            "Suspend and idle (and with it the idle lock) inhibited while the client is connected"
                        );
                        None
                    }
                    AtGnome::TakenDirectly(inhibitor) => {
                        info!(
                            "Suspend and idle (and with it the idle lock) inhibited while the client is \
                             connected, with GNOME's own inhibitor: the desktop's portal took the request \
                             and registered none"
                        );
                        Some(inhibitor)
                    }
                    AtGnome::Missing(e) => {
                        warn!(
                            "The desktop's portal took the request to inhibit suspend and idle and \
                             registered nothing with GNOME, and GNOME refused a direct request ({e}). The \
                             desktop can idle-lock under a connected client, which ends their session; \
                             raise or turn off the idle lock in the desktop's settings"
                        );
                        None
                    }
                };
                Some(Self { request, gnome })
            }
            Ok(Err(e)) => {
                debug!("Couldn't inhibit suspend through the portal: {e}");
                None
            }
            Err(_) => {
                debug!("The Inhibit portal didn't answer within 5 s; suspend isn't inhibited");
                None
            }
        }
    }

    pub async fn release(self) {
        if let Some(gnome) = self.gnome {
            gnome.release().await;
        }
        match self.request.close().await {
            Ok(()) => debug!("Suspend inhibit released"),
            Err(e) => debug!("Couldn't release the suspend inhibit: {e}"),
        }
    }
}
