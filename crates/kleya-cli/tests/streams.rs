//! Standalone test harness so the child has clean process streams.
#![allow(clippy::unwrap_used)]
use clap::Parser as _;
use kleya_cli::{
    clap_args::{Cli, LogFormat},
    dispatch, logging,
};
use kleya_core::{
    commands::launch::{LaunchOpts, LaunchService},
    ports::{cloud_compute::CloudCompute as _, key_store::KeyStore as _},
    test_support::{FakeIdGen, InMemoryCompute, InMemoryKeyStore},
};
use std::{
    process::{Command, Output},
    sync::Arc,
};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if std::env::args().any(|a| a == "--list") {
        if !std::env::args().any(|a| a == "--ignored") {
            println!("streams: test");
        }
        return;
    }
    let Ok(seed) = std::env::var("KLEYA_TEST_SEED") else {
        verify();
        return;
    };
    let cli = Cli::parse();
    logging::init(cli.verbose, matches!(cli.log_format, LogFormat::Json));
    tracing::warn!("fixture diagnostic");
    let config = Arc::new(kleya_core::Config::default().parse().unwrap());
    let compute = Arc::new(InMemoryCompute::new());
    let keys = Arc::new(InMemoryKeyStore::new());
    if seed == "true" {
        LaunchService {
            compute: compute.clone(),
            key_store: keys.clone(),
            config: config.clone(),
            id_gen: Arc::new(FakeIdGen::new()),
        }
        .run(LaunchOpts {
            template_name: None,
            instance_name: None,
            instance_type: None,
            market: None,
            dry_run: false,
            regenerate_key: false,
            cancel: None,
        })
        .await
        .unwrap();
    }
    dispatch::run_with(
        cli,
        config.clone(),
        "eu-west-1".into(),
        compute.clone(),
        keys.clone(),
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    if seed == "false" {
        assert!(!keys.exists(&config.default_key_name));
        assert!(compute
            .keypair_fingerprint(&config.default_key_name)
            .await
            .unwrap()
            .is_none());
        assert!(compute.template_list().await.unwrap().is_empty());
        assert!(kleya_core::commands::list::ListService { compute }
            .list_managed()
            .await
            .unwrap()
            .is_empty());
    }
}
fn isolated(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut child = Command::new(program);
    child
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)));
    child
}

fn capture(args: &[&str], seed: bool, format: &str, filter: &str) -> Output {
    let out = isolated(std::env::current_exe().unwrap())
        .env("KLEYA_TEST_SEED", seed.to_string())
        .env("RUST_LOG", filter)
        .args(["-vv", "--log-format", format])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stderr.is_empty(), filter == "off");
    out
}
fn service_preview() {
    let dry = capture(
        &["launch", "--name", "box", "--dry-run", "--connect"],
        false,
        "text",
        "off",
    );
    assert_eq!(
        dry.stdout,
        b"transport=iroh instance=box ami=ami-deadbeef type=m8g.xlarge\n"
    );
}
fn verify() {
    service_preview();
    let preview = isolated(std::env::current_exe().unwrap())
        .env("KLEYA_TEST_SEED", "true")
        .env("RUST_LOG", "off")
        .env("PATH", "/no-tools")
        .env("KLEYA_SESSION_PROVIDER", "/never-run")
        .args([
            "connect",
            "kleya-test-0000",
            "--print",
            "--creds",
            "aws,github",
            "--creds",
            "aws",
            "-L80:h:443",
            "--forward-path",
            "missing dir:~/remote dir",
        ])
        .output()
        .unwrap();
    assert!(preview.status.success());
    let command = String::from_utf8(preview.stdout).unwrap();
    assert_eq!(command.lines().count(), 1);
    assert!(command.contains("-L 127.0.0.1:80:h:443 -t"));
    assert!(String::from_utf8_lossy(&preview.stderr)
        .contains("credentials=github,aws delivery=env-only"));
    assert!(String::from_utf8(preview.stderr)
        .unwrap()
        .contains("rsync-push \"missing dir\" -> \"~/remote dir\""));
    for (flag, selection) in [("--creds", "git"), ("--no-creds", "none")] {
        let output = isolated(std::env::current_exe().unwrap())
            .env("KLEYA_TEST_SEED", "true")
            .env("RUST_LOG", "off")
            .args([
                "connect",
                "kleya-test-0000",
                "--print",
                "--no-tmux",
                flag,
                "git",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains(" -A "));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("credentials={selection} delivery=env-only\n")
        );
    }
    for format in ["text", "json"] {
        for filter in ["trace", "off"] {
            for seed in [true, false] {
                for args in [&["list", "--json"][..], &["template", "list", "--json"]] {
                    let out = capture(args, seed, format, filter);
                    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                    assert_eq!(value["version"], "1");
                    assert_eq!(value["items"].as_array().unwrap().len(), usize::from(seed));
                }
            }
            let plan = capture(
                &["launch", "--ssh", "--name", "box", "--dry-run", "--connect"],
                false,
                format,
                filter,
            );
            assert_eq!(
                plan.stdout,
                b"template=default instance=box key=kleya-default ami=ami-deadbeef\n"
            );
            for args in [
                &["connect", "kleya-test-0000", "--print"][..],
                &["completions", "bash"],
            ] {
                let clean = capture(args, true, "text", "off");
                assert_ne!(clean.stdout, [] as [u8; 0]);
                assert_eq!(capture(args, true, format, filter).stdout, clean.stdout);
            }
        }
        let error = isolated(env!("CARGO_BIN_EXE_kleya"))
            .env("RUST_LOG", "info")
            .args([
                "--log-format",
                format,
                "--config",
                "/missing-kleya-test.toml",
                "list",
            ])
            .output()
            .unwrap();
        assert_eq!(error.status.code(), Some(74));
        assert!(error.stdout.is_empty() && !error.stderr.is_empty());
    }
}
