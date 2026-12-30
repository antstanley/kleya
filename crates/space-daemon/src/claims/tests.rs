use super::{
    board::{Board, Finished, Origin},
    intents::{self, Intent},
    pass::newest,
    ClaimSource, Claims,
};
use crate::{
    access::{AccessFollower, AccessSource, Followed},
    format::FormatFollower,
    lease_watch::LeaseWatch,
    limits::{CLAIMS_SHOWN_MAX, CLAIM_RECORDS_MAX},
    store_time::StoreClock,
};
use space_core::{
    claims::StoredClaim,
    crypto::{
        random_bytes, sign_claim_record, sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys,
    },
    fakes::{first_access, FakeClock, InMemoryObjectStore},
    limits::SPACE_FORMAT,
    model::{
        Blake3Digest, ClaimName, ClaimRecord, ClaimState, GrantRole, IrohEndpointId, KeyId,
        SpaceName, WorkspaceName,
    },
    ports::{Moment, ObjectMeta},
};
use space_nfs::{EncryptedLocalStore, SharedClaims};
use std::{
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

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

    fn etag(&self, claim: &str) -> String {
        self.board.by_key(claim).unwrap().stored.etag.clone()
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
    // The store's time was estimated, so the object is read before it is replaced.
    assert!(bench.board.free("a").is_err());
    assert!(bench.board.is_known("a", "1"));
    assert!(!bench.board.is_known("a", "2"));
    bench.settle(EXPIRES - 1);
    assert!(!bench.board.is_known("a", "1"));
    // It is known what a new claim has to replace.
    bench.set("a", ClaimState::Released, Origin::Known);
    let free = bench.board.free("a").ok().unwrap().unwrap();
    assert_eq!((free.etag.as_str(), free.record), ("2", None));
    assert!(bench.board.free("b").ok().unwrap().is_none());
}

#[test]
fn a_claim_whose_grant_was_revoked_is_not_read_again() {
    let mut bench = Bench::new();
    bench.set("a", ClaimState::Held, Origin::Known);
    // Without an access record, nothing counts.
    bench.board.settle(T0, None, NOW_NS);
    assert_eq!(bench.number("a"), None);
    assert!(bench.board.is_known("a", "1") && bench.board.free("a").is_err());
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
        let etag = bench.etag("a");
        let change = bench.board.by_key("a").unwrap().change;
        bench.set("a", ClaimState::Held, origin);
        assert_eq!(bench.etag("a") == etag, is_ignored);
        assert_eq!(bench.number("a"), number);
        // Clients see from this number that the content is another one.
        let is_unchanged = bench.board.by_key("a").unwrap().change == change;
        assert_eq!(is_unchanged, is_ignored);
        assert_eq!(
            bench.board.by_key("a").unwrap().verifier,
            Some([1; 8]),
            "{origin:?}"
        );
    }
    assert_eq!(bench.board.changed_at(), dir);
    let listed = Origin::Listed(bench.board.version());
    // The same object again.
    let shown = bench.board.by_key("a").unwrap();
    let (same, change) = (shown.stored.clone(), shown.change);
    let own = bench.own;
    let replaced = bench.board.set("a", Some(same), listed, &own, NOW_NS);
    assert_eq!(replaced, None);
    assert_eq!(bench.board.by_key("a").unwrap().change, change);
    assert!(bench.board.is_shown("a"));
    bench.set("a", ClaimState::Released, listed);
    assert_eq!(bench.number("a"), None);
    assert!(!bench.board.is_shown("a"));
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
    // They are claims of others.
    let own = std::mem::replace(&mut bench.own, IrohEndpointId::from_bytes([2; 32]));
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
    // It gets a place once there is one.
    assert_eq!(bench.board.waiting_for_room().len(), 0);
    bench.set("last", ClaimState::Released, Origin::Known);
    let waiting: Vec<String> = bench.board.waiting_for_room().into_iter().collect();
    assert_eq!(waiting, ["more"]);
    bench.set("last", ClaimState::Held, Origin::Known);
    // One that this host is asked about has a place, and so has each of its own.
    bench.set("more", ClaimState::Held, Origin::Known);
    assert!(bench.number("more").is_some());
    bench.own = own;
    let listed = Origin::Listed(bench.board.version());
    bench.set("own", ClaimState::Held, listed);
    assert!(bench.number("own").is_some());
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
    let etag = bench.etags.to_string();
    assert!(bench.board.free("unread").is_err() && bench.board.is_known("unread", &etag));
    bench.board.forget_unread();
    assert_eq!(bench.board.keys(), ["ended"]);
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
    let limit = Duration::from_secs(5);
    let waiting = Arc::new(());
    board.note_outcome(&task, created, at(10), &Arc::downgrade(&waiting));
    // Nobody else gets it, and it is not given up, as long as its caller waits.
    assert_eq!(board.untold(&task), None);
    assert_eq!(board.abandoned(limit, at(15)).len(), 0);
    drop(waiting);
    assert_eq!(board.untold(&task), Some(created));
    assert_eq!(board.abandoned(limit, at(14)).len(), 0);
    assert_eq!(board.abandoned(limit, at(15)).len(), 1);
    // The caller comes back, and goes again.
    let again = Arc::new(());
    board.join_outcome(&task, &Arc::downgrade(&again));
    assert_eq!(board.untold(&task), None);
    assert!(!board.is_abandoned(&task, limit, at(15)));
    drop(again);
    assert!(board.is_abandoned(&task, limit, at(15)));
    // Only one who was to be told can have been told.
    let (last, other) = (Arc::new(()), Arc::new(()));
    board.join_outcome(&task, &Arc::downgrade(&last));
    board.note_told(&task, &Arc::downgrade(&other));
    assert_eq!(board.abandoned(limit, at(15)).len(), 0);
    board.note_told(&task, &Arc::downgrade(&last));
    drop(last);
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
        assert_eq!(newest(listed(count), |_| false).len(), count);
    }
    let kept = newest(listed(CLAIM_RECORDS_MAX + 1), |_| false);
    assert_eq!(kept.len(), CLAIM_RECORDS_MAX);
    assert!(kept.iter().all(|meta| meta.stored_at_unix > T0));
    // What is shown already stays, however old it is.
    let kept = newest(listed(CLAIM_RECORDS_MAX + 1), |key| key == "refs/claims/0");
    assert_eq!(kept.len(), CLAIM_RECORDS_MAX);
    assert_eq!(kept[0].stored_at_unix, T0);
    assert!(kept.iter().all(|meta| meta.stored_at_unix != T0 + 1));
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

/// Everything that a daemon has while a Space is attached, without a daemon.
struct Attachment {
    claims: Arc<Claims>,
    access: Arc<AccessSource>,
    signer: Arc<HybridSigningKeyPair>,
    local: Arc<EncryptedLocalStore>,
    record: ClaimRecord,
    _tmp: tempfile::TempDir,
}

impl Attachment {
    async fn new() -> Self {
        let clock = Arc::new(FakeClock::new(T0));
        let root = HybridSigningKeyPair::generate().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let access = Arc::new(AccessSource {
            store: Arc::new(InMemoryObjectStore::new(clock.clone())),
            space_id: root.space_id(),
            root_public_key: root.public_key().clone(),
            keys: SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST),
            format: Arc::new(FormatFollower::new(
                tmp.path().join("format"),
                SpaceName::new("work").unwrap(),
                SPACE_FORMAT,
            )),
        });
        let follower = Arc::new(AccessFollower::new(tmp.path().join("access")));
        follower.load(&access).await.unwrap();
        let leases = Arc::new(LeaseWatch::new(clock.clone()));
        let times = Arc::new(StoreClock::default());
        let bench = Bench::new();
        let local = EncryptedLocalStore::open(tmp.path(), [1; 32], 1 << 20);
        Self {
            claims: Claims::new(clock, times, follower, leases),
            access,
            signer: Arc::new(HybridSigningKeyPair::generate().unwrap()),
            local: Arc::new(local.unwrap()),
            record: bench.record,
            _tmp: tmp,
        }
    }

    fn source(&self) -> ClaimSource {
        ClaimSource {
            access: Arc::clone(&self.access),
            space_name: SpaceName::new("alpha").unwrap(),
            keys: self.access.keys.clone(),
            store_copies: vec![],
            grant: self.record.grant.clone(),
            endpoint: self.record.author_endpoint,
            signer: Arc::clone(&self.signer),
            local: Arc::clone(&self.local),
        }
    }

    /// Put a claim on the board, as if it had been read.
    fn show(&self) {
        let stored = StoredClaim {
            etag: "1".into(),
            stored_at_unix: T0,
            digest: None,
            record: Some(self.record.clone()),
        };
        let own = &self.record.author_endpoint;
        let mut board = self.claims.board();
        board.set("a", Some(stored), Origin::Known, own, NOW_NS);
    }
}

#[tokio::test]
async fn a_new_grant_and_a_listing_do_not_wait_for_each_other() {
    const ROUNDS: usize = 20_000;
    let attachment = Arc::new(Attachment::new().await);
    attachment.claims.set_source(Some(attachment.source()));
    attachment.show();
    assert_eq!(attachment.claims.files().len(), 1);
    let (done, all_done) = mpsc::channel();
    let listing = (Arc::clone(&attachment), done.clone());
    thread::spawn(move || {
        for _ in 0..ROUNDS {
            assert_eq!(listing.0.claims.files().len(), 1);
        }
        listing.1.send(()).unwrap();
    });
    let renewing = Arc::clone(&attachment);
    thread::spawn(move || {
        for _ in 0..ROUNDS {
            renewing.claims.set_source(Some(renewing.source()));
        }
        done.send(()).unwrap();
    });
    for _ in 0..2 {
        let ended = all_done.recv_timeout(Duration::from_secs(60));
        assert!(ended.is_ok(), "both threads wait");
    }
}
