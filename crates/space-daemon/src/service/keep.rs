//! Content of files that stay on this host while the bucket is about to delete it.
//!
//! The carry set of a held workspace names the chunks that the bucket keeps for this host. Each
//! file whose content is only in the bucket needs its chunks in one of these sets. So before a
//! chunk leaves the last set that has it, its content is stored with the files that go on here.

use super::state::AttachedSpace;
use crate::packlets::is_unusable;
use space_core::{
    model::{Blake3Digest, WorkspaceName},
    Result, SpaceError,
};
use space_nfs::{Kept, RemoteFile, SpaceVfs};
use std::{collections::BTreeSet, io, sync::Arc};
use tracing::warn;

/// Keeps the content of files before chunks leave the carry set of a workspace. It needs nothing
/// else of the attachment, so other requests go on meanwhile.
pub(super) struct Keeper {
    vfs: Arc<SpaceVfs>,
    workspace: WorkspaceName,
    /// Workspaces that this host goes on with.
    held: BTreeSet<WorkspaceName>,
}

/// The workspace whose tree has `name`, if any has.
fn workspace_of(name: &str) -> Option<WorkspaceName> {
    let mut parts = name.split('/');
    let workspace = parts.nth(1).filter(|_| name.starts_with("ws/"));
    workspace.and_then(|workspace| WorkspaceName::new(workspace).ok())
}

/// What a flush of `workspace` ends with because the content of the file `name` is not kept. A
/// missing key stays recognisable, as the flush is repeated with the keys that are then current.
fn not_kept(workspace: &WorkspaceName, name: &str, cause: &SpaceError) -> SpaceError {
    match cause {
        SpaceError::UnknownKeyId { key_id } => SpaceError::UnknownKeyId { key_id: *key_id },
        _ => SpaceError::FlushIncomplete {
            workspace: workspace.clone(),
            reason: format!("the content of '{name}' could not be kept: {cause}"),
        },
    }
}

impl AttachedSpace {
    pub(super) fn keeper(&self, workspace: &WorkspaceName) -> Keeper {
        Keeper {
            vfs: Arc::clone(&self.vfs),
            workspace: workspace.clone(),
            held: self.leases.keys().cloned().collect(),
        }
    }
}

impl Keeper {
    /// Whether this host goes on with a file of this name. The tree of a workspace that it does
    /// not hold is only shown, and is replaced when that is attached.
    fn goes_on_with(&self, name: &str) -> bool {
        match name.split_once('/') {
            Some(("ws", _)) => workspace_of(name).is_some_and(|of| self.held.contains(&of)),
            Some(_) => true,
            None => false,
        }
    }

    async fn files_to_keep(&self, leaving: BTreeSet<Blake3Digest>) -> Result<Vec<RemoteFile>> {
        if leaving.is_empty() {
            return Ok(Vec::new());
        }
        let vfs = Arc::clone(&self.vfs);
        let found = tokio::task::spawn_blocking(move || vfs.remote_files_with(&leaving));
        let mut files = found.await.map_err(io::Error::other)??;
        files.retain(|file| file.names.iter().any(|path| self.goes_on_with(path)));
        Ok(files)
    }

    /// Like [`Keeper::keep`], when this host gives up the workspace and whatever is in its tree.
    pub(super) async fn keep_elsewhere(mut self, leaving: BTreeSet<Blake3Digest>) -> Result<()> {
        self.held.remove(&self.workspace);
        self.keep(leaving).await
    }

    /// Store the content of each file that would lose it, because it needs one of the chunks that
    /// are `leaving` the carry sets. Comes before the change in the bucket that this is about.
    ///
    /// Content that is already gone, or damaged, holds nothing up. If that cannot be told, because
    /// the bucket or a packlet in it cannot be read, this fails, and what comes after it has to
    /// wait.
    pub(super) async fn keep(&self, leaving: BTreeSet<Blake3Digest>) -> Result<()> {
        for file in self.files_to_keep(leaving).await? {
            let name = file.names.first().map_or("", String::as_str);
            let cause = match self.vfs.store_content(file.ino).await {
                Ok(Kept::Here) => continue,
                Ok(Kept::Nowhere) => {
                    warn!(
                        file = name,
                        "the content of a file is stored nowhere any more"
                    );
                    continue;
                }
                Ok(Kept::Unreadable(err)) => err,
                Err(err) => Arc::new(err),
            };
            if is_unusable(&cause) {
                warn!(file = name, error = %cause, "the content of a file cannot be used");
                continue;
            }
            warn!(file = name, error = %cause, "the content of a file could not be kept");
            return Err(not_kept(&self.workspace, name, &cause));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_wrong_with_the_content_makes_it_unusable() {
        let reason = String::new;
        let key_id = space_core::model::KeyId::from_bytes([1; 16]);
        for (err, expected) in [
            (SpaceError::Validation { reason: reason() }, true),
            (SpaceError::Crypto { reason: reason() }, true),
            (SpaceError::UnknownKeyId { key_id }, false),
            (
                SpaceError::PayloadTooLarge {
                    kind: "packlet index",
                    bytes: 2,
                    max: 1,
                },
                false,
            ),
            (SpaceError::Io(std::io::Error::other("cut")), false),
        ] {
            assert_eq!(is_unusable(&err), expected, "{err}");
        }
    }

    #[test]
    fn only_names_below_ws_belong_to_a_workspace() {
        let dev = WorkspaceName::new("dev").ok();
        assert_eq!(workspace_of("ws/dev/a/b"), dev);
        assert_eq!(workspace_of("ws/dev"), dev);
        for name in ["", "ws", "shared/dev/a", "repo/.git/worktrees/dev/HEAD"] {
            assert_eq!(workspace_of(name), None, "{name}");
        }
        assert_eq!(workspace_of("ws/.quarantine/dev@epoch-1/a"), None);
    }

    #[test]
    fn a_flush_that_lacks_a_key_stays_recognisable_and_others_name_the_file() {
        let workspace = WorkspaceName::new("main").unwrap();
        let name = "ws/main/target/a";
        let key_id = space_core::model::KeyId::FIRST;
        let unknown = not_kept(&workspace, name, &SpaceError::UnknownKeyId { key_id });
        assert!(matches!(unknown, SpaceError::UnknownKeyId { key_id: id } if id == key_id));
        let io = SpaceError::Io(std::io::Error::other("no answer"));
        let failed = not_kept(&workspace, name, &io);
        assert!(
            matches!(&failed, SpaceError::FlushIncomplete { workspace: of, .. } if *of == workspace)
        );
        let message = failed.to_string();
        assert!(
            message.contains(name) && message.contains("no answer"),
            "{message}"
        );
    }
}
