//! How many flights may ask a second source because the first is slow.

use crate::limits::{HEDGE_ALLOWANCE, HEDGE_BUDGET_PERCENT, HEDGE_WINDOW_FLIGHTS};
use std::collections::VecDeque;

/// Share of the last foreground flights that were hedged.
#[derive(Debug, Default)]
pub(super) struct HedgeBudget {
    /// Foreground flights so far.
    flights: u64,
    /// How many there had been when each of the recent hedges began.
    hedges: VecDeque<u64>,
}

impl HedgeBudget {
    /// Count a flight that somebody waits for.
    pub(super) fn count_flight(&mut self) {
        self.flights += 1;
        let oldest = self.flights.saturating_sub(HEDGE_WINDOW_FLIGHTS);
        while self.hedges.front().is_some_and(|at| *at <= oldest) {
            self.hedges.pop_front();
        }
    }

    /// Hedges among the flights that count.
    #[cfg(test)]
    pub(super) fn spent(&self) -> usize {
        self.hedges.len()
    }

    /// Take one hedge from the budget. Returns `false` if none is left.
    pub(super) fn spend(&mut self) -> bool {
        let recent = self.flights.min(HEDGE_WINDOW_FLIGHTS);
        let limit = (recent * HEDGE_BUDGET_PERCENT / 100).max(HEDGE_ALLOWANCE);
        let hedged = u64::try_from(self.hedges.len()).unwrap_or(u64::MAX);
        if hedged >= limit {
            return false;
        }
        self.hedges.push_back(self.flights);
        assert!(hedged < limit);
        true
    }
}
