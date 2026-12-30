//! What a host makes of the format record of its store, over several reads and restarts.

use super::*;
use space_core::{
    crypto::{sign_space_format, HybridSigningKeyPair},
    fakes::{FakeClock, InMemoryObjectStore},
    ports::PutCondition,
    SpaceError,
};
use std::sync::Arc;

struct Bench {
    root: HybridSigningKeyPair,
    store: InMemoryObjectStore,
    dir: tempfile::TempDir,
}

impl Bench {
    fn new() -> Self {
        Self {
            root: HybridSigningKeyPair::generate().unwrap(),
            store: InMemoryObjectStore::new(Arc::new(FakeClock::new(1_800_000_000))),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join(FORMAT_FILE)
    }

    fn record(&self, format: u32) -> Vec<u8> {
        serde_json::to_vec(&sign_space_format(&self.root, format).unwrap()).unwrap()
    }

    /// Put `bytes` into the bucket, whatever is there.
    async fn put(&self, bytes: Vec<u8>) {
        let any = PutCondition::Unconditional;
        let put = self.store.put(s3_keys::format_record(), bytes, any);
        put.await.unwrap();
    }

    /// Format in the bucket, if there is a record that verifies.
    async fn stored(&self) -> Option<u32> {
        let object = self.store.get(s3_keys::format_record()).await.unwrap()?;
        let (id, root) = (self.root.space_id(), self.root.public_key());
        let record = VerifiedFormat::decode(&object.bytes, &id, root).ok()?;
        Some(record.number())
    }

    fn saved(&self) -> Option<u32> {
        let (id, root) = (self.root.space_id(), self.root.public_key());
        let record = read_saved_format(&self.path(), &id, root).unwrap();
        record.map(|record| record.number())
    }

    /// A daemon that knows `known`, just started.
    async fn follower(&self, known: u32) -> FormatFollower {
        let space = SpaceName::new("work").unwrap();
        let follower = FormatFollower::new(self.path(), space, known);
        follower.load(self.root.public_key()).await.unwrap();
        follower
    }

    async fn check(&self, follower: &FormatFollower) -> Result<()> {
        follower.check(&self.store, self.root.public_key()).await
    }
}

fn is_outdated(checked: &Result<()>, format: u32) -> bool {
    matches!(checked, Err(SpaceError::Outdated(it)) if it.format == format)
}

#[tokio::test]
async fn a_host_is_outdated_above_its_own_format_only() {
    let bench = Bench::new();
    let host = bench.follower(5).await;
    assert!(bench.check(&host).await.is_ok(), "there is no record");
    for format in [4, 5] {
        bench.put(bench.record(format)).await;
        assert!(bench.check(&host).await.is_ok(), "{format}");
        assert!(host.outdated().is_none());
    }
    bench.put(bench.record(6)).await;
    assert!(host.check_known().is_ok(), "nobody has looked");
    for _ in 0..2 {
        assert!(is_outdated(&bench.check(&host).await, 6));
    }
    assert_eq!(host.outdated().unwrap().known, 5);
    assert!(host.check_known().is_err());
    assert_eq!(bench.saved(), Some(6));
    // An updated host goes on with the same files.
    assert!(bench.check(&bench.follower(6).await).await.is_ok());
}

#[tokio::test]
async fn an_unchanged_record_is_not_sent_again() {
    let bench = Bench::new();
    let host = bench.follower(2).await;
    bench.put(bench.record(2)).await;
    bench.check(&host).await.unwrap();
    let etag = host.reading.lock().await.etag.clone();
    let object = bench.store.get(s3_keys::format_record()).await.unwrap();
    assert_eq!(etag, Some(object.unwrap().etag));
    bench.check(&host).await.unwrap();
    assert_eq!(host.reading.lock().await.etag, etag);
}

#[tokio::test]
async fn a_lost_or_older_record_is_stored_again() {
    let bench = Bench::new();
    let host = bench.follower(2).await;
    bench.put(bench.record(7)).await;
    assert!(bench.check(&host).await.is_err());
    let stranger = HybridSigningKeyPair::generate().unwrap();
    let foreign = serde_json::to_vec(&sign_space_format(&stranger, 9).unwrap()).unwrap();
    let states = [
        None,
        Some(bench.record(3)),
        Some(b"{".to_vec()),
        Some(foreign),
    ];
    for state in states {
        // Also one that was not running then.
        for host in [&host, &bench.follower(2).await] {
            match state.clone() {
                Some(bytes) => bench.put(bytes).await,
                None => bench.store.delete(s3_keys::format_record()).await.unwrap(),
            }
            assert!(is_outdated(&bench.check(host).await, 7), "{state:?}");
            assert_eq!(bench.stored().await, Some(7), "{state:?}");
        }
    }
    assert_eq!(bench.saved(), Some(7));
}

#[tokio::test]
async fn a_host_without_a_copy_takes_a_bad_record_for_none() {
    let bench = Bench::new();
    let member = HybridSigningKeyPair::generate().unwrap();
    let mut signed_by_member = sign_space_format(&member, 9).unwrap();
    signed_by_member.space_id = bench.root.space_id();
    let foreign = sign_space_format(&member, 9).unwrap();
    for bytes in [
        b"damaged".to_vec(),
        serde_json::to_vec(&signed_by_member).unwrap(),
        serde_json::to_vec(&foreign).unwrap(),
    ] {
        bench.put(bytes.clone()).await;
        let host = bench.follower(2).await;
        assert!(bench.check(&host).await.is_ok());
        assert_eq!(bench.saved(), None);
        // It has nothing to put there.
        let object = bench.store.get(s3_keys::format_record()).await.unwrap();
        assert_eq!(object.unwrap().bytes, bytes);
    }
}

#[tokio::test]
async fn a_copy_that_cannot_be_used_stops_an_attach() {
    let bench = Bench::new();
    std::fs::write(bench.path(), b"{").unwrap();
    let space = SpaceName::new("work").unwrap();
    let host = FormatFollower::new(bench.path(), space, 2);
    let refused = host.load(bench.root.public_key()).await.unwrap_err();
    assert!(refused.to_string().contains(FORMAT_FILE), "{refused}");
}

#[tokio::test]
async fn a_running_host_goes_on_with_what_it_has_seen() {
    let bench = Bench::new();
    let host = bench.follower(2).await;
    bench.put(bench.record(4)).await;
    assert!(bench.check(&host).await.is_err());
    std::fs::remove_file(bench.path()).unwrap();
    host.load(bench.root.public_key()).await.unwrap();
    assert_eq!(bench.saved(), Some(4));
    assert!(host.outdated().is_some());
}
