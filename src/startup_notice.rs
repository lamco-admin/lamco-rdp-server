//! What the server is waiting on before it can serve the desktop, told to whoever started it (bug
//! 49).
//!
//! While the portal's Start waits on its permission dialog, the server already listens, and a
//! client that signs in sees a notice in place of the desktop (the login gate's). The wait is also
//! reported where the person who started the server looks: the GUI, through the D-Bus interface's
//! `ServerStateChanged` signal, and `systemctl status`, through a systemd `STATUS=` line (the
//! units set `NotifyAccess=main` for it).

use std::sync::OnceLock;

use tracing::{debug, warn};

static DBUS: OnceLock<zbus::Connection> = OnceLock::new();

/// The D-Bus connection that serves the management interface, when the server runs with one.
pub fn register_dbus(connection: zbus::Connection) {
    let _ = DBUS.set(connection);
}

/// The portal's Start is still waiting, so a permission dialog is probably open on the desktop.
pub async fn waiting_for_permission() {
    const MESSAGE: &str = "Waiting for the screen-sharing permission dialog on this desktop; \
                           clients see a waiting screen until it's answered";
    sd_notify_status(MESSAGE);
    // Someone at the desktop may not see a dialog behind other windows. Withdrawn once it's answered.
    crate::notify::send(
        PERMISSION_NOTICE,
        "Remote desktop is waiting for permission",
        "Answer the screen-sharing dialog on this desktop to let clients connect.",
        true,
    )
    .await;
    if let Some(connection) = DBUS.get()
        && let Err(e) =
            crate::dbus::events::emit_state_changed(connection, "starting", "starting", MESSAGE)
                .await
    {
        debug!("Couldn't send the permission wait over D-Bus: {e}");
    }
}

/// The wait reported by [`waiting_for_permission`] is over.
pub fn permission_answered() {
    sd_notify_status("");
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(crate::notify::withdraw(PERMISSION_NOTICE));
    }
}

const PERMISSION_NOTICE: &str = "permission-wait";

/// The server listens with no desktop session, until a client signs in (`desktop_session =
/// "on-connect"`, or the session let go while nobody's connected). Shown on the unit's status line.
pub fn listening_without_desktop() {
    sd_notify_status("Listening; the desktop session is asked for when a client signs in");
}

/// The desktop is attached: Nothing is waited on.
pub fn serving() {
    sd_notify_status("");
}

/// Set the unit's status line. Silent without `NOTIFY_SOCKET`, which systemd sets only for a unit
/// that accepts notifications.
fn sd_notify_status(status: &str) {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let socket = match std::os::unix::net::UnixDatagram::unbound() {
        Ok(socket) => socket,
        Err(e) => {
            warn!(error = %e, "sd_notify socket");
            return;
        }
    };
    let message = format!("STATUS={status}\n");
    let sent = if let Some(name) = path.to_str().and_then(|p| p.strip_prefix('@')) {
        // An abstract socket, which systemd uses for user units.
        use std::os::linux::net::SocketAddrExt;
        std::os::unix::net::SocketAddr::from_abstract_name(name)
            .and_then(|address| socket.send_to_addr(message.as_bytes(), &address))
    } else {
        socket.send_to(message.as_bytes(), &path)
    };
    if let Err(e) = sent {
        debug!(error = %e, "sd_notify STATUS failed");
    }
}
