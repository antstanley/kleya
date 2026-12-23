//! Enrollment subkey bundle delivered inside `SpaceIpcRequest::AttachGrant`.
//!
//! The operator's `kleya` CLI derives [`SpaceDomainKeys`] from the Space Master Key,
//! packs them with the root verifying key (public) and optional scoped S3 credentials
//! into an [`AttachSubkeys`] bundle, and seals that bundle under the daemon's ephemeral
//! `ML-KEM-768` encapsulation key. The AEAD associated data binds the bundle to the
//! exact [`SpaceGrant`] (`space_id`, `member`, `member_public_key`, `expires_at`) so a
//! bundle cannot be replayed alongside a different grant.

use crate::{
    crypto::{
        aead::{MlKem768KeyPair, SealedSubkeyBundle},
        hybrid::canonical_cbor,
        kdf::SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    model::{HybridSigningPublicKey, SpaceGrant},
};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Maximum encoded [`AttachSubkeys`] plaintext size in bytes (16 KiB).
pub const ATTACH_SUBKEYS_BYTES_MAX: usize = 16 * 1024;

/// Prefix of the associated data of an attach bundle.
pub const ATTACH_AAD_PREFIX: &[u8] = b"kleya-space-attach-v1\0";

/// Scoped, expiring S3 credentials delivered to a remote `kleya-spaced` (e.g. STS or R2 tokens).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct ScopedS3Credentials {
    /// Access key identifier.
    pub access_key_id: String,
    /// Secret access key.
    pub secret_access_key: String,
    /// Optional temporary session token.
    #[serde(default)]
    pub session_token: Option<String>,
    /// Optional Unix expiry of the temporary credentials.
    #[serde(default)]
    pub expires_at: Option<u64>,
}

impl std::fmt::Debug for ScopedS3Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedS3Credentials")
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Plaintext subkey bundle sealed inside `AttachGrant.sealed_subkeys_b64`.
///
/// Contains only derived domain subkeys (never the raw Master Key or root signing seeds).
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachSubkeys {
    /// Derived `k_obj_root`, `k_name`, `k_local_root`, `k_wire_psk` (zeroized on drop).
    pub domain_keys: SpaceDomainKeys,
    /// Root hybrid verifying key whose `BLAKE3` digest equals the `SpaceId`.
    pub root_public_key: HybridSigningPublicKey,
    /// Optional scoped S3 credentials for remote Nodes without an instance role.
    #[serde(default)]
    pub s3_credentials: Option<ScopedS3Credentials>,
}

impl std::fmt::Debug for AttachSubkeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachSubkeys")
            .field("domain_keys", &self.domain_keys)
            .field("root_public_key", &self.root_public_key)
            .field("s3_credentials", &self.s3_credentials)
            .finish()
    }
}

/// Build the AEAD associated data binding an [`AttachSubkeys`] bundle to its [`SpaceGrant`].
pub fn attach_aad(grant: &SpaceGrant) -> Result<Vec<u8>> {
    let member_key = canonical_cbor(&grant.member_public_key)?;
    let member_key_digest = blake3::hash(&member_key);
    let mut aad = Vec::with_capacity(ATTACH_AAD_PREFIX.len() + 64 + 1 + 64 + 1 + 32 + 8);
    aad.extend_from_slice(ATTACH_AAD_PREFIX);
    aad.extend_from_slice(grant.space_id.to_hex().as_bytes());
    aad.push(0);
    aad.extend_from_slice(grant.member.to_hex().as_bytes());
    aad.push(0);
    aad.extend_from_slice(member_key_digest.as_bytes());
    aad.extend_from_slice(&grant.expires_at.to_be_bytes());
    debug_assert!(aad.starts_with(ATTACH_AAD_PREFIX));
    Ok(aad)
}

/// Seal `subkeys` under a daemon's base64 `ML-KEM-768` encapsulation key, bound to `grant`.
pub fn seal_attach_subkeys(
    encaps_key_b64: &str,
    grant: &SpaceGrant,
    subkeys: &AttachSubkeys,
) -> Result<SealedSubkeyBundle> {
    if subkeys.root_public_key.space_id()? != grant.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "AttachSubkeys root_public_key does not match SpaceGrant.space_id".into(),
        });
    }
    let plaintext = Zeroizing::new(canonical_cbor(subkeys)?);
    if plaintext.len() > ATTACH_SUBKEYS_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "AttachSubkeys",
            bytes: plaintext.len(),
            max: ATTACH_SUBKEYS_BYTES_MAX,
        });
    }
    let aad = attach_aad(grant)?;
    MlKem768KeyPair::encapsulate_for(encaps_key_b64, &aad, &plaintext)
}

/// Decapsulate and open an [`AttachSubkeys`] bundle, verifying its grant binding and root key.
pub fn open_attach_subkeys(
    kem: &MlKem768KeyPair,
    grant: &SpaceGrant,
    mlkem768_ciphertext_b64: &str,
    sealed_subkeys_b64: &str,
) -> Result<AttachSubkeys> {
    let aad = attach_aad(grant)?;
    let plaintext = kem.decapsulate_bundle(mlkem768_ciphertext_b64, sealed_subkeys_b64, &aad)?;
    if plaintext.len() > ATTACH_SUBKEYS_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "AttachSubkeys",
            bytes: plaintext.len(),
            max: ATTACH_SUBKEYS_BYTES_MAX,
        });
    }
    let subkeys: AttachSubkeys =
        ciborium::from_reader(plaintext.as_slice()).map_err(|e| SpaceError::Serialization {
            reason: format!("failed to decode AttachSubkeys: {e}"),
        })?;
    if subkeys.root_public_key.space_id()? != grant.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "AttachSubkeys root_public_key does not match SpaceGrant.space_id".into(),
        });
    }
    Ok(subkeys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto::{hybrid::HybridSigningKeyPair, records::sign_space_grant},
        fakes::first_access,
        model::{GrantRole, IrohEndpointId, KeyId},
    };

    #[test]
    fn attach_subkeys_bind_to_grant_and_reject_swaps() {
        let root = HybridSigningKeyPair::generate().unwrap();
        let member = HybridSigningKeyPair::generate().unwrap();
        let kem = MlKem768KeyPair::generate().unwrap();
        let domain_keys = SpaceDomainKeys::derive_from_master(&[9; 32], KeyId::FIRST);
        let access = first_access(&domain_keys);
        let grant = sign_space_grant(
            &root,
            &access,
            IrohEndpointId::from_bytes([7; 32]),
            member.public_key().clone(),
            GrantRole::Writer,
            vec![],
            1_000,
            2_000,
        )
        .unwrap();
        let subkeys = AttachSubkeys {
            domain_keys,
            root_public_key: root.public_key().clone(),
            s3_credentials: Some(ScopedS3Credentials {
                access_key_id: "AKIA".into(),
                secret_access_key: "secret".into(),
                session_token: None,
                expires_at: Some(1_500),
            }),
        };
        let sealed = seal_attach_subkeys(&kem.encapsulation_key_b64(), &grant, &subkeys).unwrap();
        let opened = open_attach_subkeys(
            &kem,
            &grant,
            &sealed.mlkem768_ciphertext_b64,
            &sealed.sealed_subkeys_b64,
        )
        .unwrap();
        assert_eq!(
            opened.domain_keys.k_wire_psk,
            subkeys.domain_keys.k_wire_psk
        );
        assert_eq!(opened.s3_credentials, subkeys.s3_credentials);

        // Same bundle presented with a different grant (other member) must fail AEAD.
        let other_grant = sign_space_grant(
            &root,
            &access,
            IrohEndpointId::from_bytes([8; 32]),
            member.public_key().clone(),
            GrantRole::Writer,
            vec![],
            1_000,
            2_000,
        )
        .unwrap();
        assert!(open_attach_subkeys(
            &kem,
            &other_grant,
            &sealed.mlkem768_ciphertext_b64,
            &sealed.sealed_subkeys_b64,
        )
        .is_err());

        // Root key from another Space cannot be bundled under this grant.
        let foreign = AttachSubkeys {
            domain_keys: SpaceDomainKeys::derive_from_master(&[1; 32], KeyId::FIRST),
            root_public_key: member.public_key().clone(),
            s3_credentials: None,
        };
        assert!(seal_attach_subkeys(&kem.encapsulation_key_b64(), &grant, &foreign).is_err());
    }
}
