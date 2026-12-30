//! `kleya status` against scripted Nodes and Spaces, and against real `kleyad`s.

#![allow(missing_docs, clippy::unwrap_used)]

mod loopback;
mod many;
mod nodes;
#[path = "../own_config/mod.rs"]
mod own_config;
mod this_host;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_cli::{bindings::BindingStore, bus::LOCAL_REVISION};
use kleya_core::{
    remote::Enrollment, volume::VolumeSpace, AlpnName, Blake3Digest, CapabilityName, IpcVersion,
    IrohEndpointId, PluginName,
};
use kleya_ipc::{
    read_frame, write_frame, BusErrorCode, BusHello, BusRequest, BusResponse, CapabilityAuthPolicy,
    CapabilityDescriptor, CoreErrorCode, CoreFrame, HostBinding, HostBindingState, NodeKind,
    PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use node_core::{
    health::{MemoryScope, MemoryUse, NodeHealth, Readiness},
    NodeControlReply, HEALTH_OK,
};
use serde_json::Value;
use space_core::{
    crypto::{sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys},
    fakes::first_access,
    model::{
        DurabilityStatus, GrantRole, KeyId, SharedPublicationStatus, SpaceId, SpaceIpcResponse,
        SpaceName, WorkspaceDurability, WorkspaceFlushState, WorkspaceName,
    },
};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{io::AsyncReadExt as _, task::JoinHandle};

const HOUR: u64 = 3_600;
/// A command that does not end by itself has failed. It is longer than any time limit in it.
const LIMIT: Duration = Duration::from_secs(90);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// What a command has left behind.
#[derive(Debug)]
struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    /// The items of the JSON document, after a check that it is one.
    #[track_caller]
    fn items(&self) -> Vec<Value> {
        let document: Value = serde_json::from_str(&self.stdout).unwrap();
        assert_eq!(document["version"], "1");
        document["items"].as_array().unwrap().clone()
    }

    fn lines(&self) -> Vec<Vec<&str>> {
        self.stdout
            .lines()
            .map(|line| line.split('\t').collect())
            .collect()
    }
}

/// Kinds of the problems of an item.
fn kinds(item: &Value) -> Vec<&str> {
    let problems = item["problems"].as_array().unwrap().iter();
    problems.map(|it| it["kind"].as_str().unwrap()).collect()
}

/// This host, with a home directory of its own.
struct User {
    tmp: tempfile::TempDir,
}

impl User {
    fn new() -> Self {
        let user = Self {
            tmp: tempfile::tempdir_in("/tmp").unwrap(),
        };
        fs::create_dir(user.path("bin")).unwrap();
        fs::set_permissions(user.path("bin"), fs::Permissions::from_mode(0o700)).unwrap();
        let config = format!(
            "[capabilities]\nbin_dir = \"{}\"\n",
            user.path("bin").display()
        );
        fs::write(user.path("config.toml"), config).unwrap();
        user
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn save(&self, binding: &HostBinding, name: Option<&str>) {
        let store = BindingStore::open_at(self.path("bindings")).unwrap();
        store.save(binding, name).unwrap();
    }

    /// Pair a machine of its own for each name.
    fn pair(&self, names: &[&str]) {
        for (index, name) in names.iter().enumerate() {
            self.save(&binding(name, index), None);
        }
    }

    /// Configure the Space `work` here, so that this host can give access to it.
    fn configure_space(&self, name: &str) {
        kleya_ipc::ensure_private_dir(&self.path("spaces")).unwrap();
        fs::write(self.path("spaces").join(format!("{name}.json")), "{}").unwrap();
    }

    fn executable(&self, name: &str, script: &str) {
        let path = self.path("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_kleya"));
        command
            .env("HOME", self.tmp.path())
            .env("KLEYA_RUNTIME_DIR", self.path("run"))
            .env("KLEYA_BINDINGS_DIR", self.path("bindings"))
            .env("KLEYA_SPACES_DIR", self.path("spaces"))
            .env_remove("XDG_STATE_HOME")
            .env_remove("KLEYA_PEER_DIRECT_ADDRS")
            .arg("--config")
            .arg(self.path("config.toml"))
            .arg("status")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn status(&self, args: &[&str]) -> Out {
        finish(self.command(args).spawn().unwrap()).await
    }

    /// Let a `kleyad` of this host answer for the Nodes as `script` says.
    fn kleyad(
        &self,
        script: impl Fn(&str, &CoreFrame) -> Answer + Send + Sync + 'static,
    ) -> Kleyad {
        self.kleyad_with(LOCAL_REVISION, Vec::new(), script)
    }

    /// The same for Nodes that say `measured` about themselves.
    fn kleyad_of(
        &self,
        measured: impl Fn(&str) -> Answer + Send + Sync + 'static,
        script: impl Fn(&str, &CoreFrame) -> Answer + Send + Sync + 'static,
    ) -> Kleyad {
        self.serve(LOCAL_REVISION, Vec::new(), move |host, frame| {
            if asks_health(frame) {
                return measured(host);
            }
            script(host, frame)
        })
    }

    /// A `kleyad` of `revision` with `capabilities` of its own. Its Nodes are healthy.
    fn kleyad_with(
        &self,
        revision: &'static str,
        capabilities: Vec<CapabilityDescriptor>,
        script: impl Fn(&str, &CoreFrame) -> Answer + Send + Sync + 'static,
    ) -> Kleyad {
        self.serve(revision, capabilities, move |host, frame| {
            if asks_health(frame) {
                return well(frame);
            }
            script(host, frame)
        })
    }

    fn serve(
        &self,
        revision: &'static str,
        capabilities: Vec<CapabilityDescriptor>,
        script: impl Fn(&str, &CoreFrame) -> Answer + Send + Sync + 'static,
    ) -> Kleyad {
        let socket = self.path("run").join(KLEYAD_SOCKET_NAME);
        let listener = PrivateUnixListener::bind(socket).unwrap();
        let script: Arc<Script> = Arc::new(script);
        Kleyad(tokio::spawn(async move {
            loop {
                let stream = listener.accept().await;
                let (script, capabilities) = (Arc::clone(&script), capabilities.clone());
                tokio::spawn(serve(stream, revision, capabilities, script));
            }
        }))
    }
}

async fn finish(child: tokio::process::Child) -> Out {
    let ended = tokio::time::timeout(LIMIT, child.wait_with_output()).await;
    let out = ended.unwrap().unwrap();
    Out {
        code: out.status.code().unwrap(),
        stdout: own_config::without_config(&String::from_utf8(out.stdout).unwrap()),
        stderr: own_config::without_config(&String::from_utf8(out.stderr).unwrap()),
    }
}

/// Whether `frame` asks a `kleya-noded` how its Node is.
fn asks_health(frame: &CoreFrame) -> bool {
    matches!(frame, CoreFrame::CapabilityControl { capability, .. } if capability.as_str() == "nodes")
}

type Script = dyn Fn(&str, &CoreFrame) -> Answer + Send + Sync;

/// What a Node, or `kleyad` for it, does with a request.
enum Answer {
    Give(BusResponse),
    Silence,
    /// The connection is closed.
    Leave,
}

/// A scripted `kleyad`, which ends when this is dropped.
struct Kleyad(JoinHandle<()>);

impl Drop for Kleyad {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn serve(
    mut stream: tokio::net::UnixStream,
    revision: &str,
    capabilities: Vec<CapabilityDescriptor>,
    script: Arc<Script>,
) {
    let _hello: BusHello = read_frame(&mut stream).await.unwrap();
    while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
        let answer = match request {
            BusRequest::HostInfo => BusResponse::HostInfo {
                endpoint_id: endpoint('a'),
                pqc_digest: digest('b'),
                fingerprint: digest('c'),
                revision: revision.to_owned(),
                relay_url: None,
                direct_addrs: Vec::new(),
            },
            BusRequest::ListCapabilities => BusResponse::Capabilities {
                capabilities: capabilities.clone(),
            },
            BusRequest::RemoteCoreRequest { binding, frame, .. } => {
                match script(&binding.host_id, &frame) {
                    Answer::Give(answer) => answer,
                    Answer::Leave => return,
                    Answer::Silence => {
                        // Until the command gives up.
                        let _ = stream.read_u8().await;
                        return;
                    }
                }
            }
            other => unreachable!("unexpected request {other:?}"),
        };
        if write_frame(&mut stream, &answer).await.is_err() {
            return;
        }
    }
}

fn digest(c: char) -> Blake3Digest {
    Blake3Digest::new(c.to_string().repeat(64)).unwrap()
}

fn endpoint(c: char) -> IrohEndpointId {
    IrohEndpointId::new(c.to_string().repeat(64)).unwrap()
}

/// A paired binding of the machine number `machine`.
fn binding(host_id: &str, machine: usize) -> HostBinding {
    HostBinding {
        node_kind: NodeKind::BareMetal,
        provider: PluginName::new("mock").unwrap(),
        scope: "lab".into(),
        host_id: host_id.into(),
        nonce: digest('1'),
        delivery_key: None,
        controller: endpoint('a'),
        node_endpoint: Some(IrohEndpointId::new(format!("{machine:064x}")).unwrap()),
        node_pqc: Some(digest('2')),
        pairing_key: Some(digest('3')),
        enrollment: Enrollment::Fingerprint,
        state: HostBindingState::Paired,
        revoke_acknowledged: false,
    }
}

fn says(frame: CoreFrame) -> Answer {
    of_build(frame, LOCAL_REVISION)
}

fn of_build(frame: CoreFrame, revision: &str) -> Answer {
    Answer::Give(BusResponse::RemoteCoreReply {
        frame,
        node_revision: revision.to_owned(),
        binding: None,
    })
}

fn fails(code: BusErrorCode, reason: &str) -> Answer {
    Answer::Give(BusResponse::Error {
        code,
        reason: reason.into(),
    })
}

fn space_says(answer: &SpaceIpcResponse) -> Answer {
    let payload_b64 = B64.encode(serde_json::to_vec(answer).unwrap());
    says(CoreFrame::CapabilityControlReply { payload_b64 })
}

fn capability(name: &str, instance: &str) -> CapabilityDescriptor {
    let is_space = name == "spaces";
    CapabilityDescriptor {
        capability: CapabilityName::new(name).unwrap(),
        instance: instance.into(),
        alpn: if is_space {
            AlpnName::space_v1()
        } else {
            AlpnName::node_v1()
        },
        route_key: is_space.then(|| Blake3Digest::from_bytes(blake3_of(instance).as_bytes())),
        auth_policy: if is_space {
            CapabilityAuthPolicy::CapabilityE2e
        } else {
            CapabilityAuthPolicy::PairedControllerOnly
        },
        control_socket: format!("/run/kleya/caps/{name}/{instance}.sock"),
        revision: LOCAL_REVISION.into(),
        ipc_version: IpcVersion::V1,
    }
}

fn blake3_of(text: &str) -> blake3::Hash {
    blake3::hash(text.as_bytes())
}

/// A Node that runs programs and has `spaces`.
fn has_spaces(spaces: &[&str]) -> Answer {
    let nodes = std::iter::once(capability("nodes", "default"));
    let spaces = spaces.iter().map(|space| capability("spaces", space));
    says(CoreFrame::Capabilities {
        capabilities: nodes.chain(spaces).collect(),
    })
}

/// A Node that is well and has no Space.
fn well(frame: &CoreFrame) -> Answer {
    match frame {
        CoreFrame::Park => says(CoreFrame::Parked),
        CoreFrame::ListCapabilities => has_spaces(&[]),
        frame if asks_health(frame) => measured(&healthy()),
        // Asked for each Space that this host could have given it.
        CoreFrame::CapabilityControl { .. } => says(CoreFrame::Error {
            code: CoreErrorCode::NotFound,
            reason: "not registered".into(),
        }),
        other => unreachable!("unexpected request {other:?}"),
    }
}

const GIB: u64 = 1024 * 1024 * 1024;

/// A Node on which nothing runs and nothing is full.
fn healthy() -> NodeHealth {
    NodeHealth {
        volumes: vec![VolumeSpace {
            path: "/home/kleya".into(),
            device: 1,
            total_bytes: 100 * GIB,
            free_bytes: 78 * GIB,
        }],
        memory: Some(MemoryUse {
            scope: MemoryScope::Machine,
            limit_bytes: 32 * GIB,
            used_bytes: 4 * GIB,
        }),
        processors: Some(8),
        load: Some(0.1),
        readiness: Some(Readiness {
            ready: true,
            reason: None,
        }),
        sessions: Some(0),
        library_credentials_expire_at: None,
        measured_at: Some(now()),
    }
}

fn measured(health: &NodeHealth) -> Answer {
    noded_says(&serde_json::to_vec(&health_reply(health)).unwrap())
}

fn health_reply(health: &NodeHealth) -> NodeControlReply {
    NodeControlReply::Health {
        capability: "nodes".into(),
        instance: "default".into(),
        revision: LOCAL_REVISION.into(),
        status: HEALTH_OK.into(),
        health: Box::new(health.clone()),
    }
}

fn noded_says(answer: &[u8]) -> Answer {
    let payload_b64 = B64.encode(answer);
    says(CoreFrame::CapabilityControlReply { payload_b64 })
}

/// The status of a mounted Space whose access ends in `left` seconds.
fn space_status(name: &str, left: u64) -> SpaceIpcResponse {
    let root = HybridSigningKeyPair::generate().unwrap();
    let access = first_access(&SpaceDomainKeys::derive_from_master(&[9; 32], KeyId::FIRST));
    let grant = sign_space_grant(
        &root,
        &access,
        space_core::model::IrohEndpointId::from_bytes([7; 32]),
        root.public_key().clone(),
        GrantRole::Writer,
        vec![WorkspaceName::new("claimed").unwrap()],
        now() - HOUR,
        now() + left,
    );
    let durability = DurabilityStatus {
        workspaces: vec![held("main", WorkspaceFlushState::Clean, 0)],
        shared: SharedPublicationStatus {
            last_applied_at: Some(now()),
            ..SharedPublicationStatus::default()
        },
        ..DurabilityStatus::default()
    };
    SpaceIpcResponse::Status {
        space_name: SpaceName::new(name).unwrap(),
        space_id: SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]),
        mounted: true,
        mountpoint: Some("/home/kleya/space".into()),
        leased_workspaces: vec![WorkspaceName::new("main").unwrap()],
        online_peers: 0,
        store_retained: false,
        durability: Some(durability),
        hydration: None,
        grant: Some(Box::new(grant.unwrap())),
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        store_dir: None,
        quarantines: None,
        host_files: Vec::new(),
        manifest_missing: false,
    }
}

fn held(name: &str, state: WorkspaceFlushState, files: u64) -> WorkspaceDurability {
    WorkspaceDurability {
        workspace: WorkspaceName::new(name).unwrap(),
        state,
        unflushed_files: files,
        unflushed_bytes: files,
        last_flush_at: None,
        last_error: None,
    }
}
