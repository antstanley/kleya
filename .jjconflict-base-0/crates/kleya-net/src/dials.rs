//! Bounded queues of unauthenticated connections and QUIC Retry `DoS` defense.
//!
//! A full queue drops the oldest entry of the source that holds the most, and no entry outlives
//! the age limit of its queue. Sources are relay-vouched `EndpointId`s, validated IPv4 addresses
//! and validated IPv6 `/48` prefixes. Held `kleya/core/1` connections (at most 256, none past the
//! 6-second dial bound) are greeted by a scheduler that is fair to each source as well.

use iroh::{
    endpoint::{Incoming, IncomingAddr},
    EndpointId,
};
use kleya_core::limits::{FAILED_DIALS_PERIOD_SECONDS, FAILED_DIALS_PER_SOURCE_MAX};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Maximum concurrent greetings per admission window.
pub const GREETING_MAX: usize = 64;
/// Unanswered dials older than the service's 6-second dial bound are stale.
pub const STALE_DIAL_TIMEOUT: Duration = Duration::from_secs(6);
/// Maximum unanswered dials held while no waiter claims them.
pub const WAITING_DIALS_MAX: usize = 256;
/// Grace period a greeting keeps before yielding to a waiting dial.
pub const GREETING_GRACE: Duration = Duration::from_secs(2);
/// Per-source concurrent greeting share before yielding immediately.
pub const SOURCE_SHARE_MAX: usize = 16;
/// Application close code for a peer that is not, or not in time, authenticated.
pub(crate) const UNAUTHORIZED_CLOSE_CODE: u32 = 4;
const FAILED_DIALS_PERIOD: Duration = Duration::from_secs(FAILED_DIALS_PERIOD_SECONDS);
const BURST: u32 = 256;
const PACE: Duration = Duration::from_millis(16);
const RECHECK: Duration = Duration::from_millis(100);
const SOURCES_TRACKED_MAX: usize = 4096;
const IPV6_SITE_PREFIX_BITS: u32 = 48;

const _: () = assert!(STALE_DIAL_TIMEOUT.as_secs() < 30);
const _: () = assert!(GREETING_GRACE.as_secs() * 2 < STALE_DIAL_TIMEOUT.as_secs());
const _: () = assert!(SOURCE_SHARE_MAX * 4 == GREETING_MAX);
const _: () = assert!(BURST as usize == WAITING_DIALS_MAX);

/// Unauthenticated source identity of an incoming dial.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    /// Relay-vouched peer `EndpointId` bytes.
    Relay([u8; 32]),
    /// Validated IPv4 address or IPv6 `/48` prefix.
    Net(IpAddr),
    /// Any other address variant.
    Other,
}

impl Source {
    /// Classify an `iroh` incoming address into its fairness bucket.
    #[must_use]
    pub fn of(addr: &IncomingAddr) -> Self {
        match addr {
            IncomingAddr::Relay { endpoint_id, .. } => Self::Relay(*endpoint_id.as_bytes()),
            IncomingAddr::Ip(sock) => match sock.ip().to_canonical() {
                IpAddr::V6(ip) => {
                    let site = u128::from(ip) & (u128::MAX << (u128::BITS - IPV6_SITE_PREFIX_BITS));
                    Self::Net(IpAddr::V6(Ipv6Addr::from(site)))
                }
                ip @ IpAddr::V4(_) => Self::Net(ip),
            },
            _ => Self::Other,
        }
    }
}

/// An entry of a queue, abstract so that fairness is deterministically testable.
pub trait Dial {
    /// End the connection or the attempt because its place in the queue is lost.
    fn ignore(self);
}

impl Dial for Incoming {
    fn ignore(self) {
        Incoming::ignore(self);
    }
}

impl Dial for iroh::endpoint::Connection {
    fn ignore(self) {
        self.close(UNAUTHORIZED_CLOSE_CODE.into(), b"dropped");
    }
}

/// Stops the task that completes a QUIC handshake.
impl Dial for CancellationToken {
    fn ignore(self) {
        self.cancel();
    }
}

/// Apply QUIC Retry validation to direct IP dials before admitting them into [`Held`].
/// Returns `Some((source, incoming))` when admitted, or `None` if a Retry packet was sent
/// or the dial was dropped.
#[must_use]
pub fn admit_or_retry(incoming: Incoming) -> Option<(Source, Incoming)> {
    let from = incoming.remote_addr();
    if matches!(from, IncomingAddr::Ip(_)) && !incoming.remote_addr_validated() {
        if let Err(refused) = incoming.retry() {
            refused.into_incoming().ignore();
        }
        return None;
    }
    Some((Source::of(&from), incoming))
}

/// One entry of a [`Held`] queue.
pub struct Entry<D> {
    id: u64,
    /// Arrival timestamp.
    pub at: Instant,
    /// Source bucket.
    pub source: Source,
    passed: bool,
    /// Underlying dial handle.
    pub dial: D,
}

/// Bounded queue of unauthenticated connections with per-source fair eviction.
pub struct Held<D> {
    /// Queued dials oldest first.
    pub dials: VecDeque<Entry<D>>,
    counts: HashMap<Source, usize>,
    places_max: usize,
    age_max: Duration,
    next_id: u64,
}

impl<D: Dial> Held<D> {
    /// An empty queue of at most `places_max` entries, none of which reaches the age `age_max`.
    #[must_use]
    pub fn new(places_max: usize, age_max: Duration) -> Self {
        assert!(places_max > 0);
        assert!(!age_max.is_zero());
        Self {
            dials: VecDeque::new(),
            counts: HashMap::new(),
            places_max,
            age_max,
            next_id: 0,
        }
    }

    /// Drop the entries that have reached the age limit at `now`.
    pub fn prune(&mut self, now: Instant) {
        let age_max = self.age_max;
        let stale = |e: &Entry<D>| now.saturating_duration_since(e.at) >= age_max;
        while self.dials.front().is_some_and(stale) {
            self.drop_at(0);
        }
        debug_assert!(self.dials.len() <= self.places_max);
    }

    /// Evict the oldest entries of the largest source until at most `keep` remain.
    fn evict(&mut self, keep: usize) {
        while self.dials.len() > keep {
            let most = self.counts.values().copied().max().unwrap_or(0);
            let at = self
                .dials
                .iter()
                .position(|e| self.counts.get(&e.source) == Some(&most));
            self.drop_at(at.unwrap_or(0));
        }
        debug_assert!(self.dials.len() <= keep);
    }

    fn drop_at(&mut self, at: usize) {
        if let Some(old) = self.take(at) {
            old.dial.ignore();
        }
    }

    /// Remove and return the held dial at index `at`.
    pub fn take(&mut self, at: usize) -> Option<Entry<D>> {
        let entry = self.dials.remove(at)?;
        if let Some(count) = self.counts.get_mut(&entry.source) {
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&entry.source);
            }
        }
        Some(entry)
    }

    fn take_id(&mut self, id: u64) -> Option<Entry<D>> {
        let at = self.dials.iter().position(|e| e.id == id)?;
        self.take(at)
    }

    /// Admit a new entry, evicting fairly if the queue is full, and return its number.
    pub fn hold(&mut self, at: Instant, source: Source, dial: D) -> u64 {
        self.prune(at);
        self.evict(self.places_max - 1);
        let mut ahead = self
            .dials
            .iter_mut()
            .filter(|e| e.source == source && !e.passed);
        let oldest = ahead.next();
        if ahead.count() + 1 >= GREETING_MAX {
            if let Some(oldest) = oldest {
                oldest.passed = true;
            }
        }
        *self.counts.entry(source.clone()).or_insert(0) += 1;
        let id = self.next_id;
        self.next_id += 1;
        self.dials.push_back(Entry {
            id,
            at,
            source,
            passed: false,
            dial,
        });
        assert!(self.dials.len() <= self.places_max);
        id
    }
}

/// A [`Held`] queue whose entries leave when the owner of their [`Place`] says so.
pub(crate) struct Queue<D: Dial>(Arc<Mutex<Held<D>>>);

impl<D: Dial> Queue<D> {
    pub(crate) fn new(places_max: usize, age_max: Duration) -> Self {
        Self(Arc::new(Mutex::new(Held::new(places_max, age_max))))
    }

    fn lock(&self) -> MutexGuard<'_, Held<D>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Admit a new entry, evicting fairly if the queue is full.
    pub(crate) fn enter(&self, source: Source, dial: D) -> Place<D> {
        let id = self.lock().hold(Instant::now(), source, dial);
        Place {
            queue: Self(Arc::clone(&self.0)),
            id,
        }
    }

    /// Drop the entries that have reached the age limit at `now`.
    pub(crate) fn prune(&self, now: Instant) {
        self.lock().prune(now);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().dials.len()
    }
}

/// One entry of a [`Queue`]. Dropping it removes the entry and leaves the connection as it is.
pub(crate) struct Place<D: Dial> {
    queue: Queue<D>,
    id: u64,
}

impl<D: Dial> Place<D> {
    /// Leave the queue. `false` means that the entry was already evicted or too old, and that the
    /// queue has ended the connection.
    pub(crate) fn leave(self) -> bool {
        self.release()
    }

    fn release(&self) -> bool {
        // The connection may close when it is dropped, which needs no lock.
        let entry = self.queue.lock().take_id(self.id);
        entry.is_some()
    }
}

impl<D: Dial> Drop for Place<D> {
    fn drop(&mut self) {
        self.release();
    }
}

/// Dials of one source that ended unauthenticated since `since`.
struct Failed {
    since: Instant,
    count: u32,
}

/// Counts the dials of each source that end unauthenticated.
///
/// Such a connection has left every [`Queue`], but the QUIC library keeps it until its closing
/// period is over, so the queues alone do not bound the memory that a fast dialer takes.
#[derive(Clone, Default)]
pub(crate) struct Attempts(Arc<Mutex<HashMap<Source, Failed>>>);

impl Attempts {
    fn lock(&self) -> MutexGuard<'_, HashMap<Source, Failed>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `source` may dial at `now`: fewer than [`FAILED_DIALS_PER_SOURCE_MAX`] of its
    /// dials have failed in the current period.
    pub(crate) fn admits(&self, source: &Source, now: Instant) -> bool {
        self.lock().get(source).is_none_or(|failed| {
            failed.count < FAILED_DIALS_PER_SOURCE_MAX || is_over(failed.since, now)
        })
    }

    /// Follow one dial of `source`.
    pub(crate) fn begin(&self, source: Source) -> Attempt {
        Attempt {
            attempts: self.clone(),
            source: Some(source),
        }
    }

    /// Forget the sources whose period is over at `now`.
    pub(crate) fn prune(&self, now: Instant) {
        self.lock().retain(|_, failed| !is_over(failed.since, now));
    }

    /// Failed dials of each source in its current period.
    #[cfg(test)]
    pub(crate) fn failed(&self) -> Vec<(Source, u32)> {
        let sources = self.lock();
        let counts = sources.iter().map(|(source, f)| (source.clone(), f.count));
        counts.collect()
    }

    fn fail(&self, source: Source, now: Instant) {
        let mut sources = self.lock();
        if sources.len() >= SOURCES_TRACKED_MAX && !sources.contains_key(&source) {
            return;
        }
        let fresh = || Failed {
            since: now,
            count: 0,
        };
        let failed = sources.entry(source).or_insert_with(fresh);
        if is_over(failed.since, now) {
            *failed = fresh();
        }
        failed.count = failed.count.saturating_add(1);
        assert!(failed.count > 0);
        if failed.count == FAILED_DIALS_PER_SOURCE_MAX {
            tracing::debug!("ignoring a source whose dials keep ending unauthenticated");
        }
    }
}

fn is_over(since: Instant, now: Instant) -> bool {
    now.saturating_duration_since(since) >= FAILED_DIALS_PERIOD
}

/// One dial. Dropping it counts the dial as failed.
pub(crate) struct Attempt {
    attempts: Attempts,
    source: Option<Source>,
}

impl Attempt {
    /// The peer is authenticated, so the dial does not count.
    pub(crate) fn succeed(mut self) {
        self.source = None;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(source) = self.source.take() {
            self.attempts.fail(source, Instant::now());
        }
    }
}

struct Flight<T> {
    began: Instant,
    turn: u64,
    source: Source,
    wanted: bool,
    task: T,
}

/// Scheduling decision for the next greeting slot.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Begin greeting `dial`, optionally cancelling the in-flight greeting at `instead`.
    Start {
        /// Index into [`Held::dials`].
        dial: usize,
        /// Optional index into [`Places`] to abort first.
        instead: Option<usize>,
        /// Whether this dial matched the wanted paired relay identity.
        wanted: bool,
    },
    /// Wait until the optional deadline or next arrival.
    Wait(Option<Instant>),
}

struct Next {
    rank: (bool, bool, bool, Duration),
    place: (bool, usize),
    tally: Tally,
    dial: usize,
    wanted: bool,
}

#[derive(Clone, Copy, Default)]
struct Tally {
    flying: usize,
    used: Duration,
    stalled: bool,
    turn: u64,
}

impl Tally {
    fn add(&mut self, held: Duration, turn: u64) {
        self.used += held;
        self.stalled |= held >= GREETING_GRACE;
        self.turn = self.turn.max(turn);
    }
}

/// Concurrent greeting scheduler enforcing burst/pace limits and per-source fairness.
pub struct Places<T> {
    flights: VecDeque<Flight<T>>,
    ended: HashMap<Source, Tally>,
    paced: Instant,
    begun: u64,
}

impl<T> Places<T> {
    /// Construct a fresh greeting scheduler at `now`.
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            flights: VecDeque::new(),
            ended: HashMap::new(),
            paced: now,
            begun: 0,
        }
    }

    /// Reclaim completed greetings and charge their elapsed place time.
    pub fn retain(&mut self, now: Instant, mut alive: impl FnMut(&T) -> bool) {
        let mut finished = Vec::new();
        self.flights.retain(|flight| {
            let keep = alive(&flight.task);
            if !keep {
                finished.push((flight.source.clone(), flight.began, flight.turn));
            }
            keep
        });
        for (source, began, turn) in finished {
            self.charge(source, now.saturating_duration_since(began), turn);
        }
    }

    fn charge(&mut self, source: Source, held: Duration, turn: u64) {
        if self.ended.len() < SOURCES_TRACKED_MAX || self.ended.contains_key(&source) {
            self.ended.entry(source).or_default().add(held, turn);
        }
    }

    fn flying(&self, now: Instant) -> HashMap<&Source, Tally> {
        let mut flying = HashMap::new();
        for flight in &self.flights {
            let tally = flying
                .entry(&flight.source)
                .or_insert_with(|| self.ended.get(&flight.source).copied().unwrap_or_default());
            tally.flying += 1;
            tally.add(now.saturating_duration_since(flight.began), flight.turn);
        }
        flying
    }

    fn tally(&self, flying: &HashMap<&Source, Tally>, source: &Source) -> Tally {
        flying
            .get(source)
            .or_else(|| self.ended.get(source))
            .copied()
            .unwrap_or_default()
    }

    fn ranked<D>(
        &self,
        held: &Held<D>,
        want: Option<&EndpointId>,
        admits: impl Fn(&D) -> bool,
        flying: &HashMap<&Source, Tally>,
    ) -> Vec<Next> {
        let mut first: HashMap<&Source, Next> = HashMap::new();
        for (at, entry) in held.dials.iter().enumerate() {
            let wanted = match (&entry.source, want) {
                (Source::Relay(id), Some(want)) if id != want.as_bytes() => continue,
                (Source::Relay(_), Some(_)) => true,
                _ => false,
            };
            if !admits(&entry.dial) {
                continue;
            }
            let order = if entry.passed { usize::MAX - at } else { at };
            let place = (entry.passed, order);
            let next = first.entry(&entry.source).or_insert_with(|| {
                let tally = self.tally(flying, &entry.source);
                let beyond = tally.flying >= SOURCE_SHARE_MAX;
                Next {
                    rank: (!wanted, beyond, tally.stalled, tally.used),
                    place,
                    tally,
                    dial: at,
                    wanted,
                }
            });
            if place < next.place {
                (next.place, next.dial) = (place, at);
            }
        }
        let mut ranked: Vec<_> = first.into_values().collect();
        ranked.sort_unstable_by_key(|next| (next.rank, next.place));
        ranked
    }

    fn yielding(
        &self,
        source: &Source,
        mine: Tally,
        wanted: bool,
        had: &[Tally],
        now: Instant,
    ) -> std::result::Result<usize, Option<Instant>> {
        let mut gives: Option<(Duration, Duration, usize)> = None;
        let mut due: Option<Instant> = None;
        let flights = self.flights.iter().zip(had).enumerate();
        for (at, (flight, &theirs)) in flights.filter(|(_, (f, _))| !f.wanted) {
            let other = &flight.source != source;
            let within = other && mine.flying < SOURCE_SHARE_MAX;
            let beyond = within && theirs.flying > SOURCE_SHARE_MAX;
            let stalled = within && !mine.stalled && theirs.stalled;
            let graced = flight.began + GREETING_GRACE;
            let behind = mine.used.saturating_sub(theirs.used);
            let fewer = !other || mine.flying < theirs.flying;
            if wanted || beyond || stalled || (fewer && graced <= now && behind.is_zero()) {
                let age = now.saturating_duration_since(flight.began);
                if gives.is_none_or(|(used, oldest, _)| (theirs.used, age) > (used, oldest)) {
                    gives = Some((theirs.used, age, at));
                }
                continue;
            }
            let gains = behind / u32::try_from(theirs.flying).unwrap_or(u32::MAX);
            let level = if behind.is_zero() {
                now
            } else {
                now + gains.max(RECHECK)
            };
            let when = if within && !mine.stalled {
                Some(graced)
            } else if fewer {
                Some(graced.max(level))
            } else {
                None
            };
            due = due.into_iter().chain(when).min();
        }
        gives.map(|(.., at)| at).ok_or(due)
    }

    /// Decide which held dial (if any) of those that `admits` selects should begin greeting at
    /// `now`. The others stay as they are.
    #[must_use]
    pub fn plan<D>(
        &self,
        held: &Held<D>,
        want: Option<&EndpointId>,
        admits: impl Fn(&D) -> bool,
        now: Instant,
    ) -> Plan {
        let ahead = self.paced.saturating_duration_since(now);
        let spare = PACE * (BURST - 1);
        if let Some(early) = ahead.checked_sub(spare).filter(|early| !early.is_zero()) {
            let waits = !held.dials.is_empty();
            return Plan::Wait(waits.then_some(now + early));
        }
        let last = ahead + PACE > spare;
        let flying = self.flying(now);
        let had: Vec<Tally> = self.flights.iter().map(|f| flying[&f.source]).collect();
        let mut turn: Option<(u64, Plan)> = None;
        let mut due = None;
        for next in self.ranked(held, want, admits, &flying) {
            let instead = if self.flights.len() < GREETING_MAX {
                None
            } else {
                let source = &held.dials[next.dial].source;
                match self.yielding(source, next.tally, next.wanted, &had, now) {
                    Ok(at) => Some(at),
                    Err(when) => {
                        due = when;
                        break;
                    }
                }
            };
            let start = Plan::Start {
                dial: next.dial,
                instead,
                wanted: next.wanted,
            };
            if next.wanted || !last {
                return start;
            }
            if turn
                .as_ref()
                .is_none_or(|(least, _)| next.tally.turn < *least)
            {
                turn = Some((next.tally.turn, start));
            }
        }
        turn.map_or(Plan::Wait(due), |(_, start)| start)
    }

    /// Remove the in-flight greeting at `at` and return its task handle.
    pub fn remove(&mut self, at: usize, now: Instant) -> Option<T> {
        let flight = self.flights.remove(at)?;
        let held = now.saturating_duration_since(flight.began);
        self.charge(flight.source, held, flight.turn);
        Some(flight.task)
    }

    /// Record a newly started greeting task.
    pub fn begin(&mut self, source: Source, wanted: bool, task: T, now: Instant) {
        self.paced = self.paced.max(now) + PACE;
        self.begun += 1;
        self.flights.push_back(Flight {
            began: now,
            turn: self.begun,
            source,
            wanted,
            task,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::limits::{
        HANDSHAKING_DIALS_MAX, SESSION_AUTH_TIMEOUT_SECONDS, UNAUTHENTICATED_SESSIONS_MAX,
    };
    use std::net::Ipv4Addr;

    struct DummyDial;
    impl Dial for DummyDial {
        fn ignore(self) {}
    }

    /// Counts how often a queue ended it.
    #[derive(Clone, Default)]
    struct Ended(Arc<Mutex<usize>>);
    impl Dial for Ended {
        fn ignore(self) {
            *self.0.lock().unwrap() += 1;
        }
    }
    impl Ended {
        fn count(&self) -> usize {
            *self.0.lock().unwrap()
        }
    }

    /// Places and age limit of every queue.
    const QUEUES: [(usize, u64); 3] = [
        (HANDSHAKING_DIALS_MAX, 6),
        (WAITING_DIALS_MAX, 6),
        (UNAUTHENTICATED_SESSIONS_MAX, SESSION_AUTH_TIMEOUT_SECONDS),
    ];

    fn host(last: u8) -> Source {
        Source::Net(IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)))
    }

    #[test]
    fn each_queue_is_bounded_and_a_quiet_source_survives_a_flood() {
        let now = Instant::now();
        for (places, age) in QUEUES {
            let mut held = Held::new(places, Duration::from_secs(age));
            let (quiet, noisy) = (Ended::default(), Ended::default());
            held.hold(now, host(1), quiet.clone());
            for _ in 1..places - 1 {
                held.hold(now, host(2), noisy.clone());
            }
            assert_eq!((held.dials.len(), noisy.count()), (places - 1, 0));
            held.hold(now, host(2), noisy.clone());
            assert_eq!((held.dials.len(), noisy.count()), (places, 0));
            for evicted in 1..=places {
                held.hold(now, host(2), noisy.clone());
                assert_eq!((held.dials.len(), noisy.count()), (places, evicted));
            }
            assert_eq!(quiet.count(), 0);
            assert!(held.dials.iter().any(|e| e.source == host(1)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn each_queue_drops_an_entry_at_its_age_limit_without_new_arrivals() {
        for (places, age) in QUEUES {
            let queue = Queue::new(places, Duration::from_secs(age));
            let ended = Ended::default();
            let _place = queue.enter(host(1), ended.clone());
            tokio::time::advance(Duration::from_millis(age * 1_000 - 1)).await;
            queue.prune(Instant::now());
            assert_eq!((queue.len(), ended.count()), (1, 0));
            tokio::time::advance(Duration::from_millis(1)).await;
            queue.prune(Instant::now());
            assert_eq!((queue.len(), ended.count()), (0, 1));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn source_whose_dials_keep_failing_is_ignored_until_its_period_ends() {
        let attempts = Attempts::default();
        for _ in 0..2 * FAILED_DIALS_PER_SOURCE_MAX {
            attempts.begin(host(1)).succeed();
        }
        assert_eq!(attempts.failed(), []);
        for failed in 0..FAILED_DIALS_PER_SOURCE_MAX {
            assert!(attempts.admits(&host(1), Instant::now()), "{failed} failed");
            drop(attempts.begin(host(1)));
        }
        assert!(!attempts.admits(&host(1), Instant::now()));
        assert!(attempts.admits(&host(2), Instant::now()));

        let almost = Duration::from_millis(FAILED_DIALS_PERIOD_SECONDS * 1_000 - 1);
        tokio::time::advance(almost).await;
        attempts.prune(Instant::now());
        assert!(!attempts.admits(&host(1), Instant::now()));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(attempts.admits(&host(1), Instant::now()));
        drop(attempts.begin(host(1)));
        assert_eq!(attempts.failed(), [(host(1), 1)]);
        attempts.prune(Instant::now() + FAILED_DIALS_PERIOD);
        assert_eq!(attempts.failed(), []);
    }

    #[test]
    fn failed_dials_are_counted_for_a_bounded_number_of_sources() {
        let attempts = Attempts::default();
        let relay = |n: usize| {
            let mut id = [0; 32];
            id[..8].copy_from_slice(&n.to_be_bytes());
            Source::Relay(id)
        };
        for n in 0..=SOURCES_TRACKED_MAX {
            drop(attempts.begin(relay(n)));
            assert_eq!(attempts.failed().len(), (n + 1).min(SOURCES_TRACKED_MAX));
        }
        drop(attempts.begin(relay(0)));
        assert!(attempts.failed().contains(&(relay(0), 2)));
        assert!(attempts.admits(&relay(SOURCES_TRACKED_MAX), Instant::now()));
    }

    #[test]
    fn a_place_ends_nothing_when_it_leaves_and_tells_when_it_was_lost() {
        let queue = Queue::new(2, STALE_DIAL_TIMEOUT);
        let ended = Ended::default();
        let first = queue.enter(host(1), ended.clone());
        let second = queue.enter(host(1), ended.clone());
        drop(second);
        assert_eq!((queue.len(), ended.count()), (1, 0));
        assert!(first.leave());
        assert_eq!((queue.len(), ended.count()), (0, 0));

        let places: Vec<_> = (0..3)
            .map(|_| queue.enter(host(1), ended.clone()))
            .collect();
        assert_eq!((queue.len(), ended.count()), (2, 1));
        let held: Vec<bool> = places.into_iter().map(Place::leave).collect();
        assert_eq!(held, [false, true, true]);
        assert_eq!((queue.len(), ended.count()), (0, 1));
    }

    #[test]
    fn wanted_relay_source_preempts_flood_and_ignores_other_relays() {
        let now = Instant::now();
        let mut held = Held::new(WAITING_DIALS_MAX, STALE_DIAL_TIMEOUT);
        let want_key = iroh::SecretKey::generate().public();
        let other_key = iroh::SecretKey::generate().public();
        held.hold(now, Source::Relay(*other_key.as_bytes()), DummyDial);
        held.hold(now, Source::Relay(*want_key.as_bytes()), DummyDial);
        let places: Places<()> = Places::new(now);
        assert_eq!(
            places.plan(&held, Some(&want_key), |_| true, now),
            Plan::Start {
                dial: 1,
                instead: None,
                wanted: true,
            }
        );
    }

    #[test]
    fn dials_that_are_not_admitted_are_passed_over_within_one_source() {
        let now = Instant::now();
        let mut held = Held::new(WAITING_DIALS_MAX, STALE_DIAL_TIMEOUT);
        let ended = [(); 3].map(|()| Ended::default());
        for dial in &ended {
            held.hold(now, host(1), dial.clone());
        }
        let places: Places<()> = Places::new(now);
        let is = |at: usize| {
            let wanted = ended[at].clone();
            move |dial: &Ended| Arc::ptr_eq(&dial.0, &wanted.0)
        };
        for at in 0..ended.len() {
            let start = Plan::Start {
                dial: at,
                instead: None,
                wanted: false,
            };
            assert_eq!(places.plan(&held, None, is(at), now), start);
        }
        let nobody = places.plan(&held, None, |_| false, now);
        assert_eq!(nobody, Plan::Wait(None));
        assert_eq!(held.dials.len(), ended.len());
    }
}
