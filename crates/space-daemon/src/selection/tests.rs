//! Flights over sources whose answers and delays the tests choose, on a paused clock.

use super::*;
use space_core::{
    limits::{
        HEDGE_DELAY_DEFAULT_MS, HYDRATION_ATTEMPT_TIMEOUT_MS, HYDRATION_ATTEMPT_TOTAL_MS,
        HYDRATION_EXPLORE_INTERVAL_UNKNOWN, HYDRATION_SAMPLES_MIN, HYDRATION_SAMPLE_TTL_SECONDS,
    },
    model::{HydrationRule, HydrationStrategy, IrohEndpointId, KeyId},
};
use space_nfs::{ChunkFlights, ChunkHydrator, ColdReadPolicy, EncryptedLocalStore};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::time::sleep;

const S3: ChunkSourceId = ChunkSourceId::S3;
const CHUNK: &[u8] = b"a chunk";

const fn peer(byte: u8) -> ChunkSourceId {
    ChunkSourceId::Peer(IrohEndpointId::from_bytes([byte; 32]))
}

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn chunk() -> Reply {
    Reply::Chunk(CHUNK.to_vec())
}

fn broken() -> SpaceError {
    failure("scripted failure")
}

/// Source with a script: after each delay it gives that answer. Then it is never heard of again.
#[derive(Default)]
struct Scripted {
    script: Mutex<VecDeque<(Duration, Result<Reply>)>>,
    /// When it is known where the chunk is, and what a search says then.
    search: Option<(Duration, bool)>,
    is_known: std::sync::atomic::AtomicBool,
    asked: AtomicUsize,
    running: AtomicUsize,
}

impl Scripted {
    fn new(script: impl IntoIterator<Item = (u64, Result<Reply>)>) -> Arc<Self> {
        let script = script.into_iter().map(|(delay, reply)| (ms(delay), reply));
        Arc::new(Self {
            script: Mutex::new(script.collect()),
            is_known: true.into(),
            ..Self::default()
        })
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }
}

/// Counts an attempt for as long as it runs.
struct Running<'a>(&'a AtomicUsize);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChunkSource for Scripted {
    async fn ask(&self, _: &Blake3Digest, _: &Request) -> Result<Reply> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.running.fetch_add(1, Ordering::SeqCst);
        let _running = Running(&self.running);
        let next = lock(&self.script).pop_front();
        match next {
            Some((delay, reply)) => {
                sleep(delay).await;
                if matches!(reply, Ok(Reply::PackletGone)) {
                    self.is_known.store(false, Ordering::SeqCst);
                }
                reply
            }
            None => std::future::pending().await,
        }
    }

    fn knows(&self, _: &Blake3Digest) -> bool {
        self.is_known.load(Ordering::SeqCst)
    }

    async fn locate(&self, _: &Blake3Digest) -> Result<bool> {
        let Some((delay, found)) = self.search else {
            return std::future::pending().await;
        };
        sleep(delay).await;
        self.is_known.store(found, Ordering::SeqCst);
        Ok(found)
    }
}

struct Bench {
    selection: Arc<Selection>,
    sources: Arc<Sources>,
}

impl Bench {
    fn new(sources: &[(ChunkSourceId, &Arc<Scripted>)]) -> Self {
        Self::with_rules(sources, &[])
    }

    fn with_rules(
        sources: &[(ChunkSourceId, &Arc<Scripted>)],
        rules: &[(ChunkSourceId, HydrationStrategy, Option<u32>)],
    ) -> Self {
        let rule = |(source, strategy, max_concurrency): &(ChunkSourceId, _, _)| HydrationRule {
            reader: "*".parse().unwrap(),
            source: source.to_string().parse().unwrap(),
            strategy: *strategy,
            max_concurrency: *max_concurrency,
        };
        let policy = HydrationPolicy {
            local_site: None,
            rules: rules.iter().map(rule).collect(),
        };
        let reader = ReaderIdentity {
            endpoint: IrohEndpointId::from_bytes([9; 32]),
            site: None,
        };
        let selection = Selection::new(policy, reader);
        let sources = sources.iter();
        let sources = sources.map(|(id, at)| (*id, Arc::clone(*at) as Arc<dyn ChunkSource>));
        Self {
            selection: Arc::new(selection),
            sources: Arc::new(sources.collect()),
        }
    }

    async fn read(&self) -> Result<Option<Vec<u8>>> {
        self.fetch(&FetchIntent::foreground()).await
    }

    async fn fetch(&self, intent: &FetchIntent) -> Result<Option<Vec<u8>>> {
        let digest = Blake3Digest::hash(CHUNK);
        self.selection.fetch(&self.sources, &digest, intent).await
    }

    fn spawn(&self, intent: &FetchIntent) -> tokio::task::JoinHandle<Result<Option<Vec<u8>>>> {
        let (selection, sources) = (Arc::clone(&self.selection), Arc::clone(&self.sources));
        let intent = intent.clone();
        tokio::spawn(async move {
            let digest = Blake3Digest::hash(CHUNK);
            selection.fetch(&sources, &digest, &intent).await
        })
    }

    fn status(&self, source: ChunkSourceId) -> HydrationSourceStatus {
        let (_, sources, _) = self.selection.status(&self.sources);
        sources.into_iter().find(|at| at.source == source).unwrap()
    }
}

#[tokio::test(start_paused = true)]
async fn a_miss_from_the_faster_source_does_not_beat_a_hit_from_the_slower_one() {
    let slow = Scripted::new([(300, Ok(chunk()))]);
    let fast = Scripted::new([(5, Ok(Reply::Missing))]);
    let bench = Bench::new(&[(peer(1), &slow), (S3, &fast)]);
    let started = Instant::now();
    assert_eq!(bench.read().await.unwrap().unwrap(), CHUNK);
    assert_eq!(started.elapsed(), ms(300));
    assert_eq!((slow.asked(), fast.asked()), (1, 1));
    let missed = bench.status(S3);
    assert_eq!((missed.misses, missed.hedge_wins), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn a_second_source_answers_for_one_that_hangs_and_the_loser_is_cancelled() {
    let stuck = Scripted::new([]);
    let quick = Scripted::new([(20, Ok(chunk()))]);
    let bench = Bench::new(&[(peer(1), &stuck), (S3, &quick)]);
    let started = Instant::now();
    assert_eq!(bench.read().await.unwrap().unwrap(), CHUNK);
    assert_eq!(started.elapsed(), ms(HEDGE_DELAY_DEFAULT_MS + 20));
    assert_eq!((stuck.asked(), stuck.running()), (1, 0));
    assert_eq!(bench.status(S3).hedge_wins, 1);
    assert_eq!(bench.status(peer(1)).inflight, 0);
}

#[tokio::test(start_paused = true)]
async fn failures_and_wrong_bytes_go_on_to_the_next_source_and_are_reported() {
    let wrong = || Reply::Chunk(b"something else".to_vec());
    let first = Scripted::new([(1, Ok(wrong())), (1, Ok(wrong()))]);
    let second = Scripted::new([(1, Err(broken()))]);
    let third = Scripted::new([(1, Ok(chunk())), (1, Ok(Reply::Missing))]);
    let bench = Bench::new(&[(peer(1), &first), (peer(2), &second), (S3, &third)]);
    assert_eq!(bench.read().await.unwrap().unwrap(), CHUNK);
    assert_eq!(bench.status(peer(1)).failures, 1);
    // One that failed may have the chunk, so it is not missing.
    let failed = bench.read().await.unwrap_err();
    assert!(failed.to_string().contains("something else"), "{failed}");
    assert_eq!((first.asked(), second.asked(), third.asked()), (2, 1, 2));
    let empty = Scripted::new([(1, Ok(Reply::Missing))]);
    assert_eq!(Bench::new(&[(S3, &empty)]).read().await.unwrap(), None);
    assert_eq!(Bench::new(&[]).read().await.unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn an_attempt_ends_after_its_time_and_the_source_slows_down() {
    let answers = |count: usize| {
        std::iter::repeat_with(chunk)
            .map(|hit| (10, Ok(hit)))
            .take(count)
    };
    let limit = HYDRATION_ATTEMPT_TIMEOUT_MS;
    for (delay, in_time) in [(limit - 1, true), (limit + 1, false)] {
        let mut script = vec![(delay, Ok(chunk()))];
        script.extend(answers(16));
        let source = Scripted::new(script);
        let bench = Bench::new(&[(S3, &source)]);
        let started = Instant::now();
        assert_eq!(bench.read().await.is_ok(), in_time, "{delay}");
        assert_eq!(started.elapsed(), ms(delay.min(limit)));
        let reads: Vec<_> = (0..16)
            .map(|_| bench.spawn(&FetchIntent::foreground()))
            .collect();
        sleep(ms(5)).await;
        assert_eq!(source.running(), if in_time { 16 } else { 8 });
        for read in reads {
            assert_eq!(read.await.unwrap().unwrap().unwrap(), CHUNK);
        }
    }
}

/// Source that sends a piece of the chunk every second.
struct Trickle {
    pieces: usize,
    running: AtomicUsize,
}

#[async_trait]
impl ChunkSource for Trickle {
    async fn ask(&self, _: &Blake3Digest, request: &Request) -> Result<Reply> {
        self.running.fetch_add(1, Ordering::SeqCst);
        let _running = Running(&self.running);
        for _ in 0..self.pieces {
            sleep(ms(1_000)).await;
            request.progress().advanced();
        }
        Ok(chunk())
    }
}

#[tokio::test(start_paused = true)]
async fn an_attempt_goes_on_while_bytes_arrive_but_not_for_ever() {
    let total = usize::try_from(HYDRATION_ATTEMPT_TOTAL_MS / 1_000).unwrap();
    for (pieces, in_time) in [(6, true), (total - 1, true), (total + 1, false)] {
        let source = Arc::new(Trickle {
            pieces,
            running: AtomicUsize::new(0),
        });
        let mut bench = Bench::new(&[]);
        let sources = [(S3, Arc::clone(&source) as Arc<dyn ChunkSource>)];
        bench.sources = Arc::new(sources.into());
        let started = Instant::now();
        assert_eq!(bench.read().await.is_ok(), in_time, "{pieces}");
        let seconds = u64::try_from(pieces.min(total)).unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(seconds));
        // The link carries too much, even if every chunk has arrived.
        let reads: Vec<_> = (0..16)
            .map(|_| bench.spawn(&FetchIntent::foreground()))
            .collect();
        sleep(ms(5)).await;
        assert_eq!(source.running.load(Ordering::SeqCst), 8);
        reads.iter().for_each(tokio::task::JoinHandle::abort);
    }
}

#[tokio::test(start_paused = true)]
async fn flights_wait_for_a_place_and_leave_the_queue_when_they_are_aborted() {
    let source = Scripted::new((0..3).map(|_| (100, Ok(chunk()))));
    let rules = [(S3, HydrationStrategy::Adaptive, Some(1))];
    let bench = Bench::with_rules(&[(S3, &source)], &rules);
    let mut reads = Vec::new();
    for _ in 0..4 {
        reads.push(bench.spawn(&FetchIntent::foreground()));
        sleep(ms(1)).await;
    }
    assert_eq!(source.running(), 1);
    // The second in the queue goes away, and does not hold up the ones behind it.
    reads.remove(1).abort();
    let started = Instant::now();
    for read in reads {
        assert_eq!(read.await.unwrap().unwrap().unwrap(), CHUNK);
        assert!(source.running() <= 1);
    }
    assert!(started.elapsed() <= ms(300));
    assert_eq!(source.asked(), 3);
}

#[tokio::test(start_paused = true)]
async fn an_aborted_flight_gives_its_place_back() {
    let source = Scripted::new([]);
    let rules = [(S3, HydrationStrategy::Adaptive, Some(1))];
    let bench = Bench::with_rules(&[(S3, &source)], &rules);
    let stuck = bench.spawn(&FetchIntent::foreground());
    sleep(ms(1)).await;
    let waiting = bench.spawn(&FetchIntent::foreground());
    sleep(ms(1)).await;
    assert_eq!(source.asked(), 1);
    lock(&source.script).push_back((ms(1), Ok(chunk())));
    stuck.abort();
    assert_eq!(waiting.await.unwrap().unwrap().unwrap(), CHUNK);
    assert_eq!(bench.status(S3).failures, 0);
}

#[tokio::test(start_paused = true)]
async fn a_prefetch_hedges_once_a_read_joins_it() {
    let stuck = Scripted::new([]);
    let quick = Scripted::new([(20, Ok(chunk()))]);
    let bench = Bench::new(&[(peer(1), &stuck), (S3, &quick)]);
    let intent = FetchIntent::prefetch();
    let started = Instant::now();
    let flight = bench.spawn(&intent);
    sleep(ms(1_000)).await;
    assert_eq!(quick.asked(), 0);
    intent.raise();
    assert_eq!(flight.await.unwrap().unwrap().unwrap(), CHUNK);
    assert_eq!(started.elapsed(), ms(1_020));
}

/// S3 that has to look for the chunk, and is asked after that.
fn searched(delay: u64, found: bool, script: Vec<(u64, Result<Reply>)>) -> Arc<Scripted> {
    let script = script.into_iter().map(|(delay, reply)| (ms(delay), reply));
    Arc::new(Scripted {
        script: Mutex::new(script.collect()),
        search: Some((ms(delay), found)),
        ..Scripted::default()
    })
}

#[tokio::test(start_paused = true)]
async fn a_search_that_takes_too_long_counts_as_failed_and_lets_a_fallback_answer() {
    let limit = HYDRATION_ATTEMPT_TIMEOUT_MS;
    for (delay, fallback_asked) in [(limit - 1, 0), (limit + 1, 1)] {
        let store = searched(delay, true, vec![(1, Ok(chunk()))]);
        let fallback = Scripted::new([(1, Ok(chunk()))]);
        let rules = [(peer(1), HydrationStrategy::Fallback, None)];
        let bench = Bench::with_rules(&[(peer(1), &fallback), (S3, &store)], &rules);
        assert_eq!(bench.read().await.unwrap().unwrap(), CHUNK);
        assert_eq!(fallback.asked(), fallback_asked, "{delay}");
        // The search is no attempt, and has no outcome.
        assert_eq!(bench.status(S3).failures, 0);
    }
    let late = searched(limit + 1, true, Vec::new());
    let failed = Bench::new(&[(S3, &late)]).read().await.unwrap_err();
    assert!(failed.to_string().contains("discovery took too long"));
}

#[tokio::test(start_paused = true)]
async fn a_chunk_whose_packlet_is_gone_is_missing_only_if_a_new_search_says_so() {
    let gone = || (1, Ok(Reply::PackletGone));
    let lost_twice = searched(1, true, vec![gone(), gone(), (1, Ok(chunk()))]);
    let bench = Bench::new(&[(S3, &lost_twice)]);
    let failed = bench.read().await.unwrap_err();
    assert!(failed.to_string().contains("are gone"), "{failed}");
    assert_eq!(lost_twice.asked(), 2);
    let moved = searched(1, true, vec![gone(), (1, Ok(chunk()))]);
    let read = Bench::new(&[(S3, &moved)]).read().await;
    assert_eq!(read.unwrap().unwrap(), CHUNK);
    let missing = searched(1, false, vec![gone()]);
    missing.is_known.store(true, Ordering::SeqCst);
    assert_eq!(Bench::new(&[(S3, &missing)]).read().await.unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn reads_that_fail_beside_an_excluded_source_are_counted() {
    let excluded = Scripted::new([(1, Ok(chunk()))]);
    let empty = Scripted::new([(1, Ok(Reply::Missing))]);
    let rules = [(peer(1), HydrationStrategy::Never, None)];
    let bench = Bench::with_rules(&[(peer(1), &excluded), (S3, &empty)], &rules);
    // The excluded one may have it, so it is not missing.
    let failed = bench.read().await.unwrap_err();
    assert!(failed.to_string().contains("rules exclude"), "{failed}");
    assert_eq!(excluded.asked(), 0);
    bench.selection.read_failed(&Blake3Digest::hash(CHUNK));
    let (site, sources, blocked) = bench.selection.status(&bench.sources);
    assert_eq!((site, sources.len(), blocked), (None, 2, 1));

    let open = Bench::new(&[(S3, &empty)]);
    open.selection.read_failed(&Blake3Digest::hash(CHUNK));
    assert_eq!(open.selection.status(&open.sources).2, 0);
}

/// What another flight or a status request sees changes with every session that opens or ends.
#[tokio::test(start_paused = true)]
async fn a_flight_asks_all_its_sources_whatever_others_see_meanwhile() {
    let slow = Scripted::new([(100, Ok(Reply::Missing))]);
    let holder = Scripted::new([(1, Ok(chunk()))]);
    let rules = [(peer(1), HydrationStrategy::Prefer, None)];
    let bench = Bench::with_rules(&[(peer(1), &slow), (peer(2), &holder)], &rules);
    let read = bench.spawn(&FetchIntent::prefetch());
    sleep(ms(50)).await;
    let (_, seen, _) = bench.selection.status(&Sources::new());
    assert_eq!(seen.len(), 0);
    assert_eq!(read.await.unwrap().unwrap().unwrap(), CHUNK);
    assert_eq!((slow.asked(), holder.asked()), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn an_excluded_source_that_leaves_meanwhile_may_still_have_had_the_chunk() {
    let excluded = Scripted::new([]);
    let empty = Scripted::new([(100, Ok(Reply::Missing))]);
    let rules = [(peer(1), HydrationStrategy::Never, None)];
    let bench = Bench::with_rules(&[(peer(1), &excluded), (S3, &empty)], &rules);
    let read = bench.spawn(&FetchIntent::foreground());
    sleep(ms(50)).await;
    let (_, seen, _) = bench.selection.status(&Sources::new());
    assert_eq!(seen.len(), 0);
    let failed = read.await.unwrap().unwrap_err();
    assert!(failed.to_string().contains("rules exclude"), "{failed}");
}

/// A flight that waits for either source, and one behind it that waits for the first only.
#[tokio::test(start_paused = true)]
async fn a_place_that_a_flight_no_longer_waits_for_goes_to_the_next_one() {
    // The order in which the flights are woken is not fixed.
    for _ in 0..32 {
        let answers = || Scripted::new([(100, Ok(chunk())), (100, Ok(chunk()))]);
        let (first, second) = (answers(), answers());
        let one = Some(1);
        let rules = [
            (peer(1), HydrationStrategy::Adaptive, one),
            (peer(2), HydrationStrategy::Adaptive, one),
        ];
        let both = Bench::with_rules(&[(peer(1), &first), (peer(2), &second)], &rules);
        let only = |id: ChunkSourceId| Bench {
            selection: Arc::clone(&both.selection),
            sources: Arc::new([(id, Arc::clone(&both.sources[&id]))].into()),
        };
        let intent = FetchIntent::foreground();
        let started = Instant::now();
        let mut reads = vec![only(peer(1)).spawn(&intent), only(peer(2)).spawn(&intent)];
        sleep(ms(1)).await;
        reads.push(both.spawn(&intent));
        sleep(ms(1)).await;
        reads.push(only(peer(2)).spawn(&intent));
        for read in reads {
            assert_eq!(read.await.unwrap().unwrap().unwrap(), CHUNK);
        }
        assert_eq!(started.elapsed(), ms(200));
    }
}

/// A flush gives up content that is damaged. It must not if the chunk may be elsewhere.
#[tokio::test(start_paused = true)]
async fn damage_is_reported_only_if_nothing_else_is_open() {
    let damaged = || {
        Err(SpaceError::Crypto {
            reason: "damaged".into(),
        })
    };
    let no_key = || {
        Err(SpaceError::UnknownKeyId {
            key_id: KeyId::FIRST,
        })
    };
    let never = 2 * HYDRATION_ATTEMPT_TIMEOUT_MS;
    for (first, second, expected) in [
        ((1, damaged()), (1, damaged()), "damaged"),
        ((1, damaged()), (1, Ok(Reply::Missing)), "damaged"),
        ((1, damaged()), (1, no_key()), "no key is known"),
        ((1, no_key()), (1, damaged()), "no key is known"),
        ((1, damaged()), (never, Ok(chunk())), "took too long"),
        ((never, Ok(chunk())), (1, damaged()), "took too long"),
    ] {
        let (first, second) = (Scripted::new([first]), Scripted::new([second]));
        let bench = Bench::new(&[(peer(1), &first), (S3, &second)]);
        let err = bench.read().await.unwrap_err();
        assert!(err.to_string().contains(expected), "{expected}: {err}");
        assert_eq!(is_unusable(&err), expected == "damaged");
        assert_eq!((first.asked(), second.asked()), (1, 1));
    }
    let (damaged, empty) = (Scripted::new([(1, damaged())]), Scripted::new([]));
    let rules = [(peer(1), HydrationStrategy::Never, None)];
    let bench = Bench::with_rules(&[(peer(1), &empty), (S3, &damaged)], &rules);
    assert!(!is_unusable(&bench.read().await.unwrap_err()));
}

/// As when a relay or a tunnel between the hosts fails, and the bucket can be reached.
#[tokio::test(start_paused = true)]
async fn peers_that_hang_together_leave_time_for_s3() {
    let hanging: Vec<_> = (1..=64).map(|_| Scripted::new([])).collect();
    let store = Scripted::new([(1, Ok(chunk())), (1, Ok(chunk()))]);
    let mut sources: Vec<_> = (1..=64).map(peer).zip(&hanging).collect();
    sources.push((S3, &store));
    for intent in [FetchIntent::prefetch(), FetchIntent::foreground()] {
        let bench = Bench::new(&sources);
        let started = Instant::now();
        assert_eq!(bench.fetch(&intent).await.unwrap().unwrap(), CHUNK);
        assert_eq!(started.elapsed(), ms(HYDRATION_ATTEMPT_TIMEOUT_MS + 1));
    }
    // One for the prefetch. The read has asked a second one after the hedge delay.
    assert_eq!(hanging.iter().map(|peer| peer.asked()).sum::<usize>(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_source_is_tried_out_beside_a_prefetch_that_does_not_wait_for_it() {
    let interval = usize::try_from(HYDRATION_EXPLORE_INTERVAL_UNKNOWN).unwrap();
    let quick = Scripted::new((0..4 * interval).map(|_| (10, Ok(chunk()))));
    let slow = Scripted::new([(300, Ok(chunk()))]);
    let bench = Bench::new(&[(peer(1), &quick), (S3, &slow)]);
    for number in 1..=3 * interval {
        let started = Instant::now();
        let read = bench.fetch(&FetchIntent::prefetch()).await;
        assert_eq!(read.unwrap().unwrap(), CHUNK);
        assert_eq!(started.elapsed(), ms(10));
        // The next ones are due while the first still runs.
        assert_eq!(slow.asked(), usize::from(number >= interval));
    }
    sleep(ms(300)).await;
    let tried = bench.status(S3);
    assert_eq!((tried.hits, tried.hedge_wins, tried.inflight), (1, 0, 0));
    // It never answers from here on. The attempt ends when its access is taken away.
    for _ in 0..interval {
        bench.fetch(&FetchIntent::prefetch()).await.unwrap();
    }
    sleep(ms(1)).await;
    assert_eq!((slow.asked(), slow.running()), (2, 1));
    bench.selection.allow_beside(false);
    sleep(ms(1)).await;
    assert_eq!((slow.running(), bench.status(S3).inflight), (0, 0));
    assert_eq!(bench.status(S3).failures, 0);
    // A flight that still runs begins no other one until there is access again.
    for (is_allowed, asked) in [(false, 2), (true, 3)] {
        bench.selection.allow_beside(is_allowed);
        let (quick, bench) = (Scripted::new([]), &bench);
        lock(&quick.script).extend((0..2 * interval).map(|_| (ms(10), Ok(chunk()))));
        let sources: [(_, Arc<dyn ChunkSource>); 2] = [(peer(1), quick), (S3, slow.clone())];
        let sources = Sources::from(sources);
        for _ in 0..2 * interval {
            let digest = Blake3Digest::hash(CHUNK);
            let intent = FetchIntent::prefetch();
            let read = bench.selection.fetch(&sources, &digest, &intent).await;
            assert!(read.unwrap().is_some());
        }
        sleep(ms(1)).await;
        assert_eq!(slow.asked(), asked);
    }
}

#[tokio::test(start_paused = true)]
async fn a_source_that_is_tried_out_and_sends_something_else_has_failed() {
    let quick = Scripted::new((0..8).map(|_| (10, Ok(chunk()))));
    let wrong = Scripted::new([(20, Ok(Reply::Chunk(b"something else".to_vec())))]);
    let bench = Bench::new(&[(peer(1), &quick), (S3, &wrong)]);
    for _ in 0..HYDRATION_EXPLORE_INTERVAL_UNKNOWN {
        bench.fetch(&FetchIntent::prefetch()).await.unwrap();
    }
    sleep(ms(20)).await;
    let tried = bench.status(S3);
    assert_eq!((wrong.asked(), tried.hits, tried.failures), (1, 0, 1));
}

#[tokio::test(start_paused = true)]
async fn the_status_shows_no_latency_that_is_too_old_to_count() {
    let quick = Scripted::new((0..HYDRATION_SAMPLES_MIN).map(|_| (10, Ok(chunk()))));
    let bench = Bench::new(&[(peer(1), &quick)]);
    for _ in 0..HYDRATION_SAMPLES_MIN {
        bench.read().await.unwrap();
    }
    assert_eq!(bench.status(peer(1)).latency_p50_ms, Some(10));
    sleep(Duration::from_secs(HYDRATION_SAMPLE_TTL_SECONDS + 1)).await;
    let seen = bench.status(peer(1));
    assert_eq!((seen.latency_p50_ms, seen.latency_p95_ms), (None, None));
    assert_eq!(seen.hits, HYDRATION_SAMPLES_MIN as u64);
}

/// Content of the chunk whose request takes `CHUNK` along.
const FIRST: &[u8] = b"the chunk that is asked for first";

/// S3 as the only source. A request for `FIRST` takes `CHUNK` along at the last moment: when the
/// flight of that one has seen that nobody brings it, and is about to ask.
#[derive(Default)]
struct LastMoment {
    first: Mutex<Option<FetchIntent>>,
    looks: AtomicUsize,
    rider: Mutex<Option<Rider>>,
    asked: AtomicUsize,
}

#[async_trait]
impl ChunkSource for LastMoment {
    async fn ask(&self, _: &Blake3Digest, _: &Request) -> Result<Reply> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(chunk())
    }

    fn knows(&self, digest: &Blake3Digest) -> bool {
        // The first look is made for the plan of the flight, before it asks whether the chunk
        // comes along.
        if self.looks.fetch_add(1, Ordering::SeqCst) == 1 {
            let first = lock(&self.first).clone().unwrap();
            *lock(&self.rider) = first.take(digest, S3);
        }
        true
    }
}

struct AtLastMoment {
    source: Arc<LastMoment>,
    bench: Bench,
}

#[async_trait]
impl ChunkHydrator for AtLastMoment {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>> {
        if *digest == Blake3Digest::hash(FIRST) {
            assert!(intent.note_asked().is_none());
            *lock(&self.source.first) = Some(intent.clone());
            return std::future::pending().await;
        }
        while lock(&self.source.first).is_none() {
            tokio::task::yield_now().await;
        }
        self.bench.fetch(intent).await
    }
}

#[tokio::test(start_paused = true)]
async fn a_flight_does_not_ask_for_a_chunk_that_was_taken_along_at_the_last_moment() {
    for is_brought in [true, false] {
        let source = Arc::new(LastMoment::default());
        let mut bench = Bench::new(&[]);
        let s3 = Arc::clone(&source) as Arc<dyn ChunkSource>;
        bench.sources = Arc::new([(S3, s3)].into());
        let (selection, sources) = (Arc::clone(&bench.selection), Arc::clone(&bench.sources));
        let hydrator = Arc::new(AtLastMoment {
            source: Arc::clone(&source),
            bench,
        });
        let dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(EncryptedLocalStore::open(dir.path(), [3; 32], 1 << 30).unwrap());
        let flights = ChunkFlights::new(Arc::clone(&cache), hydrator, ColdReadPolicy::default());
        let digest = Blake3Digest::hash(CHUNK);
        flights.prefetch(&[Blake3Digest::hash(FIRST), digest]);
        sleep(ms(1)).await;
        let rider = lock(&source.rider)
            .take()
            .expect("the chunk was taken along");
        assert_eq!(source.asked.load(Ordering::SeqCst), 0);
        // It holds no place either.
        assert_eq!(selection.status(&sources).1[0].inflight, 0);

        if is_brought {
            rider.arrived(CHUNK.to_vec());
        } else {
            drop(rider);
        }
        sleep(ms(1)).await;
        assert_eq!(cache.get_cached_chunk(&digest).unwrap().unwrap(), CHUNK);
        assert_eq!(
            source.asked.load(Ordering::SeqCst),
            usize::from(!is_brought)
        );
    }
}
