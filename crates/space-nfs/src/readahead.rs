//! Which chunks a sequential read of a large file is about to need.
//!
//! A client that waits for each `READ` before it sends the next one would otherwise wait a round
//! trip to the source for every chunk.

use space_core::limits::{READAHEAD_CHUNKS_MAX, READAHEAD_CHUNKS_MIN, READAHEAD_FILES_MAX};
use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{Mutex, PoisonError},
};

/// How far the reads of one file have got. Chunks are counted from the start of the file.
#[derive(Debug, Clone, Copy)]
struct Progress {
    /// Chunks of the file. With another number of them it has other content.
    chunks: usize,
    /// The furthest chunk that was read.
    last: usize,
    /// End of the furthest read in bytes.
    end: u64,
    /// Chunks to queue behind the furthest one. Zero until a second read follows the first.
    window: usize,
    /// End of the chunks that were queued.
    queued: usize,
    /// Greater for a later use.
    used: u64,
}

impl Progress {
    const fn new(read: &Range<usize>, end: u64, chunks: usize) -> Self {
        Self {
            chunks,
            last: read.end - 1,
            end,
            window: 0,
            queued: read.end,
            used: 0,
        }
    }

    /// Whether `read` belongs to the same run through the file. Clients send several reads at
    /// once, which arrive in any order.
    fn covers(&self, read: &Range<usize>) -> bool {
        let behind = self.window.max(READAHEAD_CHUNKS_MIN);
        let from = self.last.saturating_sub(behind);
        assert!(self.queued > self.last);
        read.end > from && read.start <= self.queued
    }

    /// Note a read that has got further. Returns the chunks to queue.
    fn advance(&mut self, read: &Range<usize>, end: u64) -> Range<usize> {
        assert!(end > self.end && read.end <= self.chunks);
        self.last = self.last.max(read.end - 1);
        self.end = end;
        self.window = (self.window * 2).clamp(READAHEAD_CHUNKS_MIN, READAHEAD_CHUNKS_MAX);
        let from = self.queued.max(self.last + 1);
        let to = (self.last + 1 + self.window).min(self.chunks).max(from);
        self.queued = to;
        assert!(to - from <= READAHEAD_CHUNKS_MAX);
        from..to
    }
}

#[derive(Default)]
struct Files {
    by_inode: BTreeMap<u64, Progress>,
    uses: u64,
}

/// The progress in the files that were read last.
#[derive(Default)]
pub(crate) struct ReadAhead(Mutex<Files>);

impl ReadAhead {
    /// Note that the chunks `read` of a file with `chunks` of them are read now, up to the byte
    /// `end`. Returns the chunks that are likely to follow and have not been returned before.
    pub(crate) fn note(
        &self,
        ino: u64,
        read: Range<usize>,
        end: u64,
        chunks: usize,
    ) -> Range<usize> {
        assert!(read.start < read.end && read.end <= chunks);
        let mut files = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        files.uses += 1;
        let used = files.uses;
        let known = files.by_inode.get(&ino).copied();
        let known = known.filter(|known| known.chunks == chunks && known.covers(&read));
        let mut progress = known.unwrap_or_else(|| Progress::new(&read, end, chunks));
        let next = if end > progress.end {
            progress.advance(&read, end)
        } else {
            0..0
        };
        progress.used = used;
        files.by_inode.insert(ino, progress);
        if files.by_inode.len() > READAHEAD_FILES_MAX {
            let oldest = files.by_inode.iter().min_by_key(|(_, at)| at.used);
            if let Some(oldest) = oldest.map(|(ino, _)| *ino) {
                files.by_inode.remove(&oldest);
            }
        }
        assert!(files.by_inode.len() <= READAHEAD_FILES_MAX);
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHUNK: u64 = 65_536;
    const CHUNKS: usize = 1_000;

    /// Read whole chunks of the file `ino`.
    fn read(ahead: &ReadAhead, ino: u64, chunks: Range<usize>) -> Range<usize> {
        let end = chunks.end as u64 * CHUNK;
        ahead.note(ino, chunks, end, CHUNKS)
    }

    fn is_none(next: &Range<usize>) -> bool {
        next.start == next.end
    }

    #[test]
    fn the_window_opens_with_the_second_read_and_doubles_up_to_its_limit() {
        let ahead = ReadAhead::default();
        assert!(is_none(&read(&ahead, 1, 0..1)));
        assert_eq!(read(&ahead, 1, 1..2), 2..6);
        assert_eq!(read(&ahead, 1, 2..3), 6..11);
        assert_eq!(read(&ahead, 1, 3..4), 11..20);
        assert_eq!(read(&ahead, 1, 4..5), 20..37);
        assert_eq!(read(&ahead, 1, 5..6), 37..38);
        // Another file has a window of its own.
        assert!(is_none(&read(&ahead, 2, 6..7)));
        assert_eq!(read(&ahead, 1, 6..7), 38..39);
    }

    #[test]
    fn small_reads_within_one_chunk_count_as_progress() {
        let ahead = ReadAhead::default();
        assert!(is_none(&ahead.note(1, 0..1, 4_096, CHUNKS)));
        // The same read again is none.
        assert!(is_none(&ahead.note(1, 0..1, 4_096, CHUNKS)));
        assert_eq!(ahead.note(1, 0..1, 8_192, CHUNKS), 1..5);
        assert_eq!(ahead.note(1, 0..2, 70_000, CHUNKS), 5..10);
    }

    #[test]
    fn reads_in_any_order_within_the_window_leave_it_open_and_others_reset_it() {
        let ahead = ReadAhead::default();
        for chunk in [1, 0] {
            assert!(is_none(&read(&ahead, 1, chunk..chunk + 1)));
        }
        assert_eq!(read(&ahead, 1, 2..3), 3..7);
        assert_eq!(read(&ahead, 1, 4..5), 7..13);
        assert!(is_none(&read(&ahead, 1, 3..4)));
        assert!(is_none(&read(&ahead, 1, 0..1)));
        assert_eq!(read(&ahead, 1, 5..6), 13..22);

        // The furthest chunk is 109, and 142 is the first one that was not queued.
        let far = || {
            let ahead = ReadAhead::default();
            for chunk in 100..110 {
                read(&ahead, 1, chunk..chunk + 1);
            }
            ahead
        };
        for (behind, stays_open) in [
            (READAHEAD_CHUNKS_MAX, true),
            (READAHEAD_CHUNKS_MAX + 1, false),
        ] {
            let ahead = far();
            assert!(is_none(&read(&ahead, 1, 109 - behind..110 - behind)));
            assert_eq!(!is_none(&read(&ahead, 1, 110..111)), stays_open);
        }
        assert_eq!(read(&far(), 1, 142..143), 143..175);
        assert!(is_none(&read(&far(), 1, 143..144)));
    }

    #[test]
    fn nothing_is_queued_behind_the_end_or_for_reads_at_random_places() {
        let ahead = ReadAhead::default();
        read(&ahead, 1, 996..997);
        assert_eq!(read(&ahead, 1, 997..998), 998..1_000);
        assert!(is_none(&read(&ahead, 1, 998..1_000)));
        for chunk in [500, 100, 900, 300, 700] {
            assert!(is_none(&read(&ahead, 1, chunk..chunk + 1)));
        }
    }

    #[test]
    fn a_file_whose_content_was_replaced_is_read_from_a_new_start() {
        let ahead = ReadAhead::default();
        for chunk in 0..20 {
            read(&ahead, 1, chunk..chunk + 1);
        }
        // Fewer and larger chunks: the reads get further in bytes, and not in chunks.
        let large = 1_048_576;
        assert!(is_none(&ahead.note(1, 1..2, 2 * large, 3)));
        assert_eq!(ahead.note(1, 1..3, 3 * large, 3), 3..3);
        assert_eq!(ahead.note(1, 0..1, large, 3), 0..0);
        // More chunks than before: none of them was queued.
        assert!(is_none(&read(&ahead, 1, 0..1)));
        assert_eq!(read(&ahead, 1, 1..2), 2..6);
    }

    #[test]
    fn the_file_that_was_read_least_recently_is_forgotten() {
        for (others, is_known) in [
            (READAHEAD_FILES_MAX - 1, true),
            (READAHEAD_FILES_MAX, false),
        ] {
            let ahead = ReadAhead::default();
            // Neither the lowest nor the highest number.
            read(&ahead, 99_001, 0..1);
            let inode = |number: usize| 100_000 - 2 * number as u64;
            for number in 1..=others {
                read(&ahead, inode(number), 0..1);
            }
            let next = read(&ahead, 99_001, 1..2);
            assert_eq!(!is_none(&next), is_known, "{others}");
            // The one that was read last is known in any case.
            assert!(!is_none(&read(&ahead, inode(others), 1..2)));
        }
    }
}
