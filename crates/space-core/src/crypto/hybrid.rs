//! Hybrid post-quantum + classical signing (`ML-DSA-65 + Ed25519`) via `aws-lc-rs`.

use crate::{
    crypto::aead::random_bytes,
    error::{Result, SpaceError},
    limits::{
        ED25519_PUB_BYTES, ED25519_SEED_BYTES, ED25519_SIG_BYTES, ML_DSA_65_PUB_BYTES,
        ML_DSA_65_SEED_BYTES, ML_DSA_65_SIG_BYTES,
    },
    model::{HybridSignature, HybridSigningPublicKey, KeyEnvelope, SpaceId},
};
use aws_lc_rs::signature::{
    Ed25519KeyPair, KeyPair as _, PqdsaKeyPair, UnparsedPublicKey, ED25519, ML_DSA_65,
    ML_DSA_65_SIGNING,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Serialize;
use zeroize::Zeroizing;

/// Domain separation prefix for all `kleya-space` hybrid signatures.
pub const SIG_DOMAIN_PREFIX: &[u8] = b"kleya-space-sig-v1\0";

fn encode_raw_cbor_value(val: &ciborium::Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    ciborium::into_writer(val, &mut out).map_err(|e| SpaceError::Serialization {
        reason: format!("CBOR encoding failed: {e}"),
    })?;
    Ok(out)
}

fn canonicalize_cbor_value(val: ciborium::Value) -> Result<ciborium::Value> {
    match val {
        ciborium::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(canonicalize_cbor_value(item)?);
            }
            Ok(ciborium::Value::Array(out))
        }
        ciborium::Value::Map(entries) => {
            let mut keyed: Vec<(Vec<u8>, ciborium::Value, ciborium::Value)> =
                Vec::with_capacity(entries.len());
            for (k, v) in entries {
                let canon_k = canonicalize_cbor_value(k)?;
                let canon_v = canonicalize_cbor_value(v)?;
                let k_bytes = encode_raw_cbor_value(&canon_k)?;
                keyed.push((k_bytes, canon_k, canon_v));
            }
            // RFC 8949 §4.2.1: sort map keys in bytewise lexicographic order of deterministic CBOR.
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            for pair in keyed.windows(2) {
                if pair[0].0 == pair[1].0 {
                    return Err(SpaceError::Serialization {
                        reason: "duplicate map key in canonical CBOR".into(),
                    });
                }
            }
            let sorted = keyed.into_iter().map(|(_, k, v)| (k, v)).collect();
            Ok(ciborium::Value::Map(sorted))
        }
        ciborium::Value::Tag(tag, inner) => Ok(ciborium::Value::Tag(
            tag,
            Box::new(canonicalize_cbor_value(*inner)?),
        )),
        ciborium::Value::Float(f) if f.is_nan() => Err(SpaceError::Serialization {
            reason: "NaN float forbidden in canonical CBOR".into(),
        }),
        other => Ok(other),
    }
}

/// Serialize a value to RFC 8949 §4.2 deterministic canonical CBOR bytes.
pub fn canonical_cbor<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let raw_val = ciborium::Value::serialized(value).map_err(|e| SpaceError::Serialization {
        reason: format!("CBOR value conversion failed: {e}"),
    })?;
    let canon_val = canonicalize_cbor_value(raw_val)?;
    let out = encode_raw_cbor_value(&canon_val)?;
    debug_assert_ne!(out.len(), 0);
    Ok(out)
}

fn build_signature_transcript(record_tag: &str, cbor_payload: &[u8]) -> Result<Vec<u8>> {
    if record_tag.is_empty() || !record_tag.is_ascii() || record_tag.contains('\0') {
        return Err(SpaceError::Validation {
            reason: "signature record_tag must be non-empty ASCII without NUL".into(),
        });
    }
    let mut transcript =
        Vec::with_capacity(SIG_DOMAIN_PREFIX.len() + record_tag.len() + 1 + cbor_payload.len());
    transcript.extend_from_slice(SIG_DOMAIN_PREFIX);
    transcript.extend_from_slice(record_tag.as_bytes());
    transcript.push(0);
    transcript.extend_from_slice(cbor_payload);
    Ok(transcript)
}

/// Hybrid `ML-DSA-65 + Ed25519` signing keypair backed by 32-byte zeroizing seeds.
pub struct HybridSigningKeyPair {
    mldsa65_seed: Zeroizing<[u8; ML_DSA_65_SEED_BYTES]>,
    ed25519_seed: Zeroizing<[u8; ED25519_SEED_BYTES]>,
    mldsa65: PqdsaKeyPair,
    ed25519: Ed25519KeyPair,
    public_key: HybridSigningPublicKey,
    space_id: SpaceId,
}

/// Decoded secrets reconstructed from a [`KeyEnvelope`].
pub struct DecodedKeyEnvelope {
    /// Reconstructed hybrid root signing keypair.
    pub signer: HybridSigningKeyPair,
    /// 32-byte Space Master AEAD key.
    pub master_key: Zeroizing<[u8; 32]>,
    /// Optional 32-byte persistent local-disk salt.
    pub local_disk_salt: Option<Zeroizing<[u8; 32]>>,
}

impl HybridSigningKeyPair {
    /// Generate a fresh hybrid `ML-DSA-65 + Ed25519` keypair from OS randomness.
    pub fn generate() -> Result<Self> {
        let mldsa_seed = Zeroizing::new(random_bytes::<ML_DSA_65_SEED_BYTES>()?);
        let ed_seed = Zeroizing::new(random_bytes::<ED25519_SEED_BYTES>()?);
        Self::from_seeds(*mldsa_seed, *ed_seed)
    }

    /// Deterministically reconstruct both keypairs from their 32-byte seeds via
    /// `PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &seed)` and `Ed25519KeyPair::from_seed_unchecked`.
    pub fn from_seeds(
        mldsa65_seed: [u8; ML_DSA_65_SEED_BYTES],
        ed25519_seed: [u8; ED25519_SEED_BYTES],
    ) -> Result<Self> {
        let mldsa65_seed = Zeroizing::new(mldsa65_seed);
        let ed25519_seed = Zeroizing::new(ed25519_seed);
        let mldsa65 = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, mldsa65_seed.as_slice())
            .map_err(|_| SpaceError::Crypto {
                reason: "ML-DSA-65 reconstruction from seed failed".into(),
            })?;
        let ed25519 =
            Ed25519KeyPair::from_seed_unchecked(ed25519_seed.as_slice()).map_err(|_| {
                SpaceError::Crypto {
                    reason: "Ed25519 reconstruction from seed failed".into(),
                }
            })?;
        let mldsa_pub = mldsa65.public_key().as_ref();
        let ed_pub = ed25519.public_key().as_ref();
        assert_eq!(mldsa_pub.len(), ML_DSA_65_PUB_BYTES);
        assert_eq!(ed_pub.len(), ED25519_PUB_BYTES);
        let public_key = HybridSigningPublicKey::from_raw(mldsa_pub, ed_pub)?;
        let space_id = SpaceId::from_raw_pubkeys(mldsa_pub, ed_pub);
        Ok(Self {
            mldsa65_seed,
            ed25519_seed,
            mldsa65,
            ed25519,
            public_key,
            space_id,
        })
    }

    /// Reconstruct the root signing keypair and master key from a [`KeyEnvelope`].
    pub fn from_key_envelope(envelope: &KeyEnvelope) -> Result<DecodedKeyEnvelope> {
        if envelope.version != 1 {
            return Err(SpaceError::Validation {
                reason: format!("unsupported KeyEnvelope version {}", envelope.version),
            });
        }
        let decode_32 = |b64: &str, name: &'static str| -> Result<Zeroizing<[u8; 32]>> {
            let raw = Zeroizing::new(B64.decode(b64).map_err(|_| SpaceError::Crypto {
                reason: format!("invalid base64 in KeyEnvelope.{name}"),
            })?);
            let arr: [u8; 32] = raw.as_slice().try_into().map_err(|_| SpaceError::Crypto {
                reason: format!("KeyEnvelope.{name} must decode to 32 bytes"),
            })?;
            Ok(Zeroizing::new(arr))
        };
        let mldsa_seed = decode_32(&envelope.mldsa65_seed_b64, "mldsa65_seed_b64")?;
        let ed_seed = decode_32(&envelope.ed25519_seed_b64, "ed25519_seed_b64")?;
        let master_key = decode_32(&envelope.master_aead_key_b64, "master_aead_key_b64")?;
        let local_salt = envelope
            .local_disk_salt_b64
            .as_deref()
            .map(|s| decode_32(s, "local_disk_salt_b64"))
            .transpose()?;
        let signer = Self::from_seeds(*mldsa_seed, *ed_seed)?;
        if signer.space_id != envelope.space_id {
            return Err(SpaceError::Crypto {
                reason: "KeyEnvelope space_id does not match reconstructed root public key".into(),
            });
        }
        Ok(DecodedKeyEnvelope {
            signer,
            master_key,
            local_disk_salt: local_salt,
        })
    }

    /// Export this keypair plus `master_aead_key` and optional `local_disk_salt` into a
    /// compact [`KeyEnvelope`] (`< 400` bytes JSON).
    #[must_use]
    pub fn to_key_envelope(
        &self,
        master_aead_key: &[u8; 32],
        local_disk_salt: Option<&[u8; 32]>,
    ) -> KeyEnvelope {
        KeyEnvelope {
            version: 1,
            space_id: self.space_id,
            mldsa65_seed_b64: B64.encode(self.mldsa65_seed.as_slice()),
            ed25519_seed_b64: B64.encode(self.ed25519_seed.as_slice()),
            master_aead_key_b64: B64.encode(master_aead_key),
            local_disk_salt_b64: local_disk_salt.map(|s| B64.encode(s)),
        }
    }

    /// Return the composite public verifying key bundle.
    #[must_use]
    pub const fn public_key(&self) -> &HybridSigningPublicKey {
        &self.public_key
    }

    /// Return the deterministic [`SpaceId`] derived from this keypair's public key.
    #[must_use]
    pub const fn space_id(&self) -> SpaceId {
        self.space_id
    }

    /// Return the raw 32-byte `Ed25519` seed (used for OpenSSH `SSHSIG` commit signing).
    #[must_use]
    pub fn ed25519_seed(&self) -> &[u8; ED25519_SEED_BYTES] {
        &self.ed25519_seed
    }

    /// Sign a domain-separated record transcript:
    /// `b"kleya-space-sig-v1\0" || record_tag || b"\0" || cbor_payload`.
    pub fn sign_record(&self, record_tag: &str, cbor_payload: &[u8]) -> Result<HybridSignature> {
        let transcript = build_signature_transcript(record_tag, cbor_payload)?;
        let mut pq_sig = vec![0u8; ML_DSA_65_SIG_BYTES];
        let written =
            self.mldsa65
                .sign(&transcript, &mut pq_sig)
                .map_err(|_| SpaceError::Crypto {
                    reason: "ML-DSA-65 signing failed".into(),
                })?;
        if written != ML_DSA_65_SIG_BYTES {
            return Err(SpaceError::Crypto {
                reason: "unexpected ML-DSA-65 signature length".into(),
            });
        }
        let ed_sig = self.ed25519.sign(&transcript);
        assert_eq!(ed_sig.as_ref().len(), ED25519_SIG_BYTES);
        HybridSignature::from_raw(&pq_sig, ed_sig.as_ref())
    }
}

/// Verify BOTH the `ML-DSA-65` and `Ed25519` halves of a [`HybridSignature`] over the
/// domain-separated transcript `b"kleya-space-sig-v1\0" || record_tag || b"\0" || cbor_payload`.
pub fn verify_hybrid_signature(
    public_key: &HybridSigningPublicKey,
    record_tag: &str,
    cbor_payload: &[u8],
    signature: &HybridSignature,
) -> Result<()> {
    let (mldsa_pub, ed_pub) = public_key.decode_raw()?;
    let (mldsa_sig, ed_sig) = signature.decode_raw()?;
    let transcript = build_signature_transcript(record_tag, cbor_payload)?;

    UnparsedPublicKey::new(&ML_DSA_65, &mldsa_pub)
        .verify(&transcript, &mldsa_sig)
        .map_err(|_| SpaceError::SignatureInvalid {
            reason: format!("ML-DSA-65 signature invalid for '{record_tag}'"),
        })?;
    UnparsedPublicKey::new(&ED25519, &ed_pub)
        .verify(&transcript, &ed_sig)
        .map_err(|_| SpaceError::SignatureInvalid {
            reason: format!("Ed25519 signature invalid for '{record_tag}'"),
        })?;
    Ok(())
}
