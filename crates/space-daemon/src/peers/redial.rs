//! When a peer whose session has ended is dialed again.
//!
//! The first time that is at once, because reads may have no other source. A peer that cannot be
//! reached, or whose sessions do not last, is dialed ever later, and is then left to the refresh.

use crate::limits::{PEER_REDIAL_BACKOFF_MAX, PEER_REDIAL_BACKOFF_MIN, PEER_SESSION_STEADY};
use space_core::model::IrohEndpointId;
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, Default)]
struct Redial {
    /// How long to wait before the next dial.
    delay: Duration,
    /// When that is, unless the peer is connected, is being dialed or is left to the refresh.
    due: Option<Instant>,
}

impl Redial {
    /// Have the peer dialed after the current delay, and later the next time.
    fn put_off(&mut self, now: Instant) {
        self.due = (self.delay <= PEER_REDIAL_BACKOFF_MAX).then(|| now + self.delay);
        if self.due.is_some() {
            self.delay = (self.delay * 2).max(PEER_REDIAL_BACKOFF_MIN);
        }
    }
}

/// The peers whose sessions have ended.
#[derive(Debug, Default)]
pub(super) struct Redials(BTreeMap<IrohEndpointId, Redial>);

impl Redials {
    /// Note at `now` that a session to `peer` has ended, which was dialed at `began`.
    pub(super) fn ended(&mut self, peer: IrohEndpointId, began: Instant, now: Instant) {
        let redial = self.0.entry(peer).or_default();
        if now.saturating_duration_since(began) >= PEER_SESSION_STEADY {
            redial.delay = Duration::ZERO;
        }
        redial.put_off(now);
    }

    /// Note that a dial of `peer`, which [`Redials::take_due`] has returned, has failed at `now`.
    pub(super) fn failed(&mut self, peer: &IrohEndpointId, now: Instant) {
        if let Some(redial) = self.0.get_mut(peer) {
            redial.put_off(now);
        }
    }

    /// When the next peer is to be dialed.
    pub(super) fn next_due(&self) -> Option<Instant> {
        self.0.values().filter_map(|redial| redial.due).min()
    }

    /// The peers to dial at `now`. They are not returned again before their dials have failed.
    pub(super) fn take_due(&mut self, now: Instant) -> Vec<IrohEndpointId> {
        let mut due = Vec::new();
        for (peer, redial) in &mut self.0 {
            if redial.due.is_some_and(|at| at <= now) {
                redial.due = None;
                due.push(*peer);
            }
        }
        due
    }

    /// Forget the peers that `is_known` does not know.
    pub(super) fn retain(&mut self, is_known: impl Fn(&IrohEndpointId) -> bool) {
        self.0.retain(|peer, _| is_known(peer));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: IrohEndpointId = IrohEndpointId::from_bytes([1; 32]);
    const OTHER: IrohEndpointId = IrohEndpointId::from_bytes([2; 32]);

    /// The delays after which the peer is dialed while no dial succeeds.
    fn delays(redials: &mut Redials, mut now: Instant) -> Vec<Duration> {
        let mut delays = Vec::new();
        while let Some(due) = redials.next_due() {
            delays.push(due - now);
            now = due;
            assert_eq!(redials.take_due(now), [PEER]);
            assert!(redials.next_due().is_none());
            redials.failed(&PEER, now);
        }
        delays
    }

    fn expected() -> Vec<Duration> {
        let doubled = std::iter::successors(Some(PEER_REDIAL_BACKOFF_MIN), |last| Some(*last * 2));
        let later = doubled.take_while(|delay| *delay <= PEER_REDIAL_BACKOFF_MAX);
        std::iter::once(Duration::ZERO).chain(later).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_peer_is_dialed_at_once_and_then_ever_later_until_the_refresh_does_it() {
        let mut redials = Redials::default();
        let now = Instant::now();
        redials.ended(PEER, now, now);
        assert_eq!(delays(&mut redials, now), expected());
        assert!(expected().len() > 3);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_session_that_has_lasted_makes_the_next_dial_immediate() {
        let moment = Duration::from_millis(1);
        for (lasted, is_steady) in [
            (PEER_SESSION_STEADY.checked_sub(moment).unwrap(), false),
            (PEER_SESSION_STEADY, true),
            (PEER_SESSION_STEADY + moment, true),
        ] {
            let mut redials = Redials::default();
            let began = Instant::now();
            redials.ended(PEER, began, began);
            assert_eq!(redials.take_due(began), [PEER]);
            let now = began + lasted;
            redials.ended(PEER, began, now);
            let expected = if is_steady {
                Duration::ZERO
            } else {
                PEER_REDIAL_BACKOFF_MIN
            };
            assert_eq!(redials.next_due(), Some(now + expected), "{lasted:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_whose_sessions_never_last_is_left_to_the_refresh() {
        let mut redials = Redials::default();
        let mut now = Instant::now();
        let mut dials = 0;
        redials.ended(PEER, now, now);
        while let Some(due) = redials.next_due() {
            now = due;
            assert_eq!(redials.take_due(now), [PEER]);
            dials += 1;
            redials.ended(PEER, now, now);
        }
        assert_eq!(dials, expected().len());
        // Also after the refresh has dialed it.
        redials.ended(PEER, now, now);
        assert!(redials.next_due().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn peers_do_not_wait_for_each_other_and_unknown_ones_are_forgotten() {
        let mut redials = Redials::default();
        let now = Instant::now();
        redials.ended(PEER, now, now);
        assert_eq!(redials.take_due(now), [PEER]);
        redials.failed(&PEER, now);
        redials.ended(OTHER, now, now);
        assert_eq!(redials.next_due(), Some(now));
        assert_eq!(redials.take_due(now), [OTHER]);
        assert_eq!(redials.next_due(), Some(now + PEER_REDIAL_BACKOFF_MIN));
        redials.retain(|peer| *peer == OTHER);
        assert!(redials.next_due().is_none());
        redials.failed(&PEER, now);
        assert!(redials.next_due().is_none());
    }
}
