//! Session Health Monitor Task
//!
//! Aggregates health events from all subsystems into a unified
//! `SessionHealthState`, broadcast via `tokio::sync::watch`.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, trace, warn};

use super::{
    HealthEvent, HealthReporter, HealthSubscriber, OverallHealth, SessionHealthState,
    SubsystemHealth, VideoStreamState,
};

/// Central health monitor that aggregates subsystem events.
///
/// Create via `SessionHealthMonitor::new()`, which returns the monitor
/// plus a `HealthReporter` (for subsystems to send events) and a
/// `HealthSubscriber` (for subsystems to read current health).
/// How long a compositor corrupted-buffer stall (no usable frame delivered)
/// must persist before it escalates from a log-only warning to a `Degraded`
/// video health state. Below this, isolated corrupted chunks are normal
/// background noise on some compositor/protocol combinations and self-heal
/// without the user ever noticing; above it, the picture is genuinely frozen
/// (GNOME/mutter#3903-class direct-scanout freeze).
const SUSTAINED_SCANOUT_FREEZE_MS: u64 = 5_000;

/// How long an EGFX closure may stand before it degrades video health. The
/// disconnect that normally causes it arrives within a millisecond.
const EGFX_CLOSURE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// How long the capture stream may stay paused before it is reported. A new
/// stream (every resize builds one) passes through Paused on its way to
/// Streaming, for a few tens of milliseconds.
const STREAM_PAUSE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a capture stream that had been streaming may stay paused before its producer is taken
/// to be gone. A renegotiation (an output change, a resize) pauses it for a few tens of
/// milliseconds; a portal backend that died leaves it paused for good.
pub(super) const PRODUCER_LOST_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

pub struct SessionHealthMonitor {
    /// Receives health events from subsystems
    event_rx: mpsc::UnboundedReceiver<HealthEvent>,
    /// Broadcasts aggregated health state
    state_tx: watch::Sender<SessionHealthState>,
    /// Backwards-compatible session validity flag
    session_valid: Arc<AtomicBool>,
    /// Shutdown signal
    shutdown: tokio::sync::broadcast::Receiver<()>,
    /// Whether an RDP client is currently connected (shared with the display
    /// handler). Between clients a paused capture stream is the idle state, not
    /// a degradation, so the Paused handler consults this before degrading.
    client_active: Arc<AtomicBool>,
}

impl SessionHealthMonitor {
    /// Create a new health monitor with reporter and subscriber handles.
    ///
    /// The returned `HealthReporter` should be cloned and distributed to
    /// subsystems that need to report health events.
    ///
    /// The returned `HealthSubscriber` should be cloned and distributed to
    /// subsystems that need to read health state.
    pub fn new(
        shutdown: tokio::sync::broadcast::Receiver<()>,
        client_active: Arc<AtomicBool>,
    ) -> (Self, HealthReporter, HealthSubscriber) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = watch::channel(SessionHealthState::default());
        let session_valid = Arc::new(AtomicBool::new(true));

        let reporter = HealthReporter { tx: event_tx };
        let subscriber = HealthSubscriber {
            rx: state_rx,
            session_valid: Arc::clone(&session_valid),
        };

        let monitor = Self {
            event_rx,
            state_tx,
            session_valid,
            shutdown,
            client_active,
        };

        (monitor, reporter, subscriber)
    }

    /// Run the health monitor event loop.
    ///
    /// Consumes self. Runs until shutdown signal or all reporters are dropped.
    pub async fn run(mut self) {
        info!("Session health monitor started");

        // IronRDP closes the EGFX channel as part of the same disconnect request
        // that later clears client_active, so a closure only counts if no
        // disconnect or new channel follows it; applying it at once flashed the
        // session degraded on every normal disconnect.
        let mut egfx_closure: Option<(tokio::time::Instant, String)> = None;
        let mut stream_pause: Option<tokio::time::Instant> = None;
        // Whether the attached capture's producer is watched, whether its stream has streamed since
        // it was attached, and when a pause that hasn't ended counts as the producer lost.
        let mut producer_watched = false;
        let mut streamed = false;
        let mut producer_pause: Option<tokio::time::Instant> = None;

        loop {
            let deadline = [
                egfx_closure.as_ref().map(|(at, _)| *at),
                stream_pause,
                producer_pause,
            ]
            .into_iter()
            .flatten()
            .min();
            let event = tokio::select! {
                Some(event) = self.event_rx.recv() => event,
                () = tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)),
                    if deadline.is_some() =>
                {
                    let now = tokio::time::Instant::now();
                    if egfx_closure.as_ref().is_some_and(|(at, _)| *at <= now)
                        && let Some((_, reason)) = egfx_closure.take()
                    {
                        self.handle_event(
                            HealthEvent::EgfxChannelClosed { reason },
                            self.client_active.load(Ordering::Acquire),
                        );
                    }
                    if producer_pause.is_some_and(|at| at <= now) {
                        producer_pause = None;
                        streamed = false;
                        self.handle_event(
                            HealthEvent::CaptureProducerLost {
                                paused_ms: u64::try_from(PRODUCER_LOST_AFTER.as_millis())
                                    .unwrap_or(u64::MAX),
                            },
                            self.client_active.load(Ordering::Acquire),
                        );
                    }
                    if stream_pause.is_some_and(|at| at <= now) {
                        stream_pause = None;
                        self.handle_event(
                            HealthEvent::VideoStreamStateChanged {
                                state: VideoStreamState::Paused,
                            },
                            self.client_active.load(Ordering::Acquire),
                        );
                    }
                    continue;
                }
                _ = self.shutdown.recv() => {
                    info!("Health monitor received shutdown");
                    break;
                }
            };

            // Read once per event: a client connecting between the deferral
            // check below and handle_event used to turn an idle pause into a
            // degraded-health warning that cleared a few microseconds later.
            let client_active = self.client_active.load(Ordering::Acquire);

            // A lost producer is watched for with or without a client: A session kept while
            // nobody's connected would otherwise give the next client a picture that never moves.
            match &event {
                HealthEvent::CaptureAttached {
                    producer_watched: watched,
                } => {
                    producer_watched = *watched;
                    streamed = false;
                    producer_pause = None;
                }
                HealthEvent::CaptureReleased | HealthEvent::SessionRecovered => {
                    streamed = false;
                    producer_pause = None;
                }
                HealthEvent::VideoStreamStateChanged {
                    state: VideoStreamState::Streaming,
                } => {
                    streamed = true;
                    producer_pause = None;
                }
                HealthEvent::VideoStreamStateChanged {
                    state: VideoStreamState::Paused,
                } if producer_watched && streamed && producer_pause.is_none() => {
                    debug!(
                        "Capture stream paused; taking its producer for lost if it lasts {PRODUCER_LOST_AFTER:?}"
                    );
                    producer_pause = Some(tokio::time::Instant::now() + PRODUCER_LOST_AFTER);
                }
                HealthEvent::VideoStreamStateChanged {
                    state: VideoStreamState::Error,
                } => producer_pause = None,
                _ => {}
            }

            match &event {
                HealthEvent::EgfxChannelClosed { reason } if client_active => {
                    debug!(
                        "EGFX channel closed; reporting it if no disconnect follows within {EGFX_CLOSURE_GRACE:?}: {reason}"
                    );
                    egfx_closure = Some((
                        tokio::time::Instant::now() + EGFX_CLOSURE_GRACE,
                        reason.clone(),
                    ));
                    continue;
                }
                HealthEvent::ClientDisconnected | HealthEvent::EgfxChannelReady { .. } => {
                    egfx_closure = None;
                }
                _ => {}
            }

            match &event {
                HealthEvent::VideoStreamStateChanged {
                    state: VideoStreamState::Paused,
                } if client_active => {
                    if stream_pause.is_none() {
                        debug!(
                            "Video stream paused; reporting it if it lasts {STREAM_PAUSE_GRACE:?}"
                        );
                        stream_pause = Some(tokio::time::Instant::now() + STREAM_PAUSE_GRACE);
                    }
                    continue;
                }
                HealthEvent::VideoStreamStateChanged { .. } | HealthEvent::ClientDisconnected => {
                    stream_pause = None;
                }
                _ => {}
            }

            self.handle_event(event, client_active);
        }

        info!("Session health monitor stopped");
    }

    fn handle_event(&self, event: HealthEvent, client_active: bool) {
        debug!("Health event: {event:?}");

        self.state_tx.send_modify(|state| {
            let old_overall = state.overall;

            match event {
                HealthEvent::SessionClosed { ref reason } => {
                    if client_active {
                        // A per-connection session (Mutter direct) is closed with a client on it,
                        // not by its own release: The stop in GNOME's sharing indicator does this.
                        // The server must not hand the desktop straight back to the reconnecting
                        // client, so this is a stop at the host (deb13-gnome, GNOME 48.7), unless
                        // the screen locked, which closes every session on GNOME.
                        if !crate::session::desktop_lock::closed_by_lock() {
                            crate::session::strategy::note_ended_at_host();
                        }
                        error!("Session closed by compositor: {reason}");
                        state.session = SubsystemHealth::Failed(reason.clone());
                        // Session closure cascades — input and clipboard also fail
                        state.input = SubsystemHealth::Failed("session closed".into());
                        state.clipboard = SubsystemHealth::Failed("session closed".into());
                    } else {
                        // No client connected: the compositor closing an idle
                        // session is the expected PerConnection teardown, not a
                        // failure — it re-establishes on the next connect. Reset
                        // to healthy so health doesn't stick at "failed" while idle.
                        debug!("Session closed while idle (no client) — expected teardown, not a failure");
                        state.session = SubsystemHealth::Healthy;
                        state.input = SubsystemHealth::Healthy;
                        state.clipboard = SubsystemHealth::Healthy;
                    }
                }

                HealthEvent::SessionInvalidated { ref reason } => {
                    warn!("Session invalidated: {reason}");
                    state.session = SubsystemHealth::Failed(reason.clone());
                    // Session invalidation cascades — D-Bus calls to input and
                    // clipboard will also fail since they share the Portal session
                    state.input = SubsystemHealth::Failed("session invalidated".into());
                    state.clipboard = SubsystemHealth::Failed("session invalidated".into());
                }

                HealthEvent::VideoStreamStateChanged {
                    state: stream_state,
                } => match stream_state {
                    VideoStreamState::Streaming => {
                        if !state.video.is_healthy() {
                            info!("Video stream recovered: streaming");
                        }
                        state.video = SubsystemHealth::Healthy;
                        // If input was degraded due to stream pause (Portal coupling),
                        // recover it now that the stream is active again
                        if let SubsystemHealth::Degraded(ref reason) = state.input
                            && reason.contains("stream paused")
                        {
                            info!("Input recovered: stream resumed");
                            state.input = SubsystemHealth::Healthy;
                        }
                    }
                    VideoStreamState::Paused if !client_active => {
                        // No client connected: a paused capture stream is the
                        // idle state between clients (PerConnection releases the
                        // session on disconnect), not a degradation.
                        debug!("Video stream paused while idle (no client) — treating as healthy");
                        state.video = SubsystemHealth::Healthy;
                        if let SubsystemHealth::Degraded(ref reason) = state.input
                            && reason.contains("stream paused")
                        {
                            state.input = SubsystemHealth::Healthy;
                        }
                    }
                    VideoStreamState::Paused => {
                        warn!("Video stream paused");
                        state.video = SubsystemHealth::Degraded("PipeWire stream paused".into());
                        // On Portal sessions, input injection is coupled to stream state.
                        // GNOME rejects input D-Bus calls when the ScreenCast stream is
                        // not actively streaming. Mark input as degraded proactively
                        // (don't override a permanent failure).
                        if !state.input.is_failed() {
                            state.input =
                                SubsystemHealth::Degraded("stream paused — input suspended".into());
                        }
                    }
                    VideoStreamState::Error => {
                        error!("Video stream error");
                        state.video = SubsystemHealth::Failed("PipeWire stream error".into());
                    }
                },

                HealthEvent::VideoFrameStalled { stall_duration_ms } => {
                    // Damage-driven capture legitimately delivers no frames while
                    // the desktop is static, and on some compositors (e.g. KWin)
                    // the stream stays in the streaming state rather than pausing.
                    // A frame-timeout is therefore not by itself a health problem —
                    // it previously flapped the session degraded↔healthy on every
                    // idle. Log it for visibility and let the authoritative PipeWire
                    // stream-state events (Paused/Error/Unconnected) drive health.
                    debug!("Video frames stalled for {stall_duration_ms}ms (informational)");
                }

                HealthEvent::VideoFramesCorrupted { count, window_ms } => {
                    // Dropping these frames keeps the client's picture correct,
                    // so a handful of them alone don't mean video is unhealthy.
                    // But a SUSTAINED run -- no usable frame for a real stretch
                    // of time -- is exactly the freeze a user actually notices
                    // ("I click and nothing happens"), and until this check
                    // existed nothing told the health system that was
                    // happening; it only ever showed up as a repeating WARN
                    // log line with no state change behind it.
                    trace!(count, window_ms, "Compositor corrupted-buffer stall observed");
                    warn!(
                        "Compositor delivered {count} corrupted buffers in {window_ms}ms; frames dropped rather than encoded (compositor-side capture fault)"
                    );
                    if window_ms >= SUSTAINED_SCANOUT_FREEZE_MS {
                        trace!(
                            window_ms,
                            threshold_ms = SUSTAINED_SCANOUT_FREEZE_MS,
                            "Escalating video health: sustained direct-scanout freeze"
                        );
                        state.video = SubsystemHealth::Degraded(format!(
                            "compositor direct-scanout freeze -- no usable frame for \
                             {window_ms}ms (GNOME/mutter#3903)"
                        ));
                    }
                }

                HealthEvent::VideoFrameNeverStarted { elapsed_ms } => {
                    // A powered-off or blanked display delivers nothing either, and
                    // the server can't tell it from a capture fault, so this is
                    // degraded, not failed; the first frame clears it.
                    warn!(
                        "No video frames since the client connected ({elapsed_ms} ms): the display \
                         may be off or blanked, or capture isn't delivering"
                    );
                    state.video = SubsystemHealth::Degraded(format!(
                        "no frames since the client connected ({elapsed_ms}ms)"
                    ));
                }

                HealthEvent::VideoFrameResumed => {
                    // Frame timing is idle-ambiguous, so it does not drive video
                    // health in general. But if video was degraded by a frame-ack
                    // stall or a sustained direct-scanout freeze, or failed because
                    // capture had not delivered yet, a frame arriving means the
                    // recovery took — clear it.
                    let recovered = match state.video {
                        SubsystemHealth::Degraded(ref reason) => {
                            reason.contains("frame-ack stall")
                                || reason.contains("direct-scanout freeze")
                                || reason.contains("no frames since the client connected")
                        }
                        _ => false,
                    };
                    if recovered {
                        info!("Video frames resumed after {:?} — recovered to healthy", state.video);
                        state.video = SubsystemHealth::Healthy;
                    } else {
                        debug!("Video frames resumed");
                    }
                }

                HealthEvent::VideoAckStalled { stalled_ms } => {
                    // A genuinely stuck stream: frames were outstanding and the
                    // client stopped acking (not an idle desktop, which has
                    // nothing outstanding). The flow controller already recovered
                    // via resume + IDR; mark video degraded for visibility and let
                    // VideoFrameResumed clear it.
                    warn!(
                        "Video frame-ack stall: client left a frame unacked for \
                         {stalled_ms}ms — recovered via IDR"
                    );
                    state.video = SubsystemHealth::Degraded(
                        "client frame-ack stall — recovered via IDR".into(),
                    );
                }

                HealthEvent::InputFailed {
                    ref reason,
                    permanent,
                } => {
                    if permanent {
                        error!("Input permanently failed: {reason}");
                        state.input = SubsystemHealth::Failed(reason.clone());
                    } else {
                        warn!("Input transiently failed: {reason}");
                        state.input = SubsystemHealth::Degraded(reason.clone());
                    }
                }

                HealthEvent::InputRecovered => {
                    if !state.input.is_healthy() {
                        info!("Input recovered");
                        state.input = SubsystemHealth::Healthy;
                    }
                }

                HealthEvent::ClipboardFailed { ref reason } => {
                    warn!("Clipboard failed: {reason}");
                    state.clipboard = SubsystemHealth::Failed(reason.clone());
                }

                HealthEvent::ClipboardRecovered => {
                    if !state.clipboard.is_healthy() {
                        info!("Clipboard recovered");
                        state.clipboard = SubsystemHealth::Healthy;
                    }
                }

                HealthEvent::CompositorLost { ref bus_name } => {
                    error!("Compositor D-Bus name lost: {bus_name}");
                    state.session = SubsystemHealth::Failed(format!("compositor lost: {bus_name}"));
                    state.input = SubsystemHealth::Failed("compositor lost".into());
                    state.video = SubsystemHealth::Degraded("compositor may have restarted".into());
                }

                HealthEvent::CaptureProducerLost { paused_ms } => {
                    error!(
                        "The capture stream has been paused for {paused_ms} ms after streaming: \
                         the portal or compositor that fed it is gone"
                    );
                    state.session = SubsystemHealth::Failed(format!(
                        "capture stopped: its stream stayed paused for {paused_ms} ms"
                    ));
                    state.video = SubsystemHealth::Failed("capture stream stopped".into());
                }

                HealthEvent::CaptureAttached { .. } | HealthEvent::CaptureReleased => {}

                HealthEvent::SessionRecovered => {
                    info!("Capture session recovered on a new compositor session");
                    state.session = SubsystemHealth::Healthy;
                    state.input = SubsystemHealth::Healthy;
                    state.clipboard = SubsystemHealth::Healthy;
                }

                HealthEvent::EisStreamEnded { ref reason } => {
                    warn!("EIS stream ended: {reason}");
                    state.input = SubsystemHealth::Failed(reason.clone());
                }

                HealthEvent::EisStreamRecovered => {
                    info!("EIS stream recovered -- input restored");
                    state.input = SubsystemHealth::Healthy;
                }

                HealthEvent::SubsystemNotAvailable { ref subsystem } => {
                    debug!("{subsystem} not available in this session");
                    match subsystem.as_str() {
                        "clipboard" => state.clipboard = SubsystemHealth::NotApplicable,
                        "input" => state.input = SubsystemHealth::NotApplicable,
                        _ => {}
                    }
                }

                HealthEvent::EgfxChannelClosed { ref reason } => {
                    if client_active {
                        // Only reached once the closure outlasted EGFX_CLOSURE_GRACE
                        // with the client still connected.
                        warn!("EGFX channel closed: {reason}");
                        // EGFX closure degrades video but doesn't kill it —
                        // V8 bitmap fallback may still work for the client
                        if matches!(state.video, SubsystemHealth::Healthy) {
                            state.video = SubsystemHealth::Degraded(format!(
                                "EGFX channel closed: {reason}"
                            ));
                        }
                    } else {
                        // No client connected: the DVC channel closing is part of
                        // the client's own normal disconnect teardown, not a
                        // degradation — every disconnect closes its EGFX channel.
                        debug!(
                            "EGFX channel closed while idle (no client) — expected teardown: {reason}"
                        );
                    }
                }

                HealthEvent::EgfxChannelReady { ref version } => {
                    info!("EGFX channel ready: {version}");
                    // A new channel means a new client with its own flow
                    // control, so degradations that belonged to the previous
                    // client's channel (closure, frame-ack stall) no longer
                    // describe this session.
                    if let SubsystemHealth::Degraded(ref msg) = state.video
                        && (msg.contains("EGFX") || msg.contains("frame-ack stall"))
                    {
                        state.video = SubsystemHealth::Healthy;
                    }
                }

                HealthEvent::ClientDisconnected => {
                    // The client closes its EGFX channel before the connection
                    // ends, so a normal disconnect otherwise leaves "EGFX channel
                    // closed" standing until some later client connects.
                    if let SubsystemHealth::Degraded(ref msg) = state.video
                        && (msg.contains("EGFX") || msg.contains("frame-ack stall"))
                    {
                        debug!("Client disconnected: clearing its video degradation ({msg})");
                        state.video = SubsystemHealth::Healthy;
                    }
                }

                HealthEvent::CompositorDamageHintsDistrusted { divergence_pp } => {
                    // Not a degradation: the pixel-diff fallback keeps video
                    // fully correct, just via a costlier detection path.
                    // Informational only, matching VideoFrameStalled's
                    // treatment of a self-corrected condition.
                    info!(
                        "Compositor damage hints distrusted for this connection ({divergence_pp:.1}pp divergence) — using pixel-diff fallback"
                    );
                }

                HealthEvent::InputBackendSelected { ref backend } => {
                    // Informational only -- which pointer backend a session
                    // is using doesn't itself indicate degraded health (the
                    // uinput fallback is a supported, working path), but it's
                    // worth surfacing for fleet-scale deployment audits.
                    info!("Session pointer input backend: {backend}");
                }
            }

            state.recompute_overall();

            // Mirror to AtomicBool for backwards compatibility
            let valid = !matches!(state.overall, OverallHealth::Invalid);
            self.session_valid.store(valid, Ordering::Release);

            if state.overall != old_overall {
                info!(
                    "Session health changed: {} → {}",
                    old_overall, state.overall
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a monitor with a client connected or not, sends `events` in order, then waits `wait`
    /// of paused time and says whether the session was taken for lost.
    async fn session_lost_after(
        events: Vec<HealthEvent>,
        client: bool,
        wait: std::time::Duration,
    ) -> bool {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_tx.subscribe(), Arc::new(AtomicBool::new(client)));
        let handle = tokio::spawn(monitor.run());
        for event in events {
            reporter.report(event);
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(wait).await;
        let lost = subscriber.current().session.is_failed();
        let _ = shutdown_tx.send(());
        let _ = handle.await;
        lost
    }

    fn stream(state: VideoStreamState) -> HealthEvent {
        HealthEvent::VideoStreamStateChanged { state }
    }

    fn watched() -> HealthEvent {
        HealthEvent::CaptureAttached {
            producer_watched: true,
        }
    }

    const PAST_LIMIT: std::time::Duration =
        PRODUCER_LOST_AFTER.saturating_add(std::time::Duration::from_millis(200));

    #[tokio::test(start_paused = true)]
    async fn a_portal_stream_paused_for_good_is_a_lost_session_with_or_without_a_client() {
        for client in [true, false] {
            let events = vec![
                watched(),
                stream(VideoStreamState::Streaming),
                stream(VideoStreamState::Paused),
            ];
            assert!(
                session_lost_after(events, client, PAST_LIMIT).await,
                "client connected: {client}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_renegotiation_pause_that_ends_is_not_a_loss() {
        let events = vec![
            watched(),
            stream(VideoStreamState::Streaming),
            stream(VideoStreamState::Paused),
            stream(VideoStreamState::Streaming),
        ];
        assert!(!session_lost_after(events, true, PAST_LIMIT).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_shorter_than_the_limit_is_not_a_loss() {
        let events = vec![
            watched(),
            stream(VideoStreamState::Streaming),
            stream(VideoStreamState::Paused),
        ];
        let short = PRODUCER_LOST_AFTER.saturating_sub(std::time::Duration::from_millis(500));
        assert!(!session_lost_after(events, true, short).await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unwatched_session_or_a_stream_that_never_streamed_is_not_lost() {
        let unwatched = vec![
            HealthEvent::CaptureAttached {
                producer_watched: false,
            },
            stream(VideoStreamState::Streaming),
            stream(VideoStreamState::Paused),
        ];
        assert!(!session_lost_after(unwatched, true, PAST_LIMIT).await);
        let never_streamed = vec![watched(), stream(VideoStreamState::Paused)];
        assert!(!session_lost_after(never_streamed, true, PAST_LIMIT).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_the_server_took_down_is_not_a_lost_producer() {
        let events = vec![
            watched(),
            stream(VideoStreamState::Streaming),
            HealthEvent::CaptureReleased,
            stream(VideoStreamState::Paused),
        ];
        assert!(!session_lost_after(events, false, PAST_LIMIT).await);
    }

    #[test]
    fn idle_pause_stays_healthy_when_a_client_connects_mid_event() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let client_active = Arc::new(AtomicBool::new(false));
        let (monitor, _reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_tx.subscribe(), client_active.clone());

        // The loop judged this pause while idle; the client connects before
        // the event is applied.
        let judged_idle = client_active.load(Ordering::Acquire);
        client_active.store(true, Ordering::Release);
        monitor.handle_event(
            HealthEvent::VideoStreamStateChanged {
                state: VideoStreamState::Paused,
            },
            judged_idle,
        );

        assert_eq!(subscriber.current().overall, OverallHealth::Healthy);
    }

    #[tokio::test]
    async fn test_monitor_session_closed() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        reporter.report(HealthEvent::SessionClosed {
            reason: "compositor destroyed session".into(),
        });

        // Small yield to let the monitor process
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let state = subscriber.current();
        assert_eq!(state.overall, OverallHealth::Invalid);
        assert!(state.session.is_failed());
        assert!(!subscriber.is_session_valid());

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_session_invalidated_cascades() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        reporter.report(HealthEvent::SessionInvalidated {
            reason: "D-Bus: non-existing session".into(),
        });

        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let state = subscriber.current();
        assert_eq!(state.overall, OverallHealth::Invalid);
        assert!(state.session.is_failed());
        assert!(state.input.is_failed());
        assert!(state.clipboard.is_failed());
        assert!(!subscriber.is_session_valid());

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_video_paused_degrades() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        reporter.report(HealthEvent::VideoStreamStateChanged {
            state: VideoStreamState::Paused,
        });

        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(
            subscriber.current().video.is_healthy(),
            "a pause is only reported once it outlasts the grace"
        );
        tokio::time::sleep(STREAM_PAUSE_GRACE + std::time::Duration::from_millis(150)).await;

        let state = subscriber.current();
        assert_eq!(state.overall, OverallHealth::Degraded);
        assert!(!state.video.is_healthy());
        // Stream pause cascades to input (Portal coupling)
        assert!(!state.input.is_healthy());
        // Session is still valid even when degraded
        assert!(subscriber.is_session_valid());

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_video_paused_idle_no_client_stays_healthy() {
        // With no client connected, a paused capture stream is the idle state
        // between clients (PerConnection releases the session on disconnect),
        // not a degradation.
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(false)));

        let monitor_handle = tokio::spawn(monitor.run());

        reporter.report(HealthEvent::VideoStreamStateChanged {
            state: VideoStreamState::Paused,
        });

        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let state = subscriber.current();
        assert!(
            state.video.is_healthy(),
            "idle pause with no client should read healthy, got {:?}",
            state.video
        );
        assert!(
            state.input.is_healthy(),
            "idle pause with no client should not suspend input"
        );

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_stream_resume_recovers_input() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        // Pause (degrades both video and input)
        reporter.report(HealthEvent::VideoStreamStateChanged {
            state: VideoStreamState::Paused,
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        tokio::time::sleep(STREAM_PAUSE_GRACE + std::time::Duration::from_millis(150)).await;
        assert!(!subscriber.current().input.is_healthy());

        // Resume (recovers both)
        reporter.report(HealthEvent::VideoStreamStateChanged {
            state: VideoStreamState::Streaming,
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let state = subscriber.current();
        assert!(state.video.is_healthy());
        assert!(state.input.is_healthy());
        assert_eq!(state.overall, OverallHealth::Healthy);

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_stream_pause_doesnt_override_failed_input() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        // Permanently fail input first
        reporter.report(HealthEvent::InputFailed {
            reason: "permanent failure".into(),
            permanent: true,
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(subscriber.current().input.is_failed());

        // Stream pause should NOT downgrade Failed to Degraded
        reporter.report(HealthEvent::VideoStreamStateChanged {
            state: VideoStreamState::Paused,
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        tokio::time::sleep(STREAM_PAUSE_GRACE + std::time::Duration::from_millis(150)).await;
        // Input should still be Failed, not Degraded
        assert!(subscriber.current().input.is_failed());

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn a_pause_on_the_way_to_streaming_is_not_reported() {
        // Every resize builds a new capture stream, which is Paused for a few
        // milliseconds before it streams.
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_tx.subscribe(), Arc::new(AtomicBool::new(true)));
        let monitor_handle = tokio::spawn(monitor.run());

        reporter.report(HealthEvent::VideoStreamStateChanged {
            state: VideoStreamState::Paused,
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        reporter.report(HealthEvent::VideoStreamStateChanged {
            state: VideoStreamState::Streaming,
        });
        tokio::time::sleep(STREAM_PAUSE_GRACE + std::time::Duration::from_millis(150)).await;

        let state = subscriber.current();
        assert!(state.video.is_healthy());
        assert!(state.input.is_healthy());

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_recovery() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        // Degrade then recover
        reporter.report(HealthEvent::InputFailed {
            reason: "transient".into(),
            permanent: false,
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert_eq!(subscriber.current().overall, OverallHealth::Degraded);

        reporter.report(HealthEvent::InputRecovered);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert_eq!(subscriber.current().overall, OverallHealth::Healthy);

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_video_stall_is_informational() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        // A frame-timeout is informational only: a static desktop legitimately
        // produces no frames (damage-driven capture), so a stall must NOT
        // degrade health. Video health is driven by PipeWire stream state.
        reporter.report(HealthEvent::VideoFrameStalled {
            stall_duration_ms: 5000,
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let state = subscriber.current();
        assert_eq!(state.overall, OverallHealth::Healthy);
        assert!(state.video.is_healthy());
        assert!(subscriber.is_session_valid());

        // Resume is likewise informational and leaves health unchanged.
        reporter.report(HealthEvent::VideoFrameResumed);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert_eq!(subscriber.current().overall, OverallHealth::Healthy);
        assert!(subscriber.current().video.is_healthy());

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_new_egfx_channel_clears_previous_clients_ack_stall() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        reporter.report(HealthEvent::VideoAckStalled { stalled_ms: 5104 });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!subscriber.current().video.is_healthy());

        // The next client opens its own EGFX channel: the old stall is history.
        reporter.report(HealthEvent::EgfxChannelReady {
            version: "V10.7".into(),
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(subscriber.current().video.is_healthy());
        assert_eq!(subscriber.current().overall, OverallHealth::Healthy);

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_client_disconnect_clears_its_egfx_closure() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        // The client closes EGFX while it still counts as connected, then
        // disconnects, as every normal disconnect does.
        reporter.report(HealthEvent::EgfxChannelClosed {
            reason: "DVC channel closed".into(),
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(
            subscriber.current().video.is_healthy(),
            "a normal disconnect must not pass through degraded"
        );

        reporter.report(HealthEvent::ClientDisconnected);
        tokio::time::sleep(EGFX_CLOSURE_GRACE + std::time::Duration::from_millis(150)).await;
        assert!(subscriber.current().video.is_healthy());
        assert_eq!(subscriber.current().overall, OverallHealth::Healthy);

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_egfx_closure_without_disconnect_degrades() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        reporter.report(HealthEvent::EgfxChannelClosed {
            reason: "DVC channel closed".into(),
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(
            subscriber.current().video.is_healthy(),
            "a closure is only reported once it outlasts the grace"
        );
        tokio::time::sleep(EGFX_CLOSURE_GRACE + std::time::Duration::from_millis(150)).await;

        assert!(!subscriber.current().video.is_healthy());
        assert_eq!(subscriber.current().overall, OverallHealth::Degraded);

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }

    #[tokio::test]
    async fn test_monitor_first_frame_clears_never_started() {
        let (shutdown_tx, _) = tokio::sync::broadcast::channel(1);
        let shutdown_rx = shutdown_tx.subscribe();
        let (monitor, reporter, subscriber) =
            SessionHealthMonitor::new(shutdown_rx, Arc::new(AtomicBool::new(true)));

        let monitor_handle = tokio::spawn(monitor.run());

        reporter.report(HealthEvent::VideoFrameNeverStarted { elapsed_ms: 10001 });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        // Degraded, not failed: a blanked display looks the same as a dead capture.
        assert!(matches!(
            subscriber.current().video,
            SubsystemHealth::Degraded(_)
        ));

        // Capture was only slow (or the desktop idle): the first frame proves it works.
        reporter.report(HealthEvent::VideoFrameResumed);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(subscriber.current().video.is_healthy());
        assert_eq!(subscriber.current().overall, OverallHealth::Healthy);

        let _ = shutdown_tx.send(());
        let _ = monitor_handle.await;
    }
}
