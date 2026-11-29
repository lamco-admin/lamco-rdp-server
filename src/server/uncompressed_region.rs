//! What to send an EGFX 8.0 client, which gets neither H.264 nor RemoteFX
//! Progressive.
//!
//! Such a client gets Planar or raw pixels, and raw pixels are four bytes each,
//! so a whole 1080p frame is 8 MB. Most updates touch a small part of the screen,
//! so the tracker finds the changed part and the sender ships only that rectangle.

use crate::damage::{DamageConfig, DamageDetector, DamageRegion};

/// How much of the frame to send.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Changed {
    /// Nothing differs from what the client already holds.
    Nothing,
    /// The whole frame: the first one, one after a failed send, or an update
    /// that covers nearly all of it.
    Whole,
    /// One rectangle that bounds every change.
    Part(DamageRegion),
}

/// An update this large costs about as much as the whole frame, and the whole
/// frame needs no copy out of the capture buffer.
const WHOLE_FRAME_PERCENT: u64 = 90;

/// Tracks what the client holds, frame by frame.
pub(super) struct RegionTracker {
    /// `None` when damage tracking is off: every frame goes out whole.
    detector: Option<DamageDetector>,
}

impl RegionTracker {
    /// The detector reports every changed pixel: a client that holds raw pixels
    /// can't recover a change the thresholds tuned for capture noise would
    /// drop, because nothing refreshes it later.
    pub(super) fn new(tile_size: usize, enabled: bool) -> Self {
        Self {
            detector: enabled.then(|| DamageDetector::new(DamageConfig::exact(tile_size))),
        }
    }

    /// Makes the next frame go out whole. Call it when the client's copy may no
    /// longer match the last frame seen: a dropped send, a new surface.
    pub(super) fn invalidate(&mut self) {
        if let Some(detector) = &mut self.detector {
            detector.invalidate();
        }
    }

    /// Compares `pixels`, a tightly packed 32-bit frame, with the previous one.
    pub(super) fn changed(&mut self, pixels: &[u8], width: u32, height: u32) -> Changed {
        let Some(detector) = &mut self.detector else {
            return Changed::Whole;
        };
        if pixels.len() != width as usize * height as usize * 4 {
            // Rows with padding can't be compared as they are; the detector's
            // reference then no longer matches what the client holds.
            detector.invalidate();
            return Changed::Whole;
        }
        let regions = detector.detect(pixels, width, height);
        classify(&regions, width, height)
    }
}

fn classify(regions: &[DamageRegion], width: u32, height: u32) -> Changed {
    let Some(bounds) = regions.iter().copied().reduce(|a, b| a.union(&b)) else {
        return Changed::Nothing;
    };
    let frame_area = u64::from(width) * u64::from(height);
    if bounds.area() * 100 >= frame_area * WHOLE_FRAME_PERCENT {
        return Changed::Whole;
    }
    Changed::Part(bounds)
}

/// Copies the rows of `region` out of `pixels` (rows `stride` bytes apart) into
/// one tightly packed buffer.
pub(super) fn copy_region(pixels: &[u8], stride: usize, region: &DamageRegion) -> Vec<u8> {
    let row_bytes = region.width as usize * 4;
    let mut out = Vec::with_capacity(row_bytes * region.height as usize);
    for row in region.y..region.y + region.height {
        let start = row as usize * stride + region.x as usize * 4;
        out.extend_from_slice(&pixels[start..start + row_bytes]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker() -> RegionTracker {
        RegionTracker::new(16, true)
    }

    fn frame(width: u32, height: u32) -> Vec<u8> {
        vec![0; width as usize * height as usize * 4]
    }

    fn paint(frame: &mut [u8], width: u32, x: u32, y: u32, w: u32, h: u32) {
        for row in y..y + h {
            for col in x..x + w {
                let at = (row * width + col) as usize * 4;
                frame[at..at + 4].copy_from_slice(&[0xff; 4]);
            }
        }
    }

    #[test]
    fn first_frame_goes_out_whole() {
        let mut t = tracker();
        assert_eq!(t.changed(&frame(128, 64), 128, 64), Changed::Whole);
    }

    #[test]
    fn identical_frame_sends_nothing() {
        let mut t = tracker();
        t.changed(&frame(128, 64), 128, 64);
        assert_eq!(t.changed(&frame(128, 64), 128, 64), Changed::Nothing);
    }

    #[test]
    fn a_small_change_sends_the_rectangle_around_it() {
        let mut t = tracker();
        t.changed(&frame(128, 64), 128, 64);
        let mut next = frame(128, 64);
        paint(&mut next, 128, 20, 18, 4, 4);
        let Changed::Part(region) = t.changed(&next, 128, 64) else {
            panic!("expected a part");
        };
        assert!(region.x <= 20 && region.y <= 18);
        assert!(region.x + region.width >= 24 && region.y + region.height >= 22);
        assert!(region.area() < 128 * 64 / 2);
    }

    #[test]
    fn invalidate_makes_the_next_frame_whole() {
        let mut t = tracker();
        t.changed(&frame(128, 64), 128, 64);
        t.invalidate();
        assert_eq!(t.changed(&frame(128, 64), 128, 64), Changed::Whole);
    }

    #[test]
    fn a_change_over_most_of_the_frame_goes_out_whole() {
        let mut t = tracker();
        t.changed(&frame(128, 64), 128, 64);
        let mut next = frame(128, 64);
        paint(&mut next, 128, 0, 0, 128, 62);
        assert_eq!(t.changed(&next, 128, 64), Changed::Whole);
    }

    #[test]
    fn disabled_tracking_sends_every_frame_whole() {
        let mut t = RegionTracker::new(16, false);
        assert_eq!(t.changed(&frame(128, 64), 128, 64), Changed::Whole);
        assert_eq!(t.changed(&frame(128, 64), 128, 64), Changed::Whole);
    }

    #[test]
    fn padded_rows_go_out_whole() {
        let mut t = tracker();
        assert_eq!(
            t.changed(&vec![0; 128 * 64 * 4 + 64], 128, 64),
            Changed::Whole
        );
    }

    #[test]
    fn copy_region_packs_the_rows_without_padding() {
        let stride = 8 * 4 + 8;
        let mut pixels = vec![0u8; stride * 4];
        for row in 0..4 {
            for byte in 0..stride {
                pixels[row * stride + byte] = (row * 16 + byte) as u8;
            }
        }
        let out = copy_region(&pixels, stride, &DamageRegion::new(2, 1, 3, 2));
        assert_eq!(out.len(), 3 * 4 * 2);
        assert_eq!(out[0], (16 + 8) as u8);
        assert_eq!(out[12], (32 + 8) as u8);
    }
}
