//! What a controller learns from a Node that does not serve it.

use super::{
    bind_endpoint, bind_peer, close_endpoint, dial_alpn, fs, hold_role, op_id, open_role_uni,
    read_frame, recv_rev, run_node_daemon, send_rev, wait_for_nodes_registered, write_frame,
    AlpnName, Arc, AsyncWriteExt as _, BusRouter, BusServer, CancellationToken, CoreRegistration,
    Duration, HostIdentity, NodeDaemonOptions, NodeFrame, NodeReadinessProbe, NodeRequest, Payload,
    PeerRole, RemoteArgv, StreamRole, LOCAL_REVISION,
};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use std::{future::Future, time::Instant};

/// Longer than any answer of a Node on loopback, and shorter than its own time limits.
const ANSWER_LIMIT: Duration = Duration::from_secs(20);

/// Enough to notice a revision that is lost now and then.
const REFUSED_SESSIONS: usize = 100;

/// A Node with real daemons, and its paired controller.
struct Lab {
    tmp: tempfile::TempDir,
    node: iroh::Endpoint,
    controller: iroh::Endpoint,
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _paired: (CoreRegistration, Connection),
}

impl Lab {
    async fn start(readiness: NodeReadinessProbe) -> Self {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let home_dir = tmp.path().join("home");
        fs::create_dir_all(&home_dir).unwrap();
        let id = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
        let key = id.transport.clone();
        let node = bind_endpoint(key, alpns, true).await.unwrap();
        let router = Arc::new(BusRouter::new(node.clone(), id, LOCAL_REVISION.into()));
        let run_dir = tmp.path().join("run");
        let server = BusServer::bind(&run_dir, Arc::clone(&router), None).unwrap();
        let options = NodeDaemonOptions {
            readiness,
            state_dir: tmp.path().join("state"),
            home_dir,
            kleyad_socket: Some(server.control_socket_path()),
            run_dir: None,
            system_node: false,
            helper: Some(env!("CARGO_BIN_EXE_kleya-noded").into()),
            task_starter: node_daemon::tasks::launch::TaskStarter::Process(
                env!("CARGO_BIN_EXE_kleya-noded").into(),
            ),
        };
        let cancel = CancellationToken::new();
        let (bus, noded) = (cancel.clone(), cancel.clone());
        let tasks = vec![
            tokio::spawn(async move { drop(server.run(bus).await) }),
            tokio::spawn(async move { drop(run_node_daemon(options, noded).await) }),
        ];
        wait_for_nodes_registered(&router, "lab").await;
        let controller = bind_peer(&HostIdentity::generate_ephemeral().unwrap()).await;
        let paired = hold_role(&router, &controller, PeerRole::Controller).await;
        Self {
            tmp,
            node,
            controller,
            cancel,
            tasks,
            _paired: paired,
        }
    }

    async fn dial(&self) -> (Connection, SendStream, RecvStream) {
        let addr = self.node.addr();
        let alpn = AlpnName::node_v1();
        let conn = dial_alpn(&self.controller, addr, &alpn).await.unwrap();
        let (tx, rx) = conn.open_bi().await.unwrap();
        (conn, tx, rx)
    }

    async fn stop(self) {
        self.cancel.cancel();
        for task in self.tasks {
            let _ = task.await;
        }
        close_endpoint(&self.controller).await;
        close_endpoint(&self.node).await;
        drop(self.tmp);
    }
}

async fn soon<T>(what: impl Future<Output = T>) -> T {
    let ended = tokio::time::timeout(ANSWER_LIMIT, what).await;
    ended.expect("the Node did not answer in time")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_controller_of_another_revision_learns_that_of_the_node() {
    let lab = Lab::start(NodeReadinessProbe::Immediate).await;

    // kleya up to v0.1.0-rc.8 sends its whole revision before it reads that of the Node. When the
    // Node closed the session at once, it lost its own in about 9 of 100 sessions on loopback.
    for _ in 0..REFUSED_SESSIONS {
        let (conn, mut tx, mut rx) = lab.dial().await;
        send_rev(&mut tx, "another-one").await;
        assert_eq!(soon(recv_rev(&mut rx)).await, LOCAL_REVISION);
        conn.close(0u32.into(), b"refused");
    }
    let (conn, mut tx, _rx) = lab.dial().await;
    send_rev(&mut tx, "another-one").await;
    // A controller that does not end the session cannot keep it.
    let started = Instant::now();
    soon(conn.closed()).await;
    assert!(started.elapsed() < Duration::from_secs(10));

    // kleya sends the first byte of it, and no more if the two differ.
    let (conn, mut tx, mut rx) = lab.dial().await;
    tx.write_u8(11).await.unwrap();
    assert_eq!(soon(recv_rev(&mut rx)).await, LOCAL_REVISION);
    conn.close(0u32.into(), b"refused");
    lab.stop().await;
}

fn argv(program: &[&str]) -> RemoteArgv {
    let argv = program.iter().map(|arg| (*arg).to_owned()).collect();
    RemoteArgv::new(argv).unwrap()
}

fn run(script: &str) -> NodeRequest {
    NodeRequest::Run {
        argv: argv(&["/bin/sh", "-c", script]),
        pty: None,
        term: None,
        zstd: false,
        memory: None,
        credentials: None,
        library_env: false,
    }
}

/// Send `Start` with `request` after the Node has said that it is not ready.
async fn start_refused(
    lab: &Lab,
    request: NodeRequest,
    ignore_readiness: bool,
    id: u64,
) -> (Connection, SendStream, RecvStream) {
    let (conn, mut tx, mut rx) = lab.dial().await;
    send_rev(&mut tx, LOCAL_REVISION).await;
    assert_eq!(recv_rev(&mut rx).await, LOCAL_REVISION);
    write_frame(&mut tx, &NodeFrame::Check).await.unwrap();
    let answer: NodeFrame = soon(read_frame(&mut rx)).await.unwrap();
    let reason = "the readiness command ended with status 4";
    assert_eq!(answer, NodeFrame::not_ready(reason.into(), false));
    let start = NodeFrame::Start {
        id: op_id(id),
        request,
        ignore_readiness,
    };
    write_frame(&mut tx, &start).await.unwrap();
    (conn, tx, rx)
}

/// One request of each kind that a Node refuses while it is not ready, and whether it asks to
/// ignore that.
fn refused_requests() -> Vec<(NodeRequest, bool)> {
    let document = || Payload::from_bytes(br#"{"version":1}"#).unwrap();
    let (path, name) = ("x".to_owned(), "x".to_owned());
    vec![
        (run("exit 0"), false),
        (
            NodeRequest::Configure {
                document: document(),
            },
            true,
        ),
        (
            NodeRequest::Apply {
                document: document(),
                script: None,
                memory: None,
                credentials: None,
            },
            true,
        ),
        (
            NodeRequest::Terminal {
                argv: argv(&["x"]),
                credentials: None,
            },
            true,
        ),
        (
            NodeRequest::Fetch {
                path: path.clone(),
                resume: None,
                zstd: false,
            },
            true,
        ),
        (
            NodeRequest::Store {
                path,
                name,
                mode: 0o600,
                force: true,
                zstd: false,
            },
            true,
        ),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_is_not_ready_only_runs_what_ignores_that() {
    let probe = NodeReadinessProbe::Command {
        argv: argv(&["/bin/sh", "-c", "exit 4"]),
    };
    let lab = Lab::start(probe).await;
    for (id, (request, ignored)) in refused_requests().into_iter().enumerate() {
        let what = format!("{request:?}");
        let (conn, _tx, mut rx) = start_refused(&lab, request, ignored, id as u64).await;
        let answer = soon(read_frame::<_, NodeFrame>(&mut rx)).await;
        assert!(answer.is_err(), "{what}: {answer:?}");
        soon(conn.closed()).await;
    }

    // Twice in one session, with a new question each time, and not under a used ID.
    let (conn, mut tx, mut rx) = start_refused(&lab, run("exit 3"), true, 100).await;
    let _input = open_role_uni(&conn, StreamRole::Input).await;
    let ended: NodeFrame = soon(read_frame(&mut rx)).await.unwrap();
    assert_eq!(ended, NodeFrame::finished(3));
    write_frame(&mut tx, &NodeFrame::Check).await.unwrap();
    let again: NodeFrame = soon(read_frame(&mut rx)).await.unwrap();
    assert!(matches!(again, NodeFrame::Ready { ready: false, .. }));
    let replayed = NodeFrame::Start {
        id: op_id(100),
        request: run("exit 0"),
        ignore_readiness: true,
    };
    write_frame(&mut tx, &replayed).await.unwrap();
    assert!(soon(read_frame::<_, NodeFrame>(&mut rx)).await.is_err());
    soon(conn.closed()).await;
    lab.stop().await;
}
