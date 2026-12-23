//! What recent attempts say about one source.

use crate::limits::{
    HEDGE_DELAY_DEFAULT_MS, HEDGE_DELAY_MAX_MS, HEDGE_DELAY_MIN_MS, HYDRATION_COOLDOWN_SECONDS,
    HYDRATION_FAILURES_MAX, HYDRATION_HIT_RATE_FLOOR, HYDRATION_SAMPLES_MAX, HYDRATION_SAMPLES_MIN,
    HYDRATION_SAMPLE_TTL_SECONDS,
};
use std::{collections::VecDeque, time::Duration};

const TTL: Duration = Duration::from_secs(HYDRATION_SAMPLE_TTL_SECONDS);
const COOLDOWN: Duration = Duration::from_secs(HYDRATION_COOLDOWN_SECONDS);

/// How one attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The chunk arrived after this time.
    Hit(Duration),
    /// The source does not have the chunk.
    Miss,
    /// The attempt failed or took too long.
    Failure,
    /// An attempt that was started later has won after this time.
    Outrun(Duration),
}

/// What the outcomes of a source say about its speed. Sorts from the best to the worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Cost {
    /// Median latency divided by hit rate.
    Known(Duration),
    /// There are too few outcomes.
    Unknown,
    /// There are enough outcomes, and none of them shows how long a chunk takes.
    NeverHit,
}

/// Recent outcomes of one source, the oldest first.
#[derive(Debug, Default)]
pub(super) struct Outcomes {
    retained: VecDeque<(Duration, Outcome)>,
    failures_in_a_row: u32,
    cools_until: Duration,
}

impl Outcomes {
    pub(super) fn record(&mut self, now: Duration, outcome: Outcome) {
        match outcome {
            Outcome::Hit(_) | Outcome::Miss => self.failures_in_a_row = 0,
            Outcome::Failure => {
                self.failures_in_a_row = self.failures_in_a_row.saturating_add(1);
                if self.failures_in_a_row >= HYDRATION_FAILURES_MAX {
                    self.cools_until = now + COOLDOWN;
                }
            }
            Outcome::Outrun(_) => {}
        }
        while self.retained.front().is_some_and(|at| !is_young(now, at.0)) {
            self.retained.pop_front();
        }
        if self.retained.len() == HYDRATION_SAMPLES_MAX {
            self.retained.pop_front();
        }
        self.retained.push_back((now, outcome));
        assert!(self.retained.len() <= HYDRATION_SAMPLES_MAX);
    }

    fn young(&self, now: Duration) -> impl Iterator<Item = Outcome> + '_ {
        let young = self.retained.iter().filter(move |at| is_young(now, at.0));
        young.map(|(_, outcome)| *outcome)
    }

    /// Number of outcomes that count at `now`.
    pub(super) fn len(&self, now: Duration) -> usize {
        self.young(now).count()
    }

    /// Whether the source has just failed several times in a row.
    pub(super) fn is_cooling(&self, now: Duration) -> bool {
        now < self.cools_until
    }

    /// The latencies at `now` in ascending order, or none if there are too few outcomes.
    fn latencies(&self, now: Duration) -> Vec<Duration> {
        if self.len(now) < HYDRATION_SAMPLES_MIN {
            return Vec::new();
        }
        let latency = |outcome| match outcome {
            Outcome::Hit(latency) | Outcome::Outrun(latency) => Some(latency),
            Outcome::Miss | Outcome::Failure => None,
        };
        let mut latencies: Vec<Duration> = self.young(now).filter_map(latency).collect();
        latencies.sort_unstable();
        latencies
    }

    /// The latency that `percent` of the outcomes do not exceed, if there are enough of them.
    pub(super) fn latency(&self, now: Duration, percent: usize) -> Option<Duration> {
        assert!((1..=100).contains(&percent));
        let latencies = self.latencies(now);
        let rank = (latencies.len() * percent).div_ceil(100);
        latencies.get(rank.checked_sub(1)?).copied()
    }

    pub(super) fn cost(&self, now: Duration) -> Cost {
        if self.len(now) < HYDRATION_SAMPLES_MIN {
            return Cost::Unknown;
        }
        let Some(median) = self.latency(now, 50) else {
            return Cost::NeverHit;
        };
        let (mut hits, mut asked) = (0_u32, 0_u32);
        for outcome in self.young(now) {
            hits += u32::from(matches!(outcome, Outcome::Hit(_)));
            asked += u32::from(!matches!(outcome, Outcome::Outrun(_)));
        }
        assert!(hits <= asked);
        // A source that has only been outrun has not shown that it lacks chunks.
        let cost = match (hits, asked) {
            (_, 0) => median,
            (hits, asked) if hits * HYDRATION_HIT_RATE_FLOOR <= asked => {
                median * HYDRATION_HIT_RATE_FLOOR
            }
            (hits, asked) => median * asked / hits,
        };
        assert!(cost >= median);
        Cost::Known(cost)
    }

    /// How long to wait for this source before another one is asked as well.
    pub(super) fn hedge_delay(&self, now: Duration) -> Duration {
        let (min, max) = (HEDGE_DELAY_MIN_MS, HEDGE_DELAY_MAX_MS);
        let limits = (Duration::from_millis(min), Duration::from_millis(max));
        self.latency(now, 95)
            .map_or(Duration::from_millis(HEDGE_DELAY_DEFAULT_MS), |p95| {
                p95.clamp(limits.0, limits.1)
            })
    }
}

fn is_young(now: Duration, at: Duration) -> bool {
    now.saturating_sub(at) < TTL
}
