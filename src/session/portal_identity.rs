//! The application ID this server presents to xdg-desktop-portal.
//!
//! The portal names a caller from its application ID: in its dialogs ("Allow
//! X to share your screen?"), and as the key under which it stores that app's
//! grants and restore tokens. A process outside a sandbox gets an ID only when
//! it runs in a systemd unit named `app-<id>...` and a desktop file for that ID
//! is installed, as the packaged `app-io.lamco.rdp-server.service` does (#66).
//!
//! Started any other way (a terminal, an ssh session, a script) it presents the
//! empty string, which every such process shares: its dialogs read "Unknown
//! Application" on COSMIC, and its grants sit in one bucket with theirs.
//! Registering the ID through `org.freedesktop.host.portal.Registry` gives those
//! starts the same identity. Under Flatpak or Snap, or in an `app-` unit that
//! already has one, there is nothing to register.
//!
//! Execution path: the server binary, once, before the first portal call. The
//! portal binds the identity to the D-Bus connection on its first request, and
//! ashpd shares a single connection across all its proxies, so a later call is
//! too late.
//!
//! Status: Active.

use ashpd::AppID;
use tracing::{debug, info, warn};

/// The ID the packaged desktop file, unit and metainfo already use.
pub const PORTAL_APP_ID: &str = "io.lamco.rdp-server";

/// Register [`PORTAL_APP_ID`] with the portal for this process.
///
/// Nothing here is fatal. xdg-desktop-portal older than 1.19 has no registry,
/// and a connection that already has an ID (an `app-` unit) is refused; either
/// way the portal keeps the identity it derived for the process.
pub async fn register() {
    let app_id = match AppID::try_from(PORTAL_APP_ID) {
        Ok(id) => id,
        Err(e) => {
            warn!("Portal application ID {PORTAL_APP_ID:?} is not valid: {e}");
            return;
        }
    };

    match ashpd::register_host_app(app_id).await {
        Ok(()) => info!("Registered portal application ID {PORTAL_APP_ID}"),
        Err(e) => debug!(
            "Portal application ID not registered ({e}); keeping the identity the portal derived"
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn the_app_id_is_one_the_portal_accepts() {
        assert!(AppID::try_from(PORTAL_APP_ID).is_ok());
    }

    #[test]
    fn the_shipped_desktop_file_and_unit_carry_the_same_id() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let desktop = root.join("data").join(format!("{PORTAL_APP_ID}.desktop"));
        assert!(
            desktop.exists(),
            "the portal reads the app's name and icon from {PORTAL_APP_ID}.desktop"
        );
        let unit = root
            .join("packaging/systemd")
            .join(format!("app-{PORTAL_APP_ID}.service"));
        assert!(
            unit.exists(),
            "the portal derives the app id from an `app-<id>` unit name (#66)"
        );
    }
}
