//! Text that another host, plugin or daemon chose, on the operator's terminal.
//!
//! Scripted peers put every character that Kleya escapes into every text they may send.

pub mod streams;

use super::{
    kleya_bin, lease_plan, node_answers, plan_reply, run_node_update, save_paired_binding,
    setup_env_dir, write_exec, RecoverHost, ELF, UPDATED_NODE,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::display_text::is_unsafe;
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, BusErrorCode, BusHello, BusRequest,
    BusResponse, CapabilityAuthPolicy, CapabilityDescriptor, CoreErrorCode, CoreFrame,
    PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use serde_json::{json, Value};
use space_core::model::{
    worker::{PlanSource, RecordFailureReason, WorkerResponse},
    AuthorIdentity, Blake3Digest as SpaceDigest, DurabilityStatus, SharedPublicationState,
    SharedPublicationStatus, SpaceId, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse,
    SpaceName, WorkspaceDurability, WorkspaceFlushState, WorkspaceName,
};
use std::{
    fs,
    io::pipe,
    path::PathBuf,
    process::{Command, Output, Stdio},
    time::Duration,
};

/// Text in several languages that has to arrive unchanged: with a direction mark, a zero-width
/// non-joiner and a joined emoji.
const READABLE: &str = "שלום مرحبا\u{200f} می\u{200c}خواهم नमस्ते 日本語 👩\u{200d}💻";

/// `READABLE`, a backslash and every unsafe character but NUL, which a scope may not have.
pub fn hostile() -> String {
    let unsafe_characters = ('\u{1}'..='\u{2100}').filter(|c| is_unsafe(*c));
    format!("{READABLE}\\{}end", unsafe_characters.collect::<String>())
}

/// The part of [`hostile`] that is not a control character.
fn reordering() -> String {
    hostile().replace(char::is_control, "")
}

/// Check that nothing but line feeds and the tabs of a list can move the cursor.
#[track_caller]
pub fn assert_safe(shown: &str) {
    let moved = |c: char| is_unsafe(c) && !matches!(c, '\n' | '\t');
    assert_eq!(shown.chars().find(|c| moved(*c)), None, "{shown:?}");
}

/// Check that `shown` has [`hostile`] in it, readable and escaped.
#[track_caller]
pub fn assert_escaped(shown: &str) {
    assert_safe(shown);
    assert!(shown.contains(READABLE), "{shown}");
    for escape in ["\\t\\n", "\\r", "\\u001b", "\\u009b", "\\u202e", "\\u2066"] {
        assert!(shown.contains(escape), "no {escape}: {shown}");
    }
}

pub struct Host {
    pub tmp: tempfile::TempDir,
    pub bin_dir: PathBuf,
    pub run_dir: PathBuf,
    cfg_path: PathBuf,
}

/// Exit code, stdout and stderr.
type Shown = (i32, String, String);

fn shown(output: Output) -> Shown {
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

impl Host {
    pub fn new() -> Self {
        let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
        save_paired_binding(&tmp.path().join("bindings"));
        Self {
            tmp,
            bin_dir,
            run_dir,
            cfg_path,
        }
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(kleya_bin());
        command
            .env("HOME", self.tmp.path())
            .env("KLEYA_RUNTIME_DIR", &self.run_dir)
            .env("KLEYA_BINDINGS_DIR", self.tmp.path().join("bindings"))
            .env("KLEYA_SPACES_DIR", self.tmp.path().join("spaces"))
            .arg("--config")
            .arg(&self.cfg_path)
            .args(args)
            .stdin(Stdio::null());
        command
    }

    /// Let the compute provider `mock` answer every request with `reply`.
    pub fn provider(&self, reply: &str) {
        let file = self.tmp.path().join("reply");
        fs::write(&file, format!("{reply}\n")).unwrap();
        let script = format!("while read -r _; do cat '{}'; done", file.display());
        write_exec(&self.bin_dir.join("kleya-node-mock"), &script);
    }

    /// Let `mock` settle a launch, and answer it with `reply`.
    fn launch_ends_with(&self, reply: &str) {
        let script = format!(
            "{}read -r _; printf '%s\\n' '{reply}'",
            super::settles("fingerprint")
        );
        write_exec(&self.bin_dir.join("kleya-node-mock"), &script);
    }

    fn ask_provider(&self, args: &[&str]) -> Shown {
        let args = [&["--provider", "mock"], args].concat();
        shown(self.command(&args).output().unwrap())
    }

    /// Run `kleya` while `answers` are given in turn on the socket of the local `kleyad`.
    async fn ask_kleyad(&self, answers: Vec<Value>, args: &[&str]) -> Shown {
        self.finish(self.kleyad(answers), self.command(args)).await
    }

    /// The local `kleyad`, which gives `answers` in turn to one client.
    fn kleyad(&self, answers: Vec<Value>) -> tokio::task::JoinHandle<()> {
        let socket = self.run_dir.join(KLEYAD_SOCKET_NAME);
        let listener = PrivateUnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let mut stream = listener.accept().await;
            let _hello: BusHello = read_frame(&mut stream).await.unwrap();
            for answer in answers {
                let _request: BusRequest = read_frame(&mut stream).await.unwrap();
                write_frame(&mut stream, &answer).await.unwrap();
            }
        })
    }

    /// Run `kleya` while the Space `demo` gives `answer` once.
    async fn ask_space(&self, answer: Value, args: &[&str]) -> Shown {
        self.finish(self.space(answer), self.command(args)).await
    }

    /// The Space `demo`, which gives `answer` once.
    fn space(&self, answer: Value) -> tokio::task::JoinHandle<()> {
        let spaces = kleya_core::CapabilityName::new("spaces").unwrap();
        let socket = capability_socket_path(&self.run_dir, &spaces, "demo").unwrap();
        let listener = PrivateUnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let mut stream = listener.accept().await;
            let _request: SpaceIpcRequest = read_frame(&mut stream).await.unwrap();
            write_frame(&mut stream, &answer).await.unwrap();
        })
    }

    async fn finish(&self, server: tokio::task::JoinHandle<()>, command: Command) -> Shown {
        let output = output_into(Stdio::piped(), command).await;
        server.await.unwrap();
        shown(output)
    }
}

/// Run `command` with this stdout. `output` of a command would replace it.
async fn output_into(stdout: Stdio, mut command: Command) -> Output {
    command.stdout(stdout).stderr(Stdio::piped());
    let child = tokio::process::Command::from(command).spawn().unwrap();
    child.wait_with_output().await.unwrap()
}

fn value(message: &impl serde::Serialize) -> Value {
    serde_json::to_value(message).unwrap()
}

#[test]
fn the_nodes_of_a_provider_stay_in_their_rows_and_columns() {
    let (host, text) = (Host::new(), hostile());
    let node = |id: &str| {
        json!({
            "provider": "mock", "scope": text, "node_id": id, "name": "dév",
            "state": "running", "managed": true, "summary": text,
            "backend": "metal", "node_kind": "bare-metal", "instance_type": "m1.large",
            "market": "spot", "started_at": "2026-12-27T08:00:00Z",
        })
    };
    let nodes = json!([node("node-1"), node("node-2")]);
    host.provider(&json!({"kind": "nodes", "id": 0, "nodes": nodes, "unread": []}).to_string());

    let (code, list, err) = host.ask_provider(&["list"]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert_escaped(&list);
    assert_eq!(list.lines().count(), 2, "{list}");
    for (row, id) in list.lines().zip(["node-1", "node-2"]) {
        let columns: Vec<_> = row.split('\t').collect();
        assert_eq!(columns.len(), 9, "{row}");
        let shown = [id, "dév", "Running", "metal", "m1.large", "spot"];
        assert_eq!(columns[..6], shown);
        assert_eq!(columns[7..], ["2026-12-27T08:00:00Z", "-"]);
    }

    let (code, document, _) = host.ask_provider(&["list", "--json"]);
    assert_eq!(code, 0);
    assert_escaped(&document);
    assert!(!document.contains('\t'));
    let document: Value = serde_json::from_str(&document).unwrap();
    for (item, sent) in document["items"].as_array().unwrap().iter().zip([0, 1]) {
        assert_eq!(item["summary"], nodes[sent]["summary"]);
        assert_eq!(item["scope"], text.as_str());
    }
}

#[test]
fn the_messages_of_a_provider_are_one_line_each() {
    let (host, text) = (Host::new(), hostile());
    let launch = ["launch", "--enrollment", "fingerprint", "--dry-run"];
    let launched = json!({"kind": "launched", "id": 0, "dry_run_summary": text, "node": null});
    host.launch_ends_with(&launched.to_string());
    let (code, summary, err) = host.ask_provider(&launch);
    assert_eq!((code, summary.lines().count()), (0, 1), "{summary}{err}");
    assert_escaped(&summary);

    host.provider(
        &json!({"kind": "error", "id": 0, "code": "provider", "message": text}).to_string(),
    );
    for format in ["text", "json"] {
        let (code, out, err) = host.ask_provider(&["--log-format", format, "list"]);
        assert_eq!(
            (code, out.as_str(), err.lines().count()),
            (70, "", 1),
            "{err}"
        );
        assert_escaped(&err);
        if format == "json" {
            let event: Value = serde_json::from_str(&err).unwrap();
            let error = event["fields"]["error"].as_str().unwrap();
            assert!(error.contains(&text), "{error:?}");
        }
    }
}

#[test]
fn a_malformed_reply_of_a_provider_is_an_io_error_that_does_not_quote_it() {
    let host = Host::new();
    let forged = json!({
        "provider": "mock", "scope": "forged", "node_id": "n", "name": "forged\n",
        "state": "running", "managed": true,
        "backend": "metal", "node_kind": "bare-metal",
    });
    for reply in [
        "forged".to_owned(),
        json!({"kind": "forged", "id": 0}).to_string(),
        json!({"kind": "ok", "id": 0, "forged": 1}).to_string(),
        json!({"kind": "nodes", "id": 0, "nodes": [forged], "unread": []}).to_string(),
        "x".repeat(70_000),
    ] {
        host.provider(&reply);
        let (code, out, err) = host.ask_provider(&["list"]);
        assert_eq!((code, out.as_str()), (74, ""), "{err}");
        assert!(!err.contains("forged") && !err.contains("xx"), "{err}");
        assert!(err.contains("compute provider plugin"), "{err}");
    }
}

/// A plugin that was updated alone can say what this `kleya` cannot read yet.
#[test]
fn a_state_or_field_of_a_later_plugin_names_the_update() {
    let host = Host::new();
    let node = json!({
        "provider": "mock", "scope": "lab", "node_id": "n", "state": "resting", "managed": true,
        "backend": "metal", "node_kind": "bare-metal",
    });
    for reply in [
        json!({"kind": "nodes", "id": 0, "nodes": [node], "unread": []}),
        json!({
            "kind": "error", "id": 0, "code": "not-found", "message": "none", "since": "today",
        }),
    ] {
        host.provider(&reply.to_string());
        let (code, out, err) = host.ask_provider(&["list"]);
        assert_eq!((code, out.as_str()), (74, ""), "{err}");
        assert!(err.contains("kleya-node-mock"), "{err}");
        assert!(err.contains("another version than this kleya"), "{err}");
        assert!(err.contains("Run: kleya update"), "{err}");
    }
}

#[tokio::test]
async fn a_lost_answer_to_a_launch_or_termination_says_what_may_have_happened() {
    let host = Host::new();
    let info = value(&super::own_host_info(kleya_cli::bus::LOCAL_REVISION));
    let launch = ["launch", "--enrollment", "fingerprint"];
    let launch = [&["--provider", "mock"], &launch[..]].concat();
    // No answer, one that is not JSON, and the answer to another question.
    for reply in ["exit 0", "echo forged", "echo '{\"kind\":\"ok\",\"id\":0}'"] {
        let script = format!("{}read -r _; {reply}", super::settles("fingerprint"));
        write_exec(&host.bin_dir.join("kleya-node-mock"), &script);
        let (code, out, err) = host.ask_kleyad(vec![info.clone()], &launch).await;
        assert_eq!((code, out.as_str()), (74, ""), "{err}");
        assert!(err.contains("may have been launched"), "{err}");
        assert!(!err.contains("forged"), "{err}");
    }
    let node = json!({
        "provider": "mock", "scope": "lab", "node_id": UPDATED_NODE, "state": "running",
        "managed": true, "backend": "metal", "node_kind": "bare-metal",
    });
    let node = json!({"kind": "node", "id": 0, "node": node});
    write_exec(
        &host.bin_dir.join("kleya-node-mock"),
        &format!("read -r _; echo '{node}'; read -r _; echo forged"),
    );
    let (code, _, err) = host.ask_provider(&["terminate", UPDATED_NODE, "--yes"]);
    assert_eq!(code, 74, "{err}");
    assert!(
        err.contains("may be gone") && !err.contains("forged"),
        "{err}"
    );
    // A dry run changes nothing, and a refusal says what happened.
    host.launch_ends_with("forged");
    let (code, _, err) = host.ask_provider(&["launch", "--enrollment", "fingerprint", "--dry-run"]);
    assert_eq!(code, 74, "{err}");
    assert!(!err.contains("may have been launched"), "{err}");
    host.launch_ends_with(r#"{"kind":"error","id":0,"code":"provider","message":"no capacity"}"#);
    let (code, _, err) = host.ask_kleyad(vec![info], &launch).await;
    assert_eq!(code, 70, "{err}");
    assert!(!err.contains("may have been launched"), "{err}");
}

#[tokio::test]
async fn reasons_from_kleyad_and_from_a_node_are_escaped() {
    let host = Host::new();
    let list = ["cap", "list", "--node", UPDATED_NODE];
    for (code, status) in [
        (BusErrorCode::Io, 74),
        (BusErrorCode::RevisionMismatch, 74),
        (BusErrorCode::Stale, 74),
        (BusErrorCode::Invalid, 2),
    ] {
        let reason = hostile();
        let refusal = value(&BusResponse::Error { code, reason });
        let (exit, out, err) = host.ask_kleyad(vec![refusal], &list).await;
        assert_eq!((exit, out.as_str(), err.lines().count()), (status, "", 1));
        assert_escaped(&err);
    }
    // A Node may not send control characters at all. The others are escaped here.
    let refusal = CoreFrame::Error {
        code: CoreErrorCode::Unauthorized,
        reason: reordering(),
    };
    let answer = value(&node_answers(refusal, "rev1"));
    let (exit, _, err) = host.ask_kleyad(vec![answer], &list).await;
    assert_eq!((exit, err.lines().count()), (2, 1), "{err}");
    assert_safe(&err);
    assert!(err.contains(READABLE) && err.contains("\\u202e"), "{err}");
}

#[tokio::test]
async fn an_invalid_answer_of_a_node_or_kleyad_is_an_io_error_that_does_not_quote_it() {
    let host = Host::new();
    let list = ["cap", "list", "--node", UPDATED_NODE];
    let refused = |reason: &str| json!({"kind": "error", "code": "io", "reason": reason});
    let listed = |revision: &str, socket: &str| {
        value(&CoreFrame::Capabilities {
            capabilities: vec![CapabilityDescriptor {
                capability: kleya_core::CapabilityName::new("nodes").unwrap(),
                instance: "default".into(),
                alpn: kleya_core::AlpnName::node_v1(),
                route_key: None,
                auth_policy: CapabilityAuthPolicy::PairedControllerOnly,
                control_socket: socket.into(),
                revision: revision.into(),
                ipc_version: kleya_core::IpcVersion::V1,
            }],
        })
    };
    let reply = |frame: Value, revision: &str| json!({"kind": "remote-core-reply", "frame": frame, "node_revision": revision});
    let node = "the Node's kleyad sent an invalid CoreFrame";
    let local = "the local kleyad sent an invalid BusResponse";
    for (answer, named) in [
        (reply(refused("forged\n"), "rev1"), node),
        (reply(refused(&"forged".repeat(34)), "rev1"), node),
        (reply(refused(""), "rev1"), node),
        (reply(listed("forged\u{9b}", "/run/s"), "rev1"), node),
        (reply(listed("rev1", ""), "rev1"), node),
        (reply(json!({"kind": "ok"}), "forged revision"), local),
        (reply(json!({"kind": "forged"}), "rev1"), local),
        (json!("forged"), local),
    ] {
        let (code, out, err) = host.ask_kleyad(vec![answer.clone()], &list).await;
        assert_eq!((code, out.as_str()), (74, ""), "{answer}: {err}");
        assert!(err.contains(named) && !err.contains("forged"), "{err}");
    }
    // The path is one of the Node, which may allow more than this host.
    let longer = format!("/{}", "s".repeat(120));
    let answer = reply(listed("rev1", &longer), "rev1");
    let (code, out, err) = host.ask_kleyad(vec![answer], &list).await;
    assert_eq!(code, 0, "{err}");
    let row = out.lines().find(|row| row.starts_with("nodes\t")).unwrap();
    assert_eq!(row.split('\t').count(), 6, "{row}");
}

#[tokio::test]
async fn a_reason_of_a_space_is_escaped_and_keeps_its_exit_code() {
    let host = Host::new();
    let attach = ["space", "ws", "attach", "demo", "main"];
    for (code, status) in [
        (SpaceIpcErrorCode::Fenced, 75),
        (SpaceIpcErrorCode::Invalid, 2),
        (SpaceIpcErrorCode::NotFound, 3),
        (SpaceIpcErrorCode::Io, 74),
    ] {
        let reason = hostile();
        let refusal = value(&SpaceIpcResponse::Error { code, reason });
        let (exit, out, err) = host.ask_space(refusal, &attach).await;
        assert_eq!(
            (exit, out.as_str(), err.lines().count()),
            (status, "", 1),
            "{err}"
        );
        assert_escaped(&err);
    }
}

fn hostile_shared() -> SharedPublicationStatus {
    SharedPublicationStatus {
        state: SharedPublicationState::Failing,
        last_error: Some(hostile()),
        diverged_refs: vec![hostile()],
        conflict_paths: vec![hostile()],
        unpublished: vec![hostile()],
        ..SharedPublicationStatus::default()
    }
}

#[tokio::test]
async fn what_a_space_reports_is_escaped_and_exact_in_json() {
    let host = Host::new();
    let failing = WorkspaceDurability {
        workspace: WorkspaceName::new("main").unwrap(),
        state: WorkspaceFlushState::Failing,
        unflushed_files: 1,
        unflushed_bytes: 1,
        last_flush_at: None,
        last_error: Some(hostile()),
    };
    let status = SpaceIpcResponse::Status {
        space_name: SpaceName::new("demo").unwrap(),
        space_id: SpaceId::from_raw_pubkeys(&[1u8; 1952], &[2u8; 32]),
        mounted: true,
        mountpoint: Some(hostile()),
        leased_workspaces: vec![WorkspaceName::new("main").unwrap()],
        online_peers: 2,
        store_retained: false,
        durability: Some(DurabilityStatus {
            workspaces: vec![failing],
            unpublished_areas: Vec::new(),
            shared: hostile_shared(),
        }),
        hydration: None,
        host_files: Vec::new(),
        grant: None,
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        store_dir: None,
        quarantines: None,
        manifest_missing: false,
    };
    let args = ["space", "status", "demo", "--json"];
    let (code, out, err) = host.ask_space(value(&status), &args[..3]).await;
    assert_eq!((code, out.lines().count()), (0, 3), "{err}");
    assert_escaped(&out);
    let (_, out, _) = host.ask_space(value(&status), &args).await;
    assert_escaped(&out);
    let document: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(document["data"]["mountpoint"], hostile());

    assert_eq!(document["data"]["manifest_missing"], false);

    // A Node has no configuration that would name the bucket.
    let mut without_manifest = value(&status);
    without_manifest["manifest_missing"] = true.into();
    let (_, out, _) = host.ask_space(without_manifest.clone(), &args[..3]).await;
    let line = "the Space 'demo' has no manifest, so its settings are the default ones. To store \
                one, run on the host with its root key: kleya space init demo --bucket <BUCKET>";
    assert_eq!(out.lines().nth(1), Some(line), "{out}");
    let (_, out, _) = host.ask_space(without_manifest, &args).await;
    let document: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(document["data"]["manifest_missing"], true);

    let hydration = serde_json::json!({
        "site": "home",
        "sources": [
            { "source": "ab".repeat(32), "site": "aws", "strategy": "fallback", "inflight": 1,
              "hits": 12, "misses": 3, "failures": 4, "hedge_wins": 5, "latency_p50_ms": 20,
              "latency_p95_ms": 90 },
            { "source": "s3", "strategy": "adaptive", "inflight": 0, "hits": 0, "misses": 0,
              "failures": 0, "hedge_wins": 0 },
        ],
        "policy_blocked_reads": 6,
        "cache": { "used_bytes": 7, "limit_bytes": 8, "evicted_chunks": 9, "uncached_chunks": 10 },
    });
    let mut reported = value(&status);
    reported["hydration"] = hydration.clone();
    let (code, out, err) = host.ask_space(reported.clone(), &args[..3]).await;
    let lines: Vec<&str> = out.lines().collect();
    // After the lines for the Space, its workspace and its shared data.
    let [_, _, _, from_peer, from_s3, cache] = lines[..] else {
        panic!("{code}: {out}{err}");
    };
    assert_eq!(code, 0);
    let peer = "ab".repeat(32);
    let expected = format!(
        "source={peer} site=aws strategy=fallback inflight=1 hits=12 misses=3 failures=4 \
         hedge_wins=5 p50_ms=20 p95_ms=90"
    );
    assert_eq!(from_peer, expected);
    assert!(
        from_s3.starts_with("source=s3 site=- strategy=adaptive "),
        "{out}"
    );
    assert!(from_s3.ends_with(" p50_ms=- p95_ms=-"), "{out}");
    assert_eq!(
        cache,
        "site=home policy_blocked_reads=6 cache_used_bytes=7 cache_limit_bytes=8 \
         cache_evicted_chunks=9 cache_uncached_chunks=10"
    );
    let (_, out, _) = host.ask_space(reported, &args).await;
    let document: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(document["data"]["hydration"], hydration);
}

#[tokio::test]
async fn the_author_of_a_verified_commit_is_escaped() {
    let host = Host::new();
    let author_name = reordering();
    let author = AuthorIdentity::new(author_name, "dev@example.com").unwrap();
    let verified = SpaceIpcResponse::CommitVerified {
        verified: true,
        cert_id: SpaceDigest::hash(b"cert"),
        author,
    };
    let args = ["space", "verify-commit", "demo", "HEAD"];
    let (code, out, err) = host.ask_space(value(&verified), &args).await;
    assert_eq!((code, out.lines().count()), (0, 1), "{err}");
    assert_safe(&out);
    assert!(out.contains(READABLE) && out.contains("\\u202e"), "{out}");
}

/// Its reason can name objects of the bucket.
#[tokio::test]
async fn a_commit_that_is_not_verified_ends_with_1_and_its_reason() {
    let host = Host::new();
    let reason = hostile();
    let refused = SpaceIpcResponse::CommitNotVerified {
        reason: reason.clone(),
    };
    let args = ["space", "verify-commit", "demo", "HEAD"];
    let (code, out, err) = host.ask_space(value(&refused), &args).await;
    assert_eq!((code, out.lines().count(), err.as_str()), (1, 1, ""));
    assert_safe(&out);
    assert!(
        out.starts_with("verified=false reason=") && out.contains(READABLE),
        "{out}"
    );
    let args = ["space", "verify-commit", "demo", "HEAD", "--json"];
    let (code, out, _) = host.ask_space(value(&refused), &args).await;
    let told: serde_json::Value = serde_json::from_str(&out).unwrap();
    let expected = json!({
        "verified": false, "cert_id": null, "author": null, "reason": reason,
    });
    assert_eq!((code, &told["data"]), (1, &expected));

    // What could not be checked is no verdict.
    for (code, exit) in [
        (SpaceIpcErrorCode::Io, 74),
        (SpaceIpcErrorCode::NotFound, 3),
    ] {
        let reason = "no commit".into();
        let failed = SpaceIpcResponse::Error { code, reason };
        let (code, out, _) = host.ask_space(value(&failed), &args).await;
        assert_eq!((code, out.as_str()), (exit, ""));
    }
}

#[tokio::test]
async fn an_invalid_reply_of_a_space_is_neither_quoted_nor_taken_for_a_stopped_one() {
    let host = Host::new();
    let forged = json!({"kind": "forged"});
    let unsigned = json!({
        "kind": "commit-verified", "verified": true, "cert_id": SpaceDigest::hash(b"cert"),
        "author": {"author_name": "forged\n", "author_email": "dev@example.com"},
    });
    let mountpoint = host.tmp.path().join("mount");
    for (answer, args) in [
        (&forged, &["space", "status", "demo"][..]),
        (&forged, &["space", "daemon", "status", "demo"]),
        (&unsigned, &["space", "verify-commit", "demo", "HEAD"]),
        (&unsigned, &["space", "daemon", "stop", "demo"]),
    ] {
        let (code, out, err) = host.ask_space(answer.clone(), args).await;
        assert_eq!((code, out.as_str()), (74, ""), "{args:?}: {err}");
        let named = "kleya-spaced sent an invalid SpaceIpcResponse";
        assert!(err.contains(named) && !err.contains("forged"), "{err}");
    }
    assert!(!mountpoint.exists());

    let invalid = CoreFrame::CapabilityControlReply {
        payload_b64: B64.encode(unsigned.to_string()),
    };
    let answers = vec![value(&node_answers(invalid, "rev1"))];
    let args = ["space", "creds", "revoke", "demo", "--node", UPDATED_NODE];
    let (code, _, err) = host.ask_kleyad(answers, &args).await;
    assert_eq!(code, 74, "{err}");
    let named = "the Node's kleya-spaced sent an invalid SpaceIpcResponse";
    assert!(err.contains(named) && !err.contains("forged"), "{err}");
}

#[test]
fn keys_and_paths_of_a_store_are_escaped_in_findings_and_questions() {
    let (host, text) = (RecoverHost::new(), hostile());
    let failures = [(text.as_str(), RecordFailureReason::Invalid)];
    host.reply("check", &host.report(&failures, None));
    let (code, out, err, _) = host.recover(&[], None);
    assert_eq!((code, out.lines().count()), (1, 2), "{out}{err}");
    assert_escaped(&out);

    let mut plan = lease_plan(PlanSource::Mark);
    plan.lost_files = vec![text.clone()];
    host.reply("plan", &plan_reply(&plan));
    let (code, out, err, _) = host.recover(&["--ws", "agent-1"], Some("n\n"));
    assert_eq!((code, out.as_str()), (10, ""), "{err}");
    assert_escaped(&err);
    let listed = err.lines().filter(|line| line.contains(READABLE));
    assert_eq!(listed.count(), 1, "{err}");

    host.reply(
        "check",
        &WorkerResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason: text,
        },
    );
    let (code, _, err, _) = host.recover(&[], None);
    assert_eq!((code, err.lines().count()), (74, 1), "{err}");
    assert_escaped(&err);
    fs::write(host.tmp.path().join("check"), "forged").unwrap();
    let (code, _, err, _) = host.recover(&[], None);
    assert_eq!(code, 74, "{err}");
    assert!(!err.contains("forged"), "{err}");
}

#[tokio::test]
async fn node_update_and_node_revoke_escape_what_the_node_or_kleyad_says() {
    let refused = |code| BusResponse::Error {
        code,
        reason: hostile(),
    };
    let local = kleya_cli::bus::LOCAL_REVISION;
    let run = run_node_update(ELF, local, vec![refused(BusErrorCode::Unauthorized)]).await;
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert_escaped(&run.stderr);
    assert_eq!(run.stderr.lines().count(), 1, "{}", run.stderr);

    let host = Host::new();
    let store = kleya_cli::bindings::BindingStore::open_at(host.tmp.path().join("bindings"));
    let mut binding = store.unwrap().resolve(UPDATED_NODE).unwrap().unwrap();
    binding.state = kleya_ipc::HostBindingState::Revoked;
    let revoked = BusResponse::HostRevoked {
        binding: Box::new(binding),
        closed_sessions: 1,
    };
    let answers = vec![value(&revoked), value(&refused(BusErrorCode::Stale))];
    let args = ["node", "revoke", UPDATED_NODE];
    let (code, out, err) = host.ask_kleyad(answers, &args).await;
    assert_eq!((code, out.lines().count()), (76, 1), "{out}{err}");
    assert_escaped(&err);

    // That the Node does not know is said even if nobody reads the result.
    for json in [&[][..], &["--json"]] {
        let answers = vec![value(&revoked), value(&refused(BusErrorCode::Stale))];
        let server = host.kleyad(answers);
        let output = output_into(closed(), host.command(&[&args[..], json].concat())).await;
        server.await.unwrap();
        assert_eq!(output.status.code(), Some(76), "{json:?}: {output:?}");
    }

    // An answer that breaks the protocol is no acknowledgement.
    let invalid = CoreFrame::Error {
        code: CoreErrorCode::Io,
        reason: "forged\n".into(),
    };
    let answers = vec![value(&revoked), value(&node_answers(invalid, "rev1"))];
    let (code, _, err) = host.ask_kleyad(answers, &args).await;
    assert_eq!(code, 76, "{err}");
    let named = "the Node's kleyad sent an invalid CoreFrame";
    assert!(err.contains(named) && !err.contains("forged"), "{err}");
}

/// Exit code and what else the command says when the reader of `stdout` or `stderr` has left.
fn with_a_closed_stream(mut command: Command, stdout: bool) -> (i32, String) {
    if stdout {
        command.stdout(closed());
    } else {
        command.stderr(closed());
    }
    let output = command.output().unwrap();
    let rest = if stdout { output.stderr } else { output.stdout };
    (
        output.status.code().unwrap(),
        String::from_utf8(rest).unwrap(),
    )
}

#[test]
fn a_result_without_a_reader_ends_with_74() {
    let host = Host::new();
    host.provider(&json!({"kind": "nodes", "id": 0, "nodes": [], "unread": []}).to_string());
    for args in [
        &["config", "show"][..],
        &["config", "path"],
        &["cap", "list"],
        &["cap", "list", "--json"],
        &["daemon", "status"],
        &["completions", "bash"],
        &["--provider", "mock", "list", "--json"],
        &["--help"],
        &["space", "init", "--help"],
        &["--version"],
    ] {
        let (code, err) = with_a_closed_stream(host.command(args), true);
        assert_eq!(code, 74, "{args:?}: {err}");
        assert!(!err.contains("panicked"), "{err}");
    }
    let (code, out) = with_a_closed_stream(host.command(&["launch", "--bad"]), false);
    assert_eq!((code, out.as_str()), (74, ""));
}

/// A stream whose reader has left.
fn closed() -> Stdio {
    let (reader, writer) = pipe().unwrap();
    drop(reader);
    writer.into()
}

#[tokio::test]
async fn a_node_is_updated_completely_although_nobody_reads_the_result() {
    let new = kleya_cli::bus::LOCAL_REVISION;
    for before in ["old-rev", new] {
        let mut script = vec![node_answers(CoreFrame::Parked, before)];
        if before != new {
            script.push(node_answers(CoreFrame::Ok, before));
            script.push(node_answers(CoreFrame::Parked, new));
        }
        script.push(node_answers(CoreFrame::Ok, new));
        let run = super::run_node_update_into(closed(), ELF, new, script).await;
        assert_eq!(run.code, Some(74), "{}", run.stderr);
        assert!(
            run.stderr.contains("cannot write the output"),
            "{}",
            run.stderr
        );
        assert_eq!(run.sent.last(), Some(&"install-capability"));
    }
}

#[tokio::test]
async fn a_launched_node_is_enrolled_although_nobody_reads_that_it_runs() {
    let host = Host::new();
    let node = json!({
        "provider": "mock", "scope": "lab", "node_id": "new-1", "name": "new",
        "state": "running", "managed": true,
        "backend": "metal", "node_kind": "container",
    });
    let launched = json!({"kind": "launched", "id": 0, "dry_run_summary": null, "node": node});
    let running = json!({"kind": "node", "id": 0, "node": node});
    let script = format!(
        "{}read -r _; echo '{launched}'; read -r _; echo '{running}'",
        super::settles("secret")
    );
    write_exec(&host.bin_dir.join("kleya-node-mock"), &script);

    let listener = PrivateUnixListener::bind(host.run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
    let mut command = host.command(&["--provider", "mock", "launch"]);
    command.stdout(closed()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut asked = Vec::new();
    for _ in 0..2 {
        let next = tokio::time::timeout(Duration::from_secs(30), listener.accept());
        let mut stream = next.await.unwrap();
        let _hello: BusHello = read_frame(&mut stream).await.unwrap();
        asked.push(read_frame::<_, BusRequest>(&mut stream).await.unwrap());
        let info = super::own_host_info(kleya_cli::bus::LOCAL_REVISION);
        write_frame(&mut stream, &info).await.unwrap();
    }
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(asked[0], BusRequest::HostInfo);
    let BusRequest::RemoteCoreRequest { binding, .. } = &asked[1] else {
        panic!("{asked:?}");
    };
    assert_eq!(binding.host_id, "new-1");
    assert_eq!(binding.node_kind, kleya_ipc::NodeKind::Container);
}

/// The Node costs money from now on, so the last line has to name it.
#[tokio::test]
async fn an_interrupted_launch_names_the_node_that_has_started() {
    let node = json!({
        "provider": "mock", "scope": "lab", "node_id": "new-1", "name": "new",
        "state": "running", "managed": true,
        "backend": "metal", "node_kind": "container",
    });
    let launched = json!({"kind": "launched", "id": 0, "dry_run_summary": null, "node": node});
    let running = json!({"kind": "node", "id": 0, "node": node});
    for is_running in [false, true] {
        let host = Host::new();
        let asked = host.run_dir.join("asked");
        let settles = super::settles("secret");
        let begin = format!("{settles}read -r _; echo '{launched}'; read -r _");
        let then = if is_running {
            format!("echo '{running}'")
        } else {
            format!(": > '{}'; read -r _", asked.display())
        };
        write_exec(
            &host.bin_dir.join("kleya-node-mock"),
            &format!("{begin}; {then}"),
        );
        let listener = PrivateUnixListener::bind(host.run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
        let mut command = host.command(&["--provider", "mock", "launch"]);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = command.spawn().unwrap();
        let limit = Duration::from_secs(30);
        let accept = || tokio::time::timeout(limit, listener.accept());
        let mut stream = accept().await.unwrap();
        let _hello: BusHello = read_frame(&mut stream).await.unwrap();
        let _info: BusRequest = read_frame(&mut stream).await.unwrap();
        let info = super::own_host_info(kleya_cli::bus::LOCAL_REVISION);
        write_frame(&mut stream, &info).await.unwrap();
        // Then nobody answers any more.
        let mut silent = None;
        if is_running {
            let mut stream = accept().await.unwrap();
            let _hello: BusHello = read_frame(&mut stream).await.unwrap();
            let _enroll: BusRequest = read_frame(&mut stream).await.unwrap();
            silent = Some(stream);
        } else {
            let waits = async {
                while !asked.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(limit, waits).await.unwrap();
        }
        let process = nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap());
        nix::sys::signal::kill(process, nix::sys::signal::Signal::SIGINT).unwrap();
        let (code, _, err) = shown(child.wait_with_output().unwrap());
        assert_eq!(code, 130, "{err}");
        assert!(err.contains("cancelled: new-1"), "{err}");
        drop(silent);
    }
}

#[test]
fn hints_and_logs_without_a_reader_change_nothing() {
    let host = Host::new();
    let unpublished = "[capabilities]\nenabled = [\"mine\"]\nbin_dir = \"";
    let config = format!("{unpublished}{}\"\n", host.bin_dir.display());
    fs::write(&host.cfg_path, config).unwrap();
    for args in [&["cap", "update"][..], &["node", "exec", "none", "--", "x"]] {
        let expected = host.command(args).output().unwrap();
        assert!(!expected.stderr.is_empty(), "{args:?}");
        let (code, _) = with_a_closed_stream(host.command(args), false);
        assert_eq!(Some(code), expected.status.code(), "{args:?}");
    }
}

#[test]
fn a_question_that_nobody_can_read_is_not_answered() {
    let host = RecoverHost::new();
    host.reply("plan", &plan_reply(&lease_plan(PlanSource::Mark)));
    let args = ["recover", "alpha", "--ws", "agent-1"];
    let mut command = super::kleya_in(&host.tmp, &host.cfg_path, &args);
    let pty = nix::pty::openpty(None, None).unwrap();
    command.stdin(Stdio::from(pty.slave));
    let mut keyboard = fs::File::from(pty.master);
    std::io::Write::write_all(&mut keyboard, b"y\n").unwrap();
    let (code, out) = with_a_closed_stream(command, false);
    assert_eq!((code, out.as_str()), (74, ""));
    assert_eq!(super::requests_in(&host.tmp).len(), 1, "only the plan");
}

#[test]
fn completions_and_the_configuration_are_printed_as_they_are() {
    let host = Host::new();
    let note = "\u{9b}31m\u{202e}";
    let config = fs::read_to_string(&host.cfg_path).unwrap();
    let config = format!("{config}note = \"{note}\"\n");
    fs::write(&host.cfg_path, config).unwrap();
    let (code, out, err) = shown(host.command(&["config", "show"]).output().unwrap());
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(note) && out.ends_with('\n'), "{out:?}");

    for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
        let output = host.command(&["completions", shell]).output().unwrap();
        assert!(output.status.success());
        let mut expected = Vec::new();
        let mut command = <kleya_cli::clap_args::Cli as clap::CommandFactory>::command();
        let shell: clap_complete::Shell = shell.parse().unwrap();
        clap_complete::generate(shell, &mut command, "kleya", &mut expected);
        assert!(output.stdout == expected, "{shell}");
    }
}

#[tokio::test]
async fn a_program_in_a_workspace_writes_to_the_operators_streams() {
    let host = Host::new();
    let bytes: Vec<u8> = (0..=u8::MAX)
        .chain(*b"\x1b[2J\xe2\x80\xae\xc2\x9b\ttab\r\n")
        .collect();
    let file = host.tmp.path().join("raw.bin");
    fs::write(&file, &bytes).unwrap();
    let script = "cat \"$RAW\"; cat \"$RAW\" >&2";
    let args = [
        "space", "exec", "demo", "--ws", "main", "--", "/bin/sh", "-c", script,
    ];
    let raw = [("RAW".to_owned(), file.display().to_string())];
    let mount = host.tmp.path().join("mnt");
    fs::create_dir_all(mount.join("ws/main")).unwrap();
    let answer = value(&SpaceIpcResponse::ExecEnv {
        env: raw.into(),
        mountpoint: Some(mount.display().to_string()),
        host_files: None,
    });
    for reader in [true, false] {
        let server = host.space(answer.clone());
        let stdout = if reader { Stdio::piped() } else { closed() };
        let output = output_into(stdout, host.command(&args)).await;
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stderr == bytes, "{output:?}");
        assert!(!reader || output.stdout == bytes, "{output:?}");
        server.await.unwrap();
    }
}
