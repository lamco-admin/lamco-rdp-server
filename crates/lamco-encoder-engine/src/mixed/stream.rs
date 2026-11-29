//! The mixed-frame router as a stream: it plans which tiles go lossless and
//! which the H.264 picture owns, takes the H.264 bitstream the caller's
//! stream produced, and composes one [`EncodedFrame`] of regions. The
//! commit (what the client now holds) happens when the frame is composed,
//! because the ClearCodec tiles have already advanced the sequence the
//! client checks.
//!
//! Tile fingerprinting and ClearCodec encoding read pixels, so on a GPU
//! buffer source this is the nominal path until tile classification runs
//! on the GPU (specification 02 section 4.3).

use std::time::{Duration, Instant};

use super::{FramePlan, MulticodecConfig, MulticodecEngine, MulticodecStats, TileRect};
use crate::{
    frame::Rect,
    output::{Codec, EncodeReport, EncodedFrame, EncodedRegion, Payload},
};

/// The router over one surface.
pub struct MixedStream {
    router: MulticodecEngine,
}

/// What one frame should carry; handed back to [`MixedStream::compose`]
/// with the H.264 bitstream, if the plan asked for one.
pub struct MixedPlan {
    plan: FramePlan,
    width: u16,
    height: u16,
}

impl MixedPlan {
    /// Whether the plan has anything to send.
    pub fn is_empty(&self) -> bool {
        self.plan.is_empty()
    }

    /// Whether the H.264 picture must be encoded for this frame.
    pub fn needs_h264(&self) -> bool {
        !self.plan.h264_regions.is_empty()
    }

    /// Whether the plan carries lossless tiles.
    pub fn has_lossless(&self) -> bool {
        !self.plan.lossless.is_empty()
    }

    pub fn lossless_bytes(&self) -> usize {
        self.plan.lossless_bytes()
    }
}

/// The H.264 picture the caller encoded for a plan.
pub struct H264Picture {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The stream's report for it: the backend, whether it was imported,
    /// and the encode time.
    pub report: EncodeReport,
}

impl MixedStream {
    /// `width` and `height` are the surface (display) size.
    pub fn new(config: MulticodecConfig, width: u16, height: u16) -> Self {
        Self {
            router: MulticodecEngine::new(config, width, height),
        }
    }

    /// Forget what the client holds (new surface, decoder reset): the next
    /// frame sends everything.
    pub fn reset(&mut self) {
        self.router.reset();
    }

    /// The surface size the stream was built for.
    pub fn size(&self) -> (u16, u16) {
        self.router.size()
    }

    pub fn stats(&self) -> &MulticodecStats {
        self.router.stats()
    }

    /// Whether a settled H.264 tile is waiting for its lossless refresh, so
    /// the pipeline should run a frame even with no new damage.
    pub fn refresh_due(&self, now: Instant, rtt: Duration) -> bool {
        self.router.refresh_due(now, rtt)
    }

    /// Decide what to send for a picture (BGRx, `stride` bytes per row, at
    /// least the surface size). `client_backlogged` holds refreshes back.
    pub fn plan(
        &mut self,
        pixels: &[u8],
        stride: usize,
        now: Instant,
        rtt: Duration,
        client_backlogged: bool,
    ) -> MixedPlan {
        let (width, height) = self.router.size();
        MixedPlan {
            plan: self
                .router
                .plan(pixels, stride, now, rtt, client_backlogged),
            width,
            height,
        }
    }

    /// Compose the frame for `plan` from the H.264 picture the caller
    /// encoded (`None` when the plan needed none, or the encoder skipped it)
    /// and the plan's lossless tiles, and record what the client will hold.
    /// `None` when nothing is left to send.
    pub fn compose(
        &mut self,
        mut plan: MixedPlan,
        h264: Option<H264Picture>,
        now: Instant,
    ) -> Option<EncodedFrame> {
        if h264.is_none() && plan.plan.lossless.is_empty() {
            return None;
        }
        // Committed before sending: the ClearCodec tiles have already advanced
        // the sequence the client checks, so a frame that then fails to go out
        // ends mixed frames for this connection (the caller's rule).
        self.router.committed(&plan.plan, h264.is_some(), now);

        let mut regions = Vec::with_capacity(plan.plan.lossless.len() + 1);
        let mut report = EncodeReport {
            backend: "clearcodec",
            imported: false,
            encode_time: Duration::ZERO,
            bytes: 0,
        };
        if let Some(picture) = h264 {
            let rects = std::mem::take(&mut plan.plan.h264_regions)
                .into_iter()
                .map(rect_of)
                .collect();
            report = picture.report;
            regions.push(EncodedRegion {
                codec: Codec::Avc420,
                rects,
                payload: Payload::H264(picture.data),
                keyframe: picture.keyframe,
            });
        }
        // After the H.264 region, so they win where the two meet.
        for tile in std::mem::take(&mut plan.plan.lossless) {
            regions.push(EncodedRegion {
                codec: Codec::ClearCodec,
                rects: vec![rect_of(tile.rect)],
                payload: Payload::ClearCodec(tile.clearcodec),
                keyframe: false,
            });
        }
        report.bytes = regions.iter().map(|r| r.payload.len()).sum();
        let _ = (plan.width, plan.height);
        Some(EncodedFrame { regions, report })
    }
}

fn rect_of(rect: TileRect) -> Rect {
    Rect {
        x: u32::from(rect.x),
        y: u32::from(rect.y),
        width: u32::from(rect.width),
        height: u32::from(rect.height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 128 by 64 picture: the left tile dark, the right tile a gradient
    /// too costly for lossless.
    fn picture(seed: u8) -> Vec<u8> {
        let mut pixels = vec![0u8; 128 * 64 * 4];
        for y in 0..64 {
            for x in 64..128 {
                let at = (y * 128 + x) * 4;
                let v = ((x * 3 + y * 5) as u8).wrapping_mul(seed.wrapping_add(1));
                pixels[at] = v;
                pixels[at + 1] = v.wrapping_mul(7);
                pixels[at + 2] = v.wrapping_mul(13);
                pixels[at + 3] = 255;
            }
        }
        pixels
    }

    #[test]
    fn a_composed_frame_puts_the_video_region_first() {
        let mut stream = MixedStream::new(MulticodecConfig::default(), 128, 64);
        let now = Instant::now();
        let plan = stream.plan(&picture(1), 128 * 4, now, Duration::ZERO, false);
        assert!(!plan.is_empty());
        let h264 = plan.needs_h264().then(|| H264Picture {
            data: vec![0, 0, 0, 1, 0x65],
            keyframe: true,
            report: EncodeReport {
                backend: "test",
                imported: true,
                encode_time: Duration::from_millis(2),
                bytes: 0,
            },
        });
        let had_h264 = h264.is_some();
        let frame = stream.compose(plan, h264, now).expect("something to send");
        if had_h264 {
            assert_eq!(frame.regions[0].codec, Codec::Avc420);
            assert!(frame.regions[0].keyframe);
            assert!(frame.report.imported);
        }
        assert!(
            frame.regions[usize::from(had_h264)..]
                .iter()
                .all(|r| r.codec == Codec::ClearCodec),
            "lossless tiles come after the video region"
        );
        assert_eq!(
            frame.report.bytes,
            frame.regions.iter().map(|r| r.payload.len()).sum::<usize>()
        );
        assert_eq!(stream.stats().frames, 1);
    }

    #[test]
    fn nothing_to_send_composes_nothing() {
        let mut stream = MixedStream::new(MulticodecConfig::default(), 128, 64);
        let now = Instant::now();
        let plan = stream.plan(&picture(1), 128 * 4, now, Duration::ZERO, false);
        let _ = stream.compose(plan, None, now);
        // The same picture again: nothing changed, so nothing is planned, or
        // only an H.264 picture the caller did not produce.
        let plan = stream.plan(&picture(1), 128 * 4, now, Duration::ZERO, false);
        if plan.is_empty() || (plan.needs_h264() && !plan.has_lossless()) {
            assert!(stream.compose(plan, None, now).is_none());
        }
    }
}
