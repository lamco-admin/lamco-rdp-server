//! Which of the captured outputs one connection presents to its client.
//!
//! The host captures every output it has, but a client only has the desktop it
//! asked for. Presenting all of them to a one-monitor client gives it a canvas
//! twice its size with the second output past its right edge, so a window that
//! opens there never shows up. The outputs presented are always a prefix of the
//! capture order (the primary first): that keeps each output's index stable
//! between the capture, the EGFX surfaces and the pointer mapping.

use crate::config::MonitorPresentation;

/// An output's position and size in compositor coordinates.
pub(super) type OutputGeometry = ((i32, i32), (u32, u32));

/// Width and height of the smallest rectangle that holds every output.
pub(super) fn bounding_size(outputs: &[OutputGeometry]) -> (u32, u32) {
    let left = outputs.iter().map(|(pos, _)| i64::from(pos.0)).min();
    let top = outputs.iter().map(|(pos, _)| i64::from(pos.1)).min();
    let right = outputs
        .iter()
        .map(|(pos, size)| i64::from(pos.0) + i64::from(size.0))
        .max();
    let bottom = outputs
        .iter()
        .map(|(pos, size)| i64::from(pos.1) + i64::from(size.1))
        .max();
    match (left, top, right, bottom) {
        (Some(left), Some(top), Some(right), Some(bottom)) => (
            u32::try_from(right - left).unwrap_or(u32::MAX),
            u32::try_from(bottom - top).unwrap_or(u32::MAX),
        ),
        _ => (0, 0),
    }
}

/// How many of `outputs` outputs (in capture order) a client gets.
/// `client_monitors` is the number of monitors the client announced, 0 when it
/// announced none.
pub(super) fn presented_count(
    mode: MonitorPresentation,
    outputs: usize,
    client_monitors: usize,
) -> usize {
    match mode {
        MonitorPresentation::All => outputs,
        MonitorPresentation::Primary => outputs.min(1),
        MonitorPresentation::Client => client_monitors.max(1).min(outputs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT: OutputGeometry = ((0, 0), (1280, 800));
    const RIGHT: OutputGeometry = ((1280, 0), (1280, 800));

    #[test]
    fn primary_mode_presents_the_first_output_alone() {
        assert_eq!(presented_count(MonitorPresentation::Primary, 2, 2), 1);
        assert_eq!(presented_count(MonitorPresentation::Primary, 1, 0), 1);
    }

    #[test]
    fn all_mode_presents_every_output() {
        assert_eq!(presented_count(MonitorPresentation::All, 3, 1), 3);
    }

    #[test]
    fn client_mode_follows_the_monitors_the_client_announced() {
        assert_eq!(presented_count(MonitorPresentation::Client, 3, 1), 1);
        assert_eq!(presented_count(MonitorPresentation::Client, 3, 2), 2);
    }

    #[test]
    fn client_mode_presents_the_primary_to_a_client_that_announced_none() {
        assert_eq!(presented_count(MonitorPresentation::Client, 2, 0), 1);
    }

    #[test]
    fn client_mode_cannot_present_more_outputs_than_the_host_has() {
        assert_eq!(presented_count(MonitorPresentation::Client, 2, 4), 2);
    }

    #[test]
    fn no_outputs_present_nothing() {
        assert_eq!(presented_count(MonitorPresentation::Primary, 0, 0), 0);
        assert_eq!(presented_count(MonitorPresentation::All, 0, 0), 0);
        assert_eq!(presented_count(MonitorPresentation::Client, 0, 2), 0);
    }

    #[test]
    fn bounding_size_covers_side_by_side_and_stacked_outputs() {
        assert_eq!(bounding_size(&[LEFT, RIGHT]), (2560, 800));
        assert_eq!(
            bounding_size(&[LEFT, ((0, 800), (1280, 800))]),
            (1280, 1600)
        );
    }

    #[test]
    fn bounding_size_covers_negative_origins() {
        let left_of_origin: OutputGeometry = ((-1920, 0), (1920, 1080));
        assert_eq!(bounding_size(&[left_of_origin, LEFT]), (3200, 1080));
        assert_eq!(bounding_size(&[]), (0, 0));
    }
}
