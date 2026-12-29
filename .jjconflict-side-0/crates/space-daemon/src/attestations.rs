//! Journal of commit attestations that have not reached the object store yet.
//!
//! An attestation is journaled before its signature is handed out, and removed once it is
//! stored. The journal is part of the encrypted local store, which is kept while anything waits
//! in it, like edits that have not been flushed.

use crate::{limits::ATTESTATION_JOURNAL_MAX, records::put_sealed};
use serde::{Deserialize, Serialize};
use space_core::{
    access::KnownAccess,
    authority::COMMIT_SIG_AAD,
    crypto::{s3_keys, SpaceDomainKeys},
    model::{Blake3Digest, CommitAttestation, IrohEndpointId, KeyId},
    ports::{ObjectStore, PutCondition},
    record_time::{attestation_too_late, StoreTime},
    Result, SpaceError,
};
use space_nfs::EncryptedLocalStore;
use tracing::warn;

/// Attestation waiting to be stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingAttestation {
    /// The signed attestation, stored unchanged.
    pub attestation: CommitAttestation,
    /// `expires_at` of its certificate, after which the store stops accepting it.
    pub cert_expires_at: u64,
    /// Member whose grant is in the certificate.
    pub member: IrohEndpointId,
    /// `revocations` of that grant. Any other revocation of the member ends it.
    pub revocations: Vec<KeyId>,
}

impl PendingAttestation {
    /// Object key under which the attestation is journaled and stored.
    #[must_use]
    pub fn key(&self, keys: &SpaceDomainKeys) -> String {
        s3_keys::commit_sig(keys, &self.attestation.payload_blake3)
    }
}

/// Journal `pending` durably. Refused when `ATTESTATION_JOURNAL_MAX` are waiting.
pub fn journal(
    local: &EncryptedLocalStore,
    keys: &SpaceDomainKeys,
    pending: &PendingAttestation,
) -> Result<()> {
    let key = pending.key(keys);
    let waiting = local.journal_keys()?;
    if waiting.len() >= ATTESTATION_JOURNAL_MAX && !waiting.contains(&key) {
        return Err(SpaceError::Validation {
            reason: format!(
                "{ATTESTATION_JOURNAL_MAX} commit attestations wait for the object store; \
                 reconnect before signing more commits"
            ),
        });
    }
    let raw = serde_json::to_vec(pending).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to encode journaled attestation: {e}"),
    })?;
    local.put_journal(&key, &raw)
}

/// Store every journaled attestation, and discard those that can no longer verify.
///
/// Calls `discard` with the payload digest of each one before it leaves the journal, so that the
/// caller knows of it even if this function fails or is cancelled later. Stops at the first
/// storage error; what is left stays in the journal.
pub async fn upload_journal(
    store: &dyn ObjectStore,
    keys: &SpaceDomainKeys,
    access: &KnownAccess,
    local: &EncryptedLocalStore,
    mut discard: impl FnMut(&Blake3Digest) + Send,
) -> Result<()> {
    for journal_key in local.journal_keys()? {
        let Some(raw) = local.get_journal(&journal_key)? else {
            continue;
        };
        let pending: PendingAttestation =
            serde_json::from_slice(&raw).map_err(|e| SpaceError::Serialization {
                reason: format!("failed to decode journaled attestation: {e}"),
            })?;
        let now = StoreTime::sample(store, access).await?.unix();
        let payload = pending.attestation.payload_blake3;
        let (member, listed) = (&pending.member, &pending.revocations);
        let revoked_at = access.revocations().ended_at_for(member, listed);
        if attestation_too_late(now, pending.cert_expires_at) {
            warn!(
                payload_blake3 = %payload,
                cert_expires_at = pending.cert_expires_at,
                "discarding a commit attestation whose certificate expired before it could be \
                 stored; sign the commit again"
            );
            discard(&payload);
        } else if let Some(revoked_at) = revoked_at.filter(|revoked_at| now > *revoked_at) {
            warn!(
                payload_blake3 = %payload,
                revoked_at,
                "discarding a commit attestation that was not stored before access to the Space \
                 was revoked; sign the commit again"
            );
            discard(&payload);
        } else {
            put_sealed(
                store,
                keys,
                &pending.key(keys),
                COMMIT_SIG_AAD,
                &pending.attestation,
                PutCondition::Unconditional,
            )
            .await?;
        }
        local.remove_journal(&journal_key)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{
        crypto::{sign_commit_attestation, HybridSigningKeyPair},
        fakes::{first_access, FakeClock, InMemoryObjectStore},
        model::{CommitVcs, WorkspaceName},
    };
    use std::sync::Arc;

    const EXPIRED: u64 = 1_760_000_000;

    fn pending(payload: &[u8]) -> PendingAttestation {
        let key = HybridSigningKeyPair::generate().unwrap();
        let attestation = sign_commit_attestation(
            &key,
            key.space_id(),
            WorkspaceName::new("agent-1").unwrap(),
            1,
            key.public_key().commit_cert_id().unwrap(),
            CommitVcs::Git,
            Blake3Digest::hash(payload),
            Blake3Digest::hash(b"signature"),
            None,
            EXPIRED - 1,
        );
        PendingAttestation {
            attestation: attestation.unwrap(),
            cert_expires_at: EXPIRED,
            member: IrohEndpointId::from_bytes([3; 32]),
            revocations: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_discarded_attestation_is_reported_even_if_the_store_fails_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let local = EncryptedLocalStore::open(dir.path(), [1; 32], 1024 * 1024).unwrap();
        let keys = SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST);
        let store = InMemoryObjectStore::new(Arc::new(FakeClock::new(EXPIRED + 301)));
        for payload in [b"one", b"two"] {
            journal(&local, &keys, &pending(payload)).unwrap();
        }
        let mut discarded = Vec::new();
        let access = first_access(&keys).known(None);
        let result = upload_journal(&store, &keys, &access, &local, |payload| {
            discarded.push(*payload);
            store.set_offline(true);
        });
        assert!(result.await.is_err());
        assert_eq!(discarded.len(), 1);
        let left = local.journal_keys().unwrap();
        assert_eq!(left.len(), 1);
        assert!(!left.contains(&s3_keys::commit_sig(&keys, &discarded[0])));
    }
}
