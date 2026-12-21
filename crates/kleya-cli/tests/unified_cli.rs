#![allow(missing_docs, clippy::unwrap_used)]

use kleya_cli::envelope::BinaryUpdateAction;
use kleya_cli::update::{build_update_plan, release};
use kleya_core::{AlpnName, Blake3Digest, CapabilityName, IpcVersion, IrohEndpointId};
use kleya_ipc::{
    capability_socket_path, read_frame, write_frame, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use space_core::model::{
    Blake3Digest as SpaceDigest, SpaceId, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse,
    SpaceName, WorkspaceName,
};
use std::{
    fs,
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn kleya_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kleya")
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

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
            "[capabilities]\nenabled = [\"nodes\", \"spaces\"]\nbin_dir = \"{}\"\n",
            bin_dir.display()
        ),
    )
    .unwrap();
    (tmp, bin_dir, run_dir, cfg_path)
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
      echo '{"kind":"provider-info","id":1,"info":{"provider":"mock","protocol":"node-provider/v1","version":"0.9.0","node_kinds":["bare-metal"],"enrollment_modes":["fingerprint"]}}'
      ;;
    *list*)
      echo '{"kind":"nodes","id":1,"nodes":[{"provider":"mock","scope":"lab/local","node_id":"node-01","name":"devbox","state":"running","managed":true,"summary":"arm64"}]}'
      ;;
    *launch*)
      echo '{"kind":"launched","id":1,"dry_run_summary":"mock dry-run plan ok","node":null}'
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
        let mut s = listener.accept().await.unwrap();
        let _hello: BusHello = read_frame(&mut s).await.unwrap();
        write_frame(&mut s, &BusResponse::Ok).await.unwrap();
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
        let mut s1 = listener.accept().await.unwrap();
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
            },
        )
        .await
        .unwrap();

        // Call 2: SignCommit
        let mut s2 = listener.accept().await.unwrap();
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
        let mut s3 = listener.accept().await.unwrap();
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
            .env("KLEYA_WORKSPACE", "main")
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

#[test]
fn multi_binary_update_plan_stages_mounted_spaced() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    for name in ["kleya", "kleyad", "kleya-spaced", "kleya-node-aws"] {
        fs::write(bin_dir.join(name), b"stub").unwrap();
    }
    let target = "aarch64-apple-darwin";
    let digest = "a".repeat(64);
    let sums = format!(
        "{digest}  kleya-cli-{target}.tar.xz\n\
         {digest}  kleyad-{target}.tar.xz\n\
         {digest}  kleya-spaced-{target}.tar.xz\n\
         {digest}  kleya-node-aws-{target}.tar.xz\n"
    );
    let rel = release::Release {
        tag: "v0.2.0".into(),
        version: release::version("0.2.0").unwrap(),
        prerelease: false,
        assets: Vec::new(),
    };
    let now = release::version("0.1.0").unwrap();
    let plan = build_update_plan(&now, &rel, &sums, target, Some(&bin_dir), true).unwrap();
    assert_eq!(plan.entries.len(), 4);
    let spaced = plan
        .entries
        .iter()
        .find(|e| e.binary == "kleya-spaced")
        .unwrap();
    assert_eq!(spaced.action, BinaryUpdateAction::StageOnly);
    let kleyad = plan.entries.iter().find(|e| e.binary == "kleyad").unwrap();
    assert_eq!(kleyad.action, BinaryUpdateAction::Replace);
    let _ = (
        Blake3Digest::new(digest).unwrap(),
        IrohEndpointId::new("b".repeat(64)).unwrap(),
    );
}
