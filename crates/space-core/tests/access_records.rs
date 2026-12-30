//! Access records: which one a host follows, whom they end, how conflicts end, who gets keys,
//! and what the keys of each generation open.

#![allow(clippy::unwrap_used, clippy::panic)]

mod access_support;

use access_support::{first_keys, heads, next, reading, Member, MASTER};
use space_core::{
    access::{
        read_saved_access, AccessChange, AccessHeads, AccessReading, AccessState, AccessStep,
        LiveMembers, MemberFinding, NextAccess, StoredAccess, VerifiedAccess,
    },
    authority::{open_record, seal_record, RecordAuthority},
    crypto::{
        canonical_cbor, s3_keys, seal_attach_subkeys, sign_space_grant, sign_space_grant_at,
        verify_space_grant, AttachSubkeys, HybridSigningKeyPair, SpaceDomainKeys,
    },
    fakes::first_access,
    limits::{
        ACCESS_BRANCHES_MAX, ACCESS_LEASES_MAX, ACCESS_MEMBERS_MAX, ACCESS_RECORD_BYTES_MAX,
        ACCESS_REMOVED_MAX, ACCESS_REVOCATIONS_MAX, ACCESS_UNLISTED_MAX, CONTROL_FRAME_BYTES_MAX,
        HYDRATION_RULES_MAX, HYDRATION_SOURCE_CONCURRENCY_MAX, IPC_VERSION_V1, KEY_GENERATIONS_MAX,
    },
    merkle::{decode_snapshot, encode_snapshot, hash_directory, SnapshotBundle},
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse, WORKER_REQUEST_BYTES_MAX},
        AccessDetails, AccessLease, Blake3Digest, BranchKey, GrantRole, HydrationPolicy,
        HydrationReader, HydrationRule, HydrationSource, HydrationStrategy, IrohEndpointId, KeyId,
        KeyStoreKind, LeaseMark, MemberRevocation, RemovedMember, SiteLabel, SliceKind,
        SpaceAccess, SpaceConfig, SpaceGrant, SpaceIpcRequest, SpaceName, UndeliveredReason,
        WorkspaceName,
    },
    packlet::{decode_full_packlet, PackletBuilder},
    ports::PutCondition,
    SpaceError,
};
use std::collections::BTreeMap;

const T0: u64 = 1_760_000_000;
const DAY: u64 = 86_400;

fn root() -> HybridSigningKeyPair {
    HybridSigningKeyPair::generate().unwrap()
}

#[test]
fn the_root_signature_covers_the_site_of_a_grant() {
    let (root, member) = (root(), Member::new(1));
    let state = AccessHeads::join(None, None, &[], &first_keys());
    let state = state.single(&first_keys()).unwrap();
    let home = SiteLabel::new("home").unwrap();
    let sign = |site: Option<SiteLabel>| {
        let key = member.signer.public_key().clone();
        let (role, none) = (GrantRole::Writer, Vec::new());
        let (from, until) = (T0, T0 + DAY);
        sign_space_grant_at(
            site,
            &root,
            &state,
            member.endpoint,
            key,
            role,
            none,
            from,
            until,
        )
        .unwrap()
    };
    let check = |grant: &SpaceGrant| {
        let (id, key) = (root.space_id(), root.public_key());
        verify_space_grant(grant, &id, key, state.revocations(), T0)
    };
    let labelled = sign(Some(home.clone()));
    check(&labelled).unwrap();
    let work = Some(SiteLabel::new("work").unwrap());
    for changed in [None, work] {
        let forged = SpaceGrant {
            site: changed,
            ..labelled.clone()
        };
        let refused = check(&forged).unwrap_err();
        assert!(
            matches!(refused, SpaceError::SignatureInvalid { .. }),
            "{refused}"
        );
    }

    // A grant without a label does not mention one, and cannot be given one.
    let plain = sign(None);
    check(&plain).unwrap();
    // By the names of the fields: the base64 of a signature can have any four letters.
    let stored = serde_json::to_value(&plain).unwrap();
    assert!(stored.get("member").is_some() && stored.get("site").is_none());
    let encoded = canonical_cbor(&plain).unwrap();
    let signed: ciborium::Value = ciborium::from_reader(encoded.as_slice()).unwrap();
    let mut names = signed.as_map().unwrap().iter().map(|(name, _)| name);
    assert!(names.all(|name| name.as_text().is_some_and(|name| name != "site")));
    let forged = SpaceGrant {
        site: Some(home),
        ..plain
    };
    assert!(check(&forged).is_err());
}

/// A record that follows `before` and revokes `revoked` at `at`.
fn follow(
    root: &HybridSigningKeyPair,
    before: &[VerifiedAccess],
    revoked: Option<&IrohEndpointId>,
    at: u64,
) -> VerifiedAccess {
    let heads = heads(before);
    next(root, &heads, &reading(&heads, at, &[]), revoked).unwrap()
}

fn grant(root: &HybridSigningKeyPair, state: &AccessState, member: &Member) -> SpaceGrant {
    let key = member.signer.public_key().clone();
    let role = GrantRole::Writer;
    sign_space_grant(
        root,
        state,
        member.endpoint,
        key,
        role,
        vec![],
        T0,
        T0 + DAY,
    )
    .unwrap()
}

fn stored(record: &VerifiedAccess) -> StoredAccess {
    StoredAccess::Record {
        etag: "\"stored\"".into(),
        record: record.clone(),
    }
}

fn accept(copy: Option<&VerifiedAccess>, stored: &StoredAccess) -> (KeyId, AccessStep) {
    let accepted = AccessState::accept(copy, stored, None, &first_keys());
    (accepted.state.key_id(), accepted.step)
}

fn following(record: &VerifiedAccess) -> AccessState {
    heads(std::slice::from_ref(record))
        .single(&first_keys())
        .unwrap()
}

#[test]
fn a_host_keeps_to_the_newest_record_it_has_seen() {
    let root = root();
    let old = follow(&root, &[], None, T0);
    let new = follow(&root, std::slice::from_ref(&old), None, T0 + 1);
    let longest = follow(&root, std::slice::from_ref(&new), None, T0 + 2);
    let other = follow(&root, std::slice::from_ref(&old), None, T0 + 1);
    let unusable = StoredAccess::Unusable {
        etag: "\"bad\"".into(),
        reason: "damaged".into(),
    };
    let over = |etag: &str| AccessStep::PutBack(PutCondition::IfMatch(etag.into()));

    assert_eq!(
        accept(None, &stored(&new)),
        (new.key_id(), AccessStep::Save)
    );
    assert_eq!(
        accept(None, &StoredAccess::Absent),
        (KeyId::FIRST, AccessStep::Nothing)
    );
    let warned = accept(None, &unusable);
    assert_eq!(warned.0, KeyId::FIRST);
    assert!(matches!(warned.1, AccessStep::WarnUnusable { .. }));

    let copy = Some(&new);
    let kept = new.key_id();
    for (found, expected) in [
        (stored(&new), (kept, AccessStep::Nothing)),
        (stored(&longest), (longest.key_id(), AccessStep::Save)),
        (stored(&old), (kept, over("\"stored\""))),
        (unusable, (kept, over("\"bad\""))),
        (
            StoredAccess::Absent,
            (kept, AccessStep::PutBack(PutCondition::IfNoneMatchStar)),
        ),
        (StoredAccess::Unreachable, (kept, AccessStep::Nothing)),
        (stored(&other), (kept, AccessStep::HoldAside)),
    ] {
        assert_eq!(accept(copy, &found), expected);
    }
    // The number of generations does not count: this one has more of them.
    let longer = follow(&root, std::slice::from_ref(&other), None, T0 + 3);
    assert!(longer.generation() > new.generation());
    let accepted = AccessState::accept(copy, &stored(&longer), None, &first_keys());
    assert_eq!(accepted.step, AccessStep::HoldAside);
    let refusal = accepted.refusal.unwrap();
    assert!(matches!(refusal, SpaceError::AccessRecordRejected { .. }));
    assert!(refusal.to_string().contains("kleya space rotate-keys"));
}

#[test]
fn a_new_grant_must_name_a_generation_that_the_host_can_see() {
    let (root, member) = (root(), Member::new(1));
    let first = follow(&root, &[], None, T0);
    let second = follow(&root, std::slice::from_ref(&first), None, T0);
    let of_first = grant(&root, &first_access(&first_keys()), &member);
    let of_second = grant(&root, &following(&first), &member);
    let of_third = grant(&root, &following(&second), &member);
    assert_eq!(of_third.key_id, second.key_id());

    let refuse = |stored: &StoredAccess, grant: &SpaceGrant| {
        let accepted = AccessState::accept(None, stored, Some(grant), &first_keys());
        accepted.refusal
    };
    for grant in [&of_first, &of_second] {
        assert!(refuse(&stored(&first), grant).is_none());
        assert!(refuse(&stored(&second), grant).is_none());
    }
    assert!(refuse(&stored(&second), &of_third).is_none());
    for shown in [stored(&first), StoredAccess::Absent] {
        let refused = refuse(&shown, &of_third);
        assert!(matches!(
            refused,
            Some(SpaceError::AccessRecordRejected { .. })
        ));
    }
    assert!(refuse(&StoredAccess::Absent, &of_first).is_none());
}

#[test]
fn a_saved_copy_that_cannot_be_used_is_never_taken_for_none() {
    let root = root();
    let record = follow(&root, &[], None, T0);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("access.signed");
    let read = |id| read_saved_access(&path, &id, root.public_key(), "do this");
    let id = root.space_id();
    assert!(read(id).unwrap().is_none());

    let bytes = record.encode().unwrap();
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(read(id).unwrap(), Some(record.clone()));

    let cut = bytes[..bytes.len() - 1].to_vec();
    let text = String::from_utf8(bytes.clone()).unwrap();
    let changed = text.replace(&T0.to_string(), &(T0 + 1).to_string());
    let large = [
        bytes.clone(),
        vec![b' '; ACCESS_RECORD_BYTES_MAX + 1 - bytes.len()],
    ]
    .concat();
    for damaged in [cut, changed.into_bytes(), large.clone(), Vec::new()] {
        std::fs::write(&path, damaged).unwrap();
        let refused = read(id).unwrap_err();
        assert_eq!(refused.exit_code().code(), 2);
        let message = refused.to_string();
        assert!(
            message.contains("access.signed") && message.contains("do this"),
            "{message}"
        );
    }
    // Spaces after the JSON change nothing, so the limit alone decides.
    std::fs::write(&path, &large[..ACCESS_RECORD_BYTES_MAX]).unwrap();
    assert!(read(id).unwrap().is_some());

    // Whatever else is there, or cannot be looked at, is not a missing file either.
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(dir.path().join("missing"), &path).unwrap();
    assert!(matches!(read(id), Err(SpaceError::Validation { .. })));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(read(id), Err(SpaceError::Validation { .. })));
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(dir.path().join("file"), "").unwrap();
    let below = dir.path().join("file/access.signed");
    let refused = read_saved_access(&below, &id, root.public_key(), "do this");
    assert!(matches!(refused, Err(SpaceError::Validation { .. })));

    let other = HybridSigningKeyPair::generate().unwrap();
    let foreign = follow(&other, &[], None, T0).encode().unwrap();
    std::fs::write(&path, foreign).unwrap();
    assert!(matches!(read(id), Err(SpaceError::Validation { .. })));
}

#[test]
fn every_change_to_a_record_or_to_the_new_fields_of_a_grant_breaks_its_signature() {
    let (root, member) = (root(), Member::new(1));
    let first = follow(&root, &[], Some(&member.endpoint), T0);
    let record = follow(
        &root,
        std::slice::from_ref(&first),
        Some(&member.endpoint),
        T0 + 9,
    );
    let verify =
        |record: SpaceAccess| VerifiedAccess::verify(record, &root.space_id(), root.public_key());
    let good = record.record();
    assert!(verify(good.clone()).is_ok());
    let changes: [fn(&mut SpaceAccess); 5] = [
        |r| r.issued_at += 1,
        |r| r.replaces.truncate(1),
        |r| r.revocations.truncate(1),
        |r| r.revocations[0].revoked_at += 1,
        |r| r.key_id = KeyId::from_bytes([9; 16]),
    ];
    for change in changes {
        let mut other = good.clone();
        change(&mut other);
        assert!(verify(other).is_err());
    }

    let state = following(&record);
    let grant = grant(&root, &state, &member);
    assert_eq!(grant.revocations, [first.key_id(), record.key_id()]);
    let check = |grant: &SpaceGrant| {
        let revocations = state.revocations();
        verify_space_grant(grant, &root.space_id(), root.public_key(), revocations, T0)
    };
    check(&grant).unwrap();
    let changes: [fn(&mut SpaceGrant); 4] = [
        |g| g.revocations.truncate(1),
        |g| g.revocations.push(KeyId::from_bytes([9; 16])),
        |g| g.revocations[0] = KeyId::from_bytes([9; 16]),
        |g| g.key_id = KeyId::FIRST,
    ];
    for change in changes {
        let mut other = grant.clone();
        change(&mut other);
        assert!(check(&other).is_err());
    }
}

#[test]
fn the_earliest_revocation_that_a_grant_does_not_list_ends_it() {
    let (root, member, other) = (root(), Member::new(1), Member::new(2));
    let before = grant(&root, &first_access(&first_keys()), &member);
    let first = follow(&root, &[], Some(&member.endpoint), T0 + 100);
    let between = grant(&root, &following(&first), &member);
    let second = follow(
        &root,
        std::slice::from_ref(&first),
        Some(&member.endpoint),
        T0 + 200,
    );
    let after = grant(&root, &following(&second), &member);

    let ended = |record: &VerifiedAccess, grant| following(record).revocations().ended_at(grant);
    assert_eq!(ended(&first, &before), Some(T0 + 100));
    assert_eq!(ended(&first, &between), None);
    assert_eq!(ended(&second, &before), Some(T0 + 100));
    assert_eq!(ended(&second, &between), Some(T0 + 200));
    assert_eq!(ended(&second, &after), None);
    let bystander = grant(&root, &first_access(&first_keys()), &other);
    assert_eq!(ended(&second, &bystander), None);

    // What counts is the list and not the generation that the grant names.
    let rotated = follow(&root, std::slice::from_ref(&second), None, T0 + 300);
    assert_eq!(ended(&rotated, &after), None);
    assert_eq!(ended(&rotated, &before), Some(T0 + 100));
    let refused = following(&rotated).revocations().check_grant(&between);
    let expected = T0 + 200;
    assert!(
        matches!(refused, Err(SpaceError::GrantRevoked { revoked_at }) if revoked_at == expected)
    );
}

#[test]
fn members_receive_the_keys_of_every_generation_and_others_receive_none() {
    let (root, member, revoked) = (root(), Member::new(1), Member::new(2));
    let mut records = Vec::new();
    for step in 0..3 {
        let heads = heads(&records);
        let mut found = reading(&heads, T0 + step, &[&member, &revoked]);
        if step > 0 {
            found.members.truncate(1);
        }
        let ends = (step == 0).then_some(&revoked.endpoint);
        records = vec![next(&root, &heads, &found, ends).unwrap()];
    }
    let state = following(&records[0]);
    let collect = |member: &Member, signer: &HybridSigningKeyPair, kem| {
        state.collect_keys(&first_keys(), &member.endpoint, signer.public_key(), kem)
    };
    // It was away during the first two changes.
    let keys = collect(&member, &member.signer, &member.kem).unwrap();
    let expected = SpaceDomainKeys::derive_from_master(&MASTER, state.key_id());
    assert_eq!(keys.k_obj_root, expected.k_obj_root);
    assert_eq!(keys.k_wire_psk, expected.k_wire_psk);
    assert_eq!(keys.k_name, first_keys().k_name);
    assert_eq!(keys.k_local_root, first_keys().k_local_root);
    assert!(records[0].record().replaces.iter().all(|id| keys.holds(id)));

    let other = Member::new(3);
    for missing in [
        collect(&revoked, &revoked.signer, &revoked.kem),
        // The same endpoint with one new key each.
        collect(&member, &other.signer, &member.kem),
        collect(&member, &member.signer, &other.kem),
    ] {
        assert!(matches!(missing, Err(SpaceError::KeysNotDelivered { .. })));
    }
}

fn mark(epoch: u64, updated_at: u64) -> LeaseMark {
    LeaseMark {
        epoch,
        updated_at,
        root_snapshot: Blake3Digest::hash(
            &[epoch.to_be_bytes(), updated_at.to_be_bytes()].concat(),
        ),
    }
}

/// Records made from the first generation that do not know of each other. Record `n` revokes
/// member 200, keeps a mark for the shared workspace, and revokes a member of its own.
fn branches(root: &HybridSigningKeyPair, count: usize) -> Vec<VerifiedAccess> {
    let shared = IrohEndpointId::from_bytes([200; 32]);
    let marks = |n: u64| match n {
        1 => mark(7, 10),
        2 => mark(7, 11),
        n => mark(3, 1_000 + n),
    };
    let mut made = Vec::new();
    for n in 0..count as u64 {
        let own = IrohEndpointId::from_bytes([u8::try_from(n).unwrap(); 32]);
        let first = follow(root, &[], Some(&own), T0 + n);
        let heads = heads(std::slice::from_ref(&first));
        let mut found = reading(&heads, T0 + 100 + n, &[]);
        found.leases = vec![AccessLease {
            workspace: WorkspaceName::new("agent-1").unwrap(),
            mark: marks(n),
        }];
        made.push(next(root, &heads, &found, Some(&shared)).unwrap());
    }
    made
}

/// Every ID of `record` comes after all those that its own record replaces.
fn assert_in_order(record: &VerifiedAccess, known: &[VerifiedAccess]) {
    let listed = &record.record().replaces;
    assert_eq!(listed[0], KeyId::FIRST);
    let position = |id: &KeyId| listed.iter().position(|listed| listed == id).unwrap();
    for (at, id) in listed.iter().enumerate() {
        assert_eq!(position(id), at, "listed twice");
        for replaced in known.iter().filter(|r| r.key_id() == *id) {
            let older = &replaced.record().replaces;
            assert!(older.iter().all(|older| position(older) < at));
        }
    }
}

/// Sign the record that replaces `heads`, and check that nothing of theirs is lost.
fn end_conflict(root: &HybridSigningKeyPair, heads: &AccessHeads) -> VerifiedAccess {
    let mut keys = first_keys();
    for record in heads.records() {
        let of = SpaceDomainKeys::derive_from_master(&MASTER, record.key_id());
        keys.add_generations([(of.key_id, zeroize::Zeroizing::new(of.k_obj_root))].into());
    }
    let (_, leases) = heads.open_details(keys).unwrap();
    let mut found = reading(heads, T0 + 500, &[]);
    found.leases = leases;
    let end = next(root, heads, &found, None).unwrap();
    for record in heads.records() {
        assert!(end.includes(&record.key_id()));
        let kept = &end.record().revocations;
        let mut entries = record.record().revocations.iter();
        assert!(entries.all(|entry| kept.contains(entry)));
    }
    end
}

/// The only mark in the details of `record`.
fn kept_mark(record: &VerifiedAccess) -> LeaseMark {
    let keys = SpaceDomainKeys::derive_from_master(&MASTER, record.key_id());
    let (_, leases) = heads(std::slice::from_ref(record))
        .open_details(keys)
        .unwrap();
    assert_eq!(leases.len(), 1);
    leases[0].mark
}

#[test]
fn one_record_ends_a_conflict_of_up_to_eight_and_keeps_every_revocation() {
    let root = root();
    let shared = Member::new(200);
    for count in 2..=ACCESS_BRANCHES_MAX + 1 {
        let made = branches(&root, count);
        let joined = heads(&made);
        let replaced = count.min(ACCESS_BRANCHES_MAX);
        assert!(joined.in_conflict() && joined.records().len() == replaced);
        assert_eq!(joined.left_out(), count - replaced);
        let stored = &joined.records()[0];
        assert_eq!(stored, &made[0], "the stored record is always replaced");
        // Whoever one of them ends is ended, also by a record that is beyond the limit.
        assert_eq!(joined.revocations().entries().len(), 2 * count);

        let mut end = end_conflict(&root, &joined);
        assert_in_order(&end, &made);
        assert_eq!(end.record().revocations.len(), 2 * replaced);
        if count > replaced {
            // Which record is left out depends on its ID. The next command replaces it.
            let mut left = made.clone();
            left.retain(|record| !end.includes(&record.key_id()));
            assert_eq!(left.len(), count - replaced);
            left.insert(0, end);
            let rest = heads(&left);
            assert!(rest.in_conflict() && rest.left_out() == 0);
            end = end_conflict(&root, &rest);
            assert_in_order(&end, &made);
        }
        assert_eq!(end.record().revocations.len(), 2 * count);
        let newest = if count == 2 { mark(7, 10) } else { mark(7, 11) };
        assert_eq!(kept_mark(&end), newest);

        // A grant given in knowledge of all but one of the revocations is ended by that one.
        let all = grant(&root, &following(&end), &shared);
        assert_eq!(following(&end).revocations().ended_at(&all), None);
        let one = grant(&root, &following(&made[1]), &shared);
        assert_eq!(following(&end).revocations().ended_at(&one), Some(T0 + 100));
        let first = grant(&root, &following(&made[0]), &shared);
        assert_eq!(
            following(&end).revocations().ended_at(&first),
            Some(T0 + 101)
        );
    }
}

#[test]
fn records_that_another_one_replaces_are_set_aside_in_every_order() {
    let root = root();
    let made = branches(&root, 3);
    let end = follow(&root, &made[..2], None, T0 + 900);
    let keys = first_keys();
    let mut all = [&made[0], &made[1], &end];
    for turn in 0..6 {
        all.swap(turn % 3, (turn + 1) % 3);
        let held = [all[1].clone(), all[2].clone()];
        let joined = AccessHeads::join(Some(all[1]), Some(all[0]), &held, &keys);
        assert!(!joined.in_conflict() && joined.are_exactly(&[end.key_id()]));
        let put_back = joined.put_back(&stored(all[0]));
        assert_eq!(put_back.is_none(), all[0] == &end);
    }
    let joined = AccessHeads::join(Some(&made[2]), Some(&end), &made, &keys);
    assert_eq!(joined.records(), [end, made[2].clone()]);
    assert!(joined.single(&keys).is_err());
}

#[test]
fn each_generation_opens_its_own_objects_and_those_before_it() {
    let root = root();
    let first = follow(&root, &[], None, T0);
    let second = follow(&root, std::slice::from_ref(&first), None, T0);
    let other = follow(&root, std::slice::from_ref(&first), None, T0);
    let keys_of = |record: &VerifiedAccess| {
        let keys = SpaceDomainKeys::derive_from_master(&MASTER, record.key_id());
        let (keys, _) = heads(std::slice::from_ref(record))
            .open_details(keys)
            .unwrap();
        keys
    };
    let (new, conflicting) = (keys_of(&second), keys_of(&other));

    let seal = |keys: &SpaceDomainKeys| {
        let envelope = seal_record(keys, b"test", &"content").unwrap();
        let mut packlet = PackletBuilder::new();
        let chunk = b"chunk".to_vec();
        packlet
            .push_chunk(Blake3Digest::hash(&chunk), chunk)
            .unwrap();
        let packlet = packlet.finish(keys).unwrap().bytes;
        (envelope, packlet, snapshot(&root, keys))
    };
    let open = |keys: &SpaceDomainKeys, sealed: &(Vec<u8>, Vec<u8>, Vec<u8>)| {
        [
            open_record::<String>(keys, "k", b"test", &sealed.0).map(drop),
            decode_full_packlet(keys, &sealed.1).map(drop),
            decode_snapshot(keys, &sealed.2).map(drop),
        ]
    };
    let old_objects = seal(&first_keys());
    assert!(open(&new, &old_objects).iter().all(Result::is_ok));
    let new_objects = seal(&new);
    assert!(open(&new, &new_objects).iter().all(Result::is_ok));
    for keys in [first_keys(), keys_of(&first), conflicting] {
        for refused in open(&keys, &new_objects) {
            assert!(matches!(refused, Err(SpaceError::UnknownKeyId { .. })));
        }
    }
    // Another known generation in the prefix selects a key that opens nothing.
    let swap = |bytes: &[u8]| {
        let (from, to) = (second.key_id(), first.key_id());
        let at = bytes
            .windows(16)
            .position(|w| w == from.as_bytes())
            .unwrap();
        [&bytes[..at], to.as_bytes(), &bytes[at + 16..]].concat()
    };
    let envelope = String::from_utf8(new_objects.0).unwrap();
    let envelope = envelope.replace(&second.key_id().to_hex(), &first.key_id().to_hex());
    let swapped = (
        envelope.into_bytes(),
        swap(&new_objects.1),
        swap(&new_objects.2),
    );
    assert!(open(&new, &swapped).iter().all(Result::is_err));
}

fn snapshot(root: &HybridSigningKeyPair, keys: &SpaceDomainKeys) -> Vec<u8> {
    let tree = hash_directory(&[]).unwrap();
    let author = IrohEndpointId::from_bytes([1; 32]);
    let header = space_core::crypto::sign_snapshot_header(
        root,
        root.space_id(),
        SliceKind::Coord,
        None,
        0,
        1,
        None,
        tree,
        T0,
        author,
        None,
    );
    let bundle = SnapshotBundle {
        header: header.unwrap(),
        directories: BTreeMap::from([(tree, Vec::new())]),
        manifests: BTreeMap::new(),
    };
    encode_snapshot(keys, &bundle).unwrap()
}

fn id(n: usize) -> KeyId {
    let mut bytes = [0xEE; 16];
    bytes[..8].copy_from_slice(&(n as u64).to_be_bytes());
    KeyId::from_bytes(bytes)
}

/// As many rules as a configuration can have, each with the longest selectors.
fn largest_policy() -> HydrationPolicy {
    let endpoint = IrohEndpointId::from_bytes([0xEE; 32]);
    let rule = HydrationRule {
        reader: HydrationReader::Endpoint(endpoint),
        source: HydrationSource::Member(HydrationReader::Endpoint(endpoint)),
        strategy: HydrationStrategy::Adaptive,
        max_concurrency: Some(HYDRATION_SOURCE_CONCURRENCY_MAX),
    };
    let policy = HydrationPolicy {
        local_site: Some(SiteLabel::new("l".repeat(63)).unwrap()),
        rules: vec![rule; HYDRATION_RULES_MAX],
    };
    policy.validate().unwrap();
    policy
}

fn space_config(root: &HybridSigningKeyPair) -> SpaceConfig {
    SpaceConfig {
        space_name: SpaceName::new("s".repeat(32)).unwrap(),
        space_id: root.space_id(),
        bucket: "b".repeat(63),
        prefix: "p".repeat(512),
        endpoint_url: Some("https://".to_owned() + &"e".repeat(248)),
        region: Some("eu-west-1".into()),
        key_store: KeyStoreKind::File,
        key_selector: None,
        cache_max_gib: 1,
        commit_signing: true,
        credential_sources: kleya_core::sources::SessionSources::default(),
        author_template: None,
        hydration: Some(largest_policy()),
        host_files: None,
    }
}

/// Encode the largest messages that carry `largest`, or a grant that lists every revocation.
/// `rest` bytes are missing from the details of `largest`.
fn assert_messages_fit(
    root: &HybridSigningKeyPair,
    member: &Member,
    largest: &SpaceAccess,
    rest: usize,
) {
    let state = AccessHeads::join(None, None, &[], &first_keys());
    let mut granted = grant(root, &state.single(&first_keys()).unwrap(), member);
    granted.revocations = (0..KEY_GENERATIONS_MAX - 1).map(id).collect();
    granted.site = Some(SiteLabel::new("l".repeat(63)).unwrap());
    let subkeys = AttachSubkeys {
        domain_keys: first_keys(),
        root_public_key: root.public_key().clone(),
        s3_credentials: None,
    };
    let encaps_key = member.kem.encapsulation_key_b64();
    let sealed = seal_attach_subkeys(&encaps_key, &granted, &subkeys).unwrap();
    let config = Box::new(space_config(root));
    let attach = SpaceIpcRequest::AttachGrant {
        ipc_version: IPC_VERSION_V1,
        config: config.clone(),
        grant: Box::new(granted.clone()),
        mlkem768_ciphertext_b64: sealed.mlkem768_ciphertext_b64,
        sealed_subkeys_b64: sealed.sealed_subkeys_b64,
        mountpoint: Some("m".repeat(4_096)),
        headless: false,
        copy: false,
        workspace: Some(WorkspaceName::new("w".repeat(63)).unwrap()),
        lease_mode: None,
    };
    attach.validate().unwrap();
    assert!(!serde_json::to_string(&attach).unwrap().contains("headless"));
    let mut nowhere = attach.clone();
    if let SpaceIpcRequest::AttachGrant { headless, .. } = &mut nowhere {
        *headless = true;
    }
    let refused = nowhere.validate().unwrap_err().to_string();
    assert!(refused.contains("has no mountpoint"), "{refused}");
    if let SpaceIpcRequest::AttachGrant { mountpoint, .. } = &mut nowhere {
        *mountpoint = None;
    }
    nowhere.validate().unwrap();
    // `kleyad` forwards it in base64.
    let framed = serde_json::to_vec(&attach).unwrap().len() * 4 / 3 + 256;
    assert!(framed < CONTROL_FRAME_BYTES_MAX, "{framed}");

    let branches = (0..ACCESS_BRANCHES_MAX).map(|n| BranchKey {
        key_id: id(n),
        k_obj_root_b64: "k".repeat(44),
    });
    let candidates = (0..ACCESS_UNLISTED_MAX).map(|n| BranchKey {
        key_id: id(n),
        k_obj_root_b64: "k".repeat(44),
    });
    let removed = (0..ACCESS_REMOVED_MAX).map(|n| RemovedMember {
        endpoint_id: IrohEndpointId::from_bytes([u8::try_from(n).unwrap(); 32]),
        revoked_at: u64::MAX,
    });
    let search = WorkerRequest::AccessSearch {
        config: config.clone(),
        subkeys: Box::new(subkeys.clone()),
        branches: branches.clone().collect(),
        copy: Some(Box::new(largest.clone())),
        candidates: candidates.collect(),
        removed: removed.collect(),
    };
    search.validate().unwrap();
    let bytes = serde_json::to_vec(&search).unwrap().len() + rest;
    assert!(bytes < WORKER_REQUEST_BYTES_MAX, "{bytes}");

    let replace = WorkerRequest::AccessReplace {
        config,
        subkeys: Box::new(subkeys),
        branches: branches.collect(),
        record: Box::new(largest.clone()),
        if_match: Some("e".repeat(256)),
        authority: Box::new(WorkerLockAuthority {
            member: member.endpoint,
            workspace: WorkspaceName::new("w".repeat(63)).unwrap(),
            mldsa65_seed_b64: "s".repeat(44),
            ed25519_seed_b64: "s".repeat(44),
            grant: granted,
        }),
        allow_undelivered: true,
    };
    let bytes = serde_json::to_vec(&replace).unwrap().len() + rest;
    assert!(bytes < WORKER_REQUEST_BYTES_MAX, "{bytes}");

    let reply = WorkerResponse::AccessState(Box::new(AccessReading {
        records: vec![largest.clone(); ACCESS_BRANCHES_MAX],
        etag: None,
        store_time: u64::MAX,
        members: vec![member.listed(); ACCESS_MEMBERS_MAX],
        members_total: ACCESS_MEMBERS_MAX,
        undelivered: vec![],
        undelivered_total: 0,
        leases: vec![],
    }));
    let bytes = serde_json::to_vec(&reply).unwrap().len() + ACCESS_BRANCHES_MAX * rest;
    // The longest answer that `kleya` reads from its worker.
    assert!(bytes < 16 * 1024 * 1024, "{bytes}");
}

#[test]
fn the_shape_has_a_limit_for_each_list_and_the_largest_record_fits() {
    let (root, member) = (root(), Member::new(1));
    let heads = heads(&[]);
    let mut found = reading(&heads, T0, &[&member]);
    let leases = 0..ACCESS_LEASES_MAX;
    found.leases = leases
        .map(|n| AccessLease {
            workspace: WorkspaceName::new(format!("{n:0>63}")).unwrap(),
            mark: mark(u64::MAX, u64::MAX),
        })
        .collect();
    let small = next(&root, &heads, &found, None).unwrap().record().clone();
    let token = |n: usize| {
        let mut bytes = [7; 32];
        bytes[..8].copy_from_slice(&(n as u64).to_be_bytes());
        space_core::model::EndpointToken::from_bytes(bytes)
    };
    let older = KEY_GENERATIONS_MAX - 1;
    let build = |replaces: usize, revocations: usize, deliveries: usize| {
        let mut record = small.clone();
        record.replaces = std::iter::once(KeyId::FIRST)
            .chain((1..replaces).map(id))
            .collect();
        let entries = 0..revocations;
        record.revocations = entries
            .map(|n| {
                // As many as a record can have come from one recovery after another.
                let of_record = record.replaces.get(n + 1).copied();
                MemberRevocation {
                    member: (n != older - 1).then(|| token(n)),
                    key_id: of_record.unwrap_or(record.key_id),
                    revoked_at: u64::MAX,
                }
            })
            .collect();
        let delivery = small.deliveries[0].clone();
        record.deliveries = vec![delivery; deliveries];
        for (n, delivery) in record.deliveries.iter_mut().enumerate() {
            delivery.member = token(n);
        }
        record
    };
    let largest = build(older, ACCESS_REVOCATIONS_MAX, ACCESS_MEMBERS_MAX);
    largest.validate_shape().unwrap();
    // The details here have one older key; the rest of the 255 take 47 bytes each, and a third
    // more in base64.
    let rest = older * 47 * 4 / 3;
    let bytes = serde_json::to_vec(&largest).unwrap().len() + rest;
    assert!(bytes < ACCESS_RECORD_BYTES_MAX, "{bytes}");
    assert_messages_fit(&root, &member, &largest, rest);
    for (replaces, revocations, deliveries) in [
        (older + 1, 1, 1),
        (older, ACCESS_REVOCATIONS_MAX + 1, 1),
        (1, 1, ACCESS_MEMBERS_MAX + 1),
    ] {
        assert!(build(replaces, revocations, deliveries)
            .validate_shape()
            .is_err());
    }
}

#[test]
fn a_record_that_contradicts_itself_is_refused_although_it_is_signed() {
    let (root, member, other) = (root(), Member::new(1), Member::new(2));
    let first = follow(&root, &[], Some(&member.endpoint), T0);
    let heads = heads(std::slice::from_ref(&first));
    let found = reading(&heads, T0 + 1, &[&member, &other]);
    let good = next(&root, &heads, &found, Some(&Member::new(3).endpoint));
    let good = good.unwrap().record().clone();
    assert_eq!((good.revocations.len(), good.deliveries.len()), (2, 2));
    good.validate_shape().unwrap();
    let changes: [fn(&mut SpaceAccess); 13] = [
        |r| r.version = 2,
        |r| r.key_id = KeyId::FIRST,
        |r| {
            // Nothing else is wrong with this one.
            r.key_id = r.replaces[1];
            r.details.key_id = r.key_id;
            r.revocations.truncate(1);
        },
        |r| r.replaces.clear(),
        |r| r.replaces.swap(0, 1),
        |r| r.replaces.push(r.replaces[1]),
        |r| r.revocations[1].key_id = r.revocations[0].key_id,
        |r| r.revocations[1].key_id = id(77),
        |r| r.deliveries.push(r.deliveries[0].clone()),
        |r| r.deliveries[0].sealed_keys_b64.push('A'),
        |r| r.deliveries[0].sealed_keys_b64.truncate(123),
        |r| r.deliveries[0].mlkem768_ciphertext_b64.truncate(1_451),
        |r| r.details.key_id = KeyId::FIRST,
    ];
    for (number, change) in changes.into_iter().enumerate() {
        let mut bad = good.clone();
        change(&mut bad);
        assert!(bad.validate_shape().is_err(), "change {number}");
    }
}

#[test]
fn details_have_a_key_for_each_generation_and_one_mark_for_a_workspace() {
    let lease = |n: usize| AccessLease {
        workspace: WorkspaceName::new(format!("agent-{n}")).unwrap(),
        mark: mark(1, 1),
    };
    let details = |keys: usize, leases: Vec<AccessLease>| AccessDetails {
        older_keys_b64: vec!["k".repeat(44); keys],
        leases,
    };
    let replaces = [KeyId::FIRST, id(1)];
    let many = |count: usize| (0..count).map(lease).collect::<Vec<_>>();
    for (details, passes) in [
        (details(2, vec![]), true),
        (details(1, vec![]), false),
        (details(3, vec![]), false),
        (details(2, many(ACCESS_LEASES_MAX)), true),
        (details(2, many(ACCESS_LEASES_MAX + 1)), false),
        (details(2, vec![lease(1), lease(2), lease(1)]), false),
    ] {
        assert_eq!(details.validate(&replaces).is_ok(), passes);
    }
}

#[test]
fn what_a_new_record_has_no_room_for_is_reported() {
    let (root, member) = (root(), Member::new(1));
    let heads = heads(&[]);
    let mut found = reading(&heads, T0, &[&member]);
    found.leases = (0..=ACCESS_LEASES_MAX)
        .map(|n| AccessLease {
            workspace: WorkspaceName::new(format!("agent-{n}")).unwrap(),
            mark: mark(1, 1),
        })
        .collect();
    let prepare = |found: &AccessReading, allow_undelivered| {
        let change = AccessChange {
            revoked: None,
            allow_undelivered,
        };
        NextAccess::prepare(root.space_id(), &MASTER, &heads, found, change)
    };
    let last = found.leases[ACCESS_LEASES_MAX].clone();
    assert_eq!(prepare(&found, false).unwrap().leases_left_out(), [last]);
    found.leases.pop();
    assert_eq!(prepare(&found, false).unwrap().leases_left_out(), []);

    // Whoever signs a record has to know that a member gets no keys.
    found.undelivered_total = 1;
    assert!(prepare(&found, false).is_err() && prepare(&found, true).is_ok());
}

#[test]
fn a_member_without_a_delivery_can_get_one_while_the_record_has_room() {
    let (root, keys, known) = (root(), first_keys(), first_access(&first_keys()));
    let (heads, known) = (heads(&[]), known.known(None));
    let name = SpaceName::new("team").unwrap();
    let authority = RecordAuthority {
        space_id: root.space_id(),
        space_name: &name,
        root_public_key: root.public_key(),
        keys: &keys,
        store_copies: &[],
        access: &known,
    };
    let mut members = Vec::new();
    for number in 0..ACCESS_MEMBERS_MAX {
        let mut member = Member::new(0);
        member.endpoint =
            IrohEndpointId::from_bytes(*Blake3Digest::hash(&number.to_be_bytes()).as_bytes());
        members.push(member);
    }
    let late = Member::new(1);
    let key = s3_keys::peer_presence(&keys, &late.endpoint);
    let presence = MemberFinding::Presence {
        key: key.clone(),
        member: late.listed(),
        updated_at: T0,
    };
    let live = LiveMembers::collect(&authority, vec![presence], None);
    for (count, room) in [(ACCESS_MEMBERS_MAX - 1, true), (ACCESS_MEMBERS_MAX, false)] {
        let served: Vec<&Member> = members.iter().take(count).collect();
        let record = next(&root, &heads, &reading(&heads, T0, &served), None).unwrap();
        assert_eq!(record.record().deliveries.len(), count);
        let missing = live.without_delivery(&record);
        assert_eq!((missing.len(), missing[0].can_get_keys), (1, room));
        assert_eq!(missing[0].member.key, key);
        let reason = [UndeliveredReason::OverLimit, UndeliveredReason::NotInRecord];
        assert_eq!(missing[0].member.reason, reason[usize::from(room)]);
    }
}

#[test]
fn a_space_has_at_most_256_generations() {
    let root = root();
    let mut records = Vec::new();
    for n in 1..KEY_GENERATIONS_MAX {
        records = vec![follow(&root, &records, None, T0 + n as u64)];
    }
    assert_eq!(records[0].generation(), KEY_GENERATIONS_MAX);
    let heads = heads(&records);
    let refused = next(&root, &heads, &reading(&heads, T0, &[]), None);
    assert!(matches!(refused, Err(SpaceError::Validation { .. })));
}
