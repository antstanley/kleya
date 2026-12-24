//! Chunks that come along with the request of another flight.

use super::*;
use space_core::model::ChunkSourceId;

const SOURCE: ChunkSourceId = ChunkSourceId::S3;

/// Source whose first request takes the waiting chunks along, as many as the test wants. The
/// others are answered at once, except for chunks that are on their way already.
struct Carrier {
    take_max: usize,
    waiting: Mutex<Vec<Blake3Digest>>,
    riders: Mutex<Vec<Rider>>,
    asked: Mutex<Vec<Blake3Digest>>,
}

#[async_trait]
impl ChunkHydrator for Carrier {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>> {
        if intent.ride().is_some() {
            let mut changes = intent.changes();
            while intent.ride().is_some() {
                changes.next().await;
            }
        }
        intent.note_asked();
        let is_first = {
            let mut asked = lock(&self.asked);
            asked.push(*digest);
            asked.len() == 1
        };
        if is_first {
            let waiting = intent.waiting();
            let taken = waiting.iter().take(self.take_max);
            let riders = taken.map(|other| intent.take(other, SOURCE).unwrap());
            lock(&self.riders).extend(riders);
            *lock(&self.waiting) = waiting;
        }
        let mut found = (0..1_000).map(chunk);
        Ok(found.find(|chunk| Blake3Digest::hash(chunk) == *digest))
    }
}

struct Bench {
    _dir: tempfile::TempDir,
    store: Arc<EncryptedLocalStore>,
    carrier: Arc<Carrier>,
    flights: ChunkFlights,
}

impl Bench {
    /// Have `chunks` chunks prefetched, `take_max` of which come along with the first request.
    async fn start(chunks: usize, take_max: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [3; 32], 1 << 30).unwrap();
        let store = Arc::new(store);
        let carrier = Arc::new(Carrier {
            take_max,
            waiting: Mutex::default(),
            riders: Mutex::default(),
            asked: Mutex::default(),
        });
        let hydrator = Arc::clone(&carrier) as Arc<dyn ChunkHydrator>;
        let policy = ColdReadPolicy::default();
        let flights = ChunkFlights::new(Arc::clone(&store), hydrator, policy);
        flights.prefetch(&(0..chunks).map(digest).collect::<Vec<_>>());
        sleep(MILLI).await;
        Self {
            _dir: dir,
            store,
            carrier,
            flights,
        }
    }

    fn rider(&self) -> Rider {
        lock(&self.carrier.riders).remove(0)
    }

    fn asked(&self) -> Vec<Blake3Digest> {
        lock(&self.carrier.asked).clone()
    }

    fn is_cached(&self, number: usize) -> bool {
        let cached = self.store.get_cached_chunk(&digest(number)).unwrap();
        cached.is_some()
    }
}

#[tokio::test(start_paused = true)]
async fn one_request_serves_every_flight_whose_chunk_it_brings() {
    let bench = Bench::start(4, 3).await;
    assert_eq!(bench.asked(), [digest(0)]);
    assert_eq!(bench.flights.len(), 3);
    for number in 1..4 {
        assert!(!bench.is_cached(number));
        let rider = bench.rider();
        assert_eq!(*rider.digest(), digest(number));
        rider.arrived(chunk(number));
        sleep(MILLI).await;
        assert!(bench.is_cached(number));
    }
    assert!(bench.flights.is_empty());
    assert_eq!(bench.asked().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_chunk_that_does_not_come_along_is_asked_for_by_its_own_flight() {
    let bench = Bench::start(4, 3).await;
    // One is missing, one is damaged, and one comes.
    drop(bench.rider());
    bench.rider().arrived(b"something else".to_vec());
    bench.rider().arrived(chunk(3));
    sleep(MILLI).await;
    assert_eq!(bench.asked(), [digest(0), digest(1), digest(2)]);
    assert!((0..4).all(|number| bench.is_cached(number)));
    assert!(bench.flights.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_read_gets_the_chunk_that_is_on_its_way() {
    let bench = Bench::start(2, 1).await;
    let wanted = digest(1);
    let read = bench.flights.read(&wanted);
    let arrival = async {
        sleep(SECOND / 10).await;
        bench.rider().arrived(chunk(1));
    };
    let (read, ()) = tokio::join!(read, arrival);
    assert_eq!(*read.unwrap().bytes, chunk(1));
    assert_eq!(bench.asked(), [digest(0)]);
}

#[tokio::test(start_paused = true)]
async fn the_chunks_that_wait_are_offered_oldest_first_and_up_to_the_limit() {
    let limit = PACKED_READ_CANDIDATES_MAX;
    for waiting in [limit - 1, limit, limit + 1] {
        // One more flight, which asks.
        let bench = Bench::start(waiting + 1, 0).await;
        let offered = lock(&bench.carrier.waiting).clone();
        let expected: Vec<_> = (1..=waiting.min(limit)).map(digest).collect();
        assert_eq!(offered, expected, "{waiting}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_chunk_comes_along_only_once_and_never_after_it_was_asked_for() {
    let bench = Bench::start(2, 1).await;
    let shared: Weak<Shared> = Arc::downgrade(&bench.flights.shared);
    let intent = FetchIntent::foreground().among(shared);
    let other = digest(1);
    assert!(intent.take(&other, SOURCE).is_none());
    assert_eq!(intent.waiting(), []);
    let flight = bench.flights.shared.intent(&other).unwrap();
    assert_eq!(flight.ride().unwrap().0, SOURCE);
    drop(bench.rider());
    assert!(flight.ride().is_none() && !flight.is_waiting());
    assert!(intent.take(&other, SOURCE).is_none());

    let asked = FetchIntent::prefetch();
    assert!(asked.is_waiting());
    asked.note_asked();
    assert!(!asked.is_waiting());
    // Without the flights nobody else is known.
    assert!(asked.waiting().is_empty() && asked.take(&other, SOURCE).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_chunk_is_not_wanted_after_its_flight_has_ended() {
    let bench = Bench::start(2, 1).await;
    let rider = bench.rider();
    assert!(rider.is_wanted());
    drop(bench);
    sleep(MILLI).await;
    assert!(!rider.is_wanted());
    rider.arrived(chunk(1));
}
