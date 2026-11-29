//! Frame-orientation self-calibration.
//!
//! Some compositors' PipeWire screencast buffers arrive with a different row
//! orientation than the standard top-down, left-to-right convention, and give
//! no metadata to detect it. Confirmed case: KWin's virtual-output screencast
//! reports `SPA_META_VideoTransform = None` (the plugin implements no
//! VideoTransform support at all) and a non-negative chunk stride, while
//! actually delivering a vertically-flipped buffer — the two signals
//! `frame_transform = "auto"` already checks (PipeWire metadata, negative
//! stride) both say "no correction needed" when one is in fact required.
//!
//! Self-calibration detects the correct transform empirically instead of
//! trusting that metadata: warp the cursor to a known stream-pixel position
//! (bypassing the RDP client entirely, via the same
//! [`crate::session::SessionHandle::notify_pointer_motion_absolute`] every
//! strategy already implements for real mouse input), diff two captured
//! frames taken with the cursor at two different positions to locate the
//! glyph in the RAW (untransformed) buffer, and solve for which of the 4
//! flip-only transform values (see [`crate::server::pipeline_decisions`])
//! reconciles the commanded position with the observed one.
//!
//! Scope: flip-only (identity, 180, horizontal-mirror, vertical-mirror).
//! Every confirmed real-world case is a pure axis mirror; see
//! `pipeline_decisions::ORIENTATION_CALIBRATION_CANDIDATES` for why rotation
//! values are deliberately excluded.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::debug;

use super::pipeline_decisions::{
    evaluate_orientation_calibration, solve_flip_transform_from_two_points,
};

/// How many consecutive matching samples are required before a detected
/// transform is locked in for the rest of the stream. Mirrors the damage
/// -tracking compositor-hint trust pattern's discipline (see
/// `pipeline_decisions::evaluate_compositor_trust`): one lucky/unlucky
/// sample can't lock or block a result on its own.
const REQUIRED_CONSECUTIVE_MATCHES: u32 = 3;

/// Samples one connection may take before giving up. Every sample warps the
/// user's pointer twice, and a stream whose cursor never reaches the pixels
/// (metadata cursor mode) or whose desktop keeps changing can never lock, so
/// without a cap the pointer is yanked about every second for the whole
/// session. Five leaves room for two misses before a three-match run.
pub(crate) const MAX_SAMPLES_PER_CONNECTION: u32 = 5;

/// How close (in pixels) the diff-located cursor glyph must land to a
/// candidate transform's predicted position to count as a match. Generous
/// enough to tolerate the cursor glyph's own size and sub-pixel diff noise,
/// tight enough that it can't span the gap between two genuinely different
/// candidate positions on a small frame.
const MATCH_TOLERANCE_PX: f64 = 24.0;

/// Drives the multi-frame warp/capture/diff sequence across successive
/// iterations of the display-handler frame loop. Each iteration advances at
/// most one stage — the loop already runs at the stream's native frame rate
/// once a client is connected, so the whole sequence completes in well under
/// a second without needing any capture mechanism beyond the frames the loop
/// already receives.
#[derive(Debug, Default)]
pub(crate) enum OrientationCalibrationStage {
    #[default]
    Idle,
    /// Cursor warped to the "away" reference point; waiting for a frame
    /// taken after the warp had time to land before treating it as the
    /// diff baseline.
    WarpedAway { since: std::time::Instant },
    /// Baseline frame captured; cursor warped to the calibration corner,
    /// waiting for a frame taken after that warp landed.
    WarpedToCorner {
        before: std::sync::Arc<Vec<u8>>,
        /// Where the cursor was for the `before` frame (the "away"
        /// reference point) -- needed alongside `expected` for the
        /// two-point solve, since a single point is not enough to
        /// disambiguate which of the diff's two clusters is which.
        away: (f64, f64),
        expected: (f64, f64),
        since: std::time::Instant,
    },
    /// This connection's probe has finished, one way or another (locked,
    /// exhausted its attempt budget, or hit an injection error) — never
    /// re-armed for the rest of the connection.
    Done,
}

/// How long to wait after issuing a pointer warp before trusting the next
/// captured frame to reflect it. Generous relative to a 30-60fps stream so
/// slow compositors/strategies still land within the window.
pub(crate) const CALIBRATION_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);

/// Margin (in stream pixels) from the true corner used for the calibration
/// target, so the cursor glyph is fully on-screen regardless of hotspot
/// offset.
pub(crate) const CALIBRATION_CORNER_MARGIN: f64 = 24.0;

/// The "away" reference point: deliberately offset from the exact frame
/// center, not the center itself.
///
/// The center is a near-fixed point under every one of the 4 flip
/// candidates (mirroring around the center axis maps the center back onto
/// itself), so it carries no orientation signal at all -- the corner point
/// alone would still work, but "away" would then never disagree between
/// candidates, silently halving the two-point check's power back down to a
/// single-point check. Offsetting asymmetrically in both axes makes the
/// point's 4 transformed positions all distinct from each other and from
/// the untransformed point, restoring the real two-point discrimination.
pub(crate) fn away_reference_point(width: u32, height: u32) -> (f64, f64) {
    let (w, h) = (f64::from(width), f64::from(height));
    // Clamp the offset for small frames so the point stays on-screen; the
    // asymmetry only needs to be a few pixels to work, not a large offset.
    let dx = (w / 8.0).min(100.0);
    let dy = (h / 8.0).min(60.0);
    (w / 2.0 + dx, h / 2.0 + dy)
}

/// Per-connection calibration state, driven step by step by the frame loop
/// in `display_handler.rs`. Not `Clone`: owns the in-progress probe's
/// accumulated trust counter, which must not be silently duplicated.
#[derive(Debug, Default)]
pub(crate) struct OrientationProbe {
    consecutive_match: u32,
    samples_taken: u32,
    /// Set once `REQUIRED_CONSECUTIVE_MATCHES` consecutive samples agree.
    /// `display_handler.rs` checks this before running another sample.
    pub locked_transform: Option<u32>,
}

impl OrientationProbe {
    /// Feed one sample's result (did the diff-located glyph match any of
    /// the 4 flip candidates, and if so which) into the trust counter.
    /// Returns the transform to lock, if this sample completed the run.
    pub(crate) fn record_sample(&mut self, matched_transform: Option<u32>) -> Option<u32> {
        self.samples_taken += 1;
        let matched = matched_transform.is_some();
        let eval = evaluate_orientation_calibration(
            matched,
            self.consecutive_match,
            REQUIRED_CONSECUTIVE_MATCHES,
        );
        self.consecutive_match = eval.new_consecutive_match;
        if eval.locked {
            // `matched` implies `matched_transform.is_some()`, and the
            // candidate can't change between consecutive matching samples
            // without resetting the counter to 0 first (a different
            // candidate on the next sample is itself a mismatch against
            // the streak), so the last matched value is the locked one.
            self.locked_transform = matched_transform;
        }
        self.locked_transform
    }

    pub(crate) fn budget_exhausted(&self) -> bool {
        self.locked_transform.is_none() && self.samples_taken >= MAX_SAMPLES_PER_CONNECTION
    }

    pub(crate) fn samples_taken(&self) -> u32 {
        self.samples_taken
    }
}

/// Radius (pixels) within which two changed pixels are considered part of
/// the same spatial cluster. A moved cursor produces exactly two clusters —
/// the glyph-sized blob it vacated and the glyph-sized blob it landed in —
/// well separated on any frame big enough to be worth calibrating. Larger
/// than a typical cursor glyph, smaller than the distance between the two
/// commanded probe positions.
const CLUSTER_RADIUS_PX: f64 = 48.0;

/// The most clusters a sample may have. A cursor move makes two, and a clock or a caret may add a
/// few. Each changed pixel is compared with every cluster, so the cap also bounds the scan.
const MAX_CLUSTERS: usize = 16;

/// Locate the changed-pixel clusters produced by diffing two raw BGRx/BGRA
/// frames captured with the cursor at different positions.
///
/// A moved cursor produces TWO disjoint clusters (departure and arrival), not
/// one — averaging all changed pixels into a single centroid lands somewhere
/// meaningless between them. This returns each cluster's centroid and pixel
/// count, largest first, so the caller can require BOTH commanded positions
/// to be explained by the two largest clusters together (see
/// `pipeline_decisions::solve_flip_transform_from_two_points`), rather than
/// trusting a single blended point.
///
/// Returns an empty vec if too few pixels changed (the warp may not have
/// landed, or the frame was stale) or too many changed (real desktop
/// activity, e.g. an animation, contaminated the sample — safer to discard
/// than to trust a noisy result). Both bounds are deliberately generous:
/// this only needs to be reliable enough to feed the multi-sample trust
/// loop, not perfect on the first try.
///
/// The scan stops as soon as either upper bound is passed. It runs on the
/// display loop, and a frame that changed everywhere (the output's mode
/// changing mid-probe) took 2.3 s to cluster to the end before being
/// discarded.
pub(crate) fn locate_cursor_diff_clusters(
    before: &[u8],
    after: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    bpp: u32,
) -> Vec<(f64, f64)> {
    if before.len() != after.len() || before.is_empty() {
        return Vec::new();
    }
    let stride = stride as usize;
    let bpp = bpp as usize;
    let width = width as usize;
    let height = height as usize;

    // A pixel counts as "changed" if any channel moved more than this —
    // well above normal encode/copy noise, well below a real color change.
    const CHANNEL_DELTA_THRESHOLD: u8 = 40;
    let frame_area = (width * height) as f64;
    let min_changed_pixels = 2usize;
    let max_changed_pixels = frame_area * 0.02; // 2% of the frame

    // Greedy single-pass clustering: assign each changed pixel to the
    // nearest existing cluster centroid within CLUSTER_RADIUS_PX, else start
    // a new cluster. O(pixels * clusters); clusters stays tiny (2-4) for a
    // real cursor-move diff, so this is effectively linear in practice.
    struct Cluster {
        sum_x: f64,
        sum_y: f64,
        count: usize,
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    let mut total_changed = 0usize;

    'scan: for row in 0..height {
        let row_start = row * stride;
        if row_start + width * bpp > before.len() {
            break;
        }
        for col in 0..width {
            let off = row_start + col * bpp;
            let mut changed = false;
            for b in 0..bpp.min(before.len() - off) {
                let delta = before[off + b].abs_diff(after[off + b]);
                if delta > CHANNEL_DELTA_THRESHOLD {
                    changed = true;
                    break;
                }
            }
            if !changed {
                continue;
            }
            total_changed += 1;
            if total_changed as f64 > max_changed_pixels {
                break 'scan;
            }
            let (x, y) = (col as f64, row as f64);
            let nearest = clusters.iter_mut().min_by(|a, b| {
                let da = (a.sum_x / a.count as f64 - x).hypot(a.sum_y / a.count as f64 - y);
                let db = (b.sum_x / b.count as f64 - x).hypot(b.sum_y / b.count as f64 - y);
                da.total_cmp(&db)
            });
            match nearest {
                Some(c)
                    if (c.sum_x / c.count as f64 - x).hypot(c.sum_y / c.count as f64 - y)
                        <= CLUSTER_RADIUS_PX =>
                {
                    c.sum_x += x;
                    c.sum_y += y;
                    c.count += 1;
                }
                _ => {
                    clusters.push(Cluster {
                        sum_x: x,
                        sum_y: y,
                        count: 1,
                    });
                    if clusters.len() > MAX_CLUSTERS {
                        break 'scan;
                    }
                }
            }
        }
    }

    if total_changed as f64 > max_changed_pixels {
        debug!(
            "Orientation calibration: more than {:.0} pixels changed, discarding sample",
            max_changed_pixels
        );
        return Vec::new();
    }
    if clusters.len() > MAX_CLUSTERS {
        debug!(
            "Orientation calibration: changes in more than {MAX_CLUSTERS} places, discarding sample"
        );
        return Vec::new();
    }
    if total_changed < min_changed_pixels {
        debug!(
            "Orientation calibration: diff produced {} changed pixels (at least {} wanted), discarding sample",
            total_changed, min_changed_pixels
        );
        return Vec::new();
    }

    clusters.sort_by_key(|c| std::cmp::Reverse(c.count));
    clusters
        .into_iter()
        .map(|c| (c.sum_x / c.count as f64, c.sum_y / c.count as f64))
        .collect()
}

/// Solve one calibration sample: given the two commanded cursor positions
/// (where it was before the probe warp, and where it was warped to) and the
/// diff clusters actually observed in the raw buffer, find the transform
/// that explains BOTH commanded points landing on two DIFFERENT observed
/// clusters simultaneously. Requiring both points to check out together
/// (rather than matching either one alone) is what makes this robust to the
/// diff naturally producing two separate blobs instead of one.
pub(crate) fn evaluate_sample(
    away: (f64, f64),
    expected: (f64, f64),
    clusters: &[(f64, f64)],
    frame_width: u32,
    frame_height: u32,
) -> Option<u32> {
    solve_flip_transform_from_two_points(
        away,
        expected,
        clusters,
        frame_width,
        frame_height,
        MATCH_TOLERANCE_PX,
    )
}

/// A locked calibration result, persisted so a later server restart against
/// the same output doesn't have to re-probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CalibrationRecord {
    /// Human-readable identity for the log and for manual inspection of the
    /// cache file — not used as the lookup key (see `fingerprint_key`).
    pub output_label: String,
    pub compositor: String,
    /// One of `frame_transform`'s config strings ("none", "180", "flipped",
    /// "flipped-180") — directly usable as the resolved value.
    pub detected_transform: String,
    pub detected_at: String,
}

/// Cache key: compositor identity alone, not per-output geometry.
///
/// Two reasons, not one:
/// 1. `StreamInfo` (session/strategy.rs) does not currently carry a stable
///    output/connector name across every strategy, so a geometry-based key
///    is not reliably available anyway.
/// 2. The decision this cache exists to answer — "should this session
///    request Embedded cursor mode instead of Metadata, to get one
///    calibration probe" — has to be made at `SelectSources` time, BEFORE
///    the portal `Start()` call that reveals stream width/height. Keying by
///    compositor is the only option that is actually known early enough to
///    use.
///
/// The bug this calibrates for (KWin's screencast plugin implementing no
/// `SPA_META_VideoTransform`) is a property of the compositor's screencast
/// implementation, not of any particular monitor's geometry, so this is also
/// the conceptually correct granularity, not just the only available one.
fn fingerprint_key(compositor: &str) -> String {
    compositor.to_string()
}

/// Has this compositor already been calibrated (or determined uncalibratable)?
/// Called BEFORE session creation, at the point cursor mode is chosen, so a
/// session only pays the Embedded-cursor-instead-of-Metadata cost on the
/// first-ever connection to a given compositor — every connection after that,
/// this run or a future one, reads the cache and goes straight to Metadata.
pub(crate) fn is_calibrated(compositor: &str) -> bool {
    read_cached_transform(compositor).is_some()
}

pub(crate) fn transform_value_to_config_string(transform: u32) -> &'static str {
    match transform {
        2 => "180",
        4 => "flipped",
        6 => "flipped-180",
        _ => "none",
    }
}

fn calibration_dir() -> Result<PathBuf> {
    let base = if std::path::Path::new("/.flatpak-info").exists() {
        let home = std::env::var("HOME").context("HOME not set")?;
        let xdg_data =
            std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));
        PathBuf::from(xdg_data)
    } else {
        dirs::data_local_dir().unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".to_string()))
                .join(".local/share")
        })
    };
    let dir = base.join("lamco-rdp-server").join("calibration");
    std::fs::create_dir_all(&dir).context("Failed to create calibration cache directory")?;
    Ok(dir)
}

/// Read a previously-locked calibration result for this output, if any.
/// Never fails the caller: any read/parse error is treated the same as "no
/// cached result yet" — calibration just re-probes, it doesn't need to
/// surface cache corruption as a startup failure.
pub(crate) fn read_cached_transform(compositor: &str) -> Option<String> {
    let dir = calibration_dir().ok()?;
    let key = fingerprint_key(compositor);
    let path = dir.join(format!("{key}.json"));
    let contents = std::fs::read_to_string(&path).ok()?;
    let record: CalibrationRecord = serde_json::from_str(&contents).ok()?;
    debug!(
        "Orientation calibration: using cached result for {} ({}): {}",
        record.output_label, key, record.detected_transform
    );
    Some(record.detected_transform)
}

/// Parse a cached/config transform string back into its numeric code, for
/// the small set this module writes. Anything else (including "auto",
/// which should never end up in the cache) is treated as "no override".
pub(crate) fn config_string_to_transform_value(value: &str) -> Option<u32> {
    match value {
        "180" => Some(2),
        "flipped" => Some(4),
        "flipped-180" => Some(6),
        "none" => Some(0),
        _ => None,
    }
}

/// Persist a newly-locked calibration result for this output.
pub(crate) fn write_cached_transform(
    compositor: &str,
    width: u32,
    height: u32,
    transform: u32,
) -> Result<()> {
    let dir = calibration_dir()?;
    let key = fingerprint_key(compositor);
    let record = CalibrationRecord {
        output_label: format!("{compositor} {width}x{height}"),
        compositor: compositor.to_string(),
        detected_transform: transform_value_to_config_string(transform).to_string(),
        detected_at: chrono::Utc::now().to_rfc3339(),
    };
    let path = dir.join(format!("{key}.json"));
    let json = serde_json::to_string_pretty(&record)?;
    std::fs::write(&path, json).context("Failed to write calibration cache")?;
    debug!("Orientation calibration: cached {:?} at {:?}", record, path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_gives_up_after_its_sample_budget() {
        let mut probe = OrientationProbe::default();
        for _ in 0..MAX_SAMPLES_PER_CONNECTION - 1 {
            assert_eq!(probe.record_sample(None), None);
            assert!(!probe.budget_exhausted());
        }
        assert_eq!(probe.record_sample(None), None);
        assert!(probe.budget_exhausted());
    }

    #[test]
    fn a_locked_probe_is_never_out_of_budget() {
        let mut probe = OrientationProbe::default();
        probe.record_sample(None);
        probe.record_sample(None);
        for _ in 0..REQUIRED_CONSECUTIVE_MATCHES {
            probe.record_sample(Some(6));
        }
        assert_eq!(probe.locked_transform, Some(6));
        assert!(!probe.budget_exhausted());
    }

    fn solid_frame(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let mut buf = vec![0u8; (width * height * 4) as usize];
        for px in buf.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&color);
        }
        buf
    }

    #[test]
    fn locate_cursor_diff_clusters_finds_two_separate_blobs() {
        let (w, h) = (100u32, 60u32);
        let before = solid_frame(w, h, [20, 20, 20, 255]);
        let mut after = before.clone();
        // Glyph vacates (10, 5)... and simultaneously "arrives" at (80, 40) --
        // simulating the before/after diff of a cursor that moved, which is
        // what a real probe sample actually looks like (both endpoints
        // differ from a common baseline in one diff).
        let mut paint = |cx: u32, cy: u32| {
            for dy in 0..3u32 {
                for dx in 0..3u32 {
                    let x = cx + dx;
                    let y = cy + dy;
                    let off = ((y * w + x) * 4) as usize;
                    after[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        };
        paint(9, 4);
        paint(79, 39);
        let clusters = locate_cursor_diff_clusters(&before, &after, w, h, w * 4, 4);
        assert_eq!(
            clusters.len(),
            2,
            "expected two distinct clusters: {clusters:?}"
        );
    }

    #[test]
    fn locate_cursor_diff_clusters_empty_when_nothing_changed() {
        let (w, h) = (50u32, 50u32);
        let frame = solid_frame(w, h, [1, 2, 3, 255]);
        assert!(locate_cursor_diff_clusters(&frame, &frame, w, h, w * 4, 4).is_empty());
    }

    #[test]
    fn locate_cursor_diff_clusters_empty_when_too_much_changed() {
        // A near-full-frame change (unrelated desktop activity) must not be
        // mistaken for a cursor-only diff.
        let (w, h) = (20u32, 20u32);
        let before = solid_frame(w, h, [0, 0, 0, 255]);
        let after = solid_frame(w, h, [255, 255, 255, 255]);
        assert!(locate_cursor_diff_clusters(&before, &after, w, h, w * 4, 4).is_empty());
    }

    #[test]
    fn locate_cursor_diff_clusters_empty_when_changes_are_scattered() {
        // Few pixels, but in far more places than a cursor's two ends: under the 2% bound
        // (49 of 160000) and still not a cursor move.
        let (w, h) = (400u32, 400u32);
        let before = solid_frame(w, h, [0, 0, 0, 255]);
        let mut after = before.clone();
        for gy in 0..7u32 {
            for gx in 0..7u32 {
                let off = (((gy * 55 + 5) * w + gx * 55 + 5) * 4) as usize;
                after[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        assert!(locate_cursor_diff_clusters(&before, &after, w, h, w * 4, 4).is_empty());
    }

    #[test]
    fn a_frame_that_changed_everywhere_is_discarded_at_once() {
        // The whole 1920x1080 frame differs. Clustering it to the end took seconds on the
        // display loop; stopping at the bound leaves about 41000 pixels to look at.
        let (w, h) = (1920u32, 1080u32);
        let before = solid_frame(w, h, [0, 0, 0, 255]);
        let mut after = solid_frame(w, h, [255, 255, 255, 255]);
        // Leave gaps so the changed pixels can't all fall into a few clusters.
        for px in after.as_chunks_mut::<4>().0.iter_mut().step_by(3) {
            px.copy_from_slice(&[0, 0, 0, 255]);
        }
        let started = std::time::Instant::now();
        assert!(locate_cursor_diff_clusters(&before, &after, w, h, w * 4, 4).is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(250),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn probe_locks_after_required_consecutive_matches() {
        let mut probe = OrientationProbe::default();
        assert_eq!(probe.record_sample(Some(6)), None);
        assert_eq!(probe.record_sample(Some(6)), None);
        assert_eq!(probe.record_sample(Some(6)), Some(6));
        assert_eq!(probe.locked_transform, Some(6));
    }

    #[test]
    fn probe_does_not_lock_on_no_match() {
        let mut probe = OrientationProbe::default();
        probe.record_sample(Some(6));
        probe.record_sample(Some(6));
        assert_eq!(probe.record_sample(None), None);
        assert_eq!(probe.locked_transform, None);
    }

    #[test]
    fn away_reference_point_is_not_a_flip_fixed_point() {
        // Regression test: the exact frame center is (approximately)
        // invariant under all 4 flip candidates, so using it as the "away"
        // point carries no orientation signal at all. The chosen point must
        // land somewhere clearly distinct from itself under every candidate.
        use super::super::pipeline_decisions::apply_point_flip_transform;
        let (w, h) = (1280u32, 800u32);
        let (ax, ay) = away_reference_point(w, h);
        for transform in [2u32, 4, 6] {
            let (tx, ty) = apply_point_flip_transform(ax, ay, w, h, transform);
            let moved = (tx - ax).abs() > 10.0 || (ty - ay).abs() > 10.0;
            assert!(
                moved,
                "away point ({ax}, {ay}) barely moved under transform {transform}: ({tx}, {ty})"
            );
        }
    }

    #[test]
    fn fingerprint_key_is_stable_per_compositor() {
        let a = fingerprint_key("kde");
        let b = fingerprint_key("kde");
        assert_eq!(a, b);
        let c = fingerprint_key("gnome");
        assert_ne!(a, c);
    }

    #[test]
    fn config_string_round_trips_from_transform_value() {
        for t in [0u32, 2, 4, 6] {
            let s = transform_value_to_config_string(t);
            assert_eq!(config_string_to_transform_value(s), Some(t));
        }
        assert_eq!(config_string_to_transform_value("auto"), None);
    }

    #[test]
    fn transform_value_round_trips_to_known_config_strings() {
        assert_eq!(transform_value_to_config_string(0), "none");
        assert_eq!(transform_value_to_config_string(2), "180");
        assert_eq!(transform_value_to_config_string(4), "flipped");
        assert_eq!(transform_value_to_config_string(6), "flipped-180");
    }
}
