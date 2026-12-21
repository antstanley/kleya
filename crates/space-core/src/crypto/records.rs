//! Domain-separated hybrid signing and full authority-chain verification for all
//! Space control records (`SpaceManifest`, `SpaceGrant`, `PeerPresence`, `WorkspaceLease`,
//! `SliceRoot`, `OpHeadRecord`, `SnapshotHeader`, `CommitSigningCert`, `CommitAttestation`,
//! `GitRefLock`, `QuarantineRecord`).

use crate::{
    crypto::{
        aead::seal_aead,
        hybrid::{canonical_cbor, verify_hybrid_signature, HybridSigningKeyPair},
        kdf::SpaceDomainKeys,
    },
    error::{Result, SpaceError},
    model::{
        AuthorIdentity, Blake3Digest, CommitAttestation, CommitSigningCert, CommitVcs, GitRefLock,
        GrantRole, HybridSigningPublicKey, IrohEndpointId, LeaseMode, OpHeadRecord, OpId,
        PeerPresence, QuarantineRecord, SliceKind, SliceRoot, SnapshotHeader, SpaceGrant, SpaceId,
        SpaceManifest, SpaceName, VcsMode, WorkspaceLease, WorkspaceName,
    },
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Serialize;

const KEY_CHECK_SALT: [u8; 32] = *b"kleya-space-key-check-salt-v1---";
const KEY_CHECK_NONCE: [u8; 12] = *b"keycheck-v01";
const KEY_CHECK_AAD: &[u8] = b"kleya-space-manifest-key-check-v1";

/// Compute the deterministic `key_check_b64` tag stored inside [`SpaceManifest`] proving
/// knowledge of `k_obj_root` without leaking key material.
pub fn create_key_check_tag(keys: &SpaceDomainKeys, space_id: &SpaceId) -> Result<String> {
    let k_check = keys.derive_object_key(&KEY_CHECK_SALT);
    let tag = seal_aead(
        &k_check,
        &KEY_CHECK_NONCE,
        KEY_CHECK_AAD,
        space_id.to_hex().as_bytes(),
    )?;
    Ok(B64.encode(tag))
}

/// Verify [`SpaceManifest::key_check_b64`] against `keys` in constant time via BLAKE3 hash compare.
pub fn verify_key_check_tag(
    keys: &SpaceDomainKeys,
    space_id: &SpaceId,
    key_check_b64: &str,
) -> Result<()> {
    let expected = create_key_check_tag(keys, space_id)?;
    if blake3::hash(expected.as_bytes()) == blake3::hash(key_check_b64.as_bytes()) {
        Ok(())
    } else {
        Err(SpaceError::Crypto {
            reason: "SpaceManifest key_check_b64 mismatch".into(),
        })
    }
}

/// Verify signer authority for member-signed records per `01-domain-model.md`:
/// - If `grant` is `None`, `signer_public_key` MUST hash to `space_id` (root signer).
/// - If `grant` is `Some(g)`, `g` MUST verify under `root_public_key`, match `space_id`,
///   `signer_public_key`, optional `expected_member`, not be expired at `now_unix`, have
///   covered `record_timestamp` (`g.issued_at <= ts < g.expires_at`), and satisfy
///   writer/workspace scope when `require_writer` is `true`.
#[allow(clippy::too_many_arguments)]
fn verify_member_authority(
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    signer_public_key: &HybridSigningPublicKey,
    grant: Option<&SpaceGrant>,
    expected_member: Option<&IrohEndpointId>,
    require_writer: bool,
    workspace_scope: Option<&WorkspaceName>,
    record_timestamp: Option<u64>,
    now_unix: u64,
) -> Result<()> {
    if root_public_key.space_id()? != *space_id {
        return Err(SpaceError::Unauthorized {
            reason: "root_public_key does not match space_id".into(),
        });
    }
    match grant {
        None => {
            if signer_public_key.space_id()? != *space_id {
                return Err(SpaceError::Unauthorized {
                    reason: "missing SpaceGrant for non-root signer".into(),
                });
            }
            Ok(())
        }
        Some(g) => {
            verify_space_grant(g, space_id, root_public_key, now_unix)?;
            if let Some(ts) = record_timestamp {
                if ts < g.issued_at {
                    return Err(SpaceError::Unauthorized {
                        reason: format!(
                            "record timestamp {ts} precedes SpaceGrant.issued_at {}",
                            g.issued_at
                        ),
                    });
                }
                if ts >= g.expires_at {
                    return Err(SpaceError::GrantExpired {
                        expires_at: g.expires_at,
                        now: ts,
                    });
                }
            }
            if g.member_public_key != *signer_public_key {
                return Err(SpaceError::Unauthorized {
                    reason: "signer_public_key does not match SpaceGrant.member_public_key".into(),
                });
            }
            if let Some(member) = expected_member {
                if g.member != *member {
                    return Err(SpaceError::Unauthorized {
                        reason: "record endpoint does not match SpaceGrant.member".into(),
                    });
                }
            }
            if require_writer {
                if g.role != GrantRole::Writer {
                    return Err(SpaceError::Unauthorized {
                        reason: "mutating record requires GrantRole::Writer".into(),
                    });
                }
                if let Some(ws) = workspace_scope {
                    if !g.allows_workspace_write(ws) {
                        return Err(SpaceError::Unauthorized {
                            reason: format!("SpaceGrant does not authorize workspace '{ws}'"),
                        });
                    }
                }
            }
            Ok(())
        }
    }
}

// --- SpaceManifest ---

#[derive(Serialize)]
struct SpaceManifestBody<'a> {
    version: u32,
    space_id: &'a SpaceId,
    space_name: &'a SpaceName,
    root_public_key: &'a HybridSigningPublicKey,
    vcs: VcsMode,
    created_at: u64,
    key_check_b64: &'a str,
    default_ignore: &'a [String],
}

/// Sign a new [`SpaceManifest`] with the Space's root keypair.
pub fn sign_space_manifest(
    root_signer: &HybridSigningKeyPair,
    keys: &SpaceDomainKeys,
    space_name: SpaceName,
    vcs: VcsMode,
    created_at: u64,
    default_ignore: Vec<String>,
) -> Result<SpaceManifest> {
    let space_id = root_signer.space_id();
    let key_check_b64 = create_key_check_tag(keys, &space_id)?;
    let root_public_key = root_signer.public_key().clone();
    let payload = canonical_cbor(&SpaceManifestBody {
        version: 1,
        space_id: &space_id,
        space_name: &space_name,
        root_public_key: &root_public_key,
        vcs,
        created_at,
        key_check_b64: &key_check_b64,
        default_ignore: &default_ignore,
    })?;
    let signature = root_signer.sign_record("space-manifest", &payload)?;
    Ok(SpaceManifest {
        version: 1,
        space_id,
        space_name,
        root_public_key,
        vcs,
        created_at,
        key_check_b64,
        default_ignore,
        signature,
    })
}

/// Verify [`SpaceManifest`] root identity binding, `key_check_b64`, and hybrid signature.
pub fn verify_space_manifest(
    manifest: &SpaceManifest,
    expected_space_id: &SpaceId,
    keys: &SpaceDomainKeys,
) -> Result<()> {
    if manifest.version != 1 {
        return Err(SpaceError::Validation {
            reason: format!("unsupported SpaceManifest version {}", manifest.version),
        });
    }
    if manifest.space_id != *expected_space_id
        || manifest.root_public_key.space_id()? != *expected_space_id
    {
        return Err(SpaceError::Unauthorized {
            reason: "SpaceManifest root_public_key does not match expected SpaceId".into(),
        });
    }
    verify_key_check_tag(keys, &manifest.space_id, &manifest.key_check_b64)?;
    let payload = canonical_cbor(&SpaceManifestBody {
        version: manifest.version,
        space_id: &manifest.space_id,
        space_name: &manifest.space_name,
        root_public_key: &manifest.root_public_key,
        vcs: manifest.vcs,
        created_at: manifest.created_at,
        key_check_b64: &manifest.key_check_b64,
        default_ignore: &manifest.default_ignore,
    })?;
    verify_hybrid_signature(
        &manifest.root_public_key,
        "space-manifest",
        &payload,
        &manifest.signature,
    )
}

// --- SpaceGrant ---

#[derive(Serialize)]
struct SpaceGrantBody<'a> {
    version: u32,
    space_id: &'a SpaceId,
    member: &'a IrohEndpointId,
    member_public_key: &'a HybridSigningPublicKey,
    role: GrantRole,
    workspaces: &'a [WorkspaceName],
    issued_at: u64,
    expires_at: u64,
}

/// Mint a root-signed [`SpaceGrant`] authorizing a peer endpoint and ephemeral hybrid key.
#[allow(clippy::too_many_arguments)]
pub fn sign_space_grant(
    root_signer: &HybridSigningKeyPair,
    member: IrohEndpointId,
    member_public_key: HybridSigningPublicKey,
    role: GrantRole,
    workspaces: Vec<WorkspaceName>,
    issued_at: u64,
    expires_at: u64,
) -> Result<SpaceGrant> {
    if expires_at <= issued_at {
        return Err(SpaceError::Validation {
            reason: "SpaceGrant.expires_at must be greater than issued_at".into(),
        });
    }
    let _ = member_public_key.decode_raw()?;
    let space_id = root_signer.space_id();
    let payload = canonical_cbor(&SpaceGrantBody {
        version: 1,
        space_id: &space_id,
        member: &member,
        member_public_key: &member_public_key,
        role,
        workspaces: &workspaces,
        issued_at,
        expires_at,
    })?;
    let signature = root_signer.sign_record("space-grant", &payload)?;
    Ok(SpaceGrant {
        version: 1,
        space_id,
        member,
        member_public_key,
        role,
        workspaces,
        issued_at,
        expires_at,
        signature,
    })
}

/// Verify a [`SpaceGrant`]'s root signature, `space_id`, and expiry against `now_unix`.
pub fn verify_space_grant(
    grant: &SpaceGrant,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    now_unix: u64,
) -> Result<()> {
    if grant.version != 1 {
        return Err(SpaceError::Validation {
            reason: format!("unsupported SpaceGrant version {}", grant.version),
        });
    }
    if grant.expires_at <= grant.issued_at {
        return Err(SpaceError::Validation {
            reason: "SpaceGrant.expires_at must be greater than issued_at".into(),
        });
    }
    let _ = grant.member_public_key.decode_raw()?;
    if grant.space_id != *expected_space_id || root_public_key.space_id()? != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "SpaceGrant space_id mismatch".into(),
        });
    }
    if now_unix >= grant.expires_at {
        return Err(SpaceError::GrantExpired {
            expires_at: grant.expires_at,
            now: now_unix,
        });
    }
    let payload = canonical_cbor(&SpaceGrantBody {
        version: grant.version,
        space_id: &grant.space_id,
        member: &grant.member,
        member_public_key: &grant.member_public_key,
        role: grant.role,
        workspaces: &grant.workspaces,
        issued_at: grant.issued_at,
        expires_at: grant.expires_at,
    })?;
    verify_hybrid_signature(root_public_key, "space-grant", &payload, &grant.signature)
}

// --- PeerPresence ---

#[derive(Serialize)]
struct PeerPresenceBody<'a> {
    space_id: &'a SpaceId,
    endpoint_id: &'a IrohEndpointId,
    member_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
    relay_url: &'a Option<String>,
    direct_addrs: &'a [String],
    leased_workspaces: &'a [WorkspaceName],
    updated_at: u64,
}

/// Sign a [`PeerPresence`] discovery record.
#[allow(clippy::too_many_arguments)]
pub fn sign_peer_presence(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    endpoint_id: IrohEndpointId,
    grant: Option<SpaceGrant>,
    relay_url: Option<String>,
    direct_addrs: Vec<String>,
    leased_workspaces: Vec<WorkspaceName>,
    updated_at: u64,
) -> Result<PeerPresence> {
    let member_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&PeerPresenceBody {
        space_id: &space_id,
        endpoint_id: &endpoint_id,
        member_public_key: &member_public_key,
        grant: &grant,
        relay_url: &relay_url,
        direct_addrs: &direct_addrs,
        leased_workspaces: &leased_workspaces,
        updated_at,
    })?;
    let signature = signer.sign_record("peer-presence", &payload)?;
    Ok(PeerPresence {
        space_id,
        endpoint_id,
        member_public_key,
        grant,
        relay_url,
        direct_addrs,
        leased_workspaces,
        updated_at,
        signature,
    })
}

/// Verify a [`PeerPresence`] signature and authority (readers and writers allowed).
pub fn verify_peer_presence(
    record: &PeerPresence,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    now_unix: u64,
) -> Result<()> {
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "PeerPresence space_id mismatch".into(),
        });
    }
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &record.member_public_key,
        record.grant.as_ref(),
        Some(&record.endpoint_id),
        false,
        None,
        Some(record.updated_at),
        now_unix,
    )?;
    let payload = canonical_cbor(&PeerPresenceBody {
        space_id: &record.space_id,
        endpoint_id: &record.endpoint_id,
        member_public_key: &record.member_public_key,
        grant: &record.grant,
        relay_url: &record.relay_url,
        direct_addrs: &record.direct_addrs,
        leased_workspaces: &record.leased_workspaces,
        updated_at: record.updated_at,
    })?;
    verify_hybrid_signature(
        &record.member_public_key,
        "peer-presence",
        &payload,
        &record.signature,
    )
}

// --- WorkspaceLease ---

#[derive(Serialize)]
struct WorkspaceLeaseBody<'a> {
    space_id: &'a SpaceId,
    workspace: &'a WorkspaceName,
    holder: &'a Option<IrohEndpointId>,
    holder_public_key: &'a Option<HybridSigningPublicKey>,
    epoch: u64,
    mode: LeaseMode,
    vcs: VcsMode,
    root_snapshot: &'a Blake3Digest,
    updated_at: u64,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign a [`WorkspaceLease`] record.
#[allow(clippy::too_many_arguments)]
pub fn sign_workspace_lease(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    workspace: WorkspaceName,
    holder: Option<IrohEndpointId>,
    holder_public_key: Option<HybridSigningPublicKey>,
    epoch: u64,
    mode: LeaseMode,
    vcs: VcsMode,
    root_snapshot: Blake3Digest,
    updated_at: u64,
    grant: Option<SpaceGrant>,
) -> Result<WorkspaceLease> {
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&WorkspaceLeaseBody {
        space_id: &space_id,
        workspace: &workspace,
        holder: &holder,
        holder_public_key: &holder_public_key,
        epoch,
        mode,
        vcs,
        root_snapshot: &root_snapshot,
        updated_at,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("workspace-lease", &payload)?;
    let lease = WorkspaceLease {
        space_id,
        workspace,
        holder,
        holder_public_key,
        epoch,
        mode,
        vcs,
        root_snapshot,
        updated_at,
        signer_public_key,
        grant,
        signature,
    };
    lease.validate_shape()?;
    Ok(lease)
}

/// Verify a [`WorkspaceLease`]'s structural invariants, writer authority, and hybrid signature.
pub fn verify_workspace_lease(
    lease: &WorkspaceLease,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    now_unix: u64,
) -> Result<()> {
    lease.validate_shape()?;
    if lease.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "WorkspaceLease space_id mismatch".into(),
        });
    }
    if lease.grant.is_some() {
        if let Some(holder_pk) = &lease.holder_public_key {
            if *holder_pk != lease.signer_public_key {
                return Err(SpaceError::Unauthorized {
                    reason:
                        "WorkspaceLease holder_public_key must match grant-bound signer_public_key"
                            .into(),
                });
            }
        }
    }
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &lease.signer_public_key,
        lease.grant.as_ref(),
        lease.holder.as_ref(),
        true,
        Some(&lease.workspace),
        Some(lease.updated_at),
        now_unix,
    )?;
    let payload = canonical_cbor(&WorkspaceLeaseBody {
        space_id: &lease.space_id,
        workspace: &lease.workspace,
        holder: &lease.holder,
        holder_public_key: &lease.holder_public_key,
        epoch: lease.epoch,
        mode: lease.mode,
        vcs: lease.vcs,
        root_snapshot: &lease.root_snapshot,
        updated_at: lease.updated_at,
        signer_public_key: &lease.signer_public_key,
        grant: &lease.grant,
    })?;
    verify_hybrid_signature(
        &lease.signer_public_key,
        "workspace-lease",
        &payload,
        &lease.signature,
    )
}

// --- SliceRoot ---

#[derive(Serialize)]
struct SliceRootBody<'a> {
    space_id: &'a SpaceId,
    slice: SliceKind,
    seq: u64,
    root_snapshot: &'a Blake3Digest,
    updated_at: u64,
    author_endpoint: &'a IrohEndpointId,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign a [`SliceRoot`] (`union-cas` or `coord`).
#[allow(clippy::too_many_arguments)]
pub fn sign_slice_root(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    slice: SliceKind,
    seq: u64,
    root_snapshot: Blake3Digest,
    updated_at: u64,
    author_endpoint: IrohEndpointId,
    grant: Option<SpaceGrant>,
) -> Result<SliceRoot> {
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&SliceRootBody {
        space_id: &space_id,
        slice,
        seq,
        root_snapshot: &root_snapshot,
        updated_at,
        author_endpoint: &author_endpoint,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("slice-root", &payload)?;
    let record = SliceRoot {
        space_id,
        slice,
        seq,
        root_snapshot,
        updated_at,
        author_endpoint,
        signer_public_key,
        grant,
        signature,
    };
    record.validate_shape()?;
    Ok(record)
}

/// Verify a [`SliceRoot`]'s shape, writer authority, and hybrid signature.
pub fn verify_slice_root(
    record: &SliceRoot,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    now_unix: u64,
) -> Result<()> {
    record.validate_shape()?;
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "SliceRoot space_id mismatch".into(),
        });
    }
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &record.signer_public_key,
        record.grant.as_ref(),
        Some(&record.author_endpoint),
        true,
        None,
        Some(record.updated_at),
        now_unix,
    )?;
    let payload = canonical_cbor(&SliceRootBody {
        space_id: &record.space_id,
        slice: record.slice,
        seq: record.seq,
        root_snapshot: &record.root_snapshot,
        updated_at: record.updated_at,
        author_endpoint: &record.author_endpoint,
        signer_public_key: &record.signer_public_key,
        grant: &record.grant,
    })?;
    verify_hybrid_signature(
        &record.signer_public_key,
        "slice-root",
        &payload,
        &record.signature,
    )
}

// --- OpHeadRecord ---

#[derive(Serialize)]
struct OpHeadRecordBody<'a> {
    space_id: &'a SpaceId,
    op_id: &'a OpId,
    workspace: &'a WorkspaceName,
    created_at: u64,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign an [`OpHeadRecord`].
pub fn sign_op_head_record(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    op_id: OpId,
    workspace: WorkspaceName,
    created_at: u64,
    grant: Option<SpaceGrant>,
) -> Result<OpHeadRecord> {
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&OpHeadRecordBody {
        space_id: &space_id,
        op_id: &op_id,
        workspace: &workspace,
        created_at,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("op-head", &payload)?;
    Ok(OpHeadRecord {
        space_id,
        op_id,
        workspace,
        created_at,
        signer_public_key,
        grant,
        signature,
    })
}

/// Verify an [`OpHeadRecord`]'s writer authority and hybrid signature.
pub fn verify_op_head_record(
    record: &OpHeadRecord,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    now_unix: u64,
) -> Result<()> {
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "OpHeadRecord space_id mismatch".into(),
        });
    }
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &record.signer_public_key,
        record.grant.as_ref(),
        None,
        true,
        Some(&record.workspace),
        Some(record.created_at),
        now_unix,
    )?;
    let payload = canonical_cbor(&OpHeadRecordBody {
        space_id: &record.space_id,
        op_id: &record.op_id,
        workspace: &record.workspace,
        created_at: record.created_at,
        signer_public_key: &record.signer_public_key,
        grant: &record.grant,
    })?;
    verify_hybrid_signature(
        &record.signer_public_key,
        "op-head",
        &payload,
        &record.signature,
    )
}

// --- SnapshotHeader ---

#[derive(Serialize)]
struct SnapshotHeaderBody<'a> {
    space_id: &'a SpaceId,
    slice: SliceKind,
    workspace: &'a Option<WorkspaceName>,
    epoch: u64,
    seq: u64,
    parent_snapshot: &'a Option<Blake3Digest>,
    root_tree: &'a Blake3Digest,
    created_at: u64,
    author_endpoint: &'a IrohEndpointId,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign a [`SnapshotHeader`].
#[allow(clippy::too_many_arguments)]
pub fn sign_snapshot_header(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    slice: SliceKind,
    workspace: Option<WorkspaceName>,
    epoch: u64,
    seq: u64,
    parent_snapshot: Option<Blake3Digest>,
    root_tree: Blake3Digest,
    created_at: u64,
    author_endpoint: IrohEndpointId,
    grant: Option<SpaceGrant>,
) -> Result<SnapshotHeader> {
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&SnapshotHeaderBody {
        space_id: &space_id,
        slice,
        workspace: &workspace,
        epoch,
        seq,
        parent_snapshot: &parent_snapshot,
        root_tree: &root_tree,
        created_at,
        author_endpoint: &author_endpoint,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("snapshot-header", &payload)?;
    let hdr = SnapshotHeader {
        space_id,
        slice,
        workspace,
        epoch,
        seq,
        parent_snapshot,
        root_tree,
        created_at,
        author_endpoint,
        signer_public_key,
        grant,
        signature,
    };
    hdr.validate_shape()?;
    Ok(hdr)
}

/// Verify a [`SnapshotHeader`]'s shape, writer authority, and hybrid signature.
pub fn verify_snapshot_header(
    hdr: &SnapshotHeader,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    now_unix: u64,
) -> Result<()> {
    hdr.validate_shape()?;
    if hdr.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "SnapshotHeader space_id mismatch".into(),
        });
    }
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &hdr.signer_public_key,
        hdr.grant.as_ref(),
        Some(&hdr.author_endpoint),
        true,
        hdr.workspace.as_ref(),
        Some(hdr.created_at),
        now_unix,
    )?;
    let payload = canonical_cbor(&SnapshotHeaderBody {
        space_id: &hdr.space_id,
        slice: hdr.slice,
        workspace: &hdr.workspace,
        epoch: hdr.epoch,
        seq: hdr.seq,
        parent_snapshot: &hdr.parent_snapshot,
        root_tree: &hdr.root_tree,
        created_at: hdr.created_at,
        author_endpoint: &hdr.author_endpoint,
        signer_public_key: &hdr.signer_public_key,
        grant: &hdr.grant,
    })?;
    verify_hybrid_signature(
        &hdr.signer_public_key,
        "snapshot-header",
        &payload,
        &hdr.signature,
    )
}

// --- CommitSigningCert ---

#[derive(Serialize)]
struct CommitSigningCertBody<'a> {
    version: u32,
    cert_id: &'a Blake3Digest,
    space_id: &'a SpaceId,
    workspace: &'a WorkspaceName,
    epoch: u64,
    holder: &'a IrohEndpointId,
    author: &'a AuthorIdentity,
    commit_public_key: &'a HybridSigningPublicKey,
    issued_at: u64,
    expires_at: u64,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign a [`CommitSigningCert`] attesting an ephemeral per-(workspace, epoch) commit key.
#[allow(clippy::too_many_arguments)]
pub fn sign_commit_signing_cert(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    workspace: WorkspaceName,
    epoch: u64,
    holder: IrohEndpointId,
    author: AuthorIdentity,
    commit_public_key: HybridSigningPublicKey,
    issued_at: u64,
    expires_at: u64,
    grant: Option<SpaceGrant>,
) -> Result<CommitSigningCert> {
    author.validate()?;
    if epoch == 0 {
        return Err(SpaceError::Validation {
            reason: "CommitSigningCert.epoch must be >= 1".into(),
        });
    }
    if expires_at <= issued_at {
        return Err(SpaceError::Validation {
            reason: "CommitSigningCert.expires_at must be > issued_at".into(),
        });
    }
    if let Some(g) = &grant {
        if issued_at < g.issued_at || expires_at > g.expires_at {
            return Err(SpaceError::Validation {
                reason: "CommitSigningCert validity window must fit inside SpaceGrant validity"
                    .into(),
            });
        }
    }
    let cert_id = commit_public_key.commit_cert_id()?;
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&CommitSigningCertBody {
        version: 1,
        cert_id: &cert_id,
        space_id: &space_id,
        workspace: &workspace,
        epoch,
        holder: &holder,
        author: &author,
        commit_public_key: &commit_public_key,
        issued_at,
        expires_at,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("commit-signing-cert", &payload)?;
    Ok(CommitSigningCert {
        version: 1,
        cert_id,
        space_id,
        workspace,
        epoch,
        holder,
        author,
        commit_public_key,
        issued_at,
        expires_at,
        signer_public_key,
        grant,
        signature,
    })
}

/// Verify a [`CommitSigningCert`]'s authority chain back to `space_id` and `cert_id` binding.
pub fn verify_commit_signing_cert(
    cert: &CommitSigningCert,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    at_unix: u64,
) -> Result<()> {
    if cert.version != 1 || cert.epoch == 0 {
        return Err(SpaceError::Validation {
            reason: "invalid CommitSigningCert version or epoch".into(),
        });
    }
    cert.author.validate()?;
    if cert.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "CommitSigningCert space_id mismatch".into(),
        });
    }
    if cert.commit_public_key.commit_cert_id()? != cert.cert_id {
        return Err(SpaceError::IntegrityMismatch {
            expected: cert.cert_id.to_hex(),
            actual: cert.commit_public_key.commit_cert_id()?.to_hex(),
        });
    }
    if cert.expires_at <= cert.issued_at {
        return Err(SpaceError::Validation {
            reason: "CommitSigningCert.expires_at must be > issued_at".into(),
        });
    }
    if let Some(g) = &cert.grant {
        if cert.issued_at < g.issued_at || cert.expires_at > g.expires_at {
            return Err(SpaceError::Unauthorized {
                reason: "CommitSigningCert validity window exceeds SpaceGrant bounds".into(),
            });
        }
    }
    if at_unix < cert.issued_at {
        return Err(SpaceError::Unauthorized {
            reason: format!(
                "timestamp {at_unix} precedes CommitSigningCert.issued_at {}",
                cert.issued_at
            ),
        });
    }
    if at_unix >= cert.expires_at {
        return Err(SpaceError::GrantExpired {
            expires_at: cert.expires_at,
            now: at_unix,
        });
    }
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &cert.signer_public_key,
        cert.grant.as_ref(),
        Some(&cert.holder),
        true,
        Some(&cert.workspace),
        Some(cert.issued_at),
        at_unix,
    )?;
    let payload = canonical_cbor(&CommitSigningCertBody {
        version: cert.version,
        cert_id: &cert.cert_id,
        space_id: &cert.space_id,
        workspace: &cert.workspace,
        epoch: cert.epoch,
        holder: &cert.holder,
        author: &cert.author,
        commit_public_key: &cert.commit_public_key,
        issued_at: cert.issued_at,
        expires_at: cert.expires_at,
        signer_public_key: &cert.signer_public_key,
        grant: &cert.grant,
    })?;
    verify_hybrid_signature(
        &cert.signer_public_key,
        "commit-signing-cert",
        &payload,
        &cert.signature,
    )
}

// --- CommitAttestation ---

#[derive(Serialize)]
struct CommitAttestationBody<'a> {
    version: u32,
    space_id: &'a SpaceId,
    workspace: &'a WorkspaceName,
    epoch: u64,
    cert_id: &'a Blake3Digest,
    vcs: CommitVcs,
    payload_blake3: &'a Blake3Digest,
    sshsig_blake3: &'a Blake3Digest,
    commit_id: &'a Option<String>,
    created_at: u64,
}

/// Sign a detached [`CommitAttestation`] with the workspace's active commit-signing subkey.
#[allow(clippy::too_many_arguments)]
pub fn sign_commit_attestation(
    commit_signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    workspace: WorkspaceName,
    epoch: u64,
    cert_id: Blake3Digest,
    vcs: CommitVcs,
    payload_blake3: Blake3Digest,
    sshsig_blake3: Blake3Digest,
    commit_id: Option<String>,
    created_at: u64,
) -> Result<CommitAttestation> {
    if epoch == 0 {
        return Err(SpaceError::Validation {
            reason: "CommitAttestation.epoch must be >= 1".into(),
        });
    }
    if commit_signer.public_key().commit_cert_id()? != cert_id {
        return Err(SpaceError::Unauthorized {
            reason: "commit signer does not match cert_id".into(),
        });
    }
    let payload = canonical_cbor(&CommitAttestationBody {
        version: 1,
        space_id: &space_id,
        workspace: &workspace,
        epoch,
        cert_id: &cert_id,
        vcs,
        payload_blake3: &payload_blake3,
        sshsig_blake3: &sshsig_blake3,
        commit_id: &commit_id,
        created_at,
    })?;
    let signature = commit_signer.sign_record("commit-attestation", &payload)?;
    let att = CommitAttestation {
        version: 1,
        space_id,
        workspace,
        epoch,
        cert_id,
        vcs,
        payload_blake3,
        sshsig_blake3,
        commit_id,
        created_at,
        signature,
    };
    att.validate_shape()?;
    Ok(att)
}

/// Verify a [`CommitAttestation`] under its bound [`CommitSigningCert::commit_public_key`].
pub fn verify_commit_attestation(att: &CommitAttestation, cert: &CommitSigningCert) -> Result<()> {
    att.validate_shape()?;
    if att.space_id != cert.space_id
        || att.workspace != cert.workspace
        || att.epoch != cert.epoch
        || att.cert_id != cert.cert_id
    {
        return Err(SpaceError::Unauthorized {
            reason: "CommitAttestation metadata does not match CommitSigningCert".into(),
        });
    }
    let payload = canonical_cbor(&CommitAttestationBody {
        version: att.version,
        space_id: &att.space_id,
        workspace: &att.workspace,
        epoch: att.epoch,
        cert_id: &att.cert_id,
        vcs: att.vcs,
        payload_blake3: &att.payload_blake3,
        sshsig_blake3: &att.sshsig_blake3,
        commit_id: &att.commit_id,
        created_at: att.created_at,
    })?;
    verify_hybrid_signature(
        &cert.commit_public_key,
        "commit-attestation",
        &payload,
        &att.signature,
    )
}

// --- GitRefLock ---

#[derive(Serialize)]
struct GitRefLockBody<'a> {
    space_id: &'a SpaceId,
    holder: &'a IrohEndpointId,
    workspace: &'a WorkspaceName,
    acquired_at: u64,
    expires_at: u64,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign a [`GitRefLock`] record.
#[allow(clippy::too_many_arguments)]
pub fn sign_git_ref_lock(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    holder: IrohEndpointId,
    workspace: WorkspaceName,
    acquired_at: u64,
    expires_at: u64,
    grant: Option<SpaceGrant>,
) -> Result<GitRefLock> {
    if expires_at <= acquired_at {
        return Err(SpaceError::Validation {
            reason: "GitRefLock.expires_at must be greater than acquired_at".into(),
        });
    }
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&GitRefLockBody {
        space_id: &space_id,
        holder: &holder,
        workspace: &workspace,
        acquired_at,
        expires_at,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("git-ref-lock", &payload)?;
    Ok(GitRefLock {
        space_id,
        holder,
        workspace,
        acquired_at,
        expires_at,
        signer_public_key,
        grant,
        signature,
    })
}

/// Verify a [`GitRefLock`]'s writer authority and hybrid signature.
pub fn verify_git_ref_lock(
    lock: &GitRefLock,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    now_unix: u64,
) -> Result<()> {
    if lock.expires_at <= lock.acquired_at {
        return Err(SpaceError::Validation {
            reason: "GitRefLock.expires_at must be greater than acquired_at".into(),
        });
    }
    if lock.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "GitRefLock space_id mismatch".into(),
        });
    }
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &lock.signer_public_key,
        lock.grant.as_ref(),
        Some(&lock.holder),
        true,
        Some(&lock.workspace),
        Some(lock.acquired_at),
        now_unix,
    )?;
    let payload = canonical_cbor(&GitRefLockBody {
        space_id: &lock.space_id,
        holder: &lock.holder,
        workspace: &lock.workspace,
        acquired_at: lock.acquired_at,
        expires_at: lock.expires_at,
        signer_public_key: &lock.signer_public_key,
        grant: &lock.grant,
    })?;
    verify_hybrid_signature(
        &lock.signer_public_key,
        "git-ref-lock",
        &payload,
        &lock.signature,
    )
}

// --- QuarantineRecord ---

#[derive(Serialize)]
struct QuarantineRecordBody<'a> {
    space_id: &'a SpaceId,
    workspace: &'a WorkspaceName,
    fenced_epoch: u64,
    winning_epoch: u64,
    holder: &'a IrohEndpointId,
    orphaned_snapshot: &'a Blake3Digest,
    created_at: u64,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign a [`QuarantineRecord`] preserving orphaned offline edits after epoch fencing.
#[allow(clippy::too_many_arguments)]
pub fn sign_quarantine_record(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    workspace: WorkspaceName,
    fenced_epoch: u64,
    winning_epoch: u64,
    holder: IrohEndpointId,
    orphaned_snapshot: Blake3Digest,
    created_at: u64,
    grant: Option<SpaceGrant>,
) -> Result<QuarantineRecord> {
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&QuarantineRecordBody {
        space_id: &space_id,
        workspace: &workspace,
        fenced_epoch,
        winning_epoch,
        holder: &holder,
        orphaned_snapshot: &orphaned_snapshot,
        created_at,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("quarantine-record", &payload)?;
    let record = QuarantineRecord {
        space_id,
        workspace,
        fenced_epoch,
        winning_epoch,
        holder,
        orphaned_snapshot,
        created_at,
        signer_public_key,
        grant,
        signature,
    };
    record.validate_shape()?;
    Ok(record)
}

/// Verify a [`QuarantineRecord`]'s epoch bounds, writer authority, and hybrid signature.
pub fn verify_quarantine_record(
    record: &QuarantineRecord,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    now_unix: u64,
) -> Result<()> {
    record.validate_shape()?;
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "QuarantineRecord space_id mismatch".into(),
        });
    }
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &record.signer_public_key,
        record.grant.as_ref(),
        Some(&record.holder),
        true,
        Some(&record.workspace),
        Some(record.created_at),
        now_unix,
    )?;
    let payload = canonical_cbor(&QuarantineRecordBody {
        space_id: &record.space_id,
        workspace: &record.workspace,
        fenced_epoch: record.fenced_epoch,
        winning_epoch: record.winning_epoch,
        holder: &record.holder,
        orphaned_snapshot: &record.orphaned_snapshot,
        created_at: record.created_at,
        signer_public_key: &record.signer_public_key,
        grant: &record.grant,
    })?;
    verify_hybrid_signature(
        &record.signer_public_key,
        "quarantine-record",
        &payload,
        &record.signature,
    )
}
