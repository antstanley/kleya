//! End-to-end stdio JSON-RPC tests spawning the real `kleya-node-aws` binary.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use kleya_core::{model::market::MarketKind, remote::Enrollment};
use node_core::{
    decode_rpc_line, encode_rpc_line, NodeKind, NodeProviderRequest, NodeProviderResponse,
    ProviderErrorCode, SpacesSupport, NODE_PROVIDER_PROTOCOL,
};
use serde_json::json;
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
            info.validate().unwrap();
            let [ec2] = info.backends.as_slice() else {
                panic!("only ec2 is built: {info:?}");
            };
            assert_eq!(ec2.name.as_str(), "ec2");
            assert_eq!(ec2.node_kind, NodeKind::AwsEc2);
            assert_eq!(
                ec2.enrollment_modes,
                [Enrollment::Secret, Enrollment::Fingerprint]
            );
            assert_eq!(ec2.markets, [MarketKind::Spot, MarketKind::OnDemand]);
            assert_eq!(ec2.spaces, SpacesSupport::Mount);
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

/// The answers of the binary to these requests, without any credentials or network for AWS.
async fn answers(requests: &[serde_json::Value]) -> Vec<NodeProviderResponse> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kleya-node-aws"))
        .env_clear()
        // Without its environment a coverage build writes its data where it runs.
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let lines: Vec<_> = requests.iter().map(ToString::to_string).collect();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all((lines.join("\n") + "\n").as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().await.unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    text.lines()
        .map(|line| decode_rpc_line(line).unwrap())
        .collect()
}

fn launch(backend: Option<&str>, config: &serde_json::Value) -> serde_json::Value {
    let mut spec = json!({
        "name": "devbox", "launch_nonce": "1".repeat(64), "controller": "2".repeat(64),
        "enrollment": "fingerprint", "enabled_capabilities": [], "release_artifacts": [],
        "dry_run": false, "provider_config": config,
    });
    if let Some(backend) = backend {
        spec["backend"] = backend.into();
    }
    json!({"id": 1, "protocol": NODE_PROVIDER_PROTOCOL, "kind": "launch", "spec": spec})
}

#[tokio::test]
async fn a_backend_that_is_not_built_is_refused_before_any_call() {
    for other in ["fargate", "microvm"] {
        let configured = json!({ "backend": other });
        let preflight = |fields: serde_json::Value| {
            let mut request = json!({
                "id": 1, "protocol": NODE_PROVIDER_PROTOCOL, "kind": "enrollment-preflight",
                "provider_config": {},
            });
            let fields = fields.as_object().unwrap().clone();
            request.as_object_mut().unwrap().extend(fields);
            request
        };
        for request in [
            preflight(json!({ "backend": other })),
            preflight(json!({ "provider_config": configured })),
            launch(Some(other), &json!({})),
            launch(None, &configured),
        ] {
            let [NodeProviderResponse::Error { code, message, .. }] =
                &answers(&[request]).await[..]
            else {
                panic!("{other} was not refused");
            };
            assert_eq!(*code, ProviderErrorCode::ConfigInvalid);
            let told = format!("does not know the backend '{other}', only 'ec2'");
            assert!(message.contains(&told), "{message}");
        }
    }
}

#[tokio::test]
async fn an_id_of_no_backend_is_refused_before_any_call() {
    for id in [
        "devbox",
        "0123456789abcdef0123456789abcdef",
        "microvm-01234567-89ab-cdef-0123-456789abcdef",
    ] {
        let about = |number: u64, kind: &str| {
            json!({
                "id": number, "protocol": NODE_PROVIDER_PROTOCOL, "kind": kind, "node_id": id,
                "provider_config": {},
            })
        };
        let mut wait = about(3, "wait-running");
        wait["timeout_seconds"] = 60.into();
        let requests = [about(1, "describe"), about(2, "terminate"), wait];
        let refused = answers(&requests).await;
        assert_eq!(refused.len(), requests.len());
        for reply in refused {
            let NodeProviderResponse::Error { code, message, .. } = reply else {
                panic!("{id} was not refused: {reply:?}");
            };
            assert_eq!(code, ProviderErrorCode::ConfigInvalid);
            assert!(message.contains(id), "{message}");
        }
    }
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

/// Whoever ends the instance with that ID would otherwise end the Node with that name.
#[tokio::test]
async fn a_name_with_the_form_of_an_id_is_refused_before_any_call() {
    for name in ["i-0123456789abcdef0", "i-dead"] {
        let mut request = launch(None, &json!({}));
        request["spec"]["name"] = name.into();
        let [NodeProviderResponse::Error { code, message, .. }] = &answers(&[request]).await[..]
        else {
            panic!("{name} was not refused");
        };
        assert_eq!(*code, ProviderErrorCode::ConfigInvalid);
        let told = format!("'{name}' has the form of the ID of a Node");
        assert!(message.contains(&told), "{message}");
    }
}
