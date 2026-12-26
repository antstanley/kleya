//! The order in which a pass takes changes over, so that every state in between is a safe one.

use super::PassPurpose;
use crate::limits::COPY_READ_ATTEMPTS_MAX;

/// One step of a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassStep {
    /// Read the state of Git and keep it in memory, loose refs before `packed-refs`.
    ReadGitState,
    /// Store new objects of Git. List loose ones before packs, and packs until nothing changes.
    StoreObjects,
    /// Read the state of Git once more, and compare.
    ReadGitStateAgain,
    /// List the trees, and store new and changed files.
    StoreFiles,
    /// Store the state of Git from the first step, in one transaction.
    StoreGitState,
    /// List the trees once more, and store what is new in that listing.
    ListAgain,
    /// Read the state of Git a last time, and compare it with what was stored.
    CheckGitState,
    /// Remove the names that both listings lack.
    Remove,
}

/// How a step has ended. A step that fails ends the pass instead, see [`FlushGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepEnd {
    /// It has done its work.
    Done,
    /// In a step that reads the state of Git or its objects: something has changed meanwhile, or
    /// was gone when it was read.
    Unsteady,
    /// The trees have to be listed again: [`super::Comparison::needs_second_listing`], or a file
    /// was gone or replaced when it was to be read.
    ListAgain,
}

/// How far a pass has come with the state of Git.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GitProgress {
    /// It has not yet been read twice without a difference.
    Unsteady,
    /// Two readings agree.
    Steady,
    /// The store has it.
    Stored,
    /// It was the same after the second listing.
    Unchanged,
}

/// Where a pass is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassOrder {
    step: Option<PassStep>,
    /// Attempts to read the state of Git, with the one that goes on.
    attempts: u32,
    lists_again: bool,
    git: GitProgress,
}

impl PassOrder {
    /// Begin a pass. If someone waits for it, it lists the trees twice in any case: a new file
    /// that is renamed during the first listing leaves no trace in it.
    #[must_use]
    pub const fn new(purpose: PassPurpose) -> Self {
        Self {
            step: Some(PassStep::ReadGitState),
            attempts: 1,
            lists_again: matches!(purpose, PassPurpose::Awaited),
            git: GitProgress::Unsteady,
        }
    }

    /// The step to do now. `None` once the pass has ended.
    #[must_use]
    pub const fn step(&self) -> Option<PassStep> {
        self.step
    }

    /// Whether this pass has stored the state of Git. If it has ended without that, the store has
    /// the state of an earlier pass.
    #[must_use]
    pub fn git_is_stored(&self) -> bool {
        self.git >= GitProgress::Stored
    }

    /// Whether objects that are gone may leave the store: the state of Git in it is still that on
    /// the disk after both listings. If a branch was deleted in between, the store still has it,
    /// and the disk may already lack its objects.
    #[must_use]
    pub fn may_remove_objects(&self) -> bool {
        self.git == GitProgress::Unchanged
    }

    /// Go on after the current step has ended.
    pub fn advance(&mut self, end: StepEnd) {
        let Some(step) = self.step else {
            return;
        };
        let before = self.git;
        assert!(self.attempts <= COPY_READ_ATTEMPTS_MAX);
        self.step = match (step, end) {
            (
                PassStep::ReadGitState | PassStep::StoreObjects | PassStep::ReadGitStateAgain,
                StepEnd::Unsteady,
            ) => Some(self.after_unsteady()),
            (PassStep::ReadGitState, _) => Some(PassStep::StoreObjects),
            (PassStep::StoreObjects, _) => Some(PassStep::ReadGitStateAgain),
            (PassStep::ReadGitStateAgain, _) => {
                self.git = GitProgress::Steady;
                Some(PassStep::StoreFiles)
            }
            (PassStep::StoreFiles, end) => {
                self.lists_again |= end == StepEnd::ListAgain;
                if self.git == GitProgress::Steady {
                    Some(PassStep::StoreGitState)
                } else {
                    self.second_listing()
                }
            }
            (PassStep::StoreGitState, _) => {
                self.git = GitProgress::Stored;
                self.second_listing()
            }
            (PassStep::ListAgain, _) if self.git_is_stored() => Some(PassStep::CheckGitState),
            (PassStep::ListAgain, _) => Some(PassStep::Remove),
            (PassStep::CheckGitState, end) => {
                if end != StepEnd::Unsteady {
                    self.git = GitProgress::Unchanged;
                }
                Some(PassStep::Remove)
            }
            (PassStep::Remove, _) => None,
        };
        assert!(self.git >= before);
    }

    const fn second_listing(&self) -> Option<PassStep> {
        if self.lists_again {
            Some(PassStep::ListAgain)
        } else {
            None
        }
    }

    const fn after_unsteady(&mut self) -> PassStep {
        if self.attempts == COPY_READ_ATTEMPTS_MAX {
            return PassStep::StoreFiles;
        }
        self.attempts += 1;
        PassStep::ReadGitState
    }
}

/// Whether a flush may begin to read the store, which can hold half of a pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlushGate {
    is_whole: bool,
}

impl FlushGate {
    /// A pass begins. A daemon that has just started is in the same state, because an earlier one
    /// may have been killed during a pass.
    pub fn begin(&mut self) {
        self.is_whole = false;
    }

    /// The pass has done all its steps. One that was cut short does not call this.
    pub fn complete(&mut self, pass: &PassOrder) {
        self.is_whole = pass.step().is_none();
    }

    /// Whether the store has what a whole pass has found.
    #[must_use]
    pub const fn may_flush(self) -> bool {
        self.is_whole
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PassStep::{
        CheckGitState, ListAgain, ReadGitState, ReadGitStateAgain, Remove, StoreFiles,
        StoreGitState, StoreObjects,
    };

    /// The steps of a pass in which `end` says how each one ends.
    fn steps(
        purpose: PassPurpose,
        mut end: impl FnMut(PassStep) -> StepEnd,
    ) -> (Vec<PassStep>, PassOrder) {
        let (mut pass, mut steps) = (PassOrder::new(purpose), Vec::new());
        while let Some(step) = pass.step() {
            steps.push(step);
            assert!(steps.len() < 100);
            pass.advance(end(step));
        }
        (steps, pass)
    }

    const LAST: [PassStep; 5] = [StoreFiles, StoreGitState, ListAgain, CheckGitState, Remove];
    const READ: [PassStep; 3] = [ReadGitState, StoreObjects, ReadGitStateAgain];

    #[test]
    fn a_quiet_pass_lists_once_and_one_that_is_awaited_twice() {
        let (quiet, pass) = steps(PassPurpose::Background, |_| StepEnd::Done);
        assert_eq!(quiet, [&READ[..], &[StoreFiles, StoreGitState]].concat());
        assert!(pass.git_is_stored());
        let all = [&READ[..], &LAST[..]].concat();
        let (awaited, _) = steps(PassPurpose::Awaited, |_| StepEnd::Done);
        assert_eq!(awaited, all);
        let (gone, _) = steps(PassPurpose::Background, |step| match step {
            StoreFiles => StepEnd::ListAgain,
            _ => StepEnd::Done,
        });
        assert_eq!(gone, all);
    }

    #[test]
    fn git_has_three_attempts_to_keep_still() {
        let limit = usize::try_from(COPY_READ_ATTEMPTS_MAX).unwrap();
        for unsteady in READ {
            for (times, is_stored) in [(limit - 1, true), (limit, false), (limit + 1, false)] {
                let mut left = times;
                let (steps, pass) = steps(PassPurpose::Awaited, |step| {
                    if step == unsteady && left > 0 {
                        left -= 1;
                        return StepEnd::Unsteady;
                    }
                    StepEnd::Done
                });
                assert_eq!(pass.git_is_stored(), is_stored, "{unsteady:?} {times}");
                assert_eq!(steps.contains(&StoreGitState), is_stored);
                let readings = steps.iter().filter(|step| **step == ReadGitState).count();
                assert_eq!(readings, limit);
                // Files are stored all the same.
                assert_eq!(steps.iter().filter(|step| **step == StoreFiles).count(), 1);
                assert_eq!(steps.last(), Some(&Remove));
                assert!(steps.contains(&ListAgain));
                assert_eq!(pass.may_remove_objects(), is_stored);
            }
        }
    }

    #[test]
    fn a_later_step_does_not_begin_again() {
        let (steps, pass) = steps(PassPurpose::Awaited, |step| {
            if READ.contains(&step) {
                StepEnd::Done
            } else {
                StepEnd::Unsteady
            }
        });
        assert_eq!(steps, [&READ[..], &LAST[..]].concat());
        assert!(!pass.may_remove_objects());
        let mut ended = PassOrder::new(PassPurpose::Background);
        while ended.step().is_some() {
            ended.advance(StepEnd::Done);
        }
        let before = ended.clone();
        ended.advance(StepEnd::Done);
        assert_eq!(ended, before);
    }

    #[test]
    fn a_flush_waits_for_a_whole_pass() {
        let mut gate = FlushGate::default();
        assert!(!gate.may_flush());
        let mut pass = PassOrder::new(PassPurpose::Awaited);
        gate.begin();
        while pass.step().is_some() {
            gate.complete(&pass);
            assert!(!gate.may_flush());
            pass.advance(StepEnd::Done);
        }
        assert!(!gate.may_flush());
        gate.complete(&pass);
        assert!(gate.may_flush());
        // The next one is cut short.
        gate.begin();
        assert!(!gate.may_flush());
    }
}
