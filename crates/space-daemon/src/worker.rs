//! One-shot, unmounted `kleya-spaced worker` operations (`init`, `gc`, `recover`,
//! `verify-commit`).
//!
//! Reads one [`WorkerRequest`] JSON document from stdin and writes one [`WorkerResponse`]
//! JSON document to stdout so the `kleya` CLI never links `aws-sdk-s3` or `redb`.

use crate::{
    lease_marks::LeaseMarksFile,
    records::{
        put_sealed, read_commit_object, read_manifest, verify_commit_object, S3CommitRecords,
        MANIFEST_AAD,
    },
    recover::{recover_check, recover_copied, recover_lease, RecoverContext},
    run::default_state_dir,
    service::{build_object_store, error_code},
    snapshot_sync::{empty_workspace_digest, open_named_snapshot},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    authority::{NamedSnapshot, RecordAuthority},
    crypto::{
        s3_keys, verify_space_manifest, AttachSubkeys, HybridSigningKeyPair, SpaceDomainKeys,
    },
    leases::GitRefLockManager,
    limits::{ED25519_SEED_BYTES, ML_DSA_65_SEED_BYTES, PACKLET_PREFIX_BYTES},
    merkle::SnapshotBundle,
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse, WORKER_REQUEST_BYTES_MAX},
        Blake3Digest, GrantRole, InodePayload, SpaceConfig, SpaceManifest, StoreCopyWindow,
    },
    packlet::{decode_header, parse_prefix},
    ports::{LeaseMarkStore, ObjectStore, PutCondition, StoredRecord},
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};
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
    let res = execute_worker(req, None, &default_state_dir(false)).await;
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

/// Execute one [`WorkerRequest`] against S3 (or `store_override` in tests), with this host's
/// lease marks from `state_dir`.
pub async fn execute_worker(
    req: WorkerRequest,
    store_override: Option<Arc<dyn ObjectStore>>,
    state_dir: &Path,
) -> Result<WorkerResponse> {
    req.validate()?;
    let store = store_override.as_ref();
    match req {
        WorkerRequest::Init {
            config,
            manifest,
            subkeys,
        } => run_init(&config, &manifest, &subkeys, store).await,
        WorkerRequest::Gc {
            config,
            subkeys,
            dry_run,
            lock,
        } => {
            let opened = OpenedSpace::open(&config, &subkeys, store).await?;
            run_gc(&opened, dry_run, lock.as_deref(), state_dir).await
        }
        WorkerRequest::VerifyCommit {
            config,
            subkeys,
            repo_path,
            rev,
        } => {
            let opened = OpenedSpace::open(&config, &subkeys, store).await?;
            run_verify_commit(&opened, Path::new(&repo_path), &rev).await
        }
        WorkerRequest::RecoverCheck { config, subkeys } => {
            let opened = OpenedSpace::open(&config, &subkeys, store).await?;
            recover_check(&opened.recover_context(state_dir)?).await
        }
        WorkerRequest::RecoverCopied {
            config,
            subkeys,
            manifest,
            if_match,
        } => {
            let opened = OpenedSpace::open(&config, &subkeys, store).await?;
            let context = opened.recover_context(state_dir)?;
            recover_copied(&context, &manifest, &if_match).await
        }
        WorkerRequest::RecoverLease {
            config,
            subkeys,
            authority,
            mark,
        } => {
            let opened = OpenedSpace::open(&config, &subkeys, store).await?;
            recover_lease(&opened.recover_context(state_dir)?, &authority, mark).await
        }
    }
}

/// Object store of one Space and its verified manifest, which is read before anything else.
struct OpenedSpace<'a> {
    config: &'a SpaceConfig,
    subkeys: &'a AttachSubkeys,
    store: Arc<dyn ObjectStore>,
    manifest: Option<crate::records::StoredManifest>,
}

impl<'a> OpenedSpace<'a> {
    async fn open(
        config: &'a SpaceConfig,
        subkeys: &'a AttachSubkeys,
        store_override: Option<&Arc<dyn ObjectStore>>,
    ) -> Result<Self> {
        check_root_key(config, subkeys)?;
        let store = build_object_store(config, subkeys, store_override).await?;
        let keys = &subkeys.domain_keys;
        let manifest = read_manifest(store.as_ref(), keys, &config.space_id).await?;
        Ok(Self {
            config,
            subkeys,
            store,
            manifest,
        })
    }

    fn authority(&self) -> RecordAuthority<'_> {
        let store_copies: &[StoreCopyWindow] = self
            .manifest
            .as_ref()
            .map_or(&[], |stored| &stored.manifest.store_copies);
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &self.subkeys.root_public_key,
            keys: &self.subkeys.domain_keys,
            store_copies,
        }
    }

    fn marks(&self, state_dir: &Path) -> Result<LeaseMarksFile> {
        LeaseMarksFile::open_read_only(
            state_dir,
            &self.config.space_name,
            self.config.space_id,
            &self.subkeys.domain_keys,
        )
    }

    fn recover_context(&self, state_dir: &Path) -> Result<RecoverContext<'_>> {
        Ok(RecoverContext {
            store: self.store.as_ref(),
            authority: self.authority(),
            marks: self.marks(state_dir)?,
            manifest: self.manifest.as_ref(),
        })
    }
}

fn check_root_key(config: &SpaceConfig, subkeys: &AttachSubkeys) -> Result<()> {
    if subkeys.root_public_key.space_id()? != config.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "AttachSubkeys.root_public_key does not match config.space_id".into(),
        });
    }
    Ok(())
}

async fn run_init(
    config: &SpaceConfig,
    manifest: &SpaceManifest,
    subkeys: &AttachSubkeys,
    store_override: Option<&Arc<dyn ObjectStore>>,
) -> Result<WorkerResponse> {
    check_root_key(config, subkeys)?;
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
    opened: &OpenedSpace<'_>,
    repo_path: &Path,
    rev: &str,
) -> Result<WorkerResponse> {
    let raw = read_commit_object(repo_path, rev).await?;
    let authority = opened.authority();
    let records = S3CommitRecords {
        store: opened.store.as_ref(),
        authority,
    };
    let (cert_id, author) = verify_commit_object(
        &raw,
        &authority.space_id,
        authority.root_public_key,
        &records,
    )
    .await?;
    Ok(WorkerResponse::CommitVerified {
        verified: true,
        cert_id,
        author,
    })
}

async fn run_gc(
    opened: &OpenedSpace<'_>,
    dry_run: bool,
    lock: Option<&WorkerLockAuthority>,
    state_dir: &Path,
) -> Result<WorkerResponse> {
    let store = opened.store.as_ref();
    let authority = opened.authority();
    let marks = opened.marks(state_dir)?;

    if dry_run {
        let (unreferenced_snapshots, unreferenced_packlets) =
            find_unreferenced_objects(store, &authority, &marks).await?;
        return Ok(WorkerResponse::GcReport {
            dry_run: true,
            unreferenced_snapshots,
            unreferenced_packlets,
            deleted: 0,
        });
    }

    let lock = lock.ok_or_else(|| SpaceError::Validation {
        reason: "gc without --dry-run requires WorkerLockAuthority".into(),
    })?;
    if lock.grant.role != GrantRole::Writer || !lock.grant.workspaces.is_empty() {
        return Err(SpaceError::Unauthorized {
            reason: "gc requires an unscoped writer SpaceGrant".into(),
        });
    }
    let signer = lock_signer(lock)?;
    let lock_mgr = GitRefLockManager::new(authority, store);
    // Acquire `refs/git_lock.sealed` BEFORE scanning references and listing candidates
    // so concurrent Git/GC writers cannot race between mark and sweep.
    let grant = Some(lock.grant.clone());
    let _ = lock_mgr
        .acquire(&signer, grant, lock.member, &lock.workspace)
        .await?;

    let gc_outcome = async {
        // Every record is judged before the first object is deleted.
        let (unreferenced_snapshots, unreferenced_packlets) =
            find_unreferenced_objects(store, &authority, &marks).await?;
        let deleted =
            sweep_unreferenced(store, &unreferenced_snapshots, &unreferenced_packlets).await?;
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

/// Error for a record that `gc` cannot accept: the data it names must not be deleted.
///
/// Anyone who can write to the bucket chooses its keys, so control characters are escaped.
fn gc_stopped(authority: &RecordAuthority<'_>, key: &str, err: &SpaceError) -> SpaceError {
    let message = format!(
        "gc stopped and deleted nothing: '{key}' cannot be accepted: {err}. \
         Check the Space with `kleya space recover {}`",
        authority.space_name
    );
    SpaceError::Io(std::io::Error::other(escape_control(&message)))
}

/// `text` with its control characters written as escapes.
fn escape_control(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    assert!(out.len() >= text.len());
    assert!(!out.chars().any(char::is_control));
    out
}

async fn find_unreferenced_objects(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    marks: &LeaseMarksFile,
) -> Result<(Vec<Blake3Digest>, Vec<Blake3Digest>)> {
    let named_snapshots = collect_named_snapshots(store, authority, marks).await?;
    let reachable_chunks = collect_reachable_chunks(store, authority, &named_snapshots).await?;

    let mut unreferenced_snapshots = Vec::new();
    for obj in store.list("snapshots/").await? {
        if let Some(digest) = parse_digest_key(&obj.key, "snapshots/", ".snap") {
            if !named_snapshots.contains_key(&digest) {
                unreferenced_snapshots.push(digest);
            }
        }
    }

    let mut unreferenced_packlets = Vec::new();
    for obj in store.list("packlets/").await? {
        let Some(digest) = parse_digest_key(&obj.key, "packlets/", ".spack") else {
            continue;
        };
        let chunks = read_packlet_chunk_digests(store, authority.keys, &obj.key, &digest).await?;
        if !chunks.iter().any(|c| reachable_chunks.contains(c)) {
            unreferenced_packlets.push(digest);
        }
    }
    Ok((unreferenced_snapshots, unreferenced_packlets))
}

/// Snapshots named by accepted records, each with everything the records say about it.
type NamedSnapshots = BTreeMap<Blake3Digest, Vec<NamedSnapshot>>;

async fn collect_named_snapshots(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    marks: &LeaseMarksFile,
) -> Result<NamedSnapshots> {
    let mut named = Vec::new();
    let accept_lease = |key: &str, stored: &StoredRecord| {
        let found = authority.lease(key, stored)?;
        let workspace = found.record().workspace.clone();
        let mark = marks.mark(&workspace)?;
        let lease = authority.check_mark(&workspace, Some(found), mark)?;
        Ok(lease.map(|lease| lease.snapshot()))
    };
    let mut missing: BTreeSet<String> = marks.lease_keys().into_iter().collect();
    for key in list_records(store, "leases/").await? {
        named.extend(read_named(store, authority, &key, accept_lease).await?);
        missing.remove(&key);
    }
    if let Some(key) = missing.first() {
        let err = SpaceError::NotFound { key: key.clone() };
        return Err(gc_stopped(authority, key, &err));
    }
    for key in list_records(store, "roots/").await? {
        let accept = |key: &str, stored: &StoredRecord| {
            let root = authority.slice_root(key, stored)?;
            Ok(Some(NamedSnapshot::from(&root)))
        };
        named.extend(read_named(store, authority, &key, accept).await?);
    }
    for key in list_records(store, "quarantine/").await? {
        let accept = |key: &str, stored: &StoredRecord| {
            let record = authority.quarantine(key, stored)?;
            Ok(Some(NamedSnapshot::from(&record)))
        };
        named.extend(read_named(store, authority, &key, accept).await?);
    }
    let mut by_digest = NamedSnapshots::new();
    for snapshot in named {
        let digest = *snapshot.digest();
        by_digest.entry(digest).or_default().push(snapshot);
    }
    Ok(by_digest)
}

/// Keys of the sealed records below `prefix`.
pub(crate) async fn list_records(store: &dyn ObjectStore, prefix: &str) -> Result<Vec<String>> {
    let listed = store.list(prefix).await?;
    let keys = listed.into_iter().map(|meta| meta.key);
    Ok(keys.filter(|key| key.ends_with(".sealed")).collect())
}

/// Read the record at `key`, which was just listed, and return the snapshot it names.
async fn read_named(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    key: &str,
    accept: impl Fn(&str, &StoredRecord) -> Result<Option<NamedSnapshot>>,
) -> Result<Option<NamedSnapshot>> {
    let missing = || SpaceError::NotFound {
        key: key.to_owned(),
    };
    let accepted = match store.get_record(key).await {
        Ok(stored) => stored
            .ok_or_else(missing)
            .and_then(|stored| accept(key, &stored)),
        Err(e @ SpaceError::Storage { .. }) => return Err(e),
        Err(e) => Err(e),
    };
    accepted.map_err(|e| gc_stopped(authority, key, &e))
}

async fn collect_reachable_chunks(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    named_snapshots: &NamedSnapshots,
) -> Result<BTreeSet<Blake3Digest>> {
    let mut chunks = BTreeSet::new();
    for (digest, named_by) in named_snapshots {
        // The empty workspace has a digest but no object.
        if *digest == empty_workspace_digest() {
            continue;
        }
        let key = s3_keys::snapshot(digest);
        let Some(obj) = store.get(&key).await? else {
            continue;
        };
        for named in named_by {
            let bundle = open_named_snapshot(authority, named, &obj.bytes)
                .map_err(|e| gc_stopped(authority, &key, &e))?;
            add_chunks(&bundle, &mut chunks);
        }
    }
    let git_refs = s3_keys::git_refs_snap();
    let stored = match store.get_record(git_refs).await {
        Err(e @ SpaceError::Storage { .. }) => return Err(e),
        other => other.map_err(|e| gc_stopped(authority, git_refs, &e))?,
    };
    if let Some(stored) = stored {
        let bundle = authority
            .git_refs(&stored)
            .map_err(|e| gc_stopped(authority, git_refs, &e))?;
        add_chunks(&bundle, &mut chunks);
    }
    Ok(chunks)
}

fn add_chunks(bundle: &SnapshotBundle, chunks: &mut BTreeSet<Blake3Digest>) {
    for entry in bundle.directories.values().flatten() {
        if let InodePayload::SingleChunk { blake3 } = entry.payload {
            chunks.insert(blake3);
        }
    }
    for chunk_ref in bundle.manifests.values().flatten() {
        chunks.insert(chunk_ref.blake3);
    }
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

/// Rebuild the member key of `authority` and check that its grant is for this key.
pub(crate) fn lock_signer(authority: &WorkerLockAuthority) -> Result<HybridSigningKeyPair> {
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
    let signer = HybridSigningKeyPair::from_seeds(*ml_seed, *ed_seed)?;
    if *signer.public_key() != authority.grant.member_public_key {
        return Err(SpaceError::Unauthorized {
            reason: "worker lock signer public key does not match grant.member_public_key".into(),
        });
    }
    Ok(signer)
}

fn parse_digest_key(key: &str, prefix: &str, suffix: &str) -> Option<Blake3Digest> {
    let hex = key.strip_prefix(prefix)?.strip_suffix(suffix)?;
    Blake3Digest::from_hex(hex).ok()
}
