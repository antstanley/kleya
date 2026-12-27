//! End-to-end stdio JSON-RPC tests spawning the real `kleya-node-aws` binary.

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use kleya_core::{model::market::MarketKind, remote::Enrollment};
use node_core::{
    decode_rpc_line, encode_rpc_line, NodeKind, NodeProviderRequest, NodeProviderResponse,
    ProviderErrorCode, SpacesSupport, NODE_PROVIDER_PROTOCOL,
};
use serde_json::{json, Value};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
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
async fn answers(requests: &[Value]) -> Vec<NodeProviderResponse> {
    exchange(requests, &[]).await
}

/// The answers of the binary, which has only `env` as its environment.
async fn exchange(requests: &[Value], env: &[(&str, &str)]) -> Vec<NodeProviderResponse> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kleya-node-aws"))
        .env_clear()
        .envs(env.iter().copied())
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

fn launch(backend: Option<&str>, config: &Value) -> Value {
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
        let preflight = |fields: Value| {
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

/// It could not read the reply, nor list the Node that it had started.
#[tokio::test]
async fn a_kleya_from_before_backends_launches_nothing() {
    for dry_run in [false, true] {
        let mut request = launch(None, &json!({}));
        request["spec"]["dry_run"] = dry_run.into();
        let (code, message) = refused(request).await;
        assert_eq!(code, ProviderErrorCode::ConfigInvalid, "{message}");
        for told in ["nothing was started", "older than this", "kleya update"] {
            assert!(message.contains(told), "{message}");
        }
    }
    // With one it comes further, and fails for another reason.
    let (_, message) = refused(launch(Some("ec2"), &json!({}))).await;
    assert!(!message.contains("older than this"), "{message}");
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
    let credentials = [
        ("AWS_ACCESS_KEY_ID", "test"),
        ("AWS_SECRET_ACCESS_KEY", "test"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ];
    let mut answers = exchange(&[request], &credentials).await;
    assert_eq!(answers.len(), 1);
    answers.remove(0)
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
        let mut request = launch(None, &json!({}));
        request["spec"]["name"] = name.into();
        let (code, message) = refused(request).await;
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

/// An emulator on this host that names an account and knows no instance. It answers `calls` calls.
async fn emulator(calls: usize) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        for _ in 0..calls {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            while !request.contains("Action=") {
                let mut part = [0; 4096];
                let read = stream.read(&mut part).await.unwrap();
                assert_ne!(read, 0, "no action in {request}");
                request.push_str(std::str::from_utf8(&part[..read]).unwrap());
            }
            let (status, body) = if request.contains("Action=GetCallerIdentity") {
                let body = "<GetCallerIdentityResponse><GetCallerIdentityResult>\
                    <Arn>arn:aws:iam::123456789012:user/test</Arn><UserId>u</UserId>\
                    <Account>123456789012</Account></GetCallerIdentityResult>\
                    </GetCallerIdentityResponse>";
                ("200 OK", body)
            } else {
                assert!(request.contains("Action=DescribeInstances"), "{request}");
                let body = "<Response><Errors><Error><Code>InvalidInstanceID.NotFound</Code>\
                    <Message>none</Message></Error></Errors><RequestID>r</RequestID></Response>";
                ("400 Bad Request", body)
            };
            let length = body.len();
            let answer = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
            );
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    (url, served)
}

/// `kleya terminate` would remove the record of a Node that still runs at AWS.
#[tokio::test]
async fn an_emulator_that_knows_no_instance_names_no_scope() {
    let (url, served) = emulator(4).await;
    let mut request = json!({
        "id": 1, "protocol": NODE_PROVIDER_PROTOCOL, "kind": "describe",
        "node_id": "i-0123456789abcdef0", "provider_config": {},
    });
    let credentials = [
        ("AWS_ACCESS_KEY_ID", "test"),
        ("AWS_SECRET_ACCESS_KEY", "test"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ];
    let mut each = credentials.to_vec();
    each.extend([
        ("AWS_ENDPOINT_URL_EC2", url.as_str()),
        ("AWS_ENDPOINT_URL_STS", &url),
    ]);
    let by_environment = exchange(&[request.clone()], &each).await;
    request["provider_config"]["endpoint_url"] = url.clone().into();
    let by_configuration = exchange(&[request], &credentials).await;
    for replies in [by_environment, by_configuration] {
        let [NodeProviderResponse::Error {
            code,
            message,
            scope,
            ..
        }] = &replies[..]
        else {
            panic!("not refused: {replies:?}");
        };
        assert_eq!(*code, ProviderErrorCode::NotFound, "{message}");
        assert_eq!(*scope, None);
        assert!(message.contains("in place of AWS"), "{message}");
    }
    served.await.unwrap();
}
