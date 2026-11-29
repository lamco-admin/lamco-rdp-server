//! polkit authorization for the management interface on the system bus.
//!
//! On the session bus only the user who owns the session can reach the server, so nothing more is
//! checked there. On the system bus any local user can send to `io.lamco.RdpServer.System` (the bus
//! policy allows it so that polkit can decide), so the methods that read secrets or change the
//! server ask polkit about the caller first, using the actions in
//! `packaging/polkit/io.lamco.RdpServer.policy`. When polkit can't answer, the call is refused.

use std::collections::HashMap;

use zbus::{Connection, Variant as Value, fdo};

/// polkit action: read the status of the server (`allow_active` is yes).
pub const STATUS: &str = "io.lamco.RdpServer.status";
/// polkit action: read or change the configuration.
pub const CONFIGURE: &str = "io.lamco.RdpServer.configure";
/// polkit action: disconnect a client.
pub const DISCONNECT: &str = "io.lamco.RdpServer.disconnect";

/// Lets polkit ask the caller to authenticate (an authentication agent shows the prompt).
const ALLOW_USER_INTERACTION: u32 = 1;

#[zbus::proxy(
    interface = "org.freedesktop.PolicyKit1.Authority",
    default_service = "org.freedesktop.PolicyKit1",
    default_path = "/org/freedesktop/PolicyKit1/Authority"
)]
trait Authority {
    /// Returns (authorized, challenge, details).
    fn check_authorization(
        &self,
        subject: &(&str, HashMap<&str, Value<'_>>),
        action_id: &str,
        details: HashMap<&str, &str>,
        flags: u32,
        cancellation_id: &str,
    ) -> zbus::Result<(bool, bool, HashMap<String, String>)>;
}

/// Whether polkit authorizes the bus client `sender` for `action`.
pub async fn check(connection: &Connection, sender: &str, action: &str) -> fdo::Result<()> {
    let authority = AuthorityProxy::new(connection).await.map_err(|e| {
        tracing::warn!("polkit isn't reachable, refusing {action}: {e}");
        fdo::Error::AccessDenied(format!("polkit isn't reachable to authorize {action}"))
    })?;
    let subject = (
        "system-bus-name",
        HashMap::from([("name", Value::from(sender))]),
    );
    let (authorized, _, _) = authority
        .check_authorization(&subject, action, HashMap::new(), ALLOW_USER_INTERACTION, "")
        .await
        .map_err(|e| {
            tracing::warn!("polkit couldn't check {action} for {sender}: {e}");
            fdo::Error::AccessDenied(format!("polkit couldn't authorize {action}"))
        })?;
    if authorized {
        Ok(())
    } else {
        tracing::info!("polkit refused {action} for {sender}");
        Err(fdo::Error::AccessDenied(format!(
            "Not authorized for {action}"
        )))
    }
}
