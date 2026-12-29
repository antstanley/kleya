//! Chunk flights: fetching cold chunks from their sources, each chunk at most once at a time.
//!
//! A flight belongs to the daemon and not to the request that started it. Reads, prefetch and
//! flushes that need the same chunk share its flight, and it goes on when they are gone.
//! Which source it asks is up to the [`ChunkHydrator`].

use crate::{cache::ChunkOrigin, storage::EncryptedLocalStore};
use async_trait::async_trait;
use space_core::{
    limits::{
        COLD_READ_BACKOFF_MAX_MS, COLD_READ_BACKOFF_MIN_MS, COLD_READ_JUKEBOX_SECONDS,
        COLD_READ_TIMEOUT_SECONDS, HYDRATION_ATTEMPT_TIMEOUT_MS, HYDRATION_INFLIGHT_CHUNKS_MAX,
        HYDRATION_PREFETCH_INFLIGHT_MAX, HYDRATION_PREFETCH_QUEUED_MAX, PACKED_READ_CANDIDATES_MAX,
    },
    model::Blake3Digest,
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    future::{poll_fn, Future},
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    task::Poll,
    time::Duration,
};
use tokio::{
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    task::AbortHandle,
    time::Instant,
};
use tracing::{debug, warn};

mod intent;
use intent::Waiting;
pub use intent::{Changes, FetchIntent, Rider};

/// A chunk that nobody has asked for since this many times the cold-read timeout starts anew.
const FORGET_COLD_AFTER_TIMEOUTS: u32 = 4;
/// Number of remembered cold chunks from which on old ones are looked for and dropped.
const COLD_PRUNE_MIN: usize = 1_024;

/// Asynchronous cold-chunk hydration source (implemented by the mesh and S3 in `space-daemon`).
#[async_trait]
pub trait ChunkHydrator: Send + Sync {
    /// Ask every eligible source once for the verified plaintext of `digest`.
    ///
    /// `Ok(None)` says that no source has it, and an error that one that may have it failed.
    /// Dropping the returned future ends the fetch and has to leave every source usable.
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>>;

    /// Whether `digest` may still turn up without anybody storing it, because this host has not
    /// yet seen everything that is stored.
    fn may_still_find(&self, _digest: &Blake3Digest) -> bool {
        false
    }

    /// Told when a read or a flush has given up on `digest`.
    fn read_failed(&self, _digest: &Blake3Digest) {}

    /// Whether this host knows where `digest` is stored in the bucket, and may read it there.
    fn can_find(&self, _digest: &Blake3Digest) -> bool {
        false
    }
}

/// Hydrator representing an offline / disconnected node with zero reachable peers or S3.
#[derive(Debug, Default, Clone, Copy)]
pub struct OfflineChunkHydrator;

#[async_trait]
impl ChunkHydrator for OfflineChunkHydrator {
    async fn fetch_chunk(&self, _: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

/// Configurable cold-read `NFS3ERR_JUKEBOX` / `NFS3ERR_IO` retry bounds.
#[derive(Debug, Clone, Copy)]
pub struct ColdReadPolicy {
    /// Initial window returning `NFS3ERR_JUKEBOX`. After it, the reply waits for the chunk. If
    /// this is zero, a read that waits never gets `NFS3ERR_JUKEBOX`.
    pub jukebox_window: Duration,
    /// Hard timeout ceiling returning `NFS3ERR_IO` (default `15 s`).
    pub timeout_window: Duration,
}

impl Default for ColdReadPolicy {
    /// Linux repeats a call every 5 s after `NFS3ERR_JUKEBOX`. Apple's client doubles its
    /// interval, beginning with 4 s, and so would notice a chunk only long after it has come.
    /// There the reply waits from the start.
    fn default() -> Self {
        let jukebox_seconds = if cfg!(target_os = "macos") {
            0
        } else {
            COLD_READ_JUKEBOX_SECONDS
        };
        Self {
            jukebox_window: Duration::from_secs(jukebox_seconds),
            timeout_window: Duration::from_secs(COLD_READ_TIMEOUT_SECONDS),
        }
    }
}

impl ColdReadPolicy {
    /// When to give up on a chunk whose first flight began at `first`, for somebody who began to
    /// wait at `joined`: a late request still gets the time of one attempt.
    fn limit(&self, first: Instant, joined: Instant) -> Instant {
        let attempt = Duration::from_millis(HYDRATION_ATTEMPT_TIMEOUT_MS);
        (first + self.timeout_window).max(joined + attempt.min(self.timeout_window))
    }

    /// Whether a reply waits in place of `NFS3ERR_JUKEBOX`: that of a read until its chunk is
    /// there or cannot be had, and that of a change until the workspace takes it or refuses it.
    pub(crate) const fn holds_replies(&self) -> bool {
        self.jukebox_window.is_zero()
    }
}

/// Why a read did not get its chunk.
#[derive(Debug, Clone)]
pub enum Unavailable {
    /// It may be there soon: `NFS3ERR_JUKEBOX`.
    NotYet,
    /// Every source was asked, and none has it.
    Missing,
    /// A source failed or did not answer in time.
    Failed(Arc<SpaceError>),
}

impl Unavailable {
    /// Whether to ask again at once would end in the same way: no source has the chunk, or what
    /// one has cannot be used.
    fn is_settled(&self) -> bool {
        match self {
            Self::NotYet => false,
            Self::Missing => true,
            Self::Failed(err) => !matches!(**err, SpaceError::Io(_) | SpaceError::Storage { .. }),
        }
    }
}

fn failed(reason: &str) -> Arc<SpaceError> {
    Arc::new(SpaceError::Io(io::Error::other(reason.to_owned())))
}

/// A chunk that a read has received.
#[derive(Debug)]
pub struct ReadChunk {
    /// Verified plaintext.
    pub bytes: Arc<Vec<u8>>,
    /// Whether it was not in the local cache when it was first asked for.
    pub cold: bool,
}

#[derive(Debug, Clone)]
enum Outcome {
    Arrived(Arc<Vec<u8>>),
    Missing,
    Failed(Arc<SpaceError>),
}

#[derive(Debug, Clone)]
enum Progress {
    /// Waiting for one of the places.
    Queued,
    /// Running. The chunk's first flight began at this time.
    Running(Instant),
    Ended(Instant, Outcome),
}

/// Who a flight is wanted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    Read,
    Flush,
}

/// One flight as others see it.
struct Entry {
    number: u64,
    intent: FetchIntent,
    progress: watch::Receiver<Progress>,
    /// Number of flushes that wait for it.
    flushes: usize,
    /// Set when it is aborted. Held while the chunk is stored.
    aborted: Arc<Mutex<bool>>,
    task: AbortHandle,
}

/// A chunk that was asked for and has not been read since.
struct Cold {
    first: Instant,
    last: Instant,
    arrived: bool,
}

#[derive(Default)]
struct State {
    closed: bool,
    next_number: u64,
    flights: HashMap<Blake3Digest, Entry>,
    cold: BTreeMap<Blake3Digest, Cold>,
    prune_at: usize,
}

struct Shared {
    store: Arc<EncryptedLocalStore>,
    hydrator: Arc<dyn ChunkHydrator>,
    policy: ColdReadPolicy,
    places: Arc<Semaphore>,
    prefetch_places: Arc<Semaphore>,
    state: Mutex<State>,
}

/// All flights of one mounted Space. Dropping this aborts them.
pub struct ChunkFlights {
    shared: Arc<Shared>,
}

impl Drop for ChunkFlights {
    fn drop(&mut self) {
        self.shared.abort(|_| true);
    }
}

impl ChunkFlights {
    /// Create an empty set of flights over `hydrator`, which store what they bring in `store`.
    #[must_use]
    pub fn new(
        store: Arc<EncryptedLocalStore>,
        hydrator: Arc<dyn ChunkHydrator>,
        policy: ColdReadPolicy,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                store,
                hydrator,
                policy,
                places: Arc::new(Semaphore::new(HYDRATION_INFLIGHT_CHUNKS_MAX)),
                prefetch_places: Arc::new(Semaphore::new(HYDRATION_PREFETCH_INFLIGHT_MAX)),
                state: Mutex::default(),
            }),
        }
    }

    /// Read `digest` from the local cache, or wait for a flight that brings it.
    ///
    /// Fails with [`Unavailable::NotYet`] while the client had better ask again.
    pub async fn read(&self, digest: &Blake3Digest) -> std::result::Result<ReadChunk, Unavailable> {
        if let Ok(Some(cached)) = self.shared.store.get_cached_chunk(digest) {
            return Ok(ReadChunk {
                bytes: Arc::new(cached),
                cold: self.shared.state().take_cold(digest),
            });
        }
        let bytes = self.fly(digest, Need::Read).await?;
        self.shared.state().take_cold(digest);
        Ok(ReadChunk { bytes, cold: true })
    }

    /// Read `digest` for a flush, which nobody would repeat: it waits for as long as the chunk may
    /// turn up, and otherwise until the cold-read timeout. Returns `None` if no source has it, and
    /// else the error of the source that failed. Neither content that cannot be used nor a missing
    /// key passes with time, so these errors are returned at once, if a flight has found them that
    /// began after this call.
    ///
    /// The flight goes on when the server stops.
    pub async fn read_for_flush(
        &self,
        digest: &Blake3Digest,
    ) -> std::result::Result<Option<Arc<Vec<u8>>>, Arc<SpaceError>> {
        if let Ok(Some(cached)) = self.shared.store.get_cached_chunk(digest) {
            return Ok(Some(Arc::new(cached)));
        }
        match self.fly(digest, Need::Flush).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(Unavailable::Missing) => Ok(None),
            Err(Unavailable::Failed(err)) => Err(err),
            Err(Unavailable::NotYet) => Err(failed("a flush was not told to wait")),
        }
    }

    /// Whether this host knows where `digest` is stored, so that it can be read again.
    #[must_use]
    pub fn can_find(&self, digest: &Blake3Digest) -> bool {
        self.shared.hydrator.can_find(digest)
    }

    /// Fetch `digests` into the local cache when there is a place for prefetch. Fetches none while
    /// the cache cannot store chunks, because each would be fetched again when it is read.
    pub fn prefetch(&self, digests: &[Blake3Digest]) {
        if !self.shared.store.is_cache_failing() {
            Shared::prefetch(&self.shared, &mut self.shared.state(), digests, None);
        }
    }

    /// The same for a read of `read` that is about to begin. Its request is made first and may
    /// bring some of `digests`. The others are not asked for before `read` has arrived, because
    /// they would take most of a slow link from it.
    pub fn prefetch_behind(&self, read: &Blake3Digest, digests: &[Blake3Digest]) {
        if digests.is_empty() || self.shared.store.is_cache_failing() {
            return;
        }
        // The flight of `read` cannot see who waits before all of them do.
        let mut state = self.shared.state();
        if state.closed {
            return;
        }
        if !state.is_flying(read) {
            Shared::launch(
                &self.shared,
                &mut state,
                read,
                FetchIntent::foreground(),
                None,
            );
        }
        let first = state.flights.get(read).map(|entry| entry.progress.clone());
        assert!(first.is_some());
        Shared::prefetch(&self.shared, &mut state, digests, first.as_ref());
    }

    /// Abort every flight that no flush waits for, because the server has stopped.
    ///
    /// None of them writes to the cache after this has returned. The result ends once their
    /// fetches have ended, too, and need not be awaited.
    pub fn abort_unneeded(&self) -> impl Future<Output = ()> + Send + 'static {
        let ended = self.shared.abort(|entry| entry.flushes == 0);
        async move {
            for mut progress in ended {
                // The sender is dropped after the fetch.
                while progress.changed().await.is_ok() {}
            }
        }
    }

    /// Abort every flight and begin no other, because the keys are about to be dropped.
    ///
    /// None of them writes to the cache after this has returned.
    pub fn close(&self) {
        self.shared.state().closed = true;
        self.shared.abort(|_| true);
        assert!(self.is_empty());
    }

    /// Number of flights that wait or run.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shared.state().flights.len()
    }

    /// Whether there is no flight.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Wait for flights until one brings `digest`, or it is time to tell the caller otherwise.
    async fn fly(
        &self,
        digest: &Blake3Digest,
        need: Need,
    ) -> std::result::Result<Arc<Vec<u8>>, Unavailable> {
        let joined = Instant::now();
        let newest_before = self.shared.state().next_number;
        let mut backoff = Duration::from_millis(COLD_READ_BACKOFF_MIN_MS);
        loop {
            let Some(ticket) = self.board(digest, need) else {
                return Err(Unavailable::Failed(failed("the Space is being closed")));
            };
            let is_older = ticket.number <= newest_before;
            let (first, outcome) = ticket.landing(joined, &self.shared.policy).await;
            let failure = match outcome {
                Outcome::Arrived(bytes) => return Ok(bytes),
                Outcome::Missing => Unavailable::Missing,
                Outcome::Failed(err) => Unavailable::Failed(err),
            };
            // It may have asked for the chunk before that was stored, and a flush gives content up
            // for such an answer.
            let settles_nothing = need == Need::Flush && is_older && failure.is_settled();
            let failure = if settles_nothing {
                Unavailable::Failed(failed("the chunk was asked for too early"))
            } else {
                failure
            };
            let now = Instant::now();
            let limit = self.shared.policy.limit(first, joined);
            let too_late = now >= limit;
            self.shared
                .check_retry(digest, need, failure, too_late, first)?;
            let pause = if too_late {
                backoff
            } else {
                backoff.min(limit - now)
            };
            tokio::time::sleep(pause).await;
            backoff = (backoff * 2).min(Duration::from_millis(COLD_READ_BACKOFF_MAX_MS));
        }
    }

    /// Join the flight of `digest`, or start one. `None` once this is closed.
    fn board(&self, digest: &Blake3Digest, need: Need) -> Option<Ticket> {
        let mut state = self.shared.state();
        if state.closed {
            return None;
        }
        if !state.is_flying(digest) {
            Shared::launch(
                &self.shared,
                &mut state,
                digest,
                FetchIntent::foreground(),
                None,
            );
        }
        let State { flights, cold, .. } = &mut *state;
        let entry = flights.get_mut(digest)?;
        entry.flushes += usize::from(need == Need::Flush);
        if !entry.intent.is_foreground() {
            entry.intent.raise();
            if matches!(*entry.progress.borrow(), Progress::Running(_)) {
                // For those who wait for it, the time begins now.
                Cold::begin(cold, digest, self.shared.policy);
            }
        }
        Some(Ticket {
            shared: Arc::clone(&self.shared),
            digest: *digest,
            number: entry.number,
            need,
            progress: entry.progress.clone(),
        })
    }
}

impl Cold {
    /// When the first flight of `digest` began, which is now if there was none lately.
    fn begin(
        cold: &mut BTreeMap<Blake3Digest, Self>,
        digest: &Blake3Digest,
        policy: ColdReadPolicy,
    ) -> Instant {
        let now = Instant::now();
        let new = || Self {
            first: now,
            last: now,
            arrived: false,
        };
        let chunk = cold.entry(*digest).or_insert_with(new);
        if chunk.arrived || chunk.is_old(now, policy) {
            *chunk = new();
        }
        chunk.last = now;
        assert!(chunk.first <= now);
        chunk.first
    }

    fn is_old(&self, now: Instant, policy: ColdReadPolicy) -> bool {
        now.duration_since(self.last) >= policy.timeout_window * FORGET_COLD_AFTER_TIMEOUTS
    }
}

impl State {
    /// Whether a flight for `digest` waits or runs. One whose task has panicked does not count.
    fn is_flying(&self, digest: &Blake3Digest) -> bool {
        let entry = self.flights.get(digest);
        entry.is_some_and(|entry| entry.progress.has_changed().is_ok())
    }

    /// Forget that `digest` was cold. Returns whether it was.
    fn take_cold(&mut self, digest: &Blake3Digest) -> bool {
        self.cold.remove(digest).is_some()
    }

    fn prune_cold(&mut self, policy: ColdReadPolicy) {
        if self.cold.len() >= self.prune_at.max(COLD_PRUNE_MIN) {
            let now = Instant::now();
            self.cold.retain(|_, chunk| !chunk.is_old(now, policy));
            self.prune_at = self.cold.len() * 2;
        }
    }
}

impl Waiting for Shared {
    fn waiting(&self) -> Vec<Blake3Digest> {
        let state = self.state();
        let waiting = state.flights.iter();
        let waiting = waiting.filter(|(_, entry)| entry.intent.is_waiting());
        let mut waiting: Vec<_> = waiting.map(|(digest, at)| (at.number, *digest)).collect();
        drop(state);
        waiting.sort_unstable_by_key(|(number, _)| *number);
        waiting.truncate(PACKED_READ_CANDIDATES_MAX);
        waiting.into_iter().map(|(_, digest)| digest).collect()
    }

    fn intent(&self, digest: &Blake3Digest) -> Option<FetchIntent> {
        let state = self.state();
        state.flights.get(digest).map(|entry| entry.intent.clone())
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Queue a flight for each of `digests`, which asks no source before `first` has ended.
    fn prefetch(
        shared: &Arc<Self>,
        state: &mut State,
        digests: &[Blake3Digest],
        first: Option<&watch::Receiver<Progress>>,
    ) {
        for digest in digests {
            let waiting = state.flights.values();
            let waiting = waiting.filter(|entry| !entry.intent.is_foreground());
            if waiting.count() >= HYDRATION_PREFETCH_QUEUED_MAX {
                debug!("enough chunks wait for prefetch; the rest is read when needed");
                return;
            }
            if !state.closed && !state.is_flying(digest) {
                Self::launch(
                    shared,
                    state,
                    digest,
                    FetchIntent::prefetch(),
                    first.cloned(),
                );
            }
        }
    }

    /// Spawn a flight for `digest`, which has none. If it is a prefetch, it asks no source before
    /// `first` has ended.
    fn launch(
        shared: &Arc<Self>,
        state: &mut State,
        digest: &Blake3Digest,
        intent: FetchIntent,
        first: Option<watch::Receiver<Progress>>,
    ) {
        assert!(!state.closed);
        state.next_number += 1;
        let number = state.next_number;
        let (sender, progress) = watch::channel(Progress::Queued);
        let aborted = Arc::new(Mutex::new(false));
        let others: Weak<Self> = Arc::downgrade(shared);
        let flight = Flight {
            shared: Arc::clone(shared),
            digest: *digest,
            number,
            intent: intent.among(others),
            progress: sender,
            aborted: Arc::clone(&aborted),
            first,
            _wanted: intent.changes(),
        };
        let entry = Entry {
            number,
            intent,
            progress,
            flushes: 0,
            aborted,
            task: tokio::spawn(flight.run()).abort_handle(),
        };
        state.flights.insert(*digest, entry);
    }

    /// Abort the flights that `unwanted` picks. Returns the progress of each.
    fn abort(&self, unwanted: impl Fn(&Entry) -> bool) -> Vec<watch::Receiver<Progress>> {
        let ended: Vec<Entry> = {
            let mut state = self.state();
            let ended = state.flights.extract_if(|_, entry| unwanted(entry));
            ended.map(|(_, entry)| entry).collect()
        };
        let stop = |entry: Entry| {
            // Waits for a write that has begun.
            *lock(&entry.aborted) = true;
            entry.task.abort();
            entry.progress
        };
        ended.into_iter().map(stop).collect()
    }

    /// After a flight has failed: `Ok` to start another, or what to tell the caller.
    fn check_retry(
        &self,
        digest: &Blake3Digest,
        need: Need,
        failure: Unavailable,
        too_late: bool,
        first: Instant,
    ) -> std::result::Result<(), Unavailable> {
        let is_read = need == Need::Read;
        if is_read && first.elapsed() < self.policy.jukebox_window {
            return Err(Unavailable::NotYet);
        }
        let hopeless = !is_read && failure.is_settled();
        if !too_late && !hopeless {
            return Ok(());
        }
        if self.hydrator.may_still_find(digest) {
            return if is_read && !self.policy.holds_replies() {
                Err(Unavailable::NotYet)
            } else {
                Ok(())
            };
        }
        self.state().take_cold(digest);
        warn!(chunk = %digest.to_hex(), cause = ?failure, "a cold chunk cannot be read");
        self.hydrator.read_failed(digest);
        Err(failure)
    }
}

/// The task of one flight.
struct Flight {
    shared: Arc<Shared>,
    digest: Blake3Digest,
    number: u64,
    intent: FetchIntent,
    progress: watch::Sender<Progress>,
    aborted: Arc<Mutex<bool>>,
    /// The flight of a read that comes before this prefetch.
    first: Option<watch::Receiver<Progress>>,
    /// Shows that the chunk is still wanted, from the moment on in which others see the flight.
    _wanted: Changes,
}

impl Flight {
    async fn run(self) {
        let (first, outcome) = tokio::select! {
            biased;
            // Verified by whoever has brought it.
            bytes = self.intent.delivered() => {
                self.keep(&bytes);
                (Instant::now(), Outcome::Arrived(bytes))
            }
            ended = self.fetch() => ended,
        };
        self.end(first, outcome);
    }

    /// Ask for the chunk itself. Returns when its first flight began, too.
    async fn fetch(&self) -> (Instant, Outcome) {
        let mut prefetch_place = self.prefetch_place().await;
        let places = Arc::clone(&self.shared.places);
        // The semaphores are never closed.
        let _place = places.acquire_owned().await;
        let first = self.begin();
        let limit = self.shared.policy.limit(first, Instant::now());
        if let Ok(Some(cached)) = self.shared.store.get_cached_chunk(&self.digest) {
            return (first, Outcome::Arrived(Arc::new(cached)));
        }
        let hydrator = Arc::clone(&self.shared.hydrator);
        let mut fetch = hydrator.fetch_chunk(&self.digest, &self.intent);
        let fetched = loop {
            tokio::select! {
                biased;
                fetched = &mut fetch => break Some(fetched),
                () = tokio::time::sleep_until(limit) => break None,
                () = self.intent.raised(), if prefetch_place.is_some() => prefetch_place = None,
            }
        };
        drop(fetch);
        let outcome = match fetched {
            Some(Ok(Some(bytes))) if Blake3Digest::hash(&bytes) == self.digest => {
                self.keep(&bytes);
                Outcome::Arrived(Arc::new(bytes))
            }
            Some(Ok(Some(bytes))) => Outcome::Failed(Arc::new(SpaceError::IntegrityMismatch {
                expected: self.digest.to_hex(),
                actual: Blake3Digest::hash(&bytes).to_hex(),
            })),
            Some(Ok(None)) => Outcome::Missing,
            Some(Err(err)) => Outcome::Failed(Arc::new(err)),
            None => Outcome::Failed(failed("no source answered in time")),
        };
        (first, outcome)
    }

    /// Take one of the places for prefetch, or `None` as soon as somebody waits for the chunk. No
    /// place is taken while the chunk comes along with the request of another flight, or before
    /// the read that comes first has its chunk.
    async fn prefetch_place(&self) -> Option<OwnedSemaphorePermit> {
        let mut changes = self.intent.changes();
        let mut first = self.first.clone();
        loop {
            let is_riding = self.intent.ride().is_some();
            let places = Arc::clone(&self.shared.prefetch_places);
            tokio::select! {
                biased;
                () = self.intent.raised() => return None,
                () = ended(first.as_mut()), if first.is_some() => first = None,
                place = places.acquire_owned(), if !is_riding && first.is_none() => {
                    if self.intent.ride().is_none() {
                        return place.ok();
                    }
                }
                () = changes.next() => {}
            }
        }
    }

    /// Note that the flight has a place now. Returns when the chunk's first flight began.
    fn begin(&self) -> Instant {
        let mut state = self.shared.state();
        let policy = self.shared.policy;
        state.prune_cold(policy);
        let first = if self.intent.is_foreground() {
            Cold::begin(&mut state.cold, &self.digest, policy)
        } else {
            Instant::now()
        };
        self.progress.send_replace(Progress::Running(first));
        first
    }

    /// Store the chunk in the cache, unless the flight was aborted.
    ///
    /// Those who wait get the chunk also if it cannot be stored.
    fn keep(&self, bytes: &[u8]) {
        let aborted = lock(&self.aborted);
        if *aborted {
            return;
        }
        let origin = if self.intent.is_foreground() {
            ChunkOrigin::Read
        } else {
            ChunkOrigin::Prefetch
        };
        let store = &self.shared.store;
        if let Err(err) = store.put_cached_chunk(&self.digest, bytes, origin) {
            warn!(chunk = %self.digest.to_hex(), error = %err, "a chunk is not cached");
        }
    }

    /// Remove the entry and wake everybody who waits. Nobody can join in between.
    fn end(self, first: Instant, outcome: Outcome) {
        let mut state = self.shared.state();
        if let Some(chunk) = state.cold.get_mut(&self.digest) {
            chunk.last = Instant::now();
            chunk.arrived = matches!(outcome, Outcome::Arrived(_));
        }
        let flights = &mut state.flights;
        if flights.get(&self.digest).map(|entry| entry.number) == Some(self.number) {
            flights.remove(&self.digest);
        }
        self.progress.send_replace(Progress::Ended(first, outcome));
    }
}

/// Wait until the flight with this progress is over.
async fn ended(progress: Option<&mut watch::Receiver<Progress>>) {
    if let Some(progress) = progress {
        // An error says that it was aborted.
        let _ = progress
            .wait_for(|at| matches!(at, Progress::Ended(..)))
            .await;
    }
}

/// A place in the waiting room of one flight.
struct Ticket {
    shared: Arc<Shared>,
    digest: Blake3Digest,
    number: u64,
    need: Need,
    progress: watch::Receiver<Progress>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.need == Need::Flush {
            let mut state = self.shared.state();
            let entry = state.flights.get_mut(&self.digest);
            if let Some(entry) = entry.filter(|entry| entry.number == self.number) {
                assert!(entry.flushes > 0);
                entry.flushes -= 1;
            }
        }
    }
}

impl Ticket {
    /// Wait until the flight ends, or the limit of the one who waits since `joined` passes.
    /// Waiting for a place does not count. Returns when the chunk's first flight began, too.
    async fn landing(mut self, joined: Instant, policy: &ColdReadPolicy) -> (Instant, Outcome) {
        loop {
            let now = self.progress.borrow_and_update().clone();
            let first = match now {
                Progress::Queued => None,
                Progress::Running(first) => Some(first),
                Progress::Ended(first, outcome) => return (first, outcome),
            };
            let next = self.progress.changed();
            let changed = match first {
                None => next.await.is_ok(),
                Some(first) => tokio::time::timeout_at(policy.limit(first, joined), next)
                    .await
                    .is_ok_and(|changed| changed.is_ok()),
            };
            if !changed {
                let reason = "the fetch was stopped, or no source answered in time";
                let first = first.unwrap_or_else(Instant::now);
                return (first, Outcome::Failed(failed(reason)));
            }
        }
    }
}

/// Run what `next` hands out, up to `window` at the same time, and pass the results to `take` in
/// the order in which they were handed out. Ends with the first failure.
pub(crate) async fn in_order<F, T, E>(
    window: usize,
    mut next: impl FnMut() -> Option<F>,
    mut take: impl FnMut(T) -> std::result::Result<(), E>,
) -> std::result::Result<(), E>
where
    F: Future<Output = std::result::Result<T, E>>,
{
    assert!(window > 0);
    let mut running: VecDeque<(Pin<Box<F>>, Option<T>)> = VecDeque::new();
    poll_fn(|cx| loop {
        while running.len() < window {
            let Some(work) = next() else { break };
            running.push_back((Box::pin(work), None));
        }
        if running.is_empty() {
            return Poll::Ready(Ok(()));
        }
        for (work, done) in running.iter_mut().filter(|(_, done)| done.is_none()) {
            match work.as_mut().poll(cx) {
                Poll::Ready(Ok(result)) => *done = Some(result),
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => {}
            }
        }
        let before = running.len();
        while let Some(result) = running.front_mut().and_then(|(_, done)| done.take()) {
            running.pop_front();
            if let Err(err) = take(result) {
                return Poll::Ready(Err(err));
            }
        }
        if running.len() == before {
            return Poll::Pending;
        }
    })
    .await
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
