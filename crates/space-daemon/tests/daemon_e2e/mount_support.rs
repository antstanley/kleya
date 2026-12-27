//! What `enroll-info` says about whether the host can mount, and how often that is tried.

use super::*;
use space_core::model::MountSupport;

async fn asked(daemon: &RunningDaemon) -> Option<MountSupport> {
    let ipc_version = IPC_VERSION_V1;
    let enroll = SpaceIpcRequest::EnrollInfo { ipc_version };
    match ipc_request(daemon.control_socket(), &enroll).await.unwrap() {
        SpaceIpcResponse::EnrollInfo { mount_support, .. } => mount_support,
        other => panic!("expected EnrollInfo, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_answer_that_stays_true_is_kept() {
    let failed = MountSupport::failed("no answer");
    for known in [MountSupport::Yes, MountSupport::impossible("no client")] {
        let tmp = short_tmp();
        let (run_dir, state_dir) = (tmp.path().join("run"), tmp.path().join("state"));
        let _kleyad = TestKleyad::start(run_dir.clone()).await;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let store = Arc::new(InMemoryObjectStore::new(Arc::clone(&clock)));
        let mounts = Arc::new(FakeMounts::default());
        mounts.will_support([failed.clone(), failed.clone(), known.clone()]);
        let daemon = spawn_daemon_with_mounts(
            "alpha",
            (&run_dir, &state_dir),
            store,
            clock,
            Arc::clone(&mounts) as _,
        );
        assert_eq!(asked(&daemon).await.as_ref(), Some(&failed));
        assert_eq!(asked(&daemon).await.as_ref(), Some(&failed));
        // Those who ask while it is being tried get the same answer.
        let answers = tokio::join!(asked(&daemon), asked(&daemon), asked(&daemon));
        for answer in [answers.0, answers.1, answers.2, asked(&daemon).await] {
            assert_eq!(answer.as_ref(), Some(&known));
        }
        assert_eq!(mounts.trials(), 3);
        // Stopping the daemon is the way to have a repaired host tried again.
        let stop = SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: false,
            offline: false,
            discard: false,
        };
        let stopped = ipc_request(daemon.control_socket(), &stop).await.unwrap();
        assert!(matches!(stopped, SpaceIpcResponse::Unmounted { .. }));
        daemon.wait().await.unwrap();
    }
}
