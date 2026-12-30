//! What a command tells `kleyad` about the provider when it has to pair a launched Node first,
//! against a scripted local `kleyad` that refuses every request.

#![allow(missing_docs, clippy::unwrap_used, clippy::panic)]

use kleya_cli::bindings::BindingStore;
use kleya_core::{remote::Enrollment, Blake3Digest, IrohEndpointId, PluginName};
use kleya_ipc::{
    read_frame, write_frame, BusErrorCode, BusHello, BusRequest, BusResponse, HostBinding,
    HostBindingState, NodeKind, PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use serde_json::{json, Value};
use std::{
    fs,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::process::Command;

const NODE: &str = "box-1";
const LIMIT: Duration = Duration::from_secs(30);
const EXEC: &[&str] = &["node", "exec", NODE, "--", "true"];
/// Commands that pair a Node by a session, and by a request to its `kleyad`.
const COMMANDS: &[&[&str]] = &[
    EXEC,
    &["node", "exec", NODE, "--ignore-readiness", "--", "true"],
    &["node", "terminal", NODE, "--", "true"],
    &["cap", "list", "--node", NODE],
    &["cap", "disable", "nodes", "--node", NODE],
];

fn binding(state: HostBindingState, enrollment: Enrollment) -> HostBinding {
    let digest = |c: &str| Blake3Digest::new(c.repeat(64)).unwrap();
    let endpoint = |c: &str| IrohEndpointId::new(c.repeat(64)).unwrap();
    let is_paired = state == HostBindingState::Paired;
    HostBinding {
        node_kind: NodeKind::BareMetal,
        provider: PluginName::new("mock").unwrap(),
        scope: "lab".into(),
        host_id: NODE.into(),
        nonce: digest("1"),
        delivery_key: (enrollment == Enrollment::Secret).then(|| "lab-key".into()),
        controller: endpoint("a"),
        node_endpoint: is_paired.then(|| endpoint("b")),
        node_pqc: is_paired.then(|| digest("2")),
        pairing_key: is_paired.then(|| digest("3")),
        enrollment,
        state,
        revoke_acknowledged: false,
    }
}

/// The provider configuration that `kleyad` gets from `kleya <args>`, for a Node in `binding`.
async fn sent(binding: &HostBinding, args: &[&str]) -> Option<Value> {
    let silent = (BusErrorCode::NoAnswer, "the Node is silent");
    let (config, ended) = refused(binding, args, silent).await;
    assert!(!ended.status.success(), "{args:?}");
    config
}

/// The same, and how the command ends if `kleyad` refuses with `why`.
async fn refused(
    binding: &HostBinding,
    args: &[&str],
    why: (BusErrorCode, &str),
) -> (Option<Value>, Output) {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let config = tmp.path().join("config.toml");
    let table = "[providers.mock]\nregion = 'lab-1'\nprofile = 'usual'\nsize = 3\n";
    fs::write(&config, table).unwrap();
    let store = BindingStore::open_at(tmp.path().join("bindings")).unwrap();
    store.save(binding, None).unwrap();
    let socket = tmp.path().join("run").join(KLEYAD_SOCKET_NAME);
    let kleyad = PrivateUnixListener::bind(socket).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
    for name in ["KLEYA_REGION", "KLEYA_PROFILE", "KLEYA_PROVIDER"] {
        command.env_remove(name);
    }
    command
        .env("HOME", tmp.path())
        .env("KLEYA_RUNTIME_DIR", tmp.path().join("run"))
        .env("KLEYA_BINDINGS_DIR", tmp.path().join("bindings"))
        .arg("--config")
        .arg(&config)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let command = command.spawn().unwrap();
    let asked = async {
        let mut bus = kleyad.accept().await;
        let _hello: BusHello = read_frame(&mut bus).await.unwrap();
        let request: BusRequest = read_frame(&mut bus).await.unwrap();
        let refusal = BusResponse::Error {
            code: why.0,
            reason: why.1.into(),
        };
        write_frame(&mut bus, &refusal).await.unwrap();
        let BusRequest::RemoteCoreRequest { options, .. } = request else {
            panic!("{args:?} sent {request:?}");
        };
        options.provider_config
    };
    let config = tokio::time::timeout(LIMIT, asked).await.unwrap();
    let ended = tokio::time::timeout(LIMIT, command.wait_with_output()).await;
    (config, ended.unwrap().unwrap())
}

#[tokio::test]
async fn a_failed_preparation_says_the_cause_and_what_to_do() {
    let pending = binding(HostBindingState::Pending, Enrollment::Secret);
    let cause = "this host could not prepare the pairing with Node 'box-1': plugin mock failed \
                 (enrollment-seal): no credentials";
    // `kleyad` refuses other things with the same code, and access to an account changes nothing.
    let other = "cannot push /none: No such file or directory";
    let advice = "repeat the command with the --profile and --region of the launch, or set them \
                  as profile and region in [providers.mock]";
    let list: &[&str] = &["cap", "list", "--node", NODE];
    for (args, code, cause, has_advice) in [
        (EXEC, BusErrorCode::Invalid, cause, true),
        (list, BusErrorCode::Invalid, cause, true),
        (list, BusErrorCode::Unauthorized, cause, false),
        (list, BusErrorCode::Invalid, other, false),
    ] {
        let (_, ended) = refused(&pending, args, (code, cause)).await;
        let said = String::from_utf8(ended.stderr).unwrap();
        assert_eq!(ended.status.code(), Some(2), "{said}");
        assert!(said.contains(cause), "{said}");
        assert_eq!(said.contains(advice), has_advice, "{said}");
        let is_blamed = code == BusErrorCode::Unauthorized;
        assert_eq!(said.contains("unauthorized"), is_blamed, "{said}");
    }
}

#[tokio::test]
async fn every_command_pairs_with_the_region_and_profile_of_its_options() {
    let pending = binding(HostBindingState::Pending, Enrollment::Secret);
    for args in COMMANDS {
        let config = sent(&pending, args).await.unwrap();
        let usual = json!({"region": "lab-1", "profile": "usual", "size": 3});
        assert_eq!(config, usual, "{args:?}");
        let options = ["--region", "lab-2", "--profile", "other"];
        let config = sent(&pending, &[&options, *args].concat()).await.unwrap();
        let asked = json!({"region": "lab-2", "profile": "other", "size": 3});
        assert_eq!(config, asked, "{args:?}");
    }
    let config = sent(&pending, &[&["--profile", "other"], EXEC].concat()).await;
    let one = json!({"region": "lab-1", "profile": "other", "size": 3});
    assert_eq!(config, Some(one));
}

#[tokio::test]
async fn nothing_about_the_provider_is_sent_when_no_secret_is_sealed() {
    let paired = binding(HostBindingState::Paired, Enrollment::Secret);
    let by_fingerprint = binding(HostBindingState::Pending, Enrollment::Fingerprint);
    let list = &["--region", "lab-2", "cap", "list", "--node", NODE];
    for (binding, args) in [
        (&paired, &[&["--region", "lab-2"], EXEC].concat()[..]),
        (&paired, list),
        (&by_fingerprint, list),
    ] {
        assert_eq!(sent(binding, args).await, None, "{args:?}");
    }
}
