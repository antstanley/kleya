//! Ranking, samples, hedging, places and rules, with times that the tests choose.

use super::{
    hedge::HedgeBudget,
    outcomes::{Cost, Outcome, Outcomes},
    *,
};
use crate::{
    limits::{
        HEDGE_ALLOWANCE, HEDGE_BUDGET_PERCENT, HEDGE_DELAY_DEFAULT_MS, HEDGE_DELAY_MAX_MS,
        HEDGE_DELAY_MIN_MS, HEDGE_WINDOW_FLIGHTS, HYDRATION_ATTEMPT_TIMEOUT_MS,
        HYDRATION_COOLDOWN_SECONDS, HYDRATION_EXPLORE_INTERVAL, HYDRATION_EXPLORE_INTERVAL_UNKNOWN,
        HYDRATION_FAILURES_MAX, HYDRATION_SAMPLES_MAX, HYDRATION_SAMPLES_MIN,
        HYDRATION_SAMPLE_TTL_SECONDS, HYDRATION_SOURCE_CONCURRENCY_DEFAULT,
        HYDRATION_SOURCE_CONCURRENCY_MAX,
    },
    model::{
        ChunkSourceId, HydrationPolicy, HydrationRule, HydrationSourceStatus, HydrationStrategy,
        IrohEndpointId, ReaderIdentity, SiteLabel,
    },
};
use std::{collections::BTreeSet, time::Duration};

const S3: ChunkSourceId = ChunkSourceId::S3;
const A: ChunkSourceId = peer(1);
const B: ChunkSourceId = peer(2);
const C: ChunkSourceId = peer(3);

/// What a flight does while an attempt runs that began at 0, and there is nothing else to do.
const UNTIL_SLOW: Step = Step::Wait(Some(ms(HYDRATION_ATTEMPT_TIMEOUT_MS)));

const fn peer(byte: u8) -> ChunkSourceId {
    ChunkSourceId::Peer(IrohEndpointId::from_bytes([byte; 32]))
}

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

const fn hit(millis: u64) -> Outcome {
    Outcome::Hit(ms(millis))
}

fn outcomes(all: impl IntoIterator<Item = Outcome>) -> Outcomes {
    let mut outcomes = Outcomes::default();
    for outcome in all {
        outcomes.record(ms(0), outcome);
    }
    outcomes
}

/// Rules of the form `(source, strategy, max_concurrency)` for every reader.
fn selector(
    connected: &[ChunkSourceId],
    rules: &[(ChunkSourceId, HydrationStrategy, Option<u32>)],
) -> Selector {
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
    policy.validate().unwrap();
    let reader = ReaderIdentity {
        endpoint: IrohEndpointId::from_bytes([9; 32]),
        site: None,
    };
    let mut selector = Selector::new(policy, reader);
    selector.set_connected(ms(0), connected.iter().map(|id| (*id, None)).collect());
    selector
}

/// Give `source` `count` outcomes at `now`.
fn teach(at: &mut Selector, now: Duration, source: ChunkSourceId, count: usize, seen: Outcome) {
    for _ in 0..count {
        at.begin(&source, false);
        at.end(now, &source, Some(seen), false);
    }
}

fn rank(selector: &Selector, now: Duration) -> Vec<ChunkSourceId> {
    selector.rank(now, &selector.eligible())
}

fn report(selector: &Selector, source: ChunkSourceId) -> HydrationSourceStatus {
    let status = selector.status(ms(0));
    status.into_iter().find(|at| at.source == source).unwrap()
}

#[test]
fn cost_is_the_median_latency_divided_by_the_hit_rate() {
    let few = outcomes(vec![hit(10); HYDRATION_SAMPLES_MIN - 1]);
    assert_eq!(few.cost(ms(0)), Cost::Unknown);
    let enough = outcomes(vec![hit(10); HYDRATION_SAMPLES_MIN]);
    assert_eq!(enough.cost(ms(0)), Cost::Known(ms(10)));
    let more = outcomes(vec![hit(10); HYDRATION_SAMPLES_MIN + 1]);
    assert_eq!(more.cost(ms(0)), Cost::Known(ms(10)));
    // Misses and failures halve the hit rate, whichever they are.
    let half = [hit(10), Outcome::Miss, hit(30), Outcome::Failure];
    let half = outcomes(half.into_iter().cycle().take(16));
    assert_eq!(half.cost(ms(0)), Cost::Known(ms(20)));
    // Being outrun changes the median and not the hit rate.
    let outrun = [hit(10), Outcome::Outrun(ms(90)), Outcome::Outrun(ms(90))];
    let outrun = outcomes(outrun.into_iter().cycle().take(12));
    assert_eq!(outrun.cost(ms(0)), Cost::Known(ms(90)));
    let only_outrun = outcomes(vec![Outcome::Outrun(ms(70)); 8]);
    assert_eq!(only_outrun.cost(ms(0)), Cost::Known(ms(70)));
}

#[test]
fn the_hit_rate_counts_as_at_least_one_in_sixty_four() {
    let one_hit = std::iter::once(hit(10));
    let rare = outcomes(one_hit.clone().chain(vec![Outcome::Miss; 62]));
    assert_eq!(rare.cost(ms(0)), Cost::Known(ms(630)));
    let floor = outcomes(one_hit.chain(vec![Outcome::Miss; 63]));
    assert_eq!(floor.cost(ms(0)), Cost::Known(ms(640)));
    let outrun = std::iter::once(Outcome::Outrun(ms(10)));
    let never = outcomes(outrun.chain(vec![Outcome::Miss; 63]));
    assert_eq!(never.cost(ms(0)), Cost::Known(ms(640)));
    assert_eq!(outcomes(vec![Outcome::Miss; 8]).cost(ms(0)), Cost::NeverHit);
    assert!(Cost::Known(ms(5_000)) < Cost::Unknown && Cost::Unknown < Cost::NeverHit);
}

#[test]
fn outcomes_are_bounded_in_number_and_age() {
    let mut seen = outcomes(vec![hit(10); HYDRATION_SAMPLES_MAX - 1]);
    assert_eq!(seen.len(ms(0)), HYDRATION_SAMPLES_MAX - 1);
    for _ in 0..2 {
        seen.record(ms(0), hit(10));
        assert_eq!(seen.len(ms(0)), HYDRATION_SAMPLES_MAX);
    }
    // The oldest goes first.
    for _ in 0..=HYDRATION_SAMPLES_MAX / 2 {
        seen.record(ms(0), hit(50));
    }
    assert_eq!(seen.latency(ms(0), 50), Some(ms(50)));

    let ttl = HYDRATION_SAMPLE_TTL_SECONDS * 1_000;
    let mut aging = outcomes(vec![hit(10); 8]);
    assert_eq!(aging.cost(ms(ttl - 1)), Cost::Known(ms(10)));
    assert_eq!(aging.cost(ms(ttl)), Cost::Unknown);
    assert_eq!(aging.len(ms(ttl + 1)), 0);
    aging.record(ms(ttl), hit(20));
    assert_eq!(aging.len(ms(ttl)), 1);
}

#[test]
fn the_hedge_delay_is_the_95th_percentile_within_limits() {
    let delay = |seen: &Outcomes| seen.hedge_delay(ms(0));
    let default = ms(HEDGE_DELAY_DEFAULT_MS);
    assert_eq!(delay(&Outcomes::default()), default);
    assert_eq!(delay(&outcomes(vec![hit(30); 7])), default);
    assert_eq!(delay(&outcomes(vec![hit(30); 8])), ms(30));
    assert_eq!(delay(&outcomes(vec![Outcome::Miss; 8])), default);
    for (latency, expected) in [
        (HEDGE_DELAY_MIN_MS - 1, HEDGE_DELAY_MIN_MS),
        (HEDGE_DELAY_MIN_MS, HEDGE_DELAY_MIN_MS),
        (HEDGE_DELAY_MIN_MS + 1, HEDGE_DELAY_MIN_MS + 1),
        (HEDGE_DELAY_MAX_MS - 1, HEDGE_DELAY_MAX_MS - 1),
        (HEDGE_DELAY_MAX_MS, HEDGE_DELAY_MAX_MS),
        (HEDGE_DELAY_MAX_MS + 1, HEDGE_DELAY_MAX_MS),
    ] {
        assert_eq!(delay(&outcomes(vec![hit(latency); 8])), ms(expected));
    }
    let slow = |count: usize| {
        let fast = vec![hit(50); 64 - count];
        outcomes(fast.into_iter().chain(vec![hit(700); count]))
    };
    assert_eq!(delay(&slow(3)), ms(50));
    assert_eq!(delay(&slow(4)), ms(700));
}

#[test]
fn sources_rank_by_class_then_cost_then_endpoint_with_s3_last() {
    use HydrationStrategy::{Fallback, Never, Prefer};
    let now = ms(0);
    let mut plain = selector(&[S3, C, A, B], &[]);
    assert_eq!(rank(&plain, now), [A, B, C, S3]);
    teach(&mut plain, now, S3, 8, hit(20));
    teach(&mut plain, now, B, 8, hit(30));
    teach(&mut plain, now, A, 8, Outcome::Miss);
    teach(&mut plain, now, C, 7, hit(1));
    // Known costs, then too few outcomes, then no hit at all.
    assert_eq!(rank(&plain, now), [S3, B, C, A]);

    let rules = [(S3, Prefer, None), (A, Fallback, None), (B, Never, None)];
    let mut mixed = selector(&[A, B, C, S3], &rules);
    teach(&mut mixed, now, A, 8, hit(1));
    teach(&mut mixed, now, C, 8, hit(5));
    teach(&mut mixed, now, S3, 8, hit(500));
    assert_eq!(rank(&mixed, now), [S3, C, A]);
}

#[test]
fn three_failures_in_a_row_put_a_source_last_in_its_class_for_five_seconds() {
    let mut at = selector(&[A, B, S3], &[(S3, HydrationStrategy::Fallback, None)]);
    teach(&mut at, ms(0), A, 60, hit(10));
    let failures = usize::try_from(HYDRATION_FAILURES_MAX).unwrap();
    teach(&mut at, ms(0), A, failures - 1, Outcome::Failure);
    assert_eq!(rank(&at, ms(0)), [A, B, S3]);
    teach(&mut at, ms(0), A, 1, Outcome::Miss);
    teach(&mut at, ms(0), A, failures - 1, Outcome::Failure);
    assert_eq!(rank(&at, ms(0)), [A, B, S3]);
    teach(&mut at, ms(100), A, 1, Outcome::Failure);
    let over = 100 + HYDRATION_COOLDOWN_SECONDS * 1_000;
    assert_eq!(rank(&at, ms(over - 1)), [B, A, S3]);
    assert_eq!(rank(&at, ms(over)), [A, B, S3]);
    // One more failure is enough to put it back.
    teach(&mut at, ms(over), A, 1, Outcome::Failure);
    assert_eq!(rank(&at, ms(over)), [B, A, S3]);
}

#[test]
fn a_miss_or_a_failure_asks_the_next_source_at_once() {
    let mut at = selector(&[A, B, S3], &[]);
    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(A));
    let hedge = ms(HEDGE_DELAY_DEFAULT_MS);
    assert_eq!(flight.next(ms(0), &mut at, true), Step::Wait(Some(hedge)));
    flight.answered(ms(5), &mut at, A, Answer::Missing);
    assert_eq!(flight.next(ms(5), &mut at, true), Step::Ask(B));
    flight.answered(ms(9), &mut at, B, Answer::Failed);
    assert_eq!(flight.next(ms(9), &mut at, true), Step::Ask(S3));
    flight.answered(ms(12), &mut at, S3, Answer::Missing);
    assert_eq!(flight.next(ms(12), &mut at, true), Step::End);
    let counts = |id| {
        let seen = report(&at, id);
        (seen.inflight, seen.hits, seen.misses, seen.failures)
    };
    assert_eq!(counts(A), (0, 0, 1, 0));
    assert_eq!(counts(B), (0, 0, 0, 1));
    assert_eq!(counts(S3), (0, 0, 1, 0));
}

#[test]
fn a_slow_source_gets_company_and_remembers_that_it_was_slow() {
    let mut at = selector(&[A, B, S3], &[]);
    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(A));
    let due = Step::Wait(Some(ms(100)));
    assert_eq!(flight.next(ms(99), &mut at, true), due);
    assert_eq!(flight.next(ms(100), &mut at, true), Step::Ask(B));
    assert_eq!(flight.next(ms(900), &mut at, true), UNTIL_SLOW);
    // The hedge misses: the next source takes its place without another hedge.
    flight.answered(ms(120), &mut at, B, Answer::Missing);
    assert_eq!(flight.next(ms(120), &mut at, true), Step::Ask(S3));
    flight.answered(ms(150), &mut at, S3, Answer::Chunk);
    assert_eq!(at.budget.spent(), 1);
    let (slow, fast) = (report(&at, A), report(&at, S3));
    assert_eq!((slow.inflight, slow.hits, slow.failures), (0, 0, 0));
    assert_eq!((fast.hits, fast.hedge_wins), (1, 0));
    // The first source was outrun after 150 ms.
    teach(&mut at, ms(150), A, 7, Outcome::Outrun(ms(150)));
    assert_eq!(report(&at, A).latency_p50_ms, Some(150));
}

#[test]
fn a_cancelled_hedge_records_nothing() {
    let mut at = selector(&[A, B], &[]);
    for _ in 0..HEDGE_ALLOWANCE {
        let mut flight = FlightPlan::new(&mut at, true);
        assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(A));
        assert_eq!(flight.next(ms(100), &mut at, false), Step::Ask(B));
        flight.answered(ms(101), &mut at, A, Answer::Chunk);
        assert_eq!(flight.next(ms(101), &mut at, false), Step::End);
        flight.close(ms(101), &mut at);
    }
    let hedge = report(&at, B);
    assert_eq!((hedge.inflight, hedge.latency_p50_ms), (0, None));
    assert_eq!(report(&at, A).latency_p50_ms, Some(101));
    // A flight that is aborted says nothing about any source either.
    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(A));
    assert_eq!(report(&at, A).inflight, 1);
    flight.close(ms(4_000), &mut at);
    assert_eq!(report(&at, A).inflight, 0);
    assert_eq!(report(&at, A).latency_p95_ms, Some(101));
}

#[test]
fn a_hedge_that_wins_is_counted() {
    let mut at = selector(&[A, B], &[]);
    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(A));
    assert_eq!(flight.next(ms(100), &mut at, false), Step::Ask(B));
    flight.answered(ms(130), &mut at, B, Answer::Chunk);
    let won = report(&at, B);
    assert_eq!((won.hits, won.hedge_wins, won.inflight), (1, 1, 0));
}

#[test]
fn the_hedge_budget_is_a_share_of_recent_flights_with_an_allowance() {
    let hedges = |flights: u64| {
        let mut budget = HedgeBudget::default();
        (0..flights).for_each(|_| budget.count_flight());
        (0..1_000).filter(|_| budget.spend()).count() as u64
    };
    let even = HEDGE_ALLOWANCE * 100 / HEDGE_BUDGET_PERCENT;
    assert_eq!(hedges(1), HEDGE_ALLOWANCE);
    assert_eq!(hedges(even + 9), HEDGE_ALLOWANCE);
    assert_eq!(hedges(even + 10), HEDGE_ALLOWANCE + 1);
    let full = HEDGE_WINDOW_FLIGHTS * HEDGE_BUDGET_PERCENT / 100;
    for flights in [255, 256, 257, 10_000] {
        assert_eq!(hedges(flights), full, "{flights}");
    }

    let mut budget = HedgeBudget::default();
    let mut spent_at = Vec::new();
    for flight in 0..5_000_u64 {
        budget.count_flight();
        if budget.spend() {
            spent_at.push(flight);
        }
        let window = flight.saturating_sub(HEDGE_WINDOW_FLIGHTS - 1);
        let recent = spent_at.iter().filter(|at| **at >= window).count() as u64;
        assert!(recent <= full, "{recent} of the last flights at {flight}");
    }
    let share = spent_at.len() as u64 * 100 / 5_000;
    assert!((9..=10).contains(&share), "{share}");
}

#[test]
fn a_flight_without_a_budget_waits_for_its_source() {
    let mut at = selector(&[A, B], &[]);
    let mut flight = FlightPlan::new(&mut at, true);
    while at.budget.spend() {}
    assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(A));
    let slow = ms(HYDRATION_ATTEMPT_TIMEOUT_MS);
    assert_eq!(flight.next(ms(100), &mut at, false), Step::Wait(Some(slow)));
    // A source that misses is replaced without a budget.
    flight.answered(ms(200), &mut at, A, Answer::Missing);
    assert_eq!(flight.next(ms(200), &mut at, false), Step::Ask(B));

    // So is one that has been slow for as long as a silent one may be, and it goes on meanwhile.
    flight.close(ms(200), &mut at);
    let mut flight = FlightPlan::new(&mut at, true);
    assert!(matches!(flight.next(ms(0), &mut at, false), Step::Ask(_)));
    let wait = flight.next(ms(HYDRATION_ATTEMPT_TIMEOUT_MS - 1), &mut at, false);
    assert_eq!(wait, Step::Wait(Some(slow)));
    assert!(matches!(flight.next(slow, &mut at, false), Step::Ask(_)));
    let inflight = at.status(slow).iter().map(|s| s.inflight).sum::<u64>();
    assert_eq!(inflight, 2);
}

#[test]
fn prefetch_does_not_hedge_until_somebody_waits() {
    let mut at = selector(&[A, B], &[]);
    let mut flight = FlightPlan::new(&mut at, false);
    assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(A));
    assert_eq!(flight.next(ms(3_000), &mut at, false), UNTIL_SLOW);
    flight.raise(ms(3_000), &mut at);
    assert_eq!(flight.next(ms(3_000), &mut at, false), Step::Ask(B));
    flight.close(ms(3_000), &mut at);

    let mut early = FlightPlan::new(&mut at, false);
    assert_eq!(early.next(ms(0), &mut at, false), Step::Ask(A));
    early.raise(ms(40), &mut at);
    let due = Step::Wait(Some(ms(HEDGE_DELAY_DEFAULT_MS)));
    assert_eq!(early.next(ms(40), &mut at, false), due);
}

#[test]
fn a_fallback_is_asked_last_and_never_as_a_hedge() {
    let rules = [(A, HydrationStrategy::Fallback, None)];
    let mut at = selector(&[A, B, S3], &rules);
    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(B));
    assert_eq!(flight.next(ms(100), &mut at, true), Step::Ask(S3));
    // One attempt still runs, so the fallback waits.
    flight.answered(ms(110), &mut at, S3, Answer::Missing);
    assert_eq!(flight.next(ms(110), &mut at, true), UNTIL_SLOW);
    flight.answered(ms(120), &mut at, B, Answer::TimedOut);
    assert_eq!(flight.next(ms(120), &mut at, true), Step::Ask(A));
    flight.answered(ms(130), &mut at, A, Answer::Chunk);

    let mut only = selector(&[A], &rules);
    let mut flight = FlightPlan::new(&mut only, true);
    assert_eq!(flight.next(ms(0), &mut only, true), Step::Ask(A));
    let due = Step::Wait(Some(ms(100)));
    assert_eq!(flight.next(ms(0), &mut only, true), due);
    assert_eq!(flight.next(ms(100), &mut only, true), UNTIL_SLOW);
}

#[test]
fn a_full_source_is_skipped_and_a_full_class_is_waited_for() {
    let two = Some(2);
    let rules = [
        (A, HydrationStrategy::Prefer, two),
        (B, HydrationStrategy::Adaptive, Some(1)),
        (S3, HydrationStrategy::Fallback, None),
    ];
    let mut at = selector(&[A, B, S3], &rules);
    let mut flights: Vec<FlightPlan> = Vec::new();
    for expected in [A, A, B] {
        let mut flight = FlightPlan::new(&mut at, true);
        assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(expected));
        flights.push(flight);
    }
    let mut late = FlightPlan::new(&mut at, false);
    assert_eq!(late.next(ms(1), &mut at, true), Step::Wait(None));
    let mut read = FlightPlan::new(&mut at, true);
    assert_eq!(read.next(ms(2), &mut at, true), Step::Wait(None));
    // The place goes to the one that somebody waits for, although it came later.
    flights[2].answered(ms(3), &mut at, B, Answer::Chunk);
    assert_eq!(late.next(ms(3), &mut at, true), Step::Wait(None));
    let mut newest = FlightPlan::new(&mut at, true);
    assert_eq!(newest.next(ms(3), &mut at, true), Step::Wait(None));
    assert_eq!(read.next(ms(3), &mut at, true), Step::Ask(B));
    // The newest gives up, so that the prefetch is next.
    newest.close(ms(4), &mut at);
    flights[0].answered(ms(4), &mut at, A, Answer::Failed);
    assert_eq!(late.next(ms(4), &mut at, true), Step::Ask(A));
}

/// A selector in which a source that takes 100 ms has two places, and none is free. The other
/// source takes `other`, or nobody knows how long.
fn full(other: Option<u64>) -> Selector {
    let rules = [(A, HydrationStrategy::Adaptive, Some(2))];
    let mut at = selector(&[A, B], &rules);
    teach(&mut at, ms(0), A, 8, hit(100));
    if let Some(millis) = other {
        teach(&mut at, ms(0), B, 8, hit(millis));
    }
    at.begin(&A, false);
    at.begin(&A, false);
    at
}

#[test]
fn a_full_source_is_waited_for_unless_another_one_is_likely_to_answer_sooner() {
    // A place is free after 50 ms on average, and the chunk comes 100 ms later.
    let due = Step::Wait(Some(ms(100)));
    for (other, expected) in [(149, Step::Ask(B)), (150, Step::Ask(B)), (151, due)] {
        let mut at = full(Some(other));
        let mut flight = FlightPlan::new(&mut at, true);
        assert_eq!(flight.next(ms(0), &mut at, true), expected, "{other}");
    }
    // One that waits already makes the way longer.
    let mut at = full(Some(200));
    let mut first = FlightPlan::new(&mut at, true);
    assert_eq!(first.next(ms(0), &mut at, true), due);
    let mut second = FlightPlan::new(&mut at, true);
    assert_eq!(second.next(ms(0), &mut at, true), Step::Ask(B));
}

#[test]
fn a_read_waits_for_a_place_no_longer_than_for_an_answer() {
    let mut at = full(None);
    let mut read = FlightPlan::new(&mut at, true);
    let due = Step::Wait(Some(ms(100)));
    assert_eq!(read.next(ms(0), &mut at, true), due);
    assert_eq!(read.next(ms(99), &mut at, true), due);
    assert_eq!(read.next(ms(100), &mut at, true), Step::Ask(B));
    assert_eq!(at.budget.spent(), 0);
    // If the other source is full too, only a place is left to wait for.
    let mut full = full(None);
    for _ in 0..HYDRATION_SOURCE_CONCURRENCY_DEFAULT {
        full.begin(&B, false);
    }
    let mut read = FlightPlan::new(&mut full, true);
    assert_eq!(read.next(ms(0), &mut full, true), due);
    assert_eq!(read.next(ms(100), &mut full, true), Step::Wait(None));
    // Nobody waits for a prefetch, until a read joins it.
    let mut prefetch = FlightPlan::new(&mut at, false);
    assert_eq!(prefetch.next(ms(0), &mut at, true), Step::Wait(None));
    assert_eq!(prefetch.next(ms(9_000), &mut at, true), Step::Wait(None));
    prefetch.raise(ms(9_000), &mut at);
    let due = Step::Wait(Some(ms(9_100)));
    assert_eq!(prefetch.next(ms(9_000), &mut at, true), due);
    at.end(ms(9_050), &A, None, false);
    assert_eq!(prefetch.next(ms(9_050), &mut at, true), Step::Ask(A));
}

#[test]
fn after_a_failed_peer_s3_is_next_if_it_is_known_to_have_the_chunk() {
    for (answer, in_index, expected) in [
        (Answer::TimedOut, true, S3),
        (Answer::Failed, true, S3),
        (Answer::TimedOut, false, B),
        (Answer::Missing, true, B),
    ] {
        let mut at = selector(&[A, B, C, S3], &[]);
        let mut flight = FlightPlan::new(&mut at, false);
        assert_eq!(flight.next(ms(0), &mut at, in_index), Step::Ask(A));
        flight.answered(ms(5_000), &mut at, A, answer);
        let next = flight.next(ms(5_000), &mut at, in_index);
        assert_eq!(next, Step::Ask(expected), "{answer:?} {in_index}");
    }
    // The rules come first.
    let rules = [(S3, HydrationStrategy::Fallback, None)];
    let mut at = selector(&[A, B, S3], &rules);
    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(A));
    flight.answered(ms(5), &mut at, A, Answer::Failed);
    assert_eq!(flight.next(ms(5), &mut at, true), Step::Ask(B));
}

#[test]
fn a_timeout_halves_the_places_of_a_source_and_hits_add_to_them() {
    let mut at = selector(&[A], &[]);
    let places = |at: &mut Selector| {
        let mut open = Vec::new();
        loop {
            let mut flight = FlightPlan::new(at, true);
            let step = flight.next(ms(0), at, false);
            open.push(flight);
            if step == Step::Wait(None) {
                break;
            }
            assert_eq!(step, Step::Ask(A));
        }
        let count = open.len() - 1;
        for flight in &mut open {
            flight.close(ms(0), at);
        }
        count
    };
    let default = usize::try_from(HYDRATION_SOURCE_CONCURRENCY_DEFAULT).unwrap();
    assert_eq!(places(&mut at), default);
    let end = |at: &mut Selector, answer| {
        let mut flight = FlightPlan::new(at, true);
        assert_eq!(flight.next(ms(0), at, false), Step::Ask(A));
        flight.answered(ms(0), at, A, answer);
    };
    for expected in [8, 4, 2, 1, 1] {
        end(&mut at, Answer::TimedOut);
        assert_eq!(places(&mut at), expected);
    }
    // Other failures say nothing about its speed.
    end(&mut at, Answer::Failed);
    end(&mut at, Answer::Missing);
    assert_eq!(places(&mut at), 1);
    // One more after as many hits as there are places.
    for before in 1..=default + 1 {
        for _ in 0..before.min(default) {
            assert_eq!(places(&mut at), before.min(default));
            end(&mut at, Answer::Chunk);
        }
        assert_eq!(places(&mut at), (before + 1).min(default));
    }
}

/// Attempts that began at `began`, after one that ended at 10 seconds had taken `lasted`.
fn places_after(lasted: Duration, how: fn(&mut FlightPlan, &mut Selector, Duration)) -> usize {
    let now = ms(10_000);
    let mut at = selector(&[A], &[]);
    let mut slow = FlightPlan::new(&mut at, true);
    let began = now.saturating_sub(lasted);
    assert_eq!(slow.next(began, &mut at, false), Step::Ask(A));
    how(&mut slow, &mut at, now);
    slow.close(now, &mut at);
    let mut open = Vec::new();
    loop {
        let mut flight = FlightPlan::new(&mut at, true);
        if flight.next(now, &mut at, false) != Step::Ask(A) {
            return open.len();
        }
        open.push(flight);
    }
}

#[test]
fn an_attempt_that_takes_too_long_halves_the_places_even_if_it_brings_the_chunk() {
    let default = usize::try_from(HYDRATION_SOURCE_CONCURRENCY_DEFAULT).unwrap();
    let ends: [fn(&mut FlightPlan, &mut Selector, Duration); 2] = [
        |flight, at, now| flight.answered(now, at, A, Answer::Chunk),
        // Nobody waits for the end of this one.
        |flight, at, now| assert!(matches!(flight.next(now, at, false), Step::Wait(_))),
    ];
    for how in ends {
        for (lasted, places) in [
            (HYDRATION_ATTEMPT_TIMEOUT_MS - 1, default),
            (HYDRATION_ATTEMPT_TIMEOUT_MS, default / 2),
            (HYDRATION_ATTEMPT_TIMEOUT_MS + 1, default / 2),
        ] {
            assert_eq!(places_after(ms(lasted), how), places, "{lasted}");
        }
    }
}

#[test]
fn attempts_that_were_slow_together_halve_the_places_once() {
    let mut at = selector(&[A], &[]);
    let slow = ms(HYDRATION_ATTEMPT_TIMEOUT_MS);
    let mut together: Vec<_> = (0..8).map(|_| FlightPlan::new(&mut at, true)).collect();
    for flight in &mut together {
        assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(A));
    }
    for flight in &mut together {
        flight.next(slow, &mut at, false);
        flight.answered(slow + ms(1), &mut at, A, Answer::Chunk);
    }
    let mut open = Vec::new();
    loop {
        let mut flight = FlightPlan::new(&mut at, true);
        if flight.next(slow, &mut at, false) != Step::Ask(A) {
            break;
        }
        open.push(flight);
    }
    // One halving, and then eight hits that allow one more.
    assert_eq!(open.len(), 9);
}

/// The sources that the next `count` prefetch flights try out, each of which answers at once.
fn probes(at: &mut Selector, count: u64, in_index: bool) -> Vec<Option<ChunkSourceId>> {
    let probe = |_| {
        let id = at.probe(ms(0), in_index)?;
        at.probed(ms(0), &id, ms(50), Some(Answer::Chunk));
        Some(id)
    };
    (0..count).map(probe).collect()
}

#[test]
fn some_prefetch_flights_also_try_out_the_least_known_source() {
    let rules = [
        (C, HydrationStrategy::Fallback, None),
        (peer(4), HydrationStrategy::Never, None),
    ];
    let mut at = selector(&[A, B, C, peer(4), S3], &rules);
    teach(&mut at, ms(0), A, 8, hit(5));
    teach(&mut at, ms(0), B, 9, hit(50));
    teach(&mut at, ms(0), S3, 8, hit(40));
    let tried = probes(&mut at, 3 * HYDRATION_EXPLORE_INTERVAL, true);
    // The best source needs no trial, and the others take turns.
    let due = HYDRATION_EXPLORE_INTERVAL;
    for (number, tried) in (1..).zip(tried) {
        let expected = (number % due == 0).then_some(if number == 2 * due { B } else { S3 });
        assert_eq!(tried, expected, "{number}");
    }
    assert_eq!((report(&at, S3).hits, report(&at, B).hits), (10, 10));
    // As long as nobody knows where S3 has the chunk, it cannot be tried out.
    let tried = probes(&mut at, 2 * HYDRATION_EXPLORE_INTERVAL, false);
    assert_eq!(tried.into_iter().flatten().collect::<Vec<_>>(), [B, B]);
}

#[test]
fn a_source_without_enough_outcomes_is_tried_out_more_often() {
    let mut at = selector(&[A, S3], &[]);
    let enough = HYDRATION_SAMPLES_MIN as u64;
    let tried = probes(&mut at, enough * HYDRATION_EXPLORE_INTERVAL_UNKNOWN, true);
    // Without any outcome the peer is the one that flights ask.
    assert_eq!(tried.into_iter().flatten().count() as u64, enough);
    assert_eq!(report(&at, S3).latency_p50_ms, Some(50));
    // S3 is the best now, and the peer is the one that nothing is known about.
    let tried = probes(&mut at, HYDRATION_EXPLORE_INTERVAL_UNKNOWN, true);
    assert_eq!(tried.last(), Some(&Some(A)));
    let mut only = selector(&[S3], &[]);
    let tried = probes(&mut only, 2 * HYDRATION_EXPLORE_INTERVAL, true);
    assert!(tried.into_iter().flatten().next().is_none());
}

#[test]
fn each_source_is_tried_out_with_one_chunk_at_a_time_and_within_its_places() {
    let rules = [(S3, HydrationStrategy::Adaptive, Some(1))];
    let mut at = selector(&[A, S3], &rules);
    let next = |at: &mut Selector| {
        let mut probes = (0..HYDRATION_EXPLORE_INTERVAL_UNKNOWN).map(|_| at.probe(ms(0), true));
        probes.find_map(|probe| probe)
    };
    assert_eq!(next(&mut at), Some(S3));
    assert_eq!((next(&mut at), report(&at, S3).inflight), (None, 1));
    // One that was given up has no outcome.
    at.probed(ms(9), &S3, ms(9), None);
    let seen = report(&at, S3);
    assert_eq!((seen.inflight, seen.hits, seen.failures), (0, 0, 0));
    at.begin(&S3, false);
    assert_eq!(next(&mut at), None);
    at.end(ms(9), &S3, None, false);
    assert_eq!(next(&mut at), Some(S3));
    at.probed(ms(9), &S3, ms(9), Some(Answer::TimedOut));
    assert_eq!(report(&at, S3).failures, 1);
}

#[test]
fn trying_a_source_out_costs_it_places_only_if_it_does_not_answer_in_time() {
    let rules = [(S3, HydrationStrategy::Adaptive, Some(2))];
    for (answer, expected) in [
        (Answer::Chunk, Step::Ask(S3)),
        (Answer::Missing, Step::Ask(S3)),
        (Answer::Failed, Step::Ask(S3)),
        (Answer::TimedOut, Step::Wait(None)),
    ] {
        let mut at = selector(&[A, S3], &rules);
        let tried = (0..HYDRATION_EXPLORE_INTERVAL_UNKNOWN).find_map(|_| at.probe(ms(0), true));
        assert_eq!(tried, Some(S3));
        at.probed(ms(9), &S3, ms(9), Some(answer));
        // One of the places is taken.
        at.begin(&S3, false);
        let mut flight = FlightPlan::new(&mut at, true);
        assert_eq!(flight.next(ms(9), &mut at, true), Step::Ask(A));
        flight.answered(ms(9), &mut at, A, Answer::Missing);
        assert_eq!(flight.next(ms(9), &mut at, true), expected, "{answer:?}");
    }
}

#[test]
fn reads_and_prefetch_ask_the_best_source_and_never_try_one_out() {
    let mut at = selector(&[A, S3], &[]);
    teach(&mut at, ms(0), S3, 8, hit(5));
    for number in 0..4 * HYDRATION_EXPLORE_INTERVAL {
        let mut flight = FlightPlan::new(&mut at, number % 2 == 0);
        assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(S3));
        flight.close(ms(0), &mut at);
    }
}

#[test]
fn s3_is_looked_up_only_when_no_peer_can_be_asked() {
    let rules = [(A, HydrationStrategy::Fallback, None)];
    let mut at = selector(&[A, B, S3], &rules);
    teach(&mut at, ms(0), S3, 8, hit(1));
    let mut flight = FlightPlan::new(&mut at, true);
    // S3 ranks first, but nobody knows yet where it has the chunk.
    assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(B));
    assert_eq!(flight.next(ms(100), &mut at, false), UNTIL_SLOW);
    // It turns up while the peer is slow.
    assert_eq!(flight.next(ms(110), &mut at, true), Step::Ask(S3));
    flight.close(ms(110), &mut at);

    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(B));
    flight.answered(ms(10), &mut at, B, Answer::Missing);
    assert_eq!(flight.next(ms(10), &mut at, false), Step::Locate);
    assert!(flight.is_locating());
    assert_eq!(flight.next(ms(10), &mut at, false), Step::Wait(None));
    flight.located(Located::NotFound);
    // The search takes no place and is no outcome.
    assert_eq!(report(&at, S3).misses + report(&at, S3).failures, 0);
    assert_eq!(flight.next(ms(20), &mut at, false), Step::Ask(A));
    flight.answered(ms(30), &mut at, A, Answer::Missing);
    assert_eq!(flight.next(ms(30), &mut at, false), Step::End);
}

#[test]
fn a_lost_packlet_is_looked_up_once_more() {
    let mut at = selector(&[S3], &[]);
    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(S3));
    flight.answered(ms(1), &mut at, S3, Answer::PackletGone);
    assert_eq!(report(&at, S3).failures, 0);
    assert_eq!(flight.next(ms(1), &mut at, false), Step::Locate);
    flight.located(Located::Found);
    assert_eq!(flight.next(ms(2), &mut at, true), Step::Ask(S3));
    flight.answered(ms(3), &mut at, S3, Answer::PackletGone);
    assert_eq!(flight.next(ms(3), &mut at, false), Step::End);
    let seen = report(&at, S3);
    assert_eq!((seen.inflight, seen.failures), (0, 1));
}

#[test]
fn a_full_peer_is_waited_for_together_with_the_search_in_s3() {
    let rules = [(A, HydrationStrategy::Adaptive, Some(1))];
    let mut at = selector(&[A, S3], &rules);
    let mut first = FlightPlan::new(&mut at, true);
    assert_eq!(first.next(ms(0), &mut at, false), Step::Ask(A));
    let mut second = FlightPlan::new(&mut at, true);
    assert_eq!(second.next(ms(0), &mut at, false), Step::Locate);
    assert_eq!(second.next(ms(0), &mut at, false), Step::Wait(None));
    first.answered(ms(10), &mut at, A, Answer::Chunk);
    assert_eq!(second.next(ms(10), &mut at, false), Step::Ask(A));
    second.located(Located::Found);
    second.answered(ms(20), &mut at, A, Answer::Missing);
    assert_eq!(second.next(ms(20), &mut at, true), Step::Ask(S3));

    // The search is of no more use once the index has the chunk.
    let mut third = FlightPlan::new(&mut at, true);
    at.begin(&A, false);
    assert_eq!(third.next(ms(20), &mut at, false), Step::Locate);
    assert!(third.is_locating());
    assert_eq!(third.next(ms(21), &mut at, true), Step::Ask(S3));
    assert!(!third.is_locating());
}

#[test]
fn excluded_sources_are_not_asked_and_failed_reads_count_them() {
    let rules = [
        (A, HydrationStrategy::Never, None),
        (S3, HydrationStrategy::Never, None),
    ];
    let mut at = selector(&[A, B, S3], &rules);
    let mut flight = FlightPlan::new(&mut at, true);
    assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(B));
    flight.answered(ms(1), &mut at, B, Answer::Missing);
    assert_eq!(flight.next(ms(1), &mut at, true), Step::End);
    assert_eq!(at.read_failed(), [A, S3]);
    assert_eq!(at.policy_blocked_reads(), 1);
    assert_eq!(at.read_failed(), [A, S3]);
    assert_eq!(at.policy_blocked_reads(), 2);
    assert_eq!(report(&at, A).strategy, HydrationStrategy::Never);
    // One that is not connected could not have helped. A flight that began before may know better.
    at.set_connected(ms(1), vec![(B, None)]);
    assert!(flight.is_restricted());
    assert!(!FlightPlan::new(&mut at, true).is_restricted());
    assert_eq!(at.read_failed().len(), 0);
    assert_eq!(at.policy_blocked_reads(), 2);
    assert!(!at.may_use_store());
    assert!(selector(&[A], &rules[..1]).may_use_store());

    let mut none = selector(&[S3], &rules);
    let mut flight = FlightPlan::new(&mut none, true);
    assert_eq!(flight.next(ms(0), &mut none, true), Step::End);
}

#[test]
fn a_peer_that_comes_back_during_an_attempt_keeps_the_place_that_it_takes() {
    let mut at = selector(&[A, S3], &[]);
    at.begin(&A, false);
    at.set_connected(ms(0), vec![(S3, None)]);
    at.set_connected(ms(0), vec![(A, None), (S3, None)]);
    assert_eq!(report(&at, A).inflight, 1);
    at.end(ms(1), &A, Some(hit(1)), false);
    assert_eq!((report(&at, A).inflight, report(&at, A).hits), (0, 1));
}

#[test]
fn a_source_in_a_plan_is_not_forgotten_before_the_flight_is_over() {
    let mut at = selector(&[A, B], &[]);
    teach(&mut at, ms(0), B, 8, hit(1));
    let ttl = ms(HYDRATION_SAMPLE_TTL_SECONDS * 1_000);
    let mut flight = FlightPlan::new(&mut at, true);
    at.set_connected(ttl, Vec::new());
    assert_eq!(flight.next(ttl, &mut at, false), Step::Ask(A));
    flight.answered(ttl, &mut at, A, Answer::Missing);
    // To ask it fails at once, which leaves open whether it has the chunk.
    assert_eq!(flight.next(ttl, &mut at, false), Step::Ask(B));
    flight.answered(ttl, &mut at, B, Answer::Failed);
    assert_eq!(flight.next(ttl, &mut at, false), Step::End);
    at.set_connected(ttl, vec![(B, None)]);
    assert_eq!(report(&at, B).hits, 8);
    flight.close(ttl, &mut at);
    at.set_connected(2 * ttl, Vec::new());
    at.set_connected(2 * ttl, vec![(B, None)]);
    assert_eq!(report(&at, B).hits, 0);
}

#[test]
fn the_last_place_at_a_source_is_kept_for_reads() {
    for (places, prefetched) in [(1, 1), (2, 1), (3, 2)] {
        let mut at = selector(&[A], &[(A, HydrationStrategy::Adaptive, Some(places))]);
        let mut flights: Vec<_> = (0..4).map(|_| FlightPlan::new(&mut at, false)).collect();
        let mut asked = 0;
        for flight in &mut flights {
            asked += u32::from(flight.next(ms(0), &mut at, true) == Step::Ask(A));
        }
        assert_eq!(asked, prefetched, "{places}");
        assert!(at.is_awaited());
        let mut read = FlightPlan::new(&mut at, true);
        let has_place = read.next(ms(0), &mut at, true) == Step::Ask(A);
        assert_eq!(has_place, places > 1);
        read.close(ms(0), &mut at);
        // Once somebody waits for a chunk, its place is no longer one of those for prefetch.
        flights[0].raise(ms(0), &mut at);
        let next = flights[prefetched as usize].next(ms(0), &mut at, true);
        assert_eq!(next == Step::Ask(A), places > 1);
        for mut flight in flights {
            flight.close(ms(0), &mut at);
        }
        assert_eq!(report(&at, A).inflight, 0);
        assert!(!at.is_awaited());
    }
}

#[test]
fn a_peer_that_comes_back_keeps_its_outcomes_and_new_rules_apply_at_once() {
    let mut at = selector(&[A, B, S3], &[]);
    teach(&mut at, ms(0), B, 8, hit(5));
    at.set_connected(ms(0), vec![(A, None), (S3, None)]);
    assert_eq!(rank(&at, ms(0)), [A, S3]);
    assert_eq!(at.status(ms(0)).len(), 2);
    let home = SiteLabel::new("home").unwrap();
    at.set_connected(ms(0), vec![(A, None), (B, Some(home.clone())), (S3, None)]);
    assert_eq!(rank(&at, ms(0)), [B, A, S3]);
    assert_eq!(report(&at, B).site, Some(home.clone()));
    // Outcomes that no longer count are dropped with the peer.
    let ttl = ms(HYDRATION_SAMPLE_TTL_SECONDS * 1_000);
    at.set_connected(ttl, vec![(S3, None)]);
    at.set_connected(ttl, vec![(B, Some(home.clone())), (S3, None)]);
    assert_eq!(report(&at, B).hits, 0);

    teach(&mut at, ttl, S3, 8, hit(5));
    let rules = HydrationPolicy {
        local_site: None,
        rules: vec![HydrationRule {
            reader: "home".parse().unwrap(),
            source: "home".parse().unwrap(),
            strategy: HydrationStrategy::Prefer,
            max_concurrency: Some(2),
        }],
    };
    let reader = |site| ReaderIdentity {
        endpoint: IrohEndpointId::from_bytes([9; 32]),
        site,
    };
    at.configure(rules.clone(), reader(None));
    assert_eq!(rank(&at, ttl), [S3, B]);
    at.configure(rules, reader(Some(home.clone())));
    assert_eq!(at.site(), Some(&home));
    assert_eq!(rank(&at, ttl), [B, S3]);
    assert_eq!(report(&at, S3).hits, 8);
}

#[test]
fn a_chunk_that_comes_along_takes_no_place_and_is_hedged_when_it_is_slow() {
    let mut at = selector(&[A, S3], &[]);
    let mut flight = FlightPlan::new(&mut at, true);
    flight.ride(ms(40), &mut at, A, ms(10));
    assert!(flight.is_riding());
    assert_eq!(report(&at, A).inflight, 0);
    let due = ms(10 + HEDGE_DELAY_DEFAULT_MS);
    // It is asked for no sooner than if this flight had asked at that time.
    let wait = Step::Wait(Some(due));
    assert_eq!(flight.next(ms(40), &mut at, true), wait);
    assert_eq!(flight.next(due, &mut at, true), Step::Ask(S3));
    assert_eq!(report(&at, S3).inflight, 1);
    // An answer to an attempt of this flight is not one to the request of the other.
    flight.answered(due, &mut at, A, Answer::Missing);
    assert!(flight.is_riding());
    flight.close(due, &mut at);
    assert_eq!((report(&at, A).inflight, report(&at, S3).inflight), (0, 0));
    assert_eq!(report(&at, A).misses, 0);
}

#[test]
fn a_flight_asks_a_source_itself_if_the_chunk_did_not_come_along() {
    let mut at = selector(&[A], &[]);
    let mut flight = FlightPlan::new(&mut at, false);
    flight.ride(ms(0), &mut at, A, ms(0));
    assert!(matches!(flight.next(ms(1), &mut at, true), Step::Wait(_)));
    flight.raise(ms(2), &mut at);
    assert_eq!(report(&at, A).inflight, 0);
    flight.ride_over();
    assert!(!flight.is_riding());
    assert_eq!(flight.next(ms(3), &mut at, true), Step::Ask(A));
    flight.ride(ms(3), &mut at, A, ms(3));
    assert!(!flight.is_riding());
    flight.answered(ms(4), &mut at, A, Answer::Missing);
    assert_eq!(flight.next(ms(4), &mut at, true), Step::End);
    // A source that was asked, or is not there, brings nothing.
    flight.ride(ms(5), &mut at, A, ms(5));
    flight.ride(ms(5), &mut at, B, ms(5));
    assert!(!flight.is_riding());
}

#[test]
fn a_flight_whose_chunk_was_just_taken_along_gives_its_place_back() {
    for source in [A, S3] {
        let mut at = selector(&[A, S3], &[]);
        let mut flight = FlightPlan::new(&mut at, false);
        let Step::Ask(asked) = flight.next(ms(1), &mut at, true) else {
            panic!("a free source is asked at once");
        };
        assert_eq!(report(&at, asked).inflight, 1);
        assert!(flight.ride_instead(ms(1), &mut at, asked, source, ms(0)));
        assert!(flight.is_riding());
        assert_eq!(report(&at, A).inflight + report(&at, S3).inflight, 0);
        assert!(matches!(flight.next(ms(1), &mut at, true), Step::Wait(_)));
        // Neither of them counts as asked.
        flight.ride_over();
        let mut left = BTreeSet::from([A, S3]);
        while let Step::Ask(id) = flight.next(ms(2), &mut at, true) {
            assert!(left.remove(&id), "{id}");
            flight.answered(ms(2), &mut at, id, Answer::Missing);
        }
        assert!(left.is_empty());
        flight.close(ms(3), &mut at);
    }
    // Only the question that was just decided on can be taken back, and a ride is none.
    let mut at = selector(&[A, S3], &[]);
    let mut flight = FlightPlan::new(&mut at, false);
    let Step::Ask(asked) = flight.next(ms(1), &mut at, true) else {
        panic!("a free source is asked at once");
    };
    let other = if asked == A { S3 } else { A };
    assert!(!flight.ride_instead(ms(1), &mut at, other, other, ms(0)));
    assert_eq!(report(&at, asked).inflight, 1);
    assert!(flight.ride_instead(ms(1), &mut at, asked, asked, ms(0)));
    assert!(!flight.ride_instead(ms(1), &mut at, asked, asked, ms(0)));
    assert!(flight.is_riding());
    flight.close(ms(2), &mut at);
    // A source that the flight must not ask brings it nothing.
    let mut at = selector(&[A], &[]);
    let mut flight = FlightPlan::new(&mut at, false);
    assert_eq!(flight.next(ms(1), &mut at, true), Step::Ask(A));
    assert!(!flight.ride_instead(ms(1), &mut at, A, B, ms(0)));
    assert!(!flight.is_riding());
    assert_eq!(report(&at, A).inflight, 1);
    flight.close(ms(2), &mut at);
}

/// Whether a request to `A` may bring other chunks, and go on for them, while `running` requests
/// for prefetch run and `reads` reads wait. It has `places` places.
fn carries(places: u32, running: u64, reads: u64) -> (bool, bool) {
    let mut at = selector(&[A], &[(A, HydrationStrategy::Adaptive, Some(places))]);
    for _ in 0..running {
        at.begin(&A, true);
    }
    for number in 0..reads {
        let turn = selector::Turn {
            is_prefetch: false,
            number,
        };
        at.wait_at(turn, [A].into());
    }
    assert!(at.may_carry(&A, false));
    let may_carry = at.may_carry(&A, true);
    let goes_on = at.carry(&A);
    assert_eq!(report(&at, A).inflight, running + u64::from(goes_on));
    if goes_on {
        at.carried(ms(5), &A, ms(0), 3, None);
        assert_eq!(report(&at, A).hits, 3);
    }
    assert_eq!(report(&at, A).inflight, running);
    (may_carry, goes_on)
}

#[test]
fn a_request_goes_on_for_other_chunks_only_at_a_place_that_no_read_wants() {
    // One place is kept for reads, and those that wait get theirs first.
    assert_eq!(carries(4, 2, 0), (true, true));
    assert_eq!(carries(4, 3, 0), (false, false));
    assert_eq!(carries(4, 0, 3), (true, true));
    assert_eq!(carries(4, 0, 4), (true, false));
    let mut at = selector(&[A], &[]);
    assert!(!at.carry(&B) && !at.may_carry(&B, true));
}

/// Reads that `A` answers side by side.
fn free_places(at: &mut Selector) -> u32 {
    let mut open = Vec::new();
    let mut count = 0;
    loop {
        let mut flight = FlightPlan::new(at, true);
        let has_place = flight.next(ms(9), at, false) == Step::Ask(A);
        open.push(flight);
        if !has_place {
            break;
        }
        count += 1;
    }
    for flight in &mut open {
        flight.close(ms(9), at);
    }
    count
}

#[test]
fn a_request_that_stops_early_counts_against_its_source() {
    let mut at = selector(&[A], &[]);
    let places = HYDRATION_SOURCE_CONCURRENCY_DEFAULT;
    assert!(at.carry(&A));
    at.carried(ms(9), &A, ms(1), 1, Some(Answer::Failed));
    assert_eq!((report(&at, A).hits, report(&at, A).failures), (1, 1));
    assert_eq!(free_places(&mut at), places);
    // Whether it has brought everything or not, it is slow after as long as an attempt is.
    let slow = HYDRATION_ATTEMPT_TIMEOUT_MS;
    let mut began = 0;
    for (lasted, answer, expected) in [
        (slow - 1, None, places),
        (slow, None, places / 2),
        (3 * slow, Some(Answer::TimedOut), places / 4),
    ] {
        began += 10 * slow;
        assert!(at.carry(&A));
        at.carried(ms(began + lasted), &A, ms(began), 0, answer);
        assert_eq!(free_places(&mut at), expected);
        teach(&mut at, ms(9), A, 1, hit(1));
    }
    assert_eq!(report(&at, A).failures, 2);
}

/// `A` after one of `prefetching` requests for prefetch has turned out to be slow and ended, so
/// that the limit of `places` is halved while the others go on.
fn halved_during_prefetch(places: u32, prefetching: u32) -> Selector {
    let mut at = selector(&[A], &[(A, HydrationStrategy::Adaptive, Some(places))]);
    for _ in 0..prefetching {
        assert!(at.carry(&A));
    }
    at.carried(ms(HYDRATION_ATTEMPT_TIMEOUT_MS), &A, ms(0), 1, None);
    assert_eq!(report(&at, A).inflight, u64::from(prefetching - 1));
    at
}

#[test]
fn a_read_keeps_its_place_when_the_limit_falls_below_the_prefetch_that_runs() {
    // Eight places are left, and seven of them are for prefetch.
    for (still_running, for_reads) in [(6, 2), (7, 1), (8, 1), (9, 1), (14, 1)] {
        let mut at = halved_during_prefetch(16, still_running + 1);
        assert_eq!(free_places(&mut at), for_reads, "{still_running}");
        // No other prefetch begins before enough of them have ended.
        assert_eq!(at.carry(&A), still_running < 7, "{still_running}");
    }
}

#[test]
fn only_one_place_is_not_kept_for_reads_when_the_limit_falls() {
    for (still_running, for_reads) in [(0, 1), (1, 0)] {
        let mut at = halved_during_prefetch(3, still_running + 1);
        assert_eq!(free_places(&mut at), for_reads, "{still_running}");
    }
}

#[test]
fn a_read_waits_for_no_more_than_one_prefetch_when_the_limit_falls_to_one() {
    for (still_running, for_reads) in [(0, 1), (1, 0), (2, 1), (3, 1), (7, 1)] {
        let mut at = halved_during_prefetch(16, still_running + 1);
        for halved in 1..=3 {
            let now = ms((1 + halved) * HYDRATION_ATTEMPT_TIMEOUT_MS);
            at.slow_down(now, &A, now);
        }
        assert_eq!(free_places(&mut at), for_reads, "{still_running}");
        assert_eq!(at.carry(&A), still_running == 0, "{still_running}");
    }
}

/// Numbers that look random and are the same every time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, end: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005);
        self.0 = self.0.wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % end
    }
}

/// Flights and requests that go on for other chunks, which begin and end in any order.
struct Crowd {
    at: Selector,
    now: Duration,
    flights: Vec<(FlightPlan, Vec<ChunkSourceId>)>,
    carried: Vec<(ChunkSourceId, Duration)>,
    flights_max: usize,
}

impl Crowd {
    fn step(&mut self, dice: &mut Dice) {
        self.now += ms([0, 1, 50, 2_000][dice.below(4)]);
        let (now, at) = (self.now, &mut self.at);
        let source = [A, S3][dice.below(2)];
        match dice.below(6) {
            0 | 1 if self.flights.len() < self.flights_max => {
                let mut flight = FlightPlan::new(at, dice.below(2) == 0);
                if dice.below(4) == 0 {
                    flight.ride(now, at, source, now);
                }
                self.flights.push((flight, Vec::new()));
            }
            2 if at.carry(&source) => self.carried.push((source, now)),
            3 if !self.carried.is_empty() => {
                let (id, began) = self.carried.swap_remove(dice.below(self.carried.len()));
                let answer = [None, Some(Answer::Failed), Some(Answer::TimedOut)][dice.below(3)];
                at.carried(now, &id, began, 1, answer);
            }
            4 | 5 if !self.flights.is_empty() => {
                let index = dice.below(self.flights.len());
                let (flight, asked) = &mut self.flights[index];
                let is_over = match (dice.below(4), asked.pop()) {
                    (0, _) => true,
                    (1, id) => {
                        asked.extend(id);
                        flight.raise(now, at);
                        flight.ride_over();
                        false
                    }
                    (_, Some(id)) => {
                        let answers = [Answer::Chunk, Answer::Chunk, Answer::Missing];
                        let failures = [Answer::Failed, Answer::TimedOut];
                        let answer = [&answers[..], &failures[..]].concat()[dice.below(5)];
                        flight.answered(now, at, id, answer);
                        answer == Answer::Chunk
                    }
                    _ => false,
                };
                if is_over {
                    self.flights.swap_remove(index).0.close(now, at);
                }
            }
            _ => {}
        }
        for (flight, asked) in &mut self.flights {
            while let Step::Ask(id) = flight.next(now, at, true) {
                asked.push(id);
            }
        }
    }
}

#[test]
fn requests_never_exceed_the_configured_limit_and_every_place_comes_back() {
    let largest = HYDRATION_SOURCE_CONCURRENCY_MAX;
    for places in [1, 2, 3, HYDRATION_SOURCE_CONCURRENCY_DEFAULT, largest] {
        let rule = |id| (id, HydrationStrategy::Adaptive, Some(places));
        let mut crowd = Crowd {
            at: selector(&[A, S3], &[rule(A), rule(S3)]),
            now: ms(0),
            flights: Vec::new(),
            carried: Vec::new(),
            // Enough to fill both sources and to wait for them.
            flights_max: usize::try_from(3 * places).unwrap(),
        };
        let mut dice = Dice(u64::from(places));
        let mut most = 0;
        for _ in 0..1_500 {
            crowd.step(&mut dice);
            for id in [A, S3] {
                most = most.max(report(&crowd.at, id).inflight);
            }
        }
        assert!(most <= u64::from(places), "{most} of {places}");
        let Crowd {
            mut at,
            now,
            flights,
            carried,
            ..
        } = crowd;
        for (mut flight, _) in flights {
            flight.close(now, &mut at);
        }
        for (id, began) in carried {
            at.carried(now, &id, began, 0, None);
        }
        for id in [A, S3] {
            assert_eq!(report(&at, id).inflight, 0);
            assert!(at.carry(&id), "{places}");
        }
        assert!(!at.is_awaited());
    }
}

#[test]
fn a_read_leaves_its_ride_at_once_although_prefetch_fills_the_reduced_limit() {
    let mut at = halved_during_prefetch(16, 10);
    let now = ms(HYDRATION_ATTEMPT_TIMEOUT_MS + 1);
    let mut flight = FlightPlan::new(&mut at, true);
    flight.ride(now, &mut at, A, ms(1_000));
    assert_eq!(flight.next(now, &mut at, true), Step::Ask(A));
    // The place is for one read at a time.
    let mut other = FlightPlan::new(&mut at, true);
    assert_eq!(other.next(now, &mut at, true), Step::Wait(None));
    flight.answered(now, &mut at, A, Answer::Chunk);
    assert_eq!(other.next(now, &mut at, true), Step::Ask(A));
}

/// A flight for `A` alone whose chunk comes along with a request sent at 0, and that has asked `A`
/// itself after the usual delay, without a budget for hedges.
fn has_left_its_ride(at: &mut Selector) -> FlightPlan {
    while at.budget.spend() {}
    let mut flight = FlightPlan::new(at, true);
    flight.ride(ms(0), at, A, ms(0));
    let due = ms(HEDGE_DELAY_DEFAULT_MS);
    assert_eq!(flight.next(ms(1), at, true), Step::Wait(Some(due)));
    assert_eq!(flight.next(due, at, true), Step::Ask(A));
    assert_eq!(report(at, A).inflight, 1);
    assert!(matches!(flight.next(due, at, true), Step::Wait(Some(_))));
    flight
}

#[test]
fn a_flight_does_not_wait_longer_for_a_ride_than_for_a_request_of_its_own() {
    let mut at = selector(&[A], &[]);
    let mut flight = has_left_its_ride(&mut at);
    // The ride ends without the chunk. The source is not asked once more.
    flight.ride_over();
    assert!(!flight.is_riding());
    flight.answered(ms(200), &mut at, A, Answer::Missing);
    assert_eq!(flight.next(ms(200), &mut at, true), Step::End);
    assert_eq!((report(&at, A).misses, report(&at, A).inflight), (1, 0));

    let mut at = selector(&[A], &[]);
    let mut flight = has_left_its_ride(&mut at);
    // What the source says itself counts, but the ride may still bring the chunk.
    flight.answered(ms(200), &mut at, A, Answer::Missing);
    assert!(matches!(flight.next(ms(200), &mut at, true), Step::Wait(_)));
    flight.ride_over();
    assert_eq!(flight.next(ms(201), &mut at, true), Step::End);

    let mut at = selector(&[A], &[]);
    let mut flight = has_left_its_ride(&mut at);
    flight.answered(ms(200), &mut at, A, Answer::Chunk);
    flight.close(ms(200), &mut at);
    let status = report(&at, A);
    assert_eq!((status.hits, status.hedge_wins, status.inflight), (1, 0, 0));
}

#[test]
fn a_ride_is_left_only_for_a_place_and_for_a_packlet_that_is_known() {
    let due = ms(HEDGE_DELAY_DEFAULT_MS);
    let mut at = selector(&[S3], &[(S3, HydrationStrategy::Adaptive, Some(1))]);
    let mut other = FlightPlan::new(&mut at, true);
    assert_eq!(other.next(ms(0), &mut at, true), Step::Ask(S3));
    let mut flight = FlightPlan::new(&mut at, true);
    flight.ride(ms(0), &mut at, S3, ms(0));
    assert!(matches!(flight.next(due, &mut at, true), Step::Wait(_)));
    other.answered(due, &mut at, S3, Answer::Chunk);
    // Another flight has found the packlet gone meanwhile.
    assert!(matches!(flight.next(due, &mut at, false), Step::Wait(_)));
    assert_eq!(flight.next(due, &mut at, true), Step::Ask(S3));
}
