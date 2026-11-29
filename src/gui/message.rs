//! GUI Message types for the lamco-rdp-server configuration GUI
//!
//! All user interactions and async events are represented as messages.

use std::path::PathBuf;

use crate::{
    config::Config,
    gui::state::{
        CapabilityDegradation, DetectedCapabilities, GpuInfo, ServerStatus, Tab, TabCategory,
        ValidationResult,
    },
};

/// Main application message type
#[derive(Debug, Clone)]
pub enum Message {
    /// No-op (used for async tasks that report via logging, not GUI)
    Noop,
    /// Switch to a different tab
    TabSelected(Tab),
    /// Select a category (switches to first tab in that category)
    CategorySelected(TabCategory),

    /// Listen address IP changed
    ServerListenAddrChanged(String),
    /// Listen address port changed
    ServerPortChanged(String),
    /// Maximum connections changed
    ServerMaxConnectionsChanged(String),
    /// Session timeout changed
    ServerSessionTimeoutChanged(String),
    /// Use XDG Portals toggled
    ServerUsePortalsToggled(bool),
    /// View-only mode toggled (video only, no input/clipboard)
    ServerViewOnlyToggled(bool),
    ServerDesktopOnConnectToggled(bool),
    ServerReleaseWhenIdleToggled(bool),
    ServerUnlockOnSignInToggled(bool),
    ServerPreferNoDialogToggled(bool),
    /// UDP multitransport sideband toggled
    ServerUdpTransportToggled(bool),
    /// UDP multitransport bind address changed (empty = listen address)
    ServerUdpBindAddrChanged(String),

    /// Certificate path changed
    SecurityCertPathChanged(String),
    /// Browse for certificate file
    SecurityBrowseCert,
    /// Certificate file selected
    SecurityCertSelected(Option<PathBuf>),
    /// Key path changed
    SecurityKeyPathChanged(String),
    /// Browse for key file
    SecurityBrowseKey,
    /// Key file selected
    SecurityKeySelected(Option<PathBuf>),
    /// Generate self-signed certificate requested
    SecurityGenerateCert,
    /// Certificate generation dialog - common name changed
    CertGenCommonNameChanged(String),
    /// Certificate generation dialog - organization changed
    CertGenOrganizationChanged(String),
    /// Certificate generation dialog - valid days changed
    CertGenValidDaysChanged(String),
    /// Certificate generation confirmed
    CertGenConfirm,
    /// Certificate generation cancelled
    CertGenCancel,
    /// Certificate generation completed
    CertGenCompleted(Result<(), String>),
    /// Security mode changed ("tls", "hybrid", "auto")
    SecurityModeChanged(String),
    /// Auth method changed
    SecurityAuthMethodChanged(String),
    /// Require TLS 1.3 toggled
    SecurityRequireTls13Toggled(bool),
    /// NLA username typed; empty turns NLA credentials off
    SecurityNlaUsernameChanged(String),
    /// NLA password typed (kept only until it's stored)
    SecurityNlaPasswordInput(String),
    /// Store the typed NLA password in the secret store
    SecurityNlaPasswordStore,
    /// Remove the stored NLA password
    SecurityNlaPasswordClear,
    /// Whether a password is stored, after a check, a store or a clear
    SecurityNlaPasswordStatus(Result<bool, String>),
    /// Grant or withdraw KDE's pre-authorisation of remote control
    ServerKdePreauthToggled(bool),
    /// What the permission store now says about it
    ServerKdePreauthStatus(Result<bool, String>),
    /// Secret portal use (Flatpak)
    SecuritySecretPortalChanged(crate::config::SecretPortalMode),

    /// Target FPS changed (slider)
    VideoTargetFpsChanged(u32),
    /// Cursor mode changed
    VideoCursorModeChanged(String),

    /// Capture protocol changed (auto/ext/wlr)
    CaptureProtocolChanged(String),
    /// Allow capture protocol fallback toggled
    CaptureAllowFallbackToggled(bool),
    /// Ext-capture handshake timeout changed
    CaptureHandshakeTimeoutChanged(String),

    /// Toggle video pipeline section expanded
    VideoPipelineToggleExpanded,

    ProcessorMaxQueueDepthChanged(String),
    ProcessorAdaptiveQualityToggled(bool),
    ProcessorDamageThresholdChanged(f32),
    ProcessorDropOnFullQueueToggled(bool),
    ProcessorEnableMetricsToggled(bool),

    // Dispatcher config
    DispatcherChannelSizeChanged(String),
    DispatcherPriorityDispatchToggled(bool),
    DispatcherMaxFrameAgeChanged(String),
    DispatcherEnableBackpressureToggled(bool),
    DispatcherHighWaterMarkChanged(f32),
    DispatcherLowWaterMarkChanged(f32),
    DispatcherLoadBalancingToggled(bool),

    // Converter config
    ConverterBufferPoolSizeChanged(String),
    ConverterEnableSimdToggled(bool),
    ConverterDamageThresholdChanged(f32),
    ConverterEnableStatisticsToggled(bool),

    /// Input protocol changed (auto/libei/wlr)
    InputProtocolChanged(String),
    /// Keyboard layout changed
    InputKeyboardLayoutChanged(String),
    /// Enable touch toggled
    InputEnableTouchToggled(bool),

    /// Clipboard enabled toggled
    ClipboardEnabledToggled(bool),
    /// Max clipboard size changed
    ClipboardMaxSizeChanged(String),
    /// Rate limit changed
    ClipboardRateLimitChanged(String),
    /// Where pasted files are kept
    ClipboardPastedFilesChanged(crate::config::PastedFileStorage),
    /// How many hours pasted files are kept (text field)
    ClipboardPastedFileHoursChanged(String),
    /// Allowed MIME types changed (newline-separated text)
    ClipboardAllowedTypesChanged(String),
    /// Clipboard preset selected
    ClipboardPresetSelected(ClipboardPreset),

    /// Audio enabled toggled
    AudioEnabledToggled(bool),
    AudioInputEnabledToggled(bool),
    AudioInputSampleRateChanged(u32),
    AudioInputChannelsChanged(u8),
    AudioInputFrameMsChanged(u32),
    /// Audio codec changed
    AudioCodecChanged(String),
    /// Audio sample rate changed
    AudioSampleRateChanged(u32),
    /// Audio channels changed
    AudioChannelsChanged(u8),
    /// Audio frame duration changed
    AudioFrameMsChanged(u32),
    /// OPUS bitrate changed (in kbps, stored as bps)
    AudioOpusBitrateChanged(String),

    /// Multi-monitor enabled toggled
    MultimonEnabledToggled(bool),
    /// Max monitors changed
    MultimonMaxMonitorsChanged(String),
    /// Multi-monitor preset selected
    MultimonPresetSelected(MultimonPreset),

    /// Performance preset selected
    PerformancePresetSelected(PerformancePreset),

    // Base performance
    PerformanceEncoderThreadsChanged(String),
    PerformanceNetworkThreadsChanged(String),
    PerformanceBufferPoolSizeChanged(String),
    PerformanceZeroCopyToggled(bool),

    /// Monitoring/metrics collection toggled
    MonitoringEnabledToggled(bool),
    /// Performance snapshot interval changed
    MonitoringSnapshotIntervalChanged(String),
    /// Prometheus/health HTTP bind address changed
    MonitoringMetricsBindChanged(String),
    /// Prometheus/health HTTP endpoint switched on or off
    MonitoringMetricsEndpointToggled(bool),

    // Adaptive FPS section toggle
    PerformanceAdaptiveFpsToggleExpanded,
    AdaptiveFpsEnabledToggled(bool),
    PerformanceHealthAwareBackoffToggled(bool),
    AdaptiveFpsMinFpsChanged(u32),
    AdaptiveFpsMaxFpsChanged(u32),
    AdaptiveFpsHighActivityChanged(f32),
    AdaptiveFpsMediumActivityChanged(f32),
    AdaptiveFpsLowActivityChanged(f32),

    // Latency section toggle
    PerformanceLatencyToggleExpanded,
    LatencyModeChanged(String),
    LatencyInteractiveDelayChanged(String),
    LatencyBalancedDelayChanged(String),
    LatencyQualityDelayChanged(String),
    LatencyBalancedThresholdChanged(f32),
    LatencyQualityThresholdChanged(f32),

    /// Log level changed
    LoggingLevelChanged(String),
    /// Log directory changed
    LoggingLogDirChanged(String),
    /// Browse for log directory
    LoggingBrowseLogDir,
    /// Log directory selected
    LoggingLogDirSelected(Option<PathBuf>),
    /// Result of the startup check for a FileChooser portal (file-browse support)
    FileDialogPortalChecked(bool),
    /// Metrics enabled toggled
    LoggingMetricsToggled(bool),
    /// Clear log directory (set to None)
    LoggingClearLogDir,

    /// EGFX enabled toggled
    EgfxEnabledToggled(bool),
    /// EGFX quality preset selected
    EgfxPresetSelected(EgfxPreset),
    /// Toggle expert mode
    EgfxToggleExpertMode,

    EgfxH264BitrateChanged(String),
    EgfxZgfxCompressionChanged(String),
    EgfxMaxFramesInFlightChanged(String),
    EgfxFrameAckTimeoutChanged(String),
    EgfxPeriodicIdrIntervalChanged(String),
    EgfxCodecChanged(String),
    EgfxH264ContentModeChanged(String),

    // Quality parameters
    EgfxQpMinChanged(String),
    EgfxQpMaxChanged(String),
    EgfxQpDefaultChanged(String),

    // Adaptive bitrate (network-aware encoding adaptation)
    EncodingAdaptationEnabledToggled(bool),
    EncodingAdaptationMinBitrateChanged(String),
    MulticodecEnabledToggled(bool),
    MulticodecH264EnterMsChanged(String),
    MulticodecH264LeaveMsChanged(String),
    MulticodecLargeChangePercentChanged(String),
    MulticodecLosslessTileMaxBytesChanged(String),
    MulticodecRefreshKbpsChanged(String),
    MulticodecSettleMsChanged(String),
    EncodingAdaptationMaxBitrateChanged(String),
    EncodingAdaptationBandwidthWindowChanged(String),
    EncodingAdaptationCongestionSignalChanged(String),
    EncodingAdaptationCongestionPersistenceChanged(String),
    EncodingAdaptationCongestionRttFloorChanged(String),
    EncodingAdaptationBandwidthMinSamplesChanged(String),
    EncodingAdaptationBaseQpChanged(String),
    EncodingAdaptationMinQpChanged(String),
    EncodingAdaptationMaxQpChanged(String),

    // AVC444 configuration
    EgfxAvc444EnabledToggled(bool),
    EgfxAvc444AuxBitrateRatioChanged(f32),
    EgfxColorMatrixChanged(String),
    EgfxColorRangeChanged(String),

    // AVC444 Aux Omission
    EgfxAvc444EnableAuxOmissionToggled(bool),
    EgfxAvc444MaxAuxIntervalChanged(String),
    EgfxAvc444AuxChangeThresholdChanged(f32),
    EgfxAvc444ForceAuxIdrToggled(bool),

    /// Toggle damage tracking section expanded
    DamageTrackingToggleExpanded,
    /// Damage tracking preset selected
    DamageTrackingPresetSelected(DamageTrackingPreset),

    DamageTrackingEnabledToggled(bool),
    DamageTrackingMethodChanged(String),
    DamageTrackingTileSizeChanged(String),
    DamageTrackingDiffThresholdChanged(f32),
    DamageTrackingPixelThresholdChanged(String),
    DamageTrackingMergeDistanceChanged(String),
    DamageTrackingMinRegionAreaChanged(String),
    DamageTrackingHintDistrustThresholdChanged(String),
    DamageTrackingHintDistrustConsecutiveSamplesChanged(String),

    /// Toggle hardware encoding section expanded
    HardwareEncodingToggleExpanded,

    HardwareEncodingEnabledToggled(bool),
    HardwareEncodingVaapiDeviceChanged(String),
    HardwareEncodingFallbackToSoftwareToggled(bool),
    HardwareEncodingQualityPresetChanged(String),
    HardwareEncodingBackendMovedUp(usize),
    HardwareEncodingBackendRemoved(usize),
    HardwareEncodingBackendAdded(String),

    /// Toggle display section expanded
    DisplayToggleExpanded,
    /// Toggle multimon sub-section expanded
    MultimonToggleExpanded,

    DisplayAllowResizeToggled(bool),
    DisplayResizeDrivesOutputModeToggled(bool),
    DisplayAllowedResolutionsChanged(String),
    DisplayDpiAwareToggled(bool),
    DisplayFrameTransformChanged(String),

    /// Toggle advanced video section expanded
    AdvancedVideoToggleExpanded,

    AdvancedVideoEnableFrameSkipToggled(bool),
    AdvancedVideoSceneChangeThresholdChanged(f32),
    AdvancedVideoIntraRefreshIntervalChanged(String),
    AdvancedVideoEnableAdaptiveQualityToggled(bool),

    /// Toggle logging section expanded
    LoggingToggleExpanded,

    /// Toggle cursor section expanded
    CursorToggleExpanded,
    /// Toggle predictor sub-section expanded
    CursorPredictorToggleExpanded,

    CursorModeChanged(String),
    CursorAutoModeToggled(bool),
    CursorPredictiveThresholdChanged(String),
    CursorUpdateFpsChanged(String),

    // Predictor config
    PredictorHistorySizeChanged(String),
    PredictorLookaheadMsChanged(String),
    PredictorVelocitySmoothingChanged(f32),
    PredictorAccelerationSmoothingChanged(f32),
    PredictorMaxPredictionDistanceChanged(String),
    PredictorMinVelocityThresholdChanged(String),
    PredictorStopConvergenceRateChanged(f32),

    /// Load configuration from file
    LoadConfig,
    /// Browse for config file
    BrowseConfigFile,
    /// Config file selected
    ConfigFileSelected(Option<PathBuf>),
    /// A config file was read for editing (its path and contents)
    ConfigLoaded(Result<(PathBuf, crate::gui::file_ops::LoadedFile), String>),
    /// Save configuration
    SaveConfig,
    /// Save configuration as
    SaveConfigAs,
    /// Configuration saved (None when Save As was cancelled)
    ConfigSaved(Result<Option<crate::gui::file_ops::SavedFile>, String>),
    /// The file couldn't be read: keep a copy of it and edit the defaults, to save over it
    StartFromDefaults,
    /// Restore all settings to defaults
    RestoreDefaults,
    /// Defaults restored
    DefaultsRestored(Result<Config, String>),

    /// The running server's build arrived over D-Bus, or why it didn't
    ServerBuildFetched(Result<crate::build_info::BuildInfo, String>),

    /// Start server (tries D-Bus first, falls back to spawn)
    StartServer,
    /// Stop server (disconnects from D-Bus or stops process)
    StopServer,
    /// Restart server
    RestartServer,
    /// Try to connect to existing D-Bus server
    TryDbusConnect,
    /// D-Bus connection result
    DbusConnectResult(Result<(), String>),
    /// Server status updated (from IPC)
    ServerStatusUpdated(ServerStatus),
    /// Async server connection attempt completed (D-Bus-first, then spawn)
    ServerConnectResult(Result<(), String>),
    /// Server process exited
    ServerExited(Option<i32>),
    /// Server log line received
    ServerLogReceived(String, crate::gui::state::LogLevel),
    /// D-Bus health check result (true = server still alive)
    DbusHealthCheck(bool),
    /// D-Bus signal: server state changed (old_status, new_status, message)
    DbusServerStateChanged(String, String, String),
    /// D-Bus signal: client connected (client_id, peer_address)
    DbusClientConnected(String, String),
    /// D-Bus signal: client disconnected (client_id, reason)
    DbusClientDisconnected(String, String),
    /// D-Bus signal: config reloaded on server side
    DbusConfigReloaded(bool),

    /// Validate current configuration
    ValidateConfig,
    /// Validation completed
    ValidationComplete(ValidationResult),

    /// Refresh capability detection
    RefreshCapabilities,
    /// Capabilities detected
    CapabilitiesDetected(Result<DetectedCapabilities, String>),
    /// Detect available GPUs for hardware encoding
    VideoDetectGpus,
    /// GPUs detected
    GpusDetected(Vec<GpuInfo>),
    /// Export capabilities to file
    ExportCapabilities,
    /// Capabilities exported
    CapabilitiesExported(Result<PathBuf, String>),
    /// Live capability degradations fetched from the running server over
    /// D-Bus (empty when not connected via D-Bus, or nothing is degraded)
    CapabilityDegradationsFetched(Vec<CapabilityDegradation>),

    /// New log line received
    LogLineReceived(String),
    /// Clear log buffer
    ClearLogs,
    /// Toggle log auto-scroll
    ToggleLogAutoScroll,
    /// Log filter level changed
    LogFilterLevelChanged(String),
    /// Export logs to file
    ExportLogs,

    /// Notify-on-error toggled (Flatpak portal notifications)
    NotificationsOnErrorToggled(bool),
    /// Notify-on-certificate-expiry toggled
    NotificationsOnCertExpiryToggled(bool),
    NotificationsOnConnectToggled(bool),

    /// Show info message
    ShowInfo(String),
    /// Show warning message
    ShowWarning(String),
    /// Show error message
    ShowError(String),
    /// Dismiss message
    DismissMessage(usize),
    /// Toggle expert mode globally
    ToggleExpertMode,
    /// Toggle close behavior (close GUI only vs stop server)
    ToggleCloseStopsServer(bool),
    ToggleStartAtLogin(bool),
    /// The outcome of arranging (or removing) the start at login: the state now in force, or why it failed.
    StartAtLoginApplied(Result<bool, String>),
    /// Window close requested
    WindowCloseRequested,
    /// Confirm discard changes dialog
    ConfirmDiscardChanges,
    /// Save changes and exit
    SaveAndExit,
    /// Cancel discard changes dialog
    CancelDiscardChanges,

    /// Live metrics update from D-Bus PerformanceUpdated signal
    LiveMetricsUpdated {
        fps: u32,
        latency_ms: f32,
        queue_depth: u32,
        encoder_backend: String,
        activity_level: String,
        current_qp: u32,
        adaptation_enabled: bool,
        damage_source: String,
        sensor_count: u32,
        bitrate_kbps: u32,
        bandwidth_kbps_raw: u32,
        bandwidth_kbps_filtered: u32,
        health_video: String,
        health_input: String,
        health_clipboard: String,
        health_session: String,
    },

    /// Periodic tick for updates (e.g., log tail, status poll)
    Tick,
    /// Poll server logs from background process
    PollServerLogs,

    /// Check certificates on startup
    CheckCertificates,
    /// First-run: generate self-signed certificates
    FirstRunGenerateCerts,
    /// First-run: user will provide their own certificates
    FirstRunProvideCerts,
    /// First-run: dismiss the dialog (don't generate)
    FirstRunDismiss,
    /// First-run certificate generation completed
    FirstRunCertsGenerated(Result<(), String>),
}

/// Clipboard preset configurations
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardPreset {
    /// Text only: plain, HTML and rich text, no images or files
    TextOnly,
    /// Text and images, no files
    TextAndImages,
    /// All types (empty allowed_types = all)
    All,
}

impl ClipboardPreset {
    /// The allowed_types list for the preset. Each entry admits its whole kind (see
    /// `clipboard::type_filter`), so text/uri-list would let files through and image/png admits
    /// every image type.
    pub fn to_mime_types(self) -> Vec<String> {
        let text = ["text/plain", "text/html", "text/rtf"];
        match self {
            Self::TextOnly => text.iter().map(|t| (*t).to_string()).collect(),
            Self::TextAndImages => text
                .iter()
                .chain(&["image/png"])
                .map(|t| (*t).to_string())
                .collect(),
            Self::All => vec![], // Empty = all types allowed
        }
    }
}

/// Performance preset configurations
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerformancePreset {
    /// Interactive: <50ms latency, 60fps, gaming/CAD
    Interactive,
    /// Balanced: <100ms latency, 30fps, general desktop
    Balanced,
    /// Quality: <300ms latency, best quality
    Quality,
}

impl std::fmt::Display for PerformancePreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interactive => write!(f, "Interactive"),
            Self::Balanced => write!(f, "Balanced"),
            Self::Quality => write!(f, "Quality"),
        }
    }
}

/// EGFX quality preset configurations
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgfxPreset {
    /// Speed: 3Mbps, fast encoding
    Speed,
    /// Balanced: 5Mbps, good quality
    Balanced,
    /// Quality: 10Mbps, best quality
    Quality,
}

impl std::fmt::Display for EgfxPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Speed => write!(f, "Speed"),
            Self::Balanced => write!(f, "Balanced"),
            Self::Quality => write!(f, "Quality"),
        }
    }
}

/// Damage tracking sensitivity presets
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DamageTrackingPreset {
    /// Text work: Maximum sensitivity for typing detection
    TextWork,
    /// General: Balanced sensitivity
    General,
    /// Video: Less sensitive, prioritize bandwidth
    Video,
}

impl std::fmt::Display for DamageTrackingPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TextWork => write!(f, "Text Work"),
            Self::General => write!(f, "General"),
            Self::Video => write!(f, "Video"),
        }
    }
}

/// Multi-monitor preset configurations
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultimonPreset {
    /// Single monitor only
    Single,
    /// Dual monitor setup
    Dual,
    /// Triple monitor setup
    Triple,
    /// Quad monitor setup (max for most RDP clients)
    Quad,
    /// Custom (user-defined)
    Custom,
}

impl std::fmt::Display for MultimonPreset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Single => write!(f, "Single Monitor"),
            Self::Dual => write!(f, "Dual Monitors"),
            Self::Triple => write!(f, "Triple Monitors"),
            Self::Quad => write!(f, "Quad Monitors"),
            Self::Custom => write!(f, "Custom"),
        }
    }
}

#[cfg(test)]
mod preset_tests {
    use super::ClipboardPreset;
    use crate::clipboard::type_filter::{Kind, TypeFilter};

    #[test]
    fn presets_admit_only_their_kinds() {
        let text = TypeFilter::from_allowed_types(&ClipboardPreset::TextOnly.to_mime_types());
        assert!(text.allows(Kind::Text) && text.allows(Kind::Html) && text.allows(Kind::Rtf));
        assert!(!text.allows(Kind::Image) && !text.allows(Kind::Files));

        let images =
            TypeFilter::from_allowed_types(&ClipboardPreset::TextAndImages.to_mime_types());
        assert!(images.allows(Kind::Text) && images.allows(Kind::Image));
        assert!(!images.allows(Kind::Files));

        assert!(!TypeFilter::from_allowed_types(&ClipboardPreset::All.to_mime_types()).restricts());
    }
}
