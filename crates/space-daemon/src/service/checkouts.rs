//! The answer to `checkouts`.

use super::SpaceDaemon;
use crate::contributions::checkouts::{Content, Looked};
use space_core::{
    model::{RepositoryContent, SpaceIpcResponse, WorkspaceName},
    Result, SpaceError,
};
use std::{io, sync::Arc};

impl SpaceDaemon {
    /// Say in which held workspaces work cannot begin yet, or stays unseen by other hosts.
    pub(super) async fn handle_checkouts(&self) -> Result<SpaceIpcResponse> {
        let (vfs, root, vcs, held, has_read) = {
            let attached = self.lock_attached().await?;
            let root = attached
                .mounted_at()
                .ok_or_else(|| SpaceError::Validation {
                    reason: "the Space is not mounted on this host".into(),
                })?;
            let held: Vec<WorkspaceName> = attached.leases.keys().cloned().collect();
            let published = self.shared_reports().published;
            let has_read = published.last_applied_at.is_some();
            let vfs = Arc::clone(&attached.vfs);
            (vfs, root, attached.default_vcs, held, has_read)
        };
        // Whoever takes the keys away waits until the store is no longer read.
        let (keys, _) = self.flushes.keys().await;
        let mountpoint = root.display().to_string();
        let looked = tokio::task::spawn_blocking(move || {
            Looked::at(&vfs, &root, |looked| {
                let states = held.iter().map(|workspace| looked.workspace(workspace));
                let states: Result<Vec<_>> = states.collect();
                Ok((looked.content()?, states?))
            })
        });
        let (content, workspaces) = looked.await.map_err(io::Error::other)??;
        drop(keys);
        let Content { repository, branch } = content;
        // A branch that is there already counts, also if the bucket cannot be reached.
        let repository = if has_read || branch.is_some() {
            repository
        } else {
            RepositoryContent::Unread
        };
        Ok(SpaceIpcResponse::Checkouts {
            mountpoint,
            vcs,
            repository,
            branch,
            workspaces: workspaces.into_iter().flatten().collect(),
        })
    }
}
