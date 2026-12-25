//! Builds the snapshot of a workspace from a capture, and uploads it: `.spack` before `.snap`.
//!
//! Nothing here holds the state of the daemon or keeps a program waiting. Whoever drops the
//! future of [`store_snapshot`] stops it. Its threads end soon after, and with them the last
//! copies of the keys that they have.

mod files;
mod linked;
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
use space_core::{
    access::KnownAccess,
    crypto::{s3_keys, sign_snapshot_header, HybridSigningKeyPair, SnapshotRoots},
    merkle::{decode_snapshot, encode_snapshot, SnapshotBundle},
    model::{
        Blake3Digest, InodePayload, IrohEndpointId, SliceKind, SpaceGrant, SpaceId, WorkspaceLease,
    },
    ports::PutCondition,
    record_time::StoreTime,
    shared::Branches,
    Result, SpaceError,
};
use space_nfs::{storage::ExtentPin, Capture, FlushedFile};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use store::{store_tree, upload_outside};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use tree::{walk, BuiltTree, FileToRead, WalkedTree};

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
    /// How to find what the workspace contributes from the shared areas.
    pub linked: LinkedJob,
    /// Local `iroh` endpoint ID.
    pub host_endpoint: IrohEndpointId,
}

/// What a snapshot needs to find its linked tree.
#[derive(Clone)]
pub struct LinkedJob {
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
    /// There is none.
    Nowhere,
}

/// What a snapshot contributes.
#[derive(Debug, Clone, Default)]
pub struct Contribution {
    /// The branches that it has, and the marks of `jj` that it repeats. The former are only those
    /// of the last holder unless it is `with_areas`.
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
    /// Keys of the packlets and of the `.snap` that this flush uploaded.
    pub objects: Vec<String>,
    /// How long the upload of the `.snap` took.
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

/// Upload what the bucket lacks of the tree in `capture`, first the packlets and then the `.snap`.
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
    let (mut linked, mut contributed) = match store_linked(job, found, &pin, progress).await {
        Ok((linked, read, contributed)) => {
            files.extend(read);
            (linked, Ok(contributed))
        }
        Err(error) => (older_linked(job, progress).await?, Err(error.to_string())),
    };
    drop(pin);
    let roots = |linked: Option<&BuiltTree>| SnapshotRoots {
        root_tree: tree.root,
        linked_tree: linked.map(|linked| linked.root),
    };
    loop {
        let roots = roots(linked.as_ref());
        let snapshot = if job.known_roots == Some(roots) {
            None
        } else {
            match upload_snap(job, &tree, linked.as_ref(), progress).await {
                Err(error @ SpaceError::PayloadTooLarge { .. }) if linked.is_some() && is_own => {
                    // Without the contribution, the files of the workspace may still fit.
                    let is_newest = contributed.is_ok();
                    contributed = contributed.and(Err(error.to_string()));
                    linked = None;
                    if is_newest {
                        linked = older_linked(job, progress).await?;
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

/// A stored linked tree, its files, and what it contributes.
type StoredLinked = (Option<BuiltTree>, Vec<FlushedFile>, Contribution);

async fn store_linked<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    found: Result<linked::Found>,
    pin: &Arc<ExtentPin>,
    progress: &mut UploadProgress,
) -> Result<StoredLinked> {
    let linked::Found { tree, contributed } = found?;
    let Some(walked) = tree else {
        return Ok((None, Vec::new(), contributed));
    };
    let (tree, files) = store_tree(&job.files, walked, pin, progress).await?;
    Ok((Some(tree), files, contributed))
}

/// The linked tree of a snapshot that cannot have the newest one.
///
/// The files of the workspace do not wait for a contribution of this host. So if the previous one
/// is no longer there either, there is none until the next snapshot. If it only cannot be reached,
/// the snapshot has to wait: it would replace the last one that has the branches.
async fn older_linked<G>(
    job: &SnapshotJob<G>,
    progress: &mut UploadProgress,
) -> Result<Option<BuiltTree>> {
    if job.linked.source == LinkedSource::Nowhere {
        return Ok(None);
    }
    match find_previous(job, progress).await {
        Err(error) if job.linked.source == LinkedSource::Host && is_lost(&error) => {
            warn!(workspace = %job.held.workspace, %error, "the snapshot has no contribution");
            Ok(None)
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

/// Read the snapshot that the lease names.
async fn fetch_previous<G>(job: &SnapshotJob<G>) -> Result<Option<SnapshotBundle>> {
    let Some(digest) = job.linked.previous else {
        return Ok(None);
    };
    let key = s3_keys::snapshot(&digest);
    let stored = job.files.store.get(&key).await?;
    let stored = stored.ok_or_else(|| SpaceError::NotFound { key })?;
    let actual = Blake3Digest::hash(&stored.bytes);
    if actual != digest {
        return Err(SpaceError::IntegrityMismatch {
            expected: digest.to_hex(),
            actual: actual.to_hex(),
        });
    }
    decode_snapshot(&job.files.keys, &stored.bytes).map(Some)
}

/// Read the linked tree of the snapshot that the lease names, and store what the bucket would lose
/// of it.
async fn find_previous<G>(
    job: &SnapshotJob<G>,
    progress: &mut UploadProgress,
) -> Result<Option<BuiltTree>> {
    let Some(bundle) = fetch_previous(job).await? else {
        return Ok(None);
    };
    let Some(root) = bundle.header.linked_tree else {
        return Ok(None);
    };
    let tree = linked_part(&bundle, root)?;
    let is_outside =
        |digest: &Blake3Digest| job.files.uploads_all || !job.files.carry.contains(digest);
    let chunks = tree
        .chunks
        .into_iter()
        .filter(|(digest, _)| is_outside(digest));
    let (builder, _) = upload_outside(&job.files, &chunks.collect(), progress).await?;
    if !builder.is_empty() {
        let packlet = builder.finish(&job.files.keys)?;
        let store = job.files.store.as_ref();
        progress
            .upload(store, &job.files.packlet_index, packlet)
            .await?;
    }
    Ok(Some(tree.built))
}

struct LinkedPart {
    built: BuiltTree,
    /// Its chunks, with one path that needs each.
    chunks: BTreeMap<Blake3Digest, String>,
}

/// The directories and manifests below `root`.
fn linked_part(bundle: &SnapshotBundle, root: Blake3Digest) -> Result<LinkedPart> {
    let missing = |digest: &Blake3Digest| SpaceError::Validation {
        reason: format!("snapshot missing {digest}"),
    };
    let mut built = BuiltTree {
        root,
        directories: BTreeMap::new(),
        manifests: BTreeMap::new(),
    };
    let (mut chunks, mut open) = (BTreeMap::new(), vec![root]);
    while let Some(digest) = open.pop() {
        if built.directories.contains_key(&digest) {
            continue;
        }
        let entries = bundle.directories.get(&digest);
        let entries = entries.ok_or_else(|| missing(&digest))?.clone();
        for entry in &entries {
            match &entry.payload {
                InodePayload::Dir { children_blake3 } => open.push(*children_blake3),
                InodePayload::SingleChunk { blake3 } => {
                    chunks.insert(*blake3, entry.name.clone());
                }
                InodePayload::Chunked { manifest_blake3 } => {
                    let manifest = bundle.manifests.get(manifest_blake3);
                    let manifest = manifest.ok_or_else(|| missing(manifest_blake3))?;
                    let parts = manifest.iter();
                    chunks.extend(parts.map(|chunk| (chunk.blake3, entry.name.clone())));
                    built.manifests.insert(*manifest_blake3, manifest.clone());
                }
                InodePayload::Inline { .. } | InodePayload::Symlink { .. } => {}
            }
        }
        built.directories.insert(digest, entries);
    }
    assert!(built.directories.contains_key(&root));
    Ok(LinkedPart { built, chunks })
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

/// Sign, seal and upload the `.snap` of `tree` and `linked`. Every packlet that it needs is
/// stored.
async fn upload_snap<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    tree: &BuiltTree,
    linked: Option<&BuiltTree>,
    progress: &UploadProgress,
) -> Result<UploadedSnapshot> {
    let roots = SnapshotRoots {
        root_tree: tree.root,
        linked_tree: linked.map(|linked| linked.root),
    };
    let (mut directories, mut manifests) = (tree.directories.clone(), tree.manifests.clone());
    if let Some(linked) = linked.cloned() {
        directories.extend(linked.directories);
        manifests.extend(linked.manifests);
    }
    // The header is dated only now, after uploads that may have taken a long time.
    let after_held = job.held.updated_at.saturating_add(1);
    let time = StoreTime::sample(job.files.store.as_ref(), &job.access).await?;
    let created_at = time.date_record("snapshots/", Some(&job.grant), Some(after_held))?;
    let header = sign_snapshot_header(
        &job.signer,
        job.space_id,
        SliceKind::LeasedWorkspace,
        Some(job.held.workspace.clone()),
        job.held.epoch,
        job.seq,
        job.parent_snapshot,
        roots,
        created_at,
        job.host_endpoint,
        Some(job.grant.clone()),
    )?;
    let bundle = SnapshotBundle {
        header,
        directories,
        manifests,
    };
    let (guard, keys) = (job.files.guard.clone(), Arc::clone(&job.files.keys));
    let encoded = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let chunks = bundle.chunk_digests();
        encode_snapshot(&keys, &bundle).map(|bytes| (bytes, chunks))
    });
    let (bytes, chunks) = joined(encoded).await?;
    let digest = Blake3Digest::hash(&bytes);
    let key = s3_keys::snapshot(&digest);
    let any = PutCondition::Unconditional;
    let began = Instant::now();
    job.files.store.put(&key, bytes.clone(), any).await?;
    let snap_upload = began.elapsed();
    space_nfs::crash_point();
    job.content.publish_snapshot(&job.held.workspace, bytes);
    let mut objects = progress.objects.clone();
    objects.push(key);
    Ok(UploadedSnapshot {
        digest,
        chunks,
        objects,
        snap_upload,
    })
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
