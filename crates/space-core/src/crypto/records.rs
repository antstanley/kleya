//! Domain-separated hybrid signing and full authority-chain verification for all
//! Space control records (`SpaceManifest`, `SpaceGrant`, `PeerPresence`, `WorkspaceLease`,
//! `SliceRoot`, `OpHeadRecord`, `ClaimRecord`, `SnapshotHeader`, `CommitSigningCert`, `CommitAttestation`,
//! `GitRefLock`, `QuarantineRecord`).

use crate::{
    access::{AccessState, Revocations},
    authority::NamedSnapshot,
    crypto::{
        aead::seal_aead,
        hybrid::{canonical_cbor, verify_hybrid_signature, HybridSigningKeyPair},
        kdf::{s3_keys, SpaceDomainKeys},
    },
    error::{RecordTimeReason, Result, SpaceError},
    limits::KEY_GENERATIONS_MAX,
    model::{
        records::validate_store_copies, AuthorIdentity, Blake3Digest, ClaimName, ClaimRecord,
        ClaimState, CommitAttestation, CommitSigningCert, CommitVcs, GitRefLock, GrantRole,
        HostBuild, HybridSigningPublicKey, IrohEndpointId, KeyId, LeaseMode, OpHeadRecord, OpId,
        PeerPresence, QuarantineRecord, SiteLabel, SliceKind, SliceRoot, SnapshotHeader,
        SpaceGrant, SpaceId, SpaceManifest, SpaceName, StoreCopyWindow, VcsMode, WorkspaceLease,
        WorkspaceName,
    },
    record_time::RecordTime,
    shared::RootPosition,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};

const KEY_CHECK_SALT: [u8; 32] = *b"kleya-space-key-check-salt-v1---";
const KEY_CHECK_NONCE: [u8; 12] = *b"keycheck-v01";
const KEY_CHECK_AAD: &[u8] = b"kleya-space-manifest-key-check-v1";
/// Revocations that one grant can list: at most one for each generation but the first.
const GRANT_REVOCATIONS_MAX: usize = KEY_GENERATIONS_MAX - 1;

/// Compute the deterministic `key_check_b64` tag stored inside [`SpaceManifest`] proving
/// knowledge of the first generation's `k_obj_root` without leaking key material.
pub fn create_key_check_tag(keys: &SpaceDomainKeys, space_id: &SpaceId) -> Result<String> {
    let k_check = keys.derive_object_key(&KeyId::FIRST, &KEY_CHECK_SALT)?;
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

/// What a member-signed record needs from its writer's grant.
#[derive(Debug, Clone, Copy)]
enum RecordScope<'a> {
    /// Any role; the record changes no Space content.
    AnyRole,
    /// A writer grant that allows this workspace.
    Workspace(&'a WorkspaceName),
    /// A writer grant that is not limited to particular workspaces.
    Shared,
}

/// Signer, grant and content of one member-signed record.
struct RecordClaim<'a> {
    /// Object key, or a description where the record has none, used in errors.
    key: &'a str,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: Option<&'a SpaceGrant>,
    /// Endpoint named by the record, which must be the member of the grant.
    member: Option<&'a IrohEndpointId>,
    scope: RecordScope<'a>,
    /// The record's own timestamp.
    record_time: u64,
    /// What has been revoked, and the store's time for the record. `None` only for the header of
    /// a snapshot that an accepted record names: that record is judged in its place.
    revoked: Option<(&'a Revocations, &'a RecordTime)>,
}

/// Verify the authority behind a member-signed record per `01-domain-model.md`:
/// - Without a grant, `signer_public_key` MUST hash to `space_id` (root signer).
/// - With a grant, it MUST verify under `root_public_key`, match `space_id`, the signer and the
///   endpoint named by the record, satisfy `scope`, and have been live at the record's own
///   timestamp. The caller has already compared that timestamp with the store's time.
/// - If the access record ends the grant, the store MUST have had the record by then.
fn verify_member_authority(
    space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    claim: &RecordClaim<'_>,
) -> Result<()> {
    if root_public_key.space_id()? != *space_id {
        return Err(SpaceError::Unauthorized {
            reason: "root_public_key does not match space_id".into(),
        });
    }
    let Some(grant) = claim.grant else {
        if claim.signer_public_key.space_id()? != *space_id {
            return Err(SpaceError::Unauthorized {
                reason: "missing SpaceGrant for non-root signer".into(),
            });
        }
        return Ok(());
    };
    verify_grant_identity(grant, space_id, root_public_key)?;
    if claim.record_time < grant.issued_at || claim.record_time >= grant.expires_at {
        return Err(SpaceError::RecordTimeRejected {
            key: claim.key.to_owned(),
            reason: RecordTimeReason::OutsideValidity {
                record_time: claim.record_time,
                issued_at: grant.issued_at,
                expires_at: grant.expires_at,
            },
        });
    }
    if grant.member_public_key != *claim.signer_public_key {
        return Err(SpaceError::Unauthorized {
            reason: "signer_public_key does not match SpaceGrant.member_public_key".into(),
        });
    }
    if claim.member.is_some_and(|member| grant.member != *member) {
        return Err(SpaceError::Unauthorized {
            reason: "record endpoint does not match SpaceGrant.member".into(),
        });
    }
    if let Some((access, time)) = claim.revoked {
        time.check_revocation(claim.record_time, access.ended_at(grant))?;
    }
    verify_record_scope(grant, claim.scope)
}

/// Check the role and the workspaces of `grant` against what the record needs.
fn verify_record_scope(grant: &SpaceGrant, scope: RecordScope<'_>) -> Result<()> {
    if matches!(scope, RecordScope::AnyRole) {
        return Ok(());
    }
    if grant.role != GrantRole::Writer {
        return Err(SpaceError::Unauthorized {
            reason: "mutating record requires GrantRole::Writer".into(),
        });
    }
    match scope {
        RecordScope::Workspace(ws) if !grant.allows_workspace_write(ws) => {
            Err(SpaceError::Unauthorized {
                reason: format!("SpaceGrant does not authorize workspace '{ws}'"),
            })
        }
        RecordScope::Shared if !grant.workspaces.is_empty() => Err(SpaceError::Unauthorized {
            reason: "a shared slice requires a SpaceGrant that is not limited to workspaces".into(),
        }),
        _ => Ok(()),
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
    store_copies: &'a [StoreCopyWindow],
}

/// Sign a new [`SpaceManifest`] with the Space's root keypair. It has no copy windows.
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
    let store_copies = Vec::new();
    let payload = canonical_cbor(&SpaceManifestBody {
        version: 1,
        space_id: &space_id,
        space_name: &space_name,
        root_public_key: &root_public_key,
        vcs,
        created_at,
        key_check_b64: &key_check_b64,
        default_ignore: &default_ignore,
        store_copies: &store_copies,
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
        store_copies,
        signature,
    })
}

/// Sign `manifest` again with `window` added to its `store_copies`.
///
/// Refused when the window is too long or the manifest already has `STORE_COPIES_MAX` of them.
pub fn sign_space_manifest_with_copy(
    root_signer: &HybridSigningKeyPair,
    manifest: &SpaceManifest,
    window: StoreCopyWindow,
) -> Result<SpaceManifest> {
    if *root_signer.public_key() != manifest.root_public_key {
        return Err(SpaceError::Unauthorized {
            reason: "SpaceManifest was not signed by this root key".into(),
        });
    }
    let mut next = manifest.clone();
    next.store_copies.push(window);
    validate_store_copies(&next.store_copies)?;
    next.signature = root_signer.sign_record("space-manifest", &manifest_payload(&next)?)?;
    assert_eq!(next.store_copies.len(), manifest.store_copies.len() + 1);
    Ok(next)
}

fn manifest_payload(manifest: &SpaceManifest) -> Result<Vec<u8>> {
    canonical_cbor(&SpaceManifestBody {
        version: manifest.version,
        space_id: &manifest.space_id,
        space_name: &manifest.space_name,
        root_public_key: &manifest.root_public_key,
        vcs: manifest.vcs,
        created_at: manifest.created_at,
        key_check_b64: &manifest.key_check_b64,
        default_ignore: &manifest.default_ignore,
        store_copies: &manifest.store_copies,
    })
}

/// Verify [`SpaceManifest`] root identity binding, `key_check_b64`, copy windows, and hybrid
/// signature.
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
    validate_store_copies(&manifest.store_copies)?;
    verify_key_check_tag(keys, &manifest.space_id, &manifest.key_check_b64)?;
    verify_hybrid_signature(
        &manifest.root_public_key,
        "space-manifest",
        &manifest_payload(manifest)?,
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
    key_id: &'a KeyId,
    revocations: &'a [KeyId],
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<&'a SiteLabel>,
}

/// Mint a root-signed [`SpaceGrant`] without a site label, as [`sign_space_grant_at`] does.
#[allow(clippy::too_many_arguments)] // One argument per field of the grant.
pub fn sign_space_grant(
    root_signer: &HybridSigningKeyPair,
    access: &AccessState,
    member: IrohEndpointId,
    member_public_key: HybridSigningPublicKey,
    role: GrantRole,
    workspaces: Vec<WorkspaceName>,
    issued_at: u64,
    expires_at: u64,
) -> Result<SpaceGrant> {
    sign_space_grant_at(
        None,
        root_signer,
        access,
        member,
        member_public_key,
        role,
        workspaces,
        issued_at,
        expires_at,
    )
}

/// Mint a root-signed [`SpaceGrant`] authorizing a peer endpoint and ephemeral hybrid key, whose
/// network location is `site`.
///
/// The grant names the generation of `access` and lists every revocation of `member` in it, so
/// none of these ends the new grant.
#[allow(clippy::too_many_arguments)] // One argument per field of the grant.
pub fn sign_space_grant_at(
    site: Option<SiteLabel>,
    root_signer: &HybridSigningKeyPair,
    access: &AccessState,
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
    let key_id = access.key_id();
    let revocations = access.revocations().of_member(&member);
    assert!(revocations.len() <= GRANT_REVOCATIONS_MAX);
    let payload = canonical_cbor(&SpaceGrantBody {
        version: 1,
        space_id: &space_id,
        member: &member,
        member_public_key: &member_public_key,
        role,
        workspaces: &workspaces,
        issued_at,
        expires_at,
        key_id: &key_id,
        revocations: &revocations,
        site: site.as_ref(),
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
        key_id,
        revocations,
        site,
        signature,
    })
}

/// Verify a [`SpaceGrant`]'s root signature, `space_id`, and expiry against `now_unix`, and that
/// no revocation ends it.
///
/// For grants presented now. A stored record is judged by the store's time instead.
pub fn verify_space_grant(
    grant: &SpaceGrant,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    access: &Revocations,
    now_unix: u64,
) -> Result<()> {
    verify_grant_identity(grant, expected_space_id, root_public_key)?;
    access.check_grant(grant)?;
    if now_unix >= grant.expires_at {
        return Err(SpaceError::GrantExpired {
            expires_at: grant.expires_at,
            now: now_unix,
        });
    }
    Ok(())
}

/// Verify everything about a [`SpaceGrant`] that does not depend on time.
pub(crate) fn verify_grant_identity(
    grant: &SpaceGrant,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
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
    if grant.revocations.len() > GRANT_REVOCATIONS_MAX {
        return Err(SpaceError::Validation {
            reason: format!("SpaceGrant lists more than {GRANT_REVOCATIONS_MAX} revocations"),
        });
    }
    let _ = grant.member_public_key.decode_raw()?;
    if grant.space_id != *expected_space_id || root_public_key.space_id()? != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "SpaceGrant space_id mismatch".into(),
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
        key_id: &grant.key_id,
        revocations: &grant.revocations,
        site: grant.site.as_ref(),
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
    key_id: &'a KeyId,
    mlkem768_encaps_key_b64: &'a str,
    // Left out if absent, so that the signature of a host that does not know them still verifies.
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<u32>,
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
    key_id: KeyId,
    mlkem768_encaps_key_b64: String,
    build: Option<HostBuild>,
    updated_at: u64,
) -> Result<PeerPresence> {
    let (revision, format) = build.map(|it| (it.revision, it.format)).unzip();
    let member_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&PeerPresenceBody {
        space_id: &space_id,
        endpoint_id: &endpoint_id,
        member_public_key: &member_public_key,
        grant: &grant,
        relay_url: &relay_url,
        direct_addrs: &direct_addrs,
        leased_workspaces: &leased_workspaces,
        key_id: &key_id,
        mlkem768_encaps_key_b64: &mlkem768_encaps_key_b64,
        revision: revision.as_deref(),
        format,
        updated_at,
    })?;
    let signature = signer.sign_record("peer-presence", &payload)?;
    let record = PeerPresence {
        space_id,
        endpoint_id,
        member_public_key,
        grant,
        relay_url,
        direct_addrs,
        leased_workspaces,
        key_id,
        mlkem768_encaps_key_b64,
        revision,
        format,
        updated_at,
        signature,
    };
    record.validate_build()?;
    Ok(record)
}

/// Verify a [`PeerPresence`] signature and authority (readers and writers allowed).
pub fn verify_peer_presence(
    record: &PeerPresence,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    access: &Revocations,
    time: &RecordTime,
) -> Result<()> {
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "PeerPresence space_id mismatch".into(),
        });
    }
    record.validate_build()?;
    time.check_record(record.updated_at)?;
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key: time.key(),
            signer_public_key: &record.member_public_key,
            grant: record.grant.as_ref(),
            member: Some(&record.endpoint_id),
            scope: RecordScope::AnyRole,
            record_time: record.updated_at,
            revoked: Some((access, time)),
        },
    )?;
    let payload = canonical_cbor(&PeerPresenceBody {
        space_id: &record.space_id,
        endpoint_id: &record.endpoint_id,
        member_public_key: &record.member_public_key,
        grant: &record.grant,
        relay_url: &record.relay_url,
        direct_addrs: &record.direct_addrs,
        leased_workspaces: &record.leased_workspaces,
        key_id: &record.key_id,
        mlkem768_encaps_key_b64: &record.mlkem768_encaps_key_b64,
        revision: record.revision.as_deref(),
        format: record.format,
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
    access: &Revocations,
    time: &RecordTime,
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
    time.check_record(lease.updated_at)?;
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key: time.key(),
            signer_public_key: &lease.signer_public_key,
            grant: lease.grant.as_ref(),
            member: lease.holder.as_ref(),
            scope: RecordScope::Workspace(&lease.workspace),
            record_time: lease.updated_at,
            revoked: Some((access, time)),
        },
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
    repaired_seq: Option<u64>,
    previous: &'a [Blake3Digest],
    updated_at: u64,
    author_endpoint: &'a IrohEndpointId,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign the [`SliceRoot`] of `slice` at `position`.
pub fn sign_slice_root(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    slice: SliceKind,
    position: RootPosition,
    updated_at: u64,
    author_endpoint: IrohEndpointId,
    grant: Option<SpaceGrant>,
) -> Result<SliceRoot> {
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&SliceRootBody {
        space_id: &space_id,
        slice,
        seq: position.seq,
        root_snapshot: &position.root_snapshot,
        repaired_seq: position.repaired_seq,
        previous: &position.previous,
        updated_at,
        author_endpoint: &author_endpoint,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("slice-root", &payload)?;
    let record = SliceRoot {
        space_id,
        slice,
        seq: position.seq,
        root_snapshot: position.root_snapshot,
        repaired_seq: position.repaired_seq,
        previous: position.previous,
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
    access: &Revocations,
    time: &RecordTime,
) -> Result<()> {
    record.validate_shape()?;
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "SliceRoot space_id mismatch".into(),
        });
    }
    time.check_record(record.updated_at)?;
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key: time.key(),
            signer_public_key: &record.signer_public_key,
            grant: record.grant.as_ref(),
            member: Some(&record.author_endpoint),
            scope: RecordScope::Shared,
            record_time: record.updated_at,
            revoked: Some((access, time)),
        },
    )?;
    let payload = canonical_cbor(&SliceRootBody {
        space_id: &record.space_id,
        slice: record.slice,
        seq: record.seq,
        root_snapshot: &record.root_snapshot,
        repaired_seq: record.repaired_seq,
        previous: &record.previous,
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
    workspace: Option<&'a WorkspaceName>,
    created_at: u64,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Sign an [`OpHeadRecord`].
pub fn sign_op_head_record(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    op_id: OpId,
    workspace: Option<WorkspaceName>,
    created_at: u64,
    grant: Option<SpaceGrant>,
) -> Result<OpHeadRecord> {
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&OpHeadRecordBody {
        space_id: &space_id,
        op_id: &op_id,
        workspace: workspace.as_ref(),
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
    access: &Revocations,
    time: &RecordTime,
) -> Result<()> {
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "OpHeadRecord space_id mismatch".into(),
        });
    }
    time.check_record(record.created_at)?;
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key: time.key(),
            signer_public_key: &record.signer_public_key,
            grant: record.grant.as_ref(),
            member: None,
            scope: RecordScope::Shared,
            record_time: record.created_at,
            revoked: Some((access, time)),
        },
    )?;
    let payload = canonical_cbor(&OpHeadRecordBody {
        space_id: &record.space_id,
        op_id: &record.op_id,
        workspace: record.workspace.as_ref(),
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

// --- ClaimRecord ---

#[derive(Serialize)]
struct ClaimRecordBody<'a> {
    space_id: &'a SpaceId,
    name: &'a ClaimName,
    workspace: Option<&'a WorkspaceName>,
    state: ClaimState,
    content_b64: &'a str,
    claimed_at: u64,
    author_endpoint: &'a IrohEndpointId,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a SpaceGrant,
}

/// Sign a [`ClaimRecord`] of the member of `grant`.
#[allow(clippy::too_many_arguments)] // One argument per field of the record.
pub fn sign_claim_record(
    signer: &HybridSigningKeyPair,
    space_id: SpaceId,
    name: ClaimName,
    workspace: Option<WorkspaceName>,
    state: ClaimState,
    content: &[u8],
    claimed_at: u64,
    grant: SpaceGrant,
) -> Result<ClaimRecord> {
    let signer_public_key = signer.public_key().clone();
    let (content_b64, author_endpoint) = (B64.encode(content), grant.member);
    let payload = canonical_cbor(&ClaimRecordBody {
        space_id: &space_id,
        name: &name,
        workspace: workspace.as_ref(),
        state,
        content_b64: &content_b64,
        claimed_at,
        author_endpoint: &author_endpoint,
        signer_public_key: &signer_public_key,
        grant: &grant,
    })?;
    let signature = signer.sign_record("claim", &payload)?;
    Ok(ClaimRecord {
        space_id,
        name,
        workspace,
        state,
        content_b64,
        claimed_at,
        author_endpoint,
        signer_public_key,
        grant,
        signature,
    })
}

/// Verify a [`ClaimRecord`]'s content, writer authority and hybrid signature.
pub fn verify_claim_record(
    record: &ClaimRecord,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    access: &Revocations,
    time: &RecordTime,
) -> Result<()> {
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "ClaimRecord space_id mismatch".into(),
        });
    }
    record.content()?;
    time.check_record(record.claimed_at)?;
    let workspace = record.workspace.as_ref();
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key: time.key(),
            signer_public_key: &record.signer_public_key,
            grant: Some(&record.grant),
            member: Some(&record.author_endpoint),
            scope: workspace.map_or(RecordScope::Shared, RecordScope::Workspace),
            record_time: record.claimed_at,
            revoked: Some((access, time)),
        },
    )?;
    let payload = canonical_cbor(&ClaimRecordBody {
        space_id: &record.space_id,
        name: &record.name,
        workspace,
        state: record.state,
        content_b64: &record.content_b64,
        claimed_at: record.claimed_at,
        author_endpoint: &record.author_endpoint,
        signer_public_key: &record.signer_public_key,
        grant: &record.grant,
    })?;
    verify_hybrid_signature(
        &record.signer_public_key,
        "claim",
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
    linked_tree: &'a Option<Blake3Digest>,
    worktree_tree: &'a Option<Blake3Digest>,
    lacks_contribution: bool,
    listed_tree: &'a Option<Blake3Digest>,
    files_part: &'a Option<Blake3Digest>,
    parts: &'a [Blake3Digest],
    is_part: bool,
    created_at: u64,
    author_endpoint: &'a IrohEndpointId,
    signer_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
}

/// Root directories of a snapshot. Two snapshots with the same ones hold the same, however their
/// listings are divided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRoots {
    /// [`SnapshotHeader::root_tree`]
    pub root_tree: Blake3Digest,
    /// [`SnapshotHeader::linked_tree`]
    pub linked_tree: Option<Blake3Digest>,
    /// [`SnapshotHeader::worktree_tree`]
    pub worktree_tree: Option<Blake3Digest>,
    /// [`SnapshotHeader::lacks_contribution`]
    #[serde(default)]
    pub lacks_contribution: bool,
}

impl SnapshotRoots {
    /// Whether there is anything beside the files of the workspace, which its next holder takes
    /// over.
    #[must_use]
    pub const fn has_linked(&self) -> bool {
        self.linked_tree.is_some() || self.worktree_tree.is_some()
    }
}

impl From<&SnapshotHeader> for SnapshotRoots {
    fn from(header: &SnapshotHeader) -> Self {
        Self {
            root_tree: header.root_tree,
            linked_tree: header.linked_tree,
            worktree_tree: header.worktree_tree,
            lacks_contribution: header.lacks_contribution,
        }
    }
}

impl From<Blake3Digest> for SnapshotRoots {
    fn from(root_tree: Blake3Digest) -> Self {
        Self {
            root_tree,
            linked_tree: None,
            worktree_tree: None,
            lacks_contribution: false,
        }
    }
}

/// Everything that a snapshot holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotContent {
    /// Its root directories.
    pub roots: SnapshotRoots,
    /// [`SnapshotHeader::listed_tree`]
    pub listed_tree: Option<Blake3Digest>,
    /// [`SnapshotHeader::files_part`]
    pub files_part: Option<Blake3Digest>,
    /// [`SnapshotHeader::parts`]
    pub parts: Vec<Blake3Digest>,
    /// [`SnapshotHeader::is_part`]
    pub is_part: bool,
}

impl<T: Into<SnapshotRoots>> From<T> for SnapshotContent {
    fn from(roots: T) -> Self {
        Self {
            roots: roots.into(),
            listed_tree: None,
            files_part: None,
            parts: Vec::new(),
            is_part: false,
        }
    }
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
    content: impl Into<SnapshotContent>,
    created_at: u64,
    author_endpoint: IrohEndpointId,
    grant: Option<SpaceGrant>,
) -> Result<SnapshotHeader> {
    let content = content.into();
    let roots = content.roots;
    let signer_public_key = signer.public_key().clone();
    let payload = canonical_cbor(&SnapshotHeaderBody {
        space_id: &space_id,
        slice,
        workspace: &workspace,
        epoch,
        seq,
        parent_snapshot: &parent_snapshot,
        root_tree: &roots.root_tree,
        linked_tree: &roots.linked_tree,
        worktree_tree: &roots.worktree_tree,
        lacks_contribution: roots.lacks_contribution,
        listed_tree: &content.listed_tree,
        files_part: &content.files_part,
        parts: &content.parts,
        is_part: content.is_part,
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
        root_tree: roots.root_tree,
        linked_tree: roots.linked_tree,
        worktree_tree: roots.worktree_tree,
        lacks_contribution: roots.lacks_contribution,
        listed_tree: content.listed_tree,
        files_part: content.files_part,
        parts: content.parts,
        is_part: content.is_part,
        created_at,
        author_endpoint,
        signer_public_key,
        grant,
        signature,
    };
    hdr.validate_shape()?;
    Ok(hdr)
}

/// Verify the [`SnapshotHeader`] of the snapshot that `named` was taken from an accepted
/// record for: signature, a grant that was live at `created_at`, and the same Space, slice and
/// workspace as the naming record, with an epoch that does not exceed the record's.
///
/// The object's own storage time is not considered: authority comes from the naming record. A
/// snapshot that only a mark names, or that was found by itself, has no such record. It needs
/// `without_record`: what has been revoked, and the store's time for the object.
pub fn verify_snapshot_header(
    hdr: &SnapshotHeader,
    named: &NamedSnapshot,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    without_record: Option<(&Revocations, &RecordTime)>,
) -> Result<()> {
    named.check_header(hdr)?;
    let key = s3_keys::snapshot(named.digest());
    if !named.has_record() && without_record.is_none() {
        return Err(SpaceError::Validation {
            reason: format!("no accepted record names '{key}', so its storage time is needed"),
        });
    }
    verify_header_authority(
        hdr,
        &key,
        expected_space_id,
        root_public_key,
        without_record,
    )
}

fn verify_header_authority(
    hdr: &SnapshotHeader,
    key: &str,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    revoked: Option<(&Revocations, &RecordTime)>,
) -> Result<()> {
    hdr.validate_shape()?;
    if hdr.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "SnapshotHeader space_id mismatch".into(),
        });
    }
    let scope = hdr
        .workspace
        .as_ref()
        .map_or(RecordScope::Shared, RecordScope::Workspace);
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key,
            signer_public_key: &hdr.signer_public_key,
            grant: hdr.grant.as_ref(),
            member: Some(&hdr.author_endpoint),
            scope,
            record_time: hdr.created_at,
            revoked,
        },
    )?;
    let payload = canonical_cbor(&SnapshotHeaderBody {
        space_id: &hdr.space_id,
        slice: hdr.slice,
        workspace: &hdr.workspace,
        epoch: hdr.epoch,
        seq: hdr.seq,
        parent_snapshot: &hdr.parent_snapshot,
        root_tree: &hdr.root_tree,
        linked_tree: &hdr.linked_tree,
        worktree_tree: &hdr.worktree_tree,
        lacks_contribution: hdr.lacks_contribution,
        listed_tree: &hdr.listed_tree,
        files_part: &hdr.files_part,
        parts: &hdr.parts,
        is_part: hdr.is_part,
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
///
/// The certificate may have expired since: `verify_commit_attestation` checks that the
/// attestation lies within its validity.
pub fn verify_commit_signing_cert(
    cert: &CommitSigningCert,
    expected_space_id: &SpaceId,
    root_public_key: &HybridSigningPublicKey,
    access: &Revocations,
    time: &RecordTime,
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
    let exceeds = |g: &SpaceGrant| cert.issued_at < g.issued_at || cert.expires_at > g.expires_at;
    if cert.grant.as_ref().is_some_and(exceeds) {
        return Err(SpaceError::Unauthorized {
            reason: "CommitSigningCert validity window exceeds SpaceGrant bounds".into(),
        });
    }
    time.check_record(cert.issued_at)?;
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key: time.key(),
            signer_public_key: &cert.signer_public_key,
            grant: cert.grant.as_ref(),
            member: Some(&cert.holder),
            scope: RecordScope::Workspace(&cert.workspace),
            record_time: cert.issued_at,
            revoked: Some((access, time)),
        },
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

/// Verify a [`CommitAttestation`] under its bound [`CommitSigningCert::commit_public_key`],
/// made while the certificate was valid and judged at its own storage time.
pub fn verify_commit_attestation(
    att: &CommitAttestation,
    cert: &CommitSigningCert,
    access: &Revocations,
    time: &RecordTime,
) -> Result<()> {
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
    time.check_attestation(att.created_at, cert.issued_at, cert.expires_at)?;
    let ended_at = cert.grant.as_ref().and_then(|g| access.ended_at(g));
    time.check_revocation(att.created_at, ended_at)?;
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
    access: &Revocations,
    time: &RecordTime,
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
    time.check_record(lock.acquired_at)?;
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key: time.key(),
            signer_public_key: &lock.signer_public_key,
            grant: lock.grant.as_ref(),
            member: Some(&lock.holder),
            scope: RecordScope::Workspace(&lock.workspace),
            record_time: lock.acquired_at,
            revoked: Some((access, time)),
        },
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
    access: &Revocations,
    time: &RecordTime,
) -> Result<()> {
    record.validate_shape()?;
    if record.space_id != *expected_space_id {
        return Err(SpaceError::Unauthorized {
            reason: "QuarantineRecord space_id mismatch".into(),
        });
    }
    time.check_record(record.created_at)?;
    verify_member_authority(
        expected_space_id,
        root_public_key,
        &RecordClaim {
            key: time.key(),
            signer_public_key: &record.signer_public_key,
            grant: record.grant.as_ref(),
            member: Some(&record.holder),
            scope: RecordScope::Workspace(&record.workspace),
            record_time: record.created_at,
            revoked: Some((access, time)),
        },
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
