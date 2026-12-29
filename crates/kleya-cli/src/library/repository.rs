//! Asks the repository around a project which paths it has or had.
//!
//! It can come from somebody else, so no program that it names is started and no host is asked.

mod program;

use super::invalid;
use kleya_core::{Error, Result};
use library_store::Repository;
use node_core::library::limits::LIBRARY_HISTORY_SEARCH_SECONDS;
use program::{Limits, Program};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    io,
    os::unix::ffi::OsStringExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

/// Names of the directory that makes another one a repository.
pub(super) const MARKERS: [&str; 2] = [".jj", ".git"];
const SEARCH: Duration = Duration::from_secs(LIBRARY_HISTORY_SEARCH_SECONDS);
/// Case does not matter in most file systems of macOS.
const IGNORES_CASE: bool = cfg!(target_os = "macos");

/// What Git has beside a working copy.
struct GitCopy {
    /// The directory of this working copy, which can be one of several.
    own: PathBuf,
    /// The one that all working copies share.
    store: PathBuf,
}

/// A working copy of Git, of `jj` or of both.
pub(super) struct WorkingCopy {
    top: PathBuf,
    /// Path of the project in it, with a slash at its end, or nothing.
    prefix: Vec<u8>,
    git: Program,
    of_git: Option<GitCopy>,
    /// The program, and the directory with the commits of Git.
    of_jj: Option<(Program, PathBuf)>,
    private: PathBuf,
}

/// Whether something with this name is in `directory`, also a link that leads nowhere.
pub(super) fn has(directory: &Path, name: &str) -> bool {
    directory.join(name).symlink_metadata().is_ok()
}

fn failed(error: &io::Error) -> Error {
    invalid(format!(
        "the repository of the project cannot be asked: {error}"
    ))
}

/// The one line that a program prints is a path.
fn path_of(mut items: Vec<Vec<u8>>) -> io::Result<PathBuf> {
    let mut line = items.pop().unwrap_or_default();
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    let path = PathBuf::from(OsString::from_vec(line));
    if !items.is_empty() || !path.is_absolute() {
        return Err(io::Error::other("it does not say where the repository is"));
    }
    path.canonicalize()
}

impl WorkingCopy {
    /// Find the repository around the project at `root`, whose path has no links. The programs are
    /// looked for in `search_path`.
    ///
    /// # Errors
    ///
    /// Returns an error if there is a repository and it cannot be asked.
    pub fn around(root: &Path, search_path: &OsStr) -> Result<Option<Self>> {
        debug_assert!(root.is_absolute());
        let is_top = |path: &&Path| MARKERS.iter().any(|name| has(path, name));
        let Some(top) = root.ancestors().find(is_top) else {
            return Ok(None);
        };
        Self::open(top, root, search_path).map(Some)
    }

    fn open(top: &Path, root: &Path, search_path: &OsStr) -> Result<Self> {
        let git = Program::find("git", search_path, top)?;
        let limits = Limits::new(SEARCH, &|| false);
        let of_git = if has(top, ".git") {
            let ask = |what: &str| {
                let mut command = git.git(top);
                command.args(["rev-parse", "--path-format=absolute", what]);
                git.ask(command, &limits).and_then(path_of)
            };
            Some(GitCopy {
                own: ask("--absolute-git-dir").map_err(|error| failed(&error))?,
                store: ask("--git-common-dir").map_err(|error| failed(&error))?,
            })
        } else {
            None
        };
        let of_jj = if has(top, ".jj") {
            let jj = Program::find("jj", search_path, top)?;
            let mut command = jj.jj(top);
            command.args(["git", "root"]);
            let store = jj.ask(command, &limits).and_then(path_of);
            let store = store.map_err(|error| failed(&error))?;
            Some((jj, store))
        } else {
            None
        };
        let private = of_git.as_ref().map(|git| git.own.clone());
        let mut prefix = root
            .strip_prefix(top)
            .unwrap_or(root)
            .as_os_str()
            .to_owned();
        if !prefix.is_empty() {
            prefix.push("/");
        }
        Ok(Self {
            top: top.to_path_buf(),
            prefix: prefix.into_vec(),
            git,
            of_git,
            of_jj,
            private: private.unwrap_or_else(|| top.join(".jj")),
        })
    }

    /// Whether this is one of several working copies of a repository, and not the first.
    pub fn is_worktree(&self) -> bool {
        self.of_git.as_ref().is_some_and(|git| {
            // The repository of a submodule is elsewhere too, but is its own.
            git.own != git.store
        })
    }

    /// `path` in the project as Git takes it: from the top, and with no character that is special.
    fn pathspec(&self, path: &str) -> OsString {
        let magic = if IGNORES_CASE {
            ":(top,literal,icase)"
        } else {
            ":(top,literal)"
        };
        let mut spec = magic.as_bytes().to_vec();
        spec.extend(&self.prefix);
        spec.extend(path.as_bytes());
        OsString::from_vec(spec)
    }

    fn pathspecs<'a>(&'a self, paths: &'a BTreeSet<String>) -> impl Iterator<Item = OsString> + 'a {
        paths.iter().map(|path| self.pathspec(path))
    }

    /// Those of `paths` that one of `found` is, or is below.
    fn among(&self, paths: &BTreeSet<String>, found: &[Vec<u8>]) -> BTreeSet<String> {
        let is_found = |path: &&String| {
            let wanted = self.pathname(path);
            found.iter().any(|found| is_at_or_below(found, &wanted))
        };
        paths.iter().filter(is_found).cloned().collect()
    }

    fn pathname(&self, path: &str) -> Vec<u8> {
        [&self.prefix, path.as_bytes()].concat()
    }

    /// Those of `paths` that a commit has which this repository has here. Contacts no other host.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if nobody can tell, and [`Error::UserAborted`] if
    /// `is_cancelled` says so.
    pub fn ever_tracked(
        &self,
        paths: &BTreeSet<String>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<BTreeSet<String>> {
        let limits = Limits::new(SEARCH, is_cancelled);
        let searched = self.search(paths, &limits);
        searched.map_err(|error| {
            if error.kind() == io::ErrorKind::Interrupted {
                return Error::UserAborted;
            }
            invalid(format!(
                "the history of the repository at {} cannot be searched for files of the Library: \
                 {error}",
                self.top.display()
            ))
        })
    }

    fn search(
        &self,
        paths: &BTreeSet<String>,
        limits: &Limits<'_>,
    ) -> io::Result<BTreeSet<String>> {
        let mut found = self.tracked_now(paths, limits)?;
        let stores: BTreeSet<&PathBuf> = {
            let of_git = self.of_git.iter().map(|git| &git.store);
            of_git
                .chain(self.of_jj.iter().map(|(_, store)| store))
                .collect()
        };
        debug_assert!(!stores.is_empty());
        for store in stores {
            found.extend(self.search_store(store, paths, limits)?);
        }
        Ok(found)
    }

    /// Look through every commit in the directory `store`.
    fn search_store(
        &self,
        store: &Path,
        paths: &BTreeSet<String>,
        limits: &Limits<'_>,
    ) -> io::Result<BTreeSet<String>> {
        // Without `--full-history`, Git leaves out what only a merged branch had.
        let mut any = self.git.git_in(store);
        any.args(["rev-list", "--all", "--full-history", "-1", "--"]);
        any.args(self.pathspecs(paths));
        if self.git.ask(any, limits)?.is_empty() {
            return Ok(BTreeSet::new());
        }
        // Only now ask for the names, which takes longer.
        let mut names = self.git.git_in(store);
        names.args([
            "-c",
            "log.showRoot=true",
            "log",
            "--all",
            "--full-history",
            "-m",
        ]);
        names.args([
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
        ]);
        names.args(["--no-show-signature", "--no-notes", "--format=", "-z", "--"]);
        names.args(self.pathspecs(paths));
        let found = self.among(paths, &self.git.ask(names, limits)?);
        if found.is_empty() {
            return Err(io::Error::other(
                "git does not name the files that it found",
            ));
        }
        Ok(found)
    }

    /// Ask for the index of Git, and for the commit of the working copy of `jj`.
    fn tracked_now(
        &self,
        paths: &BTreeSet<String>,
        limits: &Limits<'_>,
    ) -> io::Result<BTreeSet<String>> {
        let mut found = Vec::new();
        if self.of_git.is_some() {
            let mut index = self.git.git(&self.top);
            index
                .args(["ls-files", "-z", "--"])
                .args(self.pathspecs(paths));
            found.extend(self.git.ask(index, limits)?);
        }
        if let Some((jj, _)) = &self.of_jj {
            let mut list = jj.jj(&self.top);
            list.args(["file", "list", "-r", "@", "-T", "path ++ \"\\0\""]);
            let wanted: Vec<_> = paths.iter().map(|path| self.pathname(path)).collect();
            let is_wanted = move |found: &[u8]| {
                let mut wanted = wanted.iter();
                wanted.any(|wanted| is_at_or_below(found, wanted))
            };
            found.extend(jj.ask_for(list, limits, is_wanted)?);
        }
        Ok(self.among(paths, &found))
    }
}

fn is_at_or_below(found: &[u8], wanted: &[u8]) -> bool {
    let Some((start, rest)) = found.split_at_checked(wanted.len()) else {
        return false;
    };
    let is_same = if IGNORES_CASE {
        start.eq_ignore_ascii_case(wanted)
    } else {
        start == wanted
    };
    is_same && rest.first().is_none_or(|next| *next == b'/')
}

impl Repository for WorkingCopy {
    fn tracked(&self, paths: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        // Not to be cancelled, because it is also the last look after the writes.
        let found = self.tracked_now(paths, &Limits::new(SEARCH, &|| false));
        found.map_err(|error| {
            let top = self.top.display();
            Error::Io(io::Error::other(format!(
                "the repository at {top} does not say which files it has: {error}"
            )))
        })
    }

    fn private_directory(&self) -> &Path {
        &self.private
    }

    fn command_to_untrack(&self) -> &'static str {
        if self.of_jj.is_some() {
            "jj file untrack"
        } else {
            "git rm --cached -r --"
        }
    }
}

#[cfg(test)]
mod tests;
