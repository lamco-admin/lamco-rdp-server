//! Data-Control Clipboard Provider (Wayland ext-data-control / wlr-data-control)
//!
//! Bridges `xdg_desktop_portal_generic::ClipboardBackend` to the `ClipboardProvider`
//! trait. All ClipboardBackend methods are synchronous, so they run on
//! `tokio::task::spawn_blocking`.
//!
//! A remote copy is announced as formats only. portal-generic holds a local
//! paste and reports it through `on_transfer_requested`, which becomes a
//! `SelectionTransfer`; the RDP client's answer goes back through
//! `complete_transfer`. UTF-8 text alone is fetched as soon as it is
//! announced, because clipboard managers read every new text selection at
//! once.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use xdg_desktop_portal_generic::ClipboardBackend;

use crate::clipboard::{
    error::{ClipboardError, Result},
    provider::{ClipboardProvider, ClipboardProviderEvent, OwnerChangeOrigin},
};

/// Data-control clipboard provider.
///
/// Uses native Wayland data-control protocols (ext-data-control-v1 or
/// wlr-data-control-v1) via the portal-generic library. No Portal daemon
/// or D-Bus required.
pub struct DataControlClipboardProvider {
    /// The underlying clipboard backend from portal-generic
    backend: Arc<Mutex<Box<dyn ClipboardBackend>>>,
    /// Sends the up-front text fetch; also keeps the receiver channel open
    event_tx: mpsc::UnboundedSender<ClipboardProviderEvent>,
    /// Receiver end (taken by subscribe())
    event_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<ClipboardProviderEvent>>>,
    /// Serials of up-front text fetches; kept apart from portal-generic's
    /// transfer serials, which count up from 1.
    next_prefetch_serial: AtomicU32,
    /// Shutdown signal
    shutdown: Arc<AtomicBool>,
}

/// First serial of the up-front text fetches.
const PREFETCH_SERIAL_BASE: u32 = 0x8000_0000;

/// The text format the clipboard manager announces for CF_UNICODETEXT.
const UTF8_TEXT: &str = "text/plain;charset=utf-8";

impl DataControlClipboardProvider {
    /// Create a new data-control clipboard provider.
    pub fn new(backend: Arc<Mutex<Box<dyn ClipboardBackend>>>) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        // Hook the selection-changed callback to emit events
        let tx_clone = event_tx.clone();
        {
            let mut guard = backend
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.on_selection_changed(Box::new(move |mime_types| {
                // portal-generic withholds the selection event for our own
                // source (xdg-desktop-portal-generic 800b078), so every change
                // reported here is another client's copy.
                let _ = tx_clone.send(ClipboardProviderEvent::SelectionChanged {
                    mime_types,
                    origin: OwnerChangeOrigin::ConfirmedForeign,
                });
            }));
            let transfer_tx = event_tx.clone();
            guard.on_transfer_requested(Box::new(move |serial, mime_type| {
                let _ = transfer_tx
                    .send(ClipboardProviderEvent::SelectionTransfer { serial, mime_type });
            }));
        }

        info!("Data-control clipboard provider created");

        Self {
            backend,
            event_tx,
            event_rx: std::sync::Mutex::new(Some(event_rx)),
            next_prefetch_serial: AtomicU32::new(PREFETCH_SERIAL_BASE),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl ClipboardProvider for DataControlClipboardProvider {
    fn name(&self) -> &'static str {
        "data-control"
    }

    fn supports_file_transfer(&self) -> bool {
        // Data-control supports arbitrary MIME types including text/uri-list
        true
    }

    fn wants_every_offered_format(&self) -> bool {
        // Each transfer is a paste in its own right, not an alternative of one.
        true
    }

    async fn announce_formats(&self, mime_types: Vec<String>) -> Result<()> {
        let backend = Arc::clone(&self.backend);
        let fetch_text = mime_types.iter().any(|m| m == UTF8_TEXT);

        tokio::task::spawn_blocking(move || {
            let mut guard = backend
                .lock()
                .map_err(|e| ClipboardError::PortalError(format!("Backend lock poisoned: {e}")))?;

            // Build ClipboardData with MIME types to announce (empty data map for delayed rendering)
            let data = xdg_desktop_portal_generic::types::ClipboardData {
                mime_types,
                data: std::collections::HashMap::new(),
            };

            guard
                .set_clipboard(data)
                .map_err(|e| ClipboardError::PortalError(format!("set_clipboard failed: {e}")))?;

            Ok::<_, ClipboardError>(())
        })
        .await
        .map_err(|e| {
            ClipboardError::PortalError(format!("announce_formats task panicked: {e}"))
        })??;

        if fetch_text {
            let serial = self.next_prefetch_serial.fetch_add(1, Ordering::Relaxed);
            let _ = self
                .event_tx
                .send(ClipboardProviderEvent::SelectionTransfer {
                    serial,
                    mime_type: UTF8_TEXT.to_string(),
                });
        }
        Ok(())
    }

    async fn on_remote_gone(&self) -> Result<()> {
        // Nothing but the client can supply formats not fetched yet, so the
        // selection it owned goes too.
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || {
            let mut guard = backend
                .lock()
                .map_err(|e| ClipboardError::PortalError(format!("Backend lock poisoned: {e}")))?;
            guard
                .clear_selection()
                .map_err(|e| ClipboardError::PortalError(format!("clear_selection failed: {e}")))?;
            Ok(())
        })
        .await
        .map_err(|e| ClipboardError::PortalError(format!("on_remote_gone task panicked: {e}")))?
    }

    async fn read_data(&self, mime_type: &str) -> Result<Vec<u8>> {
        let backend = Arc::clone(&self.backend);
        let mime_owned = mime_type.to_string();

        tokio::task::spawn_blocking(move || {
            let guard = backend
                .lock()
                .map_err(|e| ClipboardError::PortalError(format!("Backend lock poisoned: {e}")))?;

            match guard.read_selection(&mime_owned) {
                Ok(Some(data)) => {
                    debug!("data-control: read {} bytes for {}", data.len(), mime_owned);
                    Ok(data)
                }
                Ok(None) => {
                    warn!("data-control: no data available for {}", mime_owned);
                    Ok(Vec::new())
                }
                Err(e) => Err(ClipboardError::PortalError(format!(
                    "read_selection failed: {e}"
                ))),
            }
        })
        .await
        .map_err(|e| ClipboardError::PortalError(format!("read_data task panicked: {e}")))?
    }

    async fn complete_transfer(
        &self,
        serial: u32,
        mime_type: &str,
        data: Vec<u8>,
        success: bool,
    ) -> Result<()> {
        let backend = Arc::clone(&self.backend);
        let mime_type = mime_type.to_string();

        tokio::task::spawn_blocking(move || {
            let mut guard = backend
                .lock()
                .map_err(|e| ClipboardError::PortalError(format!("Backend lock poisoned: {e}")))?;

            let result = if serial >= PREFETCH_SERIAL_BASE {
                if success && !data.is_empty() {
                    guard.update_source_data(&mime_type, data)
                } else {
                    Ok(())
                }
            } else {
                guard.complete_transfer(serial, success.then_some(data))
            };
            result.map_err(|e| {
                ClipboardError::PortalError(format!("complete_transfer failed: {e}"))
            })?;

            Ok(())
        })
        .await
        .map_err(|e| ClipboardError::PortalError(format!("complete_transfer task panicked: {e}")))?
    }

    #[expect(
        clippy::expect_used,
        reason = "subscribe() is a one-shot initialization call"
    )]
    fn subscribe(&self) -> mpsc::UnboundedReceiver<ClipboardProviderEvent> {
        self.event_rx
            .lock()
            .expect("subscribe called from single thread")
            .take()
            .expect("subscribe() called more than once")
    }

    async fn health_check(&self) -> Result<()> {
        let backend = Arc::clone(&self.backend);
        tokio::task::spawn_blocking(move || {
            let guard = backend
                .lock()
                .map_err(|e| ClipboardError::PortalError(format!("Backend lock poisoned: {e}")))?;
            let protocol = guard.protocol_type();
            debug!("data-control health check: protocol={:?}", protocol);
            Ok(())
        })
        .await
        .map_err(|e| ClipboardError::PortalError(format!("health_check panicked: {e}")))?
    }

    async fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        debug!("Data-control clipboard provider shut down");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provider_name_compiles() {
        fn assert_provider<T: ClipboardProvider>() {}
        assert_provider::<DataControlClipboardProvider>();
    }
}
