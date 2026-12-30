//! The daemons that a change is announced to: on this host and on trusted Nodes.

use super::{revoke, Bench, Machine, Out, Signal, ROTATE};
use crate::bench::{finish, Member, DAY};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_cli::bus::LOCAL_REVISION;
use kleya_core::{
    remote::Enrollment, Blake3Digest, CapabilityName, IrohEndpointId as CoreEndpoint,
};
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, BusErrorCode, BusHello, BusRequest,
    BusResponse, CapabilityDescriptor, CoreErrorCode, CoreFrame, HostBindingState,
    PrivateUnixListener, StreamClaimToken, StreamDirection, KLEYAD_SOCKET_NAME,
    KLEYAD_STREAMS_SOCKET_NAME,
};
use node_core::NodeFrame;
use serde_json::json;
use space_core::model::{
    KeyId, LeaseMode, MountSupport, SpaceGrant, SpaceIpcErrorCode, SpaceIpcRequest,
    SpaceIpcResponse, SpaceName, StorePlaceState, WorkspaceName,
};
use space_core::ports::Clock as _;
use std::{collections::BTreeMap, fs::Permissions, os::unix::fs::PermissionsExt as _, sync::Arc};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

fn refused() -> SpaceIpcResponse {
    SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Unauthorized,
        reason: "the access record was rejected".into(),
    }
}

/// Let the daemon of the Space on this host give `answer`.
/// The answer of a daemon that has a store where the configuration wants it.
pub fn ready_place(machine: &Machine) -> SpaceIpcResponse {
    let place = machine.path(".config/kleya/spaces/alpha");
    let place = place.display().to_string();
    SpaceIpcResponse::StorePlace {
        state: StorePlaceState::Ready,
        store_dir: place.clone(),
        configured_store_dir: place,
        has_store: true,
        was_recorded: true,
        taken_over: false,
        volume: None,
    }
}

/// Answer to every request as the daemon of a Space that says that its store is in place.
pub fn placing_daemon(machine: &Machine) -> tokio::task::JoinHandle<()> {
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
    let listener = PrivateUnixListener::bind(path).unwrap();
    let answer = ready_place(machine);
    tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
            assert!(matches!(request, SpaceIpcRequest::UseStoreDir { .. }));
            write_frame(&mut stream, &answer).await.unwrap();
        }
    })
}

pub fn local_daemon(machine: &Machine, answer: SpaceIpcResponse) -> tokio::task::JoinHandle<()> {
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
    let listener = PrivateUnixListener::bind(path).unwrap();
    let no_mount = SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Invalid,
        reason: "this Space has no mount".into(),
    };
    tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
            let answer = match &request {
                SpaceIpcRequest::RefreshAccess { .. } | SpaceIpcRequest::Status { .. } => &answer,
                // `status` asks for them afterwards, and does without.
                SpaceIpcRequest::Checkouts { .. } => &no_mount,
                _ => panic!("unexpected request {request:?}"),
            };
            write_frame(&mut stream, answer).await.unwrap();
        }
    })
}

/// Let the local `kleyad` give the answers of `nodes`, by host ID. It must not be asked for
/// others.
fn kleyad(
    machine: &Machine,
    nodes: BTreeMap<&'static str, BusResponse>,
) -> tokio::task::JoinHandle<()> {
    let listener = PrivateUnixListener::bind(machine.path("run").join(KLEYAD_SOCKET_NAME));
    let (listener, nodes) = (listener.unwrap(), Arc::new(nodes));
    tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let nodes = Arc::clone(&nodes);
            tokio::spawn(async move {
                let _hello: BusHello = read_frame(&mut stream).await.unwrap();
                while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
                    let BusRequest::RemoteCoreRequest { binding, frame, .. } = request else {
                        panic!("unexpected request {request:?}");
                    };
                    assert!(matches!(frame, CoreFrame::CapabilityControl { .. }));
                    let answer = &nodes[binding.host_id.as_str()];
                    write_frame(&mut stream, answer).await.unwrap();
                }
            });
        }
    })
}

pub fn said(answer: &SpaceIpcResponse) -> BusResponse {
    let payload_b64 = B64.encode(serde_json::to_vec(answer).unwrap());
    reply(CoreFrame::CapabilityControlReply { payload_b64 })
}

pub fn reply(frame: CoreFrame) -> BusResponse {
    BusResponse::RemoteCoreReply {
        frame,
        node_revision: LOCAL_REVISION.into(),
        binding: None,
    }
}

async fn scene() -> (Bench, Vec<Member>) {
    let bench = Bench::new().await;
    let mut members = Vec::new();
    for _ in 0..3 {
        members.push(bench.member().await);
    }
    (bench, members)
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_host_that_answers_and_does_not_follow_changes_the_exit_code() {
    let not_attached = CoreFrame::Error {
        code: CoreErrorCode::NotFound,
        reason: "no such capability".into(),
    };
    let unreachable = BusResponse::Error {
        code: BusErrorCode::Io,
        reason: "no route".into(),
    };
    let cases = [
        (said(&SpaceIpcResponse::Ok), 0, None),
        (reply(not_attached), 0, None),
        (unreachable, 0, Some("node 'box-1' could not be told")),
        (said(&refused()), 1, Some("node 'box-1' does not follow")),
    ];
    for (answer, code, message) in cases {
        let (bench, members) = scene().await;
        let machine = &bench.machine;
        machine.bind("box-1", &members[0], HostBindingState::Paired);
        // Not trusted any more, so it is not asked.
        machine.bind("box-2", &members[2], HostBindingState::Revoked);
        let nodes = kleyad(machine, [("box-1", answer)].into());
        let out = machine.run(&revoke(&members[2].endpoint.to_hex())).await;
        let out = out.exits(code);
        assert!(out.stdout.starts_with("revoked "));
        let told = message.is_none_or(|message| out.stderr.contains(message));
        assert!(told, "{out:?}");
        assert_eq!(out.stderr.contains("box-1"), message.is_some(), "{out:?}");
        assert!(!nodes.is_finished());
        nodes.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_on_this_host_is_told_too() {
    for (answer, code) in [(SpaceIpcResponse::Ok, 0), (refused(), 1)] {
        let (bench, members) = scene().await;
        let daemon = local_daemon(&bench.machine, answer);
        let args = revoke(&members[2].endpoint.to_hex()).map(str::to_owned);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = bench.machine.run(&args).await.exits(code);
        assert_eq!(out.stderr.contains("this host does not follow"), code == 1);
        assert_eq!(
            out.stderr.contains("run `kleya space rotate-keys`"),
            code == 1
        );
        assert!(!daemon.is_finished());
        daemon.abort();
    }
}

/// The answer of a Node that does not run the Space.
pub fn not_attached() -> BusResponse {
    reply(CoreFrame::Error {
        code: CoreErrorCode::NotFound,
        reason: "no such capability".into(),
    })
}

/// Run `kleya space mount` with a daemon that refuses the first `refusals` grants, and do
/// `between` before each refusal. Returns the grants too.
pub async fn mount<F: std::future::Future<Output = ()>>(
    bench: &Bench,
    member: &Member,
    refusals: usize,
    between: impl Fn() -> F,
) -> (Out, Vec<SpaceGrant>) {
    // Whether an earlier mount still makes programs wait does not matter to most tests.
    mount_with(bench, member, refusals, between, &refused()).await
}

/// What a daemon says that does not know the question about checkouts.
fn before_checkouts() -> SpaceIpcResponse {
    SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Invalid,
        reason: "invalid SpaceIpcRequest JSON: unknown variant `checkouts`".into(),
    }
}

/// The same with a daemon that gives `status` as its status.
async fn mount_with<F: std::future::Future<Output = ()>>(
    bench: &Bench,
    member: &Member,
    refusals: usize,
    between: impl Fn() -> F,
    status: &SpaceIpcResponse,
) -> (Out, Vec<SpaceGrant>) {
    let machine = &bench.machine;
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
    let listener = PrivateUnixListener::bind(path).unwrap();
    let mut grants = Vec::new();
    let daemon = async {
        loop {
            let mut stream = listener.accept().await;
            let answer = match read_frame(&mut stream).await.unwrap() {
                SpaceIpcRequest::UseStoreDir { dir, .. } => {
                    assert_eq!(dir, None);
                    ready_place(machine)
                }
                SpaceIpcRequest::EnrollInfo { .. } => member.enroll_info(),
                SpaceIpcRequest::AttachGrant {
                    grant,
                    workspace,
                    lease_mode,
                    ..
                } => {
                    // An operator's machine is often offline.
                    assert_eq!(lease_mode, Some(LeaseMode::Optimistic));
                    // It could sign any grant, so --ws does not limit its own.
                    assert_eq!(workspace, Some(WorkspaceName::new("main").unwrap()));
                    assert!(grant.allows_shared_write());
                    grants.push(*grant);
                    if grants.len() > refusals {
                        SpaceIpcResponse::Ok
                    } else {
                        between().await;
                        refused()
                    }
                }
                SpaceIpcRequest::Status { .. } => status.clone(),
                SpaceIpcRequest::Checkouts { .. } => before_checkouts(),
                other => panic!("unexpected request {other:?}"),
            };
            write_frame(&mut stream, &answer).await.unwrap();
        }
    };
    let mountpoint = machine.path("mount").display().to_string();
    let args = [
        "mount",
        "alpha",
        "--ws",
        "main",
        "--mountpoint",
        &mountpoint,
    ];
    let out = tokio::select! {
        out = machine.run(&args) => out,
        () = daemon => unreachable!(),
    };
    (out, grants)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_is_made_again_only_if_a_newer_record_does_not_end_it() {
    let bench = Bench::new().await;
    let (alice, bob) = (bench.member().await, bench.member().await);
    let other = bench.other_machine();
    let nothing = || async {};
    let rotate = || async { drop(other.run(&ROTATE).await.exits(0)) };
    let hex = alice.endpoint.to_hex();
    let end = || async { drop(other.run(&revoke(&hex)).await.exits(0)) };

    let (out, grants) = mount(&bench, &alice, 0, nothing).await;
    assert!(!out.exits(0).stderr.contains("access again"));
    assert_eq!((grants.len(), grants[0].key_id), (1, KeyId::FIRST));
    // Refused for another reason than a change.
    let (out, grants) = mount(&bench, &alice, 1, nothing).await;
    assert_eq!((out.exits(2).code, grants.len()), (Some(2), 1));

    let (out, grants) = mount(&bench, &alice, 2, rotate).await;
    assert_eq!((out.exits(0).code, grants.len()), (Some(0), 3));
    assert_eq!(grants[2].key_id, bench.state().await.key_id());
    let (out, grants) = mount(&bench, &alice, 3, rotate).await;
    assert_eq!((out.exits(74).code, grants.len()), (Some(74), 3));

    let (out, grants) = mount(&bench, &alice, 1, end).await;
    assert_eq!((out.exits(2).code, grants.len()), (Some(2), 1));
    let (out, grants) = mount(&bench, &alice, 1, rotate).await;
    let again = format!("{hex} was revoked from Space 'alpha'; this gives it access again");
    assert_eq!(out.exits(0).stderr.matches(&again).count(), 1);
    assert_eq!((grants.len(), grants[1].revocations.len()), (2, 1));
    assert!(!bench.is_ended(&bob).await);
}

/// The daemon asks the bucket for the lease meanwhile, which can take long.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_wait_for_the_attach_of_a_mount_and_of_a_copy() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    for is_copy in [false, true] {
        let mut member = bench.member().await;
        member.mount_support = Some(MountSupport::Yes);
        let spaces = CapabilityName::new("spaces").unwrap();
        let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
        let listener = PrivateUnixListener::bind(path).unwrap();
        let asked = async {
            loop {
                let mut stream = listener.accept().await;
                let answer = match read_frame(&mut stream).await.unwrap() {
                    SpaceIpcRequest::UseStoreDir { .. } => ready_place(machine),
                    SpaceIpcRequest::EnrollInfo { .. } => member.enroll_info(),
                    SpaceIpcRequest::AttachGrant { copy, .. } => {
                        assert_eq!(copy, is_copy);
                        break stream;
                    }
                    other => panic!("unexpected request {other:?}"),
                };
                write_frame(&mut stream, &answer).await.unwrap();
            }
        };
        let mountpoint = machine.path("mount").display().to_string();
        let mut args = vec!["mount", "alpha", "--ws", "main"];
        args.extend(["--mountpoint", &mountpoint]);
        args.extend(is_copy.then_some("--copy"));
        let out = machine.stop(&args, Signal::INT, asked).await.exits(130);
        assert_eq!(out.stdout, "");
        let says = "space 'alpha' is still being attached";
        assert!(out.stderr.contains(says), "{out:?}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_wait_for_files_that_are_copied_in() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    let mut member = bench.member().await;
    member.mount_support = Some(MountSupport::Yes);
    let space_id = space_core::model::SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]);
    let status: SpaceIpcResponse = serde_json::from_value(json!({
        "kind": "status", "space_name": "alpha", "space_id": space_id, "mounted": false,
        "leased_workspaces": ["main"], "online_peers": 0, "store_retained": false,
        "copy": {
            "path": "/work", "state": "copying", "copying": ["main"], "failed": [], "files": 1,
            "bytes": 1, "files_total": 2, "bytes_total": 2, "problem_count": 0, "problems": [],
        },
    }))
    .unwrap();
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
    let listener = PrivateUnixListener::bind(path).unwrap();
    let is_copying = async {
        let mut told = 0;
        loop {
            let mut stream = listener.accept().await;
            let answer = match read_frame(&mut stream).await.unwrap() {
                SpaceIpcRequest::UseStoreDir { .. } => ready_place(machine),
                SpaceIpcRequest::EnrollInfo { .. } => member.enroll_info(),
                SpaceIpcRequest::AttachGrant { .. } => SpaceIpcResponse::Ok,
                // The first one is about quarantines, and the second one about the files.
                SpaceIpcRequest::Status { .. } if told == 2 => break stream,
                SpaceIpcRequest::Status { .. } => {
                    told += 1;
                    status.clone()
                }
                other => panic!("unexpected request {other:?}"),
            };
            write_frame(&mut stream, &answer).await.unwrap();
        }
    };
    let args = ["mount", "alpha", "--ws", "main", "--copy"];
    let out = machine.stop(&args, Signal::INT, is_copying).await;
    let out = out.exits(130);
    assert_eq!(out.stdout, "");
    let says = "workspace 'main' is still being copied in";
    assert!(out.stderr.contains(says), "{out:?}");
}

/// An unmount can begin before the first question of a mount, and before its grant arrives.
#[tokio::test(flavor = "multi_thread")]
async fn a_mount_during_an_unmount_waits_for_the_next_daemon() {
    let bench = Bench::new().await;
    // Each daemon has a key of its own.
    let (old, next) = (bench.member().await, bench.member().await);
    let machine = &bench.machine;
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
    let listener = PrivateUnixListener::bind(path).unwrap();
    let stopping = || SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Io,
        reason: "io: kleya-spaced is stopping; repeat the command".into(),
    };
    let (mut asked, mut grants) = (0, Vec::new());
    let daemon = async {
        loop {
            let mut stream = listener.accept().await;
            let answer = match read_frame(&mut stream).await.unwrap() {
                SpaceIpcRequest::UseStoreDir { .. } => {
                    asked += 1;
                    if asked <= 3 {
                        stopping()
                    } else {
                        ready_place(machine)
                    }
                }
                SpaceIpcRequest::EnrollInfo { .. } if grants.is_empty() => old.enroll_info(),
                SpaceIpcRequest::EnrollInfo { .. } => next.enroll_info(),
                SpaceIpcRequest::AttachGrant { grant, .. } => {
                    grants.push(grant.member);
                    if grants.len() == 1 {
                        stopping()
                    } else {
                        SpaceIpcResponse::Ok
                    }
                }
                _ => refused(),
            };
            write_frame(&mut stream, &answer).await.unwrap();
        }
    };
    let mountpoint = machine.path("mount").display().to_string();
    let args = ["mount", "alpha", "--mountpoint", &mountpoint];
    let out = tokio::select! {
        out = machine.run(&args) => out.exits(0),
        () = daemon => unreachable!(),
    };
    assert_eq!((asked, grants), (4, vec![old.endpoint, next.endpoint]));
    let waits = "space 'alpha' is being unmounted; waiting";
    // Once for each step that had to wait.
    assert_eq!(out.stderr.matches(waits).count(), 2, "{out:?}");
}

/// The user hears how to store a manifest, unless only `init` with the first keys could.
#[tokio::test(flavor = "multi_thread")]
async fn a_mount_without_a_manifest_says_so() {
    let bench = Bench::new().await;
    let alice = bench.member().await;
    let ends = bench.clock.now_unix() + DAY;
    let nothing = || async {};
    let missing = "the Space 'alpha' has no manifest, so its settings are the default ones";
    let way_on = "run on the host with its root key: kleya space init alpha --bucket alpha-bucket";
    for has_changed_keys in [false, true] {
        if has_changed_keys {
            bench.machine.run(&ROTATE).await.exits(0);
        }
        let grant = bench.grant(&alice, &[], None, ends).await;
        for manifest_missing in [false, true] {
            let status = SpaceIpcResponse::Status {
                space_name: SpaceName::new("alpha").unwrap(),
                space_id: bench.config.space_id,
                mounted: true,
                mountpoint: None,
                leased_workspaces: vec![],
                online_peers: 0,
                store_retained: false,
                durability: None,
                hydration: None,
                host_files: Vec::new(),
                grant: Some(Box::new(grant.clone())),
                stuck_mount: None,
                lost_writes: None,
                refused_writes: Vec::new(),
                refused_writes_left_out: 0,
                copy: None,
                store_dir: None,
                quarantines: None,
                manifest_missing,
            };
            let (out, _) = mount_with(&bench, &alice, 0, nothing, &status).await;
            let out = out.exits(0);
            assert_eq!(out.stderr.contains(missing), manifest_missing, "{out:#?}");
            let is_told = manifest_missing && !has_changed_keys;
            assert_eq!(out.stderr.contains(way_on), is_told, "{out:#?}");
        }
    }
}

/// The keys can change while the Space stays attached under a grant that names the first ones.
#[tokio::test(flavor = "multi_thread")]
async fn a_status_without_a_manifest_does_not_propose_an_init_that_is_refused() {
    let bench = Bench::new().await;
    let alice = bench.member().await;
    let grant = bench.grant(&alice, &[], None, bench.clock.now_unix() + DAY);
    let grant = grant.await;
    assert_eq!(grant.key_id, KeyId::FIRST);
    let status = SpaceIpcResponse::Status {
        space_name: SpaceName::new("alpha").unwrap(),
        space_id: bench.config.space_id,
        mounted: true,
        mountpoint: None,
        leased_workspaces: vec![],
        online_peers: 0,
        store_retained: false,
        durability: None,
        hydration: None,
        host_files: Vec::new(),
        grant: Some(Box::new(grant)),
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        store_dir: None,
        quarantines: None,
        manifest_missing: true,
    };
    for has_changed_keys in [false, true] {
        if has_changed_keys {
            bench.machine.run(&ROTATE).await.exits(0);
        }
        let daemon = local_daemon(&bench.machine, status.clone());
        let out = bench.machine.run(&["status", "alpha"]).await.exits(0);
        daemon.abort();
        let _ = daemon.await;
        assert!(out.stdout.contains("has no manifest"), "{out:?}");
        let is_told = out.stdout.contains("kleya space init alpha");
        assert_eq!(is_told, !has_changed_keys, "{out:?}");
    }
}

/// A Node whose `kleyad` serves nothing but one Space, for one command.
pub struct FakeNode {
    /// Its answer to the request to start the daemon.
    pub started: CoreFrame,
    /// Its answers when it is asked for the status, the last of them again and again.
    pub statuses: Vec<BusResponse>,
    /// Whether it is no longer ready after its launch has once been told that it is.
    pub gets_busy: bool,
    /// Its answers to the first requests that need a daemon which does not end.
    pub ending: Vec<BusResponse>,
    /// Its answer about checkouts. An earlier daemon does not know the question.
    pub checkouts: SpaceIpcResponse,
    /// What its `kleyad` lists. `kleya` asks for that only if it has not understood the daemon.
    pub listed: Vec<CapabilityDescriptor>,
}

/// What a [`FakeNode`] was asked, in order, and what it was given.
#[derive(Debug, Default)]
pub struct Asked {
    pub requests: Vec<&'static str>,
    pub grants: Vec<SpaceGrant>,
    /// The workspaces that it was to attach, and their modes.
    pub attached: Vec<(Option<WorkspaceName>, Option<LeaseMode>)>,
    /// How often it was asked about checkouts, which is not in `requests`.
    pub checkouts: usize,
}

impl FakeNode {
    pub fn new(status: BusResponse) -> Self {
        Self {
            started: CoreFrame::Ok,
            statuses: vec![status],
            gets_busy: false,
            ending: Vec::new(),
            checkouts: before_checkouts(),
            listed: Vec::new(),
        }
    }

    fn answer_space(
        &mut self,
        member: &Member,
        request: SpaceIpcRequest,
        asked: &mut Asked,
    ) -> BusResponse {
        if matches!(request, SpaceIpcRequest::Checkouts { .. }) {
            asked.checkouts += 1;
            return said(&self.checkouts);
        }
        let is_status = matches!(request, SpaceIpcRequest::Status { .. });
        if !is_status && !self.ending.is_empty() {
            asked.requests.push("ending");
            return self.ending.remove(0);
        }
        match request {
            SpaceIpcRequest::Status { .. } => {
                asked.requests.push("status");
                if self.statuses.len() > 1 {
                    self.statuses.remove(0)
                } else {
                    self.statuses[0].clone()
                }
            }
            SpaceIpcRequest::EnrollInfo { .. } => {
                asked.requests.push("enroll");
                said(&member.enroll_info())
            }
            SpaceIpcRequest::AttachGrant {
                grant,
                workspace,
                lease_mode,
                ..
            } => {
                asked.requests.push("attach");
                asked.grants.push(*grant);
                asked.attached.push((workspace, lease_mode));
                said(&SpaceIpcResponse::Ok)
            }
            SpaceIpcRequest::WsAttach {
                workspace,
                mode,
                takeover,
                ..
            } => {
                assert!(!takeover);
                asked.requests.push("ws attach");
                asked.attached.push((Some(workspace), mode));
                said(&SpaceIpcResponse::Ok)
            }
            other => panic!("unexpected request {other:?}"),
        }
    }

    /// Run `kleya <args>`, for which the Node is `box-1` with `member` on it.
    pub async fn run(self, bench: &Bench, member: &Member, args: &[&str]) -> (Out, Asked) {
        let machine = &bench.machine;
        machine.bind("box-1", member, HostBindingState::Paired);
        self.serve(machine, member, None, args).await
    }

    /// Run `kleya launch <flags>`, which gets `box-2` with `member` on it.
    pub async fn launch(self, bench: &Bench, member: &Member, flags: &[&str]) -> (Out, Asked) {
        let node = json!({
            "provider": "mock", "scope": "lab", "node_id": "box-2", "name": "box-2",
            "state": "running", "managed": true,
            "backend": "metal", "node_kind": "bare-metal",
        });
        let answers = [
            json!({"kind": "provider-info", "id": 0, "info": {
                "provider": "mock", "protocol": "node-provider/v1", "version": "1",
                "backends": [{
                    "name": "metal", "node_kind": "bare-metal", "markets": [],
                    "enrollment_modes": ["secret"], "spaces": "mount",
                }],
            }}),
            json!({"kind": "preflight", "id": 0, "scope": "lab", "backend": "metal",
                "enrollment": "secret", "delivery_key": "key"}),
            json!({"kind": "launched", "id": 0, "dry_run_summary": null, "node": node}),
            json!({"kind": "node", "id": 0, "node": node}),
        ];
        let answers = answers.map(|answer| format!("read -r _; echo '{answer}'\n"));
        bench.add_program("kleya-node-mock", &answers.concat());
        let machine = &bench.machine;
        let streams = machine.path("run").join(KLEYAD_STREAMS_SOCKET_NAME);
        let streams = PrivateUnixListener::bind(streams).unwrap();
        let args = [&["--provider", "mock", "launch"], flags].concat();
        self.serve(machine, member, Some(streams), &args).await
    }

    /// Run `kleya <args>`, for which `box-2` was launched with `member` on it and nobody has
    /// reached it yet.
    async fn run_unpaired(self, bench: &Bench, member: &Member, args: &[&str]) -> (Out, Asked) {
        let machine = &bench.machine;
        machine.bind("box-2", member, HostBindingState::Paired);
        let mut binding = machine.bindings().resolve("box-2").unwrap().unwrap();
        binding.state = HostBindingState::Pending;
        binding.enrollment = Enrollment::Secret;
        binding.delivery_key = Some("key".into());
        (binding.node_endpoint, binding.node_pqc) = (None, None);
        binding.pairing_key = None;
        machine.bindings().save(&binding, None).unwrap();
        let streams = machine.path("run").join(KLEYAD_STREAMS_SOCKET_NAME);
        let streams = PrivateUnixListener::bind(streams).unwrap();
        self.serve(machine, member, Some(streams), args).await
    }

    /// Be the local `kleyad` while `kleya <args>` runs. With `streams`, the Node is a new one.
    async fn serve(
        mut self,
        machine: &Machine,
        member: &Member,
        streams: Option<PrivateUnixListener>,
        args: &[&str],
    ) -> (Out, Asked) {
        let listener = PrivateUnixListener::bind(machine.path("run").join(KLEYAD_SOCKET_NAME));
        let (listener, mut asked) = (listener.unwrap(), Asked::default());
        let mut readiness = NodeFrame::ready();
        let kleyad = async {
            loop {
                let mut stream = listener.accept().await;
                let _hello: BusHello = read_frame(&mut stream).await.unwrap();
                while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
                    if let (Some(streams), false) = (&streams, is_for_space(&request)) {
                        let answer = answer_launch(member, request);
                        write_frame(&mut stream, &answer).await.unwrap();
                        if matches!(answer, BusResponse::StreamReady { .. }) {
                            say_readiness(streams, &readiness).await;
                            if self.gets_busy {
                                readiness = NodeFrame::not_ready("it is busy".into(), false);
                            }
                        }
                        continue;
                    }
                    let BusRequest::RemoteCoreRequest { frame, .. } = request else {
                        panic!("unexpected request {request:?}");
                    };
                    let answer = match frame {
                        CoreFrame::EnableCapability { instance, .. } => {
                            assert_eq!(instance, "alpha");
                            asked.requests.push("start");
                            reply(self.started.clone())
                        }
                        CoreFrame::CapabilityControl { payload_b64, .. } => {
                            let payload = B64.decode(payload_b64).unwrap();
                            let request = serde_json::from_slice(&payload).unwrap();
                            self.answer_space(member, request, &mut asked)
                        }
                        CoreFrame::ListCapabilities if !self.listed.is_empty() => {
                            let capabilities = self.listed.clone();
                            reply(CoreFrame::Capabilities { capabilities })
                        }
                        // The program that a harness runs is not started here.
                        CoreFrame::Park => {
                            asked.requests.push("run");
                            break;
                        }
                        other => panic!("unexpected frame {other:?}"),
                    };
                    write_frame(&mut stream, &answer).await.unwrap();
                }
            }
        };
        let out = tokio::select! {
            out = finish(machine.kleya(args).spawn().unwrap()) => out,
            () = kleyad => unreachable!(),
        };
        (out, asked)
    }
}

/// Whether a request is about the Space on a Node, and not about the Node.
fn is_for_space(request: &BusRequest) -> bool {
    let BusRequest::RemoteCoreRequest { frame, .. } = request else {
        return false;
    };
    matches!(
        frame,
        CoreFrame::EnableCapability { .. } | CoreFrame::CapabilityControl { .. }
    )
}

/// What `kleyad` answers until the Node that was just launched is ready.
fn answer_launch(member: &Member, request: BusRequest) -> BusResponse {
    let hex = |digit: &str| Blake3Digest::new(digit.repeat(64)).unwrap();
    let endpoint = CoreEndpoint::new(member.endpoint.to_hex()).unwrap();
    match request {
        BusRequest::HostInfo => BusResponse::HostInfo {
            endpoint_id: CoreEndpoint::new("a".repeat(64)).unwrap(),
            pqc_digest: hex("4"),
            fingerprint: hex("5"),
            revision: LOCAL_REVISION.into(),
            relay_url: None,
            direct_addrs: Vec::new(),
        },
        BusRequest::RemoteCoreRequest { mut binding, .. } => {
            assert_eq!(binding.host_id, "box-2");
            binding.node_endpoint = Some(endpoint);
            (binding.node_pqc, binding.pairing_key) = (Some(hex("2")), Some(hex("3")));
            binding.state = HostBindingState::Paired;
            BusResponse::RemoteCoreReply {
                frame: CoreFrame::Parked,
                node_revision: LOCAL_REVISION.into(),
                binding: Some(binding),
            }
        }
        BusRequest::DialPeer { peer, .. } => {
            assert_eq!(peer, endpoint);
            BusResponse::SessionOpened {
                session_id: "session-1".into(),
                peer,
                channel_binding: hex("6"),
                verified_peer_pqc: Some(hex("2")),
            }
        }
        BusRequest::OpenStream { session_id, .. } => BusResponse::StreamReady {
            session_id,
            stream_id: 0,
            direction: StreamDirection::Bi,
            role: None,
            claim_token: StreamClaimToken::from_bytes(&[7; 32]),
        },
        BusRequest::CloseSession { .. } => BusResponse::Ok,
        other => panic!("unexpected request {other:?}"),
    }
}

/// Be the `kleya-noded` that is asked whether its Node is ready.
async fn say_readiness(streams: &PrivateUnixListener, answer: &NodeFrame) {
    let mut stream = streams.accept().await;
    let mut token = [0; 32];
    stream.read_exact(&mut token).await.unwrap();
    assert_eq!(token, [7; 32]);
    stream.write_all(&[0]).await.unwrap();
    // Both have the same revision, and the Node speaks first.
    let length = u8::try_from(LOCAL_REVISION.len()).unwrap();
    stream.write_all(&[length]).await.unwrap();
    stream.write_all(LOCAL_REVISION.as_bytes()).await.unwrap();
    let mut revision = vec![0; usize::from(stream.read_u8().await.unwrap())];
    stream.read_exact(&mut revision).await.unwrap();
    assert_eq!(revision, LOCAL_REVISION.as_bytes());
    let asked: NodeFrame = read_frame(&mut stream).await.unwrap();
    assert!(matches!(asked, NodeFrame::Check));
    write_frame(&mut stream, answer).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_can_never_mount_gets_no_grant() {
    let bench = Bench::new().await;
    let mut alice = bench.member().await;
    let nothing = || async {};
    alice.mount_support = Some(MountSupport::impossible("no client\u{1b}[31m\nhere"));
    let (out, grants) = mount(&bench, &alice, 0, nothing).await;
    let out = out.exits(2);
    assert_eq!(grants.len(), 0);
    assert!(out
        .stderr
        .contains("this machine cannot mount a Space: no client"));
    assert!(!out.stderr.contains('\u{1b}'), "{}", out.stderr);
    // The daemon keeps its answer, so whoever has repaired the machine has to end it.
    assert!(out.stderr.contains("kleya space daemon stop alpha"));
    // What is not known, or not said, is for the mount itself to find out.
    for support in [
        None,
        Some(MountSupport::Yes),
        Some(MountSupport::failed("late")),
    ] {
        alice.mount_support = support;
        let (out, grants) = mount(&bench, &alice, 0, nothing).await;
        assert_eq!((out.exits(0).code, grants.len()), (Some(0), 1));
    }
    // A reply that breaks the protocol is no answer.
    alice.mount_support = Some(MountSupport::Impossible {
        reason: String::new(),
    });
    let (out, grants) = mount(&bench, &alice, 0, nothing).await;
    assert_eq!((out.exits(74).code, grants.len()), (Some(74), 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_cannot_mount_is_attached_as_before() {
    let bench = Bench::new().await;
    let mut alice = bench.member().await;
    alice.mount_support = Some(MountSupport::impossible("no client"));
    let args = [
        "space", "attach", "alpha", "--node", "box-1", "--ws", "main",
    ];
    let (out, asked) = FakeNode::new(not_attached())
        .run(&bench, &alice, &args)
        .await;
    assert_eq!((out.exits(0).code, asked.grants.len()), (Some(0), 1));
}

/// A launch that was interrupted early names this command for a Node that is not paired yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_is_paired_before_it_gets_its_first_grant() {
    let args = [
        "space", "attach", "alpha", "--node", "box-2", "--ws", "main",
    ];
    let bench = Bench::new().await;
    let alice = bench.member().await;
    let node = FakeNode::new(not_attached());
    let (out, asked) = node.run_unpaired(&bench, &alice, &args).await;
    assert_eq!((out.exits(0).code, asked.grants.len()), (Some(0), 1));
    // Before, each request paired anew, and nobody compared the endpoint that gets the grant.
    let binding = bench.machine.bindings().resolve("box-2").unwrap().unwrap();
    assert_eq!(binding.state, HostBindingState::Paired);
    let endpoint = binding.node_endpoint.unwrap();
    assert_eq!(endpoint.as_str(), alice.endpoint.to_hex());
}

/// The Space comes first. If it fails, all else is left out too, and if not, it is not named.
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_names_the_steps_after_the_last_one_that_was_done() {
    let library = "version = 1\nname = \"team\"\n[mcp.docs]\nurl = \"https://example.com\"\n";
    for has_space in [false, true] {
        let bench = Bench::new().await;
        let alice = bench.member().await;
        let (team, machine) = (bench.machine.path("team"), bench.machine.path("m.json"));
        std::fs::create_dir(&team).unwrap();
        std::fs::write(team.join("library.toml"), library).unwrap();
        for (path, mode) in [(team.clone(), 0o700), (team.join("library.toml"), 0o600)] {
            std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        }
        std::fs::write(&machine, r#"{"version":1}"#).unwrap();
        let mut node = FakeNode::new(not_attached());
        node.gets_busy = true;
        if !has_space {
            node.started = CoreFrame::Error {
                code: CoreErrorCode::Io,
                reason: "no unit".into(),
            };
        }
        let (team, machine) = (team.to_str().unwrap(), machine.to_str().unwrap());
        let space = ["--space", "alpha", "--ws", "agent-1"];
        let flags = [&space[..], &["--machine", machine, "--library", team]].concat();
        let (out, asked) = node.launch(&bench, &alice, &flags).await;
        let out = out.exits(if has_space { 8 } else { 74 });
        assert_eq!(asked.grants.len(), usize::from(has_space));
        let lines = out.stderr.lines();
        let named: Vec<_> = lines.filter(|line| line.starts_with("  kleya")).collect();
        // The plugin says `box-2`, but the name that was made up is the one of this host.
        let name = out.stdout.trim().rsplit_once("name=").unwrap().1;
        let binding = bench.machine.bindings().resolve(name).unwrap();
        assert_eq!(binding.unwrap().host_id, "box-2");
        let expected = [
            format!("  kleya space attach alpha --node {name} --ws agent-1"),
            format!("  kleya node configure {name} {machine}"),
            format!("  kleya library attach {team} --node {name}"),
        ];
        assert_eq!(named, expected[usize::from(has_space)..], "{out:?}");
    }
}
