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
    tools::{RepoTools, UserConfig},
};
use crate::limits::{JJ_POINTER_BYTES_MAX, JJ_SETTING_RETRY, JJ_SETTING_TIMEOUT};
use space_core::{model::WorkspaceName, Result, SpaceError};
use space_nfs::{proto::FType3, storage::StoreView, SpaceVfs};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Component, Path, PathBuf},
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
pub(crate) struct JjSettings(BTreeMap<String, Known>);

/// How the last look at a repository ended.
struct Known {
    /// Its `config-id` afterwards. Another one stands for other settings.
    id: Option<Vec<u8>>,
    /// Why the setting may be missing.
    problem: Option<String>,
    /// When to look again although the ID is the same.
    again_at: Option<Instant>,
}

/// A `jj` repository, by its path in the Space.
#[derive(Debug, PartialEq, Eq)]
struct JjRepository {
    path: String,
    config_id: Option<Vec<u8>>,
}

/// What is at a path.
enum Entry {
    Dir,
    File(Vec<u8>),
}

/// Reads entries. It follows no symbolic links, which can lead out of the Space.
enum Reader<'a> {
    Store(&'a SpaceVfs, StoreView),
    Disk(&'a Path),
}

impl Reader<'_> {
    fn entry(&self, path: &str) -> Result<Option<Entry>> {
        match self {
            Self::Store(vfs, view) => {
                let Some(inode) = find(view, path)? else {
                    return Ok(None);
                };
                Ok(match inode.ftype {
                    FType3::Dir => Some(Entry::Dir),
                    FType3::Reg if !is_pointer(inode.size) => None,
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
    if !found.is_file() || !is_pointer(found.len()) {
        return Ok(None);
    }
    Ok(Some(Entry::File(fs::read(&at)?)))
}

/// The path in the Space at `root` that `pointer` names, seen from the directory `from` there.
/// `None` if it leads out of the Space.
fn resolve(root: &Path, from: &str, pointer: &[u8]) -> Option<String> {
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
        None => return Ok(None),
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
        Some(Entry::Dir) | None => None,
    };
    Ok(Some(JjRepository { path, config_id }))
}

impl Files {
    /// Look on a thread that may wait for the disk.
    async fn repository(
        &self,
        root: &Path,
        workspace: &WorkspaceName,
    ) -> Result<Option<JjRepository>> {
        let vfs = match self {
            Self::Store(vfs) => Some(Arc::clone(vfs)),
            Self::Disk => None,
        };
        let (root, workspace): (PathBuf, _) = (root.to_path_buf(), workspace.clone());
        let looked = tokio::task::spawn_blocking(move || {
            let reader = match &vfs {
                Some(vfs) => Reader::Store(vfs, vfs.store().view()?),
                None => Reader::Disk(&root),
            };
            repository_of(&reader, &root, &workspace)
        });
        looked.await.map_err(io::Error::other)?
    }
}

impl JjSettings {
    /// Try again what has failed, at the next look.
    pub(crate) fn try_again(&mut self) {
        self.0.retain(|_, known| known.again_at.is_none());
    }

    fn is_done(&self, repository: &JjRepository) -> bool {
        self.0.get(&repository.path).is_some_and(|known| {
            let waits = known.again_at.is_none_or(|again| Instant::now() < again);
            known.id == repository.config_id && waits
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
        for workspace in workspaces {
            let kept = self.keep_in(&tools, files, user, workspace).await;
            let problem = match kept {
                Ok(Some(path)) => {
                    let known = self.0.get(&path);
                    let problem = known.and_then(|known| known.problem.clone());
                    seen.insert(path);
                    problem
                }
                Ok(None) => None,
                Err(error) => Some(error.to_string()),
            };
            let is_said = |problem: &String| names_missing || problem != NOT_INSTALLED;
            if let Some(problem) = problem.filter(is_said) {
                let place = format!("ws/{workspace}");
                first.get_or_insert(format!("jj may hide commits in {place}: {problem}"));
            }
        }
        self.0.retain(|path, _| seen.contains(path));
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
        let problem = match tools.keep_unreachable(workspace, user).await {
            Ok(Ok(())) => None,
            Ok(Err(reason)) => Some(reason),
            Err(error) => Some(match error {
                SpaceError::Io(error) => error.to_string(),
                error => error.to_string(),
            }),
        };
        // `jj` has given it an ID if it had none.
        let after = files.repository(root, workspace).await?;
        let id = after.and_then(|after| after.config_id);
        let path = repository.path;
        match &problem {
            None => info!(%path, "jj keeps the commits of refs that are gone"),
            Some(reason) if self.problem_at(&path) != Some(reason) => {
                warn!(%path, %reason, "jj may hide the commits of refs that are gone");
            }
            Some(_) => {}
        }
        let is_known = problem.is_none() && id.is_some();
        let again_at = (!is_known).then(|| Instant::now() + JJ_SETTING_RETRY);
        let known = Known {
            id,
            problem,
            again_at,
        };
        self.0.insert(path.clone(), known);
        Ok(Some(path))
    }

    fn problem_at(&self, path: &str) -> Option<&String> {
        self.0.get(path)?.problem.as_ref()
    }
}

/// What is said if there is no `jj`.
pub(super) const NOT_INSTALLED: &str = "jj is not installed";

#[cfg(test)]
mod tests;
