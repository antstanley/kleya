//! A `kleya-spaced` of another build than `kleya`, on this host and on a Node.

use super::{
    hosts::{not_attached, reply, FakeNode},
    revoke,
    store_move::at,
    Bench, Machine, Out,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_cli::bus::LOCAL_REVISION;
use kleya_core::{AlpnName, CapabilityName, IpcVersion};
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, CoreFrame, HostBindingState, PrivateUnixListener,
    KLEYAD_SOCKET_NAME,
};
use serde_json::{json, Value};
use space_core::model::StoreMoveState;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{net::UnixStream, task::JoinSet};

const OTHER: &str = "33804d0e7f58";
const UNKNOWN: &str = "invalid SpaceIpcRequest JSON: unknown variant `later`, expected one of";
const RELEASE: [&str; 4] = ["ws", "release", "alpha", "main"];
/// On this host, and with a Node whose first answer is about its Space.
const FROM_NODE: [&str; 5] = ["creds", "revoke", "alpha", "--node", "box-1"];

fn socket(machine: &Machine) -> PathBuf {
    let spaces = CapabilityName::new("spaces").unwrap();
    capability_socket_path(&machine.path("run"), &spaces, "alpha").unwrap()
}

fn invalid(reason: &str) -> Value {
    json!({"kind": "error", "code": "invalid", "reason": reason})
}

/// An answer that this `kleya` does not know yet.
fn unreadable() -> Value {
    json!({"kind": "later", "field": "forged"})
}

/// What a `kleyad` says about the builds of the daemons that it has.
#[derive(Debug, Clone, Copy)]
enum Listed {
    /// The daemon of `alpha` is of this build.
    Build(&'static str),
    /// There is only that of another Space, which is of another build.
    Sibling,
    /// It does not answer.
    Silent,
}

impl Listed {
    fn capabilities(self, socket: &str) -> Vec<CapabilityDescriptor> {
        let (instance, revision) = match self {
            Self::Build(revision) => ("alpha", revision),
            Self::Sibling | Self::Silent => ("beta", OTHER),
        };
        vec![CapabilityDescriptor {
            capability: CapabilityName::new("spaces").unwrap(),
            instance: instance.into(),
            alpn: AlpnName::new("kleya/space/1").unwrap(),
            route_key: None,
            auth_policy: CapabilityAuthPolicy::CapabilityE2e,
            control_socket: socket.into(),
            revision: revision.into(),
            ipc_version: IpcVersion::V1,
        }]
    }
}

/// The daemons of one host, and those of its Node `box-1`, until [`Daemons::stop`].
struct Daemons {
    tasks: JoinSet<()>,
    /// How often somebody has asked for builds.
    lookups: Arc<AtomicUsize>,
}

impl Daemons {
    /// `kleya-spaced` gives `answer` to every request, here and on the Node.
    fn start(machine: &Machine, answer: &Value, listed: Option<Listed>) -> Self {
        Self::start_after(machine, None, answer, listed)
    }

    /// The same after a `first` answer of the daemon on this host.
    fn start_after(
        machine: &Machine,
        first: Option<Value>,
        answer: &Value,
        listed: Option<Listed>,
    ) -> Self {
        let mut tasks = JoinSet::new();
        let lookups = Arc::new(AtomicUsize::new(0));
        let spaced = PrivateUnixListener::bind(socket(machine)).unwrap();
        let (mut first, told) = (first, answer.clone());
        tasks.spawn(async move {
            loop {
                let mut stream = spaced.accept().await;
                let _request: Value = read_frame(&mut stream).await.unwrap();
                let told = first.take().unwrap_or_else(|| told.clone());
                write_frame(&mut stream, &told).await.unwrap();
            }
        });
        if let Some(listed) = listed {
            let path = machine.path("run").join(KLEYAD_SOCKET_NAME);
            let kleyad = PrivateUnixListener::bind(path).unwrap();
            let capabilities = listed.capabilities(socket(machine).to_str().unwrap());
            let payload_b64 = B64.encode(answer.to_string());
            let count = Arc::clone(&lookups);
            tasks.spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    let stream = kleyad.accept().await;
                    let node = (listed, capabilities.clone(), payload_b64.clone());
                    // `kleya` can have several at once.
                    connections.spawn(serve_kleyad(stream, node, Arc::clone(&count)));
                }
            });
        }
        Self { tasks, lookups }
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }

    /// End them before others take their sockets, which they remove at their end.
    async fn stop(mut self) {
        while let Some(ended) = self.tasks.try_join_next() {
            ended.unwrap();
        }
        self.tasks.shutdown().await;
    }
}

/// Be `kleyad` for one connection. The Node says `payload_b64` for its `kleya-spaced`.
async fn serve_kleyad(
    mut stream: UnixStream,
    (listed, capabilities, payload_b64): (Listed, Vec<CapabilityDescriptor>, String),
    lookups: Arc<AtomicUsize>,
) {
    let _hello: BusHello = read_frame(&mut stream).await.unwrap();
    while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
        let capabilities = capabilities.clone();
        let answer = match request {
            BusRequest::RemoteCoreRequest {
                frame: CoreFrame::CapabilityControl { .. },
                ..
            } => {
                let payload_b64 = payload_b64.clone();
                reply(CoreFrame::CapabilityControlReply { payload_b64 })
            }
            BusRequest::ListCapabilities => {
                lookups.fetch_add(1, Ordering::SeqCst);
                BusResponse::Capabilities { capabilities }
            }
            BusRequest::RemoteCoreRequest {
                frame: CoreFrame::ListCapabilities,
                ..
            } => {
                lookups.fetch_add(1, Ordering::SeqCst);
                reply(CoreFrame::Capabilities { capabilities })
            }
            BusRequest::RemoteCoreRequest {
                frame: CoreFrame::EnableCapability { .. },
                ..
            } => reply(CoreFrame::Ok),
            other => panic!("unexpected request {other:?}"),
        };
        let is_lookup = !matches!(
            answer,
            BusResponse::RemoteCoreReply {
                frame: CoreFrame::CapabilityControlReply { .. },
                ..
            }
        );
        if is_lookup && matches!(listed, Listed::Silent) {
            continue;
        }
        write_frame(&mut stream, &answer).await.unwrap();
    }
}

fn names_both(out: &Out) -> bool {
    let builds = format!("is of build {OTHER} and this kleya is {LOCAL_REVISION}, and");
    out.stderr.contains(&builds)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_between_two_builds_names_both_and_what_helps() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    let machine = &bench.machine;
    machine.bind("box-1", &member, HostBindingState::Paired);
    let here = "To give it the new one: kleya space unmount alpha, then kleya space mount alpha";
    let there = "To give it the new one: `kleya cap update spaces --node box-1`, then";
    for (args, helps) in [(&RELEASE[..], here), (&FROM_NODE, there)] {
        for (answer, says) in [
            (invalid(UNKNOWN), "The Space stays as it is."),
            (unreadable(), "what was asked may have been done."),
        ] {
            let daemons = Daemons::start(machine, &answer, Some(Listed::Build(OTHER)));
            let out = machine.run(args).await.exits(74);
            assert!(names_both(&out), "{out:?}");
            assert!(out.stderr.contains(says), "{out:?}");
            assert!(out.stderr.contains(helps), "{out:?}");
            assert!(!out.stderr.contains("SpaceIpc"), "{out:?}");
            assert_eq!((out.stdout.as_str(), daemons.lookups()), ("", 1));
            daemons.stop().await;
        }
    }
}

/// Then nothing says that the build is the cause.
#[tokio::test(flavor = "multi_thread")]
async fn another_failure_keeps_its_text_and_its_exit_code() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    let machine = &bench.machine;
    machine.bind("box-1", &member, HostBindingState::Paired);
    let other = Some(Listed::Build(OTHER));
    let same = Some(Listed::Build(LOCAL_REVISION));
    let broken = "sent an invalid SpaceIpcResponse";
    for args in [&RELEASE[..], &FROM_NODE] {
        // The last number says how often the build is looked up.
        for (answer, listed, code, says, lookups) in [
            (
                invalid("it is not attached"),
                other,
                2,
                "it is not attached",
                0,
            ),
            (invalid(UNKNOWN), same, 2, UNKNOWN, 1),
            (unreadable(), same, 74, broken, 1),
            (invalid(UNKNOWN), Some(Listed::Sibling), 2, UNKNOWN, 1),
        ] {
            let daemons = Daemons::start(machine, &answer, listed);
            let out = machine.run(args).await.exits(code);
            assert!(out.stderr.contains(says) && !names_both(&out), "{out:?}");
            assert_eq!(daemons.lookups(), lookups, "{out:?}");
            daemons.stop().await;
        }
    }
    // Without a `kleyad`, none is started to ask it.
    let _daemons = Daemons::start(machine, &invalid(UNKNOWN), None);
    let out = machine.run(&RELEASE).await.exits(2);
    assert!(out.stderr.contains(UNKNOWN), "{out:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kleyad_that_does_not_answer_holds_up_the_error_for_a_moment_only() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    let machine = &bench.machine;
    machine.bind("box-1", &member, HostBindingState::Paired);
    for args in [&RELEASE[..], &FROM_NODE] {
        let daemons = Daemons::start(machine, &invalid(UNKNOWN), Some(Listed::Silent));
        let limit = Duration::from_secs(20);
        let out = tokio::time::timeout(limit, machine.run(args)).await;
        let out = out.unwrap().exits(2);
        assert!(out.stderr.contains(UNKNOWN), "{out:?}");
        assert_eq!(daemons.lookups(), 1);
        daemons.stop().await;
    }
}

/// A Node cannot mount a Space by itself, so the owner has to do it.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_was_given_the_space_names_the_commands_of_its_owner() {
    let bench = Bench::new().await;
    let host = bench.new_host();
    let _daemons = Daemons::start(&host, &invalid(UNKNOWN), Some(Listed::Build(OTHER)));
    let out = host.run(&RELEASE).await.exits(74);
    assert!(names_both(&out), "{out:?}");
    let owner = "run on the machine of its owner: `kleya cap update spaces --node <NODE>`";
    assert!(out.stderr.contains(owner), "{out:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_that_go_another_way_to_the_daemon_name_both_builds_too() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    let payload = machine.path("payload");
    std::fs::write(&payload, "tree").unwrap();
    let sign = [
        "space",
        "sign-commit",
        "-Y",
        "sign",
        "--space",
        "alpha",
        "--ws",
        "main",
        "-n",
        "git",
        "-f",
        "key",
        payload.to_str().unwrap(),
    ];
    for args in [&["cap", "disable", "spaces"][..], &sign] {
        let listed = Some(Listed::Build(OTHER));
        let daemons = Daemons::start(machine, &invalid(UNKNOWN), listed);
        let done = machine.kleya(args).output().await.unwrap();
        let stderr = String::from_utf8(done.stderr).unwrap();
        let out = Out::new(done.status.code(), String::new(), stderr).exits(74);
        assert!(names_both(&out), "{args:?}: {out:?}");
        daemons.stop().await;
    }
}

/// A change of the access record is in force, whether or not a host understands the notice.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_does_not_understand_a_notice_is_named_with_its_build() {
    let bench = Bench::new().await;
    let (node, gone) = (bench.member().await, bench.member().await);
    let machine = &bench.machine;
    machine.bind("box-1", &node, HostBindingState::Paired);
    for answer in [invalid(UNKNOWN), unreadable()] {
        let daemons = Daemons::start(machine, &answer, Some(Listed::Build(OTHER)));
        let out = machine.run(&revoke(&gone.endpoint.to_hex())).await.exits(1);
        for host in ["this host", "node 'box-1'"] {
            let says = format!("{host} does not follow the new access record: kleya-spaced of");
            assert!(out.stderr.contains(&says), "{out:?}");
        }
        assert_eq!(out.stderr.matches(OTHER).count(), 2, "{out:?}");
        daemons.stop().await;
    }
}

/// The attach goes on without the status, as with any other Node that does not tell it.
#[tokio::test(flavor = "multi_thread")]
async fn an_attach_goes_on_with_a_node_whose_status_cannot_be_read() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    let attach = [
        "space", "attach", "alpha", "--node", "box-1", "--ws", "main",
    ];
    let payload_b64 = B64.encode(unreadable().to_string());
    let unread = reply(CoreFrame::CapabilityControlReply { payload_b64 });
    let mut node = FakeNode::new(unread);
    node.listed = Listed::Build(OTHER).capabilities("/run/kleya/alpha.sock");
    let (out, asked) = node.run(&bench, &member, &attach).await;
    let out = out.exits(0);
    assert!(names_both(&out) && out.stderr.contains("so it gets a new grant"));
    assert_eq!(asked.grants.len(), 1);
}

/// The reason is not hidden, and the daemon of this host is not taken for that of the Node.
#[tokio::test(flavor = "multi_thread")]
async fn an_attach_says_why_the_daemon_does_not_enroll() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    let machine = &bench.machine;
    machine.bind("box-1", &member, HostBindingState::Paired);
    let attach = ["attach", "alpha", "--node", "box-1", "--ws", "main"];
    let same = Listed::Build(LOCAL_REVISION);
    // The build is looked up for the status and for the enrollment.
    for (reason, listed, code, lookups) in [
        ("no identity", Listed::Build(OTHER), 2, 0),
        (UNKNOWN, same, 2, 2),
        (UNKNOWN, Listed::Build(OTHER), 74, 2),
    ] {
        let daemons = Daemons::start(machine, &invalid(reason), Some(listed));
        let out = machine.run(&attach).await.exits(code);
        assert_eq!(names_both(&out), code == 74, "{out:?}");
        assert!(code == 74 || out.stderr.contains(reason), "{out:?}");
        assert!(!out.stderr.contains("expected EnrollInfo"), "{out:?}");
        assert_eq!(daemons.lookups(), lookups, "{out:?}");
        daemons.stop().await;
    }
}

/// `kleya node update` does not send `kleya-spaced`, so it would change nothing here.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_whose_daemon_makes_no_copies_is_told_how_to_get_one_that_does() {
    let bench = Bench::new().await;
    let member = bench.member().await;
    assert_eq!(member.mount_support, None);
    let attach = ["space", "attach", "alpha", "--node", "box-1", "--copy"];
    let args = [&attach[..], &["--ws", "main"]].concat();
    let (out, asked) = FakeNode::new(not_attached())
        .run(&bench, &member, &args)
        .await;
    let out = out.exits(2);
    assert_eq!(asked.grants.len(), 0);
    for command in [
        "`kleya cap update spaces --node box-1`",
        "`kleya node exec box-1 -- kleya space unmount alpha`, and repeat the command",
    ] {
        assert!(out.stderr.contains(command), "{out:?}");
    }
    // An attach in between would mount the Space, and a mount does not become a copy.
    for wrong in ["node update", "space attach"] {
        assert!(!out.stderr.contains(wrong), "{out:?}");
    }
}

/// The user hears both: which builds these are, and that no edit is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_whose_state_cannot_be_read_says_that_one_store_counts() {
    let bench = Bench::new().await;
    let machine = &bench.machine;
    let begun = serde_json::to_value(at(StoreMoveState::Comparing, None)).unwrap();
    let listed = Some(Listed::Build(OTHER));
    let _daemons = Daemons::start_after(machine, Some(begun), &unreadable(), listed);
    let out = machine.run(&["store", "move", "alpha"]).await.exits(74);
    assert!(names_both(&out), "{out:?}");
    assert!(
        out.stderr.contains("one whole local store counts"),
        "{out:?}"
    );
}
