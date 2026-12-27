//! The state of Git in a pass: refs, `HEAD` and worktrees, which belong together, and the objects
//! that they need.

use super::{rules, shown, Batch, Pass};
use crate::local_copy::{
    listing::Whole,
    reading::{has_digest, Reading},
};
use space_core::{
    local_copy::{
        compare, git_state_change, Change, CopyProblemReason, DiskKind, Found, Part, PassPurpose,
        StepEnd,
    },
    model::Blake3Digest,
    Result,
};
use space_nfs::DiskFile;
use std::collections::BTreeMap;

/// The state of Git as step 1 has read it.
pub(super) struct GitReading<'c> {
    whole: Whole,
    /// New and changed files, until they are stored.
    files: BTreeMap<String, DiskFile<'c>>,
    /// What was read of each of them.
    digests: Vec<(String, DiskKind, Blake3Digest)>,
    /// Files that are not stored, by path in the Space.
    pub(super) problems: BTreeMap<String, CopyProblemReason>,
}

impl Pass<'_> {
    /// Keep the state of Git in memory. Larger files, such as an index, are already in the store,
    /// but without a name.
    pub(super) fn read_git_state(&mut self) -> Result<StepEnd> {
        self.git = None;
        let Some(tree) = self.repository() else {
            return Ok(StepEnd::Done);
        };
        let whole = self.walk(tree).git_state(&self.held)?;
        let purpose = if self.paces.rereads_git {
            PassPurpose::Awaited
        } else {
            self.purpose
        };
        let change = git_state_change(&self.trees[tree].noted, &whole.found, purpose)?;
        let mut reading = GitReading {
            whole,
            files: BTreeMap::new(),
            digests: Vec::new(),
            problems: BTreeMap::new(),
        };
        for problem in change.problems {
            let path = format!("repo/{}", shown(&problem.path));
            reading.problems.insert(path, problem.reason);
        }
        for change in &change.store {
            match self.read(tree, change)? {
                Reading::Whole {
                    file,
                    digest,
                    is_mixed: false,
                } => {
                    let path = change.path.clone();
                    reading.digests.push((path, change.state.kind, digest));
                    reading.files.insert(change.path.clone(), file);
                }
                Reading::Unstorable(reason) => {
                    let path = format!("repo/{}", change.path);
                    reading.problems.insert(path, reason);
                }
                Reading::Whole { is_mixed: true, .. } | Reading::Changing | Reading::Gone => {
                    return Ok(StepEnd::Unsteady);
                }
            }
        }
        self.git = Some(reading);
        Ok(StepEnd::Done)
    }

    /// Store new objects. If one of them cannot be stored, a ref may need it, so the state of Git
    /// has to wait as if it did not keep still.
    pub(super) fn store_objects(&mut self) -> Result<StepEnd> {
        let Some(tree) = self.repository() else {
            return Ok(StepEnd::Done);
        };
        let found = self.walk(tree).objects(self.trusted(tree))?;
        let rules = rules(&self.trees[tree].tree, &self.ignore);
        let noted = &self.trees[tree].noted;
        let compared = compare(rules, noted, &found, self.purpose)?;
        let has_turned = [&compared.turned, &compared.below_turned];
        let has_turned = has_turned.iter().any(|changes| !changes.is_empty());
        let mut changes = [&compared.changed[..], &compared.unsettled].concat();
        changes.retain(|change| rules.part(&change.path) == Part::Object || change.path == ".git");
        changes.retain(|change| !self.read_objects.contains(&change.path));
        let stored = self.store(tree, &changes)?;
        let is_whole = stored.unstored.is_empty() && stored.unstorable.is_empty();
        if compared.lacks_object() || has_turned || !is_whole {
            return Ok(StepEnd::Unsteady);
        }
        self.read_objects
            .extend(changes.into_iter().map(|change| change.path));
        Ok(StepEnd::Done)
    }

    /// Whether the state of Git is still the one of step 1. Two writes within one tick of the
    /// clock leave the same times, so what was read is read again.
    pub(super) fn check_git_state(&mut self) -> Result<StepEnd> {
        let (Some(tree), Some(git)) = (self.repository(), &self.git) else {
            return Ok(StepEnd::Done);
        };
        let walk = self.walk(tree);
        let is_same = walk.git_state(&self.held)? == git.whole;
        let mut digests = git.digests.iter();
        let is_same =
            is_same && digests.all(|(path, kind, digest)| has_digest(&walk, path, *kind, digest));
        Ok(if is_same {
            StepEnd::Done
        } else {
            StepEnd::Unsteady
        })
    }

    /// Store the state of Git in one transaction.
    pub(super) fn store_git_state(&mut self) -> Result<StepEnd> {
        let (Some(tree), Some(mut git)) = (self.repository(), self.git.take()) else {
            return Ok(StepEnd::Done);
        };
        // The store has more since step 1, such as submodules, whose directories have to stay.
        let of = &self.trees[tree];
        let change = git_state_change(&of.noted, &git.whole.found, self.purpose)?;
        let mut batch = Batch::new(of.tree.clone());
        for path in change.remove {
            batch.remove(path);
        }
        for (_, file) in std::mem::take(&mut git.files) {
            batch.store(file);
        }
        self.take_over(tree, batch)?;
        self.paces.rereads_git = false;
        self.git = Some(git);
        Ok(StepEnd::Done)
    }

    /// Files of the last listing that have come to the state of Git from elsewhere and are not
    /// stored there. Until they are, their former names stay.
    pub(super) fn moved_into_git_state(&self, whole: &Whole) -> Vec<Change> {
        let Some(tree) = self.repository() else {
            return Vec::new();
        };
        let lost = self.trees.iter().flat_map(|of| {
            let gone = of.second.gone.iter();
            gone.filter_map(|path| of.noted.get(path))
        });
        let lost: std::collections::BTreeSet<u64> = lost.map(|noted| noted.state.ino).collect();
        let rules = rules(&self.trees[tree].tree, &self.ignore);
        let noted = &self.trees[tree].noted;
        let mut moved = Vec::new();
        for (path, found) in &whole.found {
            let Found::Seen(state) = found else { continue };
            let is_stored = || {
                let noted = noted.get(path);
                noted.is_some_and(|noted| noted.state.ino == state.ino)
            };
            if lost.contains(&state.ino) && rules.part(path) == Part::GitState && !is_stored() {
                let (path, state) = (path.clone(), *state);
                moved.push(Change { path, state });
            }
        }
        moved
    }
}
