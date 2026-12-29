//! A bucket behind a slow link, whose bandwidth the requests share.

use super::*;
use crate::store_time::SampledStore;
use space_core::{
    crypto::s3_keys,
    fakes::InMemoryObjectStore,
    merkle::build_file_entry,
    model::{InodePayload, KeyId, SpaceName},
    packlet::PackletBuilder,
    ports::{
        Conditional, ObjectData, ObjectMeta, PutCondition, RangeParts, StoredRecord, SystemClock,
    },
};
use space_nfs::{ColdReadPolicy, EncryptedLocalStore, Kept, SpaceVfs};
use std::{
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

const TICK: Duration = Duration::from_millis(20);
const ROUND_TRIP: Duration = Duration::from_millis(100);
const FILE_BYTES: usize = 8 * 1_024 * 1_024;

/// Store whose range requests get equal shares of the bandwidth.
struct SlowLink {
    inner: InMemoryObjectStore,
    bits_per_second: u32,
    round_trip: Duration,
    running: Arc<AtomicU32>,
}

impl SlowLink {
    /// With one packlet of `chunks` in the store.
    async fn new(keys: &SpaceDomainKeys, chunks: Vec<(Blake3Digest, Vec<u8>)>) -> Self {
        let link = Self {
            inner: InMemoryObjectStore::new(Arc::new(SystemClock)),
            bits_per_second: 1_000_000,
            round_trip: ROUND_TRIP,
            running: Arc::default(),
        };
        let mut builder = PackletBuilder::new();
        for (digest, chunk) in chunks {
            builder.push_chunk(digest, chunk).unwrap();
        }
        let packlet = builder.finish(keys).unwrap();
        let key = s3_keys::packlet(&packlet.packlet_blake3);
        let any = PutCondition::Unconditional;
        link.inner.put(&key, packlet.bytes, any).await.unwrap();
        link
    }
}

/// The rest of a range that comes over the link.
struct Trickle {
    bytes: Vec<u8>,
    bits_per_second: u32,
    running: Arc<AtomicU32>,
}

impl Drop for Trickle {
    fn drop(&mut self) {
        self.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl RangeParts for Trickle {
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.bytes.is_empty() {
            return Ok(None);
        }
        tokio::time::sleep(TICK).await;
        let ticks_per_second = 1_000 / u32::try_from(TICK.as_millis()).unwrap();
        let shares = self.running.load(Ordering::SeqCst);
        let len = (self.bits_per_second / 8 / ticks_per_second / shares).max(1);
        let len = usize::try_from(len).unwrap().min(self.bytes.len());
        let behind = self.bytes.split_off(len);
        Ok(Some(std::mem::replace(&mut self.bytes, behind)))
    }
}

#[async_trait]
impl ObjectStore for SlowLink {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.inner.get(key).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.inner.get_record(key).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.inner.get_if_changed(key, etag).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.inner.get_range(key, start, end).await
    }

    async fn get_range_parts(
        &self,
        key: &str,
        start: u64,
        end: u64,
    ) -> Result<Option<Box<dyn RangeParts>>> {
        tokio::time::sleep(self.round_trip).await;
        let whole = self.inner.get_range(key, start, end).await?;
        let parts = whole.map(|bytes| {
            self.running.fetch_add(1, Ordering::SeqCst);
            Trickle {
                bytes,
                bits_per_second: self.bits_per_second,
                running: Arc::clone(&self.running),
            }
        });
        Ok(parts.map(|parts| Box::new(parts) as Box<dyn RangeParts>))
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.inner.put(key, body, condition).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.inner.list(prefix).await
    }
}

/// Bytes that look random and are the same every time.
fn random(len: usize) -> Vec<u8> {
    let block = |number: usize| *Blake3Digest::hash(&number.to_be_bytes()).as_bytes();
    (0..len.div_ceil(32)).flat_map(block).take(len).collect()
}

/// A Space without peers over `store`, whose reads wait for as long as they may.
fn mounted(store: Arc<SlowLink>, keys: Arc<SpaceDomainKeys>) -> (SpaceVfs, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let hydrator = super::tests::hydrator(dir.path());
    // As a mounted Space does it.
    let store = Arc::new(SampledStore::new(store, Arc::default()));
    hydrator.set_s3(Some(S3Access { store, keys }));
    let local = EncryptedLocalStore::open(&dir.path().join("store"), [3; 32], 1 << 24).unwrap();
    let policy = ColdReadPolicy {
        jukebox_window: Duration::ZERO,
        ..ColdReadPolicy::default()
    };
    let name = SpaceName::new("alpha").unwrap();
    let vfs = SpaceVfs::new(name, Arc::new(local), Arc::new(hydrator), policy).unwrap();
    (vfs, dir)
}

/// All chunks at once would each take longer than an attempt may.
#[tokio::test(start_paused = true)]
async fn a_large_file_is_copied_whole_over_a_slow_link() {
    let content = random(FILE_BYTES);
    let built = build_file_entry("large.bin", 0o644, 1, &content).unwrap();
    let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST));
    let store = Arc::new(SlowLink::new(&keys, built.chunks).await);

    let (vfs, _dir) = mounted(store, keys);
    let refs = built.manifest.map(|(_, refs)| refs);
    let (size, payload) = (FILE_BYTES as u64, built.entry.payload);
    let ino = vfs
        .seed_remote_file("shared/large.bin", 0o644, size, payload, refs, false)
        .unwrap();
    let kept = vfs.store_content(ino).await.unwrap();
    assert!(matches!(kept, Kept::Here), "{kept:?}");
    let count = u32::try_from(FILE_BYTES).unwrap();
    assert!(vfs.read(ino, 0, count).await.unwrap().data == content);
}

/// Read `files` files of `size` bytes in one directory, one after another. Returns how long each
/// read has taken.
async fn read_directory(files: usize, size: usize) -> Vec<Duration> {
    let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST));
    let content = random(files * size);
    let chunks = content
        .chunks(size)
        .map(|chunk| (Blake3Digest::hash(chunk), chunk.to_vec()));
    let chunks: Vec<_> = chunks.collect();
    let store = Arc::new(SlowLink::new(&keys, chunks.clone()).await);
    let (vfs, _dir) = mounted(store, keys);
    let mut inodes = Vec::new();
    for (number, (blake3, _)) in chunks.iter().enumerate() {
        let payload = InodePayload::SingleChunk { blake3: *blake3 };
        let path = format!("shared/many/{number:05}");
        let seeded = vfs.seed_remote_file(&path, 0o644, size as u64, payload, None, false);
        inodes.push(seeded.unwrap());
    }
    // The packlet is found.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut times = Vec::new();
    for (ino, (_, chunk)) in inodes.into_iter().zip(chunks) {
        let began = tokio::time::Instant::now();
        let read = vfs.read(ino, 0, u32::try_from(size).unwrap()).await;
        assert!(read.unwrap().data == chunk);
        times.push(began.elapsed());
    }
    times
}

/// Neither what comes along with its request nor other requests for prefetch hold up a read.
#[tokio::test(start_paused = true)]
async fn the_first_read_in_a_directory_is_as_fast_as_without_prefetch() {
    for size in [2_000, 20_000, 60_000] {
        let alone = read_directory(1, size).await[0];
        let first = read_directory(40, size).await[0];
        assert!(first <= alone + TICK, "{size}: {first:?}, alone {alone:?}");
    }
}

/// A chunk that is behind many others in a request is asked for by itself.
#[tokio::test(start_paused = true)]
async fn a_read_does_not_wait_long_for_chunks_before_its_own() {
    let times = read_directory(300, 2_000).await;
    let slowest = times.iter().max().unwrap();
    // A whole request takes longer than half a second, and many share the link.
    assert!(*slowest < Duration::from_secs(1), "{slowest:?}");
    let total: Duration = times.iter().sum();
    assert!(total < 300 * ROUND_TRIP / 2, "{total:?}");
}
