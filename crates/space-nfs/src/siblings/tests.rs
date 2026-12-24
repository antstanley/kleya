//! When the files of a directory are fetched, and which.

use super::*;
use crate::{ChunkHydrator, ChunkOrigin, ColdReadPolicy, OfflineChunkHydrator, SpaceVfs};
use space_core::model::SpaceName;
use std::sync::Arc;

struct Bench {
    _dir: tempfile::TempDir,
    store: Arc<EncryptedLocalStore>,
    vfs: SpaceVfs,
    siblings: Siblings,
}

const NONE: [usize; 0] = [];

/// The directory in which [`Bench::seed`] creates files.
const DIRECTORY: &str = "shared/many";

fn name(number: usize) -> String {
    format!("{number:05}")
}

fn content(number: usize) -> Vec<u8> {
    name(number).into_bytes()
}

impl Bench {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [3; 32], 1 << 30).unwrap();
        let store = Arc::new(store);
        let source = Arc::new(OfflineChunkHydrator) as Arc<dyn ChunkHydrator>;
        let space = SpaceName::new("alpha").unwrap();
        let policy = ColdReadPolicy::default();
        let vfs = SpaceVfs::new(space, Arc::clone(&store), source, policy).unwrap();
        Self {
            _dir: dir,
            store,
            vfs,
            siblings: Siblings::default(),
        }
    }

    /// With `count` files of `size` bytes, called by their numbers.
    fn with_files(count: usize, size: usize) -> Self {
        let bench = Self::new();
        for number in 0..count {
            let blake3 = Blake3Digest::hash(&content(number));
            bench.seed(number, size, InodePayload::SingleChunk { blake3 });
        }
        bench
    }

    fn seed(&self, number: usize, size: usize, payload: InodePayload) {
        let path = format!("{DIRECTORY}/{}", name(number));
        let size = size as u64;
        let seeded = self
            .vfs
            .seed_remote_file(&path, 0o644, size, payload, None, false);
        seeded.unwrap();
    }

    fn cache(&self, number: usize) {
        let chunk = content(number);
        let digest = Blake3Digest::hash(&chunk);
        let cached = self
            .store
            .put_cached_chunk(&digest, &chunk, ChunkOrigin::Read);
        cached.unwrap();
    }

    fn directory(&self) -> u64 {
        let shared = self.store.get_dirents(crate::storage::ROOT_INO).unwrap()["shared"];
        self.store.get_dirents(shared).unwrap()["many"]
    }

    /// The numbers of the files that a read of file `number` has fetched.
    fn read(&self, number: usize, is_cold: bool) -> Vec<usize> {
        let directory = self.directory();
        let name = name(number);
        let ino = self.store.get_dirents(directory).unwrap()[&name];
        let parent = (directory, name.as_str());
        if is_cold {
            self.cache(number);
        }
        let chunks = self.siblings.note(&self.store, parent, ino, is_cold);
        let number = |chunk: &Blake3Digest| {
            let mut all = 0..10_000;
            all.find(|number| Blake3Digest::hash(&content(*number)) == *chunk)
        };
        chunks.iter().map(|chunk| number(chunk).unwrap()).collect()
    }
}

fn numbers(range: std::ops::Range<usize>) -> Vec<usize> {
    range.collect()
}

#[test]
fn files_are_fetched_ahead_of_the_reads_in_batches_that_double() {
    let bench = Bench::with_files(400, 100);
    let mut fetched = 1;
    let mut read = 1;
    assert_eq!(bench.read(0, true), numbers(1..33));
    let mut last = PREFETCH_MAX_FILES;
    fetched += last;
    for batch in [64, 128, 128] {
        // The half of the last batch is enough.
        for _ in 1..last / 2 {
            assert_eq!(bench.read(read, false), NONE);
            read += 1;
        }
        assert_eq!(bench.read(read, false), numbers(fetched..fetched + batch));
        read += 1;
        fetched += batch;
        last = batch;
        assert!(read < fetched);
    }
    // The rest of the directory, which ends with the file that was read first.
    for _ in 1..last / 2 {
        assert_eq!(bench.read(read, false), NONE);
        read += 1;
    }
    assert_eq!(bench.read(read, false), numbers(fetched..400));
}

#[test]
fn nothing_more_is_fetched_when_nobody_reads_on() {
    let bench = Bench::with_files(200, 100);
    // The order of the names goes on at the start.
    let expected = [numbers(190..200), numbers(0..22)].concat();
    assert_eq!(bench.read(189, true), expected);
    // The same file again, one that is fetched read twice, and one that was here before.
    assert_eq!(bench.read(189, false), NONE);
    for _ in 0..PREFETCH_MAX_FILES {
        assert_eq!(bench.read(190, false), NONE);
        assert_eq!(bench.read(100, false), NONE);
    }
}

#[test]
fn reads_elsewhere_in_the_directory_count_but_do_not_widen_the_window() {
    let bench = Bench::with_files(200, 100);
    assert_eq!(bench.read(0, true).len(), PREFETCH_MAX_FILES);
    let enough = PREFETCH_MAX_FILES / 2;
    for number in 100..100 + enough - 1 {
        assert_eq!(bench.read(number, true), NONE);
        // Another part of the same file.
        assert_eq!(bench.read(number, true), NONE);
    }
    assert_eq!(bench.read(100 + enough - 1, true), numbers(33..65));
}

#[test]
fn a_batch_ends_at_the_limit_of_bytes() {
    let most = PREFETCH_MAX_BYTES / 8;
    for (size, files) in [(most - 1, 8), (most, 8), (most + 1, 7)] {
        let bench = Bench::with_files(20, size);
        assert_eq!(bench.read(0, true), numbers(1..1 + files), "{size}");
        for number in 1..files / 2 {
            assert_eq!(bench.read(number, false), NONE);
        }
        // None is left out.
        let next = bench.read(files / 2, false);
        let next = if next.is_empty() {
            bench.read(files / 2 + 1, false)
        } else {
            next
        };
        assert_eq!(next, numbers(1 + files..1 + 2 * files));
    }
}

#[test]
fn a_batch_looks_at_a_limited_number_of_entries() {
    let limit = PREFETCH_SCAN_ENTRIES_MAX;
    for (others, reached) in [(limit - 1, true), (limit, false), (limit + 1, false)] {
        let bench = Bench::new();
        let blake3 = Blake3Digest::hash(&content(0));
        bench.seed(0, 100, InodePayload::SingleChunk { blake3 });
        for number in 1..=others {
            let data_b64 = String::from("QQ==");
            bench.seed(number, 1, InodePayload::Inline { data_b64 });
        }
        let last = others + 1;
        let blake3 = Blake3Digest::hash(&content(last));
        bench.seed(last, 100, InodePayload::SingleChunk { blake3 });
        let expected = if reached { vec![last] } else { Vec::new() };
        assert_eq!(bench.read(0, true), expected, "{others}");
        // The next file that has to be waited for goes on behind them.
        if !reached {
            let blake3 = Blake3Digest::hash(&content(last + 1));
            bench.seed(last + 1, 100, InodePayload::SingleChunk { blake3 });
            assert_eq!(bench.read(last + 1, true), [last]);
        }
    }
}

#[test]
fn files_that_are_here_or_have_other_content_are_left_out() {
    let bench = Bench::with_files(5, 100);
    bench.cache(2);
    bench.seed(
        5,
        100,
        InodePayload::Inline {
            data_b64: "QQ==".into(),
        },
    );
    assert_eq!(bench.read(0, true), [1, 3, 4]);
}

#[test]
fn a_directory_that_was_fetched_whole_begins_again_after_many_cold_reads() {
    let bench = Bench::with_files(40, 100);
    assert_eq!(bench.read(0, true), numbers(1..33));
    for number in 1..PREFETCH_MAX_FILES / 2 {
        assert_eq!(bench.read(number, false), NONE);
    }
    assert_eq!(bench.read(PREFETCH_MAX_FILES / 2, false), numbers(33..40));
    // All were fetched. Some have been evicted by now.
    for number in 1..PREFETCH_MAX_FILES / 2 {
        assert_eq!(bench.read(number, true), NONE);
    }
    let again = bench.read(PREFETCH_MAX_FILES / 2, true);
    assert_eq!(again, numbers(PREFETCH_MAX_FILES / 2 + 1..40));
}

#[test]
fn a_directory_is_begun_again_after_a_read_that_has_failed() {
    let bench = Bench::with_files(5, 100);
    assert_eq!(bench.read(0, true), [1, 2, 3, 4]);
    assert_eq!(bench.read(1, true), NONE);
    bench.siblings.forget(bench.directory());
    assert_eq!(bench.read(2, true), [3, 4]);
}

#[test]
fn only_the_directories_that_were_read_last_are_known() {
    let mut walks = Walks::default();
    for directory in 0..PREFETCH_DIRECTORIES_MAX as u64 {
        walks.make_room();
        let walk = Walk {
            // The second one was used last.
            used: if directory == 1 { u64::MAX } else { directory },
            ..Walk::new("first")
        };
        walks.by_directory.insert(directory, walk);
    }
    assert_eq!(walks.by_directory.len(), PREFETCH_DIRECTORIES_MAX);
    walks.make_room();
    assert_eq!(walks.by_directory.len(), PREFETCH_DIRECTORIES_MAX - 1);
    assert!(!walks.by_directory.contains_key(&0));
    let last = Walk {
        used: 5_000,
        ..Walk::new("last")
    };
    walks.by_directory.insert(5_000, last);
    walks.make_room();
    assert!(!walks.by_directory.contains_key(&2) && walks.by_directory.contains_key(&1));
}

#[test]
fn files_that_nobody_reads_are_forgotten() {
    let mut walk = Walk::new("first");
    let digest = Blake3Digest::hash(b"any");
    for round in 0..20_u64 {
        let files = PREFETCH_WINDOW_FILES_MAX as u64;
        let files = (0..files).map(|number| (round * files + number, digest));
        walk.queued(&Batch {
            files: files.collect(),
            after: "last".into(),
            left: 1,
        });
        assert!(walk.unread.len() <= 2 * PREFETCH_WINDOW_FILES_MAX);
    }
}
