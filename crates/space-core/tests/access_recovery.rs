//! The record that replaces lost ones: whom it ends, what it opens, and its limits.

#![allow(clippy::unwrap_used, clippy::panic)]

mod access_support;

use access_support::{first_keys, heads, next, reading, Member, MASTER};
use space_core::{
    access::{
        AccessHeads, AccessReading, AccessRecovery, AccessState, AccessStep, NextAccess,
        StoredAccess, VerifiedAccess,
    },
    crypto::{sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys},
    limits::{
        ACCESS_BRANCHES_MAX, ACCESS_REMOVED_MAX, ACCESS_REVOCATIONS_MAX, KEY_GENERATIONS_MAX,
    },
    model::{
        GrantRole, IrohEndpointId, KeyId, MemberRevocation, RemovedMember, SpaceAccess, SpaceGrant,
    },
    Result, SpaceError,
};

const T0: u64 = 1_760_000_000;
const DAY: u64 = 86_400;

fn root() -> HybridSigningKeyPair {
    HybridSigningKeyPair::generate().unwrap()
}

fn grant(root: &HybridSigningKeyPair, state: &AccessState, member: &Member) -> SpaceGrant {
    let (key, role) = (member.signer.public_key().clone(), GrantRole::Writer);
    let (id, until) = (member.endpoint, T0 + DAY);
    sign_space_grant(root, state, id, key, role, vec![], T0, until).unwrap()
}

fn following(records: &[VerifiedAccess]) -> AccessState {
    heads(records).single(&first_keys()).unwrap()
}

fn follow(
    root: &HybridSigningKeyPair,
    before: &[VerifiedAccess],
    revoked: Option<&IrohEndpointId>,
    at: u64,
) -> VerifiedAccess {
    let heads = heads(before);
    next(root, &heads, &reading(&heads, at, &[]), revoked).unwrap()
}

fn recover(
    root: &HybridSigningKeyPair,
    known: &AccessHeads,
    recovery: AccessRecovery<'_>,
    at: u64,
) -> Result<VerifiedAccess> {
    let found = reading(known, at, &[]);
    let next = NextAccess::prepare_recovery(root.space_id(), &MASTER, known, &found, recovery);
    next?.sign(root)
}

fn removed(member: &Member, revoked_at: u64) -> RemovedMember {
    RemovedMember {
        endpoint_id: member.endpoint,
        revoked_at,
    }
}

fn id(n: usize) -> KeyId {
    KeyId::from_bytes((n as u128 + (1 << 64)).to_be_bytes())
}

#[test]
fn every_grant_given_before_ends_and_every_generation_can_be_read_again() {
    let root = root();
    let (alice, bob, unseen) = (Member::new(1), Member::new(2), Member::new(3));
    let lost = follow(&root, &[], Some(&bob.endpoint), T0 + 10);
    let later = follow(&root, std::slice::from_ref(&lost), None, T0 + 20);
    let first = following(&[]);
    let old = [
        grant(&root, &first, &alice),
        grant(&root, &following(std::slice::from_ref(&lost)), &bob),
        grant(&root, &following(std::slice::from_ref(&later)), &alice),
        // Nothing in the store shows this one.
        grant(&root, &first, &unseen),
    ];

    let found = [lost.key_id(), later.key_id()];
    let recovery = AccessRecovery {
        found: &found,
        removed: &[removed(&bob, T0 + 10)],
    };
    let new = recover(&root, &heads(&[]), recovery, T0 + 100).unwrap();
    assert_eq!(new.record().replaces, [KeyId::FIRST, found[0], found[1]]);
    assert_eq!((new.record().deliveries.len(), new.generation()), (0, 4));
    let state = following(std::slice::from_ref(&new));
    let ended = old
        .each_ref()
        .map(|grant| state.revocations().ended_at(grant));
    assert_eq!(
        ended,
        [
            Some(T0 + 100),
            Some(T0 + 10),
            Some(T0 + 100),
            Some(T0 + 100)
        ]
    );
    assert!(state.revocations().names(&bob.endpoint));
    assert!(!state.revocations().names(&alice.endpoint));

    // Who is attached again has the keys of everything stored earlier.
    for member in [&alice, &bob, &unseen] {
        let again = grant(&root, &state, member);
        assert_eq!(again.revocations, [new.key_id()]);
        assert_eq!(state.revocations().ended_at(&again), None);
        state.admit(&again).unwrap();
    }
    let keys = SpaceDomainKeys::derive_from_master(&MASTER, new.key_id());
    let (keys, _) = heads(std::slice::from_ref(&new))
        .open_details(keys)
        .unwrap();
    for key_id in found {
        let own = SpaceDomainKeys::derive_from_master(&MASTER, key_id);
        let salt = [5; 32];
        assert_eq!(
            keys.derive_object_key(&key_id, &salt).unwrap(),
            own.derive_object_key(&key_id, &salt).unwrap()
        );
    }

    // Later changes keep the entry, and end the new grants of one member as ever.
    let again = grant(&root, &state, &alice);
    let next = follow(
        &root,
        std::slice::from_ref(&new),
        Some(&alice.endpoint),
        T0 + 200,
    );
    let state = following(std::slice::from_ref(&next));
    assert_eq!(state.revocations().ended_at(&again), Some(T0 + 200));
    assert_eq!(state.revocations().ended_at(&old[3]), Some(T0 + 100));
    let of_alice = state.revocations().of_member(&alice.endpoint);
    assert_eq!(of_alice, [new.key_id(), next.key_id()]);
}

#[test]
fn a_host_that_comes_back_with_a_lost_record_ends_its_old_grant() {
    let (root, member) = (root(), Member::new(1));
    let lost = follow(&root, &[], None, T0);
    let traceless = follow(&root, std::slice::from_ref(&lost), None, T0 + 1);
    let found = [lost.key_id()];
    let recovery = AccessRecovery {
        found: &found,
        removed: &[],
    };
    let new = recover(&root, &heads(&[]), recovery, T0 + 100).unwrap();
    let stored = StoredAccess::Record {
        etag: "\"new\"".into(),
        record: new.clone(),
    };
    for (copy, step) in [
        (None, AccessStep::Save),
        (Some(&lost), AccessStep::Save),
        // No object named this generation, so the new record does not list it.
        (Some(&traceless), AccessStep::HoldAside),
    ] {
        let own = following(&copy.cloned().into_iter().collect::<Vec<_>>());
        let old = grant(&root, &own, &member);
        let accepted = AccessState::accept(copy, &stored, Some(&old), &first_keys());
        assert_eq!(accepted.step, step);
        assert!(accepted.refusal.is_some());
        let ended = accepted.state.revocations().ended_at(&old);
        assert_eq!(ended, Some(T0 + 100), "{step:?}");
    }
    // The machine with the root key joins both, and then nothing of either is lost.
    let both = heads(&[new.clone(), traceless.clone()]);
    let end = next(&root, &both, &reading(&both, T0 + 200, &[]), None).unwrap();
    assert!(end.includes(&traceless.key_id()) && end.includes(&lost.key_id()));
    let old = grant(&root, &following(std::slice::from_ref(&traceless)), &member);
    let ended = following(&[end]).revocations().ended_at(&old);
    assert_eq!(ended, Some(T0 + 100));
}

#[test]
fn what_a_recovery_names_is_checked() {
    let root = root();
    let known = follow(&root, &[], None, T0);
    let of_known = heads(std::slice::from_ref(&known));
    let try_found = |found: &[KeyId]| {
        let recovery = AccessRecovery {
            found,
            removed: &[],
        };
        recover(&root, &of_known, recovery, T0 + 1)
    };
    assert!(try_found(&[id(1), id(2)]).is_ok());
    for found in [
        [id(1), id(1)],
        [id(1), known.key_id()],
        [KeyId::FIRST, id(1)],
    ] {
        assert!(matches!(
            try_found(&found),
            Err(SpaceError::Validation { .. })
        ));
    }
    // With all generations before it, one record less than the limit is replaced.
    let free = KEY_GENERATIONS_MAX - 1 - of_known.generations().len();
    let many: Vec<KeyId> = (0..=free).map(id).collect();
    let last = try_found(&many[..free]).unwrap();
    assert_eq!(last.generation(), KEY_GENERATIONS_MAX);
    assert!(try_found(&many).is_err());

    let member = Member::new(1);
    let found = [id(1)];
    let at = |revoked_at| {
        let removed = [removed(&member, revoked_at)];
        let recovery = AccessRecovery {
            found: &found,
            removed: &removed,
        };
        recover(&root, &of_known, recovery, T0 + 5).is_ok()
    };
    assert_eq!([T0 + 4, T0 + 5, T0 + 6].map(at), [true, true, false]);

    // A record that one command cannot join is not lost.
    for (records, passes) in [
        (ACCESS_BRANCHES_MAX, true),
        (ACCESS_BRANCHES_MAX + 1, false),
    ] {
        let made: Vec<_> = (0..records).map(|_| follow(&root, &[], None, T0)).collect();
        let recovery = AccessRecovery {
            found: &found,
            removed: &[],
        };
        let next = recover(&root, &heads(&made), recovery, T0 + 1);
        assert_eq!(next.is_ok(), passes, "{records}");
    }
}

#[test]
fn removed_members_are_limited_and_leave_room_for_later_revocations() {
    let root = root();
    let members: Vec<RemovedMember> = (0..=ACCESS_REMOVED_MAX)
        .map(|n| RemovedMember {
            endpoint_id: IrohEndpointId::from_bytes([u8::try_from(n + 1).unwrap(); 32]),
            revoked_at: T0,
        })
        .collect();
    for (count, passes) in [
        (ACCESS_REMOVED_MAX - 1, true),
        (ACCESS_REMOVED_MAX, true),
        (ACCESS_REMOVED_MAX + 1, false),
    ] {
        assert_eq!(
            RemovedMember::validate_all(&members[..count]).is_ok(),
            passes
        );
    }
    assert!(RemovedMember::validate_all(&[members[0], members[0]]).is_err());

    // Each recovery adds an entry for everybody and one for each member, until those of the
    // generations to come would not fit.
    let mut known: Vec<VerifiedAccess> = Vec::new();
    for round in 0.. {
        let found = [id(round)];
        let recovery = AccessRecovery {
            found: &found,
            removed: &members[..ACCESS_REMOVED_MAX],
        };
        let next = recover(&root, &heads(&known), recovery, T0 + 1);
        let before = round * (ACCESS_REMOVED_MAX + 1);
        // The first generation, and two for each round: the one found and the new record.
        let to_come = KEY_GENERATIONS_MAX - 1 - (2 * round + 2);
        let fits = before + ACCESS_REMOVED_MAX + 1 + to_come <= ACCESS_REVOCATIONS_MAX;
        assert_eq!(next.is_ok(), fits, "round {round}");
        let Ok(next) = next else {
            assert!(round >= 4, "{round}");
            // One entry is for everybody. Fewer members still fit, up to exactly the limit.
            let most = ACCESS_REVOCATIONS_MAX - before - to_come - 1;
            assert!(most > 0 && most < ACCESS_REMOVED_MAX, "{most}");
            for (count, passes) in [(most - 1, true), (most, true), (most + 1, false)] {
                let recovery = AccessRecovery {
                    found: &found,
                    removed: &members[..count],
                };
                let next = recover(&root, &heads(&known), recovery, T0 + 1);
                assert_eq!(next.is_ok(), passes, "{count}");
            }
            break;
        };
        let entries = next.record().revocations.len();
        assert_eq!(entries, before + ACCESS_REMOVED_MAX + 1);
        known = vec![next];
    }
}

#[test]
fn a_judgment_in_advance_is_that_of_the_record_to_come() {
    let root = root();
    let (alice, bob) = (Member::new(1), Member::new(2));
    let known = follow(&root, &[], None, T0);
    let known = heads(std::slice::from_ref(&known));
    let recovery = AccessRecovery {
        found: &[id(1)],
        removed: &[removed(&bob, T0 + 3)],
    };
    let after = known.after(&recovery, id(9), T0 + 4, &first_keys());
    let state = known.single(&first_keys()).unwrap();
    let [alice, bob] = [&alice, &bob].map(|member| grant(&root, &state, member));
    assert!(known.is_live(&alice, T0 + 1) && !after.is_live(&alice, T0 + 1));
    // What was stored until then counts, except what a removed member stored later.
    assert_eq!(after.revocations().ended_at(&alice), Some(T0 + 4));
    assert_eq!(after.revocations().ended_at(&bob), Some(T0 + 3));
    let records: AccessReading = reading(&after, T0, &[]);
    assert_eq!(records.records, reading(&known, T0, &[]).records);
}

#[test]
fn only_a_revocation_of_everybody_allows_others_of_the_same_record() {
    let (root, member) = (root(), Member::new(1));
    let recovery = AccessRecovery {
        found: &[id(1)],
        removed: &[removed(&member, T0), removed(&Member::new(2), T0)],
    };
    let good = recover(&root, &heads(&[]), recovery, T0).unwrap();
    let good = good.record().clone();
    good.validate_shape().unwrap();
    let changes: [fn(&mut SpaceAccess); 4] = [
        // Two of single members, and none of everybody.
        |r| {
            r.revocations.remove(0);
        },
        |r| r.revocations.push(r.revocations[0]),
        |r| r.revocations.push(r.revocations[1]),
        // The first generation has no record that could add one.
        |r| r.revocations[0].key_id = KeyId::FIRST,
    ];
    for (number, change) in changes.into_iter().enumerate() {
        let mut bad = good.clone();
        change(&mut bad);
        assert!(bad.validate_shape().is_err(), "change {number}");
    }

    // A missing member is not taken for everybody.
    let mut entry = serde_json::to_value(good.revocations[0]).unwrap();
    assert_eq!(entry["member"], serde_json::Value::Null);
    let read = serde_json::from_value::<MemberRevocation>(entry.clone());
    assert_eq!(read.unwrap(), good.revocations[0]);
    entry.as_object_mut().unwrap().remove("member").unwrap();
    assert!(serde_json::from_value::<MemberRevocation>(entry).is_err());
}

#[test]
fn the_member_of_a_command_is_told_from_a_host() {
    let command = IrohEndpointId::of_command([0xAB; 16]);
    assert!(command.is_command());
    assert_ne!(command, IrohEndpointId::of_command([0xAC; 16]));
    for changed in [0, 15] {
        let mut bytes = *command.as_bytes();
        bytes[changed] ^= 1;
        assert!(!IrohEndpointId::from_bytes(bytes).is_command());
    }
    assert!(!Member::new(1).endpoint.is_command());
}
