//! Two-tier `BLAKE3` key derivation (`derive_key`, `keyed_hash`, `BLAKE3-XOF`) and
//! anonymized S3 object-key builders.

use crate::{
    error::{Result, SpaceError},
    limits::{
        AEAD_KEY_BYTES, AEAD_NONCE_BYTES, AEAD_SALT_BYTES, KEY_ID_BYTES, ML_KEM_768_SS_BYTES,
    },
    model::{
        Blake3Digest, ClaimName, EndpointToken, IrohEndpointId, KeyId, OpId, SliceKind, SpaceId,
        WorkspaceName,
    },
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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

/// `k_obj_root` of key generations, by their ID.
pub type GenerationKeys = HashMap<KeyId, Zeroizing<[u8; AEAD_KEY_BYTES]>>;

/// Disjoint 256-bit domain subkeys derived from the Space Master Key.
///
/// `k_obj_root` and `k_wire_psk` belong to the key generation `key_id`; the other two are the
/// same in every generation.
///
/// Remote `kleya-spaced` daemons hold only these derived subkeys in `Zeroizing` memory
/// and never retain the raw Master Key or root signing private keys.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct SpaceDomainKeys {
    /// Generation of `k_obj_root` and `k_wire_psk`.
    #[zeroize(skip)]
    pub key_id: KeyId,
    /// PRF root key for per-object S3 AEAD encryption keys.
    pub k_obj_root: [u8; AEAD_KEY_BYTES],
    /// Keyed-hash secret for anonymizing S3 object key tokens.
    pub k_name: [u8; AEAD_KEY_BYTES],
    /// PRF root key for host-local `redb`, cache, and upper-extent encryption.
    pub k_local_root: [u8; AEAD_KEY_BYTES],
    /// Symmetric PSK mixed into the `kleya/space/1` post-quantum wire handshake.
    pub k_wire_psk: [u8; AEAD_KEY_BYTES],
    /// `k_obj_root` of other generations, for reading. Held in memory only.
    #[serde(skip)]
    #[zeroize(skip)] // Every value zeroizes itself.
    others: GenerationKeys,
}

impl std::fmt::Debug for SpaceDomainKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpaceDomainKeys")
            .field("key_id", &self.key_id)
            .field("k_obj_root", &"<redacted>")
            .field("k_name", &"<redacted>")
            .field("k_local_root", &"<redacted>")
            .field("k_wire_psk", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl SpaceDomainKeys {
    /// Derive the four disjoint 256-bit domain subkeys of one generation from a 32-byte Space
    /// Master Key.
    #[must_use]
    pub fn derive_from_master(master_key: &[u8; AEAD_KEY_BYTES], key_id: KeyId) -> Self {
        let mut generation = Zeroizing::new([0u8; AEAD_KEY_BYTES + KEY_ID_BYTES]);
        generation[..AEAD_KEY_BYTES].copy_from_slice(master_key);
        generation[AEAD_KEY_BYTES..].copy_from_slice(key_id.as_bytes());
        let keys = Self {
            key_id,
            k_obj_root: blake3::derive_key(K_OBJ_ROOT_CTX, &*generation),
            k_name: blake3::derive_key(K_NAME_CTX, master_key),
            k_local_root: blake3::derive_key(K_LOCAL_ROOT_CTX, master_key),
            k_wire_psk: blake3::derive_key(K_WIRE_PSK_CTX, &*generation),
            others: GenerationKeys::new(),
        };
        assert_ne!(keys.k_obj_root, keys.k_name);
        assert_ne!(keys.k_local_root, keys.k_wire_psk);
        keys
    }

    /// The keys of this Space in another generation. `others` are kept for reading.
    #[must_use]
    pub fn in_generation(
        &self,
        key_id: KeyId,
        k_obj_root: &[u8; AEAD_KEY_BYTES],
        k_wire_psk: &[u8; AEAD_KEY_BYTES],
        others: GenerationKeys,
    ) -> Self {
        Self {
            key_id,
            k_obj_root: *k_obj_root,
            k_name: self.k_name,
            k_local_root: self.k_local_root,
            k_wire_psk: *k_wire_psk,
            others,
        }
    }

    /// Keep `others` for reading, beside the ones held already.
    pub fn add_generations(&mut self, others: GenerationKeys) {
        self.others.extend(others);
        self.others.remove(&self.key_id);
        assert!(!self.others.contains_key(&self.key_id));
    }

    /// Whether objects of the generation `key_id` can be opened.
    #[must_use]
    pub fn holds(&self, key_id: &KeyId) -> bool {
        *key_id == self.key_id || self.others.contains_key(key_id)
    }

    /// Derive a per-object 256-bit AEAD key `k_obj = blake3::keyed_hash(&k_obj_root, salt)`.
    ///
    /// Fails with `UnknownKeyId` for a generation whose key is not held.
    pub fn derive_object_key(
        &self,
        key_id: &KeyId,
        salt: &[u8; AEAD_SALT_BYTES],
    ) -> Result<Zeroizing<[u8; AEAD_KEY_BYTES]>> {
        let root = if *key_id == self.key_id {
            &self.k_obj_root
        } else {
            let other = self.others.get(key_id);
            other.ok_or(SpaceError::UnknownKeyId { key_id: *key_id })?
        };
        Ok(Zeroizing::new(*blake3::keyed_hash(root, salt).as_bytes()))
    }

    /// `<endpoint_mac>` of `endpoint`, the same in every generation.
    #[must_use]
    pub fn endpoint_token(&self, endpoint: &IrohEndpointId) -> EndpointToken {
        endpoint_token(&self.k_name, endpoint)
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

/// `<endpoint_mac>` of `endpoint` under `k_name`.
pub(crate) fn endpoint_token(
    k_name: &[u8; AEAD_KEY_BYTES],
    endpoint: &IrohEndpointId,
) -> EndpointToken {
    let mac = blake3::keyed_hash(k_name, endpoint.to_hex().as_bytes());
    EndpointToken::from_bytes(*mac.as_bytes())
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
    use super::{
        Blake3Digest, ClaimName, IrohEndpointId, KeyId, OpId, SliceKind, SpaceDomainKeys,
        WorkspaceName,
    };

    /// Every name that a Space has directly below its prefix. One that ends in `/` stands for all
    /// objects under it, and any other for exactly this object.
    ///
    /// A prefix without any of them is empty, whatever else is there. `init` depends on it, so a
    /// new kind of object needs its name here. The names of earlier releases stay.
    pub const SPACE_LAYOUT_NAMES: [&str; 13] = [
        manifest(),
        access(),
        format_record(),
        ACCESS_HELD_PREFIX,
        "roots/",
        PEERS_PREFIX,
        "leases/",
        "refs/",
        "grants/",
        "commits/",
        "quarantine/",
        "snapshots/",
        "packlets/",
    ];

    /// Prefix of the presence records.
    pub const PEERS_PREFIX: &str = "peers/";

    /// Prefix of the access records that `access.signed` neither equals nor replaces.
    pub const ACCESS_HELD_PREFIX: &str = "access-held/";

    /// `access.signed`
    #[must_use]
    pub const fn access() -> &'static str {
        "access.signed"
    }

    /// `format.signed`
    #[must_use]
    pub const fn format_record() -> &'static str {
        "format.signed"
    }

    /// `access-held/<key_id>.signed`
    #[must_use]
    pub fn access_held(key_id: &KeyId) -> String {
        format!("{ACCESS_HELD_PREFIX}{key_id}.signed")
    }

    /// Key ID in an object key made by [`access_held`].
    #[must_use]
    pub fn parse_access_held(key: &str) -> Option<KeyId> {
        let hex = key
            .strip_prefix(ACCESS_HELD_PREFIX)?
            .strip_suffix(".signed")?;
        KeyId::from_hex(hex).ok()
    }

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

    /// Prefix of the claim records.
    pub const CLAIMS_PREFIX: &str = "refs/claims/";

    /// `refs/claims/<claim_mac>.sealed`
    #[must_use]
    pub fn claim(keys: &SpaceDomainKeys, name: &ClaimName) -> String {
        let mac = keys.anonymize_token(&format!("claim\0{name}"));
        format!("{CLAIMS_PREFIX}{mac}.sealed")
    }

    /// `refs/git_lock.sealed`
    #[must_use]
    pub const fn git_lock() -> &'static str {
        "refs/git_lock.sealed"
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LayoutName;

    /// Every function of [`s3_keys`] that makes a key, with one that it has made.
    fn every_key() -> Vec<(&'static str, String)> {
        let keys = SpaceDomainKeys::derive_from_master(&[7; AEAD_KEY_BYTES], KeyId::FIRST);
        let endpoint = IrohEndpointId::from_bytes([1; 32]);
        let digest = Blake3Digest::hash(b"content");
        let workspace = WorkspaceName::new("main").unwrap();
        let op = OpId::new("ab".repeat(64)).unwrap();
        let claim = ClaimName::new("task").unwrap();
        let root = |slice| s3_keys::slice_root(slice).unwrap().to_owned();
        vec![
            ("access", s3_keys::access().into()),
            ("format_record", s3_keys::format_record().into()),
            ("access_held", s3_keys::access_held(&KeyId::FIRST)),
            ("manifest", s3_keys::manifest().into()),
            ("slice_root", root(SliceKind::UnionCas)),
            ("slice_root", root(SliceKind::Coord)),
            ("peer_presence", s3_keys::peer_presence(&keys, &endpoint)),
            (
                "workspace_lease",
                s3_keys::workspace_lease(&keys, &workspace),
            ),
            ("op_head", s3_keys::op_head(&keys, &op)),
            ("claim", s3_keys::claim(&keys, &claim)),
            ("git_lock", s3_keys::git_lock().into()),
            ("grants_current", s3_keys::grants_current().into()),
            ("commit_cert", s3_keys::commit_cert(&keys, &digest)),
            ("commit_sig", s3_keys::commit_sig(&keys, &digest)),
            (
                "quarantine",
                s3_keys::quarantine(&keys, &workspace, 1, &endpoint),
            ),
            ("snapshot", s3_keys::snapshot(&digest)),
            ("packlet", s3_keys::packlet(&digest)),
        ]
    }

    #[test]
    fn every_kind_of_object_makes_a_prefix_one_in_use() {
        let made = every_key();
        for (function, key) in &made {
            assert!(LayoutName::all().any(|name| name.covers(key)), "{function}");
        }
        for name in LayoutName::all() {
            assert!(made.iter().any(|(_, key)| name.covers(key)), "{name}");
        }
        // A new function of the module has to be in the list above.
        let source = include_str!("kdf.rs");
        let (_, module) = source.split_once("pub mod s3_keys {").unwrap();
        let (module, _) = module.split_once("\n}\n").unwrap();
        let functions = module.lines().filter_map(|line| {
            let line = line.trim_start().strip_prefix("pub ")?;
            let name = line
                .strip_prefix("const ")
                .unwrap_or(line)
                .strip_prefix("fn ")?;
            name.split(['(', '<']).next()
        });
        let missing: Vec<_> = functions
            .filter(|name| !made.iter().any(|(function, _)| function == name))
            .collect();
        assert_eq!(missing, ["parse_access_held"]);
    }
}
