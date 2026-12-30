//! Post-quantum hybrid cryptography, two-tier `BLAKE3` key schedule, `ChaCha20-Poly1305`
//! AEAD envelopes, `ML-KEM-768` subkey encapsulation, and unattended commit signing.
//!
//! All primitives rely exclusively on `aws-lc-rs` and `blake3` (zero `ring`, zero internal
//! `SHA-256`, `HMAC-SHA256`, or `HKDF-SHA256`).

pub mod access;
pub mod aead;
pub mod attach;
pub mod commit_sign;
pub mod format;
pub mod hybrid;
pub mod kdf;
pub mod records;

pub use access::{
    member_keys_digest, open_access_details, ACCESS_DETAILS_AAD_PREFIX, REKEY_AAD_PREFIX,
};
pub use aead::{
    check_encapsulation_key, decrypt_credentials, mlkem768_encapsulate, open_aead,
    open_credentials, open_envelope, open_local_blob, random_bytes, seal_aead, seal_credentials,
    seal_envelope, seal_local_blob, MlKem768KeyPair, SealedSubkeyBundle,
};
pub use attach::{
    attach_aad, open_attach_subkeys, seal_attach_subkeys, AttachSubkeys, ScopedS3Credentials,
    ATTACH_AAD_PREFIX, ATTACH_SUBKEYS_BYTES_MAX,
};
pub use commit_sign::{
    format_allowed_signers, format_openssh_ed25519_pubkey, sign_commit_sshsig_and_attest,
    verify_commit_chain, SignedCommitOutput,
};
pub use format::sign_space_format;
pub use hybrid::{
    canonical_cbor, verify_hybrid_signature, DecodedKeyEnvelope, HybridSigningKeyPair,
};
pub use kdf::{
    derive_route_key, derive_stream_key, frame_nonce, s3_keys, GenerationKeys, SpaceDomainKeys,
    WireSessionKeys, K_LOCAL_ROOT_CTX, K_NAME_CTX, K_OBJ_ROOT_CTX, K_WIRE_PSK_CTX, SPACE_ROUTE_CTX,
};
pub use records::{
    create_key_check_tag, sign_claim_record, sign_commit_attestation, sign_commit_signing_cert,
    sign_git_ref_lock, sign_op_head_record, sign_peer_presence, sign_quarantine_record,
    sign_slice_root, sign_snapshot_header, sign_space_grant, sign_space_grant_at,
    sign_space_manifest, sign_space_manifest_with_copy, sign_workspace_lease, verify_claim_record,
    verify_commit_attestation, verify_commit_signing_cert, verify_git_ref_lock,
    verify_key_check_tag, verify_op_head_record, verify_peer_presence, verify_quarantine_record,
    verify_slice_root, verify_snapshot_header, verify_space_grant, verify_space_manifest,
    verify_workspace_lease, SnapshotContent, SnapshotRoots,
};
