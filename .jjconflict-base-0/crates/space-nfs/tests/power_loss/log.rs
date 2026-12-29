//! What `dm-log-writes` has recorded, in the format of Linux' `drivers/md/dm-log-writes.c`.
//!
//! The log has every write that was completed before a flush in front of that flush. So the
//! writes behind the last flush of a prefix are those that the disk may have lost.

use super::disk::Image;
use std::{fs::File, ops::Range, os::unix::fs::FileExt, path::Path};

const MAGIC: u64 = 0x6a_7366_7773_6872;
const VERSION: u64 = 1;
const FLUSH: u64 = 1;
/// The disk has kept the write itself when it was completed.
const FUA: u64 = 1 << 1;
const DISCARD: u64 = 1 << 2;
const MARK: u64 = 1 << 3;
/// Numbers in front of the text of a mark.
const HEADER_BYTES: usize = 32;

/// Numbers that look random and are the same for the same seed.
pub struct Dice(blake3::OutputReader);

impl Dice {
    pub fn new(seed: u64) -> Self {
        let mut hasher = blake3::Hasher::new();
        Self(hasher.update(&seed.to_le_bytes()).finalize_xof())
    }

    pub fn below(&mut self, end: usize) -> usize {
        let mut bytes = [0; 8];
        self.0.fill(&mut bytes);
        usize::try_from(u64::from_le_bytes(bytes) % end as u64).unwrap()
    }
}

struct Entry {
    /// Where it was written, in bytes.
    to: u64,
    /// Where the data is in the log.
    from: u64,
    bytes: usize,
    flags: u64,
    mark: Option<usize>,
}

pub struct WriteLog {
    file: File,
    entries: Vec<Entry>,
}

fn numbers<const N: usize>(bytes: &[u8]) -> [u64; N] {
    std::array::from_fn(|at| u64::from_le_bytes(bytes[8 * at..8 * at + 8].try_into().unwrap()))
}

impl WriteLog {
    pub fn open(path: &Path) -> Self {
        let file = File::open(path).unwrap();
        let mut start = [0; 28];
        file.read_exact_at(&mut start, 0).unwrap();
        let [magic, version, count] = numbers(&start);
        let sector = u32::from_le_bytes(start[24..].try_into().unwrap());
        let sector = u64::from(sector);
        assert_eq!((magic, version), (MAGIC, VERSION));
        let mut entries = Vec::new();
        let mut at = sector;
        let mut header = vec![0; usize::try_from(sector).unwrap()];
        for _ in 0..count {
            file.read_exact_at(&mut header, at).unwrap();
            let [to, sectors, flags, text_bytes] = numbers(&header);
            at += sector;
            let text = &header[HEADER_BYTES..HEADER_BYTES + usize::try_from(text_bytes).unwrap()];
            let text = String::from_utf8_lossy(text);
            // Linux itself marks the end of the log, with a text that is no number.
            let is_mark = flags & MARK != 0;
            let number = text.trim_end_matches('\0').parse().ok();
            let mark = number.filter(|_| is_mark);
            entries.push(Entry {
                to: to * sector,
                from: at,
                bytes: usize::try_from(sectors * sector).unwrap(),
                flags,
                mark,
            });
            if flags & DISCARD == 0 {
                at += sectors * sector;
            }
        }
        Self { file, entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn position_of(&self, mark: usize) -> usize {
        let is_it = |entry: &Entry| entry.mark == Some(mark);
        self.entries.iter().position(is_it).unwrap()
    }

    /// The number of the last mark in the first `moment` entries.
    pub fn last_mark_before(&self, moment: usize) -> usize {
        let mut before = self.entries[..moment].iter().rev();
        before.find_map(|entry| entry.mark).unwrap()
    }

    /// End of the part of the first `moment` entries that a power failure cannot take.
    pub fn last_flush_before(&self, moment: usize) -> usize {
        let is_flush = |entry: &Entry| entry.flags & FLUSH != 0;
        self.entries[..moment].iter().rposition(is_flush).unwrap()
    }

    /// Write those entries of `range` to `image` that the disk has kept, or that `is_kept` lets
    /// through. Returns how many are lost.
    pub fn replay(
        &mut self,
        range: Range<usize>,
        image: &Image,
        mut is_kept: impl FnMut() -> bool,
    ) -> usize {
        let mut lost = 0;
        for entry in self.entries.get(range).unwrap_or_default() {
            if entry.bytes == 0 {
                continue;
            }
            if entry.flags & FUA == 0 && !is_kept() {
                lost += 1;
                continue;
            }
            let mut data = vec![0; entry.bytes];
            if entry.flags & DISCARD == 0 {
                self.file.read_exact_at(&mut data, entry.from).unwrap();
            }
            image.write(entry.to, &data);
        }
        lost
    }
}
