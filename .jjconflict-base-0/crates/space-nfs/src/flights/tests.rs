//! Sharing, limits, promotion, timing and the end of chunk flights, on a paused clock.

use super::*;
use space_core::{limits::PREFETCH_MAX_FILES, model::KeyId};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::{sync::Notify, time::sleep};

const MILLI: Duration = Duration::from_millis(1);
const SECOND: Duration = Duration::from_secs(1);
const JUKEBOX: Duration = Duration::from_secs(COLD_READ_JUKEBOX_SECONDS);
const TIMEOUT: Duration = Duration::from_secs(COLD_READ_TIMEOUT_SECONDS);

/// What the source does with every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Deliver,
    Miss,
    Fail,
    Garble,
    NoKey,
    Panic,
}

/// Source that holds every chunk of the form [`chunk`], and answers after a delay.
struct Source {
    mode: Mutex<Mode>,
    delay: Mutex<Duration>,
    searching: AtomicBool,
    /// When each request came in, for which chunk.
    asked: Mutex<Vec<(Instant, Blake3Digest)>>,
    running: AtomicUsize,
    running_max: AtomicUsize,
    prefetching_max: AtomicUsize,
    prefetching: AtomicUsize,
    raised: Notify,
}

impl Source {
    fn new(mode: Mode, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            mode: Mutex::new(mode),
            delay: Mutex::new(delay),
            searching: AtomicBool::new(false),
            asked: Mutex::default(),
            running: AtomicUsize::new(0),
            running_max: AtomicUsize::new(0),
            prefetching_max: AtomicUsize::new(0),
            prefetching: AtomicUsize::new(0),
            raised: Notify::new(),
        })
    }

    fn set(&self, mode: Mode) {
        *lock(&self.mode) = mode;
    }

    fn asked(&self) -> usize {
        lock(&self.asked).len()
    }
}

/// Counts one running request for as long as it lives.
struct Running<'a>(&'a Source, bool);

impl<'a> Running<'a> {
    fn new(source: &'a Source, prefetch: bool) -> Self {
        let now = source.running.fetch_add(1, Ordering::SeqCst) + 1;
        source.running_max.fetch_max(now, Ordering::SeqCst);
        if prefetch {
            let now = source.prefetching.fetch_add(1, Ordering::SeqCst) + 1;
            source.prefetching_max.fetch_max(now, Ordering::SeqCst);
        }
        Self(source, prefetch)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
        if self.1 {
            self.0.prefetching.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl ChunkHydrator for Source {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>> {
        lock(&self.asked).push((Instant::now(), *digest));
        let _running = Running::new(self, !intent.is_foreground());
        let delay = *lock(&self.delay);
        if intent.is_foreground() {
            sleep(delay).await;
        } else {
            let end = Instant::now() + delay;
            if tokio::time::timeout_at(end, intent.raised()).await.is_ok() {
                self.raised.notify_one();
                tokio::time::sleep_until(end).await;
            }
        }
        let mode = *lock(&self.mode);
        let found = (0..1_000).map(chunk);
        let mut found = found.filter(|chunk| Blake3Digest::hash(chunk) == *digest);
        match mode {
            Mode::Deliver => Ok(found.next()),
            Mode::Miss => Ok(None),
            Mode::Fail => Err(SpaceError::Io(std::io::Error::other("scripted failure"))),
            Mode::Garble => Ok(Some(b"something else".to_vec())),
            Mode::NoKey => Err(SpaceError::UnknownKeyId {
                key_id: KeyId::FIRST,
            }),
            Mode::Panic => panic!("scripted panic"),
        }
    }

    fn may_still_find(&self, _: &Blake3Digest) -> bool {
        self.searching.load(Ordering::SeqCst)
    }
}

fn is_scripted(err: &SpaceError) -> bool {
    matches!(err, SpaceError::Io(_)) && err.to_string().contains("scripted")
}

fn chunk(number: usize) -> Vec<u8> {
    format!("chunk {number}").into_bytes()
}

fn digest(number: usize) -> Blake3Digest {
    Blake3Digest::hash(&chunk(number))
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Arc<EncryptedLocalStore>,
    source: Arc<Source>,
    flights: Arc<ChunkFlights>,
}

impl Fixture {
    /// With the policy that Linux has.
    fn new(mode: Mode, delay: Duration) -> Self {
        let policy = ColdReadPolicy {
            jukebox_window: JUKEBOX,
            timeout_window: TIMEOUT,
        };
        Self::with_policy(mode, delay, policy)
    }

    fn with_policy(mode: Mode, delay: Duration, policy: ColdReadPolicy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [3; 32], 1 << 30).unwrap();
        let store = Arc::new(store);
        let source = Source::new(mode, delay);
        let hydrator = Arc::clone(&source) as Arc<dyn ChunkHydrator>;
        let flights = ChunkFlights::new(Arc::clone(&store), hydrator, policy);
        Self {
            _dir: dir,
            store,
            source,
            flights: Arc::new(flights),
        }
    }

    fn is_cached(&self, number: usize) -> bool {
        let cached = self.store.get_cached_chunk(&digest(number)).unwrap();
        cached.is_some()
    }

    /// Read chunk `number` in a task of its own.
    fn spawn_read(
        &self,
        number: usize,
    ) -> tokio::task::JoinHandle<std::result::Result<ReadChunk, Unavailable>> {
        let flights = Arc::clone(&self.flights);
        tokio::spawn(async move { flights.read(&digest(number)).await })
    }

    /// Have the numbered chunks prefetched.
    fn prefetch(&self, numbers: std::ops::Range<usize>) {
        self.flights
            .prefetch(&numbers.map(digest).collect::<Vec<_>>());
    }
}

#[tokio::test(start_paused = true)]
async fn readers_of_one_chunk_share_one_fetch() {
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    let readers: Vec<_> = (0..20).map(|_| fixture.spawn_read(1)).collect();
    fixture.prefetch(1..2);
    for reader in readers {
        let read = reader.await.unwrap().unwrap();
        assert!(read.cold);
        assert_eq!(*read.bytes, chunk(1));
    }
    assert_eq!(fixture.source.asked(), 1);
    assert!(fixture.flights.is_empty());
    let read = fixture.flights.read(&digest(1)).await.unwrap();
    assert!(!read.cold);
    assert_eq!(fixture.source.asked(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_flight_outlives_the_read_that_started_it() {
    let fixture = Fixture::new(Mode::Deliver, 3 * SECOND);
    let reader = fixture.spawn_read(1);
    sleep(SECOND).await;
    reader.abort();
    sleep(3 * SECOND).await;
    assert!(fixture.is_cached(1));
    // The next read finds it in the cache, and is still the first one of a cold chunk.
    assert!(fixture.flights.read(&digest(1)).await.unwrap().cold);
    assert!(!fixture.flights.read(&digest(1)).await.unwrap().cold);
    assert_eq!(fixture.source.asked(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_missing_chunk_is_retried_with_backoff_between_jukebox_and_timeout() {
    for mode in [Mode::Miss, Mode::Fail] {
        let fixture = Fixture::new(mode, Duration::ZERO);
        let first = Instant::now();
        let one = digest(1);
        let read = || fixture.flights.read(&one);
        assert!(matches!(read().await.unwrap_err(), Unavailable::NotYet));
        sleep(JUKEBOX.checked_sub(MILLI).unwrap()).await;
        assert!(matches!(read().await.unwrap_err(), Unavailable::NotYet));
        assert_eq!(first.elapsed(), JUKEBOX.checked_sub(MILLI).unwrap());
        sleep(MILLI).await;
        match read().await.unwrap_err() {
            Unavailable::Missing => assert_eq!(mode, Mode::Miss),
            Unavailable::Failed(err) => assert!(mode == Mode::Fail && is_scripted(&err)),
            Unavailable::NotYet => panic!("the time is over"),
        }
        assert_eq!(first.elapsed(), TIMEOUT);

        // 50 ms, doubling to 1 s.
        let asked = lock(&fixture.source.asked).clone();
        let waits = asked[2..].windows(2).map(|pair| pair[1].0 - pair[0].0);
        let waits: Vec<u128> = waits.map(|wait| wait.as_millis()).collect();
        assert_eq!(waits[..6], [50, 100, 200, 400, 800, 1_000], "{waits:?}");
        assert!(waits[6..].iter().all(|wait| *wait <= 1_000), "{waits:?}");
        // The time starts anew after the failure.
        assert!(matches!(read().await.unwrap_err(), Unavailable::NotYet));
    }
}

#[tokio::test(start_paused = true)]
async fn a_chunk_that_turns_up_during_the_retries_is_delivered() {
    let fixture = Fixture::new(Mode::Miss, Duration::ZERO);
    assert!(fixture.flights.read(&digest(1)).await.is_err());
    sleep(JUKEBOX).await;
    let reader = fixture.spawn_read(1);
    sleep(3 * SECOND).await;
    fixture.source.set(Mode::Deliver);
    assert_eq!(*reader.await.unwrap().unwrap().bytes, chunk(1));
}

#[tokio::test(start_paused = true)]
async fn a_source_that_never_answers_is_given_up_at_the_timeout() {
    let fixture = Fixture::new(Mode::Deliver, 100 * TIMEOUT);
    let started = Instant::now();
    let failed = fixture.flights.read(&digest(1)).await.unwrap_err();
    assert!(matches!(failed, Unavailable::Failed(_)), "{failed:?}");
    assert_eq!(started.elapsed(), TIMEOUT);
    // A read that joins shortly before the end gets at least the first window.
    let early = fixture.spawn_read(2);
    sleep(TIMEOUT.checked_sub(MILLI).unwrap()).await;
    let late = Instant::now();
    assert!(fixture.flights.read(&digest(2)).await.is_err());
    assert!(late.elapsed() >= JUKEBOX);
    assert!(early.await.unwrap().is_err());
    // The flight that the late read started ends by itself, and every place is free again.
    sleep(TIMEOUT).await;
    assert!(fixture.flights.is_empty());
    assert_eq!(
        fixture.flights.shared.places.available_permits(),
        HYDRATION_INFLIGHT_CHUNKS_MAX
    );
}

#[tokio::test(start_paused = true)]
async fn while_the_search_goes_on_a_read_is_told_to_come_back_and_a_flush_waits() {
    let fixture = Fixture::new(Mode::Miss, Duration::ZERO);
    fixture.source.searching.store(true, Ordering::SeqCst);
    let one = digest(1);
    let read = || fixture.flights.read(&one);
    assert!(matches!(read().await.unwrap_err(), Unavailable::NotYet));
    sleep(2 * TIMEOUT).await;
    let late = Instant::now();
    assert!(matches!(read().await.unwrap_err(), Unavailable::NotYet));
    assert_eq!(late.elapsed(), JUKEBOX);

    let flights = Arc::clone(&fixture.flights);
    let flush = tokio::spawn(async move { flights.read_for_flush(&digest(2)).await });
    sleep(4 * TIMEOUT).await;
    let asked = fixture.source.asked();
    assert!(asked < 100, "asked {asked} times");
    assert!(!flush.is_finished());
    fixture.source.set(Mode::Deliver);
    assert_eq!(*flush.await.unwrap().unwrap().unwrap(), chunk(2));
}

#[tokio::test(start_paused = true)]
async fn without_a_window_a_read_is_held_and_never_put_off() {
    let policy = ColdReadPolicy {
        jukebox_window: Duration::ZERO,
        timeout_window: TIMEOUT,
    };
    let fixture = Fixture::with_policy(Mode::Fail, Duration::ZERO, policy);
    let started = Instant::now();
    let failed = fixture.flights.read(&digest(1)).await.unwrap_err();
    assert!(matches!(failed, Unavailable::Failed(err) if is_scripted(&err)));
    assert_eq!(started.elapsed(), TIMEOUT);

    // Nor while the search goes on, which may take longer than the timeout.
    fixture.source.searching.store(true, Ordering::SeqCst);
    let held = fixture.spawn_read(2);
    sleep(4 * TIMEOUT).await;
    assert!(!held.is_finished());
    fixture.source.set(Mode::Deliver);
    assert_eq!(*held.await.unwrap().unwrap().bytes, chunk(2));

    // One that comes late still gets the time of an attempt.
    fixture.source.searching.store(false, Ordering::SeqCst);
    *lock(&fixture.source.delay) = 100 * TIMEOUT;
    let early = fixture.spawn_read(3);
    sleep(TIMEOUT.checked_sub(MILLI).unwrap()).await;
    let late = Instant::now();
    assert!(fixture.flights.read(&digest(3)).await.is_err());
    assert!(late.elapsed() >= Duration::from_millis(HYDRATION_ATTEMPT_TIMEOUT_MS));
    assert!(early.await.unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_flush_stops_at_what_is_settled_and_retries_a_failure() {
    let fixture = Fixture::new(Mode::Miss, Duration::ZERO);
    let started = Instant::now();
    let one = digest(1);
    let flush = || fixture.flights.read_for_flush(&one);
    assert!(flush().await.unwrap().is_none());
    // The kind of the error says whether the content may still be had.
    fixture.source.set(Mode::Garble);
    let damaged = flush().await.unwrap_err();
    assert!(matches!(*damaged, SpaceError::IntegrityMismatch { .. }));
    fixture.source.set(Mode::NoKey);
    let locked = flush().await.unwrap_err();
    assert!(matches!(*locked, SpaceError::UnknownKeyId { .. }));
    assert_eq!(started.elapsed(), Duration::ZERO);
    fixture.source.set(Mode::Fail);
    assert!(is_scripted(&flush().await.unwrap_err()));
    assert_eq!(started.elapsed(), TIMEOUT);
}

/// The older flight may have looked for the chunk before it was stored.
#[tokio::test(start_paused = true)]
async fn a_flush_settles_nothing_by_a_flight_that_is_older_than_itself() {
    for mode in [Mode::Miss, Mode::Garble, Mode::NoKey] {
        let fixture = Fixture::new(mode, SECOND);
        let older = fixture.spawn_read(1);
        sleep(SECOND / 2).await;
        let flights = Arc::clone(&fixture.flights);
        let flush = tokio::spawn(async move { flights.read_for_flush(&digest(1)).await });
        assert!(older.await.unwrap().is_err());
        assert_eq!(fixture.source.asked(), 1);
        fixture.source.set(Mode::Deliver);
        assert_eq!(
            *flush.await.unwrap().unwrap().unwrap(),
            chunk(1),
            "{mode:?}"
        );
        assert_eq!(fixture.source.asked(), 2);

        // Its own flight does settle it.
        fixture.source.set(mode);
        let own = fixture.flights.read_for_flush(&digest(2)).await;
        assert_eq!(fixture.source.asked(), 3);
        assert!(!matches!(own, Ok(Some(_))));
    }
}

#[tokio::test(start_paused = true)]
async fn at_most_64_flights_run_and_the_wait_for_a_place_does_not_count() {
    for (count, side_by_side) in [
        (
            HYDRATION_INFLIGHT_CHUNKS_MAX - 1,
            HYDRATION_INFLIGHT_CHUNKS_MAX - 1,
        ),
        (HYDRATION_INFLIGHT_CHUNKS_MAX, HYDRATION_INFLIGHT_CHUNKS_MAX),
        (
            4 * HYDRATION_INFLIGHT_CHUNKS_MAX,
            HYDRATION_INFLIGHT_CHUNKS_MAX,
        ),
    ] {
        let fixture = Fixture::new(Mode::Deliver, TIMEOUT.checked_sub(SECOND).unwrap());
        let readers: Vec<_> = (0..count)
            .map(|number| fixture.spawn_read(number))
            .collect();
        for (number, reader) in readers.into_iter().enumerate() {
            assert_eq!(*reader.await.unwrap().unwrap().bytes, chunk(number));
        }
        let running = fixture.source.running_max.load(Ordering::SeqCst);
        assert_eq!(running, side_by_side);
        assert_eq!(fixture.source.asked(), count);
    }
}

#[tokio::test(start_paused = true)]
async fn prefetch_leaves_places_for_reads() {
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    fixture.prefetch(0..100);
    sleep(MILLI).await;
    let running = || fixture.source.running.load(Ordering::SeqCst);
    assert_eq!(running(), HYDRATION_PREFETCH_INFLIGHT_MAX);
    let free = HYDRATION_INFLIGHT_CHUNKS_MAX - HYDRATION_PREFETCH_INFLIGHT_MAX;
    let started = Instant::now();
    let readers: Vec<_> = (200..200 + free).map(|n| fixture.spawn_read(n)).collect();
    sleep(MILLI).await;
    assert_eq!(running(), HYDRATION_INFLIGHT_CHUNKS_MAX);
    for reader in readers {
        reader.await.unwrap().unwrap();
    }
    assert_eq!(started.elapsed(), SECOND);
    sleep(10 * SECOND).await;
    assert!((0..100).all(|number| fixture.is_cached(number)));
    let prefetching = fixture.source.prefetching_max.load(Ordering::SeqCst);
    assert_eq!(prefetching, HYDRATION_PREFETCH_INFLIGHT_MAX);
    // Nobody has asked for them, so that they were not cold.
    assert!(!fixture.flights.read(&digest(0)).await.unwrap().cold);
}

#[tokio::test(start_paused = true)]
async fn nothing_is_prefetched_while_the_cache_cannot_store_it() {
    let fixture = Fixture::new(Mode::Deliver, MILLI);
    let dir = fixture.store.cache_dir();
    let away = dir.with_file_name("away");
    std::fs::rename(dir, &away).unwrap();
    fixture.flights.read(&digest(0)).await.unwrap();
    fixture.prefetch(1..5);
    assert!(fixture.flights.is_empty());
    sleep(SECOND).await;
    assert_eq!(fixture.source.asked(), 1);
    // The next chunk that a read brings shows that there is space again.
    std::fs::rename(&away, dir).unwrap();
    fixture.flights.read(&digest(6)).await.unwrap();
    fixture.prefetch(1..5);
    sleep(SECOND).await;
    assert!((1..5).all(|number| fixture.is_cached(number)));
    assert_eq!(fixture.source.asked(), 6);
}

#[tokio::test(start_paused = true)]
async fn a_read_promotes_the_prefetch_that_it_joins() {
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    fixture.prefetch(0..HYDRATION_PREFETCH_INFLIGHT_MAX + 2);
    sleep(SECOND / 2).await;
    let running = || fixture.source.running.load(Ordering::SeqCst);
    assert_eq!(running(), HYDRATION_PREFETCH_INFLIGHT_MAX);

    // One that waits for a place takes one of the others at once.
    let started = Instant::now();
    let waiting = fixture.spawn_read(HYDRATION_PREFETCH_INFLIGHT_MAX);
    sleep(MILLI).await;
    assert_eq!(running(), HYDRATION_PREFETCH_INFLIGHT_MAX + 1);
    // One that runs is told, and makes room for another prefetch.
    let joined = fixture.spawn_read(0);
    fixture.source.raised.notified().await;
    sleep(MILLI).await;
    assert_eq!(running(), HYDRATION_PREFETCH_INFLIGHT_MAX + 2);
    joined.await.unwrap().unwrap();
    assert_eq!(started.elapsed(), SECOND / 2);
    waiting.await.unwrap().unwrap();
    assert_eq!(started.elapsed(), SECOND);
    sleep(SECOND).await;
    assert_eq!(fixture.source.asked(), HYDRATION_PREFETCH_INFLIGHT_MAX + 2);
}

/// The cache protects prefetched chunks that nobody has read, and only those.
#[tokio::test(start_paused = true)]
async fn the_cache_learns_whether_somebody_wanted_the_chunk() {
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    fixture.prefetch(0..2);
    sleep(SECOND / 2).await;
    let joined = fixture.spawn_read(1);
    sleep(SECOND).await;
    joined.await.unwrap().unwrap();
    fixture.spawn_read(2).await.unwrap().unwrap();
    let is_unread = |number: usize| fixture.store.is_unread_prefetch(&digest(number));
    assert!(is_unread(0) && !is_unread(1) && !is_unread(2));
    fixture.spawn_read(0).await.unwrap().unwrap();
    assert!(!is_unread(0));
}

#[tokio::test(start_paused = true)]
async fn a_prefetch_that_failed_does_not_take_time_from_a_later_read() {
    let fixture = Fixture::new(Mode::Fail, Duration::ZERO);
    fixture.prefetch(1..2);
    sleep(2 * TIMEOUT).await;
    let read = fixture.flights.read(&digest(1)).await;
    assert!(matches!(read.unwrap_err(), Unavailable::NotYet));
}

#[tokio::test(start_paused = true)]
async fn the_queue_for_prefetch_is_bounded() {
    const { assert!(HYDRATION_PREFETCH_QUEUED_MAX > PREFETCH_MAX_FILES) };
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    let below = HYDRATION_PREFETCH_QUEUED_MAX - 1;
    fixture.prefetch(0..below);
    assert_eq!(fixture.flights.len(), below);
    fixture.prefetch(0..below + 1);
    assert_eq!(fixture.flights.len(), HYDRATION_PREFETCH_QUEUED_MAX);
    fixture.prefetch(0..below + 2);
    assert_eq!(fixture.flights.len(), HYDRATION_PREFETCH_QUEUED_MAX);
    // It does not hold up a read.
    let started = Instant::now();
    fixture.spawn_read(900).await.unwrap().unwrap();
    assert_eq!(started.elapsed(), SECOND);
}

#[tokio::test(start_paused = true)]
async fn a_stopped_server_aborts_every_flight_that_no_flush_waits_for() {
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    let reader = fixture.spawn_read(1);
    fixture.prefetch(2..3);
    let flights = Arc::clone(&fixture.flights);
    let flush = tokio::spawn(async move { flights.read_for_flush(&digest(3)).await });
    let flights = Arc::clone(&fixture.flights);
    let dropped = tokio::spawn(async move { flights.read_for_flush(&digest(4)).await });
    sleep(SECOND / 2).await;
    assert_eq!(fixture.flights.len(), 4);
    dropped.abort();
    let _ = dropped.await;
    reader.abort();
    let ended = fixture.flights.abort_unneeded();
    assert_eq!(fixture.flights.len(), 1);
    ended.await;
    assert_eq!(fixture.source.running.load(Ordering::SeqCst), 1);
    assert_eq!(*flush.await.unwrap().unwrap().unwrap(), chunk(3));
    let cached: Vec<usize> = (0..5).filter(|n| fixture.is_cached(*n)).collect();
    assert_eq!(cached, [3]);
    // The flush that follows can start its own.
    assert_eq!(
        *fixture
            .flights
            .read_for_flush(&digest(1))
            .await
            .unwrap()
            .unwrap(),
        chunk(1)
    );
}

#[tokio::test(start_paused = true)]
async fn after_close_nothing_flies_and_nothing_is_stored() {
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    let flights = Arc::clone(&fixture.flights);
    let flush = tokio::spawn(async move { flights.read_for_flush(&digest(1)).await });
    let reader = fixture.spawn_read(2);
    sleep(SECOND / 2).await;
    fixture.flights.close();
    assert!(fixture.flights.is_empty());
    assert!(flush.await.unwrap().is_err());
    // A client may ask again; the next request is refused.
    assert!(reader.await.unwrap().is_err());
    let refused = fixture.flights.read(&digest(3)).await.unwrap_err();
    assert!(matches!(refused, Unavailable::Failed(_)), "{refused:?}");
    fixture.prefetch(4..5);
    sleep(2 * SECOND).await;
    assert_eq!(fixture.source.asked(), 2);
    assert!((0..5).all(|number| !fixture.is_cached(number)));
}

#[tokio::test(start_paused = true)]
async fn flights_end_with_the_space_that_they_belong_to() {
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    fixture.prefetch(1..3);
    sleep(SECOND / 2).await;
    let Fixture {
        _dir,
        store,
        source,
        flights,
    } = fixture;
    assert_eq!(source.running.load(Ordering::SeqCst), 2);
    assert!(!flights.is_empty());
    drop(flights);
    sleep(SECOND).await;
    assert_eq!(source.running.load(Ordering::SeqCst), 0);
    assert!((1..3).all(|number| !store.has_cached_chunk(&digest(number))));
    assert_eq!(Arc::strong_count(&store), 1);
}

#[tokio::test(start_paused = true)]
async fn the_time_starts_anew_for_a_chunk_that_had_arrived_and_is_gone_again() {
    let fixture = Fixture::new(Mode::Deliver, SECOND);
    // Nothing stays in a cache that is locked.
    fixture.store.lock();
    let reader = fixture.spawn_read(1);
    sleep(SECOND / 2).await;
    assert_eq!(fixture.source.asked(), 1);
    // The flight goes on without the reader, and nobody takes note of the chunk.
    reader.abort();
    sleep(JUKEBOX).await;
    assert!(fixture.flights.is_empty());
    fixture.source.set(Mode::Fail);
    let read = fixture.flights.read(&digest(1)).await;
    assert!(matches!(read.unwrap_err(), Unavailable::NotYet));
    assert_eq!(fixture.source.asked(), 2);
}

/// Or every flight would go through all of them.
#[tokio::test(start_paused = true)]
async fn after_a_search_for_old_cold_chunks_as_many_more_may_come() {
    let policy = ColdReadPolicy::default();
    let mut state = State::default();
    for number in 0..COLD_PRUNE_MIN {
        Cold::begin(&mut state.cold, &digest(number), policy);
    }
    state.prune_cold(policy);
    assert_eq!(state.cold.len(), COLD_PRUNE_MIN);
    assert_eq!(state.prune_at, 2 * COLD_PRUNE_MIN);
}

#[tokio::test(start_paused = true)]
async fn an_aborted_flight_does_not_store_what_it_has_received() {
    let fixture = Fixture::new(Mode::Deliver, Duration::ZERO);
    let (progress, _) = watch::channel(Progress::Queued);
    let flight = Flight {
        shared: Arc::clone(&fixture.flights.shared),
        digest: digest(1),
        number: 1,
        intent: FetchIntent::foreground(),
        progress,
        aborted: Arc::new(Mutex::new(true)),
        first: None,
        _wanted: FetchIntent::foreground().changes(),
    };
    flight.keep(&chunk(1));
    assert!(!fixture.is_cached(1));
    *lock(&flight.aborted) = false;
    flight.keep(&chunk(1));
    assert!(fixture.is_cached(1));
}

#[tokio::test(start_paused = true)]
async fn a_chunk_that_cannot_be_stored_is_delivered() {
    let fixture = Fixture::new(Mode::Deliver, Duration::ZERO);
    fixture.store.lock();
    for asked in 1..3 {
        assert_eq!(
            *fixture.flights.read(&digest(1)).await.unwrap().bytes,
            chunk(1)
        );
        assert_eq!(fixture.source.asked(), asked);
    }
}

#[tokio::test(start_paused = true)]
async fn wrong_content_and_a_panic_count_as_failures() {
    for mode in [Mode::Garble, Mode::Panic] {
        let fixture = Fixture::new(mode, Duration::ZERO);
        let read = fixture.flights.read(&digest(1)).await;
        assert!(matches!(read.unwrap_err(), Unavailable::NotYet));
        assert!(!fixture.is_cached(1));
        fixture.source.set(Mode::Deliver);
        assert_eq!(
            *fixture.flights.read(&digest(1)).await.unwrap().bytes,
            chunk(1)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cold_chunks_that_nobody_asks_for_are_forgotten() {
    let fixture = Fixture::new(Mode::Fail, Duration::ZERO);
    let cold = || fixture.flights.shared.state().cold.len();
    for number in 0..COLD_PRUNE_MIN {
        if number + 1 == COLD_PRUNE_MIN {
            // Below the number from which on they are looked for, old ones stay.
            sleep(TIMEOUT * FORGET_COLD_AFTER_TIMEOUTS).await;
        }
        assert!(fixture.flights.read(&digest(number)).await.is_err());
        assert_eq!(cold(), number + 1);
    }
    sleep(TIMEOUT * FORGET_COLD_AFTER_TIMEOUTS).await;
    // The clock starts anew for one that was asked for long ago.
    let read = fixture.flights.read(&digest(1)).await;
    assert!(matches!(read.unwrap_err(), Unavailable::NotYet));
    assert_eq!(cold(), 1);
}

#[tokio::test(start_paused = true)]
async fn work_runs_side_by_side_and_ends_in_order() {
    let running = AtomicUsize::new(0);
    let most = AtomicUsize::new(0);
    let mut numbers = 0..10_u64;
    let next = || {
        let number = numbers.next()?;
        let (running, most) = (&running, &most);
        Some(async move {
            most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            // Later ones end first.
            sleep(Duration::from_secs(10 - number)).await;
            running.fetch_sub(1, Ordering::SeqCst);
            Ok::<_, String>(number)
        })
    };
    let mut taken = Vec::new();
    let take = |number| {
        taken.push(number);
        Ok(())
    };
    in_order(4, next, take).await.unwrap();
    assert_eq!(taken, (0..10).collect::<Vec<_>>());
    assert_eq!(most.load(Ordering::SeqCst), 4);

    let started = Instant::now();
    let mut numbers = 0..10_u64;
    let next = || {
        let number = numbers.next()?;
        Some(async move {
            sleep(Duration::from_secs(10 - number)).await;
            if number == 3 {
                Err("three")
            } else {
                Ok(number)
            }
        })
    };
    let failed = in_order(4, next, |_| Ok(())).await;
    assert_eq!(failed.unwrap_err(), "three");
    assert_eq!(started.elapsed(), 7 * SECOND);
}

mod rides;
