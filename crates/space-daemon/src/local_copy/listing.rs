//! Listings of the trees of a copy.
//!
//! What cannot be looked at is in a listing as hidden, and never left out: a name that is missing
//! counts as missing on the disk.

use super::disk::{at, entries, is_forbidden, is_replaced, state_at, state_of, Disk, Seen};
use nix::errno::Errno;
use space_core::{
    limits::COPY_READ_ATTEMPTS_MAX,
    local_copy::{CopyProblemReason, DiskKind, Found, Listing, NotedFiles, Part, TreeRules},
    model::WorkspaceName,
    Result,
};
use space_nfs::{limits::PATH_DEPTH_MAX, DiskTree};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, CString},
    io,
    os::fd::OwnedFd,
    rc::Rc,
};

const OBJECTS: &str = ".git/objects";
const PACKS: &str = ".git/objects/pack";
const WORKTREES: &str = ".git/worktrees";
/// Ends the shown part of a name that is not UTF-8. No real name has it, so the replaced bytes
/// never make two names the same.
const NAME_END: char = '\0';

/// The part of a listed path that can be shown.
#[must_use]
pub fn shown(path: &str) -> &str {
    path.split(NAME_END).next().unwrap_or(path)
}

/// A tree of the copy that is listed.
#[derive(Clone, Copy)]
pub struct Walk<'a> {
    /// The copy.
    pub disk: &'a Disk,
    /// The tree in the store.
    pub tree: &'a DiskTree,
    /// Where it is on the disk, relative to the root of the copy.
    pub place: &'a str,
    /// Its rules.
    pub rules: TreeRules<'a>,
}

/// A directory that has still to be listed.
struct Waiting {
    parent: Rc<OwnedFd>,
    name: CString,
    path: String,
    /// Names in its path in the Space.
    depth: usize,
}

/// A whole tree.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Whole {
    /// What passes look at.
    pub found: Listing,
    /// Inode numbers in worktrees of workspaces that this copy does not have, by the name of the
    /// worktree. The store takes nothing there.
    pub elsewhere: BTreeMap<String, Vec<u64>>,
}

const fn hidden(ino: Option<u64>, reason: CopyProblemReason) -> Found {
    Found::Hidden { ino, reason }
}

const fn ino_of(found: &Found) -> Option<u64> {
    match found {
        Found::Seen(state) => Some(state.ino),
        Found::Hidden { ino, .. } => *ino,
    }
}

/// The error of a directory that could not be opened, if that says something about it.
fn why_closed(err: &io::Error) -> Option<CopyProblemReason> {
    if is_forbidden(err) {
        return Some(CopyProblemReason::Unreadable);
    }
    let is_other = err.raw_os_error() == Some(Errno::EXDEV as i32);
    is_other.then_some(CopyProblemReason::OtherMount)
}

/// Whether `path` is a loose object of Git, which never changes once it has its name.
fn is_loose_object(path: &str) -> bool {
    let name = path.strip_prefix(".git/objects/");
    name.and_then(|name| name.split_once('/'))
        .is_some_and(|(dir, _)| dir.len() == 2)
}

impl Walk<'_> {
    fn on_disk(&self, path: &str) -> String {
        if path.is_empty() {
            return self.place.to_owned();
        }
        format!("{}/{path}", self.place)
    }

    /// Add the file at `path` itself, if it is there.
    fn add_one(&self, path: &str, listing: &mut Listing) -> Result<()> {
        let full = self.on_disk(path);
        let seen = self.disk.state(&full).map_err(|e| at("list", &full, &e))?;
        if let Some(seen) = seen {
            listing.insert(path.to_owned(), self.found(&seen, 0));
        }
        Ok(())
    }

    fn found(&self, seen: &Seen, depth: usize) -> Found {
        if !self.disk.is_own(seen) {
            hidden(None, CopyProblemReason::OtherMount)
        } else if depth > PATH_DEPTH_MAX {
            hidden(Some(seen.state.ino), CopyProblemReason::UnsupportedName)
        } else {
            Found::Seen(seen.state)
        }
    }

    /// Add everything below the directory `below`, `""` for the whole tree, but nothing below a
    /// directory that `goes_into` refuses. Loose objects that are `noted` with the inode number
    /// in the directory are taken from there.
    fn add_below(
        &self,
        below: &str,
        goes_into: &dyn Fn(&str) -> bool,
        noted: Option<&NotedFiles>,
        listing: &mut Listing,
    ) -> Result<()> {
        let full = self.on_disk(below);
        let dir = match self.disk.dir(&full) {
            Ok(dir) => dir,
            // The tree itself has to be there. Whoever calls this for a part has looked at it.
            Err(err) if !below.is_empty() && is_replaced(&err) => {
                listing.remove(below);
                return Ok(());
            }
            Err(err) => match why_closed(&err).filter(|_| !below.is_empty()) {
                Some(reason) => {
                    let ino = listing.get(below).and_then(ino_of);
                    listing.insert(below.to_owned(), hidden(ino, reason));
                    return Ok(());
                }
                None => return Err(at("list", &full, &err)),
            },
        };
        let names = |path: &str| path.split('/').filter(|name| !name.is_empty()).count();
        let depth = names(&self.tree.path()) + names(below);
        // Only the directories above one that waits are open, so not more than a path has names.
        let mut waiting = Vec::new();
        let mut next = Some((dir, below.to_owned(), depth));
        while let Some((dir, path, depth)) = next {
            self.add_entries(dir, (&path, depth), noted, listing, &mut |dir: Waiting| {
                if goes_into(&dir.path) {
                    waiting.push(dir);
                }
            })?;
            next = None;
            while next.is_none() {
                let Some(dir) = waiting.pop() else { break };
                next = self.enter(dir, listing)?;
            }
        }
        // One that was forgotten would count as empty.
        assert!(waiting.is_empty());
        Ok(())
    }

    /// Open a directory that waits. `None` if it cannot be listed, which the listing then says.
    fn enter(
        &self,
        dir: Waiting,
        listing: &mut Listing,
    ) -> Result<Option<(OwnedFd, String, usize)>> {
        let Waiting {
            parent,
            name,
            path,
            depth,
        } = dir;
        let fail = |err: &io::Error| at("list", &self.on_disk(&path), err);
        let err = match self.disk.dir_at(&*parent, &name) {
            Ok(opened) => {
                // It can be another one than the one that was looked at.
                let seen = state_of(&opened).map_err(|err| fail(&err))?;
                listing.insert(path.clone(), Found::Seen(seen.state));
                return Ok(Some((opened, path, depth)));
            }
            Err(err) => err,
        };
        let now = state_at(&*parent, &name).map_err(|err| fail(&err))?;
        let ino = now.map(|seen| seen.state.ino);
        if let Some(reason) = why_closed(&err) {
            listing.insert(path, hidden(ino, reason));
            return Ok(None);
        }
        if !is_replaced(&err) {
            return Err(fail(&err));
        }
        match now {
            None => drop(listing.remove(&path)),
            Some(seen) if seen.state.kind.is_dir() => {
                listing.insert(path, hidden(ino, CopyProblemReason::Changing));
            }
            Some(seen) => drop(listing.insert(path, self.found(&seen, depth))),
        }
        Ok(None)
    }

    fn add_entries(
        &self,
        dir: OwnedFd,
        (path, depth): (&str, usize),
        noted: Option<&NotedFiles>,
        listing: &mut Listing,
        wait: &mut dyn FnMut(Waiting),
    ) -> Result<()> {
        let fail = |err: &io::Error| at("list", &self.on_disk(path), err);
        let parent = Rc::new(dir);
        let stream = parent.try_clone().map_err(|err| fail(&err))?;
        let mut stream = entries(stream).map_err(|err| fail(&err))?;
        for entry in stream.iter() {
            let entry = entry.map_err(|err| fail(&err.into()))?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let (child, is_utf8) = child_path(path, name, entry.ino());
            if let Some(known) = noted
                .filter(|_| is_loose_object(&child))
                .and_then(|noted| noted.get(&child))
                .filter(|known| known.state.ino == entry.ino())
            {
                listing.insert(child, Found::Seen(known.state));
                continue;
            }
            let seen = match state_at(&*parent, name) {
                Ok(Some(seen)) => seen,
                Ok(None) => continue,
                Err(err) if is_forbidden(&err) => {
                    let ino = Some(entry.ino());
                    listing.insert(child, hidden(ino, CopyProblemReason::Unreadable));
                    continue;
                }
                Err(err) => return Err(fail(&err)),
            };
            let found = if is_utf8 {
                self.found(&seen, depth + 1)
            } else {
                hidden(Some(seen.state.ino), CopyProblemReason::UnsupportedName)
            };
            listing.insert(child.clone(), found);
            if matches!(found, Found::Seen(state) if state.kind == DiskKind::Dir) {
                wait(Waiting {
                    parent: Rc::clone(&parent),
                    name: name.to_owned(),
                    path: child,
                    depth: depth + 1,
                });
            }
        }
        Ok(())
    }

    fn is_entered(&self, path: &str) -> bool {
        self.rules.part(path) != Part::Skipped
    }

    /// List the whole tree. `held` are the workspaces of this copy.
    ///
    /// Loose objects are listed before packs, and packs until two listings agree, because Git
    /// moves objects from the first to the second, and from old packs to new ones. If they never
    /// agree, the directory of the packs is hidden as changing.
    pub fn whole(
        &self,
        held: &BTreeSet<WorkspaceName>,
        noted: Option<&NotedFiles>,
    ) -> Result<Whole> {
        let mut found = Listing::new();
        let goes_into = |path: &str| self.is_entered(path) && path != PACKS;
        self.add_below("", &goes_into, noted, &mut found)?;
        if *self.tree == DiskTree::Repository {
            self.add_packs(&mut found)?;
        }
        Ok(self.without_others(held, found))
    }

    /// List the objects of the repository, and what a listing needs to be one of a repository.
    pub(super) fn objects(&self, noted: Option<&NotedFiles>) -> Result<Listing> {
        assert_eq!(*self.tree, DiskTree::Repository);
        let mut found = Listing::new();
        for path in [".git", ".git/HEAD", ".git/refs", OBJECTS] {
            self.add_one(path, &mut found)?;
        }
        let goes_into = |path: &str| self.is_entered(path) && path != PACKS;
        self.add_below(OBJECTS, &goes_into, noted, &mut found)?;
        self.add_packs(&mut found)?;
        Ok(found)
    }

    fn add_packs(&self, listing: &mut Listing) -> Result<()> {
        if !matches!(listing.get(PACKS), Some(Found::Seen(state)) if state.kind.is_dir()) {
            return Ok(());
        }
        let mut before: Option<Listing> = None;
        // Two that agree, and as many more as other things that change get.
        for _ in 0..=COPY_READ_ATTEMPTS_MAX {
            let mut packs = Listing::new();
            self.add_one(PACKS, &mut packs)?;
            self.add_below(PACKS, &|path| self.is_entered(path), None, &mut packs)?;
            if before.as_ref() == Some(&packs) {
                listing.append(&mut packs);
                return Ok(());
            }
            before = Some(packs);
        }
        listing.extend(before.unwrap_or_default());
        let ino = listing.get(PACKS).and_then(ino_of);
        listing.insert(PACKS.into(), hidden(ino, CopyProblemReason::Changing));
        Ok(())
    }

    /// List the state of Git: `HEAD`, refs and worktrees, and loose refs before packed ones.
    pub(super) fn git_state(&self, held: &BTreeSet<WorkspaceName>) -> Result<Whole> {
        assert_eq!(*self.tree, DiskTree::Repository);
        let mut found = Listing::new();
        let goes_into = |path: &str| self.rules.part(path) == Part::GitState;
        for path in [".git", OBJECTS, ".git/HEAD", ".git/refs", WORKTREES] {
            self.add_one(path, &mut found)?;
            let is_dir = matches!(found.get(path), Some(Found::Seen(state)) if state.kind.is_dir());
            if goes_into(path) && is_dir {
                self.add_below(path, &goes_into, None, &mut found)?;
            }
        }
        self.add_one(".git/packed-refs", &mut found)?;
        Ok(self.without_others(held, found))
    }

    fn without_others(&self, held: &BTreeSet<WorkspaceName>, found: Listing) -> Whole {
        let mut whole = Whole::default();
        if *self.tree != DiskTree::Repository {
            whole.found = found;
            return whole;
        }
        for (path, file) in found {
            if let Some(name) = other_worktree(held, &path) {
                let inos = whole.elsewhere.entry(name.to_owned()).or_default();
                inos.extend(ino_of(&file));
            } else {
                whole.found.insert(path, file);
            }
        }
        whole
    }
}

/// The name of the worktree that `path` in the repository belongs to, if this copy does not have
/// its workspace.
#[must_use]
pub fn other_worktree<'p>(held: &BTreeSet<WorkspaceName>, path: &'p str) -> Option<&'p str> {
    let path = path.strip_prefix(WORKTREES)?.strip_prefix('/')?;
    let name = path.split('/').next()?;
    let is_held = held.iter().any(|workspace| workspace.as_str() == name);
    (!is_held).then_some(name)
}

/// The path of the file `name` in the directory `dir`, and whether the name is UTF-8. If not, its
/// inode number tells it from others that look the same.
fn child_path(dir: &str, name: &CStr, ino: u64) -> (String, bool) {
    let prefix = if dir.is_empty() { "" } else { "/" };
    if let Ok(name) = name.to_str() {
        return (format!("{dir}{prefix}{name}"), true);
    }
    let name = name.to_string_lossy();
    (format!("{dir}{prefix}{name}{NAME_END}{ino}"), false)
}
