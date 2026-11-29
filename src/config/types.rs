//! Configuration type definitions

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Server configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address to listen on (e.g., "0.0.0.0:3389")
    pub listen_addr: String,

    /// Not used: the server serves one session at a time and this is only
    /// logged at startup. A connection that arrives mid-session takes over
    /// (without authentication, or once it passes NLA) or is refused (PAM),
    /// according to `connection_policy` in `server/mod.rs`.
    pub max_connections: usize,

    /// Session timeout in seconds (0 = no timeout)
    pub session_timeout: u64,

    /// Use XDG Desktop Portals for screen capture
    pub use_portals: bool,

    /// View-only mode: video streaming without input injection or clipboard.
    /// When true, forces ScreenCast-only strategy regardless of available capabilities.
    /// RDP clients can see the desktop but cannot control it.
    #[serde(default)]
    pub view_only: bool,

    /// When the server asks the desktop for its session: "at-start" (the default) asks as soon as
    /// the server starts, so the one permission dialog appears while someone who started it is
    /// likely at the screen; "on-connect" waits for the first client that has signed in, so
    /// nothing is asked for or shared before anyone has connected. Once asked for, the session
    /// stays for later connections, as in "at-start", unless `release_when_idle` is on. Either
    /// way the server listens from the start, and a client sees a notice until the desktop is
    /// there.
    #[serde(default = "default_desktop_session")]
    pub desktop_session: String,

    /// Where the desktop offers a way in that raises no permission dialog, take it over the
    /// portal's. Only COSMIC offers both: Its RemoteDesktop portal asks at the first start (and
    /// again when it can't restore the grant), while the generic route (screen capture, virtual
    /// keyboard, and a pointer through /dev/uinput) never asks. The cost is access to
    /// /dev/uinput, a pointer that COSMIC maps to the focused output on a desktop with several,
    /// and the clipboard through data-control rather than the portal. Off by default.
    #[serde(default)]
    pub prefer_no_dialog: bool,

    /// With `desktop_session = "on-connect"`: Let the desktop session go once no client has been
    /// connected for a minute, so the desktop shows no sharing indicator while nobody's
    /// connected, and ask again when the next client has signed in. With a remembered
    /// permission that's silent, but each reconnect after that minute waits for a new session,
    /// and a desktop that no longer takes the remembered permission asks on its own screen. Off
    /// by default: An RDP server keeps the session between connections, so a client that
    /// reconnects finds the desktop at once. Has no effect in "at-start" mode, or on GNOME's
    /// direct route, which is opened per connection anyway.
    #[serde(default)]
    pub release_when_idle: bool,

    /// When a client signs in while the desktop is locked, unlock it. GNOME closes the remote
    /// desktop as the screen locks and allows none until it's unlocked, so without this a lock,
    /// including the idle lock after the last client has left, ends remote access until someone
    /// unlocks it at the computer. Acts only when clients sign in (PAM or an NLA password), never
    /// with no sign-in, and only at a sign-in: A client that was connected when the screen locked
    /// is asked to reconnect and sign in, so a lock made at the computer isn't undone behind the
    /// back of whoever made it. After "Switch user" the sign-in also switches the seat back to the
    /// desktop's session, but only from a login screen, never from another person's session. On
    /// by default.
    #[serde(default = "default_true")]
    pub unlock_on_sign_in: bool,

    /// Per-transport configuration. Back-compat: if absent, a default-enabled
    /// TCP transport is synthesized from `listen_addr`. See
    /// `crate::transport::TransportsConfig`.
    #[serde(default)]
    pub transports: crate::transport::TransportsConfig,
}

fn default_desktop_session() -> String {
    "at-start".to_string()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "[::]:3389".to_string(),
            max_connections: 10,
            session_timeout: 0,
            use_portals: true,
            view_only: false,
            desktop_session: default_desktop_session(),
            prefer_no_dialog: false,
            release_when_idle: false,
            unlock_on_sign_in: true,
            transports: crate::transport::TransportsConfig::default(),
        }
    }
}

/// Security and authentication configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    /// Path to TLS certificate file
    pub cert_path: PathBuf,

    /// Path to TLS private key file
    pub key_path: PathBuf,

    /// Legacy field: kept for backward compatibility with old configs.
    /// Migrated to security_mode on load (enable_nla=true -> security_mode="hybrid").
    #[serde(default)]
    pub enable_nla: bool,

    /// Security mode: "tls", "hybrid", "auto", "rdp"
    /// - "tls": TLS-only (standard SSL security)
    /// - "hybrid": NLA/CredSSP (Network Level Authentication)
    /// - "auto": hybrid when credssp_credentials are configured (and auth is
    ///   not PAM), tls otherwise
    /// - "rdp" (alias "none"): Standard RDP Security — no TLS, no encryption.
    ///   Required by Hyper-V Enhanced Session Mode (VMConnect speaks plaintext
    ///   RDP). Only safe over hypervisor-isolated transports (vsock) or loopback.
    #[serde(default = "default_security_mode")]
    pub security_mode: String,

    /// Authentication method ("pam", "none")
    pub auth_method: String,

    /// Require TLS 1.3 or higher
    pub require_tls_13: bool,

    /// CredSSP credentials, pre-set for the NTLM challenge-response.
    ///
    /// IronRDP's acceptor requires a known username/password to drive the
    /// CredSSP NTLM exchange (the server must compute the challenge against
    /// the password). Set this when running security_mode="hybrid" without
    /// PAM. Leave None for tls-only operation.
    #[serde(default)]
    pub credssp_credentials: Option<CredsspCredentials>,

    /// Whether the Flatpak asks the Secret portal for the key its restore tokens are
    /// encrypted with. See [`SecretPortalMode`].
    #[serde(default)]
    pub secret_portal: SecretPortalMode,
}

/// How the Flatpak uses the Secret portal, which hands out a per-app secret the desktop's
/// keyring (GNOME Keyring, KDE Wallet) holds. A locked keyring answers only after the user
/// unlocks it in a dialog, which an unattended start can't wait for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretPortalMode {
    /// Ask, and wait up to 5 s at startup. If the keyring hasn't answered by then, start
    /// with the machine key and switch to the portal's key when the keyring is unlocked.
    #[default]
    Auto,
    /// Ask, and wait at startup until the keyring answers.
    Always,
    /// Don't ask: no unlock dialog, and tokens use the machine key.
    Never,
}

/// Pre-loaded credentials used by IronRDP's CredSSP/NTLM acceptor.
///
/// The password belongs in the secret store (`--set-nla-password`); an empty
/// `password` here means "read it from there". A password written here still
/// works but the server warns that it is stored in plain text.
#[derive(Clone, Serialize, Deserialize)]
pub struct CredsspCredentials {
    pub username: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    #[serde(default)]
    pub domain: Option<String>,
}

/// Never prints the password: the configuration is logged with `{:?}` at debug level.
impl std::fmt::Debug for CredsspCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredsspCredentials")
            .field("username", &self.username)
            .field(
                "password",
                &if self.password.is_empty() {
                    ""
                } else {
                    "(set, not shown)"
                },
            )
            .field("domain", &self.domain)
            .finish()
    }
}

fn default_security_mode() -> String {
    "auto".to_string()
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            cert_path: super::default_cert_path(),
            key_path: super::default_key_path(),
            enable_nla: false,
            security_mode: "auto".to_string(),
            auth_method: "pam".to_string(),
            require_tls_13: false,
            credssp_credentials: None,
            secret_portal: SecretPortalMode::Auto,
        }
    }
}

/// Video encoding configuration
///
/// Note: Encoder selection and bitrate are configured in their respective sections:
/// - Hardware encoding: `hardware_encoding.*`
/// - Bitrate: `egfx.h264_bitrate`
/// - Damage tracking: `damage_tracking.*`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoConfig {
    /// Target frames per second
    pub target_fps: u32,

    /// Cursor rendering mode ("embedded", "metadata", "hidden")
    pub cursor_mode: String,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            target_fps: 30,
            cursor_mode: "metadata".to_string(),
        }
    }
}

/// Capture protocol configuration
///
/// Controls which Wayland capture protocol is used by the portal-generic strategy.
/// These settings are only relevant when the portal-generic strategy is active
/// (i.e., direct Wayland compositor access, not Portal-based capture).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureProtocolConfig {
    /// Capture protocol preference: "auto", "ext", "wlr"
    /// - "auto": Auto-detect best available (ext preferred, wlr fallback)
    /// - "ext": Prefer ext-image-copy-capture-v1 (staging standard)
    /// - "wlr": Prefer wlr-screencopy-unstable-v1 (wlroots)
    #[serde(default = "default_protocol_auto")]
    pub protocol: String,

    /// Allow fallback to alternative capture protocol if preferred is unavailable
    #[serde(default = "default_true")]
    pub allow_fallback: bool,

    /// Ext-capture handshake timeout in milliseconds
    /// How long to wait for the compositor to deliver constraint events after
    /// requesting an ext-image-copy-capture session. If the compositor advertises
    /// the protocol but doesn't respond, the capture will time out.
    /// Set to 0 to disable the timeout.
    #[serde(default = "default_handshake_timeout")]
    pub handshake_timeout_ms: u64,

    /// How to record a monitor on GNOME: "auto", "area", or "monitor".
    ///
    /// Mutter stops recording a `RecordMonitor` stream entirely while a
    /// fullscreen or maximised surface is handed to direct scanout, because its
    /// monitor source copies from the scanout buffer and gives up when it
    /// cannot (GNOME/mutter#3903, fix in mutter!5276, unreleased). Its
    /// `RecordArea` source re-paints the stage into its own framebuffer
    /// instead, so it has nothing to give up on and keeps producing frames
    /// through a fullscreen video.
    ///
    /// The trade is that an area stream fixes its rectangle and scale at
    /// creation, so a resolution, scale or layout change needs the stream torn
    /// down and rebuilt, where a monitor stream follows the monitor.
    ///
    /// - "auto": `RecordArea` when the compositor will give us a rectangle and
    ///   is driving a single monitor, `RecordMonitor` otherwise. Every released
    ///   Mutter still carries the bug, so this is area in practice today.
    /// - "area": prefer `RecordArea`, still falling back where an area cannot
    ///   represent the session (more than one logical monitor, or a rectangle
    ///   the compositor will not resolve)
    /// - "monitor": always `RecordMonitor`, accepting the freeze
    #[serde(default = "default_record_mode_auto")]
    pub gnome_record_mode: String,

    /// Mark a headless GNOME session's virtual monitor as part of the platform.
    ///
    /// Sets `is-platform` on `org.gnome.Mutter.ScreenCast.RecordVirtual`, which
    /// Mutter documents as meaning the output "will not be interpreted as if the
    /// screen is shared, but more transparently as if it was a real monitor".
    /// For a headless server the virtual monitor genuinely is the session's only
    /// display, so this is the accurate description of it, and it suppresses the
    /// screen-sharing treatment GNOME otherwise applies.
    ///
    /// Defaults to `false`, which is exactly the behaviour before this key
    /// existed. It is opt-in because it changes how the compositor presents the
    /// session rather than anything we can verify from our side.
    ///
    /// Requires ScreenCast API version 3 (GNOME 46 and later). Older Mutter
    /// ignores the property rather than failing, since the handler looks up
    /// only the keys it knows.
    #[serde(default)]
    pub gnome_virtual_is_platform: bool,
}

fn default_protocol_auto() -> String {
    "auto".to_string()
}

fn default_handshake_timeout() -> u64 {
    5000
}

fn default_record_mode_auto() -> String {
    "auto".to_string()
}

impl Default for CaptureProtocolConfig {
    fn default() -> Self {
        Self {
            protocol: "auto".to_string(),
            allow_fallback: true,
            handshake_timeout_ms: 5000,
            gnome_record_mode: "auto".to_string(),
            gnome_virtual_is_platform: false,
        }
    }
}

/// Input handling configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    /// Input injection protocol: "auto", "libei", "wlr"
    ///
    /// - `"auto"` (default): detect from compositor type.
    ///   GNOME/KDE/COSMIC → libei (EIS via Portal RemoteDesktop).
    ///   wlroots and other Smithay compositors → wlr (virtual-keyboard + virtual-pointer).
    ///   COSMIC groups with the first set despite being Smithay-based: it exposes no
    ///   wlr-virtual-pointer and will not gain one (Smithay #1350), so EIS is the only
    ///   portal-mediated input path available to it.
    /// - `"libei"`: force EIS protocol (GNOME-native, needs Portal RemoteDesktop).
    /// - `"wlr"`: force wlr-virtual-pointer + zwp-virtual-keyboard.
    #[serde(default = "default_input_protocol")]
    pub input_protocol: String,

    /// Legacy field — mapped to input_protocol on deserialization.
    /// `true` → `"libei"`, `false` → `"wlr"`.
    /// Ignored when `input_protocol` is explicitly set.
    #[serde(default, skip_serializing)]
    use_libei: Option<bool>,

    /// Keyboard layout ("auto" or XKB layout name)
    pub keyboard_layout: String,

    /// Enable touch input support
    pub enable_touch: bool,
}

fn default_input_protocol() -> String {
    "auto".to_string()
}

impl InputConfig {
    /// Resolve the effective input protocol, applying legacy migration.
    ///
    /// If `input_protocol` is the default "auto" but `use_libei` was
    /// explicitly set in an older config file, honour the legacy value.
    pub fn effective_protocol(&self) -> &str {
        if self.input_protocol != "auto" {
            return &self.input_protocol;
        }
        // Legacy migration: explicit use_libei overrides auto
        match self.use_libei {
            Some(true) => "libei",
            Some(false) => "wlr",
            None => "auto",
        }
    }

    /// Whether the resolved protocol prefers libei/EIS.
    ///
    /// When `"auto"`, this is compositor-dependent — callers should
    /// use `resolve_for_compositor()` instead.
    pub fn prefers_libei(&self) -> bool {
        self.effective_protocol() == "libei"
    }

    /// Resolve protocol for a specific compositor type.
    ///
    /// Returns `true` for libei, `false` for wlr-virtual-input.
    pub fn resolve_for_compositor(&self, compositor: &crate::compositor::CompositorType) -> bool {
        match self.effective_protocol() {
            "libei" => true,
            "wlr" => false,
            // "auto" — compositor-dependent
            _ => {
                use crate::compositor::CompositorType;
                // COSMIC has no wlr-virtual-pointer and never will (Smithay #1350), so EIS is
                // the only portal-mediated input path it can get. Its RemoteDesktop portal
                // shipped in epoch 1.7, and since then the portal-generic branch (video plus
                // keyboard plus the uinput pointer, chosen earlier) matches it only with
                // server.prefer_no_dialog; otherwise COSMIC takes libei through that portal,
                // and without COSMIC in this list every remaining strategy would be skipped and
                // the session would silently drop to view-only ScreenCast.
                matches!(
                    compositor,
                    CompositorType::Gnome { .. }
                        | CompositorType::Kde { .. }
                        | CompositorType::Cosmic
                )
            }
        }
    }
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            input_protocol: "auto".to_string(),
            use_libei: None,
            keyboard_layout: "auto".to_string(),
            enable_touch: false,
        }
    }
}

/// Clipboard configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardConfig {
    /// Enable clipboard synchronization
    pub enabled: bool,

    /// Maximum clipboard data size in bytes
    pub max_size: usize,

    /// Minimum milliseconds between clipboard events (rate limiting)
    /// Default: 200 (max 5 events/second). Set to 0 to disable.
    #[serde(default = "default_rate_limit_ms")]
    pub rate_limit_ms: u64,

    /// The kinds of content that cross the connection, named by MIME type; empty lets everything
    /// through. See `crate::clipboard::type_filter` for how entries match.
    pub allowed_types: Vec<String>,

    /// Clipboard protocol preference: "auto", "ext", "wlr"
    /// - "auto": Auto-detect best available (ext preferred, wlr fallback)
    /// - "ext": Prefer ext-data-control-v1 (staging standard)
    /// - "wlr": Prefer wlr-data-control-v1 (wlroots)
    ///
    /// Only relevant for portal-generic strategy (direct Wayland access).
    #[serde(default = "default_protocol_auto")]
    pub protocol: String,

    /// Allow fallback to alternative clipboard protocol if preferred is unavailable
    #[serde(default = "default_true")]
    pub allow_fallback: bool,

    /// [EXPERIMENTAL] Include x-kde-syncselection hint for Klipper
    ///
    /// When enabled on KDE Plasma, adds "application/x-kde-syncselection"
    /// to SetSelection calls. This MIME type causes Klipper to skip the
    /// clipboard data entirely, preventing takeover.
    ///
    /// ⚠️  WARNING: This MIME type is intended for Klipper's INTERNAL use only
    /// (syncing selection to clipboard). Using it externally may:
    /// - Prevent Klipper features (URL actions, clipboard history)
    /// - Interfere with KDE's selection/clipboard synchronization
    /// - Break in future Plasma versions without warning
    ///
    /// RECOMMENDED: Leave disabled (false) and use re-announce mitigation instead.
    /// Only enable for testing or if re-announce doesn't work.
    ///
    /// Default: false (disabled)
    #[serde(default)]
    pub kde_syncselection_hint: bool,

    /// Strategy override (expert mode)
    ///
    /// If set, overrides automatic strategy selection from service registry.
    /// Valid values:
    /// - "portal-standard" - Standard Portal API (no mitigation)
    /// - "portal-klipper-cooperation" - Work WITH Klipper via D-Bus sync
    /// - "portal-with-manager" - Conservative manager detection
    /// - "direct-data-control" - Direct protocol (not yet implemented)
    ///
    /// Default: None (automatic selection based on environment)
    #[serde(default)]
    pub strategy_override: Option<String>,

    /// File transfer mode: "auto", "fuse", "staging", "portal"
    ///
    /// Controls how clipboard files from Windows are materialized on Linux:
    /// - "auto" (default): FUSE in native mode, staging in Flatpak
    /// - "fuse": Force FUSE virtual filesystem (on-demand fetch, native only)
    /// - "staging": Force staging download (download all upfront, universal)
    /// - "portal": Portal FileTransfer (not yet implemented)
    ///
    /// Default: None (auto-detect)
    #[serde(default)]
    pub file_transfer_mode: Option<String>,

    /// Download directory for staging file transfer.
    ///
    /// Files downloaded from the RDP clipboard are placed here. Only used when
    /// the file transfer mode is "staging" (or auto-selects staging).
    ///
    /// Default: ~/Downloads
    #[serde(default)]
    pub file_transfer_download_dir: Option<std::path::PathBuf>,

    /// Where files pasted from the client are kept. See [`PastedFileStorage`].
    pub pasted_files: PastedFileStorage,

    /// Hours a pasted file is kept before it's deleted (default 24). 0 keeps it until logout with
    /// `pasted_files = "session"`, and with no time limit with `"disk"`. Nothing is deleted when the
    /// client disconnects, when a new paste replaces the clipboard or when the server restarts, so an
    /// app that keeps pointing at a pasted file finds it for this long.
    pub pasted_file_hours: u32,
}

/// Where files pasted from the client are kept, in every package: the Flatpak, the Snap and a native
/// install (whose FUSE files are copied there so they stay readable after the client leaves).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PastedFileStorage {
    /// In memory, in the user's runtime directory (`/run/user/<uid>`), which only the user can read
    /// and which is emptied at logout. Nothing pasted reaches the disk. A file is kept only if there
    /// is room; when there isn't, the oldest pastes go first.
    #[default]
    Session,
    /// On disk, in the user's cache folder, so pasted files outlive a logout. They still go after
    /// `pasted_file_hours`.
    Disk,
}

impl std::fmt::Display for PastedFileStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Session => "session",
            Self::Disk => "disk",
        })
    }
}

/// Default for `clipboard.pasted_file_hours`.
pub const DEFAULT_PASTED_FILE_HOURS: u32 = 24;

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_size: 10_485_760, // 10 MB
            rate_limit_ms: 200,
            allowed_types: vec![],
            protocol: "auto".to_string(),
            allow_fallback: true,
            kde_syncselection_hint: false,
            strategy_override: None,
            file_transfer_mode: None,
            file_transfer_download_dir: None,
            pasted_files: PastedFileStorage::Session,
            pasted_file_hours: DEFAULT_PASTED_FILE_HOURS,
        }
    }
}

fn default_rate_limit_ms() -> u64 {
    200
}

/// Multi-monitor configuration
///
/// Loaded and saved, but the server reads neither field: `display.monitors` decides what is
/// presented. GUI-AND-TUNING-PLAN-2026-11-21 section 5 wires them as an upper bound on it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MultiMonitorConfig {
    /// Enable multi-monitor support
    pub enabled: bool,

    /// Maximum number of monitors to support
    pub max_monitors: usize,
}

impl Default for MultiMonitorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_monitors: 4,
        }
    }
}

/// Performance tuning configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceConfig {
    /// Number of encoder threads (0 = auto)
    pub encoder_threads: usize,

    /// Number of network threads (0 = auto)
    pub network_threads: usize,

    /// Size of the frame buffer pool
    pub buffer_pool_size: usize,

    /// Let capture take DMA-BUF buffers from the compositor where the GPU supports it (default:
    /// true). Off forces memory buffers (MemFd), for a GPU or driver whose DMA-BUF delivers no or
    /// broken frames.
    pub zero_copy: bool,

    /// Adaptive FPS configuration (Premium feature)
    #[serde(default)]
    pub adaptive_fps: AdaptiveFpsConfig,

    /// Latency governor configuration (Premium feature)
    #[serde(default)]
    pub latency: LatencyConfig,

    /// Cap adaptive FPS to `adaptive_fps.min_fps` while live session health
    /// shows the platform is struggling (a sustained direct-scanout freeze or
    /// a frame-ack stall), instead of encoding at the same rate as a healthy
    /// session. Has no effect while healthy. A software-rendered compositor on
    /// its own does not cap the rate: it says nothing about encode headroom.
    #[serde(default = "default_health_aware_backoff")]
    pub health_aware_backoff: bool,

    /// While a compositor that keeps sending frames shows a still desktop, take
    /// one captured frame per this many milliseconds instead of every frame, so
    /// the frames nothing changed in are never copied or compared. The capture
    /// returns to full rate at the first change, and at any client input. 0
    /// takes every frame.
    #[serde(default = "default_idle_capture_interval_ms")]
    pub idle_capture_interval_ms: u32,
}

fn default_idle_capture_interval_ms() -> u32 {
    100
}

fn default_health_aware_backoff() -> bool {
    true
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            encoder_threads: 0,
            network_threads: 0,
            buffer_pool_size: 16,
            zero_copy: true,
            adaptive_fps: AdaptiveFpsConfig::default(),
            latency: LatencyConfig::default(),
            health_aware_backoff: default_health_aware_backoff(),
            idle_capture_interval_ms: default_idle_capture_interval_ms(),
        }
    }
}

/// Adaptive FPS configuration
///
/// Dynamically adjusts frame rate based on screen activity:
/// - Static screen: 5 FPS (saves CPU/bandwidth)
/// - Low activity: 15 FPS (typing, cursor)
/// - Medium activity: 20 FPS (scrolling)
/// - High activity: 30-60 FPS (video, dragging)
///
/// # High Performance Mode (60 FPS)
///
/// For systems with powerful GPUs and fast networks, enable 60fps in config.toml:
///
/// ```toml
/// [performance.adaptive_fps]
/// enabled = true
/// max_fps = 60
/// ```
///
/// **Requirements for 60fps:**
/// - Hardware encoder (VAAPI/NVENC) strongly recommended
/// - Fast network connection (>10Mbps recommended)
/// - Modern client supporting H.264 High Profile
/// - Sufficient GPU headroom for encoding
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdaptiveFpsConfig {
    /// Enable adaptive FPS (false = fixed FPS)
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Minimum FPS even for static content
    #[serde(default = "default_min_fps")]
    pub min_fps: u32,

    /// Maximum FPS for high activity (default: 30, set to 60 for high-performance mode)
    #[serde(default = "default_max_fps")]
    pub max_fps: u32,

    /// Damage ratio threshold for high activity (0.0-1.0)
    #[serde(default = "default_high_activity")]
    pub high_activity_threshold: f32,

    /// Damage ratio threshold for medium activity (0.0-1.0)
    #[serde(default = "default_medium_activity")]
    pub medium_activity_threshold: f32,

    /// Damage ratio threshold for low activity (0.0-1.0)
    #[serde(default = "default_low_activity")]
    pub low_activity_threshold: f32,
}

fn default_min_fps() -> u32 {
    5
}
fn default_max_fps() -> u32 {
    30
}
fn default_high_activity() -> f32 {
    0.30
}
fn default_medium_activity() -> f32 {
    0.10
}
fn default_low_activity() -> f32 {
    0.01
}

impl Default for AdaptiveFpsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_fps: 5,
            max_fps: 30,
            high_activity_threshold: 0.30,
            medium_activity_threshold: 0.10,
            low_activity_threshold: 0.01,
        }
    }
}

/// Latency governor configuration
///
/// Professional latency vs quality tradeoffs:
/// - Interactive: <50ms (gaming, CAD)
/// - Balanced: <100ms (general desktop)
/// - Quality: <300ms (photo/video editing)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LatencyConfig {
    /// Latency mode: "interactive", "balanced", "quality"
    #[serde(default = "default_latency_mode")]
    pub mode: String,

    /// Interactive mode max frame delay (ms)
    #[serde(default = "default_interactive_delay")]
    pub interactive_max_delay_ms: u32,

    /// Balanced mode max frame delay (ms)
    #[serde(default = "default_balanced_delay")]
    pub balanced_max_delay_ms: u32,

    /// Quality mode max frame delay (ms)
    #[serde(default = "default_quality_delay")]
    pub quality_max_delay_ms: u32,

    /// Balanced mode damage threshold
    #[serde(default = "default_balanced_threshold")]
    pub balanced_damage_threshold: f32,

    /// Quality mode damage threshold
    #[serde(default = "default_quality_threshold")]
    pub quality_damage_threshold: f32,
}

fn default_latency_mode() -> String {
    "balanced".to_string()
}
fn default_interactive_delay() -> u32 {
    16
}
fn default_balanced_delay() -> u32 {
    33
}
fn default_quality_delay() -> u32 {
    100
}
fn default_balanced_threshold() -> f32 {
    0.02
}
fn default_quality_threshold() -> f32 {
    0.05
}

impl Default for LatencyConfig {
    fn default() -> Self {
        Self {
            mode: "balanced".to_string(),
            interactive_max_delay_ms: 16,
            balanced_max_delay_ms: 33,
            quality_max_delay_ms: 100,
            balanced_damage_threshold: 0.02,
            quality_damage_threshold: 0.05,
        }
    }
}

/// Cursor handling configuration (Premium)
///
/// Controls how cursors are rendered and managed:
/// - Metadata: Client-side rendering (lowest latency)
/// - Painted: Composited into video frames (maximum compatibility)
/// - Hidden: No cursor (touch/pen)
/// - Predictive: Physics-based prediction (compensates for latency)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CursorConfig {
    /// Cursor rendering mode: "metadata", "painted", "hidden", "predictive"
    #[serde(default = "default_cursor_mode")]
    pub mode: String,

    /// Switch to predictive mode while latency exceeds the threshold. Off by
    /// default: clients that draw the cursor themselves (mstsc, the Android
    /// RD Client) already show it where the user points, and predicted
    /// positions, extrapolated from the server's older view, pull it back.
    #[serde(default)]
    pub auto_mode: bool,

    /// Latency threshold (ms) above which to enable predictive mode
    #[serde(default = "default_predictive_threshold")]
    pub predictive_latency_threshold_ms: u32,

    /// Cursor update rate for separate stream (FPS)
    #[serde(default = "default_cursor_fps")]
    pub cursor_update_fps: u32,

    /// Predictor configuration (for predictive mode)
    #[serde(default)]
    pub predictor: CursorPredictorConfig,
}

fn default_cursor_mode() -> String {
    "metadata".to_string()
}

fn default_predictive_threshold() -> u32 {
    100 // ms - enable predictive when latency exceeds this
}

fn default_cursor_fps() -> u32 {
    60 // Hz - cursor updates faster than video for responsiveness
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            mode: "metadata".to_string(),
            auto_mode: false,
            predictive_latency_threshold_ms: 100,
            cursor_update_fps: 60,
            predictor: CursorPredictorConfig::default(),
        }
    }
}

/// Predictive cursor configuration
///
/// Physics-based cursor prediction to compensate for network latency.
/// Uses velocity and acceleration tracking to predict where the cursor
/// will be N milliseconds in the future.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CursorPredictorConfig {
    /// Number of samples to keep in history for velocity calculation
    #[serde(default = "default_history_size")]
    pub history_size: usize,

    /// Default lookahead time (ms) for prediction
    #[serde(default = "default_lookahead_ms")]
    pub lookahead_ms: f32,

    /// Velocity smoothing factor (0.0-1.0, higher = more responsive)
    #[serde(default = "default_velocity_smoothing")]
    pub velocity_smoothing: f32,

    /// Acceleration smoothing factor (0.0-1.0)
    #[serde(default = "default_accel_smoothing")]
    pub acceleration_smoothing: f32,

    /// Maximum prediction distance (pixels)
    /// Prevents cursor from "jumping" too far ahead
    #[serde(default = "default_max_prediction")]
    pub max_prediction_distance: i32,

    /// Minimum velocity to apply prediction (pixels/second)
    /// Below this, cursor stays at actual position
    #[serde(default = "default_min_velocity")]
    pub min_velocity_threshold: f32,

    /// Convergence rate when cursor stops (0.0-1.0)
    /// How quickly predicted position returns to actual when stopped
    #[serde(default = "default_convergence")]
    pub stop_convergence_rate: f32,
}

fn default_history_size() -> usize {
    8
}

fn default_lookahead_ms() -> f32 {
    50.0
}

fn default_velocity_smoothing() -> f32 {
    0.4
}

fn default_accel_smoothing() -> f32 {
    0.2
}

fn default_max_prediction() -> i32 {
    100
}

fn default_min_velocity() -> f32 {
    50.0
}

fn default_convergence() -> f32 {
    0.5
}

impl Default for CursorPredictorConfig {
    fn default() -> Self {
        Self {
            history_size: 8,
            lookahead_ms: 50.0,
            velocity_smoothing: 0.4,
            acceleration_smoothing: 0.2,
            max_prediction_distance: 100,
            min_velocity_threshold: 50.0,
            stop_convergence_rate: 0.5,
        }
    }
}

/// Logging configuration
///
/// `#[serde(default)]` at the struct level means partial `[logging]` sections
/// in user configs are tolerated: any field a user omits falls back to the
/// `Default::default()` value below. This matches the rest of the Config
/// schema where top-level sections are optional and missing fields don't
/// invalidate the file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    /// Log level ("trace", "debug", "info", "warn", "error")
    pub level: String,

    /// Directory for log files (None = console only)
    pub log_dir: Option<PathBuf>,

    /// Enable metrics collection
    pub metrics: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            log_dir: None,
            metrics: true,
        }
    }
}

/// Video pipeline configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VideoPipelineConfig {
    /// Frame processor configuration
    pub processor: ProcessorConfig,

    /// Frame dispatcher configuration
    pub dispatcher: DispatcherConfig,

    /// Bitmap converter configuration
    pub converter: ConverterConfig,
}

/// Frame processor configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProcessorConfig {
    /// Target frame rate (FPS)
    pub target_fps: u32,

    /// Maximum frame queue depth
    pub max_queue_depth: usize,

    /// Enable adaptive quality
    pub adaptive_quality: bool,

    /// Damage tracking threshold (0.0-1.0)
    pub damage_threshold: f32,

    /// Drop frames when queue is full
    pub drop_on_full_queue: bool,

    /// Enable performance metrics
    pub enable_metrics: bool,
}

/// Frame dispatcher configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DispatcherConfig {
    /// Channel buffer size per stream
    pub channel_size: usize,

    /// Enable priority-based dispatch
    pub priority_dispatch: bool,

    /// Maximum frame age before drop (ms)
    pub max_frame_age_ms: u64,

    /// Enable backpressure handling
    pub enable_backpressure: bool,

    /// High water mark (0.0-1.0)
    pub high_water_mark: f32,

    /// Low water mark (0.0-1.0)
    pub low_water_mark: f32,

    /// Enable load balancing
    pub load_balancing: bool,
}

/// Bitmap converter configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConverterConfig {
    /// Buffer pool size
    pub buffer_pool_size: usize,

    /// Enable SIMD optimizations
    pub enable_simd: bool,

    /// Damage threshold for full update (0.0-1.0)
    pub damage_threshold: f32,

    /// Enable statistics collection
    pub enable_statistics: bool,
}

impl Default for ProcessorConfig {
    fn default() -> Self {
        Self {
            target_fps: 30,
            max_queue_depth: 30,
            adaptive_quality: true,
            damage_threshold: 0.05,
            drop_on_full_queue: true,
            enable_metrics: true,
        }
    }
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            channel_size: 30,
            priority_dispatch: true,
            max_frame_age_ms: 150,
            enable_backpressure: true,
            high_water_mark: 0.8,
            low_water_mark: 0.5,
            load_balancing: true,
        }
    }
}

impl Default for ConverterConfig {
    fn default() -> Self {
        Self {
            buffer_pool_size: 8,
            enable_simd: true,
            damage_threshold: 0.75,
            enable_statistics: true,
        }
    }
}

/// EGFX (Graphics Pipeline Extension) configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EgfxConfig {
    /// Enable EGFX graphics pipeline
    pub enabled: bool,

    /// H.264 level: "auto" or explicit "3.0", "3.1", "4.0", "4.1", "5.0", "5.1", "5.2"
    pub h264_level: String,

    /// H.264 bitrate in kbps (main stream for AVC444)
    pub h264_bitrate: u32,

    /// ZGFX compression mode: "never", "auto", "always"
    pub zgfx_compression: String,

    /// Maximum frames in flight before backpressure
    pub max_frames_in_flight: u32,

    /// Frame acknowledgment timeout (ms)
    pub frame_ack_timeout: u64,

    /// Periodic IDR keyframe interval in seconds (0 = disabled)
    /// Forces a full IDR keyframe at regular intervals to clear accumulated artifacts.
    /// Recommended: 5-10 seconds for VDI, 2-3 for unreliable networks.
    /// Default: 5 seconds
    #[serde(default = "default_periodic_idr_interval")]
    pub periodic_idr_interval: u32,

    /// Video codec preference: "auto", "avc420", "avc444"
    /// - "auto": Use best available codec (AVC444 if client supports V10+, else AVC420)
    /// - "avc420": Always use AVC420 (4:2:0 chroma), even if AVC444 is available
    /// - "avc444": Prefer AVC444 (4:4:4 chroma) for superior text/UI rendering
    pub codec: String,

    /// OpenH264 content tuning: "camera" (default) or "screen".
    /// - "camera": keeps AVC444's switches between the main and aux pictures
    ///   as P-frames. On debway with mstsc it cut keyframes from 10.8% to 4.4%
    ///   of frames with no visible text difference (Greg, 2026-09-26); an
    ///   automated 2x-zoom comparison on 09-24 measured text 1.9 dB lower.
    /// - "screen": tuned for text and UI, but codes every such switch as an IDR.
    ///
    /// Software encoding only; hardware encoders ignore it.
    #[serde(default = "default_h264_content_mode")]
    pub h264_content_mode: String,

    /// Quality parameter range
    pub qp_min: u8,
    pub qp_max: u8,
    pub qp_default: u8,

    // === AVC444-specific configuration ===
    /// AVC444 auxiliary stream bitrate ratio (0.3-1.0)
    /// Ratio of auxiliary stream bitrate relative to main stream.
    /// - 0.5 = aux gets 50% of main's bitrate (good for typical content)
    /// - 1.0 = aux gets same bitrate as main (best quality for text-heavy)
    /// - 0.3 = aux gets 30% of main's bitrate (saves bandwidth)
    #[serde(default = "default_avc444_aux_ratio")]
    pub avc444_aux_bitrate_ratio: f32,

    /// Color matrix for YUV conversion: "auto", "openh264", "bt709", "bt601", "srgb"
    /// - "auto": Use OpenH264-compatible for AVC444 consistency
    /// - "openh264": Match OpenH264's internal conversion (BT.601 limited)
    /// - "bt709": BT.709 for HD content
    /// - "bt601": BT.601 for SD content
    /// - "srgb": sRGB for computer graphics
    ///
    /// Default: "auto" (OpenH264-compatible for AVC420/AVC444 consistency)
    #[serde(default = "default_color_matrix")]
    pub color_matrix: String,

    /// Color range for YUV encoding: "auto", "limited", "full"
    /// - "auto": Use matrix default (limited for broadcast compatibility)
    /// - "limited": TV range (Y: 16-235, UV: 16-240) - recommended
    /// - "full": PC range (Y: 0-255, UV: 0-255) - maximum dynamic range
    ///
    /// Default: "auto" (limited range for compatibility)
    #[serde(default = "default_color_range")]
    pub color_range: String,

    /// Enable AVC444 when client supports it
    /// Set to false to disable AVC444 globally regardless of codec preference
    #[serde(default = "default_true")]
    pub avc444_enabled: bool,

    // === PHASE 1: AUX OMISSION (BANDWIDTH OPTIMIZATION) ===
    /// Enable auxiliary stream omission for bandwidth optimization
    /// When true: Implements FreeRDP-style aux omission (LC field)
    /// When false: Always sends both streams (backward compatible)
    /// Default: true (production proven at 0.81 MB/s)
    #[serde(default = "default_true")]
    pub avc444_enable_aux_omission: bool,

    /// Maximum frames between auxiliary updates (1-120)
    /// Forces aux refresh even if unchanged for quality assurance
    /// - 10-20: Responsive to color changes, higher bandwidth
    /// - 30-40: Balanced (recommended)
    /// - 60-120: Aggressive omission, static content optimized
    ///
    /// Default: 30 frames (1 second @ 30fps)
    #[serde(default = "default_aux_interval")]
    pub avc444_max_aux_interval: u32,

    /// Auxiliary change detection threshold (0.0-1.0)
    /// Fraction of pixels that must change to trigger aux update
    /// - 0.0: Any change triggers update
    /// - 0.05: 5% changed (balanced, recommended)
    /// - 0.1: 10% changed (aggressive)
    ///
    /// Default: 0.05 (5%)
    #[serde(default = "default_aux_threshold")]
    pub avc444_aux_change_threshold: f32,

    /// Encoding adaptation: closed-loop QP adjustment from client feedback
    #[serde(default)]
    pub encoding_adaptation: crate::performance::EncodingAdaptationConfig,

    /// Mixed-codec frames: lossless ClearCodec tiles beside H.264
    #[serde(default)]
    pub multicodec: crate::multicodec::MulticodecConfig,

    /// Force auxiliary IDR when reintroducing after omission
    /// true: Safe mode, but with single encoder forces Main to IDR too!
    /// false: Required for single encoder to allow Main P-frames (PRODUCTION)
    /// Default: false
    #[serde(default = "default_false")]
    pub avc444_force_aux_idr_on_return: bool,
}

fn default_avc444_aux_ratio() -> f32 {
    0.5
}

fn default_aux_interval() -> u32 {
    30 // 1 second @ 30fps
}

fn default_aux_threshold() -> f32 {
    0.05 // 5% pixels changed
}

fn default_false() -> bool {
    false
}

fn default_periodic_idr_interval() -> u32 {
    5 // 5 seconds - clears artifacts regularly without excessive bandwidth
}

fn default_h264_content_mode() -> String {
    "camera".to_string()
}

fn default_color_matrix() -> String {
    "auto".to_string()
}

fn default_color_range() -> String {
    "auto".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for EgfxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            h264_level: "auto".to_string(),
            h264_bitrate: 5000,
            zgfx_compression: "never".to_string(),
            max_frames_in_flight: 3,
            frame_ack_timeout: 5000,
            periodic_idr_interval: 5, // Force IDR every 5 seconds to clear artifacts
            codec: "auto".to_string(), // Use best available (AVC444 if supported, else AVC420)
            h264_content_mode: default_h264_content_mode(),
            qp_min: 10,
            qp_max: 40,
            qp_default: 23,
            // AVC444-specific defaults
            avc444_aux_bitrate_ratio: 0.5, // Aux gets 50% of main's bitrate
            color_matrix: "auto".to_string(), // Auto-detect based on resolution
            color_range: "auto".to_string(), // Use matrix default (limited for compatibility)
            avc444_enabled: true,          // Enable AVC444 when client supports it
            // Phase 1: Aux omission defaults (NOW PRODUCTION DEFAULTS)
            avc444_enable_aux_omission: true, // Enabled by default (production proven)
            avc444_max_aux_interval: 30,      // 1 second @ 30fps
            avc444_aux_change_threshold: 0.05, // 5% pixels changed
            avc444_force_aux_idr_on_return: false, // Must be false for single encoder
            encoding_adaptation: crate::performance::EncodingAdaptationConfig::default(),
            multicodec: crate::multicodec::MulticodecConfig::default(),
        }
    }
}

/// Damage tracking configuration
///
/// Controls how frame changes are detected to optimize bandwidth.
/// Smaller tiles and lower thresholds = more sensitive (detects small changes like typing)
/// Larger tiles and higher thresholds = less sensitive (better for video/animations)
///
/// ## Sensitivity Tuning
///
/// For **text/office work** (typing must be detected) - NEW DEFAULTS:
/// - `tile_size: 16` - Matches FreeRDP's 16x16 tiles for maximum sensitivity
/// - `diff_threshold: 0.01` - 1% threshold catches single characters
/// - `pixel_threshold: 1` - Maximum sensitivity pixel comparison
///
/// For **video/streaming** (prioritize bandwidth):
/// - `tile_size: 128` - Larger tiles reduce overhead
/// - `diff_threshold: 0.10` - Higher threshold (10% required)
/// - `pixel_threshold: 8` - Less sensitive to subtle changes
///
/// ## How Detection Works
///
/// 1. Frame is divided into tiles of `tile_size` x `tile_size` pixels
/// 2. Each tile is compared to the previous frame
/// 3. Pixels differing by more than `pixel_threshold` (in any RGB channel) are counted
/// 4. If changed pixels exceed `diff_threshold` fraction of tile, tile is marked dirty
/// 5. Dirty tiles are merged if within `merge_distance` pixels
/// 6. Regions smaller than `min_region_area` are discarded
///
/// ## Example: New Defaults Ensure Typing Is Detected
///
/// With new defaults (tile_size=16, diff_threshold=0.01):
/// - Tile area = 16×16 = 256 pixels
/// - Threshold = 256 × 0.01 = 2.56 → 3 pixels must change
/// - A typed character ≈ 10×14 = 140 pixels
/// - 140 > 3 → tile marked dirty ✓
///
/// This matches FreeRDP's approach (16x16 tiles) for reliable detection.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DamageTrackingConfig {
    /// Enable damage region detection
    ///
    /// When enabled, only changed regions are encoded and sent,
    /// significantly reducing bandwidth for static content.
    pub enabled: bool,

    /// Detection method: "hybrid" (default), "pipewire", "diff"
    ///
    /// - "hybrid": use the compositor's damage hints, cross-checked every
    ///   ~2 s against a pixel diff; hints that keep disagreeing are dropped
    ///   for the rest of the connection
    /// - "pipewire": always trust the compositor's damage hints (no
    ///   cross-check)
    /// - "diff": ignore compositor hints and pixel-diff every frame
    ///
    /// All three pixel-diff frames that arrive without hints.
    pub method: String,

    /// Tile size for differencing (pixels)
    ///
    /// Smaller values = more sensitive, more CPU overhead
    /// Larger values = less sensitive, less CPU overhead
    ///
    /// The default of 16 matches FreeRDP's damage granularity and catches
    /// single-character edits; 32 or 64 halve or quarter the diff cost on
    /// large screens at the price of coarser regions.
    #[serde(default = "default_tile_size")]
    pub tile_size: usize,

    /// Fraction of tile pixels that must differ to mark tile as dirty (0.0-1.0)
    ///
    /// Lower values = more sensitive (detects smaller changes)
    /// Higher values = less sensitive (ignores minor changes)
    ///
    /// Recommended: 0.02 for text work, 0.05 for general use, 0.10 for video
    #[serde(default = "default_diff_threshold")]
    pub diff_threshold: f32,

    /// Pixel difference threshold for RGB comparison
    ///
    /// Pixels differing by less than this value (in any RGB channel) are
    /// considered identical. Higher values ignore subtle color variations.
    ///
    /// Recommended: 2 for text work, 4 for general use, 8 for video
    #[serde(default = "default_pixel_threshold")]
    pub pixel_threshold: u8,

    /// Merge distance for adjacent dirty tiles (pixels)
    ///
    /// Dirty tiles within this distance are merged into larger regions
    /// to reduce encoding overhead.
    #[serde(default = "default_merge_distance")]
    pub merge_distance: u32,

    /// Minimum region area to encode (pixels²)
    ///
    /// Regions smaller than this are discarded as noise.
    /// Set to 1 to encode all detected changes.
    #[serde(default = "default_min_region_area")]
    pub min_region_area: u64,

    /// Percentage-point delta between the compositor-hint damage ratio and
    /// the periodic pixel-diff calibration probe above which one probe
    /// sample counts as "high divergence" (0.0-100.0).
    ///
    /// The server periodically cross-checks compositor-supplied damage
    /// regions against its own pixel-diff detector. If a compositor's
    /// hints diverge from ground truth by more than this for several
    /// consecutive samples (see `compositor_hint_distrust_consecutive_samples`),
    /// the server stops trusting that compositor's hints for the rest of
    /// the connection and falls back to pixel-diff as the primary damage
    /// source. Set well above the noise floor of legitimate hint/pixel-diff
    /// disagreement (rounding, granularity differences between capture
    /// protocols) — the default is derived from a live session where a
    /// misbehaving compositor reported 91-97% damage while pixel-diff
    /// measured ~0-0.2%.
    #[serde(default = "default_compositor_hint_distrust_threshold_pp")]
    pub compositor_hint_distrust_threshold_pp: f32,

    /// Number of *consecutive* calibration-probe samples that must exceed
    /// `compositor_hint_distrust_threshold_pp` before compositor damage
    /// hints are distrusted for the rest of the connection.
    ///
    /// Guards against a single noisy sample (e.g. a real full-screen
    /// redraw landing exactly on a probe frame) flipping trust. There is
    /// no automatic recovery within a connection — each new connection
    /// re-evaluates from trusted, so a compositor that's since been fixed
    /// upstream gets the zero-cost fast path back automatically.
    #[serde(default = "default_compositor_hint_distrust_consecutive_samples")]
    pub compositor_hint_distrust_consecutive_samples: u32,
}

fn default_tile_size() -> usize {
    16 // 16x16 tiles for maximum sensitivity (FreeRDP uses 16x16)
}

fn default_diff_threshold() -> f32 {
    0.01 // 1% threshold - very sensitive, catches single-character changes
}

fn default_pixel_threshold() -> u8 {
    1 // Single pixel difference threshold for maximum sensitivity
}

fn default_merge_distance() -> u32 {
    16
}

fn default_min_region_area() -> u64 {
    64 // 8x8 pixel minimum
}

fn default_compositor_hint_distrust_threshold_pp() -> f32 {
    15.0
}

fn default_compositor_hint_distrust_consecutive_samples() -> u32 {
    3
}

impl Default for DamageTrackingConfig {
    fn default() -> Self {
        Self {
            enabled: true, // Enable by default for bandwidth savings
            method: "hybrid".to_string(),
            tile_size: default_tile_size(),
            diff_threshold: default_diff_threshold(),
            pixel_threshold: default_pixel_threshold(),
            merge_distance: default_merge_distance(),
            min_region_area: default_min_region_area(),
            compositor_hint_distrust_threshold_pp: default_compositor_hint_distrust_threshold_pp(),
            compositor_hint_distrust_consecutive_samples:
                default_compositor_hint_distrust_consecutive_samples(),
        }
    }
}

/// The engine's hardware encoding configuration, shared with the console
/// and the session host (`lamco_encoder_engine::config`).
pub use lamco_encoder_engine::config::{HardwareEncodingConfig, VAAPI_DEVICE_AUTO};

/// Display control configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayConfig {
    /// Allow dynamic resolution changes
    pub allow_resize: bool,

    /// Allowed resolutions (empty = all allowed)
    pub allowed_resolutions: Vec<String>,

    /// Give a client's display scale to the desktop it's viewing.
    ///
    /// Only a GNOME 50 or later virtual monitor (a headless session) can take one.
    /// On a real monitor the scale is the local user's, so it stays as it is. The
    /// monitor keeps the last scale asked for until a client asks for another.
    pub dpi_aware: bool,

    /// Buffer transform handling.
    ///
    /// Controls how PipeWire buffer orientation metadata (SPA_META_VideoTransform)
    /// is applied before encoding.
    ///
    /// Values:
    /// - `"auto"` (default): Read transform from PipeWire metadata, apply if non-zero
    /// - `"none"`: Force no transform (ignore PipeWire metadata)
    /// - `"90"`, `"180"`, `"270"`: Force specific rotation
    /// - `"flipped"`, `"flipped-90"`, `"flipped-180"`, `"flipped-270"`: Force flip+rotation
    #[serde(default = "default_frame_transform")]
    pub frame_transform: String,

    /// Spawn the wp-color-management observer to read per-output HDR/color state
    /// for HDR-aware encoding decisions. No effect on compositors that do not
    /// expose the protocol.
    #[serde(default = "default_true")]
    pub color_management: bool,

    /// Spawn the zwlr-output-management observer (wlroots-family compositors) to
    /// read output heads/modes and drive resolution changes.
    #[serde(default = "default_true")]
    pub output_management: bool,

    /// On a client resize, drive a real wlroots output-mode change so the source
    /// output physically switches resolution (requires `output_management`).
    /// When false, only the capture is re-created.
    #[serde(default = "default_true")]
    pub resize_drives_output_mode: bool,

    /// Apply HDR->SDR tone mapping to captured frames when the source output is
    /// HDR. Off by default: enable only if your compositor delivers PQ/HLG
    /// pixels over the capture stream (many tone-map to SDR themselves, where
    /// this would wash the image out). Requires `color_management`.
    #[serde(default)]
    pub hdr_tone_mapping: bool,

    /// Which of the host's outputs a connection presents to its client.
    /// Every output stays captured either way. The default presents as many as
    /// the client announces monitors.
    #[serde(default)]
    pub monitors: MonitorPresentation,
}

/// How many of the captured outputs one connection presents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MonitorPresentation {
    /// Present as many outputs as the client announces monitors, the primary
    /// first, and the primary alone for a client that announces none. A client
    /// given every output of a multi-output host would get a canvas twice its
    /// size, with the second output past its right edge.
    #[default]
    Client,
    /// Present the primary output alone, whatever the client has.
    Primary,
    /// Present every output to every client.
    All,
}

fn default_frame_transform() -> String {
    "auto".to_string()
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            allow_resize: true,
            allowed_resolutions: vec![],
            dpi_aware: false,
            frame_transform: default_frame_transform(),
            color_management: true,
            output_management: true,
            resize_drives_output_mode: true,
            hdr_tone_mapping: false,
            monitors: MonitorPresentation::default(),
        }
    }
}

/// Advanced video pipeline configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvancedVideoConfig {
    /// Enable encoder frame skipping
    pub enable_frame_skip: bool,

    /// Scene change detection sensitivity (0.0-1.0)
    pub scene_change_threshold: f32,

    /// Intra refresh interval (frames, 0 = scene changes only)
    pub intra_refresh_interval: u32,

    /// Enable adaptive quality
    pub enable_adaptive_quality: bool,
}

impl Default for AdvancedVideoConfig {
    fn default() -> Self {
        Self {
            enable_frame_skip: true,
            scene_change_threshold: 0.7,
            intra_refresh_interval: 300,
            enable_adaptive_quality: false,
        }
    }
}

/// Audio configuration (RDPSND)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Enable audio support
    #[serde(default = "default_audio_enabled")]
    pub enabled: bool,

    /// Preferred codec ("opus", "pcm", "adpcm", "auto")
    /// - "opus": High quality, low bandwidth (recommended)
    /// - "pcm": Uncompressed, highest quality but bandwidth-heavy
    /// - "adpcm": IMA ADPCM, about a quarter of PCM's bandwidth, for Windows
    ///   clients without Opus; FreeRDP can't decode it, so its clients get no
    ///   sound with this setting
    /// - "auto": Let client choose best supported codec
    #[serde(default = "default_audio_codec")]
    pub codec: String,

    /// Sample rate in Hz (8000, 16000, 44100, 48000)
    #[serde(default = "default_audio_sample_rate")]
    pub sample_rate: u32,

    /// Number of channels (1 = mono, 2 = stereo)
    #[serde(default = "default_audio_channels")]
    pub channels: u8,

    /// Frame duration in milliseconds (10, 20, 40, 60)
    /// Lower = less latency but more overhead
    #[serde(default = "default_audio_frame_ms")]
    pub frame_ms: u32,

    /// OPUS bitrate in bps (default: 64000)
    #[serde(default = "default_opus_bitrate")]
    pub opus_bitrate: u32,
}

fn default_audio_enabled() -> bool {
    true
}

fn default_audio_codec() -> String {
    "auto".to_string()
}

fn default_audio_sample_rate() -> u32 {
    48000
}

fn default_audio_channels() -> u8 {
    2
}

fn default_audio_frame_ms() -> u32 {
    20
}

fn default_opus_bitrate() -> u32 {
    64000
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: default_audio_enabled(),
            codec: default_audio_codec(),
            sample_rate: default_audio_sample_rate(),
            channels: default_audio_channels(),
            frame_ms: default_audio_frame_ms(),
            opus_bitrate: default_opus_bitrate(),
        }
    }
}

/// Microphone redirection configuration (MS-RDPEAI/AUDIN)
///
/// Distinct from [`AudioConfig`] (RDPSND, server-to-client audio output):
/// this is the reverse direction, client microphone to a Linux virtual
/// input device, with different defaults and no codec choice (the crate
/// only offers PCM — see `ironrdp_rdpeai::server::RdpeaiServerBackend`'s
/// own doc comment on why decoding compressed formats is out of scope).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioInputConfig {
    /// Enable microphone redirection. On by default: it only offers the
    /// channel, and the client still decides whether to send its microphone
    /// (mstsc's "Record from this computer", FreeRDP's `/microphone`). While
    /// a client records, its microphone is the desktop's default source.
    #[serde(default = "default_audio_input_enabled")]
    pub enabled: bool,

    /// Sample rate in Hz offered to the client (8000, 16000, 22050, 44100, 48000)
    #[serde(default = "default_audio_input_sample_rate")]
    pub sample_rate: u32,

    /// Number of channels offered (1 = mono, 2 = stereo). Mono by default —
    /// typical for a microphone, unlike [`AudioConfig`]'s stereo default.
    #[serde(default = "default_audio_input_channels")]
    pub channels: u8,

    /// Frame duration in milliseconds requested via the Open PDU's
    /// `frames_per_packet` (10, 20, 40, 60).
    #[serde(default = "default_audio_input_frame_ms")]
    pub frame_ms: u32,
}

fn default_audio_input_enabled() -> bool {
    true
}

fn default_audio_input_sample_rate() -> u32 {
    48000
}

fn default_audio_input_channels() -> u8 {
    1
}

fn default_audio_input_frame_ms() -> u32 {
    20
}

impl Default for AudioInputConfig {
    fn default() -> Self {
        Self {
            enabled: default_audio_input_enabled(),
            sample_rate: default_audio_input_sample_rate(),
            channels: default_audio_input_channels(),
            frame_ms: default_audio_input_frame_ms(),
        }
    }
}

/// Sideband UDP multitransport configuration (MS-RDPEMT/MS-RDPEUDP, via
/// `ironrdp_server::RdpServerBuilder::with_udp_transport`).
///
/// Distinct from `server.transports` (`crate::transport::TransportsConfig`):
/// that governs which listeners accept *new* incoming connections (TCP,
/// Unix, vsock, WebSocket). This is a secondary, per-connection sideband
/// the server bootstraps *after* an RDP connection already exists over one
/// of those listeners (MS-RDPBCGR 2.2.15.1's Initiate Multitransport
/// Request) — never a connection entry point of its own.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UdpTransportConfig {
    /// Offer the sideband UDP transport to clients that support it.
    /// Defaults to `false`. Only the graphics pipeline moves onto it; sound,
    /// input and the clipboard stay on TCP, and there is no lossy UDP. With
    /// mstsc it carried every frame of a session on 2026-09-28; whether a
    /// session moved is in the log, at INFO, from `runtime::udp_report`.
    #[serde(default = "default_udp_transport_enabled")]
    pub enabled: bool,

    /// UDP bind address for the sideband transport, e.g. "0.0.0.0:3389".
    /// `None` (the default) reuses `server.listen_addr` verbatim — same
    /// host, same port number. This matches MS-RDPEUDP 2.1's own normative
    /// default: "The default port for incoming UDP connection requests on
    /// the terminal server is port 3389. All of the RDP traffic over UDP is
    /// handled by this single port." TCP and UDP are independent port
    /// namespaces, so reusing the same port number is not a conflict with
    /// the TCP listener.
    #[serde(default)]
    pub bind_addr: Option<String>,
}

fn default_udp_transport_enabled() -> bool {
    false
}

impl Default for UdpTransportConfig {
    fn default() -> Self {
        Self {
            enabled: default_udp_transport_enabled(),
            bind_addr: None,
        }
    }
}

impl UdpTransportConfig {
    /// Resolve the effective UDP bind address: `bind_addr` if set, else
    /// `listen_addr` (the TCP listener's own address) verbatim. Returns
    /// `None` if the resolved string doesn't parse as a socket address;
    /// the caller decides whether/how to log that.
    pub fn resolve_bind_addr(&self, listen_addr: &str) -> Option<std::net::SocketAddr> {
        self.bind_addr
            .as_deref()
            .unwrap_or(listen_addr)
            .parse()
            .ok()
    }
}

/// GUI state configuration (persisted between sessions)
///
/// Stores UI preferences that should persist across GUI restarts.
/// This is optional and not required for server operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiStateConfig {
    /// Enable expert mode (shows advanced options)
    #[serde(default)]
    pub expert_mode: bool,

    /// EGFX expert mode (shows all EGFX parameters)
    #[serde(default)]
    pub egfx_expert_mode: bool,

    /// Expanded section states
    #[serde(default)]
    pub video_pipeline_expanded: bool,
    #[serde(default = "default_true")]
    pub adaptive_fps_expanded: bool,
    #[serde(default = "default_true")]
    pub latency_expanded: bool,
    #[serde(default = "default_true")]
    pub damage_tracking_expanded: bool,
    #[serde(default = "default_true")]
    pub hardware_encoding_expanded: bool,
    #[serde(default = "default_true")]
    pub display_expanded: bool,
    #[serde(default)]
    pub advanced_video_expanded: bool,
    #[serde(default = "default_true")]
    pub cursor_expanded: bool,
    #[serde(default)]
    pub cursor_predictor_expanded: bool,
    #[serde(default)]
    pub multimon_expanded: bool,
    #[serde(default)]
    pub logging_expanded: bool,

    /// Log viewer preferences
    #[serde(default = "default_true")]
    pub log_auto_scroll: bool,
    #[serde(default = "default_log_filter")]
    pub log_filter_level: String,

    /// Close behavior: true = closing GUI stops server (default), false = GUI closes but server keeps running
    #[serde(default = "default_true")]
    pub close_stops_server: bool,

    /// Whether the GUI has set the server to start when the user logs in (default: false). The start
    /// itself is arranged outside this file, per package; this records what was last arranged.
    #[serde(default)]
    pub start_at_login: bool,
}

/// Notification configuration (Notification portal)
///
/// Controls which server events trigger desktop notifications.
/// Only effective in the Snap and the Flatpak; native installs use logs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    /// Notify on server errors (default: true)
    #[serde(default = "default_true")]
    pub on_error: bool,

    /// Notify on certificate expiry warnings (default: true)
    #[serde(default = "default_true")]
    pub on_cert_expiry: bool,

    /// Notify when a client connects to this desktop and when it leaves (default: true)
    #[serde(default = "default_true")]
    pub on_connect: bool,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            on_error: true,
            on_cert_expiry: true,
            on_connect: true,
        }
    }
}

/// Monitoring and metrics exposure configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitoringConfig {
    /// Enable performance snapshot collection
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Interval for periodic performance snapshots (seconds).
    /// Controls D-Bus PerformanceUpdated signal frequency.
    #[serde(default = "default_snapshot_interval")]
    pub snapshot_interval_secs: u32,

    /// Serve Prometheus `/metrics` and a JSON `/health` over HTTP at `metrics_bind`. Off by
    /// default; needs a build with the `metrics-server` feature.
    #[serde(default)]
    pub metrics_endpoint: bool,

    /// Bind address for the HTTP metrics server (Prometheus + /health).
    #[serde(default = "default_metrics_bind")]
    pub metrics_bind: String,
}

fn default_snapshot_interval() -> u32 {
    5
}

fn default_metrics_bind() -> String {
    "127.0.0.1:9100".to_string()
}

impl Default for MonitoringConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            snapshot_interval_secs: default_snapshot_interval(),
            metrics_endpoint: false,
            metrics_bind: default_metrics_bind(),
        }
    }
}

// =============================================================================
// Encoder diagnostics (Option A always-on; B and D opt-in here)
// =============================================================================

/// Encoder diagnostics — off by default. Opt-in for debugging encoder output.
///
/// `dump_h264_to`: when set, every encoded frame's raw Annex B bytes are
/// appended to this file. The result is a valid H.264 elementary stream that
/// can be analyzed offline with `ffmpeg -i <file> -f null -` or `ffprobe`.
/// With AVC444 the Aux view, a second stream, goes to the same path with
/// `.aux` added. One file (or pair) per server start; rotate manually if it
/// grows large.
///
/// `decode_self_test`: when true, every encoded frame is also decoded by an
/// in-process OpenH264 decoder. Decoder rejection emits a WARN with bytes
/// length and frame label. Confirms that the encoder produced parseable
/// H.264 independent of any RDP client's decoder.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DiagnosticsConfig {
    /// Path to a file that will receive raw Annex B H.264 bytes for every
    /// encoded frame (Main stream for AVC444, single stream for AVC420; the
    /// AVC444 Aux stream goes to this path with `.aux` added).
    /// `None` disables. Parent directory must exist.
    #[serde(default)]
    pub dump_h264_to: Option<std::path::PathBuf>,

    /// Pass every encoded frame through an in-process OpenH264 decoder.
    /// `false` disables. Cost: one extra decode per encode.
    #[serde(default)]
    pub decode_self_test: bool,
}

/// Automated mitigations applied at startup for known-risky capability
/// combinations detected by capability probing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CapabilitiesConfig {
    /// When capability probing detects the hardware encoding GPU differs
    /// from the desktop's display GPU (the "Hardware encoding GPU"
    /// degradation), automatically apply the known `GSK_RENDERER=cairo`
    /// workaround for the GTK4 crash risk that mismatch causes: write
    /// `~/.config/environment.d/99-lamco-no-3d-gpu-mismatch.conf` for future
    /// logins, and `systemctl --user set-environment` it for the current
    /// session. Default on; disable if you manage `GSK_RENDERER` yourself.
    #[serde(default = "default_auto_mitigate_gpu_mismatch")]
    pub auto_mitigate_gpu_mismatch: bool,
}

fn default_auto_mitigate_gpu_mismatch() -> bool {
    true
}

impl Default for CapabilitiesConfig {
    fn default() -> Self {
        Self {
            auto_mitigate_gpu_mismatch: default_auto_mitigate_gpu_mismatch(),
        }
    }
}

fn default_log_filter() -> String {
    "info".to_string()
}

impl Default for GuiStateConfig {
    fn default() -> Self {
        Self {
            expert_mode: false,
            egfx_expert_mode: false,
            video_pipeline_expanded: false,
            adaptive_fps_expanded: true,
            latency_expanded: true,
            damage_tracking_expanded: true,
            hardware_encoding_expanded: true,
            display_expanded: true,
            advanced_video_expanded: false,
            cursor_expanded: true,
            cursor_predictor_expanded: false,
            multimon_expanded: false,
            logging_expanded: false,
            log_auto_scroll: true,
            log_filter_level: "info".to_string(),
            close_stops_server: true,
            start_at_login: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compositor::CompositorType;

    #[test]
    fn input_protocol_auto_selects_libei_for_gnome() {
        let config = InputConfig::default();
        let gnome = CompositorType::Gnome {
            version: Some("46.0".to_string()),
        };
        assert!(config.resolve_for_compositor(&gnome));
    }

    #[test]
    fn input_protocol_auto_selects_wlr_for_wlroots() {
        let config = InputConfig::default();
        let sway = CompositorType::Sway {
            version: Some("1.10".to_string()),
        };
        let labwc = CompositorType::Wlroots {
            name: "labwc".to_string(),
        };
        let niri = CompositorType::Niri {
            version: Some("0.1.9".to_string()),
        };
        assert!(!config.resolve_for_compositor(&sway));
        assert!(!config.resolve_for_compositor(&labwc));
        assert!(!config.resolve_for_compositor(&niri));
    }

    #[test]
    fn input_protocol_auto_selects_libei_for_kde() {
        let config = InputConfig::default();
        let kde = CompositorType::Kde {
            version: Some("6.6".to_string()),
        };
        assert!(config.resolve_for_compositor(&kde));
    }

    #[test]
    fn input_protocol_auto_selects_libei_for_cosmic() {
        // COSMIC has no wlr-virtual-pointer and cannot gain one (Smithay #1350), so EIS is
        // its only portal-mediated input path. Resolving to wlr here would leave every
        // strategy unselectable the moment COSMIC ships its RemoteDesktop portal, dropping
        // the session to view-only.
        let config = InputConfig::default();
        assert!(config.resolve_for_compositor(&CompositorType::Cosmic));
    }

    #[test]
    fn input_protocol_explicit_overrides_auto() {
        let mut config = InputConfig::default();

        config.input_protocol = "wlr".to_string();
        let gnome = CompositorType::Gnome { version: None };
        assert!(!config.resolve_for_compositor(&gnome));

        config.input_protocol = "libei".to_string();
        let sway = CompositorType::Sway { version: None };
        assert!(config.resolve_for_compositor(&sway));
    }

    #[test]
    fn legacy_use_libei_migration() {
        // Legacy config with use_libei: true should map to libei
        let config = InputConfig {
            input_protocol: "auto".to_string(),
            use_libei: Some(true),
            keyboard_layout: "auto".to_string(),
            enable_touch: false,
        };
        assert_eq!(config.effective_protocol(), "libei");

        // Legacy config with use_libei: false should map to wlr
        let config = InputConfig {
            input_protocol: "auto".to_string(),
            use_libei: Some(false),
            keyboard_layout: "auto".to_string(),
            enable_touch: false,
        };
        assert_eq!(config.effective_protocol(), "wlr");

        // New config without legacy field stays auto
        let config = InputConfig::default();
        assert_eq!(config.effective_protocol(), "auto");
    }

    #[test]
    fn udp_transport_disabled_by_default() {
        assert!(!UdpTransportConfig::default().enabled);
    }

    #[test]
    fn udp_transport_bind_addr_defaults_to_listen_addr() {
        let config = UdpTransportConfig::default();
        assert_eq!(
            config.resolve_bind_addr("127.0.0.1:3389"),
            Some("127.0.0.1:3389".parse().unwrap())
        );
    }

    #[test]
    fn udp_transport_bind_addr_override_takes_precedence() {
        let config = UdpTransportConfig {
            bind_addr: Some("0.0.0.0:4000".to_string()),
            ..UdpTransportConfig::default()
        };
        assert_eq!(
            config.resolve_bind_addr("127.0.0.1:3389"),
            Some("0.0.0.0:4000".parse().unwrap())
        );
    }

    #[test]
    fn udp_transport_bind_addr_invalid_listen_addr_returns_none() {
        let config = UdpTransportConfig::default();
        assert_eq!(config.resolve_bind_addr("not-an-address"), None);
    }
}
