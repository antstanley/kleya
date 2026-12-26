//! Whether a file kept still while it was read, and whether a later write will show.

use super::{DiskState, DiskTime};
use crate::limits::{COPY_READ_ATTEMPTS_MAX, COPY_UNSTEADY_SECONDS};
use std::time::Duration;

/// What to do with a file that has just been read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterReading {
    /// Store it, and note its attributes.
    Store,
    /// Read it once more.
    ReadAgain,
    /// Leave the last version in the store. The next pass tries again.
    KeepLast,
    /// Store it although it can mix two moments, and name it in the status. Note the attributes
    /// from **before** the reading, so that the next pass reads it again.
    StoreAsRead,
}

/// Decide after the reading number `attempt`, which counts from 1. The file was as in `before` when
/// it began and as in `after` when it ended, and has not kept still for `unsteady_for`.
#[must_use]
pub fn after_reading(
    before: &DiskState,
    after: &DiskState,
    attempt: u32,
    unsteady_for: Duration,
) -> AfterReading {
    assert!(attempt > 0);
    if before == after {
        return AfterReading::Store;
    }
    // The name stands for another file now, so what was read is not even partly its content.
    let is_other = before.ino != after.ino || before.kind != after.kind;
    if attempt < COPY_READ_ATTEMPTS_MAX {
        AfterReading::ReadAgain
    } else if !is_other && unsteady_for >= Duration::from_secs(COPY_UNSTEADY_SECONDS) {
        AfterReading::StoreAsRead
    } else {
        AfterReading::KeepLast
    }
}

/// Whether the clock of the file system has left the change times in `noted`, so that a later
/// write to one of these files gives it another one. `clock` is that of a file written just now.
#[must_use]
pub fn clock_has_moved(clock: DiskTime, noted: impl IntoIterator<Item = DiskTime>) -> bool {
    noted.into_iter().all(|time| time != clock)
}

/// Whether every later write to a file will change its attributes.
///
/// `noted` is its change time from before [`clock_has_moved`] was true and the file system was
/// written back after that. `before` and `after` are its attributes around the reading that
/// followed. A page that was written in between can be written again unseen, but then the file has
/// another change time than `noted`.
#[must_use]
pub fn is_settled(noted: DiskTime, before: &DiskState, after: &DiskState) -> bool {
    before.ctime == noted && before == after
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_copy::DiskKind;

    fn at(ctime: i64) -> DiskTime {
        DiskTime {
            seconds: ctime,
            nanos: 0,
        }
    }

    fn file(ctime: i64) -> DiskState {
        DiskState {
            ino: 1,
            kind: DiskKind::File,
            mode: 0o644,
            size: 1,
            mtime: at(1),
            ctime: at(ctime),
        }
    }

    #[test]
    fn a_file_that_moves_is_read_three_times() {
        let (limit, long) = (COPY_READ_ATTEMPTS_MAX, Duration::from_secs(3_600));
        for attempt in [1, limit - 1, limit, limit + 1] {
            let still = after_reading(&file(1), &file(1), attempt, long);
            assert_eq!(still, AfterReading::Store);
        }
        for (attempt, expected) in [
            (limit - 1, AfterReading::ReadAgain),
            (limit, AfterReading::KeepLast),
            (limit + 1, AfterReading::KeepLast),
        ] {
            let moved = after_reading(&file(1), &file(2), attempt, Duration::ZERO);
            assert_eq!(moved, expected, "{attempt}");
        }
    }

    #[test]
    fn a_file_that_never_keeps_still_is_stored_after_a_minute() {
        let limit = Duration::from_secs(COPY_UNSTEADY_SECONDS);
        let step = Duration::from_millis(1);
        for (unsteady_for, expected) in [
            (limit.saturating_sub(step), AfterReading::KeepLast),
            (limit, AfterReading::StoreAsRead),
            (limit + step, AfterReading::StoreAsRead),
        ] {
            let moved = after_reading(&file(1), &file(2), COPY_READ_ATTEMPTS_MAX, unsteady_for);
            assert_eq!(moved, expected, "{unsteady_for:?}");
        }
        // Another file with the same name is not a file that has changed.
        let mut other = file(2);
        other.ino = 2;
        let replaced = after_reading(&file(1), &other, COPY_READ_ATTEMPTS_MAX, limit);
        assert_eq!(replaced, AfterReading::KeepLast);
    }

    #[test]
    fn only_a_clock_that_differs_from_all_times_has_moved() {
        assert!(clock_has_moved(at(3), []));
        assert!(clock_has_moved(at(3), [at(1), at(2)]));
        assert!(!clock_has_moved(at(2), [at(1), at(2)]));
        // It was set back, and the next write gets an earlier time that nobody has noted.
        assert!(clock_has_moved(at(0), [at(1), at(2)]));
    }

    #[test]
    fn a_file_settles_only_with_the_noted_time_and_without_a_change() {
        assert!(is_settled(at(1), &file(1), &file(1)));
        assert!(!is_settled(at(1), &file(2), &file(2)));
        assert!(!is_settled(at(1), &file(1), &file(2)));
        assert!(!is_settled(at(2), &file(1), &file(1)));
    }
}
