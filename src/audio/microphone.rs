//! MS-RDPEAI (AUDIO_INPUT / microphone redirection) backend.
//!
//! Mirror image of RDPSND's `factory.rs`+`handler.rs` pair (audio
//! *output*): this is audio *input*, client microphone to a PipeWire
//! virtual source device other Linux applications can select as their
//! microphone.
//!
//! # Event Flow
//!
//! ```text
//! LamcoMicrophoneFactory
//!       │
//!       ├── set_sender(ServerEvent channel) ← called by RdpServer
//!       │
//!       └── build_backend() → LamcoMicrophoneHandler
//!                                    │
//!                     on_formats_negotiated (client accepted our PCM offer)
//!                                    │
//!                     AudioRoute::start_microphone: a lamco-pipewire
//!                     virtual source of its own, or the one held with
//!                     a handed PipeWire connection (route.rs)
//!                                    │
//!                     ServerEvent::Rdpeai(Open) → RdpServer → client
//!                                    │
//!                     on_audio_data (client's captured PCM) → virtual mic
//! ```
//!
//! Offers PCM only: [`RdpeaiServerBackend::on_audio_data`]'s own doc
//! confirms the crate never decodes compressed formats, so a single PCM
//! entry in [`LamcoMicrophoneHandler::supported_formats`] means zero decode
//! work is needed here — the wire bytes are already raw 16-bit samples.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use ironrdp_pdu::rdp::client_info::ClientInfoFlags;
use ironrdp_rdpeai::server::{NoopRdpeaiServerBackend, RdpeaiServerBackend, RdpeaiServerMessage};
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_server::{
    ConnectionHandler, ConnectionInfo, RdpeaiServerFactory, ServerEvent, ServerEventSender,
};
use lamco_pipewire::{AudioFormat as PwFormat, AudioSamples, PlaybackConfig};
use tokio::sync::mpsc::{self, error::TrySendError};
use tracing::{debug, error, info, warn};

use crate::{
    audio::route::{AudioRoute, MicrophoneFeed},
    config::AudioInputConfig,
};

/// Node description shown in mic pickers (`pavucontrol`, browser permission
/// prompts, etc.) for the virtual source this backend creates.
pub(crate) const MIC_NODE_LABEL: &str = "Lamco RDP Microphone";

/// Sample batches queued for the virtual source before frames are dropped.
pub(crate) const MIC_CHANNEL_SIZE: usize = 64;

/// The virtual source's format for 16-bit PCM at `sample_rate` and
/// `channels`, the only format offered.
fn pcm_playback_config(sample_rate: u32, channels: u32) -> PlaybackConfig {
    PlaybackConfig {
        sample_rate,
        channels,
        format: PwFormat::I16,
        buffer_frames: 1024,
    }
}

/// The microphone to hold with a handed PipeWire connection for `config`'s
/// recordings, or `None` when microphone redirection is off.
pub fn microphone_config(config: &AudioInputConfig) -> Option<PlaybackConfig> {
    config
        .enabled
        .then(|| pcm_playback_config(config.sample_rate, u32::from(config.channels)))
}

/// Whether the client of the current connection offered its microphone:
/// INFO_AUDIOCAPTURE in its Client Info PDU (MS-RDPBCGR 2.2.1.11.1.1).
///
/// The connection handler records it when the connection is set up
/// ([`ConnectionHandler::on_connection_info`]), before the session loop opens
/// AUDIO_INPUT, and the AUDIN handler reads it when the client answers the
/// formats offer. ironrdp-server builds that handler earlier, before the
/// client has sent its Client Info PDU, so it can't be told at construction.
/// Connections are served one at a time, so the cell holds the current one's.
#[derive(Clone, Debug)]
pub struct ClientCapture(Arc<AtomicU8>);

impl Default for ClientCapture {
    fn default() -> Self {
        Self(Arc::new(AtomicU8::new(Self::UNKNOWN)))
    }
}

impl ClientCapture {
    const UNKNOWN: u8 = 0;
    const OFFERED: u8 = 1;
    const WITHHELD: u8 = 2;

    /// Records a connection's Client Info flags.
    pub fn record(&self, flags: ClientInfoFlags) {
        let offered = flags.contains(ClientInfoFlags::AUDIO_CAPTURE);
        info!(offered, "Client's microphone offer (INFO_AUDIOCAPTURE)");
        let value = if offered {
            Self::OFFERED
        } else {
            Self::WITHHELD
        };
        self.0.store(value, Ordering::Release);
    }

    /// Whether the current client set no INFO_AUDIOCAPTURE. Nothing recorded
    /// (a server path with no connection handler) counts as offered, as
    /// before the flag was read.
    pub fn withheld(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::WITHHELD
    }
}

impl ConnectionHandler for ClientCapture {
    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        self.record(info.client_info_flags);
    }
}

pub struct LamcoMicrophoneHandler {
    config: AudioInputConfig,
    offered_format: AudioFormat,
    event_sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    route: AudioRoute,
    client_capture: ClientCapture,
    mic: Option<MicrophoneFeed>,
}

impl std::fmt::Debug for LamcoMicrophoneHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LamcoMicrophoneHandler")
            .field("sample_rate", &self.config.sample_rate)
            .field("channels", &self.config.channels)
            .field("route", &self.route)
            .field("client_withheld", &self.client_capture.withheld())
            .field("open", &self.mic.is_some())
            .finish()
    }
}

impl LamcoMicrophoneHandler {
    pub fn new(
        config: AudioInputConfig,
        event_sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    ) -> Self {
        let channels = u16::from(config.channels);
        let block_align = channels * 2; // 16-bit samples
        let avg_bytes_per_sec = config.sample_rate * u32::from(channels) * 2;

        let offered_format = AudioFormat {
            format: WaveFormat::PCM,
            n_channels: channels,
            n_samples_per_sec: config.sample_rate,
            n_avg_bytes_per_sec: avg_bytes_per_sec,
            n_block_align: block_align,
            bits_per_sample: 16,
            data: None,
        };

        info!(
            "Microphone backend created: sample_rate={}, channels={}",
            config.sample_rate, config.channels
        );

        Self {
            config,
            offered_format,
            event_sender,
            route: AudioRoute::Own,
            client_capture: ClientCapture::default(),
            mic: None,
        }
    }

    /// Create the virtual source over `route`.
    #[must_use]
    pub fn with_route(mut self, route: AudioRoute) -> Self {
        self.route = route;
        self
    }

    /// Ask the client to record only when `client_capture` says it offered
    /// its microphone.
    #[must_use]
    pub fn with_client_capture(mut self, client_capture: ClientCapture) -> Self {
        self.client_capture = client_capture;
        self
    }
}

impl RdpeaiServerBackend for LamcoMicrophoneHandler {
    fn supported_formats(&self) -> &[AudioFormat] {
        std::slice::from_ref(&self.offered_format)
    }

    fn on_formats_negotiated(&mut self, negotiated: &[AudioFormat]) {
        let Some(format) = negotiated.first() else {
            debug!("Client did not accept the offered microphone format; recording unavailable");
            return;
        };

        let Some(sender) = &self.event_sender else {
            warn!("No event sender available, cannot open microphone capture");
            return;
        };

        // A client that set no INFO_AUDIOCAPTURE hasn't offered its
        // microphone (MS-RDPBCGR 2.2.1.11.1.1), so it isn't asked to record.
        if self.client_capture.withheld() {
            info!(
                "The client didn't offer its microphone (no INFO_AUDIOCAPTURE); not asking it to record"
            );
            return;
        }

        // The client isn't asked to record when there's nowhere to put it.
        if let Some(reason) = self.route.unavailable() {
            warn!("No microphone for this client: {reason}");
            return;
        }

        let playback_config =
            pcm_playback_config(format.n_samples_per_sec, u32::from(format.n_channels));

        match self.route.start_microphone(
            playback_config,
            Some(MIC_NODE_LABEL.to_string()),
            MIC_CHANNEL_SIZE,
        ) {
            Ok(feed) => {
                info!("Virtual microphone source ready, requesting client to open capture");
                self.mic = Some(feed);
            }
            Err(error) => {
                error!(
                    error = format!("{error:#}"),
                    "No virtual microphone source for this client"
                );
                return;
            }
        }

        let frames_per_packet = format.n_samples_per_sec * self.config.frame_ms / 1000;
        let msg = ServerEvent::Rdpeai(RdpeaiServerMessage::Open {
            frames_per_packet,
            initial_format: 0,
            capture_format: format.clone(),
        });

        if let Err(error) = sender.send(msg) {
            error!(%error, "Failed to send AUDIO_INPUT open event");
        }
    }

    fn on_open_reply(&mut self, result: i32) {
        if result == 0 {
            info!("Client opened microphone capture");
        } else {
            warn!(
                result,
                "Client rejected microphone Open, dropping virtual source"
            );
            if let Some(mic) = self.mic.take() {
                mic.close();
            }
        }
    }

    fn on_audio_data(&mut self, _format: &AudioFormat, data: &[u8]) {
        let Some(mic) = &self.mic else {
            return;
        };
        // Nobody has signed in yet; don't feed the desktop's microphone.
        if !crate::login::gate().is_open() {
            return;
        }

        let samples: Vec<i16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();

        match mic.try_send(AudioSamples::I16(samples)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => warn!("Dropping microphone audio frame: queue full"),
            Err(TrySendError::Closed(_)) => {
                warn!("The virtual microphone source ended; dropping the client's recording");
                self.mic = None;
            }
        }
    }

    fn on_close(&mut self) {
        if let Some(mic) = self.mic.take() {
            mic.close();
        }
    }
}

pub struct LamcoMicrophoneFactory {
    config: AudioInputConfig,
    event_sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    route: AudioRoute,
    client_capture: ClientCapture,
}

impl std::fmt::Debug for LamcoMicrophoneFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LamcoMicrophoneFactory")
            .field("enabled", &self.config.enabled)
            .field("route", &self.route)
            .finish()
    }
}

impl LamcoMicrophoneFactory {
    pub fn new(config: AudioInputConfig) -> Self {
        info!(
            "Microphone factory created: enabled={}, sample_rate={}, channels={}",
            config.enabled, config.sample_rate, config.channels
        );
        Self {
            config,
            event_sender: None,
            route: AudioRoute::Own,
            client_capture: ClientCapture::default(),
        }
    }

    /// The handlers create their virtual sources over `route`.
    #[must_use]
    pub fn with_route(mut self, route: AudioRoute) -> Self {
        self.route = route;
        self
    }

    /// The handlers ask a client to record only when `client_capture` says
    /// it offered its microphone.
    #[must_use]
    pub fn with_client_capture(mut self, client_capture: ClientCapture) -> Self {
        self.client_capture = client_capture;
        self
    }
}

impl ServerEventSender for LamcoMicrophoneFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        self.event_sender = Some(sender);
    }
}

impl RdpeaiServerFactory for LamcoMicrophoneFactory {
    fn build_backend(&self) -> Box<dyn RdpeaiServerBackend> {
        if !self.config.enabled {
            debug!("Microphone redirection disabled, creating no-op backend");
            return Box::new(NoopRdpeaiServerBackend);
        }

        Box::new(
            LamcoMicrophoneHandler::new(self.config.clone(), self.event_sender.clone())
                .with_route(self.route.clone())
                .with_client_capture(self.client_capture.clone()),
        )
    }
}

/// The AUDIO_INPUT factory to register, or `None` when microphone
/// redirection is disabled. Registering it anyway opens the channel with an
/// empty format list, which clients reject as an error (FreeRDP: "bad
/// NumFormats 0"). `client_capture` must be recorded by the server's
/// connection handler; a client that withheld its microphone is offered the
/// formats as usual but never asked to record.
pub fn create_microphone_factory(
    config: &AudioInputConfig,
    client_capture: ClientCapture,
) -> Option<Box<dyn RdpeaiServerFactory>> {
    create_microphone_factory_on(config, AudioRoute::Own, client_capture)
}

/// [`create_microphone_factory`], with the virtual sources made over `route`.
pub fn create_microphone_factory_on(
    config: &AudioInputConfig,
    route: AudioRoute,
    client_capture: ClientCapture,
) -> Option<Box<dyn RdpeaiServerFactory>> {
    if !config.enabled {
        info!("Microphone redirection disabled, not offering AUDIO_INPUT");
        return None;
    }
    Some(Box::new(
        LamcoMicrophoneFactory::new(config.clone())
            .with_route(route)
            .with_client_capture(client_capture),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_config() -> AudioInputConfig {
        AudioInputConfig {
            enabled: true,
            sample_rate: 48000,
            channels: 1,
            frame_ms: 20,
        }
    }

    #[test]
    fn offered_format_is_pcm_16bit() {
        let handler = LamcoMicrophoneHandler::new(enabled_config(), None);
        let formats = handler.supported_formats();
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].format, WaveFormat::PCM);
        assert_eq!(formats[0].bits_per_sample, 16);
        assert_eq!(formats[0].n_samples_per_sec, 48000);
        assert_eq!(formats[0].n_channels, 1);
        assert_eq!(formats[0].n_block_align, 2);
        assert_eq!(formats[0].n_avg_bytes_per_sec, 96000);
    }

    #[test]
    fn a_held_microphone_takes_the_offered_format() {
        let held = microphone_config(&enabled_config()).expect("enabled");
        assert_eq!(held.sample_rate, 48000);
        assert_eq!(held.channels, 1);
        let disabled = AudioInputConfig {
            enabled: false,
            ..enabled_config()
        };
        assert!(microphone_config(&disabled).is_none());
    }

    #[test]
    fn disabled_factory_builds_noop_backend() {
        let config = AudioInputConfig {
            enabled: false,
            ..enabled_config()
        };
        let factory = LamcoMicrophoneFactory::new(config);
        let backend = factory.build_backend();
        assert!(backend.supported_formats().is_empty());
    }

    #[test]
    fn disabled_microphone_is_not_offered() {
        let config = AudioInputConfig {
            enabled: false,
            ..enabled_config()
        };
        assert!(create_microphone_factory(&config, ClientCapture::default()).is_none());
        assert!(create_microphone_factory(&enabled_config(), ClientCapture::default()).is_some());
    }

    #[test]
    fn pcm16_bytes_convert_to_signed_samples() {
        // Two frames of mono PCM16 LE: -1 and 1000.
        let bytes: Vec<u8> = [(-1i16), 1000i16]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let samples: Vec<i16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(samples, vec![-1, 1000]);
    }

    #[test]
    fn no_negotiated_formats_leaves_mic_unopened() {
        let mut handler = LamcoMicrophoneHandler::new(enabled_config(), None);
        handler.on_formats_negotiated(&[]);
        assert!(handler.mic.is_none());
    }

    #[test]
    fn client_capture_follows_each_connections_flags() {
        let capture = ClientCapture::default();
        assert!(!capture.withheld(), "nothing recorded counts as offered");

        let mut handler = capture.clone();
        let mut info = ConnectionInfo::new(0x409, ironrdp_pdu::gcc::KeyboardType(4), String::new());
        info.client_info_flags = ClientInfoFlags::NO_AUDIO_PLAYBACK;
        handler.on_connection_info(&info);
        assert!(capture.withheld());

        info.client_info_flags = ClientInfoFlags::AUDIO_CAPTURE;
        handler.on_connection_info(&info);
        assert!(!capture.withheld());
    }

    #[test]
    fn a_client_that_withheld_its_microphone_is_not_asked_to_record() {
        let (sender, mut events) = mpsc::unbounded_channel();
        let capture = ClientCapture::default();
        capture.record(ClientInfoFlags::empty());
        let mut handler = LamcoMicrophoneHandler::new(enabled_config(), Some(sender))
            .with_client_capture(capture);
        let offered = handler.supported_formats().to_vec();

        handler.on_formats_negotiated(&offered);

        assert!(handler.mic.is_none());
        assert!(events.try_recv().is_err(), "no Open was sent");
    }
}
