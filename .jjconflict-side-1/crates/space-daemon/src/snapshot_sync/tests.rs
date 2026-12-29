//! Which source an object of a snapshot is read from, and when. Time is simulated.

use super::*;
use crate::limits::{FETCH_TIMEOUT, SNAPSHOT_PEER_WAIT};
use space_core::ports::{Conditional, ObjectData, ObjectMeta, PutCondition, StoredRecord};
use std::{
    sync::atomic::{AtomicBool, AtomicU32},
    time::Duration,
};
use tokio::time::{sleep, Instant};

const OBJECT: &[u8] = b"a sealed snapshot";
const SOON: Duration = Duration::from_millis(100);

/// How long a source takes, and what it then has.
type Answer = (Duration, Option<&'static [u8]>);

struct Peer {
    answer: Answer,
    is_resting: AtomicBool,
    asked: AtomicU32,
}

impl Peer {
    fn new(after: Duration, bytes: Option<&'static [u8]>) -> Arc<Self> {
        Arc::new(Self {
            answer: (after, bytes),
            is_resting: AtomicBool::new(false),
            asked: AtomicU32::new(0),
        })
    }

    /// How often it was asked, and whether it is to be asked again soon.
    fn state(&self) -> (u32, bool) {
        let asked = self.asked.load(Ordering::Relaxed);
        (asked, self.is_resting())
    }
}

#[async_trait]
impl SnapshotPeer for Peer {
    async fn fetch_snapshot(&self, _: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        assert!(self.answer.0 <= FETCH_TIMEOUT, "the session ends requests");
        sleep(self.answer.0).await;
        Ok(self.answer.1.map(<[u8]>::to_vec))
    }

    fn let_rest(&self) {
        self.is_resting.store(true, Ordering::Relaxed);
    }

    fn is_resting(&self) -> bool {
        self.is_resting.load(Ordering::Relaxed)
    }
}

struct Bucket(Answer);

#[async_trait]
impl ObjectStore for Bucket {
    async fn get(&self, _: &str) -> Result<Option<ObjectData>> {
        sleep(self.0 .0).await;
        let bytes = self.0 .1.map(<[u8]>::to_vec);
        Ok(bytes.map(|bytes| ObjectData {
            bytes,
            etag: String::new(),
        }))
    }

    async fn get_record(&self, _: &str) -> Result<Option<StoredRecord>> {
        unreachable!("only `get` is used")
    }

    async fn get_if_changed(&self, _: &str, _: Option<&str>) -> Result<Conditional> {
        unreachable!("only `get` is used")
    }

    async fn get_range(&self, _: &str, _: u64, _: u64) -> Result<Option<Vec<u8>>> {
        unreachable!("only `get` is used")
    }

    async fn put(&self, _: &str, _: Vec<u8>, _: PutCondition) -> Result<String> {
        unreachable!("only `get` is used")
    }

    async fn delete(&self, _: &str) -> Result<()> {
        unreachable!("only `get` is used")
    }

    async fn list(&self, _: &str) -> Result<Vec<ObjectMeta>> {
        unreachable!("only `get` is used")
    }
}

/// Ask for the object. Returns whether it was found, and how long that took.
async fn fetch(source: &SnapshotSource<'_>) -> (bool, Duration) {
    let began = Instant::now();
    let found = source.fetch(&Blake3Digest::hash(OBJECT)).await;
    assert!(found.iter().all(|bytes| bytes == OBJECT));
    (found.is_ok(), began.elapsed())
}

fn source<'a>(
    content: &'a ContentStore,
    peers: &[&Arc<Peer>],
    store: &'a Bucket,
) -> SnapshotSource<'a> {
    let mut source = SnapshotSource::new(content, store);
    for peer in peers {
        source
            .peers
            .push(Arc::clone(*peer) as Arc<dyn SnapshotPeer>);
    }
    source
}

/// A session can be open although its host does not answer any more. The first object takes a
/// moment longer because of that, and the next ones do not.
#[tokio::test(start_paused = true)]
async fn a_peer_that_does_not_answer_is_not_waited_for() {
    let (content, store) = (ContentStore::new(), Bucket((SOON, Some(OBJECT))));
    let silent = Peer::new(FETCH_TIMEOUT, None);
    let source = source(&content, &[&silent], &store);
    assert_eq!(fetch(&source).await, (true, SNAPSHOT_PEER_WAIT + SOON));
    assert_eq!(silent.state(), (1, true));
    assert_eq!(fetch(&source).await, (true, SOON));
    assert_eq!(silent.state(), (1, true));
}

#[tokio::test(start_paused = true)]
async fn the_store_is_not_asked_if_a_peer_answers_in_time() {
    let (content, store) = (ContentStore::new(), Bucket((Duration::ZERO, None)));
    let (empty, wrong) = (Peer::new(SOON, None), Peer::new(SOON, Some(b"other")));
    let has_it = Peer::new(SOON, Some(OBJECT));
    let source = source(&content, &[&empty, &wrong, &has_it], &store);
    assert_eq!(fetch(&source).await, (true, 3 * SOON));
    // The one that had it is asked first the next time.
    assert_eq!(fetch(&source).await, (true, SOON));
    let states = [&empty, &wrong, &has_it].map(|peer| peer.state());
    assert_eq!(states, [(1, false), (1, false), (2, false)]);
}

/// The first answer counts once both were asked, and a source that has nothing ends no wait for the
/// other one.
#[tokio::test(start_paused = true)]
async fn a_late_answer_of_a_peer_counts_as_long_as_the_store_has_none() {
    let late = SNAPSHOT_PEER_WAIT + 2 * SOON;
    for (peer, store, expected, is_late) in [
        // The peer is faster than the store.
        (
            (late, Some(OBJECT)),
            (3 * SOON, Some(OBJECT)),
            (true, late),
            false,
        ),
        // The store has nothing, or not yet.
        ((late, Some(OBJECT)), (SOON, None), (true, late), false),
        ((late, None), (SOON, None), (false, late), false),
        // The peer has nothing, before the store answers.
        (
            (late, None),
            (3 * SOON, Some(OBJECT)),
            (true, late + SOON),
            false,
        ),
        ((late, None), (3 * SOON, None), (false, late + SOON), false),
        (
            (late, None),
            (SOON, Some(OBJECT)),
            (true, SNAPSHOT_PEER_WAIT + SOON),
            true,
        ),
    ] {
        let (content, store) = (ContentStore::new(), Bucket(store));
        let peer = Peer::new(peer.0, peer.1);
        let source = source(&content, &[&peer], &store);
        assert_eq!(fetch(&source).await, expected);
        assert_eq!(peer.state(), (1, is_late));
    }
}

/// Parts that do not fit into the memory for snapshots are not held for it either.
#[test]
fn sealed_parts_are_held_up_to_the_limit_of_the_memory_for_snapshots() {
    let digest = Blake3Digest::from_bytes;
    for (more, is_held) in [(9, true), (10, true), (11, false)] {
        let mut sealed = Sealed {
            size: SNAPSHOT_DECOMPRESSED_BYTES_MAX - 10,
            ..Sealed::default()
        };
        sealed.add(digest([1; 32]), vec![0; more]);
        assert_eq!(sealed.objects.contains_key(&digest([1; 32])), is_held);
        // A smaller one still fits.
        sealed.add(digest([2; 32]), vec![0; 1]);
        assert_eq!(sealed.objects.contains_key(&digest([2; 32])), more != 10);
        assert!(sealed.size <= SNAPSHOT_DECOMPRESSED_BYTES_MAX);
    }
}
