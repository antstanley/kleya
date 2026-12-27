//! Reads the content of files and stores it in packlets, for snapshots of every kind.

use super::{
    files::FileReader,
    joined,
    tree::{BuiltTree, FileRead, FileToRead, TreeRules, Walk, WalkedTree},
    uploads::UploadProgress,
};
use crate::hydrate::PackletIndex;
use space_core::{
    crypto::SpaceDomainKeys,
    limits::PACKLET_TARGET_BYTES,
    model::{Blake3Digest, ChunkRef, InodeEntry, SharedSlice, WorkspaceName},
    packlet::{EncodedPacklet, PackletBuilder},
    ports::ObjectStore,
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{
    storage::{ExtentPin, StoreView, StoredInode},
    FlushedFile, SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// What a snapshot is of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    /// A workspace.
    Workspace(WorkspaceName),
    /// A slice that all hosts share.
    Slice(SharedSlice),
}

impl Subject {
    /// Error for a snapshot that cannot be completed.
    #[must_use]
    pub fn incomplete(&self, reason: String) -> SpaceError {
        match self {
            Self::Workspace(workspace) => SpaceError::FlushIncomplete {
                workspace: workspace.clone(),
                reason,
            },
            Self::Slice(slice) => SpaceError::PublicationIncomplete {
                slice: *slice,
                reason,
            },
        }
    }
}

/// What the content of files is stored with. It owns everything, as [`super::SnapshotJob`] does.
#[derive(Clone)]
pub struct Uploader<G> {
    /// Mounted virtual filesystem.
    pub vfs: Arc<SpaceVfs>,
    /// Backing object store.
    pub store: Arc<dyn ObjectStore>,
    /// Local packlet header index.
    pub packlet_index: Arc<PackletIndex>,
    /// Derived Space domain subkeys.
    pub keys: Arc<SpaceDomainKeys>,
    /// Active `.spaceignore` rules.
    pub ignore: SpaceIgnore,
    /// Carry set: digests the snapshot may name without uploading them.
    pub carry: Arc<BTreeSet<Blake3Digest>>,
    /// Upload every file in full that has its content here, whatever the carry set has. For a
    /// workspace that another host has taken.
    pub uploads_all: bool,
    /// What the snapshot is of.
    pub subject: Subject,
    /// Kept by every thread that has keys, until it ends.
    pub guard: G,
}

/// Name of an entry until its place is known.
const PLACEHOLDER: &str = "file";

/// Where the content of a file is.
#[derive(Debug)]
pub enum FileContent {
    /// In the capture.
    Captured(Box<StoredInode>),
    /// Here.
    Made(Vec<u8>),
}

/// How a snapshot stores files that are given one by one.
#[derive(Debug, Default)]
pub struct StoredFiles {
    /// An entry for each file, by the path that it was given with. Only its name is not set.
    pub entries: BTreeMap<String, InodeEntry>,
    /// Chunks of those that have more than one.
    pub manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
    /// Files that were read.
    pub read: Vec<FlushedFile>,
}

/// Store the content of `files`, which are in `view` or have their content with them.
pub async fn store_files<G: Clone + Send + 'static, S>(
    uploader: &Uploader<G>,
    (view, pin): (&StoreView, &Arc<ExtentPin>),
    files: BTreeMap<String, FileContent>,
    progress: &mut UploadProgress<S>,
) -> Result<StoredFiles> {
    let stop = CancellationToken::new();
    let rules = uploader.rules(stop.clone());
    let _stop = stop.drop_guard();
    let (view, guard) = (view.clone(), uploader.guard.clone());
    let walked = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let mut walk = Walk::new(&view, &rules);
        let mut slots = Vec::with_capacity(files.len());
        for (path, content) in files {
            let slot = match content {
                FileContent::Captured(inode) => {
                    walk.file(PLACEHOLDER.to_owned(), path.clone(), *inode)?
                }
                FileContent::Made(content) => walk.made(PLACEHOLDER, content),
            };
            slots.push((path, slot));
        }
        Ok((walk.tree, slots))
    });
    let (walked, slots) = joined(walked).await?;
    let (walked, read) = read_tree(uploader, walked, pin, progress).await?;
    let mut stored = StoredFiles {
        manifests: walked.manifests_with(&read),
        ..StoredFiles::default()
    };
    for (path, slot) in slots {
        if let Some(entry) = slot.entry(&read) {
            stored.entries.insert(path, entry);
        }
    }
    stored.read = flushed_files(read);
    Ok(stored)
}

/// Read what is not known of a tree, and store it.
pub(super) async fn store_tree<G: Clone + Send + 'static, S>(
    files: &Uploader<G>,
    walked: WalkedTree,
    pin: &Arc<ExtentPin>,
    progress: &mut UploadProgress<S>,
) -> Result<(BuiltTree, Vec<FlushedFile>)> {
    let (walked, read) = read_tree(files, walked, pin, progress).await?;
    let guard = files.guard.clone();
    let built = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        walked.build(&read).map(|tree| (tree, read))
    });
    let (tree, read) = joined(built).await?;
    Ok((tree, flushed_files(read)))
}

fn flushed_files(read: Vec<FileRead>) -> Vec<FlushedFile> {
    let files = read.into_iter().filter_map(|file| {
        file.ino.map(|ino| FlushedFile {
            ino,
            content_ns: file.content_ns,
            payload: file.payload,
            manifest: file.manifest,
        })
    });
    files.collect()
}

/// Store the files of a tree whose content is not known, and what else the bucket lacks.
async fn read_tree<G: Clone + Send + 'static, S>(
    files: &Uploader<G>,
    walked: WalkedTree,
    pin: &Arc<ExtentPin>,
    progress: &mut UploadProgress<S>,
) -> Result<(WalkedTree, Vec<FileRead>)> {
    let (builder, waiting) = upload_outside(files, &walked.outside, progress).await?;
    let (sender, packlets) = mpsc::channel(1);
    let reader = FileReader {
        vfs: Arc::clone(&files.vfs),
        subject: files.subject.clone(),
        keys: Arc::clone(&files.keys),
        pin: Arc::clone(pin),
        carry: (!files.uploads_all).then(|| Arc::clone(&files.carry)),
        uploaded: progress.chunks.iter().copied().chain(waiting).collect(),
        builder,
        packlets: sender,
    };
    read_files(files, reader, walked, packlets, progress).await
}

/// Upload the chunks in `outside`, which the replaced snapshot does not hold. Returns the ones
/// that do not fill a packlet, and their digests.
pub(super) async fn upload_outside<G, S>(
    files: &Uploader<G>,
    outside: &BTreeMap<Blake3Digest, String>,
    progress: &mut UploadProgress<S>,
) -> Result<(PackletBuilder, Vec<Blake3Digest>)> {
    let (mut builder, mut waiting) = (PackletBuilder::new(), Vec::new());
    for (digest, path) in outside {
        if progress.chunks.contains(digest) {
            continue;
        }
        let bytes = read_outside_carry_set(files, digest, path).await?;
        let size = builder.approx_bytes().saturating_add(bytes.len());
        if !builder.is_empty() && size > PACKLET_TARGET_BYTES {
            let packlet = std::mem::take(&mut builder).finish(&files.keys)?;
            waiting.clear();
            let store = files.store.as_ref();
            progress
                .upload(store, &files.packlet_index, packlet)
                .await?;
        }
        builder.push_chunk(*digest, bytes)?;
        waiting.push(*digest);
    }
    assert_eq!(waiting.is_empty(), builder.is_empty());
    Ok((builder, waiting))
}

/// Upload the chunks in `outside`, each given with a path that needs it.
pub async fn store_chunks<G, S>(
    files: &Uploader<G>,
    outside: &BTreeMap<Blake3Digest, String>,
    progress: &mut UploadProgress<S>,
) -> Result<()> {
    let (builder, _) = upload_outside(files, outside, progress).await?;
    if builder.is_empty() {
        return Ok(());
    }
    let packlet = builder.finish(&files.keys)?;
    let store = files.store.as_ref();
    progress.upload(store, &files.packlet_index, packlet).await
}

/// Read a chunk that the replaced snapshot does not hold: from the local cache, else a peer or S3.
async fn read_outside_carry_set<G>(
    files: &Uploader<G>,
    digest: &Blake3Digest,
    path: &str,
) -> Result<Vec<u8>> {
    let cause = match files.vfs.flights().read_for_flush(digest).await {
        Ok(Some(bytes)) => return Ok(Arc::unwrap_or_clone(bytes)),
        Ok(None) => "it is no longer stored".to_owned(),
        Err(err) => err.to_string(),
    };
    let reason = format!("chunk {digest} of '{path}' cannot be read: {cause}");
    Err(files.subject.incomplete(reason))
}

/// Read every file that has to be read, and upload each packlet as soon as it is full.
async fn read_files<G: Clone + Send + 'static, S>(
    files: &Uploader<G>,
    reader: FileReader,
    walked: WalkedTree,
    mut packlets: mpsc::Receiver<EncodedPacklet>,
    progress: &mut UploadProgress<S>,
) -> Result<(WalkedTree, Vec<FileRead>)> {
    let guard = files.guard.clone();
    let reading = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let files: &[FileToRead] = &walked.files;
        reader.run(files).map(|read| (walked, read))
    });
    while let Some(packlet) = packlets.recv().await {
        let store = files.store.as_ref();
        progress
            .upload(store, &files.packlet_index, packlet)
            .await?;
    }
    joined(reading).await
}

impl<G> Uploader<G> {
    /// Rules for a walk that ends with `stop`.
    pub(super) fn rules(&self, stop: CancellationToken) -> TreeRules {
        TreeRules {
            vfs: Arc::clone(&self.vfs),
            ignore: self.ignore.clone(),
            carry: Arc::clone(&self.carry),
            reads_all: self.uploads_all,
            stop,
        }
    }
}
