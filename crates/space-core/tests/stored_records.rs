//! Rules for stored records: store time, grants, shared slices, marks, Git lock age, and
//! bounded writes.

#![allow(clippy::unwrap_used, clippy::panic)]

mod access_support;

use access_support::{heads, next, reading};
use async_trait::async_trait;
use space_core::{
    access::{read_lease, read_presence, AccessState, KnownAccess, MemberFinding},
    authority::{
        put_record, seal_record, Accepted, NamedSnapshot, RecordAuthority, CLAIM_AAD,
        COMMIT_CERT_AAD, COMMIT_SIG_AAD, GIT_LOCK_AAD, LEASE_AAD, OP_HEAD_AAD, PEER_PRESENCE_AAD,
        QUARANTINE_AAD, SLICE_ROOT_AAD,
    },
    crypto::{
        canonical_cbor, open_credentials, s3_keys, seal_credentials, sign_claim_record,
        sign_commit_attestation, sign_commit_signing_cert, sign_git_ref_lock, sign_op_head_record,
        sign_peer_presence, sign_quarantine_record, sign_slice_root, sign_snapshot_header,
        sign_space_grant, sign_workspace_lease, verify_snapshot_header, HybridSigningKeyPair,
        MlKem768KeyPair, SnapshotContent, SnapshotRoots, SpaceDomainKeys,
    },
    fakes::{first_access, FakeClock, InMemoryLeaseMarks, InMemoryObjectStore},
    leases::{
        CurrentLease, FlushOutcome, FlushStart, GitRefLockManager, HeldLease, WorkspaceLeaseManager,
    },
    limits::{LISTING_PARTS_MAX, PEER_REVISION_BYTES_MAX},
    merkle::hash_directory,
    model::{
        AuthorIdentity, Blake3Digest, ClaimName, ClaimState, CommitSigningCert, CommitVcs,
        GrantRole, HostBuild, HybridSigningPublicKey, IrohEndpointId, KeyId, LeaseMark, LeaseMode,
        OpId, PeerPresence, SealedCredentials, SharedSlice, SliceKind, SnapshotHeader, SpaceGrant,
        SpaceId, SpaceName, StoreCopyWindow, UndeliveredReason, VcsMode, WorkspaceLease,
        WorkspaceName,
    },
    ports::{
        Clock, Conditional, LeaseMarkStore, ObjectData, ObjectMeta, ObjectStore, PutCondition,
        StoredRecord,
    },
    record_time::RecordTime,
    shared::RootPosition,
    RecordTimeReason, Result, SpaceError,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

const DAY: u64 = 86_400;
const ISSUED: u64 = 1_760_000_000;
const EXPIRES: u64 = ISSUED + DAY;
const MID: u64 = ISSUED + 10_000;

struct Fixture {
    root: HybridSigningKeyPair,
    member: HybridSigningKeyPair,
    endpoint: IrohEndpointId,
    keys: SpaceDomainKeys,
    known: KnownAccess,
    name: SpaceName,
    ws: WorkspaceName,
}

impl Fixture {
    fn new() -> Self {
        let keys = SpaceDomainKeys::derive_from_master(&[0x77; 32], KeyId::FIRST);
        Self {
            root: HybridSigningKeyPair::generate().unwrap(),
            member: HybridSigningKeyPair::generate().unwrap(),
            endpoint: IrohEndpointId::from_bytes([0x5A; 32]),
            known: first_access(&keys).known(None),
            keys,
            name: SpaceName::new("team").unwrap(),
            ws: WorkspaceName::new("agent-1").unwrap(),
        }
    }

    fn authority<'a>(&'a self, store_copies: &'a [StoreCopyWindow]) -> RecordAuthority<'a> {
        RecordAuthority {
            space_id: self.root.space_id(),
            space_name: &self.name,
            root_public_key: self.root.public_key(),
            keys: &self.keys,
            store_copies,
            access: &self.known,
        }
    }

    fn grant(&self, role: GrantRole, workspaces: &[&WorkspaceName]) -> SpaceGrant {
        sign_space_grant(
            &self.root,
            &first_access(&self.keys),
            self.endpoint,
            self.member.public_key().clone(),
            role,
            workspaces.iter().map(|ws| (*ws).clone()).collect(),
            ISSUED,
            EXPIRES,
        )
        .unwrap()
    }

    fn lease(&self, epoch: u64, updated_at: u64, grant: Option<SpaceGrant>) -> WorkspaceLease {
        let signer = if grant.is_some() {
            &self.member
        } else {
            &self.root
        };
        sign_workspace_lease(
            signer,
            self.root.space_id(),
            self.ws.clone(),
            Some(self.endpoint),
            Some(signer.public_key().clone()),
            epoch,
            LeaseMode::Strict,
            VcsMode::Git,
            Blake3Digest::hash(&epoch.to_be_bytes()),
            updated_at,
            grant,
        )
        .unwrap()
    }

    fn cert(&self, issued_at: u64, grant: SpaceGrant) -> (HybridSigningKeyPair, CommitSigningCert) {
        let key = HybridSigningKeyPair::generate().unwrap();
        let cert = sign_commit_signing_cert(
            &self.member,
            self.root.space_id(),
            self.ws.clone(),
            1,
            self.endpoint,
            AuthorIdentity::new("Agent", "agent@example.com").unwrap(),
            key.public_key().clone(),
            issued_at,
            EXPIRES,
            Some(grant),
        )
        .unwrap();
        (key, cert)
    }

    fn header(
        &self,
        slice: SliceKind,
        workspace: Option<&WorkspaceName>,
        epoch: u64,
        created_at: u64,
        grant: SpaceGrant,
    ) -> SnapshotHeader {
        let mut content = SnapshotContent::from(hash_directory(&[]).unwrap());
        content.files_part = workspace.map(|_| Blake3Digest::hash(b"files"));
        sign_snapshot_header(
            &self.member,
            self.root.space_id(),
            slice,
            workspace.cloned(),
            epoch,
            1,
            None,
            content,
            created_at,
            self.endpoint,
            Some(grant),
        )
        .unwrap()
    }
}

#[test]
fn snapshots_have_parts_and_no_record_names_one() {
    let f = Fixture::new();
    let digest = |n: usize| Blake3Digest::hash(&n.to_be_bytes());
    let digests = |count: usize| {
        let mut all: Vec<_> = (0..count).map(digest).collect();
        all.sort_unstable();
        all
    };
    let sign = |slice: SliceKind, parts: Vec<Blake3Digest>, is_part: bool| {
        let roots = hash_directory(&[]).unwrap();
        let ws = (slice == SliceKind::LeasedWorkspace).then(|| f.ws.clone());
        let mut content = SnapshotContent {
            files_part: ws.as_ref().filter(|_| !is_part).map(|_| digest(usize::MAX)),
            is_part,
            ..SnapshotContent::from(SnapshotRoots::from(roots))
        };
        content.roots.linked_tree = (ws.is_some() && !parts.is_empty()).then(|| digest(0));
        content.parts = parts;
        let (id, grant) = (f.root.space_id(), f.grant(GrantRole::Writer, &[]));
        let epoch = u64::from(ws.is_some());
        let (by, at) = (f.endpoint, ISSUED);
        sign_snapshot_header(
            &f.member,
            id,
            slice,
            ws,
            epoch,
            1,
            None,
            content,
            at,
            by,
            Some(grant),
        )
    };
    let (union, workspace) = (SliceKind::UnionCas, SliceKind::LeasedWorkspace);
    for count in [0, 1, LISTING_PARTS_MAX - 1, LISTING_PARTS_MAX] {
        sign(union, digests(count), false).unwrap();
        sign(workspace, digests(count), false).unwrap();
    }
    sign(workspace, vec![], true).unwrap();
    let mut twice = digests(1);
    twice.push(twice[0]);
    let mut unordered = digests(2);
    unordered.reverse();
    for (slice, parts, is_part) in [
        (union, digests(LISTING_PARTS_MAX + 1), false),
        (union, twice.clone(), false),
        (union, unordered.clone(), false),
        (union, digests(1), true),
        (SliceKind::Coord, digests(1), false),
        (SliceKind::Coord, digests(0), true),
        (workspace, digests(LISTING_PARTS_MAX + 1), false),
        (workspace, twice, false),
        (workspace, unordered, false),
        (workspace, digests(1), true),
    ] {
        assert!(sign(slice, parts, is_part).is_err(), "{slice:?}");
    }

    let whole = sign(union, digests(2), false).unwrap();
    let part = sign(union, vec![], true).unwrap();
    let named = NamedSnapshot::of_slice(SharedSlice::UnionCas, digest(9));
    let parts = named.parts(&whole);
    assert_eq!(
        parts.iter().map(|p| *p.digest()).collect::<Vec<_>>(),
        digests(2)
    );
    named.check_header(&whole).unwrap();
    parts[0].check_header(&part).unwrap();
    assert!(named.check_header(&part).is_err());
    assert!(parts[0].check_header(&whole).is_err());

    // The signature covers both.
    let (id, key) = (f.root.space_id(), f.root.public_key());
    let time = RecordTime::stored("snapshots/x", &stored(vec![], ISSUED), &[]);
    let revoked = f.known.revocations();
    let verify = |hdr: &SnapshotHeader, named: &NamedSnapshot| {
        verify_snapshot_header(hdr, named, &id, key, Some((revoked, &time)))
    };
    verify(&whole, &named).unwrap();
    let mut changed = whole.clone();
    changed.parts.pop();
    assert!(verify(&changed, &named).is_err());
    let mut changed = part;
    changed.is_part = false;
    assert!(verify(&changed, &named).is_err());
}

type Change<'a> = &'a dyn Fn(&mut SnapshotContent);

fn digest_of(n: u8) -> Blake3Digest {
    Blake3Digest::hash(&[n])
}

impl Fixture {
    fn sign_snapshot(&self, slice: SliceKind, content: SnapshotContent) -> Result<SnapshotHeader> {
        let (id, grant) = (self.root.space_id(), self.grant(GrantRole::Writer, &[]));
        let ws = (slice == SliceKind::LeasedWorkspace).then(|| self.ws.clone());
        let (epoch, by, at) = (u64::from(ws.is_some()), self.endpoint, ISSUED);
        let (signer, grant) = (&self.member, Some(grant));
        sign_snapshot_header(
            signer, id, slice, ws, epoch, 1, None, content, at, by, grant,
        )
    }

    /// Sign the snapshot of a workspace without a contribution, after `change`.
    fn sign_workspace(&self, change: Change<'_>) -> Result<SnapshotHeader> {
        let mut content = SnapshotContent::from(digest_of(1));
        content.files_part = Some(digest_of(2));
        change(&mut content);
        self.sign_snapshot(SliceKind::LeasedWorkspace, content)
    }
}

/// Name a contribution, without saying where it is listed.
fn link(content: &mut SnapshotContent) {
    content.roots.linked_tree = Some(digest_of(3));
}

fn link_and_list(content: &mut SnapshotContent) {
    link(content);
    content.listed_tree = Some(digest_of(5));
}

fn make_part(content: &mut SnapshotContent) {
    (content.is_part, content.files_part) = (true, None);
}

/// Every way in which the snapshot of a workspace can name its listings.
#[test]
fn a_workspace_snapshot_names_where_its_files_are_listed() {
    let f = Fixture::new();
    let plain = f.sign_workspace(&|_| {}).unwrap();
    f.sign_workspace(&|it| it.roots.worktree_tree = Some(digest_of(4)))
        .unwrap();
    let listed = f.sign_workspace(&link_and_list).unwrap();
    let divided = f.sign_workspace(&|it| {
        link(it);
        it.parts = vec![digest_of(6)];
    });
    let divided = divided.unwrap();
    let part = f.sign_workspace(&make_part).unwrap();
    let of = |header: &SnapshotHeader| header.own_trees().copied().collect::<Vec<_>>();
    assert_eq!((of(&listed), of(&divided)), (vec![digest_of(5)], vec![]));
    assert_eq!(of(&part), [digest_of(1)]);
    let all: Vec<Blake3Digest> = divided.all_parts().copied().collect();
    assert_eq!(all, [digest_of(6), digest_of(2)]);

    // It does not hold the same as one whose writer has nothing to contribute.
    let lacking = f.sign_workspace(&|it| it.roots.lacks_contribution = true);
    let lacking = lacking.unwrap();
    assert!(lacking.lacks_contribution && !plain.lacks_contribution);
    assert_ne!(SnapshotRoots::from(&lacking), SnapshotRoots::from(&plain));
}

/// A header that would let a reader miss something, or read it twice, is refused.
#[test]
fn listings_that_do_not_fit_together_are_refused() {
    let f = Fixture::new();
    let refused: [(&str, Change<'_>); 12] = [
        ("no list of the files", &|it| it.files_part = None),
        ("a contribution that is nowhere", &link),
        ("a listing of nothing", &|it| {
            it.listed_tree = Some(digest_of(5));
        }),
        ("parts of nothing", &|it| it.parts = vec![digest_of(6)]),
        ("one part as both", &|it| {
            link(it);
            it.parts = vec![digest_of(2)];
        }),
        ("a part with files elsewhere", &|it| it.is_part = true),
        ("a part with a contribution", &|it| {
            link(it);
            make_part(it);
        }),
        ("a part with a listing", &|it| {
            it.listed_tree = Some(digest_of(5));
            make_part(it);
        }),
        ("a part with parts", &|it| {
            it.parts = vec![digest_of(6)];
            make_part(it);
        }),
        ("a contribution that is there and is not", &|it| {
            link_and_list(it);
            it.roots.lacks_contribution = true;
        }),
        ("a worktree without a contribution", &|it| {
            it.roots.worktree_tree = Some(digest_of(4));
            it.roots.lacks_contribution = true;
        }),
        ("a part that lacks one", &|it| {
            it.roots.lacks_contribution = true;
            make_part(it);
        }),
    ];
    for (case, change) in refused {
        assert!(f.sign_workspace(change).is_err(), "{case}");
    }
    let only_of_workspaces: [Change<'_>; 5] = [
        &|it| it.roots.linked_tree = Some(digest_of(4)),
        &|it| it.roots.worktree_tree = Some(digest_of(4)),
        &|it| it.listed_tree = Some(digest_of(4)),
        &|it| it.files_part = Some(digest_of(4)),
        &|it| it.roots.lacks_contribution = true,
    ];
    for slice in [SliceKind::UnionCas, SliceKind::Coord] {
        let plain = || SnapshotContent::from(digest_of(1));
        f.sign_snapshot(slice, plain()).unwrap();
        for (field, change) in only_of_workspaces.iter().enumerate() {
            let mut content = plain();
            change(&mut content);
            let signed = f.sign_snapshot(slice, content);
            assert!(signed.is_err(), "{slice:?} {field}");
        }
    }
}

/// Whoever changes where the files are listed breaks the signature.
#[test]
fn the_signature_covers_all_listings_of_a_workspace_snapshot() {
    let f = Fixture::new();
    let mark = LeaseMark {
        epoch: 1,
        updated_at: ISSUED,
        root_snapshot: digest_of(9),
    };
    let named = NamedSnapshot::from_mark(&f.ws, &mark);
    let (id, key) = (f.root.space_id(), f.root.public_key());
    let time = RecordTime::stored("snapshots/x", &stored(vec![], ISSUED), &[]);
    let revoked = f.known.revocations();
    let verify = |header: &SnapshotHeader| {
        verify_snapshot_header(header, &named, &id, key, Some((revoked, &time)))
    };
    let listed = f.sign_workspace(&link_and_list).unwrap();
    verify(&listed).unwrap();
    for field in 0..4 {
        let mut changed = listed.clone();
        let place = [
            &mut changed.linked_tree,
            &mut changed.worktree_tree,
            &mut changed.listed_tree,
            &mut changed.files_part,
        ];
        *place.into_iter().nth(field).unwrap() = Some(digest_of(8));
        changed.validate_shape().unwrap();
        assert!(verify(&changed).is_err(), "{field}");
    }
    let lacking = f.sign_workspace(&|it| it.roots.lacks_contribution = true);
    let mut changed = lacking.unwrap();
    verify(&changed).unwrap();
    changed.lacks_contribution = false;
    changed.validate_shape().unwrap();
    assert!(verify(&changed).is_err());
}

fn stored(bytes: Vec<u8>, stored_at_unix: u64) -> StoredRecord {
    StoredRecord {
        bytes,
        etag: "\"etag\"".into(),
        stored_at_unix,
    }
}

type Judge = Box<dyn Fn(&RecordAuthority<'_>, &StoredRecord) -> Result<()>>;

/// Every record type that is judged by its own timestamp, made at `at` under `grant`.
fn presence(f: &Fixture, at: u64, grant: Option<SpaceGrant>) -> PeerPresence {
    let kem = MlKem768KeyPair::generate().unwrap().encapsulation_key_b64();
    sign_peer_presence(
        &f.member,
        f.root.space_id(),
        f.endpoint,
        grant,
        None,
        vec![],
        vec![],
        KeyId::FIRST,
        kem,
        None,
        at,
    )
    .unwrap()
}

fn sealed_records(f: &Fixture, at: u64, grant: &SpaceGrant) -> Vec<(&'static str, Vec<u8>, Judge)> {
    let (id, keys, some) = (f.root.space_id(), &f.keys, Some(grant.clone()));
    let (digest, coord) = (Blake3Digest::hash(b"snapshot"), SliceKind::Coord);
    let lease_key = s3_keys::workspace_lease(keys, &f.ws);
    let quarantine_key = s3_keys::quarantine(keys, &f.ws, 1, &f.endpoint);
    let op = OpId::new("a".repeat(64)).unwrap();
    let op_key = s3_keys::op_head(keys, &op);
    let peer_key = s3_keys::peer_presence(keys, &f.endpoint);
    let lease = f.lease(1, at, some.clone());
    let quarantine = sign_quarantine_record(
        &f.member,
        id,
        f.ws.clone(),
        1,
        2,
        f.endpoint,
        digest,
        at,
        some.clone(),
    );
    let op_head = sign_op_head_record(&f.member, id, op, Some(f.ws.clone()), at, some.clone());
    let slice = sign_slice_root(
        &f.member,
        id,
        coord,
        RootPosition::new(1, digest),
        at,
        f.endpoint,
        some.clone(),
    );
    let peer = presence(f, at, some);
    let mut out: Vec<(&'static str, Vec<u8>, Judge)> = vec![
        (
            "lease",
            seal_record(keys, LEASE_AAD, &lease).unwrap(),
            Box::new(move |a, r| a.lease(&lease_key, r).map(drop)),
        ),
        (
            "quarantine",
            seal_record(keys, QUARANTINE_AAD, &quarantine.unwrap()).unwrap(),
            Box::new(move |a, r| a.quarantine(&quarantine_key, r).map(drop)),
        ),
        (
            "op-head",
            seal_record(keys, OP_HEAD_AAD, &op_head.unwrap()).unwrap(),
            Box::new(move |a, r| a.op_head(&op_key, r).map(drop)),
        ),
        (
            "slice-root",
            seal_record(keys, SLICE_ROOT_AAD, &slice.unwrap()).unwrap(),
            Box::new(|a, r| a.slice_root("roots/coord.sealed", r).map(drop)),
        ),
        (
            "peer-presence",
            seal_record(keys, PEER_PRESENCE_AAD, &peer).unwrap(),
            Box::new(move |a, r| a.peer_presence(&peer_key, r).map(drop)),
        ),
    ];
    out.push(sealed_claim(f, at, grant));
    // A certificate cannot even be made outside its own validity.
    if (ISSUED..EXPIRES).contains(&at) {
        out.push(sealed_cert(f, at, grant));
    }
    out
}

fn sealed_claim(f: &Fixture, at: u64, grant: &SpaceGrant) -> (&'static str, Vec<u8>, Judge) {
    let name = ClaimName::new("task").unwrap();
    let key = s3_keys::claim(&f.keys, &name);
    let (id, ws, held) = (f.root.space_id(), Some(f.ws.clone()), ClaimState::Held);
    let claim = sign_claim_record(&f.member, id, name, ws, held, b"mine", at, grant.clone());
    (
        "claim",
        seal_record(&f.keys, CLAIM_AAD, &claim.unwrap()).unwrap(),
        Box::new(move |a, r| a.claim(&key, r).map(drop)),
    )
}

fn sealed_cert(f: &Fixture, at: u64, grant: &SpaceGrant) -> (&'static str, Vec<u8>, Judge) {
    let (_, cert) = f.cert(at, grant.clone());
    let cert_key = s3_keys::commit_cert(&f.keys, &cert.cert_id);
    (
        "cert",
        seal_record(&f.keys, COMMIT_CERT_AAD, &cert).unwrap(),
        Box::new(move |a, r| a.commit_cert(&cert_key, r).map(drop)),
    )
}

#[test]
fn records_are_judged_by_the_time_at_which_the_store_received_them() {
    let f = Fixture::new();
    let grant = f.grant(GrantRole::Writer, &[]);
    let authority = f.authority(&[]);
    // The present plays no part: nothing here says how long ago the record was stored.
    for (kind, bytes, judge) in sealed_records(&f, MID, &grant) {
        for (delta, accepted) in [(299, true), (300, true), (301, false)] {
            for at in [MID + delta, MID - delta] {
                let result = judge(&authority, &stored(bytes.clone(), at));
                assert_eq!(
                    result.is_ok(),
                    accepted,
                    "{kind} stored at {at}: {result:?}"
                );
            }
        }
        // Stored after the grant expired, whatever timestamp the record carries.
        let late = judge(&authority, &stored(bytes, EXPIRES + 301));
        assert!(
            matches!(late, Err(SpaceError::RecordTimeRejected { .. })),
            "{kind}"
        );
    }
    for (at, accepted) in [
        (ISSUED - 1, false),
        (ISSUED, true),
        (EXPIRES - 1, true),
        (EXPIRES, false),
    ] {
        for (kind, bytes, judge) in sealed_records(&f, at, &grant) {
            let result = judge(&authority, &stored(bytes, at));
            assert_eq!(result.is_ok(), accepted, "{kind} dated {at}: {result:?}");
            if let Err(err) = result {
                assert_eq!(err.exit_code().code(), 2);
                assert!(err.to_string().contains("`kleya space recover`"), "{err}");
            }
        }
    }
}

impl Fixture {
    /// Revoke the member at `at`, and at the second time too if it is given. Returns the state
    /// of the Space after each.
    fn revoke(&mut self, times: &[u64]) -> Vec<AccessState> {
        let mut states = Vec::new();
        let mut records = Vec::new();
        for at in times {
            let before = heads(&records);
            let found = reading(&before, *at, &[]);
            let record = next(&self.root, &before, &found, Some(&self.endpoint)).unwrap();
            records = vec![record];
            states.push(heads(&records).single(&self.keys).unwrap());
        }
        self.known = states.last().unwrap().known(None);
        states
    }

    fn grant_after(&self, access: &AccessState) -> SpaceGrant {
        let (member, key) = (self.endpoint, self.member.public_key().clone());
        let (role, root) = (GrantRole::Writer, &self.root);
        sign_space_grant(root, access, member, key, role, vec![], ISSUED, EXPIRES).unwrap()
    }
}

/// What the presence under `key` and the lease of a member with `grant` say at `now`: nothing,
/// that it can get keys or holds a lease (`Ok`), or why it cannot get keys.
fn said_of(
    f: &Fixture,
    key: &str,
    grant: Option<&SpaceGrant>,
    now: u64,
) -> [Option<std::result::Result<(), UndeliveredReason>>; 2] {
    let (none, authority) = (heads(&[]), f.authority(&[]));
    let told = |finding: Option<MemberFinding>| {
        finding.map(|finding| match finding {
            MemberFinding::Presence { .. } | MemberFinding::Lease { .. } => Ok(()),
            MemberFinding::Unusable(member) => Err(member.reason),
        })
    };
    let sealed = seal_record(
        &f.keys,
        PEER_PRESENCE_AAD,
        &presence(f, MID, grant.cloned()),
    );
    let presence = stored(sealed.unwrap(), MID);
    let lease = seal_record(&f.keys, LEASE_AAD, &f.lease(1, MID, grant.cloned()));
    let (lease, lease_key) = (
        stored(lease.unwrap(), MID),
        s3_keys::workspace_lease(&f.keys, &f.ws),
    );
    [
        told(read_presence(&authority, &none, key, &presence, now)),
        told(read_lease(&authority, &none, &lease_key, &lease, now).member),
    ]
}

#[test]
fn only_a_genuine_grant_can_show_that_a_member_needs_no_keys() {
    let f = Fixture::new();
    let key = s3_keys::peer_presence(&f.keys, &f.endpoint);
    let good = f.grant(GrantRole::Writer, &[]);
    let live = Some(Ok(()));
    assert_eq!(said_of(&f, &key, Some(&good), EXPIRES - 1), [live, live]);
    assert_eq!(said_of(&f, &key, Some(&good), EXPIRES), [None, None]);

    // Whoever can write to the bucket could hide a live member behind one of these.
    let unreadable = Some(Err(UndeliveredReason::Unreadable));
    let mut forged = good.clone();
    forged.expires_at = MID;
    let said = said_of(&f, &key, Some(&forged), MID);
    assert_eq!(said, [unreadable, unreadable]);
    let other = s3_keys::peer_presence(&f.keys, &IrohEndpointId::from_bytes([0x5B; 32]));
    let copied = said_of(&f, &other, Some(&good), EXPIRES);
    assert_eq!(copied, [unreadable, None]);
    // Without a grant nothing says how long the holder is a member.
    assert_eq!(said_of(&f, &key, None, MID), [unreadable, unreadable]);
}

#[test]
fn a_grant_made_after_an_unknown_access_record_is_reported_as_such() {
    let f = Fixture::new();
    let key = s3_keys::peer_presence(&f.keys, &f.endpoint);
    let none = heads(&[]);
    let hidden = next(&f.root, &none, &reading(&none, ISSUED, &[]), None).unwrap();
    let hidden = heads(&[hidden]).single(&f.keys).unwrap();
    let unknown = Some(Err(UndeliveredReason::UnknownKey));
    let grant = f.grant_after(&hidden);
    assert_eq!(grant.revocations, []);
    assert_eq!(said_of(&f, &key, Some(&grant), MID), [unknown, unknown]);
}

#[test]
fn a_record_counts_only_if_the_store_had_it_when_its_grant_was_revoked() {
    let mut f = Fixture::new();
    let before = f.grant(GrantRole::Writer, &[]);
    let states = f.revoke(&[MID, MID + 50]);
    let between = f.grant_after(&states[0]);
    let after = f.grant_after(&states[1]);
    assert_eq!((between.revocations.len(), after.revocations.len()), (1, 2));
    let authority = f.authority(&[]);
    for (grant, revoked_at) in [
        (&before, Some(MID)),
        (&between, Some(MID + 50)),
        (&after, None),
    ] {
        // Every timestamp is earlier than both revocations.
        let records = sealed_records(&f, MID - 10, grant);
        assert_eq!(records.len(), 7);
        for (kind, bytes, judge) in records {
            for at in [MID - 1, MID, MID + 1, MID + 49, MID + 50, MID + 51] {
                let result = judge(&authority, &stored(bytes.clone(), at));
                let accepted = revoked_at.is_none_or(|revoked_at| at <= revoked_at);
                assert_eq!(result.is_ok(), accepted, "{kind} at {at}: {result:?}");
                if let Err(err) = result {
                    let SpaceError::RecordTimeRejected { reason, .. } = err else {
                        panic!("{kind}: {err}");
                    };
                    let revoked_at = revoked_at.unwrap();
                    let expected = RecordTimeReason::Revoked {
                        time: at,
                        revoked_at,
                    };
                    assert_eq!(reason, expected, "{kind}");
                }
            }
        }
    }
}

#[test]
fn in_a_copied_bucket_the_records_own_time_is_compared_with_the_revocation() {
    let mut f = Fixture::new();
    let grant = f.grant(GrantRole::Writer, &[]);
    f.revoke(&[MID]);
    let window = [StoreCopyWindow {
        copied_after: MID + DAY,
        copied_before: MID + DAY + 100,
    }];
    let authority = f.authority(&window);
    for (dated, accepted) in [(MID - 1, true), (MID, true), (MID + 1, false)] {
        for (kind, bytes, judge) in sealed_records(&f, dated, &grant) {
            let result = judge(&authority, &stored(bytes, MID + DAY + 50));
            assert_eq!(result.is_ok(), accepted, "{kind} dated {dated}: {result:?}");
        }
    }
}

#[test]
fn an_attestation_must_be_stored_by_the_time_of_the_revocation() {
    let mut f = Fixture::new();
    let (key, cert) = f.cert(MID - 100, f.grant(GrantRole::Writer, &[&f.ws]));
    f.revoke(&[MID]);
    let authority = f.authority(&[]);
    let cert_key = s3_keys::commit_cert(&f.keys, &cert.cert_id);
    let bytes = seal_record(&f.keys, COMMIT_CERT_AAD, &cert).unwrap();
    let late = authority.commit_cert(&cert_key, &stored(bytes.clone(), MID + 1));
    assert!(late.is_err());
    let cert = authority.commit_cert(&cert_key, &stored(bytes, MID - 100));
    let cert = cert.unwrap();
    let payload = Blake3Digest::hash(b"payload");
    let att_key = s3_keys::commit_sig(&f.keys, &payload);
    for (at, accepted) in [(MID - 1, true), (MID, true), (MID + 1, false)] {
        let att = sign_commit_attestation(
            &key,
            f.root.space_id(),
            f.ws.clone(),
            1,
            cert.record().cert_id,
            CommitVcs::Git,
            payload,
            Blake3Digest::hash(b"sig"),
            None,
            MID - 50,
        );
        let bytes = seal_record(&f.keys, COMMIT_SIG_AAD, &att.unwrap()).unwrap();
        let result = authority.attestation(&att_key, &stored(bytes, at), &cert);
        assert_eq!(result.is_ok(), accepted, "stored at {at}: {result:?}");
    }
}

#[test]
fn a_change_to_the_new_fields_of_presences_and_credentials_breaks_their_signature() {
    let f = Fixture::new();
    let kem = || MlKem768KeyPair::generate().unwrap().encapsulation_key_b64();
    let presence = sign_peer_presence(
        &f.member,
        f.root.space_id(),
        f.endpoint,
        Some(f.grant(GrantRole::Writer, &[])),
        None,
        vec![],
        vec![],
        KeyId::FIRST,
        kem(),
        None,
        MID,
    );
    let presence = presence.unwrap();
    let key = s3_keys::peer_presence(&f.keys, &f.endpoint);
    let judge = |presence: &PeerPresence| {
        let bytes = seal_record(&f.keys, PEER_PRESENCE_AAD, presence).unwrap();
        let judged = f.authority(&[]).peer_presence(&key, &stored(bytes, MID));
        judged.is_ok()
    };
    assert!(judge(&presence));
    let mut changed = presence.clone();
    changed.key_id = KeyId::from_bytes([1; 16]);
    assert!(!judge(&changed));
    let mut changed = presence;
    changed.mlkem768_encaps_key_b64 = kem();
    assert!(!judge(&changed));

    let (root, id) = (&f.root, f.root.space_id());
    let mut sealed = seal_credentials(&f.keys, root, id, 1, EXPIRES, b"packet").unwrap();
    assert_eq!(sealed.key_id, KeyId::FIRST);
    let open =
        |sealed: &SealedCredentials| open_credentials(&f.keys, root.public_key(), sealed, MID);
    assert_eq!(open(&sealed).unwrap().as_slice(), b"packet");
    sealed.key_id = KeyId::from_bytes([1; 16]);
    // The signature is checked before the key is looked for.
    let refused = open(&sealed).unwrap_err();
    assert!(
        matches!(refused, SpaceError::SignatureInvalid { .. }),
        "{refused}"
    );
}

#[test]
fn root_signed_bytes_cannot_be_stored_again_as_new_and_keys_must_match() {
    let f = Fixture::new();
    let authority = f.authority(&[]);
    let key = s3_keys::workspace_lease(&f.keys, &f.ws);
    let bytes = seal_record(&f.keys, LEASE_AAD, &f.lease(1, MID, None)).unwrap();
    assert!(authority.lease(&key, &stored(bytes.clone(), MID)).is_ok());
    let again = authority.lease(&key, &stored(bytes.clone(), MID + 301));
    assert!(matches!(again, Err(SpaceError::RecordTimeRejected { .. })));

    let other = WorkspaceName::new("agent-2").unwrap();
    let other_key = s3_keys::workspace_lease(&f.keys, &other);
    let moved = authority.lease(&other_key, &stored(bytes.clone(), MID));
    assert!(matches!(moved, Err(SpaceError::Validation { .. })));

    let window = [StoreCopyWindow {
        copied_after: MID + DAY,
        copied_before: MID + DAY,
    }];
    let copied = f.authority(&window);
    assert!(copied
        .lease(&key, &stored(bytes.clone(), MID + DAY))
        .is_ok());
    assert!(copied.lease(&key, &stored(bytes, MID + DAY + 1)).is_err());
}

#[test]
fn an_attestation_may_be_stored_until_300_seconds_after_its_certificate_expires() {
    let f = Fixture::new();
    let (key, cert) = f.cert(MID, f.grant(GrantRole::Writer, &[&f.ws]));
    let authority = f.authority(&[]);
    let cert_key = s3_keys::commit_cert(&f.keys, &cert.cert_id);
    let cert_bytes = seal_record(&f.keys, COMMIT_CERT_AAD, &cert).unwrap();
    let cert: Accepted<CommitSigningCert> = authority
        .commit_cert(&cert_key, &stored(cert_bytes, MID))
        .unwrap();
    let payload = Blake3Digest::hash(b"payload");
    let att_key = s3_keys::commit_sig(&f.keys, &payload);
    let judge = |created_at: u64, stored_at: u64| {
        let att = sign_commit_attestation(
            &key,
            f.root.space_id(),
            f.ws.clone(),
            1,
            cert.record().cert_id,
            CommitVcs::Git,
            payload,
            Blake3Digest::hash(b"sig"),
            None,
            created_at,
        )
        .unwrap();
        let bytes = seal_record(&f.keys, COMMIT_SIG_AAD, &att).unwrap();
        authority.attestation(&att_key, &stored(bytes, stored_at), &cert)
    };
    assert!(judge(MID, MID).is_ok());
    assert!(judge(MID, EXPIRES + 299).is_ok());
    assert!(judge(MID, EXPIRES + 300).is_ok());
    assert!(judge(MID, EXPIRES + 301).is_err());
    assert!(judge(EXPIRES - 1, EXPIRES).is_ok());
    assert!(judge(EXPIRES, EXPIRES).is_err());
    assert!(judge(MID - 1, MID).is_err());
    assert!(judge(MID + 300, MID).is_ok());
    assert!(judge(MID + 301, MID).is_err());
}

#[test]
fn shared_slices_need_a_writer_grant_without_workspaces() {
    let f = Fixture::new();
    let scoped = f.grant(GrantRole::Writer, &[&f.ws]);
    let reader = f.grant(GrantRole::Reader, &[]);
    let writer = f.grant(GrantRole::Writer, &[]);
    let authority = f.authority(&[]);
    let (id, root_pk) = (f.root.space_id(), f.root.public_key());
    for (grant, accepted) in [(&scoped, false), (&reader, false), (&writer, true)] {
        for (kind, bytes, judge) in sealed_records(&f, MID, grant) {
            if kind == "slice-root" || kind == "op-head" {
                let result = judge(&authority, &stored(bytes, MID));
                assert_eq!(result.is_ok(), accepted, "{kind}: {result:?}");
                if let Err(err) = result {
                    assert!(matches!(err, SpaceError::Unauthorized { .. }));
                }
            }
        }
        let header = f.header(SliceKind::UnionCas, None, 0, MID, grant.clone());
        let root_bytes = {
            let digest = Blake3Digest::hash(b"snapshot");
            let some = Some(writer.clone());
            let kind = SliceKind::UnionCas;
            let first = RootPosition::new(1, digest);
            let root = sign_slice_root(&f.member, id, kind, first, MID, f.endpoint, some);
            seal_record(&f.keys, SLICE_ROOT_AAD, &root.unwrap()).unwrap()
        };
        let root = authority
            .slice_root("roots/union_cas.sealed", &stored(root_bytes, MID))
            .unwrap();
        let named = NamedSnapshot::from(&root);
        let result = verify_snapshot_header(&header, &named, &id, root_pk, None);
        assert_eq!(result.is_ok(), accepted, "{result:?}");
        // The snapshot of one slice cannot stand in for that of another.
        let coord = f.header(SliceKind::Coord, None, 0, MID, writer.clone());
        assert!(verify_snapshot_header(&coord, &named, &id, root_pk, None).is_err());
    }
}

#[test]
fn a_snapshot_header_must_match_the_record_that_names_it() {
    let f = Fixture::new();
    let other = WorkspaceName::new("agent-2").unwrap();
    let grant = f.grant(GrantRole::Writer, &[]);
    let (id, root_pk) = (f.root.space_id(), f.root.public_key());
    let mark = LeaseMark {
        epoch: 5,
        updated_at: MID,
        root_snapshot: Blake3Digest::hash(b"snapshot"),
    };
    let named = NamedSnapshot::from_mark(&f.ws, &mark);
    let leased = SliceKind::LeasedWorkspace;
    let check = |slice, ws: Option<&WorkspaceName>, epoch, at| {
        let header = f.header(slice, ws, epoch, at, grant.clone());
        let record = stored(Vec::new(), at);
        let time = RecordTime::stored("snapshots/x.snap", &record, &[]);
        let judged = Some((f.known.revocations(), &time));
        assert!(verify_snapshot_header(&header, &named, &id, root_pk, None).is_err());
        verify_snapshot_header(&header, &named, &id, root_pk, judged)
    };
    assert!(check(leased, Some(&f.ws), 5, MID).is_ok());
    assert!(check(leased, Some(&f.ws), 1, MID).is_ok());
    assert!(check(leased, Some(&f.ws), 6, MID).is_err());
    assert!(check(leased, Some(&other), 5, MID).is_err());
    assert!(check(SliceKind::Coord, None, 0, MID).is_err());
    assert!(check(leased, Some(&f.ws), 5, EXPIRES - 1).is_ok());
    assert!(check(leased, Some(&f.ws), 5, EXPIRES).is_err());
}

struct Leases {
    f: Fixture,
    clock: Arc<FakeClock>,
    store: InMemoryObjectStore,
    marks: InMemoryLeaseMarks,
}

impl Leases {
    fn new() -> Self {
        let clock = Arc::new(FakeClock::new(MID));
        Self {
            f: Fixture::new(),
            store: InMemoryObjectStore::new(Arc::clone(&clock) as Arc<dyn Clock>),
            clock,
            marks: InMemoryLeaseMarks::new(),
        }
    }

    fn manager<'a>(&'a self, marks: &'a InMemoryLeaseMarks) -> WorkspaceLeaseManager<'a> {
        WorkspaceLeaseManager::new(self.f.authority(&[]), &self.store, marks)
    }

    fn key(&self) -> String {
        s3_keys::workspace_lease(&self.f.keys, &self.f.ws)
    }

    async fn start(&self) -> FlushStart {
        FlushStart::sample(&self.store, &self.f.known, &self.f.ws)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_lease_survives_its_writers_grant_and_flushes_in_one_second_stay_ordered() {
    let t = Leases::new();
    let mgr = t.manager(&t.marks);
    let grant = t.f.grant(GrantRole::Writer, &[&t.f.ws]);
    let (mode, vcs) = (LeaseMode::Strict, VcsMode::Git);
    let digest = |n: u8| Blake3Digest::from_bytes([n; 32]);
    let some = Some(grant.clone());
    let first = mgr
        .create_initial(
            &t.f.member,
            some,
            &t.f.ws,
            Some(t.f.endpoint),
            mode,
            vcs,
            digest(1),
        )
        .await
        .unwrap();

    let reader_marks = InMemoryLeaseMarks::new();
    let reader = t.manager(&reader_marks);
    let mut held = HeldLease::new(first.clone());
    for n in 2..4 {
        let some = Some(grant.clone());
        let start = t.start().await;
        let flushed = mgr.flush(&t.f.member, some, &held, digest(n), &start).await;
        let FlushOutcome::Flushed { lease } = flushed.unwrap() else {
            panic!("flush was fenced");
        };
        assert_eq!(lease.lease().updated_at, held.lease().updated_at + 1);
        // A reader that saved the previous lease accepts this one.
        assert_eq!(reader.fetch(&t.f.ws).await.unwrap().unwrap(), *lease);
        held.go_on_from(*lease);
    }

    // A year later the grant has long expired; the lease is still readable, the grant is not.
    t.clock.set(MID + 365 * DAY);
    let read = mgr.fetch(&t.f.ws).await.unwrap().unwrap();
    assert_eq!(read.lease().root_snapshot, digest(3));
    let start = t.start().await;
    let late = mgr
        .flush(&t.f.member, Some(grant), &held, digest(4), &start)
        .await;
    assert!(matches!(late, Err(SpaceError::GrantExpired { .. })));
}

#[tokio::test]
async fn an_older_or_missing_lease_is_refused_and_nothing_is_written() {
    let t = Leases::new();
    let mgr = t.manager(&t.marks);
    let digest = |n: u8| Blake3Digest::from_bytes([n; 32]);
    let (mode, vcs, ep) = (LeaseMode::Strict, VcsMode::Git, t.f.endpoint);
    let root = &t.f.root;
    let first = mgr
        .create_initial(root, None, &t.f.ws, Some(ep), mode, vcs, digest(1))
        .await
        .unwrap();
    let old = t.store.get(&t.key()).await.unwrap().unwrap().bytes;
    let start = t.start().await;
    let flushed = mgr
        .flush(
            root,
            None,
            &HeldLease::new(first.clone()),
            digest(2),
            &start,
        )
        .await
        .unwrap();
    let FlushOutcome::Flushed { lease: held } = flushed else {
        panic!("flush was fenced");
    };
    // The mark waits for the confirmation.
    assert_eq!(t.marks.mark(&t.f.ws).unwrap(), Some(first.mark()));
    mgr.save_mark(&held);
    let mark = held.mark();
    let held = HeldLease::new(*held);

    // The first flush of the same epoch is put back.
    let any = PutCondition::Unconditional;
    t.store.put(&t.key(), old, any).await.unwrap();
    let before = t.store.list("").await.unwrap();
    let refused = mgr.fetch(&t.f.ws).await.unwrap_err();
    let command = format!("`kleya space recover team --ws agent-1 --mark {mark}`");
    assert!(refused.to_string().contains(&command), "{refused}");
    let flush = mgr.flush(root, None, &held, digest(3), &start).await;
    assert!(matches!(flush, Err(SpaceError::LeaseRolledBack { .. })));
    let attach = mgr.attach(root, None, &t.f.ws, ep, mode, true).await;
    assert!(matches!(attach, Err(SpaceError::LeaseRolledBack { .. })));
    assert_eq!(t.store.list("").await.unwrap(), before);

    // The lease is gone altogether.
    t.store.delete(&t.key()).await.unwrap();
    let flush = mgr.flush(root, None, &held, digest(3), &start).await;
    assert!(matches!(
        flush,
        Err(SpaceError::LeaseRolledBack { found: None, .. })
    ));
    let create = mgr
        .create_initial(root, None, &t.f.ws, Some(ep), mode, vcs, digest(1))
        .await;
    assert!(matches!(
        create,
        Err(SpaceError::LeaseRolledBack { found: None, .. })
    ));
    assert_eq!(t.store.list("").await.unwrap(), Vec::new());
}

#[tokio::test]
async fn a_mark_that_cannot_be_saved_stops_a_read_but_not_a_finished_write() {
    let t = Leases::new();
    let mgr = t.manager(&t.marks);
    let digest = Blake3Digest::from_bytes([1; 32]);
    let (mode, vcs) = (LeaseMode::Strict, VcsMode::Git);
    t.marks.set_fail_saves(true);
    let created = mgr
        .create_initial(&t.f.root, None, &t.f.ws, None, mode, vcs, digest)
        .await
        .unwrap();
    assert!(t.marks.mark(&t.f.ws).unwrap().is_none());
    let attach = mgr
        .attach(&t.f.root, None, &t.f.ws, t.f.endpoint, mode, false)
        .await;
    assert!(matches!(attach, Err(SpaceError::Io(_))));
    let object = t.store.get(&t.key()).await.unwrap().unwrap();
    assert_eq!(object.etag, created.etag());
}

#[tokio::test]
async fn a_refused_lease_stays_refused_until_the_store_time_is_trustworthy() {
    let t = Leases::new();
    let mgr = t.manager(&t.marks);
    let far_ahead = t.f.lease(1, MID + 10 * 365 * DAY, None);
    let bytes = seal_record(&t.f.keys, LEASE_AAD, &far_ahead).unwrap();
    let any = PutCondition::Unconditional;
    t.store.put(&t.key(), bytes, any.clone()).await.unwrap();
    let refused = mgr.fetch(&t.f.ws).await;
    assert!(matches!(
        refused,
        Err(SpaceError::RecordTimeRejected { .. })
    ));

    let bytes = seal_record(&t.f.keys, LEASE_AAD, &t.f.lease(1, MID, None)).unwrap();
    t.store.put(&t.key(), bytes, any).await.unwrap();
    t.store.set_multipart(&t.key(), true).unwrap();
    let multipart = mgr.fetch(&t.f.ws).await;
    assert!(matches!(
        multipart,
        Err(SpaceError::RecordTimeRejected {
            reason: RecordTimeReason::Multipart,
            ..
        })
    ));
    t.store.set_multipart(&t.key(), false).unwrap();
    assert!(mgr.fetch(&t.f.ws).await.unwrap().is_some());
}

#[tokio::test]
async fn a_git_lock_ages_by_store_time_whatever_it_says() {
    let t = Leases::new();
    let f = &t.f;
    let locks = GitRefLockManager::new(f.authority(&[]), &t.store);
    let any = PutCondition::Unconditional;
    let lock = |acquired_at: u64, expires_at: u64| {
        let (id, ws) = (f.root.space_id(), f.ws.clone());
        let lock = sign_git_ref_lock(&f.root, id, f.endpoint, ws, acquired_at, expires_at, None);
        seal_record(&f.keys, GIT_LOCK_AAD, &lock.unwrap()).unwrap()
    };
    let cases = [
        ("ordinary", lock(MID, MID + 15)),
        ("distant expiry", lock(MID, MID + 10 * 365 * DAY)),
        (
            "dated ten years ahead",
            lock(MID + 3650 * DAY, MID + 3651 * DAY),
        ),
        ("cannot be opened", b"not a lock".to_vec()),
    ];
    for multipart in [false, true] {
        for (name, bytes) in &cases {
            for (age, replaceable) in [(14, false), (15, true), (16, true)] {
                t.clock.set(MID);
                let key = s3_keys::git_lock();
                t.store.put(key, bytes.clone(), any.clone()).await.unwrap();
                t.store.set_multipart(key, multipart).unwrap();
                t.clock.set(MID + age);
                let result = locks.acquire(&f.root, None, f.endpoint, &f.ws).await;
                assert_eq!(result.is_ok(), replaceable, "{name} at {age} s");
                if let Ok(held) = result {
                    let taken = held.lock();
                    assert_eq!(taken.acquired_at, MID + age, "{name}");
                    assert_eq!(taken.expires_at, MID + age + 15);
                }
            }
        }
    }
}

#[tokio::test]
async fn a_verified_git_lock_can_end_early_and_an_expired_grant_cannot_take_one() {
    let t = Leases::new();
    let f = &t.f;
    let locks = GitRefLockManager::new(f.authority(&[]), &t.store);
    let (id, ws) = (f.root.space_id(), f.ws.clone());
    let short = sign_git_ref_lock(&f.root, id, f.endpoint, ws, MID, MID + 5, None).unwrap();
    let bytes = seal_record(&f.keys, GIT_LOCK_AAD, &short).unwrap();
    let any = PutCondition::Unconditional;
    t.store.put(s3_keys::git_lock(), bytes, any).await.unwrap();
    t.clock.set(MID + 4);
    let early = locks.acquire(&f.root, None, f.endpoint, &f.ws).await;
    assert!(matches!(early, Err(SpaceError::Conflict { .. })));
    t.clock.set(MID + 5);
    let taken = locks.acquire(&f.root, None, f.endpoint, &f.ws).await;
    let taken = taken.unwrap();

    // The writer goes by the store's time; its own clock is not consulted at all.
    t.clock.set(EXPIRES);
    let grant = f.grant(GrantRole::Writer, &[&f.ws]);
    let late = locks
        .acquire(&f.member, Some(grant.clone()), f.endpoint, &f.ws)
        .await;
    assert!(matches!(late, Err(SpaceError::GrantExpired { .. })));
    let renewed = locks.renew(&f.member, Some(grant), &taken).await;
    assert!(matches!(renewed, Err(SpaceError::GrantExpired { .. })));
    let stored = t.store.get(s3_keys::git_lock()).await.unwrap().unwrap();
    assert_eq!(stored.etag, taken.etag());
}

/// What becomes of a read after a `PUT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadBack {
    Works,
    Fails,
    Hangs,
}

/// Store whose `PUT` never answers, or reports a conflict with its own first attempt.
struct UnclearPut {
    inner: InMemoryObjectStore,
    stores: bool,
    answers: bool,
    read_back: ReadBack,
    was_put: AtomicBool,
}

impl UnclearPut {
    fn new(stores: bool, answers: bool, read_back: ReadBack) -> Self {
        Self {
            inner: InMemoryObjectStore::new(Arc::new(FakeClock::new(MID))),
            stores,
            answers,
            read_back,
            was_put: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl ObjectStore for UnclearPut {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.inner.get(key).await
    }
    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        match self.read_back {
            _ if !self.was_put.load(Ordering::SeqCst) => {}
            ReadBack::Works => {}
            ReadBack::Fails => return Err(SpaceError::storage("test", "connection cut")),
            ReadBack::Hangs => std::future::pending().await,
        }
        self.inner.get_record(key).await
    }
    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.inner.get_if_changed(key, etag).await
    }
    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.inner.get_range(key, start, end).await
    }
    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.was_put.store(true, Ordering::SeqCst);
        if self.stores {
            self.inner.put(key, body, condition).await?;
        }
        if self.answers {
            return Err(SpaceError::PreconditionFailed {
                key: key.to_owned(),
            });
        }
        std::future::pending().await
    }
    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.inner.list(prefix).await
    }
}

#[tokio::test(start_paused = true)]
async fn an_unclear_put_counts_only_if_the_store_holds_the_same_record() {
    let f = Fixture::new();
    let digest = Blake3Digest::from_bytes([1; 32]);
    let (mode, vcs) = (LeaseMode::Strict, VcsMode::Git);
    for (stores, answers) in [(true, false), (false, false), (true, true), (false, true)] {
        let store = UnclearPut::new(stores, answers, ReadBack::Works);
        let marks = InMemoryLeaseMarks::new();
        let mgr = WorkspaceLeaseManager::new(f.authority(&[]), &store, &marks);
        let started = tokio::time::Instant::now();
        let result = mgr
            .create_initial(&f.root, None, &f.ws, None, mode, vcs, digest)
            .await;
        assert_eq!(started.elapsed().as_secs(), if answers { 0 } else { 60 });
        assert_eq!(result.is_ok(), stores, "{result:?}");
        assert_eq!(marks.mark(&f.ws).unwrap().is_some(), stores);
        if let Ok(lease) = result {
            assert_eq!(mgr.fetch(&f.ws).await.unwrap().unwrap(), lease);
        }
    }
}

/// `Ok` if the write counts, otherwise whether the error says that something else is stored.
async fn put_mine(
    store: &UnclearPut,
    condition: PutCondition,
) -> std::result::Result<String, bool> {
    let result = put_record(store, "key", b"mine".to_vec(), condition).await;
    result.map_err(|err| match err {
        SpaceError::PreconditionFailed { .. } => true,
        SpaceError::Storage { .. } => {
            assert!(err
                .to_string()
                .contains("it is not known whether 'key' was stored"));
            false
        }
        other => panic!("unexpected error {other}"),
    })
}

#[tokio::test(start_paused = true)]
async fn a_refused_put_is_a_refusal_only_if_the_store_shows_why() {
    let (absent, any) = (PutCondition::IfNoneMatchStar, PutCondition::Unconditional);
    let old = || PutCondition::IfMatch("old".into());

    // An empty bucket refuses an update, but not a new object: that one may still arrive.
    let empty = UnclearPut::new(false, true, ReadBack::Works);
    assert_eq!(put_mine(&empty, old()).await, Err(true));
    assert_eq!(put_mine(&empty, absent.clone()).await, Err(false));

    let taken = UnclearPut::new(false, true, ReadBack::Works);
    let theirs = taken.inner.put("key", b"theirs".to_vec(), any.clone());
    let theirs = PutCondition::IfMatch(theirs.await.unwrap());
    assert_eq!(put_mine(&taken, absent.clone()).await, Err(true));
    assert_eq!(put_mine(&taken, old()).await, Err(true));
    assert_eq!(put_mine(&taken, theirs).await, Err(false));
    assert_eq!(put_mine(&taken, any.clone()).await, Err(false));
    // A single request never leaves an object in several parts.
    taken.inner.set_multipart("key", true).unwrap();
    assert_eq!(put_mine(&taken, absent.clone()).await, Err(true));

    for read_back in [ReadBack::Works, ReadBack::Fails, ReadBack::Hangs] {
        for (stores, answers) in [(true, true), (true, false), (false, true), (false, false)] {
            let store = UnclearPut::new(stores, answers, read_back);
            if !stores {
                let theirs = store.inner.put("key", b"theirs".to_vec(), any.clone());
                theirs.await.unwrap();
            }
            let started = tokio::time::Instant::now();
            let result = put_mine(&store, absent.clone()).await;
            let context = format!("{stores} {answers} {read_back:?}: {result:?}");
            let waits = u64::from(!answers) + u64::from(read_back == ReadBack::Hangs);
            assert_eq!(started.elapsed().as_secs(), 60 * waits, "{context}");
            let sees = read_back == ReadBack::Works;
            assert_eq!(result.is_ok(), sees && stores, "{context}");
            assert_eq!(result == Err(true), sees && answers && !stores, "{context}");
        }
    }
}

/// Store on which another task saves a newer mark while a lease is being read.
struct RacingRead<'a> {
    inner: &'a InMemoryObjectStore,
    marks: &'a InMemoryLeaseMarks,
    ws: &'a WorkspaceName,
    newer: LeaseMark,
}

#[async_trait]
impl ObjectStore for RacingRead<'_> {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.inner.get(key).await
    }
    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        let read = self.inner.get_record(key).await;
        self.marks.save(self.ws, self.newer)?;
        read
    }
    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.inner.get_if_changed(key, etag).await
    }
    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.inner.get_range(key, start, end).await
    }
    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.inner.put(key, body, condition).await
    }
    async fn delete(&self, key: &str) -> Result<()> {
        self.inner.delete(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.inner.list(prefix).await
    }
}

#[tokio::test]
async fn a_lease_read_while_a_newer_one_is_marked_is_not_taken_for_an_older_one() {
    let t = Leases::new();
    let (mode, vcs) = (LeaseMode::Strict, VcsMode::Git);
    let digest = Blake3Digest::from_bytes([1; 32]);
    let created = t
        .manager(&t.marks)
        .create_initial(&t.f.root, None, &t.f.ws, None, mode, vcs, digest)
        .await
        .unwrap();
    let newer = LeaseMark {
        epoch: 2,
        ..created.mark()
    };
    let racing = RacingRead {
        inner: &t.store,
        marks: &t.marks,
        ws: &t.f.ws,
        newer,
    };
    let mgr = WorkspaceLeaseManager::new(t.f.authority(&[]), &racing, &t.marks);
    assert_eq!(mgr.fetch(&t.f.ws).await.unwrap().unwrap(), created);
    // The older mark is not saved over the newer one, which counts from now on.
    assert_eq!(t.marks.mark(&t.f.ws).unwrap(), Some(newer));
    let refused = mgr.fetch(&t.f.ws).await;
    assert!(matches!(refused, Err(SpaceError::LeaseRolledBack { .. })));
}

#[tokio::test]
async fn a_flush_goes_on_from_this_hosts_own_newer_lease_and_from_no_other() {
    let t = Leases::new();
    let mgr = t.manager(&t.marks);
    let (mode, vcs) = (LeaseMode::Strict, VcsMode::Git);
    let digest = |n: u8| Blake3Digest::from_bytes([n; 32]);
    let (root, ep) = (&t.f.root, t.f.endpoint);
    let held = mgr
        .create_initial(root, None, &t.f.ws, Some(ep), mode, vcs, digest(1))
        .await
        .unwrap();
    let held = HeldLease::new(held);
    assert_eq!(mgr.check_held(&held).await.unwrap(), *held.accepted());

    let start = FlushStart::sample(&t.store, &t.f.known, &t.f.ws)
        .await
        .unwrap();
    let flushed = mgr.flush(root, None, &held, digest(2), &start).await;
    let FlushOutcome::Flushed { lease } = flushed.unwrap() else {
        panic!("flush was fenced");
    };
    // The mark is saved once the flush is confirmed, and not by finding the lease.
    assert_eq!(mgr.check_held(&held).await.unwrap(), *lease);
    assert_eq!(t.marks.mark(&t.f.ws).unwrap(), Some(held.accepted().mark()));

    let (first, held) = (held, HeldLease::new((*lease).clone()));
    // The same epoch written with another key is not this host's flush.
    let grant = t.f.grant(GrantRole::Writer, &[&t.f.ws]);
    let foreign = t.f.lease(1, MID + 9, Some(grant));
    let bytes = seal_record(&t.f.keys, LEASE_AAD, &foreign).unwrap();
    let any = PutCondition::Unconditional;
    t.store.put(&t.key(), bytes, any).await.unwrap();
    assert_eq!(mgr.check_held(&held).await.unwrap(), *lease);

    // An own update that was put back after this host had accepted a newer one does not count.
    let newer = LeaseMark {
        updated_at: lease.mark().updated_at + 1,
        ..lease.mark()
    };
    let marks = InMemoryLeaseMarks::new();
    marks.save(&t.f.ws, newer).unwrap();
    let put_back = seal_record(&t.f.keys, LEASE_AAD, lease.lease()).unwrap();
    let any = PutCondition::Unconditional;
    t.store.put(&t.key(), put_back, any).await.unwrap();
    let refused = t.manager(&marks).check_held(&first).await;
    let refused = refused.unwrap_err();
    assert!(
        matches!(refused, SpaceError::LeaseRolledBack { .. }),
        "{refused}"
    );

    // A higher epoch fences the flush later.
    let taken = mgr
        .attach(root, None, &t.f.ws, ep, mode, true)
        .await
        .unwrap();
    assert_eq!(taken.lease().epoch, 2);
    assert_eq!(mgr.check_held(&held).await.unwrap(), *lease);
}

/// A daemon goes on from the lease with which it took back a workspace that it had released, and
/// from no other later lease, even one with its own holder and key.
#[tokio::test]
async fn only_a_lease_that_took_the_same_tree_back_is_this_hosts_own_later_one() {
    let t = Leases::new();
    let mgr = t.manager(&t.marks);
    let (mode, vcs) = (LeaseMode::Strict, VcsMode::Git);
    let digest = |n: u8| Blake3Digest::from_bytes([n; 32]);
    let (root, ep) = (&t.f.root, t.f.endpoint);
    let held = mgr
        .create_initial(root, None, &t.f.ws, Some(ep), mode, vcs, digest(1))
        .await
        .unwrap();
    let mut held = HeldLease::new(held);
    let first = held.lease().epoch;
    // It is about to take the workspace back from its release, two epochs later.
    held.note(first + 2, root.public_key());
    let other = IrohEndpointId::from_bytes([0xEE; 32]);
    let cases = [
        (2, ep, 1, true),
        (2, ep, 9, false),
        (2, other, 1, false),
        (1, ep, 1, false),
        (3, ep, 1, false),
    ];
    for (advanced, holder, tree, is_own) in cases {
        let later = sign_workspace_lease(
            root,
            root.space_id(),
            t.f.ws.clone(),
            Some(holder),
            Some(root.public_key().clone()),
            first + advanced,
            mode,
            vcs,
            digest(tree),
            held.lease().updated_at + 1,
            None,
        )
        .unwrap();
        let bytes = seal_record(&t.f.keys, LEASE_AAD, &later).unwrap();
        let any = PutCondition::Unconditional;
        t.store.put(&t.key(), bytes, any).await.unwrap();
        let context = format!("{advanced} epochs later, tree {tree}, {holder:?}");
        // Finding the lease of another holder raises the mark, which the next case must not see.
        let marks = InMemoryLeaseMarks::new();
        let mgr = t.manager(&marks);
        let found = mgr.check_held(&held).await.unwrap();
        assert_eq!(found != *held.accepted(), is_own, "{context}");
        let current = mgr.current(&held).await.unwrap();
        let expected = matches!(current, CurrentLease::Own(own) if own == found);
        assert_eq!(expected, is_own, "{context}");
    }
}

/// The body that hosts from before format 2 sign.
#[derive(serde::Serialize)]
struct EarlierPresence<'a> {
    space_id: &'a SpaceId,
    endpoint_id: &'a IrohEndpointId,
    member_public_key: &'a HybridSigningPublicKey,
    grant: &'a Option<SpaceGrant>,
    relay_url: Option<String>,
    direct_addrs: &'a [String],
    leased_workspaces: &'a [WorkspaceName],
    key_id: &'a KeyId,
    mlkem768_encaps_key_b64: &'a str,
    updated_at: u64,
}

#[test]
fn a_presence_of_an_earlier_host_still_verifies() {
    let f = Fixture::new();
    let mut presence = presence(&f, MID, Some(f.grant(GrantRole::Writer, &[])));
    let body = EarlierPresence {
        space_id: &presence.space_id,
        endpoint_id: &presence.endpoint_id,
        member_public_key: &presence.member_public_key,
        grant: &presence.grant,
        relay_url: None,
        direct_addrs: &[],
        leased_workspaces: &[],
        key_id: &presence.key_id,
        mlkem768_encaps_key_b64: &presence.mlkem768_encaps_key_b64,
        updated_at: presence.updated_at,
    };
    let body = canonical_cbor(&body).unwrap();
    presence.signature = f.member.sign_record("peer-presence", &body).unwrap();
    assert!(accepts_presence(&f, &presence).is_ok());
    // An earlier host refuses fields that it does not know, so they are not there without a value.
    let stored = serde_json::to_value(&presence).unwrap();
    assert!(stored.get("revision").is_none() && stored.get("format").is_none());
}

fn accepts_presence(f: &Fixture, presence: &PeerPresence) -> Result<()> {
    let key = s3_keys::peer_presence(&f.keys, &f.endpoint);
    let bytes = seal_record(&f.keys, PEER_PRESENCE_AAD, presence).unwrap();
    let judged = f.authority(&[]).peer_presence(&key, &stored(bytes, MID));
    judged.map(|_| ())
}

fn presence_of(f: &Fixture, revision: &str, format: u32) -> Result<PeerPresence> {
    sign_peer_presence(
        &f.member,
        f.root.space_id(),
        f.endpoint,
        Some(f.grant(GrantRole::Writer, &[])),
        None,
        vec![],
        vec![],
        KeyId::FIRST,
        MlKem768KeyPair::generate().unwrap().encapsulation_key_b64(),
        Some(HostBuild {
            revision: revision.to_owned(),
            format,
        }),
        MID,
    )
}

#[test]
fn the_build_in_a_presence_is_signed_and_has_limits() {
    let f = Fixture::new();
    for length in [1, PEER_REVISION_BYTES_MAX - 1, PEER_REVISION_BYTES_MAX] {
        let presence = presence_of(&f, &"r".repeat(length), 1).unwrap();
        assert!(accepts_presence(&f, &presence).is_ok(), "{length}");
    }
    let good = presence_of(&f, "0a1b2c3d4e5f", u32::MAX).unwrap();
    assert_eq!(good.revision.as_deref(), Some("0a1b2c3d4e5f"));
    assert_eq!(good.format, Some(u32::MAX));

    let too_long = "r".repeat(PEER_REVISION_BYTES_MAX + 1);
    for (revision, format) in [
        ("", 2),
        (&*too_long, 2),
        ("a b", 2),
        ("a\nb", 2),
        ("\u{1b}[2J", 2),
        ("r\u{e9}v", 2),
        ("a", 0),
    ] {
        let refused = presence_of(&f, revision, format);
        assert!(matches!(refused, Err(SpaceError::Validation { .. })));
        // Another program could store it, whatever this one refuses to sign.
        let mut stored = good.clone();
        stored.revision = Some(revision.to_owned());
        stored.format = Some(format);
        let refused = accepts_presence(&f, &stored);
        assert!(matches!(refused, Err(SpaceError::Validation { .. })));
    }

    for (revision, format) in [
        (Some("other"), good.format),
        (None, good.format),
        (good.revision.as_deref(), Some(2)),
        (good.revision.as_deref(), None),
    ] {
        let mut changed = good.clone();
        changed.revision = revision.map(str::to_owned);
        changed.format = format;
        assert!(accepts_presence(&f, &changed).is_err(), "{changed:?}");
    }
}
