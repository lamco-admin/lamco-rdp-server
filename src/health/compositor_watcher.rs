//! Compositor D-Bus Name Watcher
//!
//! Monitors the compositor's D-Bus well-known name via `NameOwnerChanged` signals.
//! When the name disappears (empty new_owner), the compositor has crashed or restarted,
//! and we report `HealthEvent::CompositorLost` to the health monitor.

use futures_util::StreamExt;
use tracing::{debug, error, info, warn};

use super::{HealthEvent, HealthReporter};
use crate::session::SessionType;

/// D-Bus well-known names to watch per session strategy
fn compositor_bus_names(session_type: SessionType) -> Vec<&'static str> {
    match session_type {
        SessionType::MutterDirect => vec![
            "org.gnome.Mutter.ScreenCast",
            "org.gnome.Mutter.RemoteDesktop",
        ],
        SessionType::Portal | SessionType::Libei | SessionType::ScreenCastOnly => {
            // Portal sessions go through xdg-desktop-portal, which proxies to
            // the compositor. Monitor the portal daemon itself.
            vec!["org.freedesktop.portal.Desktop"]
        }
        SessionType::WlrDirect => {
            // wlr-direct uses Portal ScreenCast for video capture
            vec!["org.freedesktop.portal.Desktop"]
        }
        SessionType::PortalGeneric | SessionType::Pending => {
            // Wayland-native strategy, no D-Bus runtime dependency; and no session to watch yet
            vec![]
        }
    }
}

/// Start a background task that watches for compositor D-Bus name loss.
///
/// Returns a `JoinHandle` for the watcher task. The task runs until the shutdown
/// signal is received or all watched names have disappeared.
pub async fn start_compositor_watcher(
    session_type: SessionType,
    reporter: HealthReporter,
    shutdown: tokio::sync::broadcast::Receiver<()>,
) -> Option<tokio::task::JoinHandle<()>> {
    let names = compositor_bus_names(session_type);
    if names.is_empty() {
        debug!("No compositor D-Bus names to watch for {session_type}");
        return None;
    }

    let connection = match zbus::Connection::session().await {
        Ok(c) => c,
        Err(e) => {
            warn!("Cannot connect to session bus for compositor watching: {e}");
            return None;
        }
    };

    let mut names: Vec<String> = names.into_iter().map(String::from).collect();
    if names.iter().any(|n| n == "org.freedesktop.portal.Desktop") {
        names.extend(capture_portal_backends(&connection).await);
    }

    info!("Starting compositor D-Bus name watcher for: {:?}", names);

    let handle = tokio::spawn(watch_dbus_names(connection, names, reporter, shutdown));
    Some(handle)
}

/// The running portal backends (`org.freedesktop.impl.portal.desktop.*`) that
/// serve ScreenCast or RemoteDesktop.
///
/// When a backend crashes the frontend (`org.freedesktop.portal.Desktop`) stays
/// up and the session dies with the backend, often with no Closed signal, so
/// the backend's own name is the one to watch. Found 2026-10-26: Pop!_OS 26.04's
/// xdg-desktop-portal-cosmic broke the image-copy-capture protocol and exited
/// mid-session, and nothing told the server.
async fn capture_portal_backends(connection: &zbus::Connection) -> Vec<String> {
    const BACKEND_PREFIX: &str = "org.freedesktop.impl.portal.desktop.";
    let Ok(dbus) = zbus::fdo::DBusProxy::new(connection).await else {
        return Vec::new();
    };
    // Any backend may be installed, so list the bus's names. The Snap's AppArmor profile refuses ListNames
    // (it allows NameHasOwner), so there ask for each backend the portal ships with.
    const KNOWN_BACKENDS: &[&str] = &[
        "gnome", "kde", "wlr", "hyprland", "cosmic", "gtk", "lxqt", "xapp", "pantheon", "luminous",
    ];
    let candidates: Vec<String> = match dbus.list_names().await {
        Ok(names) => names
            .iter()
            .map(ToString::to_string)
            .filter(|n| n.starts_with(BACKEND_PREFIX))
            .collect(),
        Err(e) => {
            debug!("ListNames refused ({e}); asking for the known portal backends by name");
            let mut present = Vec::new();
            for backend in KNOWN_BACKENDS {
                let name = format!("{BACKEND_PREFIX}{backend}");
                if let Ok(bus_name) = zbus::names::BusName::try_from(name.as_str())
                    && dbus.name_has_owner(bus_name).await.unwrap_or(false)
                {
                    present.push(name);
                }
            }
            present
        }
    };
    let mut backends = Vec::new();
    for name in candidates {
        let introspect = async {
            let proxy = zbus::fdo::IntrospectableProxy::builder(connection)
                .destination(name.as_str())
                .path("/org/freedesktop/portal/desktop")
                .build()
                .await
                .ok()?;
            proxy.introspect().await.ok()
        };
        // A wedged backend must not hold up the server's start.
        match tokio::time::timeout(std::time::Duration::from_secs(2), introspect).await {
            Ok(Some(xml))
                if xml.contains("org.freedesktop.impl.portal.ScreenCast")
                    || xml.contains("org.freedesktop.impl.portal.RemoteDesktop") =>
            {
                backends.push(name);
            }
            Ok(_) => {}
            Err(_) => debug!("Portal backend {name} didn't answer introspection; not watched"),
        }
    }
    backends
}

/// Core D-Bus name watching loop — shared by both the legacy free function
/// and the `DbusNameWatcher` CompositorHealthSource implementation.
pub(super) async fn watch_dbus_names(
    connection: zbus::Connection,
    names: Vec<String>,
    reporter: HealthReporter,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    // Build a proxy to org.freedesktop.DBus to receive NameOwnerChanged
    let dbus_proxy: zbus::Proxy<'_> = match zbus::proxy::Builder::new(&connection)
        .interface("org.freedesktop.DBus")
        .path("/org/freedesktop/DBus")
        .destination("org.freedesktop.DBus")
        .build()
        .await
    {
        Ok(p) => p,
        Err(e) => {
            warn!("Failed to create org.freedesktop.DBus proxy: {e}");
            return;
        }
    };

    let signal_stream = match dbus_proxy.receive_signal("NameOwnerChanged").await {
        Ok(s) => s,
        Err(e) => {
            warn!("Failed to subscribe to NameOwnerChanged: {e}");
            return;
        }
    };

    futures_util::pin_mut!(signal_stream);

    loop {
        tokio::select! {
            Some(msg) = signal_stream.next() => {
                // NameOwnerChanged(name: s, old_owner: s, new_owner: s)
                let args: (String, String, String) = match msg.body().deserialize() {
                    Ok(a) => a,
                    Err(e) => {
                        debug!("Failed to deserialize NameOwnerChanged: {e}");
                        continue;
                    }
                };
                let (name, old_owner, new_owner) = args;

                // Only care about names we're watching, and only when they disappear
                if names.contains(&name) && new_owner.is_empty() && !old_owner.is_empty() {
                    error!(
                        "Compositor D-Bus name '{}' disappeared (owner '{}' gone)",
                        name, old_owner
                    );
                    reporter.report(HealthEvent::CompositorLost {
                        bus_name: name,
                    });
                }
            }
            _ = shutdown.recv() => {
                debug!("Compositor watcher received shutdown");
                break;
            }
        }
    }

    info!("Compositor D-Bus name watcher stopped");
}
