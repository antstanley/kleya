//! Roots of the shared slices and records of `jj` operation heads: what counts, what a host may
//! replace, and what it has to confirm.

#![allow(clippy::unwrap_used, clippy::panic)]

use space_core::{
    access::KnownAccess,
    authority::{AcceptedRoot, RecordAuthority},
    crypto::{s3_keys, sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys},
    fakes::{first_access, FakeClock, InMemoryLeaseMarks, InMemoryObjectStore},
    limits::FLUSH_COMMIT_SECONDS_MAX,
    model::{
        Blake3Digest, GrantRole, IrohEndpointId, KeyId, OpId, RootMark, RootMarks, SharedSlice,
        SpaceGrant, SpaceName, WorkspaceName,
    },
    op_heads::OpHeadManager,
    ports::{ObjectStore, PutCondition, RootMarkStore},
    shared::RootPosition,
    slice_roots::{PublicationStart, RootDraft, RootStanding, SliceRootManager, StoredRoot},
    SpaceError,
};
use std::sync::Arc;

const START: u64 = 1_760_000_000;
const DAY: u64 = 86_400;
const SLICE: SharedSlice = SharedSlice::Coord;

struct Fixture {
    root: HybridSigningKeyPair,
    member: HybridSigningKeyPair,
    endpoint: IrohEndpointId,
    keys: SpaceDomainKeys,
    known: KnownAccess,
    name: SpaceName,
    clock: Arc<FakeClock>,
    store: InMemoryObjectStore,
}

impl Fixture {
    fn new() -> Self {
        let keys = SpaceDomainKeys::derive_from_master(&[0x77; 32], KeyId::FIRST);
        let clock = Arc::new(FakeClock::new(START));
        Self {
            root: HybridSigningKeyPair::generate().unwrap(),
            member: HybridSigningKeyPair::generate().unwrap(),
            endpoint: IrohEndpointId::from_bytes([0x5A; 32]),
            known: first_access(&keys).known(None),
            keys,
            name: SpaceName::new("team").unwrap(),
            store: InMemoryObjectStore::new(clock.clone()),
            clock,
        }
    }

    fn authority(&self) -> RecordAuthority<'_> {
        RecordAuthority {
            space_id: self.root.space_id(),
            space_name: &self.name,
            root_public_key: self.root.public_key(),
            keys: &self.keys,
            store_copies: &[],
            access: &self.known,
        }
    }

    fn roots<'a>(&'a self, marks: &'a InMemoryLeaseMarks) -> SliceRootManager<'a> {
        SliceRootManager::new(self.authority(), &self.store, marks)
    }

    fn grant(&self, workspaces: Vec<WorkspaceName>) -> SpaceGrant {
        let access = first_access(&self.keys);
        let member = self.member.public_key().clone();
        let role = GrantRole::Writer;
        let until = START + 30 * DAY;
        sign_space_grant(
            &self.root,
            &access,
            self.endpoint,
            member,
            role,
            workspaces,
            START,
            until,
        )
        .unwrap()
    }

    async fn start(&self) -> PublicationStart {
        let start = PublicationStart::sample(&self.store, &self.known).await;
        start.unwrap()
    }

    fn draft<'d>(
        &'d self,
        position: RootPosition,
        replaced: Option<&'d AcceptedRoot>,
        condition: PutCondition,
    ) -> RootDraft<'d> {
        RootDraft {
            signer: &self.member,
            grant: Some(self.grant(Vec::new())),
            author: self.endpoint,
            slice: SLICE,
            position,
            replaced: replaced.map(AcceptedRoot::root),
            condition,
        }
    }

    /// Write root `seq` over whatever is there.
    async fn write(&self, seq: u64) -> AcceptedRoot {
        let marks = InMemoryLeaseMarks::new();
        let position = RootPosition::new(seq, digest(seq));
        let draft = self.draft(position, None, PutCondition::Unconditional);
        let written = self.roots(&marks).write(self.start().await, draft).await;
        written.unwrap()
    }

    /// The stored root, judged by a host with `mark`.
    async fn judge(&self, mark: Option<RootMark>) -> StoredRoot {
        let marks = InMemoryLeaseMarks::new();
        self.roots(&marks).judge(SLICE, mark).await.unwrap()
    }
}

fn digest(seq: u64) -> Blake3Digest {
    Blake3Digest::hash(&seq.to_be_bytes())
}

fn mark(seq: u64, updated_at: u64) -> RootMark {
    RootMark {
        seq,
        updated_at,
        root_snapshot: digest(seq),
    }
}

#[tokio::test]
async fn a_root_replaces_only_what_was_read_and_raises_the_mark_once_confirmed() {
    let f = Fixture::new();
    let marks = InMemoryLeaseMarks::new();
    let roots = f.roots(&marks);
    let found = roots.read(SLICE).await.unwrap();
    assert!(found.is_missing() && found.condition() == PutCondition::IfNoneMatchStar);

    let start = f.start().await;
    let first = f.draft(RootPosition::new(1, digest(1)), None, found.condition());
    let first = roots.write(start, first).await.unwrap();
    assert_eq!(marks.root_mark(SLICE).unwrap(), None);
    let snap = vec![s3_keys::snapshot(&digest(1))];
    // The snapshot has gone, so the root does not count as written.
    let gone = roots.confirm(start, SLICE, &first, &snap).await;
    assert!(matches!(
        gone,
        Err(SpaceError::PublicationIncomplete { slice: SLICE, .. })
    ));
    assert_eq!(marks.root_mark(SLICE).unwrap(), None);
    let any = PutCondition::Unconditional;
    f.store.put(&snap[0], vec![1], any).await.unwrap();
    roots.confirm(start, SLICE, &first, &snap).await.unwrap();
    assert_eq!(marks.root_mark(SLICE).unwrap(), Some(first.mark()));

    // Another host replaces it, and a write over the first one is refused.
    let over_first = || PutCondition::IfMatch(first.etag().to_owned());
    let second = f.draft(RootPosition::new(2, digest(2)), Some(&first), over_first());
    let second = roots.write(start, second).await.unwrap();
    // One second may have several roots, which their numbers put in order.
    assert!(second.root().updated_at >= first.root().updated_at);
    let late = f.draft(RootPosition::new(2, digest(3)), Some(&first), over_first());
    let late = roots.write(start, late).await;
    assert!(
        matches!(late, Err(SpaceError::PreconditionFailed { .. })),
        "{late:?}"
    );
    let current = roots.read(SLICE).await.unwrap();
    assert_eq!(current.accepted(), Some(&second));
    assert_eq!(marks.root_mark(SLICE).unwrap(), Some(second.mark()));
}

#[tokio::test]
async fn a_publication_ends_at_the_time_limit_of_a_flush() {
    let f = Fixture::new();
    let marks = InMemoryLeaseMarks::new();
    let roots = f.roots(&marks);
    let start = f.start().await;
    f.clock.advance(FLUSH_COMMIT_SECONDS_MAX);
    let any = PutCondition::Unconditional;
    let draft = f.draft(RootPosition::new(1, digest(1)), None, any.clone());
    let written = roots.write(start, draft).await.unwrap();
    f.clock.advance(1);
    let draft = f.draft(RootPosition::new(2, digest(2)), Some(&written), any);
    let late = roots.write(start, draft).await;
    assert!(matches!(
        late,
        Err(SpaceError::PublicationIncomplete { .. })
    ));
    let unconfirmed = roots.confirm(start, SLICE, &written, &["x".into()]).await;
    assert!(matches!(
        unconfirmed,
        Err(SpaceError::PublicationIncomplete { .. })
    ));
    assert_eq!(roots.read(SLICE).await.unwrap().accepted(), Some(&written));
}

#[tokio::test]
async fn a_limited_grant_writes_neither_a_root_nor_an_operation_head() {
    let f = Fixture::new();
    let marks = InMemoryLeaseMarks::new();
    let limited = f.grant(vec![WorkspaceName::new("agent-1").unwrap()]);
    let any = PutCondition::Unconditional;
    let mut draft = f.draft(RootPosition::new(1, digest(1)), None, any);
    draft.grant = Some(limited.clone());
    let refused = f.roots(&marks).write(f.start().await, draft).await;
    assert!(matches!(refused, Err(SpaceError::Unauthorized { .. })));
    let heads = OpHeadManager::new(f.authority(), &f.store);
    let op = OpId::new("a".repeat(128)).unwrap();
    let refused = heads.publish(&f.member, Some(&limited), &op, None).await;
    assert!(matches!(refused, Err(SpaceError::Unauthorized { .. })));
    assert_eq!(f.store.list("").await.unwrap(), []);
}

/// What a host with `mark` decides about `stored`, in one word.
fn decide(stored: StoredRoot, mark: Option<RootMark>, is_creating: bool) -> String {
    match stored.standing(SLICE, mark, is_creating) {
        RootStanding::Merge(root) => format!("merge {}", root.root().seq),
        RootStanding::Create => "create".into(),
        RootStanding::Repair { replaced_seq, .. } => format!("repair {replaced_seq}"),
        RootStanding::Blocked(_) => "blocked".into(),
    }
}

#[tokio::test]
async fn only_a_host_with_a_mark_repairs_a_root_and_only_an_empty_space_gets_a_first_one() {
    let f = Fixture::new();
    let time = f.write(4).await.root().updated_at;
    assert_eq!(decide(f.judge(None).await, None, false), "merge 4");
    let same = Some(mark(4, time));
    assert_eq!(decide(f.judge(same).await, same, false), "merge 4");
    // The store went back behind the mark, also to a root of the same number.
    for (newer, expected) in [(mark(7, time), "repair 7"), (mark(4, time + 1), "repair 4")] {
        let newer = Some(newer);
        assert_eq!(decide(f.judge(newer).await, newer, false), expected);
    }
    let seen = Some(mark(7, time));
    assert_eq!(decide(StoredRoot::Missing, seen, false), "repair 7");
    assert_eq!(decide(StoredRoot::Missing, None, true), "create");
    assert_eq!(decide(StoredRoot::Missing, None, false), "blocked");
    // Another host may be about to write it, so this ends by itself.
    assert!(matches!(
        StoredRoot::Missing.standing(SLICE, None, false),
        RootStanding::Blocked(SpaceError::PublicationIncomplete { slice: SLICE, .. })
    ));

    // An object that is no root: the condition of a repair is the object that was judged.
    let key = SLICE.root_key();
    let any = PutCondition::Unconditional;
    let etag = f.store.put(key, vec![1, 2, 3], any).await.unwrap();
    let damaged = f.judge(seen).await;
    assert_eq!(damaged.condition(), PutCondition::IfMatch(etag));
    assert_eq!(decide(damaged, seen, true), "repair 7");
    assert_eq!(decide(f.judge(None).await, None, true), "blocked");
    f.store.set_multipart(key, true).unwrap();
    assert_eq!(decide(f.judge(None).await, None, true), "blocked");
}

#[tokio::test]
async fn a_lost_object_list_is_seen_and_a_space_with_marks_is_not_new() {
    let f = Fixture::new();
    let marks = InMemoryLeaseMarks::new();
    let both = f.roots(&marks).read_both().await.unwrap();
    assert!(both.is_new(&RootMarks::default()) && !both.lacks_objects());
    let mut seen = RootMarks::default();
    seen.raise(SharedSlice::UnionCas, mark(1, START));
    assert!(!both.is_new(&seen));
    f.write(1).await;
    let both = f.roots(&marks).read_both().await.unwrap();
    assert!(both.lacks_objects() && !both.is_new(&RootMarks::default()));
}

#[tokio::test]
async fn an_operation_head_is_stored_once_and_a_damaged_one_is_replaced() {
    let f = Fixture::new();
    let heads = OpHeadManager::new(f.authority(), &f.store);
    let op = OpId::new("b".repeat(128)).unwrap();
    let grant = f.grant(Vec::new());
    let etag = heads.publish(&f.member, Some(&grant), &op, None).await;
    let etag = etag.unwrap();
    let again = heads.publish(&f.member, Some(&grant), &op, None).await;
    assert_eq!(again.unwrap(), etag);
    let listed = heads.list().await.unwrap();
    let key = s3_keys::op_head(&f.keys, &op);
    assert_eq!(listed.len(), 1);
    assert_eq!((&listed[0].key, &listed[0].etag), (&key, &etag));

    let any = PutCondition::Unconditional;
    f.store.put(&key, vec![7], any).await.unwrap();
    assert!(heads.read(&key).await.is_err());
    let ws = WorkspaceName::new("agent-1").unwrap();
    let replaced = heads.publish(&f.member, Some(&grant), &op, Some(&ws)).await;
    let found = heads.read(&key).await.unwrap().unwrap();
    assert_eq!(found.etag(), replaced.unwrap());
    assert_eq!(found.record().workspace, Some(ws));

    heads.retract(&op).await.unwrap();
    assert!(heads.read(&key).await.unwrap().is_none());
    heads.retract(&op).await.unwrap();
}
