//! The listing of `artifacts/` over the control socket.

use super::{Node, Timed};
use space_core::{
    artifacts::ArtifactEntry,
    limits::{ARTIFACT_KEY_BYTES_MAX, IPC_VERSION_V1},
    model::{SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse},
};
use space_daemon::{ipc::ipc_request, run::RunningDaemon};
use space_nfs::proto::{CreateHow3, SAttr3};

async fn ask(daemon: &RunningDaemon, after: Option<&str>) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::ListArtifacts {
        ipc_version: IPC_VERSION_V1,
        after: after.map(str::to_owned),
    };
    ipc_request(daemon.control_socket(), &request)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_gets_all_artifacts_in_parts() {
    let node = Node::new().await;
    let t = Timed::plain(0xA7);
    let daemon = t.spawn(&node);
    let answer = ask(&daemon, None).await;
    let expected = SpaceIpcErrorCode::Invalid;
    let is_refused = matches!(&answer, SpaceIpcResponse::Error { code, .. } if *code == expected);
    assert!(is_refused, "it is not attached: {answer:?}");
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    let nothing = SpaceIpcResponse::Artifacts {
        artifacts: Vec::new(),
        more: false,
    };
    assert_eq!(ask(&daemon, None).await, nothing);

    let vfs = daemon.daemon().vfs().await.unwrap();
    let root = vfs.lookup_rel_path("artifacts").unwrap().unwrap();
    // JSON has six bytes for each of these characters.
    let pad = "\u{1}".repeat(200);
    let keys: Vec<String> = (0..100).map(|index| format!("{index:03}{pad}")).collect();
    for (index, key) in keys.iter().enumerate() {
        let is_renamed = index % 2 == 0;
        let name = if is_renamed { "new" } else { key };
        let how = CreateHow3::Unchecked(SAttr3::default());
        let _ = vfs.create(root, name, how).await.unwrap();
        if is_renamed {
            let _ = vfs.rename(root, name, root, key).unwrap();
        }
    }
    // macOS keeps the attributes of a file like this.
    let how = CreateHow3::Unchecked(SAttr3::default());
    let attributes = vfs.create(root, "._050", how).await.unwrap();
    let written = vfs.write(attributes.ino, 0, b"\x00\x05\x16\x07\x00").await;
    let _ = written.unwrap();
    drop(vfs);
    let (mut found, mut pages): (Vec<ArtifactEntry>, _) = (Vec::new(), 0);
    loop {
        let after = found.last().map(|last| last.key.clone());
        let answer = ask(&daemon, after.as_deref()).await;
        let SpaceIpcResponse::Artifacts { artifacts, more } = answer else {
            panic!("{answer:?}");
        };
        found.extend(artifacts);
        pages += 1;
        if !more {
            break;
        }
    }
    assert!(pages > 2, "{pages}");
    let expected = keys.iter().enumerate().map(|(index, key)| ArtifactEntry {
        key: key.clone(),
        published: index % 2 == 0,
    });
    assert_eq!(found, expected.collect::<Vec<_>>());

    let last = "k".repeat(ARTIFACT_KEY_BYTES_MAX);
    assert_eq!(ask(&daemon, Some(&last)).await, nothing);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}
