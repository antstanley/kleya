//! Which part of a pass is responsible for a path.

use super::{disk::ancestors, CopyProblemReason};
use crate::{shared::is_managed, slices::SpaceIgnore};

/// What a pass does with a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// A file like any other.
    File,
    /// In `objects/` of the repository. Stored before the state of Git, and removed after it.
    Object,
    /// Refs, `HEAD`, or a file of a worktree. All of them are stored in one transaction.
    GitState,
    /// The daemon writes it, and what programs change there does not count.
    Daemon,
    /// Neither listed nor stored, such as ignored directories and the locks of Git. So is
    /// everything below it, whose absence from a listing means nothing.
    Skipped,
    /// Nothing is stored there, and what appears is a problem.
    Foreign(CopyProblemReason),
}

/// The rules for the paths of one tree.
#[derive(Debug, Clone, Copy)]
pub enum TreeRules<'a> {
    /// `repo/`, whose paths begin with `.git`.
    Repository,
    /// `ws/<ws>/`, with the rules for what stays on this host.
    Workspace(&'a SpaceIgnore),
}

impl TreeRules<'_> {
    /// The part for `path`, which is relative to the tree.
    #[must_use]
    pub fn part(&self, path: &str) -> Part {
        match self {
            Self::Workspace(_) if is_at(path, ".jj") => Part::Foreign(CopyProblemReason::Jj),
            Self::Workspace(ignore) if is_ignored(ignore, path) => Part::Skipped,
            Self::Workspace(_) => Part::File,
            Self::Repository if path == ".git" => Part::File,
            Self::Repository => path
                .strip_prefix(".git/")
                .map_or(Part::Foreign(CopyProblemReason::NotStoredHere), git_part),
        }
    }

    /// The directories and then the files without which a listing proves nothing. For Git, a
    /// directory that lacks one of them is no repository. The caller has checked the root of the
    /// tree.
    pub(super) const fn needed(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Self::Workspace(_) => (&[], &[]),
            Self::Repository => (&[".git/objects", ".git/refs"], &[".git/HEAD"]),
        }
    }
}

/// Some patterns match only the last name of a path, but no pass enters an ignored directory.
fn is_ignored(ignore: &SpaceIgnore, path: &str) -> bool {
    ignore.is_ignored(path) || ancestors(path).any(|dir| ignore.is_ignored(dir))
}

fn is_at(path: &str, dir: &str) -> bool {
    let rest = path.strip_prefix(dir);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether Git calls a lock like this. No ref and no worktree can have such a name.
pub(super) fn is_lock_name(name: &str) -> bool {
    let ending = name.rsplit_once('.').map(|(_, ending)| ending);
    ending == Some("lock")
}

/// `path` is below `.git/`.
fn git_part(path: &str) -> Part {
    if is_at(path, "kleya-space") || is_managed(path) {
        return Part::Daemon;
    }
    // A hook can come with files of any name.
    let is_lock = path == "packed-refs.new" || path.split('/').any(is_lock_name);
    if is_lock && !is_at(path, "hooks") {
        return Part::Skipped;
    }
    if is_at(path, "objects") {
        return if is_unfinished_or_derived(path) {
            Part::Skipped
        } else {
            Part::Object
        };
    }
    // A submodule is a repository of its own, which can be too large to be kept in memory.
    let below_worktree = path
        .strip_prefix("worktrees/")
        .and_then(|path| path.split_once('/'));
    if below_worktree.is_some_and(|(_, file)| is_at(file, "modules")) {
        return Part::File;
    }
    let is_state = matches!(path, "HEAD" | "packed-refs");
    if is_state || is_at(path, "refs") || is_at(path, "worktrees") {
        return Part::GitState;
    }
    Part::File
}

/// Whether Git has not finished the file, which is in `objects/`, or can make it again.
fn is_unfinished_or_derived(path: &str) -> bool {
    // `git fetch` and `git receive-pack` collect new objects in a directory `tmp_objdir-*`.
    let is_unfinished = |name: &str| name.starts_with("tmp_") || name.starts_with(".tmp-");
    path.split('/').any(is_unfinished)
        || is_at(path, "objects/info/commit-graph")
        || is_at(path, "objects/info/commit-graphs")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_of_a_workspace() {
        let ignore = SpaceIgnore::with_defaults();
        let rules = TreeRules::Workspace(&ignore);
        let jj = Part::Foreign(CopyProblemReason::Jj);
        for (path, part) in [
            ("a", Part::File),
            (".git", Part::File),
            (".gitignore", Part::File),
            ("Cargo.lock", Part::File),
            ("target", Part::Skipped),
            ("a/target/b", Part::Skipped),
            (".env.local", Part::Skipped),
            (".jj", jj),
            (".jj/repo", jj),
            (".jjx", Part::File),
            ("a/.jj", Part::File),
        ] {
            assert_eq!(rules.part(path), part, "{path}");
        }
    }

    #[test]
    fn paths_of_the_repository() {
        let foreign = Part::Foreign(CopyProblemReason::NotStoredHere);
        for (path, part) in [
            (".git", Part::File),
            ("x", foreign),
            (".jj/repo", foreign),
            (".gitx", foreign),
            (".git/HEAD", Part::GitState),
            (".git/HEAD.lock", Part::Skipped),
            (".git/packed-refs", Part::GitState),
            (".git/packed-refs.lock", Part::Skipped),
            (".git/packed-refs.new", Part::Skipped),
            (".git/refs", Part::GitState),
            (".git/refs/heads/a", Part::GitState),
            (".git/refs/heads/a.lock", Part::Skipped),
            (".git/refs/stash", Part::GitState),
            (".git/refs/remotes/origin/a", Part::GitState),
            (".git/refs/space", Part::Daemon),
            (".git/refs/space/dev/a", Part::Daemon),
            (".git/refs/space-diverged/tags/a", Part::GitState),
            (".git/refs/remotes/space", Part::Daemon),
            (".git/refs/remotes/space/dev/a", Part::Daemon),
            (".git/refs/remotes/space-shared/a", Part::Daemon),
            (".git/refs/remotes/spaces/a", Part::GitState),
            (".git/kleya-space/allowed_signers", Part::Daemon),
            (".git/worktrees", Part::GitState),
            (".git/worktrees/dev/index", Part::GitState),
            (".git/worktrees/dev/index.lock", Part::Skipped),
            (".git/worktrees/dev/rebase-merge/done", Part::GitState),
            (".git/worktrees/dev/modules/sub/HEAD", Part::File),
            (".git/worktrees/modules/HEAD", Part::GitState),
            (".git/objects", Part::Object),
            (".git/objects/ab/cd", Part::Object),
            (".git/objects/ab/tmp_obj_x", Part::Skipped),
            (".git/objects/pack/pack-1.pack", Part::Object),
            (".git/objects/pack/tmp_pack_x", Part::Skipped),
            (".git/objects/pack/.tmp-1-pack-x.pack", Part::Skipped),
            (".git/objects/tmp_objdir-incoming-x", Part::Skipped),
            (".git/objects/tmp_objdir-incoming-x/ab/cd", Part::Skipped),
            (".git/objects/info/commit-graph", Part::Skipped),
            (".git/objects/info/commit-graphs/x", Part::Skipped),
            (".git/objects/info/alternates", Part::Object),
            (".git/logs/refs/stash", Part::File),
            (".git/config", Part::File),
            (".git/config.lock", Part::Skipped),
            (".git/hooks/pre-commit", Part::File),
            (".git/hooks/Cargo.lock", Part::File),
            (".git/modules/sub/objects/ab/cd", Part::File),
        ] {
            assert_eq!(TreeRules::Repository.part(path), part, "{path}");
        }
    }
}
