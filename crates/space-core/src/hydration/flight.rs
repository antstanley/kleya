//! One flight: which source it asks next.

use super::{
    outcomes::Outcome,
    selector::{Selector, Turn},
};
use crate::{limits::HYDRATION_ATTEMPT_TIMEOUT_MS, model::ChunkSourceId};
use std::{collections::BTreeSet, time::Duration};

/// An attempt that takes longer is slow, even if bytes still arrive.
pub(super) const SLOW: Duration = Duration::from_millis(HYDRATION_ATTEMPT_TIMEOUT_MS);

/// How often one flight can be told that S3 has lost the packlet with its chunk. After that S3
/// has failed.
const S3_LOSSES_MAX: u32 = 2;

/// What a flight does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Ask this source. The place is taken; [`FlightPlan::answered`] gives it back.
    Ask(ChunkSourceId),
    /// Find out whether S3 has the chunk, and call [`FlightPlan::located`]. Go on meanwhile.
    Locate,
    /// Ask again when an attempt or the search in S3 has ended, a place has become free, somebody
    /// begins to wait for the chunk, or at this time.
    Wait(Option<Duration>),
    /// Every source was asked, and none has delivered the chunk.
    End,
}

/// How a source has answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// With the verified chunk.
    Chunk,
    /// It does not have it.
    Missing,
    /// Not, or with something else.
    Failed,
    /// Not in time.
    TimedOut,
    /// S3 no longer has the packlet that held the chunk. Another one may hold it.
    PackletGone,
}

/// Whether S3 can be asked for the chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Located {
    /// It is known which packlet holds the chunk.
    Found,
    /// No packlet holds the chunk, or that could not be found out in time.
    NotFound,
}

struct Attempt {
    source: ChunkSourceId,
    began: Duration,
    is_hedge: bool,
    /// Whether nobody waits for the chunk.
    is_prefetch: bool,
    /// Whether the chunk comes along with the request of another flight, which has the place.
    is_ride: bool,
}

impl Attempt {
    /// When the attempt counts as slow.
    fn slow_at(&self) -> Duration {
        self.began + SLOW
    }

    /// Give its place back, if it has one.
    fn end(&self, now: Duration, selector: &mut Selector, outcome: Option<Outcome>) {
        if !self.is_ride {
            selector.end(now, &self.source, outcome, self.is_prefetch);
        }
    }
}

/// The state of one flight. Call [`FlightPlan::next`] until it says to wait or to end.
pub struct FlightPlan {
    /// Every source that the flight may ask.
    held: BTreeSet<ChunkSourceId>,
    /// Those that have not been asked yet.
    left: BTreeSet<ChunkSourceId>,
    /// Whether the rules exclude a source that was connected when the flight began.
    is_restricted: bool,
    running: Vec<Attempt>,
    /// Attempts that may run at the same time: two once the flight is hedged.
    lanes: usize,
    /// When to hedge. `None` if that was decided already.
    hedge_at: Option<Duration>,
    /// Until when somebody waits for a place at the best source, though a worse one has a place.
    patient_until: Option<Duration>,
    turn: Turn,
    /// Whether a peer has failed or not answered in time.
    peer_has_failed: bool,
    is_locating: bool,
    /// The source of a ride for as long as this flight has not asked that source itself.
    ridden: Option<ChunkSourceId>,
    s3_losses: u32,
}

impl FlightPlan {
    /// Plan a flight over the sources that are connected now. [`FlightPlan::close`] has to follow.
    #[must_use]
    pub fn new(selector: &mut Selector, is_foreground: bool) -> Self {
        if is_foreground {
            selector.budget.count_flight();
        }
        let held = selector.hold();
        Self {
            left: held.clone(),
            held,
            is_restricted: !selector.excluded().is_empty(),
            running: Vec::new(),
            lanes: 1,
            hedge_at: None,
            patient_until: None,
            turn: selector.next_turn(!is_foreground),
            peer_has_failed: false,
            is_locating: false,
            ridden: None,
            s3_losses: 0,
        }
    }

    /// Whether somebody waits for the chunk.
    const fn is_foreground(&self) -> bool {
        !self.turn.is_prefetch
    }

    /// Note that somebody waits for the chunk now.
    pub fn raise(&mut self, now: Duration, selector: &mut Selector) {
        if self.is_foreground() {
            return;
        }
        selector.budget.count_flight();
        selector.wait_at(self.turn, BTreeSet::new());
        self.turn.is_prefetch = false;
        for attempt in &mut self.running {
            assert!(attempt.is_prefetch);
            attempt.is_prefetch = false;
            if !attempt.is_ride {
                selector.raise(&attempt.source);
            }
        }
        if let [attempt] = self.running.as_slice() {
            self.hedge_at = Some(attempt.began + selector.hedge_delay(now, &attempt.source));
        }
    }

    /// Note that a request to `source`, which was sent for the chunk of another flight at `began`,
    /// brings the chunk of this one as well. This flight need not ask that source, and waits for
    /// it as for an attempt of its own. [`FlightPlan::ride_over`] has to follow if it does not
    /// bring the chunk.
    ///
    /// Changes nothing if this flight has asked somebody already or must not ask `source`.
    pub fn ride(
        &mut self,
        now: Duration,
        selector: &mut Selector,
        source: ChunkSourceId,
        began: Duration,
    ) {
        if !self.running.is_empty() || !self.left.remove(&source) {
            return;
        }
        self.ridden = Some(source);
        selector.wait_at(self.turn, BTreeSet::new());
        self.patient_until = None;
        self.is_locating &= source != ChunkSourceId::S3;
        if self.is_foreground() {
            self.hedge_at = Some(began + selector.hedge_delay(now, &source));
        }
        self.running.push(Attempt {
            source,
            began,
            is_hedge: false,
            is_prefetch: self.turn.is_prefetch,
            is_ride: true,
        });
    }

    /// Take the [`Step::Ask`] for `asked` back, which nobody has acted on yet: meanwhile a request
    /// to `source`, sent at `began`, has taken the chunk along. Then this is
    /// [`FlightPlan::ride`]. Returns whether the flight rides now. If it must not ask `source`, it
    /// does not, and has to ask `asked` after all.
    #[must_use]
    pub fn ride_instead(
        &mut self,
        now: Duration,
        selector: &mut Selector,
        asked: ChunkSourceId,
        source: ChunkSourceId,
        began: Duration,
    ) -> bool {
        let [attempt] = self.running.as_slice() else {
            return false;
        };
        let may_ride = source == asked || self.left.contains(&source);
        if attempt.is_ride || attempt.source != asked || !may_ride {
            return false;
        }
        attempt.end(now, selector, None);
        self.running.clear();
        let is_new = self.left.insert(asked);
        assert!(is_new);
        self.ride(now, selector, source, began);
        assert!(self.is_riding());
        true
    }

    /// Whether the chunk comes along with the request of another flight.
    #[must_use]
    pub fn is_riding(&self) -> bool {
        self.running.iter().any(|attempt| attempt.is_ride)
    }

    /// Note that this request is over and has not brought the chunk. That says nothing about its
    /// source, so this flight asks it itself.
    pub fn ride_over(&mut self) {
        let Some(index) = self.running.iter().position(|attempt| attempt.is_ride) else {
            return;
        };
        self.running.remove(index);
        if let Some(source) = self.ridden.take() {
            let is_new = self.left.insert(source);
            assert!(is_new);
        }
        assert!(!self.is_riding());
    }

    /// Decide what to do now. `in_index` says whether it is known where S3 has the chunk.
    pub fn next(&mut self, now: Duration, selector: &mut Selector, in_index: bool) -> Step {
        assert!(self.running.len() <= self.lanes && self.lanes <= 2);
        self.note_slow(now, selector);
        if self.running.len() < self.lanes {
            if let Some(source) = self.choose(now, selector, in_index) {
                return self.ask(now, selector, source, false);
            }
        }
        if self.running.is_empty() {
            return self.wait_for_source(now, selector, in_index);
        }
        match self.hedge_at {
            Some(at) if at <= now => self.hedge(now, selector, in_index),
            _ => self.wait_for_answer(now),
        }
    }

    /// Reduce the load on every source whose attempt has turned out to be slow. That must not wait
    /// for the end of the attempt: whoever waits for the chunk may give up before.
    fn note_slow(&self, now: Duration, selector: &mut Selector) {
        for attempt in &self.running {
            if attempt.slow_at() <= now {
                selector.slow_down(now, &attempt.source, attempt.began);
            }
        }
    }

    /// Wait for the attempts that run, or until it is time to hedge or one turns out to be slow.
    fn wait_for_answer(&self, now: Duration) -> Step {
        assert!(!self.running.is_empty());
        let slow_at = self.running.iter().map(Attempt::slow_at);
        let next = slow_at.chain(self.hedge_at).filter(|at| now < *at).min();
        Step::Wait(next)
    }

    /// The sources that may be asked now if they have a place. `fallback` ones have to wait until
    /// nothing else is left or runs.
    fn candidates(&self, selector: &Selector) -> BTreeSet<ChunkSourceId> {
        let (last, first): (BTreeSet<_>, BTreeSet<_>) =
            self.left.iter().partition(|id| selector.is_fallback(id));
        if first.is_empty() && self.running.is_empty() {
            last
        } else {
            first
        }
    }

    /// The sources that are good enough to be asked now, the best first, whether or not they have
    /// a place. A source other than the best one has to be worth it, unless the flight has already
    /// waited for long.
    fn acceptable(&self, now: Duration, selector: &Selector, in_index: bool) -> Vec<ChunkSourceId> {
        let mut known = self.candidates(selector);
        known.retain(|id| in_index || *id != ChunkSourceId::S3);
        // Peers often hang together, when the network between the hosts does, and a few attempts
        // take all the time that a cold read has.
        if self.peer_has_failed && known.contains(&ChunkSourceId::S3) {
            return vec![ChunkSourceId::S3];
        }
        let mut ranked = selector.rank(now, &known);
        let is_late = self.patient_until.is_some_and(|until| now >= until);
        if let (Some(best), true) = (ranked.first().copied(), self.running.is_empty() && !is_late) {
            ranked.retain(|id| *id == best || selector.is_worth(now, &best, id, self.turn));
        }
        ranked
    }

    fn choose(&self, now: Duration, selector: &Selector, in_index: bool) -> Option<ChunkSourceId> {
        let acceptable = self.acceptable(now, selector, in_index);
        let mut acceptable = acceptable.into_iter();
        acceptable.find(|id| selector.has_place(id, self.turn))
    }

    fn ask(
        &mut self,
        now: Duration,
        selector: &mut Selector,
        source: ChunkSourceId,
        is_hedge: bool,
    ) -> Step {
        let was_left = self.left.remove(&source);
        assert!(was_left);
        selector.wait_at(self.turn, BTreeSet::new());
        let is_prefetch = self.turn.is_prefetch;
        selector.begin(&source, is_prefetch);
        self.patient_until = None;
        // S3 is only asked for a chunk that is in the index, so the search is over.
        self.is_locating &= source != ChunkSourceId::S3;
        self.running.push(Attempt {
            source,
            began: now,
            is_hedge,
            is_prefetch,
            is_ride: false,
        });
        if self.is_foreground() && self.lanes == 1 {
            self.hedge_at = Some(now + selector.hedge_delay(now, &source));
        }
        Step::Ask(source)
    }

    /// Nothing runs, and no source can be asked now.
    fn wait_for_source(&mut self, now: Duration, selector: &mut Selector, in_index: bool) -> Step {
        let candidates = self.candidates(selector);
        if candidates.is_empty() {
            assert!(self.left.is_empty() && !self.is_locating);
            return Step::End;
        }
        let is_unknown = !in_index && candidates.contains(&ChunkSourceId::S3);
        let wanted = self.acceptable(now, selector, in_index);
        let known = candidates.len() - usize::from(is_unknown);
        let is_choosy = self.is_foreground() && wanted.len() < known;
        if let (true, None, Some(best)) = (is_choosy, self.patient_until, wanted.first()) {
            self.patient_until = Some(now + selector.hedge_delay(now, best));
        }
        selector.wait_at(self.turn, wanted.into_iter().collect());
        if is_unknown && !self.is_locating {
            self.is_locating = true;
            return Step::Locate;
        }
        Step::Wait(self.patient_until.filter(|until| now < *until))
    }

    /// The source of a ride, if it can be asked for the chunk itself. What lies before the chunk
    /// in the request of the other flight may take much longer than the chunk alone.
    fn source_of_ride(&self, selector: &Selector, in_index: bool) -> Option<ChunkSourceId> {
        let source = self.ridden?;
        let is_known = in_index || source != ChunkSourceId::S3;
        (is_known && selector.has_place(&source, self.turn)).then_some(source)
    }

    /// The attempt that runs is slow. Ask another source as well, if one can be asked, or that of a
    /// ride itself. The latter costs no more than if there had been no ride.
    fn hedge(&mut self, now: Duration, selector: &mut Selector, in_index: bool) -> Step {
        assert!(self.is_foreground() && self.lanes == 1);
        // Without the budget a flight waits for as long as it would for a source that is silent.
        let slow_at = self.running.first().map(Attempt::slow_at);
        let is_silent = slow_at.is_some_and(|at| at <= now);
        let other = self.choose(now, selector, in_index);
        if let Some(source) = other.filter(|_| is_silent || selector.budget.spend()) {
            self.hedge_at = None;
            self.lanes = 2;
            return self.ask(now, selector, source, true);
        }
        if let Some(source) = self.source_of_ride(selector, in_index) {
            self.ridden = None;
            self.left.insert(source);
            self.hedge_at = None;
            self.lanes = 2;
            return self.ask(now, selector, source, false);
        }
        if other.is_some() && self.ridden.is_none() {
            self.hedge_at = slow_at;
        }
        self.wait_for_answer(now)
    }

    /// Whether a source might have the chunk that was not asked because of the rules.
    #[must_use]
    pub const fn is_restricted(&self) -> bool {
        self.is_restricted
    }

    /// Whether the search that [`Step::Locate`] asked for is still of use.
    #[must_use]
    pub const fn is_locating(&self) -> bool {
        self.is_locating
    }

    /// Note the end of that search.
    pub fn located(&mut self, located: Located) {
        assert!(self.is_locating);
        self.is_locating = false;
        if located == Located::NotFound {
            self.left.remove(&ChunkSourceId::S3);
        }
    }

    /// Note how the attempt against `source` has ended. After [`Answer::Chunk`] the flight is over,
    /// and the caller cancels the other attempt.
    pub fn answered(
        &mut self,
        now: Duration,
        selector: &mut Selector,
        source: ChunkSourceId,
        answer: Answer,
    ) {
        let answered = |at: &Attempt| at.source == source && !at.is_ride;
        let Some(index) = self.running.iter().position(answered) else {
            return;
        };
        let ended = self.running.remove(index);
        let outcome = match answer {
            Answer::Chunk => Some(Outcome::Hit(now.saturating_sub(ended.began))),
            Answer::Missing => Some(Outcome::Miss),
            Answer::Failed | Answer::TimedOut => Some(Outcome::Failure),
            Answer::PackletGone => {
                self.s3_losses += 1;
                if self.s3_losses < S3_LOSSES_MAX {
                    self.left.insert(source);
                    None
                } else {
                    Some(Outcome::Failure)
                }
            }
        };
        self.peer_has_failed |=
            source != ChunkSourceId::S3 && matches!(answer, Answer::Failed | Answer::TimedOut);
        ended.end(now, selector, outcome);
        if answer == Answer::TimedOut || ended.slow_at() <= now {
            selector.slow_down(now, &source, ended.began);
        }
        if answer == Answer::Chunk {
            if ended.is_hedge {
                selector.count_hedge_win(&source);
            }
            self.cancel_outrun(now, selector, ended.began);
        }
    }

    /// The attempt that began at `winner` has brought the chunk. One that began before it was slow,
    /// and counts as that. One that began later says nothing.
    fn cancel_outrun(&mut self, now: Duration, selector: &mut Selector, winner: Duration) {
        self.left.clear();
        for attempt in self.running.drain(..) {
            let elapsed = now.saturating_sub(attempt.began);
            let was_outrun = attempt.began < winner;
            let outcome = was_outrun.then_some(Outcome::Outrun(elapsed));
            attempt.end(now, selector, outcome);
        }
    }

    /// Give back everything that the flight holds, because it is over or was aborted.
    pub fn close(&mut self, now: Duration, selector: &mut Selector) {
        selector.wait_at(self.turn, BTreeSet::new());
        self.left.clear();
        for attempt in self.running.drain(..) {
            attempt.end(now, selector, None);
        }
        selector.release(&std::mem::take(&mut self.held));
        assert!(self.running.is_empty());
    }
}
