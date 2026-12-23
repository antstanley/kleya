//! The record that replaces every access record a machine with the root key knows.

use super::{AccessHeads, AccessRecovery, VerifiedAccess};
use crate::{
    crypto::{
        access::{seal_delivery, seal_details, SpaceAccessBody},
        HybridSigningKeyPair, SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    limits::{
        ACCESS_LEASES_MAX, ACCESS_MEMBERS_MAX, ACCESS_REVOCATIONS_MAX, AEAD_KEY_BYTES,
        KEY_GENERATIONS_MAX,
    },
    model::{
        AccessDetails, AccessLease, AccessMember, IrohEndpointId, KeyDelivery, KeyId,
        MemberRevocation, SpaceAccess, SpaceId, UndeliveredMember,
    },
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};

/// Everything that `access-read` found, on which the next record is based.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessReading {
    /// The records that are left; several while they are in conflict.
    pub records: Vec<SpaceAccess>,
    /// `ETag` of `access.signed`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub etag: Option<String>,
    /// The store's time, read last. In a search, the last second before anything was read.
    pub store_time: u64,
    /// Live members, at most `ACCESS_MEMBERS_MAX`.
    pub members: Vec<AccessMember>,
    /// Number of live members.
    pub members_total: usize,
    /// Members that cannot get keys, at most `ACCESS_MEMBERS_MAX`.
    pub undelivered: Vec<UndeliveredMember>,
    /// Number of members that cannot get keys.
    pub undelivered_total: usize,
    /// Marks for the details of the next record.
    pub leases: Vec<AccessLease>,
}

/// What the operator asked for.
#[derive(Debug, Clone, Copy, Default)]
pub struct AccessChange<'a> {
    /// Member to revoke, or `None` to change the keys only.
    pub revoked: Option<&'a IrohEndpointId>,
    /// Publish although live members cannot get keys.
    pub allow_undelivered: bool,
}

/// An unsigned record that replaces all of an [`AccessHeads`].
pub struct NextAccess {
    body: SpaceAccessBody,
    leases_left_out: Vec<AccessLease>,
}

/// What makes one kind of record differ from another.
struct Additions {
    /// Every generation that the record replaces.
    replaces: Vec<KeyId>,
    /// Its own revocations.
    entries: Vec<MemberRevocation>,
    deliveries: Vec<KeyDelivery>,
}

impl NextAccess {
    /// Put together the record that follows `heads`, based on what `reading` found for them.
    ///
    /// Fails if a live member could not get keys, unless `change` allows that, and when the
    /// Space has had `KEY_GENERATIONS_MAX` generations.
    pub fn prepare(
        space_id: SpaceId,
        master_key: &[u8; AEAD_KEY_BYTES],
        heads: &AccessHeads,
        reading: &AccessReading,
        change: AccessChange<'_>,
    ) -> Result<Self> {
        Self::with_id(
            KeyId::random()?,
            space_id,
            master_key,
            heads,
            reading,
            change,
        )
    }

    pub(super) fn with_id(
        key_id: KeyId,
        space_id: SpaceId,
        master_key: &[u8; AEAD_KEY_BYTES],
        heads: &AccessHeads,
        reading: &AccessReading,
        change: AccessChange<'_>,
    ) -> Result<Self> {
        if reading.undelivered_total > 0 && !change.allow_undelivered {
            return Err(SpaceError::Validation {
                reason: format!(
                    "{} live members could not get the new keys",
                    reading.undelivered_total
                ),
            });
        }
        let keys = SpaceDomainKeys::derive_from_master(master_key, key_id);
        let entry = change.revoked.map(|member| MemberRevocation {
            member: Some(keys.endpoint_token(member)),
            key_id,
            revoked_at: reading.store_time,
        });
        let additions = Additions {
            replaces: join_replaced(heads, &[])?,
            entries: entry.into_iter().collect(),
            deliveries: deliver(&keys, &space_id, &reading.members, change.revoked)?,
        };
        Self::assemble(&keys, space_id, master_key, (heads, reading), additions)
    }

    /// Put together the record that carries out `recovery` after `heads`, based on what
    /// `reading` found for them. It ends every grant, so it delivers its keys to nobody.
    ///
    /// The grants end at `reading.store_time`, which must be before the search began to read:
    /// what is stored later was not shown to the owner and does not count.
    ///
    /// Fails when the Space has had `KEY_GENERATIONS_MAX` generations with those that were
    /// found, and while more records are in conflict than one can replace: one of those that are
    /// left out could be taken for lost.
    pub fn prepare_recovery(
        space_id: SpaceId,
        master_key: &[u8; AEAD_KEY_BYTES],
        heads: &AccessHeads,
        reading: &AccessReading,
        recovery: AccessRecovery<'_>,
    ) -> Result<Self> {
        let key_id = KeyId::random()?;
        Self::recovery_with_id(key_id, space_id, master_key, heads, reading, recovery)
    }

    pub(super) fn recovery_with_id(
        key_id: KeyId,
        space_id: SpaceId,
        master_key: &[u8; AEAD_KEY_BYTES],
        heads: &AccessHeads,
        reading: &AccessReading,
        recovery: AccessRecovery<'_>,
    ) -> Result<Self> {
        if heads.left_out() > 0 {
            return Err(SpaceError::Validation {
                reason: "too many access records are in conflict; run `kleya space rotate-keys` \
                         until there is no conflict"
                    .into(),
            });
        }
        recovery.check_removed(reading.store_time)?;
        let keys = SpaceDomainKeys::derive_from_master(master_key, key_id);
        let replaces = join_replaced(heads, recovery.found)?;
        recovery.check_room(replaces.len(), join_revocations(heads).len())?;
        let additions = Additions {
            replaces,
            entries: recovery.entries(&keys, key_id, reading.store_time),
            deliveries: Vec::new(),
        };
        Self::assemble(&keys, space_id, master_key, (heads, reading), additions)
    }

    fn assemble(
        keys: &SpaceDomainKeys,
        space_id: SpaceId,
        master_key: &[u8; AEAD_KEY_BYTES],
        (heads, reading): (&AccessHeads, &AccessReading),
        additions: Additions,
    ) -> Result<Self> {
        let read: Vec<KeyId> = reading.records.iter().map(|r| r.key_id).collect();
        if !heads.are_exactly(&read) {
            return Err(SpaceError::AccessChanged);
        }
        let replaces = additions.replaces;
        let mut revocations = join_revocations(heads);
        revocations.extend(additions.entries);
        if revocations.len() > ACCESS_REVOCATIONS_MAX {
            return Err(SpaceError::Validation {
                reason: format!(
                    "the access records together have more than {ACCESS_REVOCATIONS_MAX} \
                     revocations; copy the files of this Space to a new one"
                ),
            });
        }
        let mut leases = reading.leases.clone();
        let leases_left_out = leases.split_off(leases.len().min(ACCESS_LEASES_MAX));
        let older_keys_b64 = replaces.iter().map(|older| {
            let older = SpaceDomainKeys::derive_from_master(master_key, *older);
            B64.encode(older.k_obj_root)
        });
        let details = AccessDetails {
            older_keys_b64: older_keys_b64.collect(),
            leases,
        };
        details.validate(&replaces)?;
        let body = SpaceAccessBody {
            version: 1,
            space_id,
            key_id: keys.key_id,
            issued_at: reading.store_time,
            revocations,
            deliveries: additions.deliveries,
            details: seal_details(keys, &space_id, &details)?,
            replaces,
        };
        assert!(!body.replaces.contains(&body.key_id));
        assert!(body
            .revocations
            .iter()
            .all(|entry| { entry.key_id == body.key_id || body.replaces.contains(&entry.key_id) }));
        Ok(Self {
            body,
            leases_left_out,
        })
    }

    /// Generation that the record starts.
    #[must_use]
    pub const fn key_id(&self) -> KeyId {
        self.body.key_id
    }

    /// Marks for which the details have no room.
    #[must_use]
    pub fn leases_left_out(&self) -> &[AccessLease] {
        &self.leases_left_out
    }

    /// Sign the record.
    pub fn sign(self, root_signer: &HybridSigningKeyPair) -> Result<VerifiedAccess> {
        VerifiedAccess::sign(root_signer, self.body)
    }

    /// Take the record with `signature` in place of a real one.
    #[cfg(test)]
    pub(super) fn trust(self, signature: crate::model::HybridSignature) -> VerifiedAccess {
        VerifiedAccess::trusted(self.body.signed(signature))
    }
}

/// The generations of `heads`, and then those that were `found` without a record. No known record
/// was made from one of these, or it would list it.
fn join_replaced(heads: &AccessHeads, found: &[KeyId]) -> Result<Vec<KeyId>> {
    let mut replaces = heads.generations();
    for key_id in found {
        if replaces.contains(key_id) {
            return Err(SpaceError::Validation {
                reason: format!("generation {key_id} is not lost, or was named twice"),
            });
        }
        replaces.push(*key_id);
    }
    if replaces.len() >= KEY_GENERATIONS_MAX {
        let lost = if found.is_empty() {
            ""
        } else {
            ", and what was stored under the lost ones cannot be opened again"
        };
        return Err(SpaceError::Validation {
            reason: format!(
                "this Space has had {KEY_GENERATIONS_MAX} key generations{lost}; copy its files \
                 to a new Space"
            ),
        });
    }
    Ok(replaces)
}

/// The revocations of the records that are replaced, each once.
fn join_revocations(heads: &AccessHeads) -> Vec<MemberRevocation> {
    let mut joined: Vec<MemberRevocation> = Vec::new();
    for entry in heads.records().iter().flat_map(|r| &r.record().revocations) {
        if !joined.contains(entry) {
            joined.push(*entry);
        }
    }
    joined
}

/// Seal the new keys for every member that can receive them.
fn deliver(
    keys: &SpaceDomainKeys,
    space_id: &SpaceId,
    members: &[AccessMember],
    revoked: Option<&IrohEndpointId>,
) -> Result<Vec<KeyDelivery>> {
    let mut deliveries = Vec::new();
    for member in members {
        let (Some(digest), Some(encaps_key)) =
            (member.member_keys_digest, &member.mlkem768_encaps_key_b64)
        else {
            continue;
        };
        if revoked == Some(&member.endpoint_id) {
            continue;
        }
        let endpoint = &member.endpoint_id;
        deliveries.push(seal_delivery(keys, space_id, endpoint, digest, encaps_key)?);
    }
    assert!(deliveries.len() <= ACCESS_MEMBERS_MAX);
    Ok(deliveries)
}
