//! Clipboard Synchronization Module
//!
//! **Execution Path:** ClipboardProvider trait + optional Klipper D-Bus cooperation
//! **Status:** Active (v1.0.0+)
//! **Platform:** Universal (Flatpak + Native)
//! **Features:** Bidirectional sync, format conversion, loop prevention, Klipper cooperation
//!
//! Provides complete bidirectional clipboard synchronization between RDP
//! clients and Wayland compositors with production-grade loop prevention,
//! format conversion, and efficient data transfer.
//!
//! # Architecture
//!
//! This module uses the lamco crate ecosystem for clipboard primitives:
//!
//! - [`lamco_clipboard_core`] - Format conversion, loop detection, transfer engine
//! - [`lamco_rdp_clipboard`] - IronRDP clipboard backend
//!
//! The server adds:
//!
//! - [`SyncManager`] - State machine orchestration (server-specific policy)
//! - [`ClipboardOrchestrator`] - Event routing between Portal and RDP
//! - [`LamcoCliprdrFactory`] - Server-specific backend factory wrapper
//!
//! # Data Flow
//!
//! ```text
//! RDP Client                IronRDP               Server             Portal            Wayland
//! ━━━━━━━━━━                ━━━━━━━               ━━━               ━━━━━━            ━━━━━━━
//!
//! Copy (Ctrl+C)
//!   └─> Format List ────> RdpCliprdrBackend ─> ClipboardOrchestrator
//!                                                    │
//!                                                    ├─> SyncManager (state)
//!                                                    ├─> LoopDetector (library)
//!                                                    ├─> FormatConverter (library)
//!                                                    │
//!                                                    └─────────────> Clipboard API
//!
//! Paste (Ctrl+V) <── Data Response <── Convert <── Get Data <──── ClipboardProvider
//! ```
//!
//! # Features
//!
//! - **Bidirectional Sync**: RDP ↔ Wayland clipboard sharing
//! - **Format Conversion**: Text (UTF-8/UTF-16/HTML/RTF), Images (PNG/JPEG/BMP/DIB), Files
//! - **Loop Prevention**: Content hashing + state machine + echo protection
//! - **Chunked Transfer**: Large data (>1MB) with progress tracking
//! - **Error Recovery**: Policy-based retry and fallback strategies
//! - **Data-Control**: Native Wayland clipboard via ext-data-control-v1 / wlr-data-control-v1
//!   (feature: `portal-generic` or `wl-clipboard`, native-only)

// Server-specific modules (policy and orchestration)
pub mod cooperation;
pub mod error;
pub mod file_transfer;
pub mod fuse;
pub mod ironrdp_backend;
pub mod klipper;
pub mod klipper_monitor;
pub mod manager;
pub mod provider;
pub mod providers;
pub mod strategy;
pub mod sync;
pub mod type_filter;

// Library primitives from lamco crates
// Server-specific types
pub use cooperation::{CooperationEvent, CooperationStats, KlipperCooperationCoordinator};
pub use error::{ClipboardError, ErrorContext, ErrorType, RecoveryAction, Result, RetryConfig};
pub use fuse::{
    FileContentsRequest, FileContentsResponse, FileDescriptor, FuseMount, get_mount_point,
};
pub use ironrdp_backend::LamcoCliprdrFactory;
pub use klipper::{KlipperInfo, KlipperMonitor};
pub use klipper_monitor::{KlipperClipboardEvent, KlipperSignalMonitor};
use lamco_clipboard_core::formats::{CF_DIB, CF_DIBV5};
pub use lamco_clipboard_core::formats::{
    mime_to_rdp_formats as lib_mime_to_rdp_formats, rdp_format_to_mime as lib_rdp_format_to_mime,
};
pub use lamco_clipboard_core::{
    // Error types (base)
    ClipboardError as CoreClipboardError,
    ClipboardFormat,
    FormatConverter,
    LoopDetectionConfig,
    LoopDetector,
    TransferConfig,
    TransferEngine,
    TransferProgress,
    TransferState,
};
pub use lamco_rdp_clipboard::{
    ClipboardEvent as RdpClipboardEvent, ClipboardEventReceiver, ClipboardEventSender,
    ClipboardGeneralCapabilityFlags, RdpCliprdrBackend, RdpCliprdrFactory as LibRdpCliprdrFactory,
};
pub use manager::{ClipboardEvent, ClipboardOrchestrator, ClipboardOrchestratorConfig};
pub use provider::{ClipboardProvider, ClipboardProviderEvent};
#[cfg(feature = "portal-generic")]
pub use providers::DataControlClipboardProvider;
pub use providers::{MutterClipboardProvider, PortalClipboardProvider};
pub use strategy::ClipboardIntegrationMode;
pub use sync::{ClipboardState, SyncDirection, SyncManager};

/// Wraps `lamco_clipboard_core` standalone functions as methods on FormatConverter.
pub trait FormatConverterExt {
    fn rdp_to_mime_types(&self, formats: &[ClipboardFormat]) -> error::Result<Vec<String>>;
    fn mime_to_rdp_formats(&self, mime_types: &[String]) -> error::Result<Vec<RdpFormat>>;
    fn format_id_to_mime(&self, format_id: u32) -> error::Result<String>;
    fn mime_to_format_id(&self, mime_type: &str) -> error::Result<u32>;
}

/// RDP format with ID and name (for server compatibility)
#[derive(Debug, Clone)]
pub struct RdpFormat {
    /// Format ID
    pub format_id: u32,
    /// Format name (empty string if no name)
    pub format_name: String,
}

/// Convert registered format name to MIME type.
///
/// Windows clipboard formats like FileGroupDescriptorW and FileContents have
/// **registered format IDs** assigned at runtime by `RegisterClipboardFormat()`.
/// The IDs vary between sessions/machines, but the names are constant.
///
/// This function maps well-known format names to MIME types.
pub fn format_name_to_mime(name: &str) -> Option<&'static str> {
    match name {
        // File transfer formats → text/uri-list
        "FileGroupDescriptorW" | "FileGroupDescriptor" => Some("text/uri-list"),
        // FileContents is a data retrieval mechanism, not a standalone format
        // But if it appears in a format list, it indicates file transfer capability
        "FileContents" => None, // Not mapped directly; FileGroupDescriptorW takes precedence
        // Drop effect is metadata, not actual content
        "Preferred DropEffect" => None,
        // HTML formats
        "HTML Format" => Some("text/html"),
        // RTF formats
        "Rich Text Format" => Some("text/rtf"),
        // Other common registered formats can be added here
        _ => None,
    }
}

impl FormatConverterExt for FormatConverter {
    fn rdp_to_mime_types(&self, formats: &[ClipboardFormat]) -> error::Result<Vec<String>> {
        let mut mime_types = Vec::new();
        for format in formats {
            // First try ID-based lookup
            if let Some(mime) = lib_rdp_format_to_mime(format.id) {
                if !mime_types.contains(&mime.to_string()) {
                    mime_types.push(mime.to_string());
                }
                // A bitmap maps to image/png, but some apps only paste image/bmp;
                // the DIB becomes a BMP file by prefixing its file header.
                if matches!(format.id, CF_DIB | CF_DIBV5)
                    && !mime_types.iter().any(|m| m == "image/bmp")
                {
                    mime_types.push("image/bmp".to_string());
                }
            } else if let Some(ref name) = format.name {
                // For registered formats, the ID varies per session but the name is constant.
                // Check the format name for known registered formats.
                let mime = format_name_to_mime(name);
                if let Some(m) = mime {
                    if !mime_types.contains(&m.to_string()) {
                        mime_types.push(m.to_string());
                    }
                    // For file formats, also announce x-special/gnome-copied-files for GNOME compatibility
                    // KDE Dolphin accepts text/uri-list, but GNOME Nautilus requires gnome-copied-files
                    if m == "text/uri-list" {
                        let gnome_mime = "x-special/gnome-copied-files";
                        if !mime_types.contains(&gnome_mime.to_string()) {
                            mime_types.push(gnome_mime.to_string());
                        }
                    }
                }
            }
        }
        if mime_types.is_empty() && !formats.is_empty() {
            // Fall back to text/plain if formats were provided but none could be mapped.
            // An empty input list means the client has no clipboard content — don't
            // fabricate a text/plain announcement (that would steal Wayland clipboard ownership).
            mime_types.push("text/plain".to_string());
        }
        Ok(mime_types)
    }

    fn mime_to_rdp_formats(&self, mime_types: &[String]) -> error::Result<Vec<RdpFormat>> {
        let strs: Vec<&str> = mime_types.iter().map(std::string::String::as_str).collect();
        let formats = lib_mime_to_rdp_formats(&strs);
        Ok(formats
            .into_iter()
            .map(|f| RdpFormat {
                format_id: f.id,
                format_name: f.name.unwrap_or_default(),
            })
            .collect())
    }

    fn format_id_to_mime(&self, format_id: u32) -> error::Result<String> {
        lib_rdp_format_to_mime(format_id)
            .map(std::string::ToString::to_string)
            .ok_or_else(|| {
                error::ClipboardError::Core(CoreClipboardError::UnsupportedFormat(format!(
                    "No MIME type for format ID {format_id}"
                )))
            })
    }

    fn mime_to_format_id(&self, mime_type: &str) -> error::Result<u32> {
        let formats = lib_mime_to_rdp_formats(&[mime_type]);
        formats.first().map(|f| f.id).ok_or_else(|| {
            error::ClipboardError::Core(CoreClipboardError::UnsupportedFormat(
                mime_type.to_string(),
            ))
        })
    }
}
