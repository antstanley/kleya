//! Durable identities, post-quantum hybrid proofs and launch-scoped trust transitions.
use super::{
    failure,
    storage::{self, atomic, optional},
};
use aws_lc_rs::{
    rand::{SecureRandom, SystemRandom},
    signature::{KeyPair as _, PqdsaKeyPair, UnparsedPublicKey, ML_DSA_65, ML_DSA_65_SIGNING},
};
use iroh::{EndpointId, SecretKey};
use kleya_core::{
    remote::{Enrollment, FRAME_MAX},
    Result,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use zeroize::Zeroizing;

pub const ML_DSA_65_PUB_BYTES: usize = 1952;
pub const ML_DSA_65_SIG_BYTES: usize = 3309;
pub const ML_KEM_768_EK_BYTES: usize = 1184;
pub const ML_KEM_768_CT_BYTES: usize = 1088;
pub const ML_KEM_768_SS_BYTES: usize = 32;
pub const TRANSCRIPT_BYTES: usize =
    8 * 4 + 14 + 32 * 4 + ML_KEM_768_EK_BYTES + ML_KEM_768_CT_BYTES + ML_DSA_65_PUB_BYTES;
const _: () = assert!(ML_DSA_65_PUB_BYTES == 1952 && ML_DSA_65_SIG_BYTES == 3309);
const _: () = assert!(
    ML_KEM_768_EK_BYTES == 1184 && ML_KEM_768_CT_BYTES == 1088 && ML_KEM_768_SS_BYTES == 32
);
const _: () = assert!(TRANSCRIPT_BYTES == 4398);

const FINGERPRINT_CONTEXT: &str = "kleya 2026-12-17 service fingerprint v2";
pub const ENROLL_SECRET_CONTEXT: &str = "kleya 2026-12-17 enroll-secret xof v1";
pub const ENROLL_MANUAL_CONTEXT: &str = "kleya 2026-12-17 enroll-manual xof v1";
pub const SESSION_REKEY_CONTEXT: &str = "kleya 2026-12-17 session-rekey xof v1";

pub fn random() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| failure("system random source failed"))?;
    Ok(bytes)
}

pub fn lock(dir: &Path) -> Result<File> {
    storage::private_dir(dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(dir.join("lock"))?;
    file.try_lock()
        .map_err(|_| failure("Kleya endpoint is busy"))?;
    Ok(file)
}

fn load_seed_32(path: &Path, create: bool) -> Result<Option<Zeroizing<[u8; 32]>>> {
    let Some(data) = optional(path, 32)? else {
        return Ok(None);
    };
    let bytes = Zeroizing::new(data);
    let meta = path.symlink_metadata()?;
    // A root console may read an existing key, for example to print the
    // fingerprint. Only the owner may create or replace one.
    let user = rustix::process::geteuid();
    if meta.mode() & 0o077 != 0
        || (meta.uid() != user.as_raw() && (create || !user.is_root()))
        || meta.nlink() != 1
    {
        return Err(failure("insecure endpoint key permissions"));
    }
    let raw: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| failure("invalid endpoint key"))?;
    Ok(Some(Zeroizing::new(raw)))
}

/// Call only under the endpoint lock. Missing keys must not silently rotate.
pub fn identity(dir: &Path, create: bool) -> Result<SecretKey> {
    let path = dir.join("identity");
    if let Some(seed) = load_seed_32(&path, create)? {
        return Ok(SecretKey::from_bytes(&seed));
    }
    if !create {
        return Err(failure("missing endpoint key"));
    }
    let key = SecretKey::generate();
    atomic(&path, Zeroizing::new(key.to_bytes()).as_slice())?;
    Ok(key)
}

/// Durable ML-DSA-65 signing key stored beside the transport identity.
pub fn pqc_identity(dir: &Path, create: bool) -> Result<PqdsaKeyPair> {
    let path = dir.join("pqc_identity");
    if let Some(seed) = load_seed_32(&path, create)? {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed.as_slice())
            .map_err(|_| failure("invalid post-quantum endpoint key"))?;
        debug_assert_eq!(key.public_key().as_ref().len(), ML_DSA_65_PUB_BYTES);
        return Ok(key);
    }
    if !create {
        return Err(failure("missing post-quantum endpoint key"));
    }
    let seed = Zeroizing::new(random()?);
    assert_eq!(seed.len(), 32);
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed.as_slice())
        .map_err(|_| failure("post-quantum key generation failed"))?;
    assert_eq!(key.public_key().as_ref().len(), ML_DSA_65_PUB_BYTES);
    atomic(&path, seed.as_slice())?;
    Ok(key)
}

/// Ephemeral or fixture ML-DSA-65 keypair backed by OS randomness.
pub fn pqc_generate() -> Result<PqdsaKeyPair> {
    let seed = Zeroizing::new(random()?);
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed.as_slice())
        .map_err(|_| failure("post-quantum key generation failed"))?;
    assert_eq!(key.public_key().as_ref().len(), ML_DSA_65_PUB_BYTES);
    assert_eq!(ML_DSA_65_SIGNING.signature_len(), ML_DSA_65_SIG_BYTES);
    Ok(key)
}

/// Lowercase 64-hex BLAKE3 digest of a raw ML-DSA-65 public key.
#[must_use]
pub fn pqc_digest(pqc_pub: &[u8]) -> String {
    debug_assert_eq!(pqc_pub.len(), ML_DSA_65_PUB_BYTES);
    blake3::hash(pqc_pub).to_hex().to_string()
}

/// Composite BLAKE3 fingerprint over the durable Ed25519 and ML-DSA-65 public keys.
#[must_use]
pub fn service_fingerprint(endpoint: EndpointId, pqc_pub: &[u8]) -> String {
    debug_assert_eq!(pqc_pub.len(), ML_DSA_65_PUB_BYTES);
    let mut hasher = blake3::Hasher::new_derive_key(FINGERPRINT_CONTEXT);
    for field in [endpoint.as_bytes().as_slice(), pqc_pub] {
        let len = u32::try_from(field.len()).unwrap_or(u32::MAX);
        hasher.update(&len.to_be_bytes());
        hasher.update(field);
    }
    let hex = hasher.finalize().to_hex().to_string();
    debug_assert_eq!(hex.len(), 64);
    hex
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Pending,
    Paired,
    Revoked,
}

fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn nullable<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub provider: String,
    pub account: String,
    pub region: String,
    pub instance: String,
    pub nonce: String,
    pub controller: EndpointId,
    #[serde(deserialize_with = "nullable")]
    pub service: Option<EndpointId>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub service_pqc: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub pairing_key: Option<String>,
    pub enrollment: Enrollment,
    pub state: State,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_key: Option<String>,
}

fn hex_32(encoded: &str, reason: &'static str) -> Result<[u8; 32]> {
    let mut out = [0; 32];
    hex::decode_to_slice(encoded, &mut out).map_err(|_| failure(reason))?;
    if hex::encode(out) != encoded {
        return Err(failure(reason));
    }
    Ok(out)
}

pub fn nonce_bytes(nonce: &str) -> Result<[u8; 32]> {
    hex_32(nonce, "invalid launch nonce")
}

impl Binding {
    pub fn pairing_key_bytes(&self) -> Result<Option<Zeroizing<[u8; 32]>>> {
        let Some(encoded) = &self.pairing_key else {
            return Ok(None);
        };
        let mut out = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(encoded, &mut *out)
            .map_err(|_| failure("inconsistent enrollment record"))?;
        if Zeroizing::new(hex::encode(*out)).as_str() != encoded {
            return Err(failure("inconsistent enrollment record"));
        }
        Ok(Some(out))
    }

    fn validate(&self) -> Result<()> {
        nonce_bytes(&self.nonce)?;
        let _ = self.pairing_key_bytes()?;
        if let Some(pqc) = &self.service_pqc {
            hex_32(pqc, "inconsistent enrollment record")?;
        }
        if [&self.provider, &self.account, &self.region, &self.instance]
            .iter()
            .any(|s| s.is_empty())
            || self.delivery_key.as_ref().is_some_and(String::is_empty)
            || (self.state == State::Pending) != self.service.is_none()
            || self.service_pqc.is_some() != self.pairing_key.is_some()
            || (self.state == State::Pending && self.pairing_key.is_some())
            || (self.provider == "aws"
                && self.state == State::Pending
                && self.enrollment == Enrollment::Secret
                && self.delivery_key.is_none())
        {
            return Err(failure("inconsistent enrollment record"));
        }
        debug_assert!(self.state != State::Pending || self.service_pqc.is_none());
        debug_assert_eq!(self.service_pqc.is_some(), self.pairing_key.is_some());
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Option<Self>> {
        optional(path, FRAME_MAX)?
            .map(|data| {
                let binding: Self =
                    serde_json::from_slice(&data).map_err(|_| failure("invalid trust record"))?;
                binding.validate()?;
                Ok(binding)
            })
            .transpose()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        atomic(
            path,
            &serde_json::to_vec(self).map_err(|_| failure("cannot encode trust record"))?,
        )
    }

    pub fn manual(&mut self, path: &Path) -> Result<()> {
        if self.state != State::Pending {
            return Err(failure("manual enrollment requires a pending launch"));
        }
        self.enrollment = Enrollment::Fingerprint;
        self.delivery_key = None;
        self.save(path)
    }

    /// Persist a verified post-quantum service identity and 32-byte symmetric pairing key.
    pub fn commit_pqc(
        &mut self,
        path: &Path,
        id: EndpointId,
        service_pqc: &str,
        pairing_key: &[u8; 32],
    ) -> Result<()> {
        hex_32(service_pqc, "invalid service post-quantum digest")?;
        if self.state == State::Revoked
            || self.service.is_some_and(|pinned| pinned != id)
            || self
                .service_pqc
                .as_deref()
                .is_some_and(|pinned| pinned != service_pqc)
        {
            return Err(failure("endpoint identity mismatch or revoked"));
        }
        let encoded_key = hex::encode(pairing_key);
        assert_eq!(encoded_key.len(), 64);
        if self.state == State::Paired
            && self.service == Some(id)
            && self.service_pqc.as_deref() == Some(service_pqc)
            && self.pairing_key.as_deref() == Some(encoded_key.as_str())
        {
            return Ok(());
        }
        let mut new = self.clone();
        new.service = Some(id);
        new.service_pqc = Some(service_pqc.to_owned());
        new.pairing_key = Some(encoded_key);
        new.state = State::Paired;
        new.delivery_key = None;
        new.save(path)?;
        assert_eq!(new.state, State::Paired);
        assert!(new.service_pqc.is_some() && new.pairing_key.is_some());
        *self = new;
        Ok(())
    }

    pub fn revoke(&mut self, path: &Path) -> Result<()> {
        if self.state != State::Paired {
            return Err(failure("revocation requires a paired instance"));
        }
        self.state = State::Revoked;
        self.save(path)
    }
}

pub struct TranscriptInput<'a> {
    pub nonce: &'a [u8; 32],
    pub controller: EndpointId,
    pub service: EndpointId,
    pub challenge: &'a [u8; 32],
    pub kem_pub: &'a [u8],
    pub kem_ct: &'a [u8],
    pub service_pqc_pub: &'a [u8],
}

/// Both endpoints bind transport identities, ML-KEM-768 shares and ML-DSA-65 identity in order.
#[must_use]
pub fn transcript(input: &TranscriptInput<'_>) -> Vec<u8> {
    debug_assert_eq!(input.kem_pub.len(), ML_KEM_768_EK_BYTES);
    debug_assert_eq!(input.kem_ct.len(), ML_KEM_768_CT_BYTES);
    debug_assert_eq!(input.service_pqc_pub.len(), ML_DSA_65_PUB_BYTES);
    let fields = [
        b"kleya/enroll/2".as_slice(),
        input.nonce,
        input.controller.as_bytes(),
        input.service.as_bytes(),
        input.challenge,
        input.kem_pub,
        input.kem_ct,
        input.service_pqc_pub,
    ];
    let mut bytes = Vec::with_capacity(TRANSCRIPT_BYTES);
    for field in fields {
        bytes.extend_from_slice(&u32::try_from(field.len()).unwrap_or(u32::MAX).to_be_bytes());
        bytes.extend_from_slice(field);
    }
    debug_assert_eq!(bytes.len(), TRANSCRIPT_BYTES);
    bytes
}

pub struct HandshakeKeys {
    pub pairing: Zeroizing<[u8; 32]>,
    pub service_proof: Zeroizing<[u8; 32]>,
    pub controller_ack: Zeroizing<[u8; 32]>,
}

/// Two-tier BLAKE3 KDF + BLAKE3-XOF key schedule producing three independent 256-bit keys.
#[must_use]
pub fn derive_handshake_keys(
    context: &str,
    secret: Option<&[u8; 32]>,
    kem_ss: &[u8; 32],
    transcript_bytes: &[u8],
) -> HandshakeKeys {
    assert_ne!(context, "");
    let th = blake3::hash(transcript_bytes);
    let mut hasher = blake3::Hasher::new_derive_key(context);
    match secret {
        Some(s) => {
            hasher.update(&[1]);
            hasher.update(s);
        }
        None => {
            hasher.update(&[0]);
        }
    }
    hasher.update(kem_ss);
    hasher.update(th.as_bytes());
    let mut xof = hasher.finalize_xof();
    let mut pairing = Zeroizing::new([0u8; 32]);
    let mut service_proof = Zeroizing::new([0u8; 32]);
    let mut controller_ack = Zeroizing::new([0u8; 32]);
    xof.fill(&mut *pairing);
    xof.fill(&mut *service_proof);
    xof.fill(&mut *controller_ack);
    assert_ne!(*service_proof, *controller_ack);
    HandshakeKeys {
        pairing,
        service_proof,
        controller_ack,
    }
}

#[must_use]
pub fn proof_tag(key: &[u8; 32], data: &[u8]) -> [u8; 32] {
    *blake3::keyed_hash(key, data).as_bytes()
}

pub fn verify_tag(key: &[u8; 32], data: &[u8], tag: &[u8; 32]) -> Result<()> {
    if blake3::keyed_hash(key, data) == blake3::Hash::from(*tag) {
        Ok(())
    } else {
        Err(failure("enrollment proof rejected"))
    }
}

pub fn pqc_sign(key: &PqdsaKeyPair, message: &[u8]) -> Result<Vec<u8>> {
    let mut sig = vec![0u8; ML_DSA_65_SIG_BYTES];
    let written = key
        .sign(message, &mut sig)
        .map_err(|_| failure("post-quantum signature failed"))?;
    if written != ML_DSA_65_SIG_BYTES {
        return Err(failure("unexpected post-quantum signature length"));
    }
    Ok(sig)
}

pub fn pqc_verify(pqc_pub: &[u8], message: &[u8], sig: &[u8]) -> Result<()> {
    if pqc_pub.len() != ML_DSA_65_PUB_BYTES || sig.len() != ML_DSA_65_SIG_BYTES {
        return Err(failure("enrollment proof rejected"));
    }
    UnparsedPublicKey::new(&ML_DSA_65, pqc_pub)
        .verify(message, sig)
        .map_err(|_| failure("enrollment proof rejected"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pqc_signatures_and_blake3_xof_tags_bind_transcript() -> Result<()> {
        let (c, s) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let pqc = pqc_generate()?;
        let ek = vec![0x11; ML_KEM_768_EK_BYTES];
        let ct = vec![0x22; ML_KEM_768_CT_BYTES];
        let data = transcript(&TranscriptInput {
            nonce: &[0; 32],
            controller: c,
            service: s,
            challenge: &[1; 32],
            kem_pub: &ek,
            kem_ct: &ct,
            service_pqc_pub: pqc.public_key().as_ref(),
        });
        assert_eq!(data.len(), TRANSCRIPT_BYTES);
        let sig = pqc_sign(&pqc, &data)?;
        pqc_verify(pqc.public_key().as_ref(), &data, &sig)?;
        let keys = derive_handshake_keys(ENROLL_SECRET_CONTEXT, Some(&[2; 32]), &[3; 32], &data);
        let unkeyed = derive_handshake_keys(ENROLL_SECRET_CONTEXT, None, &[3; 32], &data);
        assert_ne!(*keys.pairing, *unkeyed.pairing);
        let tag = proof_tag(&keys.service_proof, &data);
        verify_tag(&keys.service_proof, &data, &tag)?;
        assert!(verify_tag(&keys.controller_ack, &data, &tag).is_err());

        let mut flipped = sig.clone();
        flipped[0] ^= 1;
        assert!(pqc_verify(pqc.public_key().as_ref(), &data, &flipped).is_err());

        for altered in [
            transcript(&TranscriptInput {
                nonce: &[0; 32],
                controller: s,
                service: c,
                challenge: &[1; 32],
                kem_pub: &ek,
                kem_ct: &ct,
                service_pqc_pub: pqc.public_key().as_ref(),
            }),
            transcript(&TranscriptInput {
                nonce: &[0; 32],
                controller: c,
                service: s,
                challenge: &[9; 32],
                kem_pub: &ek,
                kem_ct: &ct,
                service_pqc_pub: pqc.public_key().as_ref(),
            }),
        ] {
            assert!(verify_tag(&keys.service_proof, &altered, &tag).is_err());
            assert!(pqc_verify(pqc.public_key().as_ref(), &altered, &sig).is_err());
        }
        Ok(())
    }

    #[test]
    fn transitions_and_pqc_pins_survive_restarts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = &tmp.path().join("store");
        let _guard = lock(dir)?;
        assert!(lock(dir).is_err());
        let c = identity(dir, true)?.public();
        assert_eq!(identity(dir, false)?.public(), c);
        let pqc = pqc_identity(dir, true)?;
        assert_eq!(
            pqc_identity(dir, false)?.public_key().as_ref(),
            pqc.public_key().as_ref()
        );
        let fp = service_fingerprint(c, pqc.public_key().as_ref());
        assert_eq!(fp.len(), 64);

        let path = dir.join("trust");
        let mut b = Binding {
            provider: "aws".into(),
            account: "1".into(),
            region: "r".into(),
            instance: "i".into(),
            nonce: hex::encode(random()?),
            controller: c,
            service: None,
            service_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Secret,
            state: State::Pending,
            delivery_key: Some("key".into()),
        };
        b.save(&path)?;
        b.manual(&path)?;
        let mut b = Binding::load(&path)?.ok_or_else(|| failure("missing"))?;
        assert_eq!(b.enrollment, Enrollment::Fingerprint);
        let peer = SecretKey::generate().public();
        let digest = pqc_digest(pqc.public_key().as_ref());
        let pk = random()?;
        b.commit_pqc(&path, peer, &digest, &pk)?;
        b.commit_pqc(&path, peer, &digest, &pk)?;
        let other_pqc = pqc_generate()?;
        let other_digest = pqc_digest(other_pqc.public_key().as_ref());
        assert!(b.commit_pqc(&path, peer, &other_digest, &pk).is_err());
        assert!(b.commit_pqc(&path, c, &digest, &pk).is_err());
        assert!(b.manual(&path).is_err());
        b.revoke(&path)?;
        assert!(Binding::load(&path)?
            .is_some_and(|mut b| b.commit_pqc(&path, peer, &digest, &pk).is_err()));
        Ok(())
    }

    #[test]
    fn remote_binding_validation_matches_json_schema_constraints() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("binding.json");
        let c = SecretKey::generate().public();
        let s = SecretKey::generate().public();
        let hex64 = "a".repeat(64);
        for bad in [
            // Missing required `service` property on pending record
            serde_json::json!({
                "provider":"aws","account":"1","region":"r","instance":"i",
                "nonce":hex64,"controller":c,"enrollment":"fingerprint","state":"pending"
            }),
            // Explicit null on optional `service_pqc`, `pairing_key`, `delivery_key`
            serde_json::json!({
                "provider":"aws","account":"1","region":"r","instance":"i",
                "nonce":hex64,"controller":c,"service":s,"service_pqc":null,"pairing_key":null,
                "enrollment":"fingerprint","state":"paired"
            }),
            serde_json::json!({
                "provider":"aws","account":"1","region":"r","instance":"i",
                "nonce":hex64,"controller":c,"service":null,"delivery_key":null,
                "enrollment":"fingerprint","state":"pending"
            }),
            // Empty `delivery_key` even when paired or non-aws (`minLength: 1`)
            serde_json::json!({
                "provider":"test","account":"1","region":"r","instance":"i",
                "nonce":hex64,"controller":c,"service":s,"delivery_key":"",
                "enrollment":"fingerprint","state":"paired"
            }),
            // DependentRequired: `service_pqc` without `pairing_key`
            serde_json::json!({
                "provider":"aws","account":"1","region":"r","instance":"i",
                "nonce":hex64,"controller":c,"service":s,"service_pqc":hex64,
                "enrollment":"fingerprint","state":"paired"
            }),
            // PQC pins forbidden while `state == "pending"`
            serde_json::json!({
                "provider":"aws","account":"1","region":"r","instance":"i",
                "nonce":hex64,"controller":c,"service":null,"service_pqc":hex64,"pairing_key":hex64,
                "enrollment":"fingerprint","state":"pending"
            }),
            // Uppercase hex rejected (`^[0-9a-f]{64}$`)
            serde_json::json!({
                "provider":"aws","account":"1","region":"r","instance":"i",
                "nonce":hex64,"controller":c,"service":s,
                "service_pqc":"A".repeat(64),"pairing_key":hex64,
                "enrollment":"fingerprint","state":"paired"
            }),
        ] {
            std::fs::write(&path, serde_json::to_vec(&bad).unwrap())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
            assert!(
                Binding::load(&path).is_err(),
                "accepted invalid record: {bad}"
            );
        }
        Ok(())
    }
}
