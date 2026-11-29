//! Desktop notifications through the Notification portal.
//!
//! Sent only by the Snap and the Flatpak, whose desktop entry the portal names the notification after.
//! A native install has no app ID the portal can attribute it to, and reports through its log, the GUI
//! and `systemctl status`. Failures are logged at debug and otherwise ignored: a notification is
//! information, never the only place something is said.

use ashpd::desktop::notification::{Notification, NotificationProxy, Priority};
use tracing::debug;

pub async fn send(id: &str, title: &str, body: &str, high_priority: bool) {
    if !crate::config::is_sandboxed() {
        return;
    }
    let proxy = match NotificationProxy::new().await {
        Ok(p) => p,
        Err(e) => {
            debug!("Notification portal unavailable: {}", e);
            return;
        }
    };
    let priority = if high_priority {
        Priority::High
    } else {
        Priority::Normal
    };
    let notification = Notification::new(title).body(body).priority(priority);
    if let Err(e) = proxy.add_notification(id, notification).await {
        debug!("Failed to send notification {id}: {}", e);
    }
}

/// Takes back a notification [`send`] put up, once what it said no longer holds.
pub async fn withdraw(id: &str) {
    if !crate::config::is_sandboxed() {
        return;
    }
    match NotificationProxy::new().await {
        Ok(proxy) => {
            if let Err(e) = proxy.remove_notification(id).await {
                debug!("Failed to withdraw notification {id}: {}", e);
            }
        }
        Err(e) => debug!("Notification portal unavailable: {}", e),
    }
}
