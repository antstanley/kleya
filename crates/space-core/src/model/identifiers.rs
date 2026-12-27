//! Validated domain identifiers and closed-choice enums for `kleya-space`.

use crate::{
    error::{Result, SpaceError},
    limits::{
        AUTHOR_FIELD_BYTES_MAX, BLAKE3_DIGEST_BYTES, BLAKE3_DIGEST_HEX_LEN, CLAIM_NAME_BYTES_MAX,
        IROH_ENDPOINT_ID_HEX_LEN, KEY_ID_BYTES, SPACE_NAME_BYTES_MAX, WORKSPACE_NAME_BYTES_MAX,
    },
};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_hex_32(s: &str, kind: &'static str) -> Result<[u8; 32]> {
    if s.len() != BLAKE3_DIGEST_HEX_LEN || !is_lower_hex(s) {
        return Err(SpaceError::InvalidIdentifier {
            kind,
            reason: "must be 64 lowercase hex characters".into(),
        });
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(s, &mut out).map_err(|e| SpaceError::InvalidIdentifier {
        kind,
        reason: e.to_string(),
    })?;
    debug_assert_eq!(hex::encode(out), s);
    Ok(out)
}

/// Lowercase 64-character hex encoding of a 32-byte `BLAKE3` digest.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Blake3Digest([u8; BLAKE3_DIGEST_BYTES]);

impl Blake3Digest {
    /// Compute the `BLAKE3` digest of `bytes`.
    #[must_use]
    pub fn hash(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    /// Construct from raw 32-byte digest bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; BLAKE3_DIGEST_BYTES]) -> Self {
        Self(bytes)
    }

    /// Parse a 64-character lowercase hex digest.
    pub fn from_hex(s: &str) -> Result<Self> {
        Ok(Self(decode_hex_32(s, "Blake3Digest")?))
    }

    /// Return the underlying 32 bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; BLAKE3_DIGEST_BYTES] {
        &self.0
    }

    /// Encode as a 64-character lowercase hex string.
    #[must_use]
    pub fn to_hex(&self) -> String {
        let out = hex::encode(self.0);
        debug_assert_eq!(out.len(), BLAKE3_DIGEST_HEX_LEN);
        out
    }
}

impl fmt::Display for Blake3Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Blake3Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Blake3Digest({})", self.to_hex())
    }
}

impl Serialize for Blake3Digest {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Blake3Digest {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// Name of one key generation, written as 32 lowercase hexadecimal characters.
///
/// IDs have no order: `SpaceAccess.replaces` says which generation came first.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyId([u8; KEY_ID_BYTES]);

impl KeyId {
    /// The first generation, which has no access record.
    pub const FIRST: Self = Self([0; KEY_ID_BYTES]);

    /// Choose the ID of a new generation. Never returns [`KeyId::FIRST`].
    pub fn random() -> Result<Self> {
        let id = Self(crate::crypto::random_bytes()?);
        if id == Self::FIRST {
            return Err(SpaceError::Crypto {
                reason: "the random generator returned only zeros for a key ID".into(),
            });
        }
        Ok(id)
    }

    /// Construct from raw bytes, as found in the prefix of an object.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; KEY_ID_BYTES]) -> Self {
        Self(bytes)
    }

    /// Parse 32 lowercase hexadecimal characters.
    pub fn from_hex(s: &str) -> Result<Self> {
        let invalid = || SpaceError::InvalidIdentifier {
            kind: "KeyId",
            reason: "must be 32 lowercase hex characters".into(),
        };
        if s.len() != 2 * KEY_ID_BYTES || !is_lower_hex(s) {
            return Err(invalid());
        }
        let mut out = [0u8; KEY_ID_BYTES];
        hex::decode_to_slice(s, &mut out).map_err(|_| invalid())?;
        debug_assert_eq!(hex::encode(out), s);
        Ok(Self(out))
    }

    /// Return the raw bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; KEY_ID_BYTES] {
        &self.0
    }

    /// Encode as 32 lowercase hexadecimal characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyId({})", self.to_hex())
    }
}

impl Serialize for KeyId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for KeyId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// `<endpoint_mac>`: keyed hash of an [`IrohEndpointId`] under `k_name`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EndpointToken(Blake3Digest);

impl EndpointToken {
    /// Construct from the raw keyed hash.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; BLAKE3_DIGEST_BYTES]) -> Self {
        Self(Blake3Digest::from_bytes(bytes))
    }

    /// Encode as 64 lowercase hexadecimal characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        self.0.to_hex()
    }
}

impl fmt::Display for EndpointToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for EndpointToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EndpointToken({})", self.to_hex())
    }
}

/// First half of the member ID in a grant that the owner's own command uses.
const COMMAND_MEMBER_TAG: &[u8; 16] = b"kleya-root-cmd-1";

/// Untrusted 32-byte `iroh` overlay routing address encoded as 64 lowercase hex chars.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IrohEndpointId([u8; 32]);

impl IrohEndpointId {
    /// Construct from raw 32-byte endpoint identifier bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Parse a 64-character lowercase hex endpoint identifier.
    pub fn from_hex(s: &str) -> Result<Self> {
        Ok(Self(decode_hex_32(s, "IrohEndpointId")?))
    }

    /// The member that a command on a machine with the root key names in the grant that it signs
    /// for itself. It is no endpoint of a host. `random` tells the commands apart.
    #[must_use]
    pub fn of_command(random: [u8; 16]) -> Self {
        let mut bytes = [0; 32];
        bytes[..16].copy_from_slice(COMMAND_MEMBER_TAG);
        bytes[16..].copy_from_slice(&random);
        let member = Self(bytes);
        assert!(member.is_command());
        member
    }

    /// Whether [`IrohEndpointId::of_command`] made this ID.
    ///
    /// In a grant with a valid root signature this shows that the owner's own command used it.
    #[must_use]
    pub fn is_command(&self) -> bool {
        self.0.starts_with(COMMAND_MEMBER_TAG)
    }

    /// Return the raw 32 bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Encode as a 64-character lowercase hex string.
    #[must_use]
    pub fn to_hex(&self) -> String {
        let out = hex::encode(self.0);
        debug_assert_eq!(out.len(), IROH_ENDPOINT_ID_HEX_LEN);
        out
    }

    /// Return an 8-character lowercase hex short tag suitable for diverged branch suffixes.
    #[must_use]
    pub fn short_hex(&self) -> String {
        hex::encode(&self.0[..4])
    }
}

impl fmt::Display for IrohEndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for IrohEndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IrohEndpointId({})", self.to_hex())
    }
}

impl Serialize for IrohEndpointId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for IrohEndpointId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// Validated local handle and mount directory name: `^[a-z0-9][a-z0-9-]{0,62}$`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SpaceName(String);

impl SpaceName {
    /// Validate and construct a `SpaceName`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        if s.is_empty() || s.len() > SPACE_NAME_BYTES_MAX {
            return Err(SpaceError::InvalidIdentifier {
                kind: "SpaceName",
                reason: format!("length must be in 1..={SPACE_NAME_BYTES_MAX}"),
            });
        }
        let bytes = s.as_bytes();
        let first_ok = bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit();
        let rest_ok = bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !first_ok || !rest_ok {
            return Err(SpaceError::InvalidIdentifier {
                kind: "SpaceName",
                reason: "must match ^[a-z0-9][a-z0-9-]{0,62}$".into(),
            });
        }
        debug_assert!(!s.is_empty() && s.len() <= SPACE_NAME_BYTES_MAX);
        Ok(Self(s))
    }

    /// Borrow the underlying validated string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SpaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SpaceName {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// Validated workspace handle under `ws/<name>`: `^[a-z0-9][a-z0-9_-]{0,62}$`,
/// excluding reserved top-level names (`repo`, `artifacts`, `shared`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct WorkspaceName(String);

impl WorkspaceName {
    /// Reserved names forbidden as workspace handles.
    pub const RESERVED: [&'static str; 3] = ["repo", "artifacts", "shared"];

    /// Validate and construct a `WorkspaceName`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        if s.is_empty() || s.len() > WORKSPACE_NAME_BYTES_MAX {
            return Err(SpaceError::InvalidIdentifier {
                kind: "WorkspaceName",
                reason: format!("length must be in 1..={WORKSPACE_NAME_BYTES_MAX}"),
            });
        }
        if Self::RESERVED.contains(&s.as_str()) {
            return Err(SpaceError::InvalidIdentifier {
                kind: "WorkspaceName",
                reason: format!("'{s}' is reserved"),
            });
        }
        let bytes = s.as_bytes();
        let first_ok = bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit();
        let rest_ok = bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if !first_ok || !rest_ok {
            return Err(SpaceError::InvalidIdentifier {
                kind: "WorkspaceName",
                reason: "must match ^[a-z0-9][a-z0-9_-]{0,62}$".into(),
            });
        }
        debug_assert!(!Self::RESERVED.contains(&s.as_str()));
        Ok(Self(s))
    }

    /// Borrow the underlying validated string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkspaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for WorkspaceName {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// Name of a file in `shared/claims/`: `^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ClaimName(String);

impl ClaimName {
    /// Validate and construct a `ClaimName`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        let invalid = |reason: String| SpaceError::InvalidIdentifier {
            kind: "ClaimName",
            reason,
        };
        if s.is_empty() || s.len() > CLAIM_NAME_BYTES_MAX {
            return Err(invalid(format!(
                "length must be in 1..={CLAIM_NAME_BYTES_MAX}"
            )));
        }
        let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let first_ok = is_word(s.as_bytes()[0]);
        if !first_ok || !s.bytes().all(|b| is_word(b) || b == b'.' || b == b'-') {
            return Err(invalid(
                "must match ^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$".into(),
            ));
        }
        debug_assert!(!s.starts_with('.') && !s.contains('/'));
        Ok(Self(s))
    }

    /// Borrow the underlying validated string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ClaimName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ClaimName {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// Algorithm-agile cryptographic identity of a Space:
/// `BLAKE3(b"kleya-space-pubkey-v1\0" || mldsa65_pub_1952b || ed25519_pub_32b)`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SpaceId(Blake3Digest);

impl SpaceId {
    /// Domain separation prefix for `SpaceId` derivation.
    pub const DOMAIN_PREFIX: &'static [u8] = b"kleya-space-pubkey-v1\0";

    /// Parse a 64-character lowercase hex `SpaceId`.
    pub fn from_hex(s: &str) -> Result<Self> {
        Ok(Self(Blake3Digest::from_hex(s)?))
    }

    /// Construct from raw 32-byte digest.
    #[must_use]
    pub const fn from_digest(digest: Blake3Digest) -> Self {
        Self(digest)
    }

    /// Derive deterministically from raw `ML-DSA-65` and `Ed25519` public key bytes.
    #[must_use]
    pub fn from_raw_pubkeys(mldsa65_pub: &[u8], ed25519_pub: &[u8]) -> Self {
        assert_eq!(mldsa65_pub.len(), crate::limits::ML_DSA_65_PUB_BYTES);
        assert_eq!(ed25519_pub.len(), crate::limits::ED25519_PUB_BYTES);
        let mut hasher = blake3::Hasher::new();
        hasher.update(Self::DOMAIN_PREFIX);
        hasher.update(mldsa65_pub);
        hasher.update(ed25519_pub);
        Self(Blake3Digest::from_bytes(*hasher.finalize().as_bytes()))
    }

    /// Return the underlying [`Blake3Digest`].
    #[must_use]
    pub const fn digest(&self) -> Blake3Digest {
        self.0
    }

    /// Encode as a 64-character lowercase hex string.
    #[must_use]
    pub fn to_hex(&self) -> String {
        self.0.to_hex()
    }
}

impl fmt::Display for SpaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl fmt::Debug for SpaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SpaceId({})", self.0)
    }
}

impl Serialize for SpaceId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for SpaceId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// Validated Jujutsu operation ID (`^[0-9a-f]{64,128}$`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct OpId(String);

impl OpId {
    /// Validate and construct an `OpId`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        if !(64..=128).contains(&s.len()) || !is_lower_hex(&s) {
            return Err(SpaceError::InvalidIdentifier {
                kind: "OpId",
                reason: "must match ^[0-9a-f]{64,128}$".into(),
            });
        }
        Ok(Self(s))
    }

    /// Borrow the underlying hex string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OpId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for OpId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// Consistency slice discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SliceKind {
    /// Slice 1: append-only content-addressed objects and `/artifacts`.
    UnionCas,
    /// Slice 2: coordinated small mutable refs, `op_heads`, and `/shared`.
    Coord,
    /// Slice 3: single-writer leased workspace checkout.
    LeasedWorkspace,
    /// Slice 4: host-local ignored scratch files.
    LocalScratch,
}

/// Workspace offline continuation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeaseMode {
    /// Keep leased workspace writable offline and reconcile/quarantine on reconnect.
    Optimistic,
    /// Halt local writes with `NFS3ERR_ROFS` after `LEASE_STRICT_GRACE_SECONDS`.
    Strict,
}

/// Enabled version-control integrations on a Space or workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VcsMode {
    /// Jujutsu workspaces only.
    Jj,
    /// Git worktrees only.
    Git,
    /// Both Jujutsu workspaces and Git worktrees.
    Both,
}

/// Specific VCS system producing a signed commit attestation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommitVcs {
    /// Jujutsu commit payload.
    Jj,
    /// Git commit payload.
    Git,
}

/// Authorization role encoded inside a [`crate::model::SpaceGrant`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantRole {
    /// Permitted to publish snapshots, leases, and mutations on allowed workspaces.
    Writer,
    /// Read-only observer; may publish own `PeerPresence` only.
    Reader,
}

impl GrantRole {
    /// Written form used in messages and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Writer => "writer",
            Self::Reader => "reader",
        }
    }
}

/// Operator local credential store backend for [`crate::model::KeyEnvelope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyStoreKind {
    /// macOS Keychain (`dev.kleya.space.<space>`).
    MacosKeychain,
    /// Windows Credential Manager (`Kleya/space/<space>/<selector>`).
    WindowsCredentialManager,
    /// 1Password CLI item (`kleya-space-master-key`).
    Op,
    /// Mode-`0600` local key file inside a `0700` directory.
    File,
}

/// Public per-workspace VCS attribution identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorIdentity {
    /// Author display name (`1..=256` bytes, no ASCII control characters).
    pub author_name: String,
    /// Author email (`3..=256` bytes, no ASCII control characters or whitespace).
    pub author_email: String,
}

impl AuthorIdentity {
    /// Validate and construct an [`AuthorIdentity`].
    pub fn new(author_name: impl Into<String>, author_email: impl Into<String>) -> Result<Self> {
        let id = Self {
            author_name: author_name.into(),
            author_email: author_email.into(),
        };
        id.validate()?;
        Ok(id)
    }

    /// The author of commits in `workspace` if nobody has said who that is.
    pub fn invented(space: &SpaceName, workspace: &WorkspaceName) -> Result<Self> {
        Self::new(
            format!("kleya-space-{workspace}"),
            format!("{workspace}@{space}.kleya.invalid"),
        )
    }

    /// Enforce schema bounds on `author_name` and `author_email`.
    pub fn validate(&self) -> Result<()> {
        if self.author_name.is_empty()
            || self.author_name.len() > AUTHOR_FIELD_BYTES_MAX
            || self.author_name.chars().any(char::is_control)
        {
            return Err(SpaceError::Validation {
                reason: "author_name must be 1..=256 bytes without control characters".into(),
            });
        }
        if self.author_email.len() < 3
            || self.author_email.len() > AUTHOR_FIELD_BYTES_MAX
            || self
                .author_email
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(SpaceError::Validation {
                reason: "author_email must be 3..=256 bytes without control chars or whitespace"
                    .into(),
            });
        }
        Ok(())
    }
}
