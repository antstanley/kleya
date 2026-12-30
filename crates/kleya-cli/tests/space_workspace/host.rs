//! One host with the Space `demo` attached and mounted.

use crate::{nfs_client::kernel::MountGuard, open_home::OpenHome};
use kleya_net::{bind_endpoint, close_endpoint, BusRouter, BusServer, HostIdentity};
use space_core::{
    crypto::{
        s3_keys, seal_attach_subkeys, seal_credentials, sign_space_grant, sign_space_manifest,
        AttachSubkeys, HybridSigningKeyPair, SpaceDomainKeys,
    },
    fakes::{first_access, InMemoryObjectStore},
    limits::IPC_VERSION_V1,
    model::{
        AuthorIdentity, GrantRole, KeyId, KeyStoreKind, SpaceConfig, SpaceIpcRequest,
        SpaceIpcResponse, SpaceName, VcsMode, WorkspaceName,
    },
    ports::{Clock as _, PutCondition, SystemClock},
};
use space_daemon::{
    bus::KleyadSockets,
    ipc::ipc_request,
    limits::LAST_WRITE_BACK_TIMEOUT,
    os_mount::SystemMounts,
    records::put_sealed,
    run::{start, RunningDaemon},
    service::DaemonOptions,
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{process::Command, task::JoinHandle};
use tokio_util::sync::CancellationToken;

/// Longest time for a command.
const COMMAND_LIMIT: Duration = Duration::from_secs(60);

/// What a command printed, and its exit code.
#[derive(Debug, PartialEq, Eq)]
pub struct Out {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub struct Host {
    // Unmounts before the directories are removed.
    _guard: MountGuard,
    pub home: OpenHome,
    pub mountpoint: PathBuf,
    router: Arc<BusRouter>,
    kleyad: JoinHandle<kleya_core::Result<()>>,
    cancel: CancellationToken,
    pub daemon: RunningDaemon,
    root: HybridSigningKeyPair,
    keys: SpaceDomainKeys,
}

/// What every part of this process has logged, at every level.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// Take the log of this process, which only one test of a process can do.
    pub fn of_process() -> Self {
        let log = Self::default();
        let writer = log.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .init();
        log
    }

    pub fn contains(&self, text: &str) -> bool {
        holds(&self.0.lock().unwrap(), text)
    }
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

/// Files below `dir` that contain `text`.
pub fn files_with(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let (path, kind) = (entry.path(), entry.file_type().unwrap());
        if kind.is_dir() {
            found.extend(files_with(&path, text));
        } else if kind.is_file() && holds(&fs::read(&path).unwrap(), text) {
            found.push(path);
        }
    }
    found
}

/// Configuration of the Space `demo`, whose root key is `root`.
fn config(root: &HybridSigningKeyPair, author: Option<AuthorIdentity>) -> SpaceConfig {
    SpaceConfig {
        space_name: SpaceName::new("demo").unwrap(),
        space_id: root.space_id(),
        bucket: "test-bucket".into(),
        prefix: String::new(),
        endpoint_url: None,
        region: Some("us-east-1".into()),
        key_store: KeyStoreKind::File,
        key_selector: None,
        cache_max_gib: 1,
        commit_signing: true,
        credential_sources: kleya_core::sources::SessionSources::default(),
        author_template: author,
        hydration: None,
        host_files: None,
    }
}

/// Store the manifest of `demo`, as `kleya space init` does.
async fn store_manifest(
    store: &InMemoryObjectStore,
    root: &HybridSigningKeyPair,
    keys: &SpaceDomainKeys,
    vcs: VcsMode,
) {
    let (name, now) = (SpaceName::new("demo").unwrap(), SystemClock.now_unix());
    let manifest = sign_space_manifest(root, keys, name, vcs, now, vec![]).unwrap();
    let (key, aad) = (s3_keys::manifest(), b"kleya-space-manifest-v1");
    let any = PutCondition::Unconditional;
    let stored = put_sealed(store, keys, key, aad, &manifest, any).await;
    stored.unwrap();
}

impl Host {
    /// A host that holds the workspace `agent-1`.
    pub async fn start(author: Option<AuthorIdentity>) -> Self {
        Self::start_with(author, VcsMode::Git, false).await
    }

    /// The same in a Space that was made for `vcs`. With `is_live`, the daemon stores and reads by
    /// itself what hosts share.
    pub async fn start_with(author: Option<AuthorIdentity>, vcs: VcsMode, is_live: bool) -> Self {
        let home = OpenHome::new();
        let mountpoint = home.path().join("mnt");
        let guard = MountGuard::new(&mountpoint);
        let run_dir = home.path().join("run");
        fs::write(home.path().join("config.toml"), "").unwrap();

        let identity = Arc::new(HostIdentity::generate_ephemeral().unwrap());
        let endpoint = bind_endpoint(identity.transport.clone(), vec![], true);
        let endpoint = endpoint.await.unwrap();
        let router = Arc::new(BusRouter::new(endpoint, identity, "test-kleyad".into()));
        let server = BusServer::bind(&run_dir, Arc::clone(&router), None).unwrap();
        let cancel = CancellationToken::new();
        let kleyad = tokio::spawn(server.run(cancel.clone()));
        let root = HybridSigningKeyPair::generate().unwrap();
        let keys = SpaceDomainKeys::derive_from_master(&[7; 32], KeyId::FIRST);
        let store = InMemoryObjectStore::new(Arc::new(SystemClock));
        store_manifest(&store, &root, &keys, vcs).await;
        let options = DaemonOptions {
            space: SpaceName::new("demo").unwrap(),
            sockets: KleyadSockets::in_run_dir(&run_dir),
            run_dir,
            state_dir: home.path().join("state"),
            home_dir: None,
            config_home: None,
            object_store_override: Some(Arc::new(store)),
            cache_max_bytes_override: None,
            os_mounts: Arc::new(SystemMounts),
            clock: Arc::new(SystemClock),
            last_write_back_timeout: LAST_WRITE_BACK_TIMEOUT,
            heartbeats_on_request: false,
            flushes_in_background: is_live,
            follows_contributions: is_live,
            space_format: space_core::limits::SPACE_FORMAT,
            cache_home: Some(home.path().join("cache")),
        };
        let daemon = start(options, CancellationToken::new()).unwrap();
        let host = Self {
            _guard: guard,
            home,
            mountpoint,
            router,
            kleyad,
            cancel,
            daemon,
            root,
            keys,
        };
        host.attach(author).await;
        host
    }

    async fn ask(&self, request: &SpaceIpcRequest) -> SpaceIpcResponse {
        let answer = ipc_request(self.daemon.control_socket(), request).await;
        answer.unwrap()
    }

    /// Attach the Space with `author`, or attach it again.
    pub async fn attach(&self, author: Option<AuthorIdentity>) {
        let enroll = SpaceIpcRequest::EnrollInfo {
            ipc_version: IPC_VERSION_V1,
        };
        let SpaceIpcResponse::EnrollInfo {
            endpoint_id,
            member_public_key,
            mlkem768_encaps_key_b64,
            ..
        } = self.ask(&enroll).await
        else {
            panic!("not enrolled");
        };
        let (root, keys) = (&self.root, &self.keys);
        let now = SystemClock.now_unix();
        let grant = sign_space_grant(
            root,
            &first_access(keys),
            endpoint_id,
            member_public_key,
            GrantRole::Writer,
            Vec::new(),
            now - 10,
            now + 3_600,
        );
        let grant = grant.unwrap();
        let subkeys = AttachSubkeys {
            domain_keys: keys.clone(),
            root_public_key: root.public_key().clone(),
            s3_credentials: None,
        };
        let sealed = seal_attach_subkeys(&mlkem768_encaps_key_b64, &grant, &subkeys).unwrap();
        let attach = SpaceIpcRequest::AttachGrant {
            ipc_version: IPC_VERSION_V1,
            config: Box::new(config(root, author)),
            grant: Box::new(grant),
            mlkem768_ciphertext_b64: sealed.mlkem768_ciphertext_b64,
            sealed_subkeys_b64: sealed.sealed_subkeys_b64,
            mountpoint: Some(self.mountpoint.display().to_string()),
            headless: false,
            copy: false,
            workspace: Some(WorkspaceName::new("agent-1").unwrap()),
            lease_mode: None,
        };
        assert_eq!(self.ask(&attach).await, SpaceIpcResponse::Ok);
    }

    /// Send credentials to the Space, as `kleya space creds sync` does.
    pub async fn sync(&self, generation: u64, values: &[(&str, &str)]) {
        let reply = self.try_sync(generation, values).await;
        assert_eq!(reply, SpaceIpcResponse::Ok);
    }

    /// The same, with the answer of the daemon.
    pub async fn try_sync(&self, generation: u64, values: &[(&str, &str)]) -> SpaceIpcResponse {
        let expires = SystemClock.now_unix() + 1_800;
        let values: BTreeMap<_, _> = values.iter().copied().collect();
        let packet = serde_json::json!({
            "generation": generation,
            "expires": expires,
            "values": values,
        });
        let sealed = seal_credentials(
            &self.keys,
            &self.root,
            self.root.space_id(),
            generation,
            expires,
            &serde_json::to_vec(&packet).unwrap(),
        );
        let install = SpaceIpcRequest::InstallCreds {
            ipc_version: IPC_VERSION_V1,
            sealed: sealed.unwrap(),
            persist_s3: false,
        };
        self.ask(&install).await
    }

    /// `kleya <args>`, without any Git setting or credential of whoever runs the tests.
    pub fn kleya(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.home.path())
            .env("KLEYA_RUNTIME_DIR", self.home.path().join("run"))
            .env("KLEYA_CONFIG", self.home.path().join("config.toml"))
            .current_dir(self.home.path())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Run a shell script with `kleya space exec` in `agent-1`, without host files.
    pub async fn exec(&self, script: &str) -> Out {
        ended(self.exec_with(&["--no-host-files"], script)).await
    }

    /// The same with `options`.
    pub fn exec_with(&self, options: &[&str], script: &str) -> Command {
        let exec = ["space", "exec", "demo", "--ws", "agent-1"];
        let script = ["--", "/bin/sh", "-ec", script];
        self.kleya(&[&exec[..], options, &script].concat())
    }

    /// Unmount, and stop both daemons.
    pub async fn end(self) {
        let stopped = tokio::time::timeout(COMMAND_LIMIT, self.daemon.shutdown()).await;
        stopped.expect("the daemon does not end").unwrap();
        self.cancel.cancel();
        let _ = self.kleyad.await;
        close_endpoint(self.router.endpoint()).await;
    }
}

pub async fn ended(mut command: Command) -> Out {
    let output = tokio::time::timeout(COMMAND_LIMIT, command.output()).await;
    let output = output.expect("the command does not end").unwrap();
    Out {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}
