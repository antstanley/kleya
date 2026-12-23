//! The record that replaces every access record a machine with the root key knows.

use super::{AccessHeads, VerifiedAccess};
use crate::{
    crypto::{
        access::{seal_delivery, seal_details, SpaceAccessBody},
        HybridSigningKeyPair, SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    limits::{ACCESS_LEASES_MAX, ACCESS_MEMBERS_MAX, AEAD_KEY_BYTES, KEY_GENERATIONS_MAX},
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
    /// The store's time, read last.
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
        let read: Vec<KeyId> = reading.records.iter().map(|r| r.key_id).collect();
        if !heads.are_exactly(&read) {
            return Err(SpaceError::AccessChanged);
        }
        if reading.undelivered_total > 0 && !change.allow_undelivered {
            return Err(SpaceError::Validation {
                reason: format!(
                    "{} live members could not get the new keys",
                    reading.undelivered_total
                ),
            });
        }
        let keys = SpaceDomainKeys::derive_from_master(master_key, key_id);
        let replaces = join_replaced(heads)?;
        let mut revocations = join_revocations(heads);
        if let Some(member) = change.revoked {
            revocations.push(MemberRevocation {
                member: keys.endpoint_token(member),
                key_id,
                revoked_at: reading.store_time,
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
            key_id,
            issued_at: reading.store_time,
            revocations,
            deliveries: deliver(&keys, &space_id, &reading.members, change.revoked)?,
            details: seal_details(&keys, &space_id, &details)?,
            replaces,
        };
        assert!(body.revocations.len() <= body.replaces.len());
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

/// What each of `heads` lists, each ID once, and then `heads` themselves.
///
/// Every list has an ID after those that its record replaces, so the joined one has too.
fn join_replaced(heads: &AccessHeads) -> Result<Vec<KeyId>> {
    let mut replaces = vec![KeyId::FIRST];
    let listed = heads.records().iter().flat_map(|r| &r.record().replaces);
    for key_id in listed {
        if !replaces.contains(key_id) {
            replaces.push(*key_id);
        }
    }
    replaces.extend(heads.records().iter().map(VerifiedAccess::key_id));
    if replaces.len() >= KEY_GENERATIONS_MAX {
        return Err(SpaceError::Validation {
            reason: format!(
                "this Space has had {KEY_GENERATIONS_MAX} key generations; copy its files to a \
                 new Space"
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
