//! What a controller learns from a Node that does not serve it.

use super::{
    bind_endpoint, bind_peer, close_endpoint, dial_alpn, fs, hold_role, recv_rev, run_node_daemon,
    send_rev, wait_for_nodes_registered, AlpnName, Arc, AsyncWriteExt as _, BusRouter, BusServer,
    CancellationToken, CoreRegistration, Duration, HostIdentity, NodeDaemonOptions,
    NodeReadinessProbe, PeerRole, LOCAL_REVISION,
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
