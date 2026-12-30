//! `kleya node revoke` against a scripted and a real local `kleyad`.

#![allow(missing_docs, clippy::unwrap_used)]

mod own_config;

use kleya_cli::{bindings::BindingStore, envelope::NodeRevocation};
use kleya_core::{
    remote::Enrollment, AlpnName, Blake3Digest, IrohEndpointId, JsonData, PluginName,
};
use kleya_ipc::{
    read_frame, write_frame, BusErrorCode, BusHello, BusRequest, BusResponse, CoreErrorCode,
    CoreFrame, HostBinding, HostBindingState, NodeKind, PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use rustix::process::{kill_process, Pid, Signal};
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::Arc,
    time::Duration,
};

const NODE: &str = "box-1";
const REVOKED_LINE: &str = "revoked node 'box-1' (closed 2 sessions)\n";
const BOTH_LINES: &str =
    "revoked node 'box-1' (closed 2 sessions)\nnode acknowledged the revocation\n";
const HINT: &str = "for each Space, run: kleya space revoke <space> --node box-1";

fn digest(c: char) -> Blake3Digest {
    Blake3Digest::new(c.to_string().repeat(64)).unwrap()
}

fn endpoint(c: char) -> IrohEndpointId {
    IrohEndpointId::new(c.to_string().repeat(64)).unwrap()
}

fn paired() -> HostBinding {
    HostBinding {
        node_kind: NodeKind::BareMetal,
        provider: PluginName::new("manual").unwrap(),
        scope: "lab".into(),
        host_id: NODE.into(),
        nonce: digest('1'),
        delivery_key: None,
        controller: endpoint('a'),
        node_endpoint: Some(endpoint('b')),
        node_pqc: Some(digest('2')),
        pairing_key: Some(digest('3')),
        enrollment: Enrollment::Fingerprint,
        state: HostBindingState::Paired,
        revoke_acknowledged: false,
    }
}

fn pending() -> HostBinding {
    HostBinding {
        node_endpoint: None,
        node_pqc: None,
        pairing_key: None,
        state: HostBindingState::Pending,
        ..paired()
    }
}

fn revoked(acknowledged: bool) -> HostBinding {
    HostBinding {
        state: HostBindingState::Revoked,
        revoke_acknowledged: acknowledged,
        ..paired()
    }
}

/// A user with one binding and one configured Space.
struct User {
    tmp: tempfile::TempDir,
    store: BindingStore,
}

impl User {
    fn with(binding: &HostBinding) -> Self {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let config = format!("[capabilities]\nbin_dir = \"{}\"\n", bin.display());
        fs::write(tmp.path().join("config.toml"), config).unwrap();
        let store = BindingStore::open_at(tmp.path().join("bindings")).unwrap();
        store.save(binding, None).unwrap();
        let user = Self { tmp, store };
        kleya_ipc::ensure_private_dir(&user.path("spaces")).unwrap();
        fs::write(user.path("spaces/demo.json"), b"{}").unwrap();
        user
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn kleya(&self, args: &[&str]) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_kleya"));
        cmd.env("HOME", self.tmp.path())
            .env("KLEYA_RUNTIME_DIR", self.path("run"))
            .env("KLEYA_BINDINGS_DIR", self.path("bindings"))
            .env("KLEYA_SPACES_DIR", self.path("spaces"))
            .arg("--config")
            .arg(self.path("config.toml"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn stored(&self) -> HostBinding {
        self.store.resolve(NODE).unwrap().unwrap()
    }
}

/// Run `kleya node revoke` while the local `kleyad` gives the answers of `script` in turn.
async fn revoke(user: &User, extra: &[&str], script: Vec<BusResponse>) -> Output {
    let listener = PrivateUnixListener::bind(user.path("run").join(KLEYAD_SOCKET_NAME)).unwrap();
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await;
        let _hello: BusHello = read_frame(&mut stream).await.unwrap();
        let mut script = script.into_iter();
        let mut asked = 0;
        while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
            match (asked, request) {
                (0, BusRequest::RevokeHost { .. }) => {}
                (1, BusRequest::RemoteCoreRequest { binding, frame, .. }) => {
                    assert_eq!(frame, CoreFrame::Revoke);
                    assert_eq!(binding.state, HostBindingState::Revoked);
                }
                (_, other) => unreachable!("unexpected request {other:?}"),
            }
            asked += 1;
            let answer = script.next().unwrap();
            write_frame(&mut stream, &answer).await.unwrap();
        }
        assert_eq!(script.next(), None, "answers left");
    });
    let args = [&["node", "revoke", NODE], extra].concat();
    let out = user.kleya(&args).output().await.unwrap();
    server.await.unwrap();
    out
}

fn text(bytes: &[u8]) -> String {
    own_config::without_config(std::str::from_utf8(bytes).unwrap())
}

fn confirmed(binding: HostBinding) -> BusResponse {
    BusResponse::HostRevoked {
        binding: Box::new(binding),
        closed_sessions: 2,
    }
}

fn told(frame: CoreFrame, binding: HostBinding) -> BusResponse {
    BusResponse::RemoteCoreReply {
        frame,
        node_revision: "rev".into(),
        binding: Some(Box::new(binding)),
    }
}

fn disk_full() -> CoreFrame {
    CoreFrame::Error {
        code: CoreErrorCode::Io,
        reason: "disk full".into(),
    }
}

fn fails(code: BusErrorCode, reason: &str) -> BusResponse {
    BusResponse::Error {
        code,
        reason: reason.into(),
    }
}

struct Case {
    script: Vec<BusResponse>,
    code: i32,
    stdout: &'static str,
    stderr: &'static [&'static str],
    stored: HostBinding,
}

#[tokio::test]
async fn each_outcome_has_its_lines_exit_code_and_stored_binding() {
    let retry: &[&str] = &["disk full", "no longer trusts", "kleya node revoke box-1"];
    let cases = [
        Case {
            script: vec![
                confirmed(revoked(false)),
                told(CoreFrame::Ok, revoked(true)),
            ],
            code: 0,
            stdout: BOTH_LINES,
            stderr: &[],
            stored: revoked(true),
        },
        // Acknowledged earlier: nobody is told again.
        Case {
            script: vec![confirmed(revoked(true))],
            code: 0,
            stdout: BOTH_LINES,
            stderr: &[],
            stored: revoked(true),
        },
        Case {
            script: vec![confirmed(revoked(false)), told(disk_full(), revoked(false))],
            code: 76,
            stdout: REVOKED_LINE,
            stderr: retry,
            stored: revoked(false),
        },
        Case {
            script: vec![
                confirmed(revoked(false)),
                fails(BusErrorCode::Io, "disk full"),
            ],
            code: 76,
            stdout: REVOKED_LINE,
            stderr: retry,
            stored: revoked(false),
        },
        Case {
            script: vec![fails(BusErrorCode::Io, "read-only")],
            code: 74,
            stdout: "",
            stderr: &["did not confirm", "read-only", "kleya daemon stop"],
            stored: revoked(false),
        },
    ];
    for case in cases {
        let user = User::with(&paired());
        let out = revoke(&user, &[], case.script).await;
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(case.code), "{stderr}");
        assert_eq!(text(&out.stdout), case.stdout, "{stderr}");
        for part in case.stderr.iter().chain([&HINT]) {
            assert!(stderr.contains(part), "no '{part}' in {stderr}");
        }
        // Only a Node that was not told lets them go on.
        assert_eq!(
            stderr.contains("may go on with the secrets"),
            case.code == 76
        );
        assert_eq!(user.stored(), case.stored);
    }
}

#[tokio::test]
async fn json_is_one_document_and_only_for_a_complete_local_revocation() {
    let expected = |reason: Option<&str>| NodeRevocation {
        host_id: NODE.into(),
        node_endpoint: endpoint('b'),
        closed_sessions: 2,
        node_acknowledged: reason.is_none(),
        reason: reason.map(str::to_owned),
        spaces: None,
    };
    for (answer, code, reason) in [
        (told(CoreFrame::Ok, revoked(true)), 0, None),
        (told(disk_full(), revoked(false)), 76, Some("disk full")),
        // The schema wants a reason, which a Node need not give.
        (fails(BusErrorCode::Stale, ""), 76, Some("no reason given")),
    ] {
        let user = User::with(&paired());
        let script = vec![confirmed(revoked(false)), answer];
        let out = revoke(&user, &["--json"], script).await;
        assert_eq!(out.status.code(), Some(code), "{}", text(&out.stderr));
        let document: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let wanted = serde_json::to_value(JsonData::new(&expected(reason))).unwrap();
        assert_eq!(document, wanted);
    }
    let user = User::with(&paired());
    let script = vec![fails(BusErrorCode::Io, "read-only")];
    let out = revoke(&user, &["--json"], script).await;
    assert_eq!(out.status.code(), Some(74));
    assert_eq!(text(&out.stdout), "");
}

#[tokio::test]
async fn pending_node_is_not_revoked_unless_kleyad_has_paired_it() {
    let user = User::with(&pending());
    let script = vec![fails(BusErrorCode::Invalid, "never paired")];
    let out = revoke(&user, &[], script).await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert_eq!(text(&out.stdout), "");
    assert!(!stderr.contains(HINT), "{stderr}");
    assert_eq!(user.stored(), pending());

    // The answer to the enrollment was lost, so only kleyad knows that the Node is paired.
    let script = vec![confirmed(revoked(true))];
    let out = revoke(&user, &[], script).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(user.stored(), revoked(true));
}

#[tokio::test]
async fn binding_store_failure_does_not_stop_the_revocation_in_kleyad() {
    let user = User::with(&paired());
    // It cannot be told which machine this one belongs to.
    fs::write(user.path("bindings/broken.json"), b"{").unwrap();
    let out = revoke(&user, &[], vec![confirmed(revoked(false))]).await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(74), "{stderr}");
    assert_eq!(text(&out.stdout), REVOKED_LINE);
    for part in ["could not be stored", HINT] {
        assert!(stderr.contains(part), "no '{part}' in {stderr}");
    }
    // The sessions are closed, so there is nothing for `kleya daemon stop` to do.
    assert!(!stderr.contains("daemon stop"), "{stderr}");
    assert_eq!(user.stored(), revoked(false));
}

#[tokio::test]
async fn interrupt_ends_the_notice_but_not_the_local_step() {
    for during_notice in [false, true] {
        let user = User::with(&paired());
        let socket = user.path("run").join(KLEYAD_SOCKET_NAME);
        let listener = PrivateUnixListener::bind(socket).unwrap();
        let child = user.kleya(&["node", "revoke", NODE]).spawn().unwrap();
        let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap()).unwrap();
        let interrupt = async || {
            kill_process(pid, Signal::INT).unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let mut stream = listener.accept().await;
        let _hello: BusHello = read_frame(&mut stream).await.unwrap();
        let first: BusRequest = read_frame(&mut stream).await.unwrap();
        assert!(matches!(first, BusRequest::RevokeHost { .. }));
        if !during_notice {
            interrupt().await;
        }
        let answer = confirmed(revoked(false));
        write_frame(&mut stream, &answer).await.unwrap();
        if during_notice {
            let _notice: BusRequest = read_frame(&mut stream).await.unwrap();
            interrupt().await;
        }
        let limit = Duration::from_secs(10);
        let out = tokio::time::timeout(limit, child.wait_with_output()).await;
        let out = out.unwrap().unwrap();
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(76), "{stderr}");
        assert_eq!(text(&out.stdout), REVOKED_LINE);
        assert!(stderr.contains("interrupted"), "{stderr}");
        assert_eq!(user.stored(), revoked(false));
    }
}

/// There is no `kleyad` and no plugin here, so a command that looked for one would say so.
#[tokio::test]
async fn revoked_handle_is_refused_before_anything_is_contacted() {
    let user = User::with(&revoked(false));
    let fingerprint = "f".repeat(64);
    for args in [
        &["connect", NODE][..],
        &["node", "exec", NODE, "--", "true"],
        &["node", "update", NODE],
        &["node", "enroll", NODE, "--fingerprint", &fingerprint],
        &["cap", "list", "--node", NODE],
        &["cap", "enable", "nodes", "--node", NODE],
        &["cap", "disable", "nodes", "--node", NODE],
        &["cap", "update", "nodes", "--node", NODE],
        &["space", "attach", "demo", "--node", NODE],
        &["space", "creds", "revoke", "demo", "--node", NODE],
    ] {
        let out = user.kleya(args).output().await.unwrap();
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(
            stderr.contains("has been revoked on this host"),
            "{args:?}: {stderr}"
        );
        assert_eq!(text(&out.stdout), "");
    }
}

#[tokio::test]
async fn kleyad_that_does_not_start_is_reported_with_its_exit_status() {
    let user = User::with(&paired());
    let kleyad = user.path("bin/kleyad");
    fs::write(&kleyad, "#!/bin/sh\nexit 3\n").unwrap();
    fs::set_permissions(&kleyad, fs::Permissions::from_mode(0o700)).unwrap();
    for args in [
        &["cap", "list", "--node", NODE][..],
        &["node", "revoke", NODE],
    ] {
        let out = user.kleya(args).output().await.unwrap();
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(74), "{stderr}");
        for part in ["exit status: 3", "kleyad serve"] {
            assert!(stderr.contains(part), "no '{part}' in {stderr}");
        }
    }
    assert_eq!(user.stored(), revoked(false));
}

/// Run `kleya node revoke --json` for a Node that is not there, with a real local `kleyad`
/// whose trust record is at the path that `prepare` gets.
async fn revoke_absent_node(user: &User, prepare: impl Fn(&Path)) -> Output {
    use kleya_daemon::core_session::DaemonCoreHandler;
    use kleya_net::{identity, router, transport};

    let id = Arc::new(identity::HostIdentity::generate_ephemeral().unwrap());
    let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
    let bound = transport::bind_endpoint(id.transport.clone(), alpns, true).await;
    let endpoint = bound.unwrap();
    let bus = router::BusRouter::new(endpoint.clone(), id, "rev".into());
    let handler = DaemonCoreHandler::new(user.path("state"));
    let record = handler.binding_path(&user.stored());
    prepare(&record);
    let run = user.path("run");
    let server = router::BusServer::bind(&run, Arc::new(bus), Some(Arc::new(handler))).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let serving = tokio::spawn(server.run(cancel.clone()));
    let mut kleya = user.kleya(&["node", "revoke", NODE, "--json"]);
    let out = kleya.output().await.unwrap();
    cancel.cancel();
    let _ = serving.await;
    transport::close_endpoint(&endpoint).await;
    out
}

/// A paired binding of a Node that exists nowhere.
fn absent() -> HostBinding {
    let node = kleya_net::identity::HostIdentity::generate_ephemeral().unwrap();
    HostBinding {
        node_endpoint: Some(node.endpoint_id()),
        node_pqc: Some(node.pqc_digest()),
        ..paired()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn absent_node_is_revoked_and_reported_as_unacknowledged() {
    let user = User::with(&absent());
    let started = std::time::Instant::now();
    let out = revoke_absent_node(&user, |_| {}).await;
    assert_eq!(out.status.code(), Some(76), "{}", text(&out.stderr));
    assert!(started.elapsed() < Duration::from_secs(35));
    let document: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let data: NodeRevocation = serde_json::from_value(document["data"].clone()).unwrap();
    assert_eq!((data.closed_sessions, data.node_acknowledged), (0, false));
    assert!(data.reason.is_some());
    assert_eq!(user.stored().state, HostBindingState::Revoked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_that_kleyad_cannot_write_exits_with_74() {
    let user = User::with(&absent());
    let out = revoke_absent_node(&user, |record| fs::create_dir_all(record).unwrap()).await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(74), "{stderr}");
    assert_eq!(text(&out.stdout), "");
    assert!(stderr.contains("did not confirm"), "{stderr}");
}
