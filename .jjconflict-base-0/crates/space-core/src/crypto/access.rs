//! Signature, key deliveries and sealed details of the access record.

use crate::{
    crypto::{
        aead::{check_encapsulation_key, open_envelope, seal_envelope, MlKem768KeyPair},
        hybrid::{canonical_cbor, verify_hybrid_signature, HybridSigningKeyPair},
        kdf::SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    limits::AEAD_KEY_BYTES,
    model::{
        AccessDetails, Blake3Digest, HybridSignature, HybridSigningPublicKey, IrohEndpointId,
        KeyDelivery, KeyId, MemberRevocation, SealedEnvelope, SpaceAccess, SpaceId,
    },
};
use serde::Serialize;
use zeroize::Zeroizing;

/// Prefix of the associated data of a [`KeyDelivery`].
pub const REKEY_AAD_PREFIX: &[u8] = b"kleya-space-rekey-v1\0";
/// Prefix of the associated data of [`SpaceAccess::details`].
pub const ACCESS_DETAILS_AAD_PREFIX: &[u8] = b"kleya-space-access-details-v1\0";
/// Record tag of the root signature over a [`SpaceAccess`].
const ACCESS_RECORD_TAG: &str = "space-access";
/// `k_obj_root || k_wire_psk`.
const DELIVERED_KEYS_BYTES: usize = 2 * AEAD_KEY_BYTES;

/// Everything in a [`SpaceAccess`] except its signature.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SpaceAccessBody {
    pub version: u32,
    pub space_id: SpaceId,
    pub key_id: KeyId,
    pub replaces: Vec<KeyId>,
    pub issued_at: u64,
    pub revocations: Vec<MemberRevocation>,
    pub deliveries: Vec<KeyDelivery>,
    pub details: SealedEnvelope,
}

impl SpaceAccessBody {
    /// Put the signature to the record.
    pub(crate) fn signed(self, signature: HybridSignature) -> SpaceAccess {
        SpaceAccess {
            version: self.version,
            space_id: self.space_id,
            key_id: self.key_id,
            replaces: self.replaces,
            issued_at: self.issued_at,
            revocations: self.revocations,
            deliveries: self.deliveries,
            details: self.details,
            signature,
        }
    }

    fn of(record: &SpaceAccess) -> Self {
        Self {
            version: record.version,
            space_id: record.space_id,
            key_id: record.key_id,
            replaces: record.replaces.clone(),
            issued_at: record.issued_at,
            revocations: record.revocations.clone(),
            deliveries: record.deliveries.clone(),
            details: record.details.clone(),
        }
    }
}

/// Sign `body` with the root key of its Space.
pub(crate) fn sign_space_access(
    root_signer: &HybridSigningKeyPair,
    body: SpaceAccessBody,
) -> Result<SpaceAccess> {
    if root_signer.space_id() != body.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "an access record can only be signed by the root key of its Space".into(),
        });
    }
    let signature = root_signer.sign_record(ACCESS_RECORD_TAG, &canonical_cbor(&body)?)?;
    let record = body.signed(signature);
    record.validate_shape()?;
    Ok(record)
}

/// Verify shape, Space and root signature of an access record.
pub(crate) fn verify_space_access(
    record: &SpaceAccess,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
) -> Result<()> {
    record.validate_shape()?;
    if record.space_id != *expected_space_id || root_public_key.space_id()? != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "access record belongs to another Space".into(),
        });
    }
    let payload = canonical_cbor(&SpaceAccessBody::of(record))?;
    verify_hybrid_signature(
        root_public_key,
        ACCESS_RECORD_TAG,
        &payload,
        &record.signature,
    )
}

/// Raw bytes as a CBOR byte string.
struct ByteString(Vec<u8>);

impl Serialize for ByteString {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.0)
    }
}

/// `member_keys_digest`: hash of the member's signing key and its base64 `ML-KEM-768` key.
pub fn member_keys_digest(
    signing_key: &HybridSigningPublicKey,
    encaps_key_b64: &str,
) -> Result<Blake3Digest> {
    let encaps_key = ByteString(check_encapsulation_key(encaps_key_b64)?);
    Ok(Blake3Digest::hash(&canonical_cbor(&(
        signing_key,
        encaps_key,
    ))?))
}

fn rekey_aad(
    space_id: &SpaceId,
    member: &IrohEndpointId,
    keys_digest: &Blake3Digest,
    key_id: &KeyId,
) -> Vec<u8> {
    let mut aad = REKEY_AAD_PREFIX.to_vec();
    aad.extend_from_slice(space_id.to_hex().as_bytes());
    aad.push(0);
    aad.extend_from_slice(member.to_hex().as_bytes());
    aad.push(0);
    aad.extend_from_slice(keys_digest.as_bytes());
    aad.extend_from_slice(key_id.as_bytes());
    assert_eq!(aad.len(), REKEY_AAD_PREFIX.len() + 2 * 65 + 32 + 16);
    aad
}

fn details_aad(space_id: &SpaceId, key_id: &KeyId) -> Vec<u8> {
    let mut aad = ACCESS_DETAILS_AAD_PREFIX.to_vec();
    aad.extend_from_slice(space_id.to_hex().as_bytes());
    aad.push(0);
    aad.extend_from_slice(key_id.as_bytes());
    assert_eq!(aad.len(), ACCESS_DETAILS_AAD_PREFIX.len() + 65 + 16);
    aad
}

/// Seal the keys of the generation of `keys` for one member.
pub(crate) fn seal_delivery(
    keys: &SpaceDomainKeys,
    space_id: &SpaceId,
    member: &IrohEndpointId,
    keys_digest: Blake3Digest,
    encaps_key_b64: &str,
) -> Result<KeyDelivery> {
    let mut plaintext = Zeroizing::new([0u8; DELIVERED_KEYS_BYTES]);
    plaintext[..AEAD_KEY_BYTES].copy_from_slice(&keys.k_obj_root);
    plaintext[AEAD_KEY_BYTES..].copy_from_slice(&keys.k_wire_psk);
    let aad = rekey_aad(space_id, member, &keys_digest, &keys.key_id);
    let sealed = MlKem768KeyPair::encapsulate_for(encaps_key_b64, &aad, &*plaintext)?;
    assert_eq!(
        sealed.sealed_subkeys_b64.len(),
        crate::model::access::SEALED_KEYS_B64_LEN
    );
    Ok(KeyDelivery {
        member: keys.endpoint_token(member),
        member_keys_digest: keys_digest,
        mlkem768_ciphertext_b64: sealed.mlkem768_ciphertext_b64,
        sealed_keys_b64: sealed.sealed_subkeys_b64,
    })
}

/// `k_obj_root` and `k_wire_psk` of one generation, as a member receives them.
pub(crate) struct DeliveredKeys {
    pub k_obj_root: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    pub k_wire_psk: Zeroizing<[u8; AEAD_KEY_BYTES]>,
}

/// Open a delivery made for `member` with the keys behind `keys_digest`.
pub(crate) fn open_delivery(
    kem: &MlKem768KeyPair,
    space_id: &SpaceId,
    key_id: &KeyId,
    member: &IrohEndpointId,
    delivery: &KeyDelivery,
) -> Result<DeliveredKeys> {
    let aad = rekey_aad(space_id, member, &delivery.member_keys_digest, key_id);
    let plaintext = kem.decapsulate_bundle(
        &delivery.mlkem768_ciphertext_b64,
        &delivery.sealed_keys_b64,
        &aad,
    )?;
    let halves = plaintext
        .split_first_chunk::<AEAD_KEY_BYTES>()
        .and_then(|(root, rest)| Some((*root, <[u8; AEAD_KEY_BYTES]>::try_from(rest).ok()?)));
    let (k_obj_root, k_wire_psk) = halves.ok_or_else(|| SpaceError::Crypto {
        reason: "a key delivery must hold 64 bytes".into(),
    })?;
    Ok(DeliveredKeys {
        k_obj_root: Zeroizing::new(k_obj_root),
        k_wire_psk: Zeroizing::new(k_wire_psk),
    })
}

/// Seal `details` under the generation of `keys`.
pub(crate) fn seal_details(
    keys: &SpaceDomainKeys,
    space_id: &SpaceId,
    details: &AccessDetails,
) -> Result<SealedEnvelope> {
    seal_envelope(keys, &details_aad(space_id, &keys.key_id), details)
}

/// Open and check the details of `record` with keys that include its generation.
pub fn open_access_details(keys: &SpaceDomainKeys, record: &SpaceAccess) -> Result<AccessDetails> {
    let aad = details_aad(&record.space_id, &record.key_id);
    let details: AccessDetails = open_envelope(keys, &aad, &record.details)?;
    details.validate(&record.replaces)?;
    Ok(details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{
        aead::{open_aead, seal_local_blob},
        attach::{attach_aad, open_attach_subkeys, seal_attach_subkeys, AttachSubkeys},
        records::sign_space_grant,
    };
    use crate::{fakes::first_access, limits::AEAD_NONCE_BYTES, model::GrantRole};
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};

    const MASTER: [u8; 32] = [3; 32];

    fn member() -> IrohEndpointId {
        IrohEndpointId::from_bytes([0xAB; 32])
    }

    #[test]
    fn a_new_generation_changes_two_of_the_four_keys() {
        let first = SpaceDomainKeys::derive_from_master(&MASTER, KeyId::FIRST);
        let other = SpaceDomainKeys::derive_from_master(&MASTER, KeyId::from_bytes([1; 16]));
        assert_eq!(first.k_name, other.k_name);
        assert_eq!(first.k_local_root, other.k_local_root);
        assert_ne!(first.k_obj_root, other.k_obj_root);
        assert_ne!(first.k_wire_psk, other.k_wire_psk);
        assert_eq!(
            first.endpoint_token(&member()),
            other.endpoint_token(&member())
        );

        // As the specification writes it, without the code above.
        let material = [[3; 32].as_slice(), [1; 16].as_slice()].concat();
        let context = "kleya-space 2026-12 v1 s3-object-prf";
        assert_eq!(other.k_obj_root, blake3::derive_key(context, &material));
        let context = "kleya-space 2026-12 v1 wire-psk";
        assert_eq!(other.k_wire_psk, blake3::derive_key(context, &material));
        let context = "kleya-space 2026-12 v1 s3-name-mac";
        assert_eq!(other.k_name, blake3::derive_key(context, &MASTER));
    }

    #[test]
    fn associated_data_is_written_as_specified() {
        let space_id = HybridSigningKeyPair::generate().unwrap().space_id();
        let digest = Blake3Digest::from_bytes([0xCD; 32]);
        let key_id = KeyId::from_bytes([0xEF; 16]);
        let mut expected = b"kleya-space-rekey-v1\0".to_vec();
        expected.extend_from_slice(format!("{space_id}\0{}\0", "ab".repeat(32)).as_bytes());
        expected.extend_from_slice(&[0xCD; 32]);
        expected.extend_from_slice(&[0xEF; 16]);
        assert_eq!(rekey_aad(&space_id, &member(), &digest, &key_id), expected);
        assert_eq!(expected.len(), 199);

        let mut expected = b"kleya-space-access-details-v1\0".to_vec();
        expected.extend_from_slice(format!("{space_id}\0").as_bytes());
        expected.extend_from_slice(&[0xEF; 16]);
        assert_eq!(details_aad(&space_id, &key_id), expected);
        assert_eq!(expected.len(), 111);
    }

    #[test]
    fn a_delivery_opens_as_specified_and_only_for_whom_it_was_made() {
        let space_id = HybridSigningKeyPair::generate().unwrap().space_id();
        let kem = MlKem768KeyPair::generate().unwrap();
        let keys = SpaceDomainKeys::derive_from_master(&MASTER, KeyId::from_bytes([1; 16]));
        let digest = Blake3Digest::from_bytes([0xCD; 32]);
        let encaps_key = kem.encapsulation_key_b64();
        let delivery = seal_delivery(&keys, &space_id, &member(), digest, &encaps_key).unwrap();

        let ciphertext = B64.decode(&delivery.mlkem768_ciphertext_b64).unwrap();
        let context = "kleya-space 2026-12 v1 mlkem768-subkey-wrap";
        let shared = kem.decapsulate(&ciphertext).unwrap();
        let key = blake3::derive_key(context, &*shared);
        let sealed = B64.decode(&delivery.sealed_keys_b64).unwrap();
        assert_eq!(sealed.len(), 92);
        let (nonce, body) = sealed.split_first_chunk::<AEAD_NONCE_BYTES>().unwrap();
        let aad = rekey_aad(&space_id, &member(), &digest, &keys.key_id);
        let plaintext = open_aead(&key, nonce, &aad, body).unwrap();
        assert_eq!(plaintext, [keys.k_obj_root, keys.k_wire_psk].concat());

        let open = |kem: &MlKem768KeyPair, space: &SpaceId, id: &KeyId, to: &IrohEndpointId| {
            open_delivery(kem, space, id, to, &delivery).is_ok()
        };
        let other_kem = MlKem768KeyPair::generate().unwrap();
        let other_space = HybridSigningKeyPair::generate().unwrap().space_id();
        let other_member = IrohEndpointId::from_bytes([1; 32]);
        assert!(open(&kem, &space_id, &keys.key_id, &member()));
        assert!(!open(&other_kem, &space_id, &keys.key_id, &member()));
        assert!(!open(&kem, &other_space, &keys.key_id, &member()));
        assert!(!open(&kem, &space_id, &KeyId::FIRST, &member()));
        assert!(!open(&kem, &space_id, &keys.key_id, &other_member));
        let other_keys = KeyDelivery {
            member_keys_digest: Blake3Digest::from_bytes([0xCE; 32]),
            ..delivery.clone()
        };
        let opened = open_delivery(&kem, &space_id, &keys.key_id, &member(), &other_keys);
        assert!(opened.is_err());
    }

    #[test]
    fn a_delivery_is_not_an_attach_bundle_nor_the_other_way_round() {
        let (root, kem) = (
            HybridSigningKeyPair::generate().unwrap(),
            MlKem768KeyPair::generate().unwrap(),
        );
        let signer = HybridSigningKeyPair::generate().unwrap();
        let keys = SpaceDomainKeys::derive_from_master(&MASTER, KeyId::FIRST);
        let (space_id, encaps_key) = (root.space_id(), kem.encapsulation_key_b64());
        let grant = sign_space_grant(
            &root,
            &first_access(&keys),
            member(),
            signer.public_key().clone(),
            GrantRole::Writer,
            vec![],
            1_000,
            2_000,
        );
        let grant = grant.unwrap();
        let digest = member_keys_digest(signer.public_key(), &encaps_key).unwrap();
        let delivery = seal_delivery(&keys, &space_id, &member(), digest, &encaps_key).unwrap();
        let (ciphertext, sealed) = (&delivery.mlkem768_ciphertext_b64, &delivery.sealed_keys_b64);
        assert!(open_attach_subkeys(&kem, &grant, ciphertext, sealed).is_err());

        let subkeys = AttachSubkeys {
            domain_keys: keys.clone(),
            root_public_key: root.public_key().clone(),
            s3_credentials: None,
        };
        let bundle = seal_attach_subkeys(&encaps_key, &grant, &subkeys).unwrap();
        let as_delivery = KeyDelivery {
            mlkem768_ciphertext_b64: bundle.mlkem768_ciphertext_b64,
            sealed_keys_b64: bundle.sealed_subkeys_b64,
            ..delivery
        };
        assert!(open_delivery(&kem, &space_id, &KeyId::FIRST, &member(), &as_delivery).is_err());

        // Not even with 64 bytes in it, because the associated data differs.
        let shared = B64.decode(&as_delivery.mlkem768_ciphertext_b64).unwrap();
        let key = crate::crypto::aead::subkey_wrap_key(&*kem.decapsulate(&shared).unwrap());
        let blob = seal_local_blob(&key, &attach_aad(&grant).unwrap(), &[0; 64]).unwrap();
        let as_delivery = KeyDelivery {
            sealed_keys_b64: B64.encode(blob),
            ..as_delivery
        };
        assert!(open_delivery(&kem, &space_id, &KeyId::FIRST, &member(), &as_delivery).is_err());
    }

    #[test]
    fn details_open_as_specified() {
        let space_id = HybridSigningKeyPair::generate().unwrap().space_id();
        let keys = SpaceDomainKeys::derive_from_master(&MASTER, KeyId::from_bytes([1; 16]));
        let details = AccessDetails {
            older_keys_b64: vec![],
            leases: vec![],
        };
        let sealed = seal_details(&keys, &space_id, &details).unwrap();
        assert_eq!(sealed.key_id, keys.key_id);
        let (salt, nonce, ciphertext) = sealed.decode_parts().unwrap();
        let key = *blake3::keyed_hash(&keys.k_obj_root, &salt).as_bytes();
        let aad = details_aad(&space_id, &keys.key_id);
        let plaintext = open_aead(&key, &nonce, &aad, &ciphertext).unwrap();
        assert_eq!(plaintext, canonical_cbor(&details).unwrap());
    }
}
