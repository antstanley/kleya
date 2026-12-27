//! Going on with the files that a daemon has left, before any pass reads them.
//!
//! The state of each tree and the places where it is found say what the last step was. After
//! another boot nothing on the disk tells an old version of a file from a new one, so the trees of
//! an earlier boot only end.

use super::{
    close::open_left,
    disk::{at, Disk, OWN_DIR},
    end::{
        delete_all, end_tree, end_worktree, ended_place, finish_leaving, hide, keep_leaving,
        set_dir_aside, set_tree_aside,
    },
    place::{new_place, with_open_dir, worktree_path, CLOSED_DIR_MODE, CLOSED_ROOT_MODE},
    record::{boot_id, delete_record, write_record},
    refs::drop_packed_own_refs,
};
use space_core::{
    local_copy::{TreePlaces, TreeState, TreeStep},
    model::{LocalCopyRecord, QuarantineName, WorkspaceName},
    Result, SpaceError,
};
use space_nfs::{crash_point, DiskTree, SpaceVfs, QUARANTINE_PATH};
use std::{collections::BTreeMap, path::Path};
use tracing::{info, warn};

/// Epochs of the leases that this host has noted, by which the names in quarantine are made. Also
/// of those that another host has replaced, until their edits are in quarantine.
pub type HeldEpochs = BTreeMap<WorkspaceName, u64>;

fn look_failed(path: &str, err: &std::io::Error) -> SpaceError {
    at("look at", path, err)
}

pub(super) fn is_there(disk: &Disk, path: &str) -> Result<bool> {
    let seen = disk.state(path).map_err(|err| look_failed(path, &err))?;
    Ok(seen.is_some())
}

/// Where a lost workspace is, if it was moved away.
pub(super) fn quarantine_place(disk: &Disk, tree: &DiskTree) -> Result<Option<String>> {
    let DiskTree::Workspace(workspace) = tree else {
        return Ok(None);
    };
    let names = disk.names(QUARANTINE_PATH);
    let names = names.map_err(|err| look_failed(QUARANTINE_PATH, &err))?;
    let is_of = |name: &String| {
        let parsed = name.parse::<QuarantineName>();
        parsed.is_ok_and(|name| name.workspace == *workspace)
    };
    let found = names.into_iter().find(is_of);
    Ok(found.map(|name| format!("{QUARANTINE_PATH}/{name}")))
}

/// Where a tree is that is to end: at its path, or in quarantine.
pub(super) fn place_of(disk: &Disk, tree: &DiskTree) -> Result<String> {
    let path = tree.path();
    if is_there(disk, &path)? {
        return Ok(path);
    }
    Ok(quarantine_place(disk, tree)?.unwrap_or(path))
}

/// Rename a workspace that another host has taken away from its path, so that no new program
/// takes it for one that is held. `epoch` is the one of the lease that this host had. The store
/// has noted it as lost. Returns where it is.
pub(super) fn move_to_quarantine(
    disk: &Disk,
    workspace: &WorkspaceName,
    epoch: u64,
) -> Result<String> {
    let name = QuarantineName {
        workspace: workspace.clone(),
        epoch,
    };
    let (from, to) = (
        DiskTree::Workspace(workspace.clone()).path(),
        format!("{QUARANTINE_PATH}/{name}"),
    );
    let made = with_open_dir(disk, "ws", || disk.ensure_dir(QUARANTINE_PATH));
    made.map_err(|err| at("create", QUARANTINE_PATH, &err))?;
    with_open_dir(disk, QUARANTINE_PATH, || Ok(hide(disk, &from, &to)))
        .map_err(|err| at("move", &from, &err))??;
    crash_point();
    Ok(to)
}

/// End a workspace that this host does not hold any more, and its worktree in a repository that
/// stays. Files that the store does not have are set aside, so that the workspace can be copied in
/// anew. The store is synced.
pub(super) fn end_for_good(vfs: &SpaceVfs, disk: &Disk, workspace: &WorkspaceName) -> Result<()> {
    let tree = DiskTree::Workspace(workspace.clone());
    let states = vfs.disk_trees()?;
    if states.get(&DiskTree::Repository) == Some(&TreeState::Placed) {
        let repository = DiskTree::Repository.path();
        if !end_worktree(vfs, disk, &repository, workspace)?.is_empty() {
            set_dir_aside(disk, &format!("{repository}/{}", worktree_path(workspace)))?;
        }
    }
    if states.contains_key(&tree) {
        end_and_set_aside(vfs, disk, &tree)?;
    }
    Ok(())
}

fn end_and_set_aside(vfs: &SpaceVfs, disk: &Disk, tree: &DiskTree) -> Result<()> {
    end_tree(vfs, disk, tree, &place_of(disk, tree)?)?;
    // What was kept can also be a file that was leaving, which has another name already.
    if vfs.disk_trees()?.contains_key(tree) {
        set_tree_aside(vfs, disk, tree)?;
    }
    assert!(!vfs.disk_trees()?.contains_key(tree));
    Ok(())
}

/// Note that nothing is left of a tree, whose `state` is noted. The store keeps all that it has of
/// it.
pub(super) fn forget(vfs: &SpaceVfs, tree: &DiskTree, state: TreeState) -> Result<()> {
    if state.is_read() {
        vfs.set_disk_tree(tree, Some(TreeState::Ended))?;
    }
    vfs.set_disk_tree(tree, None)
}

/// The same for a tree that was deleted or moved away while no daemon looked after it.
fn forget_missing(vfs: &SpaceVfs, tree: &DiskTree, state: TreeState) -> Result<()> {
    let path = tree.path();
    warn!(%path, "files of the local copy are gone; the store has what the last pass has read");
    forget(vfs, tree, state)
}

/// Goes on with a copy whose daemon has ended.
struct Recovery<'a> {
    vfs: &'a SpaceVfs,
    disk: Disk,
    held: &'a HeldEpochs,
}

impl Recovery<'_> {
    fn places(&self, tree: &DiskTree) -> Result<TreePlaces> {
        Ok(TreePlaces {
            in_new: is_there(&self.disk, &new_place(tree))?,
            at_path: is_there(&self.disk, &tree.path())?,
            in_quarantine: quarantine_place(&self.disk, tree)?.is_some(),
            in_ended: is_there(&self.disk, &ended_place(tree))?,
        })
    }

    fn epoch(&self, tree: &DiskTree) -> Option<u64> {
        match tree {
            DiskTree::Repository => None,
            DiskTree::Workspace(workspace) => self.held.get(workspace).copied(),
        }
    }

    /// Whether a tree that passes read still has a use. A workspace has none once this host has
    /// released it, or has given it up to another host without edits.
    fn is_wanted(&self, tree: &DiskTree) -> Result<bool> {
        let is_kept = *tree == DiskTree::Repository || self.epoch(tree).is_some();
        Ok(is_kept || self.vfs.quarantined_at(tree)?.is_some())
    }

    /// Bring one tree to where passes can read it, or to its end. Returns where it is then.
    fn go_on(&self, tree: &DiskTree, state: TreeState) -> Result<Option<String>> {
        let mut step = TreeStep::after_crash(state, self.places(tree)?);
        let reads = !matches!(
            step,
            TreeStep::WriteAgain | TreeStep::Missing | TreeStep::Blocked
        );
        if reads && state != TreeState::Ended && !self.is_wanted(tree)? {
            step = TreeStep::MoveToEnded;
        }
        match step {
            TreeStep::WriteAgain => {
                self.clear_new()?;
                forget(self.vfs, tree, state)?;
            }
            TreeStep::NotePlaced => {
                self.vfs.set_disk_tree(tree, Some(TreeState::Placed))?;
                return Ok(Some(tree.path()));
            }
            TreeStep::Pass => return Ok(Some(tree.path())),
            TreeStep::MoveToQuarantine => {
                if let (DiskTree::Workspace(workspace), Some(epoch)) = (tree, self.epoch(tree)) {
                    return move_to_quarantine(&self.disk, workspace, epoch).map(Some);
                }
                self.end(tree, state)?;
            }
            TreeStep::PassInQuarantine => return quarantine_place(&self.disk, tree),
            TreeStep::MoveToEnded | TreeStep::Delete | TreeStep::Forget => self.end(tree, state)?,
            TreeStep::Missing => {
                forget_missing(self.vfs, tree, state)?;
            }
            TreeStep::Blocked => {
                return Err(SpaceError::Validation {
                    reason: format!(
                        "the local copy has '{}' in two places, or where it cannot be; move one \
                         of them away",
                        tree.path()
                    ),
                });
            }
        }
        Ok(None)
    }

    fn end(&self, tree: &DiskTree, state: TreeState) -> Result<()> {
        if state == TreeState::New {
            // The rename was its last step, and nothing notes it as complete.
            self.vfs.set_disk_tree(tree, Some(TreeState::Placed))?;
        }
        match tree {
            DiskTree::Workspace(workspace) => end_for_good(self.vfs, &self.disk, workspace),
            DiskTree::Repository => end_and_set_aside(self.vfs, &self.disk, tree),
        }
    }

    fn clear_new(&self) -> Result<()> {
        delete_all(&self.disk, &format!("{OWN_DIR}/new"))
    }

    fn same_boot(&self) -> Result<BTreeMap<DiskTree, String>> {
        let trees = self.vfs.disk_trees()?;
        if !trees.values().any(|state| *state == TreeState::New) {
            // Of a worktree, which has no state of its own.
            self.clear_new()?;
        }
        let mut read = BTreeMap::new();
        // The workspaces come first, because Git needs the repository for them.
        for (tree, state) in trees.iter().rev() {
            if let Some(place) = self.go_on(tree, *state)? {
                read.insert(tree.clone(), place);
            }
        }
        if read.contains_key(&DiskTree::Repository) {
            let noted = self.vfs.noted_files(&DiskTree::Repository)?;
            finish_leaving(self.vfs, &self.disk, &DiskTree::Repository, &noted)?;
        } else {
            keep_leaving(&self.disk)?;
            drop_packed_own_refs(self.vfs)?;
        }
        Ok(read)
    }

    /// End every tree. What the store has not as it is on the disk is kept beside the new copy.
    fn other_boot(&self) -> Result<()> {
        self.clear_new()?;
        for (tree, state) in self.vfs.disk_trees()?.iter().rev() {
            let places = self.places(tree)?;
            let is_gone = !(places.at_path || places.in_quarantine || places.in_ended);
            if is_gone {
                forget(self.vfs, tree, *state)?;
                continue;
            }
            if *state == TreeState::New {
                self.vfs.set_disk_tree(tree, Some(TreeState::Placed))?;
            }
            // Its worktree goes with the repository.
            end_and_set_aside(self.vfs, &self.disk, tree)?;
        }
        drop_packed_own_refs(self.vfs)?;
        keep_leaving(&self.disk)
    }
}

/// Close the directories around the trees again. The daemon opens them for each step of its own,
/// and an earlier one can have ended before it closed them.
fn close_dirs(disk: &Disk) -> Result<()> {
    let repository = DiskTree::Repository.path();
    for (dir, mode) in [
        (repository.as_str(), CLOSED_DIR_MODE),
        (QUARANTINE_PATH, CLOSED_DIR_MODE),
        ("ws", CLOSED_DIR_MODE),
        ("", CLOSED_ROOT_MODE),
    ] {
        match disk.set_dir_mode(dir, mode) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                return Err(at("close", dir, &err));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Go on with the copy in `record`. Returns the trees that passes read from now on and where they
/// are, or `None` if there is no copy any more. `held` are the leases of this host.
///
/// The store is synced. If this fails, it can be repeated.
pub fn recover(
    vfs: &SpaceVfs,
    space_dir: &Path,
    record: &LocalCopyRecord,
    held: &HeldEpochs,
) -> Result<Option<BTreeMap<DiskTree, String>>> {
    let Some(disk) = open_left(record)? else {
        for (tree, state) in &vfs.disk_trees()? {
            forget_missing(vfs, tree, *state)?;
        }
        drop_packed_own_refs(vfs)?;
        delete_record(space_dir)?;
        return Ok(None);
    };
    if !is_there(&disk, "ws")? {
        // The copy was about to be deleted itself.
        with_open_dir(&disk, "", || disk.ensure_dir("ws"))
            .map_err(|err| at("create", "ws", &err))?;
        let closed = disk.set_dir_mode("ws", CLOSED_DIR_MODE);
        closed.map_err(|err| at("create", "ws", &err))?;
    }
    let recovery = Recovery { vfs, disk, held };
    let boot_id = boot_id()?;
    if record.boot_id == boot_id {
        let read = recovery.same_boot()?;
        close_dirs(&recovery.disk)?;
        return Ok(Some(read));
    }
    info!("the local copy is from before a restart of the host, and is copied in anew");
    recovery.other_boot()?;
    close_dirs(&recovery.disk)?;
    crash_point();
    let record = LocalCopyRecord {
        boot_id,
        ..record.clone()
    };
    write_record(space_dir, &record)?;
    Ok(Some(BTreeMap::new()))
}
