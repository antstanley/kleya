//! What `kleya space recover --lost-record` asks its worker and is told.

use crate::{
    access::AccessReading,
    error::{Result, SpaceError},
    limits::ACCESS_REMOVED_MAX,
    model::{worker::LeaseFailureReason, Blake3Digest, IrohEndpointId, KeyId, WorkspaceName},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// A lost revocation that the owner remembers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovedMember {
    /// The member that had lost access.
    pub endpoint_id: IrohEndpointId,
    /// The store's time when it did. What it stored later does not count.
    pub revoked_at: u64,
}

impl RemovedMember {
    /// Check the number of `removed` members and that none occurs twice.
    pub fn validate_all(removed: &[Self]) -> Result<()> {
        if removed.len() > ACCESS_REMOVED_MAX {
            return Err(SpaceError::Validation {
                reason: format!("at most {ACCESS_REMOVED_MAX} removed members can be named"),
            });
        }
        let mut seen = BTreeSet::new();
        for member in removed {
            if !seen.insert(member.endpoint_id.to_hex()) {
                return Err(SpaceError::Validation {
                    reason: format!("{} is named twice as removed", member.endpoint_id),
                });
            }
        }
        Ok(())
    }
}

/// What is known about a generation that stored objects name and no access record lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GenerationProof {
    /// The request had no key for it.
    Untested,
    /// At least one object opens with its key, so the generation was in use.
    Opens,
    /// No object opens with its key. Its ID proves nothing.
    Fails,
}

/// One generation that stored objects name and no known access record lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnlistedGeneration {
    /// ID in the objects.
    pub key_id: KeyId,
    /// Whether anything opens.
    pub proof: GenerationProof,
    /// Number of objects that name the generation.
    pub objects: u64,
    /// The store's time of the oldest of them.
    pub first_stored_at: u64,
    /// The store's time of the newest of them.
    pub last_stored_at: u64,
    /// Key of the one that opened, or of the oldest.
    pub example: String,
}

/// A generation that was in use before a lease or root of an older one was stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overtaken {
    /// The newer generation.
    pub key_id: KeyId,
    /// The store's time of its first object.
    pub since: u64,
}

/// A stored lease or shared root, as it counts once every earlier grant has ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredWriting {
    /// Object key.
    pub key: String,
    /// Workspace of the lease. `None` for a shared root, and if a lease cannot be read.
    #[serde(deserialize_with = "Option::deserialize")]
    pub workspace: Option<WorkspaceName>,
    /// Host that wrote it, if it can be read.
    #[serde(deserialize_with = "Option::deserialize")]
    pub writer: Option<IrohEndpointId>,
    /// Whether the owner's own command wrote it, and no host.
    pub by_owner: bool,
    /// The store's time of the object.
    #[serde(deserialize_with = "Option::deserialize")]
    pub stored_at: Option<u64>,
    /// Epoch of the lease, or sequence number of the root.
    #[serde(deserialize_with = "Option::deserialize")]
    pub epoch: Option<u64>,
    /// Snapshot that it names.
    #[serde(deserialize_with = "Option::deserialize")]
    pub snapshot: Option<Blake3Digest>,
    /// Why it does not count, or `None` if it does.
    #[serde(deserialize_with = "Option::deserialize")]
    pub reason: Option<LeaseFailureReason>,
    /// Newest generation that was in use when it was stored, if it is of an older one. Its
    /// writer may have lost access by then.
    #[serde(deserialize_with = "Option::deserialize")]
    pub overtaken: Option<Overtaken>,
}

/// A host with stored records that will count although nothing shows that it had access when it
/// stored them: the lost record may have revoked it before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnprovenWriter {
    /// The host.
    pub endpoint_id: IrohEndpointId,
    /// Number of such records.
    pub objects: u64,
    /// The store's time of the newest of them.
    pub last_stored_at: u64,
    /// Object key of the newest.
    pub example: String,
}

/// Reply to `access-search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessFound {
    /// What the next record is based on. It has no members, because it ends every grant.
    pub reading: AccessReading,
    /// Unlisted generations, those with the oldest objects first, at most
    /// `ACCESS_UNLISTED_MAX`.
    pub unlisted: Vec<UnlistedGeneration>,
    /// Number of unlisted generations.
    pub unlisted_total: u64,
    /// Keys of objects of the generations in `unlisted` of which nothing opens, at most
    /// `ACCESS_UNOPENED_KEYS_BYTES_MAX` bytes of them.
    pub unopened: Vec<String>,
    /// Number of such objects.
    pub unopened_total: u64,
    /// Objects of a kind that names a generation but that do not say which, at most
    /// `RECOVER_FAILURES_MAX`.
    pub unreadable: Vec<String>,
    /// Number of such objects.
    pub unreadable_total: u64,
    /// Every lease and shared root, at most `ACCESS_WRITINGS_MAX`. Those that cannot be read
    /// come last.
    pub writings: Vec<StoredWriting>,
    /// Number of leases and shared roots.
    pub writings_total: u64,
    /// Every host about whose records the owner has to decide, by its ID.
    pub unproven: Vec<UnprovenWriter>,
    /// Hosts that have access now, or may have it, as far as the bucket shows.
    pub hosts: Vec<IrohEndpointId>,
}

impl AccessFound {
    /// Generations that were in use, in the order in which their first objects were stored.
    #[must_use]
    pub fn proven(&self) -> Vec<KeyId> {
        let unlisted = self.unlisted.iter();
        let proven = unlisted.filter(|found| found.proof == GenerationProof::Opens);
        proven.map(|found| found.key_id).collect()
    }
}
