//! Deleting the files of a copy, except those that the store does not have.

use super::{
    disk::{
        at, entries, is_forbidden, is_replaced, set_mode, state_at, state_of, Disk, Seen, OWN_DIR,
    },
    pass::rules,
    place::{with_open_dir, worktree_path},
};
use nix::{
    errno::Errno,
    unistd::{unlinkat, UnlinkatFlags},
};
use space_core::{
    local_copy::{
        CopyProblem, CopyProblemReason, DiskKind, NotedFiles, Part, TreeRules, TreeState,
    },
    model::WorkspaceName,
    Result, SpaceError,
};
use space_nfs::{crash_point, DiskTree, SpaceVfs};
use std::{ffi::CString, fs::File, io, os::fd::OwnedFd};

/// What its owner needs to delete what is in a directory.
const OWNER_ALL: u32 = 0o700;

/// Where a tree is while it is deleted, and where files of it stay that are not in the store.
#[must_use]
pub fn ended_place(tree: &DiskTree) -> String {
    format!("{OWN_DIR}/ended/{}", tree.path())
}

/// What to do with a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// Delete it. If it is a directory, only once nothing is left in it.
    Delete,
    /// Delete the file if the store has its content. Its times do not say that, because a program
    /// can write to it without changing them.
    Compare,
    /// Look at what is in the directory, but leave the directory itself.
    KeepDir,
    /// Leave it, with all that is in it.
    Keep,
}

/// A directory whose files are being deleted.
struct Open {
    dir: OwnedFd,
    /// Its name in the one above it.
    name: CString,
    path: String,
    /// Names that have still to be looked at.
    names: Vec<CString>,
    /// Its mode before the daemon changed it, if it did.
    mode: Option<u32>,
    fate: Fate,
    /// Whether something stays in it.
    has_kept: bool,
}

/// What has become of a name.
enum Outcome {
    Gone,
    Kept,
    /// It is a directory, whose files come next.
    Opened(Open),
}

/// Deletes files below one directory of the copy.
struct Deleting<'a> {
    disk: &'a Disk,
    /// Decides about a file by its path below that directory.
    judge: &'a dyn Fn(&str, &Seen) -> Fate,
    /// Whether the store has the content of an open file at a path.
    is_stored: &'a dyn Fn(&str, &Seen, File) -> bool,
    /// Paths of what is left, below that directory.
    kept: Vec<String>,
}

fn fail(path: &str, err: &io::Error) -> SpaceError {
    at("delete", path, err)
}

/// Read all names at once. Deleting files while a directory is read can hide others from it.
fn names_in(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in entries(dir.try_clone()?)?.iter() {
        let entry = entry?;
        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
            names.push(entry.file_name().to_owned());
        }
    }
    Ok(names)
}

impl Deleting<'_> {
    /// Delete what may be deleted below the open directory `dir`.
    fn run(&mut self, dir: OwnedFd, path: &str) -> Result<()> {
        let name = c".".to_owned();
        let first = Self::open(dir, name, path.to_owned(), (Fate::KeepDir, None))?;
        let mut open = vec![first];
        while let Some(mut current) = open.pop() {
            if let Some(name) = current.names.pop() {
                let outcome = self.delete_one(&current, &name)?;
                current.has_kept |= matches!(outcome, Outcome::Kept);
                open.push(current);
                if let Outcome::Opened(below) = outcome {
                    open.push(below);
                }
            } else if let Some(above) = open.last_mut() {
                above.has_kept |= self.close(&current, &above.dir)?;
            }
        }
        Ok(())
    }

    /// `was` is the mode of the directory if the daemon has changed it already.
    fn open(
        dir: OwnedFd,
        name: CString,
        path: String,
        (fate, was): (Fate, Option<u32>),
    ) -> Result<Open> {
        let state = state_of(&dir).map_err(|err| fail(&path, &err))?.state;
        let is_closed = state.mode & OWNER_ALL != OWNER_ALL;
        if is_closed {
            set_mode(&dir, state.mode | OWNER_ALL).map_err(|err| fail(&path, &err))?;
        }
        let names = names_in(&dir).map_err(|err| fail(&path, &err))?;
        Ok(Open {
            dir,
            name,
            path,
            names,
            mode: was.or(is_closed.then_some(state.mode)),
            fate,
            has_kept: false,
        })
    }

    /// Delete a file, or open a directory. It is looked at just before that, so that only a write
    /// in this very moment can be lost.
    fn delete_one(&mut self, above: &Open, name: &CString) -> Result<Outcome> {
        let is_utf8 = name.to_str().is_ok();
        let shown = name.to_string_lossy();
        let path = if above.path.is_empty() {
            shown.into_owned()
        } else {
            format!("{}/{shown}", above.path)
        };
        let seen = state_at(&above.dir, name).map_err(|err| fail(&path, &err))?;
        let Some(seen) = seen else {
            return Ok(Outcome::Gone);
        };
        // Whatever can be deleted without a look at its name is below a directory of that kind.
        let is_known = is_utf8 || (self.judge)(&above.path, &seen) == Fate::Delete;
        let fate = if self.disk.is_own(&seen) && is_known {
            (self.judge)(&path, &seen)
        } else {
            Fate::Keep
        };
        let is_changed = || !self.has_stored_content(above, name, (&path, &seen));
        if fate == Fate::Keep || fate == Fate::Compare && is_changed() {
            self.kept.push(path);
            return Ok(Outcome::Kept);
        }
        if seen.state.kind != DiskKind::Dir {
            assert!(matches!(fate, Fate::Delete | Fate::Compare));
            return match unlinkat(&above.dir, name.as_c_str(), UnlinkatFlags::NoRemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => Ok(Outcome::Gone),
                Err(err) => Err(fail(&path, &err.into())),
            };
        }
        let opened = match self.disk.dir_at(&above.dir, name) {
            Err(err) if is_forbidden(&err) => {
                let unlocked = self.disk.unlock_dir_at(&above.dir, name);
                unlocked.map(|(dir, mode)| (dir, Some(mode)))
            }
            opened => opened.map(|dir| (dir, None)),
        };
        match opened {
            Ok((dir, was)) => {
                let opened = Self::open(dir, name.clone(), path, (fate, was))?;
                Ok(Outcome::Opened(opened))
            }
            Err(err) if is_forbidden(&err) || is_replaced(&err) => {
                self.kept.push(path);
                Ok(Outcome::Kept)
            }
            Err(err) => Err(fail(&path, &err)),
        }
    }

    /// Whether the store has the file as it is, which was `seen` so and must still be so once its
    /// content was compared.
    fn has_stored_content(
        &self,
        above: &Open,
        name: &CString,
        (path, seen): (&str, &Seen),
    ) -> bool {
        let is_as_seen = |now: &Seen| now.state == seen.state;
        let opened = self.disk.open_file_at(&above.dir, name);
        let is_stored = opened.is_ok_and(|file| (self.is_stored)(path, seen, file));
        let now = state_at(&above.dir, name);
        is_stored && now.is_ok_and(|now| now.as_ref().is_some_and(is_as_seen))
    }

    /// Delete a directory that has been emptied. Returns whether it, or something in it, stays.
    fn close(&mut self, done: &Open, above: &OwnedFd) -> Result<bool> {
        if !done.has_kept && done.fate == Fate::Delete {
            match unlinkat(above, done.name.as_c_str(), UnlinkatFlags::RemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => return Ok(false),
                // A program has created something in it.
                Err(Errno::ENOTEMPTY | Errno::EEXIST) => {}
                Err(err) => return Err(fail(&done.path, &err.into())),
            }
        }
        if !done.has_kept {
            self.kept.push(done.path.clone());
        }
        if let Some(mode) = done.mode {
            set_mode(&done.dir, mode).map_err(|err| fail(&done.path, &err))?;
        }
        Ok(true)
    }
}

/// Delete everything at `path`, which the daemon has made itself or the user has given up. Nothing
/// is followed, and nothing on another file system is touched. It is no error if nothing is there.
pub fn delete_all(disk: &Disk, path: &str) -> Result<()> {
    let dir = match disk.dir(path) {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(fail(path, &err)),
    };
    let mut deleting = Deleting {
        disk,
        judge: &|_, _| Fate::Delete,
        is_stored: &|_, _, _| false,
        kept: Vec::new(),
    };
    deleting.run(dir, "")?;
    if let Some(kept) = deleting.kept.first() {
        let err = io::Error::other("it is in use, or on another file system");
        return Err(fail(&format!("{path}/{kept}"), &err));
    }
    if path.is_empty() {
        return Ok(());
    }
    disk.delete_dir(path).map_err(|err| fail(path, &err))
}

/// Delete everything in the copy but the file `path`, which the user has given up.
pub(super) fn delete_but(disk: &Disk, path: &str) -> Result<()> {
    let judge = |of: &str, _: &Seen| match path.strip_prefix(of) {
        Some("") => Fate::Keep,
        Some(rest) if rest.starts_with('/') => Fate::KeepDir,
        _ => Fate::Delete,
    };
    let mut deleting = Deleting {
        disk,
        judge: &judge,
        is_stored: &|_, _, _| false,
        kept: Vec::new(),
    };
    let root = disk.dir("").map_err(|err| fail("", &err))?;
    deleting.run(root, "")?;
    match deleting.kept.iter().find(|kept| *kept != path) {
        None => Ok(()),
        Some(kept) => {
            let err = io::Error::other("it is in use, or on another file system");
            Err(fail(kept, &err))
        }
    }
}

/// What becomes of a file of a tree that has ended. Only what the store has as it is on the disk
/// goes, and what passes skip because it is of no use without the copy.
fn fate(rules: TreeRules<'_>, noted: &NotedFiles, path: &str, seen: &Seen) -> Fate {
    let is_dir = seen.state.kind.is_dir();
    match rules.part(path) {
        // A submodule can have the name of a lock. Its content is not stored.
        Part::Skipped if is_dir && is_repository(rules) && is_named_lock(path) => Fate::Keep,
        Part::Skipped | Part::Daemon => Fate::Delete,
        Part::Foreign(_) => Fate::Keep,
        Part::File | Part::Object | Part::GitState => {
            let noted = noted.get(path);
            let is_as_noted = noted.is_some_and(|it| !it.state.differs_from(&seen.state));
            let is_settled = noted.is_some_and(|noted| noted.is_settled);
            if is_as_noted && seen.state.kind == DiskKind::File && !is_settled {
                Fate::Compare
            } else if is_as_noted || seen.state.kind == DiskKind::Special {
                Fate::Delete
            } else if is_dir {
                Fate::KeepDir
            } else {
                Fate::Keep
            }
        }
    }
}

/// Whether the store has the content of `file`, which is at `path` in `tree`. If that cannot be
/// said, it has not.
fn has_content(
    vfs: &SpaceVfs,
    tree: &DiskTree,
    path: &str,
    (seen, mut file): (&Seen, File),
) -> bool {
    let compared = vfs.has_content(tree, path, seen.state.size, &mut file);
    compared.unwrap_or_else(|error| {
        tracing::warn!(%error, path, "a file could not be compared with the store and stays");
        false
    })
}

const fn is_repository(rules: TreeRules<'_>) -> bool {
    matches!(rules, TreeRules::Repository)
}

fn is_named_lock(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ending = name.rsplit_once('.').map(|(_, ending)| ending);
    ending == Some("lock")
}

fn kept(place: &str, paths: Vec<String>) -> Vec<CopyProblem> {
    let problem = |path: String| CopyProblem {
        path: format!("{place}/{path}"),
        reason: CopyProblemReason::Kept,
    };
    paths.into_iter().map(problem).collect()
}

/// End a tree that is at `place`: hide it from programs, and delete its files. Returns those that
/// stay, because the store does not have them as they are.
///
/// Before that the caller has run a pass that found nothing new, and has waited until the store is
/// synced. If this fails, the tree has ended all the same, and this can be called again.
pub fn end_tree(
    vfs: &SpaceVfs,
    disk: &Disk,
    tree: &DiskTree,
    place: &str,
) -> Result<Vec<CopyProblem>> {
    let ended = ended_place(tree);
    let has_ended = vfs.disk_trees()?.get(tree) == Some(&TreeState::Ended);
    if !has_ended {
        vfs.set_disk_tree(tree, Some(TreeState::Ended))?;
        crash_point();
    }
    let is_moved = disk.state(&ended).map_err(|err| fail(&ended, &err))?;
    if is_moved.is_none() {
        let is_there = disk.state(place).map_err(|err| fail(place, &err))?;
        if has_ended && is_there.is_none() {
            // Its user has moved the files that were kept somewhere else, or nothing is left of
            // it, and only the state was not removed.
            vfs.set_disk_tree(tree, None)?;
            return Ok(Vec::new());
        }
        hide(disk, place, &ended)?;
        crash_point();
    }
    let (noted, ignore) = (vfs.noted_files(tree)?, vfs.ignore());
    let rules = rules(tree, &ignore);
    let mut deleting = Deleting {
        disk,
        judge: &|path, seen| fate(rules, &noted, path, seen),
        is_stored: &|path, seen, file| has_content(vfs, tree, path, (seen, file)),
        kept: Vec::new(),
    };
    let dir = disk.dir(&ended).map_err(|err| fail(&ended, &err))?;
    deleting.run(dir, "")?;
    crash_point();
    if !deleting.kept.is_empty() {
        return Ok(kept(&ended, deleting.kept));
    }
    disk.delete_dir(&ended).map_err(|err| fail(&ended, &err))?;
    vfs.set_disk_tree(tree, None)?;
    Ok(Vec::new())
}

/// Rename a tree away from its path, so that no new program finds it.
fn hide(disk: &Disk, place: &str, ended: &str) -> Result<()> {
    for (end, _) in ended.match_indices('/').skip(1) {
        let dir = &ended[..end];
        disk.ensure_dir(dir).map_err(|err| fail(dir, &err))?;
    }
    // The first directory below that of the daemon.
    let dir = place.rsplit_once('/').map_or("", |(dir, _)| dir);
    let hidden = with_open_dir(disk, dir, || {
        // `..` changes in a directory that moves, so its owner has to be able to write to it.
        disk.set_dir_mode(place, OWNER_ALL)?;
        disk.rename(place, ended)
    });
    hidden.map_err(|err| at("move", place, &err))
}

/// Delete the worktree of a workspace that this copy gives up, from its repository that stays.
/// Files that the store does not have stay there, and are returned.
pub fn end_worktree(
    vfs: &SpaceVfs,
    disk: &Disk,
    repository: &str,
    workspace: &WorkspaceName,
) -> Result<Vec<CopyProblem>> {
    let worktree = worktree_path(workspace);
    let place = format!("{repository}/{worktree}");
    let dir = match disk.dir(&place) {
        Ok(dir) => dir,
        Err(err) if is_replaced(&err) => return Ok(Vec::new()),
        Err(err) => return Err(fail(&place, &err)),
    };
    let noted = vfs.noted_files(&DiskTree::Repository)?;
    let mut deleting = Deleting {
        disk,
        judge: &|path, seen| fate(TreeRules::Repository, &noted, path, seen),
        is_stored: &|path, seen, file| has_content(vfs, &DiskTree::Repository, path, (seen, file)),
        kept: Vec::new(),
    };
    deleting.run(dir, &worktree)?;
    if deleting.kept.is_empty() {
        disk.delete_dir(&place).map_err(|err| fail(&place, &err))?;
    }
    Ok(kept(repository, deleting.kept))
}
