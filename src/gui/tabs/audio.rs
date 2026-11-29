//! Audio Configuration Tab
//!
//! RDPSND audio output settings (codec, sample rate, quality) and microphone
//! redirection (AUDIO_INPUT).

use iced::{
    Alignment, Element, Length,
    widget::{button, column, pick_list, row, text},
};

use crate::gui::{message::Message, state::AppState, theme, widgets, widgets::space};

/// Available audio codecs
const AUDIO_CODECS: &[&str] = &["auto", "opus", "pcm", "adpcm"];

/// Available sample rates
use crate::gui::validation::SAMPLE_RATES;

/// Available channel configurations
const CHANNELS: &[u8] = &[1, 2];

/// Available frame durations (ms)
const FRAME_DURATIONS: &[u32] = &[10, 20, 40, 60];

pub fn view_audio_tab(state: &AppState) -> Element<'_, Message> {
    column![
        // Section header
        widgets::section_header("Audio Configuration (RDPSND)"),
        space().height(20.0),
        // Enable audio toggle
        widgets::toggle_with_help(
            "Enable Audio Output",
            state.config.audio.enabled,
            "Stream desktop audio to RDP client",
            Message::AudioEnabledToggled,
        ),
        space().height(16.0),
        // Codec selection
        widgets::labeled_row_with_help(
            "Codec:",
            150.0,
            pick_list(
                AUDIO_CODECS.to_vec(),
                Some(state.config.audio.codec.as_str()),
                |s| Message::AudioCodecChanged(s.to_string()),
            )
            .width(Length::Fixed(150.0))
            .into(),
            "Audio compression format",
        ),
        space().height(4.0),
        widgets::info_box(
            "• auto: Client chooses best supported codec\n\
             • opus: High quality, low bandwidth (recommended)\n\
             • pcm: Uncompressed, highest quality\n\
             • adpcm: IMA ADPCM, for Windows clients without Opus (FreeRDP can't play it)"
        ),
        space().height(16.0),
        // Sample rate
        widgets::labeled_row_with_help(
            "Sample Rate:",
            150.0,
            row![
                pick_list(
                    SAMPLE_RATES.to_vec(),
                    Some(state.config.audio.sample_rate),
                    Message::AudioSampleRateChanged,
                )
                .width(Length::Fixed(100.0)),
                text(" Hz"),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .into(),
            "Audio sample rate (48000 Hz recommended)",
        ),
        space().height(16.0),
        // Channels
        widgets::labeled_row_with_help(
            "Channels:",
            150.0,
            pick_list(
                CHANNELS.to_vec(),
                Some(state.config.audio.channels),
                Message::AudioChannelsChanged,
            )
            .width(Length::Fixed(100.0))
            .into(),
            "1 = Mono, 2 = Stereo",
        ),
        space().height(16.0),
        // Frame duration
        widgets::labeled_row_with_help(
            "Frame Duration:",
            150.0,
            row![
                pick_list(
                    FRAME_DURATIONS.to_vec(),
                    Some(state.config.audio.frame_ms),
                    Message::AudioFrameMsChanged,
                )
                .width(Length::Fixed(80.0)),
                text(" ms"),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .into(),
            "Lower = less latency, higher overhead",
        ),
        space().height(16.0),
        // OPUS bitrate (only relevant when codec is opus or auto)
        widgets::labeled_row_with_help(
            "OPUS Bitrate:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.audio_opus_bitrate,
                    "64",
                    80.0,
                    Message::AudioOpusBitrateChanged,
                ),
                text(" kbps"),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .into(),
            "OPUS encoder bitrate (32-256 kbps typical)",
        ),
        space().height(20.0),
        // Info section
        widgets::info_box(
            "Audio is streamed from the Linux desktop to the RDP client via RDPSND.\n\
             PipeWire is required for audio capture.\n\n\
             Recommended settings for best experience:\n\
             • Codec: auto or opus\n\
             • Sample Rate: 48000 Hz\n\
             • Channels: 2 (stereo)\n\
             • Frame Duration: 20 ms"
        ),
        space().height(24.0),
        widgets::section_header("Microphone (AUDIO_INPUT)"),
        space().height(20.0),
        widgets::toggle_with_help(
            "Enable Microphone Redirection",
            state.config.audio_input.enabled,
            "Offer the client's microphone to the desktop; the client still decides whether to send it",
            Message::AudioInputEnabledToggled,
        ),
        space().height(4.0),
        widgets::info_box(
            "While a client records, its microphone is this desktop's default microphone, \
             so applications that use the default hear the remote user. Your own default \
             comes back when the recording stops, and a microphone you chose explicitly in \
             the sound settings stays the default."
        ),
        space().height(16.0),
        button(text(if state.expert_mode {
            "Hide Expert Settings"
        } else {
            "Show Expert Settings"
        }))
        .on_press(Message::ToggleExpertMode)
        .padding([8, 16])
        .style(theme::secondary_button_style),
        if state.expert_mode {
            view_microphone_expert_settings(state)
        } else {
            column![].into()
        },
    ]
    .spacing(4)
    .padding(20)
    .into()
}

fn view_microphone_expert_settings(state: &AppState) -> Element<'_, Message> {
    let mic = &state.config.audio_input;
    column![
        space().height(12.0),
        widgets::labeled_row_with_help(
            "Mic Sample Rate:",
            150.0,
            row![
                pick_list(
                    SAMPLE_RATES.to_vec(),
                    Some(mic.sample_rate),
                    Message::AudioInputSampleRateChanged,
                )
                .width(Length::Fixed(100.0)),
                text(" Hz"),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .into(),
            "Rate offered to the client",
        ),
        space().height(12.0),
        widgets::labeled_row_with_help(
            "Mic Channels:",
            150.0,
            pick_list(
                CHANNELS.to_vec(),
                Some(mic.channels),
                Message::AudioInputChannelsChanged,
            )
            .width(Length::Fixed(100.0))
            .into(),
            "1 = Mono (typical for a microphone), 2 = Stereo",
        ),
        space().height(12.0),
        widgets::labeled_row_with_help(
            "Mic Frame Duration:",
            150.0,
            row![
                pick_list(
                    FRAME_DURATIONS.to_vec(),
                    Some(mic.frame_ms),
                    Message::AudioInputFrameMsChanged,
                )
                .width(Length::Fixed(80.0)),
                text(" ms"),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .into(),
            "Packet length requested from the client",
        ),
    ]
    .into()
}
