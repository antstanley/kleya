//! `ChaCha20-Poly1305` AEAD sealing/opening, `SealedEnvelope`, `SealedCredentials`,
//! local disk blob encryption, and `ML-KEM-768` subkey encapsulation.

use crate::{
    crypto::{
        hybrid::{canonical_cbor, verify_hybrid_signature, HybridSigningKeyPair},
        kdf::SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    limits::{
        AEAD_KEY_BYTES, AEAD_NONCE_BYTES, AEAD_SALT_BYTES, AEAD_TAG_BYTES, ML_KEM_768_CT_BYTES,
        ML_KEM_768_EK_BYTES, ML_KEM_768_SS_BYTES, SESSION_PACKET_BYTES_MAX,
    },
    model::{HybridSigningPublicKey, KeyId, SealedCredentials, SealedEnvelope, SpaceId},
};
use aws_lc_rs::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305},
    kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768},
    rand::{SecureRandom, SystemRandom},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{de::DeserializeOwned, Serialize};
use zeroize::Zeroizing;

/// Fill a fixed-size array with cryptographically secure OS randomness.
pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| SpaceError::Crypto {
            reason: "OS CSPRNG failed".into(),
        })?;
    Ok(out)
}

/// Seal `plaintext` with RFC 8439 `ChaCha20-Poly1305` (`aws-lc-rs`).
pub fn seal_aead(
    key: &[u8; AEAD_KEY_BYTES],
    nonce: &[u8; AEAD_NONCE_BYTES],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).map_err(|_| SpaceError::Crypto {
        reason: "failed to construct ChaCha20-Poly1305 key".into(),
    })?;
    let cipher = LessSafeKey::new(unbound);
    let mut buf = Vec::with_capacity(plaintext.len() + AEAD_TAG_BYTES);
    buf.extend_from_slice(plaintext);
    cipher
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(aad),
            &mut buf,
        )
        .map_err(|_| SpaceError::Crypto {
            reason: "ChaCha20-Poly1305 seal failed".into(),
        })?;
    assert_eq!(buf.len(), plaintext.len() + AEAD_TAG_BYTES);
    Ok(buf)
}

/// Decrypt and authenticate `ciphertext_with_tag` with `ChaCha20-Poly1305`.
pub fn open_aead(
    key: &[u8; AEAD_KEY_BYTES],
    nonce: &[u8; AEAD_NONCE_BYTES],
    aad: &[u8],
    ciphertext_with_tag: &[u8],
) -> Result<Vec<u8>> {
    if ciphertext_with_tag.len() < AEAD_TAG_BYTES {
        return Err(SpaceError::Crypto {
            reason: "ciphertext shorter than AEAD authentication tag".into(),
        });
    }
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).map_err(|_| SpaceError::Crypto {
        reason: "failed to construct ChaCha20-Poly1305 key".into(),
    })?;
    let cipher = LessSafeKey::new(unbound);
    let mut buf = ciphertext_with_tag.to_vec();
    let plain_len = cipher
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(aad),
            &mut buf,
        )
        .map_err(|_| SpaceError::Crypto {
            reason: "ChaCha20-Poly1305 authentication failed".into(),
        })?
        .len();
    buf.truncate(plain_len);
    Ok(buf)
}

/// Seal a JSON/CBOR-serializable S3 control record inside a fresh-salt [`SealedEnvelope`].
pub fn seal_envelope<T: Serialize>(
    keys: &SpaceDomainKeys,
    aad: &[u8],
    value: &T,
) -> Result<SealedEnvelope> {
    let plaintext = canonical_cbor(value)?;
    let salt: [u8; AEAD_SALT_BYTES] = random_bytes()?;
    let nonce: [u8; AEAD_NONCE_BYTES] = random_bytes()?;
    let k_obj = keys.derive_object_key(&keys.key_id, &salt)?;
    let ciphertext = seal_aead(&k_obj, &nonce, aad, &plaintext)?;
    let env = SealedEnvelope {
        version: 1,
        key_id: keys.key_id,
        salt_b64: B64.encode(salt),
        nonce_b64: B64.encode(nonce),
        ciphertext_b64: B64.encode(ciphertext),
    };
    debug_assert_eq!(env.salt_b64.len(), 44);
    debug_assert_eq!(env.nonce_b64.len(), 16);
    Ok(env)
}

/// Open and deserialize a [`SealedEnvelope`] verifying its AEAD tag against `aad`.
pub fn open_envelope<T: DeserializeOwned>(
    keys: &SpaceDomainKeys,
    aad: &[u8],
    envelope: &SealedEnvelope,
) -> Result<T> {
    let (salt, nonce, ciphertext) = envelope.decode_parts()?;
    let k_obj = keys.derive_object_key(&envelope.key_id, &salt)?;
    let plaintext = Zeroizing::new(open_aead(&k_obj, &nonce, aad, &ciphertext)?);
    ciborium::from_reader(plaintext.as_slice()).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to decode SealedEnvelope payload: {e}"),
    })
}

/// Seal a host-local disk blob (`redb` value, `NVMe` chunk cache entry, or 64 KiB upper extent)
/// under `k_local` with a fresh 12-byte random nonce prepended to the ciphertext.
pub fn seal_local_blob(
    k_local: &[u8; AEAD_KEY_BYTES],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let nonce: [u8; AEAD_NONCE_BYTES] = random_bytes()?;
    let ciphertext = seal_aead(k_local, &nonce, aad, plaintext)?;
    let mut out = Vec::with_capacity(AEAD_NONCE_BYTES + ciphertext.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    assert_eq!(
        out.len(),
        AEAD_NONCE_BYTES + plaintext.len() + AEAD_TAG_BYTES
    );
    Ok(out)
}

/// Open a host-local disk blob previously sealed with [`seal_local_blob`].
pub fn open_local_blob(
    k_local: &[u8; AEAD_KEY_BYTES],
    aad: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>> {
    if sealed.len() < AEAD_NONCE_BYTES + AEAD_TAG_BYTES {
        return Err(SpaceError::Crypto {
            reason: "sealed local blob truncated".into(),
        });
    }
    let nonce: [u8; AEAD_NONCE_BYTES] =
        sealed[..AEAD_NONCE_BYTES]
            .try_into()
            .map_err(|_| SpaceError::Crypto {
                reason: "invalid local blob nonce slice".into(),
            })?;
    open_aead(k_local, &nonce, aad, &sealed[AEAD_NONCE_BYTES..])
}

fn credentials_aad(space_id: &SpaceId, generation: u64, expires: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(22 + 64 + 1 + 8 + 8);
    aad.extend_from_slice(b"kleya-space-creds-v1\0");
    aad.extend_from_slice(space_id.to_hex().as_bytes());
    aad.push(0);
    aad.extend_from_slice(&generation.to_be_bytes());
    aad.extend_from_slice(&expires.to_be_bytes());
    aad
}

#[derive(Serialize)]
struct SealedCredentialsBody<'a> {
    version: u32,
    space_id: &'a SpaceId,
    generation: u64,
    key_id: &'a KeyId,
    expires: u64,
    salt_b64: &'a str,
    nonce_b64: &'a str,
    ciphertext_b64: &'a str,
}

/// Seal a serialized `SessionPacket` (`<= 48 KiB`) into a root-signed [`SealedCredentials`].
pub fn seal_credentials(
    keys: &SpaceDomainKeys,
    root_signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    generation: u64,
    expires: u64,
    session_packet_bytes: &[u8],
) -> Result<SealedCredentials> {
    if session_packet_bytes.len() > SESSION_PACKET_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "SessionPacket",
            bytes: session_packet_bytes.len(),
            max: SESSION_PACKET_BYTES_MAX,
        });
    }
    if root_signer.space_id() != space_id {
        return Err(SpaceError::Unauthorized {
            reason: "root signer does not match space_id".into(),
        });
    }
    let salt: [u8; AEAD_SALT_BYTES] = random_bytes()?;
    let nonce: [u8; AEAD_NONCE_BYTES] = random_bytes()?;
    let k_creds = keys.derive_object_key(&keys.key_id, &salt)?;
    let aad = credentials_aad(&space_id, generation, expires);
    let ciphertext = seal_aead(&k_creds, &nonce, &aad, session_packet_bytes)?;
    let salt_b64 = B64.encode(salt);
    let nonce_b64 = B64.encode(nonce);
    let ciphertext_b64 = B64.encode(ciphertext);
    let body = SealedCredentialsBody {
        version: 1,
        space_id: &space_id,
        generation,
        key_id: &keys.key_id,
        expires,
        salt_b64: &salt_b64,
        nonce_b64: &nonce_b64,
        ciphertext_b64: &ciphertext_b64,
    };
    let payload = canonical_cbor(&body)?;
    let signature = root_signer.sign_record("sealed-credentials", &payload)?;
    Ok(SealedCredentials {
        version: 1,
        space_id,
        generation,
        key_id: keys.key_id,
        expires,
        salt_b64,
        nonce_b64,
        ciphertext_b64,
        signature,
    })
}

/// Verify root signature, expiry, and AEAD tag of a [`SealedCredentials`] packet and
/// return the decrypted `SessionPacket` bytes.
pub fn open_credentials(
    keys: &SpaceDomainKeys,
    root_public_key: &HybridSigningPublicKey,
    sealed: &SealedCredentials,
    now_unix: u64,
) -> Result<Zeroizing<Vec<u8>>> {
    if sealed.version != 1 {
        return Err(SpaceError::Validation {
            reason: format!("unsupported SealedCredentials version {}", sealed.version),
        });
    }
    if root_public_key.space_id()? != sealed.space_id {
        return Err(SpaceError::Unauthorized {
            reason: "root_public_key does not match SealedCredentials.space_id".into(),
        });
    }
    if now_unix >= sealed.expires {
        return Err(SpaceError::GrantExpired {
            expires_at: sealed.expires,
            now: now_unix,
        });
    }
    let body = SealedCredentialsBody {
        version: sealed.version,
        space_id: &sealed.space_id,
        generation: sealed.generation,
        key_id: &sealed.key_id,
        expires: sealed.expires,
        salt_b64: &sealed.salt_b64,
        nonce_b64: &sealed.nonce_b64,
        ciphertext_b64: &sealed.ciphertext_b64,
    };
    let payload = canonical_cbor(&body)?;
    verify_hybrid_signature(
        root_public_key,
        "sealed-credentials",
        &payload,
        &sealed.signature,
    )?;
    decrypt_credentials(keys, sealed)
}

/// Decrypt the packet with the key of the generation that it names.
///
/// This proves the generation and nothing else: neither the signature nor the expiry is checked.
pub fn decrypt_credentials(
    keys: &SpaceDomainKeys,
    sealed: &SealedCredentials,
) -> Result<Zeroizing<Vec<u8>>> {
    let salt_vec = B64
        .decode(&sealed.salt_b64)
        .map_err(|_| SpaceError::Crypto {
            reason: "invalid SealedCredentials salt_b64".into(),
        })?;
    let nonce_vec = B64
        .decode(&sealed.nonce_b64)
        .map_err(|_| SpaceError::Crypto {
            reason: "invalid SealedCredentials nonce_b64".into(),
        })?;
    let ciphertext = B64
        .decode(&sealed.ciphertext_b64)
        .map_err(|_| SpaceError::Crypto {
            reason: "invalid SealedCredentials ciphertext_b64".into(),
        })?;
    let salt: [u8; AEAD_SALT_BYTES] = salt_vec.try_into().map_err(|_| SpaceError::Crypto {
        reason: "SealedCredentials salt must be 32 bytes".into(),
    })?;
    let nonce: [u8; AEAD_NONCE_BYTES] = nonce_vec.try_into().map_err(|_| SpaceError::Crypto {
        reason: "SealedCredentials nonce must be 12 bytes".into(),
    })?;
    let k_creds = keys.derive_object_key(&sealed.key_id, &salt)?;
    let aad = credentials_aad(&sealed.space_id, sealed.generation, sealed.expires);
    let plaintext = open_aead(&k_creds, &nonce, &aad, &ciphertext)?;
    Ok(Zeroizing::new(plaintext))
}

const SUBKEY_WRAP_CTX: &str = "kleya-space 2026-12 v1 mlkem768-subkey-wrap";

/// Key that wraps a bundle or delivery encapsulated with `shared_secret`.
pub(crate) fn subkey_wrap_key(shared_secret: &[u8]) -> Zeroizing<[u8; AEAD_KEY_BYTES]> {
    Zeroizing::new(blake3::derive_key(SUBKEY_WRAP_CTX, shared_secret))
}

/// Check that keys can be encapsulated under a base64 `ML-KEM-768` encapsulation key, and return
/// its raw bytes.
pub fn check_encapsulation_key(encaps_key_b64: &str) -> Result<Vec<u8>> {
    let raw = B64.decode(encaps_key_b64).map_err(|_| SpaceError::Crypto {
        reason: "invalid base64 mlkem768_encaps_key_b64".into(),
    })?;
    // Encapsulating is the only complete check of a key.
    mlkem768_encapsulate(&raw)?;
    assert_eq!(raw.len(), ML_KEM_768_EK_BYTES);
    Ok(raw)
}

/// Output of `ML-KEM-768` subkey encapsulation for `SpaceIpcRequest::AttachGrant`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedSubkeyBundle {
    /// Base64 of the 1,088-byte `ML-KEM-768` ciphertext (1,452 chars).
    pub mlkem768_ciphertext_b64: String,
    /// Base64 of the AEAD-sealed subkey bundle (`nonce || ciphertext || tag`).
    pub sealed_subkeys_b64: String,
}

/// Encapsulate a fresh 32-byte shared secret under a raw 1,184-byte `ML-KEM-768`
/// encapsulation key, returning `(1,088-byte ciphertext, shared secret)`.
///
/// Used by the `kleya/space/1` inner peer handshake, where the shared secret is mixed
/// into the `k_wire_psk` `BLAKE3-XOF` key schedule rather than used as an AEAD key directly.
pub fn mlkem768_encapsulate(
    encaps_key: &[u8],
) -> Result<(Vec<u8>, Zeroizing<[u8; ML_KEM_768_SS_BYTES]>)> {
    if encaps_key.len() != ML_KEM_768_EK_BYTES {
        return Err(SpaceError::Crypto {
            reason: "ML-KEM-768 encapsulation key length mismatch".into(),
        });
    }
    let ek = EncapsulationKey::new(&ML_KEM_768, encaps_key).map_err(|_| SpaceError::Crypto {
        reason: "invalid ML-KEM-768 encapsulation key".into(),
    })?;
    let (ct, ss) = ek.encapsulate().map_err(|_| SpaceError::Crypto {
        reason: "ML-KEM-768 encapsulation failed".into(),
    })?;
    let shared: [u8; ML_KEM_768_SS_BYTES] =
        ss.as_ref().try_into().map_err(|_| SpaceError::Crypto {
            reason: "ML-KEM-768 shared secret length mismatch".into(),
        })?;
    let ciphertext = ct.as_ref().to_vec();
    assert_eq!(ciphertext.len(), ML_KEM_768_CT_BYTES);
    Ok((ciphertext, Zeroizing::new(shared)))
}

/// Ephemeral `ML-KEM-768` decapsulation keypair held in `kleya-spaced` memory for enrollment.
pub struct MlKem768KeyPair {
    dk: DecapsulationKey,
    ek_bytes: Vec<u8>,
}

impl MlKem768KeyPair {
    /// Generate a fresh `ML-KEM-768` keypair.
    pub fn generate() -> Result<Self> {
        let dk = DecapsulationKey::generate(&ML_KEM_768).map_err(|_| SpaceError::Crypto {
            reason: "ML-KEM-768 key generation failed".into(),
        })?;
        let ek = dk.encapsulation_key().map_err(|_| SpaceError::Crypto {
            reason: "ML-KEM-768 encapsulation key extraction failed".into(),
        })?;
        let raw = ek.key_bytes().map_err(|_| SpaceError::Crypto {
            reason: "ML-KEM-768 encapsulation key bytes failed".into(),
        })?;
        let ek_bytes = raw.as_ref().to_vec();
        assert_eq!(ek_bytes.len(), ML_KEM_768_EK_BYTES);
        Ok(Self { dk, ek_bytes })
    }

    /// Return the raw 1,184-byte encapsulation public key.
    #[must_use]
    pub fn encapsulation_key_bytes(&self) -> &[u8] {
        &self.ek_bytes
    }

    /// Encode the encapsulation key as standard 1,580-char base64.
    #[must_use]
    pub fn encapsulation_key_b64(&self) -> String {
        B64.encode(&self.ek_bytes)
    }

    /// Encapsulate and AEAD-seal `plaintext` under a peer's base64 `ML-KEM-768` encapsulation key.
    pub fn encapsulate_for(
        encaps_key_b64: &str,
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<SealedSubkeyBundle> {
        let ek_raw = B64.decode(encaps_key_b64).map_err(|_| SpaceError::Crypto {
            reason: "invalid base64 mlkem768_encaps_key_b64".into(),
        })?;
        if ek_raw.len() != ML_KEM_768_EK_BYTES {
            return Err(SpaceError::Crypto {
                reason: "ML-KEM-768 encapsulation key length mismatch".into(),
            });
        }
        let ek = EncapsulationKey::new(&ML_KEM_768, &ek_raw).map_err(|_| SpaceError::Crypto {
            reason: "invalid ML-KEM-768 encapsulation key".into(),
        })?;
        let (ct, ss) = ek.encapsulate().map_err(|_| SpaceError::Crypto {
            reason: "ML-KEM-768 encapsulation failed".into(),
        })?;
        assert_eq!(ct.as_ref().len(), ML_KEM_768_CT_BYTES);
        assert_eq!(ss.as_ref().len(), ML_KEM_768_SS_BYTES);
        let wrap_key = subkey_wrap_key(ss.as_ref());
        let sealed = seal_local_blob(&wrap_key, aad, plaintext)?;
        Ok(SealedSubkeyBundle {
            mlkem768_ciphertext_b64: B64.encode(ct.as_ref()),
            sealed_subkeys_b64: B64.encode(sealed),
        })
    }

    /// Decapsulate a raw 1,088-byte `ML-KEM-768` ciphertext into its 32-byte shared secret.
    pub fn decapsulate(&self, ciphertext: &[u8]) -> Result<Zeroizing<[u8; ML_KEM_768_SS_BYTES]>> {
        if ciphertext.len() != ML_KEM_768_CT_BYTES {
            return Err(SpaceError::Crypto {
                reason: "ML-KEM-768 ciphertext length mismatch".into(),
            });
        }
        let ss = self
            .dk
            .decapsulate(Ciphertext::from(ciphertext))
            .map_err(|_| SpaceError::Crypto {
                reason: "ML-KEM-768 decapsulation failed".into(),
            })?;
        let shared: [u8; ML_KEM_768_SS_BYTES] =
            ss.as_ref().try_into().map_err(|_| SpaceError::Crypto {
                reason: "ML-KEM-768 shared secret length mismatch".into(),
            })?;
        Ok(Zeroizing::new(shared))
    }

    /// Decapsulate and open a [`SealedSubkeyBundle`] received via `AttachGrant`.
    pub fn decapsulate_bundle(
        &self,
        mlkem768_ciphertext_b64: &str,
        sealed_subkeys_b64: &str,
        aad: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>> {
        let ct_raw = B64
            .decode(mlkem768_ciphertext_b64)
            .map_err(|_| SpaceError::Crypto {
                reason: "invalid base64 mlkem768_ciphertext_b64".into(),
            })?;
        if ct_raw.len() != ML_KEM_768_CT_BYTES {
            return Err(SpaceError::Crypto {
                reason: "ML-KEM-768 ciphertext length mismatch".into(),
            });
        }
        let sealed = B64
            .decode(sealed_subkeys_b64)
            .map_err(|_| SpaceError::Crypto {
                reason: "invalid base64 sealed_subkeys_b64".into(),
            })?;
        let ss = self
            .dk
            .decapsulate(Ciphertext::from(ct_raw.as_slice()))
            .map_err(|_| SpaceError::Crypto {
                reason: "ML-KEM-768 decapsulation failed".into(),
            })?;
        let wrap_key = subkey_wrap_key(ss.as_ref());
        let plaintext = open_local_blob(&wrap_key, aad, &sealed)?;
        Ok(Zeroizing::new(plaintext))
    }
}
