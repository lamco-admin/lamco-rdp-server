//! Application state management for the lamco-rdp-server GUI
//!
//! Manages configuration state, validation, server status, and UI state.

use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

use crate::config::Config;

/// Tab categories for organized navigation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabCategory {
    #[default]
    Core,
    System,
    Media,
}

impl TabCategory {
    pub fn all() -> &'static [TabCategory] {
        &[TabCategory::Core, TabCategory::System, TabCategory::Media]
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            TabCategory::Core => "Core",
            TabCategory::System => "System",
            TabCategory::Media => "Media & I/O",
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            TabCategory::Core => "🖥",
            TabCategory::System => "⚙",
            TabCategory::Media => "🎬",
        }
    }

    pub fn tabs(&self) -> &'static [Tab] {
        match self {
            TabCategory::Core => &[Tab::Server, Tab::Security],
            TabCategory::System => &[Tab::Performance, Tab::Advanced, Tab::Status],
            TabCategory::Media => &[
                Tab::Video,
                Tab::Display,
                Tab::Egfx,
                Tab::Audio,
                Tab::Input,
                Tab::Clipboard,
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Server,
    Security,
    Video,
    Display,
    Audio,
    Input,
    Clipboard,
    Performance,
    Egfx,
    Advanced,
    Status,
}

impl Tab {
    pub fn all() -> &'static [Tab] {
        &[
            Tab::Server,
            Tab::Security,
            Tab::Video,
            Tab::Display,
            Tab::Audio,
            Tab::Input,
            Tab::Clipboard,
            Tab::Performance,
            Tab::Egfx,
            Tab::Advanced,
            Tab::Status,
        ]
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Tab::Server => "Server",
            Tab::Security => "Security",
            Tab::Video => "Video",
            Tab::Display => "Display",
            Tab::Audio => "Audio",
            Tab::Input => "Input",
            Tab::Clipboard => "Clipboard",
            Tab::Performance => "Performance",
            Tab::Egfx => "EGFX",
            Tab::Advanced => "Advanced",
            Tab::Status => "Status",
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            Tab::Server => "🖥",
            Tab::Security => "🔒",
            Tab::Video => "🎬",
            Tab::Display => "🪟",
            Tab::Audio => "🔊",
            Tab::Input => "⌨",
            Tab::Clipboard => "📋",
            Tab::Performance => "⚡",
            Tab::Egfx => "🎨",
            Tab::Advanced => "⚙",
            Tab::Status => "📊",
        }
    }

    pub fn category(&self) -> TabCategory {
        match self {
            Tab::Server | Tab::Security => TabCategory::Core,
            Tab::Video | Tab::Display | Tab::Audio | Tab::Input | Tab::Clipboard | Tab::Egfx => {
                TabCategory::Media
            }
            Tab::Performance | Tab::Advanced | Tab::Status => TabCategory::System,
        }
    }
}

/// String buffers for text inputs to avoid iced lifetime issues.
/// Synced with Config on load/save.
#[derive(Debug, Clone, Default)]
pub struct EditStrings {
    // Server tab
    pub server_ip: String,
    pub server_port: String,
    pub max_connections: String,
    pub session_timeout: String,

    // Security tab
    pub cert_path: String,
    pub key_path: String,
    pub valid_days: String,

    // Video tab
    pub vaapi_device: String,
    pub capture_handshake_timeout: String,

    // Clipboard tab
    pub max_size_mb: String,
    pub rate_limit: String,
    pub pasted_file_hours: String,

    // Audio tab
    pub audio_sample_rate: String,
    pub audio_frame_ms: String,
    pub audio_opus_bitrate: String,

    // Server tab
    pub udp_bind_addr: String,

    // Logging tab
    pub log_dir: String,

    // Performance tab
    pub buffer_pool_size: String,
    pub network_threads: String,
    pub encoder_threads: String,
    pub quality_delay: String,
    pub balanced_delay: String,
    pub interactive_delay: String,
    pub monitoring_snapshot_interval: String,

    // Video Pipeline
    pub max_frame_age: String,
    pub channel_size: String,
    pub max_queue_depth: String,
    pub converter_buffer_pool_size: String,
    pub frame_ack_timeout: String,
    pub max_frames: String,

    // Egfx tab
    pub h264_bitrate: String,
    pub qp_min: String,
    pub qp_default: String,
    pub qp_max: String,
    pub periodic_idr: String,
    pub aux_threshold_pct: String,
    pub max_aux_interval: String,
    pub encoding_adaptation_min_bitrate: String,
    pub multicodec_h264_enter_ms: String,
    pub multicodec_h264_leave_ms: String,
    pub multicodec_large_change_percent: String,
    pub multicodec_lossless_tile_max_bytes: String,
    pub multicodec_refresh_kbps: String,
    pub multicodec_settle_ms: String,
    pub encoding_adaptation_max_bitrate: String,
    pub encoding_adaptation_bandwidth_window: String,
    pub encoding_adaptation_congestion_persistence: String,
    pub encoding_adaptation_congestion_rtt_floor: String,
    pub encoding_adaptation_bandwidth_min_samples: String,
    pub encoding_adaptation_base_qp: String,
    pub encoding_adaptation_min_qp: String,
    pub encoding_adaptation_max_qp: String,

    // Advanced tab - Damage Tracking
    pub tile_size: String,
    pub pixel_threshold: String,
    pub merge_distance: String,
    pub min_region_area: String,
    pub hint_distrust_threshold_pp: String,
    pub hint_distrust_consecutive_samples: String,

    // Advanced tab - Display
    pub resolutions_text: String,

    // Advanced tab - Advanced Video
    pub intra_refresh: String,

    // Advanced tab - Cursor
    pub cursor_update_fps: String,
    pub predictive_threshold: String,
    pub history_size: String,
    pub lookahead: String,
    pub max_pred_dist: String,
    pub min_velocity: String,

    // Multimon tab
    pub max_monitors: String,
}

impl EditStrings {
    pub fn from_config(config: &Config) -> Self {
        let (ip, port) = Self::parse_listen_addr(&config.server.listen_addr);
        Self {
            // Server
            server_ip: ip,
            server_port: port,
            max_connections: config.server.max_connections.to_string(),
            session_timeout: config.server.session_timeout.to_string(),

            // Security
            cert_path: config.security.cert_path.display().to_string(),
            key_path: config.security.key_path.display().to_string(),
            valid_days: "365".to_string(),

            // Hardware Encoding
            vaapi_device: config.hardware_encoding.vaapi_device.display().to_string(),
            capture_handshake_timeout: config.capture.handshake_timeout_ms.to_string(),

            // Clipboard, shown in MB
            max_size_mb: scaled_text(config.clipboard.max_size as f64, MIB),
            rate_limit: config.clipboard.rate_limit_ms.to_string(),
            pasted_file_hours: config.clipboard.pasted_file_hours.to_string(),

            // Audio
            audio_sample_rate: config.audio.sample_rate.to_string(),
            audio_frame_ms: config.audio.frame_ms.to_string(),
            audio_opus_bitrate: scaled_text(f64::from(config.audio.opus_bitrate), 1000.0), // kbps

            udp_bind_addr: config.udp_transport.bind_addr.clone().unwrap_or_default(),

            // Logging
            log_dir: config
                .logging
                .log_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),

            // Performance
            buffer_pool_size: config.performance.buffer_pool_size.to_string(),
            network_threads: config.performance.network_threads.to_string(),
            encoder_threads: config.performance.encoder_threads.to_string(),
            quality_delay: config.performance.latency.quality_max_delay_ms.to_string(),
            balanced_delay: config.performance.latency.balanced_max_delay_ms.to_string(),
            interactive_delay: config
                .performance
                .latency
                .interactive_max_delay_ms
                .to_string(),
            monitoring_snapshot_interval: config.monitoring.snapshot_interval_secs.to_string(),

            // Video Pipeline
            max_frame_age: config
                .video_pipeline
                .dispatcher
                .max_frame_age_ms
                .to_string(),
            channel_size: config.video_pipeline.dispatcher.channel_size.to_string(),
            max_queue_depth: config.video_pipeline.processor.max_queue_depth.to_string(),
            converter_buffer_pool_size: config
                .video_pipeline
                .converter
                .buffer_pool_size
                .to_string(),
            frame_ack_timeout: config.egfx.frame_ack_timeout.to_string(),
            max_frames: config.egfx.max_frames_in_flight.to_string(),

            // Egfx
            h264_bitrate: config.egfx.h264_bitrate.to_string(),
            qp_min: config.egfx.qp_min.to_string(),
            qp_default: config.egfx.qp_default.to_string(),
            qp_max: config.egfx.qp_max.to_string(),
            periodic_idr: config.egfx.periodic_idr_interval.to_string(),
            aux_threshold_pct: scaled_text(
                f64::from(config.egfx.avc444_aux_change_threshold),
                0.01,
            ),
            max_aux_interval: config.egfx.avc444_max_aux_interval.to_string(),
            multicodec_h264_enter_ms: config.egfx.multicodec.h264_enter_ms.to_string(),
            multicodec_h264_leave_ms: config.egfx.multicodec.h264_leave_ms.to_string(),
            multicodec_large_change_percent: config
                .egfx
                .multicodec
                .large_change_percent
                .to_string(),
            multicodec_lossless_tile_max_bytes: config
                .egfx
                .multicodec
                .lossless_tile_max_bytes
                .to_string(),
            multicodec_refresh_kbps: config.egfx.multicodec.refresh_kbps.to_string(),
            multicodec_settle_ms: config.egfx.multicodec.settle_ms.to_string(),
            encoding_adaptation_min_bitrate: config
                .egfx
                .encoding_adaptation
                .min_bitrate_kbps
                .to_string(),
            encoding_adaptation_max_bitrate: config
                .egfx
                .encoding_adaptation
                .max_bitrate_kbps
                .to_string(),
            encoding_adaptation_bandwidth_window: config
                .egfx
                .encoding_adaptation
                .bandwidth_window_samples
                .to_string(),
            encoding_adaptation_congestion_persistence: config
                .egfx
                .encoding_adaptation
                .congestion_persistence
                .to_string(),
            encoding_adaptation_congestion_rtt_floor: config
                .egfx
                .encoding_adaptation
                .congestion_rtt_floor_ms
                .to_string(),
            encoding_adaptation_bandwidth_min_samples: config
                .egfx
                .encoding_adaptation
                .bandwidth_min_samples
                .to_string(),
            encoding_adaptation_base_qp: config.egfx.encoding_adaptation.base_qp.to_string(),
            encoding_adaptation_min_qp: config.egfx.encoding_adaptation.min_qp.to_string(),
            encoding_adaptation_max_qp: config.egfx.encoding_adaptation.max_qp.to_string(),

            // Advanced - Damage Tracking
            tile_size: config.damage_tracking.tile_size.to_string(),
            pixel_threshold: config.damage_tracking.pixel_threshold.to_string(),
            merge_distance: config.damage_tracking.merge_distance.to_string(),
            min_region_area: config.damage_tracking.min_region_area.to_string(),
            hint_distrust_threshold_pp: config
                .damage_tracking
                .compositor_hint_distrust_threshold_pp
                .to_string(),
            hint_distrust_consecutive_samples: config
                .damage_tracking
                .compositor_hint_distrust_consecutive_samples
                .to_string(),

            // Advanced - Display
            resolutions_text: config.display.allowed_resolutions.join("\n"),

            // Advanced - Video
            intra_refresh: config.advanced_video.intra_refresh_interval.to_string(),

            // Advanced - Cursor
            cursor_update_fps: config.cursor.cursor_update_fps.to_string(),
            predictive_threshold: config.cursor.predictive_latency_threshold_ms.to_string(),
            history_size: config.cursor.predictor.history_size.to_string(),
            lookahead: format!("{:.1}", config.cursor.predictor.lookahead_ms),
            max_pred_dist: config.cursor.predictor.max_prediction_distance.to_string(),
            min_velocity: format!("{:.1}", config.cursor.predictor.min_velocity_threshold),

            // Multimon
            max_monitors: config.multimon.max_monitors.to_string(),
        }
    }

    /// The numeric fields, by the setting each edits.
    fn numeric_fields(&self) -> Vec<(&'static str, &String)> {
        vec![
            ("server port", &self.server_port),
            ("server.max_connections", &self.max_connections),
            ("server.session_timeout", &self.session_timeout),
            ("certificate validity (days)", &self.valid_days),
            (
                "capture.handshake_timeout_ms",
                &self.capture_handshake_timeout,
            ),
            ("clipboard.max_size (MB)", &self.max_size_mb),
            ("clipboard.rate_limit_ms", &self.rate_limit),
            ("audio.sample_rate", &self.audio_sample_rate),
            ("audio.frame_ms", &self.audio_frame_ms),
            ("audio.opus_bitrate (kbps)", &self.audio_opus_bitrate),
            ("performance.buffer_pool_size", &self.buffer_pool_size),
            ("performance.network_threads", &self.network_threads),
            ("performance.encoder_threads", &self.encoder_threads),
            (
                "performance.latency.quality_max_delay_ms",
                &self.quality_delay,
            ),
            (
                "performance.latency.balanced_max_delay_ms",
                &self.balanced_delay,
            ),
            (
                "performance.latency.interactive_max_delay_ms",
                &self.interactive_delay,
            ),
            (
                "monitoring.snapshot_interval_secs",
                &self.monitoring_snapshot_interval,
            ),
            (
                "video_pipeline.dispatcher.max_frame_age_ms",
                &self.max_frame_age,
            ),
            ("video_pipeline.dispatcher.channel_size", &self.channel_size),
            (
                "video_pipeline.processor.max_queue_depth",
                &self.max_queue_depth,
            ),
            (
                "video_pipeline.converter.buffer_pool_size",
                &self.converter_buffer_pool_size,
            ),
            ("egfx.frame_ack_timeout", &self.frame_ack_timeout),
            ("egfx.max_frames_in_flight", &self.max_frames),
            ("egfx.h264_bitrate", &self.h264_bitrate),
            ("egfx.qp_min", &self.qp_min),
            ("egfx.qp_default", &self.qp_default),
            ("egfx.qp_max", &self.qp_max),
            ("egfx.periodic_idr_interval", &self.periodic_idr),
            (
                "egfx.avc444_aux_change_threshold (%)",
                &self.aux_threshold_pct,
            ),
            ("egfx.avc444_max_aux_interval", &self.max_aux_interval),
            (
                "egfx.encoding_adaptation.min_bitrate_kbps",
                &self.encoding_adaptation_min_bitrate,
            ),
            (
                "egfx.multicodec.h264_enter_ms",
                &self.multicodec_h264_enter_ms,
            ),
            (
                "egfx.multicodec.h264_leave_ms",
                &self.multicodec_h264_leave_ms,
            ),
            (
                "egfx.multicodec.large_change_percent",
                &self.multicodec_large_change_percent,
            ),
            (
                "egfx.multicodec.lossless_tile_max_bytes",
                &self.multicodec_lossless_tile_max_bytes,
            ),
            (
                "egfx.multicodec.refresh_kbps",
                &self.multicodec_refresh_kbps,
            ),
            ("egfx.multicodec.settle_ms", &self.multicodec_settle_ms),
            (
                "egfx.encoding_adaptation.max_bitrate_kbps",
                &self.encoding_adaptation_max_bitrate,
            ),
            (
                "egfx.encoding_adaptation.bandwidth_window_samples",
                &self.encoding_adaptation_bandwidth_window,
            ),
            (
                "egfx.encoding_adaptation.congestion_persistence",
                &self.encoding_adaptation_congestion_persistence,
            ),
            (
                "egfx.encoding_adaptation.congestion_rtt_floor_ms",
                &self.encoding_adaptation_congestion_rtt_floor,
            ),
            (
                "egfx.encoding_adaptation.bandwidth_min_samples",
                &self.encoding_adaptation_bandwidth_min_samples,
            ),
            (
                "egfx.encoding_adaptation.base_qp",
                &self.encoding_adaptation_base_qp,
            ),
            (
                "egfx.encoding_adaptation.min_qp",
                &self.encoding_adaptation_min_qp,
            ),
            (
                "egfx.encoding_adaptation.max_qp",
                &self.encoding_adaptation_max_qp,
            ),
            ("damage_tracking.tile_size", &self.tile_size),
            ("damage_tracking.pixel_threshold", &self.pixel_threshold),
            ("damage_tracking.merge_distance", &self.merge_distance),
            ("damage_tracking.min_region_area", &self.min_region_area),
            (
                "damage_tracking.compositor_hint_distrust_threshold_pp",
                &self.hint_distrust_threshold_pp,
            ),
            (
                "damage_tracking.compositor_hint_distrust_consecutive_samples",
                &self.hint_distrust_consecutive_samples,
            ),
            ("advanced_video.intra_refresh_interval", &self.intra_refresh),
            ("cursor.cursor_update_fps", &self.cursor_update_fps),
            (
                "cursor.predictive_latency_threshold_ms",
                &self.predictive_threshold,
            ),
            ("cursor.predictor.history_size", &self.history_size),
            ("cursor.predictor.lookahead_ms", &self.lookahead),
            (
                "cursor.predictor.max_prediction_distance",
                &self.max_pred_dist,
            ),
            (
                "cursor.predictor.min_velocity_threshold",
                &self.min_velocity,
            ),
            ("multimon.max_monitors", &self.max_monitors),
        ]
    }

    fn numeric_fields_mut(&mut self) -> Vec<&mut String> {
        vec![
            &mut self.server_port,
            &mut self.max_connections,
            &mut self.session_timeout,
            &mut self.valid_days,
            &mut self.capture_handshake_timeout,
            &mut self.max_size_mb,
            &mut self.rate_limit,
            &mut self.audio_sample_rate,
            &mut self.audio_frame_ms,
            &mut self.audio_opus_bitrate,
            &mut self.buffer_pool_size,
            &mut self.network_threads,
            &mut self.encoder_threads,
            &mut self.quality_delay,
            &mut self.balanced_delay,
            &mut self.interactive_delay,
            &mut self.monitoring_snapshot_interval,
            &mut self.max_frame_age,
            &mut self.channel_size,
            &mut self.max_queue_depth,
            &mut self.converter_buffer_pool_size,
            &mut self.frame_ack_timeout,
            &mut self.max_frames,
            &mut self.h264_bitrate,
            &mut self.qp_min,
            &mut self.qp_default,
            &mut self.qp_max,
            &mut self.periodic_idr,
            &mut self.aux_threshold_pct,
            &mut self.max_aux_interval,
            &mut self.encoding_adaptation_min_bitrate,
            &mut self.multicodec_h264_enter_ms,
            &mut self.multicodec_h264_leave_ms,
            &mut self.multicodec_large_change_percent,
            &mut self.multicodec_lossless_tile_max_bytes,
            &mut self.multicodec_refresh_kbps,
            &mut self.multicodec_settle_ms,
            &mut self.encoding_adaptation_max_bitrate,
            &mut self.encoding_adaptation_bandwidth_window,
            &mut self.encoding_adaptation_congestion_persistence,
            &mut self.encoding_adaptation_congestion_rtt_floor,
            &mut self.encoding_adaptation_bandwidth_min_samples,
            &mut self.encoding_adaptation_base_qp,
            &mut self.encoding_adaptation_min_qp,
            &mut self.encoding_adaptation_max_qp,
            &mut self.tile_size,
            &mut self.pixel_threshold,
            &mut self.merge_distance,
            &mut self.min_region_area,
            &mut self.hint_distrust_threshold_pp,
            &mut self.hint_distrust_consecutive_samples,
            &mut self.intra_refresh,
            &mut self.cursor_update_fps,
            &mut self.predictive_threshold,
            &mut self.history_size,
            &mut self.lookahead,
            &mut self.max_pred_dist,
            &mut self.min_velocity,
            &mut self.max_monitors,
        ]
    }

    /// Keeps the fields in step with changes the configuration got from something other than
    /// typing into them (a preset, a slider, Restore Defaults). `before` and `after` are what the
    /// fields would show for the configuration before and after the change. A field still showing
    /// the old value takes the new one; a field the user typed into is left as typed.
    pub fn follow_config(&mut self, before: &Self, after: &Self) {
        let before: Vec<String> = before
            .numeric_fields()
            .into_iter()
            .map(|(_, v)| v.clone())
            .collect();
        let after: Vec<String> = after
            .numeric_fields()
            .into_iter()
            .map(|(_, v)| v.clone())
            .collect();
        for ((mine, old), new) in self.numeric_fields_mut().into_iter().zip(before).zip(after) {
            if old != new && *mine == old {
                *mine = new;
            }
        }
    }

    /// The numeric fields whose text isn't the value the configuration holds: text that isn't a
    /// number, or a number the setting rejected. Those edits haven't reached the configuration, so
    /// saving would silently keep the old value.
    ///
    /// `shown` is what each field would show for the configuration as it is. A field matches when
    /// both are numbers equal to within the precision `shown` displays them with, so "010" and
    /// "10", or 12.25 shown as "12.2", aren't flagged.
    pub fn unapplied_fields(&self, shown: &Self) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        for ((name, typed), (_, held)) in self
            .numeric_fields()
            .into_iter()
            .zip(shown.numeric_fields())
        {
            if typed == held {
                continue;
            }
            let decimals = held.split_once('.').map_or(0, |(_, frac)| frac.len());
            let tolerance = 0.5 * 10f64.powi(-i32::try_from(decimals).unwrap_or(0)) + 1e-9;
            let matches = match (typed.trim().parse::<f64>(), held.trim().parse::<f64>()) {
                (Ok(a), Ok(b)) => (a - b).abs() <= tolerance,
                _ => false,
            };
            if !matches {
                out.push(name);
            }
        }
        out
    }

    fn parse_listen_addr(addr: &str) -> (String, String) {
        if let Ok(sock_addr) = addr.parse::<std::net::SocketAddr>() {
            match sock_addr {
                std::net::SocketAddr::V4(v4) => (v4.ip().to_string(), v4.port().to_string()),
                std::net::SocketAddr::V6(v6) => (format!("[{}]", v6.ip()), v6.port().to_string()),
            }
        } else {
            (addr.to_string(), "3389".to_string())
        }
    }
}

/// Bytes in a mebibyte, the unit the clipboard size is shown in.
pub(crate) const MIB: f64 = 1024.0 * 1024.0;

/// `value` shown in units of `unit`: a whole number when it is one, otherwise to two decimals, so
/// a value that isn't a whole number of units isn't shown truncated.
pub(crate) fn scaled_text(value: f64, unit: f64) -> String {
    let scaled = value / unit;
    if (scaled - scaled.round()).abs() < 1e-9 {
        format!("{}", scaled.round())
    } else {
        format!("{scaled:.2}")
    }
}

/// The value typed in units of `unit`, converted back; None for text that isn't a positive number.
pub(crate) fn unscaled(text: &str, unit: f64) -> Option<f64> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * unit).round())
}

/// Compose a `listen_addr` string from separate IP and port fields, bracketing
/// IPv6 so the result is a valid `SocketAddr`. The dual-stack default `[::]` and
/// bare IPv6 entry both round-trip; IPv4 and partial input are combined as-is so
/// validation can surface a clear error.
#[must_use]
pub(crate) fn compose_listen_addr(ip: &str, port: &str) -> String {
    let ip = ip.trim();
    let port = port.trim();
    let bare = ip
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(ip);
    if bare.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

/// The text after the server's "failed to start" prefix in one of its log lines, without the
/// terminal colours its standard output may carry.
fn start_failure_in(line: &str) -> Option<String> {
    let (_, reason) = line.split_once(crate::server::START_FAILED)?;
    let mut plain = String::with_capacity(reason.len());
    let mut chars = reason.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // A CSI sequence runs to its final byte, '@' through '~'.
            chars.by_ref().skip(1).find(|c| ('@'..='~').contains(c));
            continue;
        }
        plain.push(c);
    }
    let plain = plain.trim();
    (!plain.is_empty()).then(|| plain.to_string())
}

#[cfg(test)]
mod start_failure_tests {
    use super::start_failure_in;

    const REFUSAL: &str = "Clients sign in with NLA as 'greg', but no NLA password is stored, so \
                           nobody could sign in. Set the password in the GUI's Security tab, or \
                           run: flatpak run --command=lamco-rdp-server io.lamco.rdp-server \
                           --set-nla-password";

    #[test]
    fn the_reason_is_taken_from_a_plain_line() {
        let line = format!(
            "2026-11-29T00:00:30.727331Z ERROR lamco_rdp_server: Server initialization failed: \
             {REFUSAL}"
        );
        assert_eq!(start_failure_in(&line).as_deref(), Some(REFUSAL));
    }

    #[test]
    fn terminal_colours_are_left_out() {
        let line = format!(
            "\u{1b}[2m2026-11-29T00:00:30Z\u{1b}[0m \u{1b}[31mERROR\u{1b}[0m \
             \u{1b}[2mlamco_rdp_server\u{1b}[0m\u{1b}[2m:\u{1b}[0m Server initialization failed: \
             {REFUSAL}\u{1b}[0m"
        );
        assert_eq!(start_failure_in(&line).as_deref(), Some(REFUSAL));
    }

    #[test]
    fn other_lines_give_no_reason() {
        assert_eq!(
            start_failure_in("INFO lamco_rdp_server: Checking that a client could sign in"),
            None
        );
        assert_eq!(
            start_failure_in("ERROR x: Server initialization failed:   "),
            None
        );
    }
}

#[cfg(test)]
mod compose_tests {
    use std::net::SocketAddr;

    use super::compose_listen_addr;

    #[test]
    fn compose_brackets_ipv6_and_round_trips() {
        for (ip, port, expected) in [
            ("[::]", "3389", "[::]:3389"), // dual-stack default (bracketed)
            ("::", "3389", "[::]:3389"),   // bare IPv6 gets bracketed
            ("2001:db8::1", "3390", "[2001:db8::1]:3390"),
            ("[2001:db8::1]", "3390", "[2001:db8::1]:3390"),
            ("0.0.0.0", "3389", "0.0.0.0:3389"), // IPv4 unchanged
            ("127.0.0.1", "3389", "127.0.0.1:3389"),
        ] {
            let addr = compose_listen_addr(ip, port);
            assert_eq!(addr, expected, "compose({ip:?}, {port:?})");
            assert!(
                addr.parse::<SocketAddr>().is_ok(),
                "composed address must parse as SocketAddr: {addr}"
            );
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppState {
    // Configuration being edited
    pub config: Config,

    // Edit strings for text inputs
    pub edit_strings: EditStrings,

    // File state
    pub config_path: PathBuf,
    pub is_dirty: bool,
    pub last_saved: Option<SystemTime>,
    /// The file's text as last read or saved, None when there's no file yet. A save writes only
    /// the values that differ from `baseline` into it.
    pub file_text: Option<String>,
    /// What `file_text` means, the configuration as last read or saved.
    pub baseline: Config,
    /// Why the file couldn't be read. While set, Save is refused, so the file isn't replaced by
    /// the defaults the GUI fell back to.
    pub load_error: Option<String>,
    /// Saved while a server was running, which keeps the settings it started with until it
    /// restarts.
    pub pending_restart: bool,

    // Validation state
    pub validation: ValidationState,

    // Server state (from IPC)
    pub server_status: ServerStatus,
    /// The running server disabled sign-in after repeated failures; only a
    /// restart clears it.
    pub login_disabled: bool,

    // Hardware detection
    pub detected_gpus: Vec<GpuInfo>,
    pub detected_vaapi_devices: Vec<PathBuf>,

    // Capabilities (from --show-capabilities)
    pub detected_capabilities: Option<DetectedCapabilities>,

    // Live capability degradations (from the running server, over D-Bus)
    pub capability_degradations: Vec<CapabilityDegradation>,

    // UI state
    pub active_preset: Option<String>,
    pub expert_mode: bool,

    // Expanded section states
    pub video_pipeline_expanded: bool,
    pub adaptive_fps_expanded: bool,
    pub latency_expanded: bool,
    pub damage_tracking_expanded: bool,
    pub hardware_encoding_expanded: bool,
    pub display_expanded: bool,
    pub advanced_video_expanded: bool,
    pub cursor_expanded: bool,
    pub cursor_predictor_expanded: bool,
    pub egfx_expert_mode: bool,
    pub multimon_expanded: bool,
    pub logging_expanded: bool,

    // Certificate generation dialog state
    pub cert_gen_dialog: Option<CertGenState>,

    /// The NLA password being typed, before it is stored. Never written to the config.
    pub nla_password_input: String,
    /// Whether the secret store holds an NLA password: None until checked, Err if it can't
    /// be read.
    pub nla_password_stored: Option<Result<bool, String>>,
    /// Whether KDE starts the server without its Remote Control dialog: None until checked or
    /// off KDE, Err when the permission store can't be read.
    pub kde_preauthorized: Option<Result<bool, String>>,

    // Log viewer state
    pub log_buffer: Vec<LogLine>,
    pub log_auto_scroll: bool,
    pub log_filter_level: LogLevel,
    pub max_log_lines: usize,

    // User messages (info/warning/error notifications)
    pub messages: Vec<UserMessage>,

    // Whether a FileChooser portal is available (file-browse dialogs work).
    // False on e.g. wlroots compositors that ship only portal-wlr (ScreenCast).
    pub file_dialog_available: bool,

    // Dialog states
    pub confirm_discard_dialog: bool,
    pub pending_action: Option<PendingAction>,

    // First-run certificate setup
    pub first_run_cert_dialog: bool,
    pub first_run_cert_generating: bool,

    // Close behavior: true = closing GUI stops server, false = GUI closes but server keeps running
    pub close_stops_server: bool,

    // Whether the server starts when the user logs in, as last arranged
    pub start_at_login: bool,

    // Live performance metrics (from D-Bus PerformanceUpdated signal)
    pub live_metrics: Option<LiveMetrics>,

    // Session health (from D-Bus ServerStateChanged signals with health prefixes)
    pub session_health: Option<SessionHealth>,

    /// The running server's build, from its D-Bus BuildInfo property.
    pub server_build: Option<crate::build_info::BuildInfo>,
    /// Why the running server's build isn't known, when it isn't.
    pub server_build_note: Option<String>,
}

/// Session health state from D-Bus signals
#[derive(Debug, Clone)]
pub struct SessionHealth {
    /// "healthy", "degraded", or "invalid"
    pub overall: String,
    /// Detail message from the server_state_changed signal
    pub detail: String,
    /// Per-subsystem health states (from PerformanceUpdated signal)
    pub video: String,
    pub input: String,
    pub clipboard: String,
    pub session: String,
    pub last_updated: std::time::Instant,
}

/// Live performance metrics from the server, updated periodically
#[derive(Debug, Clone)]
pub struct LiveMetrics {
    pub fps: u32,
    pub latency_ms: f32,
    pub queue_depth: u32,
    pub encoder_backend: String,
    pub activity_level: String,
    /// Encoding adaptation: current QP value (0 = not active)
    pub current_qp: u32,
    /// Whether encoding adaptation is enabled
    pub adaptation_enabled: bool,
    /// Damage detection source: "compositor", "pixel-diff", or ""
    pub damage_source: String,
    /// Number of registered health sensors
    pub sensor_count: u32,
    /// Current encoder bitrate in kbps
    pub bitrate_kbps: u32,
    /// Latest raw NetworkAutoDetect bandwidth sample in kbps, before
    /// smoothing (0 = no measurement yet)
    pub bandwidth_kbps_raw: u32,
    /// Current smoothed bandwidth ceiling in kbps (0 = no sample accepted yet)
    pub bandwidth_kbps_filtered: u32,
    pub last_updated: std::time::Instant,
}

impl AppState {
    /// State for the config file at its default location.
    pub fn load_or_default() -> Self {
        let config_path = Self::default_config_path();
        let loaded = crate::gui::file_ops::load_for_editing(&config_path);
        Self::for_file(config_path, loaded)
    }

    /// State for the file at `config_path`, as `loaded` read it. When it couldn't be read, the
    /// defaults are shown and the reason is kept, and Save is refused until the user decides.
    pub fn for_file(
        config_path: PathBuf,
        loaded: Result<crate::gui::file_ops::LoadedFile, String>,
    ) -> Self {
        let (config, file_text, load_error) = match loaded {
            Ok(file) => (file.config, file.text, None),
            Err(reason) => (
                Config::default_config().unwrap_or_default(),
                None,
                Some(reason),
            ),
        };
        let mut state = Self::with_config(config, config_path);
        state.file_text = file_text;
        if let Some(reason) = load_error {
            state.add_message(
                MessageLevel::Error,
                format!(
                    "{} wasn't loaded, because {reason}. The settings shown are the defaults, and \
                     Save is off so the file isn't replaced. Fix the file and open it again, or \
                     choose Start From Defaults.",
                    state.config_path.display()
                ),
            );
            state.load_error = Some(reason);
        }
        state
    }

    /// Takes the file at `path` as the one being edited, as `loaded` read it.
    pub fn adopt_file(&mut self, path: PathBuf, loaded: crate::gui::file_ops::LoadedFile) {
        self.config = loaded.config;
        self.baseline = self.config.clone();
        self.file_text = loaded.text;
        self.config_path = path;
        self.load_error = None;
        self.edit_strings = EditStrings::from_config(&self.config);
        self.is_dirty = false;
        self.active_preset = None;
    }

    /// Takes a save that went through as the new state of the file.
    pub fn adopt_save(&mut self, saved: crate::gui::file_ops::SavedFile) {
        if self.server_status.is_running() {
            self.pending_restart = true;
        }
        self.config_path = saved.path;
        self.file_text = Some(saved.text);
        self.baseline = saved.config;
        self.load_error = None;
        self.mark_clean();
    }

    fn with_config(config: Config, config_path: PathBuf) -> Self {
        let edit_strings = EditStrings::from_config(&config);

        // Extract gui_state values before moving config into the struct
        let gui_state = &config.gui_state;
        let expert_mode = gui_state.expert_mode;
        let egfx_expert_mode = gui_state.egfx_expert_mode;
        let video_pipeline_expanded = gui_state.video_pipeline_expanded;
        let adaptive_fps_expanded = gui_state.adaptive_fps_expanded;
        let latency_expanded = gui_state.latency_expanded;
        let damage_tracking_expanded = gui_state.damage_tracking_expanded;
        let hardware_encoding_expanded = gui_state.hardware_encoding_expanded;
        let display_expanded = gui_state.display_expanded;
        let advanced_video_expanded = gui_state.advanced_video_expanded;
        let cursor_expanded = gui_state.cursor_expanded;
        let cursor_predictor_expanded = gui_state.cursor_predictor_expanded;
        let log_auto_scroll = gui_state.log_auto_scroll;
        let log_filter_level = match gui_state.log_filter_level.as_str() {
            "trace" => LogLevel::Trace,
            "debug" => LogLevel::Debug,
            "info" => LogLevel::Info,
            "warn" => LogLevel::Warn,
            "error" => LogLevel::Error,
            _ => LogLevel::Info,
        };
        let close_stops_server = gui_state.close_stops_server;
        let start_at_login = gui_state.start_at_login;
        let multimon_expanded = gui_state.multimon_expanded;
        let logging_expanded = gui_state.logging_expanded;

        Self {
            baseline: config.clone(),
            config,
            edit_strings,
            config_path,
            is_dirty: false,
            last_saved: None,
            file_text: None,
            load_error: None,
            pending_restart: false,
            validation: ValidationState::default(),
            server_status: ServerStatus::Unknown,
            login_disabled: false,
            detected_gpus: Vec::new(),
            detected_vaapi_devices: Vec::new(),
            detected_capabilities: None,
            capability_degradations: Vec::new(),
            active_preset: None,
            expert_mode,
            video_pipeline_expanded,
            adaptive_fps_expanded,
            latency_expanded,
            damage_tracking_expanded,
            hardware_encoding_expanded,
            display_expanded,
            advanced_video_expanded,
            cursor_expanded,
            cursor_predictor_expanded,
            egfx_expert_mode,
            multimon_expanded,
            logging_expanded,
            cert_gen_dialog: None,
            nla_password_input: String::new(),
            nla_password_stored: None,
            kde_preauthorized: None,
            log_buffer: Vec::new(),
            log_auto_scroll,
            log_filter_level,
            max_log_lines: 1000,
            messages: Vec::new(),
            // Assume available until the startup probe reports otherwise.
            file_dialog_available: true,
            confirm_discard_dialog: false,
            pending_action: None,
            first_run_cert_dialog: false,
            first_run_cert_generating: false,
            close_stops_server,
            start_at_login,
            live_metrics: None,
            session_health: None,
            server_build: None,
            server_build_note: None,
        }
    }

    /// Mark configuration as modified
    pub fn mark_dirty(&mut self) {
        self.is_dirty = true;
        self.active_preset = None; // Clear preset when manually modified
    }

    /// Mark configuration as saved
    pub fn mark_clean(&mut self) {
        self.is_dirty = false;
        self.last_saved = Some(SystemTime::now());
    }

    /// Sync GUI state back to config before saving
    ///
    /// This ensures UI preferences (expanded sections, expert mode, etc.)
    /// are persisted when the config file is saved.
    pub fn sync_gui_state_to_config(&mut self) {
        self.config.gui_state.expert_mode = self.expert_mode;
        self.config.gui_state.egfx_expert_mode = self.egfx_expert_mode;
        self.config.gui_state.video_pipeline_expanded = self.video_pipeline_expanded;
        self.config.gui_state.adaptive_fps_expanded = self.adaptive_fps_expanded;
        self.config.gui_state.latency_expanded = self.latency_expanded;
        self.config.gui_state.damage_tracking_expanded = self.damage_tracking_expanded;
        self.config.gui_state.hardware_encoding_expanded = self.hardware_encoding_expanded;
        self.config.gui_state.display_expanded = self.display_expanded;
        self.config.gui_state.advanced_video_expanded = self.advanced_video_expanded;
        self.config.gui_state.cursor_expanded = self.cursor_expanded;
        self.config.gui_state.cursor_predictor_expanded = self.cursor_predictor_expanded;
        self.config.gui_state.multimon_expanded = self.multimon_expanded;
        self.config.gui_state.logging_expanded = self.logging_expanded;
        self.config.gui_state.log_auto_scroll = self.log_auto_scroll;
        self.config.gui_state.log_filter_level = match self.log_filter_level {
            LogLevel::Trace => "trace".to_string(),
            LogLevel::Debug => "debug".to_string(),
            LogLevel::Info => "info".to_string(),
            LogLevel::Warn => "warn".to_string(),
            LogLevel::Error => "error".to_string(),
        };
        self.config.gui_state.close_stops_server = self.close_stops_server;
        self.config.gui_state.start_at_login = self.start_at_login;
    }

    /// Get default config file path
    ///
    /// Location depends on deployment context:
    /// - Flatpak: ~/.var/app/io.lamco.rdp-server/config/config.toml
    /// - Native: ~/.config/lamco-rdp-server/config.toml or /etc/lamco-rdp-server/config.toml
    fn default_config_path() -> PathBuf {
        use crate::config::is_flatpak;

        if is_flatpak() {
            // In Flatpak, only use the sandboxed config directory
            // dirs::config_dir() returns ~/.var/app/<app-id>/config in Flatpak
            return dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from("/app/config"))
                .join("config.toml");
        }

        // Native: Try in order:
        // 1. $XDG_CONFIG_HOME/lamco-rdp-server/config.toml
        // 2. ~/.config/lamco-rdp-server/config.toml
        // 3. /etc/lamco-rdp-server/config.toml
        if let Some(config_dir) = dirs::config_dir() {
            let user_config = config_dir.join("lamco-rdp-server").join("config.toml");
            if user_config.exists() {
                return user_config;
            }
        }

        let etc_config = PathBuf::from("/etc/lamco-rdp-server/config.toml");
        if etc_config.exists() {
            return etc_config;
        }

        // Default to user config location even if doesn't exist
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("/etc"))
            .join("lamco-rdp-server")
            .join("config.toml")
    }

    /// Add a user message
    pub fn add_message(&mut self, level: MessageLevel, text: String) {
        // The window is not the only place to read it: The log keeps what the GUI told the user, for a report and
        // for the release test's GUI cell.
        match level {
            MessageLevel::Error => {
                tracing::error!(target: "lamco_rdp_server_gui::message", "{text}");
            }
            MessageLevel::Warning => {
                tracing::warn!(target: "lamco_rdp_server_gui::message", "{text}");
            }
            MessageLevel::Info | MessageLevel::Success => {
                tracing::info!(target: "lamco_rdp_server_gui::message", "{text}");
            }
        }
        self.messages.push(UserMessage {
            level,
            text,
            timestamp: SystemTime::now(),
        });
    }

    /// Add log line to buffer
    pub fn add_log_line(&mut self, line: LogLine) {
        self.log_buffer.push(line);
        if self.log_buffer.len() > self.max_log_lines {
            self.log_buffer.remove(0);
        }
    }

    /// The reason the server last gave for not starting, as it logged it.
    pub fn start_failure_reason(&self) -> Option<String> {
        self.log_buffer
            .iter()
            .rev()
            .find_map(|line| start_failure_in(&line.message))
    }

    /// Get filtered log lines based on current filter level
    pub fn filtered_log_lines(&self) -> impl Iterator<Item = &LogLine> {
        let filter_level = self.log_filter_level;
        self.log_buffer
            .iter()
            .filter(move |line| line.level as u8 >= filter_level as u8)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ValidationState {
    pub is_valid: bool,
    pub errors: Vec<ValidationError>,
    pub warnings: Vec<ValidationWarning>,
}

#[derive(Debug, Clone)]
pub struct ValidationError {
    pub field: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ValidationWarning {
    pub field: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct ValidationResult {
    pub is_valid: bool,
    pub errors: Vec<ValidationError>,
    pub warnings: Vec<ValidationWarning>,
}

impl From<ValidationResult> for ValidationState {
    fn from(result: ValidationResult) -> Self {
        Self {
            is_valid: result.is_valid,
            errors: result.errors,
            warnings: result.warnings,
        }
    }
}

/// Server status from IPC
#[derive(Debug, Clone, PartialEq, Default)]
pub enum ServerStatus {
    #[default]
    Unknown,
    Stopped,
    Starting,
    Running {
        connections: usize,
        uptime: Duration,
        address: String,
    },
    Error(String),
}

impl ServerStatus {
    /// Check if server is running
    pub fn is_running(&self) -> bool {
        matches!(self, ServerStatus::Running { .. })
    }

    /// Get status display text
    pub fn display_text(&self) -> &str {
        match self {
            ServerStatus::Unknown => "Unknown",
            ServerStatus::Stopped => "Stopped",
            ServerStatus::Starting => "Starting...",
            ServerStatus::Running { .. } => "Running",
            ServerStatus::Error(_) => "Error",
        }
    }
}

/// GPU information for display in the UI
#[derive(Debug, Clone)]
pub struct GpuInfo {
    pub vendor: String,
    pub model: String,
    pub driver: String,
    pub vaapi_device: Option<PathBuf>,
    pub nvenc_available: bool,
    pub supports_h264: bool,
}

/// Detected system capabilities
#[derive(Debug, Clone)]
pub struct DetectedCapabilities {
    // System information
    pub compositor_name: String,
    pub compositor_version: Option<String>,
    pub distribution: String,
    pub kernel_version: String,

    // Portal information
    pub portal_version: u32,
    pub portal_backend: String,
    pub screencast_version: Option<u32>,
    pub remote_desktop_version: Option<u32>,
    pub secret_portal_version: Option<u32>,

    // Deployment
    pub deployment_context: DeploymentContext,
    pub xdg_runtime_dir: PathBuf,

    // Platform quirks
    pub quirks: Vec<PlatformQuirk>,

    // Session persistence
    pub persistence_strategy: String,
    pub persistence_notes: Vec<String>,

    // Service Registry (18 services)
    pub services: Vec<ServiceInfo>,

    // Counts
    pub guaranteed_count: usize,
    pub best_effort_count: usize,
    pub degraded_count: usize,
    pub unavailable_count: usize,

    // Performance hints
    pub recommended_fps: Option<u32>,
    pub recommended_codec: Option<String>,
    pub zero_copy_available: bool,

    // Authentication (derived from services)
    /// Available authentication methods based on deployment context
    /// Derived from PamAuthentication/NoAuthentication service levels
    pub available_auth_methods: Vec<String>,

    // Timestamp
    pub detected_at: SystemTime,
}

/// Service information from registry
#[derive(Debug, Clone)]
pub struct ServiceInfo {
    pub id: String,
    pub name: String,
    pub level: ServiceLevel,
    pub level_emoji: String,
    pub wayland_source: Option<String>,
    pub rdp_capability: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceLevel {
    Guaranteed,
    BestEffort,
    Degraded,
    Unavailable,
}

impl std::fmt::Display for ServiceLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceLevel::Guaranteed => write!(f, "Guaranteed"),
            ServiceLevel::BestEffort => write!(f, "BestEffort"),
            ServiceLevel::Degraded => write!(f, "Degraded"),
            ServiceLevel::Unavailable => write!(f, "Unavailable"),
        }
    }
}

impl ServiceLevel {
    pub fn emoji(&self) -> &'static str {
        match self {
            ServiceLevel::Guaranteed => "✅",
            ServiceLevel::BestEffort => "🔶",
            ServiceLevel::Degraded => "⚠️",
            ServiceLevel::Unavailable => "❌",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlatformQuirk {
    pub quirk_id: String,
    pub description: String,
    pub impact: String,
}

/// A live capability degradation, fetched from the running server's
/// `capabilities::Capabilities` singleton over D-Bus. Distinct from
/// [`PlatformQuirk`], which comes from a separate, GUI-local detection pass
/// (`--show-capabilities`) run against the server binary rather than a
/// running session.
#[derive(Debug, Clone)]
pub struct CapabilityDegradation {
    pub subsystem: String,
    pub feature: String,
    pub reason: String,
    pub fallback: String,
    pub user_impact: String,
}

impl From<(String, String, String, String, String)> for CapabilityDegradation {
    fn from(
        (subsystem, feature, reason, fallback, user_impact): (
            String,
            String,
            String,
            String,
            String,
        ),
    ) -> Self {
        Self {
            subsystem,
            feature,
            reason,
            fallback,
            user_impact,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DeploymentContext {
    Native,
    Flatpak,
    Snap,
    SystemdUser { linger: bool },
    SystemdSystem,
    InitD,
    Unknown,
}

impl std::fmt::Display for DeploymentContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeploymentContext::Native => write!(f, "Native"),
            DeploymentContext::Flatpak => write!(f, "Flatpak"),
            DeploymentContext::Snap => write!(f, "Snap"),
            DeploymentContext::SystemdUser { linger } => {
                write!(f, "systemd-user (linger: {linger})")
            }
            DeploymentContext::SystemdSystem => write!(f, "systemd-system"),
            DeploymentContext::InitD => write!(f, "init.d"),
            DeploymentContext::Unknown => write!(f, "Unknown"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CertGenState {
    pub common_name: String,
    pub organization: String,
    pub valid_days: u32,
    pub valid_days_str: String,
    pub generating: bool,
}

impl Default for CertGenState {
    fn default() -> Self {
        Self {
            common_name: "localhost".to_string(),
            organization: "My Organization".to_string(),
            valid_days: 365,
            valid_days_str: "365".to_string(),
            generating: false,
        }
    }
}

/// Log line from server output
#[derive(Debug, Clone)]
pub struct LogLine {
    pub timestamp: String,
    pub level: LogLevel,
    pub message: String,
    pub raw: String,
}

impl LogLine {
    pub fn parse(raw: &str) -> Self {
        // Try to parse: "2026-01-19 14:23:45 [INFO] Server listening..."
        let parts: Vec<&str> = raw.splitn(4, ' ').collect();

        let timestamp = if parts.len() >= 2 {
            format!("{} {}", parts[0], parts[1])
        } else {
            "??:??:??".to_string()
        };

        let level = if parts.len() >= 3 {
            match parts[2]
                .trim_matches(|c| c == '[' || c == ']')
                .to_uppercase()
                .as_str()
            {
                "TRACE" => LogLevel::Trace,
                "DEBUG" => LogLevel::Debug,
                "INFO" => LogLevel::Info,
                "WARN" | "WARNING" => LogLevel::Warn,
                "ERROR" => LogLevel::Error,
                _ => LogLevel::Info,
            }
        } else {
            LogLevel::Info
        };

        let message = parts.get(3).unwrap_or(&"").to_string();

        Self {
            timestamp,
            level,
            message,
            raw: raw.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogLevel::Trace => write!(f, "TRACE"),
            LogLevel::Debug => write!(f, "DEBUG"),
            LogLevel::Info => write!(f, "INFO"),
            LogLevel::Warn => write!(f, "WARN"),
            LogLevel::Error => write!(f, "ERROR"),
        }
    }
}

impl LogLevel {
    pub fn all() -> &'static [LogLevel] {
        &[
            LogLevel::Trace,
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
        ]
    }
}

#[derive(Debug, Clone)]
pub struct UserMessage {
    pub level: MessageLevel,
    pub text: String,
    pub timestamp: SystemTime,
}

#[derive(Debug, Clone, Copy)]
pub enum MessageLevel {
    Info,
    Warning,
    Error,
    Success,
}

/// Tracks unsaved-changes prompts: what the user was trying to do.
#[derive(Debug, Clone)]
pub enum PendingAction {
    CloseWindow,
    SwitchTab(Tab),
    LoadConfig(PathBuf),
}

#[cfg(test)]
mod file_state_tests {
    use super::*;
    use crate::gui::file_ops::LoadedFile;

    /// An unreadable file leaves the defaults on screen, keeps the reason and says so, and nothing
    /// points at the file's text, so no save can be built from it.
    #[test]
    fn an_unreadable_file_is_reported_and_kept() {
        let state = AppState::for_file(
            PathBuf::from("/nowhere/config.toml"),
            Err("it isn't a valid configuration: bad".to_string()),
        );
        assert!(state.load_error.is_some());
        assert!(state.file_text.is_none());
        assert!(
            state
                .messages
                .iter()
                .any(|m| matches!(m.level, MessageLevel::Error) && m.text.contains("Save is off"))
        );
    }

    /// Opening a file makes it the one being edited: its path, its text and its values.
    #[test]
    fn opening_a_file_switches_to_it() {
        let mut state = AppState::for_file(
            PathBuf::from("/first/config.toml"),
            Ok(LoadedFile {
                config: Config::default_config().unwrap_or_default(),
                text: None,
            }),
        );
        state.mark_dirty();
        let mut other = Config::default_config().unwrap_or_default();
        other.clipboard.rate_limit_ms = 777;
        state.adopt_file(
            PathBuf::from("/second/config.toml"),
            LoadedFile {
                config: other,
                text: Some("[clipboard]\nrate_limit_ms = 777\n".to_string()),
            },
        );
        assert_eq!(state.config_path, PathBuf::from("/second/config.toml"));
        assert_eq!(state.baseline.clipboard.rate_limit_ms, 777);
        assert_eq!(state.edit_strings.rate_limit, "777");
        assert!(!state.is_dirty);
    }
}

#[cfg(test)]
mod edit_field_tests {
    use super::*;

    /// The two field lists name the same fields in the same order, or following the config would
    /// write one field's value into another.
    #[test]
    fn the_field_lists_line_up() {
        let mut strings = EditStrings::default();
        let n = strings.numeric_fields().len();
        for (i, field) in strings.numeric_fields_mut().into_iter().enumerate() {
            *field = format!("v{i}");
        }
        let read: Vec<String> = strings
            .numeric_fields()
            .into_iter()
            .map(|(_, v)| v.clone())
            .collect();
        assert_eq!(read.len(), n);
        for (i, value) in read.iter().enumerate() {
            assert_eq!(value, &format!("v{i}"));
        }
    }

    #[test]
    fn a_typed_value_that_did_not_apply_is_found() {
        let config = Config::default_config().unwrap_or_default();
        let shown = EditStrings::from_config(&config);
        let mut typed = shown.clone();
        typed.rate_limit = "fast".to_string();
        typed.max_connections = format!("0{}", shown.max_connections);
        assert_eq!(
            typed.unapplied_fields(&shown),
            vec!["clipboard.rate_limit_ms"]
        );
    }

    /// A preset or slider changes the config: untouched fields follow it, a typed one doesn't.
    #[test]
    fn fields_follow_changes_they_did_not_make() {
        let mut config = Config::default_config().unwrap_or_default();
        let before = EditStrings::from_config(&config);
        let mut fields = before.clone();
        fields.h264_bitrate = "not a number".to_string();
        config.egfx.qp_max += 1;
        config.egfx.h264_bitrate += 1000;
        let after = EditStrings::from_config(&config);
        fields.follow_config(&before, &after);
        assert_eq!(fields.qp_max, after.qp_max);
        assert_eq!(fields.h264_bitrate, "not a number");
    }

    /// The defaults save on a first run: nothing in them is an error.
    #[test]
    fn the_defaults_have_no_validation_errors() {
        let config = Config::default_config().unwrap_or_default();
        let result = crate::gui::validation::validate_config(&config);
        let errors: Vec<String> = result
            .errors
            .iter()
            .map(|e| format!("{}: {}", e.field, e.message))
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
        let shown = EditStrings::from_config(&config);
        assert!(shown.unapplied_fields(&shown).is_empty());
    }

    #[test]
    fn sizes_show_in_their_unit_without_truncating() {
        assert_eq!(scaled_text(10.0 * MIB, MIB), "10");
        assert_eq!(scaled_text(1.5 * MIB, MIB), "1.50");
        assert_eq!(unscaled("5", MIB), Some(5.0 * MIB));
        assert_eq!(unscaled("-1", MIB), None);
        assert_eq!(scaled_text(64_000.0, 1000.0), "64");
    }
}

#[cfg(test)]
mod restart_notice_tests {
    use super::*;
    use crate::gui::file_ops::{LoadedFile, SavedFile};

    fn saved(config: &Config) -> SavedFile {
        SavedFile {
            path: PathBuf::from("/x/config.toml"),
            text: String::new(),
            config: config.clone(),
        }
    }

    /// A save while the server runs waits on a restart; one while it's stopped doesn't.
    #[test]
    fn a_save_while_the_server_runs_waits_on_a_restart() {
        let config = Config::default_config().unwrap_or_default();
        let mut state = AppState::for_file(
            PathBuf::from("/x/config.toml"),
            Ok(LoadedFile {
                config: config.clone(),
                text: None,
            }),
        );
        state.adopt_save(saved(&config));
        assert!(!state.pending_restart);
        state.server_status = ServerStatus::Running {
            connections: 0,
            uptime: Duration::ZERO,
            address: String::new(),
        };
        state.adopt_save(saved(&config));
        assert!(state.pending_restart);
    }
}
