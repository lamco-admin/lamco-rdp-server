//! Adaptive FPS Controller
//!
//! Dynamically adjusts frame rate based on screen activity level,
//! reducing CPU and bandwidth for static content while maintaining
//! smooth video for active content.
//!
//! # Activity Levels (default max_fps=30)
//!
//! | Level | Damage % | FPS | Use Case |
//! |-------|----------|-----|----------|
//! | Static | <1% | 5 | Wallpaper, idle desktop |
//! | Low | 1-10% | 15 | Typing, cursor movement |
//! | Medium | 10-30% | 20 | Scrolling, menus |
//! | High | >30% | 30 | Video, window dragging |
//!
//! # High Performance Mode (60 FPS)
//!
//! For powerful systems with hardware encoding, set `max_fps = 60`:
//!
//! ```toml
//! [performance.adaptive_fps]
//! max_fps = 60
//! ```
//!
//! **Requirements:** VAAPI/NVENC encoder, fast network (>10Mbps)
//!
//! # Algorithm
//!
//! Uses a rolling window of recent damage ratios to calculate
//! average activity. This smooths out sudden spikes and provides
//! stable FPS transitions.
//!
//! # Calibration is sensitive to the damage-region source
//!
//! `damage_ratio` in [`AdaptiveFpsController::update`] can come from either a
//! compositor-supplied damage hint (trusted directly, zero extra CPU cost —
//! see `display_handler.rs`'s damage-source selection) or lamco's own SIMD
//! pixel-diff fallback. The thresholds above were tuned against whichever
//! source was dominant at the time; they are **not** guaranteed to mean the
//! same thing across different compositor damage protocols.
//!
//! Confirmed case (2026-07, archie/Hyprland leg 6 of the v1.4.4 test
//! campaign): an OS upgrade flipped the third-party
//! `xdg-desktop-portal-generic` crate's protocol preference from
//! `wlr-screencopy` to `ext-image-copy-capture-v1` (both compositor and
//! portal now advertise the newer protocol). The newer protocol reports
//! damage more precisely/conservatively for the same visual change, which
//! measurably shifted the SAME workload from `activity=High` (30fps) to
//! `activity=Medium` (~21fps) — a ~2.2x real-world throughput drop with
//! nothing wrong in capture, encode, or this controller's logic. Raw capture
//! cadence was unaffected or slightly improved; only the *measured* damage
//! ratio changed.
//!
//! `display_handler.rs` now logs `damage_source` alongside the periodic
//! activity/fps debug line, plus an occasional (every 60 frames)
//! compositor-hint-vs-pixel-diff cross-check when compositor hints are in
//! use, specifically so this class of drift is diagnosable from a trace log
//! without a full forensic pass. If recalibration is ever undertaken, prefer
//! thresholds relative to a rolling per-source baseline over the current
//! fixed absolute percentages, which is what actually broke here.
//!
//! # A different, more severe failure mode is now self-corrected
//!
//! The archie/Hyprland case above is ordinary granularity drift between two
//! legitimate protocols — both report *roughly* the right thing, just at
//! different precision. A separate, more severe case was found on GNOME
//! Mutter (llvmpipe/SHM capture, no DMA-BUF): the compositor-hint damage
//! ratio was wrong by 90+ percentage points (reporting ~92% changed when
//! the true change was ~0%), sustained for an entire session, not a
//! transient blip. `display_handler.rs`'s damage-source selection now acts
//! on its own cross-check: when consecutive probe samples diverge by more
//! than `damage_tracking.compositor_hint_distrust_threshold_pp` (default
//! 15pp — well above ordinary granularity drift, which stays in the single
//! digits), it stops trusting that connection's compositor hints and uses
//! the pixel-diff detector as primary for the rest of the connection
//! (`damage_source = "pixel-diff-distrust"`). This does not change the
//! calibration guidance above — it only prevents `AdaptiveFpsController`
//! from ever seeing a damage ratio that's off by an order of magnitude in
//! the first place.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveFpsConfig {
    /// Enable adaptive FPS (false = fixed FPS)
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Minimum FPS (even for static content)
    #[serde(default = "default_min_fps")]
    pub min_fps: u32,

    /// Maximum FPS (target for high activity)
    #[serde(default = "default_max_fps")]
    pub max_fps: u32,

    /// Number of frames to average for activity detection
    #[serde(default = "default_history_size")]
    pub history_size: usize,

    /// Damage ratio threshold for high activity (full FPS)
    #[serde(default = "default_high_threshold")]
    pub high_activity_threshold: f32,

    /// Damage ratio threshold for medium activity (2/3 FPS)
    #[serde(default = "default_medium_threshold")]
    pub medium_activity_threshold: f32,

    /// Damage ratio threshold for low activity (1/2 FPS)
    #[serde(default = "default_low_threshold")]
    pub low_activity_threshold: f32,

    /// Ramp-up speed (how fast to increase FPS on activity)
    #[serde(default = "default_ramp_up_frames")]
    pub ramp_up_frames: usize,

    /// Ramp-down speed (how fast to decrease FPS on idle)
    #[serde(default = "default_ramp_down_frames")]
    pub ramp_down_frames: usize,
}

fn default_enabled() -> bool {
    true
}
fn default_min_fps() -> u32 {
    5
}
fn default_max_fps() -> u32 {
    30
}
fn default_history_size() -> usize {
    10
}
fn default_high_threshold() -> f32 {
    0.30
}
fn default_medium_threshold() -> f32 {
    0.10
}
fn default_low_threshold() -> f32 {
    0.01
}
fn default_ramp_up_frames() -> usize {
    2
}
fn default_ramp_down_frames() -> usize {
    5
}

impl Default for AdaptiveFpsConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            min_fps: default_min_fps(),
            max_fps: default_max_fps(),
            history_size: default_history_size(),
            high_activity_threshold: default_high_threshold(),
            medium_activity_threshold: default_medium_threshold(),
            low_activity_threshold: default_low_threshold(),
            ramp_up_frames: default_ramp_up_frames(),
            ramp_down_frames: default_ramp_down_frames(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DamageRatio {
    /// Ratio of damaged pixels (0.0 - 1.0)
    pub ratio: f32,
    /// When this sample was taken
    pub timestamp: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityLevel {
    /// Screen is static (< low_threshold damage)
    Static,
    /// Low activity (typing, cursor)
    Low,
    /// Medium activity (scrolling)
    Medium,
    /// High activity (video, dragging)
    High,
}

impl ActivityLevel {
    pub fn fps_multiplier(&self) -> f32 {
        match self {
            Self::Static => 0.0, // Use min_fps
            Self::Low => 0.5,
            Self::Medium => 0.67,
            Self::High => 1.0,
        }
    }
}

/// Adaptive FPS controller
///
/// Tracks screen activity and dynamically adjusts target FPS
/// to optimize bandwidth and CPU usage.
pub struct AdaptiveFpsController {
    config: AdaptiveFpsConfig,
    current_fps: u32,
    activity_level: ActivityLevel,
    damage_history: VecDeque<DamageRatio>,
    last_frame_time: Instant,
    /// For ramp smoothing between activity levels
    frames_at_level: usize,
    stats: AdaptiveFpsStats,
    /// External cap on `current_fps`, independent of damage-ratio activity.
    /// Set by the caller when session health reports the platform underneath
    /// (not this controller's own logic) is struggling -- e.g. the desktop
    /// compositor fell back to software rendering, or a direct-scanout
    /// freeze is ongoing. `None` means no ceiling (the normal, healthy case).
    health_ceiling: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct AdaptiveFpsStats {
    pub frames_processed: u64,
    pub frames_skipped: u64,
    pub time_at_static: Duration,
    pub time_at_low: Duration,
    pub time_at_medium: Duration,
    pub time_at_high: Duration,
    pub last_level_change: Option<Instant>,
}

impl AdaptiveFpsController {
    pub fn new(config: AdaptiveFpsConfig) -> Self {
        let current_fps = config.max_fps;

        Self {
            current_fps,
            activity_level: ActivityLevel::High, // Start assuming activity
            damage_history: VecDeque::with_capacity(config.history_size),
            last_frame_time: Instant::now(),
            frames_at_level: 0,
            stats: AdaptiveFpsStats::default(),
            health_ceiling: None,
            config,
        }
    }

    /// Set (or clear, with `None`) an external FPS ceiling driven by session
    /// health rather than damage-ratio activity. Takes effect on the next
    /// `update()` call. A ceiling below `min_fps` is clamped up to `min_fps`
    /// -- backing off is never allowed to starve the session completely.
    pub fn set_health_ceiling(&mut self, ceiling: Option<u32>) {
        let clamped = ceiling.map(|c| c.max(self.config.min_fps));
        if clamped != self.health_ceiling {
            debug!(
                "Health-driven FPS ceiling changed: {:?} -> {:?}",
                self.health_ceiling, clamped
            );
        }
        self.health_ceiling = clamped;
    }

    /// Call after damage detection for each frame.
    pub fn update(&mut self, damage_ratio: f32) {
        if !self.config.enabled {
            return;
        }

        let now = Instant::now();

        self.damage_history.push_back(DamageRatio {
            ratio: damage_ratio,
            timestamp: now,
        });

        while self.damage_history.len() > self.config.history_size {
            self.damage_history.pop_front();
        }

        let avg_damage = self.average_damage();

        let target_level = if avg_damage > self.config.high_activity_threshold {
            ActivityLevel::High
        } else if avg_damage > self.config.medium_activity_threshold {
            ActivityLevel::Medium
        } else if avg_damage > self.config.low_activity_threshold {
            ActivityLevel::Low
        } else {
            ActivityLevel::Static
        };

        let new_level = self.apply_ramping(target_level);

        if new_level != self.activity_level {
            debug!(
                "Activity level changed: {:?} -> {:?} (avg_damage={:.1}%)",
                self.activity_level,
                new_level,
                avg_damage * 100.0
            );
            self.stats.last_level_change = Some(now);
            self.frames_at_level = 0;
        }

        if let Some(last_change) = self.stats.last_level_change {
            let elapsed = now.duration_since(last_change);
            match self.activity_level {
                ActivityLevel::Static => self.stats.time_at_static += elapsed,
                ActivityLevel::Low => self.stats.time_at_low += elapsed,
                ActivityLevel::Medium => self.stats.time_at_medium += elapsed,
                ActivityLevel::High => self.stats.time_at_high += elapsed,
            }
        }

        self.activity_level = new_level;
        self.frames_at_level += 1;

        self.current_fps = self.calculate_target_fps();

        self.stats.frames_processed += 1;
    }

    pub fn should_capture_frame(&mut self) -> bool {
        if !self.config.enabled {
            // When disabled, always capture at max FPS timing
            let frame_interval = Duration::from_secs_f32(1.0 / self.config.max_fps as f32);
            let elapsed = self.last_frame_time.elapsed();
            if elapsed >= frame_interval {
                self.last_frame_time = Instant::now();
                return true;
            }
            return false;
        }

        let frame_interval = Duration::from_secs_f32(1.0 / self.current_fps as f32);
        let elapsed = self.last_frame_time.elapsed();

        if elapsed >= frame_interval {
            self.last_frame_time = Instant::now();
            true
        } else {
            self.stats.frames_skipped += 1;
            false
        }
    }

    pub fn current_fps(&self) -> u32 {
        self.current_fps
    }

    pub fn activity_level(&self) -> ActivityLevel {
        self.activity_level
    }

    pub fn stats(&self) -> &AdaptiveFpsStats {
        &self.stats
    }

    pub fn reset_stats(&mut self) {
        self.stats = AdaptiveFpsStats::default();
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.config.enabled = enabled;
        if !enabled {
            self.current_fps = self.config.max_fps;
        }
    }

    fn average_damage(&self) -> f32 {
        if self.damage_history.is_empty() {
            return 0.0;
        }

        let sum: f32 = self.damage_history.iter().map(|d| d.ratio).sum();
        sum / self.damage_history.len() as f32
    }

    fn apply_ramping(&self, target_level: ActivityLevel) -> ActivityLevel {
        // Quick ramp-up (respond fast to activity)
        if target_level > self.activity_level {
            if self.frames_at_level >= self.config.ramp_up_frames {
                return target_level;
            }
            // Increase one level at a time for smooth ramp-up
            return match self.activity_level {
                ActivityLevel::Static => ActivityLevel::Low,
                ActivityLevel::Low => ActivityLevel::Medium,
                ActivityLevel::Medium => ActivityLevel::High,
                ActivityLevel::High => ActivityLevel::High,
            };
        }

        // Slow ramp-down (don't drop FPS too quickly)
        if target_level < self.activity_level
            && self.frames_at_level >= self.config.ramp_down_frames
        {
            return match self.activity_level {
                ActivityLevel::High => ActivityLevel::Medium,
                ActivityLevel::Medium => ActivityLevel::Low,
                ActivityLevel::Low => ActivityLevel::Static,
                ActivityLevel::Static => ActivityLevel::Static,
            };
        }

        self.activity_level
    }

    fn calculate_target_fps(&self) -> u32 {
        let multiplier = self.activity_level.fps_multiplier();

        let fps = if multiplier == 0.0 {
            self.config.min_fps
        } else {
            let range = self.config.max_fps - self.config.min_fps;
            let fps = self.config.min_fps + (range as f32 * multiplier) as u32;
            fps.clamp(self.config.min_fps, self.config.max_fps)
        };

        // A health-driven ceiling overrides what damage-ratio activity alone
        // would otherwise pick -- the platform underneath is struggling, so
        // pushing more encode work at it regardless of on-screen activity
        // only makes that worse.
        match self.health_ceiling {
            Some(ceiling) => fps.min(ceiling),
            None => fps,
        }
    }
}

impl std::cmp::PartialOrd for ActivityLevel {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::cmp::Ord for ActivityLevel {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let self_val = match self {
            Self::Static => 0,
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 3,
        };
        let other_val = match other {
            Self::Static => 0,
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 3,
        };
        self_val.cmp(&other_val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = AdaptiveFpsConfig::default();
        assert!(config.enabled);
        assert_eq!(config.min_fps, 5);
        assert_eq!(config.max_fps, 30);
    }

    #[test]
    fn test_activity_level_ordering() {
        assert!(ActivityLevel::Static < ActivityLevel::Low);
        assert!(ActivityLevel::Low < ActivityLevel::Medium);
        assert!(ActivityLevel::Medium < ActivityLevel::High);
    }

    #[test]
    fn test_high_activity_full_fps() {
        let config = AdaptiveFpsConfig::default();
        let mut controller = AdaptiveFpsController::new(config);

        // Simulate high activity
        for _ in 0..10 {
            controller.update(0.5); // 50% damage
        }

        assert_eq!(controller.activity_level(), ActivityLevel::High);
        assert_eq!(controller.current_fps(), 30);
    }

    #[test]
    fn test_health_ceiling_caps_fps_regardless_of_activity() {
        let config = AdaptiveFpsConfig::default();
        let mut controller = AdaptiveFpsController::new(config);
        controller.set_health_ceiling(Some(10));

        // Same high-activity input as test_high_activity_full_fps, which
        // reaches 30 fps unceilinged -- with the ceiling set, it must not.
        for _ in 0..10 {
            controller.update(0.5);
        }

        assert_eq!(controller.activity_level(), ActivityLevel::High);
        assert_eq!(controller.current_fps(), 10);
    }

    #[test]
    fn test_health_ceiling_never_drops_below_min_fps() {
        let config = AdaptiveFpsConfig::default(); // min_fps = 5
        let mut controller = AdaptiveFpsController::new(config);
        controller.set_health_ceiling(Some(1)); // below min_fps

        for _ in 0..10 {
            controller.update(0.5);
        }

        assert_eq!(controller.current_fps(), 5);
    }

    #[test]
    fn test_health_ceiling_cleared_restores_normal_range() {
        let config = AdaptiveFpsConfig::default();
        let mut controller = AdaptiveFpsController::new(config);
        controller.set_health_ceiling(Some(10));
        for _ in 0..10 {
            controller.update(0.5);
        }
        assert_eq!(controller.current_fps(), 10);

        controller.set_health_ceiling(None);
        controller.update(0.5);
        assert_eq!(controller.current_fps(), 30);
    }

    #[test]
    fn test_static_screen_min_fps() {
        let config = AdaptiveFpsConfig::default();
        let mut controller = AdaptiveFpsController::new(config);

        // Simulate static screen (need enough frames to ramp down)
        for _ in 0..50 {
            controller.update(0.0); // 0% damage
        }

        assert_eq!(controller.activity_level(), ActivityLevel::Static);
        assert_eq!(controller.current_fps(), 5);
    }

    #[test]
    fn test_disabled_controller() {
        let mut config = AdaptiveFpsConfig::default();
        config.enabled = false;

        let mut controller = AdaptiveFpsController::new(config);
        controller.update(0.0);

        // Should stay at max FPS when disabled
        assert_eq!(controller.current_fps(), 30);
    }

    #[test]
    fn test_ramp_up_speed() {
        let mut config = AdaptiveFpsConfig::default();
        config.ramp_up_frames = 2;

        let mut controller = AdaptiveFpsController::new(config);

        // Start at high (default), then go static
        for _ in 0..20 {
            controller.update(0.0);
        }
        assert_eq!(controller.activity_level(), ActivityLevel::Static);

        // Now add high activity - should ramp up quickly
        controller.update(0.5);
        controller.update(0.5);
        controller.update(0.5);

        // Should be at least Medium after 3 high-activity frames
        assert!(controller.activity_level() >= ActivityLevel::Low);
    }
}
