#![allow(missing_docs, clippy::unwrap_used, clippy::panic)]

use kleya_cli::envelope::BinaryUpdateAction;
use kleya_cli::update::{build_update_plan, plan::installed_binaries, release};
use kleya_core::{AlpnName, Blake3Digest, CapabilityName, IpcVersion, IrohEndpointId};
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, BusErrorCode, BusHello, BusRequest,
    BusResponse, CapabilityAuthPolicy, CapabilityDescriptor, CoreErrorCode, CoreFrame, HostBinding,
    HostBindingState, PrivateUnixListener, RestartMode, KLEYAD_SOCKET_NAME,
};
use space_core::{
    access::AccessReading,
    crypto::verify_space_manifest,
    model::{
        root_plans_digest,
        worker::{
            LeaseFailureReason, NewerSnapshot, PlanSource, RecordFailure, RecordFailureReason,
            RecoverPlan, RecoveredSource, WorkerRequest, WorkerResponse,
        },
        Blake3Digest as SpaceDigest, DurabilityStatus, IrohEndpointId as SpaceEndpoint,
        NamedRootMark, RootFailureReason, RootMarks, RootPlan, SharedSlice, SpaceId,
        SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceManifest, SpaceName,
        StoreCopyWindow, WorkspaceName,
    },
};
use std::{
    fs,
    io::{Read as _, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

mod backends;
mod display_text;
mod handles;
mod launch_progress;
mod library_nodes;
mod node_session;
mod on_terminal;
mod own_config;
mod provider_setup;
mod space_exec;
mod space_quarantine;
mod space_unmount;
mod terminate;

fn kleya_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kleya")
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

/// With binaries for every architecture, a launch does not look for the release of `kleya`.
const MOCK_ARTIFACTS: &str = "[providers.mock]\nartifacts = { arm64 = {}, x86_64 = {} }\n";

fn setup_env_dir() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let bin_dir = tmp.path().join("bin");
    let run_dir = tmp.path().join("run");
    let cfg_path = tmp.path().join("config.toml");
    fs::create_dir(&bin_dir).unwrap();
    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        &cfg_path,
        format!(
            "[capabilities]\nenabled = [\"nodes\", \"spaces\"]\nbin_dir = \"{}\"\n{MOCK_ARTIFACTS}",
            bin_dir.display()
        ),
    )
    .unwrap();
    (tmp, bin_dir, run_dir, cfg_path)
}

/// It is the one that `kleya` has read, or the one in the usual place.
#[test]
fn a_command_without_a_provider_names_the_configuration_file_to_change() {
    let (tmp, _, _, cfg_path) = setup_env_dir();
    let list = |args: &[&str], file: Option<&Path>| {
        let out = Command::new(kleya_bin())
            .env("HOME", tmp.path())
            .env_remove("KLEYA_PROVIDER")
            .env_remove("KLEYA_CONFIG")
            .envs(file.map(|file| ("KLEYA_CONFIG", file)))
            .args(args)
            .arg("list")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let text = String::from_utf8(out.stderr).unwrap();
        let (_, named) = text
            .split_once("(e.g. default_provider = \"aws\") in ")
            .unwrap();
        named.trim_end().to_owned()
    };
    let usual = tmp.path().join(".config/kleya/config.toml");
    let quoted = |path: &Path| format!("'{}'", path.display());
    assert_eq!(list(&[], None), quoted(&usual));

    let file = quoted(&cfg_path);
    let elsewhere =
        format!("{file}, which other commands read only with --config {file} or KLEYA_CONFIG");
    let option = ["--config", cfg_path.to_str().unwrap()];
    assert_eq!(list(&option, None), elsewhere);
    assert_eq!(list(&[], Some(&cfg_path)), elsewhere);

    // Another format in the usual place.
    let yaml = usual.with_extension("yaml");
    fs::create_dir_all(yaml.parent().unwrap()).unwrap();
    fs::write(&yaml, "capabilities: {}\n").unwrap();
    assert_eq!(list(&[], None), quoted(&yaml));
}

#[test]
fn zero_provider_commands_succeed_without_compute_plugin() {
    let (tmp, _bin_dir, run_dir, cfg_path) = setup_env_dir();
    for args in [
        &["config", "show"][..],
        &["config", "path"][..],
        &["daemon", "status"][..],
        &["cap", "list", "--json"][..],
        &["node", "provider", "list", "--json"][..],
    ] {
        let out = Command::new(kleya_bin())
            .env("HOME", tmp.path())
            .env("KLEYA_RUNTIME_DIR", &run_dir)
            .args(["--config", cfg_path.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "args={args:?} code={:?} stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn node_provider_list_list_and_launch_dry_run_via_mock_plugin() {
    let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    write_exec(
        &bin_dir.join("kleya-node-mock"),
        r#"
while IFS= read -r line; do
  case "$line" in
    *describe-provider*)
      echo '{"kind":"provider-info","id":1,"info":{"provider":"mock","protocol":"node-provider/v1","version":"0.9.0","backends":[{"name":"metal","node_kind":"bare-metal","enrollment_modes":["fingerprint"],"markets":[],"spaces":"mount"}]}}'
      ;;
    *enrollment-preflight*)
      echo '{"kind":"preflight","id":2,"scope":"lab/local","backend":"metal","enrollment":"fingerprint"}'
      ;;
    *list*)
      echo '{"kind":"nodes","id":1,"nodes":[{"provider":"mock","scope":"lab/local","node_id":"node-01","name":"devbox","backend":"metal","node_kind":"bare-metal","state":"running","managed":true,"summary":"arm64"}],"unread":[]}'
      ;;
    *launch*)
      echo '{"kind":"launched","id":3,"dry_run_summary":"mock dry-run plan ok","node":null}'
      ;;
  esac
done
"#,
    );

    // 1. kleya node provider list --json
    let out = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "node",
            "provider",
            "list",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["version"], "1");
    assert_eq!(v["items"][0]["provider"], "mock");
    assert_eq!(v["items"][0]["protocol"], "node-provider/v1");

    // 2. kleya list --provider mock --json
    let out = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--provider",
            "mock",
            "list",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["version"], "1");
    assert_eq!(v["items"][0]["node_id"], "node-01");

    // 3. kleya launch --provider mock --enrollment fingerprint --dry-run
    let out = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--provider",
            "mock",
            "launch",
            "--enrollment",
            "fingerprint",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("mock dry-run plan ok"));
}

#[tokio::test]
async fn cap_list_and_daemon_status_talk_to_kleyad_sock() {
    let (tmp, _bin_dir, run_dir, cfg_path) = setup_env_dir();
    let sock = run_dir.join(KLEYAD_SOCKET_NAME);
    let listener = PrivateUnixListener::bind(sock.clone()).unwrap();
    let cap_sock =
        capability_socket_path(&run_dir, &CapabilityName::new("nodes").unwrap(), "default")
            .unwrap();
    let desc = CapabilityDescriptor {
        capability: CapabilityName::new("nodes").unwrap(),
        instance: "default".into(),
        alpn: AlpnName::node_v1(),
        route_key: None,
        auth_policy: CapabilityAuthPolicy::PairedControllerOnly,
        control_socket: cap_sock.display().to_string(),
        revision: "rev42".into(),
        ipc_version: IpcVersion::V1,
    };

    let server = tokio::spawn(async move {
        let mut s = listener.accept().await;
        let _hello: BusHello = read_frame(&mut s).await.unwrap();
        let req: BusRequest = read_frame(&mut s).await.unwrap();
        assert_eq!(req, BusRequest::ListCapabilities);
        write_frame(
            &mut s,
            &BusResponse::Capabilities {
                capabilities: vec![desc],
            },
        )
        .await
        .unwrap();
    });

    let cfg_str = cfg_path.to_str().unwrap().to_owned();
    let home = tmp.path().to_path_buf();
    let run_dir_c = run_dir.clone();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(kleya_bin())
            .env("HOME", home)
            .env("KLEYA_RUNTIME_DIR", run_dir_c)
            .args(["--config", &cfg_str, "cap", "list", "--json"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    server.await.unwrap();

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["version"], "1");
    let items = v["items"].as_array().unwrap();
    let nodes = items.iter().find(|i| i["capability"] == "nodes").unwrap();
    assert_eq!(nodes["running"], true);
    assert_eq!(nodes["revision"], "rev42");
    assert_eq!(nodes["alpn"], "kleya/node/1");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn space_status_sign_commit_and_exit_code_75_on_fenced_lease() {
    let (tmp, _bin_dir, run_dir, cfg_path) = setup_env_dir();
    let cap_sock =
        capability_socket_path(&run_dir, &CapabilityName::new("spaces").unwrap(), "demo").unwrap();
    let listener = PrivateUnixListener::bind(cap_sock).unwrap();

    let server = tokio::spawn(async move {
        // Call 1: Status
        let mut s1 = listener.accept().await;
        let req1: SpaceIpcRequest = read_frame(&mut s1).await.unwrap();
        assert!(matches!(req1, SpaceIpcRequest::Status { .. }));
        write_frame(
            &mut s1,
            &SpaceIpcResponse::Status {
                space_name: SpaceName::new("demo").unwrap(),
                space_id: SpaceId::from_raw_pubkeys(&[1u8; 1952], &[2u8; 32]),
                mounted: true,
                mountpoint: Some("/tmp/mount-demo".into()),
                leased_workspaces: vec![WorkspaceName::new("main").unwrap()],
                online_peers: 2,
                store_retained: false,
                durability: Some(DurabilityStatus::default()),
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
            },
        )
        .await
        .unwrap();

        // It also asks for checkouts. Without an answer, the status is the same.
        let mut asked = listener.accept().await;
        let request: SpaceIpcRequest = read_frame(&mut asked).await.unwrap();
        assert!(matches!(request, SpaceIpcRequest::Checkouts { .. }));
        drop(asked);

        // Call 2: SignCommit
        let mut s2 = listener.accept().await;
        let req2: SpaceIpcRequest = read_frame(&mut s2).await.unwrap();
        assert!(matches!(req2, SpaceIpcRequest::SignCommit { .. }));
        write_frame(
            &mut s2,
            &SpaceIpcResponse::CommitSigned {
                sshsig_pem: "-----BEGIN SSH SIGNATURE-----\nTEST\n-----END SSH SIGNATURE-----\n"
                    .into(),
                cert_id: SpaceDigest::hash(b"cert"),
                payload_blake3: SpaceDigest::hash(b"commit-body"),
            },
        )
        .await
        .unwrap();

        // Call 3: WsAttach returns Fenced -> CLI must exit with status 75!
        let mut s3 = listener.accept().await;
        let req3: SpaceIpcRequest = read_frame(&mut s3).await.unwrap();
        assert!(matches!(req3, SpaceIpcRequest::WsAttach { .. }));
        write_frame(
            &mut s3,
            &SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::Fenced,
                reason: "superseded by epoch 9".into(),
            },
        )
        .await
        .unwrap();
    });

    let cfg_str = cfg_path.to_str().unwrap().to_owned();
    let home = tmp.path().to_path_buf();
    let run_dir_c = run_dir.clone();
    let (status_out, sign_out, fenced_out) = tokio::task::spawn_blocking(move || {
        let out1 = Command::new(kleya_bin())
            .env("HOME", &home)
            .env("KLEYA_RUNTIME_DIR", &run_dir_c)
            .args(["--config", &cfg_str, "space", "status", "demo", "--json"])
            .output()
            .unwrap();

        let mut child = Command::new(kleya_bin())
            .env("HOME", &home)
            .env("KLEYA_RUNTIME_DIR", &run_dir_c)
            .env("KLEYA_SPACE", "demo")
            .env("KLEYA_SPACE_WS", "main")
            .args([
                "--config",
                &cfg_str,
                "space",
                "sign-commit",
                "-Y",
                "sign",
                "-n",
                "git",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"commit-body")
            .unwrap();
        let out2 = child.wait_with_output().unwrap();

        let out3 = Command::new(kleya_bin())
            .env("HOME", &home)
            .env("KLEYA_RUNTIME_DIR", &run_dir_c)
            .args([
                "--config", &cfg_str, "space", "ws", "attach", "demo", "main",
            ])
            .output()
            .unwrap();
        (out1, out2, out3)
    })
    .await
    .unwrap();
    server.await.unwrap();

    assert!(status_out.status.success());
    let st: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(st["version"], "1");
    assert_eq!(st["data"]["mounted"], true);
    assert_eq!(st["data"]["online_peers"], 2);

    assert!(sign_out.status.success());
    assert!(String::from_utf8_lossy(&sign_out.stdout).contains("BEGIN SSH SIGNATURE"));

    assert_eq!(fenced_out.status.code(), Some(75));
}

#[tokio::test]
async fn multi_binary_update_plan_stages_mounted_spaced() {
    let (_tmp, bin_dir, _run_dir, _cfg_path) = setup_env_dir();
    let old = ["kleya", "kleyad", "kleya-spaced"];
    for name in old {
        write_exec(&bin_dir.join(name), &format!("echo {name} 0.1.0"));
    }
    write_exec(&bin_dir.join("kleya-node-aws"), "echo kleya-node-aws 0.2.0");
    let target = "aarch64-apple-darwin";
    let digest = "a".repeat(64);
    let archives = [
        "kleya-cli-aarch64-apple-darwin.tar.xz",
        "kleya-daemon-aarch64-apple-darwin.tar.xz",
        "space-daemon-aarch64-apple-darwin.tar.xz",
    ];
    let sums = archives.map(|name| format!("{digest}  {name}\n")).concat();
    let asset = |name: &str| release::Asset {
        name: name.into(),
        url: "https://host/x".into(),
        size: 1,
    };
    let rel = release::Release {
        tag: "v0.2.0".into(),
        version: release::version("0.2.0").unwrap(),
        prerelease: false,
        assets: archives.map(asset).to_vec(),
    };
    let now = release::version("0.1.0").unwrap();
    let installed = installed_binaries(&bin_dir, &rel.version).await.unwrap();
    let plan = build_update_plan(&now, &rel, &sums, target, &installed, true).unwrap();
    let entries: Vec<_> = plan
        .entries
        .iter()
        .map(|e| (e.binary.as_str(), e.action, e.blake3.is_some()))
        .collect();
    assert_eq!(
        entries,
        [
            ("kleya", BinaryUpdateAction::Replace, true),
            ("kleyad", BinaryUpdateAction::Replace, true),
            ("kleya-spaced", BinaryUpdateAction::StageOnly, true),
            // Current already, so its archive need not be in the release.
            ("kleya-node-aws", BinaryUpdateAction::Unchanged, false),
        ]
    );
    let named: Vec<_> = plan.entries.iter().map(|e| e.archive.as_str()).collect();
    assert_eq!(named[..3], archives);
}

/// Run `kleya` with a release server that cannot be reached.
fn offline(run_dir: &Path, cfg_path: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(kleya_bin())
        .env("HOME", run_dir.parent().unwrap())
        .env("KLEYA_RUNTIME_DIR", run_dir)
        .env("KLEYA_UPDATE_API_URL", "https://127.0.0.1:1")
        .args(["--config", cfg_path.to_str().unwrap()])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    (out.status.code(), text(out.stdout), text(out.stderr))
}

#[test]
fn an_update_is_reported_only_for_a_binary_that_was_replaced() {
    let (_tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    let run = |args: &[&str]| offline(&run_dir, &cfg_path, args);
    let now = env!("CARGO_PKG_VERSION");
    for (binary, update, enable) in [
        (
            "kleya-spaced",
            &["cap", "update", "spaces"][..],
            Some(&["cap", "enable", "spaces"][..]),
        ),
        (
            "kleya-node-aws",
            &["node", "provider", "update", "aws"][..],
            None,
        ),
    ] {
        let path = bin_dir.join(binary);
        write_exec(&path, &format!("echo {binary} {now}"));
        for args in std::iter::once(update).chain(enable) {
            let (code, out, err) = run(args);
            assert_eq!(code, Some(0), "{args:?} {err}");
            assert!(out.contains(&format!("already at {now}")), "{out}");
        }
        // Another version has to be fetched, and that fails.
        write_exec(&path, &format!("echo {binary} 0.0.1"));
        let before = fs::read(&path).unwrap();
        for args in std::iter::once(update).chain(enable) {
            let (code, out, err) = run(args);
            assert_eq!(code, Some(74), "{args:?} {err}");
            assert_eq!(out, "", "{args:?}");
            assert!(!err.contains("updated"), "{err}");
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_file(&path).unwrap();
    }
    assert_eq!(fs::read_dir(&bin_dir).unwrap().count(), 0);
}

#[test]
fn a_binary_kleya_does_not_publish_is_never_installed_or_updated() {
    let (_tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    let run = |args: &[&str]| offline(&run_dir, &cfg_path, args);
    for args in [
        &["cap", "update", "other"][..],
        &["cap", "enable", "other"],
        &["cap", "update", "other", "--node", "studio"],
        // `kleya-noded` is the daemon of `nodes`.
        &["cap", "enable", "node"],
        &["cap", "update", "node"],
        &["node", "provider", "update", "other"],
        &["node", "provider", "enable", "other"],
    ] {
        let (code, out, err) = run(args);
        assert_eq!(code, Some(2), "{args:?} {err}");
        assert_eq!(out, "", "{args:?}");
    }
    // One that is present is trust-checked by `enable` and left as it is.
    let other = bin_dir.join("kleya-otherd");
    write_exec(&other, "exit 1");
    let (code, out, err) = run(&["cap", "enable", "other"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("third-party"), "{out}");
    assert_eq!(run(&["cap", "update", "other"]).0, Some(2));
    fs::set_permissions(&other, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(run(&["cap", "enable", "other"]).0, Some(74));
    // Without a name, it is skipped with a note.
    write_exec(&bin_dir.join("kleya-node-other"), "exit 1");
    let (code, out, err) = run(&["node", "provider", "update"]);
    assert_eq!((code, out.as_str()), (Some(0), ""), "{err}");
    assert!(err.contains("skipped kleya-node-other"), "{err}");
    fs::write(
        &cfg_path,
        format!(
            "[capabilities]\nenabled = [\"other\"]\nbin_dir = \"{}\"\n",
            bin_dir.display()
        ),
    )
    .unwrap();
    let (code, out, err) = run(&["cap", "update"]);
    assert_eq!((code, out.as_str()), (Some(0), ""), "{err}");
    assert!(err.contains("skipped capability 'other'"), "{err}");
}

#[test]
fn cap_list_does_not_show_the_binary_of_nodes_as_that_of_node() {
    let (_tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    write_exec(&bin_dir.join("kleya-noded"), "exit 1");
    let config = fs::read_to_string(&cfg_path).unwrap();
    fs::write(&cfg_path, config.replace("\"spaces\"", "\"node\"")).unwrap();
    let (code, out, err) = offline(&run_dir, &cfg_path, &["cap", "list", "--json"]);
    assert_eq!(code, Some(0), "{err}");
    let listed: serde_json::Value = serde_json::from_str(&out).unwrap();
    let installed: Vec<_> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| (item["capability"].as_str().unwrap(), &item["installed"]))
        .map(|(cap, installed)| (cap, installed.as_bool().unwrap()))
        .collect();
    assert_eq!(
        installed,
        [("node", false), ("nodes", true), ("spaces", false)]
    );
}

#[test]
fn launch_conflict_flags_and_provider_error_exit_codes() {
    let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    write_exec(
        &bin_dir.join("kleya-node-mock"),
        r#"
while IFS= read -r line; do
  case "$line" in
    *describe*)
      echo '{"kind":"error","id":1,"code":"not-found","message":"missing"}'
      ;;
    *list*ambig*)
      echo '{"kind":"nodes","id":2,"nodes":[{"provider":"mock","scope":"lab","node_id":"node-a","name":"ambig","backend":"metal","node_kind":"bare-metal","state":"running","managed":true},{"provider":"mock","scope":"lab","node_id":"node-b","name":"ambig","backend":"metal","node_kind":"bare-metal","state":"running","managed":true}],"unread":[]}'
      ;;
    *list*foreign*)
      echo '{"kind":"nodes","id":2,"nodes":[{"provider":"mock","scope":"lab","node_id":"node-foreign","name":"foreign","backend":"metal","node_kind":"bare-metal","state":"running","managed":false}],"unread":[]}'
      ;;
    *terminate*)
      echo '{"kind":"error","id":3,"code":"unmanaged","message":"node-foreign is not managed by kleya"}'
      ;;
  esac
done
"#,
    );

    // 1. --no-wait-bootstrap + --wait-bootstrap must fail with exit code 2 before spawning plugin
    let conflict = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--provider",
            "mock",
            "launch",
            "--no-wait-bootstrap",
            "--wait-bootstrap",
        ])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(2));

    // 2. Ambiguous handle (multiple matching nodes) must exit with code 4
    let ambig = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--provider",
            "mock",
            "terminate",
            "ambig",
            "--yes",
        ])
        .output()
        .unwrap();
    assert_eq!(
        ambig.status.code(),
        Some(4),
        "stderr={}",
        String::from_utf8_lossy(&ambig.stderr)
    );

    // 3. Unmanaged node termination refusal must exit with code 9
    let unmanaged = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--provider",
            "mock",
            "terminate",
            "foreign",
            "--yes",
        ])
        .output()
        .unwrap();
    assert_eq!(
        unmanaged.status.code(),
        Some(9),
        "stderr={}",
        String::from_utf8_lossy(&unmanaged.stderr)
    );
}

#[test]
fn a_launch_without_binaries_for_the_node_ends_before_the_plugin_starts() {
    let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    let config = fs::read_to_string(&cfg_path).unwrap();
    fs::write(&cfg_path, config.replace(MOCK_ARTIFACTS, "")).unwrap();
    let started = tmp.path().join("started");
    let script = format!("touch '{}'\n", started.display());
    write_exec(&bin_dir.join("kleya-node-mock"), &script);
    let out = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        // Nothing listens there.
        .env("KLEYA_UPDATE_API_URL", "https://127.0.0.1:1")
        .args(["--config", cfg_path.to_str().unwrap()])
        .args(["--provider", "mock", "launch", "--dry-run"])
        .output()
        .unwrap();
    // A build from changed sources is known to be none of a release. Any other has to ask.
    let stderr = String::from_utf8_lossy(&out.stderr);
    let told = match out.status.code() {
        Some(2) => "development build",
        Some(74) => "could not connect",
        other => panic!("{other:?}: {stderr}"),
    };
    assert!(stderr.contains(told), "{stderr}");
    assert!(!started.exists());
}

/// What a plugin does first in a launch: it describes itself, with the backend `metal`, and
/// answers the preflight for `enrollment`.
fn settles(enrollment: &str) -> String {
    let answers = settling(enrollment).map(|answer| format!("read -r _; echo '{answer}'\n"));
    answers.concat()
}

/// The answers of [`settles`] to `describe-provider` and `enrollment-preflight`.
fn settling(enrollment: &str) -> [serde_json::Value; 2] {
    let info = serde_json::json!({"kind": "provider-info", "id": 0, "info": {
        "provider": "mock", "protocol": "node-provider/v1", "version": "1.0.0", "backends": [
            {"name": "metal", "node_kind": "bare-metal", "markets": [], "spaces": "mount",
             "enrollment_modes": ["secret", "fingerprint"]},
        ],
    }});
    let mut ready = serde_json::json!({
        "kind": "preflight", "id": 0, "scope": "lab", "backend": "metal",
        "enrollment": enrollment,
    });
    if enrollment == "secret" {
        ready["delivery_key"] = "key".into();
    }
    [info, ready]
}

/// `kleya launch --dry-run` with a plugin that keeps the request in `request` and gives `reply`.
fn dry_launch(reply: &str, args: &[&str]) -> (std::process::Output, String) {
    let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    let request = tmp.path().join("request");
    let script = format!(
        "{}read -r line\nprintf '%s' \"$line\" > '{}'\necho '{reply}'\n",
        settles("fingerprint"),
        request.display()
    );
    write_exec(&bin_dir.join("kleya-node-mock"), &script);
    let out = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .args(["--config", cfg_path.to_str().unwrap()])
        .args(["--provider", "mock", "launch", "--dry-run"])
        .args(["--enrollment", "fingerprint"])
        .args(args)
        .output()
        .unwrap();
    (out, fs::read_to_string(request).unwrap_or_default())
}

#[test]
fn launch_passes_the_disk_on_and_refuses_a_size_out_of_range() {
    let planned = r#"{"kind":"launched","id":3,"dry_run_summary":"plan","node":null}"#;
    for (size, sent) in [("1", 1), ("200", 200), ("65536", 65_536)] {
        let (out, request) = dry_launch(planned, &["--disk", size]);
        assert_eq!(out.status.code(), Some(0), "{size}");
        let request: serde_json::Value = serde_json::from_str(&request).unwrap();
        assert_eq!(request["spec"]["disk_gib"], sent);
        assert_eq!(request["spec"]["release_artifacts"], serde_json::json!([]));
    }
    let (out, request) = dry_launch(planned, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(!request.contains("disk_gib"), "{request}");

    for size in ["0", "65537", "-1", "100GB"] {
        let disk = format!("--disk={size}");
        let (out, request) = dry_launch(planned, &[&disk]);
        assert_eq!(out.status.code(), Some(2), "{size}");
        assert_eq!(request, "", "the plugin was started for {size}");
    }
}

#[test]
fn capacity_and_quota_have_exit_codes_of_their_own() {
    for (code, status) in [("capacity", 71), ("quota", 72), ("provider", 70)] {
        let reply =
            format!(r#"{{"kind":"error","id":3,"code":"{code}","message":"the reason of AWS"}}"#);
        let (out, _) = dry_launch(&reply, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(status), "{code}: {stderr}");
        assert!(stderr.contains("the reason of AWS"), "{stderr}");
        assert_eq!(out.stdout, b"");
    }
}

#[test]
fn an_interrupted_termination_says_that_it_may_have_happened() {
    let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    let asked = tmp.path().join("asked");
    let script = format!(
        "read -r line\necho '{}'\nread -r line\ntouch '{}'\nread -r line\n",
        r#"{"kind":"node","id":1,"node":{"provider":"mock","scope":"lab","node_id":"node-1","name":"one","backend":"metal","node_kind":"bare-metal","state":"running","managed":true}}"#,
        asked.display()
    );
    write_exec(&bin_dir.join("kleya-node-mock"), &script);
    let child = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .args(["--config", cfg_path.to_str().unwrap()])
        .args(["--provider", "mock", "terminate", "node-1", "--yes"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !asked.exists() {
        assert!(std::time::Instant::now() < deadline, "never asked");
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap());
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT).unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = own_config::without_config(&String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(10), "{stderr}");
    assert!(!stderr.contains("pass --yes"), "it was given: {stderr}");
    assert!(
        stderr.contains("the Node may be gone all the same") && stderr.contains("kleya list"),
        "{stderr}"
    );
}

#[test]
fn a_launch_with_binaries_for_every_architecture_needs_no_release_server() {
    let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    let planned = r#"{"kind":"launched","id":3,"dry_run_summary":"plan","node":null}"#;
    write_exec(
        &bin_dir.join("kleya-node-mock"),
        &format!("{}read -r line\necho '{planned}'\n", settles("fingerprint")),
    );
    let out = Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        // No request may go there, and it is refused as soon as it is read.
        .env("KLEYA_UPDATE_API_URL", "http://127.0.0.1:1")
        .args(["--config", cfg_path.to_str().unwrap()])
        .args(["--provider", "mock", "launch", "--dry-run"])
        .args(["--enrollment", "fingerprint"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
}

#[test]
fn a_plugin_that_cannot_read_the_request_is_said_to_be_of_another_version() {
    // What the plugin of an earlier release answers to a field that it does not know.
    let unread = r#"{"kind":"error","id":0,"code":"config-invalid","message":"unknown field"}"#;
    let (out, _) = dry_launch(unread, &[]);
    let stderr = own_config::without_config(&String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    for told in ["unknown field", "Kleya does not publish this plugin"] {
        assert!(stderr.contains(told), "{stderr}");
    }

    // A request that it has read and refuses says nothing about versions.
    let refused = r#"{"kind":"error","id":3,"code":"config-invalid","message":"bad region"}"#;
    let (out, _) = dry_launch(refused, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(!stderr.contains("another version"), "{stderr}");
}

/// The units of a Node whose daemons run already, so its `kleyad` may change none of them.
struct NoUnits;

#[async_trait::async_trait]
impl kleya_daemon::supervision::UnitController for NoUnits {
    async fn restart(&self, _: &CapabilityName, _: &str) -> kleya_core::Result<()> {
        Err(std::io::Error::other("no unit may be restarted").into())
    }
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

/// Tells this test program which task it supervises.
const SUPERVISOR_ARGUMENTS: &str = "KLEYA_TEST_SUPERVISOR";

/// Not a test: `kleya-noded task` for the test of all programs together.
#[tokio::test]
#[ignore = "only the supervisor of a task runs this"]
async fn supervisor_of_a_task() {
    let Ok(arguments) = std::env::var(SUPERVISOR_ARGUMENTS) else {
        return;
    };
    let arguments: Vec<&str> = arguments.split(' ').collect();
    let ["task", "--run-dir", run_dir, id] = arguments[..] else {
        panic!("{arguments:?}");
    };
    let options = node_daemon::task::SupervisorOptions {
        id: id.parse().unwrap(),
        run_dir: run_dir.into(),
        helper: None,
    };
    let token = tokio_util::sync::CancellationToken::new();
    node_daemon::task::supervise(options, token).await.unwrap();
}

/// Runs `kleya` with arguments and what it gets on stdin.
type RunCli<'a> = dyn Fn(&[&str], Option<&[u8]>) -> std::process::Output + 'a;

/// Start, list, follow, stop and remove tasks on the Node `studio`. Returns the program of one that
/// still runs.
fn check_tasks(kleya: &RunCli<'_>) -> rustix::process::Pid {
    let ok = |args: &[&str], input: Option<&[u8]>| {
        let done = kleya(args, input);
        let said = String::from_utf8_lossy(&done.stderr).into_owned();
        assert_eq!(done.status.code(), Some(0), "{args:?}: {said}");
        (String::from_utf8(done.stdout).unwrap(), said)
    };
    let start = |script: &str, input: Option<&[u8]>| {
        let args = [
            "node", "exec", "studio", "--detach", "--", "sh", "-c", script,
        ];
        ok(&args, input).0.trim_end().to_owned()
    };
    let id = start("cat; echo late >&2; exit 3", Some(b"a prompt\n"));
    let followed = ok(&["task", "log", "studio", &id, "--follow"], None);
    assert_eq!(followed.0, "a prompt\n");
    let end = format!("late\ntask {id} ended with status 3\n");
    assert!(followed.1.ends_with(&end), "{}", followed.1);
    let running = start("echo $$; exec sleep 300", None);
    let (listed, _) = ok(&["task", "list", "studio"], None);
    for (id, state) in [(&id, "ended 3"), (&running, "running")] {
        let row = format!("studio\t{id}\t{state}\tstarted ");
        assert!(listed.contains(&row), "{listed}");
    }
    let refused = kleya(&["task", "remove", "studio", &running], None);
    assert_eq!(refused.status.code(), Some(2));
    ok(&["task", "stop", "studio", &running], None);
    for id in [&id, &running] {
        ok(&["task", "remove", "studio", id], None);
        let gone = kleya(&["task", "log", "studio", id], None);
        assert_eq!(gone.status.code(), Some(3));
    }
    assert_eq!(ok(&["task", "list"], None).0, "");

    let left = start("echo $$; exec sleep 300", None);
    let begun = std::time::Instant::now();
    loop {
        let (output, _) = ok(&["task", "log", "studio", &left], None);
        if let Ok(process) = output.trim_end().parse() {
            return rustix::process::Pid::from_raw(process).unwrap();
        }
        assert!(begun.elapsed() < std::time::Duration::from_secs(10));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)]
async fn full_cli_to_kleyad_to_noded_loopback_e2e() {
    use kleya_cli::node::manual_enroll_nonce;
    use kleya_core::{remote::Enrollment, PluginName};
    use kleya_daemon::{core_session::DaemonCoreHandler, supervision::CapabilitySupervisor};
    use kleya_ipc::{HostBinding, HostBindingState, NodeKind};
    use kleya_net::{
        identity::{save_host_binding, HostIdentity},
        router::{BusRouter, BusServer},
        transport::{bind_endpoint, close_endpoint},
    };
    use node_core::NodeReadinessProbe;
    use node_daemon::bus::{run_node_daemon, NodeDaemonOptions};
    use std::{net::SocketAddr, sync::Arc, time::Duration};
    use tokio_util::sync::CancellationToken;

    let (tmp, bin_dir, ctrl_run, cfg_path) = setup_env_dir();
    let local_noded = bin_dir.join("kleya-noded");
    let ctrl_state = tmp.path().join("ctrl-state");
    let node_state = tmp.path().join("node-state");
    let node_run = tmp.path().join("node-run");
    let node_home = tmp.path().join("node-home");
    let daemon_machine_state = tmp.path().join("noded-state");
    kleya_net::storage::private_dir(&ctrl_state).unwrap();
    kleya_net::storage::private_dir(&node_state).unwrap();
    fs::create_dir_all(&node_home).unwrap();

    let ctrl_id = Arc::new(HostIdentity::load_or_create(&ctrl_state, true).unwrap());
    let node_id = Arc::new(HostIdentity::load_or_create(&node_state, true).unwrap());

    let ctrl_ep = bind_endpoint(
        ctrl_id.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        true,
    )
    .await
    .unwrap();
    let node_ep = bind_endpoint(
        node_id.transport.clone(),
        vec![AlpnName::core_v1().as_bytes().to_vec()],
        true,
    )
    .await
    .unwrap();

    let node_addrs: Vec<String> = node_ep
        .bound_sockets()
        .into_iter()
        .filter(SocketAddr::is_ipv4)
        .map(|s| format!("127.0.0.1:{}", s.port()))
        .collect();
    let direct_addrs_env = node_addrs.join(",");

    let ctrl_router = Arc::new(BusRouter::new(
        ctrl_ep.clone(),
        Arc::clone(&ctrl_id),
        kleya_daemon::LOCAL_REVISION.to_owned(),
    ));
    let node_router = Arc::new(BusRouter::new(
        node_ep.clone(),
        Arc::clone(&node_id),
        kleya_daemon::LOCAL_REVISION.to_owned(),
    ));

    // Seed Node's pending binding expecting manual fingerprint enrollment from Controller.
    let pending_node_binding = HostBinding {
        node_kind: NodeKind::BareMetal,
        provider: PluginName::new("manual").unwrap(),
        scope: "manual".into(),
        host_id: "studio".into(),
        nonce: manual_enroll_nonce(&ctrl_id.endpoint_id(), "studio"),
        delivery_key: None,
        controller: ctrl_id.endpoint_id(),
        node_endpoint: None,
        node_pqc: None,
        pairing_key: None,
        enrollment: Enrollment::Fingerprint,
        state: HostBindingState::Pending,
        revoke_acknowledged: false,
    };
    save_host_binding(&pending_node_binding, &node_state.join("binding.json")).unwrap();

    let ctrl_handler = Arc::new(DaemonCoreHandler::new(ctrl_state));
    let mut node_handler = DaemonCoreHandler::new(node_state);
    let node_bin = tmp.path().join("node-bin");
    kleya_net::storage::private_dir(&node_bin).unwrap();
    let supervisor = CapabilitySupervisor::new(node_bin.clone(), Arc::new(NoUnits));
    node_handler.supervisor = Some(Arc::new(supervisor));
    let node_handler = Arc::new(node_handler);

    let ctrl_server =
        BusServer::bind(&ctrl_run, Arc::clone(&ctrl_router), Some(ctrl_handler)).unwrap();
    let node_server =
        BusServer::bind(&node_run, Arc::clone(&node_router), Some(node_handler)).unwrap();

    let cancel = CancellationToken::new();
    let ctrl_srv_task = tokio::spawn(ctrl_server.run(cancel.clone()));
    let node_srv_task = tokio::spawn(node_server.run(cancel.clone()));

    // The supervisor of a task has a process of its own, which is this test program.
    let supervisor = tmp.path().join("supervisor");
    let own = std::env::current_exe().unwrap();
    let supervise = format!(
        "{SUPERVISOR_ARGUMENTS}=\"$*\" exec '{}' --exact supervisor_of_a_task --ignored",
        own.display()
    );
    write_exec(&supervisor, &supervise);

    // Spawn real `kleya-noded` registered on Node `kleyad`.
    let noded_opts = NodeDaemonOptions {
        readiness: NodeReadinessProbe::Immediate,
        state_dir: daemon_machine_state,
        home_dir: node_home.clone(),
        kleyad_socket: None,
        run_dir: Some(node_run.clone()),
        system_node: false,
        helper: None,
        task_starter: node_daemon::tasks::launch::TaskStarter::Process(supervisor),
    };
    let noded_task = tokio::spawn(run_node_daemon(noded_opts, cancel.clone()));
    for _ in 0..60 {
        if node_router.registered_capability_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(node_router.registered_capability_count(), 1);

    let home = tmp.path().to_path_buf();
    let cfg_str = cfg_path.to_str().unwrap().to_owned();
    let node_fingerprint = node_id.fingerprint().to_string();
    let node_ep_hex = node_id.endpoint_id().to_string();
    let work_dir = tmp.path().join("work");
    fs::create_dir_all(&work_dir).unwrap();
    let routers = [Arc::clone(&ctrl_router), Arc::clone(&node_router)];

    tokio::task::spawn_blocking(move || {
        let run_cli = |extra_env: &[(&str, &str)], args: &[&str], stdin_data: Option<&[u8]>| {
            let mut cmd = Command::new(kleya_bin());
            cmd.env("HOME", &home)
                .env("KLEYA_RUNTIME_DIR", &ctrl_run)
                .env("KLEYA_PEER_DIRECT_ADDRS", &direct_addrs_env)
                .env("KLEYA_ALLOW_REVISION_MISMATCH", "1")
                .args(["--config", &cfg_str])
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            if let Some(bytes) = stdin_data {
                let mut child = cmd.stdin(Stdio::piped()).spawn().unwrap();
                child.stdin.take().unwrap().write_all(bytes).unwrap();
                child.wait_with_output().unwrap()
            } else {
                cmd.stdin(Stdio::null()).output().unwrap()
            }
        };

        // 1. `kleya daemon status` connects to real `kleyad` without deadlocking on BusHello!
        let st = run_cli(&[], &["daemon", "status"], None);
        assert!(
            st.status.success(),
            "{}",
            String::from_utf8_lossy(&st.stderr)
        );
        assert!(String::from_utf8_lossy(&st.stdout).contains("running endpoint="));

        // 2. Wrong fingerprint is rejected fail-closed.
        let wrong_fp = "f".repeat(64);
        let bad_enroll = run_cli(
            &[],
            &[
                "node",
                "enroll",
                "studio",
                "--fingerprint",
                &wrong_fp,
                "--endpoint",
                &node_ep_hex,
            ],
            None,
        );
        assert!(!bad_enroll.status.success());

        // 3. Real `kleya/core/1` PQC enrollment succeeds with the true host fingerprint.
        let enroll = run_cli(
            &[],
            &[
                "node",
                "enroll",
                "studio",
                "--fingerprint",
                &node_fingerprint,
                "--endpoint",
                &node_ep_hex,
            ],
            None,
        );
        assert!(
            enroll.status.success(),
            "enroll stderr={}",
            String::from_utf8_lossy(&enroll.stderr)
        );

        // 4. `kleya cap list --node studio --json` queries remote `kleyad` over parked PQC session.
        let caps = run_cli(&[], &["cap", "list", "--node", "studio", "--json"], None);
        assert!(
            caps.status.success(),
            "caps stderr={}",
            String::from_utf8_lossy(&caps.stderr)
        );
        let caps_json: serde_json::Value = serde_json::from_slice(&caps.stdout).unwrap();
        assert_eq!(caps_json["items"][0]["capability"], "nodes");
        assert_eq!(caps_json["items"][0]["alpn"], "kleya/node/1");

        // 4b. Without a local binary, `cap update --node` sends nothing and `cap enable --node`
        // says that none was pushed. Neither reports an update.
        let update = run_cli(&[], &["cap", "update", "nodes", "--node", "studio"], None);
        let said = String::from_utf8_lossy(&update.stderr);
        assert_eq!(update.status.code(), Some(2), "{said}");
        assert!(said.contains("nothing was sent to studio"), "{said}");
        assert_eq!(update.stdout, b"");
        let enable = run_cli(&[], &["cap", "enable", "nodes", "--node", "studio"], None);
        let said = String::from_utf8_lossy(&enable.stderr);
        assert!(said.contains("no binary was pushed to studio"), "{said}");
        // Nor is one that the Node could not run.
        write_exec(&local_noded, "exit 0");
        fs::write(&local_noded, b"not an executable").unwrap();
        let update = run_cli(&[], &["cap", "update", "nodes", "--node", "studio"], None);
        let said = String::from_utf8_lossy(&update.stderr);
        assert_eq!(update.status.code(), Some(2), "{said}");
        assert!(said.contains("operating system"), "{said}");
        fs::remove_file(&local_noded).unwrap();

        // 4c. A new `kleya-spaced` is only put in place. No unit has to be enabled for it.
        let enable_spaces = ["cap", "enable", "spaces", "--node", "studio"];
        let enable = run_cli(&[], &enable_spaces, None);
        let said = String::from_utf8_lossy(&enable.stderr);
        assert_eq!(enable.status.code(), Some(74), "{said}");
        assert!(said.contains("kleya-spaced is not installed on that host"), "{said}");
        let (ours, theirs) = (bin_dir.join("kleya-spaced"), node_bin.join("kleya-spaced"));
        for (action, version, done) in [
            ("enable", "exit 1", "enabled capability 'spaces' on studio\n"),
            ("update", "exit 2", "updated capability 'spaces' on studio\n"),
        ] {
            write_exec(&ours, version);
            let out = run_cli(&[], &["cap", action, "spaces", "--node", "studio"], None);
            let said = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(0), "{action}: {said}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), done);
            assert_eq!(fs::read(&theirs).unwrap(), fs::read(&ours).unwrap());
        }
        fs::remove_file(&ours).unwrap();
        // It stays enabled without another push.
        let enable = run_cli(&[], &enable_spaces, None);
        let said = String::from_utf8_lossy(&enable.stderr);
        assert_eq!(enable.status.code(), Some(0), "{said}");
        assert!(said.contains("no binary was pushed to studio"), "{said}");

        // 5. `--expected-account` scope pinning rejects mismatched scope with exit code 2.
        let bad_scope = run_cli(
            &[],
            &[
                "--expected-account",
                "wrong-account",
                "node",
                "exec",
                "studio",
                "--",
                "/bin/echo",
                "nope",
            ],
            None,
        );
        assert_eq!(bad_scope.status.code(), Some(2));

        // 6. `kleya node configure` writes machine settings over `kleya/node/1`.
        let machine_path = work_dir.join("machine.json");
        fs::write(
            &machine_path,
            r#"{"version":1,"env":{"MESH_TAG":"pqc-verified"}}"#,
        )
        .unwrap();
        let cfg_out = run_cli(
            &[],
            &[
                "node",
                "configure",
                "studio",
                machine_path.to_str().unwrap(),
            ],
            None,
        );
        assert!(
            cfg_out.status.success(),
            "configure stderr={}",
            String::from_utf8_lossy(&cfg_out.stderr)
        );

        // 7. `kleya node exec` pumps zstd-compressed stdin, stdout, and stderr end-to-end.
        let exec_out = run_cli(
            &[],
            &[
                "node",
                "exec",
                "studio",
                "--",
                "/bin/sh",
                "-c",
                "cat; printf ':%s' \"$MESH_TAG\"; printf 'err-stream' >&2",
            ],
            Some(b"stdin-payload"),
        );
        assert!(
            exec_out.status.success(),
            "exec stderr={}",
            String::from_utf8_lossy(&exec_out.stderr)
        );
        assert_eq!(exec_out.stdout, b"stdin-payload:pqc-verified");
        assert_eq!(exec_out.stderr, b"err-stream");

        // 7b. `kleya` on the Node reaches the daemons that started it.
        let listed = run_cli(
            &[],
            &["node", "exec", "studio", "--", kleya_bin(), "cap", "list", "--json"],
            None,
        );
        let said = String::from_utf8_lossy(&listed.stderr);
        assert_eq!(listed.status.code(), Some(0), "{said}");
        let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
        let nodes = listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["capability"] == "nodes");
        assert_eq!(nodes.unwrap()["running"], true, "{listed}");

        // 7c. A program that the Node refuses before it opens any stream ends the command at once.
        let configure = |document: &str| {
            fs::write(&machine_path, document).unwrap();
            let file = machine_path.to_str().unwrap();
            let done = run_cli(&[], &["node", "configure", "studio", file], None);
            assert!(done.status.success(), "{done:?}");
        };
        let gone = node_home.join("gone");
        fs::create_dir(&gone).unwrap();
        configure(r#"{"version":1,"cwd":"gone"}"#);
        fs::remove_dir(&gone).unwrap();
        let asked = std::time::Instant::now();
        let refused = run_cli(&[], &["node", "exec", "studio", "--", "/bin/true"], None);
        let said = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(2), "{said}");
        assert!(said.contains("working directory is missing"), "{said}");
        // Without the reason, it would wait 30 seconds for the streams.
        assert!(asked.elapsed() < Duration::from_secs(15), "{said}");
        // `kleya` has only left, and that ends the session on both hosts.
        for router in &routers {
            let left = std::time::Instant::now();
            while router.active_session_count() > 0 {
                assert!(left.elapsed() < Duration::from_secs(10), "a session is left");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        configure(r#"{"version":1,"env":{"MESH_TAG":"pqc-verified"}}"#);

        // 8. `kleya node apply` executes script + commands, draining step stdout/stderr before Drained.
        let script_path = work_dir.join("setup.sh");
        fs::write(&script_path, "printf 'step1-ok\\n'\n").unwrap();
        let job_path = work_dir.join("job.json");
        fs::write(
            &job_path,
            r#"{"version":1,"script":"setup.sh","commands":[["/bin/sh","-c","printf 'step2-ok\n'"]]}"#,
        )
        .unwrap();
        let apply_out = run_cli(
            &[],
            &["node", "apply", "studio", job_path.to_str().unwrap()],
            None,
        );
        assert!(
            apply_out.status.success(),
            "apply stderr={}",
            String::from_utf8_lossy(&apply_out.stderr)
        );
        assert_eq!(apply_out.stdout, b"step1-ok\nstep2-ok\n");

        // 9. `kleya node copy` uploads, refuses overwrite without --force, and resumes partial download.
        let src_file = work_dir.join("payload.bin");
        let payload: Vec<u8> = (0..=255u8).cycle().take(90_000).collect();
        fs::write(&src_file, &payload).unwrap();
        let up = run_cli(
            &[],
            &[
                "node",
                "copy",
                "studio",
                src_file.to_str().unwrap(),
                ":uploaded.bin",
            ],
            None,
        );
        assert!(
            up.status.success(),
            "upload stderr={}",
            String::from_utf8_lossy(&up.stderr)
        );
        assert_eq!(fs::read(node_home.join("uploaded.bin")).unwrap(), payload);

        let up_dup = run_cli(
            &[],
            &[
                "node",
                "copy",
                "studio",
                src_file.to_str().unwrap(),
                ":uploaded.bin",
            ],
            None,
        );
        assert_eq!(up_dup.status.code(), Some(2));

        let dst_file = work_dir.join("downloaded.bin");
        let part_file = work_dir.join("downloaded.bin.kleya-part");
        fs::write(&part_file, &payload[..12_345]).unwrap();
        fs::set_permissions(&part_file, fs::Permissions::from_mode(0o600)).unwrap();
        let down = run_cli(
            &[],
            &[
                "node",
                "copy",
                "studio",
                ":uploaded.bin",
                dst_file.to_str().unwrap(),
                "--resume",
            ],
            None,
        );
        assert!(
            down.status.success(),
            "download stderr={}",
            String::from_utf8_lossy(&down.stderr)
        );
        assert_eq!(fs::read(&dst_file).unwrap(), payload);
        assert!(!part_file.exists());

        // 9b. What a process on the Node writes arrives as it is.
        let kleya = |args: &[&str]| {
            let mut cmd = Command::new(kleya_bin());
            cmd.env("HOME", &home)
                .env("KLEYA_RUNTIME_DIR", &ctrl_run)
                .env("KLEYA_PEER_DIRECT_ADDRS", &direct_addrs_env)
                .env("KLEYA_ALLOW_REVISION_MISMATCH", "1")
                .args(["--config", &cfg_str])
                .args(args)
                .stdin(Stdio::null());
            cmd
        };
        display_text::streams::check(&kleya, &node_home, &work_dir);

        // 9c. A Library is attached, compared and removed.
        library_nodes::check(&kleya, &home, &node_home);
        #[cfg(not(target_os = "macos"))]
        {
            let credentials = library_nodes::credentials::check(&kleya, &home, &node_home);
            tokio::runtime::Handle::current().block_on(credentials);
        }

        // 9b. A task goes on without `kleya`, and is listed, read, stopped and removed.
        let running = check_tasks(&|args, input| run_cli(&[], args, input));

        // 10. `kleya node revoke` revokes the binding here and then on the Node. Once the Node
        // has acknowledged, repeating the command tells it nothing.
        let mut lines = String::from("revoked node 'studio' (closed 1 sessions)\n");
        for _ in 0..2 {
            let rev = run_cli(&[], &["node", "revoke", "studio"], None);
            let said = String::from_utf8_lossy(&rev.stderr);
            assert_eq!(rev.status.code(), Some(0), "revoke stderr={said}");
            assert!(!said.contains("Space grants"), "{said}");
            lines.push_str("node acknowledged the revocation\n");
            assert_eq!(String::from_utf8_lossy(&rev.stdout), lines);
            lines = "revoked node 'studio' (closed 0 sessions)\n".into();
        }
        // The Node ends its tasks after it has acknowledged that.
        let revoked = std::time::Instant::now();
        while rustix::process::test_kill_process(running).is_ok() {
            assert!(revoked.elapsed() < Duration::from_secs(10), "the task goes on");
            std::thread::sleep(Duration::from_millis(25));
        }
        let blocked: [&[&str]; 2] = [
            &["node", "exec", "studio", "--", "/bin/echo", "blocked"],
            &["space", "attach", "demo", "--node", "studio"],
        ];
        for args in blocked {
            let after_rev = run_cli(&[], args, None);
            let said = String::from_utf8_lossy(&after_rev.stderr);
            assert_eq!(after_rev.status.code(), Some(2), "{said}");
            assert!(said.contains("revoked on this host"), "{said}");
        }
    })
    .await
    .unwrap();

    cancel.cancel();
    let _ = noded_task.await;
    let _ = ctrl_srv_task.await;
    let _ = node_srv_task.await;
    close_endpoint(&ctrl_ep).await;
    close_endpoint(&node_ep).await;
}

/// One Space whose `kleya-spaced worker` is a script that logs requests and gives set replies.
struct RecoverHost {
    tmp: tempfile::TempDir,
    cfg_path: PathBuf,
    manifest: SpaceManifest,
}

const MARK: &str = "7:1760000000:abababababababababababababababababababababababababababababababab";

impl RecoverHost {
    fn new() -> Self {
        let (tmp, bin_dir, _run_dir, cfg_path) = setup_env_dir();
        let dir = tmp.path().display().to_string();
        write_exec(
            &bin_dir.join("kleya-spaced"),
            &format!(
                r#"request=$(cat)
case "$request" in
  '{{"kind":"access-read"'*) cat '{dir}/access'; exit ;;
esac
printf '%s\n' "$request" >> '{dir}/requests'
case "$request" in
  '{{"kind":"init-check"'*) echo '{{"kind":"init-state","state":"empty","found":null}}' ;;
  '{{"kind":"init"'*) echo '{{"kind":"ok"}}' ;;
  '{{"kind":"recover-check"'*) cat '{dir}/check' ;;
  '{{"kind":"recover-copied"'*) cat '{dir}/copied' ;;
  '{{"kind":"recover-'[lr]*'"apply":null}}') cat '{dir}/plan' ;;
  '{{"kind":"recover-'[lr]*) cat '{dir}/lease' ;;
esac"#
            ),
        );
        let output = kleya_in(
            &tmp,
            &cfg_path,
            &["init", "alpha", "--bucket", "test-bucket"],
        )
        .stdin(Stdio::null())
        .output()
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut requests = requests_in(&tmp);
        let Some(WorkerRequest::Init { manifest, .. }) = requests.pop() else {
            panic!("expected one init request");
        };
        fs::remove_file(tmp.path().join("requests")).unwrap();
        let host = Self {
            tmp,
            cfg_path,
            manifest: *manifest,
        };
        host.reply("access", &first_generation());
        host
    }

    fn reply(&self, file: &str, response: &WorkerResponse) {
        let encoded = serde_json::to_vec(response).unwrap();
        fs::write(self.tmp.path().join(file), encoded).unwrap();
    }

    fn report(
        &self,
        failures: &[(&str, RecordFailureReason)],
        window: Option<StoreCopyWindow>,
    ) -> WorkerResponse {
        let failure = |(key, reason): &(&str, RecordFailureReason)| RecordFailure {
            key: (*key).to_owned(),
            reason: *reason,
        };
        WorkerResponse::RecoverReport {
            records_checked: 5,
            failures: failures.iter().map(failure).collect(),
            failures_total: failures.len() as u64,
            proposed_window: window,
            manifest: Box::new(self.manifest.clone()),
            manifest_etag: "\"etag-1\"".into(),
        }
    }

    /// Run `kleya space recover alpha <args>`, answering on a terminal if there is an answer.
    /// Returns the exit code, stdout, stderr and the requests that reached the worker.
    fn recover(
        &self,
        args: &[&str],
        answer: Option<&str>,
    ) -> (i32, String, String, Vec<WorkerRequest>) {
        let args = [&["recover", "alpha"], args].concat();
        let mut command = kleya_in(&self.tmp, &self.cfg_path, &args);
        let mut terminal = None;
        command.stdin(Stdio::null());
        if let Some(answer) = answer {
            let pty = nix::pty::openpty(None, None).unwrap();
            command.stdin(Stdio::from(pty.slave));
            let mut master = fs::File::from(pty.master);
            master.write_all(answer.as_bytes()).unwrap();
            terminal = Some(master);
        }
        let output = command.output().unwrap();
        drop(terminal);
        let requests = requests_in(&self.tmp);
        let _ = fs::remove_file(self.tmp.path().join("requests"));
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
            requests,
        )
    }
}

/// Answer to `access-read` for a Space without an access record.
fn first_generation() -> WorkerResponse {
    WorkerResponse::AccessState(Box::new(AccessReading {
        records: vec![],
        etag: None,
        store_time: 1_760_000_000,
        members: vec![],
        members_total: 0,
        undelivered: vec![],
        undelivered_total: 0,
        leases: vec![],
    }))
}

fn kleya_in(tmp: &tempfile::TempDir, cfg_path: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(kleya_bin());
    command
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", tmp.path().join("run"))
        .env("KLEYA_SPACES_DIR", tmp.path().join("spaces"))
        .args(["--config", cfg_path.to_str().unwrap(), "space"])
        .args(args);
    command
}

fn requests_in(tmp: &tempfile::TempDir) -> Vec<WorkerRequest> {
    let Ok(text) = fs::read_to_string(tmp.path().join("requests")) else {
        return Vec::new();
    };
    let lines = text.lines();
    lines.map(|l| serde_json::from_str(l).unwrap()).collect()
}

const COPIED: StoreCopyWindow = StoreCopyWindow {
    copied_after: 1_760_000_000,
    copied_before: 1_760_000_600,
};

#[test]
fn space_recover_checks_records_and_exits_1_if_any_fails() {
    let host = RecoverHost::new();
    host.reply("check", &host.report(&[], None));
    let (code, out, _, requests) = host.recover(&[], None);
    assert_eq!(code, 0);
    assert!(out.contains("records_checked=5 failures=0"), "{out}");
    assert!(matches!(requests[..], [WorkerRequest::RecoverCheck { .. }]));

    let failures = [("leases/ws-ab.sealed", RecordFailureReason::RolledBack)];
    host.reply("check", &host.report(&failures, None));
    let (code, out, _, _) = host.recover(&[], None);
    assert_eq!(code, 1);
    assert!(
        out.contains("reason=rolled-back key=leases/ws-ab.sealed"),
        "{out}"
    );

    let refused = WorkerResponse::Error {
        code: SpaceIpcErrorCode::Invalid,
        reason: "Space 'alpha' has no manifest.sealed".into(),
    };
    host.reply("check", &refused);
    assert_eq!(host.recover(&[], None).0, 2);
}

#[test]
fn space_recover_copied_signs_a_window_only_after_consent() {
    let host = RecoverHost::new();
    // Nothing fails because of time: no question, and the exit code of the plain check.
    host.reply("check", &host.report(&[], None));
    let (code, _, err, requests) = host.recover(&["--copied"], None);
    assert_eq!((code, requests.len()), (0, 1), "{err}");
    assert!(!err.contains("[y/N]"), "{err}");
    let grant = ("peers/ab.sealed", RecordFailureReason::Grant);
    host.reply("check", &host.report(&[grant], None));
    let (code, _, _, requests) = host.recover(&["--copied"], None);
    assert_eq!((code, requests.len()), (1, 1));

    let time = ("roots/coord.sealed", RecordFailureReason::Time);
    host.reply("check", &host.report(&[time], Some(COPIED)));
    host.reply("copied", &WorkerResponse::Ok);
    for answer in [None, Some("n\n"), Some("\n")] {
        let (code, _, _, requests) = host.recover(&["--copied"], answer);
        assert_eq!((code, requests.len()), (10, 1), "{answer:?}");
    }
    let (code, out, err, mut requests) = host.recover(&["--copied"], Some("y\n"));
    assert_eq!((code, requests.len()), (0, 2), "{err}");
    assert!(out.contains("from=2025-10-09T08:53:20Z"), "{out}");
    assert!(err.contains("1 of the listed records"), "{err}");
    let Some(WorkerRequest::RecoverCopied {
        config,
        subkeys,
        manifest,
        if_match,
    }) = requests.pop()
    else {
        panic!("expected recover-copied");
    };
    assert_eq!(if_match, "\"etag-1\"");
    assert_eq!(manifest.store_copies, [COPIED]);
    verify_space_manifest(&manifest, &config.space_id, &subkeys.domain_keys).unwrap();

    host.reply("copied", &host.report(&[grant], None));
    let (code, out, _, _) = host.recover(&["--copied"], Some("y\n"));
    assert_eq!(code, 1);
    assert!(out.contains("reason=grant key=peers/ab.sealed"), "{out}");
}

fn lease_plan(source: PlanSource) -> RecoverPlan {
    let restores = !matches!(source, PlanSource::Empty | PlanSource::None);
    let author = SpaceEndpoint::from_bytes([0x3f; 32]);
    RecoverPlan {
        workspace: WorkspaceName::new("agent-1").unwrap(),
        reason: LeaseFailureReason::Incomplete,
        source,
        base_snapshot: restores.then(|| SpaceDigest::hash(b"snapshot")),
        base_epoch: restores.then_some(6),
        base_created_at: restores.then_some(1_760_000_000),
        base_author: restores.then_some(author),
        newer: None,
        lost_from: Some(SpaceDigest::hash(b"damaged")),
        lost_epoch: Some(7),
        lost_created_at: Some(1_760_003_600),
        lost_files: vec!["repo/src/main.rs".into()],
        lost_files_total: 2,
        lost_parts: 0,
        lost_digest: Some(SpaceDigest::hash(b"paths")),
        lease_etag: Some("\"etag-7\"".into()),
    }
}

fn plan_reply(plan: &RecoverPlan) -> WorkerResponse {
    WorkerResponse::RecoverPlan(Box::new(plan.clone()))
}

#[test]
fn space_recover_ws_carries_out_only_the_plan_that_was_confirmed() {
    let host = RecoverHost::new();
    let plan = lease_plan(PlanSource::Store);
    host.reply("plan", &plan_reply(&plan));
    let recovered = WorkerResponse::LeaseRecovered {
        workspace: WorkspaceName::new("agent-1").unwrap(),
        epoch: 8,
        root_snapshot: SpaceDigest::hash(b"snapshot"),
        source: RecoveredSource::Store,
        files_left_out: 0,
    };
    host.reply("lease", &recovered);
    let args = ["--ws", "agent-1", "--mark", MARK];
    let loss = ["--ws", "agent-1", "--accept-loss"];
    for (args, answer) in [
        (&args[..], None),
        (&args[..], Some("no\n")),
        (&loss[..], None),
        (&loss[..], Some("\n")),
    ] {
        let (code, _, err, requests) = host.recover(args, answer);
        assert_eq!((code, requests.len()), (10, 1), "{args:?}: {err}");
        assert!(err.contains("fails: incomplete"), "{err}");
    }

    let (code, out, err, requests) = host.recover(&args, Some("yes\n"));
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("epoch=8") && out.contains("source=store files_left_out=0"),
        "{out}"
    );
    assert!(err.contains("  repo/src/main.rs\n  and 1 more\n"), "{err}");
    assert!(err.contains("(epoch 6, written by 3f3f…3f)?"), "{err}");
    assert!(err.contains("[y/N]"), "{err}");
    let mut confirmed = Vec::new();
    let mut signers = Vec::new();
    for request in requests {
        let WorkerRequest::RecoverLease {
            authority,
            mark,
            accept_loss,
            apply,
            ..
        } = request
        else {
            panic!("expected recover-lease");
        };
        assert_eq!(
            (mark.unwrap().to_string().as_str(), accept_loss),
            (MARK, false)
        );
        assert_eq!(authority.workspace.as_str(), "agent-1");
        let grant = &authority.grant;
        let limited_to = grant.workspaces.iter().map(WorkspaceName::as_str);
        assert_eq!(limited_to.collect::<Vec<_>>(), ["agent-1"]);
        assert_eq!(grant.expires_at - grant.issued_at, 14_400);
        signers.push(grant.member_public_key.clone());
        confirmed.push(apply);
    }
    assert_eq!(confirmed, [None, Some(plan.confirmed())]);
    // The operator may take longer to answer than a grant lasts, so each run has its own.
    assert_ne!(signers[0], signers[1]);
}

#[test]
fn space_recover_ws_exits_0_if_the_lease_passes_and_74_if_nothing_can_be_decided() {
    let host = RecoverHost::new();
    host.reply("plan", &WorkerResponse::Ok);
    let (code, out, err, requests) = host.recover(&["--ws", "agent-1"], None);
    assert_eq!((code, requests.len()), (0, 1), "{err}");
    assert!(out.contains("nothing changed"), "{out}");
    assert!(!err.contains("[y/N]"), "{err}");

    let failed = |reason: &str| WorkerResponse::Error {
        code: SpaceIpcErrorCode::Io,
        reason: reason.into(),
    };
    host.reply("plan", &failed("listing of 'packlets/' timed out"));
    let (code, _, err, requests) = host.recover(&["--ws", "agent-1"], Some("y\n"));
    assert_eq!((code, requests.len()), (74, 1), "{err}");
    assert!(err.contains("'packlets/' timed out"), "{err}");

    // The bucket changes while the question is open.
    host.reply("plan", &plan_reply(&lease_plan(PlanSource::Other)));
    host.reply("lease", &failed("nothing was changed: the stored lease"));
    let (code, _, err, requests) = host.recover(&["--ws", "agent-1"], Some("y\n"));
    assert_eq!((code, requests.len()), (74, 2), "{err}");
    assert!(err.contains("nothing was changed"), "{err}");
}

/// The question may stay open for hours, so it must be possible to leave it with Ctrl-C.
#[test]
fn space_recover_questions_end_with_an_interrupt() {
    let host = RecoverHost::new();
    host.reply("plan", &plan_reply(&lease_plan(PlanSource::Other)));
    let time = ("roots/coord.sealed", RecordFailureReason::Time);
    host.reply("check", &host.report(&[time], Some(COPIED)));
    for args in [&["--ws", "agent-1"][..], &["--copied"][..]] {
        let args = [&["recover", "alpha"], args].concat();
        let pty = nix::pty::openpty(None, None).unwrap();
        let mut command = kleya_in(&host.tmp, &host.cfg_path, &args);
        command.stdin(Stdio::from(pty.slave));
        command.stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (mut shown, mut byte) = (String::new(), [0]);
        while !shown.ends_with("[y/N] ") {
            assert_eq!(stderr.read(&mut byte).unwrap(), 1, "{shown}");
            shown.push(char::from(byte[0]));
        }
        let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id()).unwrap());
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{args:?} still waits for an answer");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(130), "{args:?}");
        assert_eq!(requests_in(&host.tmp).len(), 1, "{args:?}");
        fs::remove_file(host.tmp.path().join("requests")).unwrap();
        drop(pty.master);
    }
}

#[test]
fn space_recover_ws_exits_1_if_no_complete_snapshot_is_left() {
    let host = RecoverHost::new();
    host.reply("plan", &plan_reply(&lease_plan(PlanSource::None)));
    let (code, out, err, requests) = host.recover(&["--ws", "agent-1"], Some("y\n"));
    assert_eq!((code, requests.len()), (1, 1), "{err}");
    assert!(out.contains("  repo/src/main.rs\n  and 1 more\n"), "{out}");
    assert!(!err.contains("[y/N]"), "{err}");

    host.reply("plan", &plan_reply(&lease_plan(PlanSource::Empty)));
    let args = ["--ws", "agent-1", "--accept-loss"];
    let (code, _, err, requests) = host.recover(&args, Some("n\n"));
    assert_eq!((code, requests.len()), (10, 1), "{err}");
    assert!(err.contains("The workspace will be empty."), "{err}");
    let asked_for_loss = |request: &WorkerRequest| {
        matches!(
            request,
            WorkerRequest::RecoverLease {
                accept_loss: true,
                ..
            }
        )
    };
    assert!(requests.iter().all(asked_for_loss));
}

#[test]
fn space_recover_ws_prints_a_mark_that_can_be_used_as_printed() {
    let host = RecoverHost::new();
    let mut plan = lease_plan(PlanSource::Mark);
    plan.newer = Some(NewerSnapshot {
        snapshot: SpaceDigest::from_bytes([0xab; 32]),
        epoch: 7,
        created_at: 1_760_000_000,
        author: SpaceEndpoint::from_bytes([0x3f; 32]),
        mark: MARK.parse().unwrap(),
    });
    host.reply("plan", &plan_reply(&plan));
    let (code, _, err, _) = host.recover(&["--ws", "agent-1"], Some("n\n"));
    assert_eq!(code, 10, "{err}");
    assert!(err.contains("a newer complete snapshot exists"), "{err}");
    let (_, rest) = err.split_once("answer no and add --mark ").unwrap();
    let printed = rest.split_whitespace().next().unwrap();
    let args = ["--ws", "agent-1", "--mark", printed];
    let (_, _, _, mut requests) = host.recover(&args, None);
    let Some(WorkerRequest::RecoverLease { mark, .. }) = requests.pop() else {
        panic!("expected recover-lease");
    };
    assert_eq!(mark, plan.newer.map(|newer| newer.mark));
}

#[test]
fn space_recover_refuses_bad_arguments_without_starting_the_worker() {
    let host = RecoverHost::new();
    let (upper, root) = (MARK.to_uppercase(), format!("coord:{MARK}"));
    for args in [
        &["--copied", "--ws", "agent-1"][..],
        &["--mark", MARK][..],
        &["--copied", "--mark", MARK][..],
        &["--accept-loss"][..],
        &["--copied", "--accept-loss"][..],
        &["--ws", "agent-1", "--mark", "7:1760000000"][..],
        &["--ws", "agent-1", "--mark", &MARK[..MARK.len() - 1]][..],
        &["--ws", "agent-1", "--mark", &upper][..],
        &["--ws", "Not A Name"][..],
        &["--ws", "agent-1", "--mark", MARK, "--mark", MARK][..],
        &["--ws", "agent-1", "--mark", &root][..],
        &["--shared", "--ws", "agent-1"][..],
        &["--shared", "--copied"][..],
        &["--shared", "--lost-record"][..],
        &["--shared", "--mark", MARK][..],
        &["--shared", "--mark", &root, "--mark", &root][..],
        &["--shared", "--mark", &format!("other:{MARK}")][..],
        &["--shared", "--mark", &format!("coord:{upper}")][..],
    ] {
        let (code, _, err, requests) = host.recover(args, Some("y\n"));
        assert_eq!((code, requests.len()), (2, 0), "{args:?}: {err}");
    }
}

fn root_plan(slice: SharedSlice, source: PlanSource) -> RootPlan {
    let is_restored = source == PlanSource::Other;
    let base = SpaceDigest::from_bytes([1; 32]);
    RootPlan {
        slice,
        reason: RootFailureReason::Missing,
        source,
        mark: None,
        base_snapshot: is_restored.then_some(base),
        base_seq: is_restored.then_some(6),
        base_created_at: is_restored.then_some(1_760_000_000),
        base_author: is_restored.then(|| SpaceEndpoint::from_bytes([0x3f; 32])),
        newer: None,
        lost_from: Some(SpaceDigest::from_bytes([2; 32])),
        lost_files: vec!["shared/plan.txt".into()],
        lost_files_total: 2,
        lost_parts: 0,
        lost_digest: Some(SpaceDigest::from_bytes([9; 32])),
        root_etag: None,
    }
}

#[test]
fn space_recover_shared_carries_out_the_plans_that_were_confirmed() {
    let host = RecoverHost::new();
    let plans = SharedSlice::ALL.map(|slice| root_plan(slice, PlanSource::Other));
    let reply = WorkerResponse::RecoverRootsPlan {
        roots: plans.to_vec(),
    };
    host.reply("plan", &reply);
    let given: NamedRootMark = format!("coord:{MARK}").parse().unwrap();
    let mut written = RootMarks::default();
    written.set(SharedSlice::UnionCas, Some(given.mark));
    written.set(SharedSlice::Coord, Some(given.mark));
    host.reply("lease", &WorkerResponse::RootsRecovered { roots: written });
    let mark = given.to_string();
    let args = ["--shared", "--accept-loss", "--mark", &mark];
    let (code, _, err, requests) = host.recover(&args, Some("n\n"));
    assert_eq!((code, requests.len()), (10, 1), "{err}");
    let (code, out, err, requests) = host.recover(&args, Some("y\n"));
    assert_eq!(code, 0, "{err}");
    for slice in ["union-cas", "coord"] {
        let line = format!(
            "recovered root '{slice}' of Space 'alpha' seq={}",
            given.mark.seq
        );
        assert!(out.contains(&line), "{out}");
        assert!(
            err.contains(&format!("root '{slice}' fails: missing")),
            "{err}"
        );
    }
    assert!(err.contains("  shared/plan.txt\n  and 1 more\n"), "{err}");
    let mut confirmed = Vec::new();
    for request in requests {
        let WorkerRequest::RecoverRoots {
            authority,
            marks,
            accept_loss,
            apply,
            ..
        } = request
        else {
            panic!("expected recover-roots");
        };
        assert!(accept_loss && marks.get(SharedSlice::UnionCas).is_none());
        assert_eq!(marks.get(SharedSlice::Coord), Some(given.mark));
        // Whoever writes a root may write everything.
        assert_eq!(authority.grant.workspaces, []);
        confirmed.push(apply);
    }
    assert_eq!(confirmed, [None, Some(root_plans_digest(&plans).unwrap())]);
}

#[test]
fn space_recover_shared_exits_0_if_the_roots_pass_and_1_if_nothing_is_left() {
    let host = RecoverHost::new();
    host.reply("plan", &WorkerResponse::Ok);
    let (code, out, err, requests) = host.recover(&["--shared"], None);
    assert_eq!((code, requests.len()), (0, 1), "{err}");
    assert!(out.contains("nothing changed"), "{out}");

    let restored = root_plan(SharedSlice::UnionCas, PlanSource::Other);
    let lost = root_plan(SharedSlice::Coord, PlanSource::None);
    let roots = vec![restored, lost.clone()];
    host.reply("plan", &WorkerResponse::RecoverRootsPlan { roots });
    let (code, out, err, requests) = host.recover(&["--shared"], Some("y\n"));
    assert_eq!((code, requests.len()), (1, 1), "{err}");
    assert!(out.contains("  shared/plan.txt\n"), "{out}");
    assert!(
        err.contains("--accept-loss") && !err.contains("[y/N]"),
        "{err}"
    );

    // An answer about something else is not shown to the operator.
    let roots = vec![lost.clone(), lost];
    host.reply("plan", &WorkerResponse::RecoverRootsPlan { roots });
    let (code, _, err, requests) = host.recover(&["--shared"], Some("y\n"));
    assert_eq!(requests.len(), 1);
    assert!(code != 0 && !err.contains("[y/N]"), "{err}");
}

#[test]
fn space_init_refuses_a_directory_bucket() {
    let (tmp, _, _, cfg_path) = setup_env_dir();
    let args = ["init", "alpha", "--bucket", "data--use1-az4--x-s3"];
    let output = kleya_in(&tmp, &cfg_path, &args).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(!tmp.path().join("spaces/alpha.json").exists());
}

#[test]
fn space_init_takes_the_author_from_the_options_or_from_git() {
    let init = |settings: &str, options: &[&str]| {
        let (tmp, bin_dir, _, cfg_path) = setup_env_dir();
        let worker = r#"case "$(cat)" in
  '{"kind":"init-check"'*) echo '{"kind":"init-state","state":"empty","found":null}' ;;
  *) echo '{"kind":"ok"}' ;;
esac"#;
        write_exec(&bin_dir.join("kleya-spaced"), worker);
        fs::write(tmp.path().join(".gitconfig"), settings).unwrap();
        let included = "[user]\nname = A B\nemail = a@example.com\n";
        fs::write(tmp.path().join("included"), included).unwrap();
        let args = [&["init", "alpha", "--bucket", "b"], options].concat();
        let mut command = kleya_in(&tmp, &cfg_path, &args);
        // Git would read the settings of whoever runs the tests there.
        let output = command.env_remove("XDG_CONFIG_HOME").output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let config = fs::read(tmp.path().join("spaces/alpha.json")).unwrap();
        let config: serde_json::Value = serde_json::from_slice(&config).unwrap();
        let author = config["author_template"]["author_email"].as_str();
        let last = stdout.lines().last().unwrap().to_owned();
        (author.map(str::to_owned), last)
    };
    let both = "[user]\nname = A B\nemail = a@example.com\n";
    for settings in [both, "[include]\npath = included\n"] {
        let (author, told) = init(settings, &[]);
        assert_eq!(author.as_deref(), Some("a@example.com"), "{settings}");
        assert_eq!(told, "commits are made as 'A B <a@example.com>'");
    }

    let options = ["--author-name", "C", "--author-email", "{workspace}@c.d"];
    let (author, told) = init(both, &options);
    assert_eq!(author.as_deref(), Some("{workspace}@c.d"));
    assert_eq!(told, "commits are made as 'C <{workspace}@c.d>'");

    for incomplete in [
        "",
        "[user]\nname = A B\n",
        "[user]\nemail = a@example.com\n",
    ] {
        let (author, told) = init(incomplete, &[]);
        assert_eq!(author, None, "{incomplete}");
        assert!(told.starts_with("no author: commits get an invented one"));
        assert!(told.contains("--author-name") && told.contains("--author-email"));
        // The Space exists by now, and another `init` would be refused.
        assert!(told.contains("author_template") && told.contains("spaces/alpha.json"));
    }
}

/// Outcome of one `kleya node update` against a scripted local `kleyad`.
struct UpdateRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// Kinds of the frames sent to the Node, in order.
    sent: Vec<&'static str>,
}

const UPDATED_NODE: &str = "box-1";

/// The Node announced `revision` and answered `frame`.
fn node_answers(frame: CoreFrame, revision: &str) -> BusResponse {
    BusResponse::RemoteCoreReply {
        frame,
        node_revision: revision.to_owned(),
        binding: None,
    }
}

fn own_host_info(revision: &str) -> BusResponse {
    BusResponse::HostInfo {
        endpoint_id: IrohEndpointId::new("a".repeat(64)).unwrap(),
        pqc_digest: Blake3Digest::new("4".repeat(64)).unwrap(),
        fingerprint: Blake3Digest::new("5".repeat(64)).unwrap(),
        revision: revision.to_owned(),
        relay_url: None,
        direct_addrs: Vec::new(),
    }
}

fn node_fails(code: BusErrorCode) -> BusResponse {
    BusResponse::Error {
        code,
        reason: format!("scripted {code:?}"),
    }
}

fn save_paired_binding(dir: &Path) {
    let digest = |c: &str| Blake3Digest::new(c.repeat(64)).unwrap();
    let endpoint = |c: &str| IrohEndpointId::new(c.repeat(64)).unwrap();
    let binding = HostBinding {
        node_kind: kleya_ipc::NodeKind::BareMetal,
        provider: kleya_core::PluginName::new("manual").unwrap(),
        scope: "lab".into(),
        host_id: UPDATED_NODE.into(),
        nonce: digest("1"),
        delivery_key: None,
        controller: endpoint("a"),
        node_endpoint: Some(endpoint("b")),
        node_pqc: Some(digest("2")),
        pairing_key: Some(digest("3")),
        enrollment: kleya_core::remote::Enrollment::Fingerprint,
        state: HostBindingState::Paired,
        revoke_acknowledged: false,
    };
    kleya_cli::bindings::BindingStore::open_at(dir.to_path_buf())
        .unwrap()
        .save(&binding, None)
        .unwrap();
}

/// Check that a request is complete and return its kind.
fn frame_kind(request: BusRequest, bin_dir: &Path) -> &'static str {
    let revision = kleya_cli::bus::LOCAL_REVISION;
    let BusRequest::RemoteCoreRequest { frame, options, .. } = request else {
        unreachable!("unexpected request {request:?}");
    };
    let pushes = |name: &str, size: u64, blake3: &Blake3Digest| {
        let path = bin_dir.join(name).canonicalize().unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(options.install_binary_path.as_deref(), path.to_str());
        assert_eq!(size, bytes.len() as u64);
        let digest = blake3::hash(&bytes).to_hex();
        assert_eq!(blake3.as_str(), digest.as_str());
    };
    match frame {
        CoreFrame::Park => {
            assert!(options.allow_revision_mismatch);
            "park"
        }
        CoreFrame::InstallCore {
            size,
            blake3,
            revision: announced,
        } => {
            assert!(options.allow_revision_mismatch);
            assert_eq!(announced, revision);
            pushes("kleyad", size, &blake3);
            "install-core"
        }
        CoreFrame::InstallCapability {
            capability,
            size,
            blake3,
            revision: announced,
            restart_mode,
        } => {
            assert!(!options.allow_revision_mismatch);
            assert_eq!(
                (capability.as_str(), announced.as_str()),
                ("nodes", revision)
            );
            assert_eq!(restart_mode, RestartMode::RestartUnit);
            pushes("kleya-noded", size, &blake3);
            "install-capability"
        }
        other => unreachable!("unexpected frame {other:?}"),
    }
}

/// Install a `kleyad` that starts with `kleyad_magic` and a `kleya-noded` for Linux.
fn put_binaries(bin_dir: &Path, kleyad_magic: &[u8]) {
    for (name, magic) in [("kleyad", kleyad_magic), ("kleya-noded", ELF)] {
        let path = bin_dir.join(name);
        fs::write(&path, [magic, b" new ", name.as_bytes()].concat()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Run `kleya node update` with `kleyad` in `bin_dir` starting with `kleyad_magic`. The local
/// `kleyad` announces `local` and gives the answers of `script` in turn.
async fn run_node_update(kleyad_magic: &[u8], local: &str, script: Vec<BusResponse>) -> UpdateRun {
    run_node_update_into(Stdio::piped(), kleyad_magic, local, script).await
}

async fn run_node_update_into(
    stdout: Stdio,
    kleyad_magic: &[u8],
    local: &str,
    script: Vec<BusResponse>,
) -> UpdateRun {
    let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
    put_binaries(&bin_dir, kleyad_magic);
    let bindings = tmp.path().join("bindings");
    save_paired_binding(&bindings);

    let listener = PrivateUnixListener::bind(run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
    let info = own_host_info(local);
    let served_bin = bin_dir.clone();
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await;
        let _hello: BusHello = read_frame(&mut stream).await.unwrap();
        let first: BusRequest = read_frame(&mut stream).await.unwrap();
        assert_eq!(first, BusRequest::HostInfo);
        write_frame(&mut stream, &info).await.unwrap();
        let mut script = script.into_iter();
        let mut sent = Vec::new();
        while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
            sent.push(frame_kind(request, &served_bin));
            let answer = script.next().unwrap();
            write_frame(&mut stream, &answer).await.unwrap();
        }
        assert_eq!(script.next(), None, "answers left after {sent:?}");
        sent
    });

    let out = tokio::process::Command::new(kleya_bin())
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", &run_dir)
        .env("KLEYA_BINDINGS_DIR", &bindings)
        .arg("--config")
        .arg(&cfg_path)
        .args(["node", "update", UPDATED_NODE])
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .await
        .unwrap();
    UpdateRun {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: own_config::without_config(&String::from_utf8(out.stderr).unwrap()),
        sent: server.await.unwrap(),
    }
}

const ELF: &[u8] = b"\x7fELF";

#[tokio::test]
async fn node_update_replaces_kleyad_then_noded_and_outlasts_failed_attempts() {
    let new = kleya_cli::bus::LOCAL_REVISION;
    let run = run_node_update(
        ELF,
        new,
        vec![
            node_answers(CoreFrame::Parked, "old-rev"),
            node_answers(CoreFrame::Ok, "old-rev"),
            node_fails(BusErrorCode::Io),
            node_fails(BusErrorCode::NoAnswer),
            node_fails(BusErrorCode::Stale),
            node_answers(CoreFrame::Parked, new),
            node_answers(CoreFrame::Ok, new),
        ],
    )
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let expected =
        format!("updated kleyad on box-1 from old-rev to {new}\nupdated kleya-noded on box-1\n");
    assert_eq!(run.stdout, expected);
    let kinds = [
        "park",
        "install-core",
        "park",
        "park",
        "park",
        "park",
        "install-capability",
    ];
    assert_eq!(run.sent, kinds);

    // An answer that was lost after the whole binary had been sent is waited for as well.
    let run = run_node_update(
        ELF,
        new,
        vec![
            node_answers(CoreFrame::Parked, "old-rev"),
            node_fails(BusErrorCode::Stale),
            node_answers(CoreFrame::Parked, new),
            node_answers(CoreFrame::Ok, new),
        ],
    )
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.stdout, expected);
}

#[tokio::test]
async fn node_update_skips_kleyad_of_equal_revision() {
    let new = kleya_cli::bus::LOCAL_REVISION;
    let script = vec![
        node_answers(CoreFrame::Parked, new),
        node_answers(CoreFrame::Ok, new),
    ];
    // The local kleyad is for another operating system, which does not matter here.
    let run = run_node_update(b"\xCF\xFA\xED\xFE", new, script).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let expected = format!("kleyad on box-1 already runs {new}\nupdated kleya-noded on box-1\n");
    assert_eq!(run.stdout, expected);
    assert_eq!(run.sent, ["park", "install-capability"]);
}

#[tokio::test]
async fn node_update_stops_before_noded_when_kleyad_was_not_replaced() {
    let new = kleya_cli::bus::LOCAL_REVISION;
    let refusal = CoreFrame::Error {
        code: CoreErrorCode::Io,
        reason: "no space left".into(),
    };
    let parked = || node_answers(CoreFrame::Parked, "old-rev");
    for (script, code, reason) in [
        (vec![node_answers(refusal, "old-rev")], 74, "no space left"),
        (vec![node_fails(BusErrorCode::Io)], 74, "scripted Io"),
        (
            vec![
                node_answers(CoreFrame::Ok, "old-rev"),
                node_fails(BusErrorCode::Unauthorized),
            ],
            2,
            "scripted Unauthorized",
        ),
    ] {
        let expected = 1 + script.len();
        let script = std::iter::once(parked()).chain(script).collect();
        let run = run_node_update(ELF, new, script).await;
        assert_eq!(run.code, Some(code), "{}", run.stderr);
        assert!(run.stderr.contains(reason), "{}", run.stderr);
        assert_eq!(run.stdout, "");
        assert_eq!(run.sent.len(), expected);
        assert!(!run.sent.contains(&"install-capability"));
    }
}

#[tokio::test]
async fn node_update_checks_files_and_the_local_kleyad_first() {
    let new = kleya_cli::bus::LOCAL_REVISION;
    let parked = vec![node_answers(CoreFrame::Parked, "old-rev")];
    let run = run_node_update(b"\xCF\xFA\xED\xFE", new, parked).await;
    assert_eq!(run.code, Some(2), "{}", run.stderr);
    assert!(run.stderr.contains("--core-binary FILE"), "{}", run.stderr);
    assert_eq!(run.sent, ["park"]);

    let run = run_node_update(ELF, "other-rev", vec![]).await;
    assert_eq!(run.code, Some(74), "{}", run.stderr);
    assert!(run.stderr.contains("kleya daemon stop"), "{}", run.stderr);
    assert_eq!(run.sent.len(), 0);
}

/// Runs in this process, because the wait of four minutes needs a paused clock.
#[tokio::test(start_paused = true)]
async fn node_update_gives_up_on_a_node_that_stays_on_its_revision() {
    let (tmp, bin_dir, run_dir, _cfg_path) = setup_env_dir();
    put_binaries(&bin_dir, ELF);
    let bindings = tmp.path().join("bindings");
    save_paired_binding(&bindings);
    let store = kleya_cli::bindings::BindingStore::open_at(bindings).unwrap();
    let binding = store.resolve(UPDATED_NODE).unwrap().unwrap();

    let paths = kleya_cli::bus::RuntimePaths {
        runtime_dir: run_dir.clone(),
        kleyad_sock: run_dir.join(KLEYAD_SOCKET_NAME),
        streams_sock: run_dir.join("unused.sock"),
    };
    let listener = PrivateUnixListener::bind(paths.kleyad_sock.clone()).unwrap();
    let served_bin = bin_dir.clone();
    let server = tokio::spawn(async move {
        let mut stream = listener.accept().await;
        let _hello: BusHello = read_frame(&mut stream).await.unwrap();
        let mut sent = Vec::new();
        while let Ok(request) = read_frame::<_, BusRequest>(&mut stream).await {
            let answer = if request == BusRequest::HostInfo {
                own_host_info(kleya_cli::bus::LOCAL_REVISION)
            } else {
                sent.push(frame_kind(request, &served_bin));
                let installs = sent.last() == Some(&"install-core");
                let frame = if installs {
                    CoreFrame::Ok
                } else {
                    CoreFrame::Parked
                };
                node_answers(frame, "old-rev")
            };
            write_frame(&mut stream, &answer).await.unwrap();
        }
        sent
    });

    let bus = kleya_cli::bus::KleyadBus::connect_existing(&paths).await;
    let started = tokio::time::Instant::now();
    let files = kleya_cli::node_update::UpdateFiles::default();
    let bus = bus.unwrap().unwrap();
    let error = kleya_cli::node_update::run_on(bus, &binding, files, &bin_dir)
        .await
        .unwrap_err();
    assert_eq!(started.elapsed().as_secs(), 240);
    assert_eq!(kleya_cli::exit_code::code_for(&error), 74);
    let text = error.to_string();
    assert!(text.contains("last announced revision old-rev"), "{text}");
    let sent = server.await.unwrap();
    assert_eq!(sent[..3], ["park", "install-core", "park"]);
    assert!(!sent.contains(&"install-capability"));
}
