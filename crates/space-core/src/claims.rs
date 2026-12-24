//! Claims: files in `shared/claims/` that exist once in a Space because the store decides who
//! creates them.
//!
//! Each claim is one [`ClaimRecord`] with an object of its own. [`ClaimManager`] reads and
//! replaces these objects. Every write names the object it replaces, or that there is none, so
//! of several hosts exactly one succeeds. Whether a stored record counts as a claim follows from
//! its state, its grant and the store's time ([`counts`]), never from another host.

use crate::{
    access::Revocations,
    authority::{put_record, seal_record, RecordAuthority, CLAIM_AAD},
    crypto::{s3_keys, sign_claim_record, HybridSigningKeyPair},
    error::{Result, SpaceError},
    limits::{CLAIM_BYTES_MAX, CLAIM_RECORD_BYTES_MAX, CLAIM_REUSE_LOCK_SECONDS},
    model::{
        Blake3Digest, ClaimName, ClaimRecord, ClaimState, GrantRole, SpaceGrant, WorkspaceName,
    },
    ports::{ObjectMeta, ObjectStore, PutCondition, StoredRecord},
    record_time::StoreTime,
};

/// Whether an accepted `record` is a claim at the store's time `now`: it is held, and its grant
/// is live and not revoked.
///
/// A record that was stored before its grant was revoked is still a valid record, so this looks
/// at the revocation again.
#[must_use]
pub fn counts(record: &ClaimRecord, access: &Revocations, now: u64) -> bool {
    record.state == ClaimState::Held
        && now < record.grant.expires_at
        && access.ended_at(&record.grant).is_none()
}

/// Whether `grant` allows changing and releasing a claim that is held for `workspace`.
///
/// A grant that is limited to workspaces allows it for these only.
#[must_use]
pub fn may_change(grant: &SpaceGrant, workspace: Option<&WorkspaceName>) -> bool {
    match workspace {
        Some(workspace) => grant.allows_workspace_write(workspace),
        None => grant.role == GrantRole::Writer && grant.workspaces.is_empty(),
    }
}

/// The workspace for which a host with `grant` claims: the first by name of those it has
/// `leased`, or else the first in its grant. `None` for an unlimited grant without a lease.
#[must_use]
pub fn claimant<'a>(
    grant: &'a SpaceGrant,
    leased: impl IntoIterator<Item = &'a WorkspaceName>,
) -> Option<&'a WorkspaceName> {
    let allowed = |workspace: &&WorkspaceName| grant.allows_workspace_write(workspace);
    let leased = leased.into_iter().filter(allowed).min();
    let claimant = leased.or_else(|| grant.workspaces.first());
    assert!(claimant.is_none_or(
        |workspace| grant.workspaces.is_empty() || grant.workspaces.contains(workspace)
    ));
    claimant
}

/// A claim record to be signed.
#[derive(Debug, Clone, Copy)]
pub struct ClaimDraft<'a> {
    /// Name of the file.
    pub name: &'a ClaimName,
    /// Workspace that holds the claim.
    pub workspace: Option<&'a WorkspaceName>,
    /// Whether the claim is held or released.
    pub state: ClaimState,
    /// Content of the file.
    pub content: &'a [u8],
}

/// The object at a claim's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredClaim {
    /// `ETag` that a write replacing the object has to match.
    pub etag: String,
    /// The store's modification time, in Unix seconds.
    pub stored_at_unix: u64,
    /// Digest of the object, which is unlike that of any other write. `None` if it was not read.
    pub digest: Option<Blake3Digest>,
    /// The record, or `None` for an object that does not pass as one.
    pub record: Option<ClaimRecord>,
}

impl StoredClaim {
    /// The record, if it counts as a claim at the store's time `now`.
    #[must_use]
    pub fn live(&self, access: &Revocations, now: u64) -> Option<&ClaimRecord> {
        let record = self.record.as_ref();
        record.filter(|record| counts(record, access, now))
    }

    /// Whether the object may only be replaced under `refs/git_lock.sealed`.
    ///
    /// A garbage collection may have listed it for deletion, and would delete what replaces it.
    #[must_use]
    pub const fn needs_git_lock(&self, now: u64) -> bool {
        now.saturating_sub(self.stored_at_unix) >= CLAIM_REUSE_LOCK_SECONDS
    }
}

/// A signed and sealed record that has not been sent yet.
#[derive(Debug, Clone)]
pub struct SignedClaim {
    record: ClaimRecord,
    body: Vec<u8>,
    signed_at: u64,
}

impl SignedClaim {
    /// Digest by which the object is recognised if the answer to its `PUT` is lost.
    #[must_use]
    pub fn digest(&self) -> Blake3Digest {
        Blake3Digest::hash(&self.body)
    }

    /// The record.
    #[must_use]
    pub const fn record(&self) -> &ClaimRecord {
        &self.record
    }
}

/// Reads and writes the claim records of one Space.
#[derive(Clone, Copy)]
pub struct ClaimManager<'a> {
    authority: RecordAuthority<'a>,
    store: &'a dyn ObjectStore,
}

impl<'a> ClaimManager<'a> {
    /// Construct a claim manager.
    #[must_use]
    pub const fn new(authority: RecordAuthority<'a>, store: &'a dyn ObjectStore) -> Self {
        Self { authority, store }
    }

    /// Ask the store for its time. Fails with `AccessChanged` if there is a newer access record.
    pub async fn time(&self) -> Result<StoreTime> {
        StoreTime::sample(self.store, self.authority.access).await
    }

    /// Read the object of the claim `name`, or `None` if there is none.
    pub async fn read(&self, name: &ClaimName) -> Result<Option<StoredClaim>> {
        let key = s3_keys::claim(self.authority.keys, name);
        let listed = self.store.list(&key).await?;
        match listed.into_iter().find(|meta| meta.key == key) {
            Some(meta) => self.read_listed(&meta).await,
            None => Ok(None),
        }
    }

    /// Read a listed object. `None` if it is gone by now.
    ///
    /// An object that is not a claim record of this Space at its own key is returned without a
    /// record. Only a failure of the store is an error.
    pub async fn read_listed(&self, meta: &ObjectMeta) -> Result<Option<StoredClaim>> {
        let refused = StoredClaim {
            etag: meta.etag.clone(),
            stored_at_unix: meta.stored_at_unix,
            digest: None,
            record: None,
        };
        // Anyone with access to the bucket can put a large object there.
        if meta.size == 0 || meta.size > CLAIM_RECORD_BYTES_MAX {
            return Ok(Some(refused));
        }
        match self.store.get_record(&meta.key).await {
            Ok(Some(stored)) => Ok(Some(StoredClaim {
                digest: Some(Blake3Digest::hash(&stored.bytes)),
                record: self.accept(&meta.key, &stored),
                etag: stored.etag,
                stored_at_unix: stored.stored_at_unix,
            })),
            Ok(None) => Ok(None),
            Err(SpaceError::RecordTimeRejected { .. } | SpaceError::Serialization { .. }) => {
                Ok(Some(refused))
            }
            Err(err) => Err(err),
        }
    }

    fn accept(&self, key: &str, stored: &StoredRecord) -> Option<ClaimRecord> {
        match self.authority.claim(key, stored) {
            Ok(accepted) => Some(accepted.into_record()),
            Err(err) => {
                tracing::debug!(key, error = %err, "not a claim");
                None
            }
        }
    }

    /// Sign and seal `draft` to replace the object `over`, or to be the first at its key.
    pub fn sign(
        &self,
        signer: &HybridSigningKeyPair,
        grant: &SpaceGrant,
        draft: &ClaimDraft<'_>,
        time: StoreTime,
        over: Option<&StoredClaim>,
    ) -> Result<SignedClaim> {
        if draft.content.len() > CLAIM_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "claim",
                bytes: draft.content.len(),
                max: CLAIM_BYTES_MAX,
            });
        }
        if !may_change(grant, draft.workspace) {
            let holder = draft
                .workspace
                .map_or("the whole Space", WorkspaceName::as_str);
            return Err(SpaceError::Unauthorized {
                reason: format!("the SpaceGrant does not allow a claim for '{holder}'"),
            });
        }
        let key = s3_keys::claim(self.authority.keys, draft.name);
        let before = over.and_then(|over| over.record.as_ref());
        let not_before = before.map(|record| record.claimed_at);
        let record = sign_claim_record(
            signer,
            self.authority.space_id,
            draft.name.clone(),
            draft.workspace.cloned(),
            draft.state,
            draft.content,
            time.date_record(&key, Some(grant), not_before)?,
            grant.clone(),
        )?;
        let body = seal_record(self.authority.keys, CLAIM_AAD, &record)?;
        if body.len() as u64 > CLAIM_RECORD_BYTES_MAX {
            return Err(SpaceError::Validation {
                reason: "the SpaceGrant names too many workspaces for a claim record".into(),
            });
        }
        assert!(before.is_none_or(|before| record.claimed_at >= before.claimed_at));
        Ok(SignedClaim {
            record,
            body,
            signed_at: time.unix(),
        })
    }

    /// Store `claim` in place of `over`, or as the first object at its key.
    ///
    /// `AlreadyExists` and `PreconditionFailed` mean that the store has another object. After
    /// `Storage` the record may be stored, or may still arrive. The caller holds
    /// `refs/git_lock.sealed` if [`StoredClaim::needs_git_lock`] says so.
    pub async fn put(&self, claim: SignedClaim, over: Option<&StoredClaim>) -> Result<StoredClaim> {
        let key = s3_keys::claim(self.authority.keys, &claim.record.name);
        let condition = over.map_or(PutCondition::IfNoneMatchStar, |over| {
            PutCondition::IfMatch(over.etag.clone())
        });
        let digest = claim.digest();
        let etag = put_record(self.store, &key, claim.body, condition).await?;
        assert!(over.is_none_or(|over| over.etag != etag));
        Ok(StoredClaim {
            etag,
            stored_at_unix: claim.signed_at,
            digest: Some(digest),
            record: Some(claim.record),
        })
    }
}
