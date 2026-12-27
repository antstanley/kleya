//! The end of a pass: what the second listing adds, and the names that both listings lack.

use super::{rules, Batch, Pass, Reading};
use crate::local_copy::listing::shown;
use space_core::{
    local_copy::{
        Change, ConfirmedChanges, ConfirmedDirs, CopyProblemReason, PassPurpose, Removals, StepEnd,
    },
    Result,
};
use space_nfs::{crash_point, DiskFile};
use std::collections::BTreeMap;

impl<'c> Pass<'c> {
    /// List the trees once more, and store what is new. Unsettled files were read before.
    // The path of a method would fix the lifetime of the proof, which each call chooses.
    #[allow(clippy::redundant_closure_for_method_calls)]
    pub(super) fn list_again(&mut self) -> Result<StepEnd> {
        let mut repository = None;
        for (tree, (second, whole)) in self.list(PassPurpose::Background)?.into_iter().enumerate() {
            self.trees[tree].second = second;
            if Some(tree) == self.repository() {
                repository = Some(whole);
            }
        }
        self.has_second = true;
        self.name_unread_files();
        // All of it is decided before the first is stored.
        let confirmed: Vec<ConfirmedChanges> = (0..self.trees.len())
            .map(|tree| self.prove(tree, |proof| proof.confirm_changes()))
            .collect();
        for (tree, confirmed) in confirmed.into_iter().enumerate() {
            self.store_second(tree, &confirmed.store)?;
            self.defer(tree, confirmed.deferred);
        }
        self.keep_left_files();
        if let (Some(tree), Some(whole)) = (self.repository(), repository) {
            let moved = self.moved_into_git_state(&whole);
            self.defer(tree, moved);
        }
        let confirmed: Vec<ConfirmedDirs> = (0..self.trees.len())
            .map(|tree| self.prove(tree, |proof| proof.confirm_dirs()))
            .collect();
        for (tree, dirs) in confirmed.into_iter().enumerate() {
            for change in dirs.into_dirs {
                self.store_second(tree, &[change])?;
            }
            self.store_second(tree, &dirs.below)?;
            self.defer(tree, dirs.deferred);
        }
        Ok(StepEnd::Done)
    }

    /// Name the files again that could not be read after the first listing and that look as the
    /// store has noted them. The second listing sees nothing new in them, but a program can have
    /// written to them through a mapping.
    fn name_unread_files(&mut self) {
        for tree in 0..self.trees.len() {
            let of = &mut self.trees[tree];
            for (change, reason) in std::mem::take(&mut of.unread) {
                let of = &self.trees[tree];
                let noted = of.noted.get(&change.path);
                let is_as_noted = noted.is_some_and(|it| !it.state.differs_from(&change.state));
                if is_as_noted && of.second.has_seen(change.state.ino) {
                    self.add_problem(tree, &change.path, reason);
                }
            }
        }
    }

    fn store_second(&mut self, tree: usize, changes: &[Change]) -> Result<()> {
        let stored = self.store(tree, changes)?;
        let of = &mut self.trees[tree];
        for (change, reason) in &stored.unstorable {
            of.second
                .keep(rules(&of.tree, &self.ignore), change, *reason);
        }
        of.unstored.extend(stored.unstored);
        Ok(())
    }

    /// Files that wait for the next pass, with everything that may be about them.
    fn defer(&mut self, tree: usize, deferred: Vec<Change>) {
        for change in &deferred {
            self.add_problem(tree, shown(&change.path), CopyProblemReason::Changing);
        }
        self.trees[tree].unstored.extend(deferred);
    }

    /// A file that could not be stored after the first listing, and that the second does not have
    /// under any name, was perhaps moved again.
    fn keep_left_files(&mut self) {
        for tree in 0..self.trees.len() {
            let left = std::mem::take(&mut self.trees[tree].left);
            let is_seen = |change: &Change| {
                let mut trees = self.trees.iter();
                trees.any(|of| of.second.has_seen(change.state.ino))
            };
            let lost: Vec<Change> = left.into_iter().filter(|it| !is_seen(it)).collect();
            self.defer(tree, lost);
        }
    }

    /// Read the files that directories have become, before anything is removed.
    fn read_exchanged(&mut self, tree: usize) -> Result<BTreeMap<String, DiskFile<'c>>> {
        let mut files = BTreeMap::new();
        let turned = self.trees[tree].second.turned.iter();
        let turned: Vec<Change> = turned
            .filter(|change| !change.state.kind.is_dir())
            .cloned()
            .collect();
        for change in turned {
            match self.read(tree, &change)? {
                Reading::Whole { file, is_mixed, .. }
                    if !change.was_replaced(&file.noted.state) =>
                {
                    if is_mixed {
                        self.add_problem(tree, &change.path, CopyProblemReason::Changing);
                    }
                    files.insert(change.path, file);
                }
                Reading::Unstorable(reason) => {
                    let of = &mut self.trees[tree];
                    let rules = rules(&of.tree, &self.ignore);
                    // Without the file, its directory stays in the store with all that is in it.
                    of.second.keep(rules, &change, reason);
                }
                Reading::Whole { .. } | Reading::Changing | Reading::Gone => {
                    self.defer(tree, vec![change]);
                }
            }
        }
        Ok(files)
    }

    /// Remove the names that both listings lack. All of them are found before the first goes.
    pub(super) fn remove(&mut self) -> Result<StepEnd> {
        let mut exchanged = Vec::new();
        for tree in 0..self.trees.len() {
            exchanged.push(self.read_exchanged(tree)?);
        }
        let refs_are_stored = self.order.may_remove_objects();
        let removals: Vec<Removals> = (0..self.trees.len())
            .map(|tree| self.prove(tree, |proof| proof.confirm_removals(refs_are_stored)))
            .collect();
        for (tree, (removals, files)) in removals.into_iter().zip(exchanged).enumerate() {
            self.check_stop()?;
            for change in &removals.deferred {
                self.add_problem(tree, shown(&change.path), CopyProblemReason::Changing);
            }
            self.exchange(tree, &removals, files)?;
            self.remove_names(tree, removals.remove)?;
        }
        Ok(StepEnd::Done)
    }

    /// Put files in the place of directories, each with all that was in it in one transaction.
    fn exchange(
        &mut self,
        tree: usize,
        removals: &Removals,
        mut files: BTreeMap<String, DiskFile<'c>>,
    ) -> Result<()> {
        for into in &removals.into_files {
            let Some(file) = files.remove(&into.change.path) else {
                continue;
            };
            let mut batch = Batch::new(self.trees[tree].tree.clone());
            for path in &into.removed {
                batch.remove(path.clone());
            }
            batch.store(file);
            self.take_over(tree, batch)?;
        }
        Ok(())
    }

    fn remove_names(&mut self, tree: usize, names: Vec<String>) -> Result<()> {
        let mut batch = Batch::new(self.trees[tree].tree.clone());
        for name in names {
            batch.remove(name);
            if batch.change.is_full() {
                crash_point();
                let next = Batch::new(self.trees[tree].tree.clone());
                self.take_over(tree, std::mem::replace(&mut batch, next))?;
            }
        }
        self.take_over(tree, batch)
    }
}
