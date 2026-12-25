//! Loads stored snapshots, and stages their trees for a sparse `SpaceVfs`.

use crate::{
    content::ContentStore,
    limits::{SNAPSHOT_PARTS_AT_ONCE, SNAPSHOT_PEER_WAIT, SNAPSHOT_TREE_DEPTH_MAX},
    mesh::{Mesh, PeerClient},
    packlets::{all_done, lock, Reader},
};
use async_trait::async_trait;
use space_core::{
    authority::{AcceptedLease, NamedSnapshot, RecordAuthority},
    crypto::{s3_keys, verify_snapshot_header, SnapshotRoots, SpaceDomainKeys},
    limits::SNAPSHOT_DECOMPRESSED_BYTES_MAX,
    merkle::{decode_snapshot, SnapshotBundle},
    model::{Blake3Digest, InodeEntry, InodePayload, SnapshotHeader},
    ports::ObjectStore,
    record_time::RecordTime,
    snapshot_parts::StoredSnapshot,
    Result, SpaceError,
};
use space_nfs::{beside_tasks, Staged};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, PoisonError,
    },
};
use tokio::time::timeout;

pub use space_core::merkle::{empty_workspace_digest, EMPTY_WORKSPACE_SEED};

/// Mode of the root directory of a workspace, which no snapshot records.
const WORKSPACE_DIR_MODE: u32 = 0o755;

/// No index of a peer.
const NO_PEER: usize = usize::MAX;

/// Stage the files of the workspace of a verified snapshot. Nobody sees them until they are
/// published.
pub fn stage_bundle(bundle: &SnapshotBundle) -> Result<Staged> {
    stage_dir(bundle, &bundle.header.root_tree, WORKSPACE_DIR_MODE, 0)
}

/// Files by their name, and directories of them.
#[derive(Default)]
struct Nest<'a> {
    dirs: BTreeMap<&'a str, Nest<'a>>,
    files: BTreeMap<String, Staged>,
}

impl<'a> Nest<'a> {
    fn put(&mut self, path: &'a str, file: Staged) {
        match path.split_once('/') {
            Some((dir, rest)) => self.dirs.entry(dir).or_default().put(rest, file),
            None => {
                self.files.insert(path.to_owned(), file);
            }
        }
    }

    fn stage(self) -> Staged {
        let mut entries = self.files;
        for (name, dir) in self.dirs {
            entries.insert(name.to_owned(), dir.stage());
        }
        Staged::dir(WORKSPACE_DIR_MODE, entries)
    }
}

/// Stage `files` of a verified snapshot, given by path, in the directories that they need.
pub fn stage_files(bundle: &SnapshotBundle, files: &[(String, &InodeEntry)]) -> Result<Staged> {
    let mut root = Nest::default();
    for (path, entry) in files {
        root.put(path, stage_file(bundle, entry)?);
    }
    Ok(root.stage())
}

/// Stage a file or symbolic link of a verified snapshot.
pub fn stage_file(bundle: &SnapshotBundle, entry: &InodeEntry) -> Result<Staged> {
    match &entry.payload {
        InodePayload::Dir { .. } => Err(SpaceError::Validation {
            reason: format!("'{}' is a directory", entry.name),
        }),
        InodePayload::Symlink { target } => Staged::symlink(entry.mode, target.clone()),
        InodePayload::Inline { .. } | InodePayload::SingleChunk { .. } => {
            Staged::file(entry.mode, entry.size, entry.payload.clone(), None)
        }
        InodePayload::Chunked { manifest_blake3 } => {
            let manifest = bundle.manifests.get(manifest_blake3).cloned();
            let manifest = manifest.ok_or_else(|| SpaceError::Validation {
                reason: format!("snapshot missing manifest {manifest_blake3}"),
            })?;
            let payload = entry.payload.clone();
            Staged::file(entry.mode, entry.size, payload, Some(manifest))
        }
    }
}

fn stage_dir(
    bundle: &SnapshotBundle,
    dir_digest: &Blake3Digest,
    mode: u32,
    depth: usize,
) -> Result<Staged> {
    if depth > SNAPSHOT_TREE_DEPTH_MAX {
        return Err(SpaceError::Validation {
            reason: format!("snapshot directory depth exceeds bound {SNAPSHOT_TREE_DEPTH_MAX}"),
        });
    }
    let entries = bundle.directories.get(dir_digest);
    let entries = entries.ok_or_else(|| SpaceError::Validation {
        reason: format!("snapshot missing directory {dir_digest}"),
    })?;
    let mut children = BTreeMap::new();
    for entry in entries {
        let staged = match &entry.payload {
            InodePayload::Dir { children_blake3 } => {
                stage_dir(bundle, children_blake3, entry.mode, depth + 1)?
            }
            _ => stage_file(bundle, entry)?,
        };
        children.insert(entry.name.clone(), staged);
    }
    assert_eq!(children.len(), entries.len());
    Ok(Staged::dir(mode, children))
}

/// The stored tree of a workspace, which is not served yet.
pub struct LoadedSnapshot {
    /// The complete tree.
    pub tree: Staged,
    /// Roots of the trees, or `None` for a workspace that has no snapshot yet.
    pub roots: Option<SnapshotRoots>,
    /// Digests of all chunks that the snapshot names. They are the carry set of a workspace that
    /// has just been attached.
    pub chunks: BTreeSet<Blake3Digest>,
}

/// Fetch, decrypt and verify the snapshot of `lease` with all its parts, and stage its tree.
pub async fn load_snapshot(
    source: &SnapshotSource<'_>,
    authority: &RecordAuthority<'_>,
    lease: &AcceptedLease,
) -> Result<LoadedSnapshot> {
    let named = lease.snapshot();
    if *named.digest() == empty_workspace_digest() {
        return Ok(LoadedSnapshot {
            tree: Staged::dir(WORKSPACE_DIR_MODE, BTreeMap::new()),
            roots: None,
            chunks: BTreeSet::new(),
        });
    }
    let trust = Trust::Named(authority, &named);
    let top = source.read_top(&trust).await?;
    let stored = source.read_parts(&trust, top, Wanted::All).await?;
    beside_tasks(|| {
        let whole = stored.whole()?;
        Ok(LoadedSnapshot {
            tree: stage_bundle(&whole)?,
            roots: Some((&whole.header).into()),
            chunks: whole.chunk_digests(),
        })
    })
}

/// Why a snapshot is the right one.
pub enum Trust<'a> {
    /// An accepted record names it, and its header has to match that.
    Named(&'a RecordAuthority<'a>, &'a NamedSnapshot),
    /// This host has stored or verified the snapshot with this digest before.
    Known(&'a SpaceDomainKeys, Blake3Digest),
}

impl Trust<'_> {
    const fn digest(&self) -> &Blake3Digest {
        match self {
            Self::Named(_, named) => named.digest(),
            Self::Known(_, digest) => digest,
        }
    }

    /// Open the snapshot, whose digest was compared.
    fn open(&self, bytes: &[u8]) -> Result<SnapshotBundle> {
        match self {
            Self::Named(authority, named) => open_named_snapshot(authority, named, None, bytes),
            Self::Known(keys, _) => decode_snapshot(keys, bytes),
        }
    }

    /// Open a part of the snapshot with this header.
    fn open_part(
        &self,
        top: &SnapshotHeader,
        digest: &Blake3Digest,
        bytes: &[u8],
    ) -> Result<SnapshotBundle> {
        let Self::Named(authority, named) = self else {
            return self.open(bytes);
        };
        let mut parts = named.parts(top).into_iter();
        let part = parts.find(|part| part.digest() == digest);
        let part = part.ok_or_else(|| SpaceError::Validation {
            reason: format!("snapshot {} has no part {digest}", named.digest()),
        })?;
        open_named_snapshot(authority, &part, None, bytes)
    }
}

/// Which parts of the snapshot of a workspace are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    /// Those of the contribution. Who only shows that does not need the list of the files.
    Contribution,
    /// All of them.
    All,
}

/// Another host, which may have a snapshot in its memory.
#[async_trait]
trait SnapshotPeer: Send + Sync {
    async fn fetch_snapshot(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>>;

    /// Do without this peer for a while.
    fn let_rest(&self);

    /// Whether that still applies.
    fn is_resting(&self) -> bool;
}

#[async_trait]
impl SnapshotPeer for PeerClient {
    async fn fetch_snapshot(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        Self::fetch_snapshot(self, digest).await
    }

    fn let_rest(&self) {
        Self::let_rest(self);
    }

    fn is_resting(&self) -> bool {
        Self::is_resting(self)
    }
}

/// Where sealed snapshots are read from: the memory of this host, its peers, and the store.
///
/// All are equal sources of the bytes: what counts is that they have the digest that is asked for.
pub struct SnapshotSource<'a> {
    content: &'a ContentStore,
    peers: Vec<Arc<dyn SnapshotPeer>>,
    /// The peer that had the last object. It probably has the others as well.
    helpful: AtomicUsize,
    store: &'a dyn ObjectStore,
}

impl<'a> SnapshotSource<'a> {
    /// Read from the peers of `mesh` as well.
    pub async fn with_peers(
        mesh: &Mesh,
        content: &'a ContentStore,
        store: &'a dyn ObjectStore,
    ) -> Self {
        let mut source = Self::new(content, store);
        for peer in mesh.peers().await {
            source.peers.push(peer);
        }
        source
    }

    /// Read from this host and the store.
    #[must_use]
    pub const fn new(content: &'a ContentStore, store: &'a dyn ObjectStore) -> Self {
        Self {
            content,
            peers: Vec::new(),
            helpful: AtomicUsize::new(0),
            store,
        }
    }

    /// Fetch the `.snap` with this digest. The bytes are compared with it.
    ///
    /// The peers come first, which saves requests to the store. But nobody waits for one that does
    /// not answer: after [`SNAPSHOT_PEER_WAIT`] the store is asked as well.
    async fn fetch(&self, digest: &Blake3Digest) -> Result<Vec<u8>> {
        if let Some(bytes) = self.content.kept_snapshot(digest) {
            return Ok(bytes);
        }
        let asked = AtomicUsize::new(NO_PEER);
        let mut from_peers = Box::pin(self.fetch_from_peers(digest, &asked));
        match timeout(SNAPSHOT_PEER_WAIT, &mut from_peers).await {
            Ok(Some(bytes)) => return Ok(bytes),
            Ok(None) => return self.fetch_stored(digest).await,
            Err(_) => {}
        }
        let mut from_store = Box::pin(self.fetch_stored(digest));
        let stored = tokio::select! {
            found = &mut from_peers => return match found {
                Some(bytes) => Ok(bytes),
                None => from_store.await,
            },
            stored = &mut from_store => stored,
        };
        if stored.is_ok() {
            if let Some(late) = self.peers.get(asked.load(Ordering::Relaxed)) {
                late.let_rest();
            }
            return stored;
        }
        // The store does not have it either, so what is left is to wait for the peers.
        match from_peers.await {
            Some(bytes) => Ok(bytes),
            None => stored,
        }
    }

    /// Ask one peer after the other. `asked` is the one that is asked now.
    async fn fetch_from_peers(
        &self,
        digest: &Blake3Digest,
        asked: &AtomicUsize,
    ) -> Option<Vec<u8>> {
        let first = self.helpful.load(Ordering::Relaxed);
        for at in 0..self.peers.len() {
            let at = (first + at) % self.peers.len();
            if self.peers[at].is_resting() {
                continue;
            }
            asked.store(at, Ordering::Relaxed);
            let fetched = self.peers[at].fetch_snapshot(digest).await;
            // One that sends something else is no reason to do without the snapshot.
            let bytes = fetched.ok().flatten();
            if let Some(bytes) = bytes.filter(|bytes| Blake3Digest::hash(bytes) == *digest) {
                self.helpful.store(at, Ordering::Relaxed);
                return Some(bytes);
            }
        }
        asked.store(NO_PEER, Ordering::Relaxed);
        None
    }

    async fn fetch_stored(&self, digest: &Blake3Digest) -> Result<Vec<u8>> {
        let key = s3_keys::snapshot(digest);
        let stored = self.store.get(&key).await?;
        let bytes = stored.ok_or(SpaceError::NotFound { key })?.bytes;
        let actual = Blake3Digest::hash(&bytes);
        if actual != *digest {
            return Err(SpaceError::IntegrityMismatch {
                expected: digest.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(bytes)
    }

    /// Fetch, decrypt and verify a snapshot without its parts. Its header says which it has.
    pub async fn read_top(&self, trust: &Trust<'_>) -> Result<SnapshotBundle> {
        let digest = trust.digest();
        let bytes = self.fetch(digest).await?;
        let top = beside_tasks(|| trust.open(&bytes))?;
        if let Some(workspace) = &top.header.workspace {
            // Parts that are kept of the snapshot before stay if this one has them as well.
            let objects = [digest].into_iter().chain(top.header.all_parts());
            let objects: Vec<Blake3Digest> = objects.copied().collect();
            let new = BTreeMap::from([(*digest, bytes)]);
            self.content.keep_snapshot(workspace, &objects, new);
        }
        Ok(top)
    }

    /// Fetch, decrypt and verify the parts of the snapshot `top` of a workspace. One that cannot be
    /// read is an error.
    pub(crate) async fn read_parts(
        &self,
        trust: &Trust<'_>,
        top: SnapshotBundle,
        wanted: Wanted,
    ) -> Result<StoredSnapshot> {
        let files_part = top.header.files_part.filter(|_| wanted == Wanted::All);
        let names: Vec<Blake3Digest> = top.header.parts.iter().copied().chain(files_part).collect();
        let objects = [trust.digest()].into_iter().chain(top.header.all_parts());
        let objects: Vec<Blake3Digest> = objects.copied().collect();
        let workspace = top.header.workspace.clone();
        let stored = Mutex::new(StoredSnapshot::new(top)?);
        let (open, sealed) = (Mutex::new(names.clone()), Mutex::new(Sealed::default()));
        let read_all = || async {
            loop {
                let Some(digest) = lock(&open).pop() else {
                    return Ok(());
                };
                let bytes = self.fetch(&digest).await?;
                beside_tasks(|| {
                    let mut stored = lock(&stored);
                    let part = trust.open_part(stored.header(), &digest, &bytes)?;
                    stored.add(digest, part)
                })?;
                if files_part != Some(digest) {
                    lock(&sealed).add(digest, bytes);
                }
            }
        };
        let readers = 0..names.len().min(SNAPSHOT_PARTS_AT_ONCE);
        let readers = readers.map(|_| -> Reader<'_> { Box::pin(read_all()) });
        all_done(readers.collect()).await?;
        if let Some(workspace) = &workspace {
            let sealed = std::mem::take(&mut lock(&sealed).objects);
            self.content.keep_snapshot(workspace, &objects, sealed);
        }
        Ok(stored.into_inner().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Sealed parts, as many of them as the memory for snapshots can take.
#[derive(Default)]
struct Sealed {
    objects: BTreeMap<Blake3Digest, Vec<u8>>,
    size: usize,
}

impl Sealed {
    fn add(&mut self, digest: Blake3Digest, bytes: Vec<u8>) {
        let size = self.size.saturating_add(bytes.len());
        if size <= SNAPSHOT_DECOMPRESSED_BYTES_MAX {
            self.size = size;
            self.objects.insert(digest, bytes);
        }
    }
}

/// Fetch, decrypt and verify a snapshot of a shared slice, or a part of one.
///
/// Hosts keep only the snapshots of workspaces for each other, so no peer is asked.
pub async fn fetch_named(
    content: &ContentStore,
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    named: &NamedSnapshot,
) -> Result<SnapshotBundle> {
    let source = SnapshotSource::new(content, store);
    source.read_top(&Trust::Named(authority, named)).await
}

/// Decode a snapshot after checking its digest and its header against the record that names it.
///
/// `stored` is the store's time for the snapshot itself, which counts if no record names it.
pub fn open_named_snapshot(
    authority: &RecordAuthority<'_>,
    named: &NamedSnapshot,
    stored: Option<&RecordTime>,
    bytes: &[u8],
) -> Result<SnapshotBundle> {
    let actual = Blake3Digest::hash(bytes);
    if actual != *named.digest() {
        return Err(SpaceError::IntegrityMismatch {
            expected: named.digest().to_hex(),
            actual: actual.to_hex(),
        });
    }
    let bundle = decode_snapshot(authority.keys, bytes)?;
    verify_snapshot_header(
        &bundle.header,
        named,
        &authority.space_id,
        authority.root_public_key,
        stored.map(|time| (authority.revocations(), time)),
    )?;
    Ok(bundle)
}

#[cfg(test)]
mod tests;
