//! Why the display pipeline did not deliver a captured frame.
//!
//! The display loop's `frames_dropped` counts every one of these alike, and
//! the stress-IDR detector reads that total. The breakdown here changes no
//! decision; it exists so the logs say which cause dominated a session.

use std::fmt;

/// One reason a frame was dropped before reaching the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameDropReason {
    /// EGFX not ready yet, and the FastPath bypass has not kicked in.
    EgfxNotReady,
    /// Held back because the client stopped acknowledging frames.
    AckStallThrottle,
    /// A DMA-BUF frame reached a path that needs CPU pixels.
    DmaBufUnsupported,
    /// Pixel buffer shorter than the frame's dimensions require.
    InvalidFrameSize,
    /// The latency governor chose to skip this frame.
    GovernorSkip,
    /// The EGFX sender reported backpressure before encoding.
    Backpressure,
    /// The encoder produced no output for this frame (its own rate control).
    EncoderSkip,
    /// The encoder returned an error.
    EncodeError,
    /// Sending the encoded or uncompressed frame failed.
    SendFailed,
}

impl FrameDropReason {
    const ALL: [Self; 9] = [
        Self::EgfxNotReady,
        Self::AckStallThrottle,
        Self::DmaBufUnsupported,
        Self::InvalidFrameSize,
        Self::GovernorSkip,
        Self::Backpressure,
        Self::EncoderSkip,
        Self::EncodeError,
        Self::SendFailed,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::EgfxNotReady => "egfx_not_ready",
            Self::AckStallThrottle => "ack_stall",
            Self::DmaBufUnsupported => "dmabuf",
            Self::InvalidFrameSize => "bad_size",
            Self::GovernorSkip => "governor",
            Self::Backpressure => "backpressure",
            Self::EncoderSkip => "encoder_skip",
            Self::EncodeError => "encode_error",
            Self::SendFailed => "send_failed",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Per-reason drop counts for one connection.
#[derive(Debug, Clone, Default)]
pub(super) struct FrameDropCounts {
    counts: [u64; FrameDropReason::ALL.len()],
}

impl FrameDropCounts {
    pub(super) fn record(&mut self, reason: FrameDropReason) {
        self.counts[reason.index()] += 1;
    }

    pub(super) fn get(&self, reason: FrameDropReason) -> u64 {
        self.counts[reason.index()]
    }

    pub(super) fn total(&self) -> u64 {
        self.counts.iter().sum()
    }

    pub(super) fn reset(&mut self) {
        self.counts = Default::default();
    }
}

/// Renders only the non-zero reasons, e.g. `governor=12 backpressure=3`,
/// or `none` when nothing was dropped.
impl fmt::Display for FrameDropCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for reason in FrameDropReason::ALL {
            let count = self.get(reason);
            if count == 0 {
                continue;
            }
            if !first {
                f.write_str(" ")?;
            }
            write!(f, "{}={count}", reason.label())?;
            first = false;
        }
        if first {
            f.write_str("none")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_each_reason_separately_and_renders_non_zero_ones() {
        let mut drops = FrameDropCounts::default();
        assert_eq!(drops.to_string(), "none");

        drops.record(FrameDropReason::GovernorSkip);
        drops.record(FrameDropReason::GovernorSkip);
        drops.record(FrameDropReason::Backpressure);

        assert_eq!(drops.get(FrameDropReason::GovernorSkip), 2);
        assert_eq!(drops.total(), 3);
        assert_eq!(drops.to_string(), "governor=2 backpressure=1");

        drops.reset();
        assert_eq!(drops.total(), 0);
    }

    #[test]
    fn all_lists_every_reason_in_index_order() {
        for (i, reason) in FrameDropReason::ALL.iter().enumerate() {
            assert_eq!(reason.index(), i);
        }
    }
}
