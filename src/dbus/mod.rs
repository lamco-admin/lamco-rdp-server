//! D-Bus Management Interface
//!
//! Exposes the server's management interface over D-Bus, enabling:
//! - GUI to connect and manage the server
//! - Status monitoring via signals
//! - Configuration management
//! - Client connection management
//!
//! ## Bus Selection
//!
//! | Deployment | Bus | Service Name |
//! |------------|-----|--------------|
//! | Native/Flatpak/Systemd User | Session Bus | `io.lamco.RdpServer` |
//! | Systemd System | System Bus | `io.lamco.RdpServer.System` |

pub mod events;
mod manager;
pub mod polkit;

use std::sync::Arc;

pub use events::ServerEvent;
pub use manager::{ManagerInterface, RdpServerManager, ServerCommand};
use tokio::sync::RwLock;
use zbus::Connection;

/// D-Bus service name for session bus
pub const SERVICE_NAME: &str = "io.lamco.RdpServer";

/// D-Bus service name for system bus
pub const SYSTEM_SERVICE_NAME: &str = "io.lamco.RdpServer.System";

/// D-Bus object path
pub const OBJECT_PATH: &str = "/io/lamco/RdpServer";

/// D-Bus interface name
pub const INTERFACE_NAME: &str = "io.lamco.RdpServer.Manager";

/// Server state shared between D-Bus interface and main server
#[derive(Debug, Clone)]
pub struct ServerState {
    /// Current server status
    pub status: ServerStatus,

    /// Listen address (when running)
    pub listen_address: Option<String>,

    /// Active connection count
    pub active_connections: u32,

    /// Server start time (unix timestamp)
    pub start_time: Option<u64>,

    /// Configuration file path
    pub config_path: String,

    /// Runtime statistics
    pub stats: RuntimeStats,

    /// The connected clients, as the event relay sees them connect and leave.
    pub clients: Vec<ClientInfo>,

    /// Active session strategy type (e.g., "Portal", "wlr-direct", "Mutter Direct API")
    pub session_type: String,
}

impl Default for ServerState {
    fn default() -> Self {
        Self {
            status: ServerStatus::Stopped,
            listen_address: None,
            active_connections: 0,
            start_time: None,
            config_path: String::new(),
            stats: RuntimeStats::default(),
            clients: Vec::new(),
            session_type: String::new(),
        }
    }
}

/// Server status enum
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerStatus {
    #[default]
    Stopped,
    Starting,
    /// Listening, with no desktop session until a client signs in (`desktop_session =
    /// "on-connect"`, or the session let go while nobody's connected).
    Listening,
    /// Listening, while the desktop's permission dialog waits for an answer.
    Waiting,
    Running,
    Error,
}

impl std::fmt::Display for ServerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped"),
            Self::Starting => write!(f, "starting"),
            Self::Listening => write!(f, "listening"),
            Self::Waiting => write!(f, "waiting"),
            Self::Running => write!(f, "running"),
            Self::Error => write!(f, "error"),
        }
    }
}

impl From<&str> for ServerStatus {
    fn from(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "stopped" => Self::Stopped,
            "starting" => Self::Starting,
            "listening" => Self::Listening,
            "waiting" => Self::Waiting,
            "running" => Self::Running,
            "error" => Self::Error,
            _ => Self::Stopped,
        }
    }
}

/// Runtime statistics
#[derive(Debug, Clone, Default)]
pub struct RuntimeStats {
    /// Total frames encoded
    pub frames_encoded: u64,

    /// Total bytes sent
    pub bytes_sent: u64,

    /// Total clients that have connected
    pub clients_total: u64,

    /// Average FPS (recent window)
    pub average_fps: f64,

    /// Average latency in ms (recent window)
    pub average_latency_ms: f64,
}

/// Active client connection info
#[derive(Debug, Clone)]
pub struct ClientInfo {
    /// Unique client identifier
    pub client_id: String,

    /// Peer address (IP:port)
    pub peer_address: String,

    /// Authenticated username (empty if no auth)
    pub username: String,

    /// Connection timestamp (unix)
    pub connected_at: u64,
}

/// Shared state type for thread-safe access
pub type SharedServerState = Arc<RwLock<ServerState>>;

pub fn new_shared_state() -> SharedServerState {
    Arc::new(RwLock::new(ServerState::default()))
}

/// Start the D-Bus service
///
/// Registers the management interface on the appropriate bus.
pub async fn start_service(
    use_system_bus: bool,
    state: SharedServerState,
) -> Result<
    (
        Connection,
        tokio::sync::mpsc::UnboundedReceiver<ServerCommand>,
    ),
    zbus::Error,
> {
    // The receiver goes to whoever holds the running server (main), which acts on DisconnectClient.
    let (manager, commands) = RdpServerManager::with_command_channel(state);
    let manager = if use_system_bus {
        manager.on_system_bus()
    } else {
        manager
    };

    let connection = if use_system_bus {
        Connection::system().await?
    } else {
        Connection::session().await?
    };

    let service_name = if use_system_bus {
        SYSTEM_SERVICE_NAME
    } else {
        SERVICE_NAME
    };

    connection.object_server().at(OBJECT_PATH, manager).await?;
    connection.request_name(service_name).await?;

    tracing::info!(
        "D-Bus management interface registered: {} on {} bus",
        service_name,
        if use_system_bus { "system" } else { "session" }
    );

    Ok((connection, commands))
}

/// Wire health monitoring sources into the D-Bus manager after session setup.
///
/// Call this after the session is established and health infrastructure is ready.
/// The D-Bus manager then exposes real subsystem health via `get_health()`.
pub async fn wire_health_sources(
    connection: &Connection,
    snapshot_collector: Arc<crate::health::snapshot_collector::SnapshotCollector>,
    health_subscriber: crate::health::HealthSubscriber,
) -> Result<(), zbus::Error> {
    let iface_ref: zbus::object_server::InterfaceRef<RdpServerManager> =
        connection.object_server().interface(OBJECT_PATH).await?;
    let manager = iface_ref.get().await;
    manager.set_snapshot_collector(snapshot_collector).await;
    manager.set_health_subscriber(health_subscriber).await;
    tracing::info!("D-Bus manager wired with health monitoring sources");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_server_status_display() {
        assert_eq!(ServerStatus::Stopped.to_string(), "stopped");
        assert_eq!(ServerStatus::Running.to_string(), "running");
    }

    #[test]
    fn test_server_status_from_str() {
        assert_eq!(ServerStatus::from("stopped"), ServerStatus::Stopped);
        assert_eq!(ServerStatus::from("RUNNING"), ServerStatus::Running);
        assert_eq!(ServerStatus::from("waiting"), ServerStatus::Waiting);
        assert_eq!(ServerStatus::from("listening"), ServerStatus::Listening);
    }

    #[test]
    fn test_default_state() {
        let state = ServerState::default();
        assert_eq!(state.status, ServerStatus::Stopped);
        assert_eq!(state.active_connections, 0);
    }
}
