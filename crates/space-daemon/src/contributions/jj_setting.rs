//! Keeps `git.abandon-unreachable-commits = false` in the `jj` repositories of the workspaces that
//! this host holds.
//!
//! Without it, `jj` hides the commits of a Git ref that is gone and removes their files. In a Space
//! refs go for reasons that `jj` cannot know: another host has deleted them, or they never came to
//! this one.
//!
//! `jj` keeps the settings of a repository in the configuration directory of the user and finds
//! them by the file `config-id` in the repository. So they are made on each host, with `jj` itself.

use super::{
    repository::{find, SmallFiles},
    tools::{RepoTools, Unreachable, UserConfig},
};
use crate::limits::{JJ_POINTER_BYTES_MAX, JJ_SETTING_RETRY, JJ_SETTING_TIMEOUT};
use space_core::{model::WorkspaceName, Result, SpaceError};
use space_nfs::{proto::FType3, storage::StoreView, SpaceVfs};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Component, Path},
    sync::Arc,
};
use tokio::time::Instant;
use tracing::{info, warn};

/// Where the files of the Space are read.
pub(crate) enum Files {
    /// In the store behind a mount, so that nothing here waits for the kernel.
    Store(Arc<SpaceVfs>),
    /// On the disk of a local copy.
    Disk,
}

/// What this daemon has done about the repositories since it was started.
#[derive(Default)]
pub(crate) struct JjSettings {
    known: BTreeMap<String, Known>,
    /// Whether the last look found that `jj` hides no commits in any of the workspaces, nor in the
    /// repository of the Space.
    keeps_commits: bool,
}

/// How the last look at a repository ended.
struct Known {
    /// Its `config-id` afterwards. Another one stands for other settings.
    id: Option<Vec<u8>>,
    /// Why the setting may be missing.
    problem: Option<String>,
    /// Whether the user has chosen the other value.
    hides_commits: bool,
    /// When to look again although the ID is the same.
    again_at: Option<Instant>,
}

/// A `jj` repository, by its path in the Space.
#[derive(Debug, PartialEq, Eq)]
struct JjRepository {
    path: String,
    config_id: Option<Vec<u8>>,
    /// A file with settings that a `jj` before 0.37 has left in the repository or the workspace.
    /// The next `jj` moves it to the configuration directory that it uses.
    old_settings: Option<String>,
}

/// The repository of the Space.
const SHARED: &str = "repo/.jj/repo";
/// A file that `jj` writes into it. The directory itself is in every Space.
const SHARED_STORE: &str = "repo/.jj/repo/store/type";

/// What is at a path.
pub(super) enum Entry {
    Dir,
    File(Vec<u8>),
    /// A file that is too large to be one that `jj` finds a repository or settings by.
    Large,
}

/// Reads entries. It follows no symbolic links, which can lead out of the Space.
pub(super) enum Reader<'a> {
    Store(&'a SpaceVfs, StoreView),
    Disk(&'a Path),
}

impl Reader<'_> {
    pub(super) fn entry(&self, path: &str) -> Result<Option<Entry>> {
        match self {
            Self::Store(vfs, view) => {
                let Some(inode) = find(view, path)? else {
                    return Ok(None);
                };
                Ok(match inode.ftype {
                    FType3::Dir => Some(Entry::Dir),
                    FType3::Reg if !is_pointer(inode.size) => Some(Entry::Large),
                    FType3::Reg => {
                        let small = SmallFiles { vfs, view };
                        Some(Entry::File(small.read(path, &inode)?))
                    }
                    FType3::Lnk => None,
                })
            }
            Self::Disk(root) => entry_on_disk(root, path),
        }
    }

    /// The file `settings` in the directory `dir`, if `jj` has not moved it yet. It gives the
    /// directory the file `id` when it does.
    fn old_settings(&self, dir: &str, settings: &str, id: &str) -> Result<Option<String>> {
        let path = format!("{dir}/{settings}");
        let is_file = matches!(self.entry(&path)?, Some(Entry::File(_) | Entry::Large));
        let is_old = is_file && self.entry(&format!("{dir}/{id}"))?.is_none();
        Ok(is_old.then_some(path))
    }
}

/// Whether a file of `bytes` can be one that `jj` has written. Another host may have put a large
/// one there, and flushes wait for what is read here.
const fn is_pointer(bytes: u64) -> bool {
    bytes <= JJ_POINTER_BYTES_MAX
}

fn entry_on_disk(root: &Path, path: &str) -> Result<Option<Entry>> {
    let mut at = root.to_path_buf();
    let mut found = fs::symlink_metadata(&at)?;
    for name in path.split('/') {
        if !found.is_dir() {
            return Ok(None);
        }
        at.push(name);
        found = match fs::symlink_metadata(&at) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            found => found?,
        };
    }
    if found.is_dir() {
        return Ok(Some(Entry::Dir));
    }
    if !found.is_file() {
        return Ok(None);
    }
    if !is_pointer(found.len()) {
        return Ok(Some(Entry::Large));
    }
    Ok(Some(Entry::File(fs::read(&at)?)))
}

/// The path in the Space at `root` that `pointer` names, seen from the directory `from` there.
/// `None` if it leads out of the Space.
pub(super) fn resolve(root: &Path, from: &str, pointer: &[u8]) -> Option<String> {
    let pointer = Path::new(std::str::from_utf8(pointer).ok()?);
    let (mut names, pointer): (Vec<&str>, &Path) = if pointer.is_absolute() {
        // An older `jj` writes such ones.
        (Vec::new(), pointer.strip_prefix(root).ok()?)
    } else {
        (from.split('/').collect(), pointer)
    };
    for part in pointer.components() {
        match part {
            Component::Normal(name) => names.push(name.to_str()?),
            Component::ParentDir => drop(names.pop()?),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!names.is_empty()).then(|| names.join("/"))
}

/// The `jj` repository that `workspace` uses, if it is one in the Space at `root`.
fn repository_of(
    reader: &Reader<'_>,
    root: &Path,
    workspace: &WorkspaceName,
) -> Result<Option<JjRepository>> {
    let dir = format!("ws/{workspace}/.jj");
    let own = format!("{dir}/repo");
    let path = match reader.entry(&own)? {
        None | Some(Entry::Large) => return Ok(None),
        Some(Entry::Dir) => own,
        Some(Entry::File(pointer)) => {
            let Some(path) = resolve(root, &dir, &pointer) else {
                return Ok(None);
            };
            if !matches!(reader.entry(&path)?, Some(Entry::Dir)) {
                return Ok(None);
            }
            path
        }
    };
    let config_id = match reader.entry(&format!("{path}/config-id"))? {
        Some(Entry::File(id)) => Some(id),
        Some(Entry::Dir | Entry::Large) | None => None,
    };
    let of_repository = reader.old_settings(&path, "config.toml", "config-id")?;
    let old_settings = match of_repository {
        None => reader.old_settings(&dir, "workspace-config.toml", "workspace-config-id")?,
        found => found,
    };
    Ok(Some(JjRepository {
        path,
        config_id,
        old_settings,
    }))
}

/// Why a `jj` that has not the configuration directory of the user must not open `workspace`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unasked {
    /// It has another repository than the one of the Space, or none.
    Elsewhere(String),
    /// Such a `jj` would take settings away from the user. That ends when the managed setting can
    /// be made.
    OldSettings(String),
}

/// Whether such a `jj` may be asked about the repository of the Space at `root` through
/// `workspace`, and why not. Reads the files as programs do.
pub(super) async fn may_ask(
    root: &Path,
    workspace: &WorkspaceName,
) -> Result<std::result::Result<(), Unasked>> {
    let found = Files::Disk.repository(root, workspace).await?;
    let found = found.filter(|found| found.path == SHARED);
    let Some(found) = found else {
        let reason = format!("ws/{workspace} does not use the jj repository of the Space");
        return Ok(Err(Unasked::Elsewhere(reason)));
    };
    Ok(found.old_settings.map_or(Ok(()), |path| {
        Err(Unasked::OldSettings(format!(
            "the settings in {path} cannot be moved to your configuration directory yet"
        )))
    }))
}

impl Files {
    /// Look on a thread that may wait for the disk.
    async fn repository(
        &self,
        root: &Path,
        workspace: &WorkspaceName,
    ) -> Result<Option<JjRepository>> {
        let workspace = workspace.clone();
        let look = move |reader: &Reader<'_>, root: &Path| repository_of(reader, root, &workspace);
        self.read(root, look).await
    }

    /// What says that the Space has a repository of `jj`.
    async fn shared_store(&self, root: &Path) -> Result<Option<Entry>> {
        self.read(root, |reader, _| reader.entry(SHARED_STORE))
            .await
    }

    async fn read<T: Send + 'static>(
        &self,
        root: &Path,
        look: impl FnOnce(&Reader<'_>, &Path) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let vfs = match self {
            Self::Store(vfs) => Some(Arc::clone(vfs)),
            Self::Disk => None,
        };
        let root = root.to_path_buf();
        let looked = tokio::task::spawn_blocking(move || {
            let reader = match &vfs {
                Some(vfs) => Reader::Store(vfs, vfs.store().view()?),
                None => Reader::Disk(&root),
            };
            look(&reader, &root)
        });
        looked.await.map_err(io::Error::other)?
    }
}

/// Whether `jj` may hide commits in the repository of the Space because none of the workspaces that
/// were looked at uses it. Its setting is only known through one of them, and a workspace that is
/// attached later can be built on refs that would be gone by then.
fn is_unknown(seen: &BTreeSet<String>, store: Option<&Entry>) -> bool {
    matches!(store, Some(Entry::File(_))) && !seen.contains(SHARED)
}

impl JjSettings {
    /// Ask about each repository again at the next look, also if its setting was there: the user
    /// may have deleted it with other files of the configuration directory.
    pub(crate) fn try_again(&mut self) {
        self.known.clear();
    }

    /// Whether refs can go without `jj` hiding their commits. It is not known before the first
    /// look has ended.
    pub(crate) const fn keeps_commits(&self) -> bool {
        self.keeps_commits
    }

    fn is_done(&self, repository: &JjRepository) -> bool {
        self.known.get(&repository.path).is_some_and(|known| {
            let is_settled = match known.again_at {
                Some(again) => Instant::now() < again,
                None => repository.old_settings.is_none(),
            };
            known.id == repository.config_id && is_settled
        })
    }

    /// Make the setting in each repository that `workspaces` use and that this has not seen yet.
    /// Returns why it may be missing somewhere. Without `jj`, that is only said if `names_missing`.
    pub(crate) async fn keep(
        &mut self,
        (tools, files): (&RepoTools, &Files),
        user: &UserConfig,
        workspaces: &BTreeSet<WorkspaceName>,
        names_missing: bool,
    ) -> Option<String> {
        let tools = tools.clone().until(Instant::now() + JJ_SETTING_TIMEOUT);
        let (mut seen, mut first) = (BTreeSet::new(), None);
        // If this is cut short, nobody knows.
        self.keeps_commits = false;
        let mut keeps_commits = true;
        for workspace in workspaces {
            let kept = self.keep_in(&tools, files, user, workspace).await;
            let problem = match kept {
                Ok(Some(path)) => {
                    let known = self.known.get(&path);
                    keeps_commits &= known.is_some_and(|known| !known.hides_commits);
                    let problem = known.and_then(|known| known.problem.clone());
                    seen.insert(path);
                    problem
                }
                Ok(None) => None,
                Err(error) => Some(error.to_string()),
            };
            keeps_commits &= problem.is_none();
            let is_said = |problem: &String| names_missing || problem != NOT_INSTALLED;
            if let Some(problem) = problem.filter(is_said) {
                let place = format!("ws/{workspace}");
                first.get_or_insert(format!("jj may hide commits in {place}: {problem}"));
            }
        }
        self.known.retain(|path, _| seen.contains(path));
        let store = files.shared_store(tools.mountpoint()).await;
        let is_known = store.is_ok_and(|store| !is_unknown(&seen, store.as_ref()));
        self.keeps_commits = keeps_commits && is_known;
        first
    }

    /// Do so for `workspace`. Returns the path of its repository.
    async fn keep_in(
        &mut self,
        tools: &RepoTools,
        files: &Files,
        user: &UserConfig,
        workspace: &WorkspaceName,
    ) -> Result<Option<String>> {
        let root = tools.mountpoint();
        let Some(repository) = files.repository(root, workspace).await? else {
            return Ok(None);
        };
        if self.is_done(&repository) {
            return Ok(Some(repository.path));
        }
        let (hides_commits, problem) = match tools.keep_unreachable(workspace, user).await {
            Ok(Ok(value)) => (value == Unreachable::Hidden, None),
            Ok(Err(reason)) => (true, Some(reason)),
            Err(SpaceError::Io(error)) => (true, Some(error.to_string())),
            Err(error) => (true, Some(error.to_string())),
        };
        // `jj` has given it an ID if it had none.
        let after = files.repository(root, workspace).await?;
        let (id, old_settings) = after.map_or((None, None), |it| (it.config_id, it.old_settings));
        let path = repository.path;
        match &problem {
            None if hides_commits => {
                info!(%path, "jj hides the commits of refs that are gone, as the user has set it");
            }
            None => info!(%path, "jj keeps the commits of refs that are gone"),
            Some(reason) if self.problem_at(&path) != Some(reason) => {
                warn!(%path, %reason, "jj may hide the commits of refs that are gone");
            }
            Some(_) => {}
        }
        let is_known = problem.is_none() && id.is_some() && old_settings.is_none();
        let again_at = (!is_known).then(|| Instant::now() + JJ_SETTING_RETRY);
        let known = Known {
            id,
            problem,
            hides_commits,
            again_at,
        };
        self.known.insert(path.clone(), known);
        Ok(Some(path))
    }

    fn problem_at(&self, path: &str) -> Option<&String> {
        self.known.get(path)?.problem.as_ref()
    }
}

/// What is said if there is no `jj`.
pub(super) const NOT_INSTALLED: &str = "jj is not installed";

#[cfg(test)]
mod tests;
