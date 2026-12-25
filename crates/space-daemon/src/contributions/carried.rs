//! What the last holder of a workspace contributed, on a host that publishes in the shared slices.
//!
//! Such a host does not make it its own, because it would then publish it as shared. It repeats it
//! in its snapshots of the workspace, so that the next holder can go on with it.

use super::{bases_name, tools::RepoTools};
use space_core::{
    merkle::SnapshotBundle,
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload, WorkspaceName},
    shared::{
        classify_repo_path, contributed_branches, read_refs, Branches, Oid, RepoPath,
        LINKED_ARTIFACTS, LINKED_REPO,
    },
    Result,
};
use space_nfs::EncryptedLocalStore;
use std::collections::{BTreeMap, BTreeSet};

/// Name in the local store of the mark of a workspace whose snapshots repeat a contribution.
#[must_use]
pub fn carried_name(workspace: &WorkspaceName) -> String {
    format!("carried/{workspace}")
}

/// Whether the snapshots of `workspace` repeat a contribution.
pub fn is_carried(store: &EncryptedLocalStore, workspace: &WorkspaceName) -> Result<bool> {
    let mark = store.get_meta(&carried_name(workspace))?;
    Ok(mark.is_some_and(|mark| !mark.is_empty()))
}

/// The branches that the last confirmed snapshot of `workspace` contributes, and the marks with
/// which `jj` keeps commits that it repeats.
pub fn last_refs(
    store: &EncryptedLocalStore,
    workspace: &WorkspaceName,
) -> Result<(Branches, Branches)> {
    let stored = store.get_meta(&bases_name(workspace))?;
    let found = contributed_branches(&read_refs(stored.as_deref(), [])?);
    Ok((found.branches, found.kept))
}

/// The files of a contribution.
#[derive(Debug, Default)]
pub struct Carried {
    /// By their path in the linked tree. The list of branches is not among them.
    pub files: BTreeMap<String, InodeEntry>,
    /// Chunks of those that have more than one.
    pub manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

impl Carried {
    /// Read them from a snapshot.
    pub fn read(bundle: &SnapshotBundle) -> Result<Self> {
        let mut carried = Self::default();
        let root = bundle.header.linked_tree.as_ref();
        let entries = root.and_then(|root| bundle.directories.get(root));
        for entry in entries.into_iter().flatten() {
            let InodePayload::Dir { children_blake3 } = &entry.payload else {
                continue;
            };
            let is_repo = entry.name == LINKED_REPO;
            if !is_repo && entry.name != LINKED_ARTIFACTS {
                continue;
            }
            for (path, file) in bundle.files_below(children_blake3)? {
                if is_repo && !is_carried_file(&path) {
                    continue;
                }
                if let InodePayload::Chunked { manifest_blake3 } = &file.payload {
                    let manifest = bundle.manifests.get(manifest_blake3).cloned();
                    carried
                        .manifests
                        .extend(manifest.map(|manifest| (*manifest_blake3, manifest)));
                }
                carried
                    .files
                    .insert(format!("{}/{path}", entry.name), file.clone());
            }
        }
        Ok(carried)
    }

    /// Whether it has operations of `jj`.
    #[must_use]
    pub fn has_operations(&self) -> bool {
        let repo = format!("{LINKED_REPO}/");
        self.files.keys().any(|path| {
            let in_repo = path.strip_prefix(&repo).map(classify_repo_path);
            matches!(in_repo, Some(RepoPath::JjOperationHead(_)))
        })
    }

    /// Whether the next holder of the workspace needs any of it, if it has these branches.
    #[must_use]
    pub fn is_needed(&self, branches: &Branches) -> bool {
        let artifacts = format!("{LINKED_ARTIFACTS}/");
        let mut files = self.files.keys();
        !branches.is_empty()
            || files.any(|path| path.starts_with(&artifacts))
            || self.has_operations()
    }
}

fn is_carried_file(path: &str) -> bool {
    matches!(
        classify_repo_path(path),
        RepoPath::GitObject(_)
            | RepoPath::GitPack { .. }
            | RepoPath::JjObject
            | RepoPath::JjTableHead(_)
            | RepoPath::JjOperationHead(_)
    )
}

/// The `branches` whose commits none of the `shared` ones contains. Without `tools`, or if Git
/// cannot tell, that is all of them.
pub async fn not_contained(
    branches: Branches,
    shared: &BTreeSet<Oid>,
    tools: Option<&RepoTools>,
) -> Branches {
    let mut left = Branches::new();
    for (name, oid) in branches {
        let is_contained = match tools {
            Some(tools) if !shared.is_empty() => tools.is_contained(&oid, shared).await,
            _ => Ok(false),
        };
        if !is_contained.unwrap_or(false) {
            left.insert(name, oid);
        }
    }
    left
}
