//! Loads stored snapshots, and stages their trees for a sparse `SpaceVfs`.

use crate::{limits::SNAPSHOT_TREE_DEPTH_MAX, mesh::Mesh};
use space_core::{
    authority::{AcceptedLease, NamedSnapshot, RecordAuthority},
    crypto::{s3_keys, verify_snapshot_header, SnapshotRoots},
    merkle::{decode_snapshot, SnapshotBundle},
    model::{Blake3Digest, InodeEntry, InodePayload},
    ports::ObjectStore,
    record_time::RecordTime,
    Result, SpaceError,
};
use space_nfs::Staged;
use std::collections::{BTreeMap, BTreeSet};

pub use space_core::merkle::{empty_workspace_digest, EMPTY_WORKSPACE_SEED};

/// Mode of the root directory of a workspace, which no snapshot records.
const WORKSPACE_DIR_MODE: u32 = 0o755;

/// Stage the tree of an already-decoded [`SnapshotBundle`]. Nobody sees it until it is published.
pub fn stage_bundle(bundle: &SnapshotBundle) -> Result<Staged> {
    bundle.validate_merkle()?;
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

/// Fetch, decrypt and verify the snapshot of `lease`, and stage its tree.
///
/// Peers and the store are equal sources of the bytes: what counts is that they have the digest
/// named by an accepted lease and that the header matches that lease.
pub async fn load_snapshot(
    mesh: &Mesh,
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    lease: &AcceptedLease,
) -> Result<LoadedSnapshot> {
    let Some(bundle) = fetch_bundle(mesh, store, authority, lease).await? else {
        return Ok(LoadedSnapshot {
            tree: Staged::dir(WORKSPACE_DIR_MODE, BTreeMap::new()),
            roots: None,
            chunks: BTreeSet::new(),
        });
    };
    Ok(LoadedSnapshot {
        tree: stage_bundle(&bundle)?,
        roots: Some((&bundle.header).into()),
        chunks: bundle.chunk_digests(),
    })
}

/// Fetch, decrypt and verify the snapshot of `lease`, or return `None` for a workspace that has no
/// snapshot yet.
pub async fn fetch_bundle(
    mesh: &Mesh,
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    lease: &AcceptedLease,
) -> Result<Option<SnapshotBundle>> {
    let named = lease.snapshot();
    if *named.digest() == empty_workspace_digest() {
        return Ok(None);
    }
    fetch_named(mesh, store, authority, &named).await.map(Some)
}

/// Fetch, decrypt and verify a snapshot that an accepted record names, from a peer or the store.
pub async fn fetch_named(
    mesh: &Mesh,
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    named: &NamedSnapshot,
) -> Result<SnapshotBundle> {
    let snap_digest = named.digest();
    let mut snap_bytes = None;
    for peer in mesh.peers().await {
        if let Ok(Some(bytes)) = peer.fetch_snapshot(snap_digest).await {
            snap_bytes = Some(bytes);
            break;
        }
    }
    if snap_bytes.is_none() {
        let key = s3_keys::snapshot(snap_digest);
        snap_bytes = store.get(&key).await?.map(|obj| obj.bytes);
    }
    let Some(bytes) = snap_bytes else {
        return Err(SpaceError::NotFound {
            key: s3_keys::snapshot(snap_digest),
        });
    };
    open_named_snapshot(authority, named, None, &bytes)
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
