use super::{index::CachedChunk, *};
use crate::{
    storage::disk::power::{Dice, Recording},
    EncryptedLocalStore,
};
use zeroize::Zeroizing;
use ChunkOrigin::{Prefetch, Read};

/// Size of every chunk's file here: content, nonce and tag.
const CHUNK: u64 = 1_000;
const MIB: u64 = 1024 * 1024;

fn key(byte: u8) -> Arc<RwLock<LocalKey>> {
    Arc::new(RwLock::new(LocalKey::new(Zeroizing::new([byte; 32]))))
}

/// Volume whose free space is what its files leave of `capacity`.
struct Disk {
    dir: tempfile::TempDir,
    beside: tempfile::TempDir,
    capacity: Arc<AtomicU64>,
    /// The reserve of the cache is 5 % of it.
    total: u64,
}

impl Disk {
    fn new(total: u64) -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            beside: tempfile::tempdir().unwrap(),
            capacity: Arc::new(AtomicU64::new(total)),
            total,
        }
    }

    fn roomy() -> Self {
        Self::new(1 << 40)
    }

    fn path(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }

    /// Bytes in the files of chunks.
    fn used(dir: &Path) -> u64 {
        let files = fs::read_dir(dir).unwrap().map(|entry| entry.unwrap());
        let chunks = files.filter(|file| file.path().extension().is_some_and(|e| e == "chk"));
        chunks.map(|file| file.metadata().unwrap().len()).sum()
    }

    fn measure(&self) -> Measure {
        let (dir, capacity, total) = (self.path(), Arc::clone(&self.capacity), self.total);
        let reserve = self.beside.path().join("reserve");
        Box::new(move || {
            let kept = reserve.metadata().map_or(0, |file| file.len());
            let free = capacity
                .load(Ordering::SeqCst)
                .saturating_sub(Self::used(&dir) + kept);
            Ok(VolumeSpace {
                total_bytes: total,
                free_bytes: free,
                available_bytes: free,
                total_files: 1_000,
                free_files: 500,
                available_files: 400,
            })
        })
    }

    /// Let other files take everything but `free` bytes.
    fn leave_free(&self, free: u64) {
        let kept = self.beside.path().join("reserve").metadata();
        let used = Self::used(self.dir.path()) + kept.map_or(0, |file| file.len());
        self.capacity.store(used + free, Ordering::SeqCst);
    }

    /// Reserve of `bytes`, beside the directory of the cache.
    fn reserve(&self, bytes: u64) -> Reserve {
        Reserve::released(self.beside.path().join("reserve"), bytes)
    }

    /// The cache without its thread, so that the test decides when it works.
    fn cache(&self, limit_bytes: u64) -> Shared {
        let (measure, reserve) = (self.measure(), self.reserve(0));
        Shared::open(self.path(), key(1), limit_bytes, measure, reserve).unwrap()
    }
}

fn content(index: u64) -> Vec<u8> {
    let overhead = seal_local_blob(&[0; 32], b"", b"").unwrap().len();
    let mut content = vec![0; usize::try_from(CHUNK).unwrap() - overhead];
    content[..8].copy_from_slice(&index.to_be_bytes());
    content
}

fn digest(index: u64) -> Blake3Digest {
    Blake3Digest::hash(&content(index))
}

fn put(cache: &Shared, index: u64, origin: ChunkOrigin) {
    cache.put(&digest(index), &content(index), origin).unwrap();
}

fn cached(cache: &Shared, among: std::ops::Range<u64>) -> Vec<u64> {
    let state = cache.state();
    among
        .filter(|n| state.index.contains(&digest(*n)))
        .collect()
}

fn counts(cache: &Shared) -> (u64, u64) {
    let load = |count: &AtomicU64| count.load(Ordering::SeqCst);
    (load(&cache.evicted), load(&cache.uncached))
}

#[test]
fn eviction_begins_above_the_limit_and_stops_at_the_low_water_mark() {
    let disk = Disk::roomy();
    let cache = disk.cache(100 * CHUNK);
    for index in 0..100 {
        put(&cache, index, Read);
    }
    cache.evict_excess();
    assert_eq!(cache.state().index.bytes(), 100 * CHUNK, "at the limit");
    assert_eq!(cache.get(&digest(0)).unwrap(), Some(content(0)));
    assert!(!cache.state().crowded);
    put(&cache, 100, Read);
    assert!(cache.state().crowded);
    cache.evict_excess();
    assert_eq!(cache.state().index.bytes(), CACHE_LOW_WATER_PERCENT * CHUNK);
    assert_eq!(Disk::used(disk.dir.path()), CACHE_LOW_WATER_PERCENT * CHUNK);
    assert_eq!(counts(&cache), (11, 0));
    // The first chunk was used last, so those after it have gone.
    let left: Vec<_> = std::iter::once(0).chain(12..101).collect();
    assert_eq!(cached(&cache, 0..101), left);
    assert_eq!(cache.get(&digest(1)).unwrap(), None);
}

#[test]
fn the_cache_shrinks_to_leave_the_reserve_free() {
    // 5 % of the volume are 100 chunks.
    let disk = Disk::new(2_000 * CHUNK);
    let cache = disk.cache(1_000 * CHUNK);
    for index in 0..50 {
        put(&cache, index, Read);
    }
    for free in [101 * CHUNK, 100 * CHUNK] {
        disk.leave_free(free);
        assert!(!cache.evict_excess());
    }
    assert_eq!(counts(&cache), (0, 0));
    disk.leave_free(100 * CHUNK - 1);
    assert!(cache.evict_excess());
    // What was missing, and a tenth of the reserve.
    assert_eq!(cached(&cache, 0..50), (11..50).collect::<Vec<_>>());
    assert!(!cache.evict_excess());
}

#[test]
fn a_chunk_is_not_stored_if_even_an_empty_cache_leaves_too_little() {
    let disk = Disk::new(2_000 * CHUNK);
    let cache = disk.cache(1_000 * CHUNK);
    put(&cache, 0, Read);
    // Of the reserve of 100 chunks, the second one takes a byte and the first one none.
    for (free, crowded) in [(101 * CHUNK, false), (101 * CHUNK - 1, true)] {
        cache.state().crowded = false;
        let path = chunk_path(disk.dir.path(), &file_id(&cache.key().unwrap(), &digest(1)));
        let _ = cache.state().index.remove(&digest(1));
        let _ = fs::remove_file(path);
        disk.leave_free(free);
        put(&cache, 1, Read);
        assert_eq!(cache.state().crowded, crowded, "{free}");
    }
    assert_eq!(cached(&cache, 0..2), [0, 1]);
    disk.leave_free(98 * CHUNK - 1);
    put(&cache, 2, Read);
    assert_eq!((cached(&cache, 0..3), counts(&cache)), (vec![0, 1], (0, 1)));
    disk.leave_free(99 * CHUNK);
    put(&cache, 2, Read);
    assert_eq!(
        (cached(&cache, 0..3), counts(&cache)),
        (vec![0, 1, 2], (0, 1))
    );
}

#[test]
fn a_chunk_that_cannot_be_written_is_no_error() {
    let disk = Disk::roomy();
    let cache = disk.cache(100 * CHUNK);
    let blocked = chunk_path(disk.dir.path(), &file_id(&cache.key().unwrap(), &digest(1)));
    fs::create_dir(&blocked).unwrap();
    put(&cache, 1, Read);
    assert_eq!((cached(&cache, 0..2), counts(&cache)), (vec![], (0, 1)));
    fs::remove_dir(&blocked).unwrap();
    put(&cache, 1, Read);
    assert_eq!((cached(&cache, 0..2), counts(&cache)), (vec![1], (0, 1)));
    assert_eq!(Disk::used(disk.dir.path()), CHUNK, "nothing is left behind");
}

#[test]
fn wrong_content_and_a_locked_store_are_errors() {
    let disk = Disk::roomy();
    let cache = disk.cache(100 * CHUNK);
    let wrong = cache.put(&digest(1), &content(2), Read);
    assert!(matches!(wrong, Err(SpaceError::IntegrityMismatch { .. })));
    put(&cache, 1, Read);
    cache.key.write().unwrap().erase();
    assert!(cache.put(&digest(2), &content(2), Read).is_err());
    assert!(cache.get(&digest(1)).is_err());
    assert_eq!(cache.evict(CHUNK), 0);
    cache.persist();
    assert_eq!((cached(&cache, 0..3), counts(&cache)), (vec![1], (0, 0)));
}

#[test]
fn a_damaged_chunk_is_removed_and_can_be_stored_again() {
    let disk = Disk::roomy();
    let cache = disk.cache(100 * CHUNK);
    let path = |index| {
        chunk_path(
            disk.dir.path(),
            &file_id(&cache.key().unwrap(), &digest(index)),
        )
    };
    for index in 0..2 {
        put(&cache, index, Read);
    }
    fs::write(path(0), b"damaged").unwrap();
    fs::remove_file(path(1)).unwrap();
    for index in 0..2 {
        assert_eq!(cache.get(&digest(index)).unwrap(), None);
        assert!(!path(index).exists());
        put(&cache, index, Read);
        assert_eq!(cache.get(&digest(index)).unwrap(), Some(content(index)));
    }
    assert_eq!(cache.state().index.bytes(), 2 * CHUNK);
}

#[test]
fn a_prefetched_chunk_is_unread_until_something_uses_it() {
    let disk = Disk::roomy();
    let cache = disk.cache(100 * CHUNK);
    for index in 0..3 {
        put(&cache, index, Prefetch);
        put(&cache, index, Prefetch);
    }
    cache.get(&digest(0)).unwrap();
    put(&cache, 1, Read);
    let mut unread = cache.state().index.changed_since(0);
    unread.retain(|chunk| chunk.unread);
    let unread: Vec<_> = unread.iter().map(|chunk| chunk.digest).collect();
    assert_eq!(unread, [digest(2)]);
}

#[test]
fn an_opened_cache_has_what_was_persisted_and_no_other_file() {
    let disk = Disk::roomy();
    let cache = disk.cache(100 * CHUNK);
    for index in 0..6 {
        put(&cache, index, if index == 5 { Prefetch } else { Read });
    }
    cache.persist();
    cache.get(&digest(0)).unwrap();
    assert_eq!(cache.evict(1), CHUNK);
    cache.persist();
    // Nothing has changed since, so there is nothing to write.
    {
        let state = cache.state();
        assert_eq!(state.index.changed_since(state.persisted_seq), []);
    }
    put(&cache, 6, Read);
    let path = |index| {
        chunk_path(
            disk.dir.path(),
            &file_id(&cache.key().unwrap(), &digest(index)),
        )
    };
    let (without_record, without_file) = (path(6), path(2));
    fs::remove_file(without_file).unwrap();
    fs::write(disk.dir.path().join("half.tmp.7"), b"half").unwrap();
    drop(cache);

    let cache = disk.cache(100 * CHUNK);
    assert_eq!(cached(&cache, 0..7), [0, 3, 4, 5]);
    assert_eq!(cache.state().gone, [digest(2)]);
    assert!(!without_record.exists());
    assert_eq!(fs::read_dir(disk.dir.path()).unwrap().count(), 4 + 1);
    assert_eq!(cache.get(&digest(4)).unwrap(), Some(content(4)));
    // The order of use is that of the earlier cache, and the prefetched chunk is still unread.
    let order: Vec<_> = std::iter::from_fn(|| cache.state().index.evict(0)).collect();
    let digests: Vec<_> = order.iter().map(|chunk| chunk.digest).collect();
    assert_eq!(digests, [digest(3), digest(5), digest(0), digest(4)]);
    assert!(order[1].unread);
}

#[test]
fn damaged_records_cost_the_cache_and_nothing_else() {
    let disk = Disk::roomy();
    let cache = disk.cache(100 * CHUNK);
    put(&cache, 1, Read);
    cache.persist();
    drop(cache);
    fs::write(disk.dir.path().join(RECORDS_FILE), b"not a database").unwrap();
    let cache = disk.cache(100 * CHUNK);
    assert_eq!(cache.get(&digest(1)).unwrap(), None);
    assert_eq!(Disk::used(disk.dir.path()), 0);
    put(&cache, 1, Read);
    assert_eq!(cache.get(&digest(1)).unwrap(), Some(content(1)));
}

#[test]
fn the_thread_evicts_without_being_asked_and_persists_at_the_end() {
    let disk = Disk::roomy();
    let open = || {
        let (measure, reserve) = (disk.measure(), disk.reserve(0));
        ChunkCache::open(disk.path(), key(1), 100 * CHUNK, measure, reserve).unwrap()
    };
    let cache = open();
    for index in 0..101 {
        cache.put(&digest(index), &content(index), Read).unwrap();
    }
    let started = Instant::now();
    while cache.stats().used_bytes > 100 * CHUNK {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{:?}",
            cache.stats()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let stats = cache.stats();
    assert_eq!(stats.limit_bytes, 100 * CHUNK);
    assert!(
        stats.evicted_chunks > 0 && stats.uncached_chunks == 0,
        "{stats:?}"
    );
    drop(cache);
    let used = Disk::used(disk.dir.path());
    let cache = open();
    assert_eq!(cache.stats().used_bytes, used);
    assert_eq!(cache.get(&digest(100)).unwrap(), Some(content(100)));
}

#[test]
fn the_thread_persists_the_order_while_it_changes() {
    let disk = Disk::roomy();
    let cache = ChunkCache::start(disk.cache(100 * CHUNK), Duration::from_millis(20)).unwrap();
    for index in 0..3 {
        cache.put(&digest(index), &content(index), Read).unwrap();
        let started = Instant::now();
        while cache.shared.state().persisted_seq < index + 1 {
            assert!(started.elapsed() < Duration::from_secs(60), "not persisted");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn a_file_gets_the_room_of_cached_chunks_and_then_none() {
    let disk = Disk::new(1 << 30);
    let cache = disk.cache(1 << 30);
    for index in 0..10 {
        put(&cache, index, Read);
    }
    for more in [1, 0] {
        disk.leave_free(STORE_RESERVE_BYTES + 5_000 + more);
        cache.make_room(5_000).unwrap();
    }
    assert_eq!(counts(&cache), (0, 0));
    disk.leave_free(STORE_RESERVE_BYTES + 4_999);
    cache.make_room(5_000).unwrap();
    assert_eq!(counts(&cache).0, 1);
    disk.leave_free(STORE_RESERVE_BYTES - 9 * CHUNK);
    cache.make_room(0).unwrap();
    assert_eq!((counts(&cache).0, cache.state().index.len()), (10, 0));
    let full = cache.make_room(1).unwrap_err();
    assert!(crate::volume::is_out_of_space(&full), "{full}");
}

#[test]
fn records_need_less_room_than_files() {
    let disk = Disk::new(1 << 30);
    let cache = disk.cache(1 << 30);
    put(&cache, 0, Read);
    for free in [STORE_RECORDS_BYTES + 1, STORE_RECORDS_BYTES] {
        disk.leave_free(free);
        cache.make_room_for_records(Room::Free).unwrap();
        assert!(cache.make_room(STORE_RESERVE_BYTES).is_err() || free > STORE_RESERVE_BYTES);
    }
    put(&cache, 1, Read);
    assert_eq!(counts(&cache), (1, 1), "the reserve of the cache is larger");
    disk.leave_free(STORE_RECORDS_BYTES - 1);
    let full = cache.make_room_for_records(Room::Free).unwrap_err();
    assert!(crate::volume::is_out_of_space(&full), "{full}");
}

#[test]
fn space_is_kept_for_what_has_to_be_possible_on_a_full_volume() {
    const KEPT: u64 = 100 * CHUNK;
    const NEEDED: u64 = STORE_RECORDS_BYTES;
    let disk = Disk::new(1 << 30);
    let (measure, reserve) = (disk.measure(), disk.reserve(KEPT));
    let cache = Shared::open(disk.path(), key(1), 1 << 30, measure, reserve).unwrap();
    // Until the space is taken, other changes and the cache leave it free.
    for (free, is_enough) in [(-1, false), (0, true), (1, true)] {
        let free = (NEEDED + KEPT).checked_add_signed(free).unwrap();
        disk.leave_free(free);
        assert_eq!(cache.make_room_for_records(Room::Free).is_ok(), is_enough);
        cache.make_room_for_records(Room::Reserve).unwrap();
        cache.restore_reserve();
        assert_eq!(cache.reserve.missing_bytes() == 0, is_enough, "{free}");
        assert_eq!(cache.reserve.release() == KEPT, is_enough);
    }
    disk.leave_free(NEEDED + KEPT);
    cache.restore_reserve();
    assert_eq!(cache.available_bytes(), NEEDED);
    cache.make_room_for_records(Room::Free).unwrap();
    disk.leave_free(NEEDED - 1);
    assert!(cache.make_room_for_records(Room::Free).is_err());
    assert_eq!(cache.reserve.missing_bytes(), 0);
    cache.make_room_for_records(Room::Reserve).unwrap();
    assert_eq!(cache.reserve.missing_bytes(), KEPT);
    assert_eq!(cache.available_bytes(), NEEDED - 1 + KEPT);

    // A sync that nobody waits for leaves it alone.
    for (free, is_enough) in [(NEEDED - 1, false), (NEEDED, true), (NEEDED + 1, true)] {
        disk.leave_free(NEEDED + KEPT);
        cache.restore_reserve();
        disk.leave_free(free);
        assert_eq!(cache.free_space(NEEDED, false).is_ok(), is_enough);
        assert_eq!(cache.reserve.missing_bytes(), 0);
    }

    // It is not enough if others have taken even more.
    for (free, is_enough) in [(NEEDED - KEPT, true), (NEEDED - KEPT - 1, false)] {
        disk.leave_free(NEEDED + KEPT);
        cache.restore_reserve();
        disk.leave_free(free);
        let made = cache.make_room_for_records(Room::Reserve);
        assert_eq!(made.is_ok(), is_enough);
    }
}

/// Time in which another thread gets as far as it can. If it needs longer, a test proves less, but
/// does not fail.
const HEAD_START: Duration = Duration::from_millis(100);

#[test]
fn a_chunk_that_is_stored_again_keeps_its_file() {
    let disk = Disk::roomy();
    let cache = disk.cache(100 * CHUNK);
    put(&cache, 0, Read);
    let path = chunk_path(disk.dir.path(), &file_id(&cache.key().unwrap(), &digest(0)));
    let sealed = fs::read(&path).unwrap();

    std::thread::scope(|scope| {
        let file = cache.lock_file(&digest(0));
        let evicting = scope.spawn(|| cache.evict(CHUNK));
        while cache.state().index.contains(&digest(0)) {
            std::thread::yield_now();
        }
        // Another thread stores it before its old file is removed.
        cache.note_stored(&digest(0), sealed.len(), Read, None);
        drop(file);
        evicting.join().unwrap();
    });
    assert_eq!(cache.get(&digest(0)).unwrap(), Some(content(0)));

    std::thread::scope(|scope| {
        let file = cache.lock_file(&digest(0));
        fs::remove_file(&path).unwrap();
        let reading = scope.spawn(|| cache.get(&digest(0)).unwrap());
        std::thread::sleep(HEAD_START);
        fs::write(&path, &sealed).unwrap();
        drop(file);
        assert_eq!(reading.join().unwrap(), Some(content(0)));
    });

    std::thread::scope(|scope| {
        let file = cache.lock_file(&digest(1));
        let storing = scope.spawn(|| put(&cache, 1, Read));
        std::thread::sleep(HEAD_START);
        assert!(!cache.state().index.contains(&digest(1)));
        drop(file);
        storing.join().unwrap();
    });
    assert_eq!(cached(&cache, 0..3), [0, 1]);
}

/// Whatever meets on a chunk, the index lists exactly the files that are there.
#[test]
fn chunks_that_are_evicted_read_and_stored_at_once_stay_whole() {
    const ROUNDS: u64 = 3_000;
    let disk = Disk::roomy();
    let cache = disk.cache(1_000 * CHUNK);
    let failed = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for worker in 0..8_u64 {
            let (cache, failed) = (&cache, &failed);
            scope.spawn(move || {
                for round in 0..ROUNDS {
                    let index = (round + worker) % 2;
                    match worker % 4 {
                        0 | 1 => put(cache, index, Read),
                        2 => {
                            let found = cache.get(&digest(index)).unwrap();
                            if found.is_some_and(|found| found != content(index)) {
                                failed.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        _ => assert!(cache.evict(CHUNK) <= CHUNK),
                    }
                }
            });
        }
    });
    assert_eq!(failed.load(Ordering::SeqCst), 0);
    let left = cached(&cache, 0..2);
    for index in &left {
        let path = chunk_path(
            disk.dir.path(),
            &file_id(&cache.key().unwrap(), &digest(*index)),
        );
        assert!(path.exists(), "a chunk in the index has no file");
    }
    assert_eq!(Disk::used(disk.dir.path()), left.len() as u64 * CHUNK);
    assert_eq!(cache.state().index.bytes(), left.len() as u64 * CHUNK);
}

#[test]
fn cached_chunks_count_as_free_space() {
    let disk = Disk::new(1 << 30);
    let cache = disk.cache(1 << 30);
    for index in 0..3 {
        put(&cache, index, Read);
    }
    disk.leave_free(STORE_RESERVE_BYTES + 7 * MIB);
    let space = cache.space_for_files().unwrap();
    assert_eq!(space.total_bytes, 1 << 30);
    assert_eq!(space.free_bytes, STORE_RESERVE_BYTES + 7 * MIB + 3 * CHUNK);
    assert_eq!(space.available_bytes, 7 * MIB + 3 * CHUNK);
    assert_eq!((space.free_files, space.available_files), (503, 403));
    disk.leave_free(0);
    assert_eq!(cache.space_for_files().unwrap().available_bytes, 0);
}

/// Resident memory of this process in bytes.
fn resident_bytes() -> u64 {
    let id = std::process::id().to_string();
    let ps = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &id])
        .output()
        .unwrap();
    let kib = String::from_utf8(ps.stdout).unwrap();
    kib.trim().parse::<u64>().unwrap() * 1024
}

/// What the index of a full cache of the default size costs.
#[test]
#[ignore = "opens a store with 330,000 chunks 1,000 times"]
#[allow(clippy::print_stdout)]
fn the_index_of_a_full_cache_is_small_and_loads_fast() {
    const CHUNKS: u64 = 330_000;
    const OPENED: usize = 1_000;
    let dir = tempfile::tempdir().unwrap();
    let limit = 20 << 30;
    let open = || EncryptedLocalStore::open(dir.path(), [1; 32], limit).unwrap();
    let cache_dir = open().cache_dir().to_path_buf();
    {
        let records = CacheRecords::open(&cache_dir.join(RECORDS_FILE)).unwrap();
        let key = key(1);
        let k_local = borrow_key(&key).unwrap();
        let chunk = |n: u64| index::CachedChunk {
            digest: Blake3Digest::hash(&n.to_be_bytes()),
            bytes: 65_000,
            used_seq: n + 1,
            unread: n.is_multiple_of(10),
        };
        for first in (0..CHUNKS).step_by(10_000) {
            let chunks: Vec<_> = (first..first + 10_000).map(chunk).collect();
            records.update(&k_local.bytes, &[], &chunks).unwrap();
            for chunk in &chunks {
                fs::write(
                    chunk_path(&cache_dir, &file_id(&k_local, &chunk.digest)),
                    b"",
                )
                .unwrap();
            }
        }
    }
    // The first use of a process grows it for good, so a small store is opened before.
    let small = tempfile::tempdir().unwrap();
    drop(EncryptedLocalStore::open(small.path(), [1; 32], limit).unwrap());
    let before = resident_bytes();
    let store = open();
    let grown = resident_bytes().saturating_sub(before);
    assert_eq!(store.cache_stats().used_bytes, CHUNKS * 65_000);
    drop(store);
    let mut times: Vec<_> = (0..OPENED)
        .map(|_| {
            let started = Instant::now();
            let store = open();
            let took = started.elapsed();
            drop(store);
            took
        })
        .collect();
    times.sort_unstable();
    let late = times[OPENED * 99 / 100 - 1];
    println!(
        "resident memory grew by {grown} bytes, {} for each chunk; opening took {:?} (median), \
         {late:?} (99th percentile), {:?} (longest)",
        grown / CHUNKS,
        times[OPENED / 2],
        times[OPENED - 1]
    );
    assert!(grown <= 50_000_000, "{grown}");
    assert!(late <= Duration::from_secs(2), "{late:?}");
}

/// `redb` panics about a file that is shorter than it says, and the cache could not be replaced.
#[test]
fn the_records_open_after_a_power_failure_while_their_file_grows() {
    const BATCHES: u64 = 8;
    const BATCH_CHUNKS: u64 = 4_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(RECORDS_FILE);
    let records = CacheRecords::open(&path).unwrap();
    let before = fs::metadata(&path).unwrap().len();
    let recording = Recording::start(dir.path(), std::slice::from_ref(&path));
    for batch in 0..BATCHES {
        let chunk = |number: u64| CachedChunk {
            digest: Blake3Digest::hash(&number.to_le_bytes()),
            bytes: 1,
            used_seq: number,
            unread: false,
        };
        let first = batch * BATCH_CHUNKS;
        let chunks: Vec<_> = (first..first + BATCH_CHUNKS).map(chunk).collect();
        records.update(&[7; 32], &[], &chunks).unwrap();
    }
    assert!(
        fs::metadata(&path).unwrap().len() > before,
        "it has not grown"
    );
    let mut dice = Dice::new(4);
    for _ in 0..80 {
        let after = tempfile::tempdir().unwrap();
        let moment = dice.below(recording.moment() + 1);
        recording.fail_at(moment, &mut dice, after.path());
        let records = CacheRecords::open(&after.path().join(RECORDS_FILE)).unwrap();
        let (chunks, unreadable) = records.load(&[7; 32]).unwrap();
        // Each batch is there as a whole or not at all.
        assert_eq!(chunks.len() as u64 % BATCH_CHUNKS, 0);
        assert_eq!(unreadable.len(), 0);
    }
}
