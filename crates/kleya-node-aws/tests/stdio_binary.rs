//! End-to-end stdio JSON-RPC tests spawning the real `kleya-node-aws` binary.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use kleya_core::remote::Enrollment;
use node_core::{
    decode_rpc_line, encode_rpc_line, NodeKind, NodeProviderRequest, NodeProviderResponse,
    ProviderErrorCode, NODE_PROVIDER_PROTOCOL,
};
use serde_json::{json, Value};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[tokio::test]
async fn binary_speaks_node_provider_v1_on_stdio() {
    let bin = env!("CARGO_BIN_EXE_kleya-node-aws");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kleya-node-aws");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    // 1. describe-provider
    let req1 = encode_rpc_line(&NodeProviderRequest::DescribeProvider {
        id: 1,
        protocol: NODE_PROVIDER_PROTOCOL.into(),
    })
    .unwrap();
    stdin
        .write_all(format!("{req1}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let resp1: NodeProviderResponse = decode_rpc_line(&line).unwrap();
    match resp1 {
        NodeProviderResponse::ProviderInfo { id, info } => {
            assert_eq!(id, 1);
            assert_eq!(info.provider, "aws");
            assert_eq!(info.protocol, NODE_PROVIDER_PROTOCOL);
            assert_eq!(info.node_kinds, vec![NodeKind::AwsEc2]);
            assert_eq!(
                info.enrollment_modes,
                vec![Enrollment::Secret, Enrollment::Fingerprint]
            );
        }
        other => panic!("expected ProviderInfo, got {other:?}"),
    }

    // 2. cancel when idle returns ok
    let req2 = encode_rpc_line(&NodeProviderRequest::Cancel {
        id: 2,
        protocol: NODE_PROVIDER_PROTOCOL.into(),
    })
    .unwrap();
    stdin
        .write_all(format!("{req2}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let resp2: NodeProviderResponse = decode_rpc_line(&line).unwrap();
    assert_eq!(resp2, NodeProviderResponse::Ok { id: 2 });

    // 3. wrong protocol rejected cleanly
    let req3 = encode_rpc_line(&NodeProviderRequest::DescribeProvider {
        id: 3,
        protocol: "node-provider/v99".into(),
    })
    .unwrap();
    stdin
        .write_all(format!("{req3}\n").as_bytes())
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let resp3: NodeProviderResponse = decode_rpc_line(&line).unwrap();
    assert!(matches!(
        resp3,
        NodeProviderResponse::Error {
            id: 3,
            code: ProviderErrorCode::ConfigInvalid,
            ..
        }
    ));

    // 4. EOF exits cleanly with code 0
    drop(stdin);
    let status = child.wait().await.unwrap();
    assert!(status.success(), "expected clean exit, got {status}");
}

#[tokio::test]
async fn version_is_printed_without_reading_a_request() {
    let out = Command::new(env!("CARGO_BIN_EXE_kleya-node-aws"))
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    let line = format!("kleya-node-aws {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), line);
}

/// The answer of the binary to one request. A call to AWS cannot connect, so it is an error of
/// the kind `provider`.
async fn answer(mut request: Value) -> NodeProviderResponse {
    let nowhere = json!({ "endpoint_url": "http://127.0.0.1:1" });
    if request["kind"] == "launch" {
        request["spec"]["provider_config"] = nowhere;
    } else {
        request["provider_config"] = nowhere;
    }
    request["id"] = 1.into();
    request["protocol"] = NODE_PROVIDER_PROTOCOL.into();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kleya-node-aws"))
        .env_clear()
        .env("AWS_ACCESS_KEY_ID", "test")
        .env("AWS_SECRET_ACCESS_KEY", "test")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        // Without its environment a coverage build writes its data where it runs.
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let line = format!("{request}\n");
    stdin.write_all(line.as_bytes()).await.unwrap();
    drop(stdin);
    let out = child.wait_with_output().await.unwrap();
    decode_rpc_line(&String::from_utf8(out.stdout).unwrap()).unwrap()
}

/// The code and message of a refusal.
async fn refused(request: Value) -> (ProviderErrorCode, String) {
    match answer(request).await {
        NodeProviderResponse::Error { code, message, .. } => (code, message),
        other => panic!("not refused: {other:?}"),
    }
}

/// Whoever ends the instance with that ID would otherwise end the Node with that name.
#[tokio::test]
async fn a_name_with_the_form_of_an_id_is_refused_before_any_call() {
    for (name, refuses) in [
        ("i-0123456789abcdef0", true),
        ("i-dead", true),
        // These look like none. The launch fails later.
        ("i-", false),
        ("i-devbox", false),
        ("xi-dead", false),
    ] {
        let spec = json!({
            "name": name, "launch_nonce": "1".repeat(64), "controller": "2".repeat(64),
            "enrollment": "fingerprint", "enabled_capabilities": [], "dry_run": false,
            "release_artifacts": [],
        });
        let (code, message) = refused(json!({ "kind": "launch", "spec": spec })).await;
        let told = format!("'{name}' has the form of the ID of a Node");
        assert_eq!(message.contains(&told), refuses, "{message}");
        assert!(!refuses || code == ProviderErrorCode::ConfigInvalid);
    }
}

/// `kleya` then looks for a Node of that name, also while AWS does not answer.
#[tokio::test]
async fn what_is_no_id_is_not_looked_up_as_one() {
    for (handle, code) in [
        ("devbox", ProviderErrorCode::ConfigInvalid),
        ("dev*", ProviderErrorCode::ConfigInvalid),
        ("My Box", ProviderErrorCode::ConfigInvalid),
        ("i-", ProviderErrorCode::ConfigInvalid),
        ("i-0123456789abcdef0", ProviderErrorCode::Provider),
    ] {
        let (got, message) = refused(json!({ "kind": "describe", "node_id": handle })).await;
        assert_eq!(got, code, "{handle}: {message}");
    }
}

/// A `kleya` from before the exact names asks for this after a failed lookup of an ID.
#[tokio::test]
async fn no_node_is_found_by_a_name_that_has_the_form_of_an_id() {
    let named = |name: &str| json!({ "kind": "list", "name": name });
    let NodeProviderResponse::Nodes { nodes, .. } = answer(named("i-0123456789abcdef0")).await
    else {
        panic!("there is nothing to ask AWS for");
    };
    assert_eq!(nodes, []);
    // No instance has an ID this short, so an earlier Node keeps its name.
    for name in ["devbox", "i-ada", "i-0123456"] {
        let (code, message) = refused(named(name)).await;
        assert_eq!(code, ProviderErrorCode::Provider, "{name}: {message}");
    }
    let shortest = answer(named("i-01234567")).await;
    assert!(matches!(shortest, NodeProviderResponse::Nodes { nodes, .. } if nodes.is_empty()));
}
