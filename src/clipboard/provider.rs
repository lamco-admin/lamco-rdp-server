//! Clipboard Provider Abstraction
//!
//! Defines a unified interface for clipboard backends (Portal D-Bus,
//! Wayland data-control, Mutter D-Bus). The `ClipboardOrchestrator`
//! calls provider methods without knowing which backend is active.

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::clipboard::error::Result;

/// How much a clipboard owner change can be trusted to come from someone else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerChangeOrigin {
    /// May be the compositor echoing our own selection back (portal
    /// SelectionOwnerChanged); blocked while the remote owns the clipboard.
    MaybeEcho,
    /// A direct signal from the clipboard itself (D-Bus extension,
    /// data-control). Still subject to the echo window.
    Authoritative,
    /// The provider has already ruled out our own selection (Mutter reports
    /// session-is-owner on its echoes; portal-generic's data-control withholds
    /// them), so this is a real local copy even inside the echo window.
    ConfirmedForeign,
}

/// Events from a clipboard provider backend.
///
/// All providers translate their native signals into this common event type
/// before sending to the orchestrator's event channel.
#[derive(Debug, Clone)]
pub enum ClipboardProviderEvent {
    /// System clipboard ownership changed.
    ///
    /// `mime_types`: MIME types available from the new owner.
    SelectionChanged {
        mime_types: Vec<String>,
        origin: OwnerChangeOrigin,
    },

    /// System requests data for a MIME type (delayed rendering / SelectionTransfer).
    ///
    /// The provider identified by `serial` that we need to fulfill via `complete_transfer()`.
    SelectionTransfer { serial: u32, mime_type: String },

    /// The provider's own signal-listener lifecycle changed state.
    ///
    /// Emitted when a backend's clipboard signal subscriptions are (re)bound to
    /// the live compositor session, or when they cannot be. This is what makes an
    /// otherwise-silent listener death observable: on the Mutter path the session
    /// is re-established per connection, and if the `SelectionOwnerChanged` /
    /// `SelectionTransfer` subscriptions are not re-bound to the new session,
    /// copy/paste is dead with no error — so the listener reports its own health
    /// and the orchestrator forwards it to the health monitor.
    ListenerHealth { healthy: bool, reason: String },
}

/// Clipboard provider backend interface.
///
/// Abstracts over Portal D-Bus, Wayland data-control, and Mutter D-Bus
/// clipboard implementations. The orchestrator calls these methods
/// without knowing which backend is active.
#[async_trait]
pub trait ClipboardProvider: Send + Sync {
    /// Backend name for logging and diagnostics.
    fn name(&self) -> &'static str;

    /// Whether this provider supports file transfer (URI list).
    ///
    /// Portal and data-control support it. Mutter D-Bus is text-focused.
    fn supports_file_transfer(&self) -> bool;

    /// Announce clipboard ownership with available MIME types.
    ///
    /// Called when RDP client copies. Takes ownership of the system clipboard
    /// and announces formats (delayed rendering: data transferred on demand).
    async fn announce_formats(&self, mime_types: Vec<String>) -> Result<()>;

    /// Read clipboard data for a specific MIME type.
    ///
    /// Called when the Linux clipboard is owned by another app and we need
    /// to read data (Linux owns clipboard, Windows wants it).
    async fn read_data(&self, mime_type: &str) -> Result<Vec<u8>>;

    /// Complete a SelectionTransfer request (write data to system clipboard).
    ///
    /// Called when a Linux app pastes after we announced ownership. The `serial`
    /// matches the `SelectionTransfer` event from `subscribe()`.
    async fn complete_transfer(
        &self,
        serial: u32,
        mime_type: &str,
        data: Vec<u8>,
        success: bool,
    ) -> Result<()>;

    /// A remote RDP client reached the Ready state (sent its first Format List).
    ///
    /// Most backends need nothing here: presenting the current local selection
    /// to the remote is the orchestrator's job (`SendInitiateCopy`). Override
    /// only when the backend must re-arm something on remote attach.
    async fn on_remote_ready(&self) -> Result<()> {
        Ok(())
    }

    /// The remote RDP client disconnected.
    ///
    /// Release any clipboard ownership held on the remote's behalf so local
    /// apps stop trying to paste from a remote that is gone. Local
    /// change-detection listeners must stay alive for the next client.
    async fn on_remote_gone(&self) -> Result<()> {
        Ok(())
    }

    /// Whether each transfer request this provider emits is needed in its own
    /// right.
    ///
    /// A Portal paste asks for several MIME types as alternatives, so once one
    /// is answered the rest are cancelled. A data-control source gets one
    /// request per paste (Klipper reading the text, an app pasting the HTML),
    /// so it returns `true` and delivering one format leaves the others
    /// outstanding.
    fn wants_every_offered_format(&self) -> bool {
        false
    }

    /// Subscribe to provider events.
    ///
    /// Returns a receiver for selection-changed and transfer-request events.
    /// The orchestrator spawns a listener that forwards these to its event channel.
    fn subscribe(&self) -> mpsc::UnboundedReceiver<ClipboardProviderEvent>;

    /// Check if the provider is alive and functional.
    async fn health_check(&self) -> Result<()>;

    /// Shut down the provider (stop listeners, release resources).
    async fn shutdown(&self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provider_event_debug() {
        let event = ClipboardProviderEvent::SelectionChanged {
            mime_types: vec!["text/plain".to_string()],
            origin: OwnerChangeOrigin::Authoritative,
        };
        assert!(format!("{event:?}").contains("SelectionChanged"));

        let event = ClipboardProviderEvent::SelectionTransfer {
            serial: 42,
            mime_type: "text/plain".to_string(),
        };
        assert!(format!("{event:?}").contains("SelectionTransfer"));
    }
}
