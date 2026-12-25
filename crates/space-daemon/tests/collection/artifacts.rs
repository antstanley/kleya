//! Artifacts on hosts that may all publish: what counts as finished, and two versions of one.

use super::*;
use space_core::model::SharedPublicationStatus;

impl Host {
    pub(super) async fn publication(&self) -> SharedPublicationStatus {
        let ipc_version = IPC_VERSION_V1;
        match self.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status { durability, .. } => durability.unwrap().shared,
            other => panic!("expected a status, got {other:?}"),
        }
    }

    /// Name of a conflict copy that this host makes.
    async fn copy_of(&self, path: &str) -> String {
        let ipc_version = IPC_VERSION_V1;
        match self.ipc(SpaceIpcRequest::EnrollInfo { ipc_version }).await {
            SpaceIpcResponse::EnrollInfo { endpoint_id, .. } => {
                format!("{path}.conflict-{}", endpoint_id.short_hex())
            }
            other => panic!("expected an enrollment, got {other:?}"),
        }
    }

    async fn reads(&self, path: &str, content: &[u8]) {
        let found = self.content_at(path).await;
        assert_eq!(found.as_deref(), Some(content), "{path}");
    }

    async fn lacks(&self, path: &str) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        assert_eq!(vfs.lookup_rel_path(path).unwrap(), None, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_is_shared_once_it_is_renamed_into_place() {
    let lab = Lab::new(0xAD).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.put_directly("artifacts/ci/log", b"unfinished").await;
    a.put("artifacts/ci/report", b"finished").await;
    a.exchange().await;
    b.exchange().await;
    b.reads("artifacts/ci/report", b"finished").await;
    b.lacks("artifacts/ci/log").await;
    assert_eq!(a.publication().await.unpublished, ["artifacts/ci/log"]);
    // It is still being written, so this host is not asked to wait for it.
    assert!(!a.publication().await.is_pending());
    a.move_to("artifacts/ci/log", "artifacts/ci/log.txt").await;
    a.exchange().await;
    b.exchange().await;
    b.reads("artifacts/ci/log.txt", b"unfinished").await;
    assert_eq!(a.publication().await.unpublished, Vec::<String>::new());
    a.stop().await;
    b.stop().await;
}

/// What another host publishes takes the path, and the unfinished file goes on beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_file_makes_room_and_is_kept() {
    let lab = Lab::new(0xAE).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.put_directly("artifacts/log", b"of a").await;
    a.put_directly("artifacts/out/one", b"of a").await;
    a.put_directly("artifacts/deep", b"of a").await;
    let vfs = a.daemon().daemon().vfs().await.unwrap();
    let open = vfs.lookup_rel_path("artifacts/log").unwrap().unwrap();
    b.put("artifacts/log", b"of b").await;
    b.put("artifacts/out", b"a file").await;
    b.put("artifacts/deep/file", b"in a directory").await;
    b.exchange().await;
    a.exchange().await;
    a.exchange().await;
    for host in [&a, &b] {
        host.reads("artifacts/log", b"of b").await;
        host.reads("artifacts/out", b"a file").await;
        host.reads("artifacts/deep/file", b"in a directory").await;
    }
    let copies = [
        a.copy_of("artifacts/log").await,
        a.copy_of("artifacts/out").await,
        a.copy_of("artifacts/deep").await,
    ];
    a.reads(&copies[0], b"of a").await;
    a.reads(&format!("{}/one", copies[1]), b"of a").await;
    a.reads(&copies[2], b"of a").await;
    let status = a.publication().await;
    let conflicts: BTreeSet<&String> = status.conflict_paths.iter().collect();
    assert_eq!(conflicts, copies.iter().collect());
    assert_eq!(status.unpublished.len(), 3);
    // The program that writes it goes on, and does not touch the artifact.
    vfs.write(open, 4, b", more").await.unwrap();
    a.reads(&copies[0], b"of a, more").await;
    a.reads("artifacts/log", b"of b").await;
    b.exchange().await;
    b.lacks(&copies[0]).await;
    drop(vfs);
    a.stop().await;
    b.stop().await;
}

/// A directory that others remove stays as long as something in it is only here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_directory_stays_for_an_unfinished_file() {
    let lab = Lab::new(0xAF).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.put("artifacts/v1/bin", b"built").await;
    a.exchange().await;
    b.exchange().await;
    a.put_directly("artifacts/v1/log", b"unfinished").await;
    let vfs = b.daemon().daemon().vfs().await.unwrap();
    let top = vfs.lookup_rel_path("artifacts").unwrap().unwrap();
    let dir = vfs.lookup_rel_path("artifacts/v1").unwrap().unwrap();
    vfs.remove(dir, "bin").await.unwrap();
    vfs.rmdir(top, "v1").unwrap();
    b.put("artifacts/v2", b"after it").await;
    b.exchange().await;
    for _ in 0..2 {
        a.exchange().await;
        a.lacks("artifacts/v1/bin").await;
        a.reads("artifacts/v1/log", b"unfinished").await;
        a.reads("artifacts/v2", b"after it").await;
    }
    b.exchange().await;
    b.lacks("artifacts/v1").await;
    // Once it is finished, the directory comes back.
    a.move_to("artifacts/v1/log", "artifacts/v1/log.txt").await;
    a.exchange().await;
    b.exchange().await;
    b.reads("artifacts/v1/log.txt", b"unfinished").await;
    drop(vfs);
    a.stop().await;
    b.stop().await;
}

/// A program goes on with a file in `shared/` that has to make room for the one of another host.
/// That makes one copy, and not another one with each pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conflict_copy_gets_what_is_written_meanwhile() {
    let lab = Lab::new(0xB6).await;
    let (a, b) = (lab.host().await, lab.host().await);
    for name in ["shared/mode", "shared/log"] {
        a.put(name, b"of a").await;
    }
    a.exchange().await;
    for name in ["shared/mode", "shared/log"] {
        b.put(name, b"of b").await;
    }
    let vfs = b.daemon().daemon().vfs().await.unwrap();
    let mode = vfs.lookup_rel_path("shared/mode").unwrap().unwrap();
    let log = vfs.lookup_rel_path("shared/log").unwrap().unwrap();
    b.line.before_each(move |request| {
        let is_root = request.is(Op::Put, SharedSlice::Coord.root_key());
        let vfs = Arc::clone(&vfs);
        async move {
            if is_root {
                let private = SAttr3 {
                    mode: Some(0o600),
                    ..SAttr3::default()
                };
                vfs.setattr(mode, private, None).await.unwrap();
                let end = vfs.store().get_inode(log).unwrap().unwrap().size;
                vfs.write(log, end, b"+").await.unwrap();
            }
            Act::Go
        }
    });
    for _ in 0..3 {
        b.exchange().await;
    }
    let roots = b.line.count(Op::Put, SharedSlice::Coord.root_key());
    b.line.clear();
    b.exchange().await;
    a.exchange().await;
    let mode = b.copy_of("shared/mode").await;
    let log = b.copy_of("shared/log").await;
    let written = format!("of b{}", "+".repeat(roots));
    for host in [&a, &b] {
        host.reads("shared/mode", b"of a").await;
        host.reads("shared/log", b"of a").await;
        host.reads(&mode, b"of b").await;
        assert_eq!(host.inode(&mode).await.mode & 0o777, 0o600);
        host.reads(&log, written.as_bytes()).await;
        host.lacks(&format!("{log}-2")).await;
    }
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_artifact_wins_only_over_the_version_that_was_seen() {
    let lab = Lab::new(0xB0).await;
    let (a, b) = (lab.host().await, lab.host().await);
    for name in ["replaced", "removed", "both", "same", "gone"] {
        a.put(&format!("artifacts/{name}"), b"first").await;
    }
    a.exchange().await;
    b.exchange().await;
    let remove = |host: &Host, name: &'static str| {
        let daemon = Arc::clone(host.daemon().daemon());
        async move {
            let vfs = daemon.vfs().await.unwrap();
            let dir = vfs.lookup_rel_path("artifacts").unwrap().unwrap();
            vfs.remove(dir, name).await.unwrap();
        }
    };
    a.put("artifacts/replaced", b"second").await;
    remove(&a, "removed").await;
    a.put("artifacts/both", b"of a").await;
    b.put("artifacts/both", b"of b").await;
    a.put("artifacts/same", b"equal").await;
    b.put("artifacts/same", b"equal").await;
    remove(&a, "gone").await;
    b.put("artifacts/gone", b"of b").await;
    a.exchange().await;
    b.exchange().await;
    a.exchange().await;
    let copy = b.copy_of("artifacts/both").await;
    for host in [&a, &b] {
        host.reads("artifacts/replaced", b"second").await;
        host.lacks("artifacts/removed").await;
        host.reads("artifacts/both", b"of a").await;
        host.reads(&copy, b"of b").await;
        host.reads("artifacts/same", b"equal").await;
        host.lacks(&b.copy_of("artifacts/same").await).await;
        host.reads("artifacts/gone", b"of b").await;
    }
    assert_eq!(b.publication().await.conflict_paths, [copy]);
    a.stop().await;
    b.stop().await;
}
