//! What it costs to open streams to a peer through two `kleyad` processes.
//!
//! The delay between them comes from the system. On Linux, in a network namespace of its own:
//!
//! ```text
//! cargo build --release -p kleya-daemon
//! cargo test --release -p space-daemon --test daemon_e2e --no-run
//! sudo unshare --net sh -c 'ip link set lo up && tc qdisc add dev lo root netem delay 25ms \
//!     limit 100000 && KLEYAD_BIN=target/release/kleyad <test binary> stream_cost --ignored \
//!     --nocapture'
//! ```

use super::*;
use space_daemon::{bus::query_host, mesh::PeerClient, wire::ROLE_FETCH_CHUNKS};
use std::fmt::Write as _;
use tokio::time::Instant;

/// Requests that are under way at the same time, for one source and for the whole daemon.
const WORKERS: usize = 16;
const WORKERS_MAX: usize = 64;
/// Samples of each measurement.
const SAMPLES: usize = 3_200;
const CHUNK_BYTES: usize = 65_536;
const CHUNKS: usize = 64;
/// How long a request keeps its stream: a round trip, and somewhat less, so that 16 requests at
/// once can ask for more than the 320 streams a second that a round trip of 50 ms allows them.
const HOLDS_MS: [u64; 3] = [50, 45, 40];

pub(super) struct Process {
    pub(super) child: tokio::process::Child,
    pub(super) run_dir: PathBuf,
}

impl Process {
    pub(super) async fn start(dir: &Path) -> Self {
        let run_dir = dir.join("run");
        let binary = std::env::var("KLEYAD_BIN").expect("KLEYAD_BIN names the kleyad to measure");
        let child = Command::new(binary)
            .args(["serve", "--loopback-only", "--state-dir"])
            .arg(dir.join("core"))
            .arg("--run-dir")
            .arg(&run_dir)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let sockets = KleyadSockets::in_run_dir(&run_dir);
        wait_until(Duration::from_secs(20), || {
            let sockets = sockets.clone();
            async move { query_host(&sockets).await.is_ok() }
        })
        .await;
        Self { child, run_dir }
    }
}

/// Run `work` until there are `SAMPLES` durations, and describe them.
#[allow(clippy::print_stdout)] // The measurement is what this prints.
async fn measure<F, Fut>(name: &str, workers: usize, work: F)
where
    F: Fn(usize) -> Fut,
    Fut: std::future::Future<Output = Duration> + Send + 'static,
{
    let started = Instant::now();
    let mut tasks = Vec::new();
    for worker in 0..workers {
        let mut times = Vec::new();
        let count = SAMPLES / workers;
        let runs: Vec<Fut> = (0..count).map(|n| work(worker * count + n)).collect();
        tasks.push(tokio::spawn(async move {
            for run in runs {
                times.push(run.await);
            }
            times
        }));
    }
    let mut times = Vec::new();
    for task in tasks {
        times.extend(task.await.unwrap());
    }
    let rate = times.len() as u128 * 1_000_000 / started.elapsed().as_micros();
    times.sort();
    let mut line = format!("{name}, {workers} at once: {rate}/s");
    for (label, percent) in [("p50", 50), ("p95", 95), ("p99", 99), ("max", 100)] {
        let index = (times.len() - 1) * percent / 100;
        let _ = write!(line, ", {label} {:.2} ms", times[index].as_secs_f64() * 1e3);
    }
    println!("{line}");
}

async fn open(peer: &PeerClient) -> (tokio::net::UnixStream, Duration) {
    let started = Instant::now();
    let stream = peer.open(ROLE_FETCH_CHUNKS).await.unwrap();
    (stream, started.elapsed())
}

/// Dial the host behind `run_dir` over the loopback interface.
pub(super) async fn dial(reading: &RunningDaemon, run_dir: &Path) -> Arc<PeerClient> {
    let host = query_host(&KleyadSockets::in_run_dir(run_dir))
        .await
        .unwrap();
    let ports = host
        .direct_addrs
        .iter()
        .filter_map(|addr| addr.parse::<SocketAddr>().ok());
    let addrs = ports
        .map(|addr| format!("127.0.0.1:{}", addr.port()))
        .collect();
    let addrs: Vec<String> = addrs;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let dial = reading
            .daemon()
            .connect_peer(host.endpoint_id, None, addrs.clone());
        match dial.await {
            Ok(peer) => return peer,
            Err(err) => assert!(Instant::now() < deadline, "{err}"),
        }
    }
}

/// Publish distinct chunks on `serving`.
fn publish(serving: &RunningDaemon) -> Vec<Blake3Digest> {
    (0..CHUNKS)
        .map(|n| {
            let mut bytes = vec![0; CHUNK_BYTES];
            blake3::Hasher::new()
                .update(&n.to_be_bytes())
                .finalize_xof()
                .fill(&mut bytes);
            serving.daemon().publish_chunk(&bytes).unwrap()
        })
        .collect()
}

async fn measure_opens(peer: &Arc<PeerClient>) {
    for workers in [1, WORKERS] {
        let shared = Arc::clone(peer);
        measure("open alone", workers, move |_| {
            let peer = Arc::clone(&shared);
            async move { open(&peer).await.1 }
        })
        .await;
    }
    let more = [2 * WORKERS, WORKERS_MAX].map(|workers| (workers, HOLDS_MS[0]));
    for (workers, hold) in HOLDS_MS.map(|hold| (WORKERS, hold)).into_iter().chain(more) {
        let shared = Arc::clone(peer);
        let name = format!("open, then hold for {hold} ms");
        measure(&name, workers, move |_| {
            let peer = Arc::clone(&shared);
            async move {
                let (stream, took) = open(&peer).await;
                tokio::time::sleep(Duration::from_millis(hold)).await;
                drop(stream);
                took
            }
        })
        .await;
    }
}

async fn measure_fetches(peer: &Arc<PeerClient>, chunks: &[Blake3Digest]) {
    for workers in [WORKERS, WORKERS_MAX] {
        let (shared, chunks) = (Arc::clone(peer), chunks.to_vec());
        measure("fetch 64 KiB", workers, move |number| {
            let (peer, digest) = (Arc::clone(&shared), chunks[number % CHUNKS]);
            async move {
                let started = Instant::now();
                let got = peer
                    .fetch_chunks(&[digest], &Progress::default())
                    .await
                    .unwrap();
                assert_eq!(got.len(), 1);
                started.elapsed()
            }
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measures two kleyad processes named by KLEYAD_BIN, with a delay added by the system"]
async fn cost_of_opening_a_stream() {
    let dirs = [short_tmp(), short_tmp()];
    let mut hosts = [
        Process::start(dirs[0].path()).await,
        Process::start(dirs[1].path()).await,
    ];
    let auth = SpaceAuthority::new("alpha", 0x61);
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    auth.init(store.as_ref());
    let [serving, reading] = [0, 1].map(|n: usize| {
        let state_dir = dirs[n].path().join("state");
        spawn_daemon("alpha", &hosts[n].run_dir, &state_dir, Arc::clone(&store))
    });
    attach_via_ipc(&serving, &auth, None).await;
    attach_via_ipc(&reading, &auth, None).await;

    let peer = dial(&reading, &hosts[0].run_dir).await;
    let chunks = publish(&serving);
    measure_opens(&peer).await;
    measure_fetches(&peer, &chunks).await;
    reading.shutdown().await.unwrap();
    serving.shutdown().await.unwrap();
    for host in &mut hosts {
        host.child.kill().await.unwrap();
    }
}
