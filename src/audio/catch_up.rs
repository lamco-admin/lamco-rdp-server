//! Bringing a client's sound back in step with the picture.
//!
//! The server sends audio in real time and the client queues it before playing. mstsc lets that
//! queue grow to 1.6 to 1.7 s in the seconds after sign-in, and further after a stall, and never
//! shortens it again: Sound then runs that far behind the picture for the rest of the session
//! (three of six manual rounds on 2026-11-28, up to 2.6 s on ubu26-gnome-129). Sending faster
//! can't shorten a queue, so the server leaves audio out, once, to bring it back.
//!
//! The queue is measured from Wave Confirm PDUs. MS-RDPEA 3.2.5.2.1.6 has the client set
//! `wTimeStamp` to the wave's own plus the milliseconds between receiving the wave and sending
//! the confirm. mstsc confirms each wave twice, once on arrival and once after playing it, so the
//! difference between the two timestamps is how long the wave waited in the queue. A client that
//! confirms each wave once gives no pair, and is left alone.

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

/// A queue longer than this is out of step with the picture by enough to notice.
const BEHIND_MS: u16 = 400;
/// How long the queue stays long before anything is left out, so one late wave doesn't count.
const BEHIND_FOR: Duration = Duration::from_secs(2);
/// What a catch-up leaves in the queue, to absorb the network's jitter.
const TARGET_MS: u16 = 150;
/// The shortest time between two catch-ups. Waves already queued before a catch-up still report
/// the long queue until they're played, so this also has to exceed the queue being left out.
const CATCH_UP_SPACING: Duration = Duration::from_secs(10);
/// A client that builds its queue back up after a catch-up brought it down is keeping it on
/// purpose. This many rebuilds inside `GIVE_UP_WINDOW` and the server stops trying for the stream.
/// Catch-ups that follow one another while the queue is still growing, as it does for half a
/// minute after sign-in, aren't rebuilds: Counting those spent the allowance in the first 30 s
/// on deb13-gnome-128, where a stall like ubu26-gnome-129's 2.7 minutes later would then have
/// been left at 2.6 s (2026-11-28).
const GIVE_UP_AFTER: usize = 3;
const GIVE_UP_WINDOW: Duration = Duration::from_secs(300);
/// Catch-ups in a row after which the queue has never once been short: This many and the client
/// isn't shortening its queue for them at all.
const UNANSWERED_LIMIT: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CatchUp {
    /// Leave out `leave_out_ms` of audio, the queue having stood at `behind_ms` or more.
    LeaveOut { behind_ms: u16, leave_out_ms: u32 },
    /// The client keeps its queue whatever is left out; leave it as it is.
    StopTrying { behind_ms: u16, why: Kept },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kept {
    /// It built the queue back up after catch-ups had shortened it.
    Rebuilt,
    /// No catch-up shortened it.
    Unanswered,
}

/// Follows the client's play-out queue from its Wave Confirm PDUs and says when to leave
/// audio out.
pub(super) struct PlayoutQueue {
    arrivals: Vec<Option<(u16, Instant)>>,
    /// Block numbers are 8-bit and recur every 256 waves, 5.12 s at 20 ms a wave: An arrival
    /// confirm older than this is never paired, so a block number's next wave can't be taken
    /// for its second confirm.
    pair_window: Duration,
    /// When the queue last went long, and the shortest it has been since. A lost confirm pairs
    /// two different waves and reads long, so the catch-up goes by the shortest reading.
    behind: Option<(Instant, u16)>,
    next_catch_up: Option<Instant>,
    rebuilds: VecDeque<Instant>,
    /// Whether the queue has been short since the last catch-up.
    shortened: bool,
    /// Catch-ups since the queue was last short.
    unanswered: usize,
    stopped: bool,
}

impl PlayoutQueue {
    pub(super) fn new(frame_ms: u32) -> Self {
        Self {
            arrivals: vec![None; 256],
            pair_window: Duration::from_millis(u64::from(frame_ms.max(1)) * 256 * 9 / 10),
            behind: None,
            next_catch_up: None,
            rebuilds: VecDeque::new(),
            shortened: false,
            unanswered: 0,
            stopped: false,
        }
    }

    pub(super) fn wave_confirm(
        &mut self,
        block_no: u8,
        timestamp: u16,
        now: Instant,
    ) -> Option<CatchUp> {
        let queued_ms = self.pair(block_no, timestamp, now)?;
        self.judge(queued_ms, now)
    }

    fn judge(&mut self, queued_ms: u16, now: Instant) -> Option<CatchUp> {
        if self.stopped {
            return None;
        }
        if queued_ms <= BEHIND_MS {
            self.behind = None;
            if self.next_catch_up.is_some() {
                self.shortened = true;
                self.unanswered = 0;
            }
            return None;
        }
        let (since, shortest) = self.behind.get_or_insert((now, queued_ms));
        *shortest = (*shortest).min(queued_ms);
        let (since, behind_ms) = (*since, *shortest);
        if now.duration_since(since) < BEHIND_FOR {
            return None;
        }
        if self.next_catch_up.is_some_and(|next| now < next) {
            return None;
        }

        if std::mem::take(&mut self.shortened) {
            while self
                .rebuilds
                .front()
                .is_some_and(|&at| now.duration_since(at) > GIVE_UP_WINDOW)
            {
                self.rebuilds.pop_front();
            }
            if self.rebuilds.len() >= GIVE_UP_AFTER {
                self.stopped = true;
                return Some(CatchUp::StopTrying {
                    behind_ms,
                    why: Kept::Rebuilt,
                });
            }
            self.rebuilds.push_back(now);
        }
        if self.unanswered >= UNANSWERED_LIMIT {
            self.stopped = true;
            return Some(CatchUp::StopTrying {
                behind_ms,
                why: Kept::Unanswered,
            });
        }

        self.unanswered += 1;
        self.behind = None;
        let still_queued = Duration::from_millis(u64::from(queued_ms));
        self.next_catch_up = Some(now + CATCH_UP_SPACING.max(still_queued + BEHIND_FOR));
        Some(CatchUp::LeaveOut {
            behind_ms,
            leave_out_ms: u32::from(behind_ms - TARGET_MS),
        })
    }

    /// The milliseconds a wave waited between its two confirms, once the second arrives.
    fn pair(&mut self, block_no: u8, timestamp: u16, now: Instant) -> Option<u16> {
        let slot = &mut self.arrivals[usize::from(block_no)];
        if let Some((arrival, at)) = slot.take() {
            let waited = now.duration_since(at);
            let queued = Duration::from_millis(u64::from(timestamp.wrapping_sub(arrival)));
            // A wave can't have waited longer than the window it was paired in: Such a reading
            // is a later confirm's timestamp wrapped below an earlier one's.
            if waited < self.pair_window && queued < self.pair_window {
                return u16::try_from(queued.as_millis()).ok();
            }
        }
        *slot = Some((timestamp, now));
        None
    }
}

/// Audio still to be left out, shared by the confirm handler, which asks for it, and the pump,
/// which drops whole waves until it's spent.
#[derive(Clone)]
pub(super) struct LeaveOut {
    remaining_ms: Arc<AtomicU32>,
    frame_ms: u32,
}

impl LeaveOut {
    pub(super) fn new(frame_ms: u32) -> Self {
        Self {
            remaining_ms: Arc::new(AtomicU32::new(0)),
            frame_ms: frame_ms.max(1),
        }
    }

    pub(super) fn add(&self, ms: u32) {
        self.remaining_ms.fetch_add(ms, Ordering::Relaxed);
    }

    /// Whether the next wave is to be dropped; spends one wave's length of the request if so.
    pub(super) fn drop_wave(&self) -> bool {
        self.remaining_ms
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                (left > 0).then(|| left.saturating_sub(self.frame_ms))
            })
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAVE: Duration = Duration::from_millis(20);

    /// Feeds both of mstsc's confirms for `waves` waves sent every 20 ms from `first_wave`, each
    /// played `queued_ms(i)` after it arrived, in the order they reach the server.
    fn mstsc(
        queue: &mut PlayoutQueue,
        start: Instant,
        first_wave: u32,
        waves: u32,
        queued_ms: impl Fn(u32) -> u16,
    ) -> Vec<(Duration, CatchUp)> {
        let mut confirms: Vec<(Duration, u8, u16)> = Vec::new();
        for i in first_wave..first_wave + waves {
            let sent = WAVE * i;
            let timestamp = sent.as_millis() as u16;
            let queued = queued_ms(i);
            confirms.push((sent, (i % 256) as u8, timestamp));
            confirms.push((
                sent + Duration::from_millis(u64::from(queued)),
                (i % 256) as u8,
                timestamp.wrapping_add(queued),
            ));
        }
        confirms.sort_by_key(|&(at, ..)| at);
        confirms
            .into_iter()
            .filter_map(|(at, block, ts)| {
                queue
                    .wave_confirm(block, ts, start + at)
                    .map(|action| (at, action))
            })
            .collect()
    }

    #[test]
    fn a_short_queue_is_left_alone() {
        let mut queue = PlayoutQueue::new(20);
        assert!(mstsc(&mut queue, Instant::now(), 0, 3000, |_| 250).is_empty());
    }

    #[test]
    fn a_long_queue_is_brought_back_to_the_target_once() {
        let mut queue = PlayoutQueue::new(20);
        // 11 s of waves: confirms end before the spacing would allow a second catch-up.
        let actions = mstsc(&mut queue, Instant::now(), 0, 550, |_| 1700);
        assert_eq!(actions.len(), 1, "{actions:?}");
        let (at, action) = actions[0];
        assert_eq!(
            action,
            CatchUp::LeaveOut {
                behind_ms: 1700,
                leave_out_ms: 1550
            }
        );
        // The first pair arrives 1.7 s in, and the queue has to stand for 2 s after it.
        assert!(
            at >= Duration::from_millis(3700) && at < Duration::from_millis(3800),
            "{at:?}"
        );
    }

    #[test]
    fn a_dip_below_the_threshold_starts_the_wait_again() {
        let mut queue = PlayoutQueue::new(20);
        // Long, one short wave at 2.2 s, then long again: The 2 s start over after the dip,
        // where without it the catch-up would come at 2.9 s.
        let actions = mstsc(&mut queue, Instant::now(), 0, 400, |i| {
            if i == 100 { 200 } else { 900 }
        });
        let (at, action) = actions[0];
        assert_eq!(
            action,
            CatchUp::LeaveOut {
                behind_ms: 900,
                leave_out_ms: 750
            }
        );
        assert!(
            at >= Duration::from_millis(4200) && at < Duration::from_millis(4300),
            "{at:?}"
        );
    }

    /// Readings every 20 ms until `until`, from `reading(elapsed)`.
    fn readings(
        queue: &mut PlayoutQueue,
        until: Duration,
        reading: impl Fn(Duration) -> u16,
    ) -> Vec<(Duration, CatchUp)> {
        let start = Instant::now();
        let mut at = Duration::ZERO;
        let mut actions = Vec::new();
        while at < until {
            if let Some(action) = queue.judge(reading(at), start + at) {
                actions.push((at, action));
            }
            at += WAVE;
        }
        actions
    }

    #[test]
    fn a_queue_no_catch_up_shortens_is_left_alone_after_six() {
        let mut queue = PlayoutQueue::new(20);
        let actions = mstsc(&mut queue, Instant::now(), 0, 6000, |_| 1700);
        let kinds: Vec<_> = actions.iter().map(|&(_, a)| a).collect();
        assert_eq!(kinds.len(), 7, "{kinds:?}");
        for pair in actions.windows(2) {
            assert!(pair[1].0.saturating_sub(pair[0].0) >= CATCH_UP_SPACING);
        }
        assert!(matches!(kinds[5], CatchUp::LeaveOut { .. }));
        assert_eq!(
            kinds[6],
            CatchUp::StopTrying {
                behind_ms: 1700,
                why: Kept::Unanswered
            }
        );
        assert!(mstsc(&mut queue, Instant::now(), 6000, 3000, |_| 1700).is_empty());
    }

    #[test]
    fn a_client_that_rebuilds_its_queue_is_left_alone_after_three_rebuilds() {
        let mut queue = PlayoutQueue::new(20);
        // Long for 12 s, then short for 5 s once a catch-up brings it down, again and again.
        let actions = readings(&mut queue, Duration::from_secs(120), |at| {
            if at.as_millis() % 17_000 < 12_000 {
                1700
            } else {
                200
            }
        });
        let kinds: Vec<_> = actions.iter().map(|&(_, a)| a).collect();
        assert_eq!(kinds.len(), 5, "{kinds:?}");
        assert!(
            kinds[..4]
                .iter()
                .all(|k| matches!(k, CatchUp::LeaveOut { .. }))
        );
        assert_eq!(
            kinds[4],
            CatchUp::StopTrying {
                behind_ms: 1700,
                why: Kept::Rebuilt
            }
        );
    }

    #[test]
    fn catch_ups_while_the_queue_is_still_growing_leave_room_for_a_later_stall() {
        let mut queue = PlayoutQueue::new(20);
        // As on deb13-gnome-128: growing for 30 s after sign-in, short after the catch-ups;
        // then, as on ubu26-gnome-129, a stall 2.5 minutes later leaves it long again, for 11 s:
        // One catch-up for it, where the allowance spent on the growing queue would have left none.
        let actions = readings(&mut queue, Duration::from_secs(191), |at| {
            match at.as_secs() {
                0..30 => 500 + (at.as_millis() / 40) as u16,
                30..180 => 300,
                _ => 2600,
            }
        });
        let kinds: Vec<_> = actions.iter().map(|&(_, a)| a).collect();
        assert!(
            kinds.iter().all(|k| matches!(k, CatchUp::LeaveOut { .. })),
            "{kinds:?}"
        );
        assert_eq!(kinds.len(), 4, "{kinds:?}");
        assert!(actions[3].0 >= Duration::from_secs(182), "{actions:?}");
    }

    #[test]
    fn one_confirm_per_wave_measures_nothing() {
        // Each block number comes back once per 256 waves: never a pair, at any frame length.
        for frame_ms in [10u32, 20, 40, 60] {
            let mut queue = PlayoutQueue::new(frame_ms);
            let start = Instant::now();
            for i in 0..3000u32 {
                let at = start + Duration::from_millis(u64::from(frame_ms * i));
                let ts = (frame_ms * i) as u16;
                assert_eq!(
                    queue.wave_confirm((i % 256) as u8, ts.wrapping_add(1700), at),
                    None,
                    "frame_ms {frame_ms}, wave {i}"
                );
            }
        }
    }

    #[test]
    fn a_queue_longer_than_the_block_numbers_cover_never_reads_as_absurd() {
        // 10 ms waves recur every 2.56 s; a 2.6 s queue pairs confirms of different waves, and
        // none of those may read as more than the recurrence.
        let mut queue = PlayoutQueue::new(10);
        let start = Instant::now();
        let mut confirms: Vec<(Duration, u8, u16)> = Vec::new();
        for i in 0..3000u32 {
            let sent = Duration::from_millis(u64::from(i * 10));
            let ts = (i * 10) as u16;
            confirms.push((sent, (i % 256) as u8, ts));
            confirms.push((
                sent + Duration::from_millis(2600),
                (i % 256) as u8,
                ts.wrapping_add(2600),
            ));
        }
        confirms.sort_by_key(|&(at, ..)| at);
        for (at, block, ts) in confirms {
            if let Some(queued) = queue.pair(block, ts, start + at) {
                assert!(queued <= 2560 + 250, "read {queued} ms at {at:?}");
            }
        }
    }

    #[test]
    fn the_queue_is_measured_across_the_timestamp_wrap() {
        let mut queue = PlayoutQueue::new(20);
        let start = Instant::now();
        assert_eq!(queue.pair(7, 65_000, start), None);
        assert_eq!(
            queue.pair(
                7,
                65_000u16.wrapping_add(900),
                start + Duration::from_millis(900)
            ),
            Some(900)
        );
    }

    #[test]
    fn a_timestamp_below_its_pair_is_not_a_reading() {
        let mut queue = PlayoutQueue::new(20);
        let start = Instant::now();
        assert_eq!(queue.pair(9, 1000, start), None);
        assert_eq!(queue.pair(9, 900, start + Duration::from_millis(100)), None);
    }

    #[test]
    fn a_long_reading_from_a_lost_confirm_doesnt_set_how_much_is_left_out() {
        let mut queue = PlayoutQueue::new(20);
        let start = Instant::now();
        let mut at = Duration::ZERO;
        let mut action = None;
        // 1.7 s readings every 20 ms, and at the moment the 2 s run is up, one 3.4 s reading of
        // the kind a lost confirm gives.
        while action.is_none() {
            let reading = if at >= BEHIND_FOR { 3420 } else { 1700 };
            action = queue.judge(reading, start + at);
            at += WAVE;
        }
        assert_eq!(
            action,
            Some(CatchUp::LeaveOut {
                behind_ms: 1700,
                leave_out_ms: 1550
            })
        );
    }

    #[test]
    fn leaving_out_drops_whole_waves_until_spent() {
        let leave_out = LeaveOut::new(20);
        assert!(!leave_out.drop_wave());
        leave_out.add(470);
        let dropped = std::iter::from_fn(|| leave_out.drop_wave().then_some(())).count();
        assert_eq!(dropped, 24);
        assert!(!leave_out.drop_wave());
    }
}
