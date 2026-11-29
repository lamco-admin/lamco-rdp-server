//! Session Health Subsystem
//!
//! **Execution Path:** Cross-cutting (all session strategies)
//! **Status:** Active (v1.5.0+)
//! **Platform:** Universal
//!
//! Provides runtime liveness monitoring for all session subsystems (video, input,
//! clipboard, session lifecycle). Complements the `ServiceRegistry`, which tracks
//! static capabilities detected at startup — this module tracks whether those
//! capabilities are currently functioning.
//!
//! # Architecture
//!
//! ```text
//! D-Bus Signals / Stream Events
//!   Portal Closed ──────┐
//!   Mutter Closed ──────┤
//!   NameOwnerChanged ───┤     ┌──────────────────┐
//!   EIS stream EOF ─────┤     │                  │
//!                       ├────▶│  Health Monitor   │──▶ watch<SessionHealthState>
//!   PipeWire state ─────┤     │  Task             │
//!   Input errors ───────┤     │                  │
//!   Clipboard errors ───┘     └──────────────────┘
//! ```
//!
//! Three primitives:
//! - `tokio::sync::watch<SessionHealthState>` — broadcasts health to subscribers
//! - `tokio::sync::mpsc<HealthEvent>` — subsystems report events to monitor
//! - `Arc<AtomicBool>` — backwards-compatible `session_valid` mirror

pub mod compositor_health;
pub mod compositor_watcher;
mod monitor;
pub mod performance;
pub mod sensors;
pub mod snapshot_collector;

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub use monitor::SessionHealthMonitor;

/// Health of a single subsystem
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubsystemHealth {
    /// Operating normally
    Healthy,
    /// Impaired but functional (e.g., PipeWire paused, clipboard degraded)
    Degraded(String),
    /// Not working — recovery may be possible
    Failed(String),
    /// Not applicable in this session configuration (e.g., clipboard on view-only)
    NotApplicable,
}

impl SubsystemHealth {
    pub fn is_healthy(&self) -> bool {
        matches!(self, Self::Healthy | Self::NotApplicable)
    }

    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

impl fmt::Display for SubsystemHealth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Healthy => write!(f, "healthy"),
            Self::Degraded(reason) => write!(f, "degraded: {reason}"),
            Self::Failed(reason) => write!(f, "failed: {reason}"),
            Self::NotApplicable => write!(f, "not applicable"),
        }
    }
}

/// Aggregated session health
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHealthState {
    /// PipeWire stream liveness
    pub video: SubsystemHealth,
    /// Input injection liveness (Portal D-Bus / EIS / Wayland)
    pub input: SubsystemHealth,
    /// Clipboard provider liveness
    pub clipboard: SubsystemHealth,
    /// Portal/Mutter session object validity
    pub session: SubsystemHealth,
    /// Computed from individual subsystems
    pub overall: OverallHealth,
}

impl Default for SessionHealthState {
    fn default() -> Self {
        Self {
            video: SubsystemHealth::Healthy,
            input: SubsystemHealth::Healthy,
            clipboard: SubsystemHealth::Healthy,
            session: SubsystemHealth::Healthy,
            overall: OverallHealth::Healthy,
        }
    }
}

impl SessionHealthState {
    /// Recompute `overall` from individual subsystem states
    fn recompute_overall(&mut self) {
        if self.session.is_failed() {
            // Session destruction is fatal — everything depends on it
            self.overall = OverallHealth::Invalid;
        } else if self.video.is_failed() || self.input.is_failed() {
            // Core subsystem failure
            self.overall = OverallHealth::Invalid;
        } else if !self.video.is_healthy()
            || !self.input.is_healthy()
            || !self.clipboard.is_healthy()
            || !self.session.is_healthy()
        {
            self.overall = OverallHealth::Degraded;
        } else {
            self.overall = OverallHealth::Healthy;
        }
    }
}

/// Overall health computed from subsystem states
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverallHealth {
    /// All subsystems healthy
    Healthy,
    /// Some subsystems degraded but session usable
    Degraded,
    /// Session invalid — recovery or teardown needed
    Invalid,
    /// Recovery in progress
    Recovering,
}

impl fmt::Display for OverallHealth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Healthy => write!(f, "healthy"),
            Self::Degraded => write!(f, "degraded"),
            Self::Invalid => write!(f, "invalid"),
            Self::Recovering => write!(f, "recovering"),
        }
    }
}

/// Events reported by subsystems to the health monitor
#[derive(Debug, Clone)]
pub enum HealthEvent {
    /// Portal or Mutter session was closed by the compositor
    SessionClosed { reason: String },

    /// Portal session reported invalid via D-Bus error
    SessionInvalidated { reason: String },

    /// PipeWire stream state changed
    VideoStreamStateChanged { state: VideoStreamState },

    /// No video frames received for an extended period while stream is active
    VideoFrameStalled {
        /// How long since the last frame, in milliseconds
        stall_duration_ms: u64,
    },

    /// Video capture never produced any frames within the expected startup period.
    /// Unlike `VideoFrameStalled` (which fires after frames stop), this fires
    /// when frames never started -- e.g., ext-capture handshake succeeded but
    /// no pixel data was ever delivered.
    VideoFrameNeverStarted {
        /// How long we waited before declaring failure, in milliseconds
        elapsed_ms: u64,
    },

    /// Video frame timing recovered after a stall
    VideoFrameResumed,

    /// The compositor is delivering buffers flagged `SPA_CHUNK_FLAG_CORRUPTED`
    /// in bulk. Unlike a stall, this is not idle-ambiguous: the compositor is
    /// producing buffers and marking every one of them unusable, which is the
    /// signature of the Mutter direct-scanout screencast freeze
    /// (GNOME/mutter#3903) and points at the compositor rather than at us.
    VideoFramesCorrupted {
        /// Corrupted frames counted in the measurement window
        count: u32,
        /// Length of that window, in milliseconds
        window_ms: u64,
    },

    /// The EGFX flow controller broke a frame-ack stall: the client stopped
    /// acknowledging frames while frames were outstanding (a decoder stall or a
    /// dropped ack, unlike an idle desktop which has nothing outstanding), so
    /// the encoder was resumed and an IDR forced. Distinct from
    /// `VideoFrameStalled`, which is idle-ambiguous and stays informational.
    VideoAckStalled {
        /// How long the client left the frame unacked before recovery, in ms
        stalled_ms: u64,
    },

    /// Input injection failed with a transient or permanent error
    InputFailed { reason: String, permanent: bool },

    /// Input recovered after prior failure
    InputRecovered,

    /// Clipboard provider health check failed
    ClipboardFailed { reason: String },

    /// Clipboard provider recovered
    ClipboardRecovered,

    /// Compositor D-Bus name disappeared (restart or crash)
    CompositorLost { bus_name: String },

    /// The capture was rebuilt on a new compositor session after the previous one was lost
    /// (bug 47): The session and the input and clipboard that depend on it work again.
    SessionRecovered,

    /// A desktop session's capture was attached. `producer_watched` says whether a capture
    /// stream that stops for good counts as a lost session: True where the stream comes from a
    /// portal's ScreenCast, whose backend can die without anything else telling the server.
    CaptureAttached { producer_watched: bool },

    /// The server took a capture stream down itself (idle release, a rebuild, a new session), so
    /// the stream's pause that follows is not a lost producer.
    CaptureReleased,

    /// A capture stream that had been streaming stayed paused past
    /// the monitor's limit (5 s): Its producer is gone (xdg-desktop-portal-wlr exits on a
    /// protocol error when Sway's output changes, and inside a Flatpak or Snap the backend's
    /// bus name, which would otherwise say so, can't be seen).
    CaptureProducerLost { paused_ms: u64 },

    /// EIS event stream ended (device loss)
    EisStreamEnded { reason: String },

    /// EIS session recovered after socket death (compositor idle timeout)
    EisStreamRecovered,

    /// A subsystem is not available in this session configuration
    SubsystemNotAvailable { subsystem: String },

    /// The pointer input backend a session settled on at startup (e.g.
    /// "wlr-virtual-pointer", "uinput", "none"). Fired once per session so a
    /// fleet-scale audit can tell which sessions are relying on a fallback
    /// path without grepping logs.
    InputBackendSelected { backend: String },

    /// EGFX DVC channel closed — H.264 delivery interrupted.
    /// The client may fall back to V8 bitmap mode if supported.
    EgfxChannelClosed { reason: String },

    /// EGFX DVC channel ready — H.264 delivery can begin.
    /// Fired when capabilities are negotiated AND a surface exists.
    EgfxChannelReady { version: String },

    /// A served client disconnected. Its channels close while it still counts
    /// as connected, so their closure reads as a degradation until this ends
    /// the connection's share of video health.
    ClientDisconnected,

    /// Compositor-supplied video damage-region hints diverged from the
    /// server's own pixel-diff calibration probe by more than the
    /// configured threshold for several consecutive samples. The server
    /// has switched to pixel-diff as the primary damage source for the
    /// rest of this connection — video keeps working, just via a more
    /// expensive (but accurate) detection path. Sticky for the
    /// connection's lifetime; no paired "recovered" event.
    CompositorDamageHintsDistrusted {
        /// Divergence (percentage points) that triggered the distrust.
        divergence_pp: f32,
    },
}

/// PipeWire stream states relevant to health monitoring
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoStreamState {
    Streaming,
    Paused,
    Error,
}

impl fmt::Display for VideoStreamState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Streaming => write!(f, "streaming"),
            Self::Paused => write!(f, "paused"),
            Self::Error => write!(f, "error"),
        }
    }
}

/// Handle for subscribing to health state changes.
///
/// Subsystems hold a `HealthSubscriber` to check current health or await changes.
#[derive(Clone)]
pub struct HealthSubscriber {
    rx: tokio::sync::watch::Receiver<SessionHealthState>,
    /// Backwards-compatible mirror of session validity
    session_valid: Arc<AtomicBool>,
}

impl HealthSubscriber {
    /// A receiver of its own, for a consumer outside the runtime (the metrics endpoint).
    pub fn watch(&self) -> tokio::sync::watch::Receiver<SessionHealthState> {
        self.rx.clone()
    }

    /// Current health state (non-blocking)
    pub fn current(&self) -> SessionHealthState {
        self.rx.borrow().clone()
    }

    /// Current overall health (non-blocking)
    pub fn overall(&self) -> OverallHealth {
        self.rx.borrow().overall
    }

    /// Whether the session is still valid (backwards-compatible with AtomicBool checks)
    pub fn is_session_valid(&self) -> bool {
        self.session_valid.load(Ordering::Acquire)
    }

    /// Count the current state as seen, so the next [`Self::changed`] waits for a new change.
    pub fn mark_seen(&mut self) {
        self.rx.mark_unchanged();
    }

    /// Wait for the next health state change
    pub async fn changed(&mut self) -> Result<(), tokio::sync::watch::error::RecvError> {
        self.rx.changed().await
    }

    /// The underlying `session_valid` flag for code paths that still use AtomicBool
    pub fn session_valid_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.session_valid)
    }
}

/// Handle for reporting health events from subsystems.
#[derive(Clone)]
pub struct HealthReporter {
    tx: tokio::sync::mpsc::UnboundedSender<HealthEvent>,
}

impl HealthReporter {
    /// Report a health event to the monitor
    pub fn report(&self, event: HealthEvent) {
        // Best-effort: if the monitor is gone, the event is dropped
        let _ = self.tx.send(event);
    }
}

/// Spawn a task that watches health state changes and forwards them
/// as `ServerEvent::SessionHealthChanged` to the D-Bus signal relay.
///
/// Without this bridge, the D-Bus relay has a `SessionHealthChanged` handler
/// but nothing ever produces the event.
pub fn start_health_dbus_bridge(
    mut subscriber: HealthSubscriber,
    event_tx: tokio::sync::mpsc::UnboundedSender<crate::dbus::events::ServerEvent>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut previous_overall = subscriber.overall();

        loop {
            tokio::select! {
                result = subscriber.changed() => {
                    if result.is_err() {
                        // Watch sender dropped — monitor is gone
                        break;
                    }
                    let state = subscriber.current();
                    let new_overall = state.overall;

                    if new_overall != previous_overall {
                        // Build a detail string from the subsystem that changed most
                        let detail = health_change_detail(&state);

                        let _ = event_tx.send(crate::dbus::events::ServerEvent::SessionHealthChanged {
                            old_health: previous_overall.to_string(),
                            new_health: new_overall.to_string(),
                            detail,
                        });

                        previous_overall = new_overall;
                    }
                }
                _ = shutdown.recv() => break,
            }
        }
    })
}

/// Build a human-readable detail string from the health state,
/// focusing on unhealthy subsystems.
fn health_change_detail(state: &SessionHealthState) -> String {
    let mut parts = Vec::new();

    if !state.session.is_healthy() {
        parts.push(format!("session {}", state.session));
    }
    if !state.video.is_healthy() {
        parts.push(format!("video {}", state.video));
    }
    if !state.input.is_healthy() {
        parts.push(format!("input {}", state.input));
    }
    if !state.clipboard.is_healthy() {
        parts.push(format!("clipboard {}", state.clipboard));
    }

    if parts.is_empty() {
        "all subsystems healthy".into()
    } else {
        parts.join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_health_state() {
        let state = SessionHealthState::default();
        assert_eq!(state.overall, OverallHealth::Healthy);
        assert!(state.video.is_healthy());
        assert!(state.input.is_healthy());
        assert!(state.clipboard.is_healthy());
        assert!(state.session.is_healthy());
    }

    #[test]
    fn test_recompute_session_failed_makes_invalid() {
        let mut state = SessionHealthState::default();
        state.session = SubsystemHealth::Failed("closed".into());
        state.recompute_overall();
        assert_eq!(state.overall, OverallHealth::Invalid);
    }

    #[test]
    fn test_recompute_degraded() {
        let mut state = SessionHealthState::default();
        state.clipboard = SubsystemHealth::Degraded("slow".into());
        state.recompute_overall();
        assert_eq!(state.overall, OverallHealth::Degraded);
    }

    #[test]
    fn test_recompute_video_failed_makes_invalid() {
        let mut state = SessionHealthState::default();
        state.video = SubsystemHealth::Failed("stream error".into());
        state.recompute_overall();
        assert_eq!(state.overall, OverallHealth::Invalid);
    }

    #[test]
    fn test_subsystem_health_display() {
        assert_eq!(SubsystemHealth::Healthy.to_string(), "healthy");
        assert_eq!(
            SubsystemHealth::Failed("gone".into()).to_string(),
            "failed: gone"
        );
    }

    #[test]
    fn test_health_change_detail_all_healthy() {
        let state = SessionHealthState::default();
        assert_eq!(health_change_detail(&state), "all subsystems healthy");
    }

    #[test]
    fn test_health_change_detail_mixed() {
        let mut state = SessionHealthState::default();
        state.video = SubsystemHealth::Degraded("PipeWire stream paused".into());
        state.clipboard = SubsystemHealth::Failed("provider gone".into());
        let detail = health_change_detail(&state);
        assert!(detail.contains("video degraded"));
        assert!(detail.contains("clipboard failed"));
        // session and input are healthy, so they shouldn't appear
        assert!(!detail.contains("session "));
        assert!(!detail.contains("input "));
    }

    #[tokio::test]
    async fn test_health_dbus_bridge_emits_on_change() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let (monitor, reporter, subscriber) = SessionHealthMonitor::new(
            shutdown_tx.subscribe(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );

        let monitor_handle = tokio::spawn(monitor.run());

        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();

        let _bridge = start_health_dbus_bridge(subscriber, event_tx, shutdown_tx.subscribe());

        // Let the bridge and monitor tasks start
        tokio::task::yield_now().await;

        // Trigger a health change
        reporter.report(HealthEvent::SessionClosed {
            reason: "test".into(),
        });

        // The bridge should emit a SessionHealthChanged event.
        // Use a generous timeout — CI runners can be slow.
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), event_rx.recv())
            .await
            .expect("timed out waiting for event")
            .expect("channel closed");

        match event {
            crate::dbus::events::ServerEvent::SessionHealthChanged {
                old_health,
                new_health,
                detail,
            } => {
                assert_eq!(old_health, "healthy");
                assert_eq!(new_health, "invalid");
                assert!(detail.contains("session"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }
}
