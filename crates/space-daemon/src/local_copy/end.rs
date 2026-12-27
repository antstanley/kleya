//! Deleting the files of a copy, except those that the store does not have.

use super::{
    disk::{
        at, c_name, entries, is_forbidden, is_replaced, rename_new, set_mode, state_at, state_of,
        Disk, Seen, OWN_DIR,
    },
    pass::rules,
    place::{with_open_dir, worktree_path},
};
use nix::{
    errno::Errno,
    unistd::{unlinkat, UnlinkatFlags},
};
use space_core::{
    limits::COPY_KEPT_ASIDE_MAX,
    local_copy::{
        CopyProblem, CopyProblemReason, CopyProblems, DiskKind, NotedFiles, Part, TreeRules,
        TreeState,
    },
    model::WorkspaceName,
    Result, SpaceError,
};
use space_nfs::{crash_point, DiskTree, SpaceVfs};
use std::{
    ffi::{CStr, CString},
    fs::File,
    io,
    os::fd::OwnedFd,
};

/// What its owner needs to delete what is in a directory.
const OWNER_ALL: u32 = 0o700;

/// Where a tree is while it is deleted, and where files of it stay that are not in the store.
#[must_use]
pub fn ended_place(tree: &DiskTree) -> String {
    format!("{OWN_DIR}/ended/{}", tree.path())
}

/// Where one file is between the last look at it and its deletion.
///
/// Programs know no path that leads there, so whatever they put at its old path meanwhile is a file
/// of its own, and stays.
const LEAVING: &str = ".kleya/leaving";
/// Its last name.
const LEAVING_NAME: &CStr = c"leaving";
/// Where files are that cannot go back to their path.
const ENDED_DIR: &str = ".kleya/ended";
/// How the names begin that files and trees get there.
const KEPT_PREFIX: &str = "kept-";

/// What to do with a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// Delete it, whatever is in it. If it is a directory, only once nothing is left in it.
    Discard,
    /// Delete the file if it is still as it was seen when it is about to go. The store has it so.
    /// If it is a directory, delete it once nothing is left in it.
    Delete,
    /// The same, and compare its content with the store as well. Its times do not say that it is
    /// the same, because a program can write to it without changing them.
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
    /// Paths in the copy of files that a program has replaced in the moment of their deletion, and
    /// that could not go back.
    aside: Vec<String>,
}

const NO_DIR: UnlinkatFlags = UnlinkatFlags::NoRemoveDir;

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

    /// Delete a file, or open a directory.
    fn delete_one(&mut self, above: &Open, name: &CString) -> Result<Outcome> {
        let is_utf8 = name.to_str().is_ok();
        let shown = name.to_string_lossy();
        let path = if above.path.is_empty() {
            shown.into_owned()
        } else {
            format!("{}/{shown}", above.path)
        };
        // Another file cannot have its number for as long as this holds it.
        let pinned = self.disk.pin_at(&above.dir, name);
        let Some(pinned) = pinned.map_err(|err| fail(&path, &err))? else {
            return Ok(Outcome::Gone);
        };
        let seen = state_of(&pinned).map_err(|err| fail(&path, &err))?;
        // Whatever can be deleted without a look at its name is below a directory of that kind.
        let is_known = is_utf8 || (self.judge)(&above.path, &seen) == Fate::Discard;
        let fate = if self.disk.is_own(&seen) && is_known {
            (self.judge)(&path, &seen)
        } else {
            Fate::Keep
        };
        let is_dir = seen.state.kind.is_dir();
        match fate {
            Fate::Keep => {
                self.kept.push(path);
                Ok(Outcome::Kept)
            }
            _ if is_dir => self.open_below(above, name, (path, fate)),
            Fate::Discard => match unlinkat(&above.dir, name.as_c_str(), NO_DIR) {
                Ok(()) | Err(Errno::ENOENT) => Ok(Outcome::Gone),
                Err(err) => Err(fail(&path, &err.into())),
            },
            Fate::Delete | Fate::Compare | Fate::KeepDir => {
                assert_ne!(fate, Fate::KeepDir, "only a directory is kept open");
                self.delete_as_seen((above, name), path, (&seen, fate))
            }
        }
    }

    fn open_below(
        &mut self,
        above: &Open,
        name: &CString,
        (path, fate): (String, Fate),
    ) -> Result<Outcome> {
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

    /// Delete a file that was `seen` so. A program can replace it at any time, so it first leaves
    /// its path, and is looked at again where no program finds it. If it is another one than was
    /// seen, it goes back.
    fn delete_as_seen(
        &mut self,
        (above, name): (&Open, &CString),
        path: String,
        (seen, fate): (&Seen, Fate),
    ) -> Result<Outcome> {
        let own = self.disk.dir(OWN_DIR).map_err(|err| fail(&path, &err))?;
        match rename_new((&above.dir, name), (&own, LEAVING_NAME)) {
            Ok(()) => crash_point(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Gone),
            Err(err) => return Err(fail(&path, &err)),
        }
        let now = state_at(&own, LEAVING_NAME).map_err(|err| fail(&path, &err))?;
        let is_as_seen = now.is_some_and(|now| seen.state.is_same_but_renamed(&now.state));
        if is_as_seen && (fate != Fate::Compare || self.has_stored_content(&own, (&path, seen))) {
            unlinkat(&own, LEAVING_NAME, NO_DIR).map_err(|err| fail(&path, &err.into()))?;
            crash_point();
            return Ok(Outcome::Gone);
        }
        match rename_new((&own, LEAVING_NAME), (&above.dir, name)) {
            Ok(()) => {}
            // A program has put yet another file at its path.
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                self.aside.push(set_aside(self.disk)?);
            }
            Err(err) => return Err(fail(&path, &err)),
        }
        self.kept.push(path);
        Ok(Outcome::Kept)
    }

    /// Whether the store has the content of the file that is leaving, which was `seen` so and must
    /// still be so once it was compared.
    fn has_stored_content(&self, own: &OwnedFd, (path, seen): (&str, &Seen)) -> bool {
        let is_as_seen = |now: &Seen| seen.state.is_same_but_renamed(&now.state);
        let opened = self.disk.open_file_at(own, LEAVING_NAME);
        let is_stored = opened.is_ok_and(|file| (self.is_stored)(path, seen, file));
        let now = state_at(own, LEAVING_NAME);
        is_stored && now.is_ok_and(|now| now.as_ref().is_some_and(is_as_seen))
    }

    /// Delete a directory that has been emptied. Returns whether it, or something in it, stays.
    fn close(&mut self, done: &Open, above: &OwnedFd) -> Result<bool> {
        if !done.has_kept && matches!(done.fate, Fate::Delete | Fate::Discard) {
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
        judge: &|_, _| Fate::Discard,
        is_stored: &|_, _, _| false,
        kept: Vec::new(),
        aside: Vec::new(),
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
        _ => Fate::Discard,
    };
    let mut deleting = Deleting {
        disk,
        judge: &judge,
        is_stored: &|_, _, _| false,
        kept: Vec::new(),
        aside: Vec::new(),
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
        Part::Skipped | Part::Daemon => Fate::Discard,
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

impl Deleting<'_> {
    /// What stays, if this has looked at the files at `place`.
    fn problems(self, place: &str) -> Vec<CopyProblem> {
        let below = self.kept.iter().map(|path| format!("{place}/{path}"));
        below.chain(self.aside).map(kept).collect()
    }
}

const fn kept(path: String) -> CopyProblem {
    CopyProblem {
        path,
        reason: CopyProblemReason::Kept,
    }
}

/// Move the file that is leaving to a free name among those that stay. Returns its path.
fn set_aside(disk: &Disk) -> Result<String> {
    let own = disk.dir(OWN_DIR).map_err(|err| fail(LEAVING, &err))?;
    move_aside(disk, &own, LEAVING_NAME).map_err(|err| at("keep", LEAVING, &err))
}

/// Move `name` in `dir`, whatever it is, to a free name among those that stay.
fn move_aside(disk: &Disk, dir: &OwnedFd, name: &CStr) -> io::Result<String> {
    disk.ensure_dir(ENDED_DIR)?;
    let ended = disk.dir(ENDED_DIR)?;
    for number in 1..=COPY_KEPT_ASIDE_MAX {
        let free = format!("{KEPT_PREFIX}{number}");
        match rename_new((dir, name), (&ended, &c_name(&free)?)) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            moved => return moved.map(|()| format!("{ENDED_DIR}/{free}")),
        }
    }
    Err(io::Error::other("too many files were kept"))
}

/// Move what is left of a directory away from its path, so that the copy can go on without it. It
/// is no error if nothing is there.
pub(super) fn set_dir_aside(disk: &Disk, path: &str) -> Result<()> {
    let (above, name) = path.rsplit_once('/').unwrap_or(("", path));
    let moved = || {
        if disk.state(path)?.is_none() {
            return Ok(());
        }
        // `..` changes in a directory that moves, so its owner has to be able to write to it.
        disk.set_dir_mode(path, OWNER_ALL)?;
        move_aside(disk, &disk.dir(above)?, &c_name(name)?).map(drop)
    };
    moved().map_err(|err| at("keep", path, &err))
}

/// The same for a tree that has [ended](end_tree) and of which files are left. Nothing notes the
/// tree any more after that, so its workspace can be copied in anew.
pub(super) fn set_tree_aside(vfs: &SpaceVfs, disk: &Disk, tree: &DiskTree) -> Result<()> {
    set_dir_aside(disk, &ended_place(tree))?;
    crash_point();
    vfs.set_disk_tree(tree, None)
}

/// Files that were set aside, by this daemon or an earlier one. Directories in which nothing is
/// left are deleted.
pub(super) fn kept_aside(disk: &Disk) -> Result<CopyProblems> {
    let mut found = CopyProblems::default();
    let ended = match disk.dir(ENDED_DIR) {
        Ok(dir) => dir,
        Err(err) if is_replaced(&err) => return Ok(found),
        Err(err) => return Err(fail(ENDED_DIR, &err)),
    };
    for name in names_in(&ended).map_err(|err| fail(ENDED_DIR, &err))? {
        let name = name.to_string_lossy();
        if !name.starts_with(KEPT_PREFIX) {
            continue;
        }
        let path = format!("{ENDED_DIR}/{name}");
        let before = found.count();
        add_files(disk, path.clone(), &mut found);
        if found.count() == before {
            for path in delete_empty(disk, &path)? {
                found.add(kept(path));
            }
        }
    }
    Ok(found)
}

/// Delete the directory `path` and those below it, but no file. A program that is still in one of
/// them can have created some since they were counted, which are returned.
fn delete_empty(disk: &Disk, path: &str) -> Result<Vec<String>> {
    let judge = |_: &str, seen: &Seen| match seen.state.kind {
        DiskKind::Dir => Fate::Delete,
        DiskKind::File | DiskKind::Symlink | DiskKind::Special => Fate::Keep,
    };
    let mut deleting = Deleting {
        disk,
        judge: &judge,
        is_stored: &|_, _, _| false,
        kept: Vec::new(),
        aside: Vec::new(),
    };
    let dir = disk.dir(path).map_err(|err| fail(path, &err))?;
    deleting.run(dir, "")?;
    assert!(deleting.aside.is_empty(), "no file has left its path");
    if !deleting.kept.is_empty() {
        let below = deleting.kept.iter();
        return Ok(below.map(|name| format!("{path}/{name}")).collect());
    }
    match disk.delete_dir(path) {
        Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(vec![path.to_owned()]),
        deleted => deleted.map(|()| Vec::new()).map_err(|err| fail(path, &err)),
    }
}

/// Add every file at and below `path`. What cannot be read counts as one.
fn add_files(disk: &Disk, path: String, found: &mut CopyProblems) {
    let mut waiting = vec![path];
    while let Some(path) = waiting.pop() {
        let is_dir = matches!(disk.state(&path), Ok(Some(seen)) if seen.state.kind.is_dir());
        let names = disk.dir(&path).and_then(|dir| names_in(&dir));
        match names {
            Ok(names) if is_dir => {
                // A name that is no text can only be shown, so it is counted here.
                for name in names {
                    match name.to_str() {
                        Ok(name) => waiting.push(format!("{path}/{name}")),
                        Err(_) => found.add(kept(format!("{path}/{}", name.to_string_lossy()))),
                    }
                }
            }
            _ => found.add(kept(path)),
        }
    }
}

/// Files at `place` that end with the copy and are not in the store as they are, like
/// [`end_tree`] finds them, without a change to any.
pub(super) fn unstored(
    vfs: &SpaceVfs,
    disk: &Disk,
    tree: &DiskTree,
    place: &str,
) -> Result<Vec<CopyProblem>> {
    let (noted, ignore) = (vfs.noted_files(tree)?, vfs.ignore());
    let rules = rules(tree, &ignore);
    let mut found = Vec::new();
    let mut waiting = vec![String::new()];
    while let Some(prefix) = waiting.pop() {
        let dir = format!("{place}/{prefix}");
        let names = disk
            .dir(dir.trim_end_matches('/'))
            .and_then(|dir| names_in(&dir));
        for name in names.map_err(|err| at("look at", &dir, &err))? {
            let path = format!("{prefix}{}", name.to_string_lossy());
            let full = format!("{place}/{path}");
            let seen = disk
                .state(&full)
                .map_err(|err| at("look at", &full, &err))?;
            let Some(seen) = seen else { continue };
            let is_kept = match fate(rules, &noted, &path, &seen) {
                Fate::Keep => true,
                Fate::Compare => !disk
                    .open_file(&full)
                    .is_ok_and(|file| has_content(vfs, tree, &path, (&seen, file))),
                Fate::Discard => false,
                Fate::Delete | Fate::KeepDir => {
                    if seen.state.kind.is_dir() {
                        waiting.push(format!("{path}/"));
                    }
                    false
                }
            };
            found.extend(is_kept.then(|| kept(full)));
        }
    }
    Ok(found)
}

/// See to a file that was leaving when the daemon ended. It goes if it is one that `tree` has
/// noted and the store has. If not, a program has put it there in that moment, and it is kept.
pub(super) fn finish_leaving(
    vfs: &SpaceVfs,
    disk: &Disk,
    tree: &DiskTree,
    noted: &NotedFiles,
) -> Result<Option<CopyProblem>> {
    let seen = disk.state(LEAVING).map_err(|err| fail(LEAVING, &err))?;
    let Some(seen) = seen else {
        return Ok(None);
    };
    let mut same = noted
        .iter()
        .filter(|(_, noted)| noted.state.is_same_but_renamed(&seen.state));
    let is_stored = match seen.state.kind {
        DiskKind::File => same.any(|(path, _)| {
            let file = disk.open_file(LEAVING);
            file.is_ok_and(|file| has_content(vfs, tree, path, (&seen, file)))
        }),
        // Nobody can write to a link. Its content is its target.
        DiskKind::Symlink => same.next().is_some(),
        DiskKind::Special => true,
        DiskKind::Dir => false,
    };
    if is_stored {
        disk.delete_file(LEAVING)
            .map_err(|err| fail(LEAVING, &err))?;
        return Ok(None);
    }
    set_aside(disk).map(|path| Some(kept(path)))
}

/// The same once all trees have ended, when nothing says any more what it was.
pub(super) fn keep_leaving(disk: &Disk) -> Result<()> {
    let seen = disk.state(LEAVING).map_err(|err| fail(LEAVING, &err))?;
    if seen.is_some() {
        set_aside(disk)?;
    }
    Ok(())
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
    let left = finish_leaving(vfs, disk, tree, &noted)?;
    let rules = rules(tree, &ignore);
    let mut deleting = Deleting {
        disk,
        judge: &|path, seen| fate(rules, &noted, path, seen),
        is_stored: &|path, seen, file| has_content(vfs, tree, path, (seen, file)),
        kept: Vec::new(),
        aside: Vec::new(),
    };
    let dir = disk.dir(&ended).map_err(|err| fail(&ended, &err))?;
    deleting.run(dir, "")?;
    crash_point();
    let mut kept = deleting.problems(&ended);
    if kept.is_empty() {
        disk.delete_dir(&ended).map_err(|err| fail(&ended, &err))?;
        vfs.set_disk_tree(tree, None)?;
    }
    kept.extend(left);
    Ok(kept)
}

/// Rename a tree away from its path, so that no new program finds it.
pub(super) fn hide(disk: &Disk, place: &str, ended: &str) -> Result<()> {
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
    let left = finish_leaving(vfs, disk, &DiskTree::Repository, &noted)?;
    let mut deleting = Deleting {
        disk,
        judge: &|path, seen| fate(TreeRules::Repository, &noted, path, seen),
        is_stored: &|path, seen, file| has_content(vfs, &DiskTree::Repository, path, (seen, file)),
        kept: Vec::new(),
        aside: Vec::new(),
    };
    deleting.run(dir, &worktree)?;
    let mut kept = deleting.problems(repository);
    if kept.is_empty() {
        disk.delete_dir(&place).map_err(|err| fail(&place, &err))?;
    }
    kept.extend(left);
    Ok(kept)
}

// A copy never begins elsewhere, and what moves its files does not exist there.
#[cfg(all(test, target_os = "linux"))]
mod tests;
