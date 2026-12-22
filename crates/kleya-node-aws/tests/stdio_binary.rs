//! End-to-end stdio JSON-RPC tests spawning the real `kleya-node-aws` binary.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used)]

use kleya_core::remote::Enrollment;
use node_core::{
    decode_rpc_line, encode_rpc_line, NodeKind, NodeProviderRequest, NodeProviderResponse,
    ProviderErrorCode, NODE_PROVIDER_PROTOCOL,
};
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
