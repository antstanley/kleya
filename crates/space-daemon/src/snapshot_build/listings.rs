//! The objects that list the files of a snapshot: which of the last one stay, and which are new.
//!
//! All parts are stored before the snapshot that names them, and that before the lease names it.
//! Whoever stops in between leaves objects that nothing names.

use super::{joined, linked::WORKTREE, tree::BuiltTree, SnapshotJob, UploadProgress};
use super::{stopped, UploadedSnapshot};
use crate::{
    limits::SNAPSHOT_PARTS_AT_ONCE,
    packlets::{all_done, lock, Reader},
    snapshot_sync::{SnapshotSource, Trust, Wanted},
};
use space_core::{
    crypto::{s3_keys, sign_snapshot_header, SnapshotContent, SnapshotRoots},
    merkle::{encode_snapshot, SnapshotBundle},
    model::{Blake3Digest, InodePayload, SliceKind},
    ports::{ObjectStore, PutCondition},
    record_time::StoreTime,
    shared::{ContributionListing, ListingTree},
    snapshot_parts::{
        files_content, listed_tree, part_content, root_of, subtree, SnapshotTables, StoredSnapshot,
    },
    Result,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};
use tokio::time::Instant;
use tracing::debug;

/// What a snapshot has beside the files of the workspace.
#[derive(Default)]
pub(super) struct Linked {
    /// State of the worktree.
    worktree: Option<(Blake3Digest, SnapshotTables)>,
    contribution: ContributionListing,
}

impl Linked {
    /// Divide a tree that has the worktree in one directory and the contribution in the others.
    pub(super) fn of(tree: &BuiltTree) -> Result<Self> {
        let tables = (&tree.directories, &tree.manifests);
        let entries = tree.directories.get(&tree.root).into_iter().flatten();
        let worktree = entries.into_iter().find_map(|entry| match entry.payload {
            InodePayload::Dir { children_blake3 } if entry.name == WORKTREE => {
                Some(children_blake3)
            }
            _ => None,
        });
        let contribution = ContributionListing::read(tables, &tree.root)?;
        Ok(Self {
            worktree: worktree
                .map(|root| subtree(tables, [root]).map(|tables| (root, tables)))
                .transpose()?,
            contribution: contribution.without_dir(WORKTREE).without_times(),
        })
    }

    /// What a stored snapshot has. All of its parts were read.
    fn stored(stored: &StoredSnapshot) -> Result<Self> {
        let bundle = stored.whole()?;
        let tables = (&bundle.directories, &bundle.manifests);
        let worktree = bundle.header.worktree_tree;
        let worktree = worktree.map(|root| subtree(tables, [root]).map(|tables| (root, tables)));
        let contribution = bundle.header.linked_tree.as_ref();
        let contribution = contribution.map(|root| ContributionListing::read(tables, root));
        Ok(Self {
            worktree: worktree.transpose()?,
            contribution: contribution.transpose()?.unwrap_or_default(),
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.worktree.is_none() && self.contribution.is_empty()
    }

    /// Its chunks, with one path that needs each.
    pub(super) fn chunks(&self) -> Result<BTreeMap<Blake3Digest, String>> {
        let mut chunks = self.contribution.chunks();
        if let Some((root, tables)) = &self.worktree {
            let tables = (&tables.directories, &tables.manifests);
            let worktree = ContributionListing::read(tables, root)?;
            chunks.extend(worktree.chunks());
        }
        Ok(chunks)
    }

    /// Roots of the snapshot that has this beside the files below `root_tree`.
    pub(super) fn roots(&self, root_tree: Blake3Digest) -> Result<SnapshotRoots> {
        Ok(SnapshotRoots {
            root_tree,
            linked_tree: root_of(&self.contribution)?,
            worktree_tree: self.worktree.as_ref().map(|(root, _)| *root),
        })
    }
}

/// Read the snapshot that the lease names, or `None` if that is empty.
pub(super) async fn read_previous<G>(
    job: &SnapshotJob<G>,
    wanted: Wanted,
) -> Result<Option<StoredSnapshot>> {
    let Some(digest) = job.linked.previous else {
        return Ok(None);
    };
    let source = SnapshotSource::new(&job.content, job.files.store.as_ref());
    let trust = Trust::Known(&job.files.keys, digest);
    let top = source.read_top(&trust).await?;
    source.read_parts(&trust, top, wanted).await.map(Some)
}

/// What the snapshot that the lease names has beside the files, or `None` if that is empty.
pub(super) async fn previous_linked<G>(job: &SnapshotJob<G>) -> Result<Option<Linked>> {
    let stored = read_previous(job, Wanted::All).await?;
    stored.as_ref().map(Linked::stored).transpose()
}

/// Parts of the snapshot that the lease names, which the next one can name as well.
#[derive(Default)]
struct Known {
    contribution: BTreeMap<Blake3Digest, ContributionListing>,
    /// The list of the files, if they are the same.
    files_part: Option<Blake3Digest>,
}

impl Known {
    /// Only the parts of that snapshot are used, as with its chunks: a garbage collection keeps
    /// them until the next one takes its place, and whatever is stored after it has begun. What
    /// another host may have replaced already is stored again.
    async fn read<G>(job: &SnapshotJob<G>, roots: &SnapshotRoots) -> Self {
        if job.files.uploads_all || !job.reuses_parts {
            return Self::default();
        }
        let read = async {
            let Some(stored) = read_previous(job, Wanted::Contribution).await? else {
                return Ok(Self::default());
            };
            let header = &stored.top.header;
            let parts = header.parts.iter();
            let parts = parts.map(|digest| Ok((*digest, stored.read_part(digest)?)));
            let same = (roots.root_tree, roots.worktree_tree);
            let has_same_files = (header.root_tree, header.worktree_tree) == same;
            Ok(Self {
                contribution: parts.collect::<Result<_>>()?,
                files_part: header.files_part.filter(|_| has_same_files),
            })
        };
        read.await.unwrap_or_else(|error: space_core::SpaceError| {
            // Then all of them are stored again.
            debug!(%error, "the parts of the last snapshot cannot be used");
            Self::default()
        })
    }
}

/// Listings that have to be stored.
struct Plan {
    /// The files of the workspace, unless they are the same as before.
    files: Option<SnapshotTables>,
    new: Vec<ListingTree>,
    kept: BTreeSet<Blake3Digest>,
    listed: Option<ListingTree>,
    /// Digests of all chunks that the snapshot needs.
    chunks: BTreeSet<Blake3Digest>,
}

impl Plan {
    fn make(tree: &BuiltTree, linked: &Linked, known: &Known) -> Result<Self> {
        let mut files = SnapshotTables {
            directories: tree.directories.clone(),
            manifests: tree.manifests.clone(),
        };
        if let Some((_, worktree)) = &linked.worktree {
            files.directories.extend(worktree.directories.clone());
            files.manifests.extend(worktree.manifests.clone());
        }
        let mut chunks = files.chunk_digests();
        chunks.extend(linked.contribution.chunks().into_keys());
        let divided = linked.contribution.divide(&known.contribution)?;
        let new = divided.new.iter().map(ContributionListing::tree);
        Ok(Self {
            files: known.files_part.is_none().then_some(files),
            new: new.collect::<Result<_>>()?,
            kept: divided.kept,
            listed: listed_tree(&divided.listed)?,
            chunks,
        })
    }
}

/// An object that is sealed and not stored yet.
struct Sealed {
    digest: Blake3Digest,
    bytes: Vec<u8>,
}

/// Sign and seal a listing.
async fn seal<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    content: SnapshotContent,
    tables: SnapshotTables,
    created_at: u64,
) -> Result<Sealed> {
    let is_part = content.is_part;
    let header = sign_snapshot_header(
        &job.signer,
        job.space_id,
        SliceKind::LeasedWorkspace,
        Some(job.held.workspace.clone()),
        job.held.epoch,
        job.seq,
        job.parent_snapshot.filter(|_| !is_part),
        content,
        created_at,
        job.host_endpoint,
        Some(job.grant.clone()),
    )?;
    let bundle = SnapshotBundle {
        header,
        directories: tables.directories,
        manifests: tables.manifests,
    };
    let (guard, keys) = (job.files.guard.clone(), Arc::clone(&job.files.keys));
    let encoded = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        encode_snapshot(&keys, &bundle)
    });
    let bytes = joined(encoded).await?;
    let digest = Blake3Digest::hash(&bytes);
    Ok(Sealed { digest, bytes })
}

/// When a listing is made that is stored now.
async fn now<G>(job: &SnapshotJob<G>) -> Result<u64> {
    let after_held = job.held.updated_at.saturating_add(1);
    let time = StoreTime::sample(job.files.store.as_ref(), &job.access).await?;
    time.date_record("snapshots/", Some(&job.grant), Some(after_held))
}

/// Store `objects`, some at the same time.
async fn put_all(store: &dyn ObjectStore, objects: &[Sealed]) -> Result<()> {
    let open = Mutex::new(objects.iter());
    let store_all = || async {
        loop {
            let Some(object) = lock(&open).next() else {
                return Ok(());
            };
            let key = s3_keys::snapshot(&object.digest);
            let (bytes, any) = (object.bytes.clone(), PutCondition::Unconditional);
            store.put(&key, bytes, any).await?;
            space_nfs::crash_point();
        }
    };
    let writers = 0..objects.len().min(SNAPSHOT_PARTS_AT_ONCE);
    let writers = writers.map(|_| -> Reader<'_> { Box::pin(store_all()) });
    all_done(writers.collect()).await
}

/// Sign, seal and store the listings of `tree` and `linked`, and last the snapshot that names
/// them. Every packlet that it needs is stored.
///
/// Fails with `PayloadTooLarge` before anything is stored if a listing is too large.
pub(super) async fn upload_listings<G: Clone + Send + 'static>(
    job: &SnapshotJob<G>,
    tree: &Arc<BuiltTree>,
    linked: &Arc<Linked>,
    roots: SnapshotRoots,
    progress: &UploadProgress,
) -> Result<UploadedSnapshot> {
    let known = Known::read(job, &roots).await;
    let known_files = known.files_part;
    let (guard, of) = (
        job.files.guard.clone(),
        (Arc::clone(tree), Arc::clone(linked)),
    );
    let planned = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        Plan::make(&of.0, &of.1, &known)
    });
    let plan = joined(planned).await?;
    let (mut names, mut parts) = (plan.kept, Vec::new());
    let mut files_part = known_files;
    if plan.files.is_some() || !plan.new.is_empty() {
        let created_at = now(job).await?;
        for tree in plan.new {
            let part = seal(job, part_content(&tree), tree.into(), created_at).await?;
            names.insert(part.digest);
            parts.push(part);
        }
        if let Some(files) = plan.files {
            let part = seal(job, files_content(roots), files, created_at).await?;
            files_part = Some(part.digest);
            parts.push(part);
        }
    }
    let content = SnapshotContent {
        roots,
        listed_tree: plan.listed.as_ref().map(|tree| tree.root),
        files_part: Some(files_part.ok_or_else(stopped)?),
        parts: names.into_iter().collect(),
        is_part: false,
    };
    let named = content.parts.clone();
    let began = Instant::now();
    let store = job.files.store.as_ref();
    put_all(store, &parts).await?;
    // The header is dated only now, after uploads that may have taken a long time.
    let created_at = now(job).await?;
    let listed = plan.listed.map_or_else(SnapshotTables::default, Into::into);
    let top = seal(job, content, listed, created_at).await?;
    put_all(store, std::slice::from_ref(&top)).await?;
    let snap_upload = began.elapsed();

    let digest = top.digest;
    parts.push(top);
    let mut objects = progress.objects.clone();
    objects.extend(parts.iter().map(|it| s3_keys::snapshot(&it.digest)));
    let order: Vec<_> = [digest]
        .into_iter()
        .chain(named)
        .chain(files_part)
        .collect();
    let parts = parts.into_iter().map(|it| (it.digest, it.bytes));
    let workspace = &job.held.workspace;
    job.content
        .keep_snapshot(workspace, &order, parts.collect());
    Ok(UploadedSnapshot {
        digest,
        chunks: plan.chunks,
        objects,
        snap_upload,
    })
}
