//! Where a daemon mounts a Space that it is given.

use super::{
    daemon_options, ipc_request, start, Arc, CancellationToken, Clock, Node, ObjectStore, PathBuf,
    RunningDaemon, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, Timed, IPC_VERSION_V1,
};

/// What an attach asks for: a mountpoint, or whether to go without one.
type Asked<'a> = (Option<&'a str>, bool);
const USUAL: Asked = (None, false);
const NOWHERE: Asked = (None, true);

struct Scene {
    t: Timed,
    node: Node,
}

impl Scene {
    async fn new(seed: u8) -> Self {
        let (t, node) = (Timed::plain(seed), Node::new().await);
        Self { t, node }
    }

    fn start(&self, home_dir: Option<PathBuf>) -> RunningDaemon {
        let (t, node) = (&self.t, &self.node);
        let mut options = daemon_options(
            "alpha",
            (&node.kleyad.run_dir, &node.state_dir()),
            Arc::clone(&t.store) as Arc<dyn ObjectStore>,
            Arc::clone(&t.host) as Arc<dyn Clock>,
            node.mounts.clone(),
        );
        options.home_dir = home_dir;
        start(options, CancellationToken::new()).unwrap()
    }

    async fn attach(&self, daemon: &RunningDaemon, asked: Asked<'_>) -> SpaceIpcResponse {
        self.attach_enrolled(daemon, &self.t.enroll(daemon).await, asked)
            .await
    }

    async fn attach_enrolled(
        &self,
        daemon: &RunningDaemon,
        enrolled: &SpaceIpcResponse,
        asked: Asked<'_>,
    ) -> SpaceIpcResponse {
        let mut request = self.t.attach_request(enrolled);
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            ..
        } = &mut request
        {
            (*mountpoint, *headless) = (asked.0.map(str::to_owned), asked.1);
        }
        let answer = ipc_request(daemon.control_socket(), &request).await;
        answer.unwrap()
    }
}

async fn mounted_at(daemon: &RunningDaemon) -> Option<String> {
    let status = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let answer = ipc_request(daemon.control_socket(), &status).await;
    match answer.unwrap() {
        SpaceIpcResponse::Status { mountpoint, .. } => mountpoint,
        other => panic!("unexpected {other:?}"),
    }
}

#[track_caller]
fn assert_refused(answer: &SpaceIpcResponse, told: &str) {
    assert!(
        matches!(answer, SpaceIpcResponse::Error { code: SpaceIpcErrorCode::Invalid, reason }
            if reason.contains(told)),
        "{answer:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_is_mounted_in_the_home_directory_and_then_where_it_was() {
    let scene = Scene::new(0x21).await;
    let home = Some(PathBuf::from("/home/dev"));
    let daemon = scene.start(home.clone());
    assert_eq!(scene.attach(&daemon, USUAL).await, SpaceIpcResponse::Ok);
    assert_eq!(
        mounted_at(&daemon).await.as_deref(),
        Some("/home/dev/space/alpha")
    );
    daemon.shutdown().await.unwrap();

    let scene = Scene::new(0x22).await;
    let daemon = scene.start(home.clone());
    let elsewhere = (Some("/mnt/alpha"), false);
    assert_eq!(scene.attach(&daemon, elsewhere).await, SpaceIpcResponse::Ok);
    // The workspace keeps the local store, and with it the mountpoint.
    assert_eq!(
        scene.t.attach_ws(&daemon, false).await,
        SpaceIpcResponse::Ok
    );
    let unmount = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force: false,
        offline: true,
        discard: false,
    };
    let left = ipc_request(daemon.control_socket(), &unmount).await;
    assert!(matches!(
        left.unwrap(),
        SpaceIpcResponse::Unmounted {
            store_retained: true,
            ..
        }
    ));
    daemon.wait().await.unwrap();
    let daemon = scene.start(home);
    assert_eq!(scene.attach(&daemon, USUAL).await, SpaceIpcResponse::Ok);
    assert_eq!(mounted_at(&daemon).await.as_deref(), Some("/mnt/alpha"));
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mounted_space_stays_where_it_is() {
    let scene = Scene::new(0x23).await;
    let daemon = scene.start(Some("/home/dev".into()));
    let here = (Some("/mnt/alpha"), false);
    assert_eq!(scene.attach(&daemon, here).await, SpaceIpcResponse::Ok);
    for asked in [(Some("/mnt/other"), false), NOWHERE] {
        let answer = scene.attach(&daemon, asked).await;
        assert_refused(&answer, "already mounted at '/mnt/alpha'");
    }
    for asked in [here, USUAL] {
        assert_eq!(scene.attach(&daemon, asked).await, SpaceIpcResponse::Ok);
        assert_eq!(mounted_at(&daemon).await.as_deref(), Some("/mnt/alpha"));
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_can_be_attached_without_a_mount_and_mounted_later() {
    let scene = Scene::new(0x24).await;
    let daemon = scene.start(Some("/home/dev".into()));
    for _ in 0..2 {
        assert_eq!(scene.attach(&daemon, NOWHERE).await, SpaceIpcResponse::Ok);
        assert_eq!(mounted_at(&daemon).await, None);
    }
    assert_eq!(scene.attach(&daemon, USUAL).await, SpaceIpcResponse::Ok);
    let expected = Some("/home/dev/space/alpha");
    assert_eq!(mounted_at(&daemon).await.as_deref(), expected);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_without_a_home_directory_has_to_be_told_where() {
    let scene = Scene::new(0x25).await;
    let daemon = scene.start(None);
    assert_refused(&scene.attach(&daemon, USUAL).await, "without HOME");
    let here = (Some("/mnt/alpha"), false);
    assert_eq!(scene.attach(&daemon, here).await, SpaceIpcResponse::Ok);
    daemon.shutdown().await.unwrap();
}

/// Both find the Space unmounted when they begin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attach_does_not_succeed_if_another_has_mounted_the_space_elsewhere_meanwhile() {
    let scene = Scene::new(0x26).await;
    let daemon = scene.start(Some("/home/dev".into()));
    let enrolled = scene.t.enroll(&daemon).await;
    let at = |place| scene.attach_enrolled(&daemon, &enrolled, (Some(place), false));
    let answers = tokio::join!(at("/mnt/one"), at("/mnt/other"));
    let mounted = mounted_at(&daemon).await.unwrap();
    let mut attached = 0;
    for (place, answer) in [("/mnt/one", answers.0), ("/mnt/other", answers.1)] {
        if mounted == place {
            assert_eq!(answer, SpaceIpcResponse::Ok);
            attached += 1;
        } else {
            assert_refused(&answer, "already mounted at");
        }
    }
    assert_eq!(attached, 1);
    daemon.shutdown().await.unwrap();
}

/// The place is noted before the mount, so that a daemon which ends in between finds it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_place_where_the_mount_failed_is_forgotten_without_a_mount() {
    let scene = Scene::new(0x27).await;
    let home = Some(PathBuf::from("/home/dev"));
    let daemon = scene.start(home.clone());
    assert_eq!(scene.attach(&daemon, NOWHERE).await, SpaceIpcResponse::Ok);
    // The workspace keeps the local store.
    let held = scene.t.attach_ws(&daemon, false).await;
    assert_eq!(held, SpaceIpcResponse::Ok);
    scene.node.mounts.refuse_mount(true);
    let failed = scene.attach(&daemon, (Some("/mnt/alpha"), false)).await;
    assert!(
        matches!(
            failed,
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::Io,
                ..
            }
        ),
        "{failed:?}"
    );
    scene.node.mounts.refuse_mount(false);
    assert_eq!(scene.attach(&daemon, NOWHERE).await, SpaceIpcResponse::Ok);
    let unmount = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force: false,
        offline: true,
        discard: false,
    };
    let left = ipc_request(daemon.control_socket(), &unmount).await;
    assert!(
        matches!(
            left,
            Ok(SpaceIpcResponse::Unmounted {
                store_retained: true,
                ..
            })
        ),
        "{left:?}"
    );
    daemon.wait().await.unwrap();
    let daemon = scene.start(home);
    assert_eq!(scene.attach(&daemon, USUAL).await, SpaceIpcResponse::Ok);
    let expected = Some("/home/dev/space/alpha");
    assert_eq!(mounted_at(&daemon).await.as_deref(), expected);
    daemon.shutdown().await.unwrap();
}
