//! The daemons that a change is announced to: on this host and on trusted Nodes.

use super::{revoke, Bench, Machine, Out, ROTATE};
use crate::bench::{finish, Member};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::CapabilityName;
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, BusErrorCode, BusHello, BusRequest,
    BusResponse, CoreErrorCode, CoreFrame, HostBindingState, PrivateUnixListener,
    KLEYAD_SOCKET_NAME,
};
use space_core::model::{
    KeyId, LeaseMode, SpaceGrant, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse,
};
use std::{collections::BTreeMap, sync::Arc};

fn refused() -> SpaceIpcResponse {
    SpaceIpcResponse::Error {
        code: SpaceIpcErrorCode::Unauthorized,
        reason: "the access record was rejected".into(),
    }
}

/// Let the daemon of the Space on this host give `answer`.
fn local_daemon(machine: &Machine, answer: SpaceIpcResponse) -> tokio::task::JoinHandle<()> {
    let spaces = CapabilityName::new("spaces").unwrap();
    let path = capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap();
    let listener = PrivateUnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        loop {
            let mut stream = listener.accept().await;
            let request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
            assert!(matches!(request, SpaceIpcRequest::RefreshAccess { .. }));
            write_frame(&mut stream, &answer).await.unwrap();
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

fn said(answer: &SpaceIpcResponse) -> BusResponse {
    let payload_b64 = B64.encode(serde_json::to_vec(answer).unwrap());
    reply(CoreFrame::CapabilityControlReply { payload_b64 })
}

fn reply(frame: CoreFrame) -> BusResponse {
    BusResponse::RemoteCoreReply {
        frame,
        node_revision: "rev".into(),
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

/// Run `kleya space mount` with a daemon that refuses the first `refusals` grants, and do
/// `between` before each refusal. Returns the grants too.
async fn mount<F: std::future::Future<Output = ()>>(
    bench: &Bench,
    member: &Member,
    refusals: usize,
    between: impl Fn() -> F,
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
                SpaceIpcRequest::EnrollInfo { .. } => member.enroll_info(),
                SpaceIpcRequest::AttachGrant {
                    grant, lease_mode, ..
                } => {
                    // An operator's machine is often offline.
                    assert_eq!(lease_mode, Some(LeaseMode::Optimistic));
                    grants.push(*grant);
                    if grants.len() > refusals {
                        SpaceIpcResponse::Ok
                    } else {
                        between().await;
                        refused()
                    }
                }
                other => panic!("unexpected request {other:?}"),
            };
            write_frame(&mut stream, &answer).await.unwrap();
        }
    };
    let mountpoint = machine.path("mount").display().to_string();
    let args = ["mount", "alpha", "--mountpoint", &mountpoint];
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

/// Run a command that attaches the Space on a Node, whose `kleyad` answers `started` to the
/// request to start the daemon and serves nothing but the attachment. Returns what the Node was
/// asked, in order, and the lease modes that it was given.
async fn attach_on_node(
    started: CoreFrame,
    args: &[&str],
) -> (Out, Vec<&'static str>, Vec<Option<LeaseMode>>) {
    let bench = Bench::new().await;
    let (machine, member) = (&bench.machine, bench.member().await);
    machine.bind("box-1", &member, HostBindingState::Paired);
    let listener = PrivateUnixListener::bind(machine.path("run").join(KLEYAD_SOCKET_NAME));
    let listener = listener.unwrap();
    let (mut asked, mut modes) = (Vec::new(), Vec::new());
    let kleyad = async {
        loop {
            let mut stream = listener.accept().await;
            let _hello: BusHello = read_frame(&mut stream).await.unwrap();
            while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
                let BusRequest::RemoteCoreRequest { frame, .. } = request else {
                    panic!("unexpected request {request:?}");
                };
                let answer = match frame {
                    CoreFrame::EnableCapability { instance, .. } => {
                        assert_eq!(instance, "alpha");
                        asked.push("start");
                        reply(started.clone())
                    }
                    CoreFrame::CapabilityControl { payload_b64, .. } => {
                        let payload = B64.decode(payload_b64).unwrap();
                        match serde_json::from_slice(&payload).unwrap() {
                            SpaceIpcRequest::EnrollInfo { .. } => {
                                asked.push("enroll");
                                said(&member.enroll_info())
                            }
                            SpaceIpcRequest::AttachGrant { lease_mode, .. } => {
                                asked.push("attach");
                                modes.push(lease_mode);
                                said(&SpaceIpcResponse::Ok)
                            }
                            other => panic!("unexpected request {other:?}"),
                        }
                    }
                    // The program that a harness runs is not started here.
                    CoreFrame::Park => {
                        asked.push("run");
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
    (out, asked, modes)
}

const ATTACH: [&str; 5] = ["space", "attach", "alpha", "--node", "box-1"];

#[tokio::test(flavor = "multi_thread")]
async fn the_node_starts_the_daemon_before_it_gets_a_grant() {
    let (out, asked, modes) = attach_on_node(CoreFrame::Ok, &ATTACH).await;
    out.exits(0);
    assert_eq!(asked, ["start", "enroll", "attach"]);
    // A Node that loses its network is usually about to be replaced.
    assert_eq!(modes, [Some(LeaseMode::Strict)]);

    let failed = CoreFrame::Error {
        code: CoreErrorCode::Io,
        reason: "cannot restart kleya-spaced@alpha.service: a reason".into(),
    };
    let (out, asked, _) = attach_on_node(failed, &ATTACH).await;
    let out = out.exits(74);
    assert!(out.stderr.contains("kleya-spaced@alpha.service: a reason"));
    assert_eq!(asked, ["start"]);
}

/// It leaves a workspace that the Node holds in its mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_harness_attaches_without_a_lease_mode() {
    let args = ["node", "harness", "box-1", "--space", "alpha", "--", "true"];
    let (_, asked, modes) = attach_on_node(CoreFrame::Ok, &args).await;
    assert_eq!(asked, ["start", "enroll", "attach", "run"]);
    assert_eq!(modes, [None]);
}
