//! End-to-end unit & integration suite for `space-core`.

#![allow(clippy::unwrap_used, clippy::panic)]

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    authority::{seal_record, AcceptedLease, NamedSnapshot, RecordAuthority, LEASE_AAD},
    crypto::{
        format_allowed_signers, open_credentials, open_envelope, open_local_blob, random_bytes,
        s3_keys, seal_credentials, seal_envelope, seal_local_blob, sign_commit_signing_cert,
        sign_commit_sshsig_and_attest, sign_op_head_record, sign_peer_presence, sign_slice_root,
        sign_snapshot_header, sign_space_grant, sign_space_manifest, sign_workspace_lease,
        verify_commit_chain, verify_op_head_record, verify_peer_presence, verify_quarantine_record,
        verify_slice_root, verify_snapshot_header, verify_space_grant, verify_space_manifest,
        HybridSigningKeyPair, MlKem768KeyPair, SpaceDomainKeys,
    },
    fakes::{first_access, FakeClock, InMemoryLeaseMarks, InMemoryObjectStore, SimulatedGeoMesh},
    leases::{
        CurrentLease, FlushOutcome, FlushStart, GitRefLockManager, HeldLease, WorkspaceLeaseManager,
    },
    limits::{FILE_BYTES_MAX, GIT_LOCK_TTL_SECONDS, IPC_VERSION_V1, SPACE_FORMAT},
    lost_files::SnapshotTree,
    merkle::{build_file_entry, decode_snapshot, encode_snapshot, hash_directory, SnapshotBundle},
    model::{
        AuthorIdentity, Blake3Digest, CommitVcs, ControlFrame, GrantRole, IrohEndpointId, KeyId,
        KeyStoreKind, LeaseMark, LeaseMode, OpId, SealedEnvelope, SliceKind, SpaceConfig,
        SpaceGrant, SpaceIpcRequest, SpaceIpcResponse, SpaceName, VcsMode, WorkspaceLeaseState,
        WorkspaceName,
    },
    packlet::{decode_chunk_frame, decode_header, parse_prefix, PackletBuilder},
    ports::{Clock, ObjectStore, PutCondition, StoredRecord},
    record_time::RecordTime,
    shared::RootPosition,
    slices::DEFAULT_SPACEIGNORE_PATTERNS,
    snapshot_parts::seal_snapshot,
    SpaceError,
};
use std::{collections::BTreeMap, sync::Arc};

/// Time of a record that the store received at `stored_at_unix`.
fn stored_at(stored_at_unix: u64) -> RecordTime {
    let record = StoredRecord {
        bytes: Vec::new(),
        etag: "\"etag\"".into(),
        stored_at_unix,
    };
    RecordTime::stored("record", &record, &[])
}

#[test]
fn identifier_and_config_bounds() {
    assert!(SpaceName::new("").is_err());
    assert!(SpaceName::new("a").is_ok());
    assert!(SpaceName::new("a".repeat(63)).is_ok());
    assert!(SpaceName::new("a".repeat(64)).is_err());
    assert!(SpaceName::new("-bad").is_err());
    assert!(SpaceName::new("Bad").is_err());
    assert!(SpaceName::new("has_underscore").is_err());

    assert!(WorkspaceName::new("agent_1-eu").is_ok());
    assert!(WorkspaceName::new("a".repeat(63)).is_ok());
    assert!(WorkspaceName::new("a".repeat(64)).is_err());
    for reserved in ["repo", "artifacts", "shared"] {
        assert!(WorkspaceName::new(reserved).is_err());
    }

    assert!(Blake3Digest::from_hex(&"a".repeat(64)).is_ok());
    assert!(Blake3Digest::from_hex(&"A".repeat(64)).is_err());
    assert!(Blake3Digest::from_hex(&"a".repeat(63)).is_err());

    let signer = HybridSigningKeyPair::generate().unwrap();
    let mut cfg = SpaceConfig {
        space_name: SpaceName::new("proj-alpha").unwrap(),
        space_id: signer.space_id(),
        bucket: "my-bucket".into(),
        prefix: "spaces/alpha".into(),
        endpoint_url: None,
        region: Some("eu-west-1".into()),
        key_store: KeyStoreKind::Op,
        key_selector: None,
        cache_max_gib: 20,
        commit_signing: true,
        credential_sources: BTreeMap::new(),
        author_template: Some(AuthorIdentity::new("Kleya Agent", "agent@example.com").unwrap()),
        hydration: None,
        host_files: None,
    };
    assert!(cfg.validate().is_err(), "op requires key_selector");
    cfg.key_selector = Some("acct/vault/item".into());
    assert!(cfg.validate().is_ok());
    cfg.cache_max_gib = 0;
    assert!(cfg.validate().is_err());

    cfg.cache_max_gib = 20;
    for (bucket, accepted) in [
        ("team--x-s3-data", true),
        ("--x-s3-", true),
        ("team--usw2-az1--x-s3", false),
        ("team--usw2-az1--xa-s3", false),
        ("", false),
    ] {
        cfg.bucket = bucket.into();
        assert_eq!(cfg.validate().is_ok(), accepted, "{bucket}");
    }
}

#[test]
fn hybrid_pqc_manifest_and_key_envelope_tamper_resistance() {
    let root = HybridSigningKeyPair::generate().unwrap();
    let master_key: [u8; 32] = random_bytes().unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&master_key, KeyId::FIRST);

    // KeyEnvelope fits comfortably below Windows Credential Manager 2560-byte limit (< 400 bytes).
    let env = root.to_key_envelope(&master_key);
    let env_json = serde_json::to_vec(&env).unwrap();
    assert!(
        env_json.len() < 400,
        "KeyEnvelope JSON too large: {} bytes",
        env_json.len()
    );
    let decoded_env = HybridSigningKeyPair::from_key_envelope(&env).unwrap();
    assert_eq!(decoded_env.signer.space_id(), root.space_id());
    assert_eq!(decoded_env.signer.public_key(), root.public_key());
    assert_eq!(*decoded_env.master_key, master_key);
    // The salt of a local store belongs to that store.
    assert!(!String::from_utf8_lossy(&env_json).contains("salt"));

    // SpaceManifest sign + verify + tamper on BOTH halves individually.
    let space_name = SpaceName::new("kleya-demo").unwrap();
    let mut manifest = sign_space_manifest(
        &root,
        &keys,
        space_name,
        VcsMode::Both,
        1_760_000_000,
        DEFAULT_SPACEIGNORE_PATTERNS
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    )
    .unwrap();
    verify_space_manifest(&manifest, &root.space_id(), &keys).unwrap();

    // Tamper ML-DSA-65 half only -> must reject.
    let mut bad_pq = manifest.clone();
    let mut pq_raw = B64.decode(&bad_pq.signature.mldsa65_sig_b64).unwrap();
    pq_raw[10] ^= 0x80;
    bad_pq.signature.mldsa65_sig_b64 = B64.encode(&pq_raw);
    assert!(verify_space_manifest(&bad_pq, &root.space_id(), &keys).is_err());

    // Tamper Ed25519 half only -> must reject.
    let mut bad_ed = manifest.clone();
    let mut ed_raw = B64.decode(&bad_ed.signature.ed25519_sig_b64).unwrap();
    ed_raw[0] ^= 0x01;
    bad_ed.signature.ed25519_sig_b64 = B64.encode(&ed_raw);
    assert!(verify_space_manifest(&bad_ed, &root.space_id(), &keys).is_err());

    // Tamper key_check_b64 -> must reject.
    manifest.key_check_b64 = B64.encode(b"wrong-tag");
    assert!(verify_space_manifest(&manifest, &root.space_id(), &keys).is_err());
}

#[test]
#[allow(clippy::too_many_lines)]
fn grants_credentials_kem_and_ipc_roundtrip() {
    let root = HybridSigningKeyPair::generate().unwrap();
    let master_key: [u8; 32] = random_bytes().unwrap();
    let local_salt: [u8; 32] = random_bytes().unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&master_key, KeyId::FIRST);
    let access = first_access(&keys);
    let space_name = SpaceName::new("kleya-demo").unwrap();

    // SpaceGrant: writer scoped to `ws-a` vs reader grant.
    let member_signer = HybridSigningKeyPair::generate().unwrap();
    let member_endpoint = IrohEndpointId::from_bytes([0x11; 32]);
    let ws_a = WorkspaceName::new("ws-a").unwrap();

    let writer_grant = sign_space_grant(
        &root,
        &access,
        member_endpoint,
        member_signer.public_key().clone(),
        GrantRole::Writer,
        vec![ws_a.clone()],
        1_000,
        2_000,
    )
    .unwrap();
    let (id, root_pk, revoked) = (root.space_id(), root.public_key(), access.revocations());
    verify_space_grant(&writer_grant, &id, root_pk, revoked, 1_500).unwrap();
    assert!(matches!(
        verify_space_grant(&writer_grant, &id, root_pk, revoked, 2_000),
        Err(SpaceError::GrantExpired { .. })
    ));

    let presence = sign_peer_presence(
        &member_signer,
        root.space_id(),
        member_endpoint,
        Some(writer_grant.clone()),
        Some("https://relay.example.com".into()),
        vec!["127.0.0.1:12345".into()],
        vec![ws_a.clone()],
        keys.key_id,
        MlKem768KeyPair::generate().unwrap().encapsulation_key_b64(),
        None,
        1_500,
    )
    .unwrap();
    verify_peer_presence(
        &presence,
        &root.space_id(),
        root.public_key(),
        access.revocations(),
        &stored_at(1_500),
    )
    .unwrap();

    let op_id = OpId::new("a".repeat(64)).unwrap();
    let member_key = member_signer.public_key().clone();
    let writer = GrantRole::Writer;
    let full_grant = sign_space_grant(
        &root,
        &access,
        member_endpoint,
        member_key,
        writer,
        vec![],
        1_000,
        2_000,
    )
    .unwrap();
    let ok_op = sign_op_head_record(
        &member_signer,
        root.space_id(),
        op_id.clone(),
        None,
        1_500,
        Some(full_grant),
    )
    .unwrap();
    verify_op_head_record(
        &ok_op,
        &root.space_id(),
        root.public_key(),
        access.revocations(),
        &stored_at(1_500),
    )
    .unwrap();

    let forbidden_op = sign_op_head_record(
        &member_signer,
        root.space_id(),
        op_id,
        Some(ws_a.clone()),
        1_500,
        Some(writer_grant.clone()),
    )
    .unwrap();
    assert!(matches!(
        verify_op_head_record(
            &forbidden_op,
            &root.space_id(),
            root.public_key(),
            access.revocations(),
            &stored_at(1_500)
        ),
        Err(SpaceError::Unauthorized { .. })
    ));

    let reader_grant = sign_space_grant(
        &root,
        &access,
        member_endpoint,
        member_signer.public_key().clone(),
        GrantRole::Reader,
        vec![],
        1_000,
        2_000,
    )
    .unwrap();
    let bad_root = sign_slice_root(
        &member_signer,
        root.space_id(),
        SliceKind::Coord,
        RootPosition::new(1, Blake3Digest::hash(b"snap")),
        1_500,
        member_endpoint,
        Some(reader_grant),
    )
    .unwrap();
    assert!(matches!(
        verify_slice_root(
            &bad_root,
            &root.space_id(),
            root.public_key(),
            access.revocations(),
            &stored_at(1_500)
        ),
        Err(SpaceError::Unauthorized { .. })
    ));

    let kem = MlKem768KeyPair::generate().unwrap();
    let subkey_json = serde_json::to_vec(&keys).unwrap();
    let bundle =
        MlKem768KeyPair::encapsulate_for(&kem.encapsulation_key_b64(), b"attach", &subkey_json)
            .unwrap();
    let unwrapped = kem
        .decapsulate_bundle(
            &bundle.mlkem768_ciphertext_b64,
            &bundle.sealed_subkeys_b64,
            b"attach",
        )
        .unwrap();
    assert_eq!(unwrapped.as_slice(), subkey_json.as_slice());

    let sealed_creds = seal_credentials(
        &keys,
        &root,
        root.space_id(),
        1,
        2_000,
        br#"{"GH_TOKEN":"ghs_example"}"#,
    )
    .unwrap();
    let opened_creds = open_credentials(&keys, root.public_key(), &sealed_creds, 1_500).unwrap();
    assert_eq!(opened_creds.as_slice(), br#"{"GH_TOKEN":"ghs_example"}"#);
    assert!(matches!(
        open_credentials(&keys, root.public_key(), &sealed_creds, 2_000),
        Err(SpaceError::GrantExpired { .. })
    ));

    let k_local = keys.derive_local_key(&local_salt);
    let local_sealed = seal_local_blob(&k_local, b"extent:0", b"secret extent bytes").unwrap();
    assert_eq!(
        open_local_blob(&k_local, b"extent:0", &local_sealed).unwrap(),
        b"secret extent bytes"
    );
    assert!(open_local_blob(&k_local, b"extent:1", &local_sealed).is_err());

    let ipc_req = SpaceIpcRequest::AttachGrant {
        ipc_version: IPC_VERSION_V1,
        config: Box::new(SpaceConfig {
            space_name,
            space_id: root.space_id(),
            bucket: "bkt".into(),
            prefix: String::new(),
            endpoint_url: None,
            region: None,
            key_store: KeyStoreKind::File,
            key_selector: None,
            cache_max_gib: 20,
            commit_signing: true,
            credential_sources: BTreeMap::new(),
            author_template: None,
            hydration: None,
            host_files: None,
        }),
        grant: Box::new(writer_grant),
        mlkem768_ciphertext_b64: bundle.mlkem768_ciphertext_b64,
        sealed_subkeys_b64: bundle.sealed_subkeys_b64,
        mountpoint: Some("/tmp/mnt".into()),
        headless: false,
        copy: false,
        workspace: Some(ws_a),
        lease_mode: Some(LeaseMode::Optimistic),
    };
    ipc_req.validate().unwrap();
    let req_roundtrip: SpaceIpcRequest =
        serde_json::from_slice(&serde_json::to_vec(&ipc_req).unwrap()).unwrap();
    assert_eq!(req_roundtrip, ipc_req);

    let ipc_resp = SpaceIpcResponse::EnrollInfo {
        endpoint_id: member_endpoint,
        member_public_key: member_signer.public_key().clone(),
        mlkem768_encaps_key_b64: kem.encapsulation_key_b64(),
        mount_support: None,
        format: Some(SPACE_FORMAT),
    };
    ipc_resp.validate().unwrap();
    let resp_roundtrip: SpaceIpcResponse =
        serde_json::from_slice(&serde_json::to_vec(&ipc_resp).unwrap()).unwrap();
    assert_eq!(resp_roundtrip, ipc_resp);
    // A daemon from before format 2 names none, and no other names the first one.
    let mut json = serde_json::to_value(&ipc_resp).unwrap();
    for (format, is_valid) in [(0, false), (1, false), (2, true), (u32::MAX, true)] {
        json["format"] = format.into();
        let read: SpaceIpcResponse = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(read.validate().is_ok(), is_valid, "{format}");
    }
    json.as_object_mut().unwrap().remove("format");
    let read: SpaceIpcResponse = serde_json::from_value(json.clone()).unwrap();
    assert!(matches!(
        read,
        SpaceIpcResponse::EnrollInfo { format: None, .. }
    ));
    assert_eq!(serde_json::to_value(&read).unwrap(), json);
}

#[test]
fn unattended_commit_signing_and_allowed_signers_chain() {
    let access = first_access(&SpaceDomainKeys::derive_from_master(
        &[0x22; 32],
        KeyId::FIRST,
    ));
    let root = HybridSigningKeyPair::generate().unwrap();
    let member = HybridSigningKeyPair::generate().unwrap();
    let commit_subkey = HybridSigningKeyPair::generate().unwrap();
    let holder = IrohEndpointId::from_bytes([0x22; 32]);
    let ws = WorkspaceName::new("agent-eu").unwrap();
    let author = AuthorIdentity::new("Kleya (agent-eu)", "alice+agent-eu@example.com").unwrap();

    let grant = sign_space_grant(
        &root,
        &access,
        holder,
        member.public_key().clone(),
        GrantRole::Writer,
        vec![ws.clone()],
        1_700_000_000,
        1_700_086_400,
    )
    .unwrap();
    let cert = sign_commit_signing_cert(
        &member,
        root.space_id(),
        ws,
        2,
        holder,
        author,
        commit_subkey.public_key().clone(),
        1_700_000_100,
        1_700_086_400,
        Some(grant),
    )
    .unwrap();

    let allowed =
        format_allowed_signers(std::slice::from_ref(&cert), access.revocations()).unwrap();
    assert!(allowed.contains("alice+agent-eu@example.com namespaces=\"git\""));
    assert!(allowed.contains("ssh-ed25519 "));

    let unsigned_commit = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor Kleya <alice+agent-eu@example.com> 1700000200 +0000\n\nAdd feature\n";
    let signed = sign_commit_sshsig_and_attest(
        &commit_subkey,
        &cert,
        CommitVcs::Git,
        unsigned_commit,
        None,
        1_700_000_200,
    )
    .unwrap();
    assert!(signed.sshsig_pem.contains("BEGIN SSH SIGNATURE"));

    // Full 3-step verification passes.
    verify_commit_chain(
        &root.space_id(),
        root.public_key(),
        access.revocations(),
        (&cert, &stored_at(1_700_000_100)),
        (&signed.attestation, &stored_at(1_700_000_200)),
        unsigned_commit,
        &signed.sshsig_pem,
    )
    .unwrap();

    // Mutated commit payload fails verification.
    assert!(verify_commit_chain(
        &root.space_id(),
        root.public_key(),
        access.revocations(),
        (&cert, &stored_at(1_700_000_100)),
        (&signed.attestation, &stored_at(1_700_000_200)),
        b"tampered commit payload",
        &signed.sshsig_pem,
    )
    .is_err());
}

/// Leave `held` behind the stored lease by an update and a release whose results were lost.
async fn own_lease_writes_do_not_fence(
    mgr: &WorkspaceLeaseManager<'_>,
    (store, keys): (&InMemoryObjectStore, &SpaceDomainKeys),
    held: &AcceptedLease,
    (signer, grant): (&HybridSigningKeyPair, &Option<SpaceGrant>),
    (other_signer, other_grant): (&HybridSigningKeyPair, &Option<SpaceGrant>),
) {
    let ws = &held.lease().workspace;
    let start = FlushStart::sample(store, &first_access(keys).known(None), ws)
        .await
        .unwrap();
    let snap = |n: u8| Blake3Digest::from_bytes([n; 32]);
    let flush = |from: &HeldLease, n: u8| {
        let (from, grant, start) = (from.clone(), grant.clone(), start.clone());
        async move { mgr.flush(signer, grant, &from, snap(n), &start).await }
    };
    let held = &HeldLease::new(held.clone());
    let FlushOutcome::Flushed { lease: first } = flush(held, 1).await.unwrap() else {
        panic!("expected a flush");
    };
    let FlushOutcome::OwnUpdate { lease } = flush(held, 2).await.unwrap() else {
        panic!("expected the daemon's own update");
    };
    assert_eq!(lease, first);
    // The same snapshot again is the commit whose answer was lost.
    let same = flush(held, 1).await.unwrap();
    assert!(matches!(same, FlushOutcome::Flushed { lease } if lease == first));

    let endpoint = first.lease().holder.unwrap();
    let released = mgr
        .release(signer, grant.clone(), ws, endpoint, snap(1))
        .await
        .unwrap();
    let mut first = HeldLease::new(*first);
    let found = mgr.current(&first).await.unwrap();
    assert_eq!(found, CurrentLease::Own(released.clone()));
    let FlushOutcome::OwnRelease { lease } = flush(&first, 3).await.unwrap() else {
        panic!("expected the daemon's own release");
    };
    assert_eq!(*lease, released);
    let again = mgr
        .reattach(signer, grant.clone(), &lease, endpoint)
        .await
        .unwrap();
    assert_eq!(again.lease().epoch, first.lease().epoch + 2);
    assert_eq!(again.lease().holder, Some(endpoint));
    // A lease that this host has not noted beforehand is not known to be its own.
    let taken = CurrentLease::Taken(again.clone());
    assert_eq!(mgr.current(&first).await.unwrap(), taken);
    first.note(again.lease().epoch, signer.public_key());
    let FlushOutcome::OwnUpdate { lease: taken_back } = flush(&first, 3).await.unwrap() else {
        panic!("expected the lease that took the workspace back");
    };
    assert_eq!(*taken_back, again);
    assert_eq!(mgr.check_held(&first).await.unwrap(), again);
    let found = mgr.current(&first).await.unwrap();
    assert_eq!(found, CurrentLease::Own(again.clone()));
    let late = LateWriter {
        released: *lease,
        held: HeldLease::new(again),
    };
    writes_by_others_do_fence(
        mgr,
        (store, keys),
        late,
        (signer, grant),
        (other_signer, other_grant),
    )
    .await;
}

/// Leases that one daemon wrote one after another, the last of which it holds.
struct LateWriter {
    released: AcceptedLease,
    held: HeldLease,
}

async fn writes_by_others_do_fence(
    mgr: &WorkspaceLeaseManager<'_>,
    (store, keys): (&InMemoryObjectStore, &SpaceDomainKeys),
    late: LateWriter,
    (signer, grant): (&HybridSigningKeyPair, &Option<SpaceGrant>),
    (other_signer, other_grant): (&HybridSigningKeyPair, &Option<SpaceGrant>),
) {
    let again = &late.held;
    let ws = &again.lease().workspace;
    let start = FlushStart::sample(store, &first_access(keys).known(None), ws)
        .await
        .unwrap();
    let snap = |n: u8| Blake3Digest::from_bytes([n; 32]);
    let flush = |n: u8| mgr.flush(signer, grant.clone(), again, snap(n), &start);

    // The same epoch under another key is a conflict, not a fence.
    let theirs = IrohEndpointId::from_bytes([0xAA; 32]);
    let key = s3_keys::workspace_lease(keys, ws);
    let mine = store.get(&key).await.unwrap().unwrap().bytes;
    let rival = sign_workspace_lease(
        other_signer,
        again.lease().space_id,
        ws.clone(),
        Some(theirs),
        Some(other_signer.public_key().clone()),
        again.lease().epoch,
        again.lease().mode,
        again.lease().vcs,
        snap(6),
        again.lease().updated_at + 1,
        other_grant.clone(),
    )
    .unwrap();
    let rival = seal_record(keys, LEASE_AAD, &rival).unwrap();
    let any = PutCondition::Unconditional;
    store.put(&key, rival, any.clone()).await.unwrap();
    let conflict = mgr.current(again).await;
    assert!(matches!(conflict, Err(SpaceError::Conflict { .. })));
    let conflict = flush(7).await;
    assert!(matches!(conflict, Err(SpaceError::Conflict { .. })));
    store.put(&key, mine, any).await.unwrap();
    let CurrentLease::Own(own) = mgr.current(again).await.unwrap() else {
        panic!("expected the own lease, which has another ETag now");
    };
    assert_eq!(own.lease(), again.lease());

    // Another member releases the workspace after a takeover: no holder, but a fence.
    let (mode, grant_of) = (LeaseMode::Optimistic, || other_grant.clone());
    let attached = mgr.attach(other_signer, grant_of(), ws, theirs, mode, true);
    attached.await.unwrap();
    let released = mgr.release(other_signer, grant_of(), ws, theirs, snap(4));
    released.await.unwrap();
    let ours = again.lease().holder.unwrap();
    let reattached = mgr
        .reattach(signer, grant.clone(), &late.released, ours)
        .await;
    assert!(matches!(
        reattached,
        Err(SpaceError::PreconditionFailed { .. })
    ));
    let before = store.list("").await.unwrap();
    let FlushOutcome::Taken { winning_lease } = flush(5).await.unwrap() else {
        panic!("expected a takeover");
    };
    assert_eq!(store.list("").await.unwrap(), before);
    assert!(winning_lease.lease().holder.is_none());
    let taken = CurrentLease::Taken(*winning_lease);
    assert_eq!(mgr.current(again).await.unwrap(), taken);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn multi_geo_split_brain_fencing_quarantine_packlets_and_git_locks() {
    let root = HybridSigningKeyPair::generate().unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&[0x33; 32], KeyId::FIRST);
    let access = first_access(&keys);
    let clock = Arc::new(FakeClock::new(1_760_000_000));
    let store = InMemoryObjectStore::new(Arc::clone(&clock) as Arc<dyn Clock>);
    let marks = InMemoryLeaseMarks::new();
    let space_name = SpaceName::new("kleya-demo").unwrap();
    let known = access.known(None);
    let authority = RecordAuthority {
        space_id: root.space_id(),
        space_name: &space_name,
        root_public_key: root.public_key(),
        keys: &keys,
        store_copies: &[],
        access: &known,
    };

    let node_eu = IrohEndpointId::from_bytes([0xAA; 32]);
    let node_us = IrohEndpointId::from_bytes([0xBB; 32]);
    let kp_eu = HybridSigningKeyPair::generate().unwrap();
    let kp_us = HybridSigningKeyPair::generate().unwrap();
    let ws = WorkspaceName::new("feature-x").unwrap();

    let grant_eu = sign_space_grant(
        &root,
        &access,
        node_eu,
        kp_eu.public_key().clone(),
        GrantRole::Writer,
        vec![ws.clone()],
        clock.now_unix(),
        clock.now_unix() + 86_400,
    )
    .unwrap();
    let grant_us = sign_space_grant(
        &root,
        &access,
        node_us,
        kp_us.public_key().clone(),
        GrantRole::Writer,
        vec![ws.clone()],
        clock.now_unix(),
        clock.now_unix() + 86_400,
    )
    .unwrap();

    let mut mesh = SimulatedGeoMesh::new();
    mesh.add_node(node_eu, "eu-west-1");
    mesh.add_node(node_us, "us-east-1");

    // 1. Create workspace at epoch=1 and upload a real .snap + .spack packlet.
    let file_bytes = b"multi-geo packlet chunk data ".repeat(4_000); // > 64 KiB
    let indexed = build_file_entry("big.dat", 0o644, 1, &file_bytes).unwrap();
    let mut pb = PackletBuilder::new();
    for (digest, bytes) in &indexed.chunks {
        pb.push_chunk(*digest, bytes.clone()).unwrap();
    }
    let packlet = pb.finish(&keys).unwrap();
    let packlet_key = s3_keys::packlet(&packlet.packlet_blake3);
    store
        .put(
            &packlet_key,
            packlet.bytes.clone(),
            PutCondition::IfNoneMatchStar,
        )
        .await
        .unwrap();

    // Verify single-chunk Range hydration via ObjectStore::get_range.
    let prefix = store.get_range(&packlet_key, 0, 55).await.unwrap().unwrap();
    let (hdr_len, salt) = parse_prefix(&prefix).unwrap();
    let hdr_bytes = store
        .get_range(&packlet_key, 56, 56 + u64::from(hdr_len) - 1)
        .await
        .unwrap()
        .unwrap();
    let hdr = decode_header(&keys, &salt, &hdr_bytes).unwrap();
    let entry0 = &hdr.entries[0];
    let c0_bytes = store
        .get_range(
            &packlet_key,
            entry0.frame_offset,
            entry0.frame_offset + u64::from(entry0.frame_len) - 1,
        )
        .await
        .unwrap()
        .unwrap();
    let hydrated0 = decode_chunk_frame(&keys, &salt, 0, entry0, &c0_bytes).unwrap();
    assert_eq!(Blake3Digest::hash(&hydrated0), entry0.chunk);

    // Encode & decode SnapshotBundle.
    let dir_entries = vec![indexed.entry.clone()];
    let root_tree = hash_directory(&dir_entries).unwrap();
    let tree = SnapshotTree {
        roots: root_tree.into(),
        directories: BTreeMap::from([(root_tree, dir_entries)]),
        manifests: indexed.manifest.into_iter().collect(),
    };
    let sealed = seal_snapshot(&keys, &tree, |content| {
        sign_snapshot_header(
            &kp_eu,
            root.space_id(),
            SliceKind::LeasedWorkspace,
            Some(ws.clone()),
            1,
            1,
            None,
            content,
            clock.now_unix(),
            node_eu,
            Some(grant_eu.clone()),
        )
    });
    let sealed = sealed.unwrap();
    let (snap_bytes, snap_b3) = (sealed.top, sealed.digest);
    let files = sealed.parts.values().next().unwrap();
    assert_eq!(
        decode_snapshot(&keys, files).unwrap().directories,
        tree.directories
    );
    let named_by = LeaseMark {
        epoch: 1,
        updated_at: clock.now_unix(),
        root_snapshot: snap_b3,
    };
    let decoded_snap = decode_snapshot(&keys, &snap_bytes).unwrap();
    assert_eq!(decoded_snap.header.root_tree, root_tree);
    verify_snapshot_header(
        &decoded_snap.header,
        &NamedSnapshot::from_mark(&ws, &named_by),
        &root.space_id(),
        root.public_key(),
        Some((access.revocations(), &stored_at(clock.now_unix()))),
    )
    .unwrap();

    // 2. Lease lifecycle: create (epoch 1) -> EU attaches (epoch 2) -> partition -> US takeover (epoch 3).
    let lease_mgr = WorkspaceLeaseManager::new(authority, &store, &marks);
    let l1 = lease_mgr
        .create_initial(
            &root,
            None,
            &ws,
            None,
            LeaseMode::Optimistic,
            VcsMode::Both,
            snap_b3,
        )
        .await
        .unwrap();
    assert_eq!(l1.lease().epoch, 1);

    let held_by_eu = lease_mgr
        .attach(
            &kp_eu,
            Some(grant_eu.clone()),
            &ws,
            node_eu,
            LeaseMode::Optimistic,
            false,
        )
        .await
        .unwrap();
    assert_eq!(held_by_eu.lease().epoch, 2);

    // Non-takeover attach by US fails with Conflict.
    assert!(matches!(
        lease_mgr
            .attach(
                &kp_us,
                Some(grant_us.clone()),
                &ws,
                node_us,
                LeaseMode::Optimistic,
                false,
            )
            .await,
        Err(SpaceError::Conflict { .. })
    ));

    // Partition EU from US and S3; US runs explicit `--takeover` -> epoch 3.
    mesh.partition_peers(node_eu, node_us);
    mesh.isolate_from_s3(node_eu);
    assert!(!mesh.can_reach_s3(&node_eu));
    assert_eq!(
        mesh.broadcast(node_us, &ControlFrame::RevokeCredentials { generation: 1 }),
        0
    );

    let l3 = lease_mgr
        .attach(
            &kp_us,
            Some(grant_us.clone()),
            &ws,
            node_us,
            LeaseMode::Optimistic,
            true,
        )
        .await
        .unwrap();
    assert_eq!(l3.lease().epoch, 3);
    assert_eq!(l3.lease().holder, Some(node_us));

    // EU reconnects and attempts flush with stale ETag -> 412 -> QuarantineRecord published!
    mesh.heal_all();
    let orphaned_snap = Blake3Digest::hash(b"orphaned-eu-edits");
    let start = FlushStart::sample(&store, &known, &ws).await.unwrap();
    let held_by_eu = HeldLease::new(held_by_eu);
    let some = Some(grant_eu.clone());
    let outcome = lease_mgr
        .flush(&kp_eu, some, &held_by_eu, orphaned_snap, &start)
        .await
        .unwrap();
    let FlushOutcome::Taken { winning_lease } = outcome else {
        panic!("expected a takeover, got {outcome:?}");
    };
    assert_eq!(winning_lease.lease().epoch, 3);
    let (fenced, some) = (held_by_eu.lease(), Some(grant_eu.clone()));
    let quarantine = lease_mgr
        .publish_quarantine(&kp_eu, some, fenced, &winning_lease, orphaned_snap, &start)
        .await
        .unwrap();
    assert_eq!(quarantine.fenced_epoch, 2);
    assert_eq!(quarantine.winning_epoch, 3);
    assert_eq!(quarantine.orphaned_snapshot, orphaned_snap);
    let stored = store.list("quarantine/").await.unwrap();
    let [stored] = stored.as_slice() else {
        panic!("expected one quarantine record, got {stored:?}");
    };
    // Quarantine S3 key must NOT leak plaintext workspace name or epoch!
    assert!(!stored.key.contains("feature-x"));
    let stored_q = store.get(&stored.key).await.unwrap().unwrap();
    let q_env: SealedEnvelope = serde_json::from_slice(&stored_q.bytes).unwrap();
    let q_dec = open_envelope(&keys, b"kleya-space-quarantine-v1", &q_env).unwrap();
    verify_quarantine_record(
        &q_dec,
        &root.space_id(),
        root.public_key(),
        access.revocations(),
        &stored_at(clock.now_unix()),
    )
    .unwrap();

    // Git ref lock contention, stale recovery after GIT_LOCK_TTL_SECONDS, and diverged replay.
    let lock_mgr = GitRefLockManager::new(authority, &store);
    let (for_eu, for_us) = (Some(grant_eu), Some(grant_us));
    let take_eu = || lock_mgr.acquire(&kp_eu, for_eu.clone(), node_eu, &ws);
    let take_us = || lock_mgr.acquire(&kp_us, for_us.clone(), node_us, &ws);
    let contended = |taken| matches!(taken, Err(SpaceError::Conflict { .. }));
    let first = take_eu().await.unwrap();
    assert!(contended(take_us().await));
    // A renewed lock blocks others past the end of its first validity.
    clock.advance(GIT_LOCK_TTL_SECONDS - 1);
    let renewed = lock_mgr
        .renew(&kp_eu, for_eu.clone(), &first)
        .await
        .unwrap();
    clock.advance(GIT_LOCK_TTL_SECONDS - 1);
    assert!(contended(take_us().await));
    // The holder that lost it can neither renew nor end the successor's lock.
    clock.advance(1);
    let by_us = take_us().await.unwrap();
    let lost = lock_mgr.renew(&kp_eu, for_eu.clone(), &renewed).await;
    assert!(contended(lost));
    let lost = lock_mgr.release(&kp_eu, for_eu.clone(), &renewed).await;
    assert!(matches!(lost, Err(SpaceError::Conflict { .. })));
    let stored = store.get(s3_keys::git_lock()).await.unwrap().unwrap();
    assert_eq!(stored.etag, by_us.etag());
    // A released lock is free after one second.
    lock_mgr
        .release(&kp_us, for_us.clone(), &by_us)
        .await
        .unwrap();
    assert!(contended(take_eu().await));
    clock.advance(1);
    let again = take_eu().await.unwrap();
    assert_eq!(again.lock().holder, node_eu);

    // What this daemon wrote itself is no fence; anyone else's higher epoch is.
    own_lease_writes_do_not_fence(
        &lease_mgr,
        (&store, &keys),
        &l3,
        (&kp_us, &for_us),
        (&kp_eu, &for_eu),
    )
    .await;

    // SealedEnvelope round-trip check.
    let env = seal_envelope(&keys, b"test-aad", &vec![1u32, 2, 3]).unwrap();
    let vals: Vec<u32> = open_envelope(&keys, b"test-aad", &env).unwrap();
    assert_eq!(vals, vec![1, 2, 3]);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn adversarial_cbor_merkle_authority_traversal_and_grant_expiry_longevity() {
    use serde::Serialize;
    use space_core::{
        crypto::{
            canonical_cbor, sign_commit_attestation, sign_workspace_lease,
            verify_commit_attestation, verify_workspace_lease,
        },
        model::{InodeEntry, InodePayload},
        slices::{route_path, SliceRoute, SpaceIgnore},
    };

    // 1. RFC 8949 §4.2 canonical CBOR map-key ordering: shorter CBOR text key `"z"` (0x61 0x7a)
    // sorts before longer key `"aa"` (0x62 0x61 0x61) regardless of struct declaration order.
    #[derive(Serialize)]
    struct OrderA {
        aa: u32,
        z: u32,
    }
    #[derive(Serialize)]
    struct OrderB {
        z: u32,
        aa: u32,
    }
    let cbor_a = canonical_cbor(&OrderA { aa: 1, z: 2 }).unwrap();
    let cbor_b = canonical_cbor(&OrderB { z: 2, aa: 1 }).unwrap();
    assert_eq!(
        cbor_a, cbor_b,
        "canonical CBOR must sort map keys per RFC 8949 §4.2"
    );

    // 2. Signature transcript rejects empty, non-ASCII, and NUL-containing record tags cleanly.
    let root = HybridSigningKeyPair::generate().unwrap();
    assert!(root.sign_record("", &cbor_a).is_err());
    assert!(root.sign_record("bad\0tag", &cbor_a).is_err());
    assert!(root.sign_record("non-ascii-é", &cbor_a).is_err());

    // 3. Merkle tree forgery inside `.snap` is caught by `decode_snapshot`.
    let keys = SpaceDomainKeys::derive_from_master(&[0x42; 32], KeyId::FIRST);
    let access = first_access(&keys);
    let legit_file = build_file_entry("legit.txt", 0o644, 1, b"honest").unwrap();
    let legit_entries = vec![legit_file.entry];
    let root_tree = hash_directory(&legit_entries).unwrap();
    let ep_a = IrohEndpointId::from_bytes([0xA1; 32]);
    let snap_hdr = sign_snapshot_header(
        &root,
        root.space_id(),
        SliceKind::Coord,
        None,
        0,
        1,
        None,
        root_tree,
        1_000,
        ep_a,
        None,
    )
    .unwrap();
    let forged_file = build_file_entry("forged.txt", 0o644, 1, b"malicious").unwrap();
    let mut forged_dirs = BTreeMap::new();
    forged_dirs.insert(root_tree, vec![forged_file.entry]);
    let forged_bundle = SnapshotBundle {
        header: snap_hdr,
        directories: forged_dirs,
        manifests: BTreeMap::new(),
    };
    assert!(
        encode_snapshot(&keys, &forged_bundle).is_err(),
        "forged directory table under signed root_tree must be rejected"
    );

    // Manually seal forged CBOR with k_obj_root and verify decode_snapshot also rejects it!
    let forged_cbor = canonical_cbor(&forged_bundle).unwrap();
    let forged_zstd = zstd::bulk::compress(&forged_cbor, 3).unwrap();
    let salt = [0x11u8; 32];
    let k_obj = keys.derive_object_key(&KeyId::FIRST, &salt).unwrap();
    let ct = space_core::crypto::seal_aead(
        &k_obj,
        &space_core::crypto::frame_nonce(0),
        b"kleya-space-snap-v1",
        &forged_zstd,
    )
    .unwrap();
    let mut raw_snap = Vec::from(salt);
    raw_snap.extend_from_slice(KeyId::FIRST.as_bytes());
    raw_snap.extend_from_slice(&ct);
    assert!(matches!(
        decode_snapshot(&keys, &raw_snap),
        Err(SpaceError::IntegrityMismatch { .. })
    ));

    // InodeEntry rejects `..` and mismatched inline payload size.
    let bad_entry = InodeEntry {
        name: "..".into(),
        mode: 0o644,
        size: 0,
        mtime_ns: 0,
        payload: InodePayload::Inline {
            data_b64: String::new(),
        },
    };
    assert!(bad_entry.validate().is_err());
    let sized = |size: u64| InodeEntry {
        name: "large.bin".into(),
        mode: 0o644,
        size,
        mtime_ns: 0,
        payload: InodePayload::Chunked {
            manifest_blake3: Blake3Digest::from_bytes([1; 32]),
        },
    };
    sized(FILE_BYTES_MAX - 1).validate().unwrap();
    sized(FILE_BYTES_MAX).validate().unwrap();
    assert!(matches!(
        sized(FILE_BYTES_MAX + 1).validate(),
        Err(SpaceError::PayloadTooLarge { .. })
    ));

    // 4. WorkspaceLease holder impersonation rejected + persisted lease recoverable after grant expiry.
    let kp_a = HybridSigningKeyPair::generate().unwrap();
    let kp_b = HybridSigningKeyPair::generate().unwrap();
    let ep_b = IrohEndpointId::from_bytes([0xB2; 32]);
    let ws = WorkspaceName::new("ws-secure").unwrap();
    let grant_a = sign_space_grant(
        &root,
        &access,
        ep_a,
        kp_a.public_key().clone(),
        GrantRole::Writer,
        vec![ws.clone()],
        1_000,
        2_000,
    )
    .unwrap();
    // Member A cannot sign a lease claiming Member B is the holder.
    let impersonated = sign_workspace_lease(
        &kp_a,
        root.space_id(),
        ws.clone(),
        Some(ep_b),
        Some(kp_a.public_key().clone()),
        2,
        LeaseMode::Optimistic,
        VcsMode::Git,
        root_tree,
        1_500,
        Some(grant_a.clone()),
    )
    .unwrap();
    assert!(matches!(
        verify_workspace_lease(
            &impersonated,
            &root.space_id(),
            root.public_key(),
            access.revocations(),
            &stored_at(1_500)
        ),
        Err(SpaceError::Unauthorized { .. })
    ));

    // Persist lease by A at t=1500, then advance past A's grant expiry (t=5000 > 2000).
    let clock = Arc::new(FakeClock::new(1_500));
    let store = InMemoryObjectStore::new(Arc::clone(&clock) as Arc<dyn Clock>);
    let marks = InMemoryLeaseMarks::new();
    let space_name = SpaceName::new("kleya-demo").unwrap();
    let known = access.known(None);
    let authority = RecordAuthority {
        space_id: root.space_id(),
        space_name: &space_name,
        root_public_key: root.public_key(),
        keys: &keys,
        store_copies: &[],
        access: &known,
    };
    let mgr = WorkspaceLeaseManager::new(authority, &store, &marks);
    mgr.create_initial(
        &kp_a,
        Some(grant_a.clone()),
        &ws,
        Some(ep_a),
        LeaseMode::Optimistic,
        VcsMode::Git,
        root_tree,
    )
    .await
    .unwrap();

    // Expired grant_a cannot act at t=5000...
    clock.set(5_000);
    assert!(matches!(
        mgr.release(&kp_a, Some(grant_a), &ws, ep_a, root_tree)
            .await,
        Err(SpaceError::GrantExpired { .. })
    ));
    // ...but fresh grant_b CAN fetch and take over the workspace at t=5000!
    let grant_b = sign_space_grant(
        &root,
        &access,
        ep_b,
        kp_b.public_key().clone(),
        GrantRole::Writer,
        vec![ws.clone()],
        4_500,
        9_000,
    )
    .unwrap();
    let taken = mgr
        .attach(
            &kp_b,
            Some(grant_b.clone()),
            &ws,
            ep_b,
            LeaseMode::Optimistic,
            true,
        )
        .await
        .unwrap();
    assert_eq!(taken.lease().epoch, 2);
    assert_eq!(taken.lease().holder, Some(ep_b));

    // 5. CommitSigningCert rejects backdated attestations & malformed commit_id.
    let commit_kp = HybridSigningKeyPair::generate().unwrap();
    let cert = sign_commit_signing_cert(
        &kp_b,
        root.space_id(),
        ws.clone(),
        2,
        ep_b,
        AuthorIdentity::new("Agent B", "b@example.com").unwrap(),
        commit_kp.public_key().clone(),
        5_000,
        8_000,
        Some(grant_b),
    )
    .unwrap();
    assert!(sign_commit_sshsig_and_attest(
        &commit_kp,
        &cert,
        CommitVcs::Git,
        b"payload",
        None,
        4_999, // before cert.issued_at!
    )
    .is_err());
    assert!(sign_commit_attestation(
        &commit_kp,
        root.space_id(),
        ws.clone(),
        2,
        cert.cert_id,
        CommitVcs::Git,
        Blake3Digest::hash(b"p"),
        Blake3Digest::hash(b"s"),
        Some("NOT_VALID_HEX".into()),
        5_500,
    )
    .is_err());
    let mut valid_att = sign_commit_attestation(
        &commit_kp,
        root.space_id(),
        ws.clone(),
        2,
        cert.cert_id,
        CommitVcs::Git,
        Blake3Digest::hash(b"p"),
        Blake3Digest::hash(b"s"),
        Some("a".repeat(40)),
        5_500,
    )
    .unwrap();
    verify_commit_attestation(&valid_att, &cert, access.revocations(), &stored_at(5_500)).unwrap();
    valid_att.commit_id = Some("Z".repeat(40));
    assert!(
        verify_commit_attestation(&valid_att, &cert, access.revocations(), &stored_at(5_500))
            .is_err()
    );

    // 6. ControlFrame validation, `..` traversal normalization, virtual dir protection, & INI config.
    let bad_cf = ControlFrame::AnnounceSnapshot {
        slice: SliceKind::LocalScratch,
        workspace: Some(ws),
        epoch: 1,
        seq: 1,
        snapshot_b3: root_tree,
        inline_small_tree: None,
    };
    assert!(bad_cf.validate().is_err());

    let ignore = SpaceIgnore::with_defaults();
    assert_eq!(
        route_path("ws/agent-1/../../repo/README.md", &ignore),
        SliceRoute::ForbiddenRepoRoot
    );
    assert_eq!(
        route_path("ws/agent-1/../agent-2/src/main.rs", &ignore),
        SliceRoute::LeasedWorkspace(WorkspaceName::new("agent-2").unwrap())
    );
    assert_eq!(
        route_path("repo/.git/kleya-space", &ignore),
        SliceRoute::VirtualReadOnly
    );
}

#[test]
fn a_look_at_checkouts_has_its_wire_form() {
    let ask = r#"{"kind":"checkouts","ipc_version":1}"#;
    let request: SpaceIpcRequest = serde_json::from_str(ask).unwrap();
    request.validate().unwrap();
    assert_eq!(serde_json::to_string(&request).unwrap(), ask);
    let later = r#"{"kind":"checkouts","ipc_version":2}"#;
    let later: SpaceIpcRequest = serde_json::from_str(later).unwrap();
    assert!(later.validate().is_err());

    let answer = serde_json::json!({
        "kind": "checkouts",
        "mountpoint": "/home/dev/space/work",
        "vcs": "both",
        "repository": "filled",
        "branch": "main",
        "workspaces": [
            { "workspace": "a", "state": "empty" },
            { "workspace": "b", "state": "own-repository" },
        ],
    });
    let read: SpaceIpcResponse = serde_json::from_value(answer.clone()).unwrap();
    assert_eq!(serde_json::to_value(&read).unwrap(), answer);
    let mut without = answer;
    without.as_object_mut().unwrap().remove("branch");
    without["repository"] = "unread".into();
    let read: SpaceIpcResponse = serde_json::from_value(without.clone()).unwrap();
    assert!(matches!(
        &read,
        SpaceIpcResponse::Checkouts { branch: None, .. }
    ));
    assert_eq!(serde_json::to_value(&read).unwrap(), without);
}

#[test]
fn a_lease_request_and_an_attach_without_a_mode_have_their_wire_forms() {
    let ask = r#"{"kind":"ws-lease","ipc_version":1,"workspace":"main"}"#;
    let request: SpaceIpcRequest = serde_json::from_str(ask).unwrap();
    request.validate().unwrap();
    assert_eq!(serde_json::to_string(&request).unwrap(), ask);
    let unknown = ask.replace("main", "main\",\"mode\":\"strict");
    assert!(serde_json::from_str::<SpaceIpcRequest>(&unknown).is_err());

    for (state, name) in [
        (WorkspaceLeaseState::Held, "held"),
        (WorkspaceLeaseState::Paused, "paused"),
        (WorkspaceLeaseState::Fenced, "fenced"),
        (WorkspaceLeaseState::Absent, "absent"),
    ] {
        let reply = serde_json::to_value(SpaceIpcResponse::WsLease { state }).unwrap();
        assert_eq!(
            reply,
            serde_json::json!({ "kind": "ws-lease", "state": name })
        );
    }

    let attach = r#"{"kind":"ws-attach","ipc_version":1,"workspace":"main"}"#;
    let request: SpaceIpcRequest = serde_json::from_str(attach).unwrap();
    assert!(matches!(
        request,
        SpaceIpcRequest::WsAttach { mode: None, .. }
    ));
}
