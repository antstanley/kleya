//! Two-tier `BLAKE3` key derivation (`derive_key`, `keyed_hash`, `BLAKE3-XOF`) and
//! anonymized S3 object-key builders.

use crate::{
    limits::{AEAD_KEY_BYTES, AEAD_NONCE_BYTES, AEAD_SALT_BYTES, ML_KEM_768_SS_BYTES},
    model::{Blake3Digest, IrohEndpointId, OpId, SliceKind, SpaceId, WorkspaceName},
};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// `blake3::derive_key` context for remote S3 object encryption PRF root.
pub const K_OBJ_ROOT_CTX: &str = "kleya-space 2026-12 v1 s3-object-prf";
/// `blake3::derive_key` context for S3 object-key anonymization MAC key.
pub const K_NAME_CTX: &str = "kleya-space 2026-12 v1 s3-name-mac";
/// `blake3::derive_key` context for host-local `NVMe` / `redb` / upper-extent PRF root.
pub const K_LOCAL_ROOT_CTX: &str = "kleya-space 2026-12 v1 local-disk-prf";
/// `blake3::derive_key` context for `kleya/space/1` wire pre-shared key.
pub const K_WIRE_PSK_CTX: &str = "kleya-space 2026-12 v1 wire-psk";
/// `blake3::derive_key` context for `kleyad` opaque 32-byte `route_key`.
pub const SPACE_ROUTE_CTX: &str = "kleya/space-route/1";

/// Disjoint 256-bit domain subkeys derived from the Space Master Key.
///
/// Remote `kleya-spaced` daemons hold only these derived subkeys in `Zeroizing` memory
/// and never retain the raw Master Key or root signing private keys.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct SpaceDomainKeys {
    /// PRF root key for per-object S3 AEAD encryption keys.
    pub k_obj_root: [u8; AEAD_KEY_BYTES],
    /// Keyed-hash secret for anonymizing S3 object key tokens.
    pub k_name: [u8; AEAD_KEY_BYTES],
    /// PRF root key for host-local `redb`, cache, and upper-extent encryption.
    pub k_local_root: [u8; AEAD_KEY_BYTES],
    /// Symmetric PSK mixed into the `kleya/space/1` post-quantum wire handshake.
    pub k_wire_psk: [u8; AEAD_KEY_BYTES],
}

impl std::fmt::Debug for SpaceDomainKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpaceDomainKeys")
            .field("k_obj_root", &"<redacted>")
            .field("k_name", &"<redacted>")
            .field("k_local_root", &"<redacted>")
            .field("k_wire_psk", &"<redacted>")
            .finish()
    }
}

impl SpaceDomainKeys {
    /// Derive all four disjoint 256-bit domain subkeys from a 32-byte Space Master Key.
    #[must_use]
    pub fn derive_from_master(master_key: &[u8; AEAD_KEY_BYTES]) -> Self {
        let keys = Self {
            k_obj_root: blake3::derive_key(K_OBJ_ROOT_CTX, master_key),
            k_name: blake3::derive_key(K_NAME_CTX, master_key),
            k_local_root: blake3::derive_key(K_LOCAL_ROOT_CTX, master_key),
            k_wire_psk: blake3::derive_key(K_WIRE_PSK_CTX, master_key),
        };
        assert_ne!(keys.k_obj_root, keys.k_name);
        assert_ne!(keys.k_local_root, keys.k_wire_psk);
        keys
    }

    /// Derive a per-object 256-bit AEAD key `k_obj = blake3::keyed_hash(&k_obj_root, salt)`.
    #[must_use]
    pub fn derive_object_key(
        &self,
        salt: &[u8; AEAD_SALT_BYTES],
    ) -> Zeroizing<[u8; AEAD_KEY_BYTES]> {
        Zeroizing::new(*blake3::keyed_hash(&self.k_obj_root, salt).as_bytes())
    }

    /// Derive a host-local disk encryption key `k_local = blake3::keyed_hash(&k_local_root, salt)`.
    #[must_use]
    pub fn derive_local_key(
        &self,
        local_disk_salt: &[u8; AEAD_SALT_BYTES],
    ) -> Zeroizing<[u8; AEAD_KEY_BYTES]> {
        Zeroizing::new(*blake3::keyed_hash(&self.k_local_root, local_disk_salt).as_bytes())
    }

    /// Deterministically anonymize a sensitive identifier into a 64-char lowercase hex token.
    #[must_use]
    pub fn anonymize_token(&self, token: &str) -> String {
        debug_assert_ne!(token, "");
        let mac = blake3::keyed_hash(&self.k_name, token.as_bytes())
            .to_hex()
            .to_string();
        debug_assert_eq!(mac.len(), 64);
        mac
    }

    /// Expand 128 bytes of `kleya/space/1` wire session keys via `BLAKE3-XOF`:
    /// `Hasher::new_keyed(&k_wire_psk).update(ss_pq).update(transcript).finalize_xof()`.
    #[must_use]
    pub fn derive_wire_session_keys(
        &self,
        ss_pq: &[u8; ML_KEM_768_SS_BYTES],
        transcript: &Blake3Digest,
    ) -> WireSessionKeys {
        let mut hasher = blake3::Hasher::new_keyed(&self.k_wire_psk);
        hasher.update(ss_pq);
        hasher.update(transcript.as_bytes());
        let mut xof = hasher.finalize_xof();
        let mut k_a2b_aead = Zeroizing::new([0u8; AEAD_KEY_BYTES]);
        let mut k_b2a_aead = Zeroizing::new([0u8; AEAD_KEY_BYTES]);
        let mut k_confirm_a = Zeroizing::new([0u8; AEAD_KEY_BYTES]);
        let mut k_confirm_b = Zeroizing::new([0u8; AEAD_KEY_BYTES]);
        xof.fill(&mut *k_a2b_aead);
        xof.fill(&mut *k_b2a_aead);
        xof.fill(&mut *k_confirm_a);
        xof.fill(&mut *k_confirm_b);
        assert_ne!(*k_a2b_aead, *k_b2a_aead);
        assert_ne!(*k_confirm_a, *k_confirm_b);
        WireSessionKeys {
            k_a2b_aead,
            k_b2a_aead,
            k_confirm_a,
            k_confirm_b,
        }
    }
}

/// 128-byte `BLAKE3-XOF` key schedule output for a `kleya/space/1` peer session.
pub struct WireSessionKeys {
    /// Dialer-to-listener AEAD key.
    pub k_a2b_aead: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    /// Listener-to-dialer AEAD key.
    pub k_b2a_aead: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    /// Dialer handshake confirmation MAC key.
    pub k_confirm_a: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    /// Listener handshake confirmation MAC key.
    pub k_confirm_b: Zeroizing<[u8; AEAD_KEY_BYTES]>,
}

/// Derive the opaque 32-byte `kleyad` routing key for multiplexing `kleya/space/1`
/// without leaking `SpaceId` in plaintext ALPNs.
#[must_use]
pub fn derive_route_key(space_id: &SpaceId) -> [u8; 32] {
    blake3::derive_key(SPACE_ROUTE_CTX, space_id.to_hex().as_bytes())
}

/// Derive a per-stream AEAD key for a unidirectional `kleya/space/1` stream.
#[must_use]
pub fn derive_stream_key(
    session_aead_key: &[u8; AEAD_KEY_BYTES],
    stream_id: u64,
) -> Zeroizing<[u8; AEAD_KEY_BYTES]> {
    Zeroizing::new(*blake3::keyed_hash(session_aead_key, &stream_id.to_le_bytes()).as_bytes())
}

/// Encode a 64-bit sequential frame counter as a 12-byte big-endian ChaCha20-Poly1305 nonce.
#[must_use]
pub fn frame_nonce(counter: u64) -> [u8; AEAD_NONCE_BYTES] {
    let mut nonce = [0u8; AEAD_NONCE_BYTES];
    nonce[4..12].copy_from_slice(&counter.to_be_bytes());
    nonce
}

/// Canonical S3 object-key builders applying `k_name` anonymization to all identifying tokens.
pub mod s3_keys {
    use super::{Blake3Digest, IrohEndpointId, OpId, SliceKind, SpaceDomainKeys, WorkspaceName};

    /// `manifest.sealed`
    #[must_use]
    pub const fn manifest() -> &'static str {
        "manifest.sealed"
    }

    /// `roots/union_cas.sealed` or `roots/coord.sealed` (returns `None` for other slices).
    #[must_use]
    pub const fn slice_root(slice: SliceKind) -> Option<&'static str> {
        match slice {
            SliceKind::UnionCas => Some("roots/union_cas.sealed"),
            SliceKind::Coord => Some("roots/coord.sealed"),
            SliceKind::LeasedWorkspace | SliceKind::LocalScratch => None,
        }
    }

    /// `peers/<endpoint_mac>.sealed`
    #[must_use]
    pub fn peer_presence(keys: &SpaceDomainKeys, endpoint_id: &IrohEndpointId) -> String {
        let mac = keys.anonymize_token(&endpoint_id.to_hex());
        format!("peers/{mac}.sealed")
    }

    /// `leases/ws-<ws_mac>.sealed`
    #[must_use]
    pub fn workspace_lease(keys: &SpaceDomainKeys, workspace: &WorkspaceName) -> String {
        let mac = keys.anonymize_token(workspace.as_str());
        format!("leases/ws-{mac}.sealed")
    }

    /// `refs/op_heads/<op_mac>.sealed`
    #[must_use]
    pub fn op_head(keys: &SpaceDomainKeys, op_id: &OpId) -> String {
        let mac = keys.anonymize_token(op_id.as_str());
        format!("refs/op_heads/{mac}.sealed")
    }

    /// `refs/git_lock.sealed`
    #[must_use]
    pub const fn git_lock() -> &'static str {
        "refs/git_lock.sealed"
    }

    /// `refs/git_refs.snap`
    #[must_use]
    pub const fn git_refs_snap() -> &'static str {
        "refs/git_refs.snap"
    }

    /// `grants/current.sealed`
    #[must_use]
    pub const fn grants_current() -> &'static str {
        "grants/current.sealed"
    }

    /// `commits/certs/<cert_mac>.sealed`
    #[must_use]
    pub fn commit_cert(keys: &SpaceDomainKeys, cert_id: &Blake3Digest) -> String {
        let mac = keys.anonymize_token(&cert_id.to_hex());
        format!("commits/certs/{mac}.sealed")
    }

    /// `commits/sigs/<payload_mac>.sealed`
    #[must_use]
    pub fn commit_sig(keys: &SpaceDomainKeys, payload_blake3: &Blake3Digest) -> String {
        let mac = keys.anonymize_token(&payload_blake3.to_hex());
        format!("commits/sigs/{mac}.sealed")
    }

    /// `quarantine/<quarantine_mac>.sealed`
    #[must_use]
    pub fn quarantine(
        keys: &SpaceDomainKeys,
        workspace: &WorkspaceName,
        fenced_epoch: u64,
        holder: &IrohEndpointId,
    ) -> String {
        debug_assert!(fenced_epoch >= 1);
        let token = format!("{workspace}:{fenced_epoch}:{holder}");
        let mac = keys.anonymize_token(&token);
        format!("quarantine/{mac}.sealed")
    }

    /// `snapshots/<blake3>.snap`
    #[must_use]
    pub fn snapshot(digest: &Blake3Digest) -> String {
        format!("snapshots/{digest}.snap")
    }

    /// `packlets/<blake3>.spack`
    #[must_use]
    pub fn packlet(digest: &Blake3Digest) -> String {
        format!("packlets/{digest}.spack")
    }
}
