//! Finds held workspaces in which work cannot begin yet, because they are empty, and those whose
//! commits no other host sees, because they have a repository of their own.
//!
//! It reads the store and not the mount, so it neither waits for the kernel nor runs Git.

use super::{
    jj_setting::{resolve, Entry, Reader},
    repository::{files_at, find, SmallFiles},
};
use crate::attribute_files::AttributeFiles;
use space_core::{
    model::{CheckoutState, RepositoryContent, WorkspaceCheckout, WorkspaceName},
    shared::RefValue,
    Result,
};
use space_nfs::SpaceVfs;
use std::path::Path;

const GIT_DIR: &str = "repo/.git";
const JJ_REPO: &str = "repo/.jj/repo";
/// How the pointer of every worktree of the Space goes on, wherever the Space is mounted.
const WORKTREES: &str = "repo/.git/worktrees/";
const BRANCHES: &str = "refs/heads/";

/// What the repository of a Space has.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Content {
    pub(crate) repository: RepositoryContent,
    pub(crate) branch: Option<String>,
}

/// Reads one state of the store.
pub(crate) struct Looked<'a> {
    small: SmallFiles<'a>,
    reader: Reader<'a>,
    root: &'a Path,
}

impl Looked<'_> {
    /// Run `look` on the store of a Space that is mounted at `root`. Only for a thread that may
    /// wait.
    pub(crate) fn at<T>(
        vfs: &SpaceVfs,
        root: &Path,
        look: impl FnOnce(&Looked<'_>) -> Result<T>,
    ) -> Result<T> {
        let view = vfs.store().view()?;
        look(&Looked {
            small: SmallFiles { vfs, view: &view },
            reader: Reader::Store(vfs, vfs.store().view()?),
            root,
        })
    }

    /// What the repository has. `HEAD` can name a branch that has no commit yet, or was deleted.
    pub(crate) fn content(&self) -> Result<Content> {
        let loose = files_at(&self.small, &format!("{GIT_DIR}/refs"))?;
        let packed = self.file(&format!("{GIT_DIR}/packed-refs"))?;
        let packed = String::from_utf8_lossy(&packed);
        // The others are comments, and the commits of tag objects.
        let mut packed = packed.lines().filter_map(|line| {
            let (oid, name) = line.split_once(' ')?;
            (!oid.starts_with('#')).then_some(name)
        });
        let head = RefValue::from_file(&self.file(&format!("{GIT_DIR}/HEAD"))?);
        let branch = match head {
            Some(RefValue::Symbolic(name)) => {
                let is_there = loose.contains_key(&format!("{GIT_DIR}/{name}"))
                    || packed.clone().any(|packed| packed == name.as_str());
                let branch = name.as_str().strip_prefix(BRANCHES);
                branch.filter(|_| is_there).map(str::to_owned)
            }
            _ => None,
        };
        let is_lock = |path: &String| Path::new(path).extension().is_some_and(|it| it == "lock");
        let has_refs = !loose.keys().all(is_lock) || packed.next().is_some();
        assert!(has_refs || branch.is_none());
        let repository = if has_refs {
            RepositoryContent::Filled
        } else {
            RepositoryContent::Empty
        };
        Ok(Content { repository, branch })
    }

    /// `None` if there is nothing to say about the workspace.
    pub(crate) fn workspace(&self, workspace: &WorkspaceName) -> Result<Option<WorkspaceCheckout>> {
        let state = if self.is_empty(&format!("ws/{workspace}"))? {
            CheckoutState::Empty
        } else if self.has_own_repository(workspace)? {
            CheckoutState::OwnRepository
        } else {
            return Ok(None);
        };
        Ok(Some(WorkspaceCheckout {
            workspace: workspace.clone(),
            state,
        }))
    }

    /// The content of a file, or nothing if there is none.
    fn file(&self, path: &str) -> Result<Vec<u8>> {
        let inode = find(self.small.view, path)?;
        inode.map_or_else(|| Ok(Vec::new()), |inode| self.small.read(path, &inode))
    }

    /// Whether a directory has nothing that a user has put there.
    fn is_empty(&self, path: &str) -> Result<bool> {
        let SmallFiles { vfs, view } = self.small;
        let Some(dir) = find(view, path)? else {
            return Ok(true);
        };
        let entries = view.dirents(dir.ino)?;
        let attribute_files = AttributeFiles::new(vfs, view);
        for (name, ino) in entries {
            if !attribute_files.has(&name, &view.named_inode(ino)?)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn has_own_repository(&self, workspace: &WorkspaceName) -> Result<bool> {
        let top = format!("ws/{workspace}");
        let git = match self.reader.entry(&format!("{top}/.git"))? {
            Some(Entry::Dir | Entry::Large) => return Ok(true),
            Some(Entry::File(pointer)) => {
                let pointer = String::from_utf8_lossy(&pointer);
                let named = pointer.trim().strip_prefix("gitdir: ");
                // Git before 2.48 writes the path of the host that made the worktree.
                let at = named.and_then(|named| named.split_once(WORKTREES));
                if at.is_none_or(|(_, id)| id.is_empty() || id.contains('/')) {
                    return Ok(true);
                }
                true
            }
            None => false,
        };
        self.has_own_jj(&top, git)
    }

    /// Whether the `jj` repository of the workspace at `top` keeps its commits elsewhere. `git`
    /// says whether the workspace is a worktree of the Space.
    fn has_own_jj(&self, top: &str, git: bool) -> Result<bool> {
        let dir = format!("{top}/.jj");
        let repository = match self.reader.entry(&format!("{dir}/repo"))? {
            None => return Ok(false),
            Some(Entry::Dir) => format!("{dir}/repo"),
            Some(Entry::Large) => return Ok(true),
            Some(Entry::File(pointer)) => match resolve(self.root, &dir, &pointer) {
                Some(path) if path == JJ_REPO => return Ok(false),
                Some(path) => path,
                None => return Ok(true),
            },
        };
        let store = format!("{repository}/store");
        let Some(Entry::File(target)) = self.reader.entry(&format!("{store}/git_target"))? else {
            // Not finished, or not a repository that Kleya knows.
            return Ok(false);
        };
        let target = resolve(self.root, &store, &target);
        let is_of_space = match target.as_deref() {
            Some(GIT_DIR) => true,
            Some(target) => git && target == format!("{top}/.git"),
            None => false,
        };
        Ok(!is_of_space)
    }
}
