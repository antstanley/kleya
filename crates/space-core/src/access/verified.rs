//! Verified access records, their order, and the revocations they hold.

use crate::{
    crypto::{
        access::{sign_space_access, verify_space_access, SpaceAccessBody},
        kdf::endpoint_token,
        HybridSigningKeyPair, SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    limits::{ACCESS_RECORD_BYTES_MAX, AEAD_KEY_BYTES},
    model::{
        EndpointToken, HybridSigningPublicKey, IrohEndpointId, KeyId, MemberRevocation,
        SpaceAccess, SpaceGrant, SpaceId,
    },
};
use std::sync::Arc;
use zeroize::Zeroizing;

#[cfg(test)]
thread_local! {
    /// Compare records by the number of their generation, to show that a test notices it.
    pub(super) static BY_LENGTH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// An access record with a valid shape and root signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAccess(Arc<SpaceAccess>);

/// How one access record relates to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessOrder {
    /// Both are the same record, or both are the first generation.
    Same,
    /// The first lists the second in `replaces`.
    Newer,
    /// The second lists the first in `replaces`.
    Older,
    /// Neither lists the other.
    Conflict,
}

impl VerifiedAccess {
    /// Verify `record` as one of the Space `space_id`.
    pub fn verify(
        record: SpaceAccess,
        space_id: &SpaceId,
        root_public_key: &HybridSigningPublicKey,
    ) -> Result<Self> {
        verify_space_access(&record, space_id, root_public_key)?;
        assert_ne!(record.key_id, KeyId::FIRST);
        Ok(Self(Arc::new(record)))
    }

    /// Decode and verify the JSON of a stored or saved record.
    pub fn decode(
        bytes: &[u8],
        space_id: &SpaceId,
        root_public_key: &HybridSigningPublicKey,
    ) -> Result<Self> {
        if bytes.len() > ACCESS_RECORD_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "access record",
                bytes: bytes.len(),
                max: ACCESS_RECORD_BYTES_MAX,
            });
        }
        let record = serde_json::from_slice(bytes).map_err(|e| SpaceError::Serialization {
            reason: format!("access record JSON decoding failed: {e}"),
        })?;
        Self::verify(record, space_id, root_public_key)
    }

    /// The bytes that are stored and saved.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let bytes = serde_json::to_vec(&*self.0).map_err(|e| SpaceError::Serialization {
            reason: format!("access record JSON encoding failed: {e}"),
        })?;
        if bytes.len() > ACCESS_RECORD_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "access record",
                bytes: bytes.len(),
                max: ACCESS_RECORD_BYTES_MAX,
            });
        }
        Ok(bytes)
    }

    /// Sign a record that [`super::NextAccess`] has put together.
    pub(super) fn sign(root_signer: &HybridSigningKeyPair, body: SpaceAccessBody) -> Result<Self> {
        Ok(Self(Arc::new(sign_space_access(root_signer, body)?)))
    }

    /// Take a record without checking its signature.
    #[cfg(test)]
    pub(super) fn trusted(record: SpaceAccess) -> Self {
        assert!(record.validate_shape().is_ok());
        Self(Arc::new(record))
    }

    /// Borrow the record.
    #[must_use]
    pub fn record(&self) -> &SpaceAccess {
        &self.0
    }

    /// Generation that the record starts.
    #[must_use]
    pub fn key_id(&self) -> KeyId {
        self.0.key_id
    }

    /// Number of the generation, counted from 1.
    #[must_use]
    pub fn generation(&self) -> usize {
        self.0.replaces.len() + 1
    }

    /// Whether `key_id` is this generation or one that it replaces.
    #[must_use]
    pub fn includes(&self, key_id: &KeyId) -> bool {
        self.0.key_id == *key_id || self.0.replaces.contains(key_id)
    }

    /// Compare two records by their `replaces` lists. `None` is the first generation.
    #[must_use]
    pub fn compare(a: Option<&Self>, b: Option<&Self>) -> AccessOrder {
        let id = |record: Option<&Self>| record.map_or(KeyId::FIRST, Self::key_id);
        let lists = |record: Option<&Self>, other: KeyId| {
            record.is_some_and(|record| record.0.replaces.contains(&other))
        };
        #[cfg(test)]
        if BY_LENGTH.get() && id(a) != id(b) {
            let generation = |record: Option<&Self>| record.map_or(1, Self::generation);
            let by_length = generation(a).cmp(&generation(b));
            return match by_length.then_with(|| id(a).as_bytes().cmp(id(b).as_bytes())) {
                std::cmp::Ordering::Less => AccessOrder::Older,
                _ => AccessOrder::Newer,
            };
        }
        if id(a) == id(b) {
            AccessOrder::Same
        } else if lists(a, id(b)) {
            AccessOrder::Newer
        } else if lists(b, id(a)) {
            AccessOrder::Older
        } else {
            AccessOrder::Conflict
        }
    }
}

/// The revocations of one access record, or of several that are in conflict.
///
/// Only an [`super::AccessState`] or [`super::AccessHeads`] gives one, so whoever judges a
/// record has decided which access record applies.
#[derive(Clone)]
pub struct Revocations {
    entries: Arc<[MemberRevocation]>,
    k_name: Zeroizing<[u8; AEAD_KEY_BYTES]>,
}

impl std::fmt::Debug for Revocations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Revocations")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

impl Revocations {
    /// Every revocation of every one of `records`, each once.
    pub(super) fn of_all<'r>(
        records: impl IntoIterator<Item = &'r VerifiedAccess>,
        keys: &SpaceDomainKeys,
    ) -> Self {
        let mut entries: Vec<MemberRevocation> = Vec::new();
        for entry in records.into_iter().flat_map(|r| &r.record().revocations) {
            if !entries.contains(entry) {
                entries.push(*entry);
            }
        }
        Self {
            entries: entries.into(),
            k_name: Zeroizing::new(keys.k_name),
        }
    }

    /// The entries, in the order of the records they came from.
    #[must_use]
    pub fn entries(&self) -> &[MemberRevocation] {
        &self.entries
    }

    /// Token of `member`.
    #[must_use]
    pub fn token(&self, member: &IrohEndpointId) -> EndpointToken {
        endpoint_token(&self.k_name, member)
    }

    /// `key_id` of each revocation of `member` or of everybody, each once. A new grant for
    /// `member` lists them.
    #[must_use]
    pub fn of_member(&self, member: &IrohEndpointId) -> Vec<KeyId> {
        let token = self.token(member);
        let mut listed: Vec<KeyId> = Vec::new();
        for entry in self.entries.iter().filter(|entry| entry.concerns(&token)) {
            if !listed.contains(&entry.key_id) {
                listed.push(entry.key_id);
            }
        }
        listed
    }

    /// Whether a revocation is of `member` alone, and not of everybody.
    #[must_use]
    pub fn names(&self, member: &IrohEndpointId) -> bool {
        let token = Some(self.token(member));
        self.entries.iter().any(|entry| entry.member == token)
    }

    /// The same revocations with `more` added.
    pub(super) fn with(&self, more: impl IntoIterator<Item = MemberRevocation>) -> Self {
        let mut entries = self.entries.to_vec();
        entries.extend(more);
        assert!(entries.len() >= self.entries.len());
        Self {
            entries: entries.into(),
            k_name: self.k_name.clone(),
        }
    }

    /// The store's time at which `grant` ended, or `None` if no revocation ends it.
    #[must_use]
    pub fn ended_at(&self, grant: &SpaceGrant) -> Option<u64> {
        self.ended_at_for(&grant.member, &grant.revocations)
    }

    /// When a grant of `member` that lists `revocations` ended, or `None` if it did not.
    #[must_use]
    pub fn ended_at_for(&self, member: &IrohEndpointId, revocations: &[KeyId]) -> Option<u64> {
        if self.entries.is_empty() {
            return None;
        }
        let token = self.token(member);
        self.entries
            .iter()
            .filter(|entry| entry.concerns(&token) && !revocations.contains(&entry.key_id))
            .map(|entry| entry.revoked_at)
            .min()
    }

    /// Fail with `GrantRevoked` if a revocation ends `grant`.
    pub fn check_grant(&self, grant: &SpaceGrant) -> Result<()> {
        self.ended_at(grant).map_or(Ok(()), |revoked_at| {
            Err(SpaceError::GrantRevoked { revoked_at })
        })
    }
}

/// What an operation knows about the access record: its revocations, and the object that
/// `access.signed` was when they were read.
#[derive(Debug, Clone)]
pub struct KnownAccess {
    revocations: Revocations,
    etag: Option<String>,
}

impl KnownAccess {
    pub(super) const fn new(revocations: Revocations, etag: Option<String>) -> Self {
        Self { revocations, etag }
    }

    /// The revocations by which stored records are judged.
    #[must_use]
    pub const fn revocations(&self) -> &Revocations {
        &self.revocations
    }

    /// `ETag` of the object that was judged, or `None` if there was none.
    #[must_use]
    pub fn etag(&self) -> Option<&str> {
        self.etag.as_deref()
    }
}
