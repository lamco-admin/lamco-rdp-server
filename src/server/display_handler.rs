//! RDP Display Handler Implementation
//!
//! Implements the IronRDP `RdpServerDisplay` and `RdpServerDisplayUpdates` traits
//! to provide video frames from PipeWire to RDP clients.
//!
//! # Overview
//!
//! This module implements the video streaming pipeline from Wayland compositor to
//! RDP clients, handling frame capture, format conversion, and efficient streaming.
//!
//! # Architecture
//!
//! ```text
//! Wayland Compositor
//!        │
//!        ├─> Portal ScreenCast API
//!        │
//!        ▼
//! PipeWire Streams (one per monitor)
//!        │
//!        ├─> PipeWireThreadManager
//!        │     └─> Frame extraction via process() callback
//!        │
//!        ▼
//! Frame Channel (std::sync::mpsc)
//!        │
//!        ├─> Display Handler (async task)
//!        │     ├─> BitmapConverter (VideoFrame → RDP bitmap)
//!        │     └─> Format mapping (BGRA/RGB → IronRDP formats)
//!        │
//!        ▼
//! DisplayUpdate Channel (tokio::mpsc)
//!        │
//!        ├─> IronRDP Server
//!        │     └─> RemoteFX encoding
//!        │
//!        ▼
//! RDP Client Display
//! ```
//!
//! # Frame Processing Pipeline
//!
//! 1. **Capture:** PipeWire thread extracts frame from buffer
//! 2. **Transfer:** Frame sent via channel (zero-copy Arc)
//! 3. **Convert:** BitmapConverter transforms to RDP format
//! 4. **Map:** Pixel formats mapped to IronRDP types
//! 5. **Stream:** DisplayUpdate sent to IronRDP
//! 6. **Encode:** IronRDP applies RemoteFX compression
//! 7. **Transmit:** Sent to RDP client over TLS
//!
//! # Pixel Format Handling
//!
//! The handler supports multiple pixel formats with intelligent conversion:
//!
//! - **BgrX32** → IronRDP::BgrX32 (direct mapping)
//! - **Bgr24** → IronRDP::XBgr32 (upsample to 32-bit)
//! - **Rgb16** → IronRDP::XRgb32 (upsample to 32-bit)
//! - **Rgb15** → IronRDP::XRgb32 (upsample to 32-bit)
//!
//! # Performance Characteristics
//!
//! - **Frame latency:** <3ms (PipeWire → IronRDP)
//! - **Channel capacity:** 64 frames buffered
//! - **Frame rate:** Non-blocking, supports up to 144Hz
//! - **Memory:** Zero-copy where possible (Arc<Vec<u8>>)

use std::{
    num::{NonZeroU16, NonZeroUsize},
    os::fd::{IntoRawFd, OwnedFd},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use bytes::Bytes;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_server::{
    BitmapUpdate as IronBitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, GfxServerHandle,
    PixelFormat as IronPixelFormat, RdpServerDisplay, RdpServerDisplayUpdates, ServerEvent,
    ServerResult,
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tracing::{debug, error, info, trace, warn};

use super::{
    monitor_presentation::{self, bounding_size},
    orientation_calibration::{self, OrientationCalibrationStage, OrientationProbe},
    pipeline_decisions,
    uncompressed_region::{Changed, RegionTracker, copy_region},
};
use crate::{
    damage::{DamageConfig, DamageDetector, DamageRegion},
    egfx::{
        Avc420Encoder, Avc444Encoder, ColorSpaceConfig, EncoderConfig, H264ContentMode,
        planar::encode_planar,
        progressive::{ChannelOrder, ProgressiveError, ProgressiveFrameEncoder},
    },
    input::MonitorInfo as InputMonitorInfo,
    performance::{AdaptiveFpsController, EncodingDecision, LatencyGovernor, LatencyMode},
    pipewire::{PipeWireThreadCommand, PipeWireThreadManager, VideoFrame},
    portal::StreamInfo,
    server::{
        egfx_sender::{EgfxFrameSender, SendError},
        event_multiplexer::GraphicsFrame,
        frame_drops::{FrameDropCounts, FrameDropReason},
        gfx_factory::SharedHandlerState,
        input_handler::LamcoInputHandler,
    },
    services::{ServiceId, ServiceRegistry},
    video::{BitmapConverter, BitmapUpdate, RdpPixelFormat, Rectangle},
};

/// The pointer mapper's view of one output. The capture is in the output's own
/// pixels, so the scale is 1.0. `canvas_origin` is where the outputs the client
/// is shown start in the compositor's coordinates: the stream position is
/// counted from it, so that the outputs a client sees map to coordinates within
/// its own frame. The id is the capture's node id, which is what the session
/// strategies are given to say which output a pointer position is on.
fn input_monitor_info(
    index: usize,
    node_id: u32,
    position: (i32, i32),
    size: (u32, u32),
    canvas_origin: (i32, i32),
) -> InputMonitorInfo {
    InputMonitorInfo {
        id: node_id,
        name: format!("Monitor {index}"),
        x: position.0,
        y: position.1,
        width: size.0,
        height: size.1,
        dpi: 96.0,
        scale_factor: 1.0,
        stream_x: (position.0 - canvas_origin.0) as u32,
        stream_y: (position.1 - canvas_origin.1) as u32,
        stream_width: size.0,
        stream_height: size.1,
        is_primary: index == 0,
    }
}

/// The pointer mapper's view of every captured output, before a connection
/// narrows what its client is shown.
pub(super) fn input_monitors(stream_info: &[StreamInfo]) -> Vec<InputMonitorInfo> {
    let origin = (
        stream_info.iter().map(|s| s.position.0).min().unwrap_or(0),
        stream_info.iter().map(|s| s.position.1).min().unwrap_or(0),
    );
    stream_info
        .iter()
        .enumerate()
        .map(|(idx, stream)| {
            input_monitor_info(idx, stream.node_id, stream.position, stream.size, origin)
        })
        .collect()
}

/// Node id of the placeholder output a detached display handler holds. PipeWire gives no node
/// id 0 to a stream (it's the core object), so it can't collide with a real capture.
const PLACEHOLDER_NODE: u32 = 0;

/// Where an attached capture's frames come from.
pub enum CaptureSource {
    /// A PipeWire connection with one stream per output.
    PipeWire { fd: OwnedFd, use_dmabuf: bool },
    /// The direct frame channel of an in-process capture (portal-generic).
    Direct(std::sync::mpsc::Receiver<lamco_pipewire::frame::RawFrameData>),
}

/// Client-initiated resize request
///
/// Sent from `request_layout()` (sync context) to the pipeline loop (async)
/// via a bounded sync channel. The pipeline coalesces multiple requests
/// and executes the resize sequence.
///
/// Carries one entry per monitor in the client's `DisplayControlMonitorLayout`
/// request that maps to a real captured stream (`stream_info` index 0 is
/// primary, matching `create_all_monitor_surfaces`'s convention). The real
/// PipeWire stream destroy/recreate sequence below only exists for a single
/// stream today, so only `monitors[0]` (primary) drives it; every entry
/// (primary included) drives its matched output's mode (wlroots or KWin) when
/// `resize_drives_output_mode` is enabled -- the physical resize a real
/// multi-monitor client actually needs, and the only resize action at all in
/// `direct_channel_mode` (portal-generic), which has no PipeWire stream to
/// recreate in the first place.
struct ResizeRequest {
    monitors: Vec<MonitorResize>,
}

/// The newest resize request the pipeline hasn't taken yet.
///
/// A client dragging a window edge sends a layout for every step, and the
/// pipeline can't take them while it waits on a resize already in progress.
/// Only the size the client ended on matters, so a new request replaces a
/// pending one. A bounded queue did the opposite when it filled: it kept the
/// oldest requests and dropped the newest (bug 68).
#[derive(Clone, Default)]
struct ResizeSlot(Arc<std::sync::Mutex<Option<ResizeRequest>>>);

impl ResizeSlot {
    /// Stores `request` as the pending one. Returns whether it replaced a
    /// request the pipeline hadn't taken.
    fn put(&self, request: ResizeRequest) -> bool {
        let mut pending = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.replace(request).is_some()
    }

    /// Takes the pending request, if any.
    fn take(&self) -> Option<ResizeRequest> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

/// One monitor's worth of a `ResizeRequest`.
struct MonitorResize {
    /// Index into `stream_info` / the output-management head list
    /// (both ordered the same way the compositor advertised its outputs).
    stream_index: usize,
    width: u16,
    height: u16,
}

/// How long to leave a stream up after publishing a tag on it.
const TAG_DELIVERY_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

/// Longest the display loop sleeps on its frame channel while no client is
/// connected. Bounds how late a new client's first frame can be when the
/// desktop is still and no fresh frame arrives to wake the loop.
const IDLE_FRAME_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// How long the display loop waits for a frame while a client is on a still desktop. Short
/// enough that a periodic refresh and a client leaving are acted on promptly, long enough
/// that a still desktop costs 20 wakeups a second rather than 200.
const CLIENT_IDLE_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// How long after the client's last pointer input the server stays quiet
/// about the cursor position (see `client_driving_pointer`).
const CLIENT_POINTER_QUIET: std::time::Duration = std::time::Duration::from_secs(1);

/// How long the pointer must be on no presented stream before the client's is
/// hidden (see `hide_after_absence`). A crossing between two presented streams
/// lands within a frame of the compositor's.
const POINTER_ABSENCE_GRACE: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether the display loop's stalls inside one reporting interval are a fault
/// to warn about: Ten or more, or one of a quarter second. Fewer and shorter
/// than that is a scheduling hiccup, and stays in the debug log. A video played
/// in a 4-vCPU VM with software encoding gave up to six stalls of 50 to 81 ms in
/// 30 seconds with a picture its user called excellent (2026-11-28, GNOME and
/// COSMIC), so three was a warning about nothing.
fn stalls_are_worth_a_warning(count: u32, slowest_ms: u64) -> bool {
    count >= 10 || slowest_ms >= 250
}

/// Per-monitor frame channels, keyed by the PipeWire stream id that
/// `VideoFrame::monitor_index` carries.
///
/// Shared between the demux task and `rebind_capture_node`: a session
/// re-establishment recreates the stream under a new node id, and its frames
/// must keep reaching the monitor pipeline that was spawned for the old one.
#[derive(Default)]
struct FrameRoutes {
    senders: std::sync::Mutex<std::collections::HashMap<u32, mpsc::Sender<VideoFrame>>>,
}

impl FrameRoutes {
    fn insert(&self, stream_id: u32, tx: mpsc::Sender<VideoFrame>) {
        self.senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(stream_id, tx);
    }

    /// Returns false when no pipeline listens on the frame's stream.
    fn route(&self, frame: VideoFrame) -> bool {
        let senders = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tx) = senders.get(&frame.monitor_index) else {
            return false;
        };
        // A full channel means that monitor's task is behind; drop rather
        // than block the demux and starve every other monitor.
        let _ = tx.try_send(frame);
        true
    }

    /// Moves the pipeline listening on `old` to `new`. Returns false when
    /// nothing was routed from `old`.
    fn rekey(&self, old: u32, new: u32) -> bool {
        let mut senders = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tx) = senders.remove(&old) else {
            return false;
        };
        senders.insert(new, tx);
        true
    }
}

/// Video encoder abstraction for codec-agnostic frame encoding
///
/// Supports both AVC420 (standard H.264 4:2:0) and AVC444 (premium H.264 4:4:4).
/// The codec is selected at runtime based on client capability negotiation.
enum VideoEncoder {
    /// Standard H.264 with 4:2:0 chroma subsampling
    Avc420(Avc420Encoder),
    /// Premium H.264 with 4:4:4 chroma via dual-stream encoding. Boxed: it
    /// carries two views and their encoder threads.
    Avc444(Box<Avc444Encoder>),
}

/// Result of encoding a frame - varies by codec
enum EncodedVideoFrame {
    /// Single H.264 stream (AVC420)
    Single { data: Vec<u8>, is_keyframe: bool },
    /// Dual H.264 streams (AVC444: main + auxiliary)
    /// Phase 1: aux is now Option for bandwidth optimization
    Dual {
        main: Vec<u8>,
        aux: Option<Vec<u8>>, // Optional for aux omission
        is_keyframe: bool,
    },
    /// AVC444's auxiliary view alone (LC=2), the chroma of the picture whose
    /// main view went out last without it.
    ChromaOnly { aux: Vec<u8> },
}

impl VideoEncoder {
    /// Encode a BGRA frame to H.264
    ///
    /// Returns the encoded frame data, or None if the encoder skipped the frame.
    fn encode_bgra(
        &mut self,
        bgra_data: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> Result<Option<EncodedVideoFrame>, crate::egfx::EncoderError> {
        match self {
            VideoEncoder::Avc420(encoder) => encoder
                .encode_bgra(bgra_data, width, height, timestamp_ms)
                .map(|opt| {
                    opt.map(|frame| EncodedVideoFrame::Single {
                        data: frame.data,
                        is_keyframe: frame.is_keyframe,
                    })
                }),
            VideoEncoder::Avc444(encoder) => encoder
                .encode_bgra(bgra_data, width, height, timestamp_ms)
                .map(|opt| {
                    opt.map(|frame| {
                        if frame.chroma_only {
                            EncodedVideoFrame::ChromaOnly {
                                aux: frame.stream1_data,
                            }
                        } else {
                            EncodedVideoFrame::Dual {
                                main: frame.stream1_data,
                                aux: frame.stream2_data,
                                is_keyframe: frame.is_keyframe,
                            }
                        }
                    })
                }),
        }
    }

    /// Apply a new target bitrate from the encoding-adaptation loop. A no-op
    /// on the active encoder when the value hasn't actually changed.
    fn set_bitrate_kbps(&mut self, kbps: u32) {
        match self {
            VideoEncoder::Avc420(encoder) => encoder.set_bitrate_kbps(kbps),
            VideoEncoder::Avc444(encoder) => encoder.set_bitrate_kbps(kbps),
        }
    }

    /// Raise or restore the encoder's minimum QP from encoding adaptation.
    fn set_qp_floor(&mut self, floor: Option<u32>) {
        match self {
            VideoEncoder::Avc420(encoder) => encoder.set_qp_floor(floor),
            VideoEncoder::Avc444(encoder) => encoder.set_qp_floor(floor),
        }
    }

    /// Active encode backend name for telemetry ("openh264" / "vaapi").
    fn backend_name(&self) -> &'static str {
        match self {
            VideoEncoder::Avc420(e) => e.backend_name(),
            VideoEncoder::Avc444(e) => e.backend_name(),
        }
    }

    /// Get codec name for logging
    fn codec_name(&self) -> &'static str {
        match self {
            VideoEncoder::Avc420(_) => "AVC420",
            VideoEncoder::Avc444(_) => "AVC444",
        }
    }

    /// Request IDR keyframe (for PLI or stress-triggered early-IDR via L2)
    ///
    /// Forces the next encoded frame to be a full IDR keyframe,
    /// clearing any accumulated compression artifacts.
    fn request_idr(&mut self) {
        match self {
            VideoEncoder::Avc420(encoder) => encoder.request_idr(),
            VideoEncoder::Avc444(encoder) => encoder.request_idr(),
        }
    }

    fn aux_refresh_pending(&self) -> bool {
        match self {
            VideoEncoder::Avc420(_) => false,
            VideoEncoder::Avc444(encoder) => encoder.aux_refresh_pending(),
        }
    }

    /// AVC444 sent the last picture without its auxiliary view; encoding the
    /// same picture again sends that view alone.
    fn chroma_refresh_pending(&self) -> bool {
        match self {
            VideoEncoder::Avc420(_) => false,
            VideoEncoder::Avc444(encoder) => encoder.chroma_refresh_pending(),
        }
    }

    /// Milliseconds since the last IDR was emitted.
    fn ms_since_last_idr(&self) -> u64 {
        match self {
            VideoEncoder::Avc420(encoder) => encoder.ms_since_last_idr(),
            VideoEncoder::Avc444(encoder) => encoder.ms_since_last_idr(),
        }
    }

    /// Check if periodic IDR is due (non-consuming)
    /// Used to bypass damage detection and send full frame when IDR fires
    fn is_periodic_idr_due(&self) -> bool {
        match self {
            VideoEncoder::Avc420(encoder) => encoder.is_periodic_idr_due(),
            VideoEncoder::Avc444(encoder) => encoder.is_periodic_idr_due(),
        }
    }
}

/// Frame rate regulator using token bucket algorithm
///
/// Ensures smooth video delivery by limiting frame rate to target FPS.
/// Uses token bucket to allow brief bursts while maintaining average rate.
struct FrameRateRegulator {
    /// Target frames per second
    target_fps: u32,
    /// Interval between frames
    #[expect(dead_code, reason = "used in debug logging and rate calculation")]
    frame_interval: std::time::Duration,
    /// Last frame send time
    last_frame_time: Instant,
    /// Token budget for burst handling (allows brief spikes)
    token_budget: f32,
    /// Maximum tokens that can accumulate
    max_tokens: f32,
}

impl FrameRateRegulator {
    fn new(target_fps: u32) -> Self {
        Self {
            target_fps,
            frame_interval: std::time::Duration::from_micros(1_000_000 / target_fps as u64),
            last_frame_time: Instant::now(),
            token_budget: 1.0,
            max_tokens: 2.0, // Allow 2-frame burst
        }
    }

    /// Check if a frame should be sent based on rate limiting
    /// Returns true if frame should be sent, false if it should be dropped
    fn should_send_frame(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_frame_time);

        // CRITICAL: Update last_frame_time on EVERY call, not just when sending
        // Otherwise dropped frames cause time to accumulate and earn too many tokens
        self.last_frame_time = now;

        // Add tokens based on elapsed time
        let tokens_earned = elapsed.as_secs_f32() * self.target_fps as f32;
        self.token_budget = (self.token_budget + tokens_earned).min(self.max_tokens);

        // Check if we have budget to send this frame
        if self.token_budget >= 1.0 {
            self.token_budget -= 1.0;
            true
        } else {
            // Drop frame - too fast
            false
        }
    }
}

/// Wayland client observers, wired in after construction via
/// `set_wayland_observers`. Each is present only when the compositor exposes
/// the matching protocol.
#[cfg(feature = "wayland")]
#[derive(Default, Clone)]
struct WaylandObservers {
    color: std::sync::OnceLock<crate::compositor::ColorObserver>,
    output: std::sync::OnceLock<crate::compositor::OutputObserver>,
    /// Mode (width, height, refresh mHz) each output had before a client
    /// resize drove it, restored when that client disconnects.
    original_modes: OriginalModes,
    /// Output name for each captured stream, in `stream_info` order; see
    /// `LamcoDisplayHandler::stream_heads`. Shared by every clone.
    stream_heads: Arc<std::sync::OnceLock<Vec<String>>>,
    rebuild: Arc<CaptureRebuild>,
}

/// How a capture rebuild ended.
#[cfg(feature = "wayland")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RebuildOutcome {
    /// No new capture: The session couldn't rebuild, or the reopen failed (reported as a lost
    /// session).
    Failed,
    /// A new capture is running, and the output took the mode asked for, if any.
    Running,
    /// A new capture is running at the output's size, which didn't take the mode asked for.
    RunningModeRefused,
}

/// Rebuilding the screen capture around output mode changes it can't follow (bug 74).
#[cfg(feature = "wayland")]
struct CaptureRebuild {
    /// The compositor session, which closes and reopens the capture. Replaced at every attach (a
    /// session opened anew, or asked for again after it was let go), and empty while it's let go.
    session: parking_lot::RwLock<Option<Arc<dyn crate::session::strategy::SessionHandle>>>,
    /// Whether the capture takes an output's new size by itself. False on a compositor known to
    /// keep a capture at its starting size (cosmic-comp before pop-os/cosmic-comp#3085), and after
    /// a capture is seen not to follow. While false, the pipeline closes the capture before
    /// changing an output's mode and opens a new one after it.
    follows_output_mode: std::sync::atomic::AtomicBool,
    /// Outputs a client changed are due back; the primary pipeline does it around a rebuild.
    restore_requested: std::sync::atomic::AtomicBool,
    /// A lost capture session to rebuild (bug 47), and where to say whether that worked.
    recovery: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<bool>>>,
}

#[cfg(feature = "wayland")]
impl Default for CaptureRebuild {
    fn default() -> Self {
        Self {
            session: parking_lot::RwLock::new(None),
            follows_output_mode: std::sync::atomic::AtomicBool::new(true),
            restore_requested: std::sync::atomic::AtomicBool::new(false),
            recovery: std::sync::Mutex::new(None),
        }
    }
}

/// Output name to the (width, height, refresh mHz) it had before a client
/// resize drove it.
#[cfg(feature = "wayland")]
type OriginalModes = Arc<std::sync::Mutex<std::collections::HashMap<String, (i32, i32, i32)>>>;

/// Map an observed output transfer to the tone-mapper's source transfer;
/// `None` for SDR/unknown (no tone mapping needed).
#[cfg(feature = "wayland")]
fn hdr_source_transfer(
    t: crate::compositor::OutputTransfer,
) -> Option<crate::egfx::tone_map::SourceTransfer> {
    use crate::{compositor::OutputTransfer, egfx::tone_map::SourceTransfer};
    match t {
        OutputTransfer::Pq => Some(SourceTransfer::Pq),
        OutputTransfer::Hlg => Some(SourceTransfer::Hlg),
        OutputTransfer::Sdr | OutputTransfer::Unknown => None,
    }
}

/// RDP Display Handler
///
/// Shared handle to the encoder telemetry slot the `SnapshotCollector` reads.
///
/// Two levels of `Option` are load-bearing: the outer one is "no collector has
/// been attached yet", the inner one is "attached, but the encoder has not
/// reported a snapshot yet". The outer lock is async because it is set from the
/// server task; the inner is a `parking_lot` lock because the encode path
/// touches it per frame and must not await.
type EncoderStateSlot = Arc<
    RwLock<Option<Arc<parking_lot::RwLock<Option<crate::health::performance::EncoderSnapshot>>>>>,
>;

/// Cached per-monitor EGFX surface IDs (keyed by PipeWire node id) alongside
/// the `GfxServerHandle` they were created against. See the `egfx_surface_map`
/// field doc for why the handle itself must be cached and compared.
type EgfxSurfaceMap =
    Arc<tokio::sync::Mutex<Option<(GfxServerHandle, std::collections::HashMap<u32, u16>)>>>;

/// Provides the display size and update stream to IronRDP server.
/// Manages the video pipeline from PipeWire capture to RDP transmission.
///
/// # EGFX Support
///
/// When EGFX/H.264 is negotiated, frames are encoded with OpenH264 and sent
/// through the EGFX channel for better quality and compression. An EGFX
/// client that gets no H.264 receives RemoteFX Progressive through the same
/// channel; a client without EGFX receives RemoteFX bitmaps.
pub struct LamcoDisplayHandler {
    /// Current desktop size
    size: Arc<RwLock<DesktopSize>>,

    /// PipeWire thread manager
    pipewire_thread: Arc<Mutex<PipeWireThreadManager>>,

    /// Bitmap converter for RDP format conversion
    bitmap_converter: Arc<Mutex<BitmapConverter>>,

    /// Display update sender (for creating update streams to IronRDP)
    /// Arc-wrapped so the pipeline task and IronRDP's clone share the same sender.
    /// On reconnection, updates() swaps this to a new channel — both sides must
    /// see the swap, or the pipeline sends to a dead channel.
    update_sender: Arc<tokio::sync::Mutex<mpsc::Sender<DisplayUpdate>>>,

    /// Display update receiver (wrapped for cloning)
    update_receiver: Arc<Mutex<Option<mpsc::Receiver<DisplayUpdate>>>>,

    /// Graphics queue sender (for priority multiplexing)
    graphics_tx: Option<mpsc::Sender<GraphicsFrame>>,

    /// Monitor configuration from streams. A server that starts before its desktop session
    /// holds one placeholder output here until `attach_capture` puts the real ones in.
    stream_info: Arc<parking_lot::RwLock<Vec<StreamInfo>>>,

    /// Whether a capture is attached: False from `new_detached` until `attach_capture`.
    attached: Arc<std::sync::atomic::AtomicBool>,

    /// Bumped by `attach_capture`, so the primary pipeline starts over on the new capture.
    attach_generation: Arc<std::sync::atomic::AtomicU64>,

    /// The sending end of the frame channel a detached handler reads, kept so the channel stays
    /// open (and empty) until a capture is attached.
    idle_source:
        Arc<std::sync::Mutex<Option<std::sync::mpsc::Sender<lamco_pipewire::frame::RawFrameData>>>>,

    /// How many of `stream_info`'s outputs the current connection presents,
    /// always the first that many (the primary leads). Every output stays
    /// captured; the rest are held back from the encoder and the client. Chosen
    /// per connection in `request_initial_size`, before any frame is sent.
    presented: Arc<std::sync::atomic::AtomicUsize>,

    /// How many monitors the connected client announced (0 when it announced
    /// none). The connection handler stores it when the connection is set up,
    /// before `request_initial_size` reads it.
    client_monitors: Arc<std::sync::atomic::AtomicUsize>,

    /// The scale a client asked for, in percent, until the display loop takes it.
    /// Zero when there's nothing new.
    client_scale_request: Arc<std::sync::atomic::AtomicU32>,

    /// Declines capture frames the pipeline has no use for, before they are
    /// copied. Closed only while a source that keeps sending shows a still
    /// desktop; see `lamco_pipewire::gate`.
    frame_gate: lamco_pipewire::FrameGate,

    /// The desktop size from before a connection presented fewer outputs than
    /// the host has, put back when a later connection presents them all.
    size_before_reduction: Arc<std::sync::Mutex<Option<DesktopSize>>>,

    /// Server-driven cursor shape/position strategy (mode selection,
    /// shape-change tracking, predictive rendering state).
    cursor_strategy: Arc<Mutex<crate::cursor::CursorStrategy>>,

    /// Server-published NetworkAutoDetect RTT (MS-RDPBCGR 2.2.14), same
    /// handle the EGFX FlowController reads (`server/mod.rs` creates it and
    /// hands it to the ironrdp-server builder, which writes measured RTT
    /// into it; `u32::MAX` until the first measurement). Set post-construction
    /// via `set_autodetect_rtt_handle`, feeding `CursorStrategy::update_latency`
    /// for Predictive-mode auto-switching and lookahead tuning.
    autodetect_rtt: Arc<RwLock<Option<Arc<std::sync::atomic::AtomicU32>>>>,

    /// Server-published NetworkAutoDetect bandwidth estimate in kbps (MS-RDPBCGR
    /// 2.2.14), parallel to `autodetect_rtt` (`u32::MAX` until measured). Set
    /// post-construction via `set_autodetect_bandwidth_handle`, feeding the
    /// EncodingAdaptation bitrate loop.
    autodetect_bandwidth: Arc<RwLock<Option<Arc<std::sync::atomic::AtomicU32>>>>,

    /// Increments each time a Bandwidth Measure window closes (whether or
    /// not it produced a usable figure), parallel to `autodetect_bandwidth`.
    /// The raw bandwidth figure alone repeats too often (a quiet link reads
    /// the same low value for several consecutive windows) to tell a fresh
    /// sample apart from a stale one — `BandwidthEstimator` reads this
    /// first. Set post-construction via
    /// `set_autodetect_bandwidth_generation_handle`.
    autodetect_bandwidth_generation: Arc<RwLock<Option<Arc<std::sync::atomic::AtomicU32>>>>,

    /// The connection's "client asked for no output" flag, adopted in `updates`
    /// like the measurement handles above.
    client_output_suppressed: Arc<parking_lot::RwLock<Option<Arc<std::sync::atomic::AtomicBool>>>>,

    /// Whether the server offered this connection the graphics pipeline, set in
    /// `updates` from `DisplayContext::gfx_handle`. IronRDP leaves the handle
    /// out for a client that doesn't advertise the pipeline
    /// (RNS_UD_CS_SUPPORT_DYNVC_GFX_PROTOCOL), and such a client gets bitmaps at
    /// once instead of after waiting out the EGFX gate.
    client_offered_egfx: Arc<std::sync::atomic::AtomicBool>,

    // === EGFX/H.264 Support ===
    /// Shared GFX server handle for EGFX frame sending
    /// Populated by GfxFactory after channel attachment
    gfx_server_handle: Arc<RwLock<Option<GfxServerHandle>>>,

    /// Per-monitor EGFX surface IDs, keyed by PipeWire node id, alongside the
    /// `GfxServerHandle` they belong to. `None` until the first monitor
    /// pipeline task needs a surface; populated once (by whichever task gets
    /// there first) for connections with more than one monitor.
    ///
    /// A reconnecting client gets an entirely new `GraphicsPipelineServer`
    /// (a fresh `GfxServerHandle`, its own surface-id counter starting back
    /// at 0 -- `LamcoGfxFactory::build_server_with_handle` constructs a new
    /// `Arc<Mutex<GraphicsPipelineServer>>` per connection), so a cached
    /// surface id from a previous connection would silently address the
    /// wrong (or a nonexistent) surface on the new one. The stored handle is
    /// compared by
    /// `Arc::ptr_eq` against the current one on every lookup rather than
    /// relying on catching every `egfx_needs_init` reset site; a mismatch
    /// invalidates the cache instead of trusting a stale mapping. Unused
    /// (stays `None`) for the single-monitor case, which keeps using the
    /// original implicit-primary-surface path.
    egfx_surface_map: EgfxSurfaceMap,

    /// Handler state for checking EGFX readiness (None when EGFX not configured)
    gfx_handler_state: Option<Arc<SharedHandlerState>>,

    /// Server event sender for routing EGFX messages
    /// Set after server is built (via set_server_event_sender)
    server_event_tx: Arc<RwLock<Option<mpsc::UnboundedSender<ServerEvent>>>>,

    /// Server configuration (for feature flags and settings)
    config: Arc<crate::config::Config>,

    /// Service registry for compositor-aware feature decisions
    service_registry: Arc<ServiceRegistry>,

    /// EGFX initialization flag - set to true when a new client needs EGFX setup
    ///
    /// This flag is checked by the pipeline to determine if EGFX surface setup
    /// (ResetGraphics, CreateSurface, MapSurfaceToOutput) needs to be performed.
    /// It's reset to `true` when a client reconnects so the new client gets
    /// proper EGFX initialization.
    egfx_needs_init: Arc<std::sync::atomic::AtomicBool>,

    /// Input handler reference for reconnection notification
    /// When client reconnects, we notify input handler to reset internal state
    input_handler: Arc<RwLock<Option<LamcoInputHandler>>>,

    /// Clipboard manager reference for disconnect cleanup
    /// When client disconnects (detected via reconnection), we clear Portal clipboard
    clipboard_manager:
        Arc<RwLock<Option<Arc<tokio::sync::Mutex<crate::clipboard::ClipboardOrchestrator>>>>>,

    /// Where request_layout() leaves the newest resize request. It never blocks:
    /// IronRDP calls request_layout() on the connection's task.
    resize_tx: ResizeSlot,

    /// The pipeline's end of the same slot (taken by pipeline loop on first start)
    resize_rx: Arc<std::sync::Mutex<Option<ResizeSlot>>>,

    /// Whether a client is actively connected and consuming frames.
    /// Set true on new connection (in `updates()`), false on disconnect.
    /// The pipeline loop checks this to avoid encoding/sending frames to nobody.
    client_active: Arc<std::sync::atomic::AtomicBool>,

    /// Counts `updates()` calls: every connection and every reactivation
    /// (a client resize). The pipeline resets its per-connection state when
    /// this moves. Watching `client_active` for a false-then-true edge missed
    /// reactivations, where it flips back within microseconds.
    connection_generation: Arc<std::sync::atomic::AtomicU64>,

    /// Counts new connections only, not reactivations: the server hands each
    /// connection its own measurement handles and the same ones again after a
    /// reactivation, so a different bandwidth-generation handle in `updates()`
    /// means a new client on what may be a different link. The pipeline starts
    /// its bandwidth history over when this moves.
    link_generation: Arc<std::sync::atomic::AtomicU64>,

    /// Live PipeWire capture node id. A session re-establishment (PerConnection
    /// lifecycle) rebinds capture to a new node via `rebind_capture_node`; this
    /// tracks it so a subsequent client resize acts on the current node rather
    /// than the one captured at startup (which `stream_info` still holds).
    capture_node: Arc<std::sync::atomic::AtomicU32>,

    /// Bumped each time `rebind_capture_node` replaces the stream, so the frame
    /// loop can tell that the stream it last saw deliver is gone. The old
    /// stream's own state events are discarded during the rebind, since they
    /// would otherwise read as the live capture disconnecting.
    capture_generation: Arc<std::sync::atomic::AtomicU64>,

    /// Frame channel per monitor pipeline, filled by `start_pipeline` and
    /// re-keyed by `rebind_capture_node`.
    frame_routes: Arc<FrameRoutes>,

    /// Set true by `on_client_disconnect` on a real disconnect; consumed
    /// (swap→false) by the connect-start reset in `updates()`. Distinguishes a
    /// genuine new-client reconnection from a same-connection
    /// DeactivationReactivation (display resize) — the latter re-enters
    /// `updates()` but must NOT tear down clipboard lifecycle.
    saw_real_disconnect: Arc<std::sync::atomic::AtomicBool>,

    /// Health reporter for forwarding PipeWire stream state to health monitor
    health_reporter: Arc<RwLock<Option<crate::health::HealthReporter>>>,

    /// Read-side counterpart to `health_reporter`, for consulting current
    /// session health rather than reporting into it -- used to apply a
    /// health-driven FPS ceiling before committing each frame's target rate.
    health_subscriber: Arc<RwLock<Option<crate::health::HealthSubscriber>>>,

    /// PipeWire sensor for version-adaptive health monitoring (set via set_pipewire_sensor)
    pipewire_sensor: Arc<RwLock<Option<Arc<crate::health::sensors::pipewire::PipeWireSensor>>>>,

    /// EGFX performance snapshot for encoding adaptation feedback loop
    egfx_snapshot:
        Arc<RwLock<Option<Arc<parking_lot::RwLock<crate::health::performance::EgfxSnapshot>>>>>,

    /// FPS controller performance snapshot for D-Bus/GUI live-metrics reporting
    /// (set via set_fps_state)
    fps_state:
        Arc<RwLock<Option<Arc<parking_lot::RwLock<crate::health::performance::FpsSnapshot>>>>>,

    /// Encoder stats sink shared with the SnapshotCollector (set via
    /// set_encoder_state). Written with the active backend name when the encoder
    /// is created so telemetry reports "openh264"/"vaapi" instead of empty.
    encoder_state: EncoderStateSlot,

    /// Shared stream active flag for Portal input coupling.
    /// Updated on PipeWire state transitions. Portal session reads this
    /// to suppress input injection when the stream is paused.
    /// None for non-Portal strategies (input is independent of stream state).
    stream_active_flag: Arc<parking_lot::RwLock<Option<Arc<std::sync::atomic::AtomicBool>>>>,

    /// Set when the server stops the capture itself, so the stream closing then isn't reported as
    /// a lost capture.
    capture_stopping: Arc<std::sync::atomic::AtomicBool>,

    /// Scale the compositor reports for the captured output, from the
    /// `org.gnome.scale` stream tag.
    ///
    /// `None` until a producer publishes it, and `None` for producers that
    /// never do. Mutter sets this tag only on a virtual-monitor stream, so in
    /// practice it appears on headless GNOME sessions and nowhere else today.
    ///
    /// Live state, not configuration: it is refreshed whenever the producer
    /// republishes its tags, and it describes the stream that is running now.
    compositor_scale: parking_lot::RwLock<Option<f64>>,

    /// True when using direct frame channel (portal-generic) instead of PipeWire.
    /// Resize via PipeWire DestroyStream/CreateStream is not available in this mode.
    direct_channel_mode: Arc<std::sync::atomic::AtomicBool>,

    /// Whether to offer MS-RDPEDISP Display Control; false when the capture
    /// cannot follow a client resize. Shared across clones because the server
    /// sets it after a clone has already been handed to the RDP stack.
    offers_display_control: Arc<std::sync::atomic::AtomicBool>,

    /// Whether to request DMA-BUF buffers from PipeWire.
    /// Set based on compositor recommendation (DmaBuf for real GPUs, MemFd for virtual/software).
    use_dmabuf: Arc<std::sync::atomic::AtomicBool>,

    /// Wayland color/output observers, wired in after construction via
    /// `set_wayland_observers`.
    #[cfg(feature = "wayland")]
    wayland_observers: WaylandObservers,
}

/// Round-trip time the multicodec refresh waits out (two of them) before
/// replacing a settled H.264 tile, from the EGFX flow controller.
/// Whether the EGFX flow controller is holding the encoder back until the
/// client acknowledges what it already has.
fn egfx_throttled(handler: &LamcoDisplayHandler) -> bool {
    handler
        .gfx_handler_state
        .as_ref()
        .and_then(|s| s.flow_controller.lock().ok())
        .is_some_and(|fc| fc.should_throttle())
}

fn multicodec_rtt(handler: &LamcoDisplayHandler) -> std::time::Duration {
    handler
        .gfx_handler_state
        .as_ref()
        .and_then(|s| s.flow_controller.lock().ok())
        .map_or(std::time::Duration::ZERO, |fc| fc.effective_rtt())
}

/// A frame for an EGFX client that gets no H.264.
enum NoH264Frame {
    Sent(u32),
    /// Nothing differs from what the client already holds.
    Unchanged,
}

enum NoH264Failure {
    Encode(ProgressiveError),
    Send(SendError),
}

impl std::fmt::Display for NoH264Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encode(e) => write!(f, "encoding failed: {e}"),
            Self::Send(e) => write!(f, "send failed: {e}"),
        }
    }
}

/// What an EGFX client without H.264 holds. It lives as long as the client's
/// surface and must be reset whenever that surface is made afresh.
struct NoH264State {
    progressive: Option<ProgressiveFrameEncoder>,
    regions: RegionTracker,
    /// Time spent encoding since the display loop last took it. Without it the loop's
    /// slow-iteration report counted a 60 ms RemoteFX Progressive encode as a stall with
    /// encode_ms=0 (neon-plasma-138's Flatpak, 2026-11-28).
    encode_time: std::time::Duration,
}

impl NoH264State {
    fn new(tile_size: usize, track_damage: bool) -> Self {
        Self {
            progressive: None,
            regions: RegionTracker::new(tile_size, track_damage),
            encode_time: std::time::Duration::ZERO,
        }
    }

    fn reset(&mut self) {
        self.progressive = None;
        self.regions.invalidate();
    }
}

/// Sends the part of `pixels` that differs from what the client holds: the
/// rectangle around the change, or the whole frame when that is nearly all of it
/// or the client's copy is unknown. Planar when `order` says how to read the
/// pixels and that comes out smaller, otherwise raw pixels.
async fn send_changed_pixels(
    sender: &EgfxFrameSender,
    regions: &mut RegionTracker,
    encode_time: &mut std::time::Duration,
    frame: &VideoFrame,
    pixels: &[u8],
    order: Option<ChannelOrder>,
    timestamp_ms: u32,
) -> Result<NoH264Frame, NoH264Failure> {
    let mut planar = |region: &DamageRegion| {
        let started = std::time::Instant::now();
        let update = planar_covering(frame, pixels, order, region);
        *encode_time += started.elapsed();
        update
    };
    let sent = match regions.changed(pixels, frame.width, frame.height) {
        Changed::Nothing => return Ok(NoH264Frame::Unchanged),
        Changed::Whole => {
            let whole = DamageRegion::new(0, 0, frame.width, frame.height);
            match planar(&whole) {
                Some(update) => send_planar_update(sender, &update, timestamp_ms).await,
                // PipeWire BGRx [B,G,R,X] is RDP XRGB_8888 on little-endian: the
                // 32-bit value 0xXXRRGGBB stores as [BB,GG,RR,XX].
                None => {
                    sender
                        .send_uncompressed_frame(
                            pixels,
                            frame.width as u16,
                            frame.height as u16,
                            timestamp_ms,
                        )
                        .await
                }
            }
        }
        Changed::Part(region) => match planar(&region) {
            Some(update) => send_planar_update(sender, &update, timestamp_ms).await,
            None => {
                let rect = ExclusiveRectangle {
                    left: region.x as u16,
                    top: region.y as u16,
                    right: (region.x + region.width) as u16,
                    bottom: (region.y + region.height) as u16,
                };
                let rows = copy_region(pixels, frame.width as usize * 4, &region);
                sender
                    .send_uncompressed_region(&rows, rect, timestamp_ms)
                    .await
            }
        },
    };
    sent.map(NoH264Frame::Sent).map_err(|e| {
        // What the client holds no longer matches the last frame compared.
        regions.invalidate();
        NoH264Failure::Send(e)
    })
}

/// A Planar stream ready to send, reaching from the surface's top-left corner.
struct PlanarUpdate {
    stream: Vec<u8>,
    width: u16,
    height: u16,
}

async fn send_planar_update(
    sender: &EgfxFrameSender,
    update: &PlanarUpdate,
    timestamp_ms: u32,
) -> Result<u32, SendError> {
    let frame_id = sender
        .send_planar(&update.stream, update.width, update.height, timestamp_ms)
        .await?;
    // Every send is logged, as with raw pixels: The VM tests read the sizes from here.
    trace!(
        "EGFX Planar: Sent frame (id={}, {}x{}, {}b)",
        frame_id,
        update.width,
        update.height,
        update.stream.len()
    );
    Ok(frame_id)
}

/// The Planar stream covering `region`, when it costs less than raw pixels for
/// `region` alone.
///
/// IronRDP's `send_planar_frame` takes no position, so the stream has to start at
/// the surface's top-left corner and reach past the far corner of `region`,
/// carrying pixels the client already holds. A small change far from the corner
/// usually loses to raw pixels for that, but costs little to try: The encoder
/// gives up as soon as it passes the size of the raw pixels.
fn planar_covering(
    frame: &VideoFrame,
    pixels: &[u8],
    order: Option<ChannelOrder>,
    region: &DamageRegion,
) -> Option<PlanarUpdate> {
    let order = order?;
    let width = (region.x + region.width) as usize;
    let height = (region.y + region.height) as usize;
    let raw_bytes = region.area() as usize * 4;
    let stream = tokio::task::block_in_place(|| {
        encode_planar(
            pixels,
            frame.stride as usize,
            width,
            height,
            order,
            raw_bytes,
        )
    })?;
    Some(PlanarUpdate {
        stream,
        width: width as u16,
        height: height as u16,
    })
}

/// Consecutive H.264 encode failures, so that an encoder failing every frame
/// is said at WARN: the first failure of a run, and once more when the run has
/// gone on long enough that the client's picture is plainly frozen. NVENC's
/// quality preset once failed every frame with NeedMoreInput, and the client
/// got no picture while nothing above TRACE said why.
#[derive(Default)]
struct EncodeFailureRun {
    failures: u32,
    last_run_warned: Option<std::time::Instant>,
}

impl EncodeFailureRun {
    /// A run this long with nothing encoded is a stuck encoder, not a glitch.
    const LONG: u32 = 30;
    /// An encoder that fails now and then starts a new run each time; one
    /// WARN a minute is enough for those.
    const RUN_WARN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

    fn failed(&mut self, codec: &str, error: &dyn std::fmt::Display) {
        self.failures += 1;
        if self.failures == 1
            && self
                .last_run_warned
                .is_none_or(|at| at.elapsed() >= Self::RUN_WARN_INTERVAL)
        {
            self.last_run_warned = Some(std::time::Instant::now());
            warn!("H.264 encoder ({codec}) failed, frame dropped: {error}");
        } else if self.failures == Self::LONG {
            warn!(
                "H.264 encoder ({codec}) has failed {} frames in a row and sent nothing; the client's picture is frozen: {error}",
                Self::LONG
            );
        } else {
            trace!("H.264 encoder ({codec}) failed: {error}");
        }
    }

    fn succeeded(&mut self) {
        if self.failures >= Self::LONG {
            info!(
                "H.264 encoder working again after {} failed frames",
                self.failures
            );
        }
        self.failures = 0;
    }
}

/// Sends `frame` to an EGFX client that gets no H.264: its changed tiles as
/// RemoteFX Progressive when the client decodes that (EGFX 8.1 and later),
/// otherwise the changed part of the frame as Planar or raw pixels.
async fn send_frame_without_h264(
    sender: &EgfxFrameSender,
    state: &mut NoH264State,
    frame: &VideoFrame,
    pixels: &[u8],
) -> Result<NoH264Frame, NoH264Failure> {
    let NoH264State {
        progressive,
        regions,
        encode_time,
    } = state;
    let timestamp_ms = (frame.pts / 1_000_000) as u32;
    let order = match frame.format {
        lamco_pipewire::PixelFormat::BGRx | lamco_pipewire::PixelFormat::BGRA => {
            Some(ChannelOrder::Bgr)
        }
        lamco_pipewire::PixelFormat::RGBx | lamco_pipewire::PixelFormat::RGBA => {
            Some(ChannelOrder::Rgb)
        }
        _ => None,
    };
    let Some(tile_order) = order.filter(|_| sender.takes_progressive()) else {
        return send_changed_pixels(
            sender,
            regions,
            encode_time,
            frame,
            pixels,
            order,
            timestamp_ms,
        )
        .await;
    };

    let size = (frame.width as u16, frame.height as u16);
    let encoder = match progressive {
        Some(encoder) if encoder.size() == size => encoder,
        _ => progressive.insert(ProgressiveFrameEncoder::new(size.0, size.1)),
    };
    let started = std::time::Instant::now();
    let update =
        tokio::task::block_in_place(|| encoder.encode(pixels, frame.stride as usize, tile_order));
    *encode_time += started.elapsed();
    let update = update.map_err(NoH264Failure::Encode)?;
    let Some(mut update) = update else {
        return Ok(NoH264Frame::Unchanged);
    };

    // The stream moves into the send; the tiles it carries stay behind to be
    // committed once it is queued.
    let data = std::mem::take(&mut update.data);
    let frame_id = sender
        .send_progressive_frame(data, encoder.codec_context_id(), timestamp_ms)
        .await
        .map_err(NoH264Failure::Send)?;
    encoder.commit(&update);
    Ok(NoH264Frame::Sent(frame_id))
}

impl LamcoDisplayHandler {
    /// The frame rate to ask the compositor for: the most the pipeline ever
    /// encodes in a second. Asking for more only has it deliver frames that are
    /// mapped, copied and then dropped (COSMIC and wlroots stream every refresh
    /// whether or not anything changed).
    fn stream_fps(config: &crate::config::Config) -> u32 {
        if config.performance.adaptive_fps.enabled {
            config.performance.adaptive_fps.max_fps
        } else {
            config.video.target_fps
        }
        .max(1)
    }

    /// A display handler with no capture yet: The server is built, and its listener can open,
    /// before the desktop session exists. One placeholder output at the configured or client's
    /// size stands in for the real ones, so a connection made meanwhile has a desktop to
    /// negotiate and the login gate's notice to look at. `attach_capture` brings the capture in.
    #[expect(
        clippy::too_many_arguments,
        reason = "display handler needs pipeline components at construction"
    )]
    pub fn new_detached(
        initial_width: u16,
        initial_height: u16,
        graphics_tx: Option<mpsc::Sender<GraphicsFrame>>,
        gfx_server_handle: Option<Arc<RwLock<Option<GfxServerHandle>>>>,
        gfx_handler_state: Option<Arc<SharedHandlerState>>,
        config: Arc<crate::config::Config>,
        service_registry: Arc<ServiceRegistry>,
        client_active: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        let size = Arc::new(RwLock::new(DesktopSize {
            width: initial_width,
            height: initial_height,
        }));

        // An open, empty frame channel: The pipeline runs and finds no frames until a capture is
        // attached.
        let (idle_tx, idle_rx) = std::sync::mpsc::channel();
        let frame_gate = lamco_pipewire::FrameGate::new();
        let pipewire_thread = Arc::new(Mutex::new(PipeWireThreadManager::new_direct_gated(
            idle_rx,
            u32::from(initial_width),
            u32::from(initial_height),
            Some(frame_gate.clone()),
        )));
        let placeholder = StreamInfo {
            node_id: PLACEHOLDER_NODE,
            position: (0, 0),
            size: (u32::from(initial_width), u32::from(initial_height)),
            source_type: crate::portal::SourceType::Monitor,
            mapping_id: None,
            pipewire_serial: None,
        };

        let bitmap_converter = Arc::new(Mutex::new(BitmapConverter::new(
            initial_width,
            initial_height,
        )));

        let (update_sender, update_receiver) = mpsc::channel(64);
        let update_sender = Arc::new(tokio::sync::Mutex::new(update_sender));
        let update_receiver = Arc::new(Mutex::new(Some(update_receiver)));

        let gfx_server_handle = gfx_server_handle.unwrap_or_else(|| Arc::new(RwLock::new(None)));

        // Client-initiated resize requests: the pipeline takes the newest one
        let resize_tx = ResizeSlot::default();
        let resize_rx = resize_tx.clone();

        debug!(
            "Display handler created with no capture yet: {}x{}, EGFX={}",
            initial_width,
            initial_height,
            gfx_handler_state.is_some()
        );

        Self {
            size,
            pipewire_thread,
            bitmap_converter,
            update_sender,
            update_receiver,
            graphics_tx,
            capture_node: Arc::new(std::sync::atomic::AtomicU32::new(PLACEHOLDER_NODE)),
            capture_generation: Arc::default(),
            frame_routes: Arc::default(),
            cursor_strategy: Arc::new(Mutex::new(crate::cursor::CursorStrategy::new(
                (&config.cursor).into(),
            ))),
            autodetect_rtt: Arc::new(RwLock::new(None)),
            autodetect_bandwidth: Arc::new(RwLock::new(None)),
            autodetect_bandwidth_generation: Arc::new(RwLock::new(None)),
            client_output_suppressed: Arc::new(parking_lot::RwLock::new(None)),
            client_offered_egfx: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            presented: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            client_monitors: Arc::default(),
            client_scale_request: Arc::default(),
            frame_gate,
            size_before_reduction: Arc::default(),
            stream_info: Arc::new(parking_lot::RwLock::new(vec![placeholder])),
            attached: Arc::default(),
            attach_generation: Arc::default(),
            idle_source: Arc::new(std::sync::Mutex::new(Some(idle_tx))),
            gfx_server_handle,
            egfx_surface_map: Arc::new(tokio::sync::Mutex::new(None)),
            gfx_handler_state,
            server_event_tx: Arc::new(RwLock::new(None)),
            config,
            service_registry,
            egfx_needs_init: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            input_handler: Arc::new(RwLock::new(None)),
            clipboard_manager: Arc::new(RwLock::new(None)),
            resize_tx,
            resize_rx: Arc::new(std::sync::Mutex::new(Some(resize_rx))),
            client_active,
            connection_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            link_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            saw_real_disconnect: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            health_reporter: Arc::new(RwLock::new(None)),
            health_subscriber: Arc::new(RwLock::new(None)),
            pipewire_sensor: Arc::new(RwLock::new(None)),
            egfx_snapshot: Arc::new(RwLock::new(None)),
            fps_state: Arc::new(RwLock::new(None)),
            encoder_state: Arc::new(RwLock::new(None)),
            stream_active_flag: Arc::new(parking_lot::RwLock::new(None)),
            capture_stopping: Arc::default(),
            compositor_scale: parking_lot::RwLock::new(None),
            direct_channel_mode: Arc::default(),
            // Nothing to offer until there is a capture: A layout asked for now couldn't be
            // carried out, and MS-RDPEDISP gives the server no way to turn it down.
            offers_display_control: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            use_dmabuf: Arc::default(),
            #[cfg(feature = "wayland")]
            wayland_observers: WaylandObservers::default(),
        }
    }

    /// Bring in the desktop session's capture. Replaces the empty frame source, opens a capture
    /// stream for each output on a PipeWire connection (or takes the direct frame channel), puts
    /// the real outputs in place of the placeholder, points the primary pipeline at the first one
    /// and starts a pipeline for each of the others. A connection already open keeps going: Its
    /// pipeline starts over on the new capture, and the first desktop frame tells the client the
    /// desktop's size, as after a capture rebuild.
    pub async fn attach_capture(
        self: &Arc<Self>,
        source: CaptureSource,
        streams: Vec<StreamInfo>,
    ) -> Result<()> {
        let primary = streams
            .first()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("The desktop session has no screen to capture"))?;
        let (manager, direct, use_dmabuf) = match source {
            CaptureSource::PipeWire { fd, use_dmabuf } => {
                let manager = PipeWireThreadManager::new(fd.into_raw_fd())
                    .map_err(|e| anyhow::anyhow!("Failed to create PipeWire thread: {e}"))?;
                manager.set_frame_gate(self.frame_gate.clone());
                // Each frame otherwise lands in a new buffer that glibc keeps after we free it, so
                // a long session's resident memory keeps its freed frames (backlog design 22).
                // Nothing here takes a frame's buffer for itself: the one `make_mut`, the RGB swap
                // in `into_bgr_order`, copies.
                manager.set_frame_buffer_reuse(true);
                (manager, false, use_dmabuf)
            }
            CaptureSource::Direct(raw_rx) => (
                PipeWireThreadManager::new_direct_gated(
                    raw_rx,
                    primary.size.0,
                    primary.size.1,
                    Some(self.frame_gate.clone()),
                ),
                true,
                false,
            ),
        };
        {
            let mut current = self.pipewire_thread.lock().await;
            let old_frames = current.frame_notify();
            let mut old = std::mem::replace(&mut *current, manager);
            drop(current);
            if let Err(e) = old.shutdown() {
                debug!("The empty frame source didn't stop cleanly: {e}");
            }
            // The frame demux waits on the old source's signal; the new generation makes it take
            // the new one.
            self.capture_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            old_frames.notify_one();
        }
        drop(
            self.idle_source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
        );
        self.direct_channel_mode
            .store(direct, std::sync::atomic::Ordering::Release);
        self.use_dmabuf
            .store(use_dmabuf, std::sync::atomic::Ordering::Release);

        if !direct {
            let stream_fps = Self::stream_fps(&self.config);
            for (idx, stream) in streams.iter().enumerate() {
                let config = lamco_pipewire::StreamConfig {
                    // By serial where the portal gave one: see StreamConfig::target_serial.
                    target_serial: stream.pipewire_serial,
                    name: format!("monitor-{idx}"),
                    width: stream.size.0,
                    height: stream.size.1,
                    framerate: stream_fps,
                    use_dmabuf,
                    buffer_count: 3,
                    preferred_format: Some(lamco_pipewire::PixelFormat::BGRx),
                    // Always false: no HardwareEncoder backend implements
                    // supports_dmabuf_import() yet, and every frame-consumption path
                    // (software encode, uncompressed EGFX, CPU transform) drops
                    // DmaBuf-typed frames outright. Flipping this on today would blank
                    // the screen, not speed it up.
                    dmabuf_passthrough: false,
                };
                let (response_tx, response_rx) = std::sync::mpsc::sync_channel(1);
                self.pipewire_thread
                    .lock()
                    .await
                    .send_command(PipeWireThreadCommand::CreateStream {
                        stream_id: stream.node_id,
                        node_id: stream.node_id,
                        config,
                        response_tx,
                    })
                    .map_err(|e| anyhow::anyhow!("Failed to send create stream command: {e}"))?;
                response_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .map_err(|_| anyhow::anyhow!("Timeout creating stream"))?
                    .map_err(|e| anyhow::anyhow!("Stream creation failed: {e}"))?;
                debug!("Stream {} created successfully", stream.node_id);
            }
        }

        let placeholder = self
            .capture_node
            .swap(primary.node_id, std::sync::atomic::Ordering::AcqRel);
        if !self.frame_routes.rekey(placeholder, primary.node_id) {
            warn!(
                placeholder,
                primary = primary.node_id,
                "No frame route for the placeholder output"
            );
        }
        self.stream_info.write().clone_from(&streams);
        // A connection that is open was set up with one monitor, and the monitor count can't
        // change mid-connection, so it keeps the primary output; the next connection is offered
        // them all. It learns the desktop's size from its first frame.
        let client_connected = self
            .client_active
            .load(std::sync::atomic::Ordering::Acquire);
        self.presented.store(
            if client_connected { 1 } else { streams.len() },
            std::sync::atomic::Ordering::Release,
        );
        if !client_connected {
            *self.size.write().await = DesktopSize {
                width: u16::try_from(primary.size.0).unwrap_or(u16::MAX),
                height: u16::try_from(primary.size.1).unwrap_or(u16::MAX),
            };
        }
        self.attached
            .store(true, std::sync::atomic::Ordering::Release);
        self.attach_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);

        for stream in streams.iter().skip(1) {
            let (tx, rx) = mpsc::channel(16);
            self.frame_routes.insert(stream.node_id, tx);
            let handler = Arc::clone(self);
            let node_id = stream.node_id;
            tokio::spawn(async move {
                handler.run_monitor_pipeline(node_id, rx, false).await;
            });
        }
        info!(
            outputs = streams.len(),
            width = primary.size.0,
            height = primary.size.1,
            direct,
            "Desktop capture attached"
        );
        Ok(())
    }

    /// Stop capturing while the desktop session is let go (`server.release_when_idle`). The next
    /// [`Self::attach_capture`] brings a capture back.
    pub async fn release_capture(&self) {
        #[cfg(feature = "wayland")]
        {
            *self.wayland_observers.rebuild.session.write() = None;
        }
        let node = self.capture_node.load(std::sync::atomic::Ordering::Acquire);
        self.destroy_capture_stream(node).await;
        info!("Desktop capture released");
    }

    /// How many outputs the capture has.
    pub fn capture_outputs(&self) -> usize {
        self.stream_info.read().len()
    }

    /// Whether a capture is attached.
    pub fn is_attached(&self) -> bool {
        self.attached.load(std::sync::atomic::Ordering::Acquire)
    }

    fn stream_info(&self) -> parking_lot::RwLockReadGuard<'_, Vec<StreamInfo>> {
        self.stream_info.read()
    }

    fn direct_channel_mode(&self) -> bool {
        self.direct_channel_mode
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn use_dmabuf(&self) -> bool {
        self.use_dmabuf.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Wire the Wayland color/output observers after construction. Called once
    /// at server startup; repeat calls are ignored.
    #[cfg(feature = "wayland")]
    pub fn set_wayland_observers(
        &self,
        color: Option<crate::compositor::ColorObserver>,
        output: Option<crate::compositor::OutputObserver>,
    ) {
        if let Some(c) = color {
            let _ = self.wayland_observers.color.set(c);
        }
        if let Some(o) = output {
            let _ = self.wayland_observers.output.set(o);
        }
    }

    /// Give the pipeline the compositor session, so it can rebuild the capture around an output
    /// mode change the capture can't follow. `follows_output_mode` is false on a compositor known
    /// not to follow one, which makes the pipeline rebuild from the first resize on.
    #[cfg(feature = "wayland")]
    pub fn set_capture_rebuild(
        &self,
        session: Arc<dyn crate::session::strategy::SessionHandle>,
        follows_output_mode: bool,
    ) {
        let rebuild = &self.wayland_observers.rebuild;
        rebuild
            .follows_output_mode
            .store(follows_output_mode, std::sync::atomic::Ordering::Release);
        *rebuild.session.write() = Some(session);
    }

    /// The compositor session, when it can rebuild this capture: One stream, not the direct frame
    /// channel.
    #[cfg(feature = "wayland")]
    fn rebuildable_session(&self) -> Option<Arc<dyn crate::session::strategy::SessionHandle>> {
        let session = self.wayland_observers.rebuild.session.read().clone()?;
        (session.can_rebuild_capture()
            && self.stream_info().len() == 1
            && !self.direct_channel_mode())
        .then_some(session)
    }

    /// Ask the primary pipeline to rebuild a capture whose compositor session was lost (bug 47).
    /// None when this capture can't be rebuilt; otherwise the answer says whether a new capture
    /// is running.
    #[cfg(feature = "wayland")]
    pub fn request_capture_recovery(&self) -> Option<tokio::sync::oneshot::Receiver<bool>> {
        self.rebuildable_session()?;
        let (reply, answer) = tokio::sync::oneshot::channel();
        *self
            .wayland_observers
            .rebuild
            .recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reply);
        Some(answer)
    }

    /// Without Wayland there is no capture rebuild.
    #[cfg(not(feature = "wayland"))]
    pub fn request_capture_recovery(&self) -> Option<tokio::sync::oneshot::Receiver<bool>> {
        None
    }

    /// Whether output mode changes go around a capture rebuild.
    #[cfg(feature = "wayland")]
    fn rebuilds_capture(&self) -> bool {
        !self
            .wayland_observers
            .rebuild
            .follows_output_mode
            .load(std::sync::atomic::Ordering::Acquire)
            && self.rebuildable_session().is_some()
    }

    /// Rebuild the screen capture around an output mode change (bug 74).
    ///
    /// Closes the capture first, so the compositor isn't capturing while the mode changes, then
    /// changes the output (`change` is the output and the mode for it, or None when it already
    /// changed), waits for the compositor to report the new mode, and opens a new capture, which
    /// starts at the output's new size. The new capture comes on a new PipeWire connection, which
    /// replaces the old one under the frame demux. Input is reconnected when a client is
    /// connected; otherwise the next client's connect does it. Returns whether the new capture is
    /// running; when the reopen fails the session is gone and that is reported as a lost session.
    #[cfg(feature = "wayland")]
    async fn rebuild_capture(&self, change: Option<(String, i32, i32, i32)>) -> RebuildOutcome {
        let Some(session) = self.rebuildable_session() else {
            return RebuildOutcome::Failed;
        };
        let old_node = self.capture_node.load(std::sync::atomic::Ordering::Relaxed);
        info!(
            old_node,
            "[capture-rebuild] Rebuilding the screen capture around an output change"
        );
        self.destroy_capture_stream(old_node).await;
        if let Err(e) = session.close_capture().await {
            // The reopen below still gives a new capture; the old one is left to the portal.
            warn!("[capture-rebuild] {e:#}");
        }

        let mut mode_taken = true;
        if let Some((head, width, height, refresh_mhz)) = change
            && let Some(out) = self.wayland_observers.output.get()
        {
            let rejected_before = out.rejected_configurations();
            mode_taken = match out.request_custom_mode(&head, width, height, refresh_mhz) {
                Ok(()) => {
                    // The capture is opened at the size the output has, so wait for the change,
                    // or for the compositor to refuse it.
                    let has_mode = || {
                        out.heads().get(&head).is_some_and(|info| {
                            info.current_mode
                                .as_ref()
                                .is_some_and(|mode| (mode.width, mode.height) == (width, height))
                        })
                    };
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    while tokio::time::Instant::now() < deadline
                        && !has_mode()
                        && out.rejected_configurations() == rejected_before
                    {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    has_mode()
                }
                Err(e) => {
                    warn!("[capture-rebuild] Output-mode change skipped: {e:#}");
                    false
                }
            };
            if mode_taken {
                info!(
                    "[capture-rebuild] Output '{head}' changed to {width}x{height} with no capture running"
                );
            } else {
                info!(
                    "[capture-rebuild] Output '{head}' didn't take {width}x{height}; the new capture \
                     takes the size it has"
                );
            }
        }

        let rebuilt = match session.reopen_capture().await {
            Ok(rebuilt) => rebuilt,
            Err(e) => {
                error!("[capture-rebuild] Couldn't open a new capture: {e:#}");
                if let Some(ref reporter) = *self.health_reporter.read().await {
                    reporter.report(crate::health::HealthEvent::SessionInvalidated {
                        reason: format!("the capture couldn't be rebuilt: {e}"),
                    });
                }
                return RebuildOutcome::Failed;
            }
        };
        let Some(stream) = rebuilt.streams.first().cloned() else {
            error!("[capture-rebuild] The new capture has no stream");
            return RebuildOutcome::Failed;
        };
        let manager = match PipeWireThreadManager::new(rebuilt.pipewire_fd) {
            Ok(manager) => manager,
            Err(e) => {
                error!("[capture-rebuild] Couldn't connect to the new capture's PipeWire: {e:#}");
                return RebuildOutcome::Failed;
            }
        };
        {
            let mut current = self.pipewire_thread.lock().await;
            let old_frames = current.frame_notify();
            let mut old = std::mem::replace(&mut *current, manager);
            drop(current);
            if let Err(e) = old.shutdown() {
                debug!("[capture-rebuild] The old PipeWire thread didn't stop cleanly: {e}");
            }
            // The frame demux waits on the old connection's signal; the new generation makes it
            // take the new one.
            self.capture_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            old_frames.notify_one();
        }
        if !self
            .create_capture_stream(
                stream.node_id,
                stream.pipewire_serial,
                stream.width,
                stream.height,
            )
            .await
        {
            return RebuildOutcome::Failed;
        }

        if self
            .client_active
            .load(std::sync::atomic::Ordering::Acquire)
            && let Err(e) = session.activate_input().await
        {
            warn!("[capture-rebuild] Input didn't reconnect: {e:#}");
        }
        info!(
            new_node = stream.node_id,
            width = stream.width,
            height = stream.height,
            "[capture-rebuild] New capture running"
        );
        if mode_taken {
            RebuildOutcome::Running
        } else {
            RebuildOutcome::RunningModeRefused
        }
    }

    /// The primary output's current size, as the compositor reports it.
    #[cfg(feature = "wayland")]
    fn primary_output_size(&self) -> Option<(u32, u32)> {
        let head = self.stream_heads()?.first()?;
        let out = self.wayland_observers.output.get()?;
        let mode = out.heads().get(head)?.current_mode.clone()?;
        Some((
            u32::try_from(mode.width).ok()?,
            u32::try_from(mode.height).ok()?,
        ))
    }

    /// Put outputs a client changed back, rebuilding the capture around the primary output's
    /// change. Returns whether the capture was rebuilt.
    #[cfg(feature = "wayland")]
    async fn restore_output_modes_with_rebuild(&self) -> bool {
        let primary = self.stream_heads().and_then(|names| names.first()).cloned();
        let primary_mode = primary.as_ref().and_then(|head| {
            self.wayland_observers
                .original_modes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(head)
        });
        // The others aren't captured, so nothing has to follow them.
        self.restore_output_modes();
        match (primary, primary_mode) {
            (Some(head), Some((width, height, refresh_mhz))) => {
                info!("Restoring output '{head}' to {width}x{height}");
                self.rebuild_capture(Some((head, width, height, refresh_mhz)))
                    .await
                    != RebuildOutcome::Failed
            }
            _ => false,
        }
    }

    /// Set input handler reference for reconnection notifications
    ///
    /// Must be called after input handler is created to enable reconnection reset.
    pub async fn set_input_handler(
        &self,
        handler: Arc<crate::server::input_handler::LamcoInputHandler>,
    ) {
        *self.input_handler.write().await = Some((*handler).clone());
        info!("Input handler reference set for reconnection notifications");
    }

    /// Wire the shared NetworkAutoDetect RTT handle (same one the EGFX
    /// FlowController reads) so the cursor prediction loop can feed
    /// measured latency into `CursorStrategy::update_latency`.
    pub async fn set_autodetect_rtt_handle(&self, handle: Arc<std::sync::atomic::AtomicU32>) {
        *self.autodetect_rtt.write().await = Some(handle);
    }

    /// Wire the shared NetworkAutoDetect bandwidth handle so the encoding
    /// adaptation loop can bound the adapted bitrate to measured link capacity.
    pub async fn set_autodetect_bandwidth_handle(&self, handle: Arc<std::sync::atomic::AtomicU32>) {
        *self.autodetect_bandwidth.write().await = Some(handle);
    }

    /// Wire the shared bandwidth-measure generation counter — see the field
    /// doc comment for why `BandwidthEstimator` needs it alongside the raw
    /// bandwidth handle.
    pub async fn set_autodetect_bandwidth_generation_handle(
        &self,
        handle: Arc<std::sync::atomic::AtomicU32>,
    ) {
        *self.autodetect_bandwidth_generation.write().await = Some(handle);
    }

    /// Wire the health reporter so PipeWire stream state events propagate
    /// to the session health monitor.
    pub async fn set_health_reporter(&self, reporter: crate::health::HealthReporter) {
        *self.health_reporter.write().await = Some(reporter);
    }

    /// Tell the health monitor a served client has gone, so the degradations
    /// its own channel teardown produced do not outlive it.
    pub async fn report_client_disconnected(&self) {
        if let Some(ref reporter) = *self.health_reporter.read().await {
            reporter.report(crate::health::HealthEvent::ClientDisconnected);
        }
    }

    /// Wire the read-side health subscriber, so the display pipeline can
    /// consult current session health (e.g. to apply a health-driven FPS
    /// ceiling) without needing its own copy of the monitor's state.
    pub async fn set_health_subscriber(&self, subscriber: crate::health::HealthSubscriber) {
        *self.health_subscriber.write().await = Some(subscriber);
    }

    /// Set the shared stream active flag for Portal input coupling.
    ///
    /// The display handler updates this flag on PipeWire state transitions.
    /// The Portal session handle reads it before attempting input injection,
    /// preventing hundreds of futile D-Bus calls when the stream is paused.
    pub fn set_stream_active_flag(&self, flag: Arc<std::sync::atomic::AtomicBool>) {
        *self.stream_active_flag.write() = Some(flag);
    }

    pub fn set_offers_display_control(&self, offer: bool) {
        self.offers_display_control
            .store(offer, std::sync::atomic::Ordering::Relaxed);
    }

    /// Scale the compositor reports for the captured output, if it publishes one.
    ///
    /// Read from the `org.gnome.scale` stream tag. `None` means the producer
    /// does not publish a scale, which is the case for every capture source
    /// except a GNOME virtual monitor.
    pub fn compositor_scale(&self) -> Option<f64> {
        *self.compositor_scale.read()
    }

    /// The scale a client has asked for, when `display.dpi_aware` is on. `updates`
    /// raises the connection generation before `client_active`, so a request taken
    /// here belongs to the connection the generation names.
    fn take_client_scale_request(&self) -> Option<u32> {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};

        if !self.config.display.dpi_aware
            || !self.client_active.load(SeqCst)
            || !crate::login::gate().is_open()
        {
            return None;
        }
        match self.client_scale_request.swap(0, Relaxed) {
            0 => None,
            percent => Some(percent),
        }
    }

    async fn publish_preferred_scale(&self, node_id: u32, scale: f64) {
        info!("Asking the virtual monitor for the client's scale, {scale}");
        let published = self.pipewire_thread.lock().await.set_stream_tags(
            node_id,
            vec![("org.gnome.preferred-scale".to_string(), scale.to_string())],
        );
        if let Err(e) = published {
            warn!("Could not ask the virtual monitor for a scale: {e}");
            return;
        }
        // The tag has to reach Mutter before the stream it travels on goes away,
        // and nothing comes back to say it did.
        tokio::time::sleep(TAG_DELIVERY_WAIT).await;
    }

    /// Set clipboard manager reference for disconnect cleanup
    ///
    /// When client disconnects (detected via reconnection), the display handler
    /// will clear Portal clipboard to prevent stale operations.
    pub async fn set_clipboard_manager(
        &self,
        manager: Arc<tokio::sync::Mutex<crate::clipboard::ClipboardOrchestrator>>,
    ) {
        *self.clipboard_manager.write().await = Some(manager);
        info!("Clipboard manager reference set for disconnect cleanup");
    }

    /// Tell the clipboard orchestrator the RDP client disconnected, so it drops
    /// its Ready latch, clears per-connection state, and releases local
    /// clipboard ownership. Best-effort — a missing manager is not fatal.
    pub async fn notify_clipboard_disconnect(&self) {
        let mgr_opt = self.clipboard_manager.read().await.clone();
        if let Some(mgr) = mgr_opt {
            let tx = mgr.lock().await.event_sender();
            if let Err(e) = tx
                .send(crate::clipboard::ClipboardEvent::RdpDisconnect)
                .await
            {
                warn!("Failed to notify clipboard of RDP disconnect: {e}");
            }
        }
    }

    /// Signal that the client has disconnected.
    ///
    /// The pipeline loop checks `client_active` and skips encoding/sending when
    /// no client is connected. PipeWire frames are still drained to keep the
    /// stream healthy, but no CPU is wasted on encoding or queue pressure.
    pub fn on_client_disconnect(&self) {
        self.client_active
            .store(false, std::sync::atomic::Ordering::SeqCst);
        // Record that a real disconnect happened so the next connect-start reset
        // in updates() drives clipboard teardown. A resize-driven
        // DeactivationReactivation leaves this false and is left alone.
        self.saw_real_disconnect
            .store(true, std::sync::atomic::Ordering::SeqCst);
        #[cfg(feature = "wayland")]
        self.schedule_output_mode_restore();
        info!("Client disconnect signaled to pipeline - frame processing paused");
    }

    /// Restore resized outputs once no client has come back for a while.
    ///
    /// A client that resizes over Display Control commonly reconnects at the
    /// new size straight afterwards (IronRDP clients within a few seconds);
    /// restoring at once would undo the resize it just asked for.
    #[cfg(feature = "wayland")]
    fn schedule_output_mode_restore(&self) {
        const RESTORE_GRACE: Duration = Duration::from_secs(5);

        if self
            .wayland_observers
            .original_modes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
        {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.restore_output_modes();
            return;
        };
        let handler = self.clone();
        runtime.spawn(async move {
            tokio::time::sleep(RESTORE_GRACE).await;
            if handler
                .client_active
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                debug!("A client is connected again; keeping its output mode until it leaves");
                return;
            }
            // A capture that can't follow the change is rebuilt around it, which the primary
            // pipeline does.
            if handler.rebuilds_capture() {
                handler
                    .wayland_observers
                    .rebuild
                    .restore_requested
                    .store(true, std::sync::atomic::Ordering::Release);
                return;
            }
            handler.restore_output_modes();
        });
    }

    /// Restore resized outputs before the server exits.
    ///
    /// The restore after a disconnect waits [`Self::schedule_output_mode_restore`]'s grace period, and a server that
    /// exits inside it (a stop, a service restart, the exit after a lost capture session) would leave the last
    /// client's size on the desktop for the next server to take as the original.
    pub async fn restore_output_modes_before_exit(&self) {
        #[cfg(feature = "wayland")]
        if 0 < self.restore_output_modes() {
            // The requests are flushed but applied by the compositor afterwards; give it a moment before the
            // connection closes with the process.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// Put outputs a client resize changed back to their original mode, so
    /// the desktop and the next client do not inherit the last client's size.
    /// Returns how many outputs it asked the compositor to change.
    #[cfg(feature = "wayland")]
    fn restore_output_modes(&self) -> usize {
        let modes = std::mem::take(
            &mut *self
                .wayland_observers
                .original_modes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let Some(out) = self.wayland_observers.output.get() else {
            return 0;
        };
        let requested = modes.len();
        for (head, (width, height, refresh_mhz)) in modes {
            match out.request_custom_mode(&head, width, height, refresh_mhz) {
                Ok(()) => info!(
                    "Restored {} output '{head}' to {width}x{height}",
                    out.backend_name()
                ),
                Err(e) => {
                    warn!(
                        "Could not restore {} output '{head}' to {width}x{height}: {e:#}",
                        out.backend_name()
                    );
                }
            }
        }
        requested
    }

    /// Rebind the capture pipeline to a new PipeWire node after a session
    /// re-establishment (the `PerConnection` lifecycle re-creates the compositor
    /// session, which yields a fresh node). Destroys the stream on the old node,
    /// creates one on the new node, and moves the monitor pipeline's frame
    /// route to it.
    ///
    /// NOTE: this does not rewrite `stream_info`, so a client resize *after* a
    /// rebind still references the startup node. Revisit if per-connection
    /// resize on the Mutter-direct path becomes a requirement.
    pub async fn rebind_capture_node(
        &self,
        old_node: u32,
        new_node: u32,
        new_serial: Option<u64>,
        width: u32,
        height: u32,
    ) -> bool {
        if old_node == new_node {
            // Not a no-op: the re-established session's stream can land on the
            // same node id as the stopped one. The old PipeWire stream is dead,
            // so we still Destroy + Create to reconnect to the new source.
            debug!(
                "[capture-rebind] Node id {new_node} reused by re-established session — recreating stream"
            );
        }
        info!(
            old_node,
            new_node, width, height, "[capture-rebind] Rebinding capture pipeline to new node"
        );
        self.destroy_capture_stream(old_node).await;
        self.create_capture_stream(new_node, new_serial, width, height)
            .await
    }

    /// Destroy the capture stream on `old_node` and discard its queued state changes.
    async fn destroy_capture_stream(&self, old_node: u32) {
        // The pause this causes is the server's own doing, not a lost producer.
        if let Some(ref reporter) = *self.health_reporter.read().await {
            reporter.report(crate::health::HealthEvent::CaptureReleased);
        }
        let (resp_tx, resp_rx) = std::sync::mpsc::sync_channel(1);
        {
            let mgr = self.pipewire_thread.lock().await;
            if let Err(e) = mgr.send_command(PipeWireThreadCommand::DestroyStream {
                stream_id: old_node,
                response_tx: resp_tx,
            }) {
                warn!("[capture-rebind] Failed to send DestroyStream for old node {old_node}: {e}");
            } else {
                match resp_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                    Ok(Ok(())) => info!("[capture-rebind] Old stream {old_node} destroyed"),
                    Ok(Err(e)) => warn!("[capture-rebind] DestroyStream({old_node}) failed: {e}"),
                    Err(_) => warn!("[capture-rebind] DestroyStream({old_node}) timeout"),
                }
            }
            // The old stream's Paused/Unconnected transitions are queued by now
            // and would read as the live capture disconnecting. Nothing of the
            // new stream is queued yet: it is created below.
            let stale = mgr.drain_state_events().len();
            if stale > 0 {
                debug!(
                    "[capture-rebind] Discarded {stale} state events from old stream {old_node}"
                );
            }
        }
        self.capture_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Create the capture stream on `new_node` and move the monitor pipeline's frame route to it.
    async fn create_capture_stream(
        &self,
        new_node: u32,
        serial: Option<u64>,
        width: u32,
        height: u32,
    ) -> bool {
        let config = lamco_pipewire::StreamConfig {
            target_serial: serial,
            name: "monitor-0".to_string(),
            width,
            height,
            framerate: Self::stream_fps(&self.config),
            use_dmabuf: self.use_dmabuf(),
            buffer_count: 3,
            preferred_format: Some(lamco_pipewire::PixelFormat::BGRx),
            // Always false: no HardwareEncoder backend implements
            // supports_dmabuf_import() yet, and every frame-consumption path below
            // (software encode, uncompressed EGFX, CPU transform) drops DmaBuf-typed
            // frames outright. Flipping this on today would blank the screen, not
            // speed it up.
            dmabuf_passthrough: false,
        };
        let (resp_tx2, resp_rx2) = std::sync::mpsc::sync_channel(1);
        let mgr = self.pipewire_thread.lock().await;
        if let Err(e) = mgr.send_command(PipeWireThreadCommand::CreateStream {
            stream_id: new_node,
            node_id: new_node,
            config,
            response_tx: resp_tx2,
        }) {
            warn!("[capture-rebind] Failed to send CreateStream for new node {new_node}: {e}");
            return false;
        }
        match resp_rx2.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(())) => {
                let routed_node = self
                    .capture_node
                    .swap(new_node, std::sync::atomic::Ordering::Relaxed);
                // The new stream stamps its frames with new_node; without this
                // the demux has no pipeline for them and the client freezes on
                // the last cached frame.
                if !self.frame_routes.rekey(routed_node, new_node) {
                    warn!(
                        routed_node,
                        new_node, "[capture-rebind] No frame route for the previous node"
                    );
                }
                info!("[capture-rebind] New stream {new_node} created at {width}x{height}");
                true
            }
            Ok(Err(e)) => {
                warn!("[capture-rebind] CreateStream({new_node}) failed: {e}");
                false
            }
            Err(_) => {
                warn!("[capture-rebind] CreateStream({new_node}) timeout");
                false
            }
        }
    }

    /// Set graphics queue sender for priority multiplexing
    ///
    /// When set, frames will be routed through the graphics queue instead of
    /// directly to IronRDP's DisplayUpdate channel.
    pub fn set_graphics_queue(&mut self, sender: mpsc::Sender<GraphicsFrame>) {
        info!("Graphics queue sender configured for priority multiplexing");
        self.graphics_tx = Some(sender);
    }

    /// Set the server event sender for EGFX message routing
    ///
    /// This must be called after the RDP server is built, passing a clone of
    /// `event_sender()` from the server. Required for EGFX frame sending.
    /// Set EGFX snapshot for encoding adaptation feedback loop
    pub async fn set_egfx_snapshot(
        &self,
        snapshot: Arc<parking_lot::RwLock<crate::health::performance::EgfxSnapshot>>,
    ) {
        *self.egfx_snapshot.write().await = Some(snapshot);
    }

    /// Set FPS controller snapshot handle for D-Bus/GUI live-metrics reporting
    pub async fn set_fps_state(
        &self,
        state: Arc<parking_lot::RwLock<crate::health::performance::FpsSnapshot>>,
    ) {
        *self.fps_state.write().await = Some(state);
    }

    pub async fn set_encoder_state(
        &self,
        state: Arc<parking_lot::RwLock<Option<crate::health::performance::EncoderSnapshot>>>,
    ) {
        *self.encoder_state.write().await = Some(state);
    }

    /// Set PipeWire sensor for version-adaptive health monitoring
    pub async fn set_pipewire_sensor(
        &self,
        sensor: Arc<crate::health::sensors::pipewire::PipeWireSensor>,
    ) {
        *self.pipewire_sensor.write().await = Some(sensor);
    }

    pub async fn set_server_event_sender(&self, sender: mpsc::UnboundedSender<ServerEvent>) {
        *self.server_event_tx.write().await = Some(sender);
        info!("Server event sender configured for EGFX routing");
    }

    /// Reset the display update channel for a new client connection
    ///
    /// Called when a client disconnects to allow the next client to claim
    /// display updates. Creates a fresh sender/receiver pair.
    pub async fn reset_update_channel(&mut self) {
        let (new_sender, new_receiver) = mpsc::channel(64);
        *self.update_sender.lock().await = new_sender;
        *self.update_receiver.lock().await = Some(new_receiver);
        debug!("Display update channel reset for new client");
    }

    /// Pad frame to aligned dimensions (16-pixel boundary)
    ///
    /// MS-RDPEGFX requires surface dimensions to be multiples of 16.
    /// This function pads the frame by replicating edge pixels.
    ///
    /// `padded` is the caller's buffer, kept between frames: a frame-sized buffer
    /// allocated and freed for every frame stays in glibc's arena for the thread
    /// that ran the iteration. Every byte of it is written, so what it held
    /// before doesn't matter.
    fn pad_frame_to_aligned(
        padded: &mut Vec<u8>,
        data: &[u8],
        width: u32,
        height: u32,
        aligned_width: u32,
        aligned_height: u32,
    ) {
        let bytes_per_pixel = 4; // BGRA
        let src_stride = width * bytes_per_pixel;
        let dst_stride = aligned_width * bytes_per_pixel;
        let padded_size = (aligned_width * aligned_height * bytes_per_pixel) as usize;
        if padded.len() != padded_size {
            padded.clear();
            padded.resize(padded_size, 0);
        }

        for y in 0..height {
            let src_offset = (y * src_stride) as usize;
            let dst_offset = (y * dst_stride) as usize;
            padded[dst_offset..dst_offset + src_stride as usize]
                .copy_from_slice(&data[src_offset..src_offset + src_stride as usize]);

            if aligned_width > width {
                let last_pixel_src = src_offset + (src_stride - bytes_per_pixel) as usize;
                for x in width..aligned_width {
                    let dst_offset = (y * dst_stride + x * bytes_per_pixel) as usize;
                    padded[dst_offset..dst_offset + bytes_per_pixel as usize].copy_from_slice(
                        &data[last_pixel_src..last_pixel_src + bytes_per_pixel as usize],
                    );
                }
            }
        }

        if aligned_height > height {
            let last_row_offset = ((height - 1) * dst_stride) as usize;
            let last_row = last_row_offset..last_row_offset + dst_stride as usize;
            for y in height..aligned_height {
                padded.copy_within(last_row.clone(), (y * dst_stride) as usize);
            }
        }
    }

    /// Whether the server offered this connection the graphics pipeline; see
    /// `client_offered_egfx`.
    fn client_offered_egfx(&self) -> bool {
        self.client_offered_egfx
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Check if EGFX is ready for frame sending
    ///
    /// Returns true if:
    /// - GFX server handle is available
    /// - Handler state indicates readiness (capabilities negotiated)
    /// - Server event sender is configured
    pub async fn is_egfx_ready(&self) -> bool {
        if self.server_event_tx.read().await.is_none() {
            return false;
        }

        if self.gfx_server_handle.read().await.is_none() {
            return false;
        }

        if let Some(ref state) = self.gfx_handler_state {
            state.is_ready.load(std::sync::atomic::Ordering::Acquire)
        } else {
            false
        }
    }

    /// Check if AVC420 (H.264) codec is available
    pub async fn is_avc_supported(&self) -> bool {
        if let Some(ref state) = self.gfx_handler_state {
            state
                .client_supports_avc420
                .load(std::sync::atomic::Ordering::Acquire)
        } else {
            false
        }
    }

    /// Get a descriptive reason for why EGFX is not ready
    ///
    /// Returns a human-readable string explaining the current wait state.
    /// Useful for debugging connection/negotiation issues.
    pub async fn egfx_wait_reason(&self) -> &'static str {
        if self.server_event_tx.read().await.is_none() {
            return "waiting for client connection";
        }

        if self.gfx_server_handle.read().await.is_none() {
            return "client connected, waiting for EGFX channel";
        }

        if let Some(ref state) = self.gfx_handler_state {
            if !state.is_ready.load(std::sync::atomic::Ordering::Acquire) {
                return "EGFX channel open, negotiating capabilities";
            }
            if !state
                .client_supports_avc420
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return "EGFX ready, no AVC420 - using bitmap fallback";
            }
        } else {
            return "EGFX not configured";
        }

        "ready" // Should not reach here if is_egfx_ready() is false
    }

    /// Set up EGFX surface for frame delivery (shared by AVC and V8 paths),
    /// for the monitor pipeline task identified by `node_id`.
    ///
    /// Single-monitor connections (the overwhelmingly common case) take the
    /// original path unchanged: one surface, mapped to `(0, 0)`, using the
    /// connection's implicit primary surface. Multi-monitor connections build
    /// the full N-surface set once (whichever monitor task gets here first
    /// does it, under `egfx_surface_map`'s lock), then every task -- including
    /// that first one -- looks up its own surface ID from the cached map.
    async fn setup_egfx_surface(
        &self,
        node_id: u32,
        frame_width: u32,
        frame_height: u32,
    ) -> Option<EgfxFrameSender> {
        if self.presented_count() <= 1 {
            return self
                .setup_single_egfx_surface(frame_width, frame_height)
                .await;
        }

        let gfx_handle = self.gfx_server_handle.read().await.clone()?;
        let event_tx = self.server_event_tx.read().await.clone()?;

        let mut cache = self.egfx_surface_map.lock().await;
        let stale = cache
            .as_ref()
            .is_none_or(|(cached_handle, _)| !Arc::ptr_eq(cached_handle, &gfx_handle));
        if stale {
            let surfaces = self
                .create_all_monitor_surfaces(&gfx_handle, &event_tx)
                .await;
            *cache = Some((Arc::clone(&gfx_handle), surfaces));
        }
        let surface_id = *cache.as_ref()?.1.get(&node_id)?;
        drop(cache);

        #[expect(
            clippy::expect_used,
            reason = "invariant: gfx_handler_state is set during EGFX init; caller gated on EGFX active"
        )]
        let sender = EgfxFrameSender::new_for_surface(
            gfx_handle,
            Arc::clone(
                self.gfx_handler_state
                    .as_ref()
                    .expect("gfx_handler_state must be Some when EGFX is initialized"),
            ),
            event_tx,
            surface_id,
        );
        info!(
            node_id,
            surface_id, "EGFX frame sender initialized for monitor"
        );

        Some(sender)
    }

    /// Output name for each captured stream, in `stream_info` order.
    ///
    /// Matched by the position and size each output had when capture
    /// started, recorded in `stream_info`: once a client resize has changed an
    /// output, neither identifies it any more, and `heads()` is a map in no
    /// particular order. Resolved on first use, which comes before the first
    /// resize, and kept only when every stream found its output.
    #[cfg(feature = "wayland")]
    fn stream_heads(&self) -> Option<&[String]> {
        // The names are kept once found, so they must not be found for the placeholder output.
        if !self.is_attached() {
            return None;
        }
        let out = self.wayland_observers.output.get()?;
        if let Some(names) = self.wayland_observers.stream_heads.get() {
            return Some(names);
        }
        let heads = out.heads();
        let names: Option<Vec<String>> = self
            .stream_info()
            .iter()
            .map(|stream| {
                // An output in a custom mode can have no current mode: Hyprland announces no mode object for
                // one, and a previous server may have left it there. Its position still identifies it.
                heads
                    .values()
                    .find(|head| {
                        head.enabled
                            && head.position == stream.position
                            && head.current_mode.as_ref().is_none_or(|mode| {
                                i64::from(mode.width) == i64::from(stream.size.0)
                                    && i64::from(mode.height) == i64::from(stream.size.1)
                            })
                    })
                    .map(|head| head.name.clone())
            })
            .collect();
        let _ = self.wayland_observers.stream_heads.set(names?);
        self.wayland_observers.stream_heads.get().map(Vec::as_slice)
    }

    /// Each monitor's current position and size, in `stream_info` order.
    ///
    /// A client resize can change an output's mode, and the compositor may
    /// then move its neighbours, so where the output observer knows an
    /// output its current state wins over the geometry captured at startup.
    fn monitor_geometry(&self) -> Vec<((i32, i32), (u32, u32))> {
        let startup: Vec<_> = self
            .stream_info()
            .iter()
            .map(|s| (s.position, s.size))
            .collect();
        let startup = startup.into_iter();
        #[cfg(feature = "wayland")]
        if let (Some(out), Some(names)) = (self.wayland_observers.output.get(), self.stream_heads())
        {
            let heads = out.heads();
            return startup
                .zip(names)
                .map(|(fallback, name)| {
                    heads
                        .get(name)
                        .filter(|head| head.enabled)
                        .and_then(|head| {
                            let mode = head.current_mode.as_ref()?;
                            Some((
                                head.position,
                                (
                                    u32::try_from(mode.width).ok()?,
                                    u32::try_from(mode.height).ok()?,
                                ),
                            ))
                        })
                        .unwrap_or(fallback)
                })
                .collect();
        }
        startup.collect()
    }

    /// What the input handler opens when the client does something, so the
    /// first change it causes isn't waiting on a slow idle sample.
    pub fn frame_gate(&self) -> lamco_pipewire::FrameGate {
        self.frame_gate.clone()
    }

    /// Where the connection handler records how many monitors the client
    /// announced.
    pub fn client_monitors_cell(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.client_monitors)
    }

    pub fn client_scale_request_cell(&self) -> Arc<std::sync::atomic::AtomicU32> {
        Arc::clone(&self.client_scale_request)
    }

    /// How many of the captured outputs the current connection presents.
    fn presented_count(&self) -> usize {
        self.presented
            .load(std::sync::atomic::Ordering::Acquire)
            .clamp(1, self.stream_info().len().max(1))
    }

    /// Whether the stream captured as `node_id` is shown to the current
    /// connection's client. A node this handler doesn't know counts as shown.
    fn is_presented(&self, node_id: u32) -> bool {
        self.stream_info()
            .iter()
            .position(|stream| stream.node_id == node_id)
            .is_none_or(|index| index < self.presented_count())
    }

    /// Where the outputs presented to the current connection start in the
    /// compositor's coordinates. An output left of or above the primary has a
    /// negative position, so the canvas is counted from the least of them.
    fn canvas_origin(&self) -> (i32, i32) {
        let shown = &self.stream_info()[..self.presented_count()];
        (
            shown.iter().map(|s| s.position.0).min().unwrap_or(0),
            shown.iter().map(|s| s.position.1).min().unwrap_or(0),
        )
    }

    /// Choose which outputs this connection's client gets, and bring the
    /// desktop size and the pointer mapping in line.
    ///
    /// Runs when a connection is accepted, before its first frame. The outputs
    /// that aren't presented keep being captured, and a later connection that
    /// presents them gets them.
    async fn present_outputs(&self) {
        let total = self.stream_info().len();
        if total <= 1 {
            return;
        }

        let geometry = self.monitor_geometry();
        let client_monitors = self
            .client_monitors
            .load(std::sync::atomic::Ordering::Acquire);
        let count = monitor_presentation::presented_count(
            self.config.display.monitors,
            total,
            client_monitors,
        )
        .clamp(1, total);
        self.presented
            .store(count, std::sync::atomic::Ordering::Release);

        let reduced = count < total;
        let mut size = self.size.write().await;
        let restored = {
            let mut saved = self
                .size_before_reduction
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if reduced {
                saved.get_or_insert(*size);
                None
            } else {
                saved.take()
            }
        };
        let new_size = if reduced {
            let (width, height) = bounding_size(&geometry[..count.min(geometry.len())]);
            Some(DesktopSize {
                width: u16::try_from(width).unwrap_or(u16::MAX),
                height: u16::try_from(height).unwrap_or(u16::MAX),
            })
        } else {
            restored
        };
        info!(
            presented = count,
            outputs = total,
            client_monitors,
            mode = ?self.config.display.monitors,
            "Presenting outputs to the client"
        );
        let Some(new_size) = new_size else {
            return;
        };
        *size = new_size;
        drop(size);

        if let Ok(mut converter) = self.bitmap_converter.try_lock() {
            *converter = BitmapConverter::new(new_size.width, new_size.height);
        }
        if let Some(ref input) = *self.input_handler.read().await {
            let origin = self.canvas_origin();
            let monitors = self
                .stream_info()
                .iter()
                .zip(&geometry)
                .take(count)
                .enumerate()
                .map(|(idx, (stream, (_, extent)))| {
                    input_monitor_info(idx, stream.node_id, stream.position, *extent, origin)
                })
                .collect();
            if let Err(e) = input.update_monitors(monitors).await {
                warn!("Failed to update mouse coordinate mapping for the presented outputs: {e}");
            }
        }
    }

    /// Compute the bounding box across every presented monitor, reset the EGFX
    /// graphics pipeline with the real monitor array (one `resize_with_monitors`
    /// call, not the empty-array auto-`ResetGraphics` a bare `create_surface`
    /// would otherwise send), then create and map one surface per monitor.
    ///
    /// Coordinates are normalized to the bounding box's top-left so the EGFX
    /// canvas always starts at `(0, 0)` even when the real Wayland layout has
    /// negative or arbitrarily large origins. Monitor 0 (`stream_info`'s
    /// first entry, matching every other "primary" convention in this file)
    /// is flagged `MonitorFlags::PRIMARY`.
    ///
    /// Returns whatever subset of monitors actually got a surface -- a single
    /// `create_surface_with_format`/`map_surface_to_output` failure drops
    /// only that monitor, logged, rather than aborting the whole connection.
    async fn create_all_monitor_surfaces(
        &self,
        gfx_handle: &GfxServerHandle,
        event_tx: &mpsc::UnboundedSender<ServerEvent>,
    ) -> std::collections::HashMap<u32, u16> {
        use ironrdp_pdu::gcc::{Monitor, MonitorFlags};

        let mut geometry = self.monitor_geometry();
        geometry.truncate(self.presented_count());
        let min_x = geometry.iter().map(|(pos, _)| pos.0).min().unwrap_or(0);
        let min_y = geometry.iter().map(|(pos, _)| pos.1).min().unwrap_or(0);
        let max_right = geometry
            .iter()
            .map(|(pos, size)| pos.0 + size.0 as i32)
            .max()
            .unwrap_or(0);
        let max_bottom = geometry
            .iter()
            .map(|(pos, size)| pos.1 + size.1 as i32)
            .max()
            .unwrap_or(0);
        let bbox_width = (max_right - min_x).max(1) as u16;
        let bbox_height = (max_bottom - min_y).max(1) as u16;

        let monitors: Vec<Monitor> = geometry
            .iter()
            .enumerate()
            .map(|(idx, (pos, size))| Monitor {
                left: pos.0 - min_x,
                top: pos.1 - min_y,
                // TS_MONITOR_DEF right and bottom are inclusive.
                right: pos.0 - min_x + size.0 as i32 - 1,
                bottom: pos.1 - min_y + size.1 as i32 - 1,
                flags: if idx == 0 {
                    MonitorFlags::PRIMARY
                } else {
                    MonitorFlags::empty()
                },
            })
            .collect();

        info!(
            bbox_width,
            bbox_height,
            monitor_count = monitors.len(),
            "EGFX: resetting graphics pipeline for multi-monitor session"
        );

        let mut surfaces = std::collections::HashMap::new();
        #[expect(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
        let mut server = gfx_handle.lock().expect("GfxServerHandle mutex poisoned");

        server.resize_with_monitors(bbox_width, bbox_height, monitors);

        for (stream, (position, size)) in self.stream_info().iter().zip(&geometry) {
            let Some(surface_id) = server.create_surface_with_format(
                size.0 as u16,
                size.1 as u16,
                ironrdp_egfx::pdu::PixelFormat::XRgb,
            ) else {
                warn!(
                    node_id = stream.node_id,
                    "Failed to create EGFX surface for monitor"
                );
                continue;
            };
            let origin_x = (position.0 - min_x).max(0) as u32;
            let origin_y = (position.1 - min_y).max(0) as u32;
            if !server.map_surface_to_output(surface_id, origin_x, origin_y) {
                warn!(
                    node_id = stream.node_id,
                    surface_id, "Failed to map EGFX surface to output"
                );
                continue;
            }
            info!(
                node_id = stream.node_id,
                surface_id, origin_x, origin_y, "EGFX surface created and mapped"
            );
            surfaces.insert(stream.node_id, surface_id);
        }

        let channel_id = server.channel_id();
        let dvc_messages = server.drain_output();
        drop(server);

        if !dvc_messages.is_empty()
            && let Some(ch_id) = channel_id
        {
            use ironrdp_dvc::encode_dvc_messages;
            use ironrdp_server::EgfxServerMessage;
            use ironrdp_svc::ChannelFlags;

            match encode_dvc_messages(ch_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL) {
                Ok(svc_messages) => {
                    let _ = event_tx.send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                        messages: svc_messages,
                    }));
                    info!("EGFX: multi-monitor surface setup PDUs sent to client");
                }
                Err(e) => error!(
                    "EGFX: failed to encode multi-monitor setup DVC messages: {:?}",
                    e
                ),
            }
        }

        surfaces
    }

    /// Original single-surface setup path: one surface at `(0, 0)`, with a
    /// `ResetGraphics` that names the one monitor (never `create_surface`'s
    /// auto-sent empty monitor array: FreeRDP 3.32.2 refuses that and closes
    /// the graphics channel) and the connection's implicit primary surface.
    /// Used whenever there is exactly one monitor to serve.
    async fn setup_single_egfx_surface(
        &self,
        frame_width: u32,
        frame_height: u32,
    ) -> Option<EgfxFrameSender> {
        let gfx_handle = self.gfx_server_handle.read().await.clone()?;
        let event_tx = self.server_event_tx.read().await.clone()?;

        // A resize the compositor didn't carry out (a fixed virtual output,
        // say) leaves the client's surface right as it is. Restarting the
        // pipeline anyway made mstsc re-advertise its caps and reset once;
        // the new encoder's IDR is all it needs.
        let reused = {
            #[expect(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
            let server = gfx_handle.lock().expect("GfxServerHandle mutex poisoned");
            let mut ids = server.surface_ids();
            let only = ids.next().filter(|_| ids.next().is_none());
            only.and_then(|id| server.get_surface(id))
                .filter(|surface| {
                    surface.is_mapped
                        && u32::from(surface.width) == frame_width
                        && u32::from(surface.height) == frame_height
                        && server.output_dimensions() == (frame_width as u16, frame_height as u16)
                })
                .map(|surface| surface.id)
        };
        if let Some(surface_id) = reused {
            info!(
                "EGFX: surface {surface_id} already matches {frame_width}x{frame_height}; keeping the graphics pipeline"
            );
        }

        // The surface is the desktop's own size, created before any frame is
        // sent. Only the H.264 picture is padded to a multiple of 16; the
        // region mask crops it back to this size (MS-RDPEGFX 2.2.4.4). A
        // surface taller than the output made FreeRDP squeeze each H.264
        // frame into it (bug 79).
        if reused.is_none() {
            #[expect(clippy::expect_used, reason = "mutex poisoning is unrecoverable")]
            let mut server = gfx_handle.lock().expect("GfxServerHandle mutex poisoned");

            // The channel outlived a resize: the client still holds the old
            // surface. ResetGraphics with the new size deletes it before the
            // replacement is created, which takes a new id (mstsc ignores a
            // CreateSurface for an id it still holds).
            if server.surface_ids().next().is_some() {
                info!(
                    "EGFX: restarting the graphics pipeline at {}x{} on the open channel",
                    frame_width, frame_height
                );
            }
            // ResetGraphics with the monitor the desktop is, on the first
            // connection as on a restart, never an empty list: a client may
            // lay out its canvas and input from the monitors (the Android RD
            // Client given none kept the previous layout's width after a
            // portrait resize), and FreeRDP 3.32.2 refuses an empty list
            // outright (rdpgfx_recv_reset_graphics_pdu) and closes the
            // graphics channel.
            let monitor = ironrdp_pdu::gcc::Monitor {
                left: 0,
                top: 0,
                right: i32::try_from(frame_width).unwrap_or(i32::MAX) - 1,
                bottom: i32::try_from(frame_height).unwrap_or(i32::MAX) - 1,
                flags: ironrdp_pdu::gcc::MonitorFlags::PRIMARY,
            };
            server.resize_with_monitors(frame_width as u16, frame_height as u16, vec![monitor]);

            // Desktop = actual resolution, Surface = aligned resolution; the
            // desktop size is what any later auto-sent ResetGraphics carries.
            server.set_output_dimensions(frame_width as u16, frame_height as u16);
            info!(
                "EGFX desktop dimensions set: {}x{} (actual)",
                frame_width, frame_height
            );

            // Create surface with ALIGNED dimensions; ResetGraphics was sent above.
            if let Some(surface_id) = server.create_surface(frame_width as u16, frame_height as u16)
            {
                info!(
                    "EGFX surface {} created ({}x{})",
                    surface_id, frame_width, frame_height
                );
                // Map surface to output at origin (0,0)
                if server.map_surface_to_output(surface_id, 0, 0) {
                    info!("EGFX surface {} mapped to output", surface_id);
                } else {
                    warn!("Failed to map EGFX surface to output");
                }

                // Send the CreateSurface and MapSurfaceToOutput PDUs to client
                let channel_id = server.channel_id();
                let dvc_messages = server.drain_output();
                if !dvc_messages.is_empty() {
                    info!(
                        "EGFX: drain_output returned {} DVC messages for surface setup",
                        dvc_messages.len()
                    );
                    for (i, msg) in dvc_messages.iter().enumerate() {
                        info!("  DVC msg {}: {} bytes", i, msg.size());
                    }

                    if let Some(ch_id) = channel_id {
                        use ironrdp_dvc::encode_dvc_messages;
                        use ironrdp_server::EgfxServerMessage;
                        use ironrdp_svc::ChannelFlags;

                        match encode_dvc_messages(ch_id, dvc_messages, ChannelFlags::SHOW_PROTOCOL)
                        {
                            Ok(svc_messages) => {
                                info!(
                                    "EGFX: Encoded {} SVC messages for DVC channel {}",
                                    svc_messages.len(),
                                    ch_id
                                );
                                let msg = EgfxServerMessage::SendMessages {
                                    messages: svc_messages,
                                };
                                let _ = event_tx.send(ServerEvent::Egfx(msg));
                                info!("EGFX surface PDUs sent to client");
                            }
                            Err(e) => {
                                error!("EGFX: Failed to encode DVC messages: {:?}", e);
                            }
                        }
                    }
                }
            } else {
                warn!("Failed to create EGFX surface - server may not be ready");
                return None;
            }
        }

        #[expect(
            clippy::expect_used,
            reason = "invariant: gfx_handler_state is set during EGFX init; caller gated on EGFX active"
        )]
        let sender = EgfxFrameSender::new(
            gfx_handle,
            Arc::clone(
                self.gfx_handler_state
                    .as_ref()
                    .expect("gfx_handler_state must be Some when EGFX is initialized"),
            ),
            event_tx,
        );
        info!("EGFX frame sender initialized");

        Some(sender)
    }

    /// Update the desktop size
    ///
    /// Called when monitor configuration changes or client requests resize.
    pub async fn update_size(&self, width: u16, height: u16) {
        let mut size = self.size.write().await;
        size.width = width;
        size.height = height;
        debug!("Updated display size to {}x{}", width, height);

        let update = DisplayUpdate::Resize(DesktopSize { width, height });
        if let Err(e) = self.update_sender.lock().await.send(update).await {
            warn!("Failed to send resize update: {}", e);
        }
    }

    /// Get a shared reference to the update sender for graphics drain task
    ///
    /// This is used by the Phase 1 multiplexer to get access to the IronRDP update channel.
    /// Returns an Arc so the drain task and the handler share the same sender — when the
    /// channel is recreated on reconnection, both sides see the new sender.
    pub fn get_update_sender(&self) -> Arc<tokio::sync::Mutex<mpsc::Sender<DisplayUpdate>>> {
        Arc::clone(&self.update_sender)
    }

    /// Shutdown PipeWire thread explicitly
    ///
    /// Must be called during server shutdown to ensure PipeWire thread exits.
    /// The PipeWireThreadManager lives in Arc<Mutex<>> which may have multiple
    /// references (e.g., from spawned pipeline task), so Drop may not trigger
    /// until after runtime shutdown.
    ///
    /// Calling this method sends shutdown signals directly to the PipeWire thread,
    /// ensuring immediate cleanup regardless of reference count.
    pub async fn shutdown_pipewire(&self) {
        info!("Shutting down PipeWire thread...");
        self.capture_stopping
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let mut thread_mgr = self.pipewire_thread.lock().await;
        if let Err(e) = thread_mgr.shutdown() {
            warn!("PipeWire shutdown error: {}", e);
        } else {
            info!("✅ PipeWire thread shut down successfully");
        }
    }

    /// Whether the client moved or clicked its pointer within
    /// `CLIENT_POINTER_QUIET`. Such a client draws the cursor itself, so a
    /// PointerPosition echo of its own motion arrives late and drags the
    /// cursor back; positions are only worth sending when the pointer moved
    /// for another reason (the local user, an application warp).
    async fn client_driving_pointer(&self) -> bool {
        let guard = self.input_handler.read().await;
        let Some(handler) = guard.as_ref() else {
            return false;
        };
        handler
            .last_client_pointer
            .lock()
            .ok()
            .and_then(|at| *at)
            .is_some_and(|at| at.elapsed() < CLIENT_POINTER_QUIET)
    }

    /// Periodically re-emit `PointerPosition` at the cursor strategy's
    /// predicted position, so Predictive mode keeps advancing between raw
    /// cursor samples rather than only moving when a fresh compositor frame
    /// happens to carry one. Also the only place that feeds the shared
    /// NetworkAutoDetect RTT handle into `CursorStrategy::update_latency`,
    /// since RTT measurements arrive independently of cursor frames.
    ///
    /// Runs for the lifetime of the display handler, mirroring the main
    /// pipeline task; ticks at `CursorStrategyConfig::cursor_update_fps` and
    /// does nothing but wait when no client is connected or the active mode
    /// isn't Predictive.
    fn start_cursor_prediction_loop(self: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                // With no client there is nothing to predict for; check back at
                // the idle rate instead of the 60 fps cursor rate.
                if !self
                    .client_active
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    tokio::time::sleep(IDLE_FRAME_WAIT).await;
                    continue;
                }

                let fps = self.cursor_strategy.lock().await.update_fps().max(1);
                tokio::time::sleep(Duration::from_millis(1000 / u64::from(fps))).await;

                if !self
                    .client_active
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    continue;
                }

                let rtt_ms = self
                    .autodetect_rtt
                    .read()
                    .await
                    .as_ref()
                    .map(|handle| handle.load(std::sync::atomic::Ordering::Acquire));

                let predicted = {
                    let mut strategy = self.cursor_strategy.lock().await;
                    if let Some(rtt_ms) = rtt_ms
                        && rtt_ms != u32::MAX
                    {
                        strategy.update_latency(rtt_ms);
                    }
                    // Until the compositor reports a position there is
                    // nothing to predict from, only the (0, 0) it starts at.
                    if strategy.mode() == crate::cursor::CursorMode::Predictive
                        && strategy.position_known()
                    {
                        Some(strategy.render_position())
                    } else {
                        None
                    }
                };

                let Some((x, y)) = predicted else {
                    continue;
                };
                if x < 0 || y < 0 || x > i32::from(u16::MAX) || y > i32::from(u16::MAX) {
                    continue;
                }
                if !crate::login::gate().is_open()
                    || self.client_driving_pointer().await
                    || !self
                        .cursor_strategy
                        .lock()
                        .await
                        .position_changed((x as u16, y as u16))
                {
                    continue;
                }
                let position = ironrdp_pdu::pointer::PointerPositionAttribute {
                    x: x as u16,
                    y: y as u16,
                };
                let sender = self.get_update_sender();
                let sender = sender.lock().await;
                if let Err(e) = sender.send(DisplayUpdate::PointerPosition(position)).await {
                    debug!("Failed to send predicted cursor position update: {e}");
                }
            }
        });
    }

    /// Start the video pipeline
    ///
    /// This spawns a background task that continuously captures frames from PipeWire,
    /// processes them, and sends them through the EGFX channel or, for a
    /// client without EGFX, as bitmaps.
    ///
    /// # Path Selection
    ///
    /// - **EGFX/H.264**: When client negotiates AVC420 support, frames are encoded
    ///   with OpenH264 and sent through the EGFX channel for better quality.
    /// - **EGFX/RemoteFX Progressive**: An EGFX client without AVC, or any EGFX
    ///   client when this host has no H.264 encoder, gets the changed 64x64
    ///   tiles as RemoteFX Progressive (uncompressed frames for EGFX 8.0).
    /// - **Bitmaps**: A client without EGFX gets RemoteFX bitmaps through the
    ///   standard display update channel.
    pub fn start_pipeline(self: Arc<Self>) {
        Arc::clone(&self).start_cursor_prediction_loop();

        let mut monitor_tasks = Vec::new();
        for stream in self.stream_info().iter() {
            let (tx, rx) = mpsc::channel(16);
            self.frame_routes.insert(stream.node_id, tx);
            monitor_tasks.push((stream.node_id, rx));
        }

        // Fan out PipeWireThreadManager's single shared frame queue (tagged
        // per frame by VideoFrame::monitor_index, the real node id for both
        // PipeWire-native streams and the direct-channel adapter -- portal-
        // generic's RawFrame now carries the capturing output's node_id end
        // to end: xdg-desktop-portal-generic's screencopy/ext-capture sends
        // set it, the raw-frame-bridge in portal_generic.rs forwards it as
        // RawFrameData::monitor_index, and PipeWireThreadManager::new_direct
        // stamps VideoFrame::monitor_index from it instead of hardcoding 0 --
        // to one channel per monitor. PipeWireThreadManager multiplexes every
        // stream created at startup into that one queue; each monitor
        // pipeline task below only ever sees frames from its own stream.
        {
            let handler = Arc::clone(&self);
            tokio::spawn(async move {
                // Sleep until the PipeWire thread queues a frame rather than
                // polling: an idle desktop otherwise costs 2000 wakeups a second.
                let mut frame_ready = handler.pipewire_thread.lock().await.frame_notify();
                // A capture rebuild replaces the PipeWire connection and with it the signal;
                // it bumps the capture generation and wakes this loop on the old signal.
                let mut generation = handler
                    .capture_generation
                    .load(std::sync::atomic::Ordering::Acquire);
                loop {
                    let current = handler
                        .capture_generation
                        .load(std::sync::atomic::Ordering::Acquire);
                    if current != generation {
                        generation = current;
                        frame_ready = handler.pipewire_thread.lock().await.frame_notify();
                    }
                    let frame = {
                        let thread_mgr = handler.pipewire_thread.lock().await;
                        thread_mgr.try_recv_frame()
                    };
                    match frame {
                        Some(frame) => {
                            let stream_id = frame.monitor_index;
                            if !handler.frame_routes.route(into_bgr_order(frame)) {
                                trace!(stream_id, "Dropped frame from unrouted stream");
                            }
                        }
                        None => frame_ready.notified().await,
                    }
                }
            });
        }

        for (index, (node_id, frame_rx)) in monitor_tasks.into_iter().enumerate() {
            let handler = Arc::clone(&self);
            tokio::spawn(async move {
                handler
                    .run_monitor_pipeline(node_id, frame_rx, index == 0)
                    .await;
            });
        }
    }

    /// Runs the capture -> encode -> send pipeline for one monitor.
    ///
    /// Spawned once per entry in `stream_info` by `start_pipeline`, fed by
    /// that monitor's own channel from the frame demux task. Every local
    /// declared below (encoder, orientation calibration, damage detector,
    /// frame counters, EGFX sender) is therefore independent per monitor.
    ///
    /// For a single-monitor connection -- the overwhelmingly common case,
    /// where `node_id` is always `stream_info[0].node_id` -- this spawns
    /// exactly once, so it is the same single pipeline that has always run.
    ///
    /// The primary pipeline (`primary`) follows the live capture node: A capture attached after
    /// the server started, or a session re-established for a new client, puts the primary output
    /// on a node the pipeline wasn't started with.
    async fn run_monitor_pipeline(
        self: Arc<Self>,
        mut node_id: u32,
        mut frame_rx: mpsc::Receiver<VideoFrame>,
        primary: bool,
    ) {
        let handler = Arc::clone(&self);

        info!(node_id, "🎬 Starting display update pipeline task");

        // Detect if the compositor's display GPU is virgl (virtio-gpu with
        // GL acceleration). virgl produces 180-rotated MemFd buffers via KDE's
        // portal because KWin's grabTexture() mishandles the GL Y-axis convention.
        //
        // Two detection paths:
        // 1. Capability system's GpuInfo (from glxinfo — may report llvmpipe
        //    if the server process forces software rendering)
        // 2. sysfs DRM driver check (env-independent, checks the actual
        //    display GPU by finding cards with connected outputs)
        // === ADAPTIVE FPS CONTROLLER (Premium Feature) ===
        // Dynamically adjusts frame rate based on screen activity:
        // - Static screen: 5 FPS (saves CPU/bandwidth)
        // - Low activity (typing): 15 FPS
        // - Medium activity (scrolling): 20 FPS
        // - High activity (video): 30 FPS
        //
        // SERVICE-AWARE: Only enable when damage tracking service is available
        // (without it, adaptive FPS has no activity detection signal)
        let service_supports_adaptive_fps = self.service_registry.should_enable_adaptive_fps();
        let adaptive_fps_enabled =
            self.config.performance.adaptive_fps.enabled && service_supports_adaptive_fps;
        if self.config.performance.adaptive_fps.enabled && !service_supports_adaptive_fps {
            info!("⚠️ Adaptive FPS disabled: damage tracking service unavailable");
        }
        let adaptive_fps_config = crate::performance::AdaptiveFpsConfig {
            enabled: adaptive_fps_enabled,
            min_fps: self.config.performance.adaptive_fps.min_fps,
            max_fps: self.config.performance.adaptive_fps.max_fps,
            high_activity_threshold: self.config.performance.adaptive_fps.high_activity_threshold,
            medium_activity_threshold: self
                .config
                .performance
                .adaptive_fps
                .medium_activity_threshold,
            low_activity_threshold: self.config.performance.adaptive_fps.low_activity_threshold,
            ..Default::default()
        };
        let mut adaptive_fps = AdaptiveFpsController::new(adaptive_fps_config);

        let health_aware_backoff = self.config.performance.health_aware_backoff;

        // === IDLE CAPTURE ===
        // A compositor that keeps sending frames to a still desktop makes the
        // pipeline copy and compare each one only to drop it. After a run of
        // frames in which nothing changed, ask the capture for one frame per
        // interval; any change or client input puts it back to full rate. See
        // lamco_pipewire::gate for why this is safe only for such sources.
        let idle_capture_interval =
            (self.config.performance.idle_capture_interval_ms > 0).then(|| {
                std::time::Duration::from_millis(u64::from(
                    self.config.performance.idle_capture_interval_ms,
                ))
            });
        let mut idle_capture = pipeline_decisions::IdleCapture::default();
        let mut last_cursor: Option<(u32, i32, i32)> = None;
        let mut seen_gate_opens = handler.frame_gate.opened_count();

        // === LATENCY GOVERNOR (Premium Feature) ===
        // Controls encoding latency vs quality trade-off:
        // - Interactive (<50ms): Gaming, CAD - encode immediately
        // - Balanced (<100ms): General desktop - smart batching
        // - Quality (<300ms): Photo/video editing - accumulate for quality
        //
        // SERVICE-AWARE: ExplicitSync service affects frame pacing accuracy
        let explicit_sync_level = self.service_registry.service_level(ServiceId::ExplicitSync);
        let latency_mode = match self.config.performance.latency.mode.as_str() {
            "interactive" => LatencyMode::Interactive,
            "quality" => LatencyMode::Quality,
            _ => LatencyMode::Balanced,
        };
        let mut latency_governor = LatencyGovernor::new(latency_mode);

        // === ENCODING ADAPTATION (Closed-Loop QP Control) ===
        // Uses EGFX client feedback (queue_depth, QoE) to adjust encoding quality.
        // On by default; [egfx.encoding_adaptation] enabled = false turns it off.
        let mut adaptation_config = self.config.egfx.encoding_adaptation.clone();
        // Center bitrate adaptation on the encoder's actually-configured base
        // bitrate rather than EncodingAdaptationConfig's generic default.
        adaptation_config.base_bitrate_kbps = self.config.egfx.h264_bitrate;
        let mut encoding_adaptation = self.egfx_snapshot.read().await.as_ref().map(|snapshot| {
            crate::performance::EncodingAdaptation::new(
                adaptation_config.clone(),
                Arc::clone(snapshot),
            )
            .with_frame_rate(self.config.video.target_fps)
        });
        // Filters the raw NetworkAutoDetect bandwidth sample before it
        // reaches `encoding_adaptation`'s AIMD ceiling — see
        // `BandwidthEstimator`'s doc comment for why the raw figure alone
        // is too noisy to trust directly.
        let mut bandwidth_estimator =
            crate::performance::BandwidthEstimator::new(adaptation_config.bandwidth_window_samples);
        if let Some(ref adapt) = encoding_adaptation
            && adapt.is_enabled()
        {
            info!(
                "🎛️ Encoding adaptation enabled: base_qp={}, base_bitrate={}kbps, \
                 bitrate_bounds=[{}-{}]kbps, interval={}ms",
                adaptation_config.base_qp,
                adaptation_config.base_bitrate_kbps,
                adaptation_config.min_bitrate_kbps,
                adaptation_config.max_bitrate_kbps,
                adaptation_config.evaluation_interval_ms
            );
        }

        // Log service-aware performance feature status
        let damage_level = self
            .service_registry
            .service_level(ServiceId::DamageTracking);
        let dmabuf_level = self
            .service_registry
            .service_level(ServiceId::DmaBufZeroCopy);
        info!(
            "🎛️ Performance features: adaptive_fps={}, latency_mode={:?}",
            adaptive_fps_enabled, latency_mode
        );
        info!(
            "   Services: damage_tracking={}, explicit_sync={}, dmabuf={}",
            damage_level, explicit_sync_level, dmabuf_level
        );

        // Legacy frame regulator (fallback when adaptive FPS disabled)
        // Uses configured max_fps (default: 30, can be 60 for high-performance mode)
        let legacy_fps = self.config.performance.adaptive_fps.max_fps;
        let mut frame_regulator = FrameRateRegulator::new(legacy_fps);
        let mut frames_sent = 0u64;
        // frames_dropped counts every frame that was not delivered, whatever
        // the cause (see FrameDropReason), and the L2 STRESS-IDR detector reads
        // that total. Frames skipped only by frame-rate pacing go to
        // frames_paced instead. frame_drops keeps the per-cause breakdown for
        // the logs; it changes no decision.
        let mut frames_dropped = 0u64;
        let mut frame_drops = FrameDropCounts::default();
        let mut frames_paced = 0u64;
        let mut egfx_frames_sent = 0u64;
        let mut encode_failures = EncodeFailureRun::default();

        let mut loop_iterations = 0u64;

        // L2 stress detector: track frames_dropped + frames_sent over a
        // rolling 1-second window. When drop_rate sustains > 50% AND the
        // encoder hasn't emitted an IDR in the last 1500ms, we request an
        // early IDR. This breaks the P-slice chain before mstsc's decoder
        // can desync from a long sequence of arrival-delayed predictions
        // (which is what triggers the mid-session CapsAdvertise recovery
        // sequence — see L1).
        //
        // Snapshot fields: window_start_at_ms is a monotonic-ish millis
        // counter (Instant::now() differences); the dropped/sent_at_start
        // are the counter values at window open.
        let stress_window_ms: u64 = 1000;
        let stress_drop_rate_threshold: f64 = 0.50;
        let stress_min_idr_gap_ms: u64 = 1500;
        let stress_cooldown_ms: u64 = 1000;
        let stress_started_at = std::time::Instant::now();
        let mut stress_window_start = stress_started_at;
        let mut stress_window_dropped_at_start = 0u64;
        let mut stress_window_sent_at_start = 0u64;
        let mut stress_last_trigger = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_mins(1))
            .unwrap_or_else(std::time::Instant::now);

        // L3 FIX: aux-omission shrinks under stress.
        // The configured avc444_max_aux_interval (default 30 frames) is
        // the worst-case staleness for chroma during steady state. Under
        // stress we shrink it so aux refreshes faster, reducing the
        // window where main-channel decoder errors can persist.
        //
        // We track the original config value at encoder-create time and
        // restore it after stress_recovery_ms with no further triggers.
        let stress_recovery_ms: u64 = 5000;
        let mut stress_active = false;
        let mut stress_original_aux_interval: u32 = 0; // set when stress first activates

        // EGFX/H.264 encoder - created lazily when EGFX becomes ready
        // Supports both AVC420 (4:2:0) and AVC444 (4:4:4) based on client negotiation
        // NOTE: These are reset when egfx_needs_init transitions from true to false
        let mut video_encoder: Option<VideoEncoder> = None;
        // Mixed-codec router for the current client, when it is on.
        let mut multicodec: Option<crate::multicodec::MulticodecEngine> = None;
        // What an EGFX client without H.264 holds; lives as long as its surface.
        let mut no_h264 = NoH264State::new(
            self.config.damage_tracking.tile_size,
            self.config.damage_tracking.enabled,
        );
        let mut egfx_sender: Option<EgfxFrameSender> = None;
        // AVC444 vs AVC420 determined by VideoEncoder enum variant match, not a flag

        // Force first frame after initialization - bypasses damage detection
        // Without this, reconnecting clients see black screen until mouse moves
        // because damage detection reports 0% change on first frame (no previous data)
        let mut force_first_frame = false;
        let mut output_suppression = pipeline_decisions::OutputSuppression::default();

        // Last-frame cache: holds the most recent PipeWire frame for replay on
        // EGFX initialization. Portal ScreenCast is damage-driven — PipeWire only
        // delivers frames when screen content changes. On a static desktop, the
        // initial burst of frames arrives before any RDP client connects (drained
        // at the client_active gate). By the time EGFX negotiation completes, there
        // are no new frames to encode and the client sees nothing.
        //
        // This cache ensures every client gets at least one H.264 frame (the current
        // desktop state) immediately after EGFX becomes ready, regardless of whether
        // PipeWire has pending frames.
        //
        // Cost: one Arc<Vec<u8>> reference (~8MB at 1080p BGRA). VideoFrame.data is
        // Arc-wrapped, so clone is a refcount bump — no pixel data is copied.
        //
        // FUTURE: When SessionStrategy gains a request_current_frame() method (planned
        // for the QEMU D-Bus strategy), per-strategy frame requests can provide fresher
        // frames than this cache for strategies that support it (e.g., QEMU screendump,
        // wlr-screencopy with DRIVER mode). The cache becomes the universal fallback.
        // See: shared/strategy/FRAME-DELIVERY-DECISION.md
        let mut cached_frame: Option<crate::pipewire::VideoFrame> = None;

        // === DAMAGE DETECTION (Config-controlled) ===
        // Detects changed screen regions to skip unchanged frames (90%+ bandwidth reduction for static content)
        // All parameters now configurable via config.toml [damage_tracking] section
        // See DamageTrackingConfig documentation for sensitivity tuning guidance
        let damage_config = DamageConfig {
            tile_size: self.config.damage_tracking.tile_size,
            diff_threshold: self.config.damage_tracking.diff_threshold,
            pixel_threshold: self.config.damage_tracking.pixel_threshold,
            merge_distance: self.config.damage_tracking.merge_distance,
            min_region_area: self.config.damage_tracking.min_region_area,
        };

        let mut damage_detector_opt = if self.config.damage_tracking.enabled {
            debug!(
                "Damage tracking ENABLED: tile_size={}, threshold={:.2}, pixel_threshold={}, merge_distance={}, min_region_area={}",
                damage_config.tile_size,
                damage_config.diff_threshold,
                damage_config.pixel_threshold,
                damage_config.merge_distance,
                damage_config.min_region_area
            );
            Some(DamageDetector::new(damage_config))
        } else {
            debug!(
                "🎯 Damage tracking DISABLED via config -- compositor damage hints (if any) \
                     will be trusted unconditionally, with no calibration probe and no fallback \
                     if they misbehave"
            );
            None
        };

        let mut frames_skipped_damage = 0u64; // Frames skipped due to no damage

        // The frame padded to multiples of 16 for the H.264 encoder, when its
        // size isn't one already. Kept between frames and released with the
        // encoder, so a stream nobody watches doesn't hold a frame's worth of
        // memory.
        let mut padded_frame: Vec<u8> = Vec::new();

        // Compositor-hint trust state (see the damage-source-selection
        // block below). Sticky for this connection's lifetime — reset
        // only at the two true new-connection points, never on resize.
        // A future capture strategy is covered automatically as long as
        // it keeps feeding frames through this same shared pipeline
        // (lamco_pipewire::frame::RawFrameData) rather than a parallel
        // encode/damage path.
        let mut compositor_hint_distrusted = false;
        let mut consecutive_high_divergence = 0u32;
        // damage_tracking.method: "diff" never uses compositor hints,
        // "pipewire" always trusts them, "hybrid" trusts them until the
        // calibration probe catches them diverging from pixel-diff.
        let damage_method = self.config.damage_tracking.method.as_str();
        let use_compositor_hints = damage_method != "diff";
        let calibrate_compositor_hints = damage_method == "hybrid";

        // Used only to phrase the scanout-stall warning below accurately.
        // Detected once per connection: this doesn't change at runtime.
        let scanout_stall_compositor = crate::compositor::identify_compositor();

        // === FRAME STALL DETECTION ===
        // Track when we last received a frame from PipeWire. If the stream
        // is active but no frames arrive for 3+ seconds, report degradation
        // to the health monitor. Recovery is reported when frames resume.
        let mut last_frame_time = std::time::Instant::now();
        let mut video_stall_reported = false;
        // Damage-driven capture sends no frames while the desktop is static,
        // so a short window false-positives on normal idle (reading, etc.).
        // Use a longer window so only a genuinely stuck stream is flagged.
        let stall_threshold = std::time::Duration::from_secs(10);

        // Corrupted-buffer storm detection. A compositor stuck in direct
        // scanout keeps cycling its buffer pool while marking every chunk
        // SPA_CHUNK_FLAG_CORRUPTED, so the picture freezes for seconds at a
        // time without ever crossing the 10s stall threshold. Counting the
        // flagged frames in a short window separates that from an idle
        // desktop, which produces no buffers at all.
        let corrupted_window = std::time::Duration::from_secs(2);
        let corrupted_storm_threshold: u32 = 30;
        let mut corrupted_window_start = std::time::Instant::now();
        let mut corrupted_window_count: u32 = 0;
        let mut corrupted_storm_reported = false;

        // Most corrupted buffers carry size 0 and are dropped before a
        // VideoFrame exists, so the counter above never sees them. The
        // capture crate counts them at the source; sampling that is the
        // only way to tell this apart from an idle desktop.
        let mut corrupted_total_seen: u64 = 0;
        let mut corrupted_since_report: u64 = 0;
        // Ten in a two-second window: far above the interleave seen on healthy
        // sessions, far below the rate of a real stall (about 75 a second).
        let scanout_corrupted_floor: u64 = 10;
        let mut last_scanout_report: Option<std::time::Instant> = None;
        let scanout_report_interval = std::time::Duration::from_secs(2);
        let scanout_stall_threshold = std::time::Duration::from_millis(1500);

        // Pace the "Processing frame" INFO log so low-throughput sessions
        // are not silent: log on every 30th frame OR when >2s elapsed since
        // last log, whichever comes first. Under 1fps effective delivery
        // the time-based branch dominates.
        let mut last_processing_log = std::time::Instant::now();
        let processing_log_interval = std::time::Duration::from_secs(2);

        // Damage-source / adaptive-fps telemetry cadence. Frame-count-based
        // gating (frames_sent.is_multiple_of(N)) is unsafe here: frames_sent
        // increments before the latency governor's Skip/WaitForMore continues
        // and the empty-damage continue, so a stable throttle pattern can put
        // every Nth-count frame on a skipped iteration -- deterministically,
        // if the skip period shares a factor with N. Observed in practice:
        // this fired ZERO times across an entire 12s sustained-high-activity
        // session with frames_sent crossing 60/120/180. Time-based gating
        // fires on whatever frame is actually being processed when the
        // interval elapses, independent of skip patterns.
        let mut last_telemetry_log = std::time::Instant::now();
        let telemetry_log_interval = std::time::Duration::from_secs(2);

        // Zero-frame detection: if we never receive ANY frame within 10 seconds
        // of session start, something is fundamentally wrong (e.g., ext-capture
        // handshake completed but compositor never delivers frames).
        let mut session_start = std::time::Instant::now();
        // Every connection builds its encoder again, and the reason hardware
        // is unavailable does not change between them; warn once.
        #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
        let mut hw_encoder_fallback_warned = false;
        // The startup probe already said whether this machine has a hardware
        // encoder. A session that then can't open one is news only if it had;
        // without one, software is the expected path and nothing is wrong.
        #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
        let hardware_expected = crate::capabilities::Capabilities::global()
            .read()
            .await
            .state
            .encoding
            .hardware_available;
        // Likewise for having no H.264 encoder at all (no OpenH264 library).
        let mut no_h264_warned = false;
        let mut first_frame_received = false;
        let mut zero_frame_reported = false;
        // Whether this pipeline has already swapped a silent DMA-BUF capture for memory buffers.
        #[cfg(feature = "wayland")]
        let mut retried_with_memory_buffers = false;
        // Whether the current PipeWire stream has delivered any frame. Unlike
        // first_frame_received this survives client connects: frames that
        // arrive before a client is marked active still prove capture works,
        // and a static desktop sends nothing more until something changes.
        // Cleared only when the stream goes away (a rebind tears it down).
        let mut capture_delivered = false;
        // A frame the idle wait below received, handed to the next iteration.
        let mut pending_frame: Option<VideoFrame> = None;
        let mut last_avc_frame = None;
        let mut seen_capture_generation = handler
            .capture_generation
            .load(std::sync::atomic::Ordering::Acquire);
        // The newest captured picture was held back (pacing, the latency
        // governor, backpressure, or an encoder skip) and has not reached the
        // client. Mutter only sends frames on damage, so on a desktop that has
        // gone still nothing else would ever carry it; it sits in cached_frame
        // and is re-offered at the next open pacing slot.
        let mut paced_frame_pending = false;
        // Damage of a frame held back after detection. Pixel-diff moves its
        // reference to every frame it examines, so when that frame is then
        // held back (governor, backpressure, encoder skip) its re-offer
        // diffs to nothing; without this a small change (a typed character,
        // a login-screen update) was never sent while the screen stayed still.
        let mut carried_damage: Vec<DamageRegion> = Vec::new();

        // === ORIENTATION SELF-CALIBRATION ===
        // Only engages when frame_transform is "auto" (the default) and
        // this connection hasn't already resolved a result (cache hit or
        // a fresh probe). Never re-armed once `orientation_attempted` is
        // set, win or lose, so a failed probe costs at most one attempt
        // per connection rather than retrying forever. See
        // orientation_calibration.rs for the algorithm and why it's
        // scoped to flip-only transforms.
        let mut orientation_attempted = false;
        let mut orientation_probe = OrientationProbe::default();
        let mut orientation_stage = OrientationCalibrationStage::default();

        // EGFX readiness timeout: if EGFX hasn't become ready within 5 seconds
        // of the first PipeWire frame, assume the client doesn't support DVC or
        // EGFX negotiation failed. Bypass the EGFX gate and deliver frames via
        // FastPath bitmap only. Without this, clients without DVC get zero frames.
        let egfx_timeout = std::time::Duration::from_secs(5);
        let mut egfx_gate_bypassed = false;
        // When this connection started waiting for EGFX (the first frame the gate held, or the
        // moment the channel went away after being up), and whether it has been up at all.
        let mut egfx_wait_started: Option<std::time::Instant> = None;
        let mut egfx_was_ready = false;
        let mut was_client_active = false;
        let mut seen_connection_generation = 0u64;
        let mut seen_link_generation = 0u64;
        // Whether the client on the current link fell back to bitmaps (it has no
        // graphics pipeline, or the pipeline never came up within the gate).
        let mut link_on_bitmaps = false;
        // Set after PipeWire CreateStream during resize — cleared when the
        // first frame from the new stream arrives and we finalize the resize
        // using the actual negotiated resolution
        let mut pending_resize = false;
        let mut client_scale = pipeline_decisions::ClientScale::default();
        let mut frame_rate_nudged = false;
        // Frame size of the last frame on a single-monitor stream, to notice
        // an output mode changed on the machine itself (e.g. swaymsg).
        let mut last_frame_dims: Option<(u32, u32)> = None;
        // The output a resize drove for the primary stream, the size it asked for, and when.
        // Cleared once a frame arrives at that size.
        // A capture still at the old size after `CAPTURE_FOLLOW_WAIT` can't follow an output mode change (COSMIC
        // before pop-os/cosmic-comp#3085 keeps a capture at the size it started with), so the output goes back and
        // later resizes stop driving it, rather than leave the client a corner of the bigger desktop (bug 74).
        #[cfg(feature = "wayland")]
        let mut awaiting_output_size: Option<(String, (u32, u32), std::time::Instant)> = None;
        #[cfg(feature = "wayland")]
        let mut capture_follows_output_mode = true;
        #[cfg(feature = "wayland")]
        const CAPTURE_FOLLOW_WAIT: Duration = Duration::from_secs(3);
        // While output changes go around a capture rebuild, an output whose size differs from the
        // capture's for `OUTPUT_MISMATCH_WAIT` gets a rebuild too: Its mode was changed on the
        // machine itself, in the desktop's settings or by another tool.
        #[cfg(feature = "wayland")]
        let mut output_mismatch_since: Option<std::time::Instant> = None;
        #[cfg(feature = "wayland")]
        let mut last_output_check = std::time::Instant::now();
        #[cfg(feature = "wayland")]
        const OUTPUT_MISMATCH_WAIT: Duration = Duration::from_secs(2);
        // Login screen (PAM): desktop frames captured while the gate is shut
        // are held, newest per monitor, and sent once someone signs in.
        let mut held_desktop: std::collections::BTreeMap<u32, VideoFrame> =
            std::collections::BTreeMap::new();
        let mut login_frame_seen: u64 = 0;
        let mut login_frame_id: u64 = 0;
        // Whether `cached_frame` is the login form; only that may be
        // replayed to a client before login.
        let mut cached_is_login = false;
        let zero_frame_threshold = std::time::Duration::from_secs(10);

        // === PTS INTERVAL TRACKING ===
        // Track PipeWire presentation timestamps to measure actual frame
        // delivery cadence. Reported in the heartbeat log.
        let mut last_pts_nsec: u64 = 0;
        let mut pts_interval_sum_ms: f64 = 0.0;
        let mut pts_interval_count: u64 = 0;
        let mut pts_interval_min_ms: f64 = f64::MAX;
        let mut pts_interval_max_ms: f64 = 0.0;

        // Take the resize slot for this pipeline instance
        let resize_rx = handler
            .resize_rx
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());

        if resize_rx.is_some() {
            info!("Pipeline acquired the resize slot for client-initiated resolution changes");
        }

        // Per-iteration timing diagnostics. The heartbeat (every 1000
        // iterations) tells us throughput, but not WHERE time goes inside
        // each iteration. When the client connects and the loop slows to
        // <30 iter/sec from 200/sec idle, we need per-iteration tail
        // latency to know if it's the no-frame async-lock path, the
        // damage-bailout path, or the encode+send path. WARN above 50ms
        // because that's already over the 33ms 30fps budget.
        //
        // Software encoding on a slow host can be over that on most frames
        // (163 times in a 10-minute session on a CPU-rendered VM), so each
        // one is logged at debug and the warning is a summary at most every
        // SLOW_ITERATION_WARN_INTERVAL: how many, and the slowest.
        //
        // One iteration a little over the budget is a scheduling hiccup, which
        // a busy virtual machine shows now and then (51 to 117 ms, once, on four
        // of the 1.4.6 test desktops). The summary is a warning only when the
        // stalls inside one interval repeat or one of them is long.
        const SLOW_ITERATION_WARN_INTERVAL: std::time::Duration =
            std::time::Duration::from_secs(30);
        //
        // Building an encoder and encoding a frame are the work, not a stall: a
        // hardware encoder's start-up (up to half a second) or a slow host's
        // 1080p software encode is expected cost, and the encode has its own
        // report. Only the rest of an iteration counts, and an iteration that
        // built an encoder doesn't count at all.
        let mut last_iter_start = std::time::Instant::now();
        let mut slow_iterations: (u32, u64) = (0, 0);
        let mut slow_window_start: Option<std::time::Instant> = None;
        let mut last_slow_warning: Option<std::time::Instant> = None;
        let mut iter_built_encoder = false;
        let mut iter_encode_time = std::time::Duration::ZERO;
        // A rebuilt or newly attached capture starts the encoders over, as a resized stream does,
        // and its first frame decides the size the client is told.
        macro_rules! restart_for_rebuilt_capture {
            () => {{
                pending_resize = true;
                video_encoder = None;
                padded_frame = Vec::new();
                multicodec = None;
                egfx_sender = None;
                no_h264.reset();
                force_first_frame = false;
                if let Some(ref mut detector) = damage_detector_opt {
                    detector.invalidate();
                }
                // The rebuild ran inside this iteration; like an encoder's start-up, it isn't a stall.
                iter_built_encoder = true;
                // Frames the old capture delivered before it closed would report its size, so
                // they go, but one at the new capture's size is kept. With no client the
                // pipeline parks on the channel, so the new capture's first frame wakes it into
                // pending_frame, and the attach is seen only on the next pass. Clearing it there
                // lost that frame, and a compositor that sends frames only on damage (Mutter)
                // sends no other on a still desktop: The first client stayed black until
                // something on screen changed (ubu26-gnome, 2026-11-22, four starts in six).
                let new_size = handler.stream_info().first().map(|s| s.size);
                let at_new_size = |f: &VideoFrame| new_size == Some((f.width, f.height));
                pending_frame = pending_frame.take().filter(at_new_size);
                while let Ok(queued) = frame_rx.try_recv() {
                    if at_new_size(&queued) {
                        pending_frame = Some(queued);
                    }
                }
            }};
        }
        // Per-connection link handling, shared by both reset paths below. A new
        // link is a new client, perhaps on another network, so the bitrate history
        // starts over (bug 15). A reactivation keeps its link, and a client that
        // already fell back to bitmaps on it can't have gained the graphics
        // pipeline since, so it skips the EGFX gate rather than waiting out its
        // 5 s again after every resize (bug 81).
        macro_rules! adopt_connection_link {
            () => {{
                let link = handler
                    .link_generation
                    .load(std::sync::atomic::Ordering::SeqCst);
                if link != seen_link_generation {
                    seen_link_generation = link;
                    link_on_bitmaps = false;
                    debug!(
                        link,
                        "A new client: bitrate adaptation starts over from its own link"
                    );
                    bandwidth_estimator = crate::performance::BandwidthEstimator::new(
                        adaptation_config.bandwidth_window_samples,
                    );
                    encoding_adaptation =
                        self.egfx_snapshot.read().await.as_ref().map(|snapshot| {
                            crate::performance::EncodingAdaptation::new(
                                adaptation_config.clone(),
                                Arc::clone(snapshot),
                            )
                            .with_frame_rate(self.config.video.target_fps)
                        });
                } else if link_on_bitmaps {
                    egfx_gate_bypassed = true;
                    debug!(
                        link,
                        "Reactivation of a client already on bitmaps: no EGFX wait"
                    );
                }
            }};
        }
        let mut seen_attach_generation = handler
            .attach_generation
            .load(std::sync::atomic::Ordering::Acquire);
        loop {
            // A capture attached since the last iteration: the desktop session arrived after the
            // server started. Follow its primary output and start over on it.
            let attach_generation = handler
                .attach_generation
                .load(std::sync::atomic::Ordering::Acquire);
            if attach_generation != seen_attach_generation {
                seen_attach_generation = attach_generation;
                // The never-started watchdog times the new capture, not the connection: A client
                // that waited on a permission dialog was connected long before any capture
                // existed, and was reported as getting no frames 0.1 s after the attach
                // (arch-cosmiclbi, 2026-11-22, a 19 s wait).
                session_start = std::time::Instant::now();
                zero_frame_reported = false;
                if primary {
                    node_id = handler
                        .capture_node
                        .load(std::sync::atomic::Ordering::Acquire);
                    restart_for_rebuilt_capture!();
                }
            }
            let prev_iter_elapsed = last_iter_start.elapsed();
            let prev_iter_stall = prev_iter_elapsed.saturating_sub(iter_encode_time);
            let built_encoder = std::mem::take(&mut iter_built_encoder);
            let encode_ms = std::mem::take(&mut iter_encode_time).as_millis() as u64;
            if prev_iter_elapsed >= std::time::Duration::from_millis(50)
                && loop_iterations > 0
                && (built_encoder || prev_iter_stall < std::time::Duration::from_millis(50))
            {
                debug!(
                    prev_iter_ms = prev_iter_elapsed.as_millis() as u64,
                    encode_ms,
                    built_encoder,
                    loop_iterations,
                    "Display pipeline iteration slow from encoder work"
                );
            } else if prev_iter_stall >= std::time::Duration::from_millis(50) && loop_iterations > 0
            {
                let prev_iter_ms = prev_iter_stall.as_millis() as u64;
                debug!(
                    prev_iter_ms,
                    encode_ms, loop_iterations, "Display pipeline iteration slow"
                );
                if slow_window_start.is_none_or(|t| t.elapsed() >= SLOW_ITERATION_WARN_INTERVAL) {
                    slow_iterations = (0, 0);
                    slow_window_start = Some(std::time::Instant::now());
                }
                slow_iterations = (slow_iterations.0 + 1, slow_iterations.1.max(prev_iter_ms));
                if stalls_are_worth_a_warning(slow_iterations.0, slow_iterations.1)
                    && last_slow_warning.is_none_or(|t| t.elapsed() >= SLOW_ITERATION_WARN_INTERVAL)
                {
                    warn!(
                        slow = slow_iterations.0,
                        slowest_ms = slow_iterations.1,
                        loop_iterations,
                        "Display pipeline iterations over 50 ms since the last report"
                    );
                    slow_iterations = (0, 0);
                    slow_window_start = None;
                    last_slow_warning = Some(std::time::Instant::now());
                }
            }
            last_iter_start = std::time::Instant::now();

            loop_iterations += 1;
            if loop_iterations.is_multiple_of(1000) {
                if let Some(ref engine) = multicodec {
                    let stats = engine.stats();
                    debug!(
                        frames = stats.frames,
                        h264_frames = stats.h264_frames,
                        lossless_tiles = stats.lossless_tiles,
                        lossless_kb = stats.lossless_bytes / 1024,
                        refresh_tiles = stats.refresh_tiles,
                        refresh_kb = stats.refresh_bytes / 1024,
                        "Multicodec heartbeat"
                    );
                }
                debug_assert_eq!(
                    frame_drops.total(),
                    frames_dropped,
                    "every dropped frame records a reason"
                );
                if pts_interval_count > 0 {
                    let avg_ms = pts_interval_sum_ms / pts_interval_count as f64;
                    debug!(
                        "Display pipeline heartbeat: {} iterations, processed {} (egfx sent: {}), dropped {} ({}), skipped_damage {}, declined_at_capture {}, pts_interval {:.1}/{:.1}/{:.1}ms (min/avg/max, n={})",
                        loop_iterations,
                        frames_sent,
                        egfx_frames_sent,
                        frames_dropped,
                        frame_drops,
                        frames_skipped_damage,
                        handler.frame_gate.skipped(),
                        pts_interval_min_ms,
                        avg_ms,
                        pts_interval_max_ms,
                        pts_interval_count,
                    );
                    // Reset for next window
                    pts_interval_sum_ms = 0.0;
                    pts_interval_count = 0;
                    pts_interval_min_ms = f64::MAX;
                    pts_interval_max_ms = 0.0;
                } else {
                    debug!(
                        "Display pipeline heartbeat: {} iterations, processed {} (egfx sent: {}), dropped {} ({}), skipped_damage {}, declined_at_capture {}",
                        loop_iterations,
                        frames_sent,
                        egfx_frames_sent,
                        frames_dropped,
                        frame_drops,
                        frames_skipped_damage,
                        handler.frame_gate.skipped()
                    );
                }
            }

            // === CLIENT-INITIATED RESIZE ===
            // Take the pending resize request. The slot holds only the newest one.
            if let Some(ref rx) = resize_rx {
                #[cfg(feature = "wayland")]
                if handler
                    .wayland_observers
                    .rebuild
                    .restore_requested
                    .swap(false, std::sync::atomic::Ordering::AcqRel)
                {
                    if handler.restore_output_modes_with_rebuild().await {
                        restart_for_rebuilt_capture!();
                    }
                    continue;
                }
                #[cfg(feature = "wayland")]
                let recovery = handler
                    .wayland_observers
                    .rebuild
                    .recovery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                #[cfg(feature = "wayland")]
                if let Some(reply) = recovery {
                    let running = handler.rebuild_capture(None).await != RebuildOutcome::Failed;
                    if running {
                        restart_for_rebuilt_capture!();
                        if let Some(ref reporter) = *handler.health_reporter.read().await {
                            reporter.report(crate::health::HealthEvent::SessionRecovered);
                        }
                    }
                    let _ = reply.send(running);
                    continue;
                }
                #[cfg(feature = "wayland")]
                if Duration::from_millis(500) <= last_output_check.elapsed() {
                    last_output_check = std::time::Instant::now();
                    let mismatch = handler
                        .rebuilds_capture()
                        .then(|| {
                            let frame = last_frame_dims?;
                            let output = handler.primary_output_size()?;
                            (!pending_resize
                                && awaiting_output_size.is_none()
                                && output != frame
                                && output != (frame.1, frame.0))
                                .then_some((output, frame))
                        })
                        .flatten();
                    if let Some((output, frame)) = mismatch {
                        let since =
                            *output_mismatch_since.get_or_insert_with(std::time::Instant::now);
                        if OUTPUT_MISMATCH_WAIT <= since.elapsed() {
                            output_mismatch_since = None;
                            info!(
                                "The primary output is {}x{} and the capture {}x{}: rebuilding the capture",
                                output.0, output.1, frame.0, frame.1
                            );
                            if handler.rebuild_capture(None).await != RebuildOutcome::Failed {
                                restart_for_rebuilt_capture!();
                            }
                            continue;
                        }
                    } else {
                        output_mismatch_since = None;
                    }
                }

                let mut latest_resize: Option<ResizeRequest> = rx.take();

                // Mutter only reads the preferred scale when the stream's format
                // is next negotiated, so applying one takes a recreate, at the
                // current size if the client isn't also resizing.
                client_scale.observe_connection(
                    handler
                        .connection_generation
                        .load(std::sync::atomic::Ordering::SeqCst),
                );
                if let Some(percent) = handler.take_client_scale_request() {
                    client_scale.want(percent);
                }
                // Only a GNOME 50 virtual monitor can take a scale, and only its stream
                // publishes one. On a real monitor the scale is the local user's. A new
                // connection's stream may not have published yet, so the request waits.
                if client_scale.is_wanted() {
                    let size = *handler.size.read().await;
                    match handler.compositor_scale() {
                        Some(compositor_scale)
                            if latest_resize.is_none()
                                && client_scale.worth_applying(
                                    u32::from(size.width),
                                    u32::from(size.height),
                                    compositor_scale,
                                ) =>
                        {
                            latest_resize = Some(ResizeRequest {
                                monitors: vec![MonitorResize {
                                    stream_index: 0,
                                    width: size.width,
                                    height: size.height,
                                }],
                            });
                        }
                        None if frames_sent > 0 && client_scale.first_notice_of_no_scale() => {
                            info!(
                                "The client asks for a scale, but only a GNOME 50 virtual monitor \
                                 can take one; this capture keeps its own"
                            );
                        }
                        _ => {}
                    }
                }

                if let Some(req) = latest_resize {
                    info!(
                        monitor_count = req.monitors.len(),
                        "Processing client resize"
                    );

                    // On wlroots-family compositors and KWin, drive a real output mode
                    // change per requested monitor so each source output
                    // physically matches the client's requested resolution
                    // rather than only re-capturing a scaled region.
                    // Best-effort per monitor: a skip is non-fatal (the
                    // capture-side resize below still runs for the primary).
                    // Heads are matched to `stream_index` by output name
                    // (`stream_heads`); `heads()` is a map, so its order
                    // says nothing about which output is which.
                    // Where the capture can't follow the change, the primary output's change
                    // goes around a capture rebuild instead, below.
                    #[cfg(feature = "wayland")]
                    let rebuilding = self.rebuilds_capture();
                    #[cfg(feature = "wayland")]
                    let mut rebuild_target: Option<(String, i32, i32)> = None;
                    #[cfg(feature = "wayland")]
                    if self.config.display.resize_drives_output_mode
                        && capture_follows_output_mode
                        && let Some(out) = self.wayland_observers.output.get()
                    {
                        let heads = out.heads();
                        let names = self.stream_heads();
                        for monitor in &req.monitors {
                            let Some((head, info)) = names
                                .and_then(|names| names.get(monitor.stream_index))
                                .and_then(|name| heads.get_key_value(name))
                            else {
                                debug!(
                                    stream_index = monitor.stream_index,
                                    "No matching output for this monitor, skipping"
                                );
                                continue;
                            };
                            // With no known current mode the output is in a custom mode the compositor didn't
                            // announce, as Hyprland doesn't for a resolution its user configured.
                            // Its size is the one capture started at, so that is what goes back.
                            // Its rate can't be read; 0 lets the restore take an advertised mode of that size, or
                            // a custom one at 60 Hz.
                            let original = info
                                .current_mode
                                .as_ref()
                                .map(|mode| (mode.width, mode.height, mode.refresh_mhz))
                                .or_else(|| {
                                    let stream =
                                        self.stream_info().get(monitor.stream_index)?.clone();
                                    Some((
                                        i32::try_from(stream.size.0).ok()?,
                                        i32::try_from(stream.size.1).ok()?,
                                        0,
                                    ))
                                });
                            if let Some(original) = original {
                                self.wayland_observers
                                    .original_modes
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .entry(head.clone())
                                    .or_insert(original);
                            }
                            if rebuilding && monitor.stream_index == 0 {
                                rebuild_target = Some((
                                    head.clone(),
                                    i32::from(monitor.width),
                                    i32::from(monitor.height),
                                ));
                                continue;
                            }
                            match out.request_custom_mode(
                                head,
                                i32::from(monitor.width),
                                i32::from(monitor.height),
                                0,
                            ) {
                                Ok(()) => {
                                    info!(
                                        "Drove {} output '{}' (monitor {}) to {}x{}",
                                        out.backend_name(),
                                        head,
                                        monitor.stream_index,
                                        monitor.width,
                                        monitor.height
                                    );
                                    if monitor.stream_index == 0 {
                                        awaiting_output_size = Some((
                                            head.clone(),
                                            (u32::from(monitor.width), u32::from(monitor.height)),
                                            std::time::Instant::now(),
                                        ));
                                    }
                                }
                                Err(e) => debug!("Output-mode change skipped: {e:#}"),
                            }
                        }
                    }

                    // The PipeWire stream destroy/recreate sequence below only
                    // exists for a single stream: scope it to the primary
                    // monitor's requested size, matching what `resize_tx`
                    // used to always mean before multi-monitor requests were
                    // honored at all. Every monitor still got its output mode
                    // driven above regardless.
                    let Some(req) = req.monitors.iter().find(|m| m.stream_index == 0) else {
                        continue;
                    };

                    #[cfg(feature = "wayland")]
                    if let Some((head, width, height)) = rebuild_target {
                        match handler
                            .rebuild_capture(Some((head.clone(), width, height, 0)))
                            .await
                        {
                            RebuildOutcome::Running => {
                                restart_for_rebuilt_capture!();
                                awaiting_output_size = Some((
                                    head,
                                    (u32::from(req.width), u32::from(req.height)),
                                    std::time::Instant::now(),
                                ));
                            }
                            // The capture has the output's size already, so there is nothing
                            // to put back.
                            RebuildOutcome::RunningModeRefused => restart_for_rebuilt_capture!(),
                            RebuildOutcome::Failed => {}
                        }
                        continue;
                    }

                    if handler.direct_channel_mode() {
                        // Direct frame channel (portal-generic): the capture
                        // resolution follows the compositor output. The only
                        // real resize is the output-mode change
                        // attempted above; there is no PipeWire stream to
                        // recreate here. Some compositors (Hyprland) apply that
                        // mode only once they next draw, so ask for a frame.
                        #[cfg(feature = "wayland")]
                        let session = handler.wayland_observers.rebuild.session.read().clone();
                        #[cfg(feature = "wayland")]
                        if let Some(session) = session {
                            session.prompt_repaint();
                        }
                        info!(
                            "Resize to {}x{} in direct channel mode: relying on the \
                                 compositor output mode (no PipeWire stream to recreate)",
                            req.width, req.height
                        );
                        continue;
                    }

                    // 1. Destroy existing PipeWire stream. Use the live
                    // capture node — a session re-establishment may have
                    // rebound it away from the startup node in stream_info.
                    if !handler.stream_info().is_empty() {
                        let node_id = handler
                            .capture_node
                            .load(std::sync::atomic::Ordering::Relaxed);
                        let current_size = *handler.size.read().await;
                        let same_size =
                            current_size.width == req.width && current_size.height == req.height;
                        let scale_to_publish = client_scale
                            .scale_to_publish(u32::from(req.width), u32::from(req.height));
                        if let Some(scale) = scale_to_publish {
                            handler.publish_preferred_scale(node_id, scale).await;
                            client_scale.published(scale);
                        }
                        let (resp_tx, resp_rx) = std::sync::mpsc::sync_channel(1);
                        let destroy_cmd = PipeWireThreadCommand::DestroyStream {
                            stream_id: node_id,
                            response_tx: resp_tx,
                        };

                        let destroy_ok = {
                            let mgr = handler.pipewire_thread.lock().await;
                            if let Err(e) = mgr.send_command(destroy_cmd) {
                                warn!("Failed to send DestroyStream: {}", e);
                                false
                            } else {
                                match resp_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                                    Ok(Ok(())) => {
                                        info!("PipeWire stream {} destroyed for resize", node_id);
                                        // The old stream's Paused/Unconnected transitions are
                                        // queued before DestroyStream acks. The replacement
                                        // reuses the same stream id, so if they survive to the
                                        // next drain they read as the new stream disconnecting.
                                        let stale = mgr.drain_state_events().len();
                                        if stale > 0 {
                                            debug!(
                                                "Discarded {} state events from the stream torn down for resize",
                                                stale
                                            );
                                        }
                                        true
                                    }
                                    Ok(Err(e)) => {
                                        warn!("DestroyStream failed: {}", e);
                                        false
                                    }
                                    Err(_) => {
                                        warn!("DestroyStream timeout");
                                        false
                                    }
                                }
                            }
                        };

                        if destroy_ok {
                            // 2. Create new stream at requested resolution
                            let use_dmabuf_for_resize = self.use_dmabuf();
                            let stream_config = lamco_pipewire::StreamConfig {
                                // Mutter's own streams carry no serial.
                                target_serial: None,
                                name: "monitor-0".to_string(),
                                width: req.width as u32,
                                height: req.height as u32,
                                // PipeWire reuses a format that hasn't changed and
                                // Mutter is told nothing, so a scale at the same size
                                // has to come with a different frame rate.
                                framerate: if same_size && scale_to_publish.is_some() {
                                    frame_rate_nudged = !frame_rate_nudged;
                                    Self::stream_fps(&self.config)
                                        .saturating_sub(u32::from(frame_rate_nudged))
                                        .max(1)
                                } else {
                                    Self::stream_fps(&self.config)
                                },
                                use_dmabuf: use_dmabuf_for_resize,
                                buffer_count: 3,
                                preferred_format: Some(lamco_pipewire::PixelFormat::BGRx),
                                // Always false: no HardwareEncoder backend
                                // implements supports_dmabuf_import() yet, and
                                // every frame-consumption path drops DmaBuf-typed
                                // frames outright. Flipping this on today would
                                // blank the screen, not speed it up.
                                dmabuf_passthrough: false,
                            };

                            let (resp_tx2, resp_rx2) = std::sync::mpsc::sync_channel(1);
                            let create_cmd = PipeWireThreadCommand::CreateStream {
                                stream_id: node_id,
                                node_id,
                                config: stream_config,
                                response_tx: resp_tx2,
                            };

                            let create_ok = {
                                let mgr = handler.pipewire_thread.lock().await;
                                if let Err(e) = mgr.send_command(create_cmd) {
                                    warn!("Failed to send CreateStream: {}", e);
                                    false
                                } else {
                                    match resp_rx2.recv_timeout(std::time::Duration::from_secs(5)) {
                                        Ok(Ok(())) => {
                                            info!(
                                                "PipeWire stream {} recreated at {}x{}",
                                                node_id, req.width, req.height
                                            );
                                            true
                                        }
                                        Ok(Err(e)) => {
                                            warn!("CreateStream at new resolution failed: {}", e);
                                            false
                                        }
                                        Err(_) => {
                                            warn!("CreateStream timeout");
                                            false
                                        }
                                    }
                                }
                            };

                            if create_ok {
                                // Defer display update until the first frame arrives
                                // from the new stream. The compositor controls the
                                // actual output resolution — it may differ from what
                                // we requested. We use the frame's negotiated
                                // width/height to tell the RDP client the truth.
                                pending_resize = true;

                                // Reset pipeline encoder state so the first frame
                                // from the new stream triggers full re-init
                                video_encoder = None;
                                padded_frame = Vec::new();
                                multicodec = None;
                                egfx_sender = None;
                                no_h264.reset();
                                force_first_frame = false;

                                if let Some(ref mut detector) = damage_detector_opt {
                                    detector.invalidate();
                                }

                                info!(
                                    "PipeWire stream recreated - deferring display update \
                                         until first frame confirms actual resolution"
                                );
                            }
                        }
                    } else {
                        warn!("No stream_info available for resize");
                    }

                    // Skip frame processing this iteration to let reactivation proceed
                    continue;
                }
            }

            let capture_generation = handler
                .capture_generation
                .load(std::sync::atomic::Ordering::Acquire);
            if capture_generation != seen_capture_generation {
                // The stream that delivered is gone; the replacement has to
                // show it works before the never-started watchdog stands down.
                seen_capture_generation = capture_generation;
                last_avc_frame = None;
                capture_delivered = false;
            }

            // An output this connection doesn't present is still captured,
            // but nothing is encoded or sent for it. Only the newest frame
            // is kept: a damage-driven stream sends nothing while its
            // screen is still, so a connection that presents this output
            // later needs a frame already in hand to show it. Waking once
            // per interval, not per frame, keeps a busy output from taking
            // a share of the runtime that the presented one needs. This sits
            // above the PipeWire manager lock on purpose: sleeping while
            // holding it would hold up the demux that feeds every output.
            if !handler.is_presented(node_id) {
                while let Ok(frame) = frame_rx.try_recv() {
                    pending_frame = Some(frame);
                }
                tokio::time::sleep(IDLE_FRAME_WAIT).await;
                // The wait is not iteration work; every turn of an output's pipeline that no
                // client is shown counted as a 100 ms stall and warned every 30 s (two Sway
                // outputs, a one-monitor client, 2026-11-28).
                last_iter_start = std::time::Instant::now();
                continue;
            }

            let mut replayed_init = false;
            let mut reoffered_paced = false;

            // A connection's flag starts false, so a frame it was sent is what lets this engage.
            let output_requested_off = handler
                .client_output_suppressed
                .read()
                .as_ref()
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
            match output_suppression.observe(
                output_requested_off,
                frames_sent > 0,
                std::time::Instant::now(),
            ) {
                pipeline_decisions::OutputSuppressionChange::Engaged => {
                    info!("Client asked for no output: Holding frames back until it asks again");
                }
                pipeline_decisions::OutputSuppressionChange::Released => {
                    info!("Client asked for output again: Sending a full picture");
                    force_first_frame = true;
                    paced_frame_pending = true;
                }
                pipeline_decisions::OutputSuppressionChange::Unchanged => {}
            }

            let frame = {
                let thread_mgr = handler.pipewire_thread.lock().await;

                // Tags a producer publishes about the stream. Mutter puts the
                // logical monitor's scale here on a virtual-monitor stream,
                // which is the only place a scale is observable from the
                // capture side at all. Read every pass because the producer
                // republishes on change and this is live state, not setup.
                {
                    let tags = thread_mgr.stream_tags();
                    let scale = tags.get_f64("org.gnome.scale");
                    let mut current = handler.compositor_scale.write();
                    if *current != scale {
                        match scale {
                            Some(s) => info!("Compositor reports output scale {s}"),
                            None if current.is_some() => {
                                info!("Compositor stopped reporting an output scale");
                            }
                            None => {}
                        }
                        *current = scale;
                    }
                }

                // Forward PipeWire stream state changes to health monitor and sensor
                let pw_sensor = handler.pipewire_sensor.read().await.clone();
                if let Some(ref reporter) = *handler.health_reporter.read().await {
                    for event in thread_mgr.drain_state_events() {
                        let health_state = match event.state {
                            lamco_pipewire::PwStreamState::Streaming => {
                                // Notify Portal session that stream is active (input OK)
                                if let Some(ref flag) = *handler.stream_active_flag.read() {
                                    flag.store(true, std::sync::atomic::Ordering::Release);
                                }
                                if let Some(ref sensor) = pw_sensor {
                                    sensor.set_stream_state(2);
                                }
                                crate::health::VideoStreamState::Streaming
                            }
                            lamco_pipewire::PwStreamState::Paused => {
                                // Notify Portal session that stream is paused (input will fail)
                                if let Some(ref flag) = *handler.stream_active_flag.read() {
                                    flag.store(false, std::sync::atomic::Ordering::Release);
                                }
                                if let Some(ref sensor) = pw_sensor {
                                    sensor.set_stream_state(1);
                                }
                                crate::health::VideoStreamState::Paused
                            }
                            lamco_pipewire::PwStreamState::Error(ref msg) => {
                                warn!("PipeWire stream error: {}", msg);
                                // No format in common is final for this session, and the
                                // client would sit on a black picture with the desktop
                                // reported attached (niri's Flatpak on a virtio-gpu VM).
                                if msg.contains("no more input formats") {
                                    let offered = if handler.use_dmabuf() {
                                        "GPU buffers (DMA-BUF)"
                                    } else {
                                        "memory buffers"
                                    };
                                    warn!(
                                        "The desktop's screen share took none of the picture \
                                         formats this server offered ({offered}), so there is no \
                                         picture. A desktop that shares only GPU buffers can't be \
                                         shown where the CPU can't read them, as on a virtio-gpu \
                                         display without Venus."
                                    );
                                    crate::login::gate()
                                        .show_notice(super::attach::no_common_format_notice());
                                }
                                if let Some(ref sensor) = pw_sensor {
                                    sensor.set_stream_state(0);
                                }
                                crate::health::VideoStreamState::Error
                            }
                            lamco_pipewire::PwStreamState::Unconnected => {
                                capture_delivered = false;
                                // At shutdown the server closes the stream itself (rhel10-gnome-110,
                                // 2026-11-28, warned after "Server shutdown complete").
                                if handler
                                    .capture_stopping
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                {
                                    debug!("PipeWire stream closed as the server stops");
                                } else {
                                    warn!(
                                        "PipeWire stream disconnected - screen capture unavailable"
                                    );
                                    if std::env::var("WAYLAND_DISPLAY").is_err() {
                                        warn!(
                                            "WAYLAND_DISPLAY is not set - this is likely the cause"
                                        );
                                    }
                                }
                                if let Some(ref sensor) = pw_sensor {
                                    sensor.set_stream_state(0);
                                }
                                continue;
                            }
                            // Connecting is transient -- not a health event
                            lamco_pipewire::PwStreamState::Connecting => continue,
                        };
                        reporter.report(crate::health::HealthEvent::VideoStreamStateChanged {
                            state: health_state,
                        });
                    }
                }

                // A frame the producer flagged SPA_CHUNK_FLAG_CORRUPTED carries
                // untrustworthy pixels and untrustworthy per-frame metadata
                // (damage regions in particular are stale slot contents rather
                // than a fresh claim), so encoding it puts garbage on the wire.
                // Drop it here and let the None path handle the resulting gap.
                let mut frame = pending_frame.take().or_else(|| frame_rx.try_recv().ok());
                if handler.direct_channel_mode() {
                    frame = frame
                        .map(|first| latest_direct_frame(first, &mut frame_rx, last_avc_frame));
                }
                // A compositor attaches the cursor bitmap only when the shape changes, and
                // the frame it rides on may never reach process_cursor_update: Frames taken
                // before a client connects, corrupted ones and paced ones are dropped below.
                // KWin sends its first shape on the first frame of the stream, before any
                // client (backlog bug 61). Keep it, so the next cursor update sends it.
                if let Some(f) = &frame {
                    handler.remember_cursor_shape(f.meta.cursor.as_ref()).await;
                }
                let frame = match frame {
                    // KWin flags a buffer that only moves the cursor as corrupted
                    // but keeps its full size, so it arrives as a frame. Its pixels
                    // are not content, but its cursor metadata is current: apply
                    // that, and keep it out of the corrupted-frame storm count.
                    Some(f) if f.meta.cursor_only_update => {
                        handler
                            .process_cursor_update(f.meta.cursor.clone(), f.monitor_index)
                            .await;
                        None
                    }
                    Some(f) if f.flags.is_corrupted() => {
                        if corrupted_window_start.elapsed() > corrupted_window {
                            corrupted_window_start = std::time::Instant::now();
                            corrupted_window_count = 0;
                            corrupted_storm_reported = false;
                        }
                        corrupted_window_count += 1;
                        if !corrupted_storm_reported
                            && corrupted_window_count >= corrupted_storm_threshold
                        {
                            corrupted_storm_reported = true;
                            if let Some(ref reporter) = *handler.health_reporter.read().await {
                                reporter.report(crate::health::HealthEvent::VideoFramesCorrupted {
                                    count: corrupted_window_count,
                                    window_ms: corrupted_window_start.elapsed().as_millis() as u64,
                                });
                            }
                        }
                        None
                    }
                    other => other,
                };
                if frame.is_some()
                    && let Some(ref sensor) = pw_sensor
                {
                    sensor.increment_frames();
                }
                let corrupted_at_source = thread_mgr.corrupted_buffer_count();
                (frame, corrupted_at_source)
            };
            let (frame, corrupted_at_source) = frame;

            let login_open = crate::login::gate().is_open();
            if login_open {
                handler.apply_pointer_policy().await;
            }
            let frame = if login_open {
                match held_desktop.pop_first() {
                    Some((_, held)) => {
                        if let Some(live) = frame {
                            held_desktop.insert(live.monitor_index, live);
                        }
                        Some(held)
                    }
                    None => frame,
                }
            } else {
                if let Some(desktop) = frame {
                    held_desktop.insert(desktop.monitor_index, desktop);
                }
                let size = *handler.size.read().await;
                let (width, height) = (u32::from(size.width), u32::from(size.height));
                let login_frame = crate::login::gate().frame(width, height, &mut login_frame_seen);
                if login_frame.is_some() {
                    handler.show_login_pointer().await;
                }
                login_frame.map(|pixels| {
                    login_frame_id += 1;
                    VideoFrame::with_data(
                        login_frame_id,
                        width,
                        height,
                        width * 4,
                        lamco_pipewire::PixelFormat::BGRx,
                        0,
                        pixels,
                    )
                })
            };

            let mut frame = match frame {
                Some(f) => {
                    cached_is_login = !login_open;
                    // Always cache the latest frame for replay on EGFX init.
                    // Clone is cheap: VideoFrame.data is Arc<Vec<u8>>.
                    cached_frame = Some(f.clone());
                    last_frame_time = std::time::Instant::now();

                    // Track PTS intervals for heartbeat diagnostics
                    if f.pts > 0 && last_pts_nsec > 0 && f.pts > last_pts_nsec {
                        let interval_ms = (f.pts - last_pts_nsec) as f64 / 1_000_000.0;
                        pts_interval_sum_ms += interval_ms;
                        pts_interval_count += 1;
                        if interval_ms < pts_interval_min_ms {
                            pts_interval_min_ms = interval_ms;
                        }
                        if interval_ms > pts_interval_max_ms {
                            pts_interval_max_ms = interval_ms;
                        }
                    }
                    if f.pts > 0 {
                        last_pts_nsec = f.pts;
                    }

                    // Mark that we've received at least one frame
                    first_frame_received = true;
                    capture_delivered = true;
                    // A frame on the memory buffers settles it: The silent DMA-BUF was the fault.
                    #[cfg(feature = "wayland")]
                    {
                        retried_with_memory_buffers = false;
                    }

                    // A frame whose size differs from the previous one on a
                    // single-monitor stream, with no client resize pending,
                    // means the output mode changed locally. Treat it like a
                    // finished resize so the next (or current) client is told
                    // the real desktop size.
                    let frame_dims = (f.width, f.height);
                    let local_mode_change = !pending_resize
                        && handler.presented_count() == 1
                        && f.width > 0
                        && f.height > 0
                        && last_frame_dims.is_some_and(|dims| dims != frame_dims);
                    last_frame_dims = Some(frame_dims);
                    #[cfg(feature = "wayland")]
                    if let Some((head, target, since)) = &awaiting_output_size {
                        if frame_dims == *target {
                            awaiting_output_size = None;
                        } else if CAPTURE_FOLLOW_WAIT < since.elapsed() {
                            // Two different failures look the same from the frames. Only an advertised mode the
                            // compositor reports as current proves the output changed and the capture didn't follow.
                            // A custom mode can be acknowledged without taking effect (Sway on virtio-gpu reports a
                            // custom 1500x900 applied and stays 1280x800), and that is no reason to stop resizing.
                            let output_changed =
                                self.wayland_observers.output.get().is_some_and(|out| {
                                    out.heads().get(head).is_some_and(|info| {
                                        let is_target = |w: i32, h: i32| {
                                            u32::try_from(w).ok() == Some(target.0)
                                                && u32::try_from(h).ok() == Some(target.1)
                                        };
                                        info.modes
                                            .iter()
                                            .any(|mode| is_target(mode.width, mode.height))
                                            && info.current_mode.as_ref().is_some_and(|mode| {
                                                is_target(mode.width, mode.height)
                                            })
                                    })
                                });
                            if output_changed && handler.rebuildable_session().is_some() {
                                warn!(
                                    "The screen capture stayed at {}x{} after output '{head}' changed to {}x{}: \
                                     this desktop's capture doesn't follow an output mode change. Rebuilding \
                                     it, and rebuilding around later output changes",
                                    frame_dims.0, frame_dims.1, target.0, target.1
                                );
                                handler
                                    .wayland_observers
                                    .rebuild
                                    .follows_output_mode
                                    .store(false, std::sync::atomic::Ordering::Release);
                                awaiting_output_size = None;
                                if handler.rebuild_capture(None).await != RebuildOutcome::Failed {
                                    restart_for_rebuilt_capture!();
                                }
                                continue;
                            } else if output_changed {
                                warn!(
                                    "The screen capture stayed at {}x{} after output '{head}' changed to {}x{}: \
                                     this desktop's capture doesn't follow an output mode change, and this \
                                     session can't open a new one. Putting the output back and leaving it alone \
                                     for later client resizes",
                                    frame_dims.0, frame_dims.1, target.0, target.1
                                );
                                capture_follows_output_mode = false;
                            } else {
                                info!(
                                    "Output '{head}' didn't take {}x{} (the capture is still {}x{}); putting it back",
                                    target.0, target.1, frame_dims.0, frame_dims.1
                                );
                            }
                            if handler.rebuilds_capture() {
                                handler
                                    .wayland_observers
                                    .rebuild
                                    .restore_requested
                                    .store(true, std::sync::atomic::Ordering::Release);
                            } else {
                                self.restore_output_modes();
                            }
                            awaiting_output_size = None;
                        }
                    }
                    if local_mode_change {
                        info!(
                            "Output size changed on the host to {}x{}",
                            f.width, f.height
                        );
                    }

                    // Finalize deferred resize using the frame's actual
                    // dimensions (set by PipeWire param_changed negotiation)
                    if pending_resize || local_mode_change {
                        pending_resize = false;
                        let actual_w = f.width as u16;
                        let actual_h = f.height as u16;

                        {
                            let mut converter = handler.bitmap_converter.lock().await;
                            *converter = BitmapConverter::new(actual_w, actual_h);
                        }
                        handler
                            .egfx_needs_init
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        let client_active = handler
                            .client_active
                            .load(std::sync::atomic::Ordering::Relaxed);
                        if client_active && handler.is_egfx_ready().await {
                            // MS-RDPEDISP 1.3: with the graphics pipeline in
                            // use, a layout change restarts the pipeline with
                            // surface commands (the needs_init path above),
                            // not a deactivation-reactivation. mstsc keeps its
                            // graphics channel across a reactivation and never
                            // renegotiates it, so reactivating froze it.
                            let mut size = handler.size.write().await;
                            size.width = actual_w;
                            size.height = actual_h;
                        } else if client_active {
                            let told = {
                                let size = handler.size.read().await;
                                (size.width, size.height)
                            };
                            if told == (actual_w, actual_h) {
                                // The client was given this size when it connected. Telling it
                                // again had IronRDP deactivate and reactivate the session at
                                // every connection, which dropped a UDP transport still being set
                                // up and ran the display setup a second time
                                // (omarchy-hyprland-114, 2026-11-28).
                                debug!(
                                    "First frame is {actual_w}x{actual_h}, the size the client already has"
                                );
                            } else {
                                handler.update_size(actual_w, actual_h).await;
                            }
                        } else {
                            // Nobody to reactivate; the next client reads this
                            // size at connect.
                            let mut size = handler.size.write().await;
                            size.width = actual_w;
                            size.height = actual_h;
                        }

                        // `update_size` only updates the video pipeline and
                        // tells the RDP client its desktop changed size --
                        // nothing here previously refreshed the mouse's own
                        // idea of the desktop bounds. `CoordinateTransformer`
                        // is built once at connection time from the ORIGINAL
                        // `stream_info` and never touched again, so every
                        // click after a resize kept mapping through the
                        // pre-resize dimensions (`LamcoInputHandler::update_monitors`
                        // exists for exactly this and had no caller anywhere).
                        // The PipeWire recreate above only ever resizes the
                        // primary (stream_index 0); rebuild from the existing
                        // monitor list so any secondary monitors' entries are
                        // preserved unchanged.
                        // The stream's recorded size is what the next layout request is
                        // compared with. It stayed at the size the session started with, so
                        // after one resize a request for that first size read as "matches
                        // current" and was skipped: The client waited, gave up and
                        // reconnected, and was still shown the other size (COSMIC,
                        // 2026-11-27, ten resizes out of ten on two machines). A repeat of
                        // the size already in force ran a whole resize for the same reason.
                        if let Some(primary) = handler.stream_info.write().first_mut() {
                            primary.size = (u32::from(actual_w), u32::from(actual_h));
                        }

                        if let Some(ref input) = *handler.input_handler.read().await {
                            let monitors: Vec<InputMonitorInfo> = handler
                                .stream_info()
                                .iter()
                                .take(handler.presented_count())
                                .enumerate()
                                .map(|(idx, stream)| {
                                    let size = if idx == 0 {
                                        (u32::from(actual_w), u32::from(actual_h))
                                    } else {
                                        stream.size
                                    };
                                    input_monitor_info(
                                        idx,
                                        stream.node_id,
                                        stream.position,
                                        size,
                                        handler.canvas_origin(),
                                    )
                                })
                                .collect();
                            if let Err(e) = input.update_monitors(monitors).await {
                                warn!(
                                    "Failed to update mouse coordinate mapping after resize: {e}"
                                );
                            }

                            // Mirrors the same idx-0-only substitution above:
                            // the session strategy's own stream cache (used
                            // by e.g. libei to resolve the absolute-pointer
                            // offset) goes stale the same way and for the
                            // same reason `update_monitors` was needed for.
                            let streams: Vec<crate::session::strategy::StreamInfo> = handler
                                .stream_info()
                                .iter()
                                .enumerate()
                                .map(|(idx, stream)| {
                                    let (width, height) = if idx == 0 {
                                        (u32::from(actual_w), u32::from(actual_h))
                                    } else {
                                        (stream.size.0, stream.size.1)
                                    };
                                    crate::session::strategy::StreamInfo {
                                        node_id: stream.node_id,
                                        width,
                                        height,
                                        position_x: stream.position.0,
                                        position_y: stream.position.1,
                                        pipewire_serial: stream.pipewire_serial,
                                    }
                                })
                                .collect();
                            input.update_streams(streams).await;
                        }

                        info!(
                            "Resize finalized from first frame: {}x{} (compositor negotiated)",
                            actual_w, actual_h
                        );
                    }

                    // Report recovery if we previously flagged a stall or a
                    // capture that had not started
                    if video_stall_reported || zero_frame_reported {
                        video_stall_reported = false;
                        zero_frame_reported = false;
                        if let Some(ref reporter) = *handler.health_reporter.read().await {
                            reporter.report(crate::health::HealthEvent::VideoFrameResumed);
                        }
                    }

                    // Drain PipeWire frames even when no client is connected,
                    // but skip all encoding and sending to avoid wasted work
                    let client_now_active = handler
                        .client_active
                        .load(std::sync::atomic::Ordering::Relaxed);
                    if !client_now_active {
                        was_client_active = false;
                        tokio::time::sleep(tokio::time::Duration::from_millis(1)).await;
                        continue;
                    }

                    // Reset per-connection state on reconnection.
                    // The EGFX gate timeout must count from connection start,
                    // not server start — otherwise after the first 5s of uptime,
                    // every subsequent client bypasses the gate immediately and
                    // gets FastPath bitmaps instead of EGFX.
                    let generation = handler
                        .connection_generation
                        .load(std::sync::atomic::Ordering::SeqCst);
                    if !was_client_active || generation != seen_connection_generation {
                        was_client_active = true;
                        seen_connection_generation = generation;
                        session_start = std::time::Instant::now();
                        egfx_gate_bypassed = false;
                        egfx_wait_started = None;
                        egfx_was_ready = false;
                        first_frame_received = false;
                        zero_frame_reported = false;
                        frames_sent = 0;
                        output_suppression = pipeline_decisions::OutputSuppression::default();
                        frames_dropped = 0;
                        frame_drops.reset();
                        encode_failures = EncodeFailureRun::default();
                        frames_paced = 0;
                        egfx_frames_sent = 0;
                        idle_capture = pipeline_decisions::IdleCapture::default();
                        handler.frame_gate.open();
                        seen_gate_opens = handler.frame_gate.opened_count();
                        video_encoder = None;
                        padded_frame = Vec::new();
                        multicodec = None;
                        egfx_sender = None;
                        no_h264.reset();
                        compositor_hint_distrusted = false;
                        consecutive_high_divergence = 0;
                        orientation_attempted = false;
                        orientation_probe = OrientationProbe::default();
                        orientation_stage = OrientationCalibrationStage::default();
                        // New client needs fresh EGFX surface setup
                        handler
                            .egfx_needs_init
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        adopt_connection_link!();
                        info!("Pipeline state reset for new client connection");
                    }
                    debug!("Received frame from PipeWire");
                    f
                }
                None => {
                    // Stall detection: if we previously received frames (cached_frame
                    // exists) and haven't gotten one for 3+ seconds, the stream may be
                    // stuck. Static desktops normally produce no frames (damage-driven),
                    // so we only flag this after we've seen at least one frame.
                    // Damage-driven capture legitimately delivers no frames
                    // while the desktop is idle; PipeWire pauses the stream in
                    // that case and that pause is already surfaced to health.
                    // Only treat missing frames as a stall while the stream is
                    // still meant to be streaming — otherwise a static desktop
                    // flaps the session between healthy and degraded every time
                    // the user stops interacting.
                    // The compositor is producing buffers and marking every
                    // one unusable: that is not an idle desktop, it is the
                    // output being handed to direct scanout while nothing
                    // is recording it. First identified as GNOME/mutter#3903
                    // (fullscreen or maximised surface in direct scanout).
                    // Confirmed 2026-09-06 to also reproduce under KWin
                    // (kwin_wayland on aibox) with no matching upstream bug
                    // identified yet there — a separate KWin-side fault
                    // (libeis disconnecting the input client) was found in
                    // the same incident but is not established as the same
                    // cause. The warning below only cites the Mutter bug
                    // when GNOME is actually detected, rather than
                    // asserting it unconditionally.
                    //
                    // Accumulate rather than reporting one iteration's delta.
                    // This loop turns over in about a millisecond, so the
                    // delta is almost always 1 while hundreds arrive in the
                    // reporting window: the first version of this line said
                    // "1 corrupted buffers" through an episode that logged 800.
                    corrupted_since_report +=
                        corrupted_at_source.saturating_sub(corrupted_total_seen);
                    corrupted_total_seen = corrupted_at_source;
                    {
                        let client_here = handler
                            .client_active
                            .load(std::sync::atomic::Ordering::Relaxed);
                        let starved = last_frame_time.elapsed() > scanout_stall_threshold;
                        let due = last_scanout_report
                            .is_none_or(|t| t.elapsed() > scanout_report_interval);
                        // A rate, not a single buffer. Corrupted chunks also
                        // interleave at a low rate on healthy virtio/Venus
                        // sessions, and an idle desktop legitimately sends no
                        // frames for seconds, so "one stray chunk plus a quiet
                        // moment" must not be reported as a compositor fault.
                        let storming = corrupted_since_report >= scanout_corrupted_floor;
                        if client_here && starved && due && storming {
                            let stalled_ms = last_frame_time.elapsed().as_millis() as u64;
                            if let Some(ref reporter) = *handler.health_reporter.read().await {
                                reporter.report(crate::health::HealthEvent::VideoFramesCorrupted {
                                    count: corrupted_since_report.min(u64::from(u32::MAX)) as u32,
                                    window_ms: stalled_ms,
                                });
                            }
                            if matches!(
                                scanout_stall_compositor,
                                crate::compositor::CompositorType::Gnome { .. }
                            ) {
                                // Field-confirmed 2026-09-22 (fedora-gnome, v1.4.6-pre
                                // manual round): this storm also fires while the
                                // session is on `RecordArea` (`capture.gnome_record_mode`
                                // "auto"/"area"), which re-paints the stage instead of
                                // reading the scanout buffer and therefore cannot hit
                                // #3903's specific mechanism (see session_manager.rs's
                                // `RecordMode` docs). This code path doesn't currently
                                // know which capture source the live session used, so
                                // it can no longer assert #3903 as the cause -- only
                                // that the symptom matches it on GNOME. Whatever is
                                // producing corrupted buffers under RecordArea is a
                                // separate, still-open question.
                                warn!(
                                    "Compositor delivered {corrupted_since_report} corrupted buffers and no usable frame for {stalled_ms}ms: this matches the GNOME/mutter#3903 direct-scanout signature (fix: GNOME/mutter!5276), but has also been observed with the #3903-immune RecordArea capture source active, so the cause here is not confirmed. Recording usually resumes within a few seconds without intervention."
                                );
                            } else {
                                warn!(
                                    "Compositor ({scanout_stall_compositor}) delivered {corrupted_since_report} corrupted buffers and no usable frame for {stalled_ms}ms: it has handed this output to direct scanout and stopped recording for us (compositor-side capture fault). The picture is frozen until the surface leaves fullscreen or the compositor resumes recording."
                                );
                            }
                            last_scanout_report = Some(std::time::Instant::now());
                            corrupted_since_report = 0;
                        } else if due {
                            // Window closed without a storm: start the next one
                            // clean so counts cannot accumulate across minutes
                            // of healthy operation into a false report.
                            last_scanout_report = Some(std::time::Instant::now());
                            corrupted_since_report = 0;
                        }
                    }

                    let stream_streaming = handler
                        .stream_active_flag
                        .read()
                        .as_ref()
                        .is_none_or(|f| f.load(std::sync::atomic::Ordering::Acquire));
                    // A stall only matters to a connected client; after a
                    // disconnect the quiet stream is expected.
                    let client_connected = handler
                        .client_active
                        .load(std::sync::atomic::Ordering::Relaxed);
                    if stream_streaming
                        && client_connected
                        && cached_frame.is_some()
                        && !video_stall_reported
                    {
                        let elapsed = last_frame_time.elapsed();
                        if elapsed > stall_threshold {
                            video_stall_reported = true;
                            if let Some(ref reporter) = *handler.health_reporter.read().await {
                                reporter.report(crate::health::HealthEvent::VideoFrameStalled {
                                    stall_duration_ms: elapsed.as_millis() as u64,
                                });
                            }
                        }
                    }

                    // Zero-frame detection: if no frame has EVER arrived since session
                    // start, the capture protocol may be non-functional (e.g., ext-capture
                    // on a compositor with incomplete implementation).
                    //
                    // Only while a client is actually connected. The window opens when
                    // one connects, but nothing used to close it when that client left,
                    // so a client that disconnects before the first frame arrives (a
                    // scripted capture can be gone in 60ms) left the window running
                    // against a connection that no longer existed. Ten seconds later the
                    // server reported that capture had never delivered frames and drove
                    // session health to failed, with nobody watching and nothing wrong.
                    // An idle server receiving no frames is damage-driven capture working
                    // as designed, not a fault.
                    //
                    // The question is whether the stream has ever delivered, not whether
                    // this client has seen a frame yet: a static desktop sends nothing
                    // after its initial frames, and those can arrive just before the
                    // client is marked active (the reset below would forget them).
                    //
                    // And only once this connection's reset has run (below, on this
                    // same pass for a client that has just connected): until then
                    // session_start still belongs to the previous client, so a
                    // reconnect more than the threshold after the last one reported
                    // a dead capture 30 ms into the new session.
                    let client_present = handler
                        .client_active
                        .load(std::sync::atomic::Ordering::Relaxed)
                        && was_client_active
                        && handler
                            .connection_generation
                            .load(std::sync::atomic::Ordering::SeqCst)
                            == seen_connection_generation;
                    if client_present
                        && handler.is_attached()
                        && !capture_delivered
                        && !zero_frame_reported
                    {
                        let since_start = session_start.elapsed();
                        // A capture that agreed on DMA-BUF and has delivered nothing gets one
                        // more try with memory buffers before anything is reported. COSMIC on
                        // an Intel GPU takes the linear layout, runs the stream and never fills
                        // a buffer: The client had a black screen for good (GitHub issue #86).
                        // The new capture resets the watchdog, so memory buffers that deliver
                        // nothing either (a blanked display does that) are reported as before,
                        // and the choice of memory buffers is then taken back.
                        #[cfg(feature = "wayland")]
                        if since_start > zero_frame_threshold
                            && handler.use_dmabuf()
                            && handler.rebuildable_session().is_some()
                        {
                            warn!(
                                "The screen capture agreed on GPU buffers (DMA-BUF) and delivered no \
                                 frame in {} s: this desktop hands out buffers it doesn't fill. Opening \
                                 the capture again with memory buffers, and asking for them from now on \
                                 (performance.zero_copy = false asks for them from the start)",
                                since_start.as_secs()
                            );
                            super::remember_dmabuf_delivered_nothing();
                            retried_with_memory_buffers = true;
                            handler
                                .use_dmabuf
                                .store(false, std::sync::atomic::Ordering::Release);
                            session_start = std::time::Instant::now();
                            if handler.rebuild_capture(None).await != RebuildOutcome::Failed {
                                restart_for_rebuilt_capture!();
                            }
                            continue;
                        }
                        if since_start > zero_frame_threshold {
                            #[cfg(feature = "wayland")]
                            if std::mem::take(&mut retried_with_memory_buffers) {
                                info!(
                                    "Memory buffers delivered no frame either, so DMA-BUF wasn't the \
                                     cause; later captures ask for it again"
                                );
                                super::forget_dmabuf_delivered_nothing();
                            }
                            zero_frame_reported = true;
                            // The health monitor logs it, with what it may mean.
                            tracing::debug!(
                                elapsed_ms = since_start.as_millis() as u64,
                                "No video frames received since session start"
                            );
                            if let Some(ref reporter) = *handler.health_reporter.read().await {
                                reporter.report(
                                    crate::health::HealthEvent::VideoFrameNeverStarted {
                                        elapsed_ms: since_start.as_millis() as u64,
                                    },
                                );
                            }
                        }
                    }

                    // DMA-BUF zero-data is fixed at the source in lamco-pipewire
                    // ≥0.4.4 (MOD_LINEAR negotiation, lamco-admin/lamco-wayland#5),
                    // so the old detect-zeros-and-reconnect-with-MemFd fallback is gone.
                    // The virtual-GPU MemFd gate in server/mod.rs remains as defense.

                    // No fresh frame from PipeWire. Check if we should replay
                    // the cached frame for EGFX initialization.
                    //
                    // Portal ScreenCast is damage-driven: on a static desktop,
                    // try_recv_frame() returns None indefinitely. Without this
                    // replay, EGFX-ready clients never receive their first H.264
                    // frame and show a black screen until something moves.
                    let client_waiting = handler
                        .client_active
                        .load(std::sync::atomic::Ordering::Relaxed);

                    // Also reset per-connection state from the None arm,
                    // in case PipeWire hasn't delivered a frame yet
                    if !client_waiting {
                        // Client disconnected while in no-frame path
                        was_client_active = false;
                    } else if client_waiting
                        && (!was_client_active
                            || handler
                                .connection_generation
                                .load(std::sync::atomic::Ordering::SeqCst)
                                != seen_connection_generation)
                    {
                        was_client_active = true;
                        seen_connection_generation = handler
                            .connection_generation
                            .load(std::sync::atomic::Ordering::SeqCst);
                        session_start = std::time::Instant::now();
                        // A static desktop may have sent nothing for as long as
                        // the server sat idle; count a stall from this connect.
                        last_frame_time = std::time::Instant::now();
                        egfx_gate_bypassed = false;
                        egfx_wait_started = None;
                        egfx_was_ready = false;
                        first_frame_received = false;
                        zero_frame_reported = false;
                        frames_sent = 0;
                        output_suppression = pipeline_decisions::OutputSuppression::default();
                        frames_dropped = 0;
                        frame_drops.reset();
                        encode_failures = EncodeFailureRun::default();
                        frames_paced = 0;
                        paced_frame_pending = false;
                        egfx_frames_sent = 0;
                        video_encoder = None;
                        padded_frame = Vec::new();
                        multicodec = None;
                        egfx_sender = None;
                        no_h264.reset();
                        compositor_hint_distrusted = false;
                        consecutive_high_divergence = 0;
                        orientation_attempted = false;
                        orientation_probe = OrientationProbe::default();
                        orientation_stage = OrientationCalibrationStage::default();
                        handler
                            .egfx_needs_init
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        // The link check lived only in the frame path, so a client
                        // that connected to an idle desktop kept the previous
                        // client's bitrate history (bug 15).
                        adopt_connection_link!();
                        info!("Pipeline state reset for new client connection (no-frame path)");
                    }

                    let needs_init = handler
                        .egfx_needs_init
                        .load(std::sync::atomic::Ordering::Relaxed);

                    // Log EGFX readiness check periodically during reconnection wait
                    if client_waiting && needs_init && !handler.is_egfx_ready().await {
                        static EGFX_WAIT_COUNTER: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(0);
                        let count =
                            EGFX_WAIT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if count.is_multiple_of(200) {
                            // Log every ~1 second (200 * 5ms)
                            let has_tx = handler.server_event_tx.read().await.is_some();
                            let has_handle = handler.gfx_server_handle.read().await.is_some();
                            let state_ready = handler.gfx_handler_state.as_ref().is_some_and(|s| {
                                s.is_ready.load(std::sync::atomic::Ordering::Acquire)
                            });
                            debug!(
                                "⏳ EGFX not ready (wait #{count}): tx={has_tx}, handle={has_handle}, state_ready={state_ready}"
                            );
                        }
                    }

                    // Replay the cached frame once the EGFX channel is ready.
                    // Codec choice (AVC vs. the V8/uncompressed fallback) is
                    // decided in the same negotiation call that sets is_ready,
                    // so by the time is_egfx_ready() is true the codec is
                    // already settled — this is not a race to wait out.
                    //
                    // A prior version of this gate also required
                    // is_avc_supported(), reasoning that would avoid redundant
                    // replays during codec negotiation. It instead permanently
                    // starved every client without AVC of the initial
                    // frame: those clients never set is_avc_supported(), so on a
                    // desktop idle enough that PipeWire never emits a live frame
                    // within the 10s zero-frame window (damage-driven capture
                    // legitimately produces nothing while nothing changes on
                    // screen), the session was declared dead before anything
                    // downstream ever ran. This was issue #57's real mechanism:
                    // not a stream-teardown race, but this gate silently
                    // excluding non-AVC clients from ever reaching the frame
                    // that would have satisfied the health check.
                    //
                    // needs_init is cleared as soon as this replayed frame
                    // reaches either setup path downstream (the AVC branch or
                    // the V8/uncompressed branch), so a single replay per
                    // connection is enough; this does not reopen the redundant-
                    // replay concern the AVC gate was trying to address.
                    let egfx_ready = handler.is_egfx_ready().await;
                    // A client that never opens the EGFX channel at all (no
                    // DVC, no H.264 decode — plain screenshot/automation
                    // clients) never flips is_egfx_ready, and on an idle
                    // desktop the damage-driven capture gives the FastPath
                    // bitmap path no frame either. Such a client renders
                    // nothing but its own blank framebuffer until the first
                    // real damage. Once the EGFX gate deadline has passed
                    // without readiness, replay the cached frame for it too.
                    // Marking first_frame_received lets the gate's bypass
                    // condition fire on this replayed frame, so it actually
                    // reaches the bitmap path; the V8/legacy path then clears
                    // egfx_needs_init, so this fires once per connection.
                    let legacy_gate_settled = !egfx_ready
                        && egfx_wait_over(
                            handler.client_offered_egfx(),
                            session_start.elapsed(),
                            egfx_timeout,
                        );
                    // Before login only the login form may be replayed, never
                    // a desktop frame cached from earlier; after it, never
                    // the form.
                    let replayable = cached_frame
                        .as_ref()
                        .filter(|_| login_open != cached_is_login);
                    if client_waiting && needs_init && (egfx_ready || legacy_gate_settled) {
                        if let Some(cached) = replayable {
                            let legacy_replay = legacy_gate_settled;
                            if legacy_replay {
                                first_frame_received = true;
                                info!(
                                    "📦 Replaying cached frame for legacy (non-EGFX) client init ({}x{}, frame {})",
                                    cached.width, cached.height, cached.frame_id
                                );
                            } else {
                                info!(
                                    "📦 Replaying cached frame for EGFX init ({}x{}, frame {})",
                                    cached.width, cached.height, cached.frame_id
                                );
                            }
                            replayed_init = true;
                            let mut replay = cached.clone();
                            // Its damage list says what changed before this client
                            // connected, and the bitmap converter sends only the listed
                            // rectangles when a frame carries any. A compositor that
                            // reports damage (KWin) would leave the client with the last
                            // changed strip and nothing else. With no list the converter
                            // sends the whole frame.
                            if legacy_replay {
                                replay.damage_regions.clear();
                            }
                            // Its cursor is the compositor's from before this client.
                            // An id 0 then (the pointer hidden, or elsewhere) would hide
                            // the new client's pointer until the next cursor report.
                            if replay
                                .meta
                                .cursor
                                .as_ref()
                                .is_some_and(|cursor| cursor.id == 0)
                            {
                                replay.meta.cursor = None;
                            }
                            replay
                        } else {
                            // No cached frame yet (server just started, PipeWire
                            // hasn't delivered any frames). Wait for first frame.
                            tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
                            continue;
                        }
                    } else if let Some(cached) = replayable
                        && client_waiting
                        && !needs_init
                        && video_encoder
                            .as_ref()
                            .is_some_and(VideoEncoder::is_periodic_idr_due)
                        // The refresh is not paced, and it stays due until it
                        // is encoded: offered while the encoder is throttled or
                        // IronRDP holds sends back, it was dropped and offered
                        // again at once, thousands of times a second until the
                        // client caught up.
                        && !egfx_throttled(&handler)
                        && !egfx_sender
                            .as_ref()
                            .is_some_and(EgfxFrameSender::is_backpressured)
                    {
                        // The periodic refresh clears anything the client
                        // got wrong (a region pixel-diff judged unchanged, a
                        // decoder glitch). It rode on new frames, so on a
                        // still screen it never came and artifacts stayed
                        // until something moved.
                        trace!("Periodic refresh from the cached frame {}", cached.frame_id);
                        reoffered_paced = true;
                        let mut replay = cached.clone();
                        // Only the picture is refreshed. Its cursor was handled when
                        // the frame came; replayed, it would report a pointer the
                        // compositor has since moved, hidden or taken to a monitor
                        // the client isn't shown.
                        replay.meta.cursor = None;
                        replay
                    } else if let Some(cached) = replayable
                        && client_waiting
                        && paced_frame_pending
                        && !needs_init
                        // Asked here rather than below: the gate spends its slot
                        // when it says yes, and cloning a frame only to have it
                        // paced out again would copy megabytes every millisecond.
                        && if adaptive_fps_enabled {
                            adaptive_fps.should_capture_frame()
                        } else {
                            frame_regulator.should_send_frame()
                        }
                    {
                        trace!("Re-offering held-back frame {}", cached.frame_id);
                        reoffered_paced = true;
                        cached.clone()
                    } else if !client_waiting {
                        // Nothing to send to anyone: park on the channel instead of
                        // waking every 5 ms. A client connecting without a new frame
                        // is still noticed within IDLE_FRAME_WAIT.
                        match tokio::time::timeout(IDLE_FRAME_WAIT, frame_rx.recv()).await {
                            Ok(Some(frame)) => pending_frame = Some(frame),
                            Ok(None) => tokio::time::sleep(IDLE_FRAME_WAIT).await,
                            Err(_) => {}
                        }
                        // The wait is not iteration work; keep it out of the
                        // slow-iteration warning.
                        last_iter_start = std::time::Instant::now();
                        continue;
                    } else if login_open && !paced_frame_pending {
                        // A client on a still desktop: wait for the next frame instead of
                        // waking every 5 ms, which was 200 wakeups a second with nothing
                        // to do. A frame wakes this at once; the periodic refresh and
                        // connection changes are seen within CLIENT_IDLE_WAIT.
                        match tokio::time::timeout(CLIENT_IDLE_WAIT, frame_rx.recv()).await {
                            Ok(Some(frame)) => pending_frame = Some(frame),
                            Ok(None) => tokio::time::sleep(CLIENT_IDLE_WAIT).await,
                            Err(_) => {}
                        }
                        last_iter_start = std::time::Instant::now();
                        continue;
                    } else if !login_open
                        && !paced_frame_pending
                        && !crate::login::gate().has_form()
                    {
                        // A notice stands in for the desktop: It changes only when the desktop
                        // session moves on, so there are no keystrokes to keep up with.
                        tokio::time::sleep(CLIENT_IDLE_WAIT).await;
                        last_iter_start = std::time::Instant::now();
                        continue;
                    } else {
                        // A held-back frame waits for its pacing slot, and the login
                        // screen redraws on keystrokes, so these keep the short tick.
                        tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
                        continue;
                    }
                }
            };

            // The init replay must reach the setup path to clear
            // egfx_needs_init; paced out, it is replayed again on the next
            // iteration, dozens of times before a pacing slot opens.
            //
            // The newest picture stays in `cached_frame`, which is what goes out on release.
            if output_suppression.holds_frames() && !replayed_init {
                tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
                last_iter_start = std::time::Instant::now();
                continue;
            }
            let should_process = replayed_init
                || reoffered_paced
                || if adaptive_fps_enabled {
                    adaptive_fps.should_capture_frame()
                } else {
                    frame_regulator.should_send_frame()
                };

            if !should_process {
                paced_frame_pending = true;
                frames_paced += 1;
                if frames_paced.is_multiple_of(30) {
                    let current_fps = if adaptive_fps_enabled {
                        adaptive_fps.current_fps()
                    } else {
                        30
                    };
                    info!(
                        "Frame rate regulation: paced {} frames, sent {}, target_fps={}",
                        frames_paced, frames_sent, current_fps
                    );
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(1)).await;
                continue;
            }
            paced_frame_pending = false;

            // === ORIENTATION SELF-CALIBRATION ===
            // See orientation_calibration.rs. Only engages for
            // frame_transform="auto" (the default); any explicit
            // override keeps winning outright via resolve_transform's
            // existing precedence below, completely unaffected by any
            // of this. Drives at most one stage transition per loop
            // iteration, reusing frames already flowing through this
            // loop rather than fetching any new ones -- the whole
            // sequence completes in well under a second once a client
            // is connected and the stream is producing frames at its
            // native rate. A cache hit or a failed/unavailable probe
            // both set `orientation_attempted = true` so this costs at
            // most a few iterations per connection either way.
            if self.config.display.frame_transform == "auto" && !orientation_attempted {
                let compositor_name = self.service_registry.compositor_name().to_string();
                match &orientation_stage {
                    OrientationCalibrationStage::Idle => {
                        if let Some(cached) =
                            orientation_calibration::read_cached_transform(&compositor_name)
                                .and_then(|s| {
                                    orientation_calibration::config_string_to_transform_value(&s)
                                })
                        {
                            info!(
                                "Orientation calibration: applying cached result ({})",
                                orientation_calibration::transform_value_to_config_string(cached)
                            );
                            orientation_probe.locked_transform = Some(cached);
                            orientation_attempted = true;
                        } else if let Some(ref input) = *self.input_handler.read().await
                            && matches!(
                                input.capture_cursor_mode(),
                                Some(
                                    crate::session::strategy::CursorMode::Metadata
                                        | crate::session::strategy::CursorMode::Hidden
                                )
                            )
                        {
                            // The probe diffs the cursor glyph in the pixels; a capture
                            // that carries the cursor as metadata (Mutter always does)
                            // or hides it would only warp the pointer for nothing.
                            info!(
                                "Orientation calibration: skipped, the capture does not paint the cursor ({:?})",
                                input.capture_cursor_mode()
                            );
                            orientation_attempted = true;
                        } else if let Some(ref input) = *self.input_handler.read().await {
                            // Single monitor: follow the live (possibly
                            // rebound) capture node, matching this
                            // connection's one PerConnection-reestablishment
                            // path. Multiple monitors: capture_node cannot
                            // represent more than one node, so use this
                            // pipeline task's own fixed node id -- correct
                            // today since multi-monitor PerConnection
                            // rebind isn't implemented (each monitor keeps
                            // its startup node for the life of the
                            // connection).
                            let stream_id = if self.presented_count() <= 1 {
                                self.capture_node.load(std::sync::atomic::Ordering::Relaxed)
                            } else {
                                node_id
                            };
                            let away = orientation_calibration::away_reference_point(
                                frame.width,
                                frame.height,
                            );
                            if input
                                .warp_pointer_absolute(stream_id, away.0, away.1)
                                .await
                                .is_ok()
                            {
                                info!(
                                    "Orientation calibration: probe started, warped cursor to ({}, {}) [away reference]",
                                    away.0, away.1
                                );
                                orientation_stage = OrientationCalibrationStage::WarpedAway {
                                    since: std::time::Instant::now(),
                                };
                            } else {
                                debug!(
                                    "Orientation calibration: pointer injection unavailable, \
                                         keeping metadata-trust behavior for this connection"
                                );
                                orientation_attempted = true;
                            }
                        } else {
                            orientation_attempted = true;
                        }
                    }
                    OrientationCalibrationStage::WarpedAway { since }
                        if since.elapsed() >= orientation_calibration::CALIBRATION_SETTLE =>
                    {
                        if let lamco_pipewire::FrameBuffer::Memory(before) = &frame.buffer {
                            let away = orientation_calibration::away_reference_point(
                                frame.width,
                                frame.height,
                            );
                            let margin = orientation_calibration::CALIBRATION_CORNER_MARGIN;
                            let expected = (margin, margin);
                            if let Some(ref input) = *self.input_handler.read().await {
                                // See the WarpedAway match arm above for
                                // why this branches on monitor count.
                                let stream_id = if self.presented_count() <= 1 {
                                    self.capture_node.load(std::sync::atomic::Ordering::Relaxed)
                                } else {
                                    node_id
                                };
                                if input
                                    .warp_pointer_absolute(stream_id, expected.0, expected.1)
                                    .await
                                    .is_ok()
                                {
                                    info!(
                                        "Orientation calibration: captured away-reference frame, warped cursor to ({}, {}) [calibration corner]",
                                        expected.0, expected.1
                                    );
                                    orientation_stage =
                                        OrientationCalibrationStage::WarpedToCorner {
                                            before: std::sync::Arc::clone(before),
                                            away,
                                            expected,
                                            since: std::time::Instant::now(),
                                        };
                                } else {
                                    orientation_attempted = true;
                                }
                            } else {
                                orientation_attempted = true;
                            }
                        }
                    }
                    OrientationCalibrationStage::WarpedToCorner {
                        before,
                        away,
                        expected,
                        since,
                    } if since.elapsed() >= orientation_calibration::CALIBRATION_SETTLE => {
                        if let lamco_pipewire::FrameBuffer::Memory(after) = &frame.buffer {
                            let clusters = orientation_calibration::locate_cursor_diff_clusters(
                                before,
                                after,
                                frame.width,
                                frame.height,
                                frame.stride,
                                4,
                            );
                            let matched = orientation_calibration::evaluate_sample(
                                *away,
                                *expected,
                                &clusters,
                                frame.width,
                                frame.height,
                            );
                            info!(
                                "Orientation calibration: sample result — diff clusters={:?}, matched_transform={:?}",
                                clusters, matched
                            );
                            match orientation_probe.record_sample(matched) {
                                Some(locked) => {
                                    info!(
                                        "Orientation calibration locked: {} (compositor={}, {}x{})",
                                        orientation_calibration::transform_value_to_config_string(
                                            locked
                                        ),
                                        compositor_name,
                                        frame.width,
                                        frame.height
                                    );
                                    orientation_attempted = true;
                                    orientation_stage = OrientationCalibrationStage::Done;
                                    if let Err(e) = orientation_calibration::write_cached_transform(
                                        &compositor_name,
                                        frame.width,
                                        frame.height,
                                        locked,
                                    ) {
                                        warn!(
                                            "Orientation calibration: failed to persist result: {}",
                                            e
                                        );
                                    }
                                }
                                None if orientation_probe.budget_exhausted() => {
                                    info!(
                                        "Orientation calibration: no lock after {} samples, keeping metadata orientation for this connection",
                                        orientation_probe.samples_taken()
                                    );
                                    orientation_attempted = true;
                                    orientation_stage = OrientationCalibrationStage::Done;
                                }
                                None => {
                                    debug!(
                                        "Orientation calibration: sample inconclusive, retrying"
                                    );
                                    orientation_stage = OrientationCalibrationStage::default();
                                }
                            }
                        }
                    }
                    // Settle window not elapsed yet for WarpedAway/
                    // WarpedToCorner, or Done -- nothing to do this
                    // iteration.
                    _ => {}
                }
            }

            // === BUFFER TRANSFORM ===
            // Apply orientation correction to the raw pixel data BEFORE
            // it enters either the EGFX or bitmap/RemoteFX path. Both paths
            // consume the same frame data, so the transform must happen here.
            let transform_value = orientation_probe.locked_transform.unwrap_or_else(|| {
                let mut v =
                    resolve_transform(&self.config.display.frame_transform, frame.transform());
                if v == 0 && frame.is_bottom_up() {
                    v = 6; // vertical flip for negative stride
                }
                v
            });
            if transform_value != 0 {
                if handler.direct_channel_mode() {
                    // The rectangles are in the original buffer's coordinates.
                    frame.damage_regions.clear();
                }
                let pixel_data = match &frame.buffer {
                    lamco_pipewire::FrameBuffer::Memory(data) => data,
                    lamco_pipewire::FrameBuffer::DmaBuf(_) => {
                        tracing::warn!("Cannot transform DMA-BUF frame on CPU");
                        continue;
                    }
                };
                let (transformed, new_w, new_h, new_stride) = apply_frame_transform(
                    pixel_data,
                    frame.width,
                    frame.height,
                    frame.stride,
                    transform_value,
                    4,
                );
                frame = VideoFrame {
                    buffer: lamco_pipewire::FrameBuffer::Memory(std::sync::Arc::new(transformed)),
                    width: new_w,
                    height: new_h,
                    stride: new_stride,
                    ..frame
                };
            }

            handler
                .process_cursor_update(frame.meta.cursor.clone(), frame.monitor_index)
                .await;

            frames_sent += 1;
            let elapsed_since_log = last_processing_log.elapsed();
            if frames_sent.is_multiple_of(30)
                || frames_sent < 10
                || elapsed_since_log >= processing_log_interval
            {
                let activity = if adaptive_fps_enabled {
                    format!(
                        " [activity={:?}, fps={}]",
                        adaptive_fps.activity_level(),
                        adaptive_fps.current_fps()
                    )
                } else {
                    String::new()
                };
                // frame.frame_id is the PipeWire node id, the same for every frame of a
                // stream, so the count that tells frames apart is `sent`.
                info!(
                    "🎬 Processing frames from stream {} ({}x{}) - sent: {} (egfx: {}), dropped: {}{}",
                    frame.frame_id,
                    frame.width,
                    frame.height,
                    frames_sent,
                    egfx_frames_sent,
                    frames_dropped,
                    activity
                );
                last_processing_log = std::time::Instant::now();
            }

            // === WAIT FOR EGFX ===
            // Suppress output until EGFX is ready OR timeout expires.
            // Sending bitmap before EGFX establishes can cause display conflicts
            // when ResetGraphics clears the client's framebuffer. However, if EGFX
            // never becomes ready (no DVC, channel failure, etc.), we must fall
            // through to FastPath bitmap — otherwise the client gets zero frames.
            if !egfx_gate_bypassed && !handler.is_egfx_ready().await {
                // Timed from when the gate first held a frame, or from when the channel went
                // away after being up, not from the connect: a session's length isn't a wait.
                let waited = egfx_wait_started
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed();
                let offered_egfx = handler.client_offered_egfx();
                if first_frame_received && egfx_wait_over(offered_egfx, waited, egfx_timeout) {
                    egfx_gate_bypassed = true;
                    link_on_bitmaps = true;
                    // The channel closes as a client leaves; that isn't a failure to report.
                    let leaving = !handler
                        .client_active
                        .load(std::sync::atomic::Ordering::Relaxed);
                    if offered_egfx && leaving {
                        debug!("EGFX channel gone as the client leaves; no bitmap fallback needed");
                    } else if offered_egfx && egfx_was_ready {
                        warn!(
                            "EGFX channel lost during the session ({:.1}s without it); sending FastPath bitmaps",
                            waited.as_secs_f64()
                        );
                    } else if offered_egfx {
                        warn!(
                            "EGFX not ready after {:.1}s, bypassing gate for FastPath bitmap delivery",
                            waited.as_secs_f64()
                        );
                    }
                } else {
                    frames_dropped += 1;
                    frame_drops.record(FrameDropReason::EgfxNotReady);
                    if frames_dropped.is_multiple_of(30) {
                        let reason = handler.egfx_wait_reason().await;
                        debug!("⏳ {} (dropped {} frames)", reason, frames_dropped);
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(1)).await;
                    continue;
                }
            } else if !egfx_gate_bypassed {
                egfx_wait_started = None;
                egfx_was_ready = true;
            }

            // === EGFX/H.264 PATH ===
            // Only enter H.264 path when client supports AVC codec AND EGFX is
            // actually ready (not bypassed due to timeout). V8 clients (no AVC)
            // and clients where EGFX timed out skip this block entirely and fall
            // through to the FastPath bitmap path.
            //
            // Load egfx_needs_init but DON'T clear it yet for AVC clients.
            // If encoder or surface creation fails, we need the flag to stay
            // true so the next frame retries initialization. The flag is only
            // cleared on successful setup (egfx_sender populated).
            //
            // Always load the real value, even when the gate is bypassed:
            // every consumer below that cares about `egfx_gate_bypassed` (the
            // AVC setup block, the V8/EGFX-uncompressed block) already gates
            // itself independently on `!egfx_gate_bypassed`, but the
            // non-EGFX-client clear below needs the true flag state to ever
            // fire for a bypassed (legacy, no-EGFX-channel) client. Hardcoding
            // this to `false` when bypassed used to mean that clear could
            // never run, so `egfx_needs_init` stayed stuck true forever and
            // the cached-frame replay above re-fired on every loop iteration
            // — an unbounded busy loop that starved the connection's own I/O.
            let mut needs_init = handler
                .egfx_needs_init
                .load(std::sync::atomic::Ordering::SeqCst);

            // `egfx_needs_init` is shared across every monitor's pipeline
            // task. Whichever monitor's surface setup succeeds first clears
            // it -- correct for the single-monitor case (one task, one
            // flag), but for N>1 it would otherwise let one monitor's
            // success permanently mask another monitor's still-failed setup
            // (that other task would never see `needs_init` true again and
            // would stop retrying). Fold in this task's own `egfx_sender`
            // state so a monitor without a sender keeps attempting setup
            // independently of what the other monitors' tasks have done.
            if self.presented_count() > 1 {
                needs_init = needs_init || egfx_sender.is_none();
            }

            // L2 FIX: stress-triggered early IDR.
            // When the rolling-window drop rate exceeds threshold and the
            // encoder hasn't emitted an IDR recently, ask it for one. The
            // working theory is that under sustained drop pressure, late-
            // arriving P-slices accumulate decoder-side desync risk; an
            // unprompted IDR breaks the prediction chain and forces a
            // clean reference, reducing the probability that mstsc's
            // decoder gives up and triggers the L1 recovery sequence.
            //
            // Cooldown prevents flapping: after a stress-triggered IDR,
            // we wait stress_cooldown_ms before evaluating again.
            if video_encoder.is_some() {
                let now = std::time::Instant::now();
                let window_elapsed_ms = now.duration_since(stress_window_start).as_millis() as u64;
                if window_elapsed_ms >= stress_window_ms {
                    let dropped_in_window =
                        frames_dropped.saturating_sub(stress_window_dropped_at_start);
                    let sent_in_window = frames_sent.saturating_sub(stress_window_sent_at_start);
                    let cooldown_elapsed_ms =
                        now.duration_since(stress_last_trigger).as_millis() as u64;
                    let ms_since_last_idr = video_encoder
                        .as_ref()
                        .map_or(u64::MAX, VideoEncoder::ms_since_last_idr);

                    let stress_eval = pipeline_decisions::evaluate_stress_idr_trigger(
                        dropped_in_window,
                        sent_in_window,
                        stress_drop_rate_threshold,
                        cooldown_elapsed_ms,
                        stress_cooldown_ms,
                        ms_since_last_idr,
                        stress_min_idr_gap_ms,
                    );
                    let drop_rate = stress_eval.drop_rate;
                    let should_trigger = stress_eval.should_trigger;

                    if should_trigger {
                        if let Some(ref mut enc) = video_encoder {
                            enc.request_idr();
                        }
                        warn!(
                            drop_rate = drop_rate,
                            dropped_in_window,
                            sent_in_window,
                            ms_since_last_idr,
                            cooldown_elapsed_ms,
                            "EGFX L2 STRESS-IDR: drop rate exceeded threshold — early IDR requested to break P-slice chain"
                        );
                        stress_last_trigger = now;

                        // L3: shrink aux-omission interval while stress is active.
                        // Only meaningful for AVC444 (AVC420 has no aux), and
                        // only the first trigger captures the original value to
                        // restore later.
                        if let Some(VideoEncoder::Avc444(ref mut enc444)) = video_encoder
                            && !stress_active
                        {
                            let prev = enc444.aux_max_interval();
                            stress_original_aux_interval = prev;
                            let shrunk = (prev / 2).max(5);
                            enc444.set_aux_max_interval(shrunk);
                            warn!(
                                from = prev,
                                to = shrunk,
                                "EGFX L3 STRESS-AUX: shrinking aux-omission interval until stress clears"
                            );
                            stress_active = true;
                        }
                    }

                    // L3: restore aux-omission interval after recovery period.
                    let since_last_trigger_ms =
                        now.duration_since(stress_last_trigger).as_millis() as u64;
                    if stress_active && since_last_trigger_ms > stress_recovery_ms {
                        if let Some(VideoEncoder::Avc444(ref mut enc444)) = video_encoder
                            && stress_original_aux_interval > 0
                            && enc444.aux_max_interval() != stress_original_aux_interval
                        {
                            enc444.set_aux_max_interval(stress_original_aux_interval);
                            info!(
                                restored_to = stress_original_aux_interval,
                                since_last_trigger_ms,
                                "EGFX L3: stress cleared, aux-omission interval restored to baseline"
                            );
                        }
                        stress_active = false;
                        stress_original_aux_interval = 0;
                    }

                    // Slide the window forward
                    stress_window_start = now;
                    stress_window_dropped_at_start = frames_dropped;
                    stress_window_sent_at_start = frames_sent;
                }
            }

            // L1 FIX: mid-session CapsAdvertise re-init.
            // If LamcoGraphicsHandler::capabilities_advertise saw a second
            // CapsAdvertise from the client (decoder-recovery sequence),
            // we tear down the surface state via IronRDP's resize() and
            // then proceed through the normal needs_init path to recreate
            // the encoder + surface and emit a fresh IDR.
            //
            // KNOWN LIMITATION (multi-monitor): this clears `reset_graphics_sent`
            // inside the *shared* GraphicsPipelineServer, not `egfx_surface_map`.
            // Every monitor task independently redoes setup_egfx_surface() below,
            // but egfx_surface_map's staleness check only compares the
            // GfxServerHandle's identity (unchanged here) -- it won't detect that
            // the crate cleared surface state, so multi-monitor sessions would
            // try to reuse now-invalid cached surface IDs after this fires.
            // Single-monitor is unaffected (no surface cache in that path at
            // all). Not fixed here: this recovery sequence is itself narrow,
            // hard-won production behavior for a specific mstsc decoder bug,
            // and reproducing it to verify a multi-monitor-aware fix needs a
            // real client hitting that exact CapsAdvertise storm -- not
            // available in this environment. Flagged rather than guessed at.
            let needs_full_reinit = if let Some(ref state) = handler.gfx_handler_state {
                state
                    .needs_full_reinit
                    .swap(false, std::sync::atomic::Ordering::AcqRel)
            } else {
                false
            };
            if needs_full_reinit {
                // L1 RE-INIT — upstream ironrdp-egfx has now silently cleared
                // server-side surface/frame state and re-armed reset_graphics_sent
                // inside handle_capabilities_advertise (no DeleteSurface PDU emitted,
                // because mstsc has already cleared its own state on its side).
                // All we need to do downstream is force the standard needs_init
                // path to run: recreate the H.264 encoder and call
                // setup_egfx_surface() to issue CreateSurface + MapSurfaceToOutput.
                // ResetGraphics will auto-emit from create_surface() since the
                // upstream change cleared reset_graphics_sent.
                //
                // Previous attempt called server.resize(w, h) here. That emitted
                // DeleteSurface(id=0) before ResetGraphics — but the client had
                // already cleared surface 0 from its own state on CapsAdvertise,
                // so it treated the stray DeleteSurface as a protocol violation
                // and TCP RST'd within 27ms. Lesson: client-initiated re-init
                // expects only ResetGraphics + CreateSurface + MapSurfaceToOutput,
                // not the server-initiated DeleteSurface sequence used by resize().
                warn!(
                    "EGFX L1 RE-INIT: client re-advertised caps mid-session — \
                         upstream cleared server state; signaling display loop to \
                         recreate encoder + surface and emit fresh IDR"
                );
                handler
                    .egfx_needs_init
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                needs_init = true;

                // L1+L2 INTERACTION FIX: reset the L2 stress detector's
                // rolling window to baseline. Without this, the
                // accumulated frames_dropped from BEFORE the re-init
                // continues to count, immediately re-triggering L2 on
                // Frame #1 — yielding two IDRs back-to-back (the L1
                // forced first-frame IDR and L2's stress-IDR). Observed
                // in round 5 log: 17 stress IDRs fired in the 19.5s
                // post-reinit window, contributing to mstsc decoder
                // giving up.
                let now = std::time::Instant::now();
                stress_window_start = now;
                stress_window_dropped_at_start = frames_dropped;
                stress_window_sent_at_start = frames_sent;
                stress_last_trigger = now;
                if stress_active {
                    info!(
                        "EGFX L1 RE-INIT: also resetting L2 stress state \
                             (was active, would have over-triggered on Frame #1)"
                    );
                    stress_active = false;
                    stress_original_aux_interval = 0;
                }

                // Note: SharedHandlerState.has_surface / primary_surface_id are
                // ALREADY reset by LamcoGraphicsHandler::capabilities_advertise
                // when the re-advertise was detected — see egfx/handler.rs. No
                // additional reset needed here.
            }

            let is_avc = !egfx_gate_bypassed && handler.is_avc_supported().await;
            let is_egfx = !egfx_gate_bypassed && handler.is_egfx_ready().await;
            if needs_init {
                // The surface is about to be created afresh, empty on the client.
                no_h264.reset();
            }
            if needs_init && !is_avc && !is_egfx {
                // Non-EGFX client: clear flag, no EGFX setup needed
                handler
                    .egfx_needs_init
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }

            if is_avc {
                if needs_init {
                    // Reset encoder and sender for fresh client
                    // (Previous client's state is stale)
                    video_encoder = None;
                    padded_frame = Vec::new();
                    multicodec = None;
                    egfx_sender = None;
                    no_h264.reset();

                    // Invalidate damage detector to clear previous frame buffer
                    // This ensures first frame comparison returns 100% damage
                    if let Some(ref mut detector) = damage_detector_opt {
                        detector.invalidate();
                        info!("🔄 Damage detector invalidated for reconnection");
                    }

                    info!("🎬 EGFX channel ready - initializing H.264 encoder (needs_init=true)");
                    iter_built_encoder = true;

                    // Calculate aligned dimensions first (needed for encoder and surface)
                    use crate::egfx::align_to_16;
                    let aligned_width = align_to_16(frame.width as u32) as u16;
                    let aligned_height = align_to_16(frame.height as u32) as u16;

                    // Create H.264 encoder with resolution-appropriate level
                    // Use config values for quality settings and color space
                    let color_space = ColorSpaceConfig::from_config(
                        &self.config.egfx.color_matrix,
                        &self.config.egfx.color_range,
                        aligned_width as u32,
                        aligned_height as u32,
                    );

                    // HDR awareness: when the source output is in an HDR mode
                    // its pixels are PQ/HLG-encoded and get squashed to 8-bit
                    // SDR by the RDP path. Surface it here; PQ->SDR
                    // tone-mapping is the encode-side follow-up.
                    #[cfg(feature = "wayland")]
                    if let Some(obs) = self.wayland_observers.color.get()
                        && obs.any_hdr()
                    {
                        warn!(
                            "⚠️  Source output is HDR (PQ/HLG); encoding to 8-bit SDR \
                                 without tone-mapping — colors will be off until tone-mapping lands"
                        );
                    }

                    let content_mode =
                        H264ContentMode::from_config(&self.config.egfx.h264_content_mode)
                            .unwrap_or(H264ContentMode::Camera);
                    let config = EncoderConfig {
                        content_mode,
                        bitrate_kbps: self.config.egfx.h264_bitrate,
                        max_fps: self.config.video.target_fps as f32,
                        enable_skip_frame: true,
                        width: Some(aligned_width),
                        height: Some(aligned_height),
                        color_space: Some(color_space),
                        qp_min: self.config.egfx.qp_min,
                        qp_max: self.config.egfx.qp_max,
                        encoder_threads: self.config.performance.encoder_threads as u16,
                    };
                    let threads_desc = if self.config.performance.encoder_threads == 0 {
                        "auto".to_string()
                    } else {
                        self.config.performance.encoder_threads.to_string()
                    };
                    info!(
                        "🎬 H.264 encoder config: {}kbps, {}fps, QP[{}-{}], threads={}, color={}, content={:?}",
                        self.config.egfx.h264_bitrate,
                        self.config.video.target_fps,
                        self.config.egfx.qp_min,
                        self.config.egfx.qp_max,
                        threads_desc,
                        color_space.description(),
                        content_mode
                    );

                    // Determine codec based on config preference and client capabilities
                    // Config codec setting: "auto", "avc420", "avc444"
                    let client_supports_avc444 = if let Some(ref state) = handler.gfx_handler_state
                    {
                        state
                            .is_avc444_enabled
                            .load(std::sync::atomic::Ordering::Acquire)
                    } else {
                        false
                    };

                    // Resolve codec preference from config
                    let codec_pref = self.config.egfx.codec.to_lowercase();
                    let (avc444_enabled, codec_reason) = pipeline_decisions::resolve_avc444_enabled(
                        &codec_pref,
                        client_supports_avc444,
                        self.config.egfx.avc444_enabled,
                    );
                    info!("{codec_reason}");

                    // Mixed frames carry AVC420 beside ClearCodec; only
                    // clients at EGFX 10.4 or later are promised to decode
                    // that (MS-RDPEGFX 2.2.3.7).
                    let client_mixes_codecs = handler.gfx_handler_state.as_ref().is_some_and(|s| {
                        s.client_mixes_codecs
                            .load(std::sync::atomic::Ordering::Acquire)
                    });
                    let use_multicodec = self.config.egfx.multicodec.enabled && client_mixes_codecs;
                    if self.config.egfx.multicodec.enabled && !client_mixes_codecs {
                        info!(
                            "Multicodec: this client cannot take mixed frames (needs EGFX 10.4+ \
                             with AVC420); sending H.264 only"
                        );
                    }
                    let avc444_enabled = if use_multicodec && avc444_enabled {
                        info!("Multicodec: using AVC420 for the H.264 part of mixed frames");
                        false
                    } else {
                        avc444_enabled
                    };

                    // Build encoder diagnostics ONCE per encoder construction.
                    // Wrapped in Arc so both encoders (AVC444 / AVC420 fallback)
                    // can share a single dump-file and single self-test decoder.
                    // None when both config flags are off — zero per-frame cost.
                    let encoder_diagnostics: Option<
                        std::sync::Arc<crate::egfx::encode_diagnostics::EncodeDiagnostics>,
                    > = {
                        let cfg = &self.config.diagnostics;
                        let need = cfg.dump_h264_to.is_some() || cfg.decode_self_test;
                        if need {
                            match crate::egfx::encode_diagnostics::EncodeDiagnostics::new(
                                cfg.dump_h264_to.as_deref(),
                                cfg.decode_self_test,
                            ) {
                                Ok(d) => {
                                    info!("🔬 Encoder diagnostics: {}", d.summary());
                                    Some(std::sync::Arc::new(d))
                                }
                                Err(e) => {
                                    warn!(
                                        "Encoder diagnostics requested but init failed: {e:#} — continuing without"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    };

                    // With hardware encoding on and fallback_to_software = false, a failed
                    // hardware encoder must not quietly become OpenH264: the client gets
                    // RemoteFX Progressive instead, as it does when no H.264 encoder exists.
                    let software_h264_allowed = !self.config.hardware_encoding.enabled
                        || self.config.hardware_encoding.fallback_to_software;

                    if avc444_enabled {
                        // Try AVC444 first (premium 4:4:4 chroma), preferring
                        // a hardware encoder when enabled and available (only
                        // backends with encode_nv12 qualify — VA-API today),
                        // falling back to software otherwise.
                        #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
                        let avc444_result = if self.config.hardware_encoding.enabled {
                            match Avc444Encoder::new_hardware(
                                config.clone(),
                                &self.config.hardware_encoding,
                            ) {
                                Ok(enc) => {
                                    info!(
                                        "✅ AVC444 using {} hardware encoder for {}×{}",
                                        enc.backend_name(),
                                        aligned_width,
                                        aligned_height
                                    );
                                    Ok(enc)
                                }
                                Err(e) if !software_h264_allowed => {
                                    if !std::mem::replace(&mut hw_encoder_fallback_warned, true) {
                                        warn!(
                                            "Hardware AVC444 unavailable ({e:?}) and hardware_encoding.fallback_to_software is false; no software H.264"
                                        );
                                    }
                                    Err(e)
                                }
                                Err(e) => {
                                    if std::mem::replace(&mut hw_encoder_fallback_warned, true) {
                                        debug!(
                                            "Hardware AVC444 unavailable ({e:?}); using software AVC444"
                                        );
                                    } else if hardware_expected {
                                        warn!(
                                            "Hardware AVC444 unavailable ({e:?}); using software AVC444"
                                        );
                                    } else {
                                        info!(
                                            "No hardware encoder on this machine ({e}); using software AVC444"
                                        );
                                    }
                                    Avc444Encoder::new(config.clone())
                                }
                            }
                        } else {
                            Avc444Encoder::new(config.clone())
                        };
                        #[cfg(not(any(
                            feature = "vaapi",
                            feature = "nvenc",
                            feature = "vulkan-video"
                        )))]
                        let avc444_result = Avc444Encoder::new(config.clone());

                        match avc444_result {
                            Ok(mut encoder) => {
                                // Wire aux omission config from EgfxConfig
                                encoder.configure_aux_omission(
                                    self.config.egfx.avc444_enable_aux_omission,
                                    self.config.egfx.avc444_max_aux_interval,
                                    self.config.egfx.avc444_aux_change_threshold,
                                    self.config.egfx.avc444_force_aux_idr_on_return,
                                );
                                // Wire periodic IDR config for artifact recovery
                                encoder
                                    .configure_periodic_idr(self.config.egfx.periodic_idr_interval);
                                encoder.set_diagnostics(encoder_diagnostics.clone());

                                video_encoder = Some(VideoEncoder::Avc444(Box::new(encoder)));
                                info!(
                                    "✅ AVC444 encoder initialized for {}×{} (4:4:4 chroma)",
                                    aligned_width, aligned_height
                                );
                            }
                            Err(e) => {
                                if std::mem::replace(&mut no_h264_warned, true) {
                                    debug!("Failed to create AVC444 encoder: {e:?}; trying AVC420");
                                } else {
                                    warn!("Failed to create AVC444 encoder: {e:?}; trying AVC420");
                                }
                                // Fall through to AVC420 (software only when allowed)
                                let avc420_fallback = if software_h264_allowed {
                                    Avc420Encoder::new(config)
                                } else {
                                    Err(e)
                                };
                                match avc420_fallback {
                                    Ok(mut encoder) => {
                                        encoder.configure_periodic_idr(
                                            self.config.egfx.periodic_idr_interval,
                                        );
                                        encoder.set_diagnostics(encoder_diagnostics.clone());
                                        video_encoder = Some(VideoEncoder::Avc420(encoder));
                                        info!(
                                            "✅ AVC420 encoder initialized for {}×{} (4:2:0 fallback)",
                                            aligned_width, aligned_height
                                        );
                                    }
                                    Err(e) => {
                                        if std::mem::replace(&mut no_h264_warned, true) {
                                            debug!("Failed to create AVC420 encoder: {e:?}");
                                        } else {
                                            warn!(
                                                "Failed to create AVC420 encoder: {e:?}; EGFX frames go out as RemoteFX Progressive"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        // Use AVC420 (standard 4:2:0 chroma), preferring a
                        // hardware encoder when enabled and available.
                        #[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
                        let avc420_result = if self.config.hardware_encoding.enabled {
                            match Avc420Encoder::new_hardware(
                                config.clone(),
                                &self.config.hardware_encoding,
                            ) {
                                Ok(enc) => {
                                    info!(
                                        "✅ AVC420 using {} hardware encoder",
                                        enc.backend_name()
                                    );
                                    Ok(enc)
                                }
                                Err(e) if !software_h264_allowed => {
                                    if !std::mem::replace(&mut hw_encoder_fallback_warned, true) {
                                        warn!(
                                            "Hardware AVC420 unavailable ({e:?}) and hardware_encoding.fallback_to_software is false; no software H.264"
                                        );
                                    }
                                    Err(e)
                                }
                                Err(e) => {
                                    if std::mem::replace(&mut hw_encoder_fallback_warned, true) {
                                        debug!(
                                            "Hardware AVC420 unavailable ({e:?}); using software AVC420"
                                        );
                                    } else if hardware_expected {
                                        warn!(
                                            "Hardware AVC420 unavailable ({e:?}); using software AVC420"
                                        );
                                    } else {
                                        info!(
                                            "No hardware encoder on this machine ({e}); using software AVC420"
                                        );
                                    }
                                    Avc420Encoder::new(config)
                                }
                            }
                        } else {
                            Avc420Encoder::new(config)
                        };
                        #[cfg(not(any(
                            feature = "vaapi",
                            feature = "nvenc",
                            feature = "vulkan-video"
                        )))]
                        let avc420_result = Avc420Encoder::new(config);

                        match avc420_result {
                            Ok(mut encoder) => {
                                encoder
                                    .configure_periodic_idr(self.config.egfx.periodic_idr_interval);
                                encoder.set_diagnostics(encoder_diagnostics.clone());
                                video_encoder = Some(VideoEncoder::Avc420(encoder));
                                info!(
                                    "✅ AVC420 encoder initialized for {}×{} (aligned)",
                                    aligned_width, aligned_height
                                );
                            }
                            Err(e) => {
                                if std::mem::replace(&mut no_h264_warned, true) {
                                    debug!("Failed to create H.264 encoder: {e:?}");
                                } else {
                                    warn!(
                                        "Failed to create H.264 encoder: {e:?}; EGFX frames go out as RemoteFX Progressive"
                                    );
                                }
                            }
                        }
                    }
                    drop(encoder_diagnostics);

                    // Create EGFX surface regardless of encoder availability.
                    // Once EGFX is negotiated every frame goes through the
                    // graphics channel (clients in EGFX mode ignore FastPath
                    // bitmaps): H.264 with an encoder, RemoteFX Progressive
                    // without one.
                    if video_encoder.is_none() {
                        info!(
                            "No H.264 encoder available, sending EGFX frames as RemoteFX Progressive"
                        );
                    }

                    // Publish the active encoder backend to the shared snapshot
                    // so D-Bus/GUI telemetry reports it instead of an empty
                    // string. Runs on encoder (re)creation, not per frame.
                    if let Some(ref enc) = video_encoder {
                        let backend = enc.backend_name();
                        if let Some(handle) = self.encoder_state.read().await.as_ref() {
                            let mut slot = handle.write();
                            match slot.as_mut() {
                                Some(existing) => backend.clone_into(&mut existing.backend),
                                None => {
                                    *slot = Some(crate::health::performance::EncoderSnapshot {
                                        backend: backend.to_owned(),
                                        ..Default::default()
                                    });
                                }
                            }
                        }
                    }
                    if let Some(sender) = handler
                        .setup_egfx_surface(node_id, frame.width, frame.height)
                        .await
                    {
                        egfx_sender = Some(sender);
                        handler
                            .egfx_needs_init
                            .store(false, std::sync::atomic::Ordering::SeqCst);
                        force_first_frame = true;
                        info!("EGFX surface setup complete (AVC path)");
                        multicodec = (use_multicodec
                            && matches!(video_encoder, Some(VideoEncoder::Avc420(_))))
                        .then(|| {
                            info!(
                                "Multicodec: mixed frames on for this client ({}x{})",
                                aligned_width, aligned_height
                            );
                            crate::multicodec::MulticodecEngine::new(
                                self.config.egfx.multicodec.clone(),
                                aligned_width as u16,
                                aligned_height as u16,
                            )
                        });
                    }
                }

                // Try to send via EGFX H.264 if encoder is available
                if let (Some(encoder), Some(sender)) = (&mut video_encoder, &egfx_sender) {
                    // CLOSED-LOOP FLOW CONTROL (Layer 4 / GrdRdpGfxFrameController equivalent)
                    // — see src/egfx/flow_controller.rs.
                    //
                    // Before encoding the next frame, ask the flow controller whether
                    // we should pause. The controller engages throttling when unacked
                    // frame count exceeds an RTT-adaptive threshold (avoiding client
                    // decoder saturation that causes mstsc to give up under load).
                    //
                    // Throttle path: drop the frame at the encoder boundary, log
                    // periodically so operators can see flow control engaged.
                    // Break a stalled throttle: if the client has not acked
                    // within frame_ack_timeout, the flow controller drops the
                    // outstanding frames and resumes, and we force an IDR so
                    // the decoder resyncs. Without this a client decode hiccup
                    // (or a dropped ack) freezes the session permanently.
                    let ack_timeout =
                        std::time::Duration::from_millis(handler.config.egfx.frame_ack_timeout);
                    let (recovered_ms, throttle) = handler
                        .gfx_handler_state
                        .as_ref()
                        .and_then(|s| {
                            s.flow_controller.lock().ok().map(|mut fc| {
                                (fc.check_ack_timeout(ack_timeout), fc.should_throttle())
                            })
                        })
                        .unwrap_or((None, false));
                    if let Some(stalled_ms) = recovered_ms {
                        warn!(
                            stalled_ms,
                            "EGFX: frame-ack stall past timeout — resumed encoder, \
                                 forcing IDR to resync client"
                        );
                        encoder.request_idr();
                        if let Some(ref reporter) = *handler.health_reporter.read().await {
                            reporter
                                .report(crate::health::HealthEvent::VideoAckStalled { stalled_ms });
                        }
                    }
                    if throttle {
                        frames_dropped += 1;
                        frame_drops.record(FrameDropReason::AckStallThrottle);
                        if frames_dropped.is_multiple_of(60)
                            && let Some(ref s) = handler.gfx_handler_state
                            && let Ok(fc) = s.flow_controller.lock()
                        {
                            info!(
                                unacked = fc.unacked_count(),
                                activate_th = fc.activate_th(),
                                avg_rtt_us = fc.avg_rtt().as_micros() as u64,
                                state = ?fc.state(),
                                "EGFX L4 flow controller: throttling encoder \
                                 (waiting for client to drain unacked frames)"
                            );
                        }
                        continue;
                    }

                    use crate::egfx::align_to_16;

                    let timestamp_ms = pipeline_decisions::compute_timestamp_ms(
                        frame.pts,
                        frames_sent,
                        self.config.video.target_fps,
                    );

                    // Extract CPU-resident pixel data.
                    // DMA-BUF passthrough frames (future) will take a different path
                    // through the hardware encoder directly.
                    let pixel_data = match &frame.buffer {
                        lamco_pipewire::FrameBuffer::Memory(data) => std::sync::Arc::clone(data),
                        lamco_pipewire::FrameBuffer::DmaBuf(_) => {
                            trace!("Skipping DMA-BUF frame in software encode path");
                            frames_dropped += 1;
                            frame_drops.record(FrameDropReason::DmaBufUnsupported);
                            continue;
                        }
                    };

                    // PipeWire sometimes sends zero-size buffers
                    let expected_size = (frame.width * frame.height * 4) as usize;
                    if pixel_data.len() < expected_size {
                        trace!(
                            "Skipping invalid frame: size={}, expected={} for {}×{}",
                            pixel_data.len(),
                            expected_size,
                            frame.width,
                            frame.height
                        );
                        frames_dropped += 1;
                        frame_drops.record(FrameDropReason::InvalidFrameSize);
                        continue;
                    }

                    // HDR -> SDR tone mapping (opt-in). When enabled and the
                    // source output is HDR, convert the captured PQ/HLG
                    // pixels to SDR before damage detection and encode, in a
                    // fresh buffer (the PipeWire buffer is shared, so it
                    // cannot be mutated in place).
                    #[cfg(feature = "wayland")]
                    let pixel_data = if self.config.display.hdr_tone_mapping
                        && let Some(obs) = self.wayland_observers.color.get()
                        && let Some((transfer, peak)) = obs.hdr_source()
                        && let Some(src) = hdr_source_transfer(transfer)
                    {
                        let mut toned = pixel_data.as_ref().clone();
                        crate::egfx::tone_map::tonemap_bgrx_in_place(&mut toned, src, peak);
                        std::sync::Arc::new(toned)
                    } else {
                        pixel_data
                    };

                    // === DAMAGE DETECTION (Config-controlled) ===
                    // Detect which regions changed since the last frame
                    // Skip encoding entirely if nothing changed (huge bandwidth savings)
                    //
                    // CRITICAL: Bypass damage detection when:
                    // 1. Periodic IDR is due (clear ghost artifacts)
                    // 2. First frame after initialization (reconnecting clients need immediate display)
                    let periodic_idr_due = encoder.is_periodic_idr_due();
                    let force_full_frame = periodic_idr_due || force_first_frame;
                    let first_frame_forced = force_first_frame;

                    if force_first_frame {
                        info!("📺 Forcing first frame after init (IDR will be sent)");
                        force_first_frame = false;
                    }

                    // Decided once per iteration, before the skip/continue points
                    // below, so the compositor-hint probe and the log block it
                    // feeds agree on the same frame. See last_telemetry_log's
                    // declaration for why this is time- not frame-count-gated.
                    let should_log_telemetry =
                        last_telemetry_log.elapsed() >= telemetry_log_interval;

                    // Which source produced damage_regions this frame — logged
                    // periodically below so activity-classification behavior can be
                    // correlated with the Wayland damage protocol in use (compositor
                    // hints differ in reported granularity between e.g. wlr-screencopy
                    // and ext-image-copy-capture-v1; see adaptive_fps.rs module docs).
                    let mut damage_source = "forced";
                    // Periodic pixel-diff cross-check against compositor-hint damage,
                    // populated only on the same 60-frame cadence as the debug log below.
                    let mut compositor_vs_pixel_diff: Option<f32> = None;

                    let mut damage_regions = if force_full_frame {
                        // A gap after an IDR must compare against the IDR, even
                        // when the picture has reverted to its pre-IDR contents.
                        if handler.direct_channel_mode()
                            && let Some(detector) = &mut damage_detector_opt
                        {
                            detector.update_reference(&pixel_data);
                        }
                        // Force full frame - either periodic IDR or first frame after init
                        if periodic_idr_due {
                            debug!(
                                "Forcing full frame for periodic IDR (bypassing damage detection)"
                            );
                        }
                        vec![DamageRegion::full_frame(frame.width, frame.height)]
                    } else if use_compositor_hints
                        && !frame.damage_regions.is_empty()
                        && !compositor_hint_distrusted
                    {
                        // Compositor-provided damage (authoritative, zero CPU cost --
                        // as long as it's trustworthy; see the calibration probe below).
                        // Use PipeWire damage hints from wlr-screencopy or ext-image-copy-capture.
                        damage_source = "compositor-hint";
                        let hint_regions: Vec<DamageRegion> = frame
                            .damage_regions
                            .iter()
                            .map(|r| DamageRegion::from(*r))
                            .collect();
                        if let Some(ref mut detector) = damage_detector_opt {
                            if should_log_telemetry && calibrate_compositor_hints {
                                // Calibration probe: run the real pixel-diff detector
                                // instead of the cheap reference-only update, so we can
                                // measure how far this compositor's damage hints diverge
                                // from an actual pixel diff. detect() updates the
                                // reference frame as a side effect, same as
                                // update_reference() would have -- this is not extra
                                // drift, just a ~2-3ms probe once every ~2s.
                                let probe_regions =
                                    detector.detect(&pixel_data, frame.width, frame.height);
                                let pixel_diff_ratio = pipeline_decisions::compute_damage_ratio(
                                    &probe_regions,
                                    frame.width,
                                    frame.height,
                                );
                                let hint_ratio = pipeline_decisions::compute_damage_ratio(
                                    &hint_regions,
                                    frame.width,
                                    frame.height,
                                );
                                compositor_vs_pixel_diff = Some(pixel_diff_ratio);

                                let divergence_pp = (hint_ratio - pixel_diff_ratio) * 100.0;
                                let eval = pipeline_decisions::evaluate_compositor_trust(
                                    divergence_pp,
                                    consecutive_high_divergence,
                                    self.config
                                        .damage_tracking
                                        .compositor_hint_distrust_threshold_pp,
                                    self.config
                                        .damage_tracking
                                        .compositor_hint_distrust_consecutive_samples,
                                );
                                consecutive_high_divergence = eval.new_consecutive_count;
                                if eval.should_distrust {
                                    compositor_hint_distrusted = true;
                                    // Informational, as the health monitor treats the same event:
                                    // pixel-diff keeps the video correct at a higher detection cost.
                                    info!(
                                        "🎯 Compositor damage hints distrusted for this connection: \
                                             {} consecutive probes diverged >{:.1}pp from pixel-diff \
                                             (last sample: hint={:.1}% pixel-diff={:.1}%). \
                                             Switching to pixel-diff as primary damage source.",
                                        eval.new_consecutive_count,
                                        self.config
                                            .damage_tracking
                                            .compositor_hint_distrust_threshold_pp,
                                        hint_ratio * 100.0,
                                        pixel_diff_ratio * 100.0,
                                    );
                                    if let Some(ref reporter) =
                                        *handler.health_reporter.read().await
                                    {
                                        reporter.report(
                                                crate::health::HealthEvent::CompositorDamageHintsDistrusted {
                                                    divergence_pp: divergence_pp.abs(),
                                                },
                                            );
                                    }
                                }
                            } else {
                                // Keep DamageDetector reference frame synchronized for
                                // seamless fallback, without the cost of a full diff.
                                detector.update_reference(&pixel_data);
                            }
                        }
                        hint_regions
                    } else if let Some(ref mut detector) = damage_detector_opt {
                        // Fallback: pixel-diff damage detection (SIMD, ~2-3ms at 1080p).
                        // Reached either because the compositor sent no hint at all, or
                        // because the calibration probe proved this connection's hints
                        // untrustworthy (see compositor_hint_distrusted above).
                        damage_source = if compositor_hint_distrusted {
                            "pixel-diff-distrust"
                        } else {
                            "pixel-diff"
                        };
                        detector.detect(&pixel_data, frame.width, frame.height)
                    } else {
                        // Damage tracking disabled - use full frame
                        damage_source = "disabled";
                        vec![DamageRegion::full_frame(frame.width, frame.height)]
                    };

                    if force_full_frame {
                        carried_damage.clear();
                    } else {
                        damage_regions.append(&mut carried_damage);
                    }

                    let damage_ratio = pipeline_decisions::compute_damage_ratio(
                        &damage_regions,
                        frame.width,
                        frame.height,
                    );

                    if let Some(interval) = idle_capture_interval {
                        let cursor = frame
                            .meta
                            .cursor
                            .as_ref()
                            .map(|c| (c.id, c.position.0, c.position.1));
                        let cursor_moved = cursor != last_cursor;
                        last_cursor = cursor;
                        let opens = handler.frame_gate.opened_count();
                        if opens != seen_gate_opens {
                            // Opened from outside (client input): start counting again.
                            seen_gate_opens = opens;
                            idle_capture = pipeline_decisions::IdleCapture::default();
                        }
                        // The periodic keyframe is the server's own refresh and skips damage
                        // detection, so it says nothing about whether the picture changed. Taken
                        // for a change, it put a still desktop's capture back to full rate every
                        // 5 s (cosmic-comp streams continuously: 4.4% of a core, 2.8% without
                        // the keyframe). The next captured frame decides instead, against the
                        // detector's baseline, which the forced frame left alone.
                        let advice = if periodic_idr_due && !first_frame_forced {
                            pipeline_decisions::GateAdvice::Keep
                        } else {
                            idle_capture.observe(
                                damage_regions.is_empty() && !force_full_frame,
                                cursor_moved,
                            )
                        };
                        match advice {
                            pipeline_decisions::GateAdvice::Close => {
                                info!(
                                    "Desktop is still: taking one captured frame per {} ms until it changes",
                                    interval.as_millis()
                                );
                                handler.frame_gate.close_to(interval);
                            }
                            pipeline_decisions::GateAdvice::Open => {
                                if handler.frame_gate.is_closed() {
                                    debug!(
                                        "Desktop changed: capture back to full rate ({} frames declined while still)",
                                        handler.frame_gate.skipped()
                                    );
                                }
                                handler.frame_gate.open();
                                seen_gate_opens = handler.frame_gate.opened_count();
                            }
                            pipeline_decisions::GateAdvice::Keep => {}
                        }
                    }

                    if adaptive_fps_enabled {
                        if health_aware_backoff {
                            let live_freeze = handler
                                .health_subscriber
                                .read()
                                .await
                                .as_ref()
                                .is_some_and(|s| {
                                    matches!(
                                        &s.current().video,
                                        crate::health::SubsystemHealth::Degraded(reason)
                                            if reason.contains("direct-scanout freeze")
                                                || reason.contains("frame-ack stall")
                                    )
                                });
                            // Only measured strain caps the rate. A software-rendered
                            // compositor alone used to pin every virtio VM at min_fps
                            // for the whole session with plenty of encode headroom left.
                            let ceiling =
                                live_freeze.then_some(self.config.performance.adaptive_fps.min_fps);
                            adaptive_fps.set_health_ceiling(ceiling);
                        }
                        adaptive_fps.update(damage_ratio);
                    }

                    // A settled H.264 tile waiting for its lossless refresh,
                    // or AVC444 chroma the client doesn't have yet, needs a
                    // frame even when nothing on screen changed. Chroma left
                    // out of a luma-only frame is owed only once the screen
                    // is still: that frame sends it alone, and while things
                    // move the next frames are coming anyway.
                    let refresh_due = multicodec.as_ref().is_some_and(|engine| {
                        engine.refresh_due(std::time::Instant::now(), multicodec_rtt(&handler))
                    }) || encoder.aux_refresh_pending()
                        || (damage_regions.is_empty() && encoder.chroma_refresh_pending());

                    // Bypass latency governor for forced frames (init IDR, periodic IDR).
                    // The governor may skip based on timing, but forced frames MUST be sent
                    // immediately -- the client has no display content without them.
                    if !force_full_frame && !refresh_due {
                        let encoding_decision = latency_governor.should_encode_frame(damage_ratio);
                        match encoding_decision {
                            EncodingDecision::Skip => {
                                carried_damage = damage_regions;
                                paced_frame_pending = true;
                                frames_dropped += 1;
                                frame_drops.record(FrameDropReason::GovernorSkip);
                                continue;
                            }
                            EncodingDecision::WaitForMore => {
                                carried_damage = damage_regions;
                                paced_frame_pending = true;
                                continue;
                            }
                            EncodingDecision::EncodeNow
                            | EncodingDecision::EncodeKeepalive
                            | EncodingDecision::EncodeBatch
                            | EncodingDecision::EncodeTimeout => {}
                        }
                    }

                    if damage_regions.is_empty() && !refresh_due {
                        frames_skipped_damage += 1;
                        if frames_skipped_damage.is_multiple_of(100)
                            && let Some(ref detector) = damage_detector_opt
                        {
                            let stats = detector.stats();
                            debug!(
                                "🎯 Damage tracking: {} frames skipped (no change), {:.1}% bandwidth saved",
                                frames_skipped_damage,
                                stats.bandwidth_reduction_percent()
                            );
                        }
                        if adaptive_fps_enabled {
                            adaptive_fps.update(0.0);
                        }
                        continue;
                    }

                    if should_log_telemetry {
                        last_telemetry_log = std::time::Instant::now();
                        if let Some(ref detector) = damage_detector_opt {
                            let stats = detector.stats();
                            debug!(
                                "🎯 Damage: {} regions, {:.1}% of frame, avg {:.1}ms detection, source={damage_source}",
                                damage_regions.len(),
                                damage_ratio * 100.0,
                                stats.avg_detection_time_ms
                            );
                        }
                        if let Some(pixel_diff_ratio) = compositor_vs_pixel_diff {
                            let delta_pct = (damage_ratio - pixel_diff_ratio) * 100.0;
                            debug!(
                                "🎯 Damage source cross-check: compositor-hint={:.1}% pixel-diff={:.1}% delta={delta_pct:+.1}pp",
                                damage_ratio * 100.0,
                                pixel_diff_ratio * 100.0
                            );
                        }
                        if adaptive_fps_enabled {
                            debug!(
                                "🎛️ Adaptive FPS: activity={:?}, fps={}, latency_mode={:?}, damage_source={damage_source}",
                                adaptive_fps.activity_level(),
                                adaptive_fps.current_fps(),
                                latency_governor.mode()
                            );
                            if let Some(ref state) = *self.fps_state.read().await {
                                let fps_stats = adaptive_fps.stats();
                                let mut snap = state.write();
                                snap.enabled = true;
                                snap.current_fps = adaptive_fps.current_fps();
                                snap.activity_level =
                                    format!("{:?}", adaptive_fps.activity_level());
                                snap.damage_source = damage_source.to_string();
                                snap.frames_processed = fps_stats.frames_processed;
                                snap.frames_skipped = fps_stats.frames_skipped;
                                snap.time_at_static = fps_stats.time_at_static;
                                snap.time_at_low = fps_stats.time_at_low;
                                snap.time_at_medium = fps_stats.time_at_medium;
                                snap.time_at_high = fps_stats.time_at_high;
                            }
                        }
                    }

                    // MS-RDPEGFX REQUIRES 16-pixel alignment
                    // Frame from PipeWire may not be aligned (e.g., 800×600)
                    // Must align dimensions AND pad frame data
                    // (Transform already applied above, before the EGFX/bitmap fork)
                    let aligned_width = align_to_16(frame.width);
                    let aligned_height = align_to_16(frame.height);

                    let frame_data: &[u8] =
                        if aligned_width != frame.width || aligned_height != frame.height {
                            Self::pad_frame_to_aligned(
                                &mut padded_frame,
                                &pixel_data,
                                frame.width,
                                frame.height,
                                aligned_width,
                                aligned_height,
                            );
                            &padded_frame
                        } else {
                            &pixel_data
                        };

                    // Update adaptive QP and bitrate from client feedback
                    // (queue depth) and network signals (RTT, bandwidth)
                    // before encoding.
                    if let Some(ref mut adapt) = encoding_adaptation {
                        let qp = adapt.adapted_qp();
                        sender.set_qp(qp);
                        // The metablock QP above is only a label; the encoder
                        // itself follows through a raised minimum QP.
                        encoder.set_qp_floor(adapt.qp_floor(qp));

                        let effective_rtt_ms = handler
                            .gfx_handler_state
                            .as_ref()
                            .and_then(|s| s.flow_controller.lock().ok())
                            .map_or(0, |fc| fc.effective_rtt().as_millis() as u32);
                        // Generation first, with Acquire, then the figure, as
                        // IronRDP documents: it stores the figure and then
                        // bumps the generation with Release. Read the other
                        // way round, a window that completes between the two
                        // reads pairs the old figure with the new generation,
                        // and the new figure is then dropped as a repeat.
                        let bandwidth_generation = {
                            let guard = handler.autodetect_bandwidth_generation.read().await;
                            guard
                                .as_ref()
                                .map_or(0, |h| h.load(std::sync::atomic::Ordering::Acquire))
                        };
                        let raw_bandwidth_kbps = {
                            let guard = handler.autodetect_bandwidth.read().await;
                            guard.as_ref().and_then(|h| {
                                let v = h.load(std::sync::atomic::Ordering::Relaxed);
                                (v != u32::MAX).then_some(v)
                            })
                        };
                        // This call site is only reached when there's a real
                        // frame to send (the no-damage branch bails out
                        // earlier), so reaching here already means demand
                        // existed right now — see BandwidthEstimator's doc.
                        bandwidth_estimator.note_frame_sent();
                        let filtered_bandwidth_kbps =
                            bandwidth_estimator.observe(bandwidth_generation, raw_bandwidth_kbps);
                        // The ceiling `adapted_bitrate_kbps` derives from this
                        // clamps hard and immediately (`target.min(ceiling)`),
                        // while AIMD's own recovery back up is a slow ~5%/tick
                        // climb -- so trusting a ceiling backed by only the
                        // very first measurement window (often low: nothing
                        // large had been sent yet) can pin bitrate down for
                        // most of a session. Withhold it from adaptation
                        // until it's backed by enough samples to plausibly
                        // reflect the link's real peak, not just its first
                        // quiet window; RTT-based congestion control alone
                        // (now floor-gated against sub-noise jitter) is a
                        // safe fallback during that warm-up. Telemetry still
                        // shows the provisional estimate as it forms.
                        let min_trusted_samples = usize::try_from(
                            self.config.egfx.encoding_adaptation.bandwidth_min_samples,
                        )
                        .unwrap_or(usize::MAX);
                        let trusted_bandwidth_kbps = (bandwidth_estimator.sample_count()
                            >= min_trusted_samples)
                            .then_some(filtered_bandwidth_kbps)
                            .flatten();
                        let bitrate_kbps =
                            adapt.adapted_bitrate_kbps(effective_rtt_ms, trusted_bandwidth_kbps);
                        encoder.set_bitrate_kbps(bitrate_kbps);

                        // Publish live values for D-Bus/GUI telemetry
                        // (PerformanceUpdated reads these from EncoderSnapshot).
                        if let Some(state_handle) = handler.encoder_state.read().await.as_ref() {
                            let mut slot = state_handle.write();
                            if let Some(snapshot) = slot.as_mut() {
                                snapshot.current_qp = Some(qp);
                                snapshot.adaptive_enabled = adapt.is_enabled();
                                snapshot.bitrate_kbps = bitrate_kbps;
                                snapshot.target_bitrate_kbps = bitrate_kbps;
                                snapshot.bandwidth_kbps_raw = raw_bandwidth_kbps;
                                snapshot.bandwidth_kbps_filtered = filtered_bandwidth_kbps;
                            }
                        }
                    }

                    // Check backpressure BEFORE encoding, not just before
                    // sending: encoding a frame advances the H.264 encoder's
                    // own reference/prediction state regardless of whether
                    // that frame is ever delivered. An encode-then-discard-
                    // on-send-rejection ordering leaves the client's decoder
                    // predicting against a reference picture it never
                    // received, corrupting every subsequent P-frame until
                    // the next periodic IDR happens to land — see
                    // `EgfxFrameSender::is_backpressured`'s doc comment.
                    if sender.is_backpressured() {
                        carried_damage = damage_regions.clone();
                        paced_frame_pending = true;
                        frames_dropped += 1;
                        frame_drops.record(FrameDropReason::Backpressure);
                        if frames_dropped.is_multiple_of(30) {
                            debug!(
                                "EGFX send would be rejected (backpressure): client behind on FrameAcknowledge, skipping encode ({} frames dropped)",
                                frames_dropped
                            );
                        }
                        continue;
                    }

                    if let Some(engine) = multicodec.as_mut() {
                        let now = std::time::Instant::now();
                        let rtt = multicodec_rtt(&handler);
                        let backlogged = handler
                            .gfx_handler_state
                            .as_ref()
                            .and_then(|s| s.flow_controller.lock().ok())
                            .is_some_and(|fc| fc.should_throttle() || fc.unacked_count() >= 2);
                        let plan = engine.plan(
                            frame_data,
                            aligned_width as usize * 4,
                            now,
                            rtt,
                            backlogged,
                        );
                        if plan.is_empty() {
                            if engine.refresh_due(now, rtt) {
                                paced_frame_pending = true;
                            }
                            continue;
                        }

                        // The whole frame is encoded whenever any H.264 tile
                        // changed, so encoder and decoder pictures stay in step;
                        // a frame of only lossless tiles skips the encoder.
                        let mut h264: Option<Vec<u8>> = None;
                        if !plan.h264_regions.is_empty() {
                            match tokio::task::block_in_place(|| {
                                encoder.encode_bgra(
                                    frame_data,
                                    aligned_width,
                                    aligned_height,
                                    timestamp_ms,
                                )
                            }) {
                                Ok(Some(EncodedVideoFrame::Single { data, .. })) => {
                                    encode_failures.succeeded();
                                    h264 = Some(data);
                                }
                                Ok(Some(
                                    EncodedVideoFrame::Dual { .. }
                                    | EncodedVideoFrame::ChromaOnly { .. },
                                )) => {
                                    warn!(
                                        "Multicodec: got an AVC444 picture, which mixed frames do not carry; dropping it"
                                    );
                                }
                                Ok(None) => {
                                    trace!("H.264 encoder skipped the mixed frame's picture");
                                }
                                Err(e) => encode_failures.failed(encoder.codec_name(), &e),
                            }
                        }
                        if h264.is_none() && plan.lossless.is_empty() {
                            paced_frame_pending = true;
                            frames_dropped += 1;
                            frame_drops.record(FrameDropReason::EncoderSkip);
                            continue;
                        }

                        let h264_part = h264
                            .as_deref()
                            .map(|data| (data, plan.h264_regions.as_slice()));
                        match sender
                            .send_mixed_frame(h264_part, &plan.lossless, timestamp_ms as u32)
                            .await
                        {
                            Ok(frame_id) => {
                                engine.committed(&plan, h264.is_some(), now);
                                last_avc_frame = Some(frame.frame_id);
                                egfx_frames_sent += 1;
                                if let Some(ref s) = handler.gfx_handler_state
                                    && let Ok(mut fc) = s.flow_controller.lock()
                                {
                                    fc.unack_frame(frame_id, 1);
                                }
                                if engine.refresh_due(now, rtt) {
                                    paced_frame_pending = true;
                                }
                            }
                            Err(e) => {
                                // The ClearCodec tiles advanced a sequence number
                                // the client checks and never resynchronizes, so
                                // mixed frames cannot go on for this connection.
                                warn!(
                                    "Multicodec: mixed frame not sent ({e}); sending H.264 only for the rest of this connection"
                                );
                                encoder.request_idr();
                                frames_dropped += 1;
                                frame_drops.record(FrameDropReason::SendFailed);
                                multicodec = None;
                            }
                        }
                        continue;
                    }

                    // OpenH264's encode() is synchronous and CPU-bound.
                    // On slow hardware (e.g., QEMU VMs) it can block for seconds.
                    // block_in_place tells tokio this thread is occupied so the
                    // runtime can schedule other tasks on remaining threads.
                    //
                    // Time the encode so the operator can see when software
                    // encoding is the throughput bottleneck. Per-frame INFO
                    // when over the soft threshold; DEBUG for routine
                    // (consistent with the Processing-frame log policy).
                    let encode_start = std::time::Instant::now();
                    let encode_result = tokio::task::block_in_place(|| {
                        encoder.encode_bgra(frame_data, aligned_width, aligned_height, timestamp_ms)
                    });
                    let encode_elapsed = encode_start.elapsed();
                    iter_encode_time += encode_elapsed;
                    // Soft threshold: 100ms is the upper bound for 30fps
                    // delivery (one frame budget). Above that, the encoder
                    // is the limiting factor.
                    if encode_elapsed >= std::time::Duration::from_millis(100) {
                        info!(
                            "⏱ Encoder slow: {} ms for {}x{} {} (force_idr={}); the encoder may be the throughput bottleneck",
                            encode_elapsed.as_millis(),
                            aligned_width,
                            aligned_height,
                            encoder.codec_name(),
                            force_full_frame,
                        );
                    } else {
                        debug!(
                            encode_ms = encode_elapsed.as_millis() as u64,
                            width = aligned_width,
                            height = aligned_height,
                            codec = encoder.codec_name(),
                            force_idr = force_full_frame,
                            "Encoder timing"
                        );
                    }
                    match encode_result {
                        Ok(Some(encoded_frame)) => {
                            encode_failures.succeeded();
                            let (send_result, sent_keyframe) = match encoded_frame {
                                EncodedVideoFrame::Single { data, is_keyframe } => (
                                    sender
                                        .send_frame_with_regions(
                                            &data,
                                            frame.width as u16,
                                            frame.height as u16,
                                            &damage_regions,
                                            timestamp_ms as u32,
                                        )
                                        .await,
                                    is_keyframe,
                                ),
                                EncodedVideoFrame::Dual {
                                    main,
                                    aux,
                                    is_keyframe,
                                } => (
                                    sender
                                        .send_avc444_frame_with_regions(
                                            &main,
                                            aux.as_deref(), // Option<Vec<u8>> → Option<&[u8]>
                                            frame.width as u16,
                                            frame.height as u16,
                                            &damage_regions,
                                            timestamp_ms as u32,
                                        )
                                        .await,
                                    is_keyframe,
                                ),
                                // An auxiliary view the client never gets leaves
                                // the encoder a picture ahead of it, so a failed
                                // send asks for an IDR, as a lost keyframe does.
                                EncodedVideoFrame::ChromaOnly { aux } => (
                                    sender
                                        .send_avc444_chroma_frame(
                                            &aux,
                                            frame.width as u16,
                                            frame.height as u16,
                                            timestamp_ms as u32,
                                        )
                                        .await,
                                    true,
                                ),
                            };

                            match send_result {
                                Ok(_frame_id) => {
                                    last_avc_frame = Some(frame.frame_id);
                                    egfx_frames_sent += 1;
                                    if encoder.aux_refresh_pending()
                                        || encoder.chroma_refresh_pending()
                                    {
                                        paced_frame_pending = true;
                                    }
                                    if egfx_frames_sent.is_multiple_of(30) {
                                        let codec = encoder.codec_name();
                                        debug!(
                                            "📹 EGFX: Sent {} {} frames",
                                            egfx_frames_sent, codec
                                        );
                                    }
                                    // Notify flow controller that this frame is now
                                    // in flight (unacked). Will update state machine
                                    // and may engage throttling on subsequent iterations.
                                    if let Some(ref s) = handler.gfx_handler_state
                                        && let Ok(mut fc) = s.flow_controller.lock()
                                    {
                                        fc.unack_frame(_frame_id, 1);
                                    }
                                    continue; // Frame sent via EGFX, skip the bitmap path
                                }
                                Err(e) => {
                                    // An encoded IDR that never reaches the client can't clear
                                    // the artifacts it was meant to clear, and the periodic-IDR
                                    // timer has already moved on (should_force_idr resets it at
                                    // request time, not confirm time) — re-arm the request so
                                    // the next successful send is still a keyframe.
                                    if sent_keyframe {
                                        encoder.request_idr();
                                    }

                                    // CRITICAL: Once EGFX is active, NEVER fall back to bitmaps!
                                    // Mixing codecs causes display conflicts - EGFX surface invisible.
                                    //
                                    // Backpressure rejections are expected when the client falls
                                    // behind and need DEBUG visibility — at TRACE they were
                                    // invisible to the operator. Other SendError variants
                                    // (NoSurface, EncodingFailed) are less expected and get WARN.
                                    match &e {
                                        crate::server::egfx_sender::SendError::Backpressure => {
                                            debug!(
                                                "EGFX send rejected (backpressure): client behind on FrameAcknowledge, frame dropped"
                                            );
                                        }
                                        // The channel closing under a frame that was ready a moment
                                        // ago is the disconnect itself: the DVC close handler clears
                                        // is_ready some microseconds before the server's cleanup
                                        // clears client_active, so the check below can't see it yet.
                                        // The close is logged where it happens, and a stalled
                                        // client shows up through the health monitor.
                                        crate::server::egfx_sender::SendError::NotReady
                                        | crate::server::egfx_sender::SendError::ChannelClosed => {
                                            debug!(
                                                "EGFX channel closed under an encoded frame: {} - frame dropped",
                                                e
                                            );
                                        }
                                        // A frame already encoded when the client disconnects
                                        // meets the channel the disconnect just closed.
                                        _ if !handler
                                            .client_active
                                            .load(std::sync::atomic::Ordering::Acquire) =>
                                        {
                                            debug!(
                                                "EGFX send failed after the client left: {} - frame dropped",
                                                e
                                            );
                                        }
                                        _ => {
                                            warn!(
                                                "EGFX send failed: {} - frame dropped (no bitmap fallback)",
                                                e
                                            );
                                        }
                                    }
                                    frames_dropped += 1;
                                    frame_drops.record(FrameDropReason::SendFailed);
                                    continue; // Drop frame, don't fall through to bitmaps
                                }
                            }
                        }
                        Ok(None) => {
                            trace!("H.264 encoder skipped frame");
                            carried_damage = damage_regions.clone();
                            paced_frame_pending = true;
                            frames_dropped += 1;
                            frame_drops.record(FrameDropReason::EncoderSkip);
                            continue;
                        }
                        Err(e) => {
                            // Once EGFX is active, don't fall back to bitmaps.
                            encode_failures.failed(encoder.codec_name(), &e);
                            frames_dropped += 1;
                            frame_drops.record(FrameDropReason::EncodeError);
                            continue; // Drop frame, don't fall through to bitmaps
                        }
                    }
                } else if let Some(ref sender) = egfx_sender {
                    // No H.264 encoder on this host. The client is in EGFX mode
                    // and ignores FastPath bitmaps, so every frame must go
                    // through the graphics channel.
                    let lamco_pipewire::FrameBuffer::Memory(pixels) = &frame.buffer else {
                        trace!("Skipping DMA-BUF frame: no H.264 encoder to take it");
                        frames_dropped += 1;
                        frame_drops.record(FrameDropReason::DmaBufUnsupported);
                        continue;
                    };
                    let sent = send_frame_without_h264(sender, &mut no_h264, &frame, pixels).await;
                    iter_encode_time += std::mem::take(&mut no_h264.encode_time);
                    match sent {
                        Ok(NoH264Frame::Sent(frame_id)) => {
                            egfx_frames_sent += 1;
                            last_frame_time = std::time::Instant::now();
                            if !first_frame_received {
                                first_frame_received = true;
                                session_start = std::time::Instant::now();
                            }
                            if egfx_frames_sent <= 3 || egfx_frames_sent.is_multiple_of(30) {
                                info!(
                                    "EGFX without H.264: sent frame {} ({}x{})",
                                    frame_id, frame.width, frame.height
                                );
                            }
                        }
                        Ok(NoH264Frame::Unchanged) => {}
                        Err(e) => {
                            debug!("EGFX frame without H.264 not sent: {e}");
                            frames_dropped += 1;
                            frame_drops.record(match e {
                                NoH264Failure::Encode(_) => FrameDropReason::EncodeError,
                                NoH264Failure::Send(_) => FrameDropReason::SendFailed,
                            });
                        }
                    }
                    continue;
                }
            } else if !egfx_gate_bypassed && handler.is_egfx_ready().await {
                // EGFX client without AVC (Android RD Client's AVC_DISABLED,
                // rdpdo, ironrdp-web, minimal clients): set up the surface
                // and send RemoteFX Progressive, or Planar or raw pixels to EGFX 8.0.
                if needs_init
                    && let Some(sender) = handler
                        .setup_egfx_surface(node_id, frame.width, frame.height)
                        .await
                {
                    egfx_sender = Some(sender);
                    handler
                        .egfx_needs_init
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    force_first_frame = true;
                    info!("EGFX surface setup complete (client without AVC)");
                }

                if let Some(ref sender) = egfx_sender {
                    let lamco_pipewire::FrameBuffer::Memory(pixels) = &frame.buffer else {
                        trace!("Skipping DMA-BUF frame for a client without AVC");
                        frames_dropped += 1;
                        frame_drops.record(FrameDropReason::DmaBufUnsupported);
                        continue;
                    };
                    let sent = send_frame_without_h264(sender, &mut no_h264, &frame, pixels).await;
                    iter_encode_time += std::mem::take(&mut no_h264.encode_time);
                    match sent {
                        Ok(NoH264Frame::Sent(frame_id)) => {
                            egfx_frames_sent += 1;
                            last_frame_time = std::time::Instant::now();
                            if !first_frame_received {
                                first_frame_received = true;
                                session_start = std::time::Instant::now();
                            }
                            if egfx_frames_sent <= 3 || egfx_frames_sent.is_multiple_of(30) {
                                info!(
                                    "EGFX client without AVC: sent frame {} ({}x{})",
                                    frame_id, frame.width, frame.height
                                );
                            }
                        }
                        Ok(NoH264Frame::Unchanged) => {}
                        Err(e) => {
                            debug!("EGFX frame for a client without AVC not sent: {e}");
                            frames_dropped += 1;
                            frame_drops.record(match e {
                                NoH264Failure::Encode(_) => FrameDropReason::EncodeError,
                                NoH264Failure::Send(_) => FrameDropReason::SendFailed,
                            });
                        }
                    }
                    continue;
                }
            }

            if handler.direct_channel_mode() {
                // The bitmap converter sends only the listed rectangles. Its
                // client need not have the last picture submitted over AVC.
                frame.damage_regions.clear();
            }
            let frame_monitor_index = frame.monitor_index;
            let convert_start = std::time::Instant::now();
            let bitmap_update = match handler.convert_to_bitmap(frame).await {
                Ok(bitmap) => bitmap,
                Err(e) => {
                    error!("Failed to convert frame to bitmap: {}", e);
                    continue;
                }
            };
            let convert_elapsed = convert_start.elapsed();

            // EARLY EXIT: Skip empty frames BEFORE expensive IronRDP conversion
            // BitmapConverter returns empty rectangles when frame unchanged (dirty region optimization)
            // This saves ~1-2ms per unchanged frame (40% of frames!)
            if bitmap_update.rectangles.is_empty() {
                // Log periodically to verify optimization is working
                static EMPTY_COUNT: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let count = EMPTY_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if count.is_multiple_of(100) && count > 0 {
                    debug!(
                        "Empty frame optimization: {} unchanged frames skipped",
                        count
                    );
                }
                continue;
            }

            let iron_start = std::time::Instant::now();
            let iron_updates = match handler
                .convert_to_iron_format(&bitmap_update, frame_monitor_index)
                .await
            {
                Ok(updates) => updates,
                Err(e) => {
                    error!("Failed to convert to IronRDP format: {}", e);
                    continue;
                }
            };
            let iron_elapsed = iron_start.elapsed();

            if frames_sent.is_multiple_of(30) {
                info!(
                    "🎨 Frame conversion timing: bitmap={:?}, iron={:?}, total={:?}",
                    convert_elapsed,
                    iron_elapsed,
                    convert_start.elapsed()
                );
            }

            if let Some(ref graphics_tx) = handler.graphics_tx {
                for iron_bitmap in iron_updates {
                    let graphics_frame = GraphicsFrame {
                        iron_bitmap,
                        sequence: frames_sent,
                    };

                    trace!(
                        "📤 Graphics multiplexer: sending frame {} to queue",
                        frames_sent
                    );
                    if let Err(_e) = graphics_tx.try_send(graphics_frame) {
                        warn!("Graphics queue full - frame dropped (QoS policy)");
                    }
                }
            } else {
                let sender = handler.update_sender.lock().await;
                for iron_bitmap in iron_updates {
                    let update = DisplayUpdate::Bitmap(iron_bitmap);

                    if let Err(e) = sender.send(update).await {
                        error!("Failed to send display update: {}", e);
                        return;
                    }
                }
            }
        }
    }

    /// Convert video frame to RDP bitmap
    async fn convert_to_bitmap(&self, frame: VideoFrame) -> Result<BitmapUpdate> {
        let mut converter = self.bitmap_converter.lock().await;
        converter
            .convert_frame(&frame)
            .map_err(|e| anyhow::anyhow!("Bitmap conversion failed: {e}"))
    }

    /// Look up a monitor's virtual-desktop position by the PipeWire node id
    /// that produced a given frame (`VideoFrame::monitor_index`), for
    /// mapping that frame's stream-local coordinates into the shared
    /// `CoordinateTransformer`'s space (see `process_cursor_update` and
    /// `convert_to_iron_format`).
    ///
    /// This is a `node_id` lookup, not an array index: `stream_info`'s
    /// order isn't guaranteed to match monitor_index numerically (PipeWire
    /// node ids are arbitrary, globally-assigned object ids, not a 0-based
    /// enumeration), so indexing directly would silently resolve to the
    /// wrong monitor's offset — or an unrelated one — the moment more than
    /// one stream is live. Falls back to `(0, 0)` (no offset) when no
    /// matching stream is found, which is also the correct behavior for
    /// today's single-monitor reality (a `monitor_index` of the one active
    /// stream's node id, offset `(0, 0)` unless the primary is actually
    /// positioned away from the virtual desktop origin).
    fn stream_offset_for(&self, monitor_index: u32) -> (i32, i32) {
        let origin = self.canvas_origin();
        self.stream_info()
            .iter()
            .find(|s| s.node_id == monitor_index)
            .map_or((0, 0), |s| {
                (s.position.0 - origin.0, s.position.1 - origin.1)
            })
    }

    /// Reposition a stream-local damage rectangle's origin into RDP
    /// virtual-desktop coordinates via the shared `CoordinateTransformer`,
    /// the same one `process_cursor_update` uses for cursor position.
    ///
    /// Transforms only `(left, top)`, then preserves the rectangle's
    /// original width/height exactly rather than independently
    /// transforming `(right, bottom)` too: `rect_data.data`'s byte length
    /// is fixed by the actual captured pixel buffer, and the RDP Bitmap
    /// Update wire format has no separate scale factor, only a declared
    /// width/height the client reads that many pixels for — if the
    /// transform ever applies real DPI scaling (today's monitor
    /// construction always has `scale_factor: 1.0`, so it doesn't), a
    /// scaled `right`/`bottom` would describe a region the pixel data
    /// doesn't actually match, not a resized one.
    ///
    /// Passes `rect` through unchanged (still correct for today's
    /// single-monitor-at-the-origin reality) if no `CoordinateTransformer`
    /// is wired yet, or if the transformed origin doesn't fit `u16`.
    async fn transform_rectangle_to_rdp(&self, monitor_index: u32, rect: Rectangle) -> Rectangle {
        let Some(transformer) = self
            .input_handler
            .read()
            .await
            .as_ref()
            .map(|h| Arc::clone(&h.coordinate_transformer))
        else {
            return rect;
        };
        let offset = self.stream_offset_for(monitor_index);
        let global_x = f64::from(i32::from(rect.left) + offset.0);
        let global_y = f64::from(i32::from(rect.top) + offset.1);
        let Ok((rdp_x, rdp_y)) = transformer.lock().await.stream_to_rdp(global_x, global_y) else {
            return rect;
        };
        let (Ok(left), Ok(top)) = (u16::try_from(rdp_x), u16::try_from(rdp_y)) else {
            return rect;
        };
        let width = rect.right.saturating_sub(rect.left);
        let height = rect.bottom.saturating_sub(rect.top);
        Rectangle {
            left,
            top,
            right: left.saturating_add(width),
            bottom: top.saturating_add(height),
        }
    }

    /// Handle a frame's `SPA_META_Cursor`: update cursor position/shape and
    /// emit the corresponding IronRDP pointer `DisplayUpdate`s.
    ///
    /// `monitor_index` identifies which capture stream this frame came from
    /// (`VideoFrame::monitor_index`, the stream's real PipeWire node id — not
    /// a 0-based array index, see `stream_offset_for`), used to recover the
    /// stream-space offset for the shared `CoordinateTransformer`. Whether
    /// this ever resolves more than one distinct monitor depends on the RDP
    /// server actually advertising multi-monitor DisplayControl capability
    /// (currently pinned to a single monitor, a separate gap from this
    /// lookup); this call is correct for whatever `stream_info` it's given
    /// and will reflect real multi-monitor layout once that's wired up.
    ///
    /// Send what `resolve_shape` or `login_pointer` decided.
    async fn send_shape_update(
        &self,
        strategy: &mut crate::cursor::CursorStrategy,
        update: crate::cursor::ShapeUpdate,
    ) {
        let update = match update {
            crate::cursor::ShapeUpdate::Unchanged => return,
            crate::cursor::ShapeUpdate::Cached(cache_index) => {
                DisplayUpdate::CachedPointer(cache_index)
            }
            crate::cursor::ShapeUpdate::New {
                pointer,
                cache_index,
            } => {
                strategy.update_shape(crate::cursor::CursorShape {
                    width: u32::from(pointer.width),
                    height: u32::from(pointer.height),
                    hotspot_x: u32::from(pointer.hot_x),
                    hotspot_y: u32::from(pointer.hot_y),
                    data: pointer.data.clone(),
                });
                let needs_top_down_rows = self.gfx_handler_state.as_ref().is_some_and(|s| {
                    s.needs_android_pointer_updates
                        .load(std::sync::atomic::Ordering::Acquire)
                });
                match pointer.into_display_update(cache_index, needs_top_down_rows) {
                    crate::cursor::WireDisplayUpdate::Rgba(p) => DisplayUpdate::RGBAPointer(p),
                    crate::cursor::WireDisplayUpdate::Large(p) => DisplayUpdate::LargePointer(p),
                }
            }
        };
        let sender = self.get_update_sender();
        let sender = sender.lock().await;
        if let Err(e) = sender.send(update).await {
            debug!("Failed to send cursor shape update: {e}");
            strategy.shape_send_failed();
        }
    }

    /// With the pointer drawn into the picture (`cursor.mode` painted) or left out (hidden), the
    /// client shows no pointer of its own. Frames then carry no cursor metadata, so nothing else
    /// would take away the login screen's arrow. A painted pointer needs a capture that draws it;
    /// on one that can't, the pointer goes as metadata instead, with a warning, rather than not
    /// at all.
    async fn apply_pointer_policy(&self) {
        if !matches!(self.config.cursor.mode.as_str(), "painted" | "hidden") {
            return;
        }
        let capture = self
            .input_handler
            .read()
            .await
            .as_ref()
            .and_then(super::input_handler::LamcoInputHandler::capture_cursor_mode);
        let mut strategy = self.cursor_strategy.lock().await;
        match strategy.mode() {
            crate::cursor::CursorMode::Hidden => {}
            crate::cursor::CursorMode::Painted
                if capture == Some(crate::session::strategy::CursorMode::Embedded) => {}
            crate::cursor::CursorMode::Painted => {
                if strategy.fall_back_from_painted() {
                    warn!(
                        "cursor.mode = painted needs a capture that draws the pointer, and this one \
                         carries it as {capture:?}; sending the pointer as metadata instead"
                    );
                }
                return;
            }
            _ => return,
        }
        strategy.leave_login();
        Self::send_hide_once(&mut strategy, &self.get_update_sender()).await;
    }

    /// Give the login screen an arrow pointer; see `CursorStrategy::login_pointer`.
    async fn show_login_pointer(&self) {
        let mut strategy = self.cursor_strategy.lock().await;
        let update = strategy.login_pointer();
        self.send_shape_update(&mut strategy, update).await;
    }

    /// Store the shape a frame's cursor bitmap carries without sending anything;
    /// see `CursorStrategy::remember_shape`.
    async fn remember_cursor_shape(&self, cursor: Option<&lamco_pipewire::meta::CursorMeta>) {
        let Some(cursor) = cursor else {
            return;
        };
        let Some(bitmap) = cursor.bitmap.as_ref() else {
            return;
        };
        if bitmap.pixels.is_empty() {
            self.cursor_strategy.lock().await.remember_invisible_shape();
            return;
        }
        let Ok(pointer) = crate::cursor::convert_cursor_bitmap(bitmap, cursor.hotspot) else {
            return;
        };
        self.cursor_strategy.lock().await.remember_shape(pointer);
    }

    /// Whether the compositor writes cursor id 0, which SPA defines only as
    /// "no new cursor data", on every stream the pointer isn't on, and id 1
    /// with a position on every frame otherwise. Mutter
    /// (meta-stream-source-monitor.c), KWin (screencaststream.cpp) and the
    /// COSMIC portal (screencast_thread.rs) do; Mutter also while it hides
    /// the pointer.
    fn cursor_id_zero_marks_absence(&self) -> bool {
        matches!(
            self.service_registry.compositor_capabilities().compositor,
            crate::compositor::CompositorType::Gnome { .. }
                | crate::compositor::CompositorType::Kde { .. }
                | crate::compositor::CompositorType::Cosmic
        )
    }

    async fn send_hide_once(
        strategy: &mut crate::cursor::CursorStrategy,
        sender: &tokio::sync::Mutex<mpsc::Sender<DisplayUpdate>>,
    ) {
        if !strategy.needs_hide_update() {
            return;
        }
        if let Err(e) = sender.lock().await.send(DisplayUpdate::HidePointer).await {
            debug!("Failed to send cursor hide update: {e}");
        }
    }

    /// Hide the client's pointer once `absence` has lasted
    /// `POINTER_ABSENCE_GRACE`. The compositor writes a frame to each stream
    /// as the pointer crosses between two the client is shown, and the one it
    /// leaves can land first.
    fn hide_after_absence(&self, absence: u64) {
        let strategy = Arc::clone(&self.cursor_strategy);
        let sender = self.get_update_sender();
        tokio::spawn(async move {
            tokio::time::sleep(POINTER_ABSENCE_GRACE).await;
            let mut strategy = strategy.lock().await;
            if strategy.absence_holds(absence) {
                Self::send_hide_once(&mut strategy, &sender).await;
            }
        });
    }

    async fn process_cursor_update(
        &self,
        cursor: Option<lamco_pipewire::meta::CursorMeta>,
        monitor_index: u32,
    ) {
        let Some(cursor) = cursor else {
            return;
        };
        // The desktop's pointer stays hidden from the login screen.
        if !crate::login::gate().is_open() {
            return;
        }

        let sender = self.get_update_sender();
        let mut strategy = self.cursor_strategy.lock().await;
        strategy.leave_login();

        // Hidden, or painted into the picture: the client draws no pointer of its own.
        if matches!(
            strategy.mode(),
            crate::cursor::CursorMode::Hidden | crate::cursor::CursorMode::Painted
        ) {
            Self::send_hide_once(&mut strategy, &sender).await;
            return;
        }

        // id 0 is SPA's "no new cursor data". Where it marks a stream the
        // pointer isn't on, the pointer is hidden once no presented stream has
        // it, after a grace that lets a crossing between two of them land.
        if cursor.id == 0 {
            if self.cursor_id_zero_marks_absence()
                && let Some(absence) = strategy.pointer_off_stream(monitor_index)
            {
                self.hide_after_absence(absence);
            }
            return;
        }
        strategy.pointer_on_stream(monitor_index);

        // A bitmap with no image data is SPA's invisible pointer, and frames
        // without a bitmap keep it until a shape with pixels comes.
        let new_shape_invisible = cursor
            .bitmap
            .as_ref()
            .is_some_and(|bitmap| bitmap.pixels.is_empty());
        if new_shape_invisible {
            strategy.remember_invisible_shape();
        }
        if new_shape_invisible || (cursor.bitmap.is_none() && strategy.shape_invisible()) {
            Self::send_hide_once(&mut strategy, &sender).await;
            return;
        }
        strategy.note_visible();

        // Map the frame-local cursor position into RDP virtual-desktop space:
        // add this monitor's stream-space offset, then the shared
        // CoordinateTransformer (already built and maintained per-connection
        // by the input handler) does offset-recovery, monitor lookup, and
        // DPI/virtual-desktop normalization in one step.
        let transformer = self
            .input_handler
            .read()
            .await
            .as_ref()
            .map(|h| Arc::clone(&h.coordinate_transformer));
        if let Some(transformer) = transformer {
            let offset = self.stream_offset_for(monitor_index);
            let global_x = f64::from(cursor.position.0 + offset.0);
            let global_y = f64::from(cursor.position.1 + offset.1);
            match transformer.lock().await.stream_to_rdp(global_x, global_y) {
                Ok((rdp_x, rdp_y)) => strategy.update_position(rdp_x as i32, rdp_y as i32),
                Err(e) => {
                    debug!("Cursor position transform failed, keeping last known position: {e}");
                }
            }
        }

        // Compositors attach the bitmap only when the shape changes, so a
        // frame without one keeps the client's current shape.
        // resolve_shape keys shapes by content, since KWin reports every
        // shape under the same id, and replays the last one to a client
        // that has none yet.
        let bitmap = cursor.bitmap.as_ref().and_then(|bitmap| {
            crate::cursor::convert_cursor_bitmap(bitmap, cursor.hotspot)
                .inspect_err(|e| debug!("Skipping cursor shape update: {e}"))
                .ok()
        });
        let update = strategy.resolve_shape(bitmap);
        self.send_shape_update(&mut strategy, update).await;

        let (render_x, render_y) = strategy.render_position();
        if render_x >= 0
            && render_y >= 0
            && render_x <= i32::from(u16::MAX)
            && render_y <= i32::from(u16::MAX)
            && !self.client_driving_pointer().await
            && strategy.position_changed((render_x as u16, render_y as u16))
        {
            let position = ironrdp_pdu::pointer::PointerPositionAttribute {
                x: render_x as u16,
                y: render_y as u16,
            };
            let sender = sender.lock().await;
            if let Err(e) = sender.send(DisplayUpdate::PointerPosition(position)).await {
                debug!("Failed to send cursor position update: {e}");
            }
        }
    }

    /// Convert our BitmapUpdate format to IronRDP's BitmapUpdate format
    async fn convert_to_iron_format(
        &self,
        update: &BitmapUpdate,
        monitor_index: u32,
    ) -> Result<Vec<IronBitmapUpdate>> {
        let mut iron_updates = Vec::new();

        for rect_data in &update.rectangles {
            let rectangle = self
                .transform_rectangle_to_rdp(monitor_index, rect_data.rectangle)
                .await;
            let iron_format = match rect_data.format {
                RdpPixelFormat::BgrX32 => IronPixelFormat::BgrX32,
                RdpPixelFormat::Bgr24 => {
                    // IronRDP doesn't have Bgr24, use XBgr32 instead
                    warn!("Converting Bgr24 to XBgr32 for IronRDP compatibility");
                    IronPixelFormat::XBgr32
                }
                RdpPixelFormat::Rgb16 => {
                    // IronRDP doesn't have Rgb16, use XRgb32 instead
                    warn!("Converting Rgb16 to XRgb32 for IronRDP compatibility");
                    IronPixelFormat::XRgb32
                }
                RdpPixelFormat::Rgb15 => {
                    // IronRDP doesn't have Rgb15, use XRgb32 instead
                    warn!("Converting Rgb15 to XRgb32 for IronRDP compatibility");
                    IronPixelFormat::XRgb32
                }
            };

            let width = rectangle.right.saturating_sub(rectangle.left);
            let height = rectangle.bottom.saturating_sub(rectangle.top);

            let bytes_per_pixel = iron_format.bytes_per_pixel() as usize;
            let stride = NonZeroUsize::new(width as usize * bytes_per_pixel)
                .ok_or_else(|| anyhow::anyhow!("Invalid stride calculation: width={width}"))?;

            let iron_bitmap = IronBitmapUpdate {
                x: rectangle.left,
                y: rectangle.top,
                width: NonZeroU16::new(width)
                    .ok_or_else(|| anyhow::anyhow!("Invalid width: {width}"))?,
                height: NonZeroU16::new(height)
                    .ok_or_else(|| anyhow::anyhow!("Invalid height: {height}"))?,
                format: iron_format,
                data: Bytes::from(rect_data.data.clone()),
                stride,
            };

            iron_updates.push(iron_bitmap);
        }

        Ok(iron_updates)
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for LamcoDisplayHandler {
    async fn size(&mut self) -> DesktopSize {
        let size = self.size.read().await;
        *size
    }

    /// Settles which outputs this connection presents before its desktop size
    /// is agreed, so the size is the presented outputs' and not the whole host's.
    ///
    /// With no capture attached yet there is no desktop to size the connection by, so it takes
    /// the size the client asked for (MS-RDPBCGR 2.2.1.3.2) and the login gate's notice is drawn
    /// at it. The desktop's own size follows with its first frame.
    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        if !self.is_attached() {
            if client_size.width >= 200 && client_size.height >= 200 {
                *self.size.write().await = client_size;
                if let Some(placeholder) = self.stream_info.write().first_mut() {
                    placeholder.size =
                        (u32::from(client_size.width), u32::from(client_size.height));
                }
                if let Ok(mut converter) = self.bitmap_converter.try_lock() {
                    *converter = BitmapConverter::new(client_size.width, client_size.height);
                }
            }
            return *self.size.read().await;
        }
        self.present_outputs().await;
        *self.size.read().await
    }

    /// Reports how many independent monitors this connection captures, so the
    /// DisplayControl channel advertises the real count instead of always
    /// claiming one (IronRDP fork: Devolutions/IronRDP#1917/#1918). Capped at
    /// 16, the largest monitor array `ResetGraphicsPdu`'s fixed size can carry.
    async fn monitor_count(&mut self) -> u32 {
        self.stream_info().len().clamp(1, 16) as u32
    }

    async fn offers_display_control(&mut self) -> bool {
        self.offers_display_control
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Called once per connection to establish the update stream.
    /// If a previous connection consumed the receiver, we create a fresh channel
    /// to allow reconnection without requiring server restart.
    #[expect(
        clippy::expect_used,
        reason = "mutex poisoning is unrecoverable; receiver guaranteed after reset"
    )]
    async fn updates(
        &mut self,
        ctx: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        // The server creates fresh measurement handles for each connection and passes
        // the same ones again after a reactivation, so adopt them on every call.
        let new_link = self
            .autodetect_bandwidth_generation
            .read()
            .await
            .as_ref()
            .is_none_or(|held| !Arc::ptr_eq(held, &ctx.autodetect.bandwidth_generation));
        if new_link {
            self.link_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.set_autodetect_rtt_handle(Arc::clone(&ctx.autodetect.rtt))
            .await;
        self.set_autodetect_bandwidth_handle(Arc::clone(&ctx.autodetect.bandwidth))
            .await;
        self.set_autodetect_bandwidth_generation_handle(Arc::clone(
            &ctx.autodetect.bandwidth_generation,
        ))
        .await;
        *self.client_output_suppressed.write() = Some(Arc::clone(&ctx.display_suppressed));
        let offered_egfx = ctx.gfx_handle.is_some();
        if !offered_egfx {
            info!(
                "Client didn't advertise the graphics pipeline: sending it bitmaps without waiting for EGFX"
            );
        }
        self.client_offered_egfx
            .store(offered_egfx, std::sync::atomic::Ordering::Release);
        if let Some(ref state) = self.gfx_handler_state
            && let Ok(mut fc) = state.flow_controller.lock()
        {
            fc.set_stream_fps(Self::stream_fps(&self.config));
            fc.set_autodetect_rtt_handle(Arc::clone(&ctx.autodetect.rtt));
        }

        self.connection_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Every connection (and reactivation) starts with an empty client
        // pointer cache, so the shapes cached for the previous one must not
        // be referenced; re-sending a shape once is cheap.
        self.cursor_strategy
            .lock()
            .await
            .reset_for_new_client(ctx.pointer_cache_size);

        let mut receiver_option = self.update_receiver.lock().await;

        // If receiver was already taken by a previous connection, create a new channel
        if receiver_option.is_none() {
            debug!("Display updates channel exhausted, creating new channel for reconnection");
            let (new_sender, new_receiver) = mpsc::channel(64);
            *self.update_sender.lock().await = new_sender;
            *receiver_option = Some(new_receiver);

            // CRITICAL: Reset ALL EGFX state for new client
            // The new client needs fresh EGFX negotiation + ResetGraphics + CreateSurface.
            // Without these resets:
            // 1. egfx_needs_init=false would skip encoder/surface creation
            // 2. stale gfx_handler_state.is_ready=true would skip waiting for new EGFX channel
            // 3. stale gfx_server_handle would have old surface (create_surface returns None)
            info!("Resetting EGFX state for reconnecting client");
            self.egfx_needs_init
                .store(true, std::sync::atomic::Ordering::SeqCst);

            // A client offered the graphics pipeline already has a fresh handler state:
            // GfxServerFactory::build_server_with_handle resets it while the connection's
            // channels are built, before the client can answer. Resetting it again here wiped
            // the readiness of a client whose capabilities came first: mstsc answered 0.2 s
            // after the channel opened on omarchy-hyprland-114, this ran just after, and the
            // whole session went out as bitmaps (2026-11-28). Only a connection without the
            // pipeline can still hold the previous client's readiness.
            if !offered_egfx && let Some(ref state) = self.gfx_handler_state {
                state.reset();
                info!("Reset gfx_handler_state atomics: this connection has no EGFX");
            }

            // NOTE: Do NOT clear gfx_server_handle here. The GfxServerFactory's
            // build_server_with_handle() already replaced it with the new client's
            // handle BEFORE updates() is called. Clearing it here would destroy
            // the new handle, causing is_egfx_ready() to return false indefinitely.
            {
                let handle = self.gfx_server_handle.read().await;
                let has_handle = handle.is_some();
                info!("gfx_server_handle after factory: {has_handle} (preserved for new client)");
            }

            // Reset bitmap converter so the new client gets a full initial frame.
            // The converter caches the last frame hash for dirty-region optimization;
            // without this reset, the replayed cached frame matches the hash and
            // produces an empty update (zero visible bitmap data).
            //
            // Use try_lock to avoid potential deadlock with the pipeline loop.
            // If the lock isn't available, force_full_update will be called when
            // the pipeline processes the next frame.
            match self.bitmap_converter.try_lock() {
                Ok(mut converter) => {
                    let size = self.size.read().await;
                    *converter = BitmapConverter::new(size.width, size.height);
                    debug!("Reset BitmapConverter for {}x{}", size.width, size.height);
                }
                _ => {
                    debug!("BitmapConverter locked by pipeline, will reset on next frame");
                }
            }

            // Reset internal state for reconnection
            if let Some(ref handler) = *self.input_handler.read().await {
                handler.notify_reconnection().await;
            }

            // Connect-start clipboard reset — ONLY on a genuine reconnection.
            // This updates() reset block ALSO runs on a same-connection
            // DeactivationReactivation (display resize): that preserves the
            // CLIPRDR channel and emits no new Ready, so tearing the latch down
            // here would suppress every Linux→Windows paste until the client next
            // copies. saw_real_disconnect (set by on_client_disconnect) gates it,
            // and also re-drives teardown if the disconnect-time emission was lost.
            if self
                .saw_real_disconnect
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.notify_clipboard_disconnect().await;
            }
        }

        // Activate deferred input subsystem (EIS) if not already active.
        // This is idempotent — activate_input() returns Ok immediately if already active.
        if let Some(ref handler) = *self.input_handler.read().await
            && let Err(e) = handler.activate_input().await
        {
            warn!("Failed to activate EIS input: {}", e);
        }

        // Signal pipeline that a client is now consuming frames
        self.client_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        info!("Client active - pipeline frame processing resumed");

        let receiver = receiver_option
            .take()
            .expect("receiver should exist after reset");

        Ok(Box::new(DisplayUpdatesStream::new(receiver)))
    }

    /// Handles a client-sent `DisplayControlMonitorLayout`.
    ///
    /// The server cannot create or remove real Wayland outputs on request --
    /// `self.stream_info()` is fixed by what the compositor actually has -- so
    /// a client entry only means something when it maps to a `stream_info`
    /// index the session already captures. Entries are matched to
    /// `stream_info` by position, primary first (`stream_info[0]` is always
    /// primary, matching `create_all_monitor_surfaces`'s convention), then in
    /// the client's own declaration order for the rest. Extra entries beyond
    /// `stream_info.len()` are logged and dropped, not an error: a client
    /// with more monitors than this session has real outputs for is a normal
    /// (if unfulfillable) request, not a protocol violation.
    fn request_layout(&mut self, layout: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {
        use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;

        let monitors = layout.monitors();
        let (first_w, first_h) = monitors
            .first()
            .map_or((0, 0), MonitorLayoutEntry::dimensions);
        debug!(
            "Client requested layout change: {} monitor(s), first {first_w}x{first_h}",
            monitors.len()
        );

        if monitors.is_empty() {
            warn!("Empty monitor layout received, ignoring");
            return;
        }

        // Before login a resize would change the host's outputs for a client
        // nobody has authenticated.
        if !crate::login::gate().is_open() {
            debug!("Ignoring resize request before login");
            return;
        }

        // Gate: config allow_resize (applies to the whole request)
        if !self.config.display.allow_resize {
            debug!(
                "Dynamic resize disabled in config, ignoring {}-monitor request",
                monitors.len()
            );
            return;
        }

        let mut ordered: Vec<&MonitorLayoutEntry> = Vec::with_capacity(monitors.len());
        ordered.extend(monitors.iter().find(|m| m.is_primary()));
        ordered.extend(monitors.iter().filter(|m| !m.is_primary()));

        // A client moved to a monitor of another scale says so here. The factors
        // come in validated, and the percent is only the stream's own: A virtual
        // monitor session has the one stream.
        if let Some(primary) = ordered.first()
            && let Some(percent) = primary.desktop_scale_factor()
            && primary.device_scale_factor().is_some()
        {
            self.client_scale_request
                .store(percent, std::sync::atomic::Ordering::Relaxed);
        }

        // The monitor count is fixed when a connection starts: changing it
        // takes a new graphics reset and surfaces mid-session, a path that
        // exists only for a connection's first setup. Entries past the
        // presented outputs are dropped, whether the host has no more outputs
        // or has more that this connection isn't presenting.
        let presented = self.presented_count();
        if ordered.len() > presented {
            warn!(
                requested = ordered.len(),
                presented,
                available = self.stream_info().len(),
                "Client layout names more monitors than this connection presents; extra \
                 entries ignored (the monitor count is set when the connection starts, and \
                 the server cannot create monitors on request)"
            );
        }

        // Per-monitor FactorA * FactorB budget (9,216,000 px) -- independent
        // of monitor_count(), which scales the *total* advertised
        // max_monitor_area (MaxNumMonitors * FactorA * FactorB) but doesn't
        // change what any single monitor may individually claim.
        let max_area: u64 = 3840 * 2400;
        let mut accepted = Vec::new();

        for (stream_index, entry) in ordered.iter().enumerate().take(presented) {
            let (raw_w, raw_h) = entry.dimensions();
            let (w, h) = MonitorLayoutEntry::adjust_display_size(raw_w, raw_h);

            let requested_area = u64::from(w) * u64::from(h);
            if requested_area > max_area {
                warn!(
                    stream_index,
                    "Requested area {w}x{h} = {requested_area} exceeds max {max_area} \
                     pixels, skipping this monitor"
                );
                continue;
            }

            let new_w = w as u16;
            let new_h = h as u16;

            if !self.config.display.allowed_resolutions.is_empty() {
                let target = format!("{new_w}x{new_h}");
                if !self.config.display.allowed_resolutions.contains(&target) {
                    debug!(
                        stream_index,
                        "Resolution {new_w}x{new_h} not in allowed list, skipping this monitor"
                    );
                    continue;
                }
            }

            let unchanged = self.stream_info().get(stream_index).is_some_and(|stream| {
                stream.size.0 == u32::from(new_w) && stream.size.1 == u32::from(new_h)
            });
            if unchanged {
                debug!(
                    stream_index,
                    "Requested resolution matches current, skipping this monitor"
                );
                continue;
            }

            accepted.push(MonitorResize {
                stream_index,
                width: new_w,
                height: new_h,
            });
        }

        if accepted.is_empty() {
            debug!("No monitor in this layout request needs a resize");
            return;
        }

        info!(monitor_count = accepted.len(), "Resize request accepted");

        // Leave it for the pipeline loop. This never blocks, and the newest
        // request replaces one the pipeline hasn't taken yet.
        if self.resize_tx.put(ResizeRequest { monitors: accepted }) {
            debug!("Resize request replaced a pending one the pipeline hadn't taken");
        } else {
            debug!("Resize request left for the pipeline");
        }
    }
}

/// Clone implementation for WrdDisplayHandler
///
/// Allows the handler to be cloned for use with IronRDP's builder pattern.
/// All internal state is Arc'd so cloning is cheap and maintains shared state.
impl Clone for LamcoDisplayHandler {
    // This is hand-written rather than derived because `compositor_scale` is not `Clone` (a bare
    // lock, copied into a fresh one). The
    // exhaustive `Self { .. }` literal below, with no `..rest`, is the drift guard the audit
    // (L1) asked for: adding a field to the struct without cloning it here is a
    // hard `E0063: missing field` error, so the two cannot silently diverge.
    fn clone(&self) -> Self {
        Self {
            size: Arc::clone(&self.size),
            pipewire_thread: Arc::clone(&self.pipewire_thread),
            bitmap_converter: Arc::clone(&self.bitmap_converter),
            update_sender: Arc::clone(&self.update_sender),
            update_receiver: Arc::clone(&self.update_receiver),
            graphics_tx: self.graphics_tx.clone(),
            stream_info: Arc::clone(&self.stream_info),
            attached: Arc::clone(&self.attached),
            attach_generation: Arc::clone(&self.attach_generation),
            idle_source: Arc::clone(&self.idle_source),
            presented: Arc::clone(&self.presented),
            client_monitors: Arc::clone(&self.client_monitors),
            client_scale_request: Arc::clone(&self.client_scale_request),
            frame_gate: self.frame_gate.clone(),
            size_before_reduction: Arc::clone(&self.size_before_reduction),
            cursor_strategy: Arc::clone(&self.cursor_strategy),
            autodetect_rtt: Arc::clone(&self.autodetect_rtt),
            autodetect_bandwidth: Arc::clone(&self.autodetect_bandwidth),
            autodetect_bandwidth_generation: Arc::clone(&self.autodetect_bandwidth_generation),
            client_output_suppressed: Arc::clone(&self.client_output_suppressed),
            client_offered_egfx: Arc::clone(&self.client_offered_egfx),
            // EGFX fields
            gfx_server_handle: Arc::clone(&self.gfx_server_handle),
            egfx_surface_map: Arc::clone(&self.egfx_surface_map),
            gfx_handler_state: self.gfx_handler_state.as_ref().map(Arc::clone),
            server_event_tx: Arc::clone(&self.server_event_tx),
            config: Arc::clone(&self.config), // Clone config Arc
            service_registry: Arc::clone(&self.service_registry), // Clone service registry Arc
            egfx_needs_init: Arc::clone(&self.egfx_needs_init), // Share EGFX init state
            input_handler: Arc::clone(&self.input_handler), // Share input handler ref
            clipboard_manager: Arc::clone(&self.clipboard_manager), // Share clipboard manager ref
            resize_tx: self.resize_tx.clone(),
            resize_rx: Arc::clone(&self.resize_rx),
            client_active: Arc::clone(&self.client_active),
            connection_generation: Arc::clone(&self.connection_generation),
            link_generation: Arc::clone(&self.link_generation),
            capture_node: Arc::clone(&self.capture_node),
            capture_generation: Arc::clone(&self.capture_generation),
            frame_routes: Arc::clone(&self.frame_routes),
            saw_real_disconnect: Arc::clone(&self.saw_real_disconnect),
            health_reporter: Arc::clone(&self.health_reporter),
            health_subscriber: Arc::clone(&self.health_subscriber),
            pipewire_sensor: Arc::clone(&self.pipewire_sensor),
            egfx_snapshot: Arc::clone(&self.egfx_snapshot),
            fps_state: Arc::clone(&self.fps_state),
            encoder_state: Arc::clone(&self.encoder_state),
            stream_active_flag: Arc::clone(&self.stream_active_flag),
            capture_stopping: Arc::clone(&self.capture_stopping),
            compositor_scale: parking_lot::RwLock::new(*self.compositor_scale.read()),
            direct_channel_mode: Arc::clone(&self.direct_channel_mode),
            offers_display_control: Arc::clone(&self.offers_display_control),
            use_dmabuf: Arc::clone(&self.use_dmabuf),
            #[cfg(feature = "wayland")]
            wayland_observers: self.wayland_observers.clone(),
        }
    }
}

struct DisplayUpdatesStream {
    receiver: mpsc::Receiver<DisplayUpdate>,
}

impl DisplayUpdatesStream {
    fn new(receiver: mpsc::Receiver<DisplayUpdate>) -> Self {
        Self { receiver }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for DisplayUpdatesStream {
    /// Cancellation-safe as required by IronRDP.
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        match self.receiver.recv().await {
            Some(update) => {
                trace!("Providing display update: {:?}", update);
                Ok(Some(update))
            }
            None => {
                debug!("Display update stream closed");
                Ok(None)
            }
        }
    }
}

// =============================================================================
// BUFFER TRANSFORM SUPPORT
// =============================================================================

/// Resolve the effective transform value from config and PipeWire metadata.
///
/// Config takes precedence: if set to anything other than "auto", it overrides
/// the PipeWire metadata value.
fn resolve_transform(config_value: &str, pw_transform: u32) -> u32 {
    match config_value {
        "auto" => pw_transform,
        "none" => 0,
        "90" => 1,
        "180" => 2,
        "270" => 3,
        "flipped" => 4,
        "flipped-90" => 5,
        "flipped-180" => 6,
        "flipped-270" => 7,
        _ => {
            warn!(
                "Unknown frame_transform config value '{}', using auto",
                config_value
            );
            pw_transform
        }
    }
}

/// Whether to stop waiting for the graphics pipeline and send bitmaps.
///
/// A client the server didn't offer the pipeline will never complete it, so
/// it gets bitmaps at once; one that was offered it gets `timeout` to finish
/// the capability exchange first.
fn egfx_wait_over(
    client_offered_egfx: bool,
    waited: std::time::Duration,
    timeout: std::time::Duration,
) -> bool {
    !client_offered_egfx || timeout < waited
}

/// Converts an RGBx/RGBA frame to BGRx/BGRA by swapping the red and blue bytes.
///
/// The H.264 colour conversion assumes BGR byte order and never reads the
/// frame's format label, so a source that negotiated RGB order (COSMIC's
/// screencast only offers RGBA) would show red and blue swapped. A DMA-BUF
/// frame can't be touched on the CPU and passes through unchanged.
fn into_bgr_order(mut frame: VideoFrame) -> VideoFrame {
    let bgr_label = match frame.format {
        lamco_pipewire::PixelFormat::RGBx => lamco_pipewire::PixelFormat::BGRx,
        lamco_pipewire::PixelFormat::RGBA => lamco_pipewire::PixelFormat::BGRA,
        _ => return frame,
    };
    let lamco_pipewire::FrameBuffer::Memory(pixels) = &mut frame.buffer else {
        return frame;
    };
    for pixel in std::sync::Arc::make_mut(pixels).as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    frame.format = bgr_label;
    frame
}

/// Direct capture sends complete pictures. PipeWire can also queue cursor-only
/// updates and one-off cursor bitmaps, so leave its queue in order.
fn latest_direct_frame(
    mut frame: VideoFrame,
    rx: &mut mpsc::Receiver<VideoFrame>,
    last_avc_frame: Option<u64>,
) -> VideoFrame {
    // Bound the work even if the producer refills the queue as we drain it.
    for _ in 0..rx.len() {
        let Ok(next) = rx.try_recv() else { break };
        frame = next;
    }

    // The direct adapter numbers frames before enqueueing them. Damage is
    // relative to the preceding capture, even if it was dropped upstream,
    // paced out or skipped above. On a gap let the detector compare pixels.
    if last_avc_frame.is_none_or(|id| id.checked_add(1) != Some(frame.frame_id)) {
        frame.damage_regions.clear();
    }
    frame
}

/// Apply a buffer transform to pixel data.
///
/// Implements all 8 values from the SPA/wl_output transform spec using
/// three primitive operations: flip_vertical, flip_horizontal, transpose.
///
/// Returns (transformed_data, new_width, new_height, new_stride).
/// For 90/270 rotations, width and height are swapped.
fn apply_frame_transform(
    data: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    transform: u32,
    bpp: u32,
) -> (Vec<u8>, u32, u32, u32) {
    if transform == 0 {
        return (data.to_vec(), width, height, stride);
    }

    debug!(
        "Applying buffer transform {} to {}x{} frame",
        transform, width, height
    );

    match transform {
        // 180: flip_vertical + flip_horizontal
        2 => {
            let mut buf = data.to_vec();
            flip_vertical(&mut buf, width, height, stride);
            flip_horizontal(&mut buf, width, height, stride, bpp);
            (buf, width, height, stride)
        }
        // Flipped (4): flip_horizontal only
        4 => {
            let mut buf = data.to_vec();
            flip_horizontal(&mut buf, width, height, stride, bpp);
            (buf, width, height, stride)
        }
        // Flipped180 (6): flip_vertical only — single-pass reverse-order copy
        6 => {
            let stride = stride as usize;
            let height = height as usize;
            let mut buf = Vec::with_capacity(stride * height);
            for row in (0..height).rev() {
                let start = row * stride;
                buf.extend_from_slice(&data[start..start + stride]);
            }
            (buf, width, height as u32, stride as u32)
        }
        // 90 CCW (1): transpose + flip_horizontal
        1 => {
            let (transposed, new_stride) = transpose(data, width, height, stride, bpp);
            let mut buf = transposed;
            flip_horizontal(&mut buf, height, width, new_stride, bpp);
            (buf, height, width, new_stride)
        }
        // 270 CCW (3): transpose + flip_vertical
        3 => {
            let (transposed, new_stride) = transpose(data, width, height, stride, bpp);
            let mut buf = transposed;
            flip_vertical(&mut buf, height, width, new_stride);
            (buf, height, width, new_stride)
        }
        // Flipped90 (5): transpose only
        5 => {
            let (transposed, new_stride) = transpose(data, width, height, stride, bpp);
            (transposed, height, width, new_stride)
        }
        // Flipped270 (7): flip_horizontal + transpose
        7 => {
            let mut buf = data.to_vec();
            flip_horizontal(&mut buf, width, height, stride, bpp);
            let (transposed, new_stride) = transpose(&buf, width, height, stride, bpp);
            (transposed, height, width, new_stride)
        }
        _ => {
            warn!(
                "Unknown transform value {}, returning data unchanged",
                transform
            );
            (data.to_vec(), width, height, stride)
        }
    }
}

/// Reverse row order in-place.
fn flip_vertical(data: &mut [u8], _width: u32, height: u32, stride: u32) {
    let stride = stride as usize;
    let height = height as usize;
    let mut top = 0usize;
    let mut bottom = (height - 1) * stride;

    while top < bottom {
        // Swap rows in-place
        for i in 0..stride {
            data.swap(top + i, bottom + i);
        }
        top += stride;
        bottom -= stride;
    }
}

/// Reverse pixel order within each row in-place.
fn flip_horizontal(data: &mut [u8], width: u32, height: u32, stride: u32, bpp: u32) {
    let width = width as usize;
    let height = height as usize;
    let stride = stride as usize;
    let bpp = bpp as usize;

    for row in 0..height {
        let row_start = row * stride;
        let mut left = 0usize;
        let mut right = width - 1;

        while left < right {
            let l_off = row_start + left * bpp;
            let r_off = row_start + right * bpp;

            for b in 0..bpp {
                data.swap(l_off + b, r_off + b);
            }
            left += 1;
            right -= 1;
        }
    }
}

/// Transpose image: swap rows and columns.
/// Output dimensions are height x width (swapped).
/// Returns (new_data, new_stride).
fn transpose(data: &[u8], width: u32, height: u32, stride: u32, bpp: u32) -> (Vec<u8>, u32) {
    let width = width as usize;
    let height = height as usize;
    let stride = stride as usize;
    let bpp = bpp as usize;

    // Output is height-wide and width-tall
    let new_width = height;
    let new_stride = new_width * bpp;
    let new_height = width;

    let mut out = vec![0u8; new_stride * new_height];

    for y in 0..height {
        for x in 0..width {
            let src_off = y * stride + x * bpp;
            let dst_off = x * new_stride + y * bpp;

            out[dst_off..dst_off + bpp].copy_from_slice(&data[src_off..src_off + bpp]);
        }
    }

    (out, new_stride as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{BitmapData, Rectangle};

    fn resize_to(width: u16) -> ResizeRequest {
        ResizeRequest {
            monitors: vec![MonitorResize {
                stream_index: 0,
                width,
                height: 800,
            }],
        }
    }

    /// One short stall is a hiccup (the 1.4.6 test desktops showed one of 51 to
    /// 117 ms each); repeated or long ones are what the warning is for.
    #[test]
    fn a_single_short_stall_is_not_worth_a_warning() {
        assert!(!stalls_are_worth_a_warning(1, 51));
        assert!(!stalls_are_worth_a_warning(1, 117));
        assert!(!stalls_are_worth_a_warning(2, 249));
        assert!(!stalls_are_worth_a_warning(6, 81));
        assert!(stalls_are_worth_a_warning(10, 51));
        assert!(stalls_are_worth_a_warning(1, 250));
    }

    /// Bug 75 and design 21: a client that wasn't offered the graphics pipeline
    /// gets bitmaps straight away instead of after the EGFX timeout.
    #[test]
    fn a_client_without_the_graphics_pipeline_waits_for_nothing() {
        let timeout = std::time::Duration::from_secs(5);
        assert!(egfx_wait_over(false, std::time::Duration::ZERO, timeout));
    }

    /// A client that was offered the pipeline keeps the full timeout to finish
    /// its capability exchange, and no longer.
    #[test]
    fn a_client_offered_the_graphics_pipeline_waits_for_the_timeout() {
        let timeout = std::time::Duration::from_secs(5);
        assert!(!egfx_wait_over(
            true,
            std::time::Duration::from_secs(1),
            timeout
        ));
        assert!(!egfx_wait_over(true, timeout, timeout));
        assert!(egfx_wait_over(
            true,
            timeout + std::time::Duration::from_millis(1),
            timeout
        ));
    }

    /// Bug 68: a burst of requests the pipeline can't take in time must leave
    /// the size the client ended on, however long the burst is.
    #[test]
    fn resize_slot_keeps_the_newest_request() {
        let slot = ResizeSlot::default();
        let pipeline_end = slot.clone();

        assert!(!slot.put(resize_to(1000)));
        for width in 1001..=1010 {
            assert!(slot.put(resize_to(width)), "an untaken request is replaced");
        }

        let taken = pipeline_end.take().expect("a request is pending");
        assert_eq!(taken.monitors[0].width, 1010);
        assert!(pipeline_end.take().is_none(), "taking empties the slot");
        assert!(!slot.put(resize_to(1280)), "nothing pending after a take");
    }

    fn captured(node_id: u32, position: (i32, i32), size: (u32, u32)) -> StreamInfo {
        StreamInfo {
            node_id,
            position,
            size,
            source_type: lamco_portal::SourceType::Monitor,
            mapping_id: None,
            pipewire_serial: None,
        }
    }

    #[test]
    fn the_pointer_table_names_each_output_by_its_capture_and_counts_from_the_canvas_origin() {
        let monitors = input_monitors(&[
            captured(50, (0, 0), (1280, 800)),
            captured(51, (-1280, 100), (1280, 800)),
        ]);

        assert_eq!(monitors[0].id, 50);
        assert_eq!((monitors[0].stream_x, monitors[0].stream_y), (1280, 0));
        assert!(monitors[0].is_primary);
        assert_eq!(monitors[1].id, 51);
        assert_eq!((monitors[1].stream_x, monitors[1].stream_y), (0, 100));
        assert_eq!((monitors[1].x, monitors[1].y), (-1280, 100));
    }

    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Everything `body` logs, at every level.
    fn logged(body: impl FnOnce()) -> String {
        let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&out);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .with_writer(move || CapturedLog(std::sync::Arc::clone(&sink)))
            .finish();
        tracing::subscriber::with_default(subscriber, body);
        String::from_utf8(out.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn an_encoder_failing_every_frame_is_said_at_warn_twice_then_left_at_trace() {
        let mut run = EncodeFailureRun::default();
        let log = logged(|| {
            for _ in 0..40 {
                run.failed("AVC420", &"NeedMoreInput");
            }
            run.succeeded();
        });

        let warns: Vec<&str> = log.lines().filter(|l| l.contains("WARN")).collect();
        assert_eq!(warns.len(), 2, "{log}");
        assert!(warns[0].contains("failed, frame dropped: NeedMoreInput"));
        assert!(warns[1].contains("has failed 30 frames in a row"));
        assert!(log.contains("working again after 40 failed frames"));
    }

    #[test]
    fn an_encoder_that_fails_now_and_then_warns_once_a_minute() {
        let mut run = EncodeFailureRun::default();
        let log = logged(|| {
            for _ in 0..5 {
                run.failed("AVC420", &"busy");
                run.succeeded();
            }
        });

        assert_eq!(
            log.lines().filter(|l| l.contains("WARN")).count(),
            1,
            "{log}"
        );
        assert!(!log.contains("working again"));
    }

    #[test]
    fn the_compositor_is_asked_for_the_rate_the_pipeline_can_use() {
        let mut config = crate::config::Config::default_config().unwrap();
        assert_eq!(LamcoDisplayHandler::stream_fps(&config), 30);

        config.performance.adaptive_fps.max_fps = 60;
        assert_eq!(LamcoDisplayHandler::stream_fps(&config), 60);

        // With adaptive fps off the pipeline runs at the configured target.
        config.performance.adaptive_fps.enabled = false;
        config.video.target_fps = 15;
        assert_eq!(LamcoDisplayHandler::stream_fps(&config), 15);

        // A zero would make the producer's rate range empty.
        config.video.target_fps = 0;
        assert_eq!(LamcoDisplayHandler::stream_fps(&config), 1);
    }

    #[tokio::test]
    async fn test_pixel_format_conversion() {
        // Test our format conversion logic
        let formats = vec![
            (RdpPixelFormat::BgrX32, IronPixelFormat::BgrX32),
            // Bgr24 and Rgb16 get converted to 32-bit formats
        ];

        for (our_format, iron_format) in formats {
            // Verify bytes_per_pixel matches
            let our_bpp = match our_format {
                RdpPixelFormat::BgrX32 => 4,
                RdpPixelFormat::Bgr24 => 3,
                RdpPixelFormat::Rgb16 => 2,
                RdpPixelFormat::Rgb15 => 2,
            };
            // IronRDP formats are all 32-bit
            let iron_bpp = iron_format.bytes_per_pixel();
            debug!(
                "Format {:?} -> {:?}: {} bpp -> {} bpp",
                our_format, iron_format, our_bpp, iron_bpp
            );
        }
    }

    #[tokio::test]
    async fn test_bitmap_data_structure() {
        // Verify our understanding of BitmapData structure
        let rect = Rectangle::new(0, 0, 100, 100);
        let data = BitmapData {
            rectangle: rect,
            format: RdpPixelFormat::BgrX32,
            data: vec![0u8; 100 * 100 * 4],
            compressed: false,
        };

        assert_eq!(data.rectangle.left, 0);
        assert_eq!(data.rectangle.top, 0);
        assert_eq!(data.rectangle.right, 100);
        assert_eq!(data.rectangle.bottom, 100);
        assert_eq!(data.data.len(), 100 * 100 * 4);
    }

    #[test]
    fn rgb_order_frames_are_swapped_to_bgr_order() {
        let mut frame = VideoFrame::new(1, 2, 1, 8, lamco_pipewire::PixelFormat::RGBA, 1);
        frame.buffer = lamco_pipewire::FrameBuffer::Memory(std::sync::Arc::new(vec![
            1, 2, 3, 255, 10, 20, 30, 255,
        ]));

        let out = into_bgr_order(frame);

        assert_eq!(out.format, lamco_pipewire::PixelFormat::BGRA);
        let lamco_pipewire::FrameBuffer::Memory(pixels) = &out.buffer else {
            panic!("expected a memory frame");
        };
        assert_eq!(pixels.as_slice(), &[3, 2, 1, 255, 30, 20, 10, 255]);
    }

    #[test]
    fn bgr_order_frames_are_left_alone() {
        let mut frame = VideoFrame::new(1, 1, 1, 4, lamco_pipewire::PixelFormat::BGRx, 1);
        frame.buffer = lamco_pipewire::FrameBuffer::Memory(std::sync::Arc::new(vec![1, 2, 3, 0]));

        let out = into_bgr_order(frame);

        assert_eq!(out.format, lamco_pipewire::PixelFormat::BGRx);
        let lamco_pipewire::FrameBuffer::Memory(pixels) = &out.buffer else {
            panic!("expected a memory frame");
        };
        assert_eq!(pixels.as_slice(), &[1, 2, 3, 0]);
    }

    fn frame_from(stream_id: u32) -> VideoFrame {
        VideoFrame::new(1, 4, 4, 16, lamco_pipewire::PixelFormat::BGRx, stream_id)
    }

    fn direct_frame(id: u64) -> VideoFrame {
        let mut frame = frame_from(73);
        frame.frame_id = id;
        frame
            .damage_regions
            .push(lamco_pipewire::ffi::DamageRegion::new(1, 1, 2, 2));
        frame
    }

    #[test]
    fn direct_capture_keeps_damage_only_for_consecutive_pictures() {
        let (_tx, mut rx) = mpsc::channel(4);
        let next = latest_direct_frame(direct_frame(4), &mut rx, Some(3));
        assert_eq!(next.damage_regions.len(), 1);
        for previous in [None, Some(2), Some(4)] {
            let frame = latest_direct_frame(direct_frame(4), &mut rx, previous);
            assert!(frame.damage_regions.is_empty());
        }
    }

    #[test]
    fn a_queued_picture_supersedes_the_one_received_during_the_idle_wait() {
        let (tx, mut rx) = mpsc::channel(4);
        tx.try_send(direct_frame(3)).unwrap();
        tx.try_send(direct_frame(4)).unwrap();

        let frame = latest_direct_frame(direct_frame(2), &mut rx, Some(1));
        assert_eq!(frame.frame_id, 4);
        assert!(frame.damage_regions.is_empty());
        assert!(rx.is_empty());
    }

    #[test]
    fn frame_routes_follow_a_rebound_stream() {
        let routes = FrameRoutes::default();
        let (tx, mut rx) = mpsc::channel(4);
        routes.insert(73, tx);

        assert!(routes.route(frame_from(73)));
        assert_eq!(rx.try_recv().unwrap().monitor_index, 73);

        // Re-established session: Mutter hands out a new node for the stream.
        assert!(!routes.route(frame_from(67)));
        assert!(routes.rekey(73, 67));
        assert!(routes.route(frame_from(67)));
        assert_eq!(rx.try_recv().unwrap().monitor_index, 67);
        assert!(!routes.route(frame_from(73)));
    }

    #[test]
    fn frame_routes_rekey_to_a_reused_node_id() {
        let routes = FrameRoutes::default();
        let (tx, mut rx) = mpsc::channel(4);
        routes.insert(59, tx);

        assert!(routes.rekey(59, 59));
        assert!(routes.route(frame_from(59)));
        assert!(rx.try_recv().is_ok());
        assert!(!routes.rekey(73, 67));
    }

    /// The padded frame is the picture with its last column and last row repeated.
    fn padded_reference(data: &[u8], width: u32, height: u32, aw: u32, ah: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity((aw * ah * 4) as usize);
        for y in 0..ah {
            let row = (y.min(height - 1) * width * 4) as usize;
            for x in 0..aw {
                let pixel = row + (x.min(width - 1) * 4) as usize;
                out.extend_from_slice(&data[pixel..pixel + 4]);
            }
        }
        out
    }

    #[test]
    fn padding_into_a_stale_buffer_repeats_the_edges_and_leaves_nothing_behind() {
        // 1920x1080 pads rows only, 1366x768 columns only, 30x20 both.
        for (width, height) in [(1920u32, 1080u32), (1366, 768), (30, 20)] {
            let (aw, ah) = (
                crate::egfx::align_to_16(width),
                crate::egfx::align_to_16(height),
            );
            let data: Vec<u8> = (0..(width * height * 4) as usize)
                .map(|i| (i.wrapping_mul(31) ^ (i >> 3)) as u8)
                .collect();
            let expected = padded_reference(&data, width, height, aw, ah);

            // A kept buffer that is larger, smaller, and the same size, full of stale bytes.
            for kept_len in [expected.len() + 64, 1, expected.len()] {
                let mut padded = vec![0xAA; kept_len];
                LamcoDisplayHandler::pad_frame_to_aligned(
                    &mut padded,
                    &data,
                    width,
                    height,
                    aw,
                    ah,
                );
                assert!(
                    padded == expected,
                    "{width}x{height} from {kept_len} stale bytes"
                );
            }
        }
    }
}
