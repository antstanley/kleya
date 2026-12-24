//! When a workspace is flushed in the background.
//!
//! Every flush uploads the listing of the whole tree again, so the time between two of them grows
//! with the time that this takes. All times are those of a clock that nobody can set.

use space_core::limits::{
    FLUSH_DELAY_MAX_SECONDS, FLUSH_INTERVAL_MAX_SECONDS, FLUSH_INTERVAL_MIN_SECONDS,
    FLUSH_RETRY_MAX_SECONDS, FLUSH_SNAPSHOT_GAP_FACTOR, SNAPSHOT_DEBOUNCE_MS,
};
use space_nfs::EditTimes;
use std::time::Duration;
use tokio::time::Instant;

const DEBOUNCE: Duration = Duration::from_millis(SNAPSHOT_DEBOUNCE_MS);
const DELAY_MAX: Duration = Duration::from_secs(FLUSH_DELAY_MAX_SECONDS);
const INTERVAL_MIN: Duration = Duration::from_secs(FLUSH_INTERVAL_MIN_SECONDS);
const INTERVAL_MAX: Duration = Duration::from_secs(FLUSH_INTERVAL_MAX_SECONDS);
const RETRY_MAX: Duration = Duration::from_secs(FLUSH_RETRY_MAX_SECONDS);
const RETRY_FIRST: Duration = Duration::from_secs(1);

/// The flushes of a workspace so far.
#[derive(Debug, Clone, Copy, Default)]
pub struct FlushPace {
    last: Option<LastFlush>,
    /// What uploading the last `.snap` took.
    snap_upload: Duration,
    /// Flushes that have failed since the last one that succeeded.
    failures: u32,
}

#[derive(Debug, Clone, Copy)]
struct LastFlush {
    began: Instant,
    ended: Instant,
}

impl FlushPace {
    /// Note a flush that began at `began` and has just ended. `snap_upload` is what uploading its
    /// `.snap` took, if it got that far.
    pub fn note(&mut self, began: Instant, snap_upload: Option<Duration>, has_failed: bool) {
        let ended = Instant::now();
        assert!(ended >= began);
        self.last = Some(LastFlush { began, ended });
        self.snap_upload = snap_upload.unwrap_or(self.snap_upload);
        self.failures = if has_failed {
            self.failures.saturating_add(1)
        } else {
            0
        };
    }

    /// Forget the failures, because what made the flushes fail may have changed.
    pub fn try_again(&mut self) {
        self.failures = 0;
    }

    /// Time that the upload of the listing demands between the beginnings of two flushes.
    fn listing_gap(&self) -> Duration {
        let gap = self.snap_upload.saturating_mul(FLUSH_SNAPSHOT_GAP_FACTOR);
        gap.min(INTERVAL_MAX)
    }

    /// Wait after the last flush, which has failed.
    fn backoff(&self, took: Duration) -> Duration {
        assert!(self.failures > 0);
        let doubled = 1_u32.checked_shl(self.failures - 1).unwrap_or(u32::MAX);
        // One that fails after much work is not repeated all the time either.
        let wait = RETRY_FIRST.saturating_mul(doubled).max(took);
        wait.min(RETRY_MAX)
    }

    /// When a workspace is to be flushed that has something to store. `edits` are its edits since
    /// the last snapshot was begun. Without them, there is no reason to wait for more.
    pub fn due(&self, edits: Option<EditTimes>, now: Instant) -> Instant {
        let ready = edits.map_or(now, |edits| {
            assert!(edits.first <= edits.last);
            (edits.last + DEBOUNCE).min(edits.first + DELAY_MAX)
        });
        let Some(last) = self.last else {
            return ready;
        };
        let took = last.ended - last.began;
        if self.failures > 0 {
            // The edits of the failed flush wait already.
            return (last.ended + self.backoff(took)).max(last.began + self.listing_gap());
        }
        let gap = INTERVAL_MIN.max(took).max(self.listing_gap());
        ready.max(last.began + gap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const TICK: Duration = Duration::from_millis(1);

    fn edits(first: Instant, last: Instant) -> EditTimes {
        EditTimes { first, last }
    }

    async fn flushed(took: Duration, snap_upload: Duration) -> (FlushPace, Instant) {
        let (mut pace, began) = (FlushPace::default(), Instant::now());
        tokio::time::advance(took).await;
        pace.note(began, Some(snap_upload), false);
        (pace, began)
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiet_workspace_is_flushed_at_once_and_a_busy_one_after_the_longest_delay() {
        let (pace, first) = (FlushPace::default(), Instant::now());
        assert_eq!(pace.due(None, first), first, "edits of an earlier run");
        assert_eq!(pace.due(Some(edits(first, first)), first), first + DEBOUNCE);
        let last = first + DELAY_MAX - DEBOUNCE;
        for (last, due) in [
            (last - TICK, first + DELAY_MAX - TICK),
            (last, first + DELAY_MAX),
            (last + TICK, first + DELAY_MAX),
            (last + SECOND, first + DELAY_MAX),
        ] {
            assert_eq!(pace.due(Some(edits(first, last)), last), due);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_gap_grows_with_the_upload_of_the_listing_up_to_its_limit() {
        let factor = FLUSH_SNAPSHOT_GAP_FACTOR;
        let least = INTERVAL_MIN / factor;
        let most = INTERVAL_MAX / factor;
        for (snap_upload, gap) in [
            (Duration::ZERO, INTERVAL_MIN),
            (least.saturating_sub(TICK), INTERVAL_MIN),
            (least, INTERVAL_MIN),
            (least + TICK, INTERVAL_MIN + TICK * factor),
            (
                most.saturating_sub(TICK),
                INTERVAL_MAX.saturating_sub(TICK * factor),
            ),
            (most, INTERVAL_MAX),
            (most + TICK, INTERVAL_MAX),
        ] {
            let (pace, began) = flushed(SECOND, snap_upload).await;
            let now = Instant::now();
            assert_eq!(pace.due(None, now), began + gap, "{snap_upload:?}");
            // An edit after the gap waits only until it is quiet.
            let late = began + gap + SECOND;
            assert_eq!(pace.due(Some(edits(late, late)), late), late + DEBOUNCE);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_flush_is_followed_by_a_pause_of_the_same_length() {
        for (took, gap) in [
            (INTERVAL_MIN.saturating_sub(TICK), INTERVAL_MIN),
            (INTERVAL_MIN, INTERVAL_MIN),
            (INTERVAL_MIN + TICK, INTERVAL_MIN + TICK),
            (2 * INTERVAL_MAX, 2 * INTERVAL_MAX),
        ] {
            let (pace, began) = flushed(took, Duration::ZERO).await;
            assert_eq!(pace.due(None, Instant::now()), began + gap);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failures_are_repeated_after_waits_that_double_up_to_a_minute() {
        let mut pace = FlushPace::default();
        for wait in [1, 2, 4, 8, 16, 32, 60, 60] {
            let now = Instant::now();
            pace.note(now, None, true);
            assert_eq!(pace.due(Some(edits(now, now)), now), now + SECOND * wait);
            tokio::time::advance(SECOND).await;
        }
        for _ in 0..100 {
            pace.note(Instant::now(), None, true);
        }
        assert_eq!(pace.due(None, Instant::now()), Instant::now() + RETRY_MAX);
        pace.try_again();
        let began = Instant::now();
        assert_eq!(pace.due(None, began), began + INTERVAL_MIN);
        pace.note(began, None, false);
        pace.note(began, None, true);
        assert_eq!(pace.due(None, began), began + SECOND, "it starts anew");
    }

    #[tokio::test(start_paused = true)]
    async fn a_flush_that_fails_after_much_work_waits_longer() {
        let (mut pace, began) = (FlushPace::default(), Instant::now());
        tokio::time::advance(20 * SECOND).await;
        pace.note(began, Some(50 * SECOND), true);
        let now = Instant::now();
        assert_eq!(pace.due(None, now), began + 200 * SECOND, "for the listing");
        pace.note(began, Some(Duration::ZERO), true);
        assert_eq!(pace.due(None, now), now + 20 * SECOND);
    }
}
