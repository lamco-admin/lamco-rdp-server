//! Where the RDPSND and AUDIN handlers run their PipeWire streams.
//!
//! A server that runs as the user whose PipeWire it plays and records opens a
//! connection of its own to the default socket for each stream. Its
//! microphone is made for each recording and ranked above every device, so it
//! is the user's default source while the client records and the user's own
//! default returns when it ends (a default the user chose explicitly still
//! wins). A server that
//! runs as another user can't reach that socket; it is given one connection,
//! made by a process of the user's, as a file descriptor. Every stream then
//! shares that connection, held by a lamco-pipewire audio host together with a
//! sink for applications to play into and a microphone for them to record
//! from. The sink and the microphone last as long as the connection. A
//! client's recording only feeds the microphone, which plays silence between
//! recordings, so the microphone stays the default source throughout and an
//! application never records the sink's monitor instead.
//!
//! A server on its own connection records the default sink, which a host
//! without a sound card may not have: WirePlumber makes a dummy output on
//! most desktops but not on all (0.5.18 on Arch made none). Then the server
//! makes a sink of its own, once, for applications to play into, and records
//! that.

use std::{
    os::fd::OwnedFd,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::{Context, Result, anyhow, bail};
use lamco_pipewire::audio::{
    AudioCaptureHandle, AudioHost, AudioHostConfig, AudioSamples, CaptureConfig,
    DEFAULT_SOURCE_PRIORITY, PlaybackConfig, VirtualMicrophoneHandle, spawn_audio_capture,
    spawn_audio_host, spawn_ranked_virtual_microphone,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::audio::microphone::{MIC_CHANNEL_SIZE, MIC_NODE_LABEL};

/// How a handler reaches PipeWire.
#[derive(Clone, Default)]
pub enum AudioRoute {
    /// A connection of its own per stream, to the default socket.
    #[default]
    Own,
    /// The one connection the server was handed.
    Handed(HandedAudio),
}

impl std::fmt::Debug for AudioRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Own => f.write_str("Own"),
            Self::Handed(handed) => f
                .debug_struct("Handed")
                .field("alive", &handed.is_alive())
                .finish(),
        }
    }
}

impl AudioRoute {
    /// Why a stream can't start now, or `None` when it can. A handed route
    /// has nothing to start on until a connection arrives, or after it drops.
    pub fn unavailable(&self) -> Option<&'static str> {
        match self {
            Self::Own => None,
            Self::Handed(handed) if handed.is_alive() => None,
            Self::Handed(_) => {
                Some("no connection to the user's PipeWire has been handed over yet, or it dropped")
            }
        }
    }

    /// Records the sink: the default sink's monitor (or `node_id`) on an
    /// own connection, or the server's own sink once it made one; the held
    /// sink on a handed one.
    pub fn start_capture(
        &self,
        config: CaptureConfig,
        node_id: Option<u32>,
        channel_size: usize,
    ) -> Result<AudioCaptureHandle> {
        match self {
            Self::Own => {
                if node_id.is_none() {
                    let own_sink = OWN_SINK.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(host) = own_sink.as_ref().filter(|host| host.is_alive()) {
                        return host.start_capture(config, channel_size);
                    }
                }
                pipewire_reachable()?;
                spawn_audio_capture(config, node_id, channel_size)
            }
            Self::Handed(handed) => handed.start_capture(config, channel_size),
        }
    }

    /// Makes the server's own sink, if it hasn't one yet, and records it: for
    /// an own connection whose capture of the default sink ended before
    /// delivering anything, which is how PipeWire answers when there's no sink
    /// to link to. The sink lasts as long as the process.
    pub fn capture_own_sink(
        &self,
        config: CaptureConfig,
        channel_size: usize,
    ) -> Result<AudioCaptureHandle> {
        let Self::Own = self else {
            bail!("a handed connection records its own sink already");
        };
        let mut own_sink = OWN_SINK.lock().unwrap_or_else(PoisonError::into_inner);
        live_own_sink(&mut own_sink)?.start_capture(config, channel_size)
    }

    /// Makes the server's own sink at start when the host has none, so an
    /// application started before any client connects has somewhere to play;
    /// one that finds no sink fails, and doesn't come back when a sink appears
    /// later. Finding out costs one short capture of the default sink, which
    /// ends at once, without delivering anything, when there's no sink.
    pub async fn ensure_sink(&self) {
        const ANSWER_WITHIN: std::time::Duration = std::time::Duration::from_secs(3);

        let Self::Own = self else {
            return;
        };
        // A capture thread that can't reach PipeWire logs its own error before failing, so look at
        // the socket first and say once, plainly, why there's no audio (the Snap with its pipewire
        // interface unconnected is the usual case).
        if let Err(e) = pipewire_reachable() {
            warn!(
                "Can't reach PipeWire, so there's no audio: {e:#}.{}",
                snap_pipewire_hint()
            );
            return;
        }
        let mut probe = match spawn_audio_capture(CaptureConfig::default(), None, 4) {
            Ok(probe) => probe,
            Err(e) => {
                debug!("No PipeWire sink check at start: {e:#}");
                return;
            }
        };
        let answer = tokio::time::timeout(ANSWER_WITHIN, probe.receiver.recv()).await;
        probe.stop();
        // Samples mean a sink is there; no answer at all is left to the
        // capture-time fallback.
        if !matches!(answer, Ok(None)) {
            return;
        }
        let mut own_sink = OWN_SINK.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(e) = live_own_sink(&mut own_sink) {
            // A probe that can't reach PipeWire at all also ends with no samples, so
            // tell that apart from a host that simply has no sink.
            if is_unreachable(&e) {
                warn!(
                    "Can't reach PipeWire, so there's no audio: {e:#}.{}",
                    snap_pipewire_hint()
                );
            } else {
                warn!("PipeWire has no sink on this host, and making one failed: {e:#}");
            }
        }
    }

    /// The microphone a client's recording in `config`'s format goes to: a
    /// new one on an own connection, ranked as the default source, the held
    /// one on a handed connection.
    pub fn start_microphone(
        &self,
        config: PlaybackConfig,
        node_label: Option<String>,
        channel_size: usize,
    ) -> Result<MicrophoneFeed> {
        match self {
            Self::Own => spawn_ranked_virtual_microphone(
                config,
                node_label,
                DEFAULT_SOURCE_PRIORITY,
                channel_size,
            )
            .map(MicrophoneFeed::Own),
            Self::Handed(handed) => handed.microphone_feed(&config),
        }
    }
}

/// The sink an own connection made because the host had none.
static OWN_SINK: Mutex<Option<AudioHost>> = Mutex::new(None);

/// Below any sound card's, so a device that appears later becomes the
/// default sink instead.
const OWN_SINK_PRIORITY: u32 = 1;

/// The server's own sink in `slot`, made now if there isn't a live one.
fn live_own_sink(slot: &mut Option<AudioHost>) -> Result<&AudioHost> {
    if !slot.as_ref().is_some_and(AudioHost::is_alive) {
        let socket = pipewire_socket();
        let connection = std::os::unix::net::UnixStream::connect(&socket)
            .with_context(|| format!("connecting to PipeWire at {}", socket.display()))?;
        let host = spawn_audio_host(
            connection.into(),
            AudioHostConfig {
                sink_priority: OWN_SINK_PRIORITY,
                ..AudioHostConfig::default()
            },
        )?;
        info!(
            sink = host.sink_name(),
            "PipeWire has no sink on this host, so the server made one for applications to \
             play into; clients hear what plays there"
        );
        *slot = Some(host);
    }
    slot.as_ref()
        .ok_or_else(|| anyhow!("the server's own sink is gone"))
}

/// What a Snap user has to do for audio, or nothing outside a Snap. The Snap
/// reaches PipeWire only through snapd's `pipewire` interface, which doesn't
/// connect automatically (its base declaration denies auto-connection).
pub(crate) fn snap_pipewire_hint() -> String {
    match std::env::var("SNAP_INSTANCE_NAME").or_else(|_| std::env::var("SNAP_NAME")) {
        Ok(name) if !name.is_empty() => format!(
            " The Snap reaches PipeWire through its pipewire interface, which has to be \
             connected once: sudo snap connect {name}:pipewire"
        ),
        _ => String::new(),
    }
}

/// Whether `e` says PipeWire's socket is missing or refused us, rather than that PipeWire failed.
pub(crate) fn is_unreachable(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            )
        })
    })
}

/// Whether the PipeWire socket accepts a connection. Checked before a capture thread is started,
/// since one that can't connect logs an error of its own that says less than this one.
fn pipewire_reachable() -> Result<()> {
    let socket = pipewire_socket();
    std::os::unix::net::UnixStream::connect(&socket)
        .map(drop)
        .with_context(|| format!("connecting to PipeWire at {}", socket.display()))
}

/// The socket libpipewire's default connection goes to: `PIPEWIRE_REMOTE`,
/// else `pipewire-0`, under `PIPEWIRE_RUNTIME_DIR`, else `XDG_RUNTIME_DIR`,
/// unless the name is a path of its own.
pub(crate) fn pipewire_socket() -> PathBuf {
    let name = std::env::var_os("PIPEWIRE_REMOTE")
        .filter(|r| !r.is_empty())
        .map_or_else(|| PathBuf::from("pipewire-0"), PathBuf::from);
    if name.is_absolute() {
        return name;
    }
    std::env::var_os("PIPEWIRE_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
        .map_or_else(PathBuf::new, PathBuf::from)
        .join(name)
}

/// Where an AUDIN handler puts the client's recording.
pub enum MicrophoneFeed {
    /// A microphone made for this recording, gone when it ends.
    Own(VirtualMicrophoneHandle),
    /// The microphone held with a handed connection, which outlasts every
    /// recording.
    Held(mpsc::Sender<AudioSamples>),
}

impl MicrophoneFeed {
    pub fn try_send(
        &self,
        samples: AudioSamples,
    ) -> std::result::Result<(), mpsc::error::TrySendError<AudioSamples>> {
        match self {
            Self::Own(microphone) => microphone.sender.try_send(samples),
            Self::Held(sender) => sender.try_send(samples),
        }
    }

    /// Ends the recording. A microphone made for it goes; a held one stays
    /// and plays silence.
    pub fn close(self) {
        if let Self::Own(microphone) = self {
            microphone.stop();
        }
    }
}

/// The handed connection's audio host and the microphone made with it,
/// shared by the control task that receives connections and the handlers
/// that start streams on it.
#[derive(Clone)]
pub struct HandedAudio {
    sink: AudioHostConfig,
    microphone: Option<PlaybackConfig>,
    live: Arc<Mutex<Option<Live>>>,
}

/// An audio host on a connection, with its microphone.
struct Live {
    host: AudioHost,
    microphone: Option<VirtualMicrophoneHandle>,
}

impl HandedAudio {
    /// Nothing to play or record on until [`HandedAudio::replace`] is given
    /// a connection. Each connection gets `sink`, and a microphone taking
    /// `microphone`'s format unless that is `None`.
    pub fn new(sink: AudioHostConfig, microphone: Option<PlaybackConfig>) -> Self {
        Self {
            sink,
            microphone,
            live: Arc::new(Mutex::new(None)),
        }
    }

    /// Runs the audio host on `connection`, with the sink and the
    /// microphone. A host already running, on an earlier connection, ends
    /// first, with its sink, microphone and streams; a client hears the new
    /// sink from its next RDPSND start and records into the new microphone
    /// from its next AUDIN open.
    pub fn replace(&self, connection: OwnedFd) -> Result<()> {
        let mut slot = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(old) = slot.take() {
            info!(
                sink = old.host.sink_name(),
                "replacing the audio connection"
            );
            old.host.stop();
        }
        let host = spawn_audio_host(connection, self.sink.clone())?;
        let microphone = self.microphone.clone().and_then(|config| {
            host.start_microphone(config, Some(MIC_NODE_LABEL.to_string()), MIC_CHANNEL_SIZE)
                .inspect_err(|error| {
                    warn!(
                        error = format!("{error:#}"),
                        "no microphone on the audio connection"
                    );
                })
                .ok()
        });
        info!(
            sink = host.sink_name(),
            microphone = microphone.is_some(),
            "audio connection held; the sink is up"
        );
        *slot = Some(Live { host, microphone });
        Ok(())
    }

    /// Whether a host is running on a live connection.
    pub fn is_alive(&self) -> bool {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|live| live.host.is_alive())
    }

    fn start_capture(
        &self,
        config: CaptureConfig,
        channel_size: usize,
    ) -> Result<AudioCaptureHandle> {
        let slot = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        let live = slot
            .as_ref()
            .ok_or_else(|| anyhow!("no audio connection"))?;
        live.host.start_capture(config, channel_size)
    }

    fn microphone_feed(&self, client: &PlaybackConfig) -> Result<MicrophoneFeed> {
        let slot = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        let live = slot
            .as_ref()
            .ok_or_else(|| anyhow!("no audio connection"))?;
        let (Some(held), Some(microphone)) = (&self.microphone, &live.microphone) else {
            bail!("the audio connection has no microphone");
        };
        if microphone.is_stopped() {
            bail!("the audio connection's microphone has ended");
        }
        check_format(held, client)?;
        Ok(MicrophoneFeed::Held(microphone.sender.clone()))
    }
}

/// A held microphone takes one format for every recording; the server offers
/// clients only that one, so a mismatch means the two configs diverged.
fn check_format(held: &PlaybackConfig, client: &PlaybackConfig) -> Result<()> {
    if held.sample_rate != client.sample_rate || held.channels != client.channels {
        bail!(
            "the client records {} Hz with {} channels; the microphone takes {} Hz with {}",
            client.sample_rate,
            client.channels,
            held.sample_rate,
            held.channels
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use lamco_pipewire::audio::AudioFormat;

    use super::*;

    fn pcm(sample_rate: u32, channels: u32) -> PlaybackConfig {
        PlaybackConfig {
            sample_rate,
            channels,
            format: AudioFormat::I16,
            buffer_frames: 1024,
        }
    }

    #[test]
    fn own_route_is_always_available() {
        assert!(AudioRoute::Own.unavailable().is_none());
    }

    #[test]
    fn handed_route_without_a_connection_is_unavailable() {
        let handed = HandedAudio::new(AudioHostConfig::default(), Some(pcm(48000, 1)));
        assert!(!handed.is_alive());
        let route = AudioRoute::Handed(handed);
        assert!(route.unavailable().is_some());
        assert!(
            route
                .start_capture(CaptureConfig::default(), None, 4)
                .is_err()
        );
        assert!(route.start_microphone(pcm(48000, 1), None, 4).is_err());
    }

    #[test]
    fn closing_a_held_feed_leaves_the_microphone() {
        let (sender, mut receiver) = mpsc::channel(4);
        let feed = MicrophoneFeed::Held(sender.clone());
        feed.try_send(AudioSamples::I16(vec![1, 2])).unwrap();
        feed.close();
        sender.try_send(AudioSamples::I16(vec![3])).unwrap();
        assert!(matches!(receiver.try_recv(), Ok(AudioSamples::I16(s)) if s == [1, 2]));
        assert!(matches!(receiver.try_recv(), Ok(AudioSamples::I16(s)) if s == [3]));
    }

    #[test]
    fn a_recording_in_another_format_is_refused() {
        assert!(check_format(&pcm(48000, 1), &pcm(48000, 1)).is_ok());
        assert!(check_format(&pcm(48000, 1), &pcm(44100, 1)).is_err());
        assert!(check_format(&pcm(48000, 1), &pcm(48000, 2)).is_err());
    }
}
