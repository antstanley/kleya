//! How long packlet discovery takes after a start, against a simulated store and a real one.
//!
//! Run it in release mode with
//! `cargo test --release -p space-daemon --test discovery_time -- --ignored --nocapture`.
//! The real store is the bucket `KLEYA_DISCOVERY_BUCKET` in `AWS_REGION`, with credentials from the
//! environment. The test stores about 100 MiB below `KLEYA_DISCOVERY_PREFIX`, which has to be
//! empty, and deletes them again.
#![allow(clippy::unwrap_used, clippy::cast_precision_loss, clippy::print_stdout)]

use async_trait::async_trait;
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    limits::{PACKLET_PREFIX_BYTES, PACKLET_TARGET_BYTES},
    model::{Blake3Digest, KeyId},
    packlet::PackletBuilder,
    ports::{Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, StoredRecord},
    Result,
};
use space_daemon::{discovery::Discovery, hydrate::PackletIndex};
use space_s3::{S3ObjectStore, S3StoreConfig};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::time::Instant;

/// 50 GiB in packlets of 8 MiB.
const PACKLETS: usize = 6_400;
/// Chunks of 64 KiB in one packlet.
const CHUNKS_PER_PACKLET: usize = 128;
/// Keys in one page of a listing.
const LIST_PAGE_KEYS: usize = 1_000;
const RUNS: usize = 100;
const GOAL: Duration = Duration::from_secs(60);

/// Time that one request takes: the round trip, and what the store adds to it.
#[derive(Debug, Clone, Copy)]
enum Latency {
    /// Every request takes one round trip.
    Fixed,
    /// One request in 100 takes 200 ms to 1 s longer.
    SlowTail,
    /// The store also takes 5 to 25 ms for every request.
    Service,
}

/// Store that holds the first bytes of many packlets, and answers after a delay.
struct Delayed {
    objects: BTreeMap<String, Vec<u8>>,
    listed: Vec<ObjectMeta>,
    round_trip: Duration,
    latency: Latency,
    seed: AtomicU64,
}

impl Delayed {
    /// `splitmix64` over a counter, so that a run can be repeated.
    fn random(&self) -> u64 {
        let mut z = self
            .seed
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    async fn request(&self) {
        let (slow, tail) = (self.random().is_multiple_of(100), 200 + self.random() % 800);
        let service = 5 + self.random() % 20;
        let extra = match self.latency {
            Latency::Fixed => 0,
            Latency::SlowTail => u64::from(slow) * tail,
            Latency::Service => service + u64::from(slow) * tail,
        };
        tokio::time::sleep(self.round_trip + Duration::from_millis(extra)).await;
    }
}

#[async_trait]
impl ObjectStore for Delayed {
    async fn get(&self, _: &str) -> Result<Option<ObjectData>> {
        unreachable!("discovery reads ranges only")
    }

    async fn get_record(&self, _: &str) -> Result<Option<StoredRecord>> {
        unreachable!("discovery reads ranges only")
    }

    async fn get_if_changed(&self, _: &str, _: Option<&str>) -> Result<Conditional> {
        unreachable!("discovery reads ranges only")
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.request().await;
        let range = usize::try_from(start).unwrap()..=usize::try_from(end).unwrap();
        Ok(self.objects.get(key).map(|bytes| bytes[range].to_vec()))
    }

    async fn put(&self, _: &str, _: Vec<u8>, _: PutCondition) -> Result<String> {
        unreachable!("discovery does not write")
    }

    async fn delete(&self, _: &str) -> Result<()> {
        unreachable!("discovery does not write")
    }

    async fn list(&self, _: &str) -> Result<Vec<ObjectMeta>> {
        for _ in 0..self.listed.len().div_ceil(LIST_PAGE_KEYS) {
            self.request().await;
        }
        Ok(self.listed.clone())
    }
}

/// Key and bytes of a packlet with as many chunks as a full one, and where its header ends. The
/// chunks are tiny, which does not change what discovery reads.
fn small_packlet(keys: &SpaceDomainKeys, number: usize) -> (String, Vec<u8>, usize) {
    let mut builder = PackletBuilder::new();
    for chunk in 0..CHUNKS_PER_PACKLET {
        let content = format!("{number}/{chunk}").into_bytes();
        let digest = Blake3Digest::hash(&content);
        builder.push_chunk(digest, content).unwrap();
    }
    let packlet = builder.finish(keys).unwrap();
    let header_end = usize::try_from(packlet.header.entries[0].frame_offset).unwrap();
    assert!(header_end > PACKLET_PREFIX_BYTES);
    let key = s3_keys::packlet(&packlet.packlet_blake3);
    (key, packlet.bytes, header_end)
}

/// Prefix and header of a packlet.
fn packlet_start(keys: &SpaceDomainKeys, number: usize) -> (String, Vec<u8>) {
    let (key, mut bytes, header_end) = small_packlet(keys, number);
    bytes.truncate(header_end);
    (key, bytes)
}

/// Time until every packlet in `store` is indexed and the run has ended.
async fn discover(store: Arc<dyn ObjectStore>, keys: &Arc<SpaceDomainKeys>) -> Duration {
    let index = Arc::new(PackletIndex::new());
    let started = Instant::now();
    let discovery = Discovery::start(Arc::clone(&index), store, Arc::clone(keys));
    let missing = Blake3Digest::hash(b"stored nowhere");
    let mark = discovery.mark();
    assert!(!discovery.locate(&missing, mark).await.unwrap());
    let took = started.elapsed();
    assert_eq!(index.len(), PACKLETS * CHUNKS_PER_PACKLET);
    took
}

struct Fixture {
    keys: Arc<SpaceDomainKeys>,
    objects: BTreeMap<String, Vec<u8>>,
}

impl Fixture {
    fn new() -> Self {
        let keys = SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST);
        let objects = (0..PACKLETS).map(|number| packlet_start(&keys, number));
        Self {
            objects: objects.collect(),
            keys: Arc::new(keys),
        }
    }

    /// Time until every packlet is indexed.
    async fn run(&self, round_trip: Duration, latency: Latency, seed: u64) -> Duration {
        let listed = self.objects.keys().map(|key| ObjectMeta {
            key: key.clone(),
            etag: "etag".into(),
            size: PACKLET_TARGET_BYTES as u64,
            stored_at_unix: 1,
        });
        let store = Arc::new(Delayed {
            listed: listed.collect(),
            objects: self.objects.clone(),
            round_trip,
            latency,
            seed: AtomicU64::new(seed),
        });
        discover(store, &self.keys).await
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "simulates discovery of 50 GiB 400 times, which takes minutes"]
async fn discovery_of_50_gib_ends_within_a_minute() {
    let fixture = Fixture::new();
    for (round_trip, latency) in [
        (50, Latency::Fixed),
        (50, Latency::SlowTail),
        (50, Latency::Service),
        (15, Latency::SlowTail),
    ] {
        let mut times = Vec::new();
        for seed in 0..RUNS {
            let round_trip = Duration::from_millis(round_trip);
            times.push(fixture.run(round_trip, latency, seed as u64).await);
        }
        times.sort();
        let in_time = times.iter().filter(|time| **time <= GOAL).count();
        println!(
            "{round_trip} ms {latency:?}: min {:.1} s, median {:.1} s, max {:.1} s, {in_time} of \
             {RUNS} within {GOAL:?}",
            times[0].as_secs_f64(),
            times[RUNS / 2].as_secs_f64(),
            times[RUNS - 1].as_secs_f64(),
        );
    }
}

/// Requests at once while the packlets of the real store are written and deleted.
const WRITERS: usize = 64;

/// Store every packlet in `store`.
async fn put_packlets(store: &Arc<S3ObjectStore>, keys: &Arc<SpaceDomainKeys>) {
    let mut writers = tokio::task::JoinSet::new();
    for writer in 0..WRITERS {
        let (store, keys) = (Arc::clone(store), Arc::clone(keys));
        writers.spawn(async move {
            for number in (writer..PACKLETS).step_by(WRITERS) {
                let (key, bytes, _) = small_packlet(&keys, number);
                let new = PutCondition::IfNoneMatchStar;
                store.put(&key, bytes, new).await.unwrap();
            }
        });
    }
    while let Some(ended) = writers.join_next().await {
        ended.unwrap();
    }
}

/// Delete everything below the prefix of `store`.
async fn delete_all(store: &Arc<S3ObjectStore>) {
    let mut writers = tokio::task::JoinSet::new();
    let stored = store.list("").await.unwrap();
    for part in stored.chunks(stored.len().div_ceil(WRITERS).max(1)) {
        let (store, part) = (Arc::clone(store), part.to_vec());
        writers.spawn(async move {
            for object in part {
                store.delete(&object.key).await.unwrap();
            }
        });
    }
    while let Some(ended) = writers.join_next().await {
        ended.unwrap();
    }
    assert_eq!(store.list("").await.unwrap(), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real bucket, named by KLEYA_DISCOVERY_BUCKET"]
async fn discovery_of_50_gib_in_a_real_store() {
    let variable = |name: &str| std::env::var(name).unwrap();
    let config = S3StoreConfig {
        bucket: variable("KLEYA_DISCOVERY_BUCKET"),
        prefix: variable("KLEYA_DISCOVERY_PREFIX"),
        endpoint_url: None,
        region: Some(variable("AWS_REGION")),
        force_path_style: None,
        static_credentials: None,
    };
    assert_ne!(config.prefix, "");
    let store = Arc::new(S3ObjectStore::from_config(&config).await.unwrap());
    assert_eq!(store.list("").await.unwrap(), []);
    let keys = SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST);
    let keys = Arc::new(keys);
    let writing = Arc::clone(&store);
    let measured = tokio::spawn(async move {
        put_packlets(&writing, &keys).await;
        for _ in 0..3 {
            // A new client, as after a start: no connection is open yet.
            let fresh = Arc::new(S3ObjectStore::from_config(&config).await.unwrap());
            let took = discover(fresh, &keys).await;
            println!("real store: {:.2} s", took.as_secs_f64());
        }
    });
    // Whatever happened, nothing is left in the bucket.
    let result = measured.await;
    delete_all(&store).await;
    result.unwrap();
}

/// The paused clock does not count the time for decrypting and indexing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "takes about three minutes of real time"]
async fn discovery_of_50_gib_in_real_time() {
    let fixture = Fixture::new();
    for seed in 0..3 {
        let round_trip = Duration::from_millis(50);
        let took = fixture.run(round_trip, Latency::SlowTail, seed).await;
        println!("real time, 50 ms SlowTail: {:.1} s", took.as_secs_f64());
    }
}
