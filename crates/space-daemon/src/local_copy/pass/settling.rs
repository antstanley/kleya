//! Reading unsettled files once more after a write-back, so that later writes to them show.

use super::{rules, Batch, Pass, PassContext, Reading};
use crate::local_copy::{reading::Paces, settle::write_back};
use space_core::{
    local_copy::{is_settled, Change, DiskKind, Part},
    Result,
};
use space_nfs::OnDiskAs;

/// Settle what can be settled. Returns the number of files, and that of those whose content was
/// another one although their times said nothing.
///
/// Files that have visibly changed are left to the next pass. This stores content outside of a
/// pass, so no flush may begin meanwhile.
pub fn settle(context: &PassContext<'_>, paces: &mut Paces) -> Result<(u64, u64)> {
    let mut pass = Pass::begin(context, paces)?;
    let mut waiting = Vec::new();
    for (tree, of) in pass.trees.iter().enumerate() {
        for (path, noted) in &of.noted {
            if noted.state.kind == DiskKind::File && !noted.is_settled {
                let (path, state) = (path.clone(), noted.state);
                waiting.push((tree, Change { path, state }));
            }
        }
    }
    if waiting.is_empty() {
        return Ok((0, 0));
    }
    let times: Vec<_> = waiting.iter().map(|(_, file)| file.state.ctime).collect();
    if !write_back(&pass.disk, &times)? {
        return Ok((0, 0));
    }
    let mut settled = 0;
    for tree in 0..pass.trees.len() {
        let files = waiting.iter().filter(|(of, _)| *of == tree);
        settled += pass.settle_tree(tree, files.map(|(_, file)| file))?;
    }
    debug_assert!(settled <= waiting.len() as u64);
    Ok((settled, pass.report.edits))
}

impl Pass<'_> {
    fn settle_tree<'f>(
        &mut self,
        tree: usize,
        files: impl Iterator<Item = &'f Change>,
    ) -> Result<u64> {
        let mut settled = 0;
        let mut batch = Batch::new(self.trees[tree].tree.clone());
        for listed in files {
            self.check_stop()?;
            let Reading::Whole {
                mut file, is_mixed, ..
            } = self.read(tree, listed)?
            else {
                continue;
            };
            let state = &file.noted.state;
            let is_same = *state == listed.state && !is_mixed;
            if !is_same || !is_settled(listed.state.ctime, state, state) {
                continue;
            }
            let of = &self.trees[tree];
            let is_git_state = rules(&of.tree, &self.ignore).part(&listed.path) == Part::GitState;
            let has_changed = matches!(&file.is, OnDiskAs::File(it) if !it.is_unchanged());
            if is_git_state && has_changed {
                // All of the state of Git goes into the store together, with the next pass.
                self.paces.rereads_git = true;
                continue;
            }
            file.noted.is_settled = true;
            settled += 1;
            batch.store(file);
            if batch.change.is_full() {
                let next = Batch::new(self.trees[tree].tree.clone());
                self.take_over(tree, std::mem::replace(&mut batch, next))?;
            }
        }
        self.take_over(tree, batch)?;
        Ok(settled)
    }
}
