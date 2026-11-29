//! What leaves the engine: encoded payloads with the rectangles they are
//! painted inside, and a report of how the frame was taken. Never a PDU
//! (ADR-MC-013); the product wraps regions into its wire format.

use std::time::Duration;

use crate::frame::Rect;

/// The codec of a region's payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// H.264 4:2:0, one Annex B picture.
    Avc420,
    /// H.264 4:4:4 as two 4:2:0 views (MS-RDPEGFX 2.2.4.5).
    Avc444,
    /// A lossless ClearCodec tile.
    ClearCodec,
    /// A RemoteFX Progressive frame.
    RfxProgressive,
}

impl Codec {
    /// A video codec, as opposed to a lossless or progressive tile codec.
    pub fn is_video(self) -> bool {
        match self {
            Self::Avc420 | Self::Avc444 => true,
            Self::ClearCodec | Self::RfxProgressive => false,
        }
    }
}

/// A region's encoded bytes.
#[derive(Debug, Clone)]
pub enum Payload {
    /// One H.264 Annex B bitstream of the whole picture, painted inside the
    /// region's rectangles.
    H264(Vec<u8>),
    /// AVC444: the main view and, unless the encoder omitted it this frame,
    /// the auxiliary view.
    H264Dual { main: Vec<u8>, aux: Option<Vec<u8>> },
    /// One lossless tile's ClearCodec stream.
    ClearCodec(Vec<u8>),
    /// A progressive frame's blocks, with the codec context they belong to.
    RfxProgressive { context: u32, blocks: Vec<u8> },
}

impl Payload {
    /// Bytes on the wire for this payload.
    pub fn len(&self) -> usize {
        match self {
            Self::H264(data) | Self::ClearCodec(data) => data.len(),
            Self::H264Dual { main, aux } => main.len() + aux.as_ref().map_or(0, Vec::len),
            Self::RfxProgressive { blocks, .. } => blocks.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One encoded region of a frame.
#[derive(Debug, Clone)]
pub struct EncodedRegion {
    pub codec: Codec,
    /// Where the payload is painted, in picture pixels. One rectangle for a
    /// tile; several for an H.264 picture that owns only parts of the
    /// picture (a mixed frame).
    pub rects: Vec<Rect>,
    pub payload: Payload,
    /// The payload does not predict from an earlier one (an IDR).
    pub keyframe: bool,
}

/// How a frame was taken.
#[derive(Debug, Clone)]
pub struct EncodeReport {
    /// The backend that encoded the video payload ("openh264", "vaapi",
    /// "nvenc", "vulkan-video"), or the lossless codec when there was none.
    pub backend: &'static str,
    /// The frame was taken on the GPU without a CPU copy.
    pub imported: bool,
    /// Time spent in the backends, mapping included on the nominal path.
    pub encode_time: Duration,
    /// Bytes across every region.
    pub bytes: usize,
}

/// One frame's regions and its report.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub regions: Vec<EncodedRegion>,
    pub report: EncodeReport,
}

impl EncodedFrame {
    /// The frame's video region, when it has one.
    pub fn video(&self) -> Option<&EncodedRegion> {
        self.regions.iter().find(|r| r.codec.is_video())
    }

    /// Whether the video region, if any, is a keyframe.
    pub fn keyframe(&self) -> bool {
        self.video().is_some_and(|r| r.keyframe)
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_lengths_count_every_view() {
        assert_eq!(Payload::H264(vec![1, 2, 3]).len(), 3);
        assert_eq!(
            Payload::H264Dual {
                main: vec![1, 2],
                aux: Some(vec![3]),
            }
            .len(),
            3
        );
        assert_eq!(
            Payload::H264Dual {
                main: vec![1, 2],
                aux: None,
            }
            .len(),
            2
        );
        assert!(Payload::ClearCodec(Vec::new()).is_empty());
    }

    #[test]
    fn the_video_region_is_the_one_a_transport_frames_first() {
        let frame = EncodedFrame {
            regions: vec![
                EncodedRegion {
                    codec: Codec::ClearCodec,
                    rects: vec![Rect::whole(64, 64)],
                    payload: Payload::ClearCodec(vec![0]),
                    keyframe: false,
                },
                EncodedRegion {
                    codec: Codec::Avc420,
                    rects: vec![Rect::whole(640, 480)],
                    payload: Payload::H264(vec![0, 0, 0, 1]),
                    keyframe: true,
                },
            ],
            report: EncodeReport {
                backend: "test",
                imported: false,
                encode_time: Duration::ZERO,
                bytes: 5,
            },
        };
        assert_eq!(frame.video().map(|r| r.codec), Some(Codec::Avc420));
        assert!(frame.keyframe());
        assert!(!frame.is_empty());
    }
}
