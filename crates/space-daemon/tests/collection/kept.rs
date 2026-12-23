//! Content of files that the snapshots no longer have, and that the bucket then deletes.

use super::*;
use space_nfs::storage::StoredInode;

const SECOND: &str = "agent-2";

fn second() -> WorkspaceName {
    WorkspaceName::new(SECOND).unwrap()
}

/// A host whose files all are unmodified ones from the bucket, which it has never read. They are
/// in the snapshot of the workspace of the lab.
async fn host_with_remote(seed: u8, entries: &[(&str, &[u8])]) -> (Arc<Lab>, Host) {
    let lab = Lab::new(seed).await;
    let mut host = lab.host().await;
    host.hold(false).await;
    for (name, bytes) in entries {
        host.write(&format!("agent-1/{name}"), bytes).await;
    }
    host.flush().await.unwrap();
    host.rehydrate().await;
    (lab, host)
}

impl Host {
    async fn inode(&self, path: &str) -> StoredInode {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let inode = vfs.lookup_rel_path(path).unwrap();
        let inode = inode.unwrap_or_else(|| panic!("no '{path}'"));
        vfs.store().get_inode(inode).unwrap().unwrap()
    }

    /// Rename a file. The paths are those below the mountpoint.
    async fn move_out(&self, from: &str, to: &str) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let place = |path: &str| {
            let (dir, name) = path.rsplit_once('/').unwrap();
            (vfs.lookup_rel_path(dir).unwrap().unwrap(), name.to_owned())
        };
        let ((from_dir, from), (to_dir, to)) = (place(from), place(to));
        vfs.rename(from_dir, &from, to_dir, &to).unwrap();
    }

    async fn content_at(&self, path: &str) -> Option<Vec<u8>> {
        let inode = self.inode(path).await.ino;
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let read = vfs.read(inode, 0, 1 << 20).await.ok()?;
        Some(read.data)
    }
}

async fn is_in_bucket(lab: &Lab, bytes: &[u8]) -> bool {
    lab.chunks().await.contains_key(&Blake3Digest::hash(bytes))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_leaves_the_snapshots_keeps_its_content() {
    let entries: Vec<(String, Vec<u8>)> =
        (1..=5).map(|n| (format!("{n}.bin"), content(n))).collect();
    let named: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    let (lab, mut host) = host_with_remote(0xD1, &named).await;
    assert_eq!(host.attach(&second(), false).await, SpaceIpcResponse::Ok);
    host.write("agent-1/target/x", b"x").await;
    host.write("agent-2/target/x", b"x").await;
    let places = [
        "ws/agent-1/target/1.bin",
        "ws/agent-2/target/2.bin",
        "shared/3.bin",
        "artifacts/4.bin",
        "repo/.git/5.bin",
    ];
    for (n, to) in places.iter().enumerate() {
        host.move_out(&format!("ws/agent-1/{}.bin", n + 1), to)
            .await;
        assert!(host.inode(to).await.is_remote(), "{to}");
    }
    host.write("agent-1/new", b"new").await;

    // Without the bucket the content cannot be had, so the snapshot that has it stays.
    let before = lab.stored_lease().await;
    host.line.before_each(|request| {
        let is_read = request.op == Op::Range && request.key.starts_with("packlets/");
        std::future::ready(if is_read { Act::Fail } else { Act::Go })
    });
    host.flush().await.unwrap_err();
    host.line.clear();
    assert_eq!(lab.stored_lease().await, before);
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Failing));

    host.flush().await.unwrap();
    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    for (_, bytes) in &entries {
        assert!(!is_in_bucket(&lab, bytes).await);
    }
    host.crash().await;
    host.start().await;
    host.hold(false).await;
    for ((_, bytes), path) in entries.iter().zip(places) {
        assert_eq!(host.content_at(path).await.as_ref(), Some(bytes), "{path}");
    }
    // Moved back, it is stored like any new file.
    host.move_out(places[0], "ws/agent-1/1.bin").await;
    host.flush().await.unwrap();
    let expected = files(&[("1.bin", &content(1)), ("new", b"new")]);
    assert_eq!(lab.committed_files().await, Ok(expected));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn content_that_another_held_workspace_has_is_kept_when_that_loses_it() {
    let (lab, host) = host_with_remote(0xD2, &[("a.bin", &content(1))]).await;
    assert_eq!(host.attach(&second(), false).await, SpaceIpcResponse::Ok);
    let daemon = host.daemon().daemon();
    host.write("agent-2/copy.bin", &content(1)).await;
    daemon.flush_workspace(&second()).await.unwrap();
    host.move_out("ws/agent-1/a.bin", "shared/a.bin").await;
    host.flush().await.unwrap();
    // The other workspace protects it.
    assert!(host.inode("shared/a.bin").await.is_remote());
    host.remove("agent-2/copy.bin").await;
    daemon.flush_workspace(&second()).await.unwrap();
    assert!(!host.inode("shared/a.bin").await.is_remote());
    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    assert!(!is_in_bucket(&lab, &content(1)).await);
    assert_eq!(host.content_at("shared/a.bin").await, Some(content(1)));
    host.stop().await;
}

/// How this host comes to give the workspace up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GivenUp {
    Released,
    Fenced,
    /// Another host has taken it while no daemon ran here, and there were no edits.
    Left,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn content_that_goes_on_here_is_kept_when_its_workspace_is_given_up() {
    let ways = [GivenUp::Released, GivenUp::Fenced, GivenUp::Left];
    for (seed, way) in (0xD3..).zip(ways) {
        // The snapshot goes on to have the content, because another file has the same.
        let twice = [("a.bin", &content(1)[..]), ("b.bin", &content(1)[..])];
        let (lab, mut host) = host_with_remote(seed, &twice).await;
        host.move_out("ws/agent-1/b.bin", "shared/b.bin").await;
        host.flush().await.unwrap();
        assert!(host.inode("shared/b.bin").await.is_remote(), "{way:?}");
        let other = lab.host().await;
        match way {
            GivenUp::Released => {
                let (ipc_version, workspace) = (IPC_VERSION_V1, lab.ws.clone());
                let release = SpaceIpcRequest::WsRelease {
                    ipc_version,
                    workspace,
                };
                assert_eq!(host.ipc(release).await, SpaceIpcResponse::Ok);
                other.hold(false).await;
            }
            GivenUp::Fenced => {
                other.hold(true).await;
                let fenced = host.flush().await.unwrap_err();
                assert!(matches!(fenced, SpaceError::LeaseFenced { .. }), "{fenced}");
            }
            GivenUp::Left => {
                host.crash().await;
                other.hold(true).await;
                host.start().await;
                assert!(!host.holds().await);
                assert_eq!(host.quarantined_files().await, Vec::<Files>::new());
            }
        }
        // The files of the workspace itself are only shown, and stay where they are.
        assert!(!host.inode("shared/b.bin").await.is_remote(), "{way:?}");
        if way != GivenUp::Fenced {
            assert!(host.inode("ws/agent-1/a.bin").await.is_remote(), "{way:?}");
        }
        // The other holder may delete its files, and quarantined ones are not kept for ever.
        while is_in_bucket(&lab, &content(1)).await {
            let packlet = lab.packlet_with(&content(1)).await;
            lab.disk.delete(&packlet).await.unwrap();
        }
        assert_eq!(host.content_at("shared/b.bin").await, Some(content(1)));
        host.stop().await;
        other.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_ignore_patterns_that_are_not_noted_are_applied_again() {
    let docs = [("docs/a.bin", &content(1)[..]), ("b.bin", &content(2)[..])];
    let (lab, host) = host_with_remote(0xD6, &docs).await;
    lab.put_manifest(vec!["docs/".into()]).await;

    // Nothing can be written to a store that is locked.
    let store = host.daemon().daemon().local_store().await.unwrap();
    store.lock();
    let refused = host.deliver_grant().await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "{refused:?}"
    );
    let space = &lab.auth.config.space_name;
    let dir = LocalStoreRecord::store_dir(&host.node.state_dir(), space);
    let salt = LocalStoreRecord::read(&dir)
        .unwrap()
        .unwrap()
        .salt()
        .unwrap();
    store.unlock(lab.auth.keys.derive_local_key(&salt)).unwrap();

    assert_eq!(host.state().await, Some(WorkspaceFlushState::Clean));
    assert_eq!(host.deliver_grant().await, SpaceIpcResponse::Ok);
    assert_eq!(host.state().await, Some(WorkspaceFlushState::Pending));
    host.flush().await.unwrap();
    let left = files(&[("b.bin", &content(2))]);
    assert_eq!(lab.committed_files().await, Ok(left));
    assert_eq!(host.read("agent-1/docs/a.bin").await, Some(content(1)));
    assert!(!host.inode("ws/agent-1/docs/a.bin").await.is_remote());
    host.stop().await;
}
