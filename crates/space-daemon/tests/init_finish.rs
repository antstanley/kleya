//! `kleya-spaced worker` for `kleya space init` that finishes an earlier one: whose records are
//! in the prefix, and what became of an upload that the store did not confirm.

#![allow(clippy::unwrap_used, clippy::panic)]

use space_core::{
    authority::{LEASE_AAD, PEER_PRESENCE_AAD, SLICE_ROOT_AAD},
    crypto::{sign_space_manifest, AttachSubkeys, HybridSigningKeyPair, SpaceDomainKeys},
    fakes::{FakeClock, InMemoryObjectStore},
    limits::{
        ACCESS_RECORD_BYTES_MAX, INIT_READ_BACK_SECONDS, INIT_RECORDS_READ_MAX, INIT_UPLOAD_SECONDS,
    },
    model::{
        worker::{WorkerRequest, WorkerResponse},
        InitState, KeyId, SpaceConfig, VcsMode,
    },
    ports::{Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, StoredRecord},
    Result, SpaceError,
};
use space_daemon::{
    records::{put_sealed, read_manifest},
    worker::execute_worker,
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::time::Instant;

const T0: u64 = 1_760_000_000;
const MANIFEST: &str = "manifest.sealed";

/// How a request of one kind ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Done,
    /// It takes effect, and the answer is lost.
    Lost,
    /// It takes effect, and the client's repetition of it is refused.
    Repeated,
    Failed,
    Silent,
}

struct Bucket {
    inner: Arc<InMemoryObjectStore>,
    put: End,
    get: End,
}

fn cut() -> SpaceError {
    SpaceError::storage("test", std::io::Error::other("connection cut"))
}

async fn ends<T>(end: End, request: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match end {
        End::Done => request.await,
        End::Lost => {
            request.await?;
            Err(cut())
        }
        End::Repeated => {
            request.await?;
            let key = MANIFEST.to_owned();
            Err(SpaceError::AlreadyExists { key })
        }
        End::Failed => Err(cut()),
        End::Silent => std::future::pending().await,
    }
}

#[async_trait::async_trait]
impl ObjectStore for Bucket {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        ends(self.get, self.inner.get(key)).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        ends(self.get, self.inner.get_record(key)).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        ends(self.get, self.inner.get_if_changed(key, etag)).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        ends(self.get, self.inner.get_range(key, start, end)).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        ends(self.put, self.inner.put(key, body, condition)).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        panic!("'{key}' was deleted")
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.inner.list(prefix).await
    }
}

/// A root key and what goes with it.
struct Space {
    root: HybridSigningKeyPair,
    config: SpaceConfig,
    subkeys: AttachSubkeys,
}

impl Space {
    fn new(master_key: u8) -> Self {
        let root = HybridSigningKeyPair::generate().unwrap();
        let config = serde_json::json!({
            "space_name": "alpha", "space_id": root.space_id(), "bucket": "b", "prefix": "",
            "key_store": "file",
        });
        let subkeys = AttachSubkeys {
            domain_keys: SpaceDomainKeys::derive_from_master(&[master_key; 32], KeyId::FIRST),
            root_public_key: root.public_key().clone(),
            s3_credentials: None,
        };
        let config = serde_json::from_value(config).unwrap();
        Self {
            root,
            config,
            subkeys,
        }
    }

    async fn ask(&self, store: Bucket, request: WorkerRequest) -> Result<WorkerResponse> {
        execute_worker(request, Some(Arc::new(store)), Path::new("/nonexistent")).await
    }

    async fn upload(&self, store: Bucket, vcs: VcsMode) -> Result<WorkerResponse> {
        let name = self.config.space_name.clone();
        let keys = &self.subkeys.domain_keys;
        let manifest = sign_space_manifest(&self.root, keys, name, vcs, T0, vec![]).unwrap();
        let request = WorkerRequest::Init {
            config: Box::new(self.config.clone()),
            manifest: Box::new(manifest),
            subkeys: Box::new(self.subkeys.clone()),
        };
        self.ask(store, request).await
    }

    async fn check(&self, disk: &Arc<InMemoryObjectStore>, get: End) -> Result<InitState> {
        let request = WorkerRequest::InitCheck {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys.clone()),
            is_repeat: true,
        };
        // Nothing can be written.
        match self.ask(bucket(disk, End::Failed, get), request).await? {
            WorkerResponse::InitState { state, found } => {
                assert!(state.fits(found));
                Ok(state)
            }
            other => panic!("unexpected answer {other:?}"),
        }
    }

    /// Store a record of this Space.
    async fn put(&self, disk: &InMemoryObjectStore, key: &str, aad: &[u8]) {
        let (keys, any) = (&self.subkeys.domain_keys, PutCondition::Unconditional);
        put_sealed(disk, keys, key, aad, &"record", any)
            .await
            .unwrap();
    }
}

fn disk() -> Arc<InMemoryObjectStore> {
    Arc::new(InMemoryObjectStore::new(Arc::new(FakeClock::new(T0))))
}

fn bucket(disk: &Arc<InMemoryObjectStore>, put: End, get: End) -> Bucket {
    let inner = Arc::clone(disk);
    Bucket { inner, put, get }
}

#[tokio::test]
async fn a_prefix_is_told_apart_by_what_the_first_keys_open() {
    let (space, other, disk) = (Space::new(1), Space::new(2), disk());
    assert_eq!(
        space.check(&disk, End::Done).await.unwrap(),
        InitState::Empty
    );

    for (key, aad) in [
        ("roots/coord.sealed", SLICE_ROOT_AAD),
        ("leases/ws-1.sealed", LEASE_AAD),
        ("peers/1.sealed", PEER_PRESENCE_AAD),
    ] {
        space.put(&disk, key, aad).await;
        let own = space.check(&disk, End::Done).await.unwrap();
        assert_eq!(own, InitState::Unfinished, "{key}");
        let foreign = other.check(&disk, End::Done).await.unwrap();
        assert_eq!(foreign, InitState::Occupied, "{key}");
        // A record that cannot be read says nothing about whose it is.
        let unknown = space.check(&disk, End::Failed).await.unwrap_err();
        assert!(matches!(unknown, SpaceError::Storage { .. }), "{unknown}");
        disk.delete(key).await.unwrap();
    }

    let any = PutCondition::Unconditional;
    disk.put("snapshots/x.snap", vec![1], any).await.unwrap();
    let unnamed = space.check(&disk, End::Done).await.unwrap();
    assert_eq!(unnamed, InitState::Occupied);

    let store = bucket(&disk, End::Done, End::Done);
    let stored = space.upload(store, VcsMode::Both).await.unwrap();
    assert!(matches!(stored, WorkerResponse::Ok));
    let state = space.check(&disk, End::Done).await.unwrap();
    assert_eq!(state, InitState::Complete);
    let state = other.check(&disk, End::Done).await.unwrap();
    assert_eq!(state, InitState::Occupied);
}

/// The last of `count` leases is of another Space.
#[tokio::test]
async fn records_are_opened_up_to_the_limit() {
    const MAX: usize = INIT_RECORDS_READ_MAX;
    for (count, is_seen) in [(MAX - 1, true), (MAX, true), (MAX + 1, false)] {
        let (space, other, disk) = (Space::new(1), Space::new(2), disk());
        for number in 1..=count {
            let key = format!("leases/ws-{number:02}.sealed");
            let owner = if number == count { &other } else { &space };
            owner.put(&disk, &key, LEASE_AAD).await;
        }
        let state = space.check(&disk, End::Done).await;
        if is_seen {
            // No manifest is stored for a mixture, and nobody is sent to another prefix.
            let refusal = state.unwrap_err();
            assert!(
                matches!(refusal, SpaceError::Validation { .. }),
                "{refusal}"
            );
            let said = format!("opens {} and does not open 1", count - 1);
            assert!(refusal.to_string().contains(&said), "{refusal}");
        } else {
            assert_eq!(state.unwrap(), InitState::Unfinished);
        }
    }
}

/// Whoever may write to the bucket decides how large an object is.
#[tokio::test]
async fn an_object_that_is_too_large_for_a_record_is_not_read() {
    let max = ACCESS_RECORD_BYTES_MAX;
    for key in [
        "leases/ws-1.sealed",
        "access.signed",
        "access-held/1.signed",
    ] {
        for (bytes, is_read) in [(max - 1, true), (max, true), (max + 1, false)] {
            let (space, disk) = (Space::new(1), disk());
            let any = PutCondition::Unconditional;
            disk.put(key, vec![b'x'; bytes], any).await.unwrap();
            // Every read fails.
            let state = space.check(&disk, End::Failed).await;
            assert_eq!(state.is_err(), is_read, "{key} {bytes}");
            if !is_read {
                assert_eq!(state.unwrap(), InitState::Occupied);
            }
        }
    }
}

/// What `init` answers if its upload and the read after it end like this.
async fn outcome(put: End, get: End) -> (Result<WorkerResponse>, Duration, bool) {
    let (space, disk) = (Space::new(1), disk());
    let began = Instant::now();
    let answer = space.upload(bucket(&disk, put, get), VcsMode::Jj).await;
    let took = began.elapsed();
    let (keys, id) = (&space.subkeys.domain_keys, &space.config.space_id);
    let stored = read_manifest(disk.as_ref(), keys, id).await.unwrap();
    (answer, took, stored.is_some())
}

#[tokio::test(start_paused = true)]
async fn an_upload_counts_as_stored_only_if_the_manifest_is_seen() {
    for put in [End::Lost, End::Repeated] {
        let (answer, _, is_stored) = Box::pin(outcome(put, End::Done)).await;
        assert!(matches!(answer, Ok(WorkerResponse::Ok)), "{answer:?}");
        assert!(is_stored);
    }
    for (put, get, is_there) in [
        (End::Failed, End::Done, false),
        (End::Silent, End::Done, false),
        (End::Lost, End::Failed, true),
        (End::Repeated, End::Failed, true),
        (End::Repeated, End::Silent, true),
        (End::Silent, End::Silent, false),
    ] {
        let (answer, took, is_stored) = Box::pin(outcome(put, get)).await;
        let failure = answer.unwrap_err();
        let is_unknown = matches!(failure, SpaceError::Storage { .. });
        assert!(is_unknown, "{put:?} {get:?}: {failure}");
        assert_eq!(is_stored, is_there);
        let limit = INIT_UPLOAD_SECONDS + INIT_READ_BACK_SECONDS;
        assert!(took <= Duration::from_secs(limit + 1), "{took:?}");
    }
}

#[tokio::test]
async fn a_manifest_that_came_first_decides_the_answer() {
    let (space, other, disk) = (Space::new(1), Space::new(2), disk());
    let line = || bucket(&disk, End::Done, End::Done);
    let first = space.upload(line(), VcsMode::Both).await.unwrap();
    assert!(matches!(first, WorkerResponse::Ok));
    let before = disk.get(MANIFEST).await.unwrap().unwrap().bytes;

    // Another process on the same host has finished the same Space.
    let same = space.upload(line(), VcsMode::Both).await.unwrap();
    assert!(matches!(same, WorkerResponse::Ok));
    for (sender, vcs, expected) in [
        (&space, VcsMode::Jj, InitState::Complete),
        (&other, VcsMode::Both, InitState::Occupied),
    ] {
        match sender.upload(line(), vcs).await.unwrap() {
            WorkerResponse::InitState { state, found } => {
                assert_eq!(state, expected);
                assert_eq!(found.unwrap().as_str(), MANIFEST);
            }
            answer => panic!("unexpected answer {answer:?}"),
        }
    }
    let after = disk.get(MANIFEST).await.unwrap().unwrap().bytes;
    assert_eq!(after, before);
}
