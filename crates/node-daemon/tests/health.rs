//! What the binary `kleya-noded` says about its Node on the control socket.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

mod support;

use node_core::{health::NodeHealth, NodeControlReply, NodeFrame, TerminalSize};
use std::{
    process::Stdio,
    time::{Duration, Instant},
};
use support::{noded, terminal_request, Host};

/// A `kleya-noded` with this readiness probe. It ends with the second value.
async fn start(readiness: serde_json::Value) -> (Host, tokio::process::Child) {
    let host = Host::start().await;
    let state = host.path("state");
    let config = serde_json::json!({"readiness": readiness, "state_dir": state});
    let file = host.path("noded.json");
    std::fs::write(&file, config.to_string()).unwrap();
    let daemon = tokio::process::Command::new(noded())
        .args(host.serve_arguments())
        .arg("--config")
        .arg(file)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    host.wait_until_registered(true).await;
    (host, daemon)
}

async fn health(host: &Host) -> NodeHealth {
    match host.control(br#"{"kind":"health"}"#).await {
        NodeControlReply::Health { health, .. } => *health,
        other => panic!("no health: {other:?}"),
    }
}

async fn wait_for_sessions(host: &Host, expected: u64) {
    let begun = Instant::now();
    while health(host).await.sessions != Some(expected) {
        assert!(begun.elapsed() < support::STEP_LIMIT, "not {expected}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_measures_itself_and_counts_its_programs() {
    let (host, _daemon) = start(serde_json::json!({"kind": "immediate"})).await;
    let idle = health(&host).await;
    // The home directory of this test is below `/tmp`.
    assert_eq!(idle.volumes.len(), 1, "{idle:?}");
    assert_eq!(idle.volumes[0].path, host.path("home").to_str().unwrap());
    assert!(idle.volumes[0].is_valid());
    assert!(idle.memory.is_some_and(|memory| memory.is_valid()));
    assert!(idle.processors.is_some() && idle.load.is_some());
    assert!(idle.readiness.clone().is_some_and(|it| it.ready));
    assert_eq!(idle.sessions, Some(0));
    let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let measured_at = idle.measured_at.unwrap();
    assert!(measured_at.abs_diff(clock.unwrap().as_secs()) < 60);
    assert_eq!(idle.clone().without_impossible(), idle);

    let size = TerminalSize { rows: 24, cols: 80 };
    let with_pipes = host.begin_run(&["/bin/cat"]).await;
    let on_terminal = host.begin(terminal_request(&["/bin/cat"], size)).await;
    // Its streams are open before it is started.
    wait_for_sessions(&host, 2).await;
    let ended = with_pipes.ended().await;
    assert_eq!(
        (ended.frame, ended.stdout),
        (NodeFrame::finished(0), String::new())
    );
    // It is not counted any more once the controller knows of its end.
    assert_eq!(health(&host).await.sessions, Some(1));
    drop(on_terminal);
    wait_for_sessions(&host, 0).await;
    // One that cannot be started, and a job, are no sessions.
    host.run(&["/none/program"]).await;
    let job = host.apply(&[&["/bin/sh", "-c", "exit 0"]], None).await;
    assert_eq!(job, NodeFrame::finished(0));
    assert_eq!(health(&host).await.sessions, Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_readiness_command_decides_and_one_that_never_ends_holds_up_nothing() {
    let probe = |script: &str| {
        let argv = ["/bin/sh", "-c", script];
        serde_json::json!({"kind": "command", "argv": argv})
    };
    let (host, _daemon) = start(probe("exit 3")).await;
    let readiness = health(&host).await.readiness.unwrap();
    assert!(!readiness.ready);
    let reason = readiness.reason.unwrap();
    assert_eq!(reason, "the readiness command ended with status 3");

    let (host, _daemon) = start(probe("exec sleep 600")).await;
    let begun = Instant::now();
    let health = health(&host).await;
    assert!(begun.elapsed() < Duration::from_secs(5));
    assert_eq!(health.readiness, None);
    assert!(health.volumes.len() == 1 && health.memory.is_some());
}
