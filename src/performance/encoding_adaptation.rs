//! Encoding Adaptation — closed-loop QP and frame rate control
//!
//! Uses client feedback (EGFX queue_depth and QoE decode+render time)
//! to dynamically adjust encoding quality. Closes the open loop between
//! the encoding pipeline and client performance.
//!
//! # Design
//!
//! The adaptation uses a damped exponential moving average to prevent
//! oscillation. Evaluation happens at configurable intervals (default 500ms),
//! not per-frame, to provide stable quality transitions.
//!
//! # Feedback Signals
//!
//! | Signal | Source | Meaning |
//! |--------|--------|---------|
//! | queue_depth | EGFX FrameAck | Unprocessed bytes buffered at the client (0 = not reported) |
//! | client_decode_render_us | EGFX QoE (V10.4+) | Client GPU decode+render time |
//! | effective_rtt | `FlowController::effective_rtt` | FrameAck RTT, falling back to NetworkAutoDetect |
//! | bandwidth_kbps | [`BandwidthEstimator`]-filtered NetworkAutoDetect bandwidth | Estimated link capacity |
//!
//! # Bitrate Adaptation
//!
//! `adapted_bitrate_kbps` runs on its own evaluation clock, independent of the
//! QP evaluation above. It uses an AIMD scheme (additive increase toward the
//! learned RTT baseline, multiplicative decrease once the RTT has stayed high
//! for `congestion_persistence` evaluations, or never when
//! `congestion_signal` is `client-bandwidth`; with the RTT signal the
//! bandwidth ceiling applies only while congested), mirroring
//! the design krdp shipped in MR !238 ("Adapt streaming quality to available
//! bandwidth"), then clamps to the bandwidth ceiling and to
//! `min_bitrate_kbps..=max_bitrate_kbps`, and finally applies the same damped
//! EMA discipline used for QP.
//!
//! # Bandwidth Estimation
//!
//! `adapted_bitrate_kbps`'s `bandwidth_kbps` parameter is not the raw
//! NetworkAutoDetect figure — [`BandwidthEstimator`] filters it first. A raw
//! MS-RDPBCGR continuous-bandwidth-measure sample counts only whatever
//! ordinary traffic happened to flow during a ~1.25s window (no synthetic
//! filler is sent), so against lamco's damage-driven encoder a window with
//! no fresh damage reads near-zero regardless of the link's real capacity —
//! confirmed live: the same unthrottled session read anywhere from ~11kbps
//! to ~600kbps depending on whether a real frame happened to land in that
//! specific window. `BandwidthEstimator` applies TCP BBR's `BtlBwFilter`
//! pattern: a demand-gated rolling **max** over the last
//! `bandwidth_window_samples` windows, where a low sample is excluded from
//! lowering the estimate unless real send activity ("demand") existed during
//! it — a quiet window is evidence of nothing to send, not evidence of a
//! slow link.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::health::performance::EgfxSnapshot;

/// Configuration for encoding adaptation
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EncodingAdaptationConfig {
    /// Enable adaptive QP and bitrate based on client feedback
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Base QP value (replaces hardcoded 22)
    #[serde(default = "default_base_qp")]
    pub base_qp: u32,

    /// Minimum QP (highest quality)
    #[serde(default = "default_min_qp")]
    pub min_qp: u32,

    /// Maximum QP (lowest quality)
    #[serde(default = "default_max_qp")]
    pub max_qp: u32,

    /// Minimum interval between adaptation evaluations (ms)
    #[serde(default = "default_evaluation_interval_ms")]
    pub evaluation_interval_ms: u32,

    /// Queue depth threshold for moderate backpressure
    #[serde(default = "default_moderate_queue_threshold")]
    pub moderate_queue_threshold: u32,

    /// Queue depth threshold for severe backpressure
    #[serde(default = "default_severe_queue_threshold")]
    pub severe_queue_threshold: u32,

    /// Base encoder bitrate in kbps — the target when the network is quiet.
    /// Overridden by the caller from the active encoder's configured bitrate
    /// (`[egfx] h264_bitrate`) at construction time.
    #[serde(default = "default_base_bitrate_kbps")]
    pub base_bitrate_kbps: u32,

    /// Minimum bitrate in kbps (worst-case network conditions)
    #[serde(default = "default_min_bitrate_kbps")]
    pub min_bitrate_kbps: u32,

    /// Maximum bitrate in kbps (best-case network conditions)
    #[serde(default = "default_max_bitrate_kbps")]
    pub max_bitrate_kbps: u32,

    /// Number of NetworkAutoDetect bandwidth measurement windows kept for
    /// the rolling-max ceiling estimate (see [`BandwidthEstimator`]). Each
    /// window is ~1.25s, so the default keeps roughly the last 10 seconds
    /// of history — long enough that a real EGFX frame lands in at least
    /// one window even on an otherwise-idle desktop, short enough to still
    /// notice a genuine sustained drop.
    #[serde(default = "default_bandwidth_window_samples")]
    pub bandwidth_window_samples: u32,

    /// Which signal decides that the link is congested and the bitrate
    /// should be cut: `rtt` (frame-acknowledgement round trip, held high for
    /// `congestion_persistence` evaluations) or `client-bandwidth` (never cut
    /// on RTT; the client's bandwidth estimate is the only ceiling). See
    /// [`CongestionSignal`].
    #[serde(default = "default_congestion_signal")]
    pub congestion_signal: String,

    /// Consecutive bitrate evaluations (each `evaluation_interval_ms`) the
    /// RTT must stay high before it counts as congestion. One high sample on
    /// a busy host is usually the client or the server stalling, not the
    /// network.
    #[serde(default = "default_congestion_persistence")]
    pub congestion_persistence: u32,

    /// RTT below this never counts as congestion, however large its ratio
    /// to the learned baseline.
    #[serde(default = "default_congestion_rtt_floor_ms")]
    pub congestion_rtt_floor_ms: u32,

    /// Accepted bandwidth measurement windows needed before the estimate is
    /// passed to the bitrate controller at all. Before that the estimate is
    /// only whatever the first quiet windows happened to catch.
    #[serde(default = "default_bandwidth_min_samples")]
    pub bandwidth_min_samples: u32,
}

/// The signal that decides when the bitrate controller treats the link as
/// congested. Each compositor or platform that can supply a better signal
/// (for example capture or presentation timing) gets its own variant here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CongestionSignal {
    /// Frame-acknowledgement RTT held above the floor and 1.5x the learned
    /// baseline for `congestion_persistence` evaluations in a row.
    Rtt,
    /// No RTT-driven cuts. The bitrate climbs toward the maximum, capped by
    /// the client's NetworkAutoDetect bandwidth estimate when there is one.
    ClientBandwidth,
}

impl CongestionSignal {
    pub const CONFIG_VALUES: [&'static str; 2] = ["rtt", "client-bandwidth"];

    pub fn from_config(value: &str) -> Option<Self> {
        match value {
            "rtt" => Some(Self::Rtt),
            "client-bandwidth" => Some(Self::ClientBandwidth),
            _ => None,
        }
    }
}

fn default_base_qp() -> u32 {
    22
}
fn default_min_qp() -> u32 {
    18
}
fn default_max_qp() -> u32 {
    42
}
fn default_evaluation_interval_ms() -> u32 {
    500
}
fn default_moderate_queue_threshold() -> u32 {
    3
}
fn default_severe_queue_threshold() -> u32 {
    6
}
/// Smallest bitrate change worth reconfiguring the encoder for; the step is
/// also at least 2% of the current rate.
const MIN_BITRATE_STEP_KBPS: u32 = 100;

fn default_base_bitrate_kbps() -> u32 {
    5000
}
fn default_min_bitrate_kbps() -> u32 {
    1000
}
fn default_max_bitrate_kbps() -> u32 {
    10000
}
fn default_bandwidth_window_samples() -> u32 {
    8
}

fn default_congestion_signal() -> String {
    "rtt".to_string()
}

fn default_congestion_persistence() -> u32 {
    3
}

fn default_congestion_rtt_floor_ms() -> u32 {
    20
}

fn default_bandwidth_min_samples() -> u32 {
    4
}

fn default_enabled() -> bool {
    true
}

impl EncodingAdaptationConfig {
    /// The QP range must be ordered: adaptation clamps into `min_qp..=max_qp`.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_qp > 51 {
            return Err(format!(
                "encoding_adaptation.max_qp ({}) exceeds the H.264 maximum of 51",
                self.max_qp
            ));
        }
        if !(self.min_qp..=self.max_qp).contains(&self.base_qp) {
            return Err(format!(
                "encoding_adaptation needs min_qp <= base_qp <= max_qp (got {} <= {} <= {})",
                self.min_qp, self.base_qp, self.max_qp
            ));
        }
        Ok(())
    }
}

impl Default for EncodingAdaptationConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            base_qp: default_base_qp(),
            min_qp: default_min_qp(),
            max_qp: default_max_qp(),
            evaluation_interval_ms: default_evaluation_interval_ms(),
            moderate_queue_threshold: default_moderate_queue_threshold(),
            severe_queue_threshold: default_severe_queue_threshold(),
            base_bitrate_kbps: default_base_bitrate_kbps(),
            min_bitrate_kbps: default_min_bitrate_kbps(),
            max_bitrate_kbps: default_max_bitrate_kbps(),
            bandwidth_window_samples: default_bandwidth_window_samples(),
            congestion_signal: default_congestion_signal(),
            congestion_persistence: default_congestion_persistence(),
            congestion_rtt_floor_ms: default_congestion_rtt_floor_ms(),
            bandwidth_min_samples: default_bandwidth_min_samples(),
        }
    }
}

/// How many real frames must have gone out since the last accepted
/// measurement window for a new sample to count as demand-backed. `1` would
/// accept a sample from a loop that fired once on the tail end of an idle
/// stretch; `2` requires the send path to have been genuinely active, not
/// just glancingly so.
const MIN_FRAMES_FOR_DEMAND: u32 = 2;

/// Turns a noisy raw NetworkAutoDetect bandwidth sample into a stable
/// ceiling estimate — see the module-level "Bandwidth Estimation" docs for
/// why this is needed.
///
/// Call [`Self::note_frame_sent`] once per frame actually encoded and sent
/// (the caller only reaches that point when there is real damage to send —
/// see the no-damage bail-out earlier in the display pipeline — so "this was
/// called" already means demand existed at that moment). Call
/// [`Self::observe`] with the latest `(generation, raw_kbps)` pair read from
/// the fork's autodetect handles to get the current filtered estimate.
pub struct BandwidthEstimator {
    window_samples: usize,
    valid_samples: VecDeque<u32>,
    last_generation: Option<u32>,
    frames_since_generation: u32,
}

impl BandwidthEstimator {
    pub fn new(window_samples: u32) -> Self {
        Self {
            window_samples: window_samples.max(1) as usize,
            valid_samples: VecDeque::new(),
            last_generation: None,
            frames_since_generation: 0,
        }
    }

    /// Record that a real frame was sent right now. See the type-level docs
    /// for why the call site itself is the demand signal.
    pub fn note_frame_sent(&mut self) {
        self.frames_since_generation = self.frames_since_generation.saturating_add(1);
    }

    /// How many accepted samples currently make up the rolling max.
    ///
    /// The very first sample is always accepted regardless of demand (see
    /// `observe`'s gate), so a ceiling backed by only one or two samples is
    /// just whatever the first measurement window happened to catch --
    /// often low on a damage-driven encoder that hasn't yet had a reason to
    /// send a large burst. Callers should treat the estimate as
    /// provisional until it's backed by enough samples to plausibly have
    /// seen the link's real peak, not just its first quiet window.
    pub fn sample_count(&self) -> usize {
        self.valid_samples.len()
    }

    /// Feed the latest `(generation, raw_kbps)` pair. `generation` lets this
    /// tell "a new measurement window just closed" apart from "the value
    /// happens to repeat" (it repeats often — a quiet link reads the same
    /// low figure for several consecutive windows). Returns the current
    /// rolling-max estimate, or `None` until at least one sample has been
    /// accepted.
    pub fn observe(&mut self, generation: u32, raw_kbps: Option<u32>) -> Option<u32> {
        if self.last_generation != Some(generation) {
            if let Some(raw) = raw_kbps {
                let demand_existed = self.frames_since_generation >= MIN_FRAMES_FOR_DEMAND;
                let current_max = self.valid_samples.iter().copied().max();
                // TCP BBR's BtlBwFilter gate: accept unless this is a
                // low-demand sample that would only ever lower the
                // estimate. A window with no send activity is evidence of
                // nothing to send, not evidence of a slow link -- but a
                // sample that would RAISE the ceiling is trusted regardless,
                // since it directly demonstrates real capacity.
                if demand_existed || current_max.is_none_or(|current| raw >= current) {
                    if self.valid_samples.len() >= self.window_samples {
                        self.valid_samples.pop_front();
                    }
                    self.valid_samples.push_back(raw);
                }
            }
            self.last_generation = Some(generation);
            self.frames_since_generation = 0;
        }
        self.valid_samples.iter().copied().max()
    }
}

/// Closed-loop encoding adaptation based on EGFX client feedback.
///
/// Reads queue_depth and client decode/render time from the shared
/// EgfxSnapshot and produces a damped QP value for the encoder.
pub struct EncodingAdaptation {
    config: EncodingAdaptationConfig,
    egfx_state: Arc<RwLock<EgfxSnapshot>>,
    current_qp: u32,
    last_evaluation: Instant,
    evaluation_interval: Duration,
    current_bitrate_kbps: u32,
    last_bitrate_evaluation: Instant,
    /// Lowest `effective_rtt` observed so far this session — the AIMD
    /// baseline. An RTT well above this counts as congestion (krdp MR !238).
    rtt_baseline_ms: Option<u32>,
    /// Frame rate used to turn the client's byte backlog into frames.
    frame_rate: u32,
    congestion_signal: CongestionSignal,
    /// Consecutive bitrate evaluations that saw a high RTT.
    high_rtt_run: u32,
}

/// Frame rate assumed until the caller supplies the session's own.
const DEFAULT_FRAME_RATE: u32 = 30;

impl EncodingAdaptation {
    pub fn new(config: EncodingAdaptationConfig, egfx_state: Arc<RwLock<EgfxSnapshot>>) -> Self {
        let evaluation_interval = Duration::from_millis(u64::from(config.evaluation_interval_ms));
        let current_qp = config.base_qp;
        let current_bitrate_kbps = config.base_bitrate_kbps;
        // Config validation rejects unknown values; RTT is the fallback for a
        // config that bypassed it.
        let congestion_signal = CongestionSignal::from_config(&config.congestion_signal)
            .unwrap_or(CongestionSignal::Rtt);
        Self {
            config,
            egfx_state,
            current_qp,
            last_evaluation: Instant::now(),
            evaluation_interval,
            current_bitrate_kbps,
            last_bitrate_evaluation: Instant::now(),
            rtt_baseline_ms: None,
            frame_rate: DEFAULT_FRAME_RATE,
            congestion_signal,
            high_rtt_run: 0,
        }
    }

    /// Frame rate the session encodes at, used to express the client's
    /// buffered-byte backlog in frames for the queue thresholds.
    #[must_use]
    pub fn with_frame_rate(mut self, fps: u32) -> Self {
        self.frame_rate = fps.max(1);
        self
    }

    /// The client's buffered backlog in frames at the current bitrate, or
    /// `None` when the client reports no queue depth (0) or has suspended
    /// frame acknowledgements (0xFFFFFFFF), per MS-RDPEGFX 2.2.2.13.
    fn client_backlog_frames(&self, queue_bytes: u32) -> Option<u32> {
        if queue_bytes == 0 || queue_bytes == u32::MAX {
            return None;
        }
        let bytes_per_frame =
            (self.current_bitrate_kbps.max(1) * 1000 / 8 / self.frame_rate).max(1);
        Some(queue_bytes / bytes_per_frame)
    }

    /// Get the current adapted QP value.
    ///
    /// When adaptation is disabled, returns the base QP from config.
    /// When enabled, returns a damped QP based on client feedback.
    pub fn adapted_qp(&mut self) -> u32 {
        if !self.config.enabled {
            return self.config.base_qp;
        }

        // Only evaluate at configured intervals to prevent oscillation
        if self.last_evaluation.elapsed() < self.evaluation_interval {
            return self.current_qp;
        }
        self.last_evaluation = Instant::now();

        let queue_bytes = self.egfx_state.read().queue_depth;
        let Some(backlog_frames) = self.client_backlog_frames(queue_bytes) else {
            // No backlog signal from this client: hold the current QP.
            return self.current_qp;
        };

        // Target QP based on the client's backlog
        let target_qp = if backlog_frames > self.config.severe_queue_threshold {
            // Severe backpressure: significant quality reduction
            (self.config.base_qp + 10).min(self.config.max_qp)
        } else if backlog_frames > self.config.moderate_queue_threshold {
            // Moderate backpressure: mild quality reduction
            (self.config.base_qp + 4).min(self.config.max_qp)
        } else if backlog_frames == 0 {
            // Less than a frame buffered: improve quality toward base
            self.config
                .base_qp
                .saturating_sub(2)
                .max(self.config.min_qp)
        } else {
            // Normal operation: use base QP
            self.config.base_qp
        };

        let prev_qp = self.current_qp;

        // Damped exponential moving average: 75% current + 25% target
        // Prevents rapid oscillation while still responding to sustained changes
        self.current_qp =
            ((self.current_qp * 3 + target_qp) / 4).clamp(self.config.min_qp, self.config.max_qp);

        if self.current_qp != prev_qp {
            debug!(
                "QP adaptation: {} → {} (client backlog {} bytes = {} frames, target={})",
                prev_qp, self.current_qp, queue_bytes, backlog_frames, target_qp
            );
        }

        self.current_qp
    }

    /// The encoder QP floor for an adapted QP: `None` while the client keeps
    /// up (the encoder's own bounds apply), otherwise the adapted QP rounded
    /// down to a step of `QP_FLOOR_STEP` above `base_qp`. Each floor change
    /// re-applies rate control with a keyframe, so the steps keep that to a
    /// few changes per backlog episode.
    pub fn qp_floor(&self, adapted_qp: u32) -> Option<u32> {
        const QP_FLOOR_STEP: u32 = 4;
        if !self.config.enabled {
            return None;
        }
        let above_base = adapted_qp.checked_sub(self.config.base_qp)?;
        let steps = above_base / QP_FLOOR_STEP;
        (steps > 0).then(|| (self.config.base_qp + steps * QP_FLOOR_STEP).min(self.config.max_qp))
    }

    /// Check if client decode time suggests reducing frame rate.
    ///
    /// Returns true if the client is consistently taking >30ms to decode+render,
    /// suggesting the GPU is saturated and sending fewer frames would help.
    // No caller yet: plan 110 milestone M9 (automatic tuning inputs) wires it in.
    pub fn should_reduce_fps(&self) -> bool {
        if !self.config.enabled {
            return false;
        }

        let egfx = self.egfx_state.read();
        // 30ms decode+render time threshold (30000 microseconds)
        matches!(egfx.client_decode_render_us, Some(us) if us > 30_000)
    }

    /// Whether adaptation is enabled
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Current QP without re-evaluating
    pub fn current_qp(&self) -> u32 {
        self.current_qp
    }

    /// Get the current adapted bitrate in kbps.
    ///
    /// When adaptation is disabled, returns the configured base bitrate.
    /// When enabled, runs an AIMD evaluation against `effective_rtt_ms`
    /// (`FlowController::effective_rtt`, i.e. FrameAck RTT with a
    /// NetworkAutoDetect fallback) and `bandwidth_kbps` -- the caller's
    /// [`BandwidthEstimator`]-filtered ceiling, `None` if no sample has been
    /// accepted yet, NOT the raw NetworkAutoDetect figure -- then applies
    /// the same damped EMA used for QP.
    pub fn adapted_bitrate_kbps(
        &mut self,
        effective_rtt_ms: u32,
        bandwidth_kbps: Option<u32>,
    ) -> u32 {
        if !self.config.enabled {
            return self.config.base_bitrate_kbps;
        }

        if self.last_bitrate_evaluation.elapsed() < self.evaluation_interval {
            return self.current_bitrate_kbps;
        }
        self.last_bitrate_evaluation = Instant::now();

        // Learn the lowest RTT seen as the "healthy network" baseline.
        let baseline_ms = *self.rtt_baseline_ms.get_or_insert(effective_rtt_ms);
        if effective_rtt_ms < baseline_ms {
            self.rtt_baseline_ms = Some(effective_rtt_ms);
        }

        // AIMD: RTT well above baseline (>1.5x) is congestion -> cut hard.
        // Otherwise nudge up toward max, bounded by bandwidth headroom.
        //
        // The ratio alone is meaningless once baseline is a few ms (a fast
        // LAN/loopback-class link): 2ms -> 4ms is a 2x ratio and utterly
        // negligible jitter, not congestion. Require the absolute RTT to also
        // clear a floor before the ratio is trusted.
        //
        // A single high sample is not enough either: this RTT is measured
        // from frame acknowledgements, so a CPU-bound client or server shows
        // 20-40 ms spikes every couple of seconds on an idle LAN. Cutting 30%
        // on each one while recovering 5% per healthy tick drove a live
        // session from 5 Mbps to ~1.2 Mbps with 5.5 Mbps measured available,
        // and OpenH264 then skipped more frames than it sent. So the RTT has
        // to stay high for `congestion_persistence` evaluations in a row.
        let rtt_high = effective_rtt_ms >= self.config.congestion_rtt_floor_ms
            && effective_rtt_ms > baseline_ms.saturating_mul(3) / 2;
        self.high_rtt_run = if rtt_high {
            self.high_rtt_run.saturating_add(1)
        } else {
            0
        };
        let congested = match self.congestion_signal {
            CongestionSignal::Rtt => self.high_rtt_run >= self.config.congestion_persistence.max(1),
            CongestionSignal::ClientBandwidth => false,
        };
        if congested {
            // A further cut needs another full run of high samples.
            self.high_rtt_run = 0;
        }
        let mut target = if congested {
            self.current_bitrate_kbps.saturating_mul(7) / 10
        } else {
            self.current_bitrate_kbps
                .saturating_add(self.current_bitrate_kbps / 20)
                .max(self.current_bitrate_kbps.saturating_add(1))
        };

        // NetworkAutoDetect's continuous measurement counts the bytes this
        // server actually sent in each window, so it shows the link carries
        // at least that much, not what it could carry. Used as a ceiling on a
        // healthy link it feeds back on itself (send less, measure less, cap
        // lower): a live session slid from 5.8 to 2.4 Mbps that way before
        // real traffic pushed the estimate to 12 Mbps. It only reflects
        // capacity when the link is saturated, so with the RTT signal it caps
        // the target only while the link is congested. With the
        // client-bandwidth signal the operator chose it as the limit.
        let bandwidth_caps = match self.congestion_signal {
            CongestionSignal::Rtt => congested,
            CongestionSignal::ClientBandwidth => true,
        };
        if bandwidth_caps && let Some(bw) = bandwidth_kbps {
            let ceiling = (bw.saturating_mul(9) / 10).max(self.config.min_bitrate_kbps);
            target = target.min(ceiling);
        }
        target = target.clamp(self.config.min_bitrate_kbps, self.config.max_bitrate_kbps);

        let prev = self.current_bitrate_kbps;

        // Damped exponential moving average: 75% current + 25% target.
        let damped = ((u64::from(prev) * 3 + u64::from(target)) / 4) as u32;
        // Every change reconfigures the encoder, and the average alone creeps
        // up by ~1% a tick and approaches a limit a few kbps at a time: one
        // live ramp from 5 to 10 Mbps took 72 changes, the last ones 1 kbps.
        // So a change is at least MIN_BITRATE_STEP_KBPS, and within one step of the
        // target the rate settles on it.
        let min_step = (prev / 50).max(MIN_BITRATE_STEP_KBPS);
        self.current_bitrate_kbps = if target.abs_diff(damped) <= min_step {
            target
        } else if damped.abs_diff(prev) < min_step {
            if target > prev {
                prev.saturating_add(min_step)
            } else {
                prev.saturating_sub(min_step)
            }
        } else {
            damped
        }
        .clamp(self.config.min_bitrate_kbps, self.config.max_bitrate_kbps);

        if self.current_bitrate_kbps != prev {
            debug!(
                "Bitrate adaptation: {} → {} kbps (rtt={}ms, baseline={}ms, congested={}, bandwidth={:?}, target={})",
                prev,
                self.current_bitrate_kbps,
                effective_rtt_ms,
                baseline_ms,
                congested,
                bandwidth_kbps,
                target
            );
        }

        self.current_bitrate_kbps
    }

    /// Current adapted bitrate without re-evaluating.
    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }
}

#[cfg(test)]
#[expect(
    clippy::unchecked_time_subtraction,
    reason = "tests run well after process start; Instant - 1s never underflows the monotonic clock"
)]
mod tests {
    use super::*;

    fn test_state(queue_depth: u32) -> Arc<RwLock<EgfxSnapshot>> {
        Arc::new(RwLock::new(EgfxSnapshot {
            channel_ready: true,
            queue_depth,
            ..EgfxSnapshot::default()
        }))
    }

    #[test]
    fn enabled_by_default_and_when_the_key_is_omitted() {
        assert!(EncodingAdaptationConfig::default().enabled);
        let parsed: EncodingAdaptationConfig = toml::from_str("base_qp = 22").unwrap();
        assert!(parsed.enabled);
        let off: EncodingAdaptationConfig = toml::from_str("enabled = false").unwrap();
        assert!(!off.enabled);
    }

    #[test]
    fn qp_floor_rises_in_steps_only_above_base() {
        let adapt = EncodingAdaptation::new(EncodingAdaptationConfig::default(), test_state(0));
        let base = EncodingAdaptationConfig::default().base_qp;
        assert_eq!(adapt.qp_floor(base - 2), None);
        assert_eq!(adapt.qp_floor(base), None);
        assert_eq!(adapt.qp_floor(base + 3), None);
        assert_eq!(adapt.qp_floor(base + 4), Some(base + 4));
        assert_eq!(adapt.qp_floor(base + 7), Some(base + 4));
        assert_eq!(adapt.qp_floor(base + 10), Some(base + 8));

        let off = EncodingAdaptation::new(
            EncodingAdaptationConfig {
                enabled: false,
                ..EncodingAdaptationConfig::default()
            },
            test_state(0),
        );
        assert_eq!(off.qp_floor(base + 10), None);
    }

    #[test]
    fn disabled_returns_base_qp() {
        let state = test_state(10);
        let config = EncodingAdaptationConfig {
            enabled: false,
            ..EncodingAdaptationConfig::default()
        };
        let mut adapt = EncodingAdaptation::new(config, state);
        assert_eq!(adapt.adapted_qp(), 22);
    }

    #[test]
    fn enabled_responds_to_queue_depth() {
        let state = test_state(0);
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0; // Evaluate every call for testing
        let mut adapt = EncodingAdaptation::new(config, state.clone());

        // Less than a frame buffered (5000 kbps at 30 fps is about 20.8 KB a
        // frame): should decrease toward (base - 2) = 20
        state.write().queue_depth = 10_000;
        let qp = adapt.adapted_qp();
        assert!(
            qp < 22,
            "Expected QP < 22 with an almost empty queue, got {qp}"
        );

        // Simulate severe backpressure: about 9.6 frames buffered
        state.write().queue_depth = 200_000;
        // Need to wait for evaluation interval (0ms in test)
        adapt.last_evaluation = Instant::now() - Duration::from_secs(1);
        let qp = adapt.adapted_qp();
        assert!(qp > 22, "Expected QP > 22 with high queue, got {qp}");
    }

    #[test]
    fn qp_stays_within_bounds() {
        let state = test_state(10_000_000); // Extreme backpressure
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0;
        let mut adapt = EncodingAdaptation::new(config, state);

        // Run many iterations to ensure damped convergence
        for _ in 0..100 {
            adapt.last_evaluation = Instant::now() - Duration::from_secs(1);
            let qp = adapt.adapted_qp();
            assert!(qp >= 18, "QP below min: {qp}");
            assert!(qp <= 42, "QP above max: {qp}");
        }
    }

    #[test]
    fn damping_prevents_oscillation() {
        let state = test_state(0);
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0;
        let mut adapt = EncodingAdaptation::new(config, state.clone());

        // Alternate between empty and full queue
        let mut qp_values = Vec::new();
        for i in 0..20 {
            state.write().queue_depth = if i % 2 == 0 { 10_000 } else { 200_000 };
            adapt.last_evaluation = Instant::now() - Duration::from_secs(1);
            qp_values.push(adapt.adapted_qp());
        }

        // Check that consecutive QP values don't swing wildly
        for window in qp_values.windows(2) {
            let diff = window[0].abs_diff(window[1]);
            assert!(
                diff <= 5,
                "QP swing too large: {} → {} (diff {})",
                window[0],
                window[1],
                diff
            );
        }
    }

    #[test]
    fn unreported_or_suspended_queue_holds_qp() {
        let state = test_state(0);
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0;
        let mut adapt = EncodingAdaptation::new(config, state.clone());

        // FreeRDP always reports 0: no signal, so QP must not drift.
        for _ in 0..10 {
            adapt.last_evaluation = Instant::now() - Duration::from_secs(1);
            assert_eq!(adapt.adapted_qp(), 22);
        }
        state.write().queue_depth = u32::MAX;
        adapt.last_evaluation = Instant::now() - Duration::from_secs(1);
        assert_eq!(adapt.adapted_qp(), 22);
    }

    #[test]
    fn typical_mstsc_byte_backlog_is_not_backpressure() {
        // mstsc reported 42767 to 73757 bytes in live sessions: two to three
        // frames at 5000 kbps and 30 fps, below the moderate threshold of 3.
        let state = test_state(73_757);
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0;
        let mut adapt = EncodingAdaptation::new(config, state).with_frame_rate(30);
        adapt.last_evaluation = Instant::now() - Duration::from_secs(1);
        assert_eq!(adapt.adapted_qp(), 22);
    }

    #[test]
    fn should_reduce_fps_with_slow_client() {
        let state = Arc::new(RwLock::new(EgfxSnapshot {
            channel_ready: true,
            client_decode_render_us: Some(40_000), // 40ms
            ..EgfxSnapshot::default()
        }));
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        let adapt = EncodingAdaptation::new(config, state);
        assert!(adapt.should_reduce_fps());
    }

    #[test]
    fn bitrate_disabled_returns_base() {
        let state = test_state(0);
        let config = EncodingAdaptationConfig {
            enabled: false,
            ..EncodingAdaptationConfig::default()
        };
        let mut adapt = EncodingAdaptation::new(config, state);
        assert_eq!(adapt.adapted_bitrate_kbps(20, Some(8000)), 5000);
    }

    #[test]
    fn bitrate_climbs_when_network_is_healthy() {
        let state = test_state(0);
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0;
        let mut adapt = EncodingAdaptation::new(config, state);

        let mut last = adapt.current_bitrate_kbps();
        for _ in 0..10 {
            adapt.last_bitrate_evaluation = Instant::now() - Duration::from_secs(1);
            let bitrate = adapt.adapted_bitrate_kbps(20, None);
            assert!(
                bitrate >= last,
                "expected non-decreasing bitrate, got {bitrate} after {last}"
            );
            last = bitrate;
        }
        assert!(
            last > 5000,
            "expected bitrate to climb above base, got {last}"
        );
    }

    fn evaluate(adapt: &mut EncodingAdaptation, rtt_ms: u32, bandwidth_kbps: Option<u32>) -> u32 {
        adapt.last_bitrate_evaluation = Instant::now() - Duration::from_secs(1);
        adapt.adapted_bitrate_kbps(rtt_ms, bandwidth_kbps)
    }

    fn adaptation_with(
        configure: impl FnOnce(&mut EncodingAdaptationConfig),
    ) -> EncodingAdaptation {
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0;
        configure(&mut config);
        let mut adapt = EncodingAdaptation::new(config, test_state(0));
        // Establish a healthy baseline first.
        for _ in 0..5 {
            evaluate(&mut adapt, 20, None);
        }
        adapt
    }

    /// A healthy ramp to the ceiling moves in steps worth an encoder
    /// reconfiguration and lands on the ceiling, instead of approaching it a
    /// few kbps at a time.
    #[test]
    fn bitrate_ramp_steps_are_meaningful_and_reach_the_ceiling() {
        let mut adapt = adaptation_with(|_| {});
        let mut changes = 0;
        let mut rate = adapt.current_bitrate_kbps();
        for _ in 0..200 {
            let next = evaluate(&mut adapt, 20, None);
            if next != rate {
                changes += 1;
                assert!(
                    next - rate >= (rate / 50).max(MIN_BITRATE_STEP_KBPS).min(10000 - rate),
                    "step {rate} -> {next} is too small"
                );
            }
            rate = next;
        }
        assert_eq!(rate, 10000, "the ramp settles on the ceiling");
        assert!(changes < 40, "{changes} changes to go from base to ceiling");
    }

    #[test]
    fn bitrate_sustained_rtt_spike_triggers_decrease() {
        let mut adapt = adaptation_with(|_| {});
        let before_spike = adapt.current_bitrate_kbps();

        // RTT stays well above the learned baseline for the default three
        // evaluations; the third one cuts.
        evaluate(&mut adapt, 200, None);
        evaluate(&mut adapt, 200, None);
        let after_spike = evaluate(&mut adapt, 200, None);
        assert!(
            after_spike < before_spike,
            "expected a sustained RTT spike to reduce bitrate: {before_spike} -> {after_spike}"
        );
    }

    #[test]
    fn bitrate_ignores_an_isolated_rtt_spike() {
        let mut adapt = adaptation_with(|_| {});

        // One or two high samples between healthy ones, as a CPU-bound host
        // produces, never cut.
        for rtt in [200, 20, 200, 200, 20, 200] {
            let before = adapt.current_bitrate_kbps();
            let after = evaluate(&mut adapt, rtt, None);
            assert!(after >= before, "rtt {rtt} cut {before} -> {after}");
        }
    }

    #[test]
    fn bitrate_congestion_persistence_is_configurable() {
        let mut adapt = adaptation_with(|config| config.congestion_persistence = 1);
        let before = adapt.current_bitrate_kbps();
        assert!(evaluate(&mut adapt, 200, None) < before);
    }

    #[test]
    fn bitrate_client_bandwidth_signal_ignores_rtt_but_respects_the_estimate() {
        let mut adapt =
            adaptation_with(|config| config.congestion_signal = "client-bandwidth".to_string());

        for _ in 0..5 {
            let before = adapt.current_bitrate_kbps();
            assert!(evaluate(&mut adapt, 500, None) >= before);
        }

        // The estimate still caps it: 90% of 2000 kbps is the ceiling.
        for _ in 0..40 {
            evaluate(&mut adapt, 500, Some(2000));
        }
        assert!(adapt.current_bitrate_kbps() <= 1800);
    }

    #[test]
    fn bitrate_ignores_millisecond_jitter_on_a_fast_link() {
        let state = test_state(0);
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0;
        let mut adapt = EncodingAdaptation::new(config, state);

        // Establish a very low baseline, as a real LAN/loopback-class link
        // would report (this session's live test learned a 2ms baseline).
        adapt.last_bitrate_evaluation = Instant::now() - Duration::from_secs(1);
        adapt.adapted_bitrate_kbps(2, None);
        let before = adapt.current_bitrate_kbps();

        // A few ms of jitter is a >1.5x ratio over a 2ms baseline but is not
        // remotely congestion -- must not trigger the AIMD cut.
        for rtt in [3, 4, 5, 4, 3] {
            adapt.last_bitrate_evaluation = Instant::now() - Duration::from_secs(1);
            let bitrate = adapt.adapted_bitrate_kbps(rtt, None);
            assert!(
                bitrate >= before,
                "millisecond-scale jitter over a tiny baseline cut bitrate: \
                 {before} -> {bitrate} at rtt={rtt}ms"
            );
        }
    }

    #[test]
    fn bitrate_ignores_a_low_bandwidth_estimate_on_a_healthy_link() {
        // The measurement only counts what was sent, so on a healthy link it
        // must not pull the bitrate down to itself.
        let mut adapt = adaptation_with(|_| {});
        let before = adapt.current_bitrate_kbps();
        for _ in 0..40 {
            evaluate(&mut adapt, 20, Some(2000));
        }
        assert!(adapt.current_bitrate_kbps() >= before);
    }

    #[test]
    fn bitrate_respects_bandwidth_ceiling_while_congested() {
        let mut adapt = adaptation_with(|config| config.congestion_persistence = 1);
        for _ in 0..60 {
            evaluate(&mut adapt, 200, Some(2000));
        }
        // Damped EMA converges toward the 90%-of-bandwidth ceiling (1800) but
        // never overshoots it upward.
        let bitrate = adapt.current_bitrate_kbps();
        assert!(
            bitrate <= 2000,
            "expected convergence toward bandwidth ceiling, got {bitrate}"
        );
    }

    #[test]
    fn bitrate_stays_within_configured_bounds() {
        let state = test_state(0);
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        config.evaluation_interval_ms = 0;
        config.min_bitrate_kbps = 1000;
        config.max_bitrate_kbps = 6000;
        let mut adapt = EncodingAdaptation::new(config, state);

        for i in 0..50 {
            adapt.last_bitrate_evaluation = Instant::now() - Duration::from_secs(1);
            // Alternate healthy and congested RTT to stress both directions.
            let rtt = if i % 2 == 0 { 20 } else { 500 };
            let bitrate = adapt.adapted_bitrate_kbps(rtt, None);
            assert!(bitrate >= 1000, "bitrate below min: {bitrate}");
            assert!(bitrate <= 6000, "bitrate above max: {bitrate}");
        }
    }

    #[test]
    fn should_not_reduce_fps_with_fast_client() {
        let state = Arc::new(RwLock::new(EgfxSnapshot {
            channel_ready: true,
            client_decode_render_us: Some(5_000), // 5ms
            ..EgfxSnapshot::default()
        }));
        let mut config = EncodingAdaptationConfig::default();
        config.enabled = true;
        let adapt = EncodingAdaptation::new(config, state);
        assert!(!adapt.should_reduce_fps());
    }

    #[test]
    fn bandwidth_estimator_none_until_first_accepted_sample() {
        let mut est = BandwidthEstimator::new(8);
        assert_eq!(est.observe(1, None), None);
    }

    #[test]
    fn bandwidth_estimator_accepts_sample_with_demand() {
        let mut est = BandwidthEstimator::new(8);
        est.note_frame_sent();
        est.note_frame_sent();
        assert_eq!(est.observe(1, Some(500)), Some(500));
    }

    #[test]
    fn bandwidth_estimator_rejects_low_sample_without_demand() {
        let mut est = BandwidthEstimator::new(8);
        // Establish a high-water mark with demand first.
        est.note_frame_sent();
        est.note_frame_sent();
        assert_eq!(est.observe(1, Some(600)), Some(600));

        // A later low-demand sample (e.g. the loop fired once on the tail
        // end of an idle stretch) must not drag the ceiling down.
        est.note_frame_sent();
        assert_eq!(est.observe(2, Some(11)), Some(600));
    }

    #[test]
    fn bandwidth_estimator_accepts_low_sample_without_demand_if_it_raises_ceiling() {
        let mut est = BandwidthEstimator::new(8);
        // No demand at all, but there is also no prior estimate -- a sample
        // that would RAISE (or establish) the ceiling is trusted regardless,
        // per BBR's own gate.
        assert_eq!(est.observe(1, Some(11)), Some(11));
    }

    #[test]
    fn bandwidth_estimator_ignores_repeated_generation() {
        let mut est = BandwidthEstimator::new(8);
        est.note_frame_sent();
        est.note_frame_sent();
        assert_eq!(est.observe(1, Some(500)), Some(500));

        // Same generation reported again (e.g. polled more than once before
        // a new window closes) must not be treated as a second, independent
        // low-demand sample.
        assert_eq!(est.observe(1, Some(11)), Some(500));
    }

    #[test]
    fn bandwidth_estimator_window_ages_out_stale_high_sample() {
        let mut est = BandwidthEstimator::new(3);
        est.note_frame_sent();
        est.note_frame_sent();
        assert_eq!(est.observe(1, Some(1000)), Some(1000));

        // Fill the window with genuinely low, demand-backed samples (a real
        // sustained drop, not idle noise) until the stale high sample ages
        // out of the 3-sample window.
        for generation in 2..=4 {
            est.note_frame_sent();
            est.note_frame_sent();
            est.observe(generation, Some(50));
        }

        assert_eq!(
            est.observe(5, Some(50)),
            Some(50),
            "stale high sample should have aged out of a 3-sample window"
        );
    }
}
