//! One-shot, unmounted `kleya-spaced worker` operations (`init`, `gc`, `verify-commit`).
//!
//! Reads one [`WorkerRequest`] JSON document from stdin and writes one [`WorkerResponse`]
//! JSON document to stdout so the `kleya` CLI never links `aws-sdk-s3` or `redb`.

use crate::{
    records::{
        get_sealed, put_sealed, read_commit_object, verify_commit_object, S3CommitRecords,
        LEASE_AAD, MANIFEST_AAD, QUARANTINE_AAD, SLICE_ROOT_AAD,
    },
    service::{build_object_store, error_code},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    crypto::{
        s3_keys, verify_quarantine_record, verify_slice_root, verify_space_manifest,
        verify_workspace_lease, AttachSubkeys, HybridSigningKeyPair, SpaceDomainKeys,
    },
    leases::GitRefLockManager,
    limits::{ED25519_SEED_BYTES, ML_DSA_65_SEED_BYTES, PACKLET_PREFIX_BYTES},
    merkle::decode_snapshot,
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse, WORKER_REQUEST_BYTES_MAX},
        Blake3Digest, GrantRole, InodePayload, QuarantineRecord, SliceRoot, SpaceConfig,
        SpaceManifest, WorkspaceLease,
    },
    packlet::{decode_header, parse_prefix},
    ports::{Clock, ObjectStore, PutCondition, SystemClock},
    Result, SpaceError,
};
use std::{collections::BTreeSet, path::Path, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

/// Execute one [`WorkerRequest`] from stdin, writing a single [`WorkerResponse`] JSON line
/// to stdout and returning an error if execution failed.
pub async fn run_stdio_worker() -> Result<()> {
    let mut buf = Zeroizing::new(Vec::new());
    let max_plus_one = u64::try_from(WORKER_REQUEST_BYTES_MAX + 1).unwrap_or(u64::MAX);
    tokio::io::stdin()
        .take(max_plus_one)
        .read_to_end(&mut buf)
        .await?;
    if buf.len() > WORKER_REQUEST_BYTES_MAX {
        let err = SpaceError::PayloadTooLarge {
            kind: "WorkerRequest",
            bytes: buf.len(),
            max: WORKER_REQUEST_BYTES_MAX,
        };
        write_worker_response(&worker_err(&err)).await?;
        return Err(err);
    }
    let req: WorkerRequest = match serde_json::from_slice(&buf) {
        Ok(r) => r,
        Err(e) => {
            let err = SpaceError::Serialization {
                reason: format!("invalid WorkerRequest JSON: {e}"),
            };
            write_worker_response(&worker_err(&err)).await?;
            return Err(err);
        }
    };
    let res = execute_worker(req, None, &SystemClock).await;
    match res {
        Ok(resp) => {
            write_worker_response(&resp).await?;
            Ok(())
        }
        Err(err) => {
            write_worker_response(&worker_err(&err)).await?;
            Err(err)
        }
    }
}

async fn write_worker_response(resp: &WorkerResponse) -> Result<()> {
    let mut out = serde_json::to_vec(resp).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to encode WorkerResponse: {e}"),
    })?;
    out.push(b'\n');
    let mut stdout = tokio::io::stdout();
    stdout.write_all(&out).await?;
    stdout.flush().await?;
    Ok(())
}

fn worker_err(err: &SpaceError) -> WorkerResponse {
    WorkerResponse::Error {
        code: error_code(err),
        reason: err.to_string(),
    }
}

/// Execute one [`WorkerRequest`] against S3 (or `store_override` in tests).
pub async fn execute_worker(
    req: WorkerRequest,
    store_override: Option<Arc<dyn ObjectStore>>,
    clock: &dyn Clock,
) -> Result<WorkerResponse> {
    req.validate()?;
    match req {
        WorkerRequest::Init {
            config,
            manifest,
            subkeys,
        } => run_init(&config, &manifest, &subkeys, store_override.as_ref()).await,
        WorkerRequest::Gc {
            config,
            subkeys,
            dry_run,
            lock,
        } => {
            run_gc(
                &config,
                &subkeys,
                dry_run,
                lock.as_deref(),
                store_override.as_ref(),
                clock,
            )
            .await
        }
        WorkerRequest::VerifyCommit {
            config,
            subkeys,
            repo_path,
            rev,
        } => {
            run_verify_commit(
                &config,
                &subkeys,
                Path::new(&repo_path),
                &rev,
                store_override.as_ref(),
            )
            .await
        }
    }
}

async fn run_init(
    config: &SpaceConfig,
    manifest: &SpaceManifest,
    subkeys: &AttachSubkeys,
    store_override: Option<&Arc<dyn ObjectStore>>,
) -> Result<WorkerResponse> {
    if subkeys.root_public_key.space_id()? != config.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "AttachSubkeys.root_public_key does not match config.space_id".into(),
        });
    }
    if manifest.root_public_key != subkeys.root_public_key {
        return Err(SpaceError::Unauthorized {
            reason: "SpaceManifest.root_public_key does not match AttachSubkeys.root_public_key"
                .into(),
        });
    }
    verify_space_manifest(manifest, &config.space_id, &subkeys.domain_keys)?;
    let store = build_object_store(config, subkeys, store_override).await?;
    put_sealed(
        store.as_ref(),
        &subkeys.domain_keys,
        s3_keys::manifest(),
        MANIFEST_AAD,
        manifest,
        PutCondition::IfNoneMatchStar,
    )
    .await?;
    Ok(WorkerResponse::Ok)
}

async fn run_verify_commit(
    config: &SpaceConfig,
    subkeys: &AttachSubkeys,
    repo_path: &Path,
    rev: &str,
    store_override: Option<&Arc<dyn ObjectStore>>,
) -> Result<WorkerResponse> {
    if subkeys.root_public_key.space_id()? != config.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "AttachSubkeys.root_public_key does not match config.space_id".into(),
        });
    }
    let store = build_object_store(config, subkeys, store_override).await?;
    let raw = read_commit_object(repo_path, rev).await?;
    let records = S3CommitRecords {
        store: store.as_ref(),
        keys: &subkeys.domain_keys,
    };
    let (cert_id, author) =
        verify_commit_object(&raw, &config.space_id, &subkeys.root_public_key, &records).await?;
    Ok(WorkerResponse::CommitVerified {
        verified: true,
        cert_id,
        author,
    })
}

async fn run_gc(
    config: &SpaceConfig,
    subkeys: &AttachSubkeys,
    dry_run: bool,
    lock: Option<&WorkerLockAuthority>,
    store_override: Option<&Arc<dyn ObjectStore>>,
    clock: &dyn Clock,
) -> Result<WorkerResponse> {
    if subkeys.root_public_key.space_id()? != config.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "AttachSubkeys.root_public_key does not match config.space_id".into(),
        });
    }
    let store = build_object_store(config, subkeys, store_override).await?;
    let keys = &subkeys.domain_keys;

    if dry_run {
        let (unreferenced_snapshots, unreferenced_packlets) =
            find_unreferenced_objects(store.as_ref(), keys, config, &subkeys.root_public_key)
                .await?;
        return Ok(WorkerResponse::GcReport {
            dry_run: true,
            unreferenced_snapshots,
            unreferenced_packlets,
            deleted: 0,
        });
    }

    let authority = lock.ok_or_else(|| SpaceError::Validation {
        reason: "gc without --dry-run requires WorkerLockAuthority".into(),
    })?;
    if authority.grant.role != GrantRole::Writer || !authority.grant.workspaces.is_empty() {
        return Err(SpaceError::Unauthorized {
            reason: "gc requires an unscoped writer SpaceGrant".into(),
        });
    }
    let signer = lock_signer(authority)?;
    if *signer.public_key() != authority.grant.member_public_key {
        return Err(SpaceError::Unauthorized {
            reason: "worker lock signer public key does not match grant.member_public_key".into(),
        });
    }
    let lock_mgr = GitRefLockManager::new(
        config.space_id,
        &subkeys.root_public_key,
        keys,
        store.as_ref(),
    );
    // Acquire `refs/git_lock.sealed` BEFORE scanning references and listing candidates
    // so concurrent Git/GC writers cannot race between mark and sweep.
    let _ = lock_mgr
        .acquire(
            &signer,
            Some(authority.grant.clone()),
            authority.member,
            authority.workspace.clone(),
            clock.now_unix(),
        )
        .await?;

    let gc_outcome = async {
        let (unreferenced_snapshots, unreferenced_packlets) =
            find_unreferenced_objects(store.as_ref(), keys, config, &subkeys.root_public_key)
                .await?;
        let deleted = sweep_unreferenced(
            store.as_ref(),
            &unreferenced_snapshots,
            &unreferenced_packlets,
        )
        .await?;
        Ok::<_, SpaceError>(WorkerResponse::GcReport {
            dry_run: false,
            unreferenced_snapshots,
            unreferenced_packlets,
            deleted,
        })
    }
    .await;
    let _ = lock_mgr.release().await;
    gc_outcome
}

async fn find_unreferenced_objects(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    config: &SpaceConfig,
    root_public_key: &space_core::model::HybridSigningPublicKey,
) -> Result<(Vec<Blake3Digest>, Vec<Blake3Digest>)> {
    let referenced_snapshots =
        collect_referenced_snapshots(store, keys, config.space_id, root_public_key).await?;
    let reachable_chunks = collect_reachable_chunks(store, keys, &referenced_snapshots).await?;

    let mut unreferenced_snapshots = Vec::new();
    for obj in store.list("snapshots/").await? {
        if let Some(digest) = parse_digest_key(&obj.key, "snapshots/", ".snap") {
            if !referenced_snapshots.contains(&digest) {
                unreferenced_snapshots.push(digest);
            }
        }
    }

    let mut unreferenced_packlets = Vec::new();
    for obj in store.list("packlets/").await? {
        let Some(digest) = parse_digest_key(&obj.key, "packlets/", ".spack") else {
            continue;
        };
        let chunks = read_packlet_chunk_digests(store, keys, &obj.key, &digest).await?;
        if !chunks.iter().any(|c| reachable_chunks.contains(c)) {
            unreferenced_packlets.push(digest);
        }
    }
    Ok((unreferenced_snapshots, unreferenced_packlets))
}

async fn collect_referenced_snapshots(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    space_id: space_core::model::SpaceId,
    root_pk: &space_core::model::HybridSigningPublicKey,
) -> Result<BTreeSet<Blake3Digest>> {
    let mut snapshots = BTreeSet::new();
    for obj in store.list("leases/").await? {
        if !obj.key.ends_with(".sealed") {
            continue;
        }
        if let Some(lease) = get_sealed::<WorkspaceLease>(store, keys, &obj.key, LEASE_AAD).await? {
            verify_workspace_lease(&lease, &space_id, root_pk, lease.updated_at)?;
            snapshots.insert(lease.root_snapshot);
        }
    }
    for obj in store.list("roots/").await? {
        if !obj.key.ends_with(".sealed") {
            continue;
        }
        if let Some(root) = get_sealed::<SliceRoot>(store, keys, &obj.key, SLICE_ROOT_AAD).await? {
            verify_slice_root(&root, &space_id, root_pk, root.updated_at)?;
            snapshots.insert(root.root_snapshot);
        }
    }
    for obj in store.list("quarantine/").await? {
        if !obj.key.ends_with(".sealed") {
            continue;
        }
        if let Some(rec) =
            get_sealed::<QuarantineRecord>(store, keys, &obj.key, QUARANTINE_AAD).await?
        {
            verify_quarantine_record(&rec, &space_id, root_pk, rec.created_at)?;
            snapshots.insert(rec.orphaned_snapshot);
        }
    }
    Ok(snapshots)
}

async fn collect_reachable_chunks(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    referenced_snapshots: &BTreeSet<Blake3Digest>,
) -> Result<BTreeSet<Blake3Digest>> {
    let mut chunks = BTreeSet::new();
    let mut keys_to_scan: Vec<String> =
        referenced_snapshots.iter().map(s3_keys::snapshot).collect();
    keys_to_scan.push(s3_keys::git_refs_snap().to_owned());
    for key in keys_to_scan {
        let Some(obj) = store.get(&key).await? else {
            continue;
        };
        let bundle = decode_snapshot(keys, &obj.bytes)?;
        for entries in bundle.directories.values() {
            for entry in entries {
                if let InodePayload::SingleChunk { blake3 } = entry.payload {
                    chunks.insert(blake3);
                }
            }
        }
        for manifest in bundle.manifests.values() {
            for chunk_ref in manifest {
                chunks.insert(chunk_ref.blake3);
            }
        }
    }
    Ok(chunks)
}

async fn read_packlet_chunk_digests(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    key: &str,
    expected_packlet: &Blake3Digest,
) -> Result<Vec<Blake3Digest>> {
    let last_prefix = u64::try_from(PACKLET_PREFIX_BYTES - 1).unwrap_or(39);
    let prefix =
        store
            .get_range(key, 0, last_prefix)
            .await?
            .ok_or_else(|| SpaceError::NotFound {
                key: key.to_owned(),
            })?;
    let (header_len, salt) = parse_prefix(&prefix)?;
    let start = u64::try_from(PACKLET_PREFIX_BYTES).unwrap_or(40);
    let end = start + u64::from(header_len) - 1;
    let header_bytes =
        store
            .get_range(key, start, end)
            .await?
            .ok_or_else(|| SpaceError::NotFound {
                key: key.to_owned(),
            })?;
    let header = decode_header(keys, &salt, &header_bytes)?;
    if header.packlet_blake3 != *expected_packlet {
        return Err(SpaceError::IntegrityMismatch {
            expected: expected_packlet.to_hex(),
            actual: header.packlet_blake3.to_hex(),
        });
    }
    Ok(header.entries.into_iter().map(|e| e.chunk).collect())
}

async fn sweep_unreferenced(
    store: &dyn ObjectStore,
    snapshots: &[Blake3Digest],
    packlets: &[Blake3Digest],
) -> Result<u64> {
    let mut deleted = 0u64;
    for snap in snapshots {
        store.delete(&s3_keys::snapshot(snap)).await?;
        deleted += 1;
    }
    for packlet in packlets {
        store.delete(&s3_keys::packlet(packlet)).await?;
        deleted += 1;
    }
    Ok(deleted)
}

fn lock_signer(authority: &WorkerLockAuthority) -> Result<HybridSigningKeyPair> {
    let ml_raw = Zeroizing::new(B64.decode(&authority.mldsa65_seed_b64).map_err(|_| {
        SpaceError::Validation {
            reason: "invalid worker lock mldsa65_seed_b64".into(),
        }
    })?);
    let ed_raw = Zeroizing::new(B64.decode(&authority.ed25519_seed_b64).map_err(|_| {
        SpaceError::Validation {
            reason: "invalid worker lock ed25519_seed_b64".into(),
        }
    })?);
    let ml_seed: Zeroizing<[u8; ML_DSA_65_SEED_BYTES]> = Zeroizing::new(
        ml_raw
            .as_slice()
            .try_into()
            .map_err(|_| SpaceError::Validation {
                reason: "worker lock ML-DSA-65 seed must be 32 bytes".into(),
            })?,
    );
    let ed_seed: Zeroizing<[u8; ED25519_SEED_BYTES]> = Zeroizing::new(
        ed_raw
            .as_slice()
            .try_into()
            .map_err(|_| SpaceError::Validation {
                reason: "worker lock Ed25519 seed must be 32 bytes".into(),
            })?,
    );
    HybridSigningKeyPair::from_seeds(*ml_seed, *ed_seed)
}

fn parse_digest_key(key: &str, prefix: &str, suffix: &str) -> Option<Blake3Digest> {
    let hex = key.strip_prefix(prefix)?.strip_suffix(suffix)?;
    Blake3Digest::from_hex(hex).ok()
}
