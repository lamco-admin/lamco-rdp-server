//! The backend contract (specification 02 section 4.6): one encoder of one
//! codec, told what it is given and reporting what it can take. Import of a
//! GPU buffer is a duty of a backend that advertises the format, never a
//! default that maps and copies behind the caller's back; the mapping for a
//! backend that cannot import is the engine's, in [`crate::map`], and it is
//! counted.

use crate::{
    frame::DmabufDesc,
    h264::encoder::{EncoderError, EncoderResult},
    output::Codec,
};

/// How long a backend takes, by class; selection and pacing read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyClass {
    /// A hardware encoder tuned for low latency.
    Microsecond,
    /// A hardware encoder in its default tuning.
    LowMs,
    /// A software encoder.
    Standard,
    /// A costly software codec.
    High,
}

/// What a backend is and takes.
#[derive(Debug, Clone)]
pub struct BackendInfo {
    /// "openh264", "vaapi", "nvenc", "vulkan-video".
    pub name: &'static str,
    pub codecs: Vec<Codec>,
    /// DRM formats and modifiers this backend imports without a copy; empty
    /// for one that cannot import.
    pub imports: Vec<(u32, Vec<u64>)>,
    /// The render node the backend encodes on, when it knows.
    pub device: Option<nix::libc::dev_t>,
    /// Takes NV12 the caller converted (the AVC444 views).
    pub takes_nv12: bool,
    pub latency: LatencyClass,
    /// Concurrent sessions the hardware allows, when the driver says.
    pub session_limit: Option<u32>,
    /// A hardware backend encodes at this macroblock-aligned size and takes
    /// no other; the stream pads to it. `None` for a backend that takes any
    /// even size.
    pub aligned: Option<(u32, u32)>,
}

impl BackendInfo {
    /// Whether this backend imports `fourcc` with `modifier`.
    pub fn imports(&self, fourcc: u32, modifier: u64) -> bool {
        self.imports
            .iter()
            .any(|(f, modifiers)| *f == fourcc && modifiers.contains(&modifier))
    }

    /// Whether this backend imports anything at all.
    pub fn imports_dmabuf(&self) -> bool {
        !self.imports.is_empty()
    }
}

/// What a backend is given to encode.
#[derive(Debug, Clone, Copy)]
pub enum Input<'a> {
    /// A GPU buffer, for a backend whose `info().imports` lists its format.
    Dmabuf(&'a DmabufDesc),
    /// NV12 the caller converted (the AVC444 views).
    Nv12 {
        data: &'a [u8],
        width: u32,
        height: u32,
    },
    /// Tightly packed BGRA rows.
    Bgra {
        data: &'a [u8],
        width: u32,
        height: u32,
    },
}

/// One encoded picture from a backend.
#[derive(Debug, Clone)]
pub struct Bitstream {
    /// Annex B for H.264; the codec's own stream otherwise.
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The picture was taken from a GPU buffer without a CPU copy.
    pub imported: bool,
}

/// Per-encode instructions.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeParams {
    /// Make this picture a keyframe.
    pub force_keyframe: bool,
}

/// One encoder of one codec. `Send` so a stream can live in an async task;
/// hardware encoders stay on their own thread behind a proxy.
pub trait Backend: Send {
    fn info(&self) -> &BackendInfo;

    /// Encode one picture. A backend whose `info().imports` lists the
    /// buffer's format takes `Input::Dmabuf` without a CPU copy and reports
    /// `imported`; one that does not refuses it, and the engine maps.
    /// `None` when rate control skipped the picture.
    fn encode(
        &mut self,
        input: Input<'_>,
        timestamp_ms: u64,
        params: &EncodeParams,
    ) -> EncoderResult<Option<Bitstream>>;

    /// The next picture is a keyframe.
    fn request_keyframe(&mut self);

    /// A new target bitrate, without a resolution change.
    fn set_bitrate(&mut self, kbps: u32) -> EncoderResult<()>;

    /// Raise the minimum QP while the client is backlogged; `None` restores
    /// the configured bound.
    fn set_qp_floor(&mut self, floor: Option<u32>) -> EncoderResult<()>;

    /// Flush what the backend holds; before it is dropped.
    fn flush(&mut self) -> EncoderResult<()> {
        Ok(())
    }
}

/// The error a backend returns when asked to import what it cannot.
pub fn no_import(name: &str) -> EncoderError {
    EncoderError::EncodeFailed(format!("{name} does not import DMA-BUFs"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(imports: Vec<(u32, Vec<u64>)>) -> BackendInfo {
        BackendInfo {
            name: "test",
            codecs: vec![Codec::Avc420],
            imports,
            device: None,
            takes_nv12: false,
            latency: LatencyClass::LowMs,
            session_limit: None,
            aligned: None,
        }
    }

    #[test]
    fn a_backend_imports_only_what_it_lists() {
        let none = info(Vec::new());
        assert!(!none.imports_dmabuf());
        assert!(!none.imports(0x3432_5241, 0));

        let linear_bgra = info(vec![(0x3432_5241, vec![0])]);
        assert!(linear_bgra.imports_dmabuf());
        assert!(linear_bgra.imports(0x3432_5241, 0));
        assert!(
            !linear_bgra.imports(0x3432_5241, 1 << 56),
            "another modifier"
        );
        assert!(!linear_bgra.imports(0x3432_5258, 0), "another format");
    }
}
