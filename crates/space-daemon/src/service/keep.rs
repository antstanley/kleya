//! Content of files that stay on this host while the bucket is about to delete it.
//!
//! The carry set of a held workspace names the chunks that the bucket keeps for this host. Each
//! file whose content is only in the bucket needs its chunks in one of these sets. So before a
//! chunk leaves the last set that has it, its content is stored with the files that go on here.

use super::{state::AttachedSpace, SpaceDaemon};
use crate::packlets::is_damage;
use space_core::{
    model::{Blake3Digest, WorkspaceName},
    Result, SpaceError,
};
use space_nfs::RemoteFile;
use std::collections::BTreeSet;
use tracing::warn;

/// Why chunks leave the carry set of a workspace.
#[derive(Debug, Clone, Copy)]
pub(super) enum Leaving<'a> {
    /// The next snapshot has these chunks only.
    Snapshot(&'a BTreeSet<Blake3Digest>),
    /// This host gives up the workspace, and whatever is in its tree.
    Workspace,
}

/// The workspace whose tree has `name`, if any has.
fn workspace_of(name: &str) -> Option<WorkspaceName> {
    let mut parts = name.split('/');
    let workspace = parts.nth(1).filter(|_| name.starts_with("ws/"));
    workspace.and_then(|workspace| WorkspaceName::new(workspace).ok())
}

/// Whether `err` says that the content itself is of no use.
///
/// If a packlet has a key that is not known, or the index has no room for it, the content may be
/// in there.
const fn is_unusable(err: &SpaceError) -> bool {
    let may_be_elsewhere = matches!(
        err,
        SpaceError::UnknownKeyId { .. } | SpaceError::PayloadTooLarge { .. }
    );
    is_damage(err) && !may_be_elsewhere
}

impl AttachedSpace {
    /// Whether this host goes on with a file of this name. The tree of a workspace that it does
    /// not hold is only shown, and is replaced when that is attached.
    fn goes_on_with(&self, name: &str, given_up: Option<&WorkspaceName>) -> bool {
        match name.split_once('/') {
            Some(("ws", _)) => workspace_of(name)
                .is_some_and(|of| Some(&of) != given_up && self.leases.contains_key(&of)),
            Some(_) => true,
            None => false,
        }
    }

    fn files_to_keep(
        &self,
        workspace: &WorkspaceName,
        leaving: Leaving<'_>,
    ) -> Result<Vec<RemoteFile>> {
        let Some(active) = self.leases.get(workspace) else {
            return Ok(Vec::new());
        };
        let (named, given_up) = match leaving {
            Leaving::Snapshot(named) => (Some(named), None),
            Leaving::Workspace => (None, Some(workspace)),
        };
        let others = self.leases.iter().filter(|(name, _)| *name != workspace);
        let still_named: Vec<&BTreeSet<Blake3Digest>> =
            others.map(|(_, other)| &other.carry).chain(named).collect();
        let mut chunks = active.carry.clone();
        chunks.retain(|chunk| !still_named.iter().any(|named| named.contains(chunk)));
        let mut files = self.vfs.remote_files_with(&chunks)?;
        files.retain(|file| {
            let mut paths = file.names.iter();
            paths.any(|path| self.goes_on_with(path, given_up))
        });
        Ok(files)
    }
}

impl SpaceDaemon {
    /// Store the content of each file that would lose it. Comes before the change of the carry
    /// set that this is about.
    ///
    /// Content that is already gone, or damaged, holds nothing up. If that cannot be told, because
    /// the bucket or a packlet in it cannot be read, this fails, and what comes after it has to
    /// wait.
    pub(super) async fn keep_content(
        &self,
        attached: &AttachedSpace,
        workspace: &WorkspaceName,
        leaving: Leaving<'_>,
    ) -> Result<()> {
        for file in attached.files_to_keep(workspace, leaving)? {
            let name = file.names.first().map_or("", String::as_str);
            match attached.vfs.store_content(file.ino).await {
                Ok(true) => {}
                Ok(false) => warn!(
                    file = name,
                    "the content of a file is stored nowhere any more"
                ),
                Err(err) if is_unusable(&err) => {
                    warn!(file = name, error = %err, "the content of a file cannot be used");
                }
                Err(err) => {
                    warn!(file = name, error = %err, "the content of a file could not be kept");
                    return Err(err);
                }
            }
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
}
