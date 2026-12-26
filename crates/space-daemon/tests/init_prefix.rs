//! `kleya-spaced worker` for `kleya space init`: what it says about a prefix.

#![allow(clippy::unwrap_used, clippy::panic)]

use space_core::{
    crypto::{AttachSubkeys, HybridSigningKeyPair, SpaceDomainKeys},
    fakes::{FakeClock, InMemoryObjectStore},
    model::{
        worker::{WorkerRequest, WorkerResponse},
        InitState, KeyId, LayoutName, SpaceConfig,
    },
    ports::{Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, StoredRecord},
    Result, SpaceError,
};
use space_daemon::worker::execute_worker;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

const T0: u64 = 1_760_000_000;

/// A bucket that refuses to list one name, and notes what it is asked for.
struct Bucket {
    inner: InMemoryObjectStore,
    unlisted: Mutex<Option<LayoutName>>,
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ObjectStore for Bucket {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        panic!("'{key}' was read")
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        panic!("'{key}' was read")
    }

    async fn get_if_changed(&self, key: &str, _etag: Option<&str>) -> Result<Conditional> {
        panic!("'{key}' was read")
    }

    async fn get_range(&self, key: &str, _start: u64, _end: u64) -> Result<Option<Vec<u8>>> {
        panic!("'{key}' was read")
    }

    async fn put(&self, key: &str, _body: Vec<u8>, _condition: PutCondition) -> Result<String> {
        panic!("'{key}' was written")
    }

    async fn delete(&self, key: &str) -> Result<()> {
        panic!("'{key}' was deleted")
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        panic!("everything under '{prefix}' was listed")
    }

    async fn list_first(&self, prefix: &str, max: usize) -> Result<Vec<ObjectMeta>> {
        assert_eq!(max, 1);
        self.asked.lock().unwrap().push(prefix.to_owned());
        if self
            .unlisted
            .lock()
            .unwrap()
            .is_some_and(|name| name.as_str() == prefix)
        {
            let refusal = std::io::Error::other("AccessDenied");
            return Err(SpaceError::storage("test", refusal));
        }
        self.inner.list_first(prefix, max).await
    }
}

struct Scene {
    bucket: Arc<Bucket>,
    config: SpaceConfig,
    subkeys: AttachSubkeys,
}

impl Scene {
    fn new() -> Self {
        let root = HybridSigningKeyPair::generate().unwrap();
        let config = serde_json::json!({
            "space_name": "alpha", "space_id": root.space_id(), "bucket": "b", "prefix": "",
            "key_store": "file",
        });
        Self {
            bucket: Arc::new(Bucket {
                inner: InMemoryObjectStore::new(Arc::new(FakeClock::new(T0))),
                unlisted: Mutex::new(None),
                asked: Mutex::default(),
            }),
            config: serde_json::from_value(config).unwrap(),
            subkeys: AttachSubkeys {
                domain_keys: SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST),
                root_public_key: root.public_key().clone(),
                s3_credentials: None,
            },
        }
    }

    async fn put(&self, key: &str) {
        let any = PutCondition::Unconditional;
        self.bucket
            .inner
            .put(key, b"x".to_vec(), any)
            .await
            .unwrap();
    }

    async fn check(&self) -> Result<(InitState, Option<&'static str>)> {
        let request = WorkerRequest::InitCheck {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys.clone()),
            is_repeat: false,
        };
        let store = Arc::clone(&self.bucket) as Arc<dyn ObjectStore>;
        match execute_worker(request, Some(store), Path::new("/nonexistent")).await? {
            WorkerResponse::InitState { state, found } => {
                Ok((state, found.map(LayoutName::as_str)))
            }
            other => panic!("unexpected answer {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_prefix_is_in_use_from_its_first_object_with_a_name_of_the_layout() {
    for name in LayoutName::all() {
        let scene = Scene::new();
        let name = name.as_str();
        scene.put("README").await;
        scene.put("manifest.sealed.bak").await;
        scene.put("access.signed/x").await;
        scene.put("work-2/manifest.sealed").await;
        assert_eq!(scene.check().await.unwrap(), (InitState::Empty, None));
        let key = if name.ends_with('/') {
            format!("{name}x")
        } else {
            name.into()
        };
        scene.put(&key).await;
        assert_eq!(
            scene.check().await.unwrap(),
            (InitState::Occupied, Some(name))
        );
    }
}

#[tokio::test]
async fn an_empty_prefix_is_one_that_was_asked_for_every_name() {
    let scene = Scene::new();
    scene.check().await.unwrap();
    let asked = scene.bucket.asked.lock().unwrap().clone();
    let names: Vec<_> = LayoutName::all().map(LayoutName::as_str).collect();
    assert_eq!(asked, names);
}

#[tokio::test]
async fn a_name_that_cannot_be_listed_leaves_the_prefix_unknown() {
    for name in LayoutName::all() {
        let scene = Scene::new();
        *scene.bucket.unlisted.lock().unwrap() = Some(name);
        let failure = scene.check().await.unwrap_err();
        assert!(matches!(failure, SpaceError::Storage { .. }), "{failure}");
    }
}

#[tokio::test]
async fn the_keys_of_another_space_are_refused_before_the_bucket_is_asked() {
    let mut scene = Scene::new();
    scene.config.space_id = HybridSigningKeyPair::generate().unwrap().space_id();
    let refusal = scene.check().await.unwrap_err();
    assert!(
        matches!(refusal, SpaceError::Unauthorized { .. }),
        "{refusal}"
    );
    assert!(scene.bucket.asked.lock().unwrap().is_empty());
}
