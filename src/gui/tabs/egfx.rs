//! EGFX (Graphics Pipeline Extension) Configuration Tab
//!
//! H.264 encoding settings, AVC444 configuration, and quality parameters.

use iced::{
    Alignment, Element, Length,
    widget::{button, column, pick_list, row, slider, text},
};

use crate::gui::{
    message::{EgfxPreset, Message},
    state::AppState,
    theme, widgets,
    widgets::space,
};

const ZGFX_OPTIONS: &[&str] = &["never", "auto", "always"];
const CODEC_OPTIONS: &[&str] = &["auto", "avc420", "avc444"];
const CONTENT_MODE_OPTIONS: &[&str] = &["camera", "screen"];
const COLOR_MATRIX_OPTIONS: &[&str] = &["auto", "openh264", "bt709", "bt601", "srgb"];
const COLOR_RANGE_OPTIONS: &[&str] = &["auto", "limited", "full"];
const HW_QUALITY_PRESETS: &[&str] = &["speed", "balanced", "quality"];
const HW_BACKENDS: &[&str] = &["vulkan-video", "nvenc", "vaapi"];

pub fn view_egfx_tab(state: &AppState) -> Element<'_, Message> {
    let egfx = &state.config.egfx;

    column![
        // Section header
        widgets::section_header("EGFX (Graphics Pipeline) Configuration"),
        space().height(16.0),
        widgets::toggle_switch(
            "Enable EGFX Graphics Pipeline",
            egfx.enabled,
            Message::EgfxEnabledToggled,
        ),
        text("Off: clients get RemoteFX bitmaps, with no H.264")
            .size(11)
            .style(|_theme| text::Style {
                color: Some(theme::colors::TEXT_MUTED),
            }),
        space().height(16.0),
        // Quality presets
        text("Quality Presets:").size(14),
        space().height(8.0),
        row![
            button(text("Speed"))
                .on_press(Message::EgfxPresetSelected(EgfxPreset::Speed))
                .padding([8, 16])
                .style(theme::preset_button_style(
                    state.active_preset.as_deref() == Some("egfx_speed")
                )),
            button(text("Balanced"))
                .on_press(Message::EgfxPresetSelected(EgfxPreset::Balanced))
                .padding([8, 16])
                .style(theme::preset_button_style(
                    state.active_preset.as_deref() == Some("egfx_balanced")
                )),
            button(text("Quality"))
                .on_press(Message::EgfxPresetSelected(EgfxPreset::Quality))
                .padding([8, 16])
                .style(theme::preset_button_style(
                    state.active_preset.as_deref() == Some("egfx_quality")
                )),
        ]
        .spacing(8),
        space().height(20.0),
        // Basic Settings section
        widgets::subsection_header("Basic Settings"),
        space().height(12.0),
        widgets::labeled_row_with_help(
            "H.264 Bitrate:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.h264_bitrate,
                    "5000",
                    80.0,
                    Message::EgfxH264BitrateChanged,
                ),
                text(" kbps"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "Main stream bitrate (3000-15000 recommended)",
        ),
        space().height(12.0),
        widgets::labeled_row_with_help(
            "Codec:",
            150.0,
            pick_list(CODEC_OPTIONS.to_vec(), Some(egfx.codec.as_str()), |s| {
                Message::EgfxCodecChanged(s.to_string())
            },)
            .width(Length::Fixed(200.0))
            .into(),
            "Auto = best available | AVC420 = 4:2:0 | AVC444 = 4:4:4 (best quality)",
        ),
        space().height(12.0),
        widgets::labeled_row_with_help(
            "Content Mode:",
            150.0,
            pick_list(
                CONTENT_MODE_OPTIONS.to_vec(),
                Some(egfx.h264_content_mode.as_str()),
                |s| Message::EgfxH264ContentModeChanged(s.to_string()),
            )
            .width(Length::Fixed(200.0))
            .into(),
            "Camera = far fewer keyframes in AVC444 | Screen = text-tuned, a keyframe on every AVC444 switch (software encoder only)",
        ),
        // Cisco OpenH264 patent-license attribution, shown where the H.264 codec
        // is controlled. Software H.264 uses Cisco's separately installed binary.
        text(crate::third_party::OPENH264_ATTRIBUTION).size(11),
        space().height(12.0),
        widgets::labeled_row_with_help(
            "Periodic Keyframe:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.periodic_idr,
                    "5",
                    60.0,
                    Message::EgfxPeriodicIdrIntervalChanged,
                ),
                text(" seconds (0 = disabled)"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "Force IDR frame periodically (clears artifacts)",
        ),
        space().height(20.0),
        // Quality Control section
        widgets::subsection_header("Quality Control (QP)"),
        space().height(12.0),
        widgets::labeled_row(
            "QP Min:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.qp_min,
                    "10",
                    60.0,
                    Message::EgfxQpMinChanged,
                ),
                text(" (lower = better quality)"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(8.0),
        widgets::not_used_row(
            "QP Default:",
            150.0,
            widgets::number_input(
                &state.edit_strings.qp_default,
                "23",
                60.0,
                Message::EgfxQpDefaultChanged,
            ),
            "Not used by this version of the server. Encoding Adaptation's base QP sets the \
             starting quality.",
        ),
        space().height(8.0),
        widgets::labeled_row(
            "QP Max:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.qp_max,
                    "40",
                    60.0,
                    Message::EgfxQpMaxChanged,
                ),
                text(" (higher = lower quality)"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(8.0),
        widgets::info_box("Lower QP = better quality, higher bitrate. Range: 0-51."),
        space().height(20.0),
        // Expert mode toggle
        button(text(if state.egfx_expert_mode {
            "Hide Expert Settings"
        } else {
            "Show Expert Settings"
        }))
        .on_press(Message::EgfxToggleExpertMode)
        .padding([8, 16])
        .style(theme::secondary_button_style),
        if state.egfx_expert_mode {
            view_egfx_expert_settings(state)
        } else {
            column![].into()
        },
    ]
    .spacing(4)
    .padding(20)
    .into()
}

fn view_egfx_expert_settings(state: &AppState) -> Element<'_, Message> {
    let egfx = &state.config.egfx;

    column![
        space().height(20.0),
        // Advanced EGFX
        widgets::subsection_header("Advanced EGFX"),
        space().height(12.0),
        // Note: H.264 Level removed - OpenH264 auto-selects based on resolution,
        // and codec selection (avc420/avc444) is handled by the Codec dropdown
        widgets::labeled_row_with_help(
            "ZGFX Compression:",
            150.0,
            pick_list(
                ZGFX_OPTIONS.to_vec(),
                Some(egfx.zgfx_compression.as_str()),
                |s| Message::EgfxZgfxCompressionChanged(s.to_string()),
            )
            .width(Length::Fixed(120.0))
            .into(),
            "RDP8 bulk compression for EGFX PDUs (never/auto/always)",
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Max Frames in Flight:",
            150.0,
            widgets::number_input(
                &state.edit_strings.max_frames,
                "3",
                60.0,
                Message::EgfxMaxFramesInFlightChanged,
            ),
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Frame Ack Timeout:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.frame_ack_timeout,
                    "5000",
                    80.0,
                    Message::EgfxFrameAckTimeoutChanged,
                ),
                text(" ms"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "When the client hasn't acknowledged a frame for this long, the frames in flight are \
             dropped and a keyframe is sent, so a stalled decode can't freeze the session",
        ),
        space().height(20.0),
        // AVC444 Configuration
        widgets::subsection_header("AVC444 Configuration (4:4:4 Chroma)"),
        space().height(12.0),
        widgets::toggle_with_help(
            "Enable AVC444",
            egfx.avc444_enabled,
            "Superior text/UI rendering, requires modern client",
            Message::EgfxAvc444EnabledToggled,
        ),
        space().height(12.0),
        widgets::not_used_row(
            "Aux Bitrate Ratio:",
            150.0,
            row![
                slider(
                    10..=100,
                    (egfx.avc444_aux_bitrate_ratio * 100.0) as u32,
                    |v| { Message::EgfxAvc444AuxBitrateRatioChanged(v as f32 / 100.0) }
                )
                .width(Length::Fixed(150.0)),
                space().width(10.0),
                text(format!(
                    "{}%",
                    (egfx.avc444_aux_bitrate_ratio * 100.0).round() as u32
                )),
            ]
            .align_y(Alignment::Center)
            .into(),
            "Not used by this version of the server. One encoder serves both AVC444 streams.",
        ),
        space().height(12.0),
        widgets::labeled_row(
            "Color Matrix:",
            150.0,
            pick_list(
                COLOR_MATRIX_OPTIONS.to_vec(),
                Some(egfx.color_matrix.as_str()),
                |s| Message::EgfxColorMatrixChanged(s.to_string()),
            )
            .width(Length::Fixed(150.0))
            .into(),
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Color Range:",
            150.0,
            pick_list(
                COLOR_RANGE_OPTIONS.to_vec(),
                Some(egfx.color_range.as_str()),
                |s| Message::EgfxColorRangeChanged(s.to_string()),
            )
            .width(Length::Fixed(150.0))
            .into(),
        ),
        space().height(20.0),
        // AVC444 Aux Omission
        widgets::subsection_header("AVC444 Aux Omission (Bandwidth Optimization)"),
        space().height(12.0),
        widgets::toggle_with_help(
            "Enable Auxiliary Stream Omission",
            egfx.avc444_enable_aux_omission,
            "Skip aux when unchanged (FreeRDP-compatible, saves bandwidth)",
            Message::EgfxAvc444EnableAuxOmissionToggled,
        ),
        space().height(12.0),
        widgets::labeled_row(
            "Max Aux Interval:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.max_aux_interval,
                    "30",
                    60.0,
                    Message::EgfxAvc444MaxAuxIntervalChanged,
                ),
                text(" frames"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Aux Change Threshold:",
            150.0,
            row![
                widgets::float_slider(
                    egfx.avc444_aux_change_threshold,
                    Message::EgfxAvc444AuxChangeThresholdChanged,
                ),
                text(format!(
                    " ({}%)",
                    (egfx.avc444_aux_change_threshold * 100.0).round() as u32
                )),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(12.0),
        widgets::toggle_switch(
            "Force Aux IDR on Return",
            egfx.avc444_force_aux_idr_on_return,
            Message::EgfxAvc444ForceAuxIdrToggled,
        ),
        space().height(4.0),
        widgets::warning_box("Must be OFF for single encoder to allow Main P-frames (PRODUCTION)"),
        space().height(20.0),
        // Mixed codecs (lossless text beside H.264)
        widgets::subsection_header("Mixed Codecs (Lossless Text)"),
        space().height(12.0),
        widgets::toggle_with_help(
            "Send Lossless Tiles Beside H.264",
            egfx.multicodec.enabled,
            "Text and UI go lossless (ClearCodec), motion goes H.264; needs an EGFX 10.4+ client",
            Message::MulticodecEnabledToggled,
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Move to H.264 after:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.multicodec_h264_enter_ms,
                    "500",
                    80.0,
                    Message::MulticodecH264EnterMsChanged,
                ),
                text(" ms of changes"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Leave H.264 after:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.multicodec_h264_leave_ms,
                    "1000",
                    80.0,
                    Message::MulticodecH264LeaveMsChanged,
                ),
                text(" ms quiet"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Large change:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.multicodec_large_change_percent,
                    "25",
                    80.0,
                    Message::MulticodecLargeChangePercentChanged,
                ),
                text("% of tiles at once"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Lossless tile limit:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.multicodec_lossless_tile_max_bytes,
                    "6144",
                    80.0,
                    Message::MulticodecLosslessTileMaxBytesChanged,
                ),
                text(" bytes per 64x64 tile"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Lossless refresh:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.multicodec_refresh_kbps,
                    "2000",
                    80.0,
                    Message::MulticodecRefreshKbpsChanged,
                ),
                text(" kbps"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(8.0),
        widgets::labeled_row(
            "Settle before refresh:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.multicodec_settle_ms,
                    "200",
                    80.0,
                    Message::MulticodecSettleMsChanged,
                ),
                text(" ms (at least 2 round trips)"),
            ]
            .align_y(Alignment::Center)
            .into(),
        ),
        space().height(20.0),
        // Adaptive Bitrate (network-aware encoding adaptation)
        widgets::subsection_header("Adaptive Bitrate (Network-Aware)"),
        space().height(12.0),
        widgets::toggle_with_help(
            "Enable Adaptive QP + Bitrate",
            egfx.encoding_adaptation.enabled,
            "Adjusts QP and bitrate from client queue depth, RTT, and bandwidth",
            Message::EncodingAdaptationEnabledToggled,
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Adaptive Base QP:",
            150.0,
            widgets::number_input(
                &state.edit_strings.encoding_adaptation_base_qp,
                "22",
                60.0,
                Message::EncodingAdaptationBaseQpChanged,
            ),
            "QP while the client keeps up; the floor rises above it in steps of 4 when it falls behind",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Adaptive Min QP:",
            150.0,
            widgets::number_input(
                &state.edit_strings.encoding_adaptation_min_qp,
                "18",
                60.0,
                Message::EncodingAdaptationMinQpChanged,
            ),
            "Lowest QP adaptation may use (best quality)",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Adaptive Max QP:",
            150.0,
            widgets::number_input(
                &state.edit_strings.encoding_adaptation_max_qp,
                "42",
                60.0,
                Message::EncodingAdaptationMaxQpChanged,
            ),
            "Highest QP adaptation may use (lowest quality)",
        ),
        space().height(12.0),
        widgets::labeled_row_with_help(
            "Min Bitrate:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.encoding_adaptation_min_bitrate,
                    "1000",
                    80.0,
                    Message::EncodingAdaptationMinBitrateChanged,
                ),
                text(" kbps"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "Floor for adaptation under poor network conditions",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Max Bitrate:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.encoding_adaptation_max_bitrate,
                    "10000",
                    80.0,
                    Message::EncodingAdaptationMaxBitrateChanged,
                ),
                text(" kbps"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "Ceiling for adaptation when network is healthy",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Bandwidth Sample Window:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.encoding_adaptation_bandwidth_window,
                    "8",
                    60.0,
                    Message::EncodingAdaptationBandwidthWindowChanged,
                ),
                text(" windows"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "Measurement windows kept for the bandwidth ceiling (higher = more stable, slower to detect a real drop)",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Congestion Signal:",
            150.0,
            pick_list(
                crate::performance::CongestionSignal::CONFIG_VALUES.to_vec(),
                Some(egfx.encoding_adaptation.congestion_signal.as_str()),
                |s| Message::EncodingAdaptationCongestionSignalChanged(s.to_string()),
            )
            .width(Length::Fixed(200.0))
            .into(),
            "rtt = cut bitrate when round trip stays high | client-bandwidth = only the client's bandwidth estimate caps it",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Congestion Persistence:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.encoding_adaptation_congestion_persistence,
                    "3",
                    60.0,
                    Message::EncodingAdaptationCongestionPersistenceChanged,
                ),
                text(" evaluations"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "How many evaluations in a row the round trip must stay high before the bitrate is cut (rtt signal)",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Congestion RTT Floor:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.encoding_adaptation_congestion_rtt_floor,
                    "20",
                    60.0,
                    Message::EncodingAdaptationCongestionRttFloorChanged,
                ),
                text(" ms"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "Round trips below this never count as congestion",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Bandwidth Min Samples:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.encoding_adaptation_bandwidth_min_samples,
                    "4",
                    60.0,
                    Message::EncodingAdaptationBandwidthMinSamplesChanged,
                ),
                text(" windows"),
            ]
            .align_y(Alignment::Center)
            .into(),
            "Measurement windows needed before the client's bandwidth estimate is used at all",
        ),
        space().height(20.0),
        // Hardware Encoding section
        widgets::collapsible_header(
            "Hardware Encoding",
            state.hardware_encoding_expanded,
            Message::HardwareEncodingToggleExpanded,
        ),
        if state.hardware_encoding_expanded {
            view_hardware_encoding_config(state)
        } else {
            column![].into()
        },
    ]
    .into()
}

/// Hardware encoding configuration view
fn view_hardware_encoding_config(state: &AppState) -> Element<'_, Message> {
    let hw = &state.config.hardware_encoding;

    // "auto" first, then the render nodes the GPU scan found, then whatever
    // the config already names so a hand-set path still shows as selected.
    let mut vaapi_devices = vec![crate::config::types::VAAPI_DEVICE_AUTO.to_string()];
    for device in state
        .detected_gpus
        .iter()
        .filter_map(|gpu| gpu.vaapi_device.as_ref())
    {
        let device = device.display().to_string();
        if !vaapi_devices.contains(&device) {
            vaapi_devices.push(device);
        }
    }
    if !vaapi_devices.contains(&state.edit_strings.vaapi_device) {
        vaapi_devices.push(state.edit_strings.vaapi_device.clone());
    }

    column![
        space().height(8.0),
        text("Uses the VA-API GPU H.264 encoder for AVC444 when enabled; falls back to software OpenH264 if unavailable. Takes effect on the next connection.")
            .size(12)
            .style(|_theme| text::Style {
                color: Some(theme::colors::TEXT_MUTED),
            }),
        space().height(12.0),
        widgets::toggle_with_help(
            "Enable Hardware Acceleration",
            hw.enabled,
            "Needs a build with a hardware encoder (VA-API, NVENC or Vulkan Video) and a driver with \
             H.264 encode (Fedora: mesa-va-drivers-freeworld)",
            Message::HardwareEncodingEnabledToggled,
        ),
        space().height(12.0),
        // Display detected GPUs
        if !state.detected_gpus.is_empty() {
            let gpu_text: Vec<_> = state
                .detected_gpus
                .iter()
                .map(|gpu| {
                    format!(
                        "{} {} ({})",
                        gpu.vendor,
                        gpu.model,
                        gpu.driver
                    )
                })
                .collect();
            Element::from(column![
                text("Detected GPUs:").size(13),
                text(gpu_text.join("\n")).size(12),
                space().height(12.0),
            ])
        } else {
            Element::from(space().height(0.0))
        },
        widgets::labeled_row_with_help(
            "VA-API Device:",
            150.0,
            pick_list(
                vaapi_devices,
                Some(state.edit_strings.vaapi_device.clone()),
                Message::HardwareEncodingVaapiDeviceChanged,
            )
            .width(Length::Fixed(200.0))
            .into(),
            "auto uses the render node the server finds with H.264 encode at startup",
        ),
        space().height(12.0),
        widgets::toggle_with_help(
            "Fallback to Software",
            hw.fallback_to_software,
            "When the hardware encoder can't start, encode with OpenH264 instead; off sends no H.264 \
             then",
            Message::HardwareEncodingFallbackToSoftwareToggled,
        ),
        space().height(12.0),
        view_backend_priority(&hw.backend_priority),
        space().height(12.0),
        widgets::labeled_row_with_help(
            "Quality Preset:",
            150.0,
            pick_list(
                HW_QUALITY_PRESETS.to_vec(),
                Some(hw.quality_preset.as_str()),
                |s| Message::HardwareEncodingQualityPresetChanged(s.to_string()),
            )
            .width(Length::Fixed(150.0))
            .into(),
            "The hardware encoder's quality level (VA-API and NVENC), set when the encoder starts",
        ),
    ]
    .padding([0, 16])
    .into()
}

/// Hardware backends in the order they are tried; the first that opens wins.
fn view_backend_priority(backends: &[String]) -> Element<'_, Message> {
    let mut list = column![text("Backend Order (first available wins):").size(13)].spacing(4);
    for (index, backend) in backends.iter().enumerate() {
        let up = button(text("↑"))
            .padding([2, 8])
            .style(theme::secondary_button_style);
        list = list.push(
            row![
                text(format!("{}. {backend}", index + 1)).width(Length::Fixed(160.0)),
                if index > 0 {
                    up.on_press(Message::HardwareEncodingBackendMovedUp(index))
                } else {
                    up
                },
                button(text("✕"))
                    .padding([2, 8])
                    .style(theme::secondary_button_style)
                    .on_press(Message::HardwareEncodingBackendRemoved(index)),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        );
    }
    let missing: Vec<String> = HW_BACKENDS
        .iter()
        .filter(|b| !backends.iter().any(|have| have == *b))
        .map(|b| (*b).to_string())
        .collect();
    if !missing.is_empty() {
        list = list.push(
            pick_list(
                missing,
                None::<String>,
                Message::HardwareEncodingBackendAdded,
            )
            .placeholder("Add backend")
            .width(Length::Fixed(160.0)),
        );
    }
    if backends.is_empty() {
        list = list.push(
            text("Empty list: automatic, the encoder of the GPU vendor found is tried first (NVIDIA nvenc, Intel vaapi, AMD vulkan-video)")
                .size(12)
                .style(|_theme| text::Style {
                    color: Some(theme::colors::TEXT_MUTED),
                }),
        );
    }
    list.into()
}
