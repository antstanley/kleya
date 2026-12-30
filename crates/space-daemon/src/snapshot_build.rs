//! Builds the snapshot of a workspace from a capture, and uploads it: `.spack` before `.snap`.
//!
//! Nothing here holds the state of the daemon or keeps a program waiting. Whoever drops the
//! future of [`store_snapshot`] stops it. Its threads end soon after, and with them the last
//! copies of the keys that they have.

mod files;
mod linked;
mod listings;
mod store;
mod tree;
mod uploads;

pub(crate) use linked::limited_by_area;
pub use store::{store_chunks, store_files, FileContent, StoredFiles, Subject, Uploader};
pub use uploads::UploadProgress;

use crate::{
    content::ContentStore,
    contributions::{reader::RepoReader, tools::RepoTools},
};
use kleya_ipc::ProgramPlace;
use listings::{previous_linked, upload_listings, Linked};
use space_core::{
    access::KnownAccess,
    crypto::{HybridSigningKeyPair, SnapshotRoots},
    model::{Blake3Digest, IrohEndpointId, SpaceGrant, SpaceId, WorkspaceLease},
    shared::Branches,
    Result, SpaceError,
};
use space_nfs::{beside_tasks, storage::ExtentPin, Capture, FlushedFile};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use store::store_tree;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use tree::{walk, FileToRead, WalkedTree};

/// What a snapshot is made with. It owns everything, so the attachment can change meanwhile.
#[derive(Clone)]
pub struct SnapshotJob<G> {
    /// Stores the content of its files.
    pub files: Uploader<G>,
    /// Local peer content store.
    pub content: Arc<ContentStore>,
    /// Daemon ephemeral member signing keypair.
    pub signer: Arc<HybridSigningKeyPair>,
    /// Active writer grant.
    pub grant: SpaceGrant,
    /// Access record that the flush began with.
    pub access: KnownAccess,
    /// Space cryptographic identity.
    pub space_id: SpaceId,
    /// Lease this host holds, which the flush is about to replace.
    pub held: WorkspaceLease,
    /// Monotonic snapshot sequence number within the epoch.
    pub seq: u64,
    /// Snapshot confirmed last, or `None` if there is none.
    pub parent_snapshot: Option<Blake3Digest>,
    /// Roots of the trees in that snapshot, if a snapshot with the same trees is not needed.
    pub known_roots: Option<SnapshotRoots>,
    /// Whether the new snapshot may name parts of the one that the lease names.
    pub reuses_parts: bool,
    /// How to find what the workspace contributes from the shared areas.
    pub linked: LinkedJob,
    /// Local `iroh` endpoint ID.
    pub host_endpoint: IrohEndpointId,
}

/// What a snapshot needs to find its linked tree.
#[derive(Clone)]
pub struct LinkedJob {
    /// Decides which `git` counts, also if there are no `tools`.
    pub place: ProgramPlace,
    /// Git and `jj`, or `None` while the Space is not mounted.
    pub tools: Option<RepoTools>,
    /// What they have said before.
    pub reader: Arc<RepoReader>,
    /// Whether the workspace carries the branches, the operations of `jj` and the artifacts of
    /// this host.
    pub with_areas: bool,
    /// Whether it repeats what its last holder contributed, because this host publishes its own
    /// work in the shared slices, or did so until just now.
    pub carries: bool,
    /// Where the linked tree comes from.
    pub source: LinkedSource,
    /// The snapshot that the lease names, unless that is empty.
    pub previous: Option<Blake3Digest>,
}

/// Where a snapshot has its linked tree from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkedSource {
    /// `repo/` and `artifacts/` of this host, or the previous snapshot if they cannot be read.
    Host,
    /// The previous snapshot, because its contribution is not taken over yet. There is no snapshot
    /// without it.
    Previous,
    /// The previous one is not taken over and not repeated either, and the snapshot says so.
    Nowhere,
}

/// What a snapshot contributes.
#[derive(Debug, Clone, Default)]
pub struct Contribution {
    /// The branches, tags and remote-tracking refs that it has, and the marks of `jj` that it
    /// repeats. The former are only those of the last holder unless it is `with_areas`.
    pub branches: Branches,
    /// Names of what stays on this host.
    pub left_out: BTreeSet<String>,
    /// Whether it still repeats what the last holder contributed.
    pub carries: bool,
}

/// Snapshot whose objects have been uploaded but that no record names yet.
pub struct UploadedSnapshot {
    /// `BLAKE3` digest of the `.snap` object.
    pub digest: Blake3Digest,
    /// Digests of all chunks that it names.
    pub chunks: BTreeSet<Blake3Digest>,
    /// Keys of the packlets, of the parts and of the snapshot that this flush uploaded.
    pub objects: Vec<String>,
    /// How long the upload of the parts and of the snapshot took.
    pub snap_upload: Duration,
}

/// What has become of a capture.
pub struct StoredTree {
    /// Roots of the trees.
    pub roots: SnapshotRoots,
    /// What it contributes, or why the snapshot has an older contribution or none.
    pub contributed: std::result::Result<Contribution, String>,
    /// Files that were read, and how a snapshot of the tree stores them.
    pub files: Vec<FlushedFile>,
    /// The new snapshot, or `None` if the trees are those of [`SnapshotJob::known_roots`].
    pub snapshot: Option<UploadedSnapshot>,
}

/// Why the work of a flush that nobody waits for has ended.
fn stopped() -> SpaceError {
    SpaceError::Io(std::io::Error::other("the flush was stopped"))
}

/// Wait for a thread of the flush.
async fn joined<T>(task: JoinHandle<Result<T>>) -> Result<T> {
    let ended = task.await;
    ended.map_err(|err| SpaceError::Io(std::io::Error::other(err)))?
}

/// Upload what the bucket lacks of the tree in `capture`: first the packlets, then the parts of
/// the snapshot, and the snapshot itself last.
///
/// Fails with `FlushIncomplete` if a file has a chunk outside the carry set that cannot be read.
/// What is uploaded until then is in `progress`. The result is ready for the final
/// `WorkspaceLease` `If-Match` update.
pub async fn store_snapshot<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    capture: Capture,
    progress: &mut UploadProgress,
) -> Result<StoredTree> {
    let walked = walk_tree(job, &capture).await?;
    let is_own = job.linked.source == LinkedSource::Host;
    let found = if is_own {
        linked::find_linked(job, &job.linked, &capture).await
    } else {
        Err(SpaceError::Conflict {
            reason: "the contribution of the last holder is not taken over yet".into(),
        })
    };
    let Capture { view, pin, .. } = capture;
    // The rest of the tree is known, so the database can use its space again.
    drop(view);
    let linked_tree = found.as_ref().ok().and_then(|found| found.tree.as_ref());
    let files = linked_tree.into_iter().chain([&walked]);
    let files = files.flat_map(|tree| tree.files.iter().filter_map(FileToRead::ino));
    pin.narrow(files.collect());
    let pin = Arc::new(pin);
    space_nfs::crash_point();

    let (tree, mut files) = store_tree(&job.files, walked, &pin, progress).await?;
    let (linked, mut contributed) = match store_linked(job, found, &pin, progress).await {
        Ok((linked, read, contributed)) => {
            files.extend(read);
            (linked, Ok(contributed))
        }
        Err(error) => (older_linked(job, progress).await?, Err(error.to_string())),
    };
    drop(pin);
    let (tree, mut linked) = (Arc::new(tree), Arc::new(linked));
    loop {
        let roots = beside_tasks(|| linked.roots(tree.root))?;
        let snapshot = if job.known_roots == Some(roots) {
            None
        } else {
            match upload_listings(job, &tree, &linked, roots, progress).await {
                Err(error @ SpaceError::PayloadTooLarge { .. }) if !linked.is_empty() && is_own => {
                    // Without the contribution, the files of the workspace may still fit.
                    let is_newest = contributed.is_ok();
                    contributed = contributed.and(Err(error.to_string()));
                    linked = Arc::new(Linked::lost());
                    if is_newest {
                        linked = Arc::new(older_linked(job, progress).await?);
                    }
                    continue;
                }
                uploaded => Some(uploaded?),
            }
        };
        if let (Err(error), true) = (&contributed, is_own) {
            warn!(workspace = %job.held.workspace, %error, "the contribution is not the newest");
        }
        return Ok(StoredTree {
            roots,
            contributed,
            files,
            snapshot,
        });
    }
}

/// What a snapshot has beside the files of the workspace, which files were read for that, and what
/// it contributes.
type StoredLinked = (Linked, Vec<FlushedFile>, Contribution);

async fn store_linked<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    found: Result<linked::Found>,
    pin: &Arc<ExtentPin>,
    progress: &mut UploadProgress,
) -> Result<StoredLinked> {
    let linked::Found { tree, contributed } = found?;
    let Some(walked) = tree else {
        return Ok((Linked::default(), Vec::new(), contributed));
    };
    let (tree, files) = store_tree(&job.files, walked, pin, progress).await?;
    Ok((beside_tasks(|| Linked::of(&tree))?, files, contributed))
}

/// The linked tree of a snapshot that cannot have the newest one.
///
/// The files of the workspace do not wait for a contribution of this host. So if the previous one
/// is no longer there either, the snapshot says that it lacks one. If it only cannot be reached,
/// the snapshot has to wait: it would replace the last one that has the branches.
async fn older_linked<G>(job: &SnapshotJob<G>, progress: &mut UploadProgress) -> Result<Linked> {
    if job.linked.source == LinkedSource::Nowhere {
        return Ok(Linked::lost());
    }
    match find_previous(job, progress).await {
        Err(error) if job.linked.source == LinkedSource::Host && is_lost(&error) => {
            warn!(workspace = %job.held.workspace, %error, "the snapshot lacks its contribution");
            Ok(Linked::lost())
        }
        found => found,
    }
}

/// Whether what could not be read will not be there later either.
const fn is_lost(error: &SpaceError) -> bool {
    matches!(
        error,
        SpaceError::NotFound { .. }
            | SpaceError::IntegrityMismatch { .. }
            | SpaceError::Validation { .. }
            | SpaceError::Serialization { .. }
            | SpaceError::Compression { .. }
            | SpaceError::Crypto { .. }
            | SpaceError::PayloadTooLarge { .. }
    )
}

/// Read what the snapshot that the lease names has beside the files, and store what the bucket
/// would lose of it.
async fn find_previous<G>(job: &SnapshotJob<G>, progress: &mut UploadProgress) -> Result<Linked> {
    let Some(linked) = previous_linked(job).await? else {
        return Ok(Linked::default());
    };
    let mut chunks = linked.chunks()?;
    chunks.retain(|digest, _| job.files.uploads_all || !job.files.carry.contains(digest));
    store_chunks(&job.files, &chunks, progress).await?;
    Ok(linked)
}

/// Walk the captured tree on a thread of its own, which ends when this is dropped.
async fn walk_tree<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    capture: &Capture,
) -> Result<WalkedTree> {
    let stop = CancellationToken::new();
    let rules = job.files.rules(stop.clone());
    let _stop = stop.drop_guard();
    let (view, workspace) = (capture.view.clone(), job.held.workspace.clone());
    let guard = job.files.guard.clone();
    let walked = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        walk(&view, &workspace, &rules)
    });
    joined(walked).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_that_cannot_be_reached_is_not_lost() {
        let unreachable = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(!is_lost(&SpaceError::Io(unreachable)));
        assert!(is_lost(&SpaceError::NotFound {
            key: "snapshots/a".into()
        }));
        let damaged = SpaceError::IntegrityMismatch {
            expected: "a".into(),
            actual: "b".into(),
        };
        assert!(is_lost(&damaged));
    }
}
