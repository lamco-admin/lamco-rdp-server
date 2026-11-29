//! Send-safe proxy to a hardware H.264 encoder running on a dedicated thread.
//!
//! Hardware encoders (VA-API especially) hold thread-affine, `!Send` GPU
//! handles, but the display pipeline is a `tokio::spawn`'d future that must be
//! `Send`. This proxy creates the encoder on, and never moves it off, one
//! dedicated OS thread, exchanging frames over channels. The proxy holds only
//! channels, so it is `Send`.
//!
//! Requests are serviced strictly in order on a single channel, so callers that
//! need a shared DPB across sequential encodes (the AVC444 main/aux pair) get it
//! for free by issuing those encodes back to back.

use std::sync::mpsc;

use super::create_hardware_encoder_nv12;
use crate::{
    backend::{Backend, BackendInfo, Bitstream, EncodeParams, Input, LatencyClass, no_import},
    config::HardwareEncodingConfig,
    h264::encoder::{EncoderError, EncoderResult},
    output::Codec,
};

/// A frame to encode, plus how it should be encoded.
enum Request {
    /// BGRA input; the encoder does its own color conversion (AVC420 path).
    Bgra {
        data: Vec<u8>,
        width: u32,
        height: u32,
        timestamp_ms: u64,
    },
    /// Pre-formed NV12 with an explicit IDR decision (AVC444 subframe path).
    Nv12 {
        data: Vec<u8>,
        width: u32,
        height: u32,
        timestamp_ms: u64,
        force_keyframe: bool,
    },
    /// A DMA-BUF the backend imports (or maps, when it cannot import).
    Dmabuf {
        desc: crate::frame::DmabufDesc,
        timestamp_ms: u64,
    },
    /// Force the next encoded frame to be an IDR.
    ForceKeyframe,
    /// Apply a new target bitrate (kbps). Backends that can't do this live
    /// report it once via `warn!` on the encoder thread and otherwise ignore it.
    SetBitrate(u32),
    /// Raise or restore the minimum QP; ignored by backends that can't.
    SetQpFloor(Option<u32>),
}

/// `Ok(Some((bitstream, is_keyframe)))`, `Ok(None)` when the encoder skipped the
/// frame (rate control), or `Err(message)` on failure.
type Response = Result<Option<(Vec<u8>, bool)>, String>;

/// What the thread sends back for a request: the response, and the request's pixel
/// buffer when it had one, so the handle can fill it again for the next frame.
type Reply = (Response, Option<Vec<u8>>);

/// Handle to a hardware encoder living on its own thread.
///
/// Dropping the handle drops the request sender, which ends the thread's
/// receive loop, and then waits for the thread: The encoder is destroyed on
/// its own thread before the handle's owner goes on. Left detached, a thread
/// still tearing its encoder down when the process exits races the GPU
/// driver's own exit handlers (NVIDIA's EGL library joins its threads and
/// unmaps itself while the encoder thread is still calling into it, a
/// segfault at exit seen 2026-10-23 with Vulkan Video on the RTX 4060).
pub struct HardwareEncoderThread {
    request_tx: mpsc::Sender<Request>,
    response_rx: mpsc::Receiver<Reply>,
    /// The pixel buffer the thread handed back with its last reply. A frame has to be
    /// copied to cross to the encoder thread; copying it into this buffer, and not into a
    /// new one per frame, keeps a frame-sized allocation out of every encode.
    spare: std::cell::RefCell<Vec<u8>>,
    /// What the backend on the thread reported at construction.
    info: BackendInfo,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for HardwareEncoderThread {
    fn drop(&mut self) {
        // Closing the request channel ends the thread's loop after the
        // request in hand, if any; the encoder is then dropped there.
        let (closed, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.request_tx, closed));
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!(
                backend = self.info.name,
                "the hardware encoder thread panicked while stopping"
            );
        }
    }
}

impl HardwareEncoderThread {
    /// Spawn the thread and build a hardware encoder at `(width, height)`.
    /// Blocks until the encoder is constructed, so a build failure is reported
    /// here (and the caller can fall back to software) rather than mid-stream.
    pub fn spawn(
        hw_config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        Self::spawn_inner(hw_config, width, height, false, super::VideoCodec::H264)
    }

    /// Like [`spawn`](Self::spawn) for `codec`.
    pub fn spawn_for(
        hw_config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
        codec: super::VideoCodec,
    ) -> Result<Self, String> {
        Self::spawn_inner(hw_config, width, height, false, codec)
    }

    /// Like [`spawn`](Self::spawn) for callers that feed pre-formed NV12 (hardware AVC444): only a
    /// backend with `encode_nv12` is accepted, and one without is skipped for the next in the list.
    pub fn spawn_nv12(
        hw_config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        Self::spawn_inner(hw_config, width, height, true, super::VideoCodec::H264)
    }

    fn spawn_inner(
        hw_config: &HardwareEncodingConfig,
        width: u32,
        height: u32,
        need_nv12: bool,
        codec: super::VideoCodec,
    ) -> Result<Self, String> {
        let thread_config = hw_config.clone();
        let (request_tx, request_rx) = mpsc::channel::<Request>();
        let (response_tx, response_rx) = mpsc::channel::<Reply>();
        type Init = (
            &'static str,
            bool,
            Vec<(u32, Vec<u64>)>,
            Option<nix::libc::dev_t>,
        );
        let (init_tx, init_rx) = mpsc::channel::<Result<Init, String>>();

        let thread = std::thread::Builder::new()
            .name("lamco-hw-encoder".to_string())
            .spawn(move || {
                let created = if need_nv12 {
                    create_hardware_encoder_nv12(&thread_config, width, height)
                } else {
                    super::create_hardware_encoder_for(&thread_config, width, height, codec)
                };
                let mut encoder = match created {
                    Ok(enc) => {
                        let _ = init_tx.send(Ok((
                            enc.backend_name(),
                            enc.supports_nv12(),
                            enc.imports(),
                            enc.device(),
                        )));
                        enc
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e.to_string()));
                        return;
                    }
                };

                let mut bitrate_update_unsupported_logged = false;
                let mut qp_floor_unsupported_logged = false;
                while let Ok(req) = request_rx.recv() {
                    let reply: Reply = match req {
                        Request::Bgra {
                            data,
                            width,
                            height,
                            timestamp_ms,
                        } => (
                            encoder
                                .encode_bgra(&data, width, height, timestamp_ms)
                                .map(|opt| opt.map(|f| (f.data, f.is_keyframe)))
                                .map_err(|e| e.to_string()),
                            Some(data),
                        ),
                        Request::Nv12 {
                            data,
                            width,
                            height,
                            timestamp_ms,
                            force_keyframe,
                        } => (
                            encoder
                                .encode_nv12(&data, width, height, timestamp_ms, force_keyframe)
                                .map(|opt| opt.map(|f| (f.data, f.is_keyframe)))
                                .map_err(|e| e.to_string()),
                            Some(data),
                        ),
                        Request::Dmabuf { desc, timestamp_ms } => (
                            encoder
                                .encode_dmabuf(&desc, timestamp_ms)
                                .map(|opt| opt.map(|f| (f.data, f.is_keyframe)))
                                .map_err(|e| e.to_string()),
                            None,
                        ),
                        Request::ForceKeyframe => {
                            encoder.force_keyframe();
                            continue;
                        }
                        Request::SetBitrate(kbps) => {
                            if let Err(e) = encoder.set_bitrate(kbps) {
                                // Adaptive bitrate asks every few seconds; say it once.
                                if std::mem::replace(&mut bitrate_update_unsupported_logged, true) {
                                    tracing::debug!(
                                        backend = encoder.backend_name(),
                                        "hardware encoder rejected a live bitrate update: {e}"
                                    );
                                } else {
                                    tracing::warn!(
                                        backend = encoder.backend_name(),
                                        "hardware encoder cannot change bitrate live, adaptive bitrate has no effect on it: {e}"
                                    );
                                }
                            }
                            continue;
                        }
                        Request::SetQpFloor(floor) => {
                            // The display loop sends the floor with every frame; say it once.
                            if let Err(e) = encoder.set_qp_floor(floor)
                                && !std::mem::replace(&mut qp_floor_unsupported_logged, true)
                            {
                                tracing::debug!(
                                    backend = encoder.backend_name(),
                                    "hardware encoder keeps its own QP bounds: {e}"
                                );
                            }
                            continue;
                        }
                    };
                    if response_tx.send(reply).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed to spawn hardware encoder thread: {e}"))?;

        let (backend_name, supports_nv12, imports, reported) = init_rx
            .recv()
            .map_err(|_| "hardware encoder thread exited during init".to_string())??;

        // A backend that knows its render node says so (Vulkan Video, from
        // its adapter); the VA-API backend encodes on the configured node.
        let device = reported.or_else(|| {
            (backend_name == "vaapi")
                .then(|| std::fs::metadata(&hw_config.vaapi_device).ok())
                .flatten()
                .map(|m| std::os::unix::fs::MetadataExt::rdev(&m))
        });
        let mut codecs = vec![Codec::Avc420];
        if supports_nv12 {
            codecs.push(Codec::Avc444);
        }
        Ok(Self {
            request_tx,
            response_rx,
            spare: std::cell::RefCell::new(Vec::new()),
            thread: Some(thread),
            info: BackendInfo {
                name: backend_name,
                codecs,
                imports,
                device,
                takes_nv12: supports_nv12,
                latency: LatencyClass::LowMs,
                session_limit: None,
                aligned: Some((width, height)),
            },
        })
    }

    /// Backend that was actually built (e.g. `"vaapi"`).
    pub fn backend_name(&self) -> &'static str {
        self.info.name
    }

    /// Whether the built backend has a real `encode_nv12` implementation
    /// (needed for the AVC444 dual-view hardware path).
    pub fn supports_nv12(&self) -> bool {
        self.info.takes_nv12
    }

    /// Whether the built backend imports DMA-BUFs on the GPU.
    pub fn supports_dmabuf_import(&self) -> bool {
        self.info.imports_dmabuf()
    }

    /// Encode a frame from a DMA-BUF (AVC420), on the encoder thread. The
    /// backend imports it when it can and maps it otherwise. Blocks until
    /// the encoder responds.
    pub fn encode_dmabuf(&self, desc: crate::frame::DmabufDesc, timestamp_ms: u64) -> Response {
        self.request_tx
            .send(Request::Dmabuf { desc, timestamp_ms })
            .map_err(|_| "hardware encoder thread is gone".to_string())?;
        self.recv()
    }

    /// Encode a BGRA frame (AVC420). Blocks until the encoder responds.
    pub fn encode_bgra(
        &self,
        data: Vec<u8>,
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> Response {
        self.request_tx
            .send(Request::Bgra {
                data,
                width,
                height,
                timestamp_ms,
            })
            .map_err(|_| "hardware encoder thread is gone".to_string())?;
        self.recv()
    }

    /// Encode a pre-formed NV12 frame with an explicit IDR decision (AVC444).
    pub fn encode_nv12(
        &self,
        data: Vec<u8>,
        width: u32,
        height: u32,
        timestamp_ms: u64,
        force_keyframe: bool,
    ) -> Response {
        self.request_tx
            .send(Request::Nv12 {
                data,
                width,
                height,
                timestamp_ms,
                force_keyframe,
            })
            .map_err(|_| "hardware encoder thread is gone".to_string())?;
        self.recv()
    }

    /// Force the next encoded frame to be an IDR. Fire-and-forget: no response is
    /// expected, keeping the request/response channels one-to-one for encodes.
    pub fn force_keyframe(&self) {
        let _ = self.request_tx.send(Request::ForceKeyframe);
    }

    /// Apply a new target bitrate (kbps). Fire-and-forget, same rationale as
    /// `force_keyframe`. Backends without live bitrate support log once on
    /// the encoder thread and otherwise ignore it.
    pub fn set_bitrate(&self, kbps: u32) {
        let _ = self.request_tx.send(Request::SetBitrate(kbps));
    }

    /// Raise or restore the minimum QP. Fire-and-forget like `set_bitrate`.
    pub fn set_qp_floor(&self, floor: Option<u32>) {
        let _ = self.request_tx.send(Request::SetQpFloor(floor));
    }

    fn recv(&self) -> Response {
        let (response, buffer) = self
            .response_rx
            .recv()
            .map_err(|_| "hardware encoder thread is gone".to_string())?;
        if let Some(buffer) = buffer {
            self.spare.replace(buffer);
        }
        response
    }

    /// The buffer the thread handed back with its last reply, for the caller to fill with the
    /// next frame and pass to [`encode_bgra`](Self::encode_bgra) or
    /// [`encode_nv12`](Self::encode_nv12). Empty before the first reply.
    pub fn take_spare(&self) -> Vec<u8> {
        self.spare.take()
    }

    /// `data` copied into the buffer the thread last handed back.
    fn copy_for_thread(&self, data: &[u8]) -> Vec<u8> {
        let mut buffer = self.take_spare();
        buffer.clear();
        buffer.extend_from_slice(data);
        buffer
    }
}

impl Backend for HardwareEncoderThread {
    fn info(&self) -> &BackendInfo {
        &self.info
    }

    fn encode(
        &mut self,
        input: Input<'_>,
        timestamp_ms: u64,
        params: &EncodeParams,
    ) -> EncoderResult<Option<Bitstream>> {
        let hardware = |e: String| EncoderError::EncodeFailed(format!("hardware encode: {e}"));
        let (result, imported) = match input {
            Input::Bgra {
                data,
                width,
                height,
            } => {
                if params.force_keyframe {
                    self.force_keyframe();
                }
                let frame = self.copy_for_thread(data);
                (self.encode_bgra(frame, width, height, timestamp_ms), false)
            }
            Input::Nv12 {
                data,
                width,
                height,
            } => {
                let frame = self.copy_for_thread(data);
                (
                    self.encode_nv12(frame, width, height, timestamp_ms, params.force_keyframe),
                    false,
                )
            }
            Input::Dmabuf(desc) => {
                if !self.info.imports(desc.fourcc, desc.modifier) {
                    return Err(no_import(self.info.name));
                }
                if params.force_keyframe {
                    self.force_keyframe();
                }
                (self.encode_dmabuf(desc.clone(), timestamp_ms), true)
            }
        };
        Ok(result.map_err(hardware)?.map(|(data, keyframe)| Bitstream {
            data,
            keyframe,
            imported,
        }))
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe();
    }

    fn set_bitrate(&mut self, kbps: u32) -> EncoderResult<()> {
        HardwareEncoderThread::set_bitrate(self, kbps);
        Ok(())
    }

    fn set_qp_floor(&mut self, floor: Option<u32>) -> EncoderResult<()> {
        HardwareEncoderThread::set_qp_floor(self, floor);
        Ok(())
    }
}
