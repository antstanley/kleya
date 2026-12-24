//! Replay of recorded file accesses over chunk flights with an empty cache.

use super::simulated::{Chunk, Chunks, Link, Simulated};
use async_trait::async_trait;
use space_core::{
    limits::{
        CHUNK_AVG_BYTES, PREFETCH_MAX_BYTES, PREFETCH_MAX_FILES, PREFETCH_WINDOW_FILES_MAX,
        READAHEAD_CHUNKS_MAX, SINGLE_CHUNK_BYTES_MAX,
    },
    model::{Blake3Digest, ChunkSourceId, HydrationPolicy, IrohEndpointId, ReaderIdentity},
    Result,
};
use space_daemon::selection::{ChunkSource, Selection, Sources};
use space_nfs::{
    ChunkFlights, ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, FetchIntent, Unavailable,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{task::JoinSet, time::Instant};

/// Chunks that one `READ` of a large file covers.
const CHUNKS_PER_READ: usize = 4;
/// When a client repeats a call that was put off.
const CLIENT_REPEATS_AFTER: Duration = Duration::from_secs(5);
/// Cache that holds every chunk of a trace.
const CACHE_BYTES: u64 = 1 << 30;

/// One file that a task reads from start to end.
#[derive(Debug, Clone)]
struct Access {
    task: usize,
    think: Duration,
    directory: usize,
    chunks: Vec<Blake3Digest>,
}

/// What some program reads.
pub struct Trace {
    accesses: Vec<Access>,
    chunks: Chunks,
}

/// Result of one replay.
pub struct Run {
    /// Time from the request of each cold chunk to its arrival, in order of arrival.
    pub latencies: Vec<Duration>,
    /// Time from the start to the end of the last task.
    pub took: Duration,
    /// Flights that somebody waited for.
    pub foreground: u64,
    /// All flights.
    pub flights: u64,
    /// Reads that got `NFS3ERR_IO`.
    pub failed: u64,
    /// Chunks that each source has brought.
    pub hits: Vec<(ChunkSourceId, u64)>,
    /// Requests beyond the first one of a flight. No simulated source ever fails or misses.
    pub hedges: u64,
}

/// The value at or below which `percent` of `sorted` are.
pub fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    assert_ne!(sorted.len(), 0);
    sorted[(sorted.len() * percent).div_ceil(100).max(1) - 1]
}

impl Trace {
    fn new(accesses: Vec<Access>, chunks: HashMap<Blake3Digest, Chunk>) -> Self {
        let chunks = Arc::new(chunks);
        Self { accesses, chunks }
    }

    /// Read lines of the form `task think_us directory size`.
    pub fn parse(text: &str) -> Self {
        let mut chunks = HashMap::new();
        let accesses = text.lines().map(|line| {
            let fields = line.split(' ').map(|field| field.parse::<usize>().unwrap());
            let fields: [usize; 4] = fields.collect::<Vec<_>>().try_into().unwrap();
            let [task, think, directory, size] = fields;
            Access {
                task,
                think: Duration::from_micros(think as u64),
                directory,
                chunks: file(size, &mut chunks),
            }
        });
        let accesses = accesses.collect();
        Self::new(accesses, chunks)
    }

    /// One task that reads one file of `size` bytes.
    pub fn sequential(size: usize) -> Self {
        let mut chunks = HashMap::new();
        let access = Access {
            task: 0,
            think: Duration::ZERO,
            directory: 0,
            chunks: file(size, &mut chunks),
        };
        Self::new(vec![access], chunks)
    }

    /// `tasks` that together read `files` of 64 KiB, each in a directory of its own. Each task
    /// waits for `think` before every file.
    pub fn independent(tasks: usize, files: usize, think: Duration) -> Self {
        let mut chunks = HashMap::new();
        let access = |directory| Access {
            task: directory % tasks,
            think,
            directory,
            chunks: file(SINGLE_CHUNK_BYTES_MAX, &mut chunks),
        };
        let accesses = (0..files).map(access).collect();
        Self::new(accesses, chunks)
    }
}

impl Trace {
    /// The same trace with chunks that really have their sizes, and these chunks.
    pub fn whole(mut self) -> (Self, HashMap<Blake3Digest, Vec<u8>>) {
        let whole = |chunk: &Chunk| {
            let mut bytes = vec![0; chunk.size];
            let mut content = blake3::Hasher::new_derive_key("whole-chunk");
            content.update(&chunk.content());
            content.finalize_xof().fill(&mut bytes);
            (Blake3Digest::hash(&bytes), bytes)
        };
        let whole: HashMap<_, _> = self.chunks.iter().map(|(at, c)| (*at, whole(c))).collect();
        for access in &mut self.accesses {
            for digest in &mut access.chunks {
                *digest = whole[digest].0;
            }
        }
        let chunks = self.chunks.iter().map(|(at, chunk)| (whole[at].0, *chunk));
        self.chunks = Arc::new(chunks.collect());
        (self, whole.into_values().collect())
    }
}

/// Add the chunks of a new file of `size` bytes to `chunks`.
fn file(size: usize, chunks: &mut HashMap<Blake3Digest, Chunk>) -> Vec<Blake3Digest> {
    let starts = (0..size).step_by(CHUNK_AVG_BYTES);
    let new = starts.map(|start| {
        let chunk = Chunk {
            number: chunks.len(),
            size: (size - start).min(CHUNK_AVG_BYTES),
        };
        let digest = Blake3Digest::hash(&chunk.content());
        chunks.insert(digest, chunk);
        digest
    });
    new.collect()
}

/// [`ChunkHydrator`] over simulated sources, as `MeshHydrator` is one over real ones.
pub struct Hydrator {
    selection: Selection,
    sources: Sources,
    fetches: AtomicU64,
}

impl Hydrator {
    /// Choose among `sources` without rules.
    pub fn new(sources: Sources) -> Self {
        let nobody = ReaderIdentity {
            endpoint: IrohEndpointId::from_bytes([0; 32]),
            site: None,
        };
        let selection = Selection::new(HydrationPolicy::default(), nobody);
        Self {
            selection,
            sources,
            fetches: AtomicU64::new(0),
        }
    }
}

#[async_trait]
impl ChunkHydrator for Hydrator {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>> {
        self.fetches.fetch_add(1, Ordering::Relaxed);
        self.selection.fetch(&self.sources, digest, intent).await
    }
}

/// How far the small files of a directory were fetched.
#[derive(Default)]
struct Walk {
    fetched: usize,
    /// Files in the last batch.
    batch: usize,
    /// Reads since then.
    reads: usize,
}

impl Walk {
    /// The next batch of `files`, once half as many were read as the last one has.
    fn next(&mut self, files: &[(Blake3Digest, usize)]) -> Vec<Blake3Digest> {
        self.reads += 1;
        if self.reads < self.batch.div_ceil(2) {
            return Vec::new();
        }
        let window = (self.batch * 2).clamp(PREFETCH_MAX_FILES, PREFETCH_WINDOW_FILES_MAX);
        let mut bytes = 0;
        let next = files[self.fetched..].iter().take(window);
        let next = next.take_while(|(_, size)| {
            bytes += size;
            bytes <= PREFETCH_MAX_BYTES
        });
        let next: Vec<_> = next.map(|(digest, _)| *digest).collect();
        (self.batch, self.reads) = (next.len(), 0);
        self.fetched += next.len();
        next
    }
}

/// What the tasks of one replay share.
struct Mount {
    store: Arc<EncryptedLocalStore>,
    flights: ChunkFlights,
    /// The chunks of the small files in each directory.
    siblings: BTreeMap<usize, Vec<(Blake3Digest, usize)>>,
    walks: Mutex<HashMap<usize, Walk>>,
    latencies: Mutex<Vec<Duration>>,
    failed: AtomicU64,
}

impl Mount {
    /// Read one chunk, and note how long that has taken if it was cold.
    async fn read(&self, digest: &Blake3Digest) {
        let started = Instant::now();
        loop {
            match self.flights.read(digest).await {
                Ok(chunk) => {
                    if chunk.cold {
                        self.latencies.lock().unwrap().push(started.elapsed());
                    }
                    return;
                }
                // Linux asks again after 5 seconds, and so does whoever gets an error here.
                Err(Unavailable::NotYet) => {}
                Err(reason) => {
                    self.failed.fetch_add(1, Ordering::Relaxed);
                    println!("failed after {:?}: {reason:?}", started.elapsed());
                }
            }
            tokio::time::sleep(CLIENT_REPEATS_AFTER).await;
        }
    }

    /// Fetch more files of `directory` with a read of `chunk` in it. The first one has to be cold.
    fn go_on(&self, directory: usize, chunk: &Blake3Digest) {
        let cold = !self.store.has_cached_chunk(chunk);
        let mut walks = self.walks.lock().unwrap();
        if cold || walks.contains_key(&directory) {
            let walk = walks.entry(directory).or_default();
            let next = walk.next(&self.siblings[&directory]);
            if cold {
                self.flights.prefetch_behind(chunk, &next);
            } else {
                self.flights.prefetch(&next);
            }
        }
    }

    async fn access(self: &Arc<Self>, access: &Access) {
        tokio::time::sleep(access.think).await;
        if let [chunk] = access.chunks[..] {
            self.go_on(access.directory, &chunk);
        }
        for (index, read) in access.chunks.chunks(CHUNKS_PER_READ).enumerate() {
            let next = access.chunks.iter().skip((index + 1) * CHUNKS_PER_READ);
            let mut waiting = JoinSet::new();
            for digest in read {
                let (mount, digest) = (Arc::clone(self), *digest);
                waiting.spawn(async move { mount.read(&digest).await });
            }
            tokio::task::yield_now().await;
            let ahead: Vec<_> = next.take(READAHEAD_CHUNKS_MAX).copied().collect();
            self.flights.prefetch(&ahead);
            waiting.join_all().await;
        }
    }
}

/// The chunks that belong to files of one chunk in each directory, with their sizes.
fn siblings(trace: &Trace) -> BTreeMap<usize, Vec<(Blake3Digest, usize)>> {
    let mut siblings: BTreeMap<usize, Vec<_>> = BTreeMap::new();
    for access in &trace.accesses {
        let chunks = siblings.entry(access.directory).or_default();
        if let [chunk] = access.chunks[..] {
            chunks.push((chunk, trace.chunks[&chunk].size));
        }
    }
    siblings
}

/// Replay `trace` over sources behind `links`. The same `seed` gives the same result.
pub fn replay(trace: &Trace, links: &[(ChunkSourceId, Link)], seed: u64) -> Run {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build();
    runtime.unwrap().block_on(async {
        let numbered = links.iter().zip(1_u64..);
        let sources = numbered.map(|((id, link), number)| {
            let chunks = Arc::clone(&trace.chunks);
            let seed = (seed << 8 | number).wrapping_mul(0x5851_f42d_4c95_7f2d);
            (*id, Arc::new(Simulated::new(*link, chunks, seed)))
        });
        let simulated: Vec<(ChunkSourceId, Arc<Simulated>)> = sources.collect();
        let sources = simulated.iter();
        let sources = sources.map(|(id, at)| (*id, Arc::clone(at) as Arc<dyn ChunkSource>));
        let mut run = replay_over(trace, sources.collect()).await;
        let asked = simulated.iter();
        let asked = asked.map(|(_, source)| source.asked.load(Ordering::Relaxed));
        run.hedges = asked.sum::<u64>() - run.flights;
        run
    })
}

/// Replay `trace` over any sources. Their hedges are not counted.
pub async fn replay_over(trace: &Trace, sources: Sources) -> Run {
    let hydrator = Arc::new(Hydrator::new(sources));
    let dir = tempfile::tempdir().unwrap();
    let store = EncryptedLocalStore::open(dir.path(), [7; 32], CACHE_BYTES).unwrap();
    let store = Arc::new(store);
    let shared = Arc::clone(&hydrator) as Arc<dyn ChunkHydrator>;
    let mount = Arc::new(Mount {
        flights: ChunkFlights::new(Arc::clone(&store), shared, ColdReadPolicy::default()),
        store,
        siblings: siblings(trace),
        walks: Mutex::default(),
        latencies: Mutex::default(),
        failed: AtomicU64::new(0),
    });
    let started = Instant::now();
    run_tasks(&mount, trace).await;
    let took = started.elapsed();
    let (_, sources, _) = hydrator.selection.status(&hydrator.sources);
    let latencies = std::mem::take(&mut *mount.latencies.lock().unwrap());
    Run {
        foreground: latencies.len() as u64,
        latencies,
        took,
        failed: mount.failed.load(Ordering::Relaxed),
        flights: hydrator.fetches.load(Ordering::Relaxed),
        hedges: 0,
        hits: sources.iter().map(|at| (at.source, at.hits)).collect(),
    }
}

/// Run every task of `trace` to its end, all at the same time.
async fn run_tasks(mount: &Arc<Mount>, trace: &Trace) {
    let mut tasks: BTreeMap<usize, Vec<Access>> = BTreeMap::new();
    for access in &trace.accesses {
        tasks.entry(access.task).or_default().push(access.clone());
    }
    let mut running = JoinSet::new();
    for accesses in tasks.into_values() {
        let mount = Arc::clone(mount);
        running.spawn(async move {
            for access in accesses {
                mount.access(&access).await;
            }
        });
    }
    running.join_all().await;
}
