//! Builds the snapshot of a workspace from a capture, and uploads it: `.spack` before `.snap`.
//!
//! Nothing here holds the state of the daemon or keeps a program waiting. Whoever drops the
//! future of [`store_snapshot`] stops it. Its threads end soon after, and with them the last
//! copies of the keys that they have.

mod files;
mod tree;
mod uploads;

pub use uploads::UploadProgress;

use crate::{content::ContentStore, hydrate::PackletIndex};
use files::FileReader;
use space_core::{
    access::KnownAccess,
    crypto::{s3_keys, sign_snapshot_header, HybridSigningKeyPair, SpaceDomainKeys},
    limits::PACKLET_TARGET_BYTES,
    merkle::{encode_snapshot, SnapshotBundle},
    model::{Blake3Digest, IrohEndpointId, SliceKind, SpaceGrant, SpaceId, WorkspaceLease},
    packlet::{EncodedPacklet, PackletBuilder},
    ports::{ObjectStore, PutCondition},
    record_time::StoreTime,
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{Capture, FlushedFile, SpaceVfs};
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::{sync::mpsc, task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;
use tree::{walk, FileRead, FileToRead, TreeRules, WalkedTree};

/// What a snapshot is made with. It owns everything, so the attachment can change meanwhile.
#[derive(Clone)]
pub struct SnapshotJob<G> {
    /// Mounted virtual filesystem.
    pub vfs: Arc<SpaceVfs>,
    /// Backing object store.
    pub store: Arc<dyn ObjectStore>,
    /// Local packlet header index.
    pub packlet_index: Arc<PackletIndex>,
    /// Local peer content store.
    pub content: Arc<ContentStore>,
    /// Daemon ephemeral member signing keypair.
    pub signer: Arc<HybridSigningKeyPair>,
    /// Active writer grant.
    pub grant: SpaceGrant,
    /// Access record that the flush began with.
    pub access: KnownAccess,
    /// Derived Space domain subkeys.
    pub keys: Arc<SpaceDomainKeys>,
    /// Space cryptographic identity.
    pub space_id: SpaceId,
    /// Lease this host holds, which the flush is about to replace.
    pub held: WorkspaceLease,
    /// Monotonic snapshot sequence number within the epoch.
    pub seq: u64,
    /// Snapshot confirmed last, or `None` if there is none.
    pub parent_snapshot: Option<Blake3Digest>,
    /// Root of the tree in that snapshot, if a snapshot with the same tree is not needed.
    pub known_root: Option<Blake3Digest>,
    /// Local `iroh` endpoint ID.
    pub host_endpoint: IrohEndpointId,
    /// Active `.spaceignore` rules.
    pub ignore: SpaceIgnore,
    /// Carry set of the workspace: digests the snapshot may name without uploading them.
    pub carry: Arc<BTreeSet<Blake3Digest>>,
    /// Upload every file in full that has its content here, whatever the carry set has. For a
    /// workspace that another host has taken.
    pub uploads_all: bool,
    /// Kept by every thread that has keys, until it ends.
    pub guard: G,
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
    /// Root of the tree.
    pub root: Blake3Digest,
    /// Files that were read, and how a snapshot of the tree stores them.
    pub files: Vec<FlushedFile>,
    /// The new snapshot, or `None` if the tree is the one of [`SnapshotJob::known_root`].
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
    let Capture { view, pin, .. } = capture;
    // The rest of the tree is known, so the database can use its space again.
    drop(view);
    pin.narrow(walked.files.iter().map(|file| file.inode.ino).collect());
    space_nfs::crash_point();

    let builder = upload_outside(job, &walked, progress).await?;
    let (sender, packlets) = mpsc::channel(1);
    let reader = FileReader {
        vfs: Arc::clone(&job.vfs),
        workspace: job.held.workspace.clone(),
        keys: Arc::clone(&job.keys),
        pin,
        carry: (!job.uploads_all).then(|| Arc::clone(&job.carry)),
        uploaded: progress.chunks.iter().copied().chain(builder.1).collect(),
        builder: builder.0,
        packlets: sender,
    };
    let (walked, read) = read_files(job, reader, walked, packlets, progress).await?;
    let guard = job.guard.clone();
    let built = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        walked.build(&read).map(|tree| (tree, read))
    });
    let (tree, read) = joined(built).await?;
    let files = read.into_iter().map(|file| FlushedFile {
        ino: file.ino,
        content_ns: file.content_ns,
        payload: file.payload,
        manifest: file.manifest,
    });
    let (root, files) = (tree.root, files.collect());
    let snapshot = if job.known_root == Some(root) {
        None
    } else {
        Some(upload_snap(job, tree, progress).await?)
    };
    Ok(StoredTree {
        root,
        files,
        snapshot,
    })
}

/// Walk the captured tree on a thread of its own, which ends when this is dropped.
async fn walk_tree<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    capture: &Capture,
) -> Result<WalkedTree> {
    let stop = CancellationToken::new();
    let rules = TreeRules {
        ignore: job.ignore.clone(),
        carry: Arc::clone(&job.carry),
        reads_all: job.uploads_all,
        stop: stop.clone(),
    };
    let _stop = stop.drop_guard();
    let (view, workspace) = (capture.view.clone(), job.held.workspace.clone());
    let guard = job.guard.clone();
    let walked = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        walk(&view, &workspace, &rules)
    });
    joined(walked).await
}

/// Upload the chunks of remote files that the replaced snapshot does not hold. Returns the ones
/// that do not fill a packlet, and their digests.
async fn upload_outside<G>(
    job: &SnapshotJob<G>,
    walked: &WalkedTree,
    progress: &mut UploadProgress,
) -> Result<(PackletBuilder, Vec<Blake3Digest>)> {
    let (mut builder, mut waiting) = (PackletBuilder::new(), Vec::new());
    for (digest, path) in &walked.outside {
        if progress.chunks.contains(digest) {
            continue;
        }
        let bytes = read_outside_carry_set(job, digest, path).await?;
        let size = builder.approx_bytes().saturating_add(bytes.len());
        if !builder.is_empty() && size > PACKLET_TARGET_BYTES {
            let packlet = std::mem::take(&mut builder).finish(&job.keys)?;
            waiting.clear();
            let store = job.store.as_ref();
            progress.upload(store, &job.packlet_index, packlet).await?;
        }
        builder.push_chunk(*digest, bytes)?;
        waiting.push(*digest);
    }
    assert_eq!(waiting.is_empty(), builder.is_empty());
    Ok((builder, waiting))
}

/// Read a chunk that the replaced snapshot does not hold: from the local cache, else a peer or S3.
async fn read_outside_carry_set<G>(
    job: &SnapshotJob<G>,
    digest: &Blake3Digest,
    path: &str,
) -> Result<Vec<u8>> {
    let cause = match job.vfs.flights().read_for_flush(digest).await {
        Ok(Some(bytes)) => return Ok(Arc::unwrap_or_clone(bytes)),
        Ok(None) => "it is no longer stored".to_owned(),
        Err(err) => err.to_string(),
    };
    Err(SpaceError::FlushIncomplete {
        workspace: job.held.workspace.clone(),
        reason: format!("chunk {digest} of '{path}' cannot be read: {cause}"),
    })
}

/// Read every file that has to be read, and upload each packlet as soon as it is full.
async fn read_files<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    reader: FileReader,
    walked: WalkedTree,
    mut packlets: mpsc::Receiver<EncodedPacklet>,
    progress: &mut UploadProgress,
) -> Result<(WalkedTree, Vec<FileRead>)> {
    let guard = job.guard.clone();
    let reading = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let files: &[FileToRead] = &walked.files;
        reader.run(files).map(|read| (walked, read))
    });
    while let Some(packlet) = packlets.recv().await {
        let store = job.store.as_ref();
        progress.upload(store, &job.packlet_index, packlet).await?;
    }
    joined(reading).await
}

/// Sign, seal and upload the `.snap` of `tree`. Every packlet that it needs is stored.
async fn upload_snap<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    tree: tree::BuiltTree,
    progress: &UploadProgress,
) -> Result<UploadedSnapshot> {
    // The header is dated only now, after uploads that may have taken a long time.
    let after_held = job.held.updated_at.saturating_add(1);
    let time = StoreTime::sample(job.store.as_ref(), &job.access).await?;
    let created_at = time.date_record("snapshots/", Some(&job.grant), Some(after_held))?;
    let header = sign_snapshot_header(
        &job.signer,
        job.space_id,
        SliceKind::LeasedWorkspace,
        Some(job.held.workspace.clone()),
        job.held.epoch,
        job.seq,
        job.parent_snapshot,
        tree.root,
        created_at,
        job.host_endpoint,
        Some(job.grant.clone()),
    )?;
    let bundle = SnapshotBundle {
        header,
        directories: tree.directories,
        manifests: tree.manifests,
    };
    let (guard, keys) = (job.guard.clone(), Arc::clone(&job.keys));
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
    job.store.put(&key, bytes.clone(), any).await?;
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
