//! How often a copy is compared, read and written back.

use crate::limits::{
    COPY_PASS_GAP_FACTOR, COPY_PASS_GAP_MAX_SECONDS, COPY_PASS_GAP_MIN_SECONDS, COPY_SETTLE_SECONDS,
};
use std::time::Duration;

/// Time from the end of a pass, which took `last`, to the beginning of the next one.
#[must_use]
pub fn pass_gap(last: Duration) -> Duration {
    let min = Duration::from_secs(COPY_PASS_GAP_MIN_SECONDS);
    let max = Duration::from_secs(COPY_PASS_GAP_MAX_SECONDS);
    let gap = last.saturating_mul(COPY_PASS_GAP_FACTOR).clamp(min, max);
    assert!(gap >= min && gap <= max);
    gap
}

/// Whether a file that has changed may be read again `since` its last reading, which took `last`.
/// A command that waits does not call this.
#[must_use]
pub fn may_read_again(last: Duration, since: Duration) -> bool {
    since >= last.saturating_mul(COPY_PASS_GAP_FACTOR)
}

/// Whether files may be settled in the background `since` the last time.
#[must_use]
pub fn is_settling_due(since: Duration) -> bool {
    since >= Duration::from_secs(COPY_SETTLE_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn the_gap_grows_with_the_pass_between_its_limits() {
        for (last, gap) in [
            (0, 2_000),
            (199, 2_000),
            (200, 2_000),
            (201, 2_010),
            (2_999, 29_990),
            (3_000, 30_000),
            (3_001, 30_000),
        ] {
            assert_eq!(pass_gap(ms(last)), ms(gap), "{last}");
        }
        assert_eq!(pass_gap(Duration::MAX), ms(30_000));
    }

    #[test]
    fn a_file_rests_for_a_multiple_of_its_reading() {
        for (since, may) in [(4_999, false), (5_000, true), (5_001, true)] {
            assert_eq!(may_read_again(ms(500), ms(since)), may, "{since}");
        }
        assert!(may_read_again(Duration::ZERO, Duration::ZERO));
        assert!(!may_read_again(Duration::MAX, ms(1)));
    }

    #[test]
    fn files_are_settled_once_a_minute() {
        for (since, due) in [(59_999, false), (60_000, true), (60_001, true)] {
            assert_eq!(is_settling_due(ms(since)), due, "{since}");
        }
    }
}
