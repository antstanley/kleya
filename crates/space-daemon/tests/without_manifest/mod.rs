//! Attaching a Space whose bucket has no manifest: refused if nothing is there at all, and
//! otherwise with the default settings.

use super::{daemon_options, wait_until, Node, Timed};
use space_core::{
    crypto::s3_keys,
    limits::IPC_VERSION_V1,
    model::{LayoutName, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse},
    ports::{Conditional, ObjectData, ObjectMeta, ObjectStore, PutCondition, StoredRecord},
    Result, SpaceError,
};
use space_daemon::{
    ipc::ipc_request,
    run::{start, RunningDaemon},
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

async fn keys(t: &Timed) -> Vec<String> {
    let listed = t.store.inner.list("").await.unwrap();
    listed.into_iter().map(|meta| meta.key).collect()
}

async fn wipe(t: &Timed) {
    for key in keys(t).await {
        t.store.inner.delete(&key).await.unwrap();
    }
}

/// The status as it is sent.
async fn status(daemon: &RunningDaemon) -> serde_json::Value {
    let ipc_version = IPC_VERSION_V1;
    let request = SpaceIpcRequest::Status { ipc_version };
    let answer = ipc_request(daemon.control_socket(), &request).await;
    serde_json::to_value(answer.unwrap()).unwrap()
}

/// `manifest_missing` of an attached Space, which has to be left out if it is false.
async fn is_missing(daemon: &RunningDaemon) -> bool {
    let json = status(daemon).await;
    assert!(json["grant"].is_object(), "{json}");
    let is_missing = json.get("manifest_missing").map(|it| it.as_bool().unwrap());
    assert_ne!(is_missing, Some(false));
    is_missing.unwrap_or_default()
}

async fn unmount_offline(daemon: RunningDaemon) {
    let request = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force: false,
        offline: true,
        discard: false,
    };
    let answer = ipc_request(daemon.control_socket(), &request).await;
    let ended = matches!(answer.unwrap(), SpaceIpcResponse::Unmounted { .. });
    assert!(ended);
    daemon.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_of_which_nothing_is_anywhere_is_refused_and_nothing_is_stored() {
    let node = Node::new().await;
    let mut t = Timed::plain(0xB1);
    t.auth.config.prefix = "team/work/".into();
    wipe(&t).await;
    // Files of others do not count.
    let any = PutCondition::Unconditional;
    let other = t.store.inner.put("README", b"x".to_vec(), any);
    other.await.unwrap();
    let daemon = t.spawn(&node);
    for _ in 0..2 {
        let SpaceIpcResponse::Error { code, reason } = t.attach_space(&daemon).await else {
            panic!("a Space without anything was attached");
        };
        assert_eq!(code, SpaceIpcErrorCode::Invalid);
        let bucket = &t.auth.config.bucket;
        for wanted in [
            format!("there is nothing of the Space 'alpha' in 's3://{bucket}/team/work/'"),
            "check \"bucket\" and \"prefix\" in 'alpha.json'".into(),
            format!("run: kleya space init alpha --bucket {bucket}"),
        ] {
            assert!(reason.contains(&wanted), "{reason}");
        }
        assert_eq!(keys(&t).await, ["README"]);
        assert!(!node.store_dir().exists());
    }
    // What the message proposes makes the next attach succeed.
    t.auth.init(&t.store.inner);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(!is_missing(&daemon).await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_without_a_manifest_can_be_attached_until_there_is_one_again() {
    let node = Node::new().await;
    let t = Timed::plain(0xB2);
    let daemon = t.start(&node).await;
    assert!(!is_missing(&daemon).await);
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    t.write(&daemon, "edit.txt", b"1").await;
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    daemon.shutdown().await.unwrap();
    let manifest = s3_keys::manifest();
    t.store.inner.delete(manifest).await.unwrap();

    let other = Node::new().await;
    let daemon = t.start(&other).await;
    assert!(is_missing(&daemon).await);
    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "edit.txt").await);

    // A manifest counts from the next attach on, also of a Space that stays attached.
    t.auth.init(&t.store.inner);
    assert!(is_missing(&daemon).await);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(!is_missing(&daemon).await);
    daemon.shutdown().await.unwrap();
    other.kleyad.stop().await;
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_object_of_any_kind_is_enough_to_attach() {
    let node = Node::new().await;
    let t = Timed::plain(0xB3);
    for name in LayoutName::all().skip(1) {
        wipe(&t).await;
        let name = name.as_str();
        let key = if name.ends_with('/') {
            format!("{name}x")
        } else {
            name.to_owned()
        };
        let any = PutCondition::Unconditional;
        t.store.inner.put(&key, b"x".to_vec(), any).await.unwrap();
        let daemon = t.start(&node).await;
        assert!(is_missing(&daemon).await, "{name}");
        daemon.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(node.state_dir());
    }
    node.kleyad.stop().await;
}

/// The bucket was emptied, and the only copy of the work is on this host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_has_something_of_the_space_is_not_refused() {
    let node = Node::new().await;
    let mut t = Timed::plain(0xB4);
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    t.write(&daemon, "edit.txt", b"1").await;

    // While it is attached, and after its grant has ended.
    wipe(&t).await;
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(is_missing(&daemon).await);
    let end = t.grant.1;
    t.host.set(end);
    t.server.set(end);
    t.grant = (end, end + 10 * 86_400);
    wait_until(Duration::from_secs(20), || async {
        status(&daemon).await.get("grant").is_none()
    })
    .await;
    wipe(&t).await;
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "edit.txt").await);

    // After an unmount that has kept the local store.
    unmount_offline(daemon).await;
    wipe(&t).await;
    let daemon = t.start(&node).await;
    assert!(is_missing(&daemon).await);
    assert!(t.has_file(&daemon, "edit.txt").await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manifest_that_is_not_of_this_space_fails_the_attach() {
    let node = Node::new().await;
    let (t, other) = (Timed::plain(0xB5), Timed::plain(0xB6));
    let manifest = s3_keys::manifest();
    let foreign = other.store.get(manifest).await.unwrap().unwrap().bytes;
    let daemon = t.spawn(&node);
    for bytes in [foreign, b"x".to_vec()] {
        let any = PutCondition::Unconditional;
        t.store.inner.put(manifest, bytes, any).await.unwrap();
        let answer = t.attach_space(&daemon).await;
        assert!(matches!(answer, SpaceIpcResponse::Error { .. }));
    }
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// A bucket in which nobody may look which objects there are.
struct Unlisted(Arc<dyn ObjectStore>);

#[async_trait::async_trait]
impl ObjectStore for Unlisted {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.0.get(key).await
    }

    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        self.0.get_record(key).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.0.get_if_changed(key, etag).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.0.get_range(key, start, end).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.0.put(key, body, condition).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.0.delete(key).await
    }

    async fn list(&self, _prefix: &str) -> Result<Vec<ObjectMeta>> {
        let refused = std::io::Error::other("AccessDenied");
        Err(SpaceError::storage("test", refused))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prefix_that_cannot_be_listed_does_not_keep_an_owner_out() {
    let node = Node::new().await;
    let t = Timed::plain(0xB7);
    wipe(&t).await;
    let store = Arc::new(Unlisted(Arc::clone(&t.store) as _));
    let (dirs, clock) = ((node.kleyad.run_dir.clone(), node.state_dir()), &t.host);
    let options = daemon_options(
        "alpha",
        (&dirs.0, &dirs.1),
        store,
        Arc::clone(clock) as _,
        Arc::clone(&node.mounts) as _,
    );
    let daemon = start(options, CancellationToken::new()).unwrap();
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(is_missing(&daemon).await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}
