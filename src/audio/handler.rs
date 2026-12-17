//! RDPSND Server Handler Implementation
//!
//! This module implements the `RdpsndServerHandler` trait from IronRDP,
//! providing the bridge between PipeWire audio capture and RDP audio streaming.
//!
//! # Handler Lifecycle
//!
//! 1. `get_formats()` - Server advertises supported audio formats to client
//! 2. Client responds with its supported formats
//! 3. `start()` - Handler selects best matching format and starts capture
//! 4. Audio frames sent via `ServerEvent::RdpsndWithValidity` → server calls `rdpsnd.wave()`
//! 5. `stop()` - Handler stops capture on session end
//!
//! # Event Flow
//!
//! Audio data flows through the server event channel:
//! ```text
//! PipeWire capture → encode → ServerEvent::RdpsndWithValidity → RdpServer → client
//! ```

use std::{ops::ControlFlow, sync::Arc};

use ironrdp_rdpsnd::{
    pdu::{AudioFormat, WaveFormat},
    server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage},
};
use ironrdp_server::ServerEvent;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc, oneshot};
use tracing::{debug, error, info, warn};

use crate::{
    audio::{
        capture::{AudioCaptureHandle, AudioFormat as CaptureFormat, CaptureConfig},
        catch_up::{CatchUp, Kept, LeaveOut, PlayoutQueue},
        codecs::{
            AudioEncoder, OpusEncoderConfig,
            adpcm::{SAMPLES_PER_BLOCK, block_align as adpcm_block_align_for},
        },
        route::AudioRoute,
    },
    config::AudioConfig,
};

/// The most audio the server may hold before writing it to the client. The server's event channel
/// has no limit, so without this, waves pile up in memory for a session that stopped taking events.
const UNSENT_AUDIO_MAX_MS: u32 = 2000;

#[derive(Debug, Clone)]
struct FormatSpec {
    format_tag: WaveFormat,
    channels: u16,
    sample_rate: u32,
    avg_bytes_per_sec: u32,
    block_align: u16,
    bits_per_sample: u16,
    extra_data: Option<Vec<u8>>,
}

impl FormatSpec {
    fn to_audio_format(&self) -> AudioFormat {
        AudioFormat {
            format: self.format_tag,
            n_channels: self.channels,
            n_samples_per_sec: self.sample_rate,
            n_avg_bytes_per_sec: self.avg_bytes_per_sec,
            n_block_align: self.block_align,
            bits_per_sample: self.bits_per_sample,
            data: self.extra_data.clone(),
        }
    }
}

pub struct PipeWireAudioHandler {
    audio_config: AudioConfig,
    formats: Vec<AudioFormat>,
    selected_format: Option<AudioFormat>,
    encoder: Option<AudioEncoder>,
    event_sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    node_id: Option<u32>,
    route: AudioRoute,
    active: bool,
    capture_stop: Option<oneshot::Sender<()>>,
    pump: Option<tokio::task::JoinHandle<()>>,
    /// Limits unsent audio waves; closing it makes the server drop this capture's queued waves.
    unsent: Option<Arc<Semaphore>>,
    /// The client's play-out queue, and the audio the pump is to leave out to shorten it.
    catch_up: Option<(PlayoutQueue, LeaveOut)>,
}

impl std::fmt::Debug for PipeWireAudioHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeWireAudioHandler")
            .field("formats", &self.formats.len())
            .field("selected_format", &self.selected_format)
            .field("has_event_sender", &self.event_sender.is_some())
            .field("node_id", &self.node_id)
            .field("route", &self.route)
            .field("active", &self.active)
            .finish()
    }
}

impl PipeWireAudioHandler {
    pub fn new(
        audio_config: AudioConfig,
        event_sender: Option<mpsc::UnboundedSender<ServerEvent>>,
        node_id: Option<u32>,
    ) -> Self {
        let sample_rate = audio_config.sample_rate;
        let channels = audio_config.channels as u16;
        let block_align = channels * 2; // 16-bit samples
        let pcm_bytes_per_sec = sample_rate * channels as u32 * 2;

        let opus_bytes_per_sec = audio_config.opus_bitrate / 8;

        // Ordered by preference: preferred codec first, then fallbacks
        let mut format_specs = vec![];

        if audio_config.codec == "opus" || audio_config.codec == "auto" {
            format_specs.push(FormatSpec {
                format_tag: WaveFormat::OPUS,
                channels,
                sample_rate,
                avg_bytes_per_sec: opus_bytes_per_sec,
                block_align,
                bits_per_sample: 16,
                extra_data: None,
            });
        }

        // Ahead of PCM: clients without Opus (mstsc) take the first entry they
        // support, and uncompressed 44.1 kHz stereo costs about 1.4 Mbit/s against
        // roughly a quarter of that for IMA ADPCM.
        if audio_config.codec == "adpcm" || audio_config.codec == "auto" {
            let adpcm_block_align = adpcm_block_align_for(channels as usize, SAMPLES_PER_BLOCK);
            format_specs.push(FormatSpec {
                format_tag: WaveFormat::DVI_ADPCM,
                channels,
                sample_rate: 44100,
                avg_bytes_per_sec: (44100 * adpcm_block_align / SAMPLES_PER_BLOCK) as u32,
                block_align: adpcm_block_align as u16,
                bits_per_sample: 4,
                extra_data: Some(ima_adpcm_extra_data()),
            });
        }

        if audio_config.codec == "pcm" || audio_config.codec == "auto" {
            // Advertise 44.1 kHz PCM first. It is the native rate of Windows
            // audio endpoints, so mstsc plays it directly. Offering the 48 kHz
            // capture rate first made mstsc select 48 kHz and then feed it to a
            // 44.1 kHz endpoint without resampling: pitch dropped ~1.5 semitones
            // (voices sounded deeper) and audio fell behind video ~5 s per minute
            // (48000/44100 = 1.088). start() drives PipeWire capture at whatever
            // rate is negotiated, so selecting 44.1 kHz resamples end to end.
            let pcm_44100_bytes_per_sec = 44100 * channels as u32 * 2;
            format_specs.push(FormatSpec {
                format_tag: WaveFormat::PCM,
                channels,
                sample_rate: 44100,
                avg_bytes_per_sec: pcm_44100_bytes_per_sec,
                block_align,
                bits_per_sample: 16,
                extra_data: None,
            });

            // Also offer the configured capture rate (e.g. 48 kHz) as a secondary
            // option for clients that resample correctly, but only when it differs.
            if sample_rate != 44100 {
                format_specs.push(FormatSpec {
                    format_tag: WaveFormat::PCM,
                    channels,
                    sample_rate,
                    avg_bytes_per_sec: pcm_bytes_per_sec,
                    block_align,
                    bits_per_sample: 16,
                    extra_data: None,
                });
            }
        }

        if audio_config.codec == "auto" {
            format_specs.push(FormatSpec {
                format_tag: WaveFormat::MULAW,
                channels: 1,
                sample_rate: 8000,
                avg_bytes_per_sec: 8000,
                block_align: 1,
                bits_per_sample: 8,
                extra_data: None,
            });
            format_specs.push(FormatSpec {
                format_tag: WaveFormat::ALAW,
                channels: 1,
                sample_rate: 8000,
                avg_bytes_per_sec: 8000,
                block_align: 1,
                bits_per_sample: 8,
                extra_data: None,
            });
        }

        let formats: Vec<AudioFormat> = format_specs
            .iter()
            .map(FormatSpec::to_audio_format)
            .collect();

        info!(
            "PipeWire audio handler: codec={}, sample_rate={}, channels={}, formats={}, node_id={:?}",
            audio_config.codec,
            sample_rate,
            channels,
            formats.len(),
            node_id
        );

        Self {
            audio_config,
            formats,
            selected_format: None,
            encoder: None,
            event_sender,
            node_id,
            route: AudioRoute::Own,
            active: false,
            capture_stop: None,
            pump: None,
            unsent: None,
            catch_up: None,
        }
    }

    /// Capture over `route` instead of a connection of the handler's own.
    #[must_use]
    pub fn with_route(mut self, route: AudioRoute) -> Self {
        self.route = route;
        self
    }

    pub fn can_send_audio(&self) -> bool {
        self.event_sender.is_some() && self.active
    }

    pub fn encoder(&mut self) -> Option<&mut AudioEncoder> {
        self.encoder.as_mut()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn node_id(&self) -> Option<u32> {
        self.node_id
    }

    fn create_encoder(&self, format: &AudioFormat) -> Option<AudioEncoder> {
        match format.format {
            WaveFormat::OPUS => {
                let frame_size =
                    (format.n_samples_per_sec * self.audio_config.frame_ms / 1000) as usize;
                let config = OpusEncoderConfig {
                    sample_rate: format.n_samples_per_sec,
                    channels: format.n_channels as usize,
                    bitrate: self.audio_config.opus_bitrate,
                    frame_size,
                    ..Default::default()
                };
                debug!(
                    "Creating OPUS encoder: sample_rate={}, channels={}, bitrate={}, frame_size={} ({}ms)",
                    config.sample_rate,
                    config.channels,
                    config.bitrate,
                    config.frame_size,
                    self.audio_config.frame_ms
                );
                match AudioEncoder::opus_with_config(config) {
                    Ok(enc) => Some(enc),
                    Err(e) => {
                        error!("Failed to create OPUS encoder: {}", e);
                        None
                    }
                }
            }
            WaveFormat::PCM => Some(AudioEncoder::pcm(
                format.n_channels as usize,
                format.n_samples_per_sec,
                format.bits_per_sample,
            )),
            WaveFormat::DVI_ADPCM => Some(AudioEncoder::adpcm(
                format.n_channels as usize,
                SAMPLES_PER_BLOCK,
            )),
            WaveFormat::MULAW => Some(AudioEncoder::g711_mulaw()),
            WaveFormat::ALAW => Some(AudioEncoder::g711_alaw()),
            _ => {
                warn!("Unsupported format tag: {:?}", format.format);
                None
            }
        }
    }
}

impl RdpsndServerHandler for PipeWireAudioHandler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(
        &mut self,
        common: &'a [NegotiatedFormat],
    ) -> Option<&'a NegotiatedFormat> {
        // `common` is already the intersection of get_formats() and what the
        // client accepted, in our get_formats() preference order (the crate
        // computes this via exact field equality -- see ironrdp-rdpsnd's
        // audio_format_eq). This replaces the old client-side manual iteration
        // + formats_compatible fuzzy-match (which specially tolerated any
        // client-advertised rate/channels for OPUS): the new crate-owned
        // negotiation has no such leniency, since the encoder is always built
        // from our own advertised parameters regardless of what the client
        // echoes back, and a compliant client echoes an offered entry
        // verbatim rather than inventing new rate/channel combinations.
        if common.is_empty() {
            warn!("No compatible audio format found with client");
        }
        common.first()
    }

    fn start(&mut self, format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        let audio_format = format.format();
        info!(
            "Selected audio format: {:?} ({}Hz, {} channels)",
            audio_format.format, audio_format.n_samples_per_sec, audio_format.n_channels
        );

        let encoder = match self.create_encoder(audio_format) {
            Some(encoder) => encoder,
            // create_encoder already logs the specific failure (unsupported
            // format tag, or the underlying codec constructor's error).
            None => {
                return Err(Box::new(std::io::Error::other(
                    "audio encoder creation failed, see prior log for detail",
                )));
            }
        };
        debug!("Audio encoder created: {}", encoder.name());
        self.selected_format = Some(audio_format.clone());
        self.active = true;

        let Some(sender) = self.event_sender.clone() else {
            // Format is selected so negotiation completes, but with no channel
            // back to the server there is nowhere to deliver captured audio, so
            // capture does not start.
            warn!("No event sender available; audio capture not started");
            return Ok(());
        };

        // Negotiation completes either way; this client hears nothing, and
        // the log says why, once for the client.
        if let Some(reason) = self.route.unavailable() {
            warn!("No audio for this client: {reason}");
            return Ok(());
        }

        let sample_rate = audio_format.n_samples_per_sec;
        let channels = u32::from(audio_format.n_channels.max(1));
        let frame_ms = self.audio_config.frame_ms.max(1);
        // Interleaved sample count for one RDP wave frame. Opus requires exactly
        // this many per encode; PCM/G711/ADPCM tolerate it. The pump timestamps
        // each wave from wall-clock elapsed rather than counting frames.
        let frame_len = ((sample_rate * frame_ms / 1000) * channels).max(channels) as usize;

        let capture_config = CaptureConfig {
            sample_rate,
            channels,
            format: CaptureFormat::I16,
            buffer_frames: 1024,
        };

        // node_id is left as configured (currently None): lamco-pipewire sets
        // stream.capture.sink=true, so a null target binds the default sink's
        // monitor — the desktop audio output the client wants to hear. A
        // handed route records the session's own sink.
        let handle = match self
            .route
            .start_capture(capture_config.clone(), self.node_id, 16)
        {
            Ok(handle) => handle,
            Err(e) => {
                if super::route::is_unreachable(&e) {
                    warn!(
                        "No audio for this client: can't reach PipeWire: {e:#}.{}",
                        super::route::snap_pipewire_hint()
                    );
                } else {
                    error!("Failed to start audio capture: {e:#}");
                }
                return Err(Box::new(std::io::Error::other(
                    "audio capture start failed",
                )));
            }
        };
        // A capture of the default sink that ends before delivering anything
        // found no sink; the pump then records a sink the server makes.
        let own_sink_fallback = (matches!(self.route, AudioRoute::Own) && self.node_id.is_none())
            .then(|| (self.route.clone(), capture_config));

        let leave_out = LeaveOut::new(frame_ms);
        self.catch_up = Some((PlayoutQueue::new(frame_ms), leave_out.clone()));

        let unsent_waves = (UNSENT_AUDIO_MAX_MS / frame_ms).max(1) as usize;
        let unsent = Arc::new(Semaphore::new(unsent_waves));
        if let Some(previous) = self.unsent.replace(Arc::clone(&unsent)) {
            previous.close();
        }

        let (stop_tx, stop_rx) = oneshot::channel();
        let pump = tokio::spawn(audio_pump(
            handle,
            stop_rx,
            encoder,
            sender,
            frame_len,
            own_sink_fallback,
            leave_out,
            unsent,
        ));
        self.capture_stop = Some(stop_tx);
        self.pump = Some(pump);

        info!("Audio capture started: {sample_rate}Hz, {channels}ch, {frame_ms}ms frames");
        Ok(())
    }

    fn wave_confirm(&mut self, block_no: u8, timestamp: u16) {
        let Some((queue, leave_out)) = &mut self.catch_up else {
            return;
        };
        match queue.wave_confirm(block_no, timestamp, std::time::Instant::now()) {
            Some(CatchUp::LeaveOut {
                behind_ms,
                leave_out_ms,
            }) => {
                info!(
                    "The client plays sound {behind_ms} ms behind the picture; leaving out \
                     {leave_out_ms} ms of audio to catch up"
                );
                leave_out.add(leave_out_ms);
            }
            Some(CatchUp::StopTrying {
                behind_ms,
                why: Kept::Rebuilt,
            }) => {
                warn!(
                    "The client plays sound {behind_ms} ms behind the picture again, having built \
                     its queue back up after three catch-ups in five minutes, so it keeps that \
                     much on purpose; leaving it as it is for this session"
                );
            }
            Some(CatchUp::StopTrying {
                behind_ms,
                why: Kept::Unanswered,
            }) => {
                warn!(
                    "The client still plays sound {behind_ms} ms behind the picture after six \
                     catch-ups in a row, so leaving audio out doesn't shorten its queue; leaving \
                     it as it is for this session"
                );
            }
            None => {}
        }
    }

    fn stop(&mut self) {
        if !self.active {
            // Never started (e.g. connection dropped before TrainingConfirm),
            // nothing to tear down
            return;
        }
        info!("Audio handler stopping");
        // Signal the pump; it flips the capture stop flag and exits on its own.
        // Detach rather than abort so the PipeWire thread is always told to stop
        // even if the pump is mid-encode when the client goes away.
        if let Some(stop_tx) = self.capture_stop.take() {
            let _ = stop_tx.send(());
        }
        if let Some(unsent) = self.unsent.take() {
            unsent.close();
        }
        self.pump.take();
        self.catch_up = None;
        self.active = false;
        self.selected_format = None;
        self.encoder = None;
    }
}

/// A capture of the server's own sink to go on with, once, when the capture
/// that just ended delivered nothing.
fn own_sink_capture(
    fallback: &mut Option<(AudioRoute, CaptureConfig)>,
    delivered: bool,
) -> Option<AudioCaptureHandle> {
    let (route, config) = fallback.take().filter(|_| !delivered)?;
    route
        .capture_own_sink(config, 16)
        .inspect_err(|e| {
            warn!("No audio for this client: the host has no sink, and making one failed: {e:#}");
        })
        .ok()
}

/// Send (`Some(permit)`), drop (`None`), or stop (`Break`); drops last until half are free.
fn wave_permit(
    unsent: &Arc<Semaphore>,
    permits: usize,
    dropped: &mut Option<u64>,
) -> ControlFlow<(), Option<OwnedSemaphorePermit>> {
    if unsent.is_closed() {
        return ControlFlow::Break(());
    }
    if let Some(count) = dropped {
        if unsent.available_permits() < permits.div_ceil(2) {
            *count += 1;
            return ControlFlow::Continue(None);
        }
        info!("The server took the waiting audio; resuming audio after dropping {count} waves");
        *dropped = None;
    }
    match Arc::clone(unsent).try_acquire_owned() {
        Ok(permit) => ControlFlow::Continue(Some(permit)),
        Err(TryAcquireError::Closed) => ControlFlow::Break(()),
        Err(TryAcquireError::NoPermits) => {
            if dropped.is_none() {
                warn!(
                    "{permits} waves of audio are waiting to be written to the client; dropping \
                     new audio until the server takes them"
                );
            }
            *dropped.get_or_insert(0) += 1;
            ControlFlow::Continue(None)
        }
    }
}

/// Drains captured PCM into `frame_len`-sample chunks, encodes each, and hands
/// the result to the server event loop as an RDPSND wave. Runs until the client
/// stops audio (`stop_rx`), the capture stream ends, or the event channel closes.
///
/// With `own_sink_fallback`, a capture that ends before delivering anything is
/// replaced, once, by a capture of the server's own sink. Waves `leave_out` asks for
/// are encoded and dropped, so the client's queue shortens by that much. Each wave
/// holds a permit from `unsent` until the server writes or discards it; `wave_permit`
/// says when waves are dropped instead, and a closed `unsent` stops the pump.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate value the spawned pump task owns"
)]
async fn audio_pump(
    mut handle: AudioCaptureHandle,
    mut stop_rx: oneshot::Receiver<()>,
    mut encoder: AudioEncoder,
    sender: mpsc::UnboundedSender<ServerEvent>,
    frame_len: usize,
    mut own_sink_fallback: Option<(AudioRoute, CaptureConfig)>,
    leave_out: LeaveOut,
    unsent: Arc<Semaphore>,
) {
    let start = std::time::Instant::now();
    let mut pending: Vec<i16> = Vec::with_capacity(frame_len * 4);
    let mut delivered = false;
    let mut dropped: Option<u64> = None;
    let permits = unsent.available_permits();

    loop {
        tokio::select! {
            biased;
            _ = &mut stop_rx => break,
            samples = handle.receiver.recv() => {
                let Some(samples) = samples else {
                    let Some(own) = own_sink_capture(&mut own_sink_fallback, delivered) else {
                        break;
                    };
                    handle = own;
                    continue;
                };
                delivered = true;
                pending.extend_from_slice(&samples.to_i16());

                while pending.len() >= frame_len {
                    let frame: Vec<i16> = pending.drain(..frame_len).collect();
                    match encoder.encode_i16(&frame) {
                        Ok(data) if !data.is_empty() => {
                            // Timestamp each wave from wall-clock elapsed, not a
                            // per-frame accumulator. The accumulator drifts behind
                            // real time whenever capture or encode can't keep pace,
                            // and the RDPSND server then drops the lagging waves as
                            // stale (audible dropouts).
                            let timestamp = start.elapsed().as_millis() as u32;
                            // Desktop audio is not played to a client before
                            // login.
                            if !crate::login::gate().is_open() {
                                continue;
                            }
                            // Encoded all the same: ADPCM blocks and Opus packets each
                            // decode alone, so the client hears a gap, not noise.
                            if leave_out.drop_wave() {
                                continue;
                            }
                            let ControlFlow::Continue(permit) =
                                wave_permit(&unsent, permits, &mut dropped)
                            else {
                                handle.stop();
                                return;
                            };
                            let Some(permit) = permit else {
                                continue;
                            };
                            let wave = ServerEvent::RdpsndWithValidity {
                                message: RdpsndServerMessage::Wave(data, timestamp),
                                permit: Some(permit),
                                is_current: {
                                    let unsent = Arc::clone(&unsent);
                                    Box::new(move || !unsent.is_closed())
                                },
                            };
                            if sender.send(wave).is_err() {
                                handle.stop();
                                return;
                            }
                        }
                        Ok(_) => {}
                        Err(e) => warn!("Audio encode error: {e}"),
                    }
                }
            }
        }
    }

    handle.stop();
}

impl Drop for PipeWireAudioHandler {
    fn drop(&mut self) {
        if let Some(stop_tx) = self.capture_stop.take() {
            let _ = stop_tx.send(());
        }
        if let Some(unsent) = self.unsent.take() {
            unsent.close();
        }
    }
}

/// `IMAADPCMWAVEFORMAT` extension: `wSamplesPerBlock`, the only field IMA
/// ADPCM adds to WAVEFORMATEX (cbSize = 2).
fn ima_adpcm_extra_data() -> Vec<u8> {
    u16::try_from(SAMPLES_PER_BLOCK)
        .unwrap_or(u16::MAX)
        .to_le_bytes()
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handler_creation() {
        let handler = PipeWireAudioHandler::new(AudioConfig::default(), None, None);

        assert!(!handler.formats.is_empty());
        assert!(!handler.is_active());
        assert!(handler.selected_format.is_none());
        assert!(!handler.can_send_audio()); // No event sender
    }

    #[test]
    fn test_handler_with_event_sender() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let handler = PipeWireAudioHandler::new(AudioConfig::default(), Some(tx), Some(42));

        assert!(!handler.formats.is_empty());
        assert!(!handler.is_active());
        assert!(!handler.can_send_audio());
        assert_eq!(handler.node_id(), Some(42));
    }

    #[test]
    fn stop_closes_the_wave_permits() {
        let mut handler = PipeWireAudioHandler::new(AudioConfig::default(), None, None);
        let unsent = Arc::new(Semaphore::new(1));
        handler.unsent = Some(Arc::clone(&unsent));
        handler.active = true;
        handler.stop();
        assert!(unsent.is_closed());
        assert!(handler.unsent.is_none());
    }

    #[test]
    fn dropping_the_handler_closes_the_wave_permits() {
        let mut handler = PipeWireAudioHandler::new(AudioConfig::default(), None, None);
        let unsent = Arc::new(Semaphore::new(1));
        handler.unsent = Some(Arc::clone(&unsent));
        drop(handler);
        assert!(unsent.is_closed());
    }

    #[test]
    fn waves_are_dropped_until_half_the_permits_are_free_again() {
        let unsent = Arc::new(Semaphore::new(4));
        let mut dropped = None;
        let mut sent: Vec<_> = (0..4)
            .map(|_| match wave_permit(&unsent, 4, &mut dropped) {
                ControlFlow::Continue(Some(permit)) => permit,
                other => panic!("expected a permit, got {other:?}"),
            })
            .collect();
        assert!(matches!(
            wave_permit(&unsent, 4, &mut dropped),
            ControlFlow::Continue(None)
        ));
        assert_eq!(dropped, Some(1));
        // One permit free is not half of four: still dropping.
        sent.pop();
        assert!(matches!(
            wave_permit(&unsent, 4, &mut dropped),
            ControlFlow::Continue(None)
        ));
        assert_eq!(dropped, Some(2));
        sent.pop();
        assert!(matches!(
            wave_permit(&unsent, 4, &mut dropped),
            ControlFlow::Continue(Some(_))
        ));
        assert_eq!(dropped, None);
    }

    #[test]
    fn a_closed_semaphore_stops_the_pump_even_while_dropping() {
        let unsent = Arc::new(Semaphore::new(1));
        let mut dropped = Some(3);
        unsent.close();
        assert!(matches!(
            wave_permit(&unsent, 1, &mut dropped),
            ControlFlow::Break(())
        ));
        let mut dropped = None;
        assert!(matches!(
            wave_permit(&unsent, 1, &mut dropped),
            ControlFlow::Break(())
        ));
    }

    #[test]
    fn ima_adpcm_is_offered_before_pcm_with_its_block_geometry() {
        let handler = PipeWireAudioHandler::new(AudioConfig::default(), None, None);
        let adpcm = handler
            .formats
            .iter()
            .position(|f| f.format == WaveFormat::DVI_ADPCM)
            .expect("IMA ADPCM offered");
        let pcm = handler
            .formats
            .iter()
            .position(|f| f.format == WaveFormat::PCM)
            .expect("PCM offered");
        assert!(adpcm < pcm);

        let format = &handler.formats[adpcm];
        assert_eq!(format.n_block_align, 888);
        assert_eq!(format.data.as_deref(), Some(&881u16.to_le_bytes()[..]));
    }
}
