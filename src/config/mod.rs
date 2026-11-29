//! Configuration management
//!
//! Handles loading, validation, and merging of configuration from:
//! - TOML files
//! - Environment variables
//! - CLI arguments
#![expect(
    unsafe_code,
    reason = "getuid() for root detection, set_var() for portal env bridge"
)]

use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// Check if running inside a Flatpak sandbox
pub fn is_flatpak() -> bool {
    lamco_encoder_engine::config::is_flatpak()
}

/// Check if running inside a Snap sandbox.
pub fn is_snap() -> bool {
    // Confined snaps export SNAP (the mount point) and SNAP_NAME; requiring
    // both avoids matching an unrelated `SNAP` var in a non-snap environment.
    std::env::var("SNAP").is_ok() && std::env::var("SNAP_NAME").is_ok()
}

/// The account name NLA uses by default in a sandbox: the desktop user's.
fn sandbox_user() -> String {
    ["USER", "LOGNAME"]
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "rdp".to_string())
}

/// Check if running inside any supported application sandbox.
pub fn is_sandboxed() -> bool {
    is_flatpak() || is_snap()
}

pub fn get_cert_config_dir() -> PathBuf {
    // Sandboxes remap XDG paths inside the confinement (Flatpak
    // ~/.var/app/<id>, Snap ~/snap/<name>/current) and the host /etc is not
    // reachable/writable — always stay inside the mapped config dir.
    if is_sandboxed() {
        if let Some(config_dir) = dirs::config_dir() {
            // Flatpak's config dir is already app-scoped; Snap's is shared
            // across the snap, so give the app its own subdirectory there.
            return if is_flatpak() {
                config_dir
            } else {
                config_dir.join("lamco-rdp-server")
            };
        }
        // Should not happen inside a sandbox, but stay contained if it does.
        return PathBuf::from("/app/config");
    }

    // Native: prefer user config if not root, otherwise /etc/.
    let uid = unsafe { libc::getuid() };
    if uid == 0 {
        // Running as root - use system directory
        PathBuf::from("/etc/lamco-rdp-server")
    } else {
        // Running as user - use XDG config
        dirs::config_dir().map_or_else(
            || PathBuf::from("/etc/lamco-rdp-server"),
            |d| d.join("lamco-rdp-server"),
        )
    }
}

/// Tracing filter directives shared by both binaries, with `log_level` from
/// the config or the command line.
///
/// Logging levels by crate:
/// - lamco_* crates: user-controlled via -v flag or config
/// - ironrdp_cliprdr/egfx/dvc/server/rdpsnd/rdpeai: same as lamco (channel
///   troubleshooting; audio format negotiation is only visible here)
/// - ironrdp_acceptor/rdpeudp/rdpemt: same as lamco (the multitransport offer,
///   the UDP transport and its tunnel are only visible here; `ironrdp_rdpeudp`
///   also covers `ironrdp_rdpeudp_tokio`)
/// - ironrdp (main): forced to info (debug logs raw packets - very verbose!)
/// - ashpd: same as lamco for portal debugging
/// - qemu_display: same as lamco for QEMU D-Bus display debugging (lamco-qemu-rdp)
/// - zbus: info level for D-Bus troubleshooting without flooding
/// - zbus::proxy: error; it warns "Failed to populate properties cache" for every
///   portal Request or Session object that has already gone by the time its proxy
///   is built (several per start on KDE and COSMIC). Real D-Bus failures come back
///   to the caller as errors and are reported there.
/// - rustls: error; it warns on every client that sends an IP address as SNI
///   (xfreerdp3 does), which says nothing about this server
/// - Everything else: warn
pub fn log_filter_directives(log_level: &str) -> String {
    format!(
        "lamco={log_level},lamco_portal={log_level},lamco_rdp={log_level},lamco_video={log_level},\
         ironrdp_cliprdr={log_level},ironrdp_egfx={log_level},ironrdp_dvc={log_level},ironrdp_server={log_level},\
         ironrdp_rdpsnd={log_level},ironrdp_rdpeai={log_level},ironrdp_acceptor={log_level},\
         ironrdp_rdpeudp={log_level},ironrdp_rdpemt={log_level},ironrdp=info,xdg_desktop_portal_generic={log_level},ashpd={log_level},\
         qemu_display={log_level},zbus=info,zbus::proxy=error,rustls=error,warn"
    )
}

/// Resolve log directory, enforcing sandbox containment in Flatpak.
///
/// In Flatpak mode the configured log_dir is ignored — logs always go to
/// the sandbox data directory. In native mode the configured path is used,
/// falling back to XDG_DATA_HOME/lamco-rdp-server/logs.
pub fn resolve_log_dir(configured: &Option<PathBuf>) -> PathBuf {
    if is_flatpak() {
        // Sandbox: XDG_DATA_HOME is ~/.var/app/<app-id>/data in Flatpak
        dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("/app/data"))
            .join("logs")
    } else {
        configured.clone().unwrap_or_else(|| {
            dirs::data_dir().map_or_else(
                || PathBuf::from("/tmp/lamco-rdp-server"),
                |d| d.join("lamco-rdp-server/logs"),
            )
        })
    }
}

pub fn default_cert_path() -> PathBuf {
    get_cert_config_dir().join("cert.pem")
}

pub fn default_key_path() -> PathBuf {
    get_cert_config_dir().join("key.pem")
}

pub mod types;

// Use types from types.rs
// Re-export types needed by other modules
use types::{
    AdvancedVideoConfig, CapabilitiesConfig, CaptureProtocolConfig, ClipboardConfig,
    DamageTrackingConfig, DisplayConfig, EgfxConfig, InputConfig, LoggingConfig,
    MultiMonitorConfig, NotificationConfig, PerformanceConfig, SecurityConfig, ServerConfig,
    VideoConfig, VideoPipelineConfig,
};
pub use types::{
    AudioConfig, AudioInputConfig, CursorConfig, CursorPredictorConfig, DEFAULT_PASTED_FILE_HOURS,
    DiagnosticsConfig, GuiStateConfig, HardwareEncodingConfig, MonitorPresentation,
    MonitoringConfig, PastedFileStorage, SecretPortalMode, UdpTransportConfig,
};

/// Current config file version. Bumped when breaking changes require migration.
const CURRENT_CONFIG_VERSION: u32 = 2;

/// Main configuration structure
#[expect(
    clippy::unsafe_derive_deserialize,
    reason = "unsafe in this module (getuid, set_var) is unrelated to deserialized fields"
)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Config file format version (for migration support)
    #[serde(default = "default_config_version")]
    pub config_version: u32,
    /// Server configuration
    #[serde(default)]
    pub server: ServerConfig,
    /// Security configuration
    #[serde(default)]
    pub security: SecurityConfig,
    /// Video configuration
    #[serde(default)]
    pub video: VideoConfig,
    /// Video pipeline configuration
    #[serde(default)]
    pub video_pipeline: VideoPipelineConfig,
    /// Capture protocol configuration (portal-generic strategy)
    #[serde(default)]
    pub capture: CaptureProtocolConfig,
    /// Input configuration
    #[serde(default)]
    pub input: InputConfig,
    /// Clipboard configuration
    #[serde(default)]
    pub clipboard: ClipboardConfig,
    /// Multi-monitor configuration
    #[serde(default)]
    pub multimon: MultiMonitorConfig,
    /// Performance configuration
    #[serde(default)]
    pub performance: PerformanceConfig,
    /// Logging configuration
    #[serde(default)]
    pub logging: LoggingConfig,
    /// EGFX configuration
    #[serde(default)]
    pub egfx: EgfxConfig,
    /// Damage tracking configuration
    #[serde(default)]
    pub damage_tracking: DamageTrackingConfig,
    /// Hardware encoding configuration
    #[serde(default)]
    pub hardware_encoding: HardwareEncodingConfig,
    /// Display control configuration
    #[serde(default)]
    pub display: DisplayConfig,
    /// Advanced video configuration
    #[serde(default)]
    pub advanced_video: AdvancedVideoConfig,
    /// Cursor handling configuration (Premium)
    #[serde(default)]
    pub cursor: CursorConfig,
    /// Audio configuration (RDPSND)
    #[serde(default)]
    pub audio: AudioConfig,
    /// Microphone redirection configuration (MS-RDPEAI/AUDIN)
    #[serde(default)]
    pub audio_input: AudioInputConfig,
    /// Sideband UDP multitransport configuration (MS-RDPEMT/MS-RDPEUDP)
    #[serde(default)]
    pub udp_transport: UdpTransportConfig,
    /// Notification configuration (Flatpak portal notifications)
    #[serde(default)]
    pub notifications: NotificationConfig,
    /// Monitoring and metrics exposure configuration
    #[serde(default)]
    pub monitoring: MonitoringConfig,
    /// GUI state configuration (persisted between sessions)
    /// Optional - not required for server operation
    #[serde(default)]
    pub gui_state: GuiStateConfig,
    /// Encoder diagnostics — H.264 stream dump file and decoder self-test.
    /// Off by default; opt-in when investigating encoder/decoder correctness.
    #[serde(default)]
    pub diagnostics: DiagnosticsConfig,
    /// Automated mitigations for known-risky capability combinations.
    #[serde(default)]
    pub capabilities: CapabilitiesConfig,
}

/// A file without `config_version` predates versioning: treat it as v1 so
/// every migration applies.
fn default_config_version() -> u32 {
    1
}

impl Config {
    /// Load configuration with layered overrides.
    ///
    /// Priority (highest wins):
    /// 1. Environment variables (`LAMCO_` prefix, `__` for nesting)
    /// 2. TOML config file
    /// 3. Compiled-in defaults (via `#[serde(default)]`)
    ///
    /// Environment variable examples:
    /// - `LAMCO_SERVER__LISTEN_ADDR=0.0.0.0:3390` overrides `server.listen_addr`
    /// - `LAMCO_EGFX__ENABLED=false` overrides `egfx.enabled`
    /// - `LAMCO_VIDEO__TARGET_FPS=60` overrides `video.target_fps`
    ///
    /// Only variables with a `__` override settings; single-name ones such as `LAMCO_RDP_PORT`
    /// are read elsewhere. The `[security]` section isn't overridden from the environment:
    /// who may connect is decided in the file.
    pub fn load(path: &str) -> Result<Self> {
        Self::load_with_notes(path).map(|(config, _)| config)
    }

    /// [`Config::load`], plus what the caller should log once logging is up: settings the file
    /// names that the server doesn't have (ignored), and every environment override applied or
    /// refused.
    pub fn load_with_notes(path: &str) -> Result<(Self, Vec<LoadNote>)> {
        let mut notes = Vec::new();
        let mut table = match std::fs::read_to_string(path) {
            Ok(content) => content
                .parse::<toml::Table>()
                .context("Failed to parse config file")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                debug!("Config file not found at {path}, using defaults");
                toml::Table::new()
            }
            Err(e) => return Err(e).context("Failed to read config file"),
        };

        // Snapshot before env overlays so we can fall back if they cause errors
        let base_table = table.clone();

        // Overlay LAMCO_* env vars: LAMCO_SECTION__KEY → table["section"]["key"]
        let mut env_overrides = Vec::new();
        for (key, value) in std::env::vars() {
            let Some(suffix) = key.strip_prefix("LAMCO_") else {
                continue;
            };
            let parts: Vec<String> = suffix.split("__").map(str::to_lowercase).collect();
            if parts.len() < 2 || parts.iter().any(String::is_empty) {
                continue;
            }
            if parts[0] == "security" {
                notes.push(LoadNote::Warning(format!(
                    "{key} ignored: [security] settings come only from the config file"
                )));
                continue;
            }

            let mut current = &mut table;
            for part in &parts[..parts.len() - 1] {
                current = current
                    .entry(part)
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                    .as_table_mut()
                    .with_context(|| format!("Config path conflict for env var {key}"))?;
            }

            // parts is non-empty (guarded above)
            let field = &parts[parts.len() - 1];
            let path_str = if parts.len() > 1 {
                format!("{}.{field}", parts[..parts.len() - 1].join("."))
            } else {
                field.clone()
            };
            notes.push(LoadNote::Info(format!(
                "{key} overrides {path_str} from the environment"
            )));
            current.insert(field.clone(), infer_toml_value(&value));
            env_overrides.push(key.clone());
        }

        // Try deserialization with env overlays applied
        let mut config: Config = match toml::Value::Table(table).try_into() {
            Ok(config) => config,
            Err(e) if env_overrides.is_empty() => {
                return Err(e).context("Failed to deserialize config");
            }
            Err(e) => {
                // Env overrides caused a type mismatch; fall back to file + defaults only
                warn!(
                    "Config env overrides caused deserialization error, ignoring them: {e}. \
                     Set vars: {}",
                    env_overrides.join(", ")
                );
                toml::Value::Table(base_table.clone())
                    .try_into()
                    .context("Failed to deserialize config (without env overrides)")?
            }
        };

        if let Some(note) = config.apply_sandbox_auth_default(&base_table) {
            notes.push(LoadNote::Info(note));
        }

        let unknown = unknown_keys(&base_table, &toml::Table::try_from(&config)?, "");
        if !unknown.is_empty() {
            notes.push(LoadNote::Warning(format!(
                "{path} names settings this server doesn't have, ignored: {}",
                unknown.join(", ")
            )));
        }

        config.migrate();
        config.validate()?;
        Ok((config, notes))
    }

    /// Flatpak and Snap can't use PAM, so there `auth_method = "pam"` signs in with NLA instead:
    /// the desktop user's name, and a password kept in the sandbox's secret store
    /// (`--set-nla-password`, or the GUI's Security tab). That holds wherever the `pam` came from,
    /// the default, a file `--generate-config` wrote or one written by hand, since in a sandbox it
    /// could only refuse. Until a password is stored the server refuses to start, never serving the
    /// desktop without one. An explicit `auth_method = "none"` is left alone. Returns what to log.
    pub fn apply_sandbox_auth_default(&mut self, file: &toml::Table) -> Option<String> {
        self.apply_sandbox_auth_default_in(file, is_flatpak() || is_snap())
    }

    fn apply_sandbox_auth_default_in(
        &mut self,
        file: &toml::Table,
        sandboxed: bool,
    ) -> Option<String> {
        if !sandboxed {
            return None;
        }
        if self.security.auth_method != "pam" {
            return None;
        }
        let from_file = file
            .get("security")
            .and_then(toml::Value::as_table)
            .is_some_and(|s| s.contains_key("auth_method"));
        self.security.auth_method = "none".to_string();
        self.security.security_mode = "hybrid".to_string();
        let credentials =
            self.security
                .credssp_credentials
                .get_or_insert_with(|| types::CredsspCredentials {
                    username: sandbox_user(),
                    password: String::new(),
                    domain: None,
                });
        Some(format!(
            "Clients sign in with NLA as '{}', {}: this sandbox has no PAM. The password is the one \
             stored with --set-nla-password or in the GUI's Security tab",
            credentials.username,
            if from_file {
                "in place of the configuration's auth_method = \"pam\""
            } else {
                "the sandbox's default"
            }
        ))
    }

    /// A commented configuration with every default, for `--generate-config`. A test holds its
    /// values to the defaults in the code.
    pub fn commented_default_toml() -> &'static str {
        include_str!("../../example-config.toml")
    }

    /// Ensure a usable TLS certificate + key exist, self-generating a signed
    /// pair when they are missing.
    ///
    /// Tries the configured paths first, then the sandbox-aware config dir,
    /// adopting whichever location works. A fresh headless install can then
    /// come up without a manual cert step, and it keeps working inside
    /// Flatpak/Snap sandboxes where the configured (often `/etc`) path is not
    /// writable and inside which the GUI's cert generator never runs.
    pub fn ensure_tls_material(&mut self) -> Result<()> {
        use crate::security::certificates::CertificateGenerator;

        if self.security.cert_path.exists() && self.security.key_path.exists() {
            return Ok(());
        }

        // Preference order: the configured location, then the sandbox-aware
        // config dir. Each is attempted independently so an unwritable first
        // choice (e.g. `/etc` as a normal user) falls through to the next.
        let fallback = get_cert_config_dir();
        let candidates = [
            (
                self.security.cert_path.clone(),
                self.security.key_path.clone(),
            ),
            (fallback.join("cert.pem"), fallback.join("key.pem")),
        ];

        let cn = std::env::var("HOSTNAME")
            .ok()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "lamco-rdp-server".to_string());

        let mut last_err = None;
        for (cert_path, key_path) in candidates {
            // Adopt an already-complete pair rather than overwriting it.
            if cert_path.exists() && key_path.exists() {
                self.security.cert_path = cert_path;
                self.security.key_path = key_path;
                return Ok(());
            }
            match CertificateGenerator::generate_and_save(&cn, 365, &cert_path, &key_path) {
                Ok(()) => {
                    info!(
                        "Generated self-signed TLS certificate at {}",
                        cert_path.display()
                    );
                    self.security.cert_path = cert_path;
                    self.security.key_path = key_path;
                    return Ok(());
                }
                Err(e) => {
                    // A user-session service normally can't write the system location
                    // and falls through to a user one, so this is only worth a warning
                    // if no location works; the caller reports that error.
                    debug!(
                        "Could not create TLS certificate at {}: {e:#}; trying next location",
                        cert_path.display()
                    );
                    last_err = Some(e);
                }
            }
        }

        Err(last_err
            .unwrap_or_else(|| anyhow::anyhow!("no writable TLS certificate location available")))
    }

    /// Apply any necessary migrations for older config versions.
    pub fn migrate(&mut self) {
        // v0 (implicit): enable_nla field used instead of security_mode
        if self.security.enable_nla && self.security.security_mode == "auto" {
            self.security.security_mode = "hybrid".to_string();
        }

        // v1 -> v2: damage_tracking.method was never read, and the
        // server always ran what is now "hybrid". "diff" was the old default,
        // which the GUI wrote into every file it saved; it now means
        // pixel-diff only, so carry it over as the behaviour it had.
        if self.config_version < 2 && self.damage_tracking.method == "diff" {
            self.damage_tracking.method = "hybrid".to_string();
        }

        self.config_version = CURRENT_CONFIG_VERSION;
    }

    /// Create default configuration
    pub fn default_config() -> Result<Self> {
        Ok(Config::default())
    }

    /// Generate a commented TOML config file with all defaults.
    pub fn generate_default_toml() -> Result<String> {
        let config = Config::default();
        toml::to_string_pretty(&config).context("Failed to serialize default config")
    }

    /// Check if TLS certificates are configured and exist
    ///
    /// Returns `Ok(true)` if both cert and key exist,
    /// `Ok(false)` if they don't exist (need to be generated),
    /// `Err` if there's a more complex issue.
    pub fn check_certificates(&self) -> Result<bool> {
        let cert_exists = self.security.cert_path.exists();
        let key_exists = self.security.key_path.exists();

        match (cert_exists, key_exists) {
            (true, true) => Ok(true),
            // Neither is at the configured place. The server then takes a complete pair from its
            // own directory (`ensure_tls_material`), as it does for a config that names /etc, which
            // a user can't write; only when that's missing too is one to be generated.
            (false, false) => {
                let fallback = get_cert_config_dir();
                Ok(fallback.join("cert.pem").exists() && fallback.join("key.pem").exists())
            }
            (true, false) => {
                anyhow::bail!(
                    "Certificate exists but private key is missing: {}",
                    self.security.key_path.display()
                )
            }
            (false, true) => {
                anyhow::bail!(
                    "Private key exists but certificate is missing: {}",
                    self.security.cert_path.display()
                )
            }
        }
    }

    /// Validate configuration
    pub fn validate(&self) -> Result<()> {
        self.server
            .listen_addr
            .parse::<SocketAddr>()
            .context("Invalid listen address")?;

        // Certificate material is ensured (and self-generated if missing) by
        // `ensure_tls_material`, called from startup after logging is up — so
        // validation no longer fails here on a not-yet-generated cert.

        match self.server.desktop_session.as_str() {
            "at-start" | "on-connect" => {}
            other => anyhow::bail!(
                "Invalid server.desktop_session: {other} (expected at-start or on-connect)"
            ),
        }

        match self.security.auth_method.as_str() {
            "none" | "pam" => {}
            _ => anyhow::bail!(
                "Invalid auth_method: {} (expected none or pam)",
                self.security.auth_method
            ),
        }

        match self.security.security_mode.as_str() {
            "tls" | "hybrid" | "auto" | "rdp" | "none" => {}
            _ => anyhow::bail!(
                "Invalid security mode: {} (expected tls, hybrid, auto, or rdp)",
                self.security.security_mode
            ),
        }

        // PAM requires TLS-only mode. CredSSP/Hybrid uses NTLM challenge-response
        // which requires the server to already know the password — incompatible with
        // PAM's validate-on-receipt model. Same approach as xrdp. "auto" is accepted
        // because it never resolves to hybrid under PAM.
        if self.security.auth_method == "pam"
            && !matches!(self.security.security_mode.as_str(), "tls" | "auto")
        {
            anyhow::bail!(
                "auth_method=pam requires security_mode=tls or auto (CredSSP/Hybrid is \
                 incompatible with PAM authentication)"
            );
        }

        match self.video.cursor_mode.as_str() {
            "embedded" | "metadata" | "hidden" => {}
            _ => anyhow::bail!("Invalid cursor mode: {}", self.video.cursor_mode),
        }

        match self.cursor.mode.as_str() {
            "metadata" | "painted" | "hidden" | "predictive" => {}
            _ => anyhow::bail!("Invalid cursor strategy mode: {}", self.cursor.mode),
        }

        if let Some(conflict) = self.cursor_mode_conflict() {
            warn!("{conflict}");
        }

        match self.egfx.zgfx_compression.as_str() {
            "never" | "auto" | "always" => {}
            _ => anyhow::bail!(
                "Invalid ZGFX compression mode: {}",
                self.egfx.zgfx_compression
            ),
        }

        match self.egfx.codec.as_str() {
            "avc420" | "avc444" | "auto" => {}
            _ => anyhow::bail!("Invalid EGFX codec: {}", self.egfx.codec),
        }

        if crate::egfx::H264ContentMode::from_config(&self.egfx.h264_content_mode).is_none() {
            anyhow::bail!(
                "Invalid egfx.h264_content_mode: {} (expected screen or camera)",
                self.egfx.h264_content_mode
            );
        }

        if crate::performance::CongestionSignal::from_config(
            &self.egfx.encoding_adaptation.congestion_signal,
        )
        .is_none()
        {
            anyhow::bail!(
                "Invalid egfx.encoding_adaptation.congestion_signal: {} (expected {})",
                self.egfx.encoding_adaptation.congestion_signal,
                crate::performance::CongestionSignal::CONFIG_VALUES.join(" or ")
            );
        }

        match self.damage_tracking.method.as_str() {
            "pipewire" | "diff" | "hybrid" => {}
            _ => anyhow::bail!(
                "Invalid damage tracking method: {}",
                self.damage_tracking.method
            ),
        }

        match self.hardware_encoding.quality_preset.as_str() {
            "speed" | "balanced" | "quality" => {}
            _ => anyhow::bail!(
                "Invalid quality preset: {}",
                self.hardware_encoding.quality_preset
            ),
        }

        self.egfx
            .multicodec
            .validate()
            .map_err(|e| anyhow::anyhow!(e))?;
        self.egfx
            .encoding_adaptation
            .validate()
            .map_err(|e| anyhow::anyhow!(e))?;

        if self.egfx.qp_min > self.egfx.qp_max {
            anyhow::bail!(
                "qp_min ({}) cannot be greater than qp_max ({})",
                self.egfx.qp_min,
                self.egfx.qp_max
            );
        }

        if self.egfx.qp_default < self.egfx.qp_min || self.egfx.qp_default > self.egfx.qp_max {
            anyhow::bail!(
                "qp_default ({}) must be between qp_min ({}) and qp_max ({})",
                self.egfx.qp_default,
                self.egfx.qp_min,
                self.egfx.qp_max
            );
        }

        Ok(())
    }

    /// Export protocol preferences as environment variables.
    ///
    /// The portal-generic library reads `XDP_GENERIC_*` env vars for protocol
    /// selection. This bridges config.toml values into that env-var interface,
    /// but only if the user hasn't already set an env override (env wins).
    /// `video.cursor_mode` is how the cursor is captured and `cursor.mode`
    /// how it is sent to the client; some pairs leave the client without a
    /// usable pointer.
    pub fn cursor_mode_conflict(&self) -> Option<String> {
        let sent = self.cursor.mode.as_str();
        match (self.video.cursor_mode.as_str(), sent) {
            ("embedded", "metadata" | "predictive") => Some(format!(
                "Cursor captured as embedded but sent as {sent}: the pointer is already drawn \
                 into the picture and no cursor shape reaches the server, so the client shows \
                 a default or doubled pointer. Capture as metadata, or send as hidden."
            )),
            ("hidden", "metadata" | "predictive") => Some(format!(
                "Cursor captured as hidden but sent as {sent}: nothing is captured, so the \
                 client gets no pointer. Capture as metadata."
            )),
            _ => None,
        }
    }

    pub fn export_protocol_env_vars(&self) {
        // SAFETY: called from main() before tokio runtime starts, single-threaded
        unsafe {
            // Capture protocol
            if std::env::var("XDP_GENERIC_CAPTURE_PROTOCOL").is_err()
                && self.capture.protocol != "auto"
            {
                std::env::set_var("XDP_GENERIC_CAPTURE_PROTOCOL", &self.capture.protocol);
            }
            if std::env::var("XDP_GENERIC_CAPTURE_NO_FALLBACK").is_err()
                && !self.capture.allow_fallback
            {
                std::env::set_var("XDP_GENERIC_CAPTURE_NO_FALLBACK", "1");
            }
            if std::env::var("XDP_GENERIC_CAPTURE_TIMEOUT_MS").is_err()
                && self.capture.handshake_timeout_ms != 5000
            {
                std::env::set_var(
                    "XDP_GENERIC_CAPTURE_TIMEOUT_MS",
                    self.capture.handshake_timeout_ms.to_string(),
                );
            }

            // Clipboard protocol
            if std::env::var("XDP_GENERIC_CLIPBOARD_PROTOCOL").is_err()
                && self.clipboard.protocol != "auto"
            {
                std::env::set_var("XDP_GENERIC_CLIPBOARD_PROTOCOL", &self.clipboard.protocol);
            }
            if std::env::var("XDP_GENERIC_CLIPBOARD_NO_FALLBACK").is_err()
                && !self.clipboard.allow_fallback
            {
                std::env::set_var("XDP_GENERIC_CLIPBOARD_NO_FALLBACK", "1");
            }
        }
    }

    /// Override config with CLI arguments. Only touches `server.listen_addr`
    /// fields the caller actually passed — `None` must leave the value loaded
    /// from `config.toml` untouched, since callers such as the GUI rely on
    /// the file being authoritative when they don't pass `--listen`/`--port`.
    pub fn with_overrides(mut self, listen: Option<String>, port: Option<u16>) -> Self {
        match (listen, port) {
            (Some(host), Some(port)) => {
                self.server.listen_addr = format!("{host}:{port}");
            }
            (Some(host), None) => {
                let existing_port = self
                    .server
                    .listen_addr
                    .parse::<SocketAddr>()
                    .map_or(3389, |addr| addr.port());
                self.server.listen_addr = format!("{host}:{existing_port}");
            }
            (None, Some(port)) => {
                if let Ok(mut addr) = self.server.listen_addr.parse::<SocketAddr>() {
                    addr.set_port(port);
                    self.server.listen_addr = addr.to_string();
                }
            }
            (None, None) => {}
        }

        self
    }
}

/// Something [`Config::load_with_notes`] has to say once logging is up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadNote {
    Info(String),
    Warning(String),
}

/// Keys of `file` that `known` (the loaded configuration, serialized back) doesn't have: settings
/// the server ignored. Arrays aren't looked into.
fn unknown_keys(file: &toml::Table, known: &toml::Table, prefix: &str) -> Vec<String> {
    let mut unknown = Vec::new();
    for (key, value) in file {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match (value, known.get(key)) {
            (_, None) => unknown.push(path),
            (toml::Value::Table(inner), Some(toml::Value::Table(known_inner))) => {
                unknown.extend(unknown_keys(inner, known_inner, &path));
            }
            _ => {}
        }
    }
    unknown
}

impl Default for Config {
    fn default() -> Self {
        Self {
            config_version: CURRENT_CONFIG_VERSION,
            server: ServerConfig::default(),
            security: SecurityConfig::default(),
            video: VideoConfig::default(),
            video_pipeline: VideoPipelineConfig::default(),
            capture: CaptureProtocolConfig::default(),
            input: InputConfig::default(),
            clipboard: ClipboardConfig::default(),
            multimon: MultiMonitorConfig::default(),
            performance: PerformanceConfig::default(),
            logging: LoggingConfig::default(),
            egfx: EgfxConfig::default(),
            damage_tracking: DamageTrackingConfig::default(),
            hardware_encoding: HardwareEncodingConfig::default(),
            display: DisplayConfig::default(),
            advanced_video: AdvancedVideoConfig::default(),
            cursor: CursorConfig::default(),
            audio: AudioConfig::default(),
            audio_input: AudioInputConfig::default(),
            udp_transport: UdpTransportConfig::default(),
            notifications: NotificationConfig::default(),
            monitoring: MonitoringConfig::default(),
            gui_state: GuiStateConfig::default(),
            diagnostics: DiagnosticsConfig::default(),
            capabilities: CapabilitiesConfig::default(),
        }
    }
}

/// Infer a TOML value type from an environment variable string.
///
/// Tries bool → integer → float → string, matching the coercion
/// order that layered config libraries use.
fn infer_toml_value(s: &str) -> toml::Value {
    if let Ok(b) = s.parse::<bool>() {
        return toml::Value::Boolean(b);
    }
    if let Ok(i) = s.parse::<i64>() {
        return toml::Value::Integer(i);
    }
    if let Ok(f) = s.parse::<f64>() {
        return toml::Value::Float(f);
    }
    toml::Value::String(s.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_sandbox_without_auth_settings_signs_in_with_nla() {
        let mut config = super::Config::default();
        let note = config.apply_sandbox_auth_default_in(&toml::Table::new(), true);
        assert!(note.is_some());
        assert_eq!(config.security.auth_method, "none");
        assert_eq!(config.security.security_mode, "hybrid");
        let creds = config
            .security
            .credssp_credentials
            .expect("a username is set");
        assert!(!creds.username.is_empty());
        assert!(
            creds.password.is_empty(),
            "the password stays in the secret store"
        );
    }

    #[test]
    fn pam_from_any_source_becomes_nla_in_a_sandbox() {
        // The generated config names auth_method = "pam" and security_mode = "auto" itself.
        let generated: toml::Table = super::Config::commented_default_toml().parse().unwrap();
        let mut config: super::Config = toml::Value::Table(generated.clone()).try_into().unwrap();
        let note = config
            .apply_sandbox_auth_default_in(&generated, true)
            .expect("a note");
        assert!(note.contains("in place of"), "{note}");
        assert_eq!(config.security.auth_method, "none");
        assert_eq!(config.security.security_mode, "hybrid");

        let file: toml::Table = "[security]\nauth_method = \"pam\"\nsecurity_mode = \"tls\"\n"
            .parse()
            .unwrap();
        let mut config: super::Config = toml::Value::Table(file.clone()).try_into().unwrap();
        assert!(config.apply_sandbox_auth_default_in(&file, true).is_some());
        assert_eq!(config.security.security_mode, "hybrid");
    }

    #[test]
    fn an_explicit_none_and_native_installs_are_left_alone() {
        let file: toml::Table = "[security]\nauth_method = \"none\"\n".parse().unwrap();
        let mut config: super::Config = toml::Value::Table(file.clone()).try_into().unwrap();
        assert_eq!(config.apply_sandbox_auth_default_in(&file, true), None);
        assert_eq!(config.security.auth_method, "none");

        let mut config = super::Config::default();
        assert_eq!(
            config.apply_sandbox_auth_default_in(&toml::Table::new(), false),
            None
        );
        assert_eq!(config.security.auth_method, "pam");
    }

    #[test]
    fn settings_the_server_does_not_have_are_named() {
        let file: toml::Table = r#"
            config_version = 2
            colour = "blue"
            [server]
            listen_addr = "0.0.0.0:3389"
            max_conections = 3
            [clipboard.extra]
            x = 1
        "#
        .parse()
        .unwrap();
        let config: super::Config = toml::Value::Table(file.clone()).try_into().unwrap();
        let known = toml::Table::try_from(&config).unwrap();
        let mut unknown = super::unknown_keys(&file, &known, "");
        unknown.sort();
        assert_eq!(
            unknown,
            vec!["clipboard.extra", "colour", "server.max_conections"]
        );
    }

    #[test]
    fn the_example_config_names_nothing_unknown() {
        let file: toml::Table = super::Config::commented_default_toml().parse().unwrap();
        let config: super::Config = toml::Value::Table(file.clone()).try_into().unwrap();
        let known = toml::Table::try_from(&config).unwrap();
        assert_eq!(super::unknown_keys(&file, &known, ""), Vec::<String>::new());
    }

    use super::*;

    #[test]
    fn log_filter_directives_parse_at_every_level() {
        for level in ["trace", "debug", "info", "warn", "error"] {
            let directives = log_filter_directives(level);
            assert!(
                !directives.contains(' '),
                "stray whitespace in {directives:?}"
            );
            assert!(
                tracing_subscriber::EnvFilter::try_new(&directives).is_ok(),
                "invalid filter {directives:?}"
            );
        }
    }

    #[test]
    fn test_default_config() {
        let config = Config::default_config().unwrap();
        assert_eq!(config.server.listen_addr, "[::]:3389");
        assert!(config.server.use_portals);
        assert_eq!(config.video.target_fps, 30);
    }

    #[test]
    fn default_config_validates_with_pam_auth() {
        let config = Config::default_config().unwrap();
        assert_eq!(config.security.auth_method, "pam");
        assert_eq!(config.security.security_mode, "auto");
        config
            .validate()
            .expect("the shipped defaults must validate");
    }

    #[test]
    fn the_desktop_session_is_asked_for_at_start_or_on_connect() {
        let mut config = Config::default_config().unwrap();
        assert_eq!(config.server.desktop_session, "at-start");
        config.server.desktop_session = "on-connect".to_string();
        config
            .validate()
            .expect("on-connect is a desktop_session value");
        config.server.desktop_session = "later".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn pam_is_rejected_with_hybrid_security() {
        let mut config = Config::default_config().unwrap();
        config.security.security_mode = "hybrid".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_config_validation_invalid_address() {
        let mut config = Config::default_config().unwrap();
        config.server.listen_addr = "invalid".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_config_validation_invalid_cursor_mode() {
        let mut config = Config::default_config().unwrap();
        config.video.cursor_mode = "invalid_mode".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn v1_files_carry_diff_over_as_hybrid_but_v2_keeps_it() {
        let mut v1: Config =
            toml::from_str("config_version = 1\n[damage_tracking]\nmethod = \"diff\"\n").unwrap();
        v1.migrate();
        assert_eq!(v1.damage_tracking.method, "hybrid");
        assert_eq!(v1.config_version, CURRENT_CONFIG_VERSION);

        let mut unversioned: Config =
            toml::from_str("[damage_tracking]\nmethod = \"diff\"\n").unwrap();
        unversioned.migrate();
        assert_eq!(unversioned.damage_tracking.method, "hybrid");

        let mut v2: Config =
            toml::from_str("config_version = 2\n[damage_tracking]\nmethod = \"diff\"\n").unwrap();
        v2.migrate();
        assert_eq!(v2.damage_tracking.method, "diff");
    }

    #[test]
    fn cursor_capture_and_send_modes_that_cannot_work_are_flagged() {
        let mut config = Config::default_config().unwrap();
        assert!(config.cursor_mode_conflict().is_none());
        config.video.cursor_mode = "embedded".to_string();
        assert!(config.cursor_mode_conflict().is_some());
        config.cursor.mode = "hidden".to_string();
        assert!(config.cursor_mode_conflict().is_none());
        config.video.cursor_mode = "hidden".to_string();
        config.cursor.mode = "metadata".to_string();
        assert!(config.cursor_mode_conflict().is_some());
        // Painted decides the capture itself, whatever video.cursor_mode says.
        config.cursor.mode = "painted".to_string();
        assert!(config.cursor_mode_conflict().is_none());
    }

    #[test]
    fn test_infer_toml_value_bool() {
        assert_eq!(infer_toml_value("true"), toml::Value::Boolean(true));
        assert_eq!(infer_toml_value("false"), toml::Value::Boolean(false));
    }

    #[test]
    fn test_infer_toml_value_integer() {
        assert_eq!(infer_toml_value("42"), toml::Value::Integer(42));
        assert_eq!(infer_toml_value("0"), toml::Value::Integer(0));
        assert_eq!(infer_toml_value("-1"), toml::Value::Integer(-1));
    }

    #[test]
    fn test_infer_toml_value_float() {
        assert_eq!(infer_toml_value("3.14"), toml::Value::Float(3.14));
    }

    #[test]
    fn test_infer_toml_value_string() {
        assert_eq!(
            infer_toml_value("hello"),
            toml::Value::String("hello".into())
        );
        assert_eq!(
            infer_toml_value("0.0.0.0:3389"),
            toml::Value::String("0.0.0.0:3389".into())
        );
    }

    #[test]
    fn test_infer_toml_value_ordering() {
        // "0" parses as integer, not bool or string
        assert_eq!(infer_toml_value("0"), toml::Value::Integer(0));
        // "1" parses as integer, not bool
        assert_eq!(infer_toml_value("1"), toml::Value::Integer(1));
        // "1.0" parses as float, not string
        assert_eq!(infer_toml_value("1.0"), toml::Value::Float(1.0));
        // IP:port stays string (colon prevents numeric parse)
        assert!(matches!(
            infer_toml_value("127.0.0.1:3389"),
            toml::Value::String(_)
        ));
    }

    /// Paths whose default is computed from the runtime environment
    /// (`dirs::config_dir()`) rather than a fixed literal, so the example
    /// file's illustrative value is expected to differ from `Config::default()`.
    const EXAMPLE_CONFIG_EXPECTED_DIVERGENCE: &[&str] =
        &["security.cert_path", "security.key_path"];

    /// Recursively assert that every key example-config.toml actually sets
    /// (comments and omitted keys aren't part of the parsed table, so this
    /// only checks what's genuinely active) exists in the current schema's
    /// defaults and matches, unless explicitly allowlisted above. Catches
    /// both stale values (schema default changed, example wasn't updated)
    /// and stale keys (field renamed/removed, example still has the old name).
    fn assert_table_matches_defaults(path: &str, example: &toml::Table, defaults: &toml::Table) {
        for (key, example_value) in example {
            let full_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };

            let Some(default_value) = defaults.get(key) else {
                panic!(
                    "example-config.toml sets `{full_path}` but it doesn't exist in the \
                     current Config schema — field renamed or removed upstream, example \
                     needs updating"
                );
            };

            match (example_value, default_value) {
                (toml::Value::Table(ex_sub), toml::Value::Table(def_sub)) => {
                    assert_table_matches_defaults(&full_path, ex_sub, def_sub);
                }
                _ if EXAMPLE_CONFIG_EXPECTED_DIVERGENCE.contains(&full_path.as_str()) => {}
                _ => {
                    assert_eq!(
                        example_value, default_value,
                        "example-config.toml's `{full_path}` = {example_value} has drifted \
                         from the current default {default_value} — update the example (or \
                         add `{full_path}` to EXAMPLE_CONFIG_EXPECTED_DIVERGENCE if the \
                         divergence is intentional)"
                    );
                }
            }
        }
    }

    /// Every key under `[section]` headers in example-config.toml, active or
    /// commented out (`# key = value` documents an optional setting).
    fn documented_keys(example_toml: &str) -> std::collections::HashSet<String> {
        let mut keys = std::collections::HashSet::new();
        let mut section = String::new();
        for line in example_toml.lines() {
            let line = line.trim().trim_start_matches('#').trim();
            if let Some(header) = line.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
                if !header.contains(' ') {
                    section = header.to_string();
                }
                continue;
            }
            let Some((key, _)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            keys.insert(if section.is_empty() {
                key.to_string()
            } else {
                format!("{section}.{key}")
            });
        }
        keys
    }

    fn missing_from_example(
        path: &str,
        defaults: &toml::Table,
        documented: &std::collections::HashSet<String>,
        missing: &mut Vec<String>,
    ) {
        for (key, value) in defaults {
            let full_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            match value {
                toml::Value::Table(sub) => {
                    missing_from_example(&full_path, sub, documented, missing);
                }
                _ if documented.contains(&full_path) => {}
                _ => missing.push(full_path),
            }
        }
    }

    /// Settings added to the schema must reach example-config.toml in the
    /// same change, active or as a commented example.
    #[test]
    fn example_config_documents_every_setting() {
        let example_toml = include_str!("../../example-config.toml");
        let documented = documented_keys(example_toml);
        let defaults: toml::Table = toml::to_string(&Config::default())
            .expect("Config::default() must serialize")
            .parse()
            .expect("serialized Config::default() must be valid TOML");
        let mut missing = Vec::new();
        missing_from_example("", &defaults, &documented, &mut missing);
        assert!(
            missing.is_empty(),
            "example-config.toml does not mention these settings: {missing:#?}"
        );
    }

    /// A section that sets only some of its keys loads with defaults for the
    /// rest (TOML file -> env overrides -> serde defaults).
    #[test]
    fn partial_sections_fall_back_to_defaults() {
        let config: Config = toml::from_str(
            "[egfx]\nh264_bitrate = 8000\n\n[server]\nmax_connections = 2\n\n[audio]\nenabled = false\n",
        )
        .expect("partial sections must deserialize");
        let defaults = Config::default();
        assert_eq!(config.egfx.h264_bitrate, 8000);
        assert_eq!(config.egfx.codec, defaults.egfx.codec);
        assert_eq!(config.server.max_connections, 2);
        assert_eq!(config.server.listen_addr, defaults.server.listen_addr);
        assert!(!config.audio.enabled);
        assert_eq!(config.audio.sample_rate, defaults.audio.sample_rate);
    }

    #[test]
    fn example_config_matches_current_schema() {
        let example_toml = include_str!("../../example-config.toml");

        let example: toml::Table = example_toml
            .parse()
            .expect("example-config.toml must be valid TOML");

        let parsed: Config = toml::from_str(example_toml)
            .expect("example-config.toml must deserialize against the current Config schema");
        parsed
            .validate()
            .expect("example-config.toml must pass Config::validate()");

        let defaults_toml =
            toml::to_string(&Config::default()).expect("Config::default() must serialize");
        let defaults: toml::Table = defaults_toml
            .parse()
            .expect("serialized Config::default() must be valid TOML");

        assert_table_matches_defaults("", &example, &defaults);
    }
}
