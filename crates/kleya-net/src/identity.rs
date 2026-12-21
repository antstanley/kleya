//! Durable `Ed25519` + `ML-DSA-65` host identity, composite `BLAKE3` fingerprint
//! (`kleya 2026-12-21 host fingerprint v3`), and atomic [`HostBinding`] persistence.

use crate::storage::{atomic_write, failure, read_optional};
use aws_lc_rs::{
    rand::{SecureRandom, SystemRandom},
    signature::{KeyPair as _, PqdsaKeyPair, UnparsedPublicKey, ML_DSA_65, ML_DSA_65_SIGNING},
};
use iroh::{EndpointId, SecretKey};
use kleya_core::{remote::Enrollment, Blake3Digest, IrohEndpointId, Result};
use kleya_ipc::{HostBinding, HostBindingState, FRAME_MAX};
use std::{os::unix::fs::MetadataExt, path::Path};
use zeroize::Zeroizing;

/// Raw ML-DSA-65 public key length in bytes (FIPS 204).
pub const ML_DSA_65_PUB_BYTES: usize = 1952;
/// Raw ML-DSA-65 signature length in bytes (FIPS 204).
pub const ML_DSA_65_SIG_BYTES: usize = 3309;
/// Raw ML-KEM-768 encapsulation key length in bytes (FIPS 203).
pub const ML_KEM_768_EK_BYTES: usize = 1184;
/// Raw ML-KEM-768 ciphertext length in bytes (FIPS 203).
pub const ML_KEM_768_CT_BYTES: usize = 1088;
/// Raw ML-KEM-768 shared secret length in bytes (FIPS 203).
pub const ML_KEM_768_SS_BYTES: usize = 32;

const _: () = assert!(ML_DSA_65_PUB_BYTES == 1952 && ML_DSA_65_SIG_BYTES == 3309);
const _: () = assert!(
    ML_KEM_768_EK_BYTES == 1184 && ML_KEM_768_CT_BYTES == 1088 && ML_KEM_768_SS_BYTES == 32
);

/// Domain-separated `BLAKE3` key-derivation context for the composite v3 host fingerprint.
pub const FINGERPRINT_CONTEXT: &str = "kleya 2026-12-21 host fingerprint v3";

/// Generate 32 cryptographically secure random bytes from the OS CSPRNG.
pub fn random_32() -> Result<[u8; 32]> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| failure("system random source failed"))?;
    Ok(bytes)
}

fn load_seed_32(path: &Path, create: bool) -> Result<Option<Zeroizing<[u8; 32]>>> {
    let Some(data) = read_optional(path, 32)? else {
        return Ok(None);
    };
    let bytes = Zeroizing::new(data);
    let meta = path.symlink_metadata()?;
    let user = rustix::process::geteuid();
    if meta.is_symlink()
        || !meta.is_file()
        || meta.mode() & 0o077 != 0
        || (meta.uid() != user.as_raw() && (create || !user.is_root()))
        || meta.nlink() != 1
    {
        return Err(failure(
            "insecure host identity key permissions or link count",
        ));
    }
    let raw: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| failure("invalid 32-byte host identity seed"))?;
    Ok(Some(Zeroizing::new(raw)))
}

/// Durable composite host identity (`Ed25519` + `ML-DSA-65`).
pub struct HostIdentity {
    /// Transport `Ed25519` secret key owned by `iroh::Endpoint`.
    pub transport: SecretKey,
    /// Post-quantum `ML-DSA-65` signing keypair.
    pub pqc: PqdsaKeyPair,
}

impl HostIdentity {
    /// Load (or create when `create == true`) the durable `Ed25519` and `ML-DSA-65` seeds
    /// from `dir`. Missing keys never silently rotate when `create == false`.
    pub fn load_or_create(dir: &Path, create: bool) -> Result<Self> {
        let transport = load_transport_key(dir, create)?;
        let pqc = load_pqc_key(dir, create)?;
        assert_eq!(pqc.public_key().as_ref().len(), ML_DSA_65_PUB_BYTES);
        Ok(Self { transport, pqc })
    }

    /// Generate an ephemeral in-memory identity for testing.
    pub fn generate_ephemeral() -> Result<Self> {
        let transport = SecretKey::generate();
        let pqc = pqc_generate()?;
        assert_eq!(pqc.public_key().as_ref().len(), ML_DSA_65_PUB_BYTES);
        Ok(Self { transport, pqc })
    }

    /// Return the raw `iroh::EndpointId`.
    #[must_use]
    pub fn iroh_id(&self) -> EndpointId {
        self.transport.public()
    }

    /// Return the validated [`IrohEndpointId`] newtype.
    #[must_use]
    pub fn endpoint_id(&self) -> IrohEndpointId {
        IrohEndpointId::from_bytes(self.transport.public().as_bytes())
    }

    /// Borrow the raw 1,952-byte `ML-DSA-65` public key.
    #[must_use]
    pub fn pqc_public_bytes(&self) -> &[u8] {
        self.pqc.public_key().as_ref()
    }

    /// Return the lowercase 64-hex `BLAKE3` digest of the `ML-DSA-65` public key.
    #[must_use]
    pub fn pqc_digest(&self) -> Blake3Digest {
        pqc_digest(self.pqc_public_bytes())
    }

    /// Return the composite v3 host fingerprint (`kleya 2026-12-21 host fingerprint v3`).
    #[must_use]
    pub fn fingerprint(&self) -> Blake3Digest {
        host_fingerprint(self.iroh_id(), self.pqc_public_bytes())
    }
}

/// Load or create the 32-byte `Ed25519` seed at `dir/identity`.
pub fn load_transport_key(dir: &Path, create: bool) -> Result<SecretKey> {
    let path = dir.join("identity");
    if let Some(seed) = load_seed_32(&path, create)? {
        return Ok(SecretKey::from_bytes(&seed));
    }
    if !create {
        return Err(failure("missing host transport identity key"));
    }
    let key = SecretKey::generate();
    atomic_write(&path, Zeroizing::new(key.to_bytes()).as_slice())?;
    Ok(key)
}

/// Load or create the 32-byte `ML-DSA-65` seed at `dir/pqc_identity`.
pub fn load_pqc_key(dir: &Path, create: bool) -> Result<PqdsaKeyPair> {
    let path = dir.join("pqc_identity");
    if let Some(seed) = load_seed_32(&path, create)? {
        let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed.as_slice())
            .map_err(|_| failure("invalid post-quantum host identity key"))?;
        assert_eq!(key.public_key().as_ref().len(), ML_DSA_65_PUB_BYTES);
        return Ok(key);
    }
    if !create {
        return Err(failure("missing post-quantum host identity key"));
    }
    let seed = Zeroizing::new(random_32()?);
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed.as_slice())
        .map_err(|_| failure("post-quantum key generation failed"))?;
    assert_eq!(key.public_key().as_ref().len(), ML_DSA_65_PUB_BYTES);
    atomic_write(&path, seed.as_slice())?;
    Ok(key)
}

/// Generate a fresh ephemeral `ML-DSA-65` signing keypair.
pub fn pqc_generate() -> Result<PqdsaKeyPair> {
    let seed = Zeroizing::new(random_32()?);
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, seed.as_slice())
        .map_err(|_| failure("post-quantum key generation failed"))?;
    assert_eq!(key.public_key().as_ref().len(), ML_DSA_65_PUB_BYTES);
    assert_eq!(ML_DSA_65_SIGNING.signature_len(), ML_DSA_65_SIG_BYTES);
    Ok(key)
}

/// Lowercase 64-hex `BLAKE3` digest of a raw 1,952-byte `ML-DSA-65` public key.
#[must_use]
pub fn pqc_digest(pqc_pub: &[u8]) -> Blake3Digest {
    debug_assert_eq!(pqc_pub.len(), ML_DSA_65_PUB_BYTES);
    Blake3Digest::from_bytes(blake3::hash(pqc_pub).as_bytes())
}

/// Composite `BLAKE3` host fingerprint over 4-byte BE length-prefixed
/// `(ed25519_public_32b, mldsa65_public_1952b)` under [`FINGERPRINT_CONTEXT`].
#[must_use]
pub fn host_fingerprint(endpoint: EndpointId, pqc_pub: &[u8]) -> Blake3Digest {
    debug_assert_eq!(pqc_pub.len(), ML_DSA_65_PUB_BYTES);
    let mut hasher = blake3::Hasher::new_derive_key(FINGERPRINT_CONTEXT);
    for field in [endpoint.as_bytes().as_slice(), pqc_pub] {
        let len = u32::try_from(field.len()).unwrap_or(u32::MAX);
        hasher.update(&len.to_be_bytes());
        hasher.update(field);
    }
    Blake3Digest::from_bytes(hasher.finalize().as_bytes())
}

/// Sign `message` with a durable `ML-DSA-65` keypair (`3,309` bytes).
pub fn pqc_sign(key: &PqdsaKeyPair, message: &[u8]) -> Result<Vec<u8>> {
    let mut sig = vec![0u8; ML_DSA_65_SIG_BYTES];
    let written = key
        .sign(message, &mut sig)
        .map_err(|_| failure("post-quantum signature failed"))?;
    if written != ML_DSA_65_SIG_BYTES {
        return Err(failure("unexpected post-quantum signature length"));
    }
    assert_eq!(sig.len(), ML_DSA_65_SIG_BYTES);
    Ok(sig)
}

/// Verify an `ML-DSA-65` signature over `message`.
pub fn pqc_verify(pqc_pub: &[u8], message: &[u8], sig: &[u8]) -> Result<()> {
    if pqc_pub.len() != ML_DSA_65_PUB_BYTES || sig.len() != ML_DSA_65_SIG_BYTES {
        return Err(failure("enrollment proof rejected"));
    }
    UnparsedPublicKey::new(&ML_DSA_65, pqc_pub)
        .verify(message, sig)
        .map_err(|_| failure("enrollment proof rejected"))
}

/// Load and validate a persisted [`HostBinding`] from disk (`Ok(None)` if absent).
pub fn load_host_binding(path: &Path) -> Result<Option<HostBinding>> {
    let Some(data) = read_optional(path, FRAME_MAX)? else {
        return Ok(None);
    };
    let binding: HostBinding =
        serde_json::from_slice(&data).map_err(|_| failure("invalid host trust record"))?;
    binding.validate()?;
    Ok(Some(binding))
}

/// Validate and atomically persist a [`HostBinding`] at `path` with mode `0600`.
pub fn save_host_binding(binding: &HostBinding, path: &Path) -> Result<()> {
    binding.validate()?;
    let bytes =
        serde_json::to_vec(binding).map_err(|_| failure("cannot encode host trust record"))?;
    atomic_write(path, &bytes)
}

/// Extract the 32-byte symmetric `pairing_key` into `Zeroizing` memory if present.
pub fn pairing_key_bytes(binding: &HostBinding) -> Result<Option<Zeroizing<[u8; 32]>>> {
    let Some(encoded) = &binding.pairing_key else {
        return Ok(None);
    };
    let raw = encoded.to_bytes()?;
    Ok(Some(Zeroizing::new(raw)))
}

/// Switch a pending [`HostBinding`] to manual fingerprint enrollment and persist it.
pub fn switch_binding_to_manual(binding: &mut HostBinding, path: &Path) -> Result<()> {
    if binding.state != HostBindingState::Pending {
        return Err(failure("manual enrollment requires a pending binding"));
    }
    binding.enrollment = Enrollment::Fingerprint;
    binding.delivery_key = None;
    save_host_binding(binding, path)
}

/// Atomically pin a verified `node_endpoint`, `node_pqc`, and 32-byte `pairing_key`.
pub fn commit_binding_pqc(
    binding: &mut HostBinding,
    path: &Path,
    node_endpoint: EndpointId,
    node_pqc: &Blake3Digest,
    pairing_key: &[u8; 32],
) -> Result<()> {
    let endpoint_id = IrohEndpointId::from_bytes(node_endpoint.as_bytes());
    if binding.state == HostBindingState::Revoked
        || binding
            .node_endpoint
            .as_ref()
            .is_some_and(|pinned| pinned != &endpoint_id)
        || binding
            .node_pqc
            .as_ref()
            .is_some_and(|pinned| pinned != node_pqc)
    {
        return Err(failure("host endpoint identity mismatch or revoked"));
    }
    let pk_digest = Blake3Digest::from_bytes(pairing_key);
    if binding.state == HostBindingState::Paired
        && binding.node_endpoint.as_ref() == Some(&endpoint_id)
        && binding.node_pqc.as_ref() == Some(node_pqc)
        && binding.pairing_key.as_ref() == Some(&pk_digest)
    {
        return Ok(());
    }
    let mut next = binding.clone();
    next.node_endpoint = Some(endpoint_id);
    next.node_pqc = Some(node_pqc.clone());
    next.pairing_key = Some(pk_digest);
    next.state = HostBindingState::Paired;
    next.delivery_key = None;
    save_host_binding(&next, path)?;
    assert_eq!(next.state, HostBindingState::Paired);
    assert!(next.node_pqc.is_some() && next.pairing_key.is_some());
    *binding = next;
    Ok(())
}

/// Permanently revoke a paired [`HostBinding`] and persist it atomically.
pub fn revoke_binding(binding: &mut HostBinding, path: &Path) -> Result<()> {
    if binding.state != HostBindingState::Paired {
        return Err(failure("revocation requires a paired host binding"));
    }
    binding.state = HostBindingState::Revoked;
    save_host_binding(binding, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn durable_identity_refuses_rotation_and_insecure_permissions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("state");
        crate::storage::private_dir(&dir)?;

        let id1 = HostIdentity::load_or_create(&dir, true)?;
        let id2 = HostIdentity::load_or_create(&dir, false)?;
        assert_eq!(id1.endpoint_id(), id2.endpoint_id());
        assert_eq!(id1.pqc_digest(), id2.pqc_digest());
        assert_eq!(id1.fingerprint(), id2.fingerprint());

        // Reject world-readable identity seed
        let id_path = dir.join("identity");
        std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o644))?;
        assert!(HostIdentity::load_or_create(&dir, false).is_err());
        std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o600))?;

        // Reject hard-linked key (nlink > 1)
        let extra_link = dir.join("identity.link");
        std::fs::hard_link(&id_path, &extra_link)?;
        assert!(HostIdentity::load_or_create(&dir, false).is_err());
        std::fs::remove_file(&extra_link)?;
        assert!(HostIdentity::load_or_create(&dir, false).is_ok());

        // Missing key refuses to auto-create when create == false
        let empty = tmp.path().join("empty");
        crate::storage::private_dir(&empty)?;
        assert!(HostIdentity::load_or_create(&empty, false).is_err());
        Ok(())
    }

    #[test]
    fn host_fingerprint_uses_v3_domain_and_binds_both_keys() -> Result<()> {
        let id1 = HostIdentity::generate_ephemeral()?;
        let id2 = HostIdentity::generate_ephemeral()?;
        assert_ne!(id1.fingerprint(), id2.fingerprint());
        assert_ne!(
            host_fingerprint(id1.iroh_id(), id1.pqc_public_bytes()),
            host_fingerprint(id1.iroh_id(), id2.pqc_public_bytes())
        );
        assert_ne!(
            host_fingerprint(id1.iroh_id(), id1.pqc_public_bytes()),
            host_fingerprint(id2.iroh_id(), id1.pqc_public_bytes())
        );
        Ok(())
    }
}
