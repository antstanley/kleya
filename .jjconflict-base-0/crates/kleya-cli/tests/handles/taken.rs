//! `kleya launch` and `kleya node enroll` with a name that another Node has.

use super::{ended, in_state, node, nodes, refusal, Lab};
use crate::own_host_info;
use kleya_cli::bindings::BindingStore;
use kleya_ipc::{
    read_frame, write_frame, BusHello, BusRequest, BusResponse, CoreFrame, HostBindingState,
    PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use serde_json::{json, Value};
use std::{fs, process::Stdio};

fn planned() -> (&'static str, Value) {
    let plan = json!({"kind": "launched", "id": 0, "dry_run_summary": "plan", "node": null});
    ("launch", plan)
}

fn launch<'a>(name: &'a str, flags: &[&'a str]) -> Vec<&'a str> {
    let launch = ["launch", "--enrollment", "fingerprint", "--name", name];
    [&launch[..], flags].concat()
}

/// A plugin that settles each launch and answers the rest with `replies`.
fn lab(replies: &[(&str, Value)]) -> Lab {
    let [info, ready] = crate::settling("fingerprint");
    let settling = [("describe-provider", info), ("enrollment-preflight", ready)];
    Lab::new(&[&settling[..], replies].concat())
}

/// Neither a plugin nor `kleyad` is started for it. This lab has none that would answer.
#[test]
fn a_name_of_this_host_is_refused_before_anything_is_started() {
    for (provider, state) in [
        ("mock", HostBindingState::Pending),
        ("mock", HostBindingState::Paired),
        ("mock", HostBindingState::Revoked),
        ("other", HostBindingState::Paired),
        ("manual", HostBindingState::Paired),
    ] {
        let lab = lab(&[("list", nodes(&[])), planned(), ended()]);
        lab.bind("n-1", "dev", provider);
        let store = BindingStore::open_at(lab.tmp.path().join("bindings")).unwrap();
        let mut record = store.resolve("dev").unwrap().unwrap();
        record.state = state;
        if state == HostBindingState::Pending {
            (record.node_endpoint, record.node_pqc) = (None, None);
            record.pairing_key = None;
        }
        store.save(&record, None).unwrap();
        let before = lab.records();
        // A name on this host is also the ID of each Node.
        for name in ["dev", "n-1"] {
            for flags in [&[][..], &["--dry-run"]] {
                let shown = lab.run(&launch(name, flags));
                assert_eq!((shown.code, shown.out.as_str()), (2, ""), "{}", shown.err);
                let by_hand = "is taken on this host by a Node that was enrolled by hand. Choose \
                               another --name";
                let by_launch = format!(
                    "is taken on this host by n-1 ({provider}, lab). Choose another --name. If \
                     that Node is gone, 'kleya terminate {name} --provider {provider}' with the \
                     --region and --profile of its launch removes its record"
                );
                let reason = if provider == "manual" {
                    by_hand
                } else {
                    &by_launch
                };
                assert!(shown.err.contains(reason), "{}", shown.err);
            }
        }
        assert!(!lab.tmp.path().join("requests").exists());
        assert_eq!(lab.records(), before);
    }
}

#[test]
fn a_name_at_the_provider_is_refused_until_its_node_has_ended() {
    let dry = launch("dev", &["--dry-run"]);
    for state in ["pending", "running", "stopping", "stopped", "unknown"] {
        let found = [
            in_state("n-1", "dev", "terminated"),
            in_state("n-2", "dev", state),
        ];
        let lab = lab(&[("list", nodes(&found)), planned()]);
        let shown = lab.run(&dry);
        assert_eq!((shown.code, shown.out.as_str()), (2, ""), "{}", shown.err);
        let taken = "the name 'dev' is taken at mock by n-2 (";
        assert!(shown.err.contains(taken), "{}", shown.err);
        assert_eq!(lab.asked("list")[0]["name"], "dev");
        assert_eq!(lab.asked("launch"), [] as [Value; 0]);
    }
    let free = [
        in_state("n-1", "dev", "terminating"),
        in_state("n-2", "dev", "terminated"),
        node("n-3", Some("devbox")),
        node("n-4", None),
    ];
    let lab = lab(&[("list", nodes(&free)), planned()]);
    let shown = lab.run(&dry);
    assert_eq!(
        (shown.code, shown.out.as_str()),
        (0, "plan\n"),
        "{}",
        shown.err
    );
    assert_eq!(lab.asked("launch").len(), 1);
}

#[test]
fn a_provider_that_cannot_list_starts_nothing() {
    let dry = launch("dev", &["--dry-run"]);
    for (answer, code) in [
        (refusal("provider", "throttled"), 70),
        (json!({"kind": "ok", "id": 0}), 74),
        // A plugin from before backends does not say whether it has read them all.
        (json!({"kind": "nodes", "id": 0, "nodes": []}), 74),
    ] {
        let lab = lab(&[("list", answer), planned()]);
        let shown = lab.run(&dry);
        assert_eq!(
            (shown.code, shown.out.as_str()),
            (code, ""),
            "{}",
            shown.err
        );
        assert_eq!(lab.asked("launch"), [] as [Value; 0]);
    }
}

/// It is random, and one call less can fail.
#[test]
fn a_name_that_is_made_up_is_not_looked_for() {
    let lab = lab(&[("list", refusal("provider", "throttled")), planned()]);
    let shown = lab.run(&["launch", "--enrollment", "fingerprint", "--dry-run"]);
    assert_eq!(
        (shown.code, shown.out.as_str()),
        (0, "plan\n"),
        "{}",
        shown.err
    );
    assert_eq!(lab.asked("list"), [] as [Value; 0]);
}

/// Somebody has deleted the file. Nothing else would free the name.
#[test]
fn a_name_without_a_record_is_free() {
    let lab = lab(&[("list", nodes(&[])), planned()]);
    lab.bind("n-1", "dev", "mock");
    fs::remove_file(lab.tmp.path().join("bindings/n-1.json")).unwrap();
    for name in ["dev", "n-1"] {
        let shown = lab.run(&launch(name, &["--dry-run"]));
        assert_eq!(shown.code, 0, "{name}: {}", shown.err);
    }
}

#[test]
fn a_dry_run_makes_no_store() {
    let lab = lab(&[("list", nodes(&[])), planned()]);
    let shown = lab.run(&launch("dev", &["--dry-run"]));
    assert_eq!(shown.code, 0, "{}", shown.err);
    assert!(!lab.tmp.path().join("bindings").exists());
}

/// The command would otherwise report the Node of the record as the one that was meant.
#[test]
fn a_handle_that_is_paired_with_another_endpoint_is_not_enrolled() {
    let lab = Lab::new(&[]);
    lab.bind("n-1", "mac", "manual");
    let before = lab.records();
    let fingerprint = "1".repeat(64);
    for handle in ["mac", "n-1"] {
        let endpoint = "c".repeat(64);
        let enroll = ["node", "enroll", handle, "--fingerprint", &fingerprint];
        let shown = lab.run(&[&enroll[..], &["--endpoint", &endpoint]].concat());
        assert_eq!((shown.code, shown.out.as_str()), (2, ""), "{}", shown.err);
        let told = format!("'{handle}' is paired with another endpoint on this host");
        assert!(shown.err.contains(&told), "{}", shown.err);
    }
    assert_eq!(lab.records(), before);
}

/// Two terminals enroll two machines with one handle. Each finds it free.
#[tokio::test]
async fn an_enrollment_does_not_replace_one_that_was_faster() {
    let lab = Lab::new(&[]);
    let socket = lab.run_dir.join(KLEYAD_SOCKET_NAME);
    let listener = PrivateUnixListener::bind(socket).unwrap();
    let (fingerprint, endpoint) = ("1".repeat(64), "c".repeat(64));
    let enroll = ["node", "enroll", "mac", "--fingerprint", &fingerprint];
    let mut command = lab.command(&[&enroll[..], &["--endpoint", &endpoint]].concat());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = tokio::process::Command::from(command).spawn().unwrap();

    let mut stream = listener.accept().await;
    let _hello: BusHello = read_frame(&mut stream).await.unwrap();
    let _host_info: BusRequest = read_frame(&mut stream).await.unwrap();
    let info = own_host_info(kleya_cli::bus::LOCAL_REVISION);
    write_frame(&mut stream, &info).await.unwrap();
    let asked: BusRequest = read_frame(&mut stream).await.unwrap();
    let BusRequest::RemoteCoreRequest { binding, .. } = asked else {
        panic!("{asked:?}");
    };
    lab.bind("mac", "mac", "manual");
    let before = lab.records();
    let digest = |c: &str| kleya_core::Blake3Digest::new(c.repeat(64)).unwrap();
    let mut paired = *binding;
    paired.node_endpoint = Some(kleya_core::IrohEndpointId::new(endpoint).unwrap());
    (paired.node_pqc, paired.pairing_key) = (Some(digest("6")), Some(digest("7")));
    paired.state = HostBindingState::Paired;
    let answer = BusResponse::RemoteCoreReply {
        frame: CoreFrame::Capabilities {
            capabilities: Vec::new(),
        },
        node_revision: kleya_cli::bus::LOCAL_REVISION.to_owned(),
        binding: Some(Box::new(paired)),
    };
    write_frame(&mut stream, &answer).await.unwrap();

    let out = child.wait_with_output().await.unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        (out.status.code(), out.stdout.as_slice()),
        (Some(2), &b""[..]),
        "{said}"
    );
    assert!(
        said.contains("'mac' is paired with another endpoint"),
        "{said}"
    );
    assert_eq!(lab.records(), before);
}

/// In another case, or with a space, it would look like the name of another Node.
#[test]
fn a_name_that_no_node_can_have_is_refused_before_anybody_is_asked() {
    let lab = lab(&[("list", nodes(&[])), planned()]);
    for name in ["Dev", "dev ", " dev", "", "dev_1", "-dev"] {
        let name = format!("--name={name}");
        let shown = lab.run(&["launch", "--enrollment", "fingerprint", &name]);
        assert_eq!((shown.code, shown.out.as_str()), (2, ""), "{}", shown.err);
        assert!(shown.err.contains("node name must match"), "{}", shown.err);
    }
    assert!(!lab.tmp.path().join("requests").exists());
}
