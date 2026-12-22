//! One-shot, unmounted `kleya-spaced worker` operations (`init`, `gc`, `recover`,
//! `verify-commit`).
//!
//! Reads one [`WorkerRequest`] JSON document from stdin and writes one [`WorkerResponse`]
//! JSON document to stdout so the `kleya` CLI never links `aws-sdk-s3` or `redb`.

use crate::{
    gc::run_gc,
    lease_marks::LeaseMarksFile,
    records::{
        put_sealed, read_commit_object, read_manifest, verify_commit_object, S3CommitRecords,
        MANIFEST_AAD,
    },
    recover::{recover_check, recover_copied, RecoverContext},
    repair::{plan_lease_repair, repair_lease, RepairRequest},
    run::default_state_dir,
    service::{build_object_store, error_code},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    authority::RecordAuthority,
    crypto::{s3_keys, verify_space_manifest, AttachSubkeys, HybridSigningKeyPair},
    limits::{ED25519_SEED_BYTES, ML_DSA_65_SEED_BYTES},
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse, WORKER_REQUEST_BYTES_MAX},
        SpaceConfig, SpaceManifest, StoreCopyWindow,
    },
    ports::{ObjectStore, PutCondition},
    Result, SpaceError,
};
use std::{path::Path, sync::Arc};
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
    #[allow(clippy::disallowed_methods)] // The JSON reply, which kleya reads.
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
            let marks = opened.marks(state_dir)?;
            let (store, authority) = (opened.store.as_ref(), opened.authority());
            run_gc(store, authority, &marks, dry_run, lock.as_deref()).await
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
            accept_loss,
            apply,
        } => {
            let opened = OpenedSpace::open(&config, &subkeys, store).await?;
            let context = opened.recover_context(state_dir)?;
            let request = RepairRequest {
                workspace: &authority.workspace,
                given: mark,
                accept_loss,
            };
            match apply {
                None => plan_lease_repair(&context, &request).await,
                Some(plan) => repair_lease(&context, &request, &authority, &plan).await,
            }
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

/// `text` with its control characters written as escapes.
///
/// Anyone who can write to the bucket chooses its keys, and messages with them reach a terminal.
pub(crate) fn escape_control(text: &str) -> String {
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

/// Keys of the sealed records below `prefix`.
pub(crate) async fn list_records(store: &dyn ObjectStore, prefix: &str) -> Result<Vec<String>> {
    let listed = store.list(prefix).await?;
    let keys = listed.into_iter().map(|meta| meta.key);
    Ok(keys.filter(|key| key.ends_with(".sealed")).collect())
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
