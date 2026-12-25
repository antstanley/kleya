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
    /// The last flush that has uploaded a listing, whether or not it succeeded.
    listed: Option<Listed>,
    /// What uploading the listing took for the flush under way, once that is done.
    snap_upload: Option<Duration>,
    /// Flushes that have failed since the last one that succeeded.
    failures: u32,
}

#[derive(Debug, Clone, Copy)]
struct LastFlush {
    began: Instant,
    ended: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Listed {
    /// When the flush began.
    began: Instant,
    /// What uploading its `.snap` took.
    snap_upload: Duration,
}

impl FlushPace {
    /// Note that the flush under way has uploaded its `.snap`, and what that took.
    pub fn note_listing(&mut self, snap_upload: Duration) {
        self.snap_upload = Some(snap_upload);
    }

    /// Note a flush that began at `began` and has just ended.
    pub fn note(&mut self, began: Instant, has_failed: bool) {
        let ended = Instant::now();
        assert!(ended >= began);
        self.last = Some(LastFlush { began, ended });
        let listed = self.snap_upload.take();
        let listed = listed.map(|snap_upload| Listed { began, snap_upload });
        self.listed = listed.or(self.listed);
        self.failures = if has_failed {
            self.failures.saturating_add(1)
        } else {
            0
        };
    }

    /// Whether the last flush has failed.
    pub const fn is_failing(&self) -> bool {
        self.failures > 0
    }

    /// Forget the failures, because what made the flushes fail may have changed.
    pub fn try_again(&mut self) {
        self.failures = 0;
    }

    /// When a listing may be uploaded again.
    fn next_listing(&self) -> Option<Instant> {
        let listed = self.listed?;
        let gap = listed.snap_upload.saturating_mul(FLUSH_SNAPSHOT_GAP_FACTOR);
        Some(listed.began + gap.min(INTERVAL_MAX))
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
        let due = if self.failures > 0 {
            // The edits of the failed flush wait already.
            last.ended + self.backoff(took)
        } else {
            ready.max(last.began + INTERVAL_MIN.max(took))
        };
        self.next_listing().map_or(due, |next| due.max(next))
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
        pace.note_listing(snap_upload);
        pace.note(began, false);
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
            pace.note(now, true);
            assert_eq!(pace.due(Some(edits(now, now)), now), now + SECOND * wait);
            tokio::time::advance(SECOND).await;
        }
        for _ in 0..100 {
            pace.note(Instant::now(), true);
        }
        assert_eq!(pace.due(None, Instant::now()), Instant::now() + RETRY_MAX);
        pace.try_again();
        let began = Instant::now();
        assert_eq!(pace.due(None, began), began + INTERVAL_MIN);
        pace.note(began, false);
        pace.note(began, true);
        assert_eq!(pace.due(None, began), began + SECOND, "it starts anew");
    }

    #[tokio::test(start_paused = true)]
    async fn a_flush_that_fails_after_much_work_waits_longer() {
        let (mut pace, began) = (FlushPace::default(), Instant::now());
        tokio::time::advance(20 * SECOND).await;
        pace.note(began, true);
        let now = Instant::now();
        assert_eq!(pace.due(None, now), now + 20 * SECOND);
        pace.note_listing(50 * SECOND);
        pace.note(began, true);
        assert_eq!(pace.due(None, now), began + 200 * SECOND, "for the listing");
    }

    /// The gap after a listing counts from the flush that has uploaded it, so one that fails
    /// before it does is repeated as soon as any other.
    #[tokio::test(start_paused = true)]
    async fn a_flush_that_uploads_no_listing_does_not_begin_a_new_gap() {
        let (mut pace, first) = flushed(80 * SECOND, INTERVAL_MAX).await;
        let second = first + INTERVAL_MAX;
        assert_eq!(pace.due(None, Instant::now()), second);
        for (before, due) in [(SECOND, second), (Duration::ZERO, second + SECOND)] {
            tokio::time::advance(second - before - Instant::now()).await;
            let mut asked = pace;
            asked.note(Instant::now(), true);
            assert_eq!(asked.due(None, Instant::now()), due, "{before:?}");
        }
        pace.note(second, false);
        assert_eq!(pace.due(None, second), second + INTERVAL_MIN);
    }
}
