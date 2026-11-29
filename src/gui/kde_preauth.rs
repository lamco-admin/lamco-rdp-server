//! KDE's pre-authorisation of remote control, for a server that should start with nobody at the
//! screen.
//!
//! xdg-desktop-portal-kde skips its Remote Control dialog for an application listed with "yes"
//! under `remote-desktop` in the permission store's `kde-authorized` table, which is what
//! `flatpak permission-set kde-authorized remote-desktop io.lamco.rdp-server yes` writes. A native
//! server presents itself to the portal as `io.lamco.rdp-server` (`session::portal_identity`, once
//! its desktop file is installed, as every package installs it). Checked on KDE Plasma 6.7.5:
//! With the entry, a start with no stored permission raised no dialog; without it, it did.
//!
//! The entry is never written for the empty application ID, which would let every host program
//! that names no ID take remote control.

use zbus::Connection;

const STORE: &str = "org.freedesktop.impl.portal.PermissionStore";
const PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";
const TABLE: &str = "kde-authorized";
const ID: &str = "remote-desktop";
const APP: &str = crate::session::portal_identity::PORTAL_APP_ID;

/// The command that grants it on the host, for a GUI that can't (inside the Flatpak).
pub const HOST_COMMAND: &str =
    "flatpak permission-set kde-authorized remote-desktop io.lamco.rdp-server yes";

/// Whether this desktop is KDE Plasma, where the pre-authorisation exists.
pub fn on_kde() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.split(':').any(|p| p == "KDE"))
}

/// Whether the server is pre-authorised. No entry reads as not.
pub async fn granted() -> Result<bool, String> {
    let connection = Connection::session().await.map_err(|e| e.to_string())?;
    match connection
        .call_method(
            Some(STORE),
            PATH,
            Some(STORE),
            "GetPermission",
            &(TABLE, ID, APP),
        )
        .await
    {
        Ok(reply) => {
            let permissions: Vec<String> = reply.body().deserialize().map_err(|e| e.to_string())?;
            Ok(permissions.iter().any(|p| p == "yes"))
        }
        Err(zbus::Error::MethodError(name, _, _)) if name.as_str().ends_with("NotFound") => {
            Ok(false)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Grant or withdraw the pre-authorisation, and return the state it then has.
pub async fn set(grant: bool) -> Result<bool, String> {
    let connection = Connection::session().await.map_err(|e| e.to_string())?;
    let result = if grant {
        connection
            .call_method(
                Some(STORE),
                PATH,
                Some(STORE),
                "SetPermission",
                &(TABLE, true, ID, APP, vec!["yes"]),
            )
            .await
    } else {
        connection
            .call_method(
                Some(STORE),
                PATH,
                Some(STORE),
                "DeletePermission",
                &(TABLE, ID, APP),
            )
            .await
    };
    match result {
        Ok(_) => granted().await,
        Err(zbus::Error::MethodError(name, _, _))
            if !grant && name.as_str().ends_with("NotFound") =>
        {
            Ok(false)
        }
        Err(e) => Err(e.to_string()),
    }
}
