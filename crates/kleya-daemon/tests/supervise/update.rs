//! Pushes to a real Node `kleyad` that runs under the supervisor, from a controller in the test.

use crate::host::Host;
use kleya_bootstrap_assets::RESTORE_HOOKS_INSTALL;
use kleya_core::{
    remote::Enrollment, AlpnName, Blake3Digest, CapabilityName, IpcVersion, PluginName, Result,
};
use kleya_daemon::{core_session::DaemonCoreHandler, LOCAL_REVISION};
use kleya_ipc::{
    BusClient, BusClientKind, BusErrorCode, BusHello, BusRequest, BusResponse, CoreFrame,
    HostBinding, HostBindingState, NodeKind, RemoteCoreOptions, RestartMode,
};
use kleya_net::{
    identity::{random_32, save_host_binding, HostIdentity},
    router::{BusRouter, BusServer},
    storage::private_dir,
    transport::{bind_endpoint, close_endpoint},
};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const RETURN_LIMIT: Duration = Duration::from_secs(40);

type Answer = std::result::Result<CoreFrame, (BusErrorCode, String)>;

/// A paired Node under the supervisor, and the bus of its controller.
struct Pair {
    host: Host,
    binding: HostBinding,
    controller: PathBuf,
    endpoint: kleya_net::Endpoint,
    cancel: CancellationToken,
}

async fn on_the_bus(socket: &Path, request: &BusRequest) -> Result<BusResponse> {
    let hello = BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Cli,
        revision: LOCAL_REVISION.to_owned(),
    };
    BusClient::connect(socket, &hello)
        .await?
        .request(request)
        .await
}

/// One of the hooks that the bootstrap installs, for the `kleyad` of `host`.
fn installed_hook(host: &Host, mark: &str) -> String {
    let script = RESTORE_HOOKS_INSTALL.split(mark).nth(1).unwrap();
    let body = script.split_once('\n').unwrap().1;
    let kleyad = host.path("bin/kleyad");
    let body = body.replace("/opt/kleya/bin/kleyad", kleyad.to_str().unwrap());
    let path = host.hook(mark, "");
    fs::write(&path, body).unwrap();
    path
}

impl Pair {
    async fn new() -> Self {
        let mut host = Host::new();
        for dir in ["bin", "node", "ctrl"] {
            private_dir(&host.path(dir)).unwrap();
        }
        fs::copy(env!("CARGO_BIN_EXE_kleyad"), host.path("bin/kleyad")).unwrap();
        host.hook("bin/kleya-noded", "echo old >>noded; exec sleep 60");
        let hooks = ["RESTORE", "UNCONFIRMED"].map(|mark| installed_hook(&host, mark));
        let path = |name: &str| host.path(name).display().to_string();
        let kleyad = json!([
            path("bin/kleyad"),
            "serve",
            "--loopback-only",
            "--state-dir",
            path("node"),
            "--run-dir",
            path("run"),
            "--bin-dir",
            path("bin"),
            format!("--supervisor={}", path("socket/supervise.sock")),
        ]);
        let noded = json!([path("bin/kleya-noded")]);
        let unit = host.unit("kleyad", "", 10);
        unit["argv"] = kleyad;
        unit["pre_start"] = json!(hooks[0]);
        unit["post_stop"] = json!(hooks[1]);
        host.unit("kleya-noded", "", 1)["argv"] = noded;

        let node = HostIdentity::load_or_create(&host.path("node"), true).unwrap();
        let own = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let binding = HostBinding {
            node_kind: NodeKind::Container,
            provider: PluginName::new("manual").unwrap(),
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&random_32().unwrap()),
            delivery_key: None,
            controller: own.endpoint_id(),
            node_endpoint: Some(node.endpoint_id()),
            node_pqc: Some(node.pqc_digest()),
            pairing_key: Some(Blake3Digest::from_bytes(&random_32().unwrap())),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
            revoke_acknowledged: false,
        };
        save_host_binding(&binding, &host.path("node/binding.json")).unwrap();

        let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
        let endpoint = bind_endpoint(own.transport.clone(), alpns, true)
            .await
            .unwrap();
        let router = BusRouter::new(endpoint.clone(), own, LOCAL_REVISION.into());
        let handler = Arc::new(DaemonCoreHandler::new(host.path("ctrl")));
        let server = BusServer::bind(&host.path("ctrl-run"), Arc::new(router), Some(handler));
        let server = server.unwrap();
        let controller = server.control_socket_path();
        let cancel = CancellationToken::new();
        tokio::spawn(server.run(cancel.clone()));
        host.start();
        Self {
            host,
            binding,
            controller,
            endpoint,
            cancel,
        }
    }

    /// Where the Node can be reached. It has another port after each start of `kleyad`.
    async fn node_addrs(&self) -> Option<Vec<String>> {
        let socket = self.host.path("run/kleyad.sock");
        match on_the_bus(&socket, &BusRequest::HostInfo).await {
            Ok(BusResponse::HostInfo { direct_addrs, .. }) => Some(direct_addrs),
            _ => None,
        }
    }

    async fn ask(&self, frame: CoreFrame, pushes: Option<PathBuf>) -> Answer {
        let direct_addrs = self.node_addrs().await;
        let request = BusRequest::RemoteCoreRequest {
            binding: Box::new(self.binding.clone()),
            frame,
            options: Box::new(RemoteCoreOptions {
                direct_addrs: direct_addrs.unwrap_or_default(),
                install_binary_path: pushes.map(|path| path.display().to_string()),
                ..RemoteCoreOptions::default()
            }),
        };
        match on_the_bus(&self.controller, &request).await.unwrap() {
            BusResponse::RemoteCoreReply { frame, .. } => Ok(frame),
            BusResponse::Error { code, reason } => Err((code, reason)),
            other => unreachable!("unexpected answer {other:?}"),
        }
    }

    /// Wait until the Node answers its controller, which confirms a pushed `kleyad`.
    async fn answers(&self) {
        let asking = async {
            while self.node_addrs().await.is_none()
                || self.ask(CoreFrame::Park, None).await != Ok(CoreFrame::Parked)
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let answered = tokio::time::timeout(RETURN_LIMIT, asking).await;
        assert!(answered.is_ok(), "{}", self.host.read("container.log"));
    }

    /// Push a `kleyad`, and wait until the next one has an address. The old one goes on for a
    /// moment, and whoever calls it as it ends waits for the 30 seconds of a request.
    async fn push_kleyad(&self, body: &[u8]) {
        let old = self.node_addrs().await.unwrap();
        assert_eq!(self.install_kleyad(body).await, Ok(CoreFrame::Ok));
        let returned = async {
            while self.node_addrs().await.is_none_or(|new| new == old) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        let returned = tokio::time::timeout(RETURN_LIMIT, returned).await;
        assert!(returned.is_ok(), "{}", self.host.read("container.log"));
    }

    async fn install_kleyad(&self, body: &[u8]) -> Answer {
        let path = self.host.path("pushed");
        fs::write(&path, body).unwrap();
        let frame = CoreFrame::InstallCore {
            size: body.len() as u64,
            blake3: Blake3Digest::from_bytes(blake3::hash(body).as_bytes()),
            revision: LOCAL_REVISION.into(),
        };
        self.ask(frame, Some(path)).await
    }

    fn starts_of_kleyad(&self) -> usize {
        self.host
            .read("container.log")
            .matches("kleyad has started as")
            .count()
    }

    async fn end(mut self) {
        let (in_order, took) = self.host.stop(rustix::process::Signal::TERM);
        assert!(in_order && took < Duration::from_secs(10), "{took:?}");
        self.cancel.cancel();
        close_endpoint(&self.endpoint).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pushed_kleyad_replaces_itself_and_the_supervisor_does_not_notice() {
    let pair = Pair::new().await;
    pair.answers().await;
    // The same program with another content.
    let mut pushed = fs::read(env!("CARGO_BIN_EXE_kleyad")).unwrap();
    pushed.push(0);
    pair.push_kleyad(&pushed).await;
    pair.answers().await;
    let size = |name: &str| fs::metadata(pair.host.path(name)).unwrap().len();
    assert_eq!(size("bin/kleyad"), pushed.len() as u64);
    assert_eq!(size("bin/kleyad.previous"), pushed.len() as u64 - 1);
    assert!(!pair.host.path("bin/kleyad.pending").exists());
    assert_eq!(pair.starts_of_kleyad(), 1);
    assert!(!pair.host.read("container.log").contains("failed"));
    pair.end().await;
}

/// Push a `kleyad` that ends with `status`, and wait until the previous one runs again.
async fn push_one_that_ends(status: u8) {
    let pair = Pair::new().await;
    pair.answers().await;
    let pushed = format!(
        "#!/bin/sh\n[ \"$1\" != revision ] || {{ echo {LOCAL_REVISION}; exit; }}\nexit {status}\n"
    );
    pair.push_kleyad(pushed.as_bytes()).await;
    pair.answers().await;
    let original = fs::metadata(env!("CARGO_BIN_EXE_kleyad")).unwrap().len();
    let restored = fs::metadata(pair.host.path("bin/kleyad")).unwrap().len();
    assert_eq!(restored, original);
    for gone in ["bin/kleyad.pending", "bin/kleyad.previous"] {
        assert!(!pair.host.path(gone).exists(), "{gone}");
    }
    let log = pair.host.read("log/kleyad.log");
    for part in [
        "the pushed daemon stopped before a controller confirmed it",
        "restored the previous daemon",
    ] {
        assert!(log.contains(part), "{log}");
    }
    pair.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pushed_kleyad_that_fails_is_rolled_back() {
    push_one_that_ends(7).await;
}

/// Status 0 is no failure to systemd or to the supervisor. The hook makes it one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pushed_kleyad_that_ends_in_order_is_rolled_back_too() {
    push_one_that_ends(0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pushed_capability_that_does_not_register_is_rolled_back() {
    let pair = Pair::new().await;
    pair.answers().await;
    let path = pair.host.path("pushed");
    let dir = pair.host.dir.path().display();
    let body = format!("#!/bin/sh\necho new >>{dir}/noded\nexit 1\n");
    fs::write(&path, &body).unwrap();
    let frame = CoreFrame::InstallCapability {
        capability: CapabilityName::new("nodes").unwrap(),
        size: body.len() as u64,
        blake3: Blake3Digest::from_bytes(blake3::hash(body.as_bytes()).as_bytes()),
        revision: LOCAL_REVISION.into(),
        restart_mode: RestartMode::RestartUnit,
    };
    let refused = match pair.ask(frame, Some(path)).await {
        Ok(CoreFrame::Error { reason, .. }) | Err((_, reason)) => reason,
        other => unreachable!("unexpected answer {other:?}"),
    };
    assert!(
        refused.contains("failed to register within 15s"),
        "{refused}"
    );
    assert!(refused.ends_with("rolled back"), "{refused}");
    let starts = pair.host.read("noded");
    assert!(
        starts.starts_with("old\nnew\nnew\n") && starts.ends_with("new\nold\n"),
        "{starts}"
    );
    assert_eq!(pair.host.ask("state", "kleya-noded", None), "running");
    pair.end().await;
}
