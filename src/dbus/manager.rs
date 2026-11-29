//! D-Bus Manager Interface Implementation
//!
//! **Execution Path:** D-Bus service (io.lamco.RdpServer.Manager)
//! **Status:** Active (v1.0.0+)
//! **Platform:** Universal (requires D-Bus)
//! **Role:** Implements D-Bus interface for external management/monitoring
//!
//! Implements the io.lamco.RdpServer.Manager interface using zbus macros.
//!
//! **Note:** Keeps "Manager" suffix because it implements the external D-Bus API
//! contract `io.lamco.RdpServer.Manager`. Not a candidate for humanization rename.

#![expect(
    clippy::too_many_arguments,
    reason = "zbus #[interface] macro expands to dispatch fns taking one arg per property; we can't shrink them"
)]

use std::{
    collections::HashMap,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::sync::mpsc;
use zbus::{Connection, Variant, fdo, interface, message::Header};

use super::{ClientInfo, SharedServerState};
use crate::health::snapshot_collector::SnapshotCollector;

/// Commands sent from D-Bus manager to the server runtime
#[derive(Debug)]
pub enum ServerCommand {
    /// Disconnect a specific client by ID
    DisconnectClient { client_id: String, reason: String },
}

/// Manager interface implementation
///
/// This struct holds the shared state and implements the D-Bus interface
/// methods, properties, and signals.
pub struct RdpServerManager {
    /// Shared server state
    state: SharedServerState,

    /// Server version
    version: String,

    /// Channel to send commands to the server runtime
    command_tx: Option<mpsc::UnboundedSender<ServerCommand>>,

    /// Performance snapshot collector (set after session is established)
    snapshot_collector: tokio::sync::RwLock<Option<Arc<SnapshotCollector>>>,

    /// Health subscriber for reading subsystem health states
    health_subscriber: tokio::sync::RwLock<Option<crate::health::HealthSubscriber>>,

    /// On the system bus, where every caller is some other local user. The methods that read
    /// secrets or change the server then need polkit's authorization (see `super::polkit`).
    system_bus: bool,
}

impl RdpServerManager {
    pub fn new(state: SharedServerState) -> Self {
        Self {
            state,
            version: env!("CARGO_PKG_VERSION").to_string(),
            command_tx: None,
            snapshot_collector: tokio::sync::RwLock::new(None),
            health_subscriber: tokio::sync::RwLock::new(None),
            system_bus: false,
        }
    }

    /// Create a manager with a command channel to the server runtime.
    ///
    /// The server should spawn a task that receives from the returned
    /// `mpsc::UnboundedReceiver<ServerCommand>` and acts on each command.
    pub fn with_command_channel(
        state: SharedServerState,
    ) -> (Self, mpsc::UnboundedReceiver<ServerCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let manager = Self {
            state,
            version: env!("CARGO_PKG_VERSION").to_string(),
            command_tx: Some(tx),
            snapshot_collector: tokio::sync::RwLock::new(None),
            health_subscriber: tokio::sync::RwLock::new(None),
            system_bus: false,
        };
        (manager, rx)
    }

    /// Marks the manager as serving the system bus, so its privileged methods ask polkit.
    #[must_use]
    pub fn on_system_bus(mut self) -> Self {
        self.system_bus = true;
        self
    }

    /// On the system bus, asks polkit whether the caller of the current method may do `action`.
    async fn authorize(
        &self,
        connection: &Connection,
        header: &Header<'_>,
        action: &str,
    ) -> fdo::Result<()> {
        if !self.system_bus {
            return Ok(());
        }
        let sender = header
            .sender()
            .ok_or_else(|| fdo::Error::AccessDenied("The call has no sender".to_string()))?;
        super::polkit::check(connection, sender.as_str(), action).await
    }

    /// The configuration file's text, without the stored CredSSP password, which D-Bus never
    /// carries.
    async fn config_text(&self) -> String {
        let config_path = &self.state.read().await.config_path;
        if config_path.is_empty() {
            return String::new();
        }
        match std::fs::read_to_string(config_path) {
            Ok(content) => without_stored_password(&content),
            Err(e) => {
                tracing::warn!("Failed to read config: {}", e);
                String::new()
            }
        }
    }

    /// Writes `config` as the configuration file once it parses and validates. A stored CredSSP
    /// password the text doesn't carry (GetConfig leaves it out) is kept.
    async fn write_config(&self, config: &str) -> (bool, String) {
        let config_path = self.state.read().await.config_path.clone();
        if config_path.is_empty() {
            return (false, "No config path set".to_string());
        }
        let mut parsed: crate::config::Config = match toml::from_str(config) {
            Ok(parsed) => parsed,
            Err(e) => return (false, format!("Invalid configuration: {e}")),
        };
        parsed.migrate();
        if let Err(e) = parsed.validate() {
            return (false, format!("Invalid configuration: {e:#}"));
        }
        let existing = std::fs::read_to_string(&config_path).unwrap_or_default();
        let text = with_stored_password(config, &existing);
        match std::fs::write(&config_path, text) {
            Ok(()) => {
                tracing::info!("Configuration updated via D-Bus");
                (true, String::new())
            }
            Err(e) => (false, format!("Failed to write config: {e}")),
        }
    }

    /// The server reads its configuration once, at start; nothing in this process reloads it.
    fn request_reload(&self) -> (bool, String) {
        tracing::info!("Configuration reload requested via D-Bus");
        (
            false,
            "This server can't reload its configuration while running; a configuration written \
             by SetConfig takes effect when the server restarts"
                .to_string(),
        )
    }

    /// The connected clients, as the event relay records them.
    async fn connection_list(&self) -> Vec<(String, String, String, u64)> {
        self.state
            .read()
            .await
            .clients
            .iter()
            .map(|c| {
                (
                    c.client_id.clone(),
                    c.peer_address.clone(),
                    c.username.clone(),
                    c.connected_at,
                )
            })
            .collect()
    }

    /// Asks the runtime to close the connection of client `client_id`. False for a client this
    /// server doesn't have, or when nothing in this process can act on the request; the client
    /// leaves the list when its connection actually ends.
    async fn disconnect(&self, client_id: String, reason: String) -> bool {
        let known = self
            .state
            .read()
            .await
            .clients
            .iter()
            .any(|c| c.client_id == client_id);
        if !known {
            return false;
        }
        let Some(tx) = &self.command_tx else {
            return false;
        };
        let sent = tx
            .send(ServerCommand::DisconnectClient {
                client_id: client_id.clone(),
                reason,
            })
            .is_ok();
        if sent {
            tracing::info!("Disconnect of client {client_id} requested via D-Bus");
        }
        sent
    }

    pub async fn add_client(&self, info: ClientInfo) {
        self.state.write().await.clients.push(info);
    }

    /// Set the snapshot collector once the session is established.
    pub async fn set_snapshot_collector(&self, collector: Arc<SnapshotCollector>) {
        *self.snapshot_collector.write().await = Some(collector);
    }

    /// Set the health subscriber for reading subsystem health states.
    pub async fn set_health_subscriber(&self, subscriber: crate::health::HealthSubscriber) {
        *self.health_subscriber.write().await = Some(subscriber);
    }

    pub async fn remove_client(&self, client_id: &str) -> Option<ClientInfo> {
        let mut state = self.state.write().await;
        let pos = state
            .clients
            .iter()
            .position(|c| c.client_id == client_id)?;
        Some(state.clients.remove(pos))
    }
}

/// The D-Bus interface trait
///
/// This is separated to allow for easier testing and mocking.
#[interface(name = "io.lamco.RdpServer.Manager")]
impl RdpServerManager {
    // =========================================================================
    // Properties
    // =========================================================================

    /// Server version string
    #[zbus(property)]
    async fn version(&self) -> String {
        self.version.clone()
    }

    /// The build: version, commit, modified flag, git describe, build time, package and, for a
    /// Community Edition, its notice (see `crate::build_info`).
    #[zbus(property)]
    async fn build_info(&self) -> std::collections::HashMap<String, String> {
        crate::build_info::BuildInfo::current().to_map()
    }

    /// Current server status: stopped, starting, running, error
    #[zbus(property)]
    async fn status(&self) -> String {
        self.state.read().await.status.to_string()
    }

    /// Address the server is listening on (empty if not running)
    #[zbus(property)]
    async fn listen_address(&self) -> String {
        self.state
            .read()
            .await
            .listen_address
            .clone()
            .unwrap_or_default()
    }

    /// Active session strategy (e.g., "Portal", "wlr-direct", "Mutter Direct API")
    #[zbus(property)]
    async fn session_type(&self) -> String {
        self.state.read().await.session_type.clone()
    }

    /// Number of active RDP connections
    #[zbus(property)]
    async fn active_connections(&self) -> u32 {
        self.state.read().await.active_connections
    }

    /// Path to the active configuration file
    #[zbus(property)]
    async fn config_path(&self) -> String {
        self.state.read().await.config_path.clone()
    }

    /// Seconds since server started (0 if not running)
    #[zbus(property)]
    async fn uptime(&self) -> u64 {
        let state = self.state.read().await;
        if let Some(start_time) = state.start_time {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            now.saturating_sub(start_time)
        } else {
            0
        }
    }

    // =========================================================================
    // Methods
    // =========================================================================

    /// Query detected system capabilities.
    ///
    /// Returns a map of capability names to values, populated from the
    /// capability probe system that runs at startup.
    async fn get_capabilities(&self) -> HashMap<String, Variant<'static>> {
        let mut caps: HashMap<String, Variant<'static>> = HashMap::new();

        if !crate::capabilities::Capabilities::is_initialized() {
            caps.insert(
                "error".into(),
                Variant::from("not yet initialized".to_string()),
            );
            return caps;
        }

        let global = crate::capabilities::Capabilities::global();
        let state = global.read().await;

        // Compositor
        caps.insert(
            "compositor".into(),
            Variant::from(state.state.display.compositor.name.clone()),
        );
        caps.insert(
            "compositor_version".into(),
            Variant::from(
                state
                    .state
                    .display
                    .compositor
                    .version
                    .clone()
                    .unwrap_or_default(),
            ),
        );

        // Portal
        caps.insert(
            "portal_version".into(),
            Variant::from(state.state.display.portal.version),
        );
        caps.insert(
            "portal_screencast".into(),
            Variant::from(state.state.display.portal.supports_screencast),
        );
        caps.insert(
            "portal_remote_desktop".into(),
            Variant::from(state.state.display.portal.supports_remote_desktop),
        );
        caps.insert(
            "portal_clipboard".into(),
            Variant::from(state.state.display.portal.supports_clipboard),
        );
        caps.insert(
            "session_persistence".into(),
            Variant::from(state.state.display.portal.supports_restore_tokens),
        );

        // Encoding
        caps.insert(
            "hardware_encoding".into(),
            Variant::from(
                state.state.encoding.service_level == crate::capabilities::ServiceLevel::Full,
            ),
        );
        caps.insert(
            "encoding_level".into(),
            Variant::from(state.state.encoding.service_level.name().to_string()),
        );

        // Deployment
        let deployment = if crate::config::is_flatpak() {
            "flatpak"
        } else {
            "native"
        };
        caps.insert("deployment".into(), Variant::from(deployment.to_string()));

        // Service levels
        caps.insert(
            "display_level".into(),
            Variant::from(state.state.display.service_level.name().to_string()),
        );
        caps.insert(
            "input_level".into(),
            Variant::from(state.state.input.service_level.name().to_string()),
        );
        caps.insert(
            "storage_level".into(),
            Variant::from(state.state.storage.service_level.name().to_string()),
        );
        caps.insert(
            "rendering_level".into(),
            Variant::from(state.state.rendering.service_level.name().to_string()),
        );
        caps.insert(
            "network_level".into(),
            Variant::from(state.state.network.service_level.name().to_string()),
        );

        // Summary
        caps.insert(
            "can_serve_rdp".into(),
            Variant::from(state.state.minimum_viable.can_serve_rdp),
        );
        caps.insert(
            "can_render_gui".into(),
            Variant::from(state.state.minimum_viable.can_render_gui),
        );

        caps
    }

    /// Query the full list of active capability degradations.
    ///
    /// Each entry is `(subsystem, feature, reason, fallback, user_impact)`.
    /// Empty when nothing is degraded or capabilities haven't been probed
    /// yet. Kept separate from `get_capabilities()`'s flat summary map since
    /// a degradation is a structured record, not a single scalar value.
    async fn get_capability_degradations(&self) -> Vec<(String, String, String, String, String)> {
        if !crate::capabilities::Capabilities::is_initialized() {
            return Vec::new();
        }

        let global = crate::capabilities::Capabilities::global();
        let state = global.read().await;

        state
            .state
            .degradations
            .iter()
            .map(|d| {
                (
                    d.subsystem.to_string(),
                    d.feature.clone(),
                    d.reason.clone(),
                    d.fallback.clone(),
                    d.user_impact.to_string(),
                )
            })
            .collect()
    }

    /// Query service subsystem status.
    ///
    /// Returns a list of (subsystem_name, service_level, level_value) tuples
    /// for each probed subsystem.
    async fn get_service_registry(&self) -> Vec<(String, String, u32)> {
        if !crate::capabilities::Capabilities::is_initialized() {
            return Vec::new();
        }

        let global = crate::capabilities::Capabilities::global();
        let state = global.read().await;

        vec![
            (
                "display".to_string(),
                state.state.display.service_level.name().to_string(),
                state.state.display.service_level as u32,
            ),
            (
                "encoding".to_string(),
                state.state.encoding.service_level.name().to_string(),
                state.state.encoding.service_level as u32,
            ),
            (
                "input".to_string(),
                state.state.input.service_level.name().to_string(),
                state.state.input.service_level as u32,
            ),
            (
                "storage".to_string(),
                state.state.storage.service_level.name().to_string(),
                state.state.storage.service_level as u32,
            ),
            (
                "rendering".to_string(),
                state.state.rendering.service_level.name().to_string(),
                state.state.rendering.service_level as u32,
            ),
            (
                "network".to_string(),
                state.state.network.service_level.name().to_string(),
                state.state.network.service_level as u32,
            ),
        ]
    }

    /// The configuration file, without the stored CredSSP password.
    async fn get_config(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<String> {
        self.authorize(connection, &header, super::polkit::CONFIGURE)
            .await?;
        Ok(self.config_text().await)
    }

    async fn set_config(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        config: String,
    ) -> fdo::Result<(bool, String)> {
        self.authorize(connection, &header, super::polkit::CONFIGURE)
            .await?;
        Ok(self.write_config(&config).await)
    }

    /// Request the server to reload its configuration from disk.
    ///
    /// If a command channel is configured, sends a ReloadConfig command
    /// to the server runtime. Otherwise there is no live runtime to notify,
    /// so this reports failure rather than claiming a reload that didn't happen.
    async fn reload_config(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<(bool, String)> {
        self.authorize(connection, &header, super::polkit::CONFIGURE)
            .await?;
        Ok(self.request_reload())
    }

    async fn get_statistics(&self) -> HashMap<String, Variant<'static>> {
        let state = self.state.read().await;
        let mut stats = HashMap::new();

        stats.insert(
            "frames_encoded".to_string(),
            Variant::from(state.stats.frames_encoded),
        );
        stats.insert(
            "bytes_sent".to_string(),
            Variant::from(state.stats.bytes_sent),
        );
        stats.insert(
            "clients_total".to_string(),
            Variant::from(state.stats.clients_total),
        );
        stats.insert(
            "average_fps".to_string(),
            Variant::from(state.stats.average_fps),
        );
        stats.insert(
            "average_latency_ms".to_string(),
            Variant::from(state.stats.average_latency_ms),
        );

        stats
    }

    async fn get_connections(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<Vec<(String, String, String, u64)>> {
        // Client addresses and user names: polkit's status action.
        self.authorize(connection, &header, super::polkit::STATUS)
            .await?;
        Ok(self.connection_list().await)
    }

    /// Disconnect a client by ID.
    ///
    /// If a command channel is configured, sends a DisconnectClient command
    /// to the server runtime which will close the RDP connection.
    /// Also removes the client from the local tracking list.
    async fn disconnect_client(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        client_id: String,
        reason: String,
    ) -> fdo::Result<bool> {
        self.authorize(connection, &header, super::polkit::DISCONNECT)
            .await?;
        Ok(self.disconnect(client_id, reason).await)
    }

    /// Query current session health for all subsystems.
    ///
    /// Returns a map of subsystem names to health status strings.
    /// Health is the liveness layer (is it working?), not performance.
    async fn get_health(&self) -> HashMap<String, Variant<'static>> {
        let mut result: HashMap<String, Variant<'static>> = HashMap::new();
        result.insert("version".into(), Variant::from(self.version.clone()));

        // Read subsystem health states from the health monitor
        let subscriber = self.health_subscriber.read().await;
        if let Some(ref sub) = *subscriber {
            let state = sub.current();
            result.insert("status".into(), Variant::from("available".to_string()));
            result.insert("video".into(), Variant::from(state.video.to_string()));
            result.insert("input".into(), Variant::from(state.input.to_string()));
            result.insert(
                "clipboard".into(),
                Variant::from(state.clipboard.to_string()),
            );
            result.insert("session".into(), Variant::from(state.session.to_string()));
            result.insert("overall".into(), Variant::from(state.overall.to_string()));
        } else {
            result.insert("status".into(), Variant::from("not_available".to_string()));
        }

        // Include sensor summary if available
        let collector = self.snapshot_collector.read().await;
        if let Some(ref collector) = *collector {
            let snap = collector.snapshot();
            result.insert(
                "sensors_registered".into(),
                Variant::from(snap.sensor_snapshots.len() as u32),
            );
        }

        result
    }

    /// Query current performance metrics as a flat map.
    ///
    /// Returns all performance metrics from the PerformanceSnapshot.
    /// This is the primary programmatic API for monitoring consumers.
    async fn get_performance(&self) -> HashMap<String, Variant<'static>> {
        let mut result: HashMap<String, Variant<'static>> = HashMap::new();

        let collector = self.snapshot_collector.read().await;
        let Some(ref collector) = *collector else {
            result.insert(
                "error".into(),
                Variant::from("session not established".to_string()),
            );
            return result;
        };

        let snap = collector.snapshot();

        // FPS
        result.insert("fps".into(), Variant::from(snap.fps.current_fps));
        result.insert(
            "activity_level".into(),
            Variant::from(snap.fps.activity_level.clone()),
        );
        result.insert(
            "adaptive_fps_enabled".into(),
            Variant::from(snap.fps.enabled),
        );

        // Latency
        result.insert(
            "latency_mode".into(),
            Variant::from(snap.latency.mode.clone()),
        );
        result.insert(
            "total_latency_avg_ms".into(),
            Variant::from(f64::from(snap.latency.total_latency_avg_ms)),
        );
        result.insert(
            "encode_duration_avg_ms".into(),
            Variant::from(f64::from(snap.latency.encode_duration_avg_ms)),
        );

        // EGFX
        result.insert("egfx_ready".into(), Variant::from(snap.egfx.channel_ready));
        result.insert(
            "egfx_queue_depth".into(),
            Variant::from(snap.egfx.queue_depth),
        );
        result.insert(
            "egfx_frame_acks".into(),
            Variant::from(snap.egfx.frame_acks),
        );
        if let Some(decode_us) = snap.egfx.client_decode_render_us {
            result.insert("client_decode_render_us".into(), Variant::from(decode_us));
        }
        if let Some(ref version) = snap.egfx.negotiated_version {
            result.insert("egfx_version".into(), Variant::from(version.clone()));
        }

        // Encoder
        if let Some(ref enc) = snap.encoder {
            result.insert("encoder_backend".into(), Variant::from(enc.backend.clone()));
            result.insert("encoder_fps".into(), Variant::from(f64::from(enc.fps)));
            result.insert(
                "encoder_bitrate_kbps".into(),
                Variant::from(enc.bitrate_kbps),
            );
        }

        // Aggregate
        result.insert(
            "uptime_seconds".into(),
            Variant::from(snap.uptime.as_secs()),
        );
        result.insert(
            "frames_received".into(),
            Variant::from(snap.metrics.frames_received),
        );
        result.insert(
            "frames_dropped".into(),
            Variant::from(snap.metrics.frames_dropped),
        );

        result
    }

    /// Query negotiated protocol versions.
    ///
    /// Returns version information for each active protocol layer.
    async fn get_protocol_versions(&self) -> HashMap<String, Variant<'static>> {
        let mut result: HashMap<String, Variant<'static>> = HashMap::new();

        let collector = self.snapshot_collector.read().await;
        let Some(ref collector) = *collector else {
            return result;
        };

        let snap = collector.snapshot();
        if let Some(ref v) = snap.egfx.negotiated_version {
            result.insert("egfx".into(), Variant::from(v.clone()));
        }
        if let Some(ref enc) = snap.encoder {
            result.insert("encoder".into(), Variant::from(enc.backend.clone()));
        }

        result
    }

    // =========================================================================
    // Signals
    // =========================================================================

    /// Emitted periodically with performance metrics update.
    #[zbus(signal)]
    pub async fn performance_updated(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        fps: u32,
        latency_ms: f32,
        queue_depth: u32,
        encoder_backend: &str,
        activity_level: &str,
        current_qp: u32,
        adaptation_enabled: bool,
        damage_source: &str,
        sensor_count: u32,
        bitrate_kbps: u32,
        bandwidth_kbps_raw: u32,
        bandwidth_kbps_filtered: u32,
        health_video: &str,
        health_input: &str,
        health_clipboard: &str,
        health_session: &str,
    ) -> zbus::Result<()>;

    /// Emitted when the server status changes (distinct from property change signal).
    #[zbus(signal)]
    pub async fn server_state_changed(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        old_status: &str,
        new_status: &str,
        message: &str,
    ) -> zbus::Result<()>;

    /// Emitted when a new RDP client connects.
    #[zbus(signal)]
    pub async fn client_connected(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        client_id: &str,
        peer_address: &str,
        timestamp: u64,
    ) -> zbus::Result<()>;

    /// Emitted when an RDP client disconnects.
    #[zbus(signal)]
    pub async fn client_disconnected(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        client_id: &str,
        reason: &str,
        duration_seconds: u64,
    ) -> zbus::Result<()>;

    /// Emitted when configuration is reloaded.
    #[zbus(signal)]
    pub async fn config_reloaded(
        ctxt: &zbus::object_server::SignalEmitter<'_>,
        config_path: &str,
    ) -> zbus::Result<()>;
}

/// Marker trait for the interface
///
/// The zbus `#[interface]` macro generates signal methods that can be called
/// to emit signals. For external signal emission from outside interface methods,
/// use `ObjectServer::with()` to get an `InterfaceRef`.
pub trait ManagerInterface: Send + Sync {}

/// `text` without `[security.credssp_credentials] password`: the stored CredSSP password never
/// leaves the server over D-Bus. Text that doesn't parse is returned whole, since it holds no
/// password the server could use either.
fn without_stored_password(text: &str) -> String {
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
        return text.to_string();
    };
    let removed = doc
        .get_mut("security")
        .and_then(toml_edit::Item::as_table_like_mut)
        .and_then(|security| security.get_mut("credssp_credentials"))
        .and_then(toml_edit::Item::as_table_like_mut)
        .and_then(|credentials| credentials.remove("password"))
        .is_some();
    if removed {
        doc.to_string()
    } else {
        text.to_string()
    }
}

/// `incoming` with the stored CredSSP password from `existing` put back, when `incoming` names
/// credentials but carries no password (as GetConfig gives it).
fn with_stored_password(incoming: &str, existing: &str) -> String {
    let stored = existing
        .parse::<toml_edit::DocumentMut>()
        .ok()
        .and_then(|doc| {
            doc.get("security")?
                .get("credssp_credentials")?
                .get("password")?
                .as_str()
                .map(str::to_string)
        });
    let Some(stored) = stored else {
        return incoming.to_string();
    };
    let Ok(mut doc) = incoming.parse::<toml_edit::DocumentMut>() else {
        return incoming.to_string();
    };
    let Some(credentials) = doc
        .get_mut("security")
        .and_then(toml_edit::Item::as_table_like_mut)
        .and_then(|security| security.get_mut("credssp_credentials"))
        .and_then(toml_edit::Item::as_table_like_mut)
    else {
        return incoming.to_string();
    };
    if credentials.get("password").is_some() {
        return incoming.to_string();
    }
    credentials.insert("password", toml_edit::value(stored));
    doc.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::new_shared_state;

    #[tokio::test]
    async fn test_manager_properties() {
        let state = new_shared_state();
        let manager = RdpServerManager::new(state);

        assert_eq!(manager.version().await, env!("CARGO_PKG_VERSION"));
        assert_eq!(manager.status().await, "stopped");
        assert_eq!(manager.active_connections().await, 0);
    }

    #[tokio::test]
    async fn test_client_management() {
        let state = new_shared_state();
        let manager = RdpServerManager::new(state);

        let client = ClientInfo {
            client_id: "test-1".to_string(),
            peer_address: "192.168.1.100:12345".to_string(),
            username: "user".to_string(),
            connected_at: 1234567890,
        };

        manager.add_client(client).await;
        let connections = manager.connection_list().await;
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].0, "test-1");

        manager.remove_client("test-1").await;
        let connections = manager.connection_list().await;
        assert_eq!(connections.len(), 0);
    }

    #[tokio::test]
    async fn test_capabilities_before_init() {
        let state = new_shared_state();
        let manager = RdpServerManager::new(state);

        // Before Capabilities::initialize(), should return error key
        let caps = manager.get_capabilities().await;
        assert!(caps.contains_key("error"));
    }

    #[tokio::test]
    async fn test_service_registry_before_init() {
        let state = new_shared_state();
        let manager = RdpServerManager::new(state);

        // Before Capabilities::initialize(), should return empty
        let registry = manager.get_service_registry().await;
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn test_reload_config_without_channel() {
        let state = new_shared_state();
        let manager = RdpServerManager::new(state);

        let (success, msg) = manager.request_reload();
        assert!(!success);
        assert!(msg.contains("when the server restarts"), "{msg}");
    }

    #[tokio::test]
    async fn test_reload_config_with_channel() {
        let state = new_shared_state();
        let (manager, mut rx) = RdpServerManager::with_command_channel(state);

        // Nothing reloads a running server, channel or not, so the answer stays honest.
        let (success, msg) = manager.request_reload();
        assert!(!success);
        assert!(msg.contains("when the server restarts"), "{msg}");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_disconnect_with_channel() {
        let state = new_shared_state();
        let (manager, mut rx) = RdpServerManager::with_command_channel(state);

        let client = ClientInfo {
            client_id: "test-1".to_string(),
            peer_address: "192.168.1.100:12345".to_string(),
            username: "user".to_string(),
            connected_at: 1234567890,
        };
        manager.add_client(client).await;

        let result = manager
            .disconnect("test-1".to_string(), "admin request".to_string())
            .await;
        assert!(result);

        // Verify command was sent
        let cmd = rx.try_recv().expect("should have received command");
        assert!(matches!(cmd, ServerCommand::DisconnectClient { .. }));

        // The client stays listed until its connection ends, which the event relay sees.
        assert_eq!(manager.connection_list().await.len(), 1);

        // A client the server doesn't have isn't disconnected.
        assert!(
            !manager
                .disconnect("nobody".to_string(), "admin request".to_string())
                .await
        );
    }
}

#[cfg(test)]
mod secret_tests {
    use super::*;

    const WITH_PASSWORD: &str = "# kept\n[security]\nauth_method = \"none\"\n\n[security.credssp_credentials]\nusername = \"greg\"\npassword = \"s3cret-value\"\n";

    #[test]
    fn get_config_text_never_carries_the_stored_password() {
        let text = without_stored_password(WITH_PASSWORD);
        assert!(!text.contains("s3cret-value"));
        assert!(text.contains("username = \"greg\""));
        assert!(text.contains("# kept"));
        assert_eq!(without_stored_password("[server]\n"), "[server]\n");
    }

    #[test]
    fn a_write_without_the_password_keeps_the_stored_one() {
        let incoming = without_stored_password(WITH_PASSWORD);
        let written = with_stored_password(&incoming, WITH_PASSWORD);
        assert!(written.contains("password = \"s3cret-value\""));
        // A password the caller sets explicitly wins.
        let explicit = WITH_PASSWORD.replace("s3cret-value", "new-one");
        assert!(with_stored_password(&explicit, WITH_PASSWORD).contains("new-one"));
    }

    #[test]
    fn the_credentials_debug_output_hides_the_password() {
        let credentials = crate::config::types::CredsspCredentials {
            username: "greg".to_string(),
            password: "s3cret-value".to_string(),
            domain: None,
        };
        let shown = format!("{credentials:?}");
        assert!(!shown.contains("s3cret-value"), "{shown}");
        assert!(shown.contains("greg"));
    }

    #[tokio::test]
    async fn set_config_refuses_a_configuration_that_does_not_validate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, WITH_PASSWORD).unwrap();
        let state = super::super::new_shared_state();
        state.write().await.config_path = path.display().to_string();
        let manager = RdpServerManager::new(state);
        let (ok, message) = manager
            .write_config("[security]\nsecurity_mode = \"bogus\"\n")
            .await;
        assert!(!ok);
        assert!(message.contains("Invalid configuration"), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WITH_PASSWORD);
    }
}
