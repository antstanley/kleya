//! The access record that one host or machine follows.

use super::{AccessOrder, KnownAccess, Revocations, VerifiedAccess};
use crate::{
    crypto::{
        access::{member_keys_digest, open_access_details, open_delivery},
        kdf::GenerationKeys,
        MlKem768KeyPair, SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    model::{
        access::decode_key, AccessLease, HybridSigningPublicKey, IrohEndpointId, KeyId,
        SpaceAccess, SpaceGrant,
    },
    ports::PutCondition,
};

/// What `access.signed` was when it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredAccess {
    /// The store could not be reached.
    Unreachable,
    /// There is no such object.
    Absent,
    /// The object does not verify as an access record of this Space.
    Unusable {
        /// `ETag` of the object.
        etag: String,
        /// What is wrong with it.
        reason: String,
    },
    /// A verified record.
    Record {
        /// `ETag` of the object.
        etag: String,
        /// The record.
        record: VerifiedAccess,
    },
}

impl StoredAccess {
    /// `ETag` of the object, if there is one.
    #[must_use]
    pub fn etag(&self) -> Option<&str> {
        match self {
            Self::Unreachable | Self::Absent => None,
            Self::Unusable { etag, .. } | Self::Record { etag, .. } => Some(etag),
        }
    }

    /// The record, if it verified.
    #[must_use]
    pub const fn record(&self) -> Option<&VerifiedAccess> {
        match self {
            Self::Record { record, .. } => Some(record),
            Self::Unreachable | Self::Absent | Self::Unusable { .. } => None,
        }
    }

    /// Condition under which a write replaces exactly what was read.
    #[must_use]
    pub fn replace_condition(&self) -> PutCondition {
        self.etag().map_or(PutCondition::IfNoneMatchStar, |etag| {
            PutCondition::IfMatch(etag.to_owned())
        })
    }
}

/// What has to be done about the stored record before the state is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessStep {
    /// Nothing: the store has the record that is followed, or cannot be reached.
    Nothing,
    /// The object could not be used, and there is no copy to put in its place.
    WarnUnusable {
        /// What is wrong with the object.
        reason: String,
    },
    /// Save the record durably as the copy.
    Save,
    /// Store the copy again under this condition.
    PutBack(PutCondition),
    /// Keep the copy under `access-held/` as long as the conflict lasts.
    HoldAside,
}

/// Result of comparing the stored record with the copy.
#[derive(Debug)]
pub struct Acceptance {
    /// The record that is followed now.
    pub state: AccessState,
    /// What has to be done before `state` is used.
    pub step: AccessStep,
    /// Why nothing may be written or attached although `step` was done.
    pub refusal: Option<SpaceError>,
}

/// The access record that a host or machine follows, or none in the first generation.
///
/// While the stored record is in conflict with it, the revocations of both count.
#[derive(Debug, Clone)]
pub struct AccessState {
    record: Option<VerifiedAccess>,
    revocations: Revocations,
}

impl AccessState {
    fn following(record: Option<VerifiedAccess>, keys: &SpaceDomainKeys) -> Self {
        let revocations = Revocations::of_all(&record, keys);
        Self {
            record,
            revocations,
        }
    }

    /// The state of a machine whose records are not in conflict.
    pub(super) fn of_single(record: Option<VerifiedAccess>, keys: &SpaceDomainKeys) -> Self {
        Self::following(record, keys)
    }

    /// Decide which record to follow, given the saved `copy` and what the store has.
    ///
    /// `grant` is one that is presented now: it must name the generation in use after this step
    /// or one that it replaces, and no revocation may end it.
    #[must_use]
    pub fn accept(
        copy: Option<&VerifiedAccess>,
        stored: &StoredAccess,
        grant: Option<&SpaceGrant>,
        keys: &SpaceDomainKeys,
    ) -> Acceptance {
        let keep = |step| (copy.cloned(), step);
        let (record, step) = match (stored, copy) {
            (StoredAccess::Unreachable, _) | (StoredAccess::Absent, None) => {
                keep(AccessStep::Nothing)
            }
            (StoredAccess::Unusable { reason, .. }, None) => keep(AccessStep::WarnUnusable {
                reason: reason.clone(),
            }),
            (StoredAccess::Absent | StoredAccess::Unusable { .. }, Some(_)) => {
                keep(AccessStep::PutBack(stored.replace_condition()))
            }
            (StoredAccess::Record { record, .. }, _) => {
                match VerifiedAccess::compare(Some(record), copy) {
                    AccessOrder::Same => keep(AccessStep::Nothing),
                    AccessOrder::Newer => (Some(record.clone()), AccessStep::Save),
                    AccessOrder::Older => keep(AccessStep::PutBack(stored.replace_condition())),
                    AccessOrder::Conflict => keep(AccessStep::HoldAside),
                }
            }
        };
        let state = match &step {
            // Neither record knows the revocations of the other, so whoever one of them ends is
            // ended at once, and not only when a new record has replaced both.
            AccessStep::HoldAside => Self {
                revocations: Revocations::of_all(record.iter().chain(stored.record()), keys),
                record,
            },
            _ => Self::following(record, keys),
        };
        let refusal = if step == AccessStep::HoldAside {
            Some(conflict())
        } else {
            grant.and_then(|grant| state.admit(grant).err())
        };
        assert!(copy.is_none() || state.record.is_some());
        Acceptance {
            state,
            step,
            refusal,
        }
    }

    /// Check a grant that is presented now.
    pub fn admit(&self, grant: &SpaceGrant) -> Result<()> {
        self.revocations.check_grant(grant)?;
        if self.includes(&grant.key_id) {
            return Ok(());
        }
        Err(SpaceError::AccessRecordRejected {
            reason: format!(
                "the grant names key generation {}, which the stored access record does not \
                 have; the store holds an older record than the one the grant was made from",
                grant.key_id
            ),
        })
    }

    /// The record, or `None` in the first generation.
    #[must_use]
    pub const fn record(&self) -> Option<&VerifiedAccess> {
        self.record.as_ref()
    }

    /// Current key generation.
    #[must_use]
    pub fn key_id(&self) -> KeyId {
        self.record
            .as_ref()
            .map_or(KeyId::FIRST, VerifiedAccess::key_id)
    }

    /// Whether `key_id` is the current generation or one that it replaces.
    #[must_use]
    pub fn includes(&self, key_id: &KeyId) -> bool {
        *key_id == KeyId::FIRST || self.record.as_ref().is_some_and(|r| r.includes(key_id))
    }

    /// The revocations of the record, and of the stored one if the two are in conflict.
    #[must_use]
    pub const fn revocations(&self) -> &Revocations {
        &self.revocations
    }

    /// Bind the revocations to the object that `access.signed` is now.
    #[must_use]
    pub fn known(&self, etag: Option<String>) -> KnownAccess {
        KnownAccess::new(self.revocations.clone(), etag)
    }

    /// Give `held` the current generation and, for reading, every one that it replaces.
    ///
    /// Keys of another generation than the current one come from the delivery for `member`.
    /// Fails with `KeysNotDelivered` if there is none for its two keys.
    pub fn collect_keys(
        &self,
        held: &SpaceDomainKeys,
        member: &IrohEndpointId,
        signing_key: &HybridSigningPublicKey,
        kem: &MlKem768KeyPair,
    ) -> Result<SpaceDomainKeys> {
        let Some(record) = self.record.as_ref().map(VerifiedAccess::record) else {
            return Ok(held.clone());
        };
        let mut keys = if held.key_id == record.key_id {
            held.clone()
        } else {
            let token = held.endpoint_token(member);
            let digest = member_keys_digest(signing_key, &kem.encapsulation_key_b64())?;
            let missing = || SpaceError::KeysNotDelivered {
                key_id: record.key_id,
            };
            let delivery = record
                .deliveries
                .iter()
                .find(|d| d.member == token && d.member_keys_digest == digest)
                .ok_or_else(missing)?;
            let opened = open_delivery(kem, &record.space_id, &record.key_id, member, delivery);
            let new = opened.map_err(|_| missing())?;
            held.in_generation(
                record.key_id,
                &new.k_obj_root,
                &new.k_wire_psk,
                GenerationKeys::new(),
            )
        };
        let (older, _) = open_older(&keys, record)?;
        keys.add_generations(older);
        assert!(keys.holds(&KeyId::FIRST) && keys.key_id == record.key_id);
        Ok(keys)
    }
}

/// Open what the details of `record` hold: the keys of the generations that it replaces, and the
/// last good leases of revoked members.
pub(super) fn open_older(
    keys: &SpaceDomainKeys,
    record: &SpaceAccess,
) -> Result<(GenerationKeys, Vec<AccessLease>)> {
    let details = open_access_details(keys, record)?;
    let mut older = GenerationKeys::new();
    for (key_id, key) in record.replaces.iter().zip(&details.older_keys_b64) {
        older.insert(*key_id, decode_key(key)?);
    }
    assert_eq!(older.len(), record.replaces.len());
    Ok((older, details.leases.clone()))
}

/// Refusal of everything that writes or attaches while two records are in conflict.
pub(super) fn conflict() -> SpaceError {
    SpaceError::AccessRecordRejected {
        reason: "two access records are in conflict, because neither was made from the other; \
                 on a machine with the root key, run `kleya space rotate-keys` for this Space"
            .into(),
    }
}
