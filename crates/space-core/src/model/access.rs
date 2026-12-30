//! The access record of a Space: who has lost access and which keys are current.
//!
//! These are the shapes that are stored and sent. [`crate::access`] decides what they mean.

use crate::{
    error::{Result, SpaceError},
    limits::{
        ACCESS_LEASES_MAX, ACCESS_MEMBERS_MAX, ACCESS_REVOCATIONS_MAX, AEAD_KEY_BYTES,
        AEAD_NONCE_BYTES, AEAD_TAG_BYTES, KEY_GENERATIONS_MAX, ML_KEM_768_CT_B64_LEN,
    },
    model::{
        Blake3Digest, EndpointToken, GrantRole, HybridSignature, IrohEndpointId, KeyId, LeaseMark,
        SealedEnvelope, SpaceId, WorkspaceName,
    },
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Base64 length of a sealed `k_obj_root || k_wire_psk`: nonce, 64 bytes and tag.
pub const SEALED_KEYS_B64_LEN: usize = 124;
/// Base64 length of one 32-byte key.
const KEY_B64_LEN: usize = 44;

const _: () = assert!(
    (AEAD_NONCE_BYTES + 2 * AEAD_KEY_BYTES + AEAD_TAG_BYTES).div_ceil(3) * 4 == SEALED_KEYS_B64_LEN
);
const _: () = assert!(AEAD_KEY_BYTES.div_ceil(3) * 4 == KEY_B64_LEN);

/// Ends every grant of `member` that does not list `key_id` in its `revocations`.
///
/// Without a `member` it ends such grants of everybody. So a record can end every grant that was
/// given before it, also those of members that nobody knows of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberRevocation {
    /// Token of the member, or `None` for every member.
    #[serde(deserialize_with = "Option::deserialize")]
    pub member: Option<EndpointToken>,
    /// ID of the record that added the entry.
    pub key_id: KeyId,
    /// End of the grants by the store's time.
    pub revoked_at: u64,
}

impl MemberRevocation {
    /// Whether the entry is about the member with `token`.
    #[must_use]
    pub fn concerns(&self, token: &EndpointToken) -> bool {
        self.member.is_none_or(|member| member == *token)
    }
}

/// `k_obj_root || k_wire_psk` of the record's generation, encapsulated for one member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyDelivery {
    /// Token of the member.
    pub member: EndpointToken,
    /// Digest of the member's signing key and `ML-KEM-768` key.
    pub member_keys_digest: Blake3Digest,
    /// Base64 of the `ML-KEM-768` ciphertext (1,452 chars).
    pub mlkem768_ciphertext_b64: String,
    /// Base64 of nonce, ciphertext and tag (124 chars).
    pub sealed_keys_b64: String,
}

/// Mark of the last good lease of a workspace that a revoked member held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessLease {
    /// Workspace handle.
    pub workspace: WorkspaceName,
    /// The lease as it was just before the revocation.
    pub mark: LeaseMark,
}

/// Plaintext of [`SpaceAccess::details`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct AccessDetails {
    /// `k_obj_root` of each generation in [`SpaceAccess::replaces`], in the same order.
    pub older_keys_b64: Vec<String>,
    /// At most one entry for each workspace.
    #[zeroize(skip)]
    pub leases: Vec<AccessLease>,
}

impl std::fmt::Debug for AccessDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessDetails")
            .field("older_keys_b64", &"<redacted>")
            .field("leases", &self.leases)
            .finish()
    }
}

/// Decode the base64 of one 32-byte key.
pub(crate) fn decode_key(b64: &str) -> Result<Zeroizing<[u8; AEAD_KEY_BYTES]>> {
    let invalid = || SpaceError::Crypto {
        reason: "a generation key must be 32 bytes in base64".into(),
    };
    let raw = Zeroizing::new(B64.decode(b64).map_err(|_| invalid())?);
    let key: [u8; AEAD_KEY_BYTES] = raw.as_slice().try_into().map_err(|_| invalid())?;
    Ok(Zeroizing::new(key))
}

impl AccessDetails {
    /// Check the numbers of keys and leases, and that no workspace occurs twice.
    pub fn validate(&self, replaces: &[KeyId]) -> Result<()> {
        if self.older_keys_b64.len() != replaces.len() {
            return Err(invalid(
                "details must hold one key for each replaced generation",
            ));
        }
        let workspaces: BTreeSet<&WorkspaceName> =
            self.leases.iter().map(|lease| &lease.workspace).collect();
        if self.leases.len() > ACCESS_LEASES_MAX || workspaces.len() != self.leases.len() {
            return Err(invalid(
                "details hold too many leases, or a workspace twice",
            ));
        }
        self.leases
            .iter()
            .try_for_each(|lease| lease.mark.validate())
    }
}

/// Root-signed `access.signed`. The first generation has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceAccess {
    /// Record schema version (`1`).
    pub version: u32,
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Generation that this record starts. Never [`KeyId::FIRST`].
    pub key_id: KeyId,
    /// Every generation before this one, each after those that its own record replaces.
    pub replaces: Vec<KeyId>,
    /// The store's time when the record was made.
    pub issued_at: u64,
    /// Every entry of every replaced record that was known, then the new ones, if any.
    pub revocations: Vec<MemberRevocation>,
    /// Keys of this generation for the live members.
    pub deliveries: Vec<KeyDelivery>,
    /// [`AccessDetails`], sealed under this generation.
    pub details: SealedEnvelope,
    /// Root hybrid signature.
    pub signature: HybridSignature,
}

fn invalid(reason: &str) -> SpaceError {
    SpaceError::Validation {
        reason: format!("invalid access record: {reason}"),
    }
}

fn all_different<T: std::hash::Hash + Eq>(items: impl Iterator<Item = T>) -> bool {
    let mut seen = HashSet::new();
    items.into_iter().all(|item| seen.insert(item))
}

impl SpaceAccess {
    /// Check everything about the record that its signature does not prove.
    pub fn validate_shape(&self) -> Result<()> {
        const OLDER_MAX: usize = KEY_GENERATIONS_MAX - 1;
        if self.version != 1 {
            return Err(invalid("unsupported version"));
        }
        if self.key_id == KeyId::FIRST || self.replaces.contains(&self.key_id) {
            return Err(invalid("key_id must be new"));
        }
        if self.replaces.first() != Some(&KeyId::FIRST) {
            return Err(invalid("replaces must start with the first generation"));
        }
        if self.replaces.len() > OLDER_MAX || !all_different(self.replaces.iter()) {
            return Err(invalid("replaces is too long or lists a generation twice"));
        }
        self.validate_revocations()?;
        if self.deliveries.len() > ACCESS_MEMBERS_MAX
            || !all_different(self.deliveries.iter().map(|delivery| delivery.member))
        {
            return Err(invalid("too many deliveries, or two for one member"));
        }
        let sized = |delivery: &KeyDelivery| {
            delivery.mlkem768_ciphertext_b64.len() == ML_KEM_768_CT_B64_LEN
                && delivery.sealed_keys_b64.len() == SEALED_KEYS_B64_LEN
        };
        if !self.deliveries.iter().all(sized) || self.details.key_id != self.key_id {
            return Err(invalid("a delivery or the details are malformed"));
        }
        Ok(())
    }

    /// A record adds one entry, or one for every member and further ones for single members.
    fn validate_revocations(&self) -> Result<()> {
        let entries = &self.revocations;
        if entries.len() > ACCESS_REVOCATIONS_MAX
            || !all_different(entries.iter().map(|entry| (entry.key_id, entry.member)))
        {
            return Err(invalid("too many revocations, or the same one twice"));
        }
        // The first generation has no record.
        let known =
            |id: &KeyId| *id != KeyId::FIRST && (*id == self.key_id || self.replaces.contains(id));
        if entries.iter().any(|entry| !known(&entry.key_id)) {
            return Err(invalid("a revocation names a record that is not replaced"));
        }
        let of_everyone = entries.iter().filter(|entry| entry.member.is_none());
        let of_everyone: HashSet<KeyId> = of_everyone.map(|entry| entry.key_id).collect();
        let single = entries.iter().map(|entry| entry.key_id);
        if !all_different(single.filter(|id| !of_everyone.contains(id))) {
            return Err(invalid(
                "a record that revokes one member has two revocations",
            ));
        }
        Ok(())
    }
}

/// `k_obj_root` of one generation, for a worker request.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct BranchKey {
    /// Generation of the key.
    #[zeroize(skip)]
    pub key_id: KeyId,
    /// Base64 of the 32-byte key (44 chars).
    pub k_obj_root_b64: String,
}

impl std::fmt::Debug for BranchKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BranchKey")
            .field("key_id", &self.key_id)
            .field("k_obj_root_b64", &"<redacted>")
            .finish()
    }
}

/// Why a live member has no new keys, or why it is unknown whether a record belongs to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UndeliveredReason {
    /// The record cannot be opened or verified, breaks a rule although its grant is live, or has
    /// an `ML-KEM-768` key that cannot be used.
    Unreadable,
    /// The record names a generation that no known access record has.
    UnknownKey,
    /// A lease names a live member that has no presence.
    NoPresence,
    /// There are more than `ACCESS_MEMBERS_MAX` live members.
    OverLimit,
    /// The member attached after the access record was made.
    NotInRecord,
}

impl UndeliveredReason {
    /// Written form used in messages and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::UnknownKey => "unknown-key",
            Self::NoPresence => "no-presence",
            Self::OverLimit => "over-limit",
            Self::NotInRecord => "not-in-record",
        }
    }
}

/// A live member without a delivery, or a record that may belong to one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UndeliveredMember {
    /// Object key of the presence or lease.
    pub key: String,
    /// The member. `None` if the record could not be read.
    #[serde(deserialize_with = "Option::deserialize")]
    pub endpoint_id: Option<IrohEndpointId>,
    /// Why it has no keys.
    pub reason: UndeliveredReason,
}

/// One live member as found in the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessMember {
    /// The member's endpoint.
    pub endpoint_id: IrohEndpointId,
    /// Digest of its two keys. `None` for a member known only from a lease.
    #[serde(deserialize_with = "Option::deserialize")]
    pub member_keys_digest: Option<Blake3Digest>,
    /// Base64 of its `ML-KEM-768` key. `None` for a member known only from a lease.
    #[serde(deserialize_with = "Option::deserialize")]
    pub mlkem768_encaps_key_b64: Option<String>,
    /// Role in its grant.
    pub role: GrantRole,
    /// Workspaces in its grant; empty if the grant is not limited.
    pub workspaces: Vec<WorkspaceName>,
    /// Expiry of its grant.
    pub expires_at: u64,
    /// Generation that it holds.
    pub key_id: KeyId,
    /// Build of its `kleya-spaced`, if it says so.
    #[serde(deserialize_with = "Option::deserialize")]
    pub revision: Option<String>,
    /// Newest format of the shared data that it knows. The first one if it does not say so.
    pub format: u32,
}

/// One live member, as listed by `kleya space members --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceMember {
    /// The member's endpoint.
    pub endpoint_id: IrohEndpointId,
    /// Host ID of this host's binding for the endpoint.
    #[serde(deserialize_with = "Option::deserialize")]
    pub node: Option<String>,
    /// Role in its grant.
    pub role: GrantRole,
    /// Workspaces in its grant; empty if the grant is not limited.
    pub workspaces: Vec<WorkspaceName>,
    /// Whether its grant lets it change every workspace and what all hosts share.
    pub shared_write: bool,
    /// Expiry of its grant.
    pub expires_at: u64,
    /// Whether it holds the current keys.
    pub current_keys: bool,
    /// Build of its `kleya-spaced`, if it says so.
    #[serde(deserialize_with = "Option::deserialize")]
    pub revision: Option<String>,
    /// Newest format of the shared data that it knows. The first one if it does not say so.
    pub format: u32,
    /// Whether that is lower than the format of the Space.
    pub outdated: bool,
}
