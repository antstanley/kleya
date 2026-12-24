use super::{
    board::{Board, Finished, Origin},
    intents::{self, Intent},
    pass::newest,
};
use crate::{
    access::Followed,
    limits::{CLAIMS_SHOWN_MAX, CLAIM_RECORDS_MAX},
};
use space_core::{
    claims::StoredClaim,
    crypto::{
        random_bytes, sign_claim_record, sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys,
    },
    fakes::first_access,
    model::{
        Blake3Digest, ClaimName, ClaimRecord, ClaimState, GrantRole, IrohEndpointId, KeyId,
        WorkspaceName,
    },
    ports::{Moment, ObjectMeta},
};
use space_nfs::EncryptedLocalStore;
use std::{sync::Arc, time::Duration};

const T0: u64 = 1_700_000_000;
const EXPIRES: u64 = T0 + 3_600;
const NOW_NS: u64 = T0 * 1_000_000_000;

fn name(name: &str) -> ClaimName {
    ClaimName::new(name).unwrap()
}

/// A board that is judged by the first access record, and records to put on it.
struct Bench {
    board: Board,
    access: Arc<Followed>,
    own: IrohEndpointId,
    record: ClaimRecord,
    etags: u64,
}

impl Bench {
    fn new() -> Self {
        let root = HybridSigningKeyPair::generate().unwrap();
        let member = HybridSigningKeyPair::generate().unwrap();
        let id = root.space_id();
        let keys = SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST);
        let access = first_access(&keys);
        let own = IrohEndpointId::from_bytes([1; 32]);
        let key = member.public_key().clone();
        let role = GrantRole::Writer;
        let grant = sign_space_grant(&root, &access, own, key, role, vec![], T0, EXPIRES);
        let held = ClaimState::Held;
        let grant = grant.unwrap();
        let record = sign_claim_record(&member, id, name("a"), None, held, b"", T0, grant);
        let mut bench = Self {
            board: Board::default(),
            access: Arc::new(Followed::for_tests(access)),
            own,
            record: record.unwrap(),
            etags: 0,
        };
        bench.settle(T0);
        bench
    }

    fn settle(&mut self, now: u64) {
        self.board.settle(now, Some(&self.access), NOW_NS);
    }

    /// Another object with the claim `claim`, whose signature is not looked at here.
    fn object(&mut self, claim: &str, state: ClaimState) -> StoredClaim {
        self.etags += 1;
        StoredClaim {
            etag: self.etags.to_string(),
            stored_at_unix: T0,
            digest: None,
            record: Some(ClaimRecord {
                name: name(claim),
                state,
                ..self.record.clone()
            }),
        }
    }

    fn set(&mut self, claim: &str, state: ClaimState, origin: Origin) {
        let object = self.object(claim, state);
        let replaced = self
            .board
            .set(claim, Some(object), origin, &self.own, NOW_NS);
        assert_eq!(replaced, None);
    }

    fn number(&self, claim: &str) -> Option<u64> {
        self.board.by_key(claim).map(|shown| shown.number)
    }
}

#[test]
fn claims_disappear_in_the_second_in_which_their_grant_ends() {
    let mut bench = Bench::new();
    bench.set("a", ClaimState::Held, Origin::Known);
    let (number, changed_at) = (bench.number("a").unwrap(), bench.board.changed_at());
    bench.settle(EXPIRES - 1);
    assert_eq!(bench.board.changed_at(), changed_at);
    assert!(bench.board.by_number(number).is_some());
    assert!(bench.board.free("a").is_err());
    bench.settle(EXPIRES);
    assert!(bench.board.changed_at() > changed_at);
    assert!(bench.board.by_number(number).is_none());
    assert_eq!(bench.board.shown().count(), 0);
    // It is known what a new claim has to replace.
    let free = bench.board.free("a").ok().unwrap().unwrap();
    assert_eq!((free.etag.as_str(), free.record), ("1", None));
    assert!(bench.board.free("b").ok().unwrap().is_none());
}

#[test]
fn a_file_is_the_same_until_its_name_is_claimed_anew() {
    let mut bench = Bench::new();
    bench.set("a", ClaimState::Held, Origin::Created(Some([1; 8])));
    let number = bench.number("a");
    let dir = bench.board.changed_at();
    let listed = Origin::Listed(bench.board.version());
    for origin in [Origin::Changed, Origin::Known, listed] {
        // One that came later than the listing.
        let is_ignored = origin == listed;
        let etag = bench.board.etag("a").unwrap().to_owned();
        bench.set("a", ClaimState::Held, origin);
        assert_eq!(bench.board.etag("a") == Some(&etag), is_ignored);
        assert_eq!(bench.number("a"), number);
        assert_eq!(
            bench.board.by_key("a").unwrap().verifier,
            Some([1; 8]),
            "{origin:?}"
        );
    }
    assert_eq!(bench.board.changed_at(), dir);
    let listed = Origin::Listed(bench.board.version());
    bench.set("a", ClaimState::Released, listed);
    assert_eq!(bench.number("a"), None);
    let after_release = bench.board.changed_at();
    assert!(after_release > dir);
    bench.set("a", ClaimState::Held, Origin::Created(None));
    assert_ne!(bench.number("a"), number);
    assert!(bench.board.changed_at() > after_release);
}

#[test]
fn a_claim_that_another_host_has_replaced_is_reported() {
    let mut bench = Bench::new();
    bench.set("a", ClaimState::Held, Origin::Known);
    let mut other = bench.object("a", ClaimState::Held);
    let author = IrohEndpointId::from_bytes([2; 32]);
    let record = other.record.as_mut().unwrap();
    record.author_endpoint = author;
    record.workspace = Some(WorkspaceName::new("theirs").unwrap());
    let number = bench.number("a");
    let listed = Origin::Listed(bench.board.version());
    let own = bench.own;
    let replaced = bench.board.set("a", Some(other), listed, &own, NOW_NS);
    let replaced = replaced.unwrap();
    assert_eq!((replaced.name, replaced.author), (name("a"), author));
    assert_eq!(replaced.workspace.unwrap().as_str(), "theirs");
    assert_ne!(bench.number("a"), number);
}

#[test]
fn claims_beyond_the_number_shown_are_never_taken_for_free() {
    let mut bench = Bench::new();
    for number in 0..CLAIMS_SHOWN_MAX - 1 {
        let listed = Origin::Listed(bench.board.version());
        bench.set(&format!("task-{number}"), ClaimState::Held, listed);
    }
    let listed = Origin::Listed(bench.board.version());
    bench.set("last", ClaimState::Held, listed);
    assert!(bench.number("last").is_some());
    bench.set("more", ClaimState::Held, listed);
    assert_eq!(bench.number("more"), None);
    assert!(bench.board.free("more").is_err());
    assert_eq!(bench.board.shown().count(), CLAIMS_SHOWN_MAX);
    // One that this host is asked about has a place.
    bench.set("more", ClaimState::Held, Origin::Known);
    assert!(bench.number("more").is_some());
}

#[test]
fn objects_that_did_not_pass_are_read_again_with_other_keys() {
    let mut bench = Bench::new();
    bench.set("ended", ClaimState::Released, Origin::Known);
    let mut unread = bench.object("unread", ClaimState::Held);
    unread.record = None;
    let own = bench.own;
    let set = bench
        .board
        .set("unread", Some(unread), Origin::Known, &own, NOW_NS);
    assert_eq!(set, None);
    assert!(bench.board.free("unread").is_err() && bench.board.etag("unread").is_some());
    bench.board.forget_unsure();
    assert_eq!(bench.board.etag("unread"), None);
    assert!(bench.board.etag("ended").is_some());
}

#[test]
fn a_creation_counts_once_from_its_beginning() {
    let mut bench = Bench::new();
    let count = |bench: &Bench, but: &str| bench.board.held_for(&bench.own, None, &name(but));
    bench.set("a", ClaimState::Held, Origin::Known);
    bench.set("b", ClaimState::Released, Origin::Known);
    bench.board.begin_creation(&name("c"), None);
    let elsewhere = Some(WorkspaceName::new("other").unwrap());
    bench.board.begin_creation(&name("d"), elsewhere);
    assert_eq!((count(&bench, "x"), count(&bench, "c")), (2, 1));
    bench.set("c", ClaimState::Held, Origin::Created(None));
    assert_eq!((count(&bench, "x"), count(&bench, "c")), (2, 1));
    bench.board.end_creation(&name("c"));
    assert_eq!(count(&bench, "x"), 2);
    let other = IrohEndpointId::from_bytes([2; 32]);
    assert_eq!(bench.board.held_for(&other, None, &name("x")), 0);
}

#[test]
fn an_outcome_is_kept_until_it_is_told() {
    let mut board = Board::default();
    let at = |seconds| Moment {
        monotonic: Duration::from_secs(seconds),
        wall: Duration::from_secs(seconds),
    };
    let (task, created) = (name("task"), Finished::Created(3));
    board.note_outcome(&task, created, at(10));
    let limit = Duration::from_secs(5);
    assert_eq!(board.untold_since(limit, at(14)), []);
    assert_eq!(board.untold_since(limit, at(15)), [(task.clone(), created)]);
    board.forget_outcome(&task, Finished::Released);
    assert_eq!(board.untold(&task), Some(created));
    board.forget_outcome(&task, created);
    assert_eq!(board.untold(&task), None);
}

#[test]
fn only_the_records_that_were_stored_last_are_looked_at() {
    let listed = |count: usize| -> Vec<ObjectMeta> {
        let object = |number: usize| ObjectMeta {
            key: format!("refs/claims/{number}"),
            etag: String::new(),
            size: 1,
            stored_at_unix: T0 + number as u64,
        };
        (0..count).map(object).collect()
    };
    for count in [CLAIM_RECORDS_MAX - 1, CLAIM_RECORDS_MAX] {
        assert_eq!(newest(listed(count)).len(), count);
    }
    let kept = newest(listed(CLAIM_RECORDS_MAX + 1));
    assert_eq!(kept.len(), CLAIM_RECORDS_MAX);
    assert!(kept.iter().all(|meta| meta.stored_at_unix > T0));
}

#[test]
fn open_creations_outlast_the_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let key: [u8; 32] = random_bytes().unwrap();
    let open = || EncryptedLocalStore::open(tmp.path(), key, 1 << 20).unwrap();
    let store = open();
    assert!(intents::all(&store).unwrap().is_empty());
    let mut intent = Intent {
        digests: vec![Blake3Digest::hash(b"first")],
        over: None,
    };
    intents::note(&store, &name("a"), &intent).unwrap();
    intent.digests.push(Blake3Digest::hash(b"second"));
    intent.over = Some("etag".into());
    intents::note(&store, &name("a"), &intent).unwrap();
    intents::note(&store, &name("b"), &intent).unwrap();
    drop(store);
    let store = open();
    assert_eq!(intents::all(&store).unwrap()[&name("a")], intent);
    intents::forget(&store, &name("a")).unwrap();
    intents::forget(&store, &name("a")).unwrap();
    let left: Vec<ClaimName> = intents::all(&store).unwrap().into_keys().collect();
    assert_eq!(left, [name("b")]);
}
