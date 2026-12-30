//! `kleya node harness --space` with the daemons of a Node: a program runs in a workspace that the
//! kernel has mounted there. Both `kleyad` run in this process and reach each other on loopback.

use super::{nfs_client::kernel::can_mount, nfs_client::kernel::MountGuard, Bench, Machine, Out};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_cli::node::manual_enroll_nonce;
use kleya_core::{remote::Enrollment, AlpnName, CapabilityName, PluginName};
use kleya_daemon::{
    core_session::DaemonCoreHandler,
    supervision::{CapabilitySupervisor, UnitController},
};
use kleya_ipc::{EnrollOpenRequest, HostBinding, HostBindingState, NodeKind};
use kleya_net::{
    bind_endpoint, close_endpoint, enroll_helper::EnrollOpener, identity::save_host_binding,
    storage::private_dir, BusRouter, BusServer, HostIdentity,
};
use node_core::NodeReadinessProbe;
use node_daemon::bus::{run_node_daemon, NodeDaemonOptions};
use space_core::{
    crypto::seal_credentials,
    limits::IPC_VERSION_V1,
    model::{KeyId, SpaceIpcRequest, SpaceIpcResponse},
    ports::{Clock as _, ObjectStore, SystemClock},
};
use space_daemon::{
    bus::KleyadSockets,
    ipc::ipc_request,
    limits::LAST_WRITE_BACK_TIMEOUT,
    os_mount::SystemMounts,
    run::{start, RunningDaemon},
    service::DaemonOptions,
};
use std::{
    fs,
    io::Read as _,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;
// Only for the tests with a stored secret.
#[cfg(not(target_os = "macos"))]
use {
    kleya_cli::bus::{KleyadBus, RuntimePaths},
    kleya_ipc::{CoreFrame, RemoteCoreOptions},
    std::os::unix::fs::PermissionsExt as _,
};

// On macOS it would change the real Keychain of whoever runs the tests.
#[cfg(not(target_os = "macos"))]
mod stored;

#[cfg(not(target_os = "macos"))]
mod approved;
#[cfg(not(target_os = "macos"))]
mod programs;
#[cfg(not(target_os = "macos"))]
mod replaced;
#[cfg(not(target_os = "macos"))]
mod servers;

/// The daemons run already, so `kleyad` has no unit to change.
struct NoUnits;

#[async_trait::async_trait]
impl UnitController for NoUnits {
    async fn restart(&self, _: &CapabilityName, _: &str) -> kleya_core::Result<()> {
        Err(std::io::Error::other("no unit may be restarted").into())
    }
    /// A daemon is not registered for a moment when its route key changes. `kleyad` waits for one
    /// that runs, and would restart any other.
    async fn is_running(&self, _: &CapabilityName, _: &str) -> kleya_core::Result<bool> {
        Ok(true)
    }
    async fn enable(&self, _: &CapabilityName, _: &str) -> kleya_core::Result<()> {
        Err(std::io::Error::other("no unit may be enabled").into())
    }
    async fn disable(&self, _: &CapabilityName, _: &str) -> kleya_core::Result<()> {
        Err(std::io::Error::other("no unit may be disabled").into())
    }
}

/// One `kleyad` that serves its bus until `cancel`.
pub struct Kleyad {
    identity: Arc<HostIdentity>,
    pub router: Arc<BusRouter>,
}

impl Kleyad {
    pub async fn new(state: &Path) -> Self {
        private_dir(state).unwrap();
        let identity = Arc::new(HostIdentity::load_or_create(state, true).unwrap());
        let alpn = AlpnName::core_v1().as_bytes().to_vec();
        let endpoint = bind_endpoint(identity.transport.clone(), vec![alpn], true).await;
        let revision = kleya_daemon::LOCAL_REVISION.to_owned();
        let router = BusRouter::new(endpoint.unwrap(), Arc::clone(&identity), revision);
        Self {
            identity,
            router: Arc::new(router),
        }
    }

    pub fn serve(&self, run: &Path, handler: DaemonCoreHandler, cancel: &CancellationToken) {
        let router = Arc::clone(&self.router);
        let server = BusServer::bind(run, router, Some(Arc::new(handler))).unwrap();
        tokio::spawn(server.run(cancel.clone()));
    }

    pub fn addresses(&self) -> String {
        let sockets = self.router.endpoint().bound_sockets();
        let local = sockets.into_iter().filter(SocketAddr::is_ipv4);
        let local = local.map(|socket| format!("127.0.0.1:{}", socket.port()));
        local.collect::<Vec<_>>().join(",")
    }
}

/// The Node `studio`, on which the Space `alpha` is not attached yet.
pub struct Node {
    pub tmp: tempfile::TempDir,
    kleyad: Kleyad,
    controller: Kleyad,
    space: RunningDaemon,
    cancel: CancellationToken,
}

impl Node {
    async fn start(bench: &Bench) -> Self {
        Self::start_with(bench, |_| {}).await
    }

    /// The same with other options for the daemon of the Space.
    pub async fn start_with(bench: &Bench, change: impl FnOnce(&mut DaemonOptions)) -> Self {
        Self::start_expecting(bench, Enrollment::Fingerprint, change).await
    }

    /// A Node that expects its controller to enroll it in this way.
    async fn start_expecting(
        bench: &Bench,
        enrollment: Enrollment,
        change: impl FnOnce(&mut DaemonOptions),
    ) -> Self {
        // The path of a socket has to be short.
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let path = |name: &str| tmp.path().join(name);
        let cancel = CancellationToken::new();
        let controller = Kleyad::new(&path("controller")).await;
        private_dir(&path("plugins")).unwrap();
        let mut handler = DaemonCoreHandler::new(path("controller"));
        handler.bin_dir = Some(path("plugins"));
        controller.serve(&bench.machine.path("run"), handler, &cancel);

        let kleyad = Kleyad::new(&path("state")).await;
        let expected = pending(&controller, enrollment);
        save_host_binding(&expected, &path("state/binding.json")).unwrap();
        let mut handler = DaemonCoreHandler::new(path("state"));
        handler.opener = Some(Arc::new(Unsealed));
        private_dir(&path("bin")).unwrap();
        let supervisor = CapabilitySupervisor::new(path("bin"), Arc::new(NoUnits));
        handler.supervisor = Some(Arc::new(supervisor));
        kleyad.serve(&path("run"), handler, &cancel);

        // `kleya` as the programs of a Node find it.
        let programs = path("home/.local/bin");
        fs::create_dir_all(&programs).unwrap();
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_kleya"), programs.join("kleya")).unwrap();
        let programs = NodeDaemonOptions {
            readiness: NodeReadinessProbe::Immediate,
            state_dir: path("noded"),
            home_dir: path("home"),
            kleyad_socket: None,
            run_dir: Some(path("run")),
            system_node: false,
            helper: None,
            task_starter: node_daemon::tasks::launch::TaskStarter::Process("/nonexistent".into()),
        };
        tokio::spawn(run_node_daemon(programs, cancel.clone()));
        let mut options = space_options(bench, tmp.path());
        change(&mut options);
        let space = start(options, CancellationToken::new());
        let node = Self {
            kleyad,
            controller,
            space: space.unwrap(),
            cancel,
            tmp,
        };
        node.wait_for_daemons().await;
        node
    }

    async fn wait_for_daemons(&self) {
        for _ in 0..400 {
            if self.kleyad.router.registered_capability_count() == 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the daemons of the Node did not register");
    }

    fn mountpoint(&self) -> PathBuf {
        let home = self.tmp.path().join("home").canonicalize().unwrap();
        home.join("space/alpha")
    }

    /// `kleya <args>` on the machine of the owner.
    pub fn command(&self, machine: &Machine, args: &[&str]) -> tokio::process::Command {
        let mut command = machine.kleya(args);
        command
            .env("KLEYA_PEER_DIRECT_ADDRS", self.kleyad.addresses())
            .env("KLEYA_ALLOW_REVISION_MISMATCH", "1");
        command
    }

    pub async fn kleya(&self, machine: &Machine, args: &[&str]) -> Out {
        super::bench::finish(self.command(machine, args).spawn().unwrap()).await
    }

    /// Run `kleya <args>` on a terminal. Returns its exit code and what the terminal showed.
    async fn on_terminal(&self, machine: &Machine, args: &[&str]) -> (Option<i32>, String) {
        let pty = nix::pty::openpty(None, None).unwrap();
        let mut command = self.command(machine, args);
        for set in [
            tokio::process::Command::stdin,
            tokio::process::Command::stdout,
            tokio::process::Command::stderr,
        ] {
            set(&mut command, Stdio::from(pty.slave.try_clone().unwrap()));
        }
        let mut child = command.spawn().unwrap();
        drop(command);
        let mut screen = fs::File::from(pty.master);
        let shown = tokio::task::spawn_blocking(move || {
            let (mut shown, mut chunk) = (Vec::new(), [0; 256]);
            // The end of a terminal is an error on Linux.
            while let Ok(count @ 1..) = screen.read(&mut chunk) {
                shown.extend_from_slice(&chunk[..count]);
            }
            String::from_utf8(shown).unwrap()
        });
        let ended = tokio::time::timeout(Duration::from_secs(60), child.wait()).await;
        drop(pty.slave);
        (ended.unwrap().unwrap().code(), shown.await.unwrap())
    }

    pub async fn enroll(&self, machine: &Machine) {
        let fingerprint = self.kleyad.identity.fingerprint().to_string();
        let endpoint = self.kleyad.identity.endpoint_id().to_string();
        let args = ["node", "enroll", "studio", "--fingerprint", &fingerprint];
        let args = [&args[..], &["--endpoint", &endpoint]].concat();
        self.kleya(machine, &args).await.exits(0);
    }

    /// Pair the Node by the secret of its launch, as `kleya launch` does when it has started.
    #[cfg(not(target_os = "macos"))]
    async fn launched(&self, machine: &Machine) {
        // Of the provider only the part that seals the secret. This one leaves it readable.
        let sealer = self.tmp.path().join("plugins/kleya-node-mock");
        let script = "#!/bin/sh\nsed 's/.*\"secret_b64\":\"\\([^\"]*\\)\".*/\
                      {\"kind\":\"sealed\",\"id\":1,\"envelope_b64\":\"\\1\"}/'\n";
        fs::write(&sealer, script).unwrap();
        fs::set_permissions(&sealer, fs::Permissions::from_mode(0o700)).unwrap();
        let run = machine.path("run");
        let paths = RuntimePaths {
            kleyad_sock: run.join("kleyad.sock"),
            streams_sock: run.join("kleyad-streams.sock"),
            runtime_dir: run,
        };
        let mut bus = KleyadBus::connect_existing(&paths).await.unwrap().unwrap();
        let options = RemoteCoreOptions {
            target_endpoint: Some(self.kleyad.identity.endpoint_id()),
            direct_addrs: self.kleyad.addresses().split(',').map(Into::into).collect(),
            ..RemoteCoreOptions::default()
        };
        let binding = pending(&self.controller, Enrollment::Secret);
        let asked = bus.remote_core_with_options(binding, CoreFrame::Park, options);
        let paired = asked.await.unwrap().0.unwrap();
        assert_eq!(paired.state, HostBindingState::Paired);
        assert_eq!(paired.enrollment, Enrollment::Secret);
        machine.bindings().save(&paired, None).unwrap();
    }

    /// Give the Space on the Node credentials, as `kleya space creds sync` does.
    async fn sync(&self, bench: &Bench, name: &str, value: &str) {
        let expires = bench.clock.now_unix() + 1_800;
        let packet = serde_json::json!({
            "generation": 1, "expires": expires, "values": { name: value },
        });
        let sealed = seal_credentials(
            &bench.keys(KeyId::FIRST),
            &bench.root.signer,
            bench.config.space_id,
            1,
            expires,
            &serde_json::to_vec(&packet).unwrap(),
        );
        let install = SpaceIpcRequest::InstallCreds {
            ipc_version: IPC_VERSION_V1,
            sealed: sealed.unwrap(),
            persist_s3: false,
        };
        let answer = ipc_request(self.space.control_socket(), &install).await;
        assert_eq!(answer.unwrap(), SpaceIpcResponse::Ok);
    }

    pub async fn end(self) {
        self.space.shutdown().await.unwrap();
        self.cancel.cancel();
        close_endpoint(self.kleyad.router.endpoint()).await;
        close_endpoint(self.controller.router.endpoint()).await;
    }
}

/// Opens what the sealer of [`Node::launched`] has not closed.
struct Unsealed;

#[async_trait::async_trait]
impl EnrollOpener for Unsealed {
    async fn open(&self, request: &EnrollOpenRequest) -> kleya_core::Result<Zeroizing<[u8; 32]>> {
        let secret = STANDARD.decode(&request.envelope_b64).unwrap();
        Ok(Zeroizing::new(secret.try_into().unwrap()))
    }
}

/// The binding of `studio` before its first contact with `controller`.
fn pending(controller: &Kleyad, enrollment: Enrollment) -> HostBinding {
    let controller = controller.identity.endpoint_id();
    let by_hand = enrollment == Enrollment::Fingerprint;
    let provider = if by_hand { "manual" } else { "mock" };
    HostBinding {
        node_kind: NodeKind::BareMetal,
        provider: PluginName::new(provider).unwrap(),
        scope: "manual".into(),
        host_id: "studio".into(),
        nonce: manual_enroll_nonce(&controller, "studio"),
        delivery_key: (!by_hand).then(|| "key".into()),
        controller,
        node_endpoint: None,
        node_pqc: None,
        pairing_key: None,
        enrollment,
        state: HostBindingState::Pending,
        revoke_acknowledged: false,
    }
}

pub fn space_options(bench: &Bench, node: &Path) -> DaemonOptions {
    DaemonOptions {
        space: bench.config.space_name.clone(),
        sockets: KleyadSockets::in_run_dir(&node.join("run")),
        run_dir: node.join("run"),
        state_dir: node.join("spaces"),
        home_dir: Some(node.join("home")),
        config_home: None,
        object_store_override: Some(Arc::clone(&bench.disk) as Arc<dyn ObjectStore>),
        cache_max_bytes_override: None,
        os_mounts: Arc::new(SystemMounts),
        clock: Arc::new(SystemClock),
        last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
        heartbeats_on_request: false,
        flushes_in_background: false,
        follows_contributions: false,
        cache_home: None,
    }
}

const HARNESS: [&str; 7] = [
    "node", "harness", "studio", "--space", "alpha", "--ws", "agent-1",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_harness_works_in_its_workspace_with_what_was_synced() {
    if !can_mount() {
        return;
    }
    let bench = Bench::new().await;
    let node = Node::start(&bench).await;
    let _guard = MountGuard::new(&node.mountpoint());
    let machine = &bench.machine;
    node.enroll(machine).await;
    let root = node.mountpoint().join("ws/agent-1").display().to_string();

    // Its standard input and exit code are those of the program.
    let script = "pwd -P; echo made > here; echo \"$KLEYA_SPACE_WS $GIT_AUTHOR_NAME\"; exit 3";
    let run = ["--", "/bin/sh", "-c", script];
    let out = node.kleya(machine, &[&HARNESS[..], &run].concat()).await;
    let out = out.exits(3);
    assert_eq!(out.stdout, format!("{root}\nagent-1 kleya-space-agent-1\n"));
    assert!(!out.stderr.contains("does not say"), "{out:?}");

    // The grant is kept, and the Space stays mounted.
    node.sync(&bench, "GH_TOKEN", "synced").await;
    let run = ["--", "/bin/sh", "-c", "cat here; echo \"$GH_TOKEN\""];
    let out = node.kleya(machine, &[&HARNESS[..], &run].concat()).await;
    let out = out.exits(0);
    assert_eq!(out.stdout, "made\nsynced\n");
    assert!(out.stderr.contains("keeps its grant"), "{out:?}");

    // `launch --connect` starts a shell in the same way.
    let run = [
        "--pty",
        "--",
        "/bin/sh",
        "-c",
        "test -t 0 && pwd -P; exit 4",
    ];
    let (code, shown) = node
        .on_terminal(machine, &[&HARNESS[..], &run].concat())
        .await;
    assert_eq!(code, Some(4), "{shown}");
    assert!(shown.contains(&format!("{root}\r\n")), "{shown}");

    // Another place is refused, and nothing changes.
    let attach = ["space", "attach", "alpha", "--node", "studio", "--ws"];
    for place in [&["--mountpoint", "/mnt/other"][..], &["--no-mount"]] {
        let args = [&attach[..], &["agent-1"], place].concat();
        let out = node.kleya(machine, &args).await.exits(2);
        assert!(out.stderr.contains("already mounted at"), "{out:?}");
    }
    node.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_mounted_over_files_or_if_it_is_not_wanted() {
    if !can_mount() {
        return;
    }
    let bench = Bench::new().await;
    let node = Node::start(&bench).await;
    let _guard = MountGuard::new(&node.mountpoint());
    let machine = &bench.machine;
    node.enroll(machine).await;
    let kept = node.mountpoint().join("notes");
    fs::create_dir_all(node.mountpoint()).unwrap();
    fs::write(&kept, "kept").unwrap();
    let run = [&HARNESS[..], &["--", "echo", "runs"]].concat();
    let out = node.kleya(machine, &run).await.exits(2);
    assert!(out.stderr.contains("is not empty"), "{out:?}");
    assert_eq!(out.stdout, "");
    assert_eq!(fs::read(&kept).unwrap(), b"kept");

    let attach = ["space", "attach", "alpha", "--node", "studio"];
    let attach = [&attach[..], &["--ws", "agent-1", "--no-mount"]].concat();
    node.kleya(machine, &attach).await.exits(0);
    assert_eq!(fs::read(&kept).unwrap(), b"kept");

    fs::remove_file(&kept).unwrap();
    let out = node.kleya(machine, &run).await.exits(0);
    assert_eq!(out.stdout, "runs\n");
    node.end().await;
}
