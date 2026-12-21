//! Unauthenticated held-dial fairness queue and QUIC Retry `DoS` defense.
//!
//! Holds at most 256 unanswered dials (none past the 6-second dial bound),
//! classified by relay-vouched `EndpointId`, validated IPv4 address, or
//! validated IPv6 `/48` prefix, and schedules up to 64 concurrent greetings.

use iroh::{
    endpoint::{Incoming, IncomingAddr},
    EndpointId,
};
use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv6Addr},
    time::Duration,
};
use tokio::time::Instant;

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

/// Abstract unanswered dial handle so fairness scheduling is deterministically testable.
pub trait Dial {
    /// Drop the dial without replying.
    fn ignore(self);
}

impl Dial for Incoming {
    fn ignore(self) {
        Incoming::ignore(self);
    }
}

impl Dial for iroh::endpoint::Connection {
    fn ignore(self) {
        self.close(0u32.into(), b"dropped");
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

/// One held unanswered dial entry.
pub struct Entry<D> {
    /// Arrival timestamp.
    pub at: Instant,
    /// Source bucket.
    pub source: Source,
    passed: bool,
    /// Underlying dial handle.
    pub dial: D,
}

/// Bounded queue of unanswered dials with per-source fair eviction.
pub struct Held<D> {
    /// Queued dials oldest first.
    pub dials: VecDeque<Entry<D>>,
    counts: HashMap<Source, usize>,
}

impl<D> Default for Held<D> {
    fn default() -> Self {
        Self {
            dials: VecDeque::new(),
            counts: HashMap::new(),
        }
    }
}

impl<D: Dial> Held<D> {
    /// Drop stale dials and evict oldest dials from the largest source until `<= keep` remain.
    pub fn prune(&mut self, now: Instant, keep: usize) {
        let stale = |e: &Entry<D>| now.saturating_duration_since(e.at) >= STALE_DIAL_TIMEOUT;
        while self.dials.front().is_some_and(stale) {
            self.drop_at(0);
        }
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

    /// Admit a new dial, evicting fairly if at capacity (`WAITING_DIALS_MAX`).
    pub fn hold(&mut self, at: Instant, source: Source, dial: D) {
        self.prune(at, WAITING_DIALS_MAX - 1);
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
        self.dials.push_back(Entry {
            at,
            source,
            passed: false,
            dial,
        });
        assert!(self.dials.len() <= WAITING_DIALS_MAX);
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
        flying: &HashMap<&Source, Tally>,
    ) -> Vec<Next> {
        let mut first: HashMap<&Source, Next> = HashMap::new();
        for (at, entry) in held.dials.iter().enumerate() {
            let wanted = match (&entry.source, want) {
                (Source::Relay(id), Some(want)) if id != want.as_bytes() => continue,
                (Source::Relay(_), Some(_)) => true,
                _ => false,
            };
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

    /// Decide which held dial (if any) should begin greeting at `now`.
    #[must_use]
    pub fn plan<D>(&self, held: &Held<D>, want: Option<&EndpointId>, now: Instant) -> Plan {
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
        for next in self.ranked(held, want, &flying) {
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
    use std::net::Ipv4Addr;

    struct DummyDial;
    impl Dial for DummyDial {
        fn ignore(self) {}
    }

    #[test]
    fn held_evicts_largest_source_and_preserves_quiet_source() {
        let now = Instant::now();
        let mut held = Held::default();
        let quiet = Source::Net(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
        let noisy = Source::Net(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)));
        held.hold(now, quiet.clone(), DummyDial);
        for _ in 1..=WAITING_DIALS_MAX + 50 {
            held.hold(now, noisy.clone(), DummyDial);
        }
        assert_eq!(held.dials.len(), WAITING_DIALS_MAX);
        assert!(held.dials.iter().any(|e| e.source == quiet));
    }

    #[test]
    fn wanted_relay_source_preempts_flood_and_ignores_other_relays() {
        let now = Instant::now();
        let mut held = Held::default();
        let want_key = iroh::SecretKey::generate().public();
        let other_key = iroh::SecretKey::generate().public();
        held.hold(now, Source::Relay(*other_key.as_bytes()), DummyDial);
        held.hold(now, Source::Relay(*want_key.as_bytes()), DummyDial);
        let places: Places<()> = Places::new(now);
        assert_eq!(
            places.plan(&held, Some(&want_key), now),
            Plan::Start {
                dial: 1,
                instead: None,
                wanted: true,
            }
        );
    }
}
