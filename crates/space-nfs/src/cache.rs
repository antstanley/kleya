//! Encrypted cache of chunks that can be fetched again.
//!
//! Sizes and access order are kept in memory, so a hit or an insert neither scans nor commits. A
//! thread of the cache evicts, and persists the access order. Caching is best effort: a chunk
//! that cannot be stored is an entry in the log and a count, and no error.

mod index;
mod records;
#[cfg(test)]
mod tests;

pub use self::index::ChunkOrigin;
use self::{index::CacheIndex, records::CacheRecords};
use crate::{
    crash_point,
    limits::{
        CACHE_EVICT_STEP_CHUNKS, CACHE_FILE_LOCKS, CACHE_SPACE_POLL_MS, CACHE_SPACE_SETTLE_MS,
        STORE_RECORDS_BYTES, STORE_RESERVE_BYTES,
    },
    reserve::Reserve,
    storage::{atomic_write, borrow_key, try_borrow_key, LocalKey, Room},
    volume::{out_of_space, Measure, VolumeSpace},
};
use space_core::{
    crypto::{open_local_blob, seal_local_blob},
    limits::{CACHE_LOW_WATER_PERCENT, CACHE_RECENCY_PERSIST_SECONDS},
    model::Blake3Digest,
    Result, SpaceError,
};
use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tracing::{debug, warn};

/// Directory of the cache in a store.
pub(crate) const CACHE_DIR: &str = "cache";
/// Name of the database with the records, beside the files of the chunks.
const RECORDS_FILE: &str = "index.redb";
/// Extension of the files of the chunks.
const CHUNK_EXTENSION: &str = "chk";
const PERSIST_INTERVAL: Duration = Duration::from_secs(CACHE_RECENCY_PERSIST_SECONDS);

/// Size and history of the chunk cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    /// Size of all cached chunks in bytes.
    pub used_bytes: u64,
    /// Size above which chunks are evicted, in bytes.
    pub limit_bytes: u64,
    /// Chunks evicted since the store was opened.
    pub evicted_chunks: u64,
    /// Chunks that could not be stored since the store was opened.
    pub uncached_chunks: u64,
}

/// The cache, and its thread for as long as this exists.
pub(crate) struct ChunkCache {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

struct Shared {
    dir: PathBuf,
    key: Arc<RwLock<LocalKey>>,
    limit_bytes: u64,
    measure: Measure,
    records: CacheRecords,
    /// Space for changes that have to be possible on a full volume.
    reserve: Reserve,
    /// Held while the file of a chunk and its entry in the index change together, and taken before
    /// `state`. The digest says which one.
    file_locks: [Mutex<()>; CACHE_FILE_LOCKS],
    state: Mutex<State>,
    /// Tells the thread about a change in [`State`].
    changed: Condvar,
    opened: Instant,
    next_tmp: AtomicU64,
    evicted: AtomicU64,
    uncached: AtomicU64,
    /// Whether the last chunk could not be stored, which is logged once and not for each chunk.
    failing: AtomicBool,
    #[cfg(test)]
    has_no_room_for_sync: Arc<AtomicBool>,
}

struct State {
    index: CacheIndex,
    /// Removed chunks whose records may still be there.
    gone: Vec<Blake3Digest>,
    /// `last_seq` of the index when its changes were last persisted.
    persisted_seq: u64,
    /// The cache is too large, or its volume too full.
    crowded: bool,
    stop: bool,
}

impl ChunkCache {
    /// Open the cache in `dir`, which must exist, and start its thread.
    pub(crate) fn open(
        dir: PathBuf,
        key: Arc<RwLock<LocalKey>>,
        limit_bytes: u64,
        measure: Measure,
        reserve: Reserve,
    ) -> Result<Self> {
        let shared = Shared::open(dir, key, limit_bytes, measure, reserve)?;
        Self::start(shared, PERSIST_INTERVAL)
    }

    fn start(shared: Shared, persist_interval: Duration) -> Result<Self> {
        let shared = Arc::new(shared);
        let working = Arc::clone(&shared);
        let thread = std::thread::Builder::new().name("space-cache".into());
        let thread = thread.spawn(move || working.work(persist_interval))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.shared.dir
    }

    /// The content of a chunk, whose use is noted. A damaged chunk is removed.
    pub(crate) fn get(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        self.shared.get(digest)
    }

    pub(crate) fn contains(&self, digest: &Blake3Digest) -> bool {
        self.shared.state().index.contains(digest)
    }

    /// Whether a chunk was prefetched and has not been used since.
    #[cfg(test)]
    pub(crate) fn is_unread(&self, digest: &Blake3Digest) -> bool {
        let chunks = self.shared.state().index.changed_since(0);
        let chunk = chunks.iter().find(|chunk| chunk.digest == *digest);
        chunk.is_some_and(|chunk| chunk.unread)
    }

    /// Store a chunk if possible. Fails only if the content is wrong or the store is locked.
    pub(crate) fn put(
        &self,
        digest: &Blake3Digest,
        plaintext: &[u8],
        origin: ChunkOrigin,
    ) -> Result<()> {
        self.shared.put(digest, plaintext, origin)
    }

    /// Evict up to `bytes`, and return how many were evicted.
    pub(crate) fn evict(&self, bytes: u64) -> u64 {
        self.shared.evict(bytes)
    }

    /// See to it that a file can grow by `bytes`, or fail with `StorageFull`.
    pub(crate) fn make_room(&self, bytes: u64) -> Result<()> {
        self.shared.make_room(bytes)
    }

    /// Space that is missing before a file can grow by `bytes`, if nothing is evicted.
    pub(crate) fn missing_space(&self, bytes: u64) -> u64 {
        let needed = self.shared.space_to_grow(bytes);
        needed.saturating_sub(self.shared.available_bytes())
    }

    /// See to it that the database can be written, or fail with `StorageFull`.
    pub(crate) fn make_room_for_records(&self, room: Room) -> Result<()> {
        self.shared.make_room_for_records(room)
    }

    /// Makes room for syncing the database, or fails with `StorageFull`. It gives up the space
    /// that is kept for that only if it is told that somebody waits.
    pub(crate) fn makes_room_for_sync(&self) -> Box<dyn Fn(bool) -> Result<()> + Send + Sync> {
        let shared = Arc::clone(&self.shared);
        Box::new(move |is_awaited| {
            #[cfg(test)]
            if shared.has_no_room_for_sync.load(Ordering::SeqCst) {
                return Err(out_of_space());
            }
            shared.free_space(STORE_RECORDS_BYTES, is_awaited)
        })
    }

    /// While this is set, no sync finds any room, as when another program fills the volume.
    #[cfg(test)]
    pub(crate) fn has_no_room_for_sync(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.has_no_room_for_sync)
    }

    pub(crate) fn space_for_files(&self) -> Result<VolumeSpace> {
        self.shared.space_for_files()
    }

    /// Whether the last chunk could not be stored.
    pub(crate) fn is_failing(&self) -> bool {
        self.shared.failing.load(Ordering::Relaxed)
    }

    /// Stop caching, and delete every chunk and the reserved space.
    pub(crate) fn close(&self) -> Result<()> {
        self.shared.close()
    }

    pub(crate) fn stats(&self) -> CacheStats {
        CacheStats {
            used_bytes: self.shared.state().index.bytes(),
            limit_bytes: self.shared.limit_bytes,
            evicted_chunks: self.shared.evicted.load(Ordering::Relaxed),
            uncached_chunks: self.shared.uncached.load(Ordering::Relaxed),
        }
    }
}

impl Drop for ChunkCache {
    fn drop(&mut self) {
        self.shared.state().stop = true;
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Shared {
    fn open(
        dir: PathBuf,
        key: Arc<RwLock<LocalKey>>,
        limit_bytes: u64,
        measure: Measure,
        reserve: Reserve,
    ) -> Result<Self> {
        assert!(limit_bytes > 0);
        let path = dir.join(RECORDS_FILE);
        let held = Arc::clone(&key);
        let k_local = borrow_key(&held)?;
        let load = || {
            let records = CacheRecords::open(&path)?;
            let loaded = records.load(&k_local.bytes)?;
            Ok::<_, SpaceError>((records, loaded))
        };
        let (records, (chunks, mut gone)) = load().or_else(|err| {
            warn!(error = %err, "starting with an empty chunk cache, as its records are damaged");
            match fs::remove_file(&path) {
                Err(err) if err.kind() != ErrorKind::NotFound => Err(err.into()),
                _ => load(),
            }
        })?;
        let mut files = chunk_files(&dir)?;
        let mut index = CacheIndex::with_capacity(chunks.len());
        for chunk in chunks {
            if files.remove(&file_id(&k_local, &chunk.digest)) {
                index.restore(chunk, 0);
            } else {
                gone.push(chunk.digest);
            }
        }
        for id in files {
            let _ = fs::remove_file(chunk_path(&dir, &id));
        }
        Ok(Self {
            dir,
            key,
            limit_bytes,
            measure,
            records,
            reserve,
            file_locks: [const { Mutex::new(()) }; CACHE_FILE_LOCKS],
            state: Mutex::new(State {
                persisted_seq: index.last_seq(),
                index,
                gone,
                crowded: true,
                stop: false,
            }),
            changed: Condvar::new(),
            opened: Instant::now(),
            next_tmp: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
            uncached: AtomicU64::new(0),
            failing: AtomicBool::new(false),
            #[cfg(test)]
            has_no_room_for_sync: Arc::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn key(&self) -> Result<RwLockReadGuard<'_, LocalKey>> {
        borrow_key(&self.key)
    }

    fn lock_file(&self, digest: &Blake3Digest) -> MutexGuard<'_, ()> {
        let lock = &self.file_locks[usize::from(digest.as_bytes()[0]) % CACHE_FILE_LOCKS];
        lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Seconds since the cache was opened.
    fn now(&self) -> u32 {
        u32::try_from(self.opened.elapsed().as_secs()).unwrap_or(u32::MAX)
    }

    fn get(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        let key = self.key()?;
        if !self.state().index.contains(digest) {
            return Ok(None);
        }
        let path = chunk_path(&self.dir, &file_id(&key, digest));
        if let Ok(plain) = read_chunk(&key, &path, digest) {
            self.state().index.touch(digest);
            return Ok(Some(plain));
        }
        // It may have been evicted meanwhile, and even stored again. Now neither can happen.
        let _file = self.lock_file(digest);
        if !self.state().index.contains(digest) {
            return Ok(None);
        }
        let read = read_chunk(&key, &path, digest);
        let mut state = self.state();
        match read {
            Ok(plain) => {
                state.index.touch(digest);
                Ok(Some(plain))
            }
            Err(err) => {
                warn!(%digest, error = %err, "removed a damaged chunk from the cache");
                state.index.remove(digest);
                state.gone.push(*digest);
                let _ = fs::remove_file(&path);
                Ok(None)
            }
        }
    }

    fn put(&self, digest: &Blake3Digest, plaintext: &[u8], origin: ChunkOrigin) -> Result<()> {
        verify(digest, plaintext)?;
        let key = self.key()?;
        if self.note_present(digest, origin) {
            return Ok(());
        }
        let sealed = seal_local_blob(&key.bytes, &aad(digest), plaintext)?;
        let path = chunk_path(&self.dir, &file_id(&key, digest));
        let _file = self.lock_file(digest);
        // Somebody else may have fetched it at the same time.
        if self.note_present(digest, origin) {
            return Ok(());
        }
        match self.store(&path, &sealed) {
            Ok(space) => self.note_stored(digest, sealed.len(), origin, space),
            Err(err) => self.note_uncached(digest, &err),
        }
        Ok(())
    }

    /// Whether a chunk is there already. If so, its use is noted.
    fn note_present(&self, digest: &Blake3Digest, origin: ChunkOrigin) -> bool {
        let index = &mut self.state().index;
        let is_present = index.contains(digest);
        if is_present && origin == ChunkOrigin::Read {
            index.touch(digest);
        }
        is_present
    }

    /// Free space that the cache leaves on a volume of this size.
    fn space_to_leave(&self, space: &VolumeSpace) -> u64 {
        space
            .cache_reserve()
            .saturating_add(self.reserve.missing_bytes())
    }

    /// Write the file of a chunk unless that takes space which the cache has to leave free.
    ///
    /// Returns the space on the volume before that, if it is known.
    fn store(&self, path: &Path, sealed: &[u8]) -> Result<Option<VolumeSpace>> {
        let space = (self.measure)().ok();
        if let Some(space) = space {
            let evictable = self.state().index.bytes();
            let needed = self
                .space_to_leave(&space)
                .saturating_add(sealed.len() as u64);
            if space.available_bytes.saturating_add(evictable) < needed {
                return Err(out_of_space());
            }
        }
        let tmp_id = self.next_tmp.fetch_add(1, Ordering::Relaxed);
        atomic_write(path, sealed, tmp_id)?;
        Ok(space)
    }

    fn note_stored(
        &self,
        digest: &Blake3Digest,
        bytes: usize,
        origin: ChunkOrigin,
        space: Option<VolumeSpace>,
    ) {
        self.failing.store(false, Ordering::Relaxed);
        let now = self.now();
        let bytes = u32::try_from(bytes).unwrap_or(u32::MAX);
        let is_short = space.is_some_and(|space| {
            space.available_bytes.saturating_sub(u64::from(bytes)) < self.space_to_leave(&space)
        });
        let mut state = self.state();
        state.index.insert(*digest, bytes, origin, now);
        if is_short || state.index.bytes() > self.limit_bytes {
            state.crowded = true;
            self.changed.notify_all();
        }
    }

    fn note_uncached(&self, digest: &Blake3Digest, err: &SpaceError) {
        self.uncached.fetch_add(1, Ordering::Relaxed);
        if self.failing.swap(true, Ordering::Relaxed) {
            debug!(%digest, error = %err, "a chunk was not cached");
        } else {
            warn!(%digest, error = %err, "chunks are not cached until this is over");
        }
        self.state().crowded = true;
        self.changed.notify_all();
    }

    /// The key must be gone, so that nothing is stored any more.
    fn close(&self) -> Result<()> {
        assert!(self.key().is_err());
        let index = CacheIndex::with_capacity(0);
        {
            let mut state = self.state();
            state.stop = true;
            state.index = index;
            state.gone.clear();
        }
        self.changed.notify_all();
        // The thread writes it no more: it looks at `stop` before each part of the file.
        self.reserve.release();
        self.records.clear()?;
        for id in chunk_files(&self.dir)? {
            fs::remove_file(chunk_path(&self.dir, &id))?;
            crash_point();
        }
        Ok(())
    }

    /// Free bytes that the owner may use, or `u64::MAX` if they are unknown.
    fn available_bytes(&self) -> u64 {
        (self.measure)().map_or(u64::MAX, |space| space.available_bytes)
    }

    /// Space that has to be free before a file can grow by `bytes`.
    fn space_to_grow(&self, bytes: u64) -> u64 {
        STORE_RESERVE_BYTES
            .saturating_add(self.reserve.missing_bytes())
            .saturating_add(bytes)
    }

    fn make_room(&self, bytes: u64) -> Result<()> {
        let needed = self.space_to_grow(bytes);
        let missing = needed.saturating_sub(self.available_bytes());
        // Some volumes report the space of a removed file as free only later.
        if missing == 0 || self.evict(missing) >= missing || self.available_bytes() >= needed {
            return Ok(());
        }
        Err(out_of_space())
    }

    fn make_room_for_records(&self, room: Room) -> Result<()> {
        match room {
            Room::Free => {
                let needed = STORE_RECORDS_BYTES.saturating_add(self.reserve.missing_bytes());
                self.free_space(needed, false)
            }
            Room::Reserve => self.free_space(STORE_RECORDS_BYTES, true),
        }
    }

    /// See to it that `needed` bytes are free, if need be by giving up the reserved space.
    fn free_space(&self, needed: u64, may_take_reserve: bool) -> Result<()> {
        let available = self.available_bytes();
        if available >= needed {
            return Ok(());
        }
        let mut freed = self.evict(needed - available);
        if self.has_room(needed, freed >= needed - available) {
            return Ok(());
        }
        if may_take_reserve {
            freed = freed.saturating_add(self.reserve.release());
            if self.has_room(needed, freed >= needed - available) {
                return Ok(());
            }
        }
        Err(out_of_space())
    }

    /// Whether `needed` bytes are free, or become so soon if enough files `were_removed`. Some
    /// volumes report the space of a removed file as free only later.
    fn has_room(&self, needed: u64, were_removed: bool) -> bool {
        let limit = Duration::from_millis(CACHE_SPACE_SETTLE_MS);
        let started = Instant::now();
        loop {
            if self.available_bytes() >= needed {
                return true;
            }
            if !were_removed || started.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(CACHE_SPACE_POLL_MS));
        }
    }

    /// Keep space for changes that have to be possible on a full volume, if there is enough now.
    fn restore_reserve(&self) {
        let has_room = |bytes| {
            // Not if the size of the volume is unknown.
            (self.measure)().is_ok_and(|space| space.available_bytes >= bytes + STORE_RECORDS_BYTES)
        };
        // Closing the store does not wait until the file is complete.
        self.reserve.restore(has_room, || self.state().stop);
    }

    /// Space of the volume as files in the Space can use it: the cache counts as free, and what
    /// is kept for records as used.
    fn space_for_files(&self) -> Result<VolumeSpace> {
        let mut space = (self.measure)()?;
        let (bytes, files) = {
            let state = self.state();
            (state.index.bytes(), state.index.len() as u64)
        };
        let add = |free: u64, more: u64, total: u64| free.saturating_add(more).min(total);
        space.free_bytes = add(space.free_bytes, bytes, space.total_bytes);
        space.available_bytes = add(space.available_bytes, bytes, space.total_bytes)
            .saturating_sub(STORE_RESERVE_BYTES + self.reserve.missing_bytes());
        space.free_files = add(space.free_files, files, space.total_files);
        space.available_files = add(space.available_files, files, space.total_files);
        Ok(space)
    }

    /// Evict chunks until they add up to `bytes`, and return how many bytes they had.
    fn evict(&self, bytes: u64) -> u64 {
        let mut freed = 0;
        while freed < bytes {
            // While the store is locked, nothing tells which file belongs to a chunk. The caller
            // may hold the key already, so this must not wait behind someone who locks it.
            let Some(key) = try_borrow_key(&self.key) else {
                break;
            };
            let mut victims = Vec::with_capacity(CACHE_EVICT_STEP_CHUNKS);
            {
                let now = self.now();
                let mut state = self.state();
                while freed < bytes && victims.len() < CACHE_EVICT_STEP_CHUNKS {
                    let Some(victim) = state.index.evict(now) else {
                        break;
                    };
                    freed += u64::from(victim.bytes);
                    state.gone.push(victim.digest);
                    victims.push(victim.digest);
                }
                // Under the lock, so that the counts agree with the size of the cache.
                let count = victims.len() as u64;
                self.evicted.fetch_add(count, Ordering::Relaxed);
            }
            if victims.is_empty() {
                break;
            }
            for digest in &victims {
                let _file = self.lock_file(digest);
                // Unless it has been fetched and stored again since.
                if !self.state().index.contains(digest) {
                    let _ = fs::remove_file(chunk_path(&self.dir, &file_id(&key, digest)));
                }
            }
        }
        freed
    }

    /// Evict what is beyond the limit of the cache or in the reserve of its volume.
    ///
    /// Returns whether the volume was too full.
    fn evict_excess(&self) -> bool {
        let used = {
            let mut state = self.state();
            state.crowded = false;
            state.index.bytes()
        };
        let batch = self.limit_bytes / 100 * (100 - CACHE_LOW_WATER_PERCENT);
        let excess = if used > self.limit_bytes {
            used - self.limit_bytes + batch
        } else {
            0
        };
        let missing = (self.measure)().map_or(0, |space| {
            let reserve = self.space_to_leave(&space);
            match reserve.saturating_sub(space.available_bytes) {
                0 => 0,
                // A little more, so that the next chunk does not start this again.
                missing => missing + reserve / 100 * (100 - CACHE_LOW_WATER_PERCENT),
            }
        });
        let freed = self.evict(excess.max(missing));
        if freed > 0 {
            debug!(freed, excess, missing, "evicted chunks");
        }
        missing > 0
    }

    /// Write the changes since the last time to the records.
    fn persist(&self) {
        // Without the key there is nothing to seal with, and nothing changes either.
        let Ok(key) = self.key() else { return };
        let (seq, gone, changed) = {
            let mut state = self.state();
            let changed = state.index.changed_since(state.persisted_seq);
            let gone = std::mem::take(&mut state.gone);
            (state.index.last_seq(), gone, changed)
        };
        if gone.is_empty() && changed.is_empty() {
            return;
        }
        let written = self
            .make_room_for_records(Room::Free)
            .and_then(|()| self.records.update(&key.bytes, &gone, &changed));
        match written {
            Ok(()) => self.state().persisted_seq = seq,
            // A record without a file is found when the store is next opened, and so is a file
            // without a record.
            Err(err) => warn!(error = %err, "the records of the chunk cache were not written"),
        }
    }

    /// Wait until `condition` holds, but no longer than `limit`. Returns whether to stop.
    fn wait(&self, limit: Duration, condition: impl Fn(&State) -> bool) -> bool {
        let waited = self
            .changed
            .wait_timeout_while(self.state(), limit, |state| !condition(state));
        let (state, _) = waited.unwrap_or_else(PoisonError::into_inner);
        state.stop
    }

    /// What the thread of the cache does until the cache is closed.
    fn work(&self, persist_interval: Duration) {
        let mut persisted = Instant::now();
        loop {
            let limit = persist_interval.saturating_sub(persisted.elapsed());
            let stop = self.wait(limit, |state| state.crowded || state.stop);
            let was_full = !stop && self.evict_excess();
            if !stop {
                self.restore_reserve();
            }
            if stop || persisted.elapsed() >= persist_interval {
                self.persist();
                persisted = Instant::now();
            }
            if stop {
                return;
            }
            if was_full {
                self.wait(Duration::from_millis(CACHE_SPACE_SETTLE_MS), |state| {
                    state.stop
                });
            }
        }
    }
}

fn aad(digest: &Blake3Digest) -> Vec<u8> {
    format!("cache:chunk:{digest}").into_bytes()
}

/// Read the file of a chunk. Fails if it is missing or damaged.
fn read_chunk(key: &LocalKey, path: &Path, digest: &Blake3Digest) -> Result<Vec<u8>> {
    let plain = open_local_blob(&key.bytes, &aad(digest), &fs::read(path)?)?;
    verify(digest, &plain)?;
    Ok(plain)
}

fn verify(digest: &Blake3Digest, plaintext: &[u8]) -> Result<()> {
    let actual = Blake3Digest::hash(plaintext);
    if actual != *digest {
        return Err(SpaceError::IntegrityMismatch {
            expected: digest.to_hex(),
            actual: actual.to_hex(),
        });
    }
    Ok(())
}

/// Names the file of a chunk without telling its digest.
fn file_id(key: &LocalKey, digest: &Blake3Digest) -> blake3::Hash {
    blake3::keyed_hash(&key.bytes, digest.as_bytes())
}

fn chunk_path(dir: &Path, id: &blake3::Hash) -> PathBuf {
    dir.join(format!("{}.{CHUNK_EXTENSION}", id.to_hex()))
}

/// The chunk files in `dir`. Files that a crash left half written are removed.
fn chunk_files(dir: &Path) -> Result<HashSet<blake3::Hash>> {
    let mut found = HashSet::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.file_name().is_some_and(|name| name == RECORDS_FILE) {
            continue;
        }
        let id = path
            .extension()
            .filter(|extension| *extension == CHUNK_EXTENSION)
            .and_then(|_| path.file_stem()?.to_str())
            .and_then(|stem| blake3::Hash::from_hex(stem).ok());
        if let Some(id) = id {
            found.insert(id);
        } else if let Err(err) = fs::remove_file(&path) {
            if err.kind() != ErrorKind::NotFound {
                debug!(path = %path.display(), error = %err, "left in the cache directory");
            }
        }
    }
    Ok(found)
}
