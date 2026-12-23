//! The same with two real `kleyad`s: the one on this host, and the one on the Node.

use super::{command_for, document, QUESTION};
use crate::{
    bench::{finish, Bench, Machine, Member},
    on_terminal::OnTerminal,
};
use kleya_cli::{envelope::SpaceRevocationOutcome as Outcome, node::manual_enroll_nonce};
use kleya_core::{remote::Enrollment, AlpnName, PluginName};
use kleya_daemon::core_session::DaemonCoreHandler;
use kleya_ipc::{HostBinding, HostBindingState, NodeKind};
use kleya_net::{
    identity::{save_host_binding, HostIdentity},
    router::{BusRouter, BusServer},
    storage::private_dir,
    transport::{bind_endpoint, close_endpoint},
};
use space_core::model::IrohEndpointId;
use std::{path::Path, sync::Arc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const HANDLE: &str = "studio";

/// A running `kleyad`.
struct Kleyad {
    id: Arc<HostIdentity>,
    endpoint: kleya_net::Endpoint,
    cancel: CancellationToken,
    serving: JoinHandle<()>,
}

impl Kleyad {
    /// `prepare` gets the state directory and identity before the daemon reads them.
    async fn start(run: &Path, state: &Path, prepare: impl FnOnce(&HostIdentity)) -> Self {
        private_dir(state).unwrap();
        let id = Arc::new(HostIdentity::load_or_create(state, true).unwrap());
        prepare(&id);
        let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
        let endpoint = bind_endpoint(id.transport.clone(), alpns, true).await;
        let endpoint = endpoint.unwrap();
        let revision = kleya_daemon::LOCAL_REVISION.to_owned();
        let bus = BusRouter::new(endpoint.clone(), Arc::clone(&id), revision);
        let handler = Arc::new(DaemonCoreHandler::new(state.to_path_buf()));
        let server = BusServer::bind(run, Arc::new(bus), Some(handler)).unwrap();
        let cancel = CancellationToken::new();
        let stopped = cancel.clone();
        let serving = tokio::spawn(async move {
            let _ = server.run(stopped).await;
        });
        Self {
            id,
            endpoint,
            cancel,
            serving,
        }
    }

    fn address(&self) -> String {
        let sockets = self.endpoint.bound_sockets().into_iter();
        let ports = sockets.filter(std::net::SocketAddr::is_ipv4);
        let ports: Vec<String> = ports.map(|s| format!("127.0.0.1:{}", s.port())).collect();
        ports.join(",")
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.serving.await.unwrap();
        close_endpoint(&self.endpoint).await;
    }
}

/// This host and a Node that it has enrolled.
struct Pair {
    host: Kleyad,
    node: Kleyad,
    address: String,
}

impl Pair {
    async fn enroll(machine: &Machine) -> Self {
        let state = machine.path("host-state");
        let host = Kleyad::start(&machine.path("run"), &state, |_| {}).await;
        let state = machine.path("node-state");
        let controller = host.id.endpoint_id();
        let expected = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual").unwrap(),
            scope: "manual".into(),
            host_id: HANDLE.into(),
            nonce: manual_enroll_nonce(&controller, HANDLE),
            delivery_key: None,
            controller,
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Pending,
            revoke_acknowledged: false,
        };
        let save = |_: &HostIdentity| {
            save_host_binding(&expected, &state.join("binding.json")).unwrap();
        };
        let node = Kleyad::start(&machine.path("node-run"), &state, save).await;
        let address = node.address();
        let pair = Self {
            host,
            node,
            address,
        };
        let fingerprint = pair.node.id.fingerprint().to_string();
        let endpoint = pair.node.id.endpoint_id().to_string();
        let args = ["node", "enroll", HANDLE, "--fingerprint", &fingerprint];
        let args = [&args[..], &["--endpoint", &endpoint]].concat();
        let enrolled = pair.kleya(machine, &args).spawn().unwrap();
        finish(enrolled).await.exits(0);
        pair
    }

    fn kleya(&self, machine: &Machine, args: &[&str]) -> tokio::process::Command {
        let mut command = machine.kleya(args);
        command
            .env("KLEYA_PEER_DIRECT_ADDRS", &self.address)
            .env("KLEYA_ALLOW_REVISION_MISMATCH", "1");
        command
    }

    fn endpoint(&self) -> IrohEndpointId {
        IrohEndpointId::from_hex(self.node.id.endpoint_id().as_str()).unwrap()
    }
}

struct Lab {
    pair: Pair,
    /// Spaces in which the Node and another host are members.
    spaces: [Bench; 2],
    node: [Member; 2],
    others: [Member; 2],
}

impl Lab {
    async fn new() -> Self {
        let alpha = Bench::new().await;
        let beta = alpha.sibling("beta").await;
        let pair = Pair::enroll(&alpha.machine).await;
        let endpoint = pair.endpoint();
        let node = [
            alpha.member_at(endpoint).await,
            beta.member_at(endpoint).await,
        ];
        alpha.lease(&node[0], "agent-1", 1).await;
        let others = [alpha.member().await, beta.member().await];
        Self {
            pair,
            spaces: [alpha, beta],
            node,
            others,
        }
    }

    async fn assert_ended(&self, ended: bool) {
        for (index, space) in self.spaces.iter().enumerate() {
            assert_eq!(space.is_ended(&self.node[index]).await, ended);
            assert!(!space.is_ended(&self.others[index]).await);
        }
        let lease = self.spaces[0].stored_lease("agent-1").await.unwrap();
        assert_eq!(lease.holder.is_none(), ended);
    }

    fn state(&self) -> (HostBindingState, bool) {
        let store = self.spaces[0].machine.bindings();
        let binding = store.resolve(HANDLE).unwrap().unwrap();
        (binding.state, binding.revoke_acknowledged)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_there_is_told_and_then_loses_its_spaces() {
    for agreed in [true, false] {
        let lab = Lab::new().await;
        let machine = &lab.spaces[0].machine;
        let command = lab.pair.kleya(machine, &["node", "revoke", HANDLE]);
        let mut run = OnTerminal::start(command.into_std(), "");
        run.wait_for(QUESTION).await;
        // The Node's own revocation is complete while the question waits.
        assert_eq!(lab.state(), (HostBindingState::Revoked, true));
        lab.assert_ended(false).await;
        run.enter(if agreed { "y\n" } else { "n\n" });
        let (code, stdout, screen) = run.end().await;
        assert_eq!(code, 0, "{screen}");
        let lines = "revoked node 'studio' (closed 1 sessions)\nnode acknowledged the revocation\n";
        assert!(stdout.starts_with(lines), "{stdout}");
        assert!(screen.contains(&lab.pair.endpoint().to_hex()), "{screen}");
        assert_eq!(stdout.contains("released workspace 'agent-1'\n"), agreed);
        lab.assert_ended(agreed).await;
        lab.pair.node.stop().await;
        lab.pair.host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_gone_loses_its_spaces_and_the_exit_code_stays_76() {
    let lab = Lab::new().await;
    let machine = &lab.spaces[0].machine;
    let args = ["node", "revoke", HANDLE, "--spaces", "--json"];
    // Its `kleyad` accepts no connection any more, and has dropped those that were open.
    lab.pair.node.cancel.cancel();
    close_endpoint(&lab.pair.node.endpoint).await;
    let command = lab.pair.kleya(machine, &args).spawn();
    let out = finish(command.unwrap()).await.exits(76);
    let (data, spaces) = document(&out);
    assert!(!data.node_acknowledged && data.reason.is_some());
    assert_eq!(
        spaces,
        ["alpha", "beta"].map(|space| (space.to_owned(), Outcome::Revoked))
    );
    assert!(!out.stderr.contains(&command_for("alpha")));
    assert_eq!(lab.state(), (HostBindingState::Revoked, false));
    lab.assert_ended(true).await;
    lab.pair.host.stop().await;
}
