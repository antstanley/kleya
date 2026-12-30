//! Canonical data records, S3 envelopes, Merkle entries, and `kleya/space/1` control frames.

use crate::{
    error::{Result, SpaceError},
    limits::{
        AEAD_NONCE_BYTES, AEAD_SALT_BYTES, CACHE_MAX_GIB_DEFAULT, CACHE_MAX_GIB_MAX,
        CACHE_MAX_GIB_MIN, CHUNK_MAX_BYTES, CLAIM_B64_MAX, CLAIM_BYTES_MAX, ED25519_PUB_B64_LEN,
        ED25519_PUB_BYTES, ED25519_SIG_B64_LEN, ED25519_SIG_BYTES, FILE_BYTES_MAX,
        INLINE_FILE_B64_MAX, INLINE_FILE_BYTES_MAX, LISTING_PARTS_MAX, ML_DSA_65_PUB_B64_LEN,
        ML_DSA_65_PUB_BYTES, ML_DSA_65_SIG_B64_LEN, ML_DSA_65_SIG_BYTES, PACKLET_PREFIX_BYTES,
        PEER_REVISION_BYTES_MAX, SPACE_FORMAT_FIRST, STORE_COPIES_MAX,
        STORE_COPY_WINDOW_SECONDS_MAX,
    },
    model::{
        host_files::HostFilesConfig,
        hydration::{HydrationPolicy, SiteLabel},
        identifiers::{
            AuthorIdentity, Blake3Digest, ClaimName, CommitVcs, GrantRole, IrohEndpointId, KeyId,
            KeyStoreKind, LeaseMode, OpId, SliceKind, SpaceId, SpaceName, VcsMode, WorkspaceName,
        },
    },
    shared::RootPosition,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::sources::SessionSources;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Canonical algorithm identifier for hybrid `ML-DSA-65 + Ed25519` keys and signatures.
pub const HYBRID_ALG_MLDSA65_ED25519: &str = "mldsa65-ed25519";

const fn default_cache_max_gib() -> u32 {
    CACHE_MAX_GIB_DEFAULT
}

const fn default_commit_signing() -> bool {
    true
}

/// Composite root or member hybrid verifying key (`ML-DSA-65` + `Ed25519`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HybridSigningPublicKey {
    /// Must equal `"mldsa65-ed25519"`.
    pub alg: String,
    /// Standard base64 encoding of the 1,952-byte `ML-DSA-65` public key (2,604 chars).
    pub mldsa65_pub_b64: String,
    /// Standard base64 encoding of the 32-byte `Ed25519` public key (44 chars).
    pub ed25519_pub_b64: String,
}

impl HybridSigningPublicKey {
    /// Construct from raw `ML-DSA-65` (1,952 bytes) and `Ed25519` (32 bytes) public keys.
    pub fn from_raw(mldsa65_pub: &[u8], ed25519_pub: &[u8]) -> Result<Self> {
        if mldsa65_pub.len() != ML_DSA_65_PUB_BYTES {
            return Err(SpaceError::Crypto {
                reason: format!(
                    "ML-DSA-65 public key must be {ML_DSA_65_PUB_BYTES} bytes, got {}",
                    mldsa65_pub.len()
                ),
            });
        }
        if ed25519_pub.len() != ED25519_PUB_BYTES {
            return Err(SpaceError::Crypto {
                reason: format!(
                    "Ed25519 public key must be {ED25519_PUB_BYTES} bytes, got {}",
                    ed25519_pub.len()
                ),
            });
        }
        let key = Self {
            alg: HYBRID_ALG_MLDSA65_ED25519.to_owned(),
            mldsa65_pub_b64: B64.encode(mldsa65_pub),
            ed25519_pub_b64: B64.encode(ed25519_pub),
        };
        debug_assert_eq!(key.mldsa65_pub_b64.len(), ML_DSA_65_PUB_B64_LEN);
        debug_assert_eq!(key.ed25519_pub_b64.len(), ED25519_PUB_B64_LEN);
        Ok(key)
    }

    /// Decode and validate both public key halves.
    pub fn decode_raw(&self) -> Result<(Vec<u8>, [u8; ED25519_PUB_BYTES])> {
        if self.alg != HYBRID_ALG_MLDSA65_ED25519 {
            return Err(SpaceError::Crypto {
                reason: format!("unsupported hybrid key algorithm '{}'", self.alg),
            });
        }
        if self.mldsa65_pub_b64.len() != ML_DSA_65_PUB_B64_LEN
            || self.ed25519_pub_b64.len() != ED25519_PUB_B64_LEN
        {
            return Err(SpaceError::Crypto {
                reason: "invalid base64 length in HybridSigningPublicKey".into(),
            });
        }
        let mldsa = B64
            .decode(&self.mldsa65_pub_b64)
            .map_err(|_| SpaceError::Crypto {
                reason: "invalid base64 for mldsa65_pub_b64".into(),
            })?;
        let ed = B64
            .decode(&self.ed25519_pub_b64)
            .map_err(|_| SpaceError::Crypto {
                reason: "invalid base64 for ed25519_pub_b64".into(),
            })?;
        if mldsa.len() != ML_DSA_65_PUB_BYTES {
            return Err(SpaceError::Crypto {
                reason: "decoded ML-DSA-65 public key length mismatch".into(),
            });
        }
        let ed_arr: [u8; ED25519_PUB_BYTES] = ed.try_into().map_err(|_| SpaceError::Crypto {
            reason: "decoded Ed25519 public key length mismatch".into(),
        })?;
        Ok((mldsa, ed_arr))
    }

    /// Derive the deterministic [`SpaceId`] for this root public key.
    pub fn space_id(&self) -> Result<SpaceId> {
        let (mldsa, ed) = self.decode_raw()?;
        Ok(SpaceId::from_raw_pubkeys(&mldsa, &ed))
    }

    /// Derive the deterministic commit certificate ID:
    /// `blake3::hash(b"kleya-space-commit-key-v1\0" || mldsa65_pub || ed25519_pub)`.
    pub fn commit_cert_id(&self) -> Result<Blake3Digest> {
        let (mldsa, ed) = self.decode_raw()?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"kleya-space-commit-key-v1\0");
        hasher.update(&mldsa);
        hasher.update(&ed);
        Ok(Blake3Digest::from_bytes(*hasher.finalize().as_bytes()))
    }
}

/// Composite post-quantum + classical signature (`ML-DSA-65` + `Ed25519`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HybridSignature {
    /// Must equal `"mldsa65-ed25519"`.
    pub alg: String,
    /// Standard base64 encoding of the 3,309-byte `ML-DSA-65` signature (4,412 chars).
    pub mldsa65_sig_b64: String,
    /// Standard base64 encoding of the 64-byte `Ed25519` signature (88 chars).
    pub ed25519_sig_b64: String,
}

impl HybridSignature {
    /// Construct from raw signature bytes.
    pub fn from_raw(mldsa65_sig: &[u8], ed25519_sig: &[u8]) -> Result<Self> {
        if mldsa65_sig.len() != ML_DSA_65_SIG_BYTES || ed25519_sig.len() != ED25519_SIG_BYTES {
            return Err(SpaceError::Crypto {
                reason: "invalid raw signature lengths".into(),
            });
        }
        let sig = Self {
            alg: HYBRID_ALG_MLDSA65_ED25519.to_owned(),
            mldsa65_sig_b64: B64.encode(mldsa65_sig),
            ed25519_sig_b64: B64.encode(ed25519_sig),
        };
        debug_assert_eq!(sig.mldsa65_sig_b64.len(), ML_DSA_65_SIG_B64_LEN);
        debug_assert_eq!(sig.ed25519_sig_b64.len(), ED25519_SIG_B64_LEN);
        Ok(sig)
    }

    /// Decode and validate both raw signature halves.
    pub fn decode_raw(&self) -> Result<(Vec<u8>, [u8; ED25519_SIG_BYTES])> {
        if self.alg != HYBRID_ALG_MLDSA65_ED25519 {
            return Err(SpaceError::SignatureInvalid {
                reason: format!("unsupported signature algorithm '{}'", self.alg),
            });
        }
        if self.mldsa65_sig_b64.len() != ML_DSA_65_SIG_B64_LEN
            || self.ed25519_sig_b64.len() != ED25519_SIG_B64_LEN
        {
            return Err(SpaceError::SignatureInvalid {
                reason: "invalid base64 length in HybridSignature".into(),
            });
        }
        let mldsa =
            B64.decode(&self.mldsa65_sig_b64)
                .map_err(|_| SpaceError::SignatureInvalid {
                    reason: "invalid base64 for mldsa65_sig_b64".into(),
                })?;
        let ed = B64
            .decode(&self.ed25519_sig_b64)
            .map_err(|_| SpaceError::SignatureInvalid {
                reason: "invalid base64 for ed25519_sig_b64".into(),
            })?;
        if mldsa.len() != ML_DSA_65_SIG_BYTES {
            return Err(SpaceError::SignatureInvalid {
                reason: "decoded ML-DSA-65 signature length mismatch".into(),
            });
        }
        let ed_arr: [u8; ED25519_SIG_BYTES] =
            ed.try_into().map_err(|_| SpaceError::SignatureInvalid {
                reason: "decoded Ed25519 signature length mismatch".into(),
            })?;
        Ok((mldsa, ed_arr))
    }
}

/// Local per-Space configuration record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceConfig {
    /// Local Space handle.
    pub space_name: SpaceName,
    /// Cryptographic Space identity.
    pub space_id: SpaceId,
    /// S3 bucket name.
    pub bucket: String,
    /// Optional key prefix within the bucket (empty string when unset).
    pub prefix: String,
    /// Optional custom S3-compatible endpoint URI (e.g. R2, Tigris, `MinIO`).
    #[serde(default)]
    pub endpoint_url: Option<String>,
    /// Optional S3 region name.
    #[serde(default)]
    pub region: Option<String>,
    /// Operator keyring backend holding [`KeyEnvelope`].
    pub key_store: KeyStoreKind,
    /// Key selector (required when `key_store == KeyStoreKind::Op`).
    #[serde(default)]
    pub key_selector: Option<String>,
    /// Local `NVMe` chunk LRU budget in GiB (`1..=16384`, default `20`).
    #[serde(default = "default_cache_max_gib")]
    pub cache_max_gib: u32,
    /// Enable unattended per-(workspace, epoch) commit signing (default `true`).
    #[serde(default = "default_commit_signing")]
    pub commit_signing: bool,
    /// Public session credential source declarations.
    #[serde(default)]
    pub credential_sources: SessionSources,
    /// Optional per-workspace VCS author template.
    #[serde(default)]
    pub author_template: Option<AuthorIdentity>,
    /// Rules for the sources that chunks are read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hydration: Option<HydrationPolicy>,
    /// Tools that keep their files in the mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_files: Option<HostFilesConfig>,
}

/// Refuse S3 directory buckets, where a rename keeps the old modification time of an object.
pub fn validate_bucket_name(bucket: &str) -> Result<()> {
    if bucket.is_empty() {
        return Err(SpaceError::Validation {
            reason: "bucket must not be empty".into(),
        });
    }
    if bucket.ends_with("--x-s3") || bucket.ends_with("--xa-s3") {
        return Err(SpaceError::Validation {
            reason: format!(
                "bucket '{bucket}' is an S3 directory bucket, which cannot hold a Space \
                 because renamed objects keep their old storage time"
            ),
        });
    }
    Ok(())
}

impl SpaceConfig {
    /// Where the Space is stored, as messages name it: `s3://my-bucket/work/`.
    #[must_use]
    pub fn location(&self) -> String {
        let (bucket, prefix) = (&self.bucket, self.prefix.trim_matches('/'));
        let slash = if prefix.is_empty() { "" } else { "/" };
        format!("s3://{bucket}/{prefix}{slash}")
    }

    /// Validate configuration invariants required by the canonical schema.
    pub fn validate(&self) -> Result<()> {
        validate_bucket_name(&self.bucket)?;
        if !(CACHE_MAX_GIB_MIN..=CACHE_MAX_GIB_MAX).contains(&self.cache_max_gib) {
            return Err(SpaceError::Validation {
                reason: format!(
                    "cache_max_gib must be in {CACHE_MAX_GIB_MIN}..={CACHE_MAX_GIB_MAX}"
                ),
            });
        }
        if self.key_store == KeyStoreKind::Op
            && self.key_selector.as_deref().is_none_or(str::is_empty)
        {
            return Err(SpaceError::Validation {
                reason: "key_selector is required when key_store is 'op'".into(),
            });
        }
        if let Some(region) = &self.region {
            if region.is_empty() {
                return Err(SpaceError::Validation {
                    reason: "region must not be empty when specified".into(),
                });
            }
        }
        if let Some(author) = &self.author_template {
            author.validate()?;
        }
        if let Some(hydration) = &self.hydration {
            hydration.validate()?;
        }
        kleya_core::sources::validate(&self.credential_sources).map_err(|e| {
            SpaceError::Validation {
                reason: e.to_string(),
            }
        })?;
        Ok(())
    }
}

/// Local operator keyring record storing 32-byte FIPS 204 `ML-DSA-65` and `Ed25519` seeds
/// alongside the 32-byte Space Master Key (`< 400` bytes JSON, safe for Windows Credential Manager).
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct KeyEnvelope {
    /// Envelope schema version (must be `1`).
    pub version: u32,
    /// Space cryptographic identity.
    #[zeroize(skip)]
    pub space_id: SpaceId,
    /// Base64 of the 32-byte FIPS 204 `ML-DSA-65` seed.
    pub mldsa65_seed_b64: String,
    /// Base64 of the 32-byte `Ed25519` seed.
    pub ed25519_seed_b64: String,
    /// Base64 of the 32-byte Space Master AEAD key.
    pub master_aead_key_b64: String,
}

impl std::fmt::Debug for KeyEnvelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyEnvelope")
            .field("version", &self.version)
            .field("space_id", &self.space_id)
            .field("mldsa65_seed_b64", &"<redacted>")
            .field("ed25519_seed_b64", &"<redacted>")
            .field("master_aead_key_b64", &"<redacted>")
            .finish()
    }
}

/// Self-contained `ChaCha20-Poly1305` AEAD envelope wrapping S3 control records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedEnvelope {
    /// Envelope version (`1`).
    pub version: u32,
    /// Key generation whose `k_obj_root` sealed the envelope.
    pub key_id: KeyId,
    /// Base64 of the 32-byte random per-object salt (44 chars).
    pub salt_b64: String,
    /// Base64 of the 12-byte random nonce (16 chars).
    pub nonce_b64: String,
    /// Base64 of the AEAD ciphertext + 16-byte Poly1305 tag.
    pub ciphertext_b64: String,
}

impl SealedEnvelope {
    /// Decode and validate salt, nonce, and ciphertext lengths.
    pub fn decode_parts(&self) -> Result<([u8; AEAD_SALT_BYTES], [u8; AEAD_NONCE_BYTES], Vec<u8>)> {
        if self.version != 1 {
            return Err(SpaceError::Crypto {
                reason: format!("unsupported SealedEnvelope version {}", self.version),
            });
        }
        let salt_vec = B64.decode(&self.salt_b64).map_err(|_| SpaceError::Crypto {
            reason: "invalid base64 salt in SealedEnvelope".into(),
        })?;
        let nonce_vec = B64
            .decode(&self.nonce_b64)
            .map_err(|_| SpaceError::Crypto {
                reason: "invalid base64 nonce in SealedEnvelope".into(),
            })?;
        let ciphertext = B64
            .decode(&self.ciphertext_b64)
            .map_err(|_| SpaceError::Crypto {
                reason: "invalid base64 ciphertext in SealedEnvelope".into(),
            })?;
        let salt: [u8; AEAD_SALT_BYTES] = salt_vec.try_into().map_err(|_| SpaceError::Crypto {
            reason: "SealedEnvelope salt must be 32 bytes".into(),
        })?;
        let nonce: [u8; AEAD_NONCE_BYTES] =
            nonce_vec.try_into().map_err(|_| SpaceError::Crypto {
                reason: "SealedEnvelope nonce must be 12 bytes".into(),
            })?;
        if ciphertext.is_empty() {
            return Err(SpaceError::Crypto {
                reason: "SealedEnvelope ciphertext must not be empty".into(),
            });
        }
        Ok((salt, nonce, ciphertext))
    }
}

/// Root-signed statement that objects stored in one period were copied from another bucket, so
/// their storage time is not their writing time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreCopyWindow {
    /// First storage time covered, in Unix seconds (inclusive).
    pub copied_after: u64,
    /// Last storage time covered, in Unix seconds (inclusive).
    pub copied_before: u64,
}

impl StoreCopyWindow {
    /// Validate the order of the bounds and the length of the window.
    pub fn validate(&self) -> Result<()> {
        let span = self
            .copied_before
            .checked_sub(self.copied_after)
            .ok_or_else(|| SpaceError::Validation {
                reason: "StoreCopyWindow.copied_after must not exceed copied_before".into(),
            })?;
        if span > STORE_COPY_WINDOW_SECONDS_MAX {
            return Err(SpaceError::Validation {
                reason: format!(
                    "StoreCopyWindow spans {span} s, more than {STORE_COPY_WINDOW_SECONDS_MAX} s"
                ),
            });
        }
        Ok(())
    }

    /// Whether `stored_at_unix` lies within the window.
    #[must_use]
    pub const fn covers(&self, stored_at_unix: u64) -> bool {
        self.copied_after <= stored_at_unix && stored_at_unix <= self.copied_before
    }
}

/// Validate the number and the bounds of `SpaceManifest.store_copies`.
pub fn validate_store_copies(windows: &[StoreCopyWindow]) -> Result<()> {
    if windows.len() > STORE_COPIES_MAX {
        return Err(SpaceError::Validation {
            reason: format!(
                "SpaceManifest has {} copy windows, more than {STORE_COPIES_MAX}",
                windows.len()
            ),
        });
    }
    windows.iter().try_for_each(StoreCopyWindow::validate)
}

/// Root Space metadata decrypted from `manifest.sealed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceManifest {
    /// Manifest version (`1`).
    pub version: u32,
    /// Cryptographic Space identity matching `BLAKE3(root_public_key)`.
    pub space_id: SpaceId,
    /// Local Space handle.
    pub space_name: SpaceName,
    /// Root hybrid verifying key.
    pub root_public_key: HybridSigningPublicKey,
    /// Enabled VCS integration mode.
    pub vcs: VcsMode,
    /// Unix creation timestamp.
    pub created_at: u64,
    /// Base64 AEAD verification tag proving knowledge of `k_obj_root`.
    pub key_check_b64: String,
    /// Default `.spaceignore` patterns.
    pub default_ignore: Vec<String>,
    /// Periods in which objects were copied into this bucket (normally empty).
    pub store_copies: Vec<StoreCopyWindow>,
    /// Root hybrid signature over the canonical CBOR payload.
    pub signature: HybridSignature,
}

/// Root-signed capability authorizing a peer endpoint to join a Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceGrant {
    /// Grant schema version (`1`).
    pub version: u32,
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Bound `iroh` endpoint identifier.
    pub member: IrohEndpointId,
    /// Ephemeral daemon-scoped hybrid verifying key for `member`.
    pub member_public_key: HybridSigningPublicKey,
    /// Authorized role (`writer` or `reader`).
    pub role: GrantRole,
    /// Allowed workspace list; empty on `Writer` grants authorizes all workspaces.
    pub workspaces: Vec<WorkspaceName>,
    /// Unix issuance timestamp.
    pub issued_at: u64,
    /// Unix expiration timestamp.
    pub expires_at: u64,
    /// Key generation that was current when the grant was signed.
    pub key_id: KeyId,
    /// `key_id` of each revocation of `member` in the access record of that generation. Every
    /// other revocation of the member ends this grant.
    pub revocations: Vec<KeyId>,
    /// Network location of the member, if the owner gave one. Hydration rules match on it, and it
    /// never affects authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<SiteLabel>,
    /// Root hybrid signature.
    pub signature: HybridSignature,
}

impl SpaceGrant {
    /// Whether the holder may change what all hosts share. Such a grant names no workspaces.
    #[must_use]
    pub fn allows_shared_write(&self) -> bool {
        self.role == GrantRole::Writer && self.workspaces.is_empty()
    }

    /// Check whether this grant permits mutating `workspace`.
    #[must_use]
    pub fn allows_workspace_write(&self, workspace: &WorkspaceName) -> bool {
        self.role == GrantRole::Writer
            && (self.workspaces.is_empty() || self.workspaces.contains(workspace))
    }
}

/// What a host says about its `kleya-spaced`. It is for display: a host could say anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostBuild {
    /// Revision of the build, 1 to 64 printable ASCII characters without spaces.
    pub revision: String,
    /// Newest format of the shared data that it knows, at least 1.
    pub format: u32,
}

/// Per-node encrypted peer discovery record from `peers/<endpoint_mac>.sealed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerPresence {
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Advertising peer endpoint identifier.
    pub endpoint_id: IrohEndpointId,
    /// Advertising peer's hybrid public key.
    pub member_public_key: HybridSigningPublicKey,
    /// Optional root-signed grant (absent when signed directly by root key).
    #[serde(default)]
    pub grant: Option<SpaceGrant>,
    /// Optional relay URL hint for direct `DialPeer`.
    #[serde(default)]
    pub relay_url: Option<String>,
    /// Direct socket address hints.
    #[serde(default)]
    pub direct_addrs: Vec<String>,
    /// Workspaces currently leased by this peer.
    pub leased_workspaces: Vec<WorkspaceName>,
    /// Key generation that this host holds.
    pub key_id: KeyId,
    /// Base64 of the daemon's `ML-KEM-768` encapsulation key, for receiving new keys (1,580
    /// chars).
    pub mlkem768_encaps_key_b64: String,
    /// Build of its `kleya-spaced`. A host from before format 2 does not say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Newest format of the shared data that it knows. A host from before format 2 does not say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<u32>,
    /// Unix update timestamp.
    pub updated_at: u64,
    /// Member hybrid signature.
    pub signature: HybridSignature,
}

impl PeerPresence {
    /// Validate what the host says about its build.
    pub fn validate_build(&self) -> Result<()> {
        let revision = self.revision.as_deref().map_or(&b"-"[..], str::as_bytes);
        let is_valid = (1..=PEER_REVISION_BYTES_MAX).contains(&revision.len())
            && revision.iter().all(u8::is_ascii_graphic)
            && self
                .format
                .is_none_or(|format| format >= SPACE_FORMAT_FIRST);
        if is_valid {
            return Ok(());
        }
        Err(SpaceError::Validation {
            reason: format!(
                "PeerPresence needs a revision of 1 to {PEER_REVISION_BYTES_MAX} printable ASCII \
                 characters and a format of at least {SPACE_FORMAT_FIRST}"
            ),
        })
    }
}

/// Persistent S3 CAS workspace lease record from `leases/ws-<ws_mac>.sealed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceLease {
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Workspace handle.
    pub workspace: WorkspaceName,
    /// Current lease holder endpoint (`None` when released).
    pub holder: Option<IrohEndpointId>,
    /// Current lease holder public key (`None` iff `holder` is `None`).
    pub holder_public_key: Option<HybridSigningPublicKey>,
    /// Strictly monotonic fencing epoch (`>= 1`).
    pub epoch: u64,
    /// Offline write policy.
    pub mode: LeaseMode,
    /// VCS mode for this workspace.
    pub vcs: VcsMode,
    /// Latest committed workspace `SnapshotHeader` digest.
    pub root_snapshot: Blake3Digest,
    /// Unix update timestamp.
    pub updated_at: u64,
    /// Signer public key (root or authorized writer).
    pub signer_public_key: HybridSigningPublicKey,
    /// Optional writer grant authorizing `signer_public_key`.
    #[serde(default)]
    pub grant: Option<SpaceGrant>,
    /// Hybrid signature.
    pub signature: HybridSignature,
}

impl WorkspaceLease {
    /// Validate structural invariants (`epoch >= 1`, holder/key presence matches, valid key).
    pub fn validate_shape(&self) -> Result<()> {
        if self.epoch == 0 {
            return Err(SpaceError::Validation {
                reason: "WorkspaceLease.epoch must be >= 1".into(),
            });
        }
        if self.holder.is_none() != self.holder_public_key.is_none() {
            return Err(SpaceError::Validation {
                reason: "WorkspaceLease holder and holder_public_key must both be null or non-null"
                    .into(),
            });
        }
        if let Some(pk) = &self.holder_public_key {
            let _ = pk.decode_raw()?;
        }
        Ok(())
    }
}

/// S3 CAS head pointer for `roots/union_cas.sealed` or `roots/coord.sealed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SliceRoot {
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Must be `UnionCas` or `Coord`.
    pub slice: SliceKind,
    /// Monotonic sequence counter (`>= 1`).
    pub seq: u64,
    /// Latest slice `SnapshotHeader` digest.
    pub root_snapshot: Blake3Digest,
    /// `seq` of the newest root in the history of the slice that replaced a missing or refused
    /// one. Every later root repeats it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired_seq: Option<u64>,
    /// Snapshots of the roots directly before this one, the latest first: at most
    /// `ROOT_HISTORY_MAX`, and none from before `repaired_seq`.
    pub previous: Vec<Blake3Digest>,
    /// Unix update timestamp.
    pub updated_at: u64,
    /// Authoring endpoint identifier.
    pub author_endpoint: IrohEndpointId,
    /// Signer public key.
    pub signer_public_key: HybridSigningPublicKey,
    /// Optional writer grant.
    #[serde(default)]
    pub grant: Option<SpaceGrant>,
    /// Hybrid signature.
    pub signature: HybridSignature,
}

impl SliceRoot {
    /// Validate slice kind and monotonic sequence lower bound.
    pub fn validate_shape(&self) -> Result<()> {
        if !matches!(self.slice, SliceKind::UnionCas | SliceKind::Coord) {
            return Err(SpaceError::Validation {
                reason: "SliceRoot.slice must be 'union-cas' or 'coord'".into(),
            });
        }
        if self.seq == 0 {
            return Err(SpaceError::Validation {
                reason: "SliceRoot.seq must be >= 1".into(),
            });
        }
        self.position().check()
    }

    /// Place of this root in the history of its slice.
    #[must_use]
    pub fn position(&self) -> RootPosition {
        RootPosition {
            seq: self.seq,
            root_snapshot: self.root_snapshot,
            repaired_seq: self.repaired_seq,
            previous: self.previous.clone(),
        }
    }
}

/// Signed Jujutsu operation-head marker decrypted from `refs/op_heads/<op_mac>.sealed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpHeadRecord {
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Jujutsu operation ID.
    pub op_id: OpId,
    /// Workspace that the publishing host leased, if any.
    #[serde(deserialize_with = "Option::deserialize")]
    pub workspace: Option<WorkspaceName>,
    /// Unix creation timestamp.
    pub created_at: u64,
    /// Signer public key.
    pub signer_public_key: HybridSigningPublicKey,
    /// Optional writer grant.
    #[serde(default)]
    pub grant: Option<SpaceGrant>,
    /// Hybrid signature.
    pub signature: HybridSignature,
}

/// Whether a [`ClaimRecord`] still claims its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClaimState {
    /// It does, as long as its grant is live.
    Held,
    /// The file was removed.
    Released,
}

/// Signed content of one file in `shared/claims/`, decrypted from
/// `refs/claims/<claim_mac>.sealed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRecord {
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Name of the file.
    pub name: ClaimName,
    /// Workspace that holds the claim, or `None` for a host without one.
    pub workspace: Option<WorkspaceName>,
    /// Whether the claim is held or was released.
    pub state: ClaimState,
    /// Standard base64 of the content, of at most `CLAIM_BYTES_MAX` bytes.
    pub content_b64: String,
    /// Unix timestamp at which this record was signed.
    pub claimed_at: u64,
    /// Endpoint of the host that wrote this record.
    pub author_endpoint: IrohEndpointId,
    /// Signer public key.
    pub signer_public_key: HybridSigningPublicKey,
    /// Writer grant of the author. The claim ends with it.
    pub grant: SpaceGrant,
    /// Hybrid signature.
    pub signature: HybridSignature,
}

impl ClaimRecord {
    /// Decode the content.
    pub fn content(&self) -> Result<Vec<u8>> {
        let invalid = |reason: String| SpaceError::Validation { reason };
        if self.content_b64.len() > CLAIM_B64_MAX {
            return Err(invalid(format!(
                "ClaimRecord content exceeds {CLAIM_BYTES_MAX} bytes"
            )));
        }
        let content = B64
            .decode(&self.content_b64)
            .map_err(|e| invalid(format!("ClaimRecord.content_b64 is invalid: {e}")))?;
        if content.len() > CLAIM_BYTES_MAX {
            return Err(invalid(format!(
                "ClaimRecord content exceeds {CLAIM_BYTES_MAX} bytes"
            )));
        }
        Ok(content)
    }
}

/// Byte-range reference to a single content-addressed `FastCDC` chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkRef {
    /// Starting byte offset within the file.
    pub offset: u64,
    /// Plaintext byte length (`1..=262_144`).
    pub len: u32,
    /// `BLAKE3` digest of the chunk plaintext.
    pub blake3: Blake3Digest,
}

impl ChunkRef {
    /// Validate chunk length bounds.
    pub fn validate(&self) -> Result<()> {
        let len = self.len as usize;
        if len == 0 || len > CHUNK_MAX_BYTES {
            return Err(SpaceError::Validation {
                reason: format!("ChunkRef.len must be in 1..={CHUNK_MAX_BYTES}, got {len}"),
            });
        }
        Ok(())
    }
}

/// Payload representation for an [`InodeEntry`] in a directory Merkle tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum InodePayload {
    /// Small regular file (`<= 1_024` bytes) stored inline in the snapshot.
    Inline {
        /// Base64-encoded file contents (max 1,368 chars).
        data_b64: String,
    },
    /// Medium regular file (`1_025..=65_536` bytes) stored as one chunk.
    SingleChunk {
        /// `BLAKE3` digest of the file chunk.
        blake3: Blake3Digest,
    },
    /// Large regular file (`> 65_536` bytes) indexed by a `Vec<ChunkRef>` manifest.
    Chunked {
        /// `BLAKE3` digest of the canonical CBOR `Vec<ChunkRef>` manifest.
        manifest_blake3: Blake3Digest,
    },
    /// Symbolic link.
    Symlink {
        /// Link target path string (non-empty).
        target: String,
    },
    /// Directory pointing to a child `Vec<InodeEntry>` table.
    Dir {
        /// `BLAKE3` digest of the sorted child `Vec<InodeEntry>` table.
        children_blake3: Blake3Digest,
    },
}

/// Single entry inside a Merkle directory table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InodeEntry {
    /// Entry filename (non-empty, contains neither `/` nor `\0`).
    pub name: String,
    /// POSIX mode bits. Readers and writers clear setuid and setgid.
    pub mode: u32,
    /// File byte size, at most `FILE_BYTES_MAX` (`0` for directories unless tracking metadata
    /// size).
    pub size: u64,
    /// Modification timestamp in nanoseconds since Unix epoch.
    pub mtime_ns: u64,
    /// Typed payload pointer.
    pub payload: InodePayload,
}

impl InodeEntry {
    /// Validate filename and payload bounds.
    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty()
            || self.name == "."
            || self.name == ".."
            || self.name.contains('/')
            || self.name.contains('\0')
        {
            return Err(SpaceError::Validation {
                reason: "InodeEntry.name must be non-empty, not '.' or '..', without '/' or NUL"
                    .into(),
            });
        }
        if self.size > FILE_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "file",
                bytes: usize::try_from(self.size).unwrap_or(usize::MAX),
                max: usize::try_from(FILE_BYTES_MAX).unwrap_or(usize::MAX),
            });
        }
        match &self.payload {
            InodePayload::Inline { data_b64 } => {
                if data_b64.len() > INLINE_FILE_B64_MAX {
                    return Err(SpaceError::PayloadTooLarge {
                        kind: "inline file base64",
                        bytes: data_b64.len(),
                        max: INLINE_FILE_B64_MAX,
                    });
                }
                let raw = B64.decode(data_b64).map_err(|_| SpaceError::Validation {
                    reason: "invalid base64 in InodePayload::Inline".into(),
                })?;
                if raw.len() > INLINE_FILE_BYTES_MAX {
                    return Err(SpaceError::PayloadTooLarge {
                        kind: "inline file bytes",
                        bytes: raw.len(),
                        max: INLINE_FILE_BYTES_MAX,
                    });
                }
                if self.size != raw.len() as u64 {
                    return Err(SpaceError::Validation {
                        reason: "InodeEntry.size does not match decoded inline payload length"
                            .into(),
                    });
                }
            }
            InodePayload::Symlink { target } if target.is_empty() => {
                return Err(SpaceError::Validation {
                    reason: "symlink target must not be empty".into(),
                });
            }
            _ => {}
        }
        Ok(())
    }
}

/// Signed root descriptor for a non-scratch slice revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotHeader {
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Slice kind (`union-cas`, `coord`, or `leased-workspace`).
    pub slice: SliceKind,
    /// Workspace handle (`Some` iff `slice == LeasedWorkspace`).
    #[serde(default)]
    pub workspace: Option<WorkspaceName>,
    /// Lease epoch (`>= 1` for `LeasedWorkspace`, `0` otherwise).
    pub epoch: u64,
    /// Monotonic snapshot sequence number (`>= 1`).
    pub seq: u64,
    /// Optional predecessor snapshot digest.
    #[serde(default)]
    pub parent_snapshot: Option<Blake3Digest>,
    /// Root directory `children_blake3` digest.
    pub root_tree: Blake3Digest,
    /// Digest of the whole contribution of the writer of a workspace: its current commit, and what
    /// it adds to `repo/` and `artifacts/`. Whoever has read all `parts` gets this digest, or has
    /// not got all of it. Only a `LeasedWorkspace` snapshot has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_tree: Option<Blake3Digest>,
    /// Digest of the directory with the Git worktree state of the workspace, which is only for its
    /// next holder. `files_part` lists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_tree: Option<Blake3Digest>,
    /// Whether the writer has a contribution that it could neither store nor take from the snapshot
    /// before. Nobody may take that for a contribution without branches and files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lacks_contribution: bool,
    /// Digest of the directory with that part of the contribution which this snapshot lists itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_tree: Option<Blake3Digest>,
    /// Snapshot that lists the files of the workspace, `root_tree` and `worktree_tree`. Every
    /// `LeasedWorkspace` snapshot that is no part has one, so that other hosts can read a
    /// contribution without that list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_part: Option<Blake3Digest>,
    /// Snapshots whose files belong to this one as well, in ascending order: files of the slice for
    /// `UnionCas`, and of the contribution for `LeasedWorkspace`. Most of them never change, so not
    /// each snapshot has to list them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Blake3Digest>,
    /// Whether this is a part of another snapshot. It has none itself, and no record can name it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_part: bool,
    /// Unix creation timestamp.
    pub created_at: u64,
    /// Authoring peer endpoint ID.
    pub author_endpoint: IrohEndpointId,
    /// Signer public key.
    pub signer_public_key: HybridSigningPublicKey,
    /// Optional writer grant.
    #[serde(default)]
    pub grant: Option<SpaceGrant>,
    /// Hybrid signature.
    pub signature: HybridSignature,
}

impl SnapshotHeader {
    /// Enforce schema invariants coupling `slice`, `workspace`, `epoch`, and `seq`.
    pub fn validate_shape(&self) -> Result<()> {
        if self.seq == 0 {
            return Err(SpaceError::Validation {
                reason: "SnapshotHeader.seq must be >= 1".into(),
            });
        }
        let is_sorted = self.parts.is_sorted_by(|a, b| a < b);
        let has_parts = !self.parts.is_empty();
        if !is_sorted
            || self.parts.len() > LISTING_PARTS_MAX
            || (has_parts && self.is_part)
            || ((has_parts || self.is_part) && self.slice == SliceKind::Coord)
        {
            return Err(SpaceError::Validation {
                reason: format!(
                    "a coord snapshot has no parts, and others at most {LISTING_PARTS_MAX}, in \
                     order, that have none themselves"
                ),
            });
        }
        match self.slice {
            SliceKind::LeasedWorkspace => {
                if self.workspace.is_none() || self.epoch == 0 {
                    return Err(SpaceError::Validation {
                        reason: "leased-workspace snapshot requires workspace and epoch >= 1"
                            .into(),
                    });
                }
                self.validate_listings()?;
            }
            SliceKind::UnionCas | SliceKind::Coord => {
                let only_of_workspaces = [
                    self.linked_tree,
                    self.worktree_tree,
                    self.listed_tree,
                    self.files_part,
                ];
                if self.lacks_contribution || only_of_workspaces.iter().any(Option::is_some) {
                    return Err(SpaceError::Validation {
                        reason: "only a leased-workspace snapshot can have a linked_tree, \
                                 worktree_tree, listed_tree or files_part, or lack a contribution"
                            .into(),
                    });
                }
                if self.workspace.is_some() || self.epoch != 0 {
                    return Err(SpaceError::Validation {
                        reason: "non-workspace snapshot requires workspace=null and epoch=0".into(),
                    });
                }
            }
            SliceKind::LocalScratch => {
                return Err(SpaceError::Validation {
                    reason: "local-scratch slice cannot be snapshotted".into(),
                });
            }
        }
        Ok(())
    }

    /// Check which listings the snapshot of a workspace, or a part of it, names.
    fn validate_listings(&self) -> Result<()> {
        let invalid = |reason: &str| {
            Err(SpaceError::Validation {
                reason: reason.into(),
            })
        };
        if self.lacks_contribution && self.linked_tree.or(self.worktree_tree).is_some() {
            return invalid("a snapshot that lacks its contribution names none");
        }
        if self.is_part {
            let others = self.linked_tree.or(self.listed_tree).or(self.files_part);
            return if others.is_none() && !self.lacks_contribution {
                Ok(())
            } else {
                invalid("a part of a leased-workspace snapshot names only its own directories")
            };
        }
        let Some(files) = &self.files_part else {
            return invalid("a leased-workspace snapshot requires a files_part");
        };
        if self.parts.binary_search(files).is_ok() {
            return invalid("the files_part of a snapshot is none of its other parts");
        }
        let is_listed = self.listed_tree.is_some() || !self.parts.is_empty();
        if self.linked_tree.is_some() != is_listed {
            return invalid("a linked_tree requires a listed_tree or parts, and they require it");
        }
        Ok(())
    }

    /// Every snapshot that this one consists of beside itself. What needs or keeps this one needs
    /// or keeps them all.
    pub fn all_parts(&self) -> impl Iterator<Item = &Blake3Digest> {
        self.parts.iter().chain(&self.files_part)
    }

    /// Roots of the directories that this object lists itself.
    pub fn own_trees(&self) -> impl Iterator<Item = &Blake3Digest> {
        let is_split = self.slice == SliceKind::LeasedWorkspace && !self.is_part;
        let files = (!is_split).then_some(&self.root_tree);
        let state = self.worktree_tree.iter().filter(move |_| !is_split);
        files.into_iter().chain(state).chain(&self.listed_tree)
    }
}

/// Chunk offset index entry stored inside an encrypted `.spack` [`PackletHeader`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackletIndexEntry {
    /// Expected `BLAKE3` digest of the uncompressed chunk plaintext.
    pub chunk: Blake3Digest,
    /// Byte offset of the AEAD-sealed chunk frame within the `.spack` object (`>= 56`).
    pub frame_offset: u64,
    /// Byte length of the AEAD-sealed chunk frame (`>= 17`, i.e. >= 1 byte + 16-byte tag).
    pub frame_len: u32,
    /// Uncompressed chunk byte length (`1..=262_144`).
    pub uncompressed_len: u32,
}

impl PackletIndexEntry {
    /// Validate byte offsets and length bounds.
    pub fn validate(&self) -> Result<()> {
        if self.frame_offset < PACKLET_PREFIX_BYTES as u64 {
            return Err(SpaceError::Validation {
                reason: format!("PackletIndexEntry.frame_offset must be >= {PACKLET_PREFIX_BYTES}"),
            });
        }
        if self.frame_len < 17 {
            return Err(SpaceError::Validation {
                reason: "PackletIndexEntry.frame_len must be >= 17".into(),
            });
        }
        let ulen = self.uncompressed_len as usize;
        if ulen == 0 || ulen > CHUNK_MAX_BYTES {
            return Err(SpaceError::Validation {
                reason: format!(
                    "PackletIndexEntry.uncompressed_len must be in 1..={CHUNK_MAX_BYTES}"
                ),
            });
        }
        Ok(())
    }
}

/// Encrypted header table at byte offset 56 of every `.spack` packlet object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackletHeader {
    /// Packlet format version (`1`).
    pub version: u32,
    /// Deterministic packlet digest:
    /// `blake3::hash(b"kleya-space-packlet-v1\0" || object_salt || entries[0].chunk || ...)`.
    pub packlet_blake3: Blake3Digest,
    /// Ordered list of chunk frames (frame `i` uses 12-byte big-endian nonce `i + 1`).
    pub entries: Vec<PackletIndexEntry>,
}

/// Root-signed `ChaCha20-Poly1305` sealed `SessionPacket` for Space-attached credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedCredentials {
    /// Packet version (`1`).
    pub version: u32,
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Monotonic credential generation identifier.
    pub generation: u64,
    /// Key generation whose `k_obj_root` sealed the packet.
    pub key_id: KeyId,
    /// Unix expiration timestamp.
    pub expires: u64,
    /// Base64 of 32-byte salt used to derive `k_creds = blake3::keyed_hash(&k_obj_root, &salt)`.
    pub salt_b64: String,
    /// Base64 of 12-byte AEAD nonce.
    pub nonce_b64: String,
    /// Base64 of AEAD ciphertext + tag sealing the serialized `SessionPacket`.
    pub ciphertext_b64: String,
    /// Root hybrid signature.
    pub signature: HybridSignature,
}

/// Operator- or writer-grant-attested per-(workspace, epoch) commit-signing certificate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitSigningCert {
    /// Certificate format version (`1`).
    pub version: u32,
    /// `blake3::hash(b"kleya-space-commit-key-v1\0" || mldsa65_pub || ed25519_pub)`.
    pub cert_id: Blake3Digest,
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Bound workspace handle.
    pub workspace: WorkspaceName,
    /// Bound workspace lease epoch (`>= 1`).
    pub epoch: u64,
    /// Holding peer endpoint identifier.
    pub holder: IrohEndpointId,
    /// Verified VCS author identity.
    pub author: AuthorIdentity,
    /// Ephemeral per-(workspace, epoch) hybrid commit-signing public key.
    pub commit_public_key: HybridSigningPublicKey,
    /// Unix issuance timestamp.
    pub issued_at: u64,
    /// Unix expiration timestamp (capped by `SpaceGrant.expires_at` if present).
    pub expires_at: u64,
    /// Attesting signer public key.
    pub signer_public_key: HybridSigningPublicKey,
    /// Optional writer grant authorizing `signer_public_key`.
    #[serde(default)]
    pub grant: Option<SpaceGrant>,
    /// Hybrid signature by `signer_public_key`.
    pub signature: HybridSignature,
}

/// Detached post-quantum `mldsa65-ed25519` commit attestation paired with OpenSSH `SSHSIG`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitAttestation {
    /// Attestation format version (`1`).
    pub version: u32,
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Workspace handle.
    pub workspace: WorkspaceName,
    /// Lease epoch (`>= 1`).
    pub epoch: u64,
    /// Referenced [`CommitSigningCert::cert_id`].
    pub cert_id: Blake3Digest,
    /// VCS engine (`jj` or `git`).
    pub vcs: CommitVcs,
    /// `BLAKE3` digest of the unsigned commit payload `P`.
    pub payload_blake3: Blake3Digest,
    /// `BLAKE3` digest of the emitted OpenSSH `SSHSIG` PEM armor.
    pub sshsig_blake3: Blake3Digest,
    /// Optional VCS commit ID hex (`40..=128` lowercase hex chars).
    #[serde(default)]
    pub commit_id: Option<String>,
    /// Unix creation timestamp.
    pub created_at: u64,
    /// Hybrid signature by `CommitSigningCert.commit_public_key`.
    pub signature: HybridSignature,
}

impl CommitAttestation {
    /// Validate structural bounds (`version == 1`, `epoch >= 1`, optional `commit_id` hex pattern).
    pub fn validate_shape(&self) -> Result<()> {
        if self.version != 1 || self.epoch == 0 {
            return Err(SpaceError::Validation {
                reason: "invalid CommitAttestation version or epoch".into(),
            });
        }
        if let Some(cid) = &self.commit_id {
            let is_lower_hex = cid
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !(40..=128).contains(&cid.len()) || !is_lower_hex {
                return Err(SpaceError::Validation {
                    reason: "CommitAttestation.commit_id must match ^[0-9a-f]{40,128}$".into(),
                });
            }
        }
        Ok(())
    }
}

/// Short-lived S3 lock record coordinating `.git/refs` updates (`refs/git_lock.sealed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitRefLock {
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Lock holder endpoint ID.
    pub holder: IrohEndpointId,
    /// Lock holder workspace.
    pub workspace: WorkspaceName,
    /// Unix acquisition timestamp.
    pub acquired_at: u64,
    /// Unix stale expiry ceiling (`acquired_at + GIT_LOCK_TTL_SECONDS`).
    pub expires_at: u64,
    /// Signer public key.
    pub signer_public_key: HybridSigningPublicKey,
    /// Optional writer grant.
    #[serde(default)]
    pub grant: Option<SpaceGrant>,
    /// Hybrid signature.
    pub signature: HybridSignature,
}

/// Recovery pointer published when a fenced host preserves orphaned offline workspace edits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuarantineRecord {
    /// Target Space identity.
    pub space_id: SpaceId,
    /// Workspace handle.
    pub workspace: WorkspaceName,
    /// Fenced local epoch (`>= 1`).
    pub fenced_epoch: u64,
    /// Winning remote epoch (`>= 2` and `> fenced_epoch`).
    pub winning_epoch: u64,
    /// Fenced host endpoint ID.
    pub holder: IrohEndpointId,
    /// Digest of the preserved orphaned `SnapshotHeader`.
    pub orphaned_snapshot: Blake3Digest,
    /// Unix creation timestamp.
    pub created_at: u64,
    /// Signer public key.
    pub signer_public_key: HybridSigningPublicKey,
    /// Optional writer grant.
    #[serde(default)]
    pub grant: Option<SpaceGrant>,
    /// Hybrid signature.
    pub signature: HybridSignature,
}

impl QuarantineRecord {
    /// Validate epoch ordering invariants.
    pub fn validate_shape(&self) -> Result<()> {
        if self.fenced_epoch == 0
            || self.winning_epoch < 2
            || self.winning_epoch <= self.fenced_epoch
        {
            return Err(SpaceError::Validation {
                reason:
                    "QuarantineRecord requires fenced_epoch >= 1 and winning_epoch > fenced_epoch"
                        .into(),
            });
        }
        Ok(())
    }
}

/// Encrypted length-prefixed CBOR control frame exchanged over `kleya/space/1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ControlFrame {
    /// Announce a newly published snapshot header.
    AnnounceSnapshot {
        /// Slice kind (`union-cas`, `coord`, or `leased-workspace`).
        slice: SliceKind,
        /// Workspace handle (`Some` iff `leased-workspace`).
        #[serde(default)]
        workspace: Option<WorkspaceName>,
        /// Lease epoch (`>= 1` iff `leased-workspace`, `0` otherwise).
        epoch: u64,
        /// Monotonic sequence number (`>= 1`).
        seq: u64,
        /// Snapshot header digest.
        snapshot_b3: Blake3Digest,
        /// Optional inline base64-encoded sealed `.snap` payload.
        #[serde(default)]
        inline_small_tree: Option<String>,
    },
    /// Broadcast `jj` operation head additions and removals.
    AnnounceOpHeads {
        /// Newly created `jj` op IDs.
        added: Vec<OpId>,
        /// Superseded `jj` op IDs.
        removed: Vec<OpId>,
    },
    /// Notify peers of a newly sealed credential packet generation.
    AnnounceCredentials {
        /// Credential generation counter.
        generation: u64,
        /// Unix expiration timestamp.
        expires: u64,
        /// Digest of the sealed credential packet.
        sealed_b3: Blake3Digest,
    },
    /// Instruct peers to zeroize cached credentials up to `generation`.
    RevokeCredentials {
        /// Revoked generation counter.
        generation: u64,
    },
}

impl ControlFrame {
    /// Validate schema invariants on incoming or outgoing `kleya/space/1` control frames.
    pub fn validate(&self) -> Result<()> {
        if let Self::AnnounceSnapshot {
            slice,
            workspace,
            epoch,
            seq,
            ..
        } = self
        {
            if *seq == 0 {
                return Err(SpaceError::Validation {
                    reason: "ControlFrame::AnnounceSnapshot seq must be >= 1".into(),
                });
            }
            match slice {
                SliceKind::LeasedWorkspace => {
                    if workspace.is_none() || *epoch == 0 {
                        return Err(SpaceError::Validation {
                            reason:
                                "AnnounceSnapshot for leased-workspace requires workspace and epoch >= 1"
                                    .into(),
                        });
                    }
                }
                SliceKind::UnionCas | SliceKind::Coord => {
                    if workspace.is_some() || *epoch != 0 {
                        return Err(SpaceError::Validation {
                            reason:
                                "AnnounceSnapshot for non-workspace slice requires workspace=null and epoch=0"
                                    .into(),
                        });
                    }
                }
                SliceKind::LocalScratch => {
                    return Err(SpaceError::Validation {
                        reason: "local-scratch slice cannot be announced".into(),
                    });
                }
            }
        }
        Ok(())
    }
}
