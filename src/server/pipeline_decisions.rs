//! Pure decision logic lifted out of the `start_pipeline` per-frame loop.
//!
//! These functions carry no `.await`, no I/O, and no shared-state borrows, so
//! they are unit-testable in isolation — unlike the same logic when it lived
//! inline inside the ~1900-line pipeline closure (see the architecture audit's
//! H4/M2 findings). The closure now calls these and keeps only the orchestration
//! (channel sends, encoder construction, logging) at the call sites.

use crate::damage::DamageRegion;

/// Per-frame presentation timestamp for the H.264 encode path.
///
/// Prefers the PipeWire PTS (nanoseconds → milliseconds) when present;
/// otherwise synthesizes a monotonic timestamp from the sent-frame count and
/// the configured target FPS. `target_fps` is clamped to ≥1 to avoid a divide
/// by zero on a misconfigured `[video] target_fps = 0`.
pub(crate) fn compute_timestamp_ms(pts: u64, frames_sent: u64, target_fps: u32) -> u64 {
    if pts > 0 {
        pts / 1_000_000
    } else {
        let frame_interval_ms = 1000 / u64::from(target_fps.max(1));
        frames_sent * frame_interval_ms
    }
}

/// Fraction of the frame area covered by damage regions (0.0 when nothing
/// changed). Drives adaptive-FPS activity tracking and the latency governor.
pub(crate) fn compute_damage_ratio(regions: &[DamageRegion], width: u32, height: u32) -> f32 {
    if regions.is_empty() {
        return 0.0;
    }
    let frame_area = u64::from(width) * u64::from(height);
    if frame_area == 0 {
        return 0.0;
    }
    let damage_area: u64 = regions.iter().map(DamageRegion::area).sum();
    damage_area as f32 / frame_area as f32
}

/// Resolve the AVC444-vs-AVC420 codec decision from the configured preference,
/// the client's advertised AVC444 capability, and the `[egfx] avc444_enabled`
/// config flag. Returns the decision plus the human-readable reason the caller
/// logs, so the branch-by-branch logging is preserved without keeping the
/// decision tree inline in the pipeline loop.
pub(crate) fn resolve_avc444_enabled(
    codec_pref: &str,
    client_supports_avc444: bool,
    config_avc444_enabled: bool,
) -> (bool, &'static str) {
    match codec_pref {
        "avc420" => (false, "Codec preference: AVC420 forced by config"),
        "avc444" => {
            if client_supports_avc444 && config_avc444_enabled {
                (true, "Codec preference: AVC444 requested and supported")
            } else if !client_supports_avc444 {
                (
                    false,
                    "Codec preference: AVC444 requested but client doesn't support it, using AVC420",
                )
            } else {
                (
                    false,
                    "Codec preference: AVC444 requested but disabled in config, using AVC420",
                )
            }
        }
        // "auto" or unrecognized: use the best mutually-available codec.
        _ => {
            if config_avc444_enabled && client_supports_avc444 {
                (
                    true,
                    "Codec preference: auto → AVC444 (client supports, enabled in config)",
                )
            } else if !config_avc444_enabled {
                (
                    false,
                    "Codec preference: auto → AVC420 (AVC444 disabled in config)",
                )
            } else {
                (
                    false,
                    "Codec preference: auto → AVC420 (client doesn't support AVC444)",
                )
            }
        }
    }
}

/// Result of the L2 stress-detector evaluation.
pub(crate) struct StressIdrEval {
    /// Whether an early IDR should be requested to break the P-slice chain.
    pub should_trigger: bool,
    /// Drop rate over the window (kept for the caller's diagnostic log).
    pub drop_rate: f64,
}

/// Decide whether sustained frame drops warrant an early IDR.
///
/// An early IDR is requested only when the drop rate over the rolling window
/// exceeds the threshold AND the sample is meaningful (≥5 frames) AND the
/// post-trigger cooldown has elapsed AND enough time has passed since the last
/// IDR — the conjunction that stops mstsc's decoder from desyncing on a long
/// arrival-delayed P-slice chain without flapping.
pub(crate) fn evaluate_stress_idr_trigger(
    dropped_in_window: u64,
    sent_in_window: u64,
    drop_rate_threshold: f64,
    cooldown_elapsed_ms: u64,
    cooldown_ms: u64,
    ms_since_last_idr: u64,
    min_idr_gap_ms: u64,
) -> StressIdrEval {
    let total_in_window = dropped_in_window + sent_in_window;
    let drop_rate = if total_in_window > 0 {
        dropped_in_window as f64 / total_in_window as f64
    } else {
        0.0
    };
    let should_trigger = drop_rate > drop_rate_threshold
        && total_in_window >= 5
        && cooldown_elapsed_ms > cooldown_ms
        && ms_since_last_idr > min_idr_gap_ms;
    StressIdrEval {
        should_trigger,
        drop_rate,
    }
}

/// Result of the compositor-hint trust evaluation.
pub(crate) struct CompositorTrustEval {
    /// Updated consecutive-high-divergence counter (feed back into the next call).
    pub new_consecutive_count: u32,
    /// Whether compositor damage hints should now be distrusted for the rest
    /// of this connection.
    pub should_distrust: bool,
}

/// Decide whether the periodic compositor-hint-vs-pixel-diff calibration
/// probe has diverged enough, consecutively enough, to stop trusting
/// compositor-supplied damage regions for the rest of this connection.
///
/// `divergence_pp` is the absolute delta (percentage points) between the
/// compositor-hint damage ratio and the pixel-diff damage ratio for one
/// probe sample. A single high-divergence sample does not distrust — only
/// `required_consecutive` samples in a row do, so one real full-screen
/// redraw landing on a probe frame can't misfire this. Any sample within
/// threshold resets the counter to 0 (consecutive, not cumulative).
pub(crate) fn evaluate_compositor_trust(
    divergence_pp: f32,
    consecutive_high_divergence: u32,
    threshold_pp: f32,
    required_consecutive: u32,
) -> CompositorTrustEval {
    let exceeds = divergence_pp.abs() > threshold_pp;
    let new_consecutive_count = if exceeds {
        consecutive_high_divergence + 1
    } else {
        0
    };
    CompositorTrustEval {
        new_consecutive_count,
        should_distrust: new_consecutive_count >= required_consecutive,
    }
}

/// Result of the orientation-calibration probe evaluation.
pub(crate) struct OrientationCalibrationEval {
    /// Updated consecutive-match counter (feed back into the next call).
    pub new_consecutive_match: u32,
    /// Whether this transform value should now be locked in for the stream.
    pub locked: bool,
}

/// Decide whether a cursor-warp orientation probe has matched the expected
/// corner consistently enough, consecutively enough, to lock in a detected
/// transform for the rest of this stream's lifetime.
///
/// Mirrors `evaluate_compositor_trust`'s consecutive-sample discipline: a
/// single matching sample does not lock — only `required_consecutive`
/// matches in a row do, so one stray misdetection (a real user nudging the
/// mouse mid-probe, a compositor animation obscuring the glyph, transient
/// diff noise) can't lock a wrong value. Any non-matching sample resets the
/// counter to 0 (consecutive, not cumulative).
pub(crate) fn evaluate_orientation_calibration(
    matched: bool,
    consecutive_match: u32,
    required_consecutive: u32,
) -> OrientationCalibrationEval {
    let new_consecutive_match = if matched { consecutive_match + 1 } else { 0 };
    OrientationCalibrationEval {
        new_consecutive_match,
        locked: new_consecutive_match >= required_consecutive,
    }
}

/// Orientation transforms considered by self-calibration.
///
/// Deliberately a strict subset of the 8 SPA/wl_output transform values.
/// Every confirmed real-world case (KWin virtual-output screencast
/// delivering a vertically-flipped buffer with no metadata) is a pure axis
/// mirror, never a rotation. The 4 rotation-involving values (90, 270,
/// flipped-90, flipped-270) require a transpose, and two of them (270 and
/// flipped-270) collapse to an identical point-mapping under this
/// codebase's actual transpose+flip composition in `apply_frame_transform`
/// — close enough to a red flag that hand-derived rotation geometry isn't
/// trusted here. Scope calibration to what real bugs actually look like.
pub(crate) const ORIENTATION_CALIBRATION_CANDIDATES: [u32; 4] = [0, 2, 4, 6];

/// Map a point through one of the 4 flip-only transform values (identity,
/// 180, horizontal-mirror, vertical-mirror).
///
/// Matches `apply_frame_transform`'s pixel semantics exactly for these 4
/// values (`flip_vertical`/`flip_horizontal` are pure axis mirrors with no
/// transpose, so the point-geometry is unambiguous and verifiable by
/// inspection, unlike the rotation values). `width`/`height` are the
/// frame's dimensions, unchanged by any of these 4 transforms — only the
/// rotation values swap them.
pub(crate) fn apply_point_flip_transform(
    x: f64,
    y: f64,
    width: u32,
    height: u32,
    transform: u32,
) -> (f64, f64) {
    let (w, h) = (f64::from(width), f64::from(height));
    match transform {
        2 => (w - 1.0 - x, h - 1.0 - y), // 180: flip_vertical + flip_horizontal
        4 => (w - 1.0 - x, y),           // Flipped: flip_horizontal only
        6 => (x, h - 1.0 - y),           // Flipped180: flip_vertical only
        _ => (x, y),                     // 0 / unknown: identity
    }
}

/// Given the two commanded cursor positions used by one calibration sample
/// (see `orientation_calibration.rs`) and the changed-pixel clusters a
/// before/after diff actually located in the raw captured buffer, solve for
/// which of the 4 flip-only transform candidates reconciles them.
///
/// A cursor-move diff naturally produces two disjoint changed-pixel clusters
/// (the glyph-sized blob it vacated, and the one it landed in) — never one
/// blended point. Matching only one commanded point against one cluster is
/// prone to false matches (e.g. a candidate that happens to explain the
/// departure point but says nothing about the arrival point). Requiring both
/// `point_a` and `point_b` to each land within `tolerance_px` of a distinct
/// cluster, under the SAME candidate transform, is a much stronger check.
///
/// `clusters` need not be pre-sorted or restricted to exactly two entries;
/// this tries every ordered pairing of two distinct clusters against
/// (`point_a`, `point_b`). Returns the first candidate transform for which
/// some such pairing matches; `None` if no candidate explains any pairing.
pub(crate) fn solve_flip_transform_from_two_points(
    point_a: (f64, f64),
    point_b: (f64, f64),
    clusters: &[(f64, f64)],
    frame_width: u32,
    frame_height: u32,
    tolerance_px: f64,
) -> Option<u32> {
    if clusters.len() < 2 {
        return None;
    }
    let close = |x: f64, y: f64, (cx, cy): (f64, f64)| {
        (x - cx).abs() <= tolerance_px && (y - cy).abs() <= tolerance_px
    };
    ORIENTATION_CALIBRATION_CANDIDATES
        .into_iter()
        .find(|&transform| {
            let (ax, ay) = apply_point_flip_transform(
                point_a.0,
                point_a.1,
                frame_width,
                frame_height,
                transform,
            );
            let (bx, by) = apply_point_flip_transform(
                point_b.0,
                point_b.1,
                frame_width,
                frame_height,
                transform,
            );
            clusters.iter().enumerate().any(|(i, &ca)| {
                close(ax, ay, ca)
                    && clusters
                        .iter()
                        .enumerate()
                        .any(|(j, &cb)| j != i && close(bx, by, cb))
            })
        })
}

/// How many consecutive input-injection failures before we treat the EIS
/// session as dead rather than transiently noisy, and attempt to recover it.
///
/// Matches the 3-consecutive-sample threshold already used elsewhere in this
/// codebase for the same class of decision: `ClipboardFailed` reporting
/// (`clipboard/manager/mod.rs`) and portal frame-failure escalation
/// (`session/strategies/portal_generic.rs`) both use 3. Not an invented
/// number — the established bar for "stop tolerating noise, this is real."
pub(crate) const INJECTION_RECOVERY_FAILURE_THRESHOLD: u64 = 3;

/// Minimum gap between input-session recovery attempts.
///
/// Without this, a session that stays broken for a reason recovery can't fix
/// (e.g. the whole portal daemon is gone, not just the EIS socket) would get
/// a fresh `ConnectToEIS()` attempt on every single subsequent injection
/// failure — potentially many per second under active typing/mouse use.
pub(crate) const INJECTION_RECOVERY_COOLDOWN: std::time::Duration =
    std::time::Duration::from_secs(5);

/// Whether a consecutive-injection-failure count should trigger an attempt
/// to recover the input session (`SessionHandle::activate_input()`).
///
/// `time_since_last_attempt` is `None` if no recovery attempt has been made
/// yet this connection.
pub(crate) fn should_attempt_injection_recovery(
    consecutive_failures: u64,
    time_since_last_attempt: Option<std::time::Duration>,
) -> bool {
    consecutive_failures >= INJECTION_RECOVERY_FAILURE_THRESHOLD
        && time_since_last_attempt.is_none_or(|elapsed| elapsed >= INJECTION_RECOVERY_COOLDOWN)
}

/// Frames in a row with nothing changed before the capture is asked to slow
/// down. A source that sends only on damage can't produce a run this long, and
/// one that streams to a still desktop does so within a fifth of a second.
pub(crate) const IDLE_AFTER_FRAMES: u32 = 8;

/// What the pipeline should do with the capture's frame gate after a frame.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GateAdvice {
    Close,
    Open,
    Keep,
}

/// Tracks whether the desktop has been still long enough to stop taking every
/// captured frame. A frame whose only news is a moved cursor says nothing about
/// the picture, so it neither counts toward stillness nor breaks it.
#[derive(Debug, Default)]
pub(crate) struct IdleCapture {
    still_run: u32,
    closed: bool,
}

impl IdleCapture {
    pub(crate) fn observe(&mut self, still: bool, cursor_moved: bool) -> GateAdvice {
        if !still {
            self.still_run = 0;
            return if std::mem::take(&mut self.closed) {
                GateAdvice::Open
            } else {
                GateAdvice::Keep
            };
        }
        if cursor_moved {
            return GateAdvice::Keep;
        }
        self.still_run = self.still_run.saturating_add(1);
        if self.still_run >= IDLE_AFTER_FRAMES && !self.closed {
            self.closed = true;
            return GateAdvice::Close;
        }
        GateAdvice::Keep
    }
}

/// The scale a client's monitor asks for, in percent.
///
/// MS-RDPBCGR 2.2.1.3.2 says to ignore both factors unless the desktop factor is
/// 100 to 500 and the device factor is 100, 140 or 180. The device factor itself
/// only applies to Windows Store apps (the same document's glossary), so a Linux
/// desktop follows the desktop factor alone.
pub(crate) fn client_scale_percent(desktop: Option<u32>, device: Option<u32>) -> Option<u32> {
    let desktop = desktop?;
    ((100..=500).contains(&desktop) && matches!(device?, 100 | 140 | 180)).then_some(desktop)
}

/// The scale closest to `percent`, within 5%, that Mutter can paint a `width` by
/// `height` monitor at.
///
/// Mutter lays a monitor out at `round(pixels / scale)` and paints
/// `round(logical * scale)` rows into a buffer sized for the pixels, without
/// checking a scale it was handed. One that doesn't round-trip overflows the buffer
/// and crashes gnome-shell (Mutter 50.6: 1100x700 at 1.5 paints 701 rows into 700),
/// so nothing else may reach it.
pub(crate) fn paintable_scale(width: u32, height: u32, percent: u32) -> Option<f64> {
    if width == 0 || height == 0 || percent == 0 {
        return None;
    }
    let wanted = f64::from(percent) / 100.0;
    let nearest = (f64::from(width) / wanted).round() as i64;
    let reach = (nearest / 20).max(1);
    (0..=reach)
        .flat_map(|step| [nearest - step, nearest + step])
        .filter(|logical_width| *logical_width > 0)
        .map(|logical_width| f64::from(width) / logical_width as f64)
        .filter(|scale| (scale - wanted).abs() <= wanted * 0.05)
        .find(|scale| round_trips(width, *scale) && round_trips(height, *scale))
}

/// Mutter's own arithmetic, in its own `float`.
fn round_trips(pixels: u32, scale: f64) -> bool {
    let scale = scale as f32;
    let logical = (pixels as f32 / scale).round();
    (logical * scale).round() as u32 == pixels
}

/// A scale this close to what the compositor reports needs no change.
const SCALE_ALREADY_MATCHES: f64 = 0.01;

/// What this connection's client wants of a virtual monitor's scale, and what has
/// been asked of Mutter on its behalf. Mutter keeps a preferred scale for the life
/// of the stream, through later resizes, so once one is set every resize has to
/// publish one that's safe for the new size.
#[derive(Debug, Default)]
pub(crate) struct ClientScale {
    connection: u64,
    wanted_percent: Option<u32>,
    published: Option<f64>,
    noted_no_scale: bool,
}

impl ClientScale {
    /// A new connection has a new Mutter session, which knows nothing of the last.
    pub(crate) fn observe_connection(&mut self, connection: u64) {
        if connection != self.connection {
            *self = Self {
                connection,
                ..Self::default()
            };
        }
    }

    pub(crate) fn want(&mut self, percent: u32) {
        self.wanted_percent = Some(percent);
    }

    pub(crate) fn is_wanted(&self) -> bool {
        self.wanted_percent.is_some()
    }

    /// True the first time it's asked on a connection.
    pub(crate) fn first_notice_of_no_scale(&mut self) -> bool {
        !std::mem::replace(&mut self.noted_no_scale, true)
    }

    /// The scale to publish for a monitor about to be `width` by `height`. A size
    /// nothing near the wanted scale fits gets 1, which always fits.
    pub(crate) fn scale_to_publish(&self, width: u32, height: u32) -> Option<f64> {
        let percent = self.wanted_percent?;
        let scale = paintable_scale(width, height, percent).unwrap_or(1.0);
        (self.published != Some(scale)).then_some(scale)
    }

    /// Whether the wanted scale is worth restarting the stream for at this size.
    pub(crate) fn worth_applying(&self, width: u32, height: u32, compositor_scale: f64) -> bool {
        self.scale_to_publish(width, height)
            .is_some_and(|scale| (scale - compositor_scale).abs() >= SCALE_ALREADY_MATCHES)
    }

    pub(crate) fn published(&mut self, scale: f64) {
        self.published = Some(scale);
    }
}

/// How long a client must keep asking for no output before frames stop. Clients
/// pulse the request under load (see `DisplayContext::display_suppressed`).
const OUTPUT_SUPPRESSION_DEBOUNCE: std::time::Duration = std::time::Duration::from_secs(1);

/// What a look at the client's request for no output changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputSuppressionChange {
    Unchanged,
    /// Frames are held back from now on.
    Engaged,
    /// The client wants output again and needs a full picture.
    Released,
}

/// Holds frames back while a client has asked for no output (a Suppress Output
/// PDU with no rectangle, which mstsc sends when minimized), so nothing is
/// encoded or sent for a picture it can't show.
///
/// mstsc also sends that during its connect handshake, and a client held back
/// then never recovers its surface. So the wait starts only once a connection
/// has been sent a frame.
#[derive(Debug, Default)]
pub(crate) struct OutputSuppression {
    requested_since: Option<std::time::Instant>,
    engaged: bool,
}

impl OutputSuppression {
    pub(crate) fn observe(
        &mut self,
        requested: bool,
        frame_delivered: bool,
        now: std::time::Instant,
    ) -> OutputSuppressionChange {
        if !requested {
            self.requested_since = None;
            return if std::mem::take(&mut self.engaged) {
                OutputSuppressionChange::Released
            } else {
                OutputSuppressionChange::Unchanged
            };
        }
        if !frame_delivered || self.engaged {
            return OutputSuppressionChange::Unchanged;
        }
        let since = *self.requested_since.get_or_insert(now);
        if now.duration_since(since) < OUTPUT_SUPPRESSION_DEBOUNCE {
            return OutputSuppressionChange::Unchanged;
        }
        self.engaged = true;
        OutputSuppressionChange::Engaged
    }

    pub(crate) fn holds_frames(&self) -> bool {
        self.engaged
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ClientScale, OutputSuppression, OutputSuppressionChange as Change, client_scale_percent,
        paintable_scale,
    };

    #[test]
    fn a_client_scale_counts_only_when_both_factors_are_valid() {
        assert_eq!(client_scale_percent(Some(150), Some(100)), Some(150));
        assert_eq!(client_scale_percent(Some(100), Some(140)), Some(100));
        assert_eq!(client_scale_percent(Some(500), Some(180)), Some(500));
        // MS-RDPBCGR 2.2.1.3.2: Out of range, either one, and both are ignored.
        assert_eq!(client_scale_percent(Some(99), Some(100)), None);
        assert_eq!(client_scale_percent(Some(501), Some(100)), None);
        assert_eq!(client_scale_percent(Some(150), Some(120)), None);
        // An older client sends neither field.
        assert_eq!(client_scale_percent(None, Some(100)), None);
        assert_eq!(client_scale_percent(Some(150), None), None);
    }

    /// Mutter's layout and paint arithmetic, in its own `float`.
    fn mutter_paints_exactly(width: u32, height: u32, scale: f64) -> bool {
        let scale = scale as f32;
        [width, height].into_iter().all(|pixels| {
            let logical = (pixels as f32 / scale).round();
            (logical * scale).round() as u32 == pixels
        })
    }

    #[test]
    fn a_scale_that_divides_evenly_is_used_as_asked() {
        assert_eq!(paintable_scale(1920, 1080, 150), Some(1.5));
        assert_eq!(paintable_scale(1920, 1080, 200), Some(2.0));
        assert_eq!(paintable_scale(1920, 1080, 125), Some(1.25));
        assert_eq!(paintable_scale(1280, 800, 100), Some(1.0));
    }

    #[test]
    fn every_size_a_window_drag_can_reach_gets_a_scale_mutter_can_paint_or_none() {
        for width in (640..2000).step_by(37) {
            for height in (480..1300).step_by(41) {
                for percent in [125, 150, 175, 200, 250] {
                    if let Some(scale) = paintable_scale(width, height, percent) {
                        assert!(
                            mutter_paints_exactly(width, height, scale),
                            "{width}x{height} at {percent}% gave {scale}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn common_desktops_keep_the_scale_they_ask_for() {
        for (width, height) in [
            (1280, 720),
            (1280, 800),
            (1366, 768),
            (1440, 900),
            (1600, 900),
            (1920, 1080),
            (1920, 1200),
            (2560, 1440),
            (2560, 1600),
            (2880, 1800),
            (3840, 2160),
        ] {
            for percent in [100, 125, 150, 175, 200] {
                let scale = paintable_scale(width, height, percent)
                    .unwrap_or_else(|| panic!("{width}x{height} at {percent}%"));
                assert!((scale - f64::from(percent) / 100.0).abs() < 0.05, "{scale}");
            }
        }
    }

    #[test]
    fn the_size_that_crashed_mutter_gets_a_neighbouring_scale() {
        // 700 / 1.5 rounds to 467 logical rows, and 467 * 1.5 rounds to 701 rows
        // in a buffer of 700.
        assert!(!mutter_paints_exactly(1100, 700, 1.5));
        let scale = paintable_scale(1100, 700, 150).expect("a neighbour fits");
        assert!(mutter_paints_exactly(1100, 700, scale));
        assert!((scale - 1.5).abs() <= 0.075, "{scale}");
    }

    #[test]
    fn every_scale_returned_is_one_mutter_paints_exactly() {
        for (width, height) in [
            (1024, 768),
            (1100, 700),
            (1280, 720),
            (1280, 800),
            (1366, 768),
            (1440, 900),
            (1600, 900),
            (1920, 1080),
            (1920, 1200),
            (2560, 1440),
            (2880, 1800),
            (3840, 2160),
            (1101, 701),
            (800, 601),
        ] {
            for percent in (100..=500).step_by(25) {
                if let Some(scale) = paintable_scale(width, height, percent) {
                    assert!(
                        mutter_paints_exactly(width, height, scale),
                        "{width}x{height} at {percent}% gave {scale}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_size_nothing_fits_is_refused() {
        assert_eq!(paintable_scale(5, 7, 150), None);
        assert_eq!(paintable_scale(0, 700, 150), None);
        assert_eq!(paintable_scale(1100, 700, 0), None);
    }

    #[test]
    fn a_wanted_scale_is_published_once_for_a_size() {
        let mut scale = ClientScale::default();
        assert_eq!(scale.scale_to_publish(1920, 1080), None);
        scale.want(150);
        assert_eq!(scale.scale_to_publish(1920, 1080), Some(1.5));
        assert!(scale.worth_applying(1920, 1080, 1.0));
        scale.published(1.5);
        assert_eq!(scale.scale_to_publish(1920, 1080), None);
        assert!(!scale.worth_applying(1920, 1080, 1.5));
    }

    #[test]
    fn a_resize_after_a_scale_republishes_one_safe_for_the_new_size() {
        let mut scale = ClientScale::default();
        scale.want(150);
        scale.published(1.5);
        let safe = scale
            .scale_to_publish(1100, 700)
            .expect("the size changed what fits");
        assert!(mutter_paints_exactly(1100, 700, safe));
        // Nothing near 150% fits this one, and 1 always does.
        assert_eq!(scale.scale_to_publish(5, 7), Some(1.0));
    }

    #[test]
    fn a_scale_already_in_place_is_not_worth_a_restart() {
        let mut scale = ClientScale::default();
        scale.want(100);
        assert!(!scale.worth_applying(1920, 1080, 1.0));
        scale.want(150);
        assert!(scale.worth_applying(1920, 1080, 1.0));
    }

    #[test]
    fn a_capture_with_no_scale_is_noted_once_a_connection() {
        let mut scale = ClientScale::default();
        scale.observe_connection(1);
        assert!(!scale.is_wanted());
        scale.want(150);
        assert!(scale.is_wanted());
        assert!(scale.first_notice_of_no_scale());
        assert!(!scale.first_notice_of_no_scale());
        scale.observe_connection(2);
        assert!(!scale.is_wanted());
        assert!(scale.first_notice_of_no_scale());
    }

    #[test]
    fn a_new_connection_starts_over() {
        let mut scale = ClientScale::default();
        scale.observe_connection(1);
        scale.want(150);
        scale.published(1.5);
        scale.observe_connection(1);
        assert_eq!(scale.scale_to_publish(1920, 1080), None);
        scale.observe_connection(2);
        assert_eq!(scale.scale_to_publish(1920, 1080), None);
        scale.want(150);
        assert_eq!(scale.scale_to_publish(1920, 1080), Some(1.5));
    }

    #[test]
    fn output_stops_only_after_the_request_has_held_for_a_second() {
        let start = std::time::Instant::now();
        let later = |ms| start + std::time::Duration::from_millis(ms);
        let mut gate = OutputSuppression::default();
        assert_eq!(gate.observe(true, true, later(0)), Change::Unchanged);
        assert_eq!(gate.observe(true, true, later(999)), Change::Unchanged);
        assert!(!gate.holds_frames());
        assert_eq!(gate.observe(true, true, later(1000)), Change::Engaged);
        assert!(gate.holds_frames());
        assert_eq!(gate.observe(true, true, later(2000)), Change::Unchanged);
    }

    #[test]
    fn a_pulsed_request_never_stops_output() {
        let start = std::time::Instant::now();
        let later = |ms| start + std::time::Duration::from_millis(ms);
        let mut gate = OutputSuppression::default();
        for ms in (0..5000).step_by(500) {
            let requested = (ms / 500) % 2 == 0;
            assert_eq!(gate.observe(requested, true, later(ms)), Change::Unchanged);
        }
        assert!(!gate.holds_frames());
    }

    #[test]
    fn a_request_before_the_first_frame_waits_for_that_frame() {
        // mstsc asks during its handshake; held back then, its surface never recovers.
        let start = std::time::Instant::now();
        let later = |ms| start + std::time::Duration::from_millis(ms);
        let mut gate = OutputSuppression::default();
        assert_eq!(gate.observe(true, false, later(0)), Change::Unchanged);
        assert_eq!(gate.observe(true, false, later(5000)), Change::Unchanged);
        // The second counts from the frame, not from the request.
        assert_eq!(gate.observe(true, true, later(5001)), Change::Unchanged);
        assert_eq!(gate.observe(true, true, later(5500)), Change::Unchanged);
        assert_eq!(gate.observe(true, true, later(6001)), Change::Engaged);
    }

    #[test]
    fn asking_for_output_again_releases_at_once() {
        let start = std::time::Instant::now();
        let later = |ms| start + std::time::Duration::from_millis(ms);
        let mut gate = OutputSuppression::default();
        gate.observe(true, true, later(0));
        gate.observe(true, true, later(1000));
        assert_eq!(gate.observe(false, true, later(1001)), Change::Released);
        assert!(!gate.holds_frames());
        assert_eq!(gate.observe(false, true, later(1002)), Change::Unchanged);
    }

    use super::*;

    #[test]
    fn timestamp_prefers_pts_when_present() {
        // 5 ms expressed in nanoseconds.
        assert_eq!(compute_timestamp_ms(5_000_000, 999, 30), 5);
    }

    #[test]
    fn timestamp_synthesizes_from_frame_count_when_pts_zero() {
        // 30 fps → 33 ms interval; frame 10 → 330 ms.
        assert_eq!(compute_timestamp_ms(0, 10, 30), 330);
    }

    #[test]
    fn timestamp_clamps_zero_fps() {
        // target_fps 0 must not divide by zero; clamps to 1 fps (1000 ms/frame).
        assert_eq!(compute_timestamp_ms(0, 3, 0), 3000);
    }

    #[test]
    fn damage_ratio_empty_is_zero() {
        assert!(compute_damage_ratio(&[], 1920, 1080).abs() < 1e-6);
    }

    #[test]
    fn damage_ratio_full_frame_is_one() {
        let regions = [DamageRegion::new(0, 0, 1920, 1080)];
        assert!((compute_damage_ratio(&regions, 1920, 1080) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn damage_ratio_quarter_frame() {
        // A 960×540 region of a 1920×1080 frame is 1/4 of the area.
        let regions = [DamageRegion::new(0, 0, 960, 540)];
        assert!((compute_damage_ratio(&regions, 1920, 1080) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn damage_ratio_guards_zero_area_frame() {
        let regions = [DamageRegion::new(0, 0, 10, 10)];
        assert!(compute_damage_ratio(&regions, 0, 0).abs() < 1e-6);
    }

    #[test]
    fn avc444_forced_off_by_config() {
        let (enabled, reason) = resolve_avc444_enabled("avc420", true, true);
        assert!(!enabled);
        assert!(reason.contains("AVC420 forced"));
    }

    #[test]
    fn avc444_requested_and_supported() {
        assert!(resolve_avc444_enabled("avc444", true, true).0);
    }

    #[test]
    fn avc444_requested_but_client_unsupported() {
        let (enabled, reason) = resolve_avc444_enabled("avc444", false, true);
        assert!(!enabled);
        assert!(reason.contains("client doesn't support"));
    }

    #[test]
    fn avc444_requested_but_config_disabled() {
        let (enabled, reason) = resolve_avc444_enabled("avc444", true, false);
        assert!(!enabled);
        assert!(reason.contains("disabled in config"));
    }

    #[test]
    fn avc444_auto_picks_best_available() {
        assert!(resolve_avc444_enabled("auto", true, true).0);
        assert!(!resolve_avc444_enabled("auto", false, true).0);
        assert!(!resolve_avc444_enabled("auto", true, false).0);
    }

    #[test]
    fn avc444_unrecognized_pref_behaves_as_auto() {
        // An unknown codec string falls through to the auto branch.
        assert!(resolve_avc444_enabled("nonsense", true, true).0);
    }

    #[test]
    fn stress_triggers_on_sustained_drops() {
        // 8 dropped / 10 total = 0.8 drop rate > 0.5; sample ≥5; cooldown and
        // IDR gap both satisfied.
        let eval = evaluate_stress_idr_trigger(8, 2, 0.5, 2000, 1000, 2000, 1500);
        assert!(eval.should_trigger);
        assert!((eval.drop_rate - 0.8).abs() < 1e-6);
    }

    #[test]
    fn stress_holds_below_threshold() {
        // 4 dropped / 10 total = 0.4 < 0.5.
        assert!(!evaluate_stress_idr_trigger(4, 6, 0.5, 2000, 1000, 2000, 1500).should_trigger);
    }

    #[test]
    fn stress_holds_on_tiny_sample() {
        // 3 dropped / 3 total = 1.0 drop rate but sample < 5.
        assert!(!evaluate_stress_idr_trigger(3, 0, 0.5, 2000, 1000, 2000, 1500).should_trigger);
    }

    #[test]
    fn stress_holds_during_cooldown() {
        // High drop rate + sample, but cooldown has not elapsed.
        assert!(!evaluate_stress_idr_trigger(8, 2, 0.5, 500, 1000, 2000, 1500).should_trigger);
    }

    #[test]
    fn stress_holds_when_recent_idr() {
        // High drop rate + sample + cooldown, but an IDR was just sent.
        assert!(!evaluate_stress_idr_trigger(8, 2, 0.5, 2000, 1000, 800, 1500).should_trigger);
    }

    #[test]
    fn stress_drop_rate_zero_on_empty_window() {
        let eval = evaluate_stress_idr_trigger(0, 0, 0.5, 2000, 1000, 2000, 1500);
        assert!(!eval.should_trigger);
        assert!(eval.drop_rate.abs() < 1e-6);
    }

    #[test]
    fn trust_below_threshold_never_distrusts() {
        let eval = evaluate_compositor_trust(5.0, 0, 15.0, 3);
        assert_eq!(eval.new_consecutive_count, 0);
        assert!(!eval.should_distrust);
    }

    #[test]
    fn trust_single_high_sample_does_not_distrust() {
        // One sample over threshold is below required_consecutive=3.
        let eval = evaluate_compositor_trust(90.0, 0, 15.0, 3);
        assert_eq!(eval.new_consecutive_count, 1);
        assert!(!eval.should_distrust);
    }

    #[test]
    fn trust_consecutive_samples_trigger_distrust() {
        let mut count = 0;
        for _ in 0..2 {
            let eval = evaluate_compositor_trust(90.0, count, 15.0, 3);
            count = eval.new_consecutive_count;
            assert!(!eval.should_distrust);
        }
        let eval = evaluate_compositor_trust(90.0, count, 15.0, 3);
        assert_eq!(eval.new_consecutive_count, 3);
        assert!(eval.should_distrust);
    }

    #[test]
    fn trust_interrupting_low_sample_resets_counter() {
        let first = evaluate_compositor_trust(90.0, 0, 15.0, 3);
        assert_eq!(first.new_consecutive_count, 1);
        let second = evaluate_compositor_trust(90.0, first.new_consecutive_count, 15.0, 3);
        assert_eq!(second.new_consecutive_count, 2);
        // An in-range sample interrupts the streak — counter resets, not decrements.
        let reset = evaluate_compositor_trust(2.0, second.new_consecutive_count, 15.0, 3);
        assert_eq!(reset.new_consecutive_count, 0);
        assert!(!reset.should_distrust);
    }

    #[test]
    fn trust_negative_divergence_uses_absolute_value() {
        // Compositor under-reporting damage is just as untrustworthy as
        // over-reporting; divergence is compared by magnitude.
        let eval = evaluate_compositor_trust(-90.0, 0, 15.0, 3);
        assert_eq!(eval.new_consecutive_count, 1);
    }

    #[test]
    fn orientation_lock_requires_consecutive_matches() {
        let a = evaluate_orientation_calibration(true, 0, 3);
        assert_eq!(a.new_consecutive_match, 1);
        assert!(!a.locked);
        let b = evaluate_orientation_calibration(true, a.new_consecutive_match, 3);
        assert_eq!(b.new_consecutive_match, 2);
        assert!(!b.locked);
        let c = evaluate_orientation_calibration(true, b.new_consecutive_match, 3);
        assert_eq!(c.new_consecutive_match, 3);
        assert!(c.locked);
    }

    #[test]
    fn orientation_lock_resets_on_mismatch() {
        let a = evaluate_orientation_calibration(true, 0, 3);
        let b = evaluate_orientation_calibration(true, a.new_consecutive_match, 3);
        assert_eq!(b.new_consecutive_match, 2);
        let reset = evaluate_orientation_calibration(false, b.new_consecutive_match, 3);
        assert_eq!(reset.new_consecutive_match, 0);
        assert!(!reset.locked);
    }

    #[test]
    fn point_flip_transform_identity_is_noop() {
        assert_eq!(
            apply_point_flip_transform(10.0, 20.0, 1920, 1080, 0),
            (10.0, 20.0)
        );
    }

    #[test]
    fn point_flip_transform_180_mirrors_both_axes() {
        // Top-left corner under 180 lands at the bottom-right corner.
        let (x, y) = apply_point_flip_transform(0.0, 0.0, 100, 50, 2);
        assert_eq!((x, y), (99.0, 49.0));
    }

    #[test]
    fn point_flip_transform_flipped_mirrors_horizontal_only() {
        let (x, y) = apply_point_flip_transform(0.0, 0.0, 100, 50, 4);
        assert_eq!((x, y), (99.0, 0.0));
    }

    #[test]
    fn point_flip_transform_flipped180_mirrors_vertical_only() {
        let (x, y) = apply_point_flip_transform(0.0, 0.0, 100, 50, 6);
        assert_eq!((x, y), (0.0, 49.0));
    }

    #[test]
    fn solve_two_point_detects_vertical_flip_from_two_clusters() {
        // Exactly the real bug: commanded "away" (center) and "corner"
        // (near top-left), but the raw buffer is bottom-up, so both glyphs
        // are observed vertically mirrored -- two separate clusters, not one
        // blended point.
        let (w, h) = (1280u32, 800u32);
        let away = (640.0, 400.0);
        let corner = (24.0, 24.0);
        let observed_away = apply_point_flip_transform(away.0, away.1, w, h, 6);
        let observed_corner = apply_point_flip_transform(corner.0, corner.1, w, h, 6);
        let clusters = [observed_away, observed_corner];
        let solved = solve_flip_transform_from_two_points(away, corner, &clusters, w, h, 1.5);
        assert_eq!(solved, Some(6));
    }

    #[test]
    fn solve_two_point_rejects_single_blended_centroid() {
        // The original bug: averaging two disjoint clusters into one
        // meaningless midpoint must not spuriously match anything.
        let (w, h) = (1280u32, 800u32);
        let midpoint = (332.0, 212.0);
        let solved = solve_flip_transform_from_two_points(
            (640.0, 400.0),
            (24.0, 24.0),
            &[midpoint],
            w,
            h,
            1.5,
        );
        assert_eq!(
            solved, None,
            "a single cluster must never be enough to match"
        );
    }

    #[test]
    fn solve_two_point_none_when_clusters_dont_pair_up() {
        let (w, h) = (1280u32, 800u32);
        // Two clusters that don't correspond to any transform of the
        // commanded points.
        let clusters = [(100.0, 100.0), (900.0, 700.0)];
        let solved = solve_flip_transform_from_two_points(
            (640.0, 400.0),
            (24.0, 24.0),
            &clusters,
            w,
            h,
            1.5,
        );
        assert_eq!(solved, None);
    }

    #[test]
    fn injection_recovery_requires_threshold_failures() {
        assert!(!should_attempt_injection_recovery(1, None));
        assert!(!should_attempt_injection_recovery(2, None));
        assert!(should_attempt_injection_recovery(3, None));
    }

    #[test]
    fn injection_recovery_respects_cooldown() {
        let just_now = Some(std::time::Duration::from_secs(1));
        assert!(
            !should_attempt_injection_recovery(3, just_now),
            "a second threshold-crossing inside the cooldown window must not re-trigger"
        );
    }

    #[test]
    fn injection_recovery_fires_again_after_cooldown_elapses() {
        let long_ago = Some(std::time::Duration::from_secs(6));
        assert!(should_attempt_injection_recovery(3, long_ago));
    }

    #[test]
    fn capture_slows_only_after_a_run_of_unchanged_frames() {
        let mut idle = IdleCapture::default();

        for _ in 0..IDLE_AFTER_FRAMES - 1 {
            assert_eq!(idle.observe(true, false), GateAdvice::Keep);
        }
        assert_eq!(idle.observe(true, false), GateAdvice::Close);
        // Asked once, not on every still frame after it.
        assert_eq!(idle.observe(true, false), GateAdvice::Keep);
    }

    #[test]
    fn a_change_reopens_capture_once_and_restarts_the_count() {
        let mut idle = IdleCapture::default();
        for _ in 0..IDLE_AFTER_FRAMES {
            idle.observe(true, false);
        }

        assert_eq!(idle.observe(false, false), GateAdvice::Open);
        assert_eq!(idle.observe(false, false), GateAdvice::Keep);
        for _ in 0..IDLE_AFTER_FRAMES - 1 {
            assert_eq!(idle.observe(true, false), GateAdvice::Keep);
        }
        assert_eq!(idle.observe(true, false), GateAdvice::Close);
    }

    #[test]
    fn a_change_before_capture_slowed_asks_for_nothing() {
        let mut idle = IdleCapture::default();
        for _ in 0..3 {
            idle.observe(true, false);
        }
        assert_eq!(idle.observe(false, false), GateAdvice::Keep);
    }

    #[test]
    fn a_frame_that_only_moved_the_cursor_neither_counts_nor_breaks_the_run() {
        let mut idle = IdleCapture::default();
        for _ in 0..IDLE_AFTER_FRAMES - 1 {
            idle.observe(true, false);
        }
        assert_eq!(idle.observe(true, true), GateAdvice::Keep);
        assert_eq!(idle.observe(true, false), GateAdvice::Close);

        let mut idle = IdleCapture::default();
        for _ in 0..IDLE_AFTER_FRAMES * 3 {
            assert_eq!(idle.observe(true, true), GateAdvice::Keep);
        }
    }
}
