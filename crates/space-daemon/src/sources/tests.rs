//! S3 as a source of chunks: discovery runs, misses, failures and packlets that are gone.

use super::*;
use crate::{
    limits::{ATTEMPT_TIMEOUT, FETCH_TIMEOUT, PACKLET_LIST_TIMEOUT},
    packlets::lock,
    selection::failure,
};
use space_core::{
    crypto::s3_keys,
    fakes::InMemoryObjectStore,
    limits::{PACKLET_DISCOVERY_CONCURRENCY, PACKLET_DISCOVERY_INTERVAL_MS},
    model::{HydrationRule, HydrationStrategy, KeyId},
    packlet::PackletBuilder,
    ports::{Conditional, ObjectData, ObjectMeta, PutCondition, StoredRecord, SystemClock},
    SpaceError,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
use tokio::time::{sleep, Instant};

const SECOND: Duration = Duration::from_secs(1);
const INTERVAL: Duration = Duration::from_millis(PACKLET_DISCOVERY_INTERVAL_MS);

/// What happens to the next range request for one key.
#[derive(Debug, Clone, Copy)]
enum Script {
    Wait(Duration),
    Fail,
}

/// Store that makes a listing at once and delivers it late, and whose range requests can be
/// scripted.
struct Scripted {
    inner: InMemoryObjectStore,
    /// Delays of the next listings. Later ones have none.
    listing_delays: Mutex<VecDeque<Duration>>,
    /// When each listing was asked for.
    listings: Mutex<Vec<Instant>>,
    ranges: Mutex<BTreeMap<String, VecDeque<Script>>>,
    range_delay: Duration,
    reading: AtomicUsize,
    reading_max: AtomicUsize,
    range_requests: AtomicUsize,
}

impl Scripted {
    fn new(listing_delays: &[Duration]) -> Arc<Self> {
        Self::with_range_delay(listing_delays, Duration::ZERO)
    }

    fn with_range_delay(listing_delays: &[Duration], range_delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: InMemoryObjectStore::new(Arc::new(SystemClock)),
            listing_delays: Mutex::new(listing_delays.iter().copied().collect()),
            listings: Mutex::default(),
            ranges: Mutex::default(),
            range_delay,
            reading: AtomicUsize::new(0),
            reading_max: AtomicUsize::new(0),
            range_requests: AtomicUsize::new(0),
        })
    }

    fn script(&self, packlet: &Blake3Digest, script: &[Script]) {
        let key = s3_keys::packlet(packlet);
        lock(&self.ranges).insert(key, script.iter().copied().collect());
    }

    fn listings(&self) -> usize {
        lock(&self.listings).len()
    }

    /// Store `chunks` in one packlet and return its digest.
    async fn put_packlet(&self, keys: &SpaceDomainKeys, chunks: &[&[u8]]) -> Blake3Digest {
        let mut builder = PackletBuilder::new();
        for chunk in chunks {
            let digest = Blake3Digest::hash(chunk);
            builder.push_chunk(digest, chunk.to_vec()).unwrap();
        }
        let packlet = builder.finish(keys).unwrap();
        let key = s3_keys::packlet(&packlet.packlet_blake3);
        let any = PutCondition::Unconditional;
        self.inner.put(&key, packlet.bytes, any).await.unwrap();
        packlet.packlet_blake3
    }

    async fn delete_packlet(&self, packlet: &Blake3Digest) {
        let key = s3_keys::packlet(packlet);
        self.inner.delete(&key).await.unwrap();
    }
}

#[async_trait]
impl ObjectStore for Scripted {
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
        self.range_requests.fetch_add(1, Ordering::SeqCst);
        let now = self.reading.fetch_add(1, Ordering::SeqCst) + 1;
        self.reading_max.fetch_max(now, Ordering::SeqCst);
        sleep(self.range_delay).await;
        let next = lock(&self.ranges)
            .get_mut(key)
            .and_then(VecDeque::pop_front);
        if let Some(Script::Wait(delay)) = next {
            sleep(delay).await;
        }
        self.reading.fetch_sub(1, Ordering::SeqCst);
        if matches!(next, Some(Script::Fail)) {
            return Err(failure("scripted failure"));
        }
        self.inner.get_range(key, start, end).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.inner.put(key, body, condition).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        lock(&self.listings).push(Instant::now());
        let listed = self.inner.list(prefix).await;
        let delay = lock(&self.listing_delays).pop_front();
        sleep(delay.unwrap_or_default()).await;
        listed
    }
}

fn keys(key_id: KeyId) -> SpaceDomainKeys {
    SpaceDomainKeys::derive_from_master(&[2; 32], key_id)
}

fn source(store: &Arc<Scripted>) -> Arc<S3Source> {
    let access = S3Access {
        store: Arc::clone(store) as Arc<dyn ObjectStore>,
        keys: Arc::new(keys(KeyId::FIRST)),
    };
    Arc::new(S3Source::new(access, Arc::new(PackletIndex::new())))
}

/// The sources of a Space without peers.
pub(super) fn hydrator(dir: &std::path::Path) -> MeshHydrator {
    let mesh = Mesh::new(
        crate::bus::KleyadSockets::in_run_dir(dir),
        space_core::model::SpaceName::new("alpha").unwrap(),
        dir.join("alpha.sock"),
        Arc::new(crate::content::ContentStore::new()),
        Arc::new(SystemClock),
    );
    MeshHydrator::new(mesh.unwrap(), Arc::new(PackletIndex::new()))
}

/// A flushed file gives up its extents only if this host can read them again.
#[tokio::test(start_paused = true)]
async fn a_host_that_must_not_read_from_the_bucket_cannot_find_a_chunk_there() {
    let dir = tempfile::tempdir().unwrap();
    let hydrator = hydrator(dir.path());
    let chunk = Blake3Digest::hash(b"flushed");
    assert!(!hydrator.can_find(&chunk));
    let store = Scripted::new(&[]);
    store.put_packlet(&keys(KeyId::FIRST), &[b"flushed"]).await;
    hydrator.set_s3(Some(S3Access {
        store: Arc::clone(&store) as Arc<dyn ObjectStore>,
        keys: Arc::new(keys(KeyId::FIRST)),
    }));
    sleep(SECOND).await;
    assert!(hydrator.can_find(&chunk));
    let reader = |site: &str| ReaderIdentity {
        endpoint: IrohEndpointId::from_bytes([0; 32]),
        site: Some(site.parse().unwrap()),
    };
    let policy = HydrationPolicy {
        local_site: None,
        rules: vec![HydrationRule {
            reader: "office".parse().unwrap(),
            source: "s3".parse().unwrap(),
            strategy: HydrationStrategy::Never,
            max_concurrency: None,
        }],
    };
    hydrator.configure(policy.clone(), reader("office"));
    assert!(!hydrator.can_find(&chunk));
    hydrator.configure(policy, reader("home"));
    assert!(hydrator.can_find(&chunk));
}

/// What a flight that begins now gets from `s3`, which is its only source.
async fn fetch(s3: &Arc<S3Source>, chunk: &[u8]) -> Result<Option<Vec<u8>>> {
    let nobody = ReaderIdentity {
        endpoint: IrohEndpointId::from_bytes([0; 32]),
        site: None,
    };
    let selection = Selection::new(HydrationPolicy::default(), nobody);
    let source = StoreForFlight {
        s3: Arc::clone(s3),
        mark: s3.discovery.mark(),
    };
    let mut sources = Sources::new();
    sources.insert(ChunkSourceId::S3, Arc::new(source));
    let intent = FetchIntent::foreground();
    selection
        .fetch(&sources, &Blake3Digest::hash(chunk), &intent)
        .await
}

#[tokio::test(start_paused = true)]
async fn a_chunk_stored_after_the_listing_is_found_by_the_next_run() {
    let keys = keys(KeyId::FIRST);
    let store = Scripted::new(&[2 * SECOND]);
    store.put_packlet(&keys, &[b"early"]).await;
    let s3 = source(&store);
    sleep(SECOND).await;
    // The first listing is made, and has not arrived.
    assert_eq!(store.listings(), 1);
    store.put_packlet(&keys, &[b"late"]).await;
    assert_eq!(fetch(&s3, b"late").await.unwrap().unwrap(), b"late");
    assert_eq!(store.listings(), 2);
    // An indexed chunk needs no listing, and a missing one needs a run that begins after it.
    assert_eq!(fetch(&s3, b"early").await.unwrap().unwrap(), b"early");
    assert_eq!(store.listings(), 2);
    assert_eq!(fetch(&s3, b"stored nowhere").await.unwrap(), None);
    assert_eq!(store.listings(), 3);
}

#[tokio::test(start_paused = true)]
async fn flights_that_miss_together_share_a_run_and_runs_keep_their_distance() {
    let store = Scripted::new(&[]);
    let s3 = source(&store);
    sleep(SECOND / 2).await;
    for round in 2..5 {
        let misses = (0..64_u8).map(|n| -> crate::packlets::Reader<'_> {
            let s3 = &s3;
            Box::pin(async move {
                assert_eq!(fetch(s3, &[n; 40]).await?, None);
                Ok(())
            })
        });
        crate::packlets::all_done(misses.collect()).await.unwrap();
        assert_eq!(store.listings(), round);
    }
    let begun = lock(&store.listings).clone();
    for pair in begun.windows(2) {
        assert!(pair[1] - pair[0] >= INTERVAL, "{begun:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn headers_are_read_side_by_side_up_to_the_limit() {
    for (packlets, side_by_side) in [
        (
            PACKLET_DISCOVERY_CONCURRENCY - 1,
            PACKLET_DISCOVERY_CONCURRENCY - 1,
        ),
        (PACKLET_DISCOVERY_CONCURRENCY, PACKLET_DISCOVERY_CONCURRENCY),
        (
            PACKLET_DISCOVERY_CONCURRENCY + 1,
            PACKLET_DISCOVERY_CONCURRENCY,
        ),
    ] {
        let store = Scripted::with_range_delay(&[], SECOND / 10);
        for number in 0..packlets {
            let chunk = number.to_be_bytes();
            store.put_packlet(&keys(KeyId::FIRST), &[&chunk]).await;
        }
        let s3 = source(&store);
        assert_eq!(fetch(&s3, b"stored nowhere").await.unwrap(), None);
        assert_eq!(store.reading_max.load(Ordering::SeqCst), side_by_side);
        assert_eq!(s3.index.len(), packlets);
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_request_fails_the_flight_and_the_next_run_reads_only_the_rest() {
    let store = Scripted::new(&[]);
    let mut packlets = Vec::new();
    for chunk in [&b"one"[..], b"two", b"three"] {
        packlets.push(store.put_packlet(&keys(KeyId::FIRST), &[chunk]).await);
    }
    // Late enough that the other headers have been read.
    store.script(&packlets[2], &[Script::Wait(SECOND), Script::Fail]);
    let s3 = source(&store);
    let failed = fetch(&s3, b"three").await.unwrap_err();
    assert!(failed.to_string().contains("scripted failure"), "{failed}");
    assert_eq!(s3.index.len(), 2);
    let before = store.range_requests.load(Ordering::SeqCst);
    assert_eq!(fetch(&s3, b"three").await.unwrap().unwrap(), b"three");
    // Prefix, header and chunk.
    assert_eq!(store.range_requests.load(Ordering::SeqCst), before + 3);
}

/// Such as one that a lifecycle rule has moved to an archive.
#[tokio::test(start_paused = true)]
async fn a_packlet_that_can_never_be_read_does_not_hide_the_others() {
    let store = Scripted::new(&[]);
    let count = 2 * PACKLET_DISCOVERY_CONCURRENCY;
    let mut packlets = BTreeMap::new();
    for number in 0..count {
        let chunk = number.to_be_bytes();
        let packlet = store.put_packlet(&keys(KeyId::FIRST), &[&chunk]).await;
        packlets.insert(packlet, chunk);
    }
    // It is listed first.
    let (unreadable, hidden) = packlets.pop_first().unwrap();
    store.script(&unreadable, &[Script::Fail; 8]);
    let s3 = source(&store);
    for chunk in packlets.values() {
        assert_eq!(fetch(&s3, chunk).await.unwrap().unwrap(), chunk);
    }
    assert_eq!(s3.index.len(), count - 1);
    let open = fetch(&s3, &hidden).await.unwrap_err();
    assert!(open.to_string().contains("scripted failure"), "{open}");
}

#[tokio::test(start_paused = true)]
async fn a_slow_run_fails_the_flight_in_time_and_the_chunk_may_still_be_found() {
    let store = Scripted::new(&[SECOND]);
    let packlet = store.put_packlet(&keys(KeyId::FIRST), &[b"slow"]).await;
    store.script(&packlet, &[Script::Wait(2 * ATTEMPT_TIMEOUT)]);
    let s3 = source(&store);
    let digest = Blake3Digest::hash(b"slow");
    sleep(SECOND / 2).await;
    // Nothing is known yet about what is stored.
    assert!(!s3.discovery.may_still_find(&digest));
    let started = Instant::now();
    let late = fetch(&s3, b"slow").await.unwrap_err();
    assert!(late.to_string().contains("took too long"), "{late}");
    assert_eq!(started.elapsed(), ATTEMPT_TIMEOUT);
    assert!(s3.discovery.may_still_find(&digest));
    sleep(2 * ATTEMPT_TIMEOUT).await;
    assert!(!s3.discovery.may_still_find(&digest));
    assert_eq!(fetch(&s3, b"slow").await.unwrap().unwrap(), b"slow");
}

#[tokio::test(start_paused = true)]
async fn a_request_that_never_ends_ends_the_run() {
    let store = Scripted::new(&[2 * PACKLET_LIST_TIMEOUT]);
    let packlet = store.put_packlet(&keys(KeyId::FIRST), &[b"stuck"]).await;
    store.script(&packlet, &[Script::Wait(2 * FETCH_TIMEOUT)]);
    let s3 = source(&store);
    let digest = Blake3Digest::hash(b"stuck");
    for limit in [PACKLET_LIST_TIMEOUT, FETCH_TIMEOUT] {
        let started = Instant::now();
        let mark = s3.discovery.mark();
        let failed = s3.discovery.locate(&digest, mark).await.unwrap_err();
        assert!(failed.to_string().contains("took too long"), "{failed}");
        assert!(started.elapsed() <= limit + INTERVAL);
        assert!(started.elapsed() >= limit);
    }
    assert_eq!(fetch(&s3, b"stuck").await.unwrap().unwrap(), b"stuck");
}

#[tokio::test(start_paused = true)]
async fn damaged_packlets_are_skipped_and_an_unknown_generation_is_not_a_miss() {
    let store = Scripted::new(&[]);
    store.put_packlet(&keys(KeyId::FIRST), &[b"good"]).await;
    let key = s3_keys::packlet(&Blake3Digest::hash(b"no packlet"));
    let any = PutCondition::Unconditional;
    store.put(&key, vec![7; 900], any.clone()).await.unwrap();
    store.put("packlets/other", vec![7], any).await.unwrap();
    let s3 = source(&store);
    assert_eq!(fetch(&s3, b"good").await.unwrap().unwrap(), b"good");
    assert_eq!(fetch(&s3, b"stored nowhere").await.unwrap(), None);

    let newer = KeyId::from_bytes([9; 16]);
    store.put_packlet(&keys(newer), &[b"newer"]).await;
    let unknown = fetch(&s3, b"newer").await.unwrap_err();
    assert!(matches!(unknown, SpaceError::UnknownKeyId { key_id } if key_id == newer));
    assert_eq!(fetch(&s3, b"good").await.unwrap().unwrap(), b"good");
}

#[tokio::test(start_paused = true)]
async fn a_chunk_survives_the_loss_of_one_of_two_packlets_that_hold_it() {
    let keys = keys(KeyId::FIRST);
    let store = Scripted::new(&[]);
    let first = store.put_packlet(&keys, &[b"shared", b"first"]).await;
    let s3 = source(&store);
    assert!(fetch(&s3, b"first").await.unwrap().is_some());
    let second = store.put_packlet(&keys, &[b"shared", b"second"]).await;
    // The index points to the packlet that was read last.
    assert!(fetch(&s3, b"second").await.unwrap().is_some());

    store.delete_packlet(&second).await;
    assert_eq!(fetch(&s3, b"shared").await.unwrap().unwrap(), b"shared");
    // Everything that only the lost packlet held is forgotten.
    assert_eq!(s3.index.len(), 2);
    store.delete_packlet(&first).await;
    assert_eq!(fetch(&s3, b"shared").await.unwrap(), None);
    assert!(s3.index.is_empty());
}

#[tokio::test(start_paused = true)]
async fn s3_has_located_a_chunk_once_its_packlet_is_indexed() {
    let store = Scripted::new(&[SECOND]);
    store.put_packlet(&keys(KeyId::FIRST), &[b"stored"]).await;
    let s3 = source(&store);
    let source = StoreForFlight {
        s3: Arc::clone(&s3),
        mark: s3.discovery.mark(),
    };
    let stored = Blake3Digest::hash(b"stored");
    assert!(!source.knows(&stored));
    assert!(fetch(&s3, b"stored").await.unwrap().is_some());
    assert!(source.knows(&stored));
    assert!(!source.knows(&Blake3Digest::hash(b"stored nowhere")));
}

/// A flush gives no content up as long as this holds.
#[tokio::test(start_paused = true)]
async fn a_chunk_may_still_be_found_while_headers_are_read() {
    let store = Scripted::new(&[]);
    let keys = Arc::new(keys(KeyId::FIRST));
    let packlet = store.put_packlet(&keys, &[b"stored"]).await;
    store.script(&packlet, &[Script::Wait(2 * SECOND)]);
    let dir = tempfile::tempdir().unwrap();
    let hydrator = hydrator(dir.path());
    let nowhere = Blake3Digest::hash(b"stored nowhere");
    assert!(!hydrator.may_still_find(&nowhere));
    hydrator.set_s3(Some(S3Access { store, keys }));
    sleep(SECOND).await;
    assert!(hydrator.may_still_find(&nowhere));
    sleep(2 * SECOND).await;
    assert!(!hydrator.may_still_find(&nowhere));
}

/// As after a garbage collection.
#[tokio::test(start_paused = true)]
async fn one_run_forgets_every_packlet_that_is_gone() {
    let keys = keys(KeyId::FIRST);
    let store = Scripted::new(&[]);
    let mut gone = Vec::new();
    for number in 0..5_u8 {
        gone.push(store.put_packlet(&keys, &[&[number; 40]]).await);
    }
    store.put_packlet(&keys, &[b"kept"]).await;
    let s3 = source(&store);
    assert!(fetch(&s3, b"kept").await.unwrap().is_some());
    assert_eq!((s3.index.len(), store.listings()), (6, 1));
    for packlet in &gone {
        store.delete_packlet(packlet).await;
    }
    assert_eq!(fetch(&s3, &[0; 40]).await.unwrap(), None);
    assert_eq!((s3.index.len(), store.listings()), (1, 2));
}

#[tokio::test(start_paused = true)]
async fn a_read_that_starts_again_does_not_make_another_miss_its_chunk() {
    let keys = keys(KeyId::FIRST);
    let store = Scripted::new(&[Duration::ZERO, 2 * SECOND]);
    let gone = store.put_packlet(&keys, &[b"gone"]).await;
    let s3 = source(&store);
    assert!(fetch(&s3, b"gone").await.unwrap().is_some());
    store.delete_packlet(&gone).await;

    // The other read is of a chunk that is stored after the listing was made, and before it
    // arrives. The header of the packlet beside it takes long.
    let discovers = async {
        sleep(INTERVAL + SECOND).await;
        assert_eq!(store.listings(), 2);
        store.put_packlet(&keys, &[b"new"]).await;
        let beside = store.put_packlet(&keys, &[b"beside"]).await;
        store.script(&beside, &[Script::Wait(4 * SECOND)]);
        assert_eq!(fetch(&s3, b"new").await.unwrap().unwrap(), b"new");
        // A packlet that a flush indexes while a listing is under way stays indexed, too.
        s3.discovery
            .locate(&Blake3Digest::hash(b"beside"), s3.discovery.mark())
            .await
    };
    let (missing, beside) = tokio::join!(fetch(&s3, b"gone"), discovers);
    assert_eq!(missing.unwrap(), None);
    assert!(beside.unwrap());
    assert_eq!(s3.index.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_packlet_indexed_by_a_flush_during_a_listing_stays_indexed() {
    let keys = keys(KeyId::FIRST);
    let store = Scripted::new(&[Duration::ZERO, SECOND]);
    let gone = store.put_packlet(&keys, &[b"gone"]).await;
    let s3 = source(&store);
    assert!(fetch(&s3, b"gone").await.unwrap().is_some());
    store.delete_packlet(&gone).await;
    let flush = async {
        sleep(INTERVAL + SECOND / 2).await;
        assert_eq!(store.listings(), 2);
        let flushed = store.put_packlet(&keys, &[b"flushed"]).await;
        let indexed = s3.index.index_packlet(store.as_ref(), &keys, &flushed);
        assert_eq!(indexed.await.unwrap(), 1);
    };
    let (missing, ()) = tokio::join!(fetch(&s3, b"gone"), flush);
    assert_eq!(missing.unwrap(), None);
    assert!(s3.index.contains(&Blake3Digest::hash(b"flushed")));
    assert!(!s3.index.contains(&Blake3Digest::hash(b"gone")));
}

#[tokio::test(start_paused = true)]
async fn discovery_keeps_neither_the_store_nor_the_keys_once_its_source_is_gone() {
    // The task waits for a listing, or for somebody who wants a run.
    for listing_takes in [10 * SECOND, Duration::ZERO] {
        let store = Scripted::new(&[listing_takes]);
        let keys = Arc::new(keys(KeyId::FIRST));
        let access = S3Access {
            store: Arc::clone(&store) as Arc<dyn ObjectStore>,
            keys: Arc::clone(&keys),
        };
        let s3 = S3Source::new(access, Arc::new(PackletIndex::new()));
        sleep(SECOND).await;
        assert_eq!(store.listings(), 1);
        drop(s3);
        sleep(SECOND).await;
        assert_eq!(
            (Arc::strong_count(&store), Arc::strong_count(&keys)),
            (1, 1)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn taking_the_access_away_ends_every_wait_and_indexes_nothing_more() {
    let store = Scripted::new(&[]);
    let packlet = store.put_packlet(&keys(KeyId::FIRST), &[b"late"]).await;
    store.script(&packlet, &[Script::Wait(3 * SECOND)]);
    let s3 = source(&store);
    let stop = async {
        sleep(SECOND).await;
        s3.discovery.stop();
    };
    let started = Instant::now();
    let (ended, ()) = tokio::join!(fetch(&s3, b"late"), stop);
    assert!(ended.unwrap_err().to_string().contains("taken away"));
    assert_eq!(started.elapsed(), SECOND);
    sleep(10 * SECOND).await;
    assert!(s3.index.is_empty());
    assert!(!s3.discovery.may_still_find(&Blake3Digest::hash(b"late")));
}

#[tokio::test]
async fn without_store_access_a_chunk_does_not_count_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let (digest, intent) = (Blake3Digest::hash(b"chunk"), FetchIntent::foreground());
    let fetched = hydrator(dir.path()).fetch_chunk(&digest, &intent).await;
    let err = fetched.unwrap_err();
    assert!(!crate::packlets::is_unusable(&err), "{err}");
}
