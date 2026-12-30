//! The same with real `kleyad`s on loopback.

use super::*;
use kleya_daemon::core_session::DaemonCoreHandler;
use kleya_ipc::{BusClient, BusClientKind};
use kleya_net::{
    identity::{random_32, save_host_binding, HostIdentity},
    router::{BusRouter, BusServer},
    storage::private_dir,
    transport::{bind_endpoint, close_endpoint},
    Endpoint,
};
use node_core::NodeControlRequest;
use space_core::model::SpaceIpcRequest;
use std::{net::SocketAddr, path::Path};
use tokio_util::sync::CancellationToken;

/// A running `kleyad`.
struct Daemon {
    router: Arc<BusRouter>,
    endpoint: Endpoint,
    socket: PathBuf,
    cancel: CancellationToken,
    serving: JoinHandle<()>,
}

impl Daemon {
    async fn start(id: &Arc<HostIdentity>, run: &Path, state: &Path, revision: &str) -> Self {
        let endpoint = endpoint_of(id).await;
        let bus = BusRouter::new(endpoint.clone(), Arc::clone(id), revision.to_owned());
        let router = Arc::new(bus);
        let mut handler = DaemonCoreHandler::new(state.to_path_buf());
        revision.clone_into(&mut handler.revision);
        handler.allow_revision_mismatch = false;
        let server = BusServer::bind(run, Arc::clone(&router), Some(Arc::new(handler))).unwrap();
        let socket = server.control_socket_path();
        let cancel = CancellationToken::new();
        let stopped = cancel.clone();
        let serving = tokio::spawn(async move {
            let _ = server.run(stopped).await;
        });
        Self {
            router,
            endpoint,
            socket,
            cancel,
            serving,
        }
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.serving.await.unwrap();
        close_endpoint(&self.endpoint).await;
    }
}

async fn endpoint_of(id: &HostIdentity) -> Endpoint {
    let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
    bind_endpoint(id.transport.clone(), alpns, true)
        .await
        .unwrap()
}

fn addresses(endpoint: &Endpoint) -> Vec<String> {
    let sockets = endpoint.bound_sockets().into_iter();
    let ipv4 = sockets.filter(SocketAddr::is_ipv4);
    ipv4.map(|it| format!("127.0.0.1:{}", it.port())).collect()
}

/// This host with its `kleyad`.
struct Lab {
    user: User,
    id: Arc<HostIdentity>,
    host: Daemon,
}

impl Lab {
    async fn new() -> Self {
        let user = User::new();
        private_dir(&user.path("host")).unwrap();
        let id = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let (run, state) = (user.path("run"), user.path("host"));
        let host = Daemon::start(&id, &run, &state, LOCAL_REVISION).await;
        Self { user, id, host }
    }

    /// Pair a Node that is at `addresses`, on this side.
    fn pair(&self, name: &str, node: &HostIdentity, addresses: Vec<String>) -> HostBinding {
        let binding = HostBinding {
            nonce: Blake3Digest::from_bytes(&random_32().unwrap()),
            controller: self.id.endpoint_id(),
            node_endpoint: Some(node.endpoint_id()),
            node_pqc: Some(node.pqc_digest()),
            pairing_key: Some(Blake3Digest::from_bytes(&random_32().unwrap())),
            ..binding(name, 0)
        };
        self.user.save(&binding, None);
        let router = &self.host.router;
        router.set_peer_addr_hints(node.iroh_id(), None, addresses);
        binding
    }

    /// A Node of `revision` that runs programs and has the Space `work`.
    async fn node(&self, name: &str, revision: &str, left: u64) -> Node {
        let id = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let dir = self.user.path(name);
        private_dir(&dir).unwrap();
        let daemon = Daemon::start(&id, &dir.join("run"), &dir, revision).await;
        let binding = self.pair(name, &id, addresses(&daemon.endpoint));
        save_host_binding(&binding, &dir.join("binding.json")).unwrap();
        let socket = dir.join("work.sock");
        let space = serve_space(&socket, left);
        let noded_socket = dir.join("noded.sock");
        let noded = serve_noded(&noded_socket);
        let mut clients = Vec::new();
        for (mut descriptor, socket) in [
            (capability("nodes", "default"), &noded_socket),
            (capability("spaces", "work"), &socket),
        ] {
            descriptor.control_socket = socket.display().to_string();
            let hello = BusHello {
                ipc_version: IpcVersion::V1,
                client_kind: BusClientKind::Capability,
                revision: LOCAL_REVISION.to_owned(),
            };
            let mut client = BusClient::connect(&daemon.socket, &hello).await.unwrap();
            let request = BusRequest::RegisterCapability { descriptor };
            assert_eq!(client.request(&request).await.unwrap(), BusResponse::Ok);
            clients.push(client);
        }
        Node {
            daemon,
            _clients: clients,
            _daemons: [noded, space],
        }
    }
}

/// A Node with the connections of its capabilities, which they keep for as long as they run.
struct Node {
    daemon: Daemon,
    _clients: Vec<BusClient>,
    _daemons: [Kleyad; 2],
}

/// A `kleya-noded` that answers once and then never again.
fn serve_noded(socket: &Path) -> Kleyad {
    let listener = PrivateUnixListener::bind(socket.to_path_buf()).unwrap();
    Kleyad(tokio::spawn(async move {
        let mut stream = listener.accept().await;
        let request: NodeControlRequest = read_frame(&mut stream).await.unwrap();
        assert_eq!(request, NodeControlRequest::Health {});
        let answer = health_reply(&healthy());
        write_frame(&mut stream, &answer).await.unwrap();
        let mut silent = Vec::new();
        loop {
            silent.push(listener.accept().await);
        }
    }))
}

fn serve_space(socket: &Path, left: u64) -> Kleyad {
    let listener = PrivateUnixListener::bind(socket.to_path_buf()).unwrap();
    Kleyad(tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
            assert!(matches!(request, SpaceIpcRequest::Status { .. }));
            let answer = space_status("work", left);
            write_frame(&mut stream, &answer).await.unwrap();
        }
    }))
}

/// One Node does not run, one accepts connections and says nothing, and one answers. It has a
/// Space whose access ends in `left` seconds.
async fn beside_a_gone_and_a_silent_node(left: u64, code: i32, state: &str) {
    let lab = Lab::new().await;
    let node = lab.node("dev", LOCAL_REVISION, left).await;
    // Nobody reads from this socket, so that the port cannot belong to anybody else.
    let closed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let gone = HostIdentity::generate_ephemeral().unwrap();
    lab.pair(
        "gone",
        &gone,
        vec![closed.local_addr().unwrap().to_string()],
    );
    let silent = HostIdentity::generate_ephemeral().unwrap();
    let listening = endpoint_of(&silent).await;
    lab.pair("silent", &silent, addresses(&listening));
    let accepting = {
        let listening = listening.clone();
        tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Some(incoming) = listening.accept().await {
                connections.extend(incoming.await.ok());
            }
        })
    };

    let begun = std::time::Instant::now();
    let out = lab.user.status(&["dev", "gone", "silent", "--json"]).await;
    assert_eq!(out.code, code, "{out:?}");
    assert!(
        begun.elapsed() < Duration::from_secs(29),
        "{:?}",
        begun.elapsed()
    );
    let items = out.items();
    assert_eq!(items[0]["state"], state, "{out:?}");
    let space = &items[0]["spaces"][0];
    assert_eq!(
        (&space["space"], &space["running"]),
        (&"work".into(), &true.into())
    );
    assert!(space["expires_at"].as_u64().unwrap() > now());
    for item in &items[1..] {
        assert_eq!(item["state"], "unknown");
        let why = item["unknown"][0].as_str().unwrap();
        assert!(why.starts_with("did not answer within 1"), "{why}");
    }
    accepting.abort();
    close_endpoint(&listening).await;
    node.daemon.stop().await;
    lab.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nodes_that_are_gone_or_silent_do_not_hide_one_that_is_well() {
    beside_a_gone_and_a_silent_node(9 * HOUR, 74, "ok").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nodes_that_are_gone_or_silent_do_not_hide_a_problem() {
    beside_a_gone_and_a_silent_node(HOUR, 1, "problem").await;
}

/// `kleyad` goes on with a request to a `kleya-noded` that hangs, and asks the Node nothing else
/// meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_noded_that_does_not_answer_hides_no_space() {
    let lab = Lab::new().await;
    let node = lab.node("dev", LOCAL_REVISION, 9 * HOUR).await;
    let out = lab.user.status(&["dev", "--json"]).await;
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.items()[0]["health"]["sessions"], 0);

    let out = lab.user.status(&["dev", "--json"]).await;
    assert_eq!(out.code, 74, "{out:?}");
    let dev = &out.items()[0];
    let unknown = dev["unknown"].as_array().unwrap();
    assert_eq!(unknown.len(), 1, "{unknown:?}");
    let why = unknown[0].as_str().unwrap();
    assert!(
        why.ends_with("the Node did not answer within 15 s"),
        "{why}"
    );
    assert!(dev.get("health").is_none());
    assert_eq!(dev["spaces"][0]["space"], "work");
    assert_eq!(dev["spaces"][0]["running"], true);
    node.daemon.stop().await;
    lab.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_of_another_build_answers_that_much() {
    let lab = Lab::new().await;
    let node = lab.node("dev", "0123456789ab", HOUR).await;
    let out = lab.user.status(&["dev", "--json"]).await;
    assert_eq!(out.code, 1, "{out:?}");
    let dev = &out.items()[0];
    assert_eq!(kinds(dev), ["revision"]);
    assert_eq!(dev["kleyad_revision"], "0123456789ab");
    assert_eq!(dev["spaces"], serde_json::json!([]));
    node.daemon.stop().await;
    lab.host.stop().await;
}
