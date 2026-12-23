//! Ranking, samples, hedging, places and rules, with times that the tests choose.

use super::{
    hedge::HedgeBudget,
    outcomes::{Cost, Outcome, Outcomes},
    *,
};
use crate::{
    limits::{
        HEDGE_ALLOWANCE, HEDGE_BUDGET_PERCENT, HEDGE_DELAY_DEFAULT_MS, HEDGE_DELAY_MAX_MS,
        HEDGE_DELAY_MIN_MS, HEDGE_WINDOW_FLIGHTS, HYDRATION_COOLDOWN_SECONDS,
        HYDRATION_EXPLORE_INTERVAL, HYDRATION_FAILURES_MAX, HYDRATION_SAMPLES_MAX,
        HYDRATION_SAMPLES_MIN, HYDRATION_SAMPLE_TTL_SECONDS, HYDRATION_SOURCE_CONCURRENCY_DEFAULT,
    },
    model::{
        ChunkSourceId, HydrationPolicy, HydrationRule, HydrationSourceStatus, HydrationStrategy,
        IrohEndpointId, ReaderIdentity, SiteLabel,
    },
};
use std::time::Duration;

const S3: ChunkSourceId = ChunkSourceId::S3;
const A: ChunkSourceId = peer(1);
const B: ChunkSourceId = peer(2);
const C: ChunkSourceId = peer(3);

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
        at.begin(&source);
        at.end(now, &source, Some(seen));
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
    assert_eq!(flight.next(ms(900), &mut at, true), Step::Wait(None));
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
    assert_eq!(flight.next(ms(100), &mut at, false), Step::Wait(None));
    // A source that misses is replaced without a budget.
    flight.answered(ms(200), &mut at, A, Answer::Missing);
    assert_eq!(flight.next(ms(200), &mut at, false), Step::Ask(B));
}

#[test]
fn prefetch_does_not_hedge_until_somebody_waits() {
    let mut at = selector(&[A, B], &[]);
    let mut flight = FlightPlan::new(&mut at, false);
    assert_eq!(flight.next(ms(0), &mut at, false), Step::Ask(A));
    assert_eq!(flight.next(ms(3_000), &mut at, false), Step::Wait(None));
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
    assert_eq!(flight.next(ms(110), &mut at, true), Step::Wait(None));
    flight.answered(ms(120), &mut at, B, Answer::TimedOut);
    assert_eq!(flight.next(ms(120), &mut at, true), Step::Ask(A));
    flight.answered(ms(130), &mut at, A, Answer::Chunk);

    let mut only = selector(&[A], &rules);
    let mut flight = FlightPlan::new(&mut only, true);
    assert_eq!(flight.next(ms(0), &mut only, true), Step::Ask(A));
    let due = Step::Wait(Some(ms(100)));
    assert_eq!(flight.next(ms(0), &mut only, true), due);
    assert_eq!(flight.next(ms(100), &mut only, true), Step::Wait(None));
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

#[test]
fn a_timeout_halves_the_places_of_a_source_and_a_hit_adds_one() {
    let mut at = selector(&[A], &[]);
    let places = |at: &mut Selector| {
        let mut open = Vec::new();
        loop {
            let mut flight = FlightPlan::new(at, false);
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
    for expected in 2..=default + 2 {
        end(&mut at, Answer::Chunk);
        assert_eq!(places(&mut at), expected.min(default));
    }
}

#[test]
fn one_in_sixteen_prefetch_flights_tries_the_least_known_source() {
    let rules = [(C, HydrationStrategy::Fallback, None)];
    let mut at = selector(&[A, B, C, S3], &rules);
    teach(&mut at, ms(0), A, 20, hit(5));
    teach(&mut at, ms(0), B, 10, hit(50));
    teach(&mut at, ms(0), S3, 9, hit(40));
    let mut asked = Vec::new();
    for _ in 0..2 * HYDRATION_EXPLORE_INTERVAL {
        let mut flight = FlightPlan::new(&mut at, false);
        let Step::Ask(source) = flight.next(ms(0), &mut at, true) else {
            panic!("there are places")
        };
        asked.push(source);
        flight.close(ms(0), &mut at);
    }
    let interval = usize::try_from(HYDRATION_EXPLORE_INTERVAL).unwrap();
    for (index, source) in asked.iter().enumerate() {
        let expected = if (index + 1) % interval == 0 { S3 } else { A };
        assert_eq!(*source, expected, "{index}");
    }
    // With equal knowledge it is the one that reads use least.
    teach(&mut at, ms(0), B, 64, hit(50));
    teach(&mut at, ms(0), S3, 64, hit(40));
    teach(&mut at, ms(0), A, 64, hit(5));
    let ranked = rank(&at, ms(0));
    assert_eq!(at.least_known(ms(0), &ranked[..3]), Some(B));
    // Reads never explore.
    for _ in 0..40 {
        let mut flight = FlightPlan::new(&mut at, true);
        assert_eq!(flight.next(ms(0), &mut at, true), Step::Ask(A));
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
    assert_eq!(flight.next(ms(100), &mut at, false), Step::Wait(None));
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
    assert_eq!(report(&at, A).strategy, HydrationStrategy::Never);
    // One that is not connected could not have helped.
    at.set_connected(ms(1), vec![(B, None)]);
    assert_eq!(at.read_failed().len(), 0);
    assert_eq!(at.policy_blocked_reads(), 1);

    let mut none = selector(&[S3], &rules);
    let mut flight = FlightPlan::new(&mut none, true);
    assert_eq!(flight.next(ms(0), &mut none, true), Step::End);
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
