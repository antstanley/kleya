//! All sources of one reader: their rank, their limits, and who waits for them.

use super::{
    flight::{Answer, SLOW},
    hedge::HedgeBudget,
    outcomes::{Cost, Outcome, Outcomes},
};
use crate::{
    limits::{HYDRATION_EXPLORE_INTERVAL, HYDRATION_EXPLORE_INTERVAL_UNKNOWN},
    model::{
        ChunkSourceId, HydrationPolicy, HydrationSourceStatus, HydrationStrategy, ReaderIdentity,
        SiteLabel, SourceUse,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// Place in the queue for a source: foreground flights first, then in the order of arrival.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Turn {
    pub(super) is_prefetch: bool,
    pub(super) number: u64,
}

struct SourceState {
    site: Option<SiteLabel>,
    used: SourceUse,
    connected: bool,
    outcomes: Outcomes,
    /// Attempts that may run now. Between 1 and what the rules allow.
    limit: u32,
    /// When that was reduced last.
    reduced_at: Duration,
    /// Hits since it has changed.
    hits_at_limit: u32,
    inflight: u32,
    /// Those of them whose chunk nobody waits for.
    prefetching: u32,
    /// Whether one of these attempts is only there to try the source out.
    is_probed: bool,
    /// Flights that have this source in their plan. It is not forgotten before they are over.
    plans: u32,
    hits: u64,
    misses: u64,
    failures: u64,
    hedge_wins: u64,
}

impl SourceState {
    fn new(used: SourceUse, site: Option<SiteLabel>) -> Self {
        Self {
            site,
            used,
            connected: true,
            outcomes: Outcomes::default(),
            limit: used.max_concurrency,
            reduced_at: Duration::ZERO,
            hits_at_limit: 0,
            inflight: 0,
            prefetching: 0,
            is_probed: false,
            plans: 0,
            hits: 0,
            misses: 0,
            failures: 0,
            hedge_wins: 0,
        }
    }

    /// Allow one attempt more after as many hits as there may be attempts. That is slow enough for
    /// a slow link to work near its limit most of the time.
    fn speed_up(&mut self) {
        self.hits_at_limit += 1;
        if self.hits_at_limit >= self.limit {
            self.limit = (self.limit + 1).min(self.used.max_concurrency);
            self.hits_at_limit = 0;
        }
    }

    /// Most places for chunks that nobody waits for. The last one is kept free for a read, unless
    /// it is the only one.
    fn places_for_prefetch(&self) -> u32 {
        self.limit.saturating_sub(1).max(1)
    }

    /// Places for chunks that nobody waits for.
    fn free_for_prefetch(&self) -> u32 {
        let places = self.places_for_prefetch();
        let free = self.limit.saturating_sub(self.inflight);
        free.min(places.saturating_sub(self.prefetching))
    }

    /// Places for chunks that somebody waits for. After the limit was reduced, more requests for
    /// prefetch may run than may begin now. Then they leave one place, also if it is the only one,
    /// or a read would wait for several of them to end.
    fn free_for_reads(&self) -> u32 {
        assert!(self.prefetching <= self.inflight);
        let reads = self.inflight - self.prefetching;
        let prefetching = if self.prefetching > self.places_for_prefetch() {
            self.limit.saturating_sub(1)
        } else {
            self.prefetching
        };
        self.limit.saturating_sub(reads + prefetching)
    }

    /// Take a place.
    fn begin(&mut self, is_prefetch: bool) {
        let free = if is_prefetch {
            self.free_for_prefetch()
        } else {
            self.free_for_reads()
        };
        assert!(free > 0);
        self.inflight += 1;
        self.prefetching += u32::from(is_prefetch);
        assert!(self.prefetching <= self.inflight);
    }

    /// Apply what the rules say now.
    fn set_use(&mut self, used: SourceUse) {
        if used.max_concurrency != self.used.max_concurrency {
            self.limit = used.max_concurrency;
        }
        self.used = used;
        assert!(self.limit >= 1 && self.limit <= used.max_concurrency);
    }
}

/// What the flights of one reader share: the rules, the outcomes of every source, their limits
/// and the budget for hedges.
pub struct Selector {
    policy: HydrationPolicy,
    reader: ReaderIdentity,
    sources: BTreeMap<ChunkSourceId, SourceState>,
    /// As the caller has said last.
    connected: Vec<(ChunkSourceId, Option<SiteLabel>)>,
    pub(super) budget: HedgeBudget,
    prefetch_flights: u64,
    policy_blocked_reads: u64,
    /// Flights that wait for a source with a free place, and which sources would do.
    waiting: BTreeMap<Turn, BTreeSet<ChunkSourceId>>,
    next_turn: u64,
}

impl Selector {
    /// Start without any outcome.
    #[must_use]
    pub fn new(policy: HydrationPolicy, reader: ReaderIdentity) -> Self {
        Self {
            policy,
            reader,
            sources: BTreeMap::new(),
            connected: Vec::new(),
            budget: HedgeBudget::default(),
            prefetch_flights: 0,
            policy_blocked_reads: 0,
            waiting: BTreeMap::new(),
            next_turn: 0,
        }
    }

    /// Apply other rules, or another label of this host. Outcomes and counters stay.
    pub fn configure(&mut self, policy: HydrationPolicy, reader: ReaderIdentity) {
        for (id, state) in &mut self.sources {
            state.set_use(policy.use_of(&reader, id, state.site.as_ref()));
        }
        self.policy = policy;
        self.reader = reader;
    }

    /// Label in the grant of this host.
    #[must_use]
    pub const fn site(&self) -> Option<&SiteLabel> {
        self.reader.site.as_ref()
    }

    /// Say which sources can be reached now, each peer with the label in its verified grant.
    ///
    /// The outcomes of a peer that is gone are kept for as long as they count, in case it comes
    /// back.
    pub fn set_connected(
        &mut self,
        now: Duration,
        connected: Vec<(ChunkSourceId, Option<SiteLabel>)>,
    ) {
        if self.connected == connected {
            return;
        }
        self.connected.clone_from(&connected);
        for state in self.sources.values_mut() {
            state.connected = false;
        }
        for (id, site) in connected {
            let used = self.policy.use_of(&self.reader, &id, site.as_ref());
            let new = || SourceState::new(used, site.clone());
            let state = self.sources.entry(id).or_insert_with(new);
            state.connected = true;
            state.set_use(used);
            state.site = site;
        }
        self.sources.retain(|_, state| {
            let is_in_use = state.inflight > 0 || state.plans > 0;
            state.connected || is_in_use || state.outcomes.len(now) > 0
        });
    }

    /// The [`Selector::eligible`] sources, for the plan of a flight. They stay known until
    /// [`Selector::release`].
    pub(super) fn hold(&mut self) -> BTreeSet<ChunkSourceId> {
        let held = self.eligible();
        for id in &held {
            if let Some(state) = self.sources.get_mut(id) {
                state.plans += 1;
            }
        }
        held
    }

    /// Note that the flight with these sources is over.
    pub(super) fn release(&mut self, held: &BTreeSet<ChunkSourceId>) {
        for id in held {
            if let Some(state) = self.sources.get_mut(id) {
                assert!(state.plans > 0);
                state.plans -= 1;
            }
        }
    }

    /// The connected sources that the rules do not exclude.
    pub(super) fn eligible(&self) -> BTreeSet<ChunkSourceId> {
        let used = self.sources.iter().filter(|(_, state)| {
            state.connected && state.used.strategy != HydrationStrategy::Never
        });
        used.map(|(id, _)| *id).collect()
    }

    pub(super) fn is_fallback(&self, id: &ChunkSourceId) -> bool {
        let state = self.sources.get(id);
        state.is_some_and(|state| state.used.strategy == HydrationStrategy::Fallback)
    }

    /// `among` in the order to ask them.
    pub(super) fn rank(
        &self,
        now: Duration,
        among: &BTreeSet<ChunkSourceId>,
    ) -> Vec<ChunkSourceId> {
        let key = |id: &ChunkSourceId| {
            let state = self.sources.get(id)?;
            let (cooling, cost) = (state.outcomes.is_cooling(now), state.outcomes.cost(now));
            Some((state.used.strategy, cooling, cost, *id))
        };
        let mut ranked: Vec<(HydrationStrategy, bool, Cost, ChunkSourceId)> =
            among.iter().filter_map(key).collect();
        ranked.sort_unstable();
        ranked.into_iter().map(|(.., id)| id).collect()
    }

    /// Count a prefetch flight. Returns a source to try out with its chunk, beside the flight, so
    /// that a source which is not the best one can become it. The place is taken, and
    /// [`Selector::probed`] gives it back.
    ///
    /// That is the source with the fewest outcomes for one flight in
    /// [`HYDRATION_EXPLORE_INTERVAL`], or in [`HYDRATION_EXPLORE_INTERVAL_UNKNOWN`] as long as it
    /// has too few to be ranked. Each source is tried out with one chunk at a time.
    pub fn probe(&mut self, now: Duration, in_index: bool) -> Option<ChunkSourceId> {
        self.prefetch_flights += 1;
        let mut useful = self.eligible();
        useful.retain(|id| !self.is_fallback(id));
        let best = *self.rank(now, &useful).first()?;
        let others = self.sources.iter_mut().filter(|(id, state)| {
            useful.contains(id)
                && **id != best
                && (in_index || **id != ChunkSourceId::S3)
                && !state.is_probed
                && state.free_for_prefetch() > 0
        });
        let (id, state) = others.min_by_key(|(_, state)| state.outcomes.len(now))?;
        let interval = if state.outcomes.cost(now) == Cost::Unknown {
            HYDRATION_EXPLORE_INTERVAL_UNKNOWN
        } else {
            HYDRATION_EXPLORE_INTERVAL
        };
        if !self.prefetch_flights.is_multiple_of(interval) {
            return None;
        }
        state.is_probed = true;
        state.begin(true);
        Some(*id)
    }

    /// Note how the source from [`Selector::probe`] has answered after `latency`, or `None` if the
    /// attempt was given up.
    pub fn probed(
        &mut self,
        now: Duration,
        id: &ChunkSourceId,
        latency: Duration,
        answer: Option<Answer>,
    ) {
        if let Some(state) = self.sources.get_mut(id) {
            assert!(state.is_probed);
            state.is_probed = false;
        }
        let outcome = answer.and_then(|answer| match answer {
            Answer::Chunk => Some(Outcome::Hit(latency)),
            Answer::Missing => Some(Outcome::Miss),
            Answer::Failed | Answer::TimedOut => Some(Outcome::Failure),
            Answer::PackletGone => None,
        });
        self.end(now, id, outcome, true);
        if answer == Some(Answer::TimedOut) {
            self.slow_down(now, id, now.saturating_sub(latency));
        }
    }

    /// Whether a request to `id` may bring other chunks beside its own. It goes on
    /// for them at a place for prefetch, so there has to be one, unless it was made at one itself.
    #[must_use]
    pub fn may_carry(&self, id: &ChunkSourceId, is_foreground: bool) -> bool {
        let state = self.sources.get(id);
        !is_foreground || state.is_some_and(|state| state.free_for_prefetch() > 0)
    }

    /// Let a request to `id` go on for other chunks after it has brought its own. Returns whether
    /// it may: it takes a place for prefetch, unless every free one is wanted by a read. Then
    /// [`Selector::carried`] gives that back.
    pub fn carry(&mut self, id: &ChunkSourceId) -> bool {
        let first_prefetch = Turn {
            is_prefetch: true,
            number: 0,
        };
        let reads = self.ahead(id, first_prefetch);
        let Some(state) = self.sources.get_mut(id) else {
            return false;
        };
        let free = usize::try_from(state.limit.saturating_sub(state.inflight));
        if state.free_for_prefetch() == 0 || free.is_ok_and(|free| free <= reads) {
            return false;
        }
        state.begin(true);
        true
    }

    /// Note the end of a request that had gone on since `began`. `hits` is the number of chunks it
    /// has brought meanwhile. `answer` is what stopped it, if anything did.
    pub fn carried(
        &mut self,
        now: Duration,
        id: &ChunkSourceId,
        began: Duration,
        hits: u64,
        answer: Option<Answer>,
    ) {
        let has_failed = matches!(answer, Some(Answer::Failed | Answer::TimedOut));
        self.end(now, id, has_failed.then_some(Outcome::Failure), true);
        if let Some(state) = self.sources.get_mut(id) {
            state.hits += hits;
        }
        // It counts as slow after as long as an attempt does, also if bytes have arrived.
        if now.saturating_sub(began) >= SLOW {
            self.slow_down(now, id, began);
        }
    }

    /// Whether to ask `other` rather than to wait at `turn` for a place at `best`. That is so if it
    /// is likely to answer sooner, or if nothing is known about either.
    pub(super) fn is_worth(
        &self,
        now: Duration,
        best: &ChunkSourceId,
        other: &ChunkSourceId,
        turn: Turn,
    ) -> bool {
        let (Some(best_state), Some(other)) = (self.sources.get(best), self.sources.get(other))
        else {
            return false;
        };
        match (best_state.outcomes.cost(now), other.outcomes.cost(now)) {
            (Cost::Known(best_cost), Cost::Known(cost)) => {
                // As many as the limit are answered in the time of one.
                let ahead = u32::try_from(self.ahead(best, turn)).unwrap_or(u32::MAX);
                let queue = best_cost.saturating_mul(ahead.saturating_add(1)) / best_state.limit;
                !other.outcomes.is_cooling(now) && cost <= best_cost.saturating_add(queue)
            }
            (Cost::Known(_), _) => false,
            _ => true,
        }
    }

    /// Flights that want a place at `id` and have waited longer than the one at `turn`.
    fn ahead(&self, id: &ChunkSourceId, turn: Turn) -> usize {
        let ahead = self.waiting.range(..turn);
        ahead.filter(|(_, wanted)| wanted.contains(id)).count()
    }

    /// Whether the flight at `turn` may ask `id` now: places that are free belong to those who
    /// have waited longer.
    pub(super) fn has_place(&self, id: &ChunkSourceId, turn: Turn) -> bool {
        let ahead = self.ahead(id, turn);
        self.sources.get(id).is_some_and(|state| {
            let free = if turn.is_prefetch {
                state.free_for_prefetch()
            } else {
                state.free_for_reads()
            };
            ahead < usize::try_from(free).unwrap_or(usize::MAX)
        })
    }

    pub(super) fn next_turn(&mut self, is_prefetch: bool) -> Turn {
        self.next_turn += 1;
        Turn {
            is_prefetch,
            number: self.next_turn,
        }
    }

    /// Queue for a place at one of `wanted`, or leave the queue if that is empty.
    pub(super) fn wait_at(&mut self, turn: Turn, wanted: BTreeSet<ChunkSourceId>) {
        if wanted.is_empty() {
            self.waiting.remove(&turn);
        } else {
            self.waiting.insert(turn, wanted);
        }
    }

    /// Whether a flight waits for a place.
    #[must_use]
    pub fn is_awaited(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub(super) fn begin(&mut self, id: &ChunkSourceId, is_prefetch: bool) {
        if let Some(state) = self.sources.get_mut(id) {
            state.begin(is_prefetch);
        }
    }

    /// Note that somebody waits for the chunk of a prefetch attempt now.
    pub(super) fn raise(&mut self, id: &ChunkSourceId) {
        if let Some(state) = self.sources.get_mut(id) {
            assert!(state.prefetching > 0);
            state.prefetching -= 1;
        }
    }

    pub(super) fn hedge_delay(&self, now: Duration, id: &ChunkSourceId) -> Duration {
        let state = self.sources.get(id);
        state.map_or(Duration::ZERO, |state| state.outcomes.hedge_delay(now))
    }

    /// Give the place of an attempt back. An attempt that says nothing about its source has no
    /// outcome.
    pub(super) fn end(
        &mut self,
        now: Duration,
        id: &ChunkSourceId,
        outcome: Option<Outcome>,
        is_prefetch: bool,
    ) {
        let Some(state) = self.sources.get_mut(id) else {
            return;
        };
        assert!(state.inflight > 0);
        state.inflight -= 1;
        state.prefetching -= u32::from(is_prefetch);
        assert!(state.prefetching <= state.inflight);
        let Some(outcome) = outcome else { return };
        state.outcomes.record(now, outcome);
        match outcome {
            Outcome::Hit(_) => {
                state.hits += 1;
                state.speed_up();
            }
            Outcome::Miss => state.misses += 1,
            Outcome::Failure => state.failures += 1,
            Outcome::Outrun(_) => {}
        }
    }

    /// Ask a source for fewer chunks at once, because an attempt that had begun at `began` took too
    /// long. Those that ran together with it say no more than it does.
    pub(super) fn slow_down(&mut self, now: Duration, id: &ChunkSourceId, began: Duration) {
        let Some(state) = self.sources.get_mut(id) else {
            return;
        };
        if began >= state.reduced_at {
            state.limit = (state.limit / 2).max(1);
            state.reduced_at = now;
            state.hits_at_limit = 0;
        }
    }

    pub(super) fn count_hedge_win(&mut self, id: &ChunkSourceId) {
        if let Some(state) = self.sources.get_mut(id) {
            state.hedge_wins += 1;
            assert!(state.hedge_wins <= state.hits);
        }
    }

    /// The connected sources that are never asked because of the rules.
    #[must_use]
    pub fn excluded(&self) -> Vec<ChunkSourceId> {
        let excluded = self.sources.iter().filter(|(_, state)| {
            state.connected && state.used.strategy == HydrationStrategy::Never
        });
        excluded.map(|(id, _)| *id).collect()
    }

    /// Whether the rules let this host read chunks from the bucket, connected or not.
    #[must_use]
    pub fn may_use_store(&self) -> bool {
        let used = self.policy.use_of(&self.reader, &ChunkSourceId::S3, None);
        used.strategy != HydrationStrategy::Never
    }

    /// Note that a read has failed for good. Returns the sources that the rules exclude, and
    /// counts the read if there are any.
    pub fn read_failed(&mut self) -> Vec<ChunkSourceId> {
        let excluded = self.excluded();
        self.policy_blocked_reads += u64::from(!excluded.is_empty());
        excluded
    }

    /// Reads that failed while a source was excluded.
    #[must_use]
    pub const fn policy_blocked_reads(&self) -> u64 {
        self.policy_blocked_reads
    }

    /// What there is to report about every connected source, in the order of their IDs.
    #[must_use]
    pub fn status(&self, now: Duration) -> Vec<HydrationSourceStatus> {
        let connected = self.sources.iter().filter(|(_, state)| state.connected);
        let millis = |latency: Duration| u64::try_from(latency.as_millis()).unwrap_or(u64::MAX);
        let report = |(id, state): (&ChunkSourceId, &SourceState)| HydrationSourceStatus {
            source: *id,
            site: state.site.clone(),
            strategy: state.used.strategy,
            inflight: u64::from(state.inflight),
            hits: state.hits,
            misses: state.misses,
            failures: state.failures,
            hedge_wins: state.hedge_wins,
            latency_p50_ms: state.outcomes.latency(now, 50).map(millis),
            latency_p95_ms: state.outcomes.latency(now, 95).map(millis),
        };
        connected.map(report).collect()
    }
}
