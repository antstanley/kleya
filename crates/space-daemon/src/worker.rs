//! One-shot, unmounted `kleya-spaced worker` operations (`init-check`, `init`, `gc`, `recover`,
//! `members`, `revoke`, `rotate-keys`, `verify-commit`, and `raise-format` before a grant).
//!
//! Reads one [`WorkerRequest`] JSON document from stdin and writes one [`WorkerResponse`]
//! JSON document to stdout so the `kleya` CLI never links `aws-sdk-s3` or `redb`.

use crate::local_store::place_err;
use crate::{
    gc::run_gc,
    prefix::{first_in_use, state_for},
    records::{
        open_manifest, put_sealed, read_commit_object, verify_commit_object, CommitVerdict,
        S3CommitRecords, MANIFEST_AAD,
    },
    recover::{recover_check, recover_copied},
    repair::{plan_lease_repair, repair_lease, RepairRequest},
    root_repair::{plan_root_repair, repair_roots, RootRepairRequest},
    service::{build_object_store, error_code},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_ipc::{spaces_state_dir_beside, ProgramPlace};
use space_core::{
    crypto::{s3_keys, verify_space_manifest, AttachSubkeys, HybridSigningKeyPair},
    limits::{
        ED25519_SEED_BYTES, INIT_READ_BACK_SECONDS, INIT_UPLOAD_SECONDS, ML_DSA_65_SEED_BYTES,
    },
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse, WORKER_REQUEST_BYTES_MAX},
        InitState, SpaceConfig, SpaceManifest,
    },
    ports::{ObjectStore, PutCondition},
    Result, SpaceError,
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

mod access;
mod format;
mod generations;
mod open;
mod search;
mod survey;
mod writers;

use access::{access_read, access_replace, decode_branches, AccessContext, Replacement};
use format::{may_harm, FormatRule};
use open::{check_root_key, OpenedSpace, WatchedStore};
use search::{access_search, SearchRequest};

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
    let res = match state_dir_for(std::env::var_os("KLEYA_RUNTIME_DIR")) {
        Ok(state_dir) => execute_worker(req, None, &state_dir).await,
        Err(err) => Err(err),
    };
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

/// Where the daemon of the Space keeps its lease marks. `kleya` hands on its `KLEYA_RUNTIME_DIR`.
fn state_dir_for(runtime_dir: Option<OsString>) -> Result<PathBuf> {
    spaces_state_dir_beside(Path::new(&runtime_dir.unwrap_or_default())).map_err(place_err)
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
    if matches!(
        req,
        WorkerRequest::InitCheck { .. } | WorkerRequest::Init { .. }
    ) {
        return run_init_request(&req, store).await;
    }
    let format = FormatRule::of(&req, state_dir)?;
    let (config, subkeys) = req.space();
    check_root_key(config, subkeys)?;
    let store = build_object_store(config, subkeys, store).await?;
    if let WorkerRequest::RaiseFormat { record, .. } = req {
        let record = record.map(|record| *record);
        return format.raise(store.as_ref(), record).await;
    }
    let store = Arc::new(WatchedStore::new(store, format));
    if !may_harm(&req) {
        return run_request(req, store, state_dir).await;
    }
    // Before anything is read that this program would take for damaged, or the lock is taken.
    store.check_format().await?;
    let outcome = Box::pin(run_request(req, Arc::clone(&store), state_dir)).await;
    store.explain(outcome).await
}

/// Execute a request that begins with the access record.
async fn run_request(
    req: WorkerRequest,
    store: Arc<WatchedStore>,
    state_dir: &Path,
) -> Result<WorkerResponse> {
    match req {
        WorkerRequest::AccessRead {
            config,
            subkeys,
            branches,
            copy,
            with_members,
            revoked,
        } => {
            let context = AccessContext::open(&config, &subkeys, &branches, store, state_dir)?;
            access_read(&context, copy.map(|copy| *copy), with_members, revoked).await
        }
        WorkerRequest::AccessSearch {
            config,
            subkeys,
            branches,
            copy,
            candidates,
            removed,
        } => {
            let context = AccessContext::open(&config, &subkeys, &branches, store, state_dir)?;
            let request = SearchRequest {
                copy: copy.map(|copy| *copy),
                candidates: decode_branches(&candidates)?,
                removed: &removed,
            };
            Box::pin(access_search(&context, request)).await
        }
        WorkerRequest::AccessReplace {
            config,
            subkeys,
            branches,
            record,
            if_match,
            authority,
            allow_undelivered,
        } => {
            let context = AccessContext::open(&config, &subkeys, &branches, store, state_dir)?;
            let replacement = Replacement {
                record: *record,
                if_match,
                authority: *authority,
                allow_undelivered,
            };
            access_replace(&context, replacement).await
        }
        other => {
            let (config, subkeys) = other.space();
            match OpenedSpace::open(config, subkeys, store).await? {
                Err(access_changed) => Ok(access_changed),
                Ok(opened) => {
                    let outcome = run_opened(&opened, &other, state_dir).await;
                    opened.explain(outcome).await
                }
            }
        }
    }
}

/// Execute a request that works with the records of an opened Space.
async fn run_opened(
    opened: &OpenedSpace<'_>,
    req: &WorkerRequest,
    state_dir: &Path,
) -> Result<WorkerResponse> {
    match req {
        WorkerRequest::Gc { dry_run, lock, .. } => {
            let (marks, authority) = (opened.marks(state_dir)?, opened.authority());
            let (store, lock) = (opened.store.as_ref(), lock.as_deref());
            run_gc(store, authority, &marks, *dry_run, lock).await
        }
        WorkerRequest::VerifyCommit { repo_path, rev, .. } => {
            run_verify_commit(opened, Path::new(repo_path), rev).await
        }
        WorkerRequest::RecoverCheck { .. } => {
            recover_check(&opened.recover_context(state_dir)?).await
        }
        WorkerRequest::RecoverCopied {
            manifest, if_match, ..
        } => {
            let context = opened.recover_context(state_dir)?;
            recover_copied(&context, manifest, if_match).await
        }
        WorkerRequest::RecoverLease {
            authority,
            mark,
            accept_loss,
            apply,
            ..
        } => {
            let context = opened.recover_context(state_dir)?;
            let request = RepairRequest {
                workspace: &authority.workspace,
                given: *mark,
                accept_loss: *accept_loss,
            };
            match apply {
                None => plan_lease_repair(&context, &request).await,
                Some(plan) => repair_lease(&context, &request, authority, plan).await,
            }
        }
        WorkerRequest::RecoverRoots {
            authority,
            marks,
            accept_loss,
            apply,
            ..
        } => {
            let context = opened.recover_context(state_dir)?;
            let request = RootRepairRequest {
                given: *marks,
                accept_loss: *accept_loss,
            };
            match apply {
                None => plan_root_repair(&context, &request).await,
                Some(plan) => repair_roots(&context, &request, authority, plan).await,
            }
        }
        WorkerRequest::InitCheck { .. }
        | WorkerRequest::Init { .. }
        | WorkerRequest::AccessRead { .. }
        | WorkerRequest::AccessSearch { .. }
        | WorkerRequest::AccessReplace { .. }
        | WorkerRequest::RaiseFormat { .. } => Err(SpaceError::Validation {
            reason: "this request does not start from the current access record".into(),
        }),
    }
}

/// Execute a request of `kleya space init`, which begins without an access record.
async fn run_init_request(
    req: &WorkerRequest,
    store: Option<&Arc<dyn ObjectStore>>,
) -> Result<WorkerResponse> {
    let (config, subkeys) = req.space();
    match req {
        WorkerRequest::InitCheck { is_repeat, .. } => {
            run_init_check(config, subkeys, *is_repeat, store).await
        }
        WorkerRequest::Init { manifest, .. } => run_init(config, manifest, subkeys, store).await,
        _ => Err(SpaceError::Validation {
            reason: "this request is not one of `kleya space init`".into(),
        }),
    }
}

/// Say what is in the prefix, without a change to it.
async fn run_init_check(
    config: &SpaceConfig,
    subkeys: &AttachSubkeys,
    is_repeat: bool,
    store_override: Option<&Arc<dyn ObjectStore>>,
) -> Result<WorkerResponse> {
    check_root_key(config, subkeys)?;
    let store = build_object_store(config, subkeys, store_override).await?;
    let (state, found) = if is_repeat {
        state_for(store.as_ref(), &config.space_id, subkeys).await?
    } else {
        let found = first_in_use(store.as_ref()).await?;
        let state = found.map_or(InitState::Empty, |_| InitState::Occupied);
        (state, found)
    };
    assert!(state.fits(found));
    Ok(WorkerResponse::InitState { state, found })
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
    let store = store.as_ref();
    let put = put_sealed(
        store,
        &subkeys.domain_keys,
        s3_keys::manifest(),
        MANIFEST_AAD,
        manifest,
        PutCondition::IfNoneMatchStar,
    );
    let put = tokio::time::timeout(Duration::from_secs(INIT_UPLOAD_SECONDS), put);
    let failure = match put.await {
        Ok(Ok(_)) => return Ok(WorkerResponse::Ok),
        Ok(Err(err)) => err,
        Err(_) => unconfirmed(format!(
            "the upload took longer than {INIT_UPLOAD_SECONDS} s"
        )),
    };
    let look = after_unconfirmed(store, manifest, subkeys);
    let look = tokio::time::timeout(Duration::from_secs(INIT_READ_BACK_SECONDS), look);
    let read_back = match look.await {
        Ok(Ok(Some(answer))) => return Ok(answer),
        Ok(Ok(None)) if matches!(failure, SpaceError::Storage { .. }) => return Err(failure),
        Ok(Ok(None)) => return Err(unconfirmed(failure.to_string())),
        Ok(Err(err)) => format!("also failed: {err}"),
        Err(_) => format!("took longer than {INIT_READ_BACK_SECONDS} s"),
    };
    let reason = format!("{failure}; reading it back {read_back}");
    Err(unconfirmed(reason))
}

/// The error of an upload of which nobody knows whether it is stored.
fn unconfirmed(reason: String) -> SpaceError {
    SpaceError::storage("object-store", std::io::Error::other(reason))
}

/// What is stored after an upload of `sent` that the store did not confirm: nothing, or a
/// manifest that decides the answer.
///
/// The store can have refused the repetition of a request that had succeeded, so a manifest of
/// the same root key counts as stored.
async fn after_unconfirmed(
    store: &dyn ObjectStore,
    sent: &SpaceManifest,
    subkeys: &AttachSubkeys,
) -> Result<Option<WorkerResponse>> {
    let Some(object) = store.get(s3_keys::manifest()).await? else {
        return Ok(None);
    };
    let stored = open_manifest(&subkeys.domain_keys, &sent.space_id, &object.bytes);
    if stored.is_ok_and(|stored| has_same_settings(&stored, sent)) {
        return Ok(Some(WorkerResponse::Ok));
    }
    let (state, found) = state_for(store, &sent.space_id, subkeys).await?;
    let is_there = matches!(state, InitState::Complete | InitState::Occupied);
    Ok(is_there.then_some(WorkerResponse::InitState { state, found }))
}

/// Whether two manifests differ at most in when they were made.
fn has_same_settings(one: &SpaceManifest, other: &SpaceManifest) -> bool {
    let settings = |manifest: &SpaceManifest| (manifest.vcs, manifest.default_ignore.clone());
    settings(one) == settings(other)
}

async fn run_verify_commit(
    opened: &OpenedSpace<'_>,
    repo_path: &Path,
    rev: &str,
) -> Result<WorkerResponse> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let place = ProgramPlace {
        home,
        mountpoint: None,
    };
    let raw = read_commit_object(&place, repo_path, rev).await?;
    let authority = opened.authority();
    let records = S3CommitRecords {
        store: opened.store.as_ref(),
        authority,
    };
    let verdict = verify_commit_object(
        &raw,
        &authority.space_id,
        authority.root_public_key,
        authority.revocations(),
        &records,
    )
    .await?;
    Ok(match verdict {
        CommitVerdict::Verified { cert_id, author } => WorkerResponse::CommitVerified {
            verified: true,
            cert_id,
            author,
        },
        CommitVerdict::NotVerified { reason } => WorkerResponse::CommitNotVerified { reason },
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

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_ipc::spaces_state_dir;

    #[test]
    fn lease_marks_are_those_of_the_daemons_that_kleya_uses() {
        let node = state_dir_for(Some("/run/kleya".into())).unwrap();
        assert_eq!(node, Path::new("/var/lib/kleya/spaces"));
        for other in [None, Some("".into()), Some("/tmp/run".into())] {
            assert_eq!(
                state_dir_for(other).unwrap(),
                spaces_state_dir(false).unwrap()
            );
        }
    }
}
