//! Causal `.spack` → `.snap` workspace snapshot builder/uploader and sparse `SpaceVfs` hydrator.

use crate::{
    content::ContentStore, hydrate::PackletIndex, limits::SNAPSHOT_TREE_DEPTH_MAX, mesh::Mesh,
};
use space_core::{
    authority::{AcceptedLease, NamedSnapshot, RecordAuthority},
    crypto::{
        s3_keys, sign_snapshot_header, verify_snapshot_header, HybridSigningKeyPair,
        SpaceDomainKeys,
    },
    limits::PACKLET_TARGET_BYTES,
    merkle::{
        build_file_entry, decode_snapshot, encode_snapshot, hash_directory, hash_manifest,
        SnapshotBundle,
    },
    model::{
        Blake3Digest, ChunkRef, InodeEntry, InodePayload, IrohEndpointId, SliceKind, SpaceGrant,
        SpaceId,
    },
    packlet::PackletBuilder,
    ports::{ObjectStore, PutCondition},
    record_time::StoreTime,
    slices::{route_path, SliceRoute, SpaceIgnore},
    Result, SpaceError,
};
use space_nfs::{proto::FType3, SpaceVfs};
use std::collections::BTreeMap;

pub use space_core::merkle::{empty_workspace_digest, EMPTY_WORKSPACE_SEED};

struct TreeCollector<'a> {
    vfs: &'a SpaceVfs,
    ignore: SpaceIgnore,
    directories: BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
    chunks: BTreeMap<Blake3Digest, Vec<u8>>,
}

impl<'a> TreeCollector<'a> {
    fn new(vfs: &'a SpaceVfs, ignore: SpaceIgnore) -> Self {
        Self {
            vfs,
            ignore,
            directories: BTreeMap::new(),
            manifests: BTreeMap::new(),
            chunks: BTreeMap::new(),
        }
    }

    fn collect_dir(&mut self, dir_ino: u64, dir_rel: &str, depth: usize) -> Result<Blake3Digest> {
        if depth > SNAPSHOT_TREE_DEPTH_MAX {
            return Err(SpaceError::Validation {
                reason: format!(
                    "workspace directory depth exceeds bound {SNAPSHOT_TREE_DEPTH_MAX}"
                ),
            });
        }
        let store = self.vfs.store();
        let dirents = store.get_dirents(dir_ino)?;
        let mut entries = Vec::with_capacity(dirents.len());

        for (name, child_ino) in dirents {
            let child_rel = format!("{dir_rel}/{name}");
            if matches!(
                route_path(&child_rel, &self.ignore),
                SliceRoute::LocalScratch { .. }
            ) {
                continue;
            }
            let Some(inode) = store.get_inode(child_ino)? else {
                continue;
            };
            match inode.ftype {
                FType3::Dir => {
                    let children_blake3 = self.collect_dir(child_ino, &child_rel, depth + 1)?;
                    let entry = InodeEntry {
                        name,
                        mode: inode.mode & 0o7777,
                        size: 0,
                        mtime_ns: inode.mtime_ns,
                        payload: InodePayload::Dir { children_blake3 },
                    };
                    entry.validate()?;
                    entries.push(entry);
                }
                FType3::Lnk => {
                    let Some(target) = inode.symlink_target.filter(|t| !t.is_empty()) else {
                        continue;
                    };
                    let entry = InodeEntry {
                        name,
                        mode: inode.mode & 0o7777,
                        size: target.len() as u64,
                        mtime_ns: inode.mtime_ns,
                        payload: InodePayload::Symlink { target },
                    };
                    entry.validate()?;
                    entries.push(entry);
                }
                FType3::Reg => {
                    let entry = self.collect_regular_file(name, child_ino, &inode)?;
                    entries.push(entry);
                }
            }
        }

        let dir_digest = hash_directory(&entries)?;
        self.directories.insert(dir_digest, entries);
        Ok(dir_digest)
    }

    fn collect_regular_file(
        &mut self,
        name: String,
        ino: u64,
        inode: &space_nfs::storage::StoredInode,
    ) -> Result<InodeEntry> {
        // Unmodified sparse remote files preserve their Merkle payload without cold downloads.
        if !inode.has_upper_extents {
            if let Some(payload) = &inode.remote_payload {
                if let InodePayload::Chunked { manifest_blake3 } = payload {
                    let manifest =
                        inode
                            .remote_manifest
                            .clone()
                            .ok_or_else(|| SpaceError::Validation {
                                reason: "sparse chunked inode missing remote_manifest".into(),
                            })?;
                    let computed = hash_manifest(&manifest)?;
                    if computed != *manifest_blake3 {
                        return Err(SpaceError::IntegrityMismatch {
                            expected: manifest_blake3.to_hex(),
                            actual: computed.to_hex(),
                        });
                    }
                    self.manifests.insert(*manifest_blake3, manifest);
                }
                let entry = InodeEntry {
                    name,
                    mode: inode.mode & 0o7777,
                    size: inode.size,
                    mtime_ns: inode.mtime_ns,
                    payload: payload.clone(),
                };
                entry.validate()?;
                return Ok(entry);
            }
        }

        let read_len = usize::try_from(inode.size).map_err(|_| SpaceError::PayloadTooLarge {
            kind: "workspace file",
            bytes: usize::MAX,
            max: usize::MAX - 1,
        })?;
        let bytes = self
            .vfs
            .store()
            .read_upper_range(ino, 0, read_len, inode.size)?;
        let indexed = build_file_entry(name, inode.mode & 0o7777, inode.mtime_ns, &bytes)?;
        for (digest, chunk) in indexed.chunks {
            self.chunks.entry(digest).or_insert(chunk);
        }
        if let Some((man_b3, refs)) = indexed.manifest {
            self.manifests.insert(man_b3, refs);
        }
        Ok(indexed.entry)
    }
}

/// Parameters for building and causally uploading a workspace snapshot.
pub struct WorkspaceFlushParams<'a> {
    /// Mounted virtual filesystem.
    pub vfs: &'a SpaceVfs,
    /// Backing object store.
    pub store: &'a dyn ObjectStore,
    /// Local packlet header index.
    pub packlet_index: &'a PackletIndex,
    /// Local peer content store.
    pub content: &'a ContentStore,
    /// Daemon ephemeral member signing keypair.
    pub signer: &'a HybridSigningKeyPair,
    /// Active writer grant.
    pub grant: &'a SpaceGrant,
    /// Derived Space domain subkeys.
    pub keys: &'a SpaceDomainKeys,
    /// Space cryptographic identity.
    pub space_id: SpaceId,
    /// Lease this host holds, which the flush is about to replace.
    pub held: &'a AcceptedLease,
    /// Monotonic snapshot sequence number within `epoch`.
    pub seq: u64,
    /// Previous snapshot digest (`None` if first flush).
    pub parent_snapshot: Option<Blake3Digest>,
    /// Local `iroh` endpoint ID.
    pub host_endpoint: IrohEndpointId,
    /// Active `.spaceignore` rules.
    pub ignore: SpaceIgnore,
}

/// Snapshot `ws/<workspace>` from `SpaceVfs` and upload `.spack` packlets BEFORE `.snap`.
///
/// Returns `(snapshot_blake3, bundle)` ready for the final `WorkspaceLease` `If-Match` update.
pub async fn build_and_upload_workspace_snapshot(
    params: WorkspaceFlushParams<'_>,
) -> Result<(Blake3Digest, SnapshotBundle)> {
    let held = params.held.lease();
    let ws_rel = format!("ws/{}", held.workspace);
    let mut collector = TreeCollector::new(params.vfs, params.ignore.clone());
    let root_tree = if let Some(dir_ino) = params.vfs.lookup_rel_path(&ws_rel)? {
        collector.collect_dir(dir_ino, &ws_rel, 0)?
    } else {
        let empty_digest = hash_directory(&[])?;
        collector.directories.insert(empty_digest, Vec::new());
        empty_digest
    };

    // Causal Step 1: seal and upload all `.spack` packlets BEFORE uploading `.snap`.
    upload_chunks(&params, collector.chunks).await?;

    // Causal Step 2: sign, seal, and upload `.snap` BEFORE updating `WorkspaceLease`.
    // The header is dated only now, after uploads that may have taken a long time.
    let after_held = held.updated_at.saturating_add(1);
    let created_at = StoreTime::sample(params.store).await?.date_record(
        "snapshots/",
        Some(params.grant),
        Some(after_held),
    )?;
    let header = sign_snapshot_header(
        params.signer,
        params.space_id,
        SliceKind::LeasedWorkspace,
        Some(held.workspace.clone()),
        held.epoch,
        params.seq,
        params.parent_snapshot,
        root_tree,
        created_at,
        params.host_endpoint,
        Some(params.grant.clone()),
    )?;
    let bundle = SnapshotBundle {
        header,
        directories: collector.directories,
        manifests: collector.manifests,
    };
    let snap_bytes = encode_snapshot(params.keys, &bundle)?;
    let snap_digest = Blake3Digest::hash(&snap_bytes);
    params
        .store
        .put(
            &s3_keys::snapshot(&snap_digest),
            snap_bytes.clone(),
            PutCondition::Unconditional,
        )
        .await?;
    let _ = params.content.publish_snapshot(snap_bytes);
    Ok((snap_digest, bundle))
}

/// Bundle `chunks` into packlets, and upload and index each of them.
async fn upload_chunks(
    params: &WorkspaceFlushParams<'_>,
    chunks: BTreeMap<Blake3Digest, Vec<u8>>,
) -> Result<()> {
    let mut builder = PackletBuilder::new();
    for (digest, chunk_bytes) in chunks {
        params.vfs.store().put_cached_chunk(&digest, &chunk_bytes)?;
        if !builder.is_empty()
            && builder.approx_bytes().saturating_add(chunk_bytes.len()) > PACKLET_TARGET_BYTES
        {
            let finished = std::mem::take(&mut builder).finish(params.keys)?;
            upload_and_index_packlet(
                params.store,
                params.keys,
                params.packlet_index,
                finished.packlet_blake3,
                finished.bytes,
            )
            .await?;
        }
        builder.push_chunk(digest, chunk_bytes)?;
    }
    if !builder.is_empty() {
        let finished = builder.finish(params.keys)?;
        upload_and_index_packlet(
            params.store,
            params.keys,
            params.packlet_index,
            finished.packlet_blake3,
            finished.bytes,
        )
        .await?;
    }
    Ok(())
}

async fn upload_and_index_packlet(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    packlet_index: &PackletIndex,
    packlet_blake3: Blake3Digest,
    bytes: Vec<u8>,
) -> Result<()> {
    store
        .put(
            &s3_keys::packlet(&packlet_blake3),
            bytes,
            PutCondition::Unconditional,
        )
        .await?;
    let _ = packlet_index
        .index_packlet(store, keys, &packlet_blake3)
        .await?;
    Ok(())
}

/// Materialize an already-decoded [`SnapshotBundle`] into `SpaceVfs` under `rel_root`
/// (used both for workspace hydration and `ws/.quarantine/<ws>@epoch-<old>/` preservation).
pub fn materialize_bundle_into_vfs(
    vfs: &SpaceVfs,
    bundle: &SnapshotBundle,
    rel_root: &str,
) -> Result<()> {
    bundle.validate_merkle()?;
    let _ = vfs.seed_remote_dir(rel_root, 0o755)?;
    vfs.clear_dir_contents(rel_root)?;
    populate_dir(vfs, bundle, &bundle.header.root_tree, rel_root, 0)
}

fn populate_dir(
    vfs: &SpaceVfs,
    bundle: &SnapshotBundle,
    dir_digest: &Blake3Digest,
    dir_rel: &str,
    depth: usize,
) -> Result<()> {
    if depth > SNAPSHOT_TREE_DEPTH_MAX {
        return Err(SpaceError::Validation {
            reason: format!("snapshot directory depth exceeds bound {SNAPSHOT_TREE_DEPTH_MAX}"),
        });
    }
    let entries = bundle
        .directories
        .get(dir_digest)
        .ok_or_else(|| SpaceError::Validation {
            reason: format!("snapshot missing directory {dir_digest}"),
        })?;
    for entry in entries {
        let child_rel = format!("{dir_rel}/{}", entry.name);
        match &entry.payload {
            InodePayload::Dir { children_blake3 } => {
                let _ = vfs.seed_remote_dir(&child_rel, entry.mode)?;
                populate_dir(vfs, bundle, children_blake3, &child_rel, depth + 1)?;
            }
            InodePayload::Symlink { target } => {
                let _ = vfs.seed_remote_symlink(&child_rel, entry.mode, target)?;
            }
            InodePayload::Inline { .. } | InodePayload::SingleChunk { .. } => {
                let _ = vfs.seed_remote_file(
                    &child_rel,
                    entry.mode,
                    entry.size,
                    entry.payload.clone(),
                    None,
                    false,
                )?;
            }
            InodePayload::Chunked { manifest_blake3 } => {
                let manifest = bundle
                    .manifests
                    .get(manifest_blake3)
                    .cloned()
                    .ok_or_else(|| SpaceError::Validation {
                        reason: format!("snapshot missing manifest {manifest_blake3}"),
                    })?;
                let _ = vfs.seed_remote_file(
                    &child_rel,
                    entry.mode,
                    entry.size,
                    entry.payload.clone(),
                    Some(manifest),
                    false,
                )?;
            }
        }
    }
    Ok(())
}

/// Fetch, decrypt, verify, and sparsely materialize the snapshot of `lease` into `SpaceVfs` at
/// `rel_root`.
///
/// Peers and the store are equal sources of the bytes: what counts is that they have the digest
/// named by an accepted lease and that the header matches that lease.
pub async fn hydrate_snapshot_into_vfs(
    vfs: &SpaceVfs,
    mesh: &Mesh,
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    lease: &AcceptedLease,
    rel_root: &str,
) -> Result<()> {
    let _ = vfs.seed_remote_dir(rel_root, 0o755)?;
    let named = lease.snapshot();
    let snap_digest = named.digest();
    if *snap_digest == empty_workspace_digest() {
        return vfs.clear_dir_contents(rel_root);
    }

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
    let bundle = open_named_snapshot(authority, &named, &bytes)?;
    materialize_bundle_into_vfs(vfs, &bundle, rel_root)
}

/// Decode a snapshot after checking its digest and its header against the record that names it.
pub fn open_named_snapshot(
    authority: &RecordAuthority<'_>,
    named: &NamedSnapshot,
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
    )?;
    Ok(bundle)
}
