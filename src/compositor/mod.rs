//! Compositor Capability Probing
//!
//! This module provides automatic detection of Wayland compositor capabilities
//! to enable runtime adaptation without manual per-DE configuration.
//!
//! # Overview
//!
//! Different Wayland compositors (GNOME, KDE, Sway, Weston, Hyprland) have
//! varying capabilities, quirks, and optimal configurations. This module:
//!
//! 1. **Identifies** the compositor type from environment and D-Bus
//! 2. **Probes** available protocols and features
//! 3. **Creates** a capability profile with recommended settings
//! 4. **Applies** quirks and workarounds automatically
//!
//! # Architecture
//!
//! ```text
//! Environment Detection
//!   └─> DESKTOP_SESSION, XDG_CURRENT_DESKTOP, etc.
//!
//! Portal Probing
//!   └─> ScreenCast, RemoteDesktop, Clipboard versions
//!
//! D-Bus Introspection (optional)
//!   └─> Compositor-specific interfaces
//!
//! Profile Generation
//!   └─> CompositorProfile with recommended settings
//! ```
//!
//! # Usage
//!
//! ```no_run
//! use lamco_rdp_server::compositor::{probe_capabilities, CompositorCapabilities};
//!
//! async fn setup() -> anyhow::Result<()> {
//!     let capabilities = probe_capabilities().await?;
//!
//!     println!("Detected: {:?}", capabilities.compositor);
//!     println!("Portal version: {}", capabilities.portal.version);
//!
//!     // Apply recommended settings
//!     for quirk in &capabilities.profile.quirks {
//!         println!("Applying quirk: {:?}", quirk);
//!     }
//!
//!     Ok(())
//! }
//! ```

mod capabilities;
#[cfg(feature = "wayland")]
pub mod color_observer;
#[cfg(feature = "wayland")]
mod kde_output;
#[cfg(feature = "wayland")]
mod kde_output_protocol;
#[cfg(feature = "wayland")]
pub mod output_observer;
#[cfg(feature = "wayland")]
pub mod output_power;
#[cfg(feature = "wayland")]
pub mod output_size;
mod portal_caps;
mod probing;
mod profiles;

pub use capabilities::{
    BufferType, CaptureBackend, CompositorCapabilities, CompositorType, WaylandGlobal,
};
#[cfg(feature = "wayland")]
pub use color_observer::{ColorObserver, OutputColorState, OutputTransfer};
#[cfg(feature = "wayland")]
pub use output_observer::{OutputHead, OutputMode, OutputObserver};
pub use portal_caps::{CursorMode, PortalCapabilities, SourceType};
pub use probing::{
    OsRelease, detect_os_release, identify_compositor, probe_capabilities, visible_wayland_globals,
};
pub use profiles::{CompositorProfile, Quirk};

/// The process serving this session's Wayland socket, from the socket's peer credentials.
///
/// A capture lost because the portal died can be rebuilt in the same server; one lost because
/// the compositor died can't, since every Wayland connection the server holds died with it. A
/// compositor restarted on the same socket name answers with a different process, which is how
/// the two are told apart.
#[cfg(feature = "wayland")]
pub fn wayland_compositor_pid() -> Option<i32> {
    let connection = wayland_client::Connection::connect_to_env().ok()?;
    peer_pid(&connection)
}

#[cfg(feature = "wayland")]
fn peer_pid(connection: &wayland_client::Connection) -> Option<i32> {
    use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};

    let credentials = getsockopt(&connection.backend().poll_fd(), PeerCredentials).ok()?;
    Some(credentials.pid())
}

/// A Wayland connection held from the server's start, to tell later whether the compositor that
/// served it is still there (bug 47).
///
/// The socket's process alone can't say so on KDE: kwin_wayland_wrapper owns the socket and
/// restarts KWin behind it, so the process stays the same while every client connection dies.
/// A round trip on a connection opened before the crash fails at once.
#[cfg(feature = "wayland")]
#[derive(Clone)]
pub struct CompositorProbe {
    connection: wayland_client::Connection,
    pid: Option<i32>,
}

#[cfg(feature = "wayland")]
impl CompositorProbe {
    pub fn open() -> Option<Self> {
        let connection = wayland_client::Connection::connect_to_env().ok()?;
        let pid = peer_pid(&connection);
        Some(Self { connection, pid })
    }

    /// Whether the compositor that served this connection at start still answers on it, and
    /// still is the process serving the socket.
    pub async fn same_compositor(&self) -> bool {
        let connection = self.connection.clone();
        let round_trip = tokio::task::spawn_blocking(move || {
            connection
                .new_event_queue::<()>()
                .roundtrip(&mut ())
                .is_ok()
        });
        let answered = matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), round_trip).await,
            Ok(Ok(true))
        );
        answered && self.pid.is_some() && wayland_compositor_pid() == self.pid
    }
}

/// Check if we're running in a Wayland session
pub fn is_wayland_session() -> bool {
    std::env::var("WAYLAND_DISPLAY").is_ok()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
}

pub fn wayland_display() -> Option<String> {
    std::env::var("WAYLAND_DISPLAY").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_wayland_session() {
        // This test is environment-dependent
        // Just verify it doesn't panic
        let _ = is_wayland_session();
    }

    #[test]
    fn test_wayland_display() {
        // This test is environment-dependent
        let _ = wayland_display();
    }
}
