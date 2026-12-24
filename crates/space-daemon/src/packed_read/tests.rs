//! Several chunks from one range of a packlet, through the flights that wait for them.

use super::*;
use crate::{limits::ATTEMPT_TIMEOUT, sources::MeshHydrator};
use async_trait::async_trait;
use space_core::{
    fakes::InMemoryObjectStore,
    limits::{CHUNK_MAX_BYTES, HYDRATION_SOURCE_CONCURRENCY_DEFAULT},
    model::{ChunkSourceId, KeyId},
    packlet::PackletBuilder,
    ports::{
        Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, StoredRecord, SystemClock,
    },
};
use space_nfs::{ChunkFlights, ChunkHydrator, ColdReadPolicy, EncryptedLocalStore};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
use tokio::{sync::Semaphore, time::sleep};

const CHUNKS: usize = 10;
const CHUNK_BYTES: usize = 2_000;
const MOMENT: Duration = Duration::from_millis(5);

/// Store that sends ranges byte by byte, as many as the test lets through.
struct Gate {
    inner: InMemoryObjectStore,
    let_through: Arc<Semaphore>,
    /// The ranges that were asked for, with their first and last bytes.
    ranges: Mutex<Vec<(u64, u64)>>,
    open: Arc<AtomicUsize>,
    /// Bytes after which a reply ends.
    reply_bytes_max: AtomicUsize,
}

struct GatedRange {
    bytes: Vec<u8>,
    let_through: Arc<Semaphore>,
    open: Arc<AtomicUsize>,
}

impl Drop for GatedRange {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl RangeParts for GatedRange {
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.bytes.is_empty() {
            return Ok(None);
        }
        let pass = self.let_through.acquire().await.unwrap();
        let more = self
            .let_through
            .available_permits()
            .min(self.bytes.len() - 1);
        let others = self
            .let_through
            .try_acquire_many(u32::try_from(more).unwrap());
        others.unwrap().forget();
        pass.forget();
        let behind = self.bytes.split_off(more + 1);
        Ok(Some(std::mem::replace(&mut self.bytes, behind)))
    }
}

#[async_trait]
impl ObjectStore for Gate {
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
        self.ranges.lock().unwrap().push((start, end));
        let Some(mut bytes) = self.inner.get_range(key, start, end).await? else {
            return Ok(None);
        };
        bytes.truncate(self.reply_bytes_max.load(Ordering::SeqCst));
        self.open.fetch_add(1, Ordering::SeqCst);
        Ok(Some(Box::new(GatedRange {
            bytes,
            let_through: Arc::clone(&self.let_through),
            open: Arc::clone(&self.open),
        })))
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

struct Bench {
    _dir: tempfile::TempDir,
    gate: Arc<Gate>,
    cache: Arc<EncryptedLocalStore>,
    hydrator: Arc<MeshHydrator>,
    flights: ChunkFlights,
    /// The chunks, in the order in which they are stored, and where the frame of each is.
    chunks: Vec<(Blake3Digest, std::ops::Range<u64>)>,
    key: String,
}

/// Bytes that cannot be compressed.
fn content(number: usize) -> Vec<u8> {
    let mut content = vec![0; CHUNK_BYTES];
    let mut hasher = blake3::Hasher::new();
    hasher.update(&number.to_be_bytes());
    hasher.finalize_xof().fill(&mut content);
    content
}

impl Bench {
    /// With one packlet in the store, and nothing let through.
    async fn new() -> Self {
        let keys = Arc::new(SpaceDomainKeys::derive_from_master(&[2; 32], KeyId::FIRST));
        let gate = Arc::new(Gate {
            inner: InMemoryObjectStore::new(Arc::new(SystemClock)),
            let_through: Arc::new(Semaphore::new(0)),
            ranges: Mutex::default(),
            open: Arc::default(),
            reply_bytes_max: AtomicUsize::new(usize::MAX),
        });
        let mut builder = PackletBuilder::new();
        for number in 0..CHUNKS {
            let content = content(number);
            builder
                .push_chunk(Blake3Digest::hash(&content), content)
                .unwrap();
        }
        let packlet = builder.finish(&keys).unwrap();
        let key = s3_keys::packlet(&packlet.packlet_blake3);
        let any = PutCondition::Unconditional;
        gate.put(&key, packlet.bytes, any).await.unwrap();
        let entries = packlet.header.entries.iter();
        let range = |at: u64, len: u32| at..at + u64::from(len);
        let chunks = entries.map(|at| (at.chunk, range(at.frame_offset, at.frame_len)));
        let chunks = chunks.collect();

        let dir = tempfile::tempdir().unwrap();
        let hydrator = Arc::new(crate::sources::tests::hydrator(dir.path()));
        let store = Arc::clone(&gate) as Arc<dyn ObjectStore>;
        hydrator.set_s3(Some(S3Access { store, keys }));
        let cache = EncryptedLocalStore::open(&dir.path().join("store"), [3; 32], 1 << 30);
        let cache = Arc::new(cache.unwrap());
        let source = Arc::clone(&hydrator) as Arc<dyn ChunkHydrator>;
        let policy = ColdReadPolicy::default();
        let flights = ChunkFlights::new(Arc::clone(&cache), source, policy);
        // The packlet is found.
        sleep(MOMENT).await;
        Self {
            _dir: dir,
            gate,
            cache,
            hydrator,
            flights,
            chunks,
            key,
        }
    }

    fn prefetch(&self, numbers: std::ops::Range<usize>) {
        let digests = self.chunks[numbers].iter().map(|(digest, _)| *digest);
        self.flights.prefetch(&digests.collect::<Vec<_>>());
    }

    /// Let the bytes of the next `count` chunks arrive, which lie next to each other.
    async fn deliver(&self, count: usize) {
        let len = self.chunks[0].1.end - self.chunks[0].1.start;
        let bytes = usize::try_from(len).unwrap() * count;
        self.gate.let_through.add_permits(bytes);
        sleep(MOMENT).await;
    }

    /// Which chunks are in the cache.
    fn cached(&self) -> Vec<usize> {
        let is_cached = |number: &usize| {
            let digest = &self.chunks[*number].0;
            self.cache.get_cached_chunk(digest).unwrap().is_some()
        };
        (0..CHUNKS).filter(is_cached).collect()
    }

    fn requests(&self) -> usize {
        self.gate.ranges.lock().unwrap().len()
    }

    fn open(&self) -> usize {
        self.gate.open.load(Ordering::SeqCst)
    }

    /// Requests to S3 that run, and chunks that it has brought.
    async fn status(&self) -> (u64, u64) {
        let (_, sources, _) = self.hydrator.status().await;
        let s3 = sources.iter().find(|at| at.source == ChunkSourceId::S3);
        s3.map(|at| (at.inflight, at.hits)).unwrap()
    }
}

#[tokio::test(start_paused = true)]
async fn one_request_brings_chunks_that_lie_next_to_each_other_one_by_one() {
    let bench = Bench::new().await;
    bench.prefetch(0..CHUNKS);
    sleep(MOMENT).await;
    let ends = (bench.chunks[0].1.start, bench.chunks[CHUNKS - 1].1.end - 1);
    assert_eq!(*bench.gate.ranges.lock().unwrap(), [ends]);
    for arrived in 1..=CHUNKS {
        // The request has one place at S3, before and after its own chunk has arrived.
        assert_eq!(bench.status().await.0, 1);
        bench.deliver(1).await;
        assert_eq!(bench.cached(), (0..arrived).collect::<Vec<_>>());
    }
    assert_eq!(bench.requests(), 1);
    assert_eq!(bench.status().await, (0, CHUNKS as u64));
    assert!(bench.flights.is_empty());
    assert_eq!(bench.open(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_read_gets_its_chunk_before_the_others_have_arrived() {
    let bench = Bench::new().await;
    let read = bench.flights.read(&bench.chunks[0].0);
    let others = async {
        // They wait for one of the places for prefetch by then.
        bench.prefetch(1..CHUNKS);
        bench.deliver(1).await;
    };
    let (read, ()) = tokio::join!(read, others);
    assert_eq!(Blake3Digest::hash(&read.unwrap().bytes), bench.chunks[0].0);
    assert!(bench.cached().len() < CHUNKS);
    bench.deliver(2 * CHUNKS).await;
    assert_eq!(bench.cached().len(), CHUNKS);
}

#[tokio::test(start_paused = true)]
async fn a_damaged_chunk_does_not_keep_the_others_back() {
    let bench = Bench::new().await;
    let mut packlet = bench
        .gate
        .inner
        .get(&bench.key)
        .await
        .unwrap()
        .unwrap()
        .bytes;
    let damaged = usize::try_from(bench.chunks[4].1.start).unwrap();
    packlet[damaged] ^= 1;
    let any = PutCondition::Unconditional;
    bench.gate.put(&bench.key, packlet, any).await.unwrap();
    bench.prefetch(0..CHUNKS);
    bench.deliver(2 * CHUNKS).await;
    let whole: Vec<_> = (0..CHUNKS).filter(|number| *number != 4).collect();
    assert_eq!(bench.cached(), whole);
    // Its own flight asks for it, and only for it.
    let ranges = bench.gate.ranges.lock().unwrap().clone();
    let at = &bench.chunks[4].1;
    assert!(ranges[1..]
        .iter()
        .all(|range| *range == (at.start, at.end - 1)));
    assert!(ranges.len() > 1);
}

#[tokio::test(start_paused = true)]
async fn chunks_that_a_reply_leaves_out_are_asked_for_again() {
    let bench = Bench::new().await;
    let len = bench.chunks[0].1.end - bench.chunks[0].1.start;
    let short = usize::try_from(len).unwrap() * 3 + 1;
    bench.gate.reply_bytes_max.store(short, Ordering::SeqCst);
    bench.prefetch(0..CHUNKS);
    bench.deliver(3).await;
    assert_eq!(bench.cached(), [0, 1, 2]);
    bench
        .gate
        .reply_bytes_max
        .store(usize::MAX, Ordering::SeqCst);
    bench.deliver(3 * CHUNKS).await;
    assert_eq!(bench.cached().len(), CHUNKS);
    assert!(bench.requests() > 1);
}

#[tokio::test(start_paused = true)]
async fn no_request_goes_on_after_access_to_the_bucket_has_ended() {
    let bench = Bench::new().await;
    bench.prefetch(0..CHUNKS);
    bench.deliver(2).await;
    assert_eq!((bench.cached().len(), bench.open()), (2, 1));
    bench.hydrator.set_s3(None);
    sleep(MOMENT).await;
    assert_eq!(bench.open(), 0);
    assert_eq!(bench.cached().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_request_ends_when_nobody_wants_the_rest() {
    let bench = Bench::new().await;
    bench.prefetch(0..CHUNKS);
    bench.deliver(2).await;
    assert_eq!(bench.open(), 1);
    bench.flights.abort_unneeded().await;
    // It notices with the next chunk.
    bench.deliver(1).await;
    assert_eq!((bench.cached().len(), bench.open()), (2, 0));
}

#[tokio::test(start_paused = true)]
async fn a_request_that_brings_nothing_more_ends_in_time() {
    let bench = Bench::new().await;
    bench.prefetch(0..CHUNKS);
    bench.deliver(2).await;
    sleep(ATTEMPT_TIMEOUT.checked_sub(2 * MOMENT).unwrap()).await;
    assert_eq!((bench.requests(), bench.open()), (1, 1));
    sleep(2 * MOMENT).await;
    // Every chunk that has not come is asked for by itself, at the places that are left.
    let places = u64::from(HYDRATION_SOURCE_CONCURRENCY_DEFAULT / 2);
    assert_eq!(bench.status().await.0, places - 1);
    bench.deliver(2 * CHUNKS).await;
    assert_eq!(bench.cached().len(), CHUNKS);
    assert_eq!(bench.status().await, (0, CHUNKS as u64));
}

#[test]
fn a_request_to_a_peer_brings_no_more_than_the_limits() {
    let size = |sent, content| ChunkSize { sent, content };
    let load = Load::new(&size(1, CHUNK_MAX_BYTES));
    let room = PACKED_READ_BYTES_MAX - 1;
    assert!(load.with(&size(room - 1, 1)).is_some());
    assert!(load.with(&size(room, 1)).is_some());
    assert!(load.with(&size(room + 1, 1)).is_none());

    let half = PACKED_READ_CONTENT_BYTES_MAX / 2;
    let load_of_half = load.with(&size(1, half)).unwrap();
    assert!(load_of_half.with(&size(1, half - 1)).is_some());
    assert!(load_of_half.with(&size(1, half)).is_some());
    assert!(load_of_half.with(&size(1, half + 1)).is_none());

    let mut load = load;
    for _ in 0..PACKED_READ_CHUNKS_MAX {
        load = load.with(&size(1, 1)).unwrap();
    }
    assert!(load.with(&size(1, 1)).is_none());
    // A chunk that is as large as a request leaves no room.
    assert!(Load::new(&size(PACKED_READ_BYTES_MAX, 1))
        .with(&size(1, 1))
        .is_none());
}
