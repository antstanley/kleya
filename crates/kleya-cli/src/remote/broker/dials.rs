//! Which unanswered dial an invocation greets next, and which greeting gives
//! way to it. Nothing here is authenticated. A dial is known only by where it
//! came from, so the rules keep any one source from holding up the others.
use crate::remote::daemon;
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

pub(super) const GREETING: usize = 64;
// A service abandons a dial after this long. Greeting one held longer can only
// wait out the hello timeout, and enough of them fill every greeting.
pub(super) const STALE: Duration = daemon::DIAL;
pub(super) const WAITING: usize = 256;
// The transport rejects a dial it has kept unanswered for its idle timeout.
const _: () = assert!(STALE.as_secs() < 30);
// Once a greeting has run this long a waiting dial may take its place. A live
// service finishes its handshake and hello well inside it, a lost first flight
// included. A dial can wait this long and then be greeted for as long again
// before its service gives up.
pub(super) const GRACE: Duration = Duration::from_secs(2);
const _: () = assert!(GRACE.as_secs() * 2 < STALE.as_secs());
// A source keeps its grace on this many greetings. Beyond that its oldest
// gives way at once to a dial from a source that has fewer.
pub(super) const SHARE: usize = 16;
const _: () = assert!(SHARE * 4 == GREETING);
// Greetings begun in one invocation: this many at once, then one per `PACE`.
// A handshake is the daemon's largest cost for a peer it has not authenticated.
const BURST: u32 = 256;
const PACE: Duration = Duration::from_millis(16);
const _: () = assert!(BURST as usize == WAITING);
// The least wait before asking again whether a greeting may give way.
const RECHECK: Duration = Duration::from_millis(100);
// Sources remembered in one invocation. Later ones are treated as new each time.
const SOURCES: usize = 4096;
// One site commonly holds every address under an IPv6 prefix of this length.
const SITE: u32 = 48;

/// Where a dial came from, as far as anything vouches for it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Source {
    /// The relay admits a sender only under the identity it proved there.
    /// Held as bytes, since keys compare slowly by design and these are
    /// compared for every dial held.
    Relay([u8; 32]),
    /// An address the sender has shown it receives at, or its IPv6 site.
    Net(IpAddr),
    Other,
}
impl Source {
    pub(super) fn of(addr: &IncomingAddr) -> Self {
        match addr {
            IncomingAddr::Relay { endpoint_id, .. } => Self::Relay(*endpoint_id.as_bytes()),
            IncomingAddr::Ip(addr) => match addr.ip().to_canonical() {
                IpAddr::V6(ip) => {
                    let site = u128::from(ip) & (u128::MAX << (u128::BITS - SITE));
                    Self::Net(IpAddr::V6(Ipv6Addr::from(site)))
                }
                ip @ IpAddr::V4(_) => Self::Net(ip),
            },
            _ => Self::Other,
        }
    }
}

pub(super) trait Dial {
    /// Drop without answering.
    fn ignore(self);
}
impl Dial for Incoming {
    fn ignore(self) {
        Incoming::ignore(self);
    }
}

pub(super) struct Entry<D> {
    pub(super) at: Instant,
    pub(super) source: Source,
    /// Has seen `GREETING` newer dials arrive from its own source.
    passed: bool,
    pub(super) dial: D,
}

/// Unanswered dials, oldest first.
pub(super) struct Held<D> {
    pub(super) dials: VecDeque<Entry<D>>,
    /// How many of them each source has.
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
    /// Drop dials without answering until none is stale and at most `keep`
    /// remain. The source holding the most loses its oldest, so one source
    /// cannot push out another's.
    pub(super) fn prune(&mut self, now: Instant, keep: usize) {
        let stale = |e: &Entry<D>| now.saturating_duration_since(e.at) >= STALE;
        while self.dials.front().is_some_and(stale) {
            self.drop_at(0);
        }
        while self.dials.len() > keep {
            let most = self.counts.values().copied().max().unwrap_or(0);
            let largest = |e: &Entry<D>| self.counts.get(&e.source) == Some(&most);
            let at = self.dials.iter().position(largest);
            self.drop_at(at.unwrap_or(0));
        }
    }
    fn drop_at(&mut self, at: usize) {
        if let Some(old) = self.take(at) {
            old.dial.ignore();
        }
    }
    /// Stop holding the dial at `at`, for the caller to answer.
    pub(super) fn take(&mut self, at: usize) -> Option<Entry<D>> {
        let entry = self.dials.remove(at)?;
        if let Some(count) = self.counts.get_mut(&entry.source) {
            *count -= 1;
            if *count == 0 {
                self.counts.remove(&entry.source);
            }
        }
        Some(entry)
    }
    pub(super) fn hold(&mut self, at: Instant, source: Source, dial: D) {
        self.prune(at, WAITING - 1);
        let mut ahead = self
            .dials
            .iter_mut()
            .filter(|e| e.source == source && !e.passed);
        let oldest = ahead.next();
        if ahead.count() + 1 >= GREETING {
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
    }
}

struct Flight<T> {
    began: Instant,
    /// Its number among the greetings of this invocation, from one.
    turn: u64,
    source: Source,
    wanted: bool,
    task: T,
}

/// What to do about the dial that should be greeted next.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// Greet the held dial at `dial`, first ending the greeting at `instead`.
    Start {
        dial: usize,
        instead: Option<usize>,
        wanted: bool,
    },
    /// Nothing can start before this time, or before another dial arrives.
    Wait(Option<Instant>),
}

/// The dial one source would have greeted next.
struct Next {
    /// Least is best: not wanted, beyond its share, stalled, place time used.
    rank: (bool, bool, bool, Duration),
    /// Least is first within the source: passed over, then its order.
    place: (bool, usize),
    /// What its source has had.
    tally: Tally,
    dial: usize,
    wanted: bool,
}

/// What one source has had of an invocation's greetings.
#[derive(Clone, Copy, Default)]
struct Tally {
    flying: usize,
    /// How long its greetings have held places.
    used: Duration,
    /// One of its greetings has run its whole grace.
    stalled: bool,
    /// The number of the last greeting it began, zero if it has begun none.
    turn: u64,
}
impl Tally {
    fn add(&mut self, held: Duration, turn: u64) {
        self.used += held;
        self.stalled |= held >= GRACE;
        self.turn = self.turn.max(turn);
    }
}

/// Greetings in flight, oldest first, for one invocation.
pub(super) struct Places<T> {
    flights: VecDeque<Flight<T>>,
    /// The greetings that have ended, by source.
    ended: HashMap<Source, Tally>,
    /// When the next greeting could begin had every one been `PACE` apart.
    paced: Instant,
    /// How many greetings have begun.
    begun: u64,
}
impl<T> Places<T> {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            flights: VecDeque::new(),
            ended: HashMap::new(),
            paced: now,
            begun: 0,
        }
    }
    /// Forget the greetings that have ended.
    pub(super) fn retain(&mut self, now: Instant, mut alive: impl FnMut(&T) -> bool) {
        let mut ended = Vec::new();
        self.flights.retain(|flight| {
            let alive = alive(&flight.task);
            if !alive {
                ended.push((flight.source.clone(), flight.began, flight.turn));
            }
            alive
        });
        for (source, began, turn) in ended {
            self.charge(source, now.saturating_duration_since(began), turn);
        }
    }
    fn charge(&mut self, source: Source, held: Duration, turn: u64) {
        if self.ended.len() < SOURCES || self.ended.contains_key(&source) {
            self.ended.entry(source).or_default().add(held, turn);
        }
    }
    /// Every source with a greeting in flight, ended greetings included.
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
        let known = flying.get(source).or_else(|| self.ended.get(source));
        known.copied().unwrap_or_default()
    }

    /// The dial each source would have greeted next, best first. The service
    /// the relay names as the wanted one comes first and any other the relay
    /// names is left alone. Then a source within its share before one beyond
    /// it, one that has not stalled before one that has, and the source whose
    /// greetings in this invocation have held places for the least time.
    /// Within a source the oldest dial not passed over, then the newest that
    /// was.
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
                let beyond = tally.flying >= SHARE;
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

    /// The greeting that gives way to a dial from `source`, or when one will.
    /// The wanted service takes any place. A source within its share takes
    /// one from a source beyond its own and, if it has not stalled, from a
    /// source that has. Otherwise a greeting gives way once it has had its
    /// grace, to its own source or to one with fewer greetings that has held
    /// places for no longer. A source which stalls thus cannot keep ending
    /// the slow greeting of one which does not. Of those that may give way,
    /// the one whose source has held places longest does.
    /// `mine` is what that source has had and `had` what the source of each
    /// greeting has, in their order.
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
            // Only a source within its share takes a place before its grace is
            // up, so that no two sources can keep taking from each other.
            let within = other && mine.flying < SHARE;
            let beyond = within && theirs.flying > SHARE;
            let stalled = within && !mine.stalled && theirs.stalled;
            let graced = flight.began + GRACE;
            let behind = mine.used.saturating_sub(theirs.used);
            let fewer = !other || mine.flying < theirs.flying;
            if wanted || beyond || stalled || (fewer && graced <= now && behind.is_zero()) {
                let age = now.saturating_duration_since(flight.began);
                if gives.is_none_or(|(used, oldest, _)| (theirs.used, age) > (used, oldest)) {
                    gives = Some((theirs.used, age, at));
                }
                continue;
            }
            // Its source gains on the waiting one as its greetings run on.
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

    /// The best source takes a place for its dial, or all wait until it can:
    /// while it waits no other source ends a greeting, its own included, so
    /// the one that has had its grace is still there for the best to take.
    /// When the pace lets only one more greeting begin, the turn goes to
    /// whichever began a greeting longest ago among the best sources that
    /// each have a place, so that none has two turns while another waits for
    /// one, however many dials it sends and however soon its greetings end.
    pub(super) fn plan<D>(&self, held: &Held<D>, want: Option<&EndpointId>, now: Instant) -> Plan {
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
            let instead = if self.flights.len() < GREETING {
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

    /// End the greeting at `at` and hand back its task.
    pub(super) fn remove(&mut self, at: usize, now: Instant) -> Option<T> {
        let flight = self.flights.remove(at)?;
        let held = now.saturating_duration_since(flight.began);
        self.charge(flight.source, held, flight.turn);
        Some(flight.task)
    }

    pub(super) fn begin(&mut self, source: Source, wanted: bool, task: T, now: Instant) {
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
mod tests;
