//! Selection over real sources: a peer behind two `kleyad` processes, and buckets.
//!
//! What the network adds comes from the system. On Linux, in a network namespace of its own,
//! `tc netem` on its loopback interface delays and limits the peer; `KLEYAD_BIN` names the
//! `kleyad` to measure. `REAL_BUCKETS` lists the buckets, separated by `;`, each as
//! `name bucket region endpoint access-key secret-key token`, with `-` for what does not apply.
//! The objects under the prefix `source-select/` are deleted at the end.
#![allow(clippy::print_stdout, clippy::cast_precision_loss)]

use super::{
    stream_cost::{dial, Process},
    *,
};
use async_trait::async_trait;
use replay::{percentile, replay_over, Hydrator, Run, Trace};
use space_core::{
    crypto::random_bytes,
    merkle::{build_file_entry, IndexedFile},
    model::{ChunkSourceId, InodePayload},
};
use space_daemon::{
    limits::LAST_WRITE_BACK_TIMEOUT,
    mesh::PeerClient,
    selection::{ChunkSource, Reply, Request, Sources},
    sources::PeerSource,
};
use space_nfs::{ColdReadPolicy, EncryptedLocalStore, SpaceVfs};
use space_s3::{S3ObjectStore, S3StoreConfig, StaticS3Credentials};
use std::collections::HashMap;
use tokio::time::Instant;

#[allow(dead_code)] // Another test simulates its sources with the rest of this.
#[path = "../source_selection/replay.rs"]
mod replay;
#[allow(dead_code)]
#[path = "../source_selection/simulated.rs"]
mod simulated;

const MIB: usize = 1 << 20;
const OBJECT_BYTES: usize = 8 * MIB;
/// Foreground chunks at the start that are not judged, because nothing is measured yet.
const WARM_UP: usize = 64;

type Contents = HashMap<Blake3Digest, Vec<u8>>;

/// Bucket that holds chunks in larger objects, as packlets do.
struct Bucket {
    name: String,
    store: S3ObjectStore,
    chunks: HashMap<Blake3Digest, (String, u64, u64)>,
}

impl Bucket {
    /// Connect to the bucket that `line` describes, and store `contents` there.
    async fn new(line: &str, contents: &Contents) -> Self {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [name, bucket, region, endpoint, access_key, secret_key, token] = fields[..] else {
            panic!("a bucket needs seven fields, not {}", fields.len());
        };
        let given = |field: &str| (field != "-").then(|| field.to_owned());
        let run = Blake3Digest::from_bytes(random_bytes().unwrap()).to_hex();
        let config = S3StoreConfig {
            bucket: bucket.to_owned(),
            prefix: format!("source-select/{}", &run[..12]),
            endpoint_url: given(endpoint),
            region: given(region),
            force_path_style: None,
            static_credentials: Some(StaticS3Credentials {
                access_key_id: access_key.to_owned(),
                secret_access_key: secret_key.to_owned(),
                session_token: given(token),
            }),
        };
        let store = S3ObjectStore::from_config(&config).await.unwrap();
        let (mut chunks, mut objects) = (HashMap::new(), vec![Vec::new()]);
        for (digest, bytes) in contents {
            if objects.last().unwrap().len() + bytes.len() > OBJECT_BYTES {
                objects.push(Vec::new());
            }
            let key = format!("object-{}", objects.len() - 1);
            let object = objects.last_mut().unwrap();
            let start = object.len() as u64;
            object.extend_from_slice(bytes);
            chunks.insert(*digest, (key, start, object.len() as u64 - 1));
        }
        for (number, object) in objects.into_iter().enumerate() {
            let any = PutCondition::Unconditional;
            let key = format!("object-{number}");
            store.put(&key, object, any).await.unwrap();
        }
        Self {
            name: name.to_owned(),
            store,
            chunks,
        }
    }

    async fn delete(&self) {
        for object in self.store.list("").await.unwrap() {
            self.store.delete(&object.key).await.unwrap();
        }
        assert_eq!(self.store.list("").await.unwrap().len(), 0);
    }
}

#[async_trait]
impl ChunkSource for Bucket {
    async fn ask(&self, digest: &Blake3Digest, request: &Request) -> space_core::Result<Reply> {
        let (key, start, last) = &self.chunks[digest];
        let parts = self.store.get_range_parts(key, *start, *last).await?;
        let Some(mut parts) = parts else {
            return Ok(Reply::Missing);
        };
        let mut bytes = Vec::new();
        while let Some(part) = parts.next().await? {
            request.progress().advanced();
            bytes.extend(part);
        }
        Ok(Reply::Chunk(bytes))
    }
}

/// Two hosts, of which one has every chunk, and the buckets with the same chunks.
struct World {
    hosts: [Process; 2],
    daemons: [RunningDaemon; 2],
    _dirs: [TempDir; 2],
    peer: Arc<PeerClient>,
    buckets: Vec<Arc<Bucket>>,
}

impl World {
    async fn new(contents: &Contents) -> Self {
        let dirs = [short_tmp(), short_tmp()];
        let hosts = [
            Process::start(dirs[0].path()).await,
            Process::start(dirs[1].path()).await,
        ];
        let auth = SpaceAuthority::new("alpha", 0x61);
        let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
        auth.init(store.as_ref());
        let daemons = [0, 1].map(|n: usize| {
            let options = DaemonOptions {
                follows_contributions: false,
                space_format: space_core::limits::SPACE_FORMAT,
                space: SpaceName::new("alpha").unwrap(),
                run_dir: hosts[n].run_dir.clone(),
                state_dir: dirs[n].path().join("state"),
                home_dir: None,
                cache_home: None,
                config_home: None,
                sockets: KleyadSockets::in_run_dir(&hosts[n].run_dir),
                object_store_override: Some(Arc::clone(&store) as Arc<dyn ObjectStore>),
                cache_max_bytes_override: Some(1 << 30),
                last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
                os_mounts: Arc::new(FakeMounts::default()),
                clock: Arc::new(SystemClock),
                heartbeats_on_request: false,
                flushes_in_background: false,
            };
            start(options, CancellationToken::new()).unwrap()
        });
        for daemon in &daemons {
            attach_via_ipc(daemon, &auth, None).await;
        }
        for bytes in contents.values() {
            daemons[0].daemon().publish_chunk(bytes).unwrap();
        }
        let peer = dial(&daemons[1], &hosts[0].run_dir).await;
        let mut buckets = Vec::new();
        let given = std::env::var("REAL_BUCKETS").unwrap_or_default();
        for line in given.split(';').filter(|line| !line.trim().is_empty()) {
            buckets.push(Arc::new(Bucket::new(line, contents).await));
        }
        Self {
            hosts,
            daemons,
            _dirs: dirs,
            peer,
            buckets,
        }
    }

    /// The source called `name`. `S3` is the first bucket in `names`; a second one takes the place
    /// of a peer.
    fn sources(&self, names: &[&str]) -> Sources {
        let mut sources = Sources::new();
        for name in names {
            if *name == "peer" {
                let peer = PeerSource::new(Arc::clone(&self.peer), Arc::default());
                sources.insert(ChunkSourceId::Peer(*self.peer.peer()), Arc::new(peer));
                continue;
            }
            let bucket = self.buckets.iter().find(|bucket| bucket.name == *name);
            let id = if sources.contains_key(&ChunkSourceId::S3) {
                ChunkSourceId::Peer(IrohEndpointId::from_bytes([0xee; 32]))
            } else {
                ChunkSourceId::S3
            };
            sources.insert(id, Arc::clone(bucket.unwrap()) as Arc<dyn ChunkSource>);
        }
        assert_eq!(sources.len(), names.len());
        sources
    }

    async fn end(mut self) {
        for bucket in &self.buckets {
            bucket.delete().await;
        }
        for daemon in self.daemons {
            daemon.shutdown().await.unwrap();
        }
        for host in &mut self.hosts {
            host.child.kill().await.unwrap();
        }
    }
}

fn variable(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn millis(latency: Duration) -> f64 {
    latency.as_secs_f64() * 1_000.0
}

fn judged(runs: &[Run]) -> Vec<Duration> {
    let judged = runs
        .iter()
        .flat_map(|run| &run.latencies[WARM_UP.min(run.latencies.len())..]);
    let mut judged: Vec<Duration> = judged.copied().collect();
    judged.sort_unstable();
    judged
}

/// `REAL_SOURCES` names the sources to choose from; `REAL_TRACES` lists traces with their runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measures real sources; see the top of the file"]
async fn selection_over_real_sources() {
    let names = variable("REAL_SOURCES", "peer");
    let names: Vec<&str> = names.split(',').collect();
    println!("| Sources | Trace | Chunks | p50 ms | p95 ms | p99 ms | Failed | s per run | Hits |");
    println!("|---|---|---|---|---|---|---|---|---|");
    for given in variable("REAL_TRACES", "status:8,build:3,sequential:4").split(',') {
        let (trace_name, runs) = given.split_once(':').unwrap();
        let trace = match trace_name {
            "status" => Trace::parse(include_str!("../source_selection/status.trace")),
            "build" => Trace::parse(include_str!("../source_selection/build.trace")),
            _ => Trace::sequential(64 * MIB),
        };
        let (trace, contents) = trace.whole();
        let world = World::new(&contents).await;
        let mut choices = vec![names.clone()];
        if names.len() > 1 {
            choices.extend(names.iter().map(|name| vec![*name]));
        }
        // The first run finds every cache on the way empty, so it does not count. After that no
        // choice always comes first.
        replay_over(&trace, world.sources(&choices[0])).await;
        let mut results: Vec<Vec<Run>> = choices.iter().map(|_| Vec::new()).collect();
        for run in 0..runs.parse::<usize>().unwrap() {
            for turn in 0..choices.len() {
                let choice = (run + turn) % choices.len();
                let sources = world.sources(&choices[choice]);
                results[choice].push(replay_over(&trace, sources).await);
            }
        }
        for (choice, runs) in choices.iter().zip(&results) {
            describe(&choice.join("+"), trace_name, runs);
        }
        world.end().await;
    }
}

fn describe(sources: &str, trace: &str, runs: &[Run]) {
    let judged = judged(runs);
    let [p50, p95, p99] = [50, 95, 99].map(|percent| millis(percentile(&judged, percent)));
    let took = runs.iter().map(|run| run.took.as_secs_f64()).sum::<f64>() / runs.len() as f64;
    let failed: u64 = runs.iter().map(|run| run.failed).sum();
    let mut hits = BTreeMap::new();
    for (id, count) in runs.iter().flat_map(|run| &run.hits) {
        let name = if *id == ChunkSourceId::S3 {
            "s3"
        } else {
            "peer"
        };
        *hits.entry(name).or_insert(0) += count;
    }
    println!(
        "| {sources} | {trace} | {} | {p50:.1} | {p95:.1} | {p99:.1} | {failed} | {took:.2} \
         | {hits:?} |",
        judged.len(),
    );
}

/// A file of `size` bytes that does not compress, and its chunks.
fn remote_file(number: usize, size: usize) -> (IndexedFile, usize) {
    let mut bytes = vec![0; size];
    let mut content = blake3::Hasher::new_derive_key("first-writes");
    content.update(&number.to_be_bytes());
    content.finalize_xof().fill(&mut bytes);
    let name = format!("{number}.bin");
    (build_file_entry(&name, 0o644, 1, &bytes).unwrap(), size)
}

/// First writes of one byte to files that are only at the peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measures real sources; see the top of the file"]
async fn first_writes_to_remote_files() {
    // From 8 KiB to 1 MiB, as many between each size and its double.
    let count: usize = variable("REAL_WRITES", "1000").parse().unwrap();
    let small = (0..count).map(|n| {
        let from = 8_192 << (7 * n / count);
        from + from * (7 * n % count) / count
    });
    let large = [4, 4, 4, 16, 16, 16, 64, 64, 64].map(|mib| mib * MIB);
    let files: Vec<_> = small.chain(large).enumerate().collect();
    let files: Vec<_> = files
        .into_iter()
        .map(|(n, size)| remote_file(n, size))
        .collect();
    let chunks = files.iter().flat_map(|(built, _)| built.chunks.clone());
    let world = World::new(&chunks.collect()).await;
    let dir = short_tmp();
    let store = EncryptedLocalStore::open(dir.path(), random_bytes().unwrap(), 1 << 30).unwrap();
    let hydrator = Arc::new(Hydrator::new(world.sources(&["peer"])));
    let name = SpaceName::new("alpha").unwrap();
    let policy = ColdReadPolicy::default();
    let vfs = SpaceVfs::new(name, Arc::new(store), hydrator, policy).unwrap();
    let mut small = Vec::new();
    println!("| File | s | Mbit/s |\n|---|---|---|");
    for (number, (built, size)) in files.into_iter().enumerate() {
        let refs = built.manifest.map(|(_, refs)| refs);
        let payload: InodePayload = built.entry.payload;
        let path = format!("shared/{number}.bin");
        let ino = vfs
            .seed_remote_file(&path, 0o644, size as u64, payload, refs, false)
            .unwrap();
        let started = Instant::now();
        vfs.write(ino, 0, b"x").await.unwrap();
        let took = started.elapsed();
        if size <= MIB {
            small.push(took);
        } else {
            let rate = size as f64 * 8.0 / 1e6 / took.as_secs_f64();
            println!(
                "| {} MiB | {:.2} | {rate:.1} |",
                size / MIB,
                took.as_secs_f64()
            );
        }
    }
    small.sort_unstable();
    let at = |percent| millis(percentile(&small, percent));
    println!(
        "{} files up to 1 MiB: p50 {:.0} ms, p95 {:.0} ms, p99 {:.0} ms, longest {:.0} ms",
        small.len(),
        at(50),
        at(95),
        at(99),
        at(100)
    );
    drop(vfs);
    world.end().await;
}
