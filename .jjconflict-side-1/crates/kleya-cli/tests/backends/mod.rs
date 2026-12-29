//! A compute provider with two backends: `vm`, which mounts Spaces, and `box`, which does not.

use super::{
    handles::{described, ended, refusal, Lab, Shown},
    write_exec,
};
use kleya_ipc::{
    read_frame, write_frame, BusHello, BusRequest, PrivateUnixListener, KLEYAD_SOCKET_NAME,
};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt as _};

fn info() -> Value {
    let backend = |name: &str, kind: &str, modes: &[&str], spaces: &str| {
        json!({
            "name": name, "node_kind": kind, "enrollment_modes": modes, "markets": ["spot"],
            "spaces": spaces,
        })
    };
    json!({"kind": "provider-info", "id": 0, "info": {
        "provider": "mock", "protocol": "node-provider/v1", "version": "1.0.0", "backends": [
            backend("vm", "bare-metal", &["secret", "fingerprint"], "mount"),
            backend("box", "container", &["fingerprint"], "none"),
        ],
    }})
}

fn ready(backend: &str, enrollment: &str) -> Value {
    let mut ready = json!({
        "kind": "preflight", "id": 0, "scope": "lab", "backend": backend,
        "enrollment": enrollment,
    });
    if enrollment == "secret" {
        ready["delivery_key"] = "key".into();
    }
    ready
}

fn node(id: &str, name: Option<&str>, backend: &str) -> Value {
    json!({
        "provider": "mock", "scope": "lab", "node_id": id, "name": name, "backend": backend,
        "node_kind": "container", "state": "running", "managed": true,
        "instance_type": "4vcpu-16gb", "started_at": "2026-12-27T08:00:00Z",
        "expires_at": "2026-12-27T16:00:00Z",
    })
}

fn nodes(nodes: &[Value], unread: &[&str]) -> Value {
    let unread = unread.iter();
    let unread = unread.map(|name| json!({"backend": name, "reason": "access denied"}));
    json!({"kind": "nodes", "id": 0, "nodes": nodes, "unread": unread.collect::<Vec<_>>()})
}

impl Lab {
    fn configure_space(&self) {
        let spaces = self.tmp.path().join("spaces");
        fs::create_dir(&spaces).unwrap();
        fs::set_permissions(&spaces, fs::Permissions::from_mode(0o700)).unwrap();
        let demo = json!({
            "space_name": "demo", "space_id": "1".repeat(64), "bucket": "test-bucket",
            "prefix": "", "key_store": "file",
        });
        fs::write(spaces.join("demo.json"), demo.to_string()).unwrap();
    }

    /// ID of the Node that this host knows as `name`.
    fn bound(&self, name: &str) -> Option<String> {
        let store = kleya_cli::bindings::BindingStore::open_at(self.tmp.path().join("bindings"));
        let found = store.unwrap().resolve(name).unwrap();
        found.map(|binding| binding.host_id)
    }
}

fn planned() -> Value {
    json!({"kind": "launched", "id": 0, "dry_run_summary": "plan", "node": null})
}

/// A plugin that settles a launch as `ready` says.
fn launching(ready: Value) -> Lab {
    Lab::new(&[
        ("list", nodes(&[], &[])),
        ("describe-provider", info()),
        ("enrollment-preflight", ready),
        ("launch", planned()),
    ])
}

#[test]
fn a_launch_passes_the_choice_on_and_takes_what_the_plugin_settles() {
    let lab = launching(ready("box", "fingerprint"));
    let shown = lab.run(&["launch", "--backend", "box", "--dry-run"]);
    assert_eq!((shown.code, shown.out.as_str()), (0, "plan\n"));
    let [preflight] = &lab.asked("enrollment-preflight")[..] else {
        panic!("one preflight");
    };
    assert_eq!(preflight["backend"], "box");
    assert_eq!(preflight.get("enrollment"), None);
    let spec = &lab.asked("launch")[0]["spec"];
    assert_eq!(spec["backend"], "box");
    assert_eq!(spec["enrollment"], "fingerprint");
    assert_eq!(spec["delivery_key"], Value::Null);

    // Without a choice nothing is sent, and the plugin decides.
    let lab = launching(ready("vm", "secret"));
    assert_eq!(lab.run(&["launch", "--dry-run"]).code, 0);
    let preflight = &lab.asked("enrollment-preflight")[0];
    assert_eq!(preflight.get("backend"), None);
    let spec = &lab.asked("launch")[0]["spec"];
    assert_eq!(spec["backend"], "vm");
    assert_eq!(spec["enrollment"], "secret");
    assert_eq!(spec["delivery_key"], "key");
}

#[test]
fn a_backend_that_the_plugin_does_not_have_starts_nothing() {
    let mut refused = refusal("config-invalid", "no backend fargate, only vm, box");
    refused["id"] = 2.into();
    let lab = launching(refused);
    let shown = lab.run(&["launch", "--backend", "fargate"]);
    assert_eq!((shown.code, shown.out.as_str()), (2, ""));
    assert!(shown.err.contains("only vm, box"), "{}", shown.err);
    assert!(!shown.err.contains("another version"), "{}", shown.err);
    assert_eq!(lab.asked("launch"), [] as [Value; 0]);
    // The local daemon was not needed for that.
    assert!(!lab.run_dir.exists());

    for name in ["EC2", "", "a b", &"a".repeat(33)] {
        let lab = launching(ready("vm", "secret"));
        let shown = lab.run(&["launch", "--backend", name]);
        assert_eq!(shown.code, 2, "{name}: {}", shown.err);
        assert_eq!(lab.asked("describe-provider"), [] as [Value; 0]);
    }
}

#[test]
fn a_plugin_that_ignores_a_choice_launches_nothing() {
    for (settled, choice) in [
        (ready("vm", "secret"), ["--backend", "box"]),
        (ready("vm", "secret"), ["--enrollment", "fingerprint"]),
        (ready("cell", "fingerprint"), ["--name", "x"]),
        (ready("box", "secret"), ["--name", "x"]),
    ] {
        let lab = launching(settled);
        let shown = lab.run(&[&["launch"], &choice[..]].concat());
        assert_eq!(shown.code, 74, "{}", shown.err);
        assert!(shown.err.contains("nothing was launched"), "{}", shown.err);
        assert_eq!(lab.asked("launch"), [] as [Value; 0]);
    }
}

#[test]
fn a_backend_without_spaces_refuses_one_and_does_without_the_capability() {
    let lab = launching(ready("box", "fingerprint"));
    lab.configure_space();
    let shown = lab.run(&["launch", "--backend", "box", "--space", "demo"]);
    assert_eq!(shown.code, 2, "{}", shown.err);
    let told = "backend 'box' cannot mount a Space, so none was launched: leave out --space, or \
                choose --backend vm";
    assert!(shown.err.contains(told), "{}", shown.err);
    assert_eq!(lab.asked("launch"), [] as [Value; 0]);

    // The configuration enables `nodes` and `spaces`.
    let shown = lab.run(&["launch", "--backend", "box", "--dry-run"]);
    assert_eq!((shown.code, shown.out.as_str()), (0, "plan\n"));
    assert!(
        shown.err.contains("'spaces' is not installed"),
        "{}",
        shown.err
    );
    let spec = &lab.asked("launch")[0]["spec"];
    assert_eq!(spec["enabled_capabilities"], json!(["nodes"]));

    let lab = launching(ready("vm", "secret"));
    lab.configure_space();
    let shown = lab.run(&["launch", "--space", "demo", "--dry-run"]);
    assert_eq!((shown.code, shown.err.as_str()), (0, ""));
    let spec = &lab.asked("launch")[0]["spec"];
    assert_eq!(spec["enabled_capabilities"], json!(["nodes", "spaces"]));
}

#[test]
fn a_plugin_without_backends_launches_nothing_and_hides_no_other() {
    let old = json!({"kind": "provider-info", "id": 0, "info": {
        "provider": "mock", "protocol": "node-provider/v1", "version": "0.9.0",
        "node_kinds": ["bare-metal"], "enrollment_modes": ["fingerprint"],
    }});
    let lab = Lab::new(&[("describe-provider", old), ("launch", planned())]);
    let shown = lab.run(&["launch", "--enrollment", "fingerprint"]);
    assert_eq!(shown.code, 74, "{}", shown.err);
    for told in ["kleya-node-mock", "another version", "lists its backends"] {
        assert!(shown.err.contains(told), "{told}: {}", shown.err);
    }
    assert_eq!(lab.asked("launch"), [] as [Value; 0]);

    let current = format!("read -r _; echo '{}'", info());
    write_exec(&lab.bin_dir.join("kleya-node-other"), &current);
    let shown = lab.run(&["node", "provider", "list"]);
    assert_eq!(shown.code, 0);
    assert!(shown.err.contains("left out"), "{}", shown.err);
    let columns: Vec<_> = shown.out.trim_end().split('\t').collect();
    let path = lab.bin_dir.join("kleya-node-other");
    let path = path.display().to_string();
    let expected = ["other", "1.0.0", "secret,fingerprint", &path, "vm,box"];
    assert_eq!(columns, expected);
    let shown = lab.run(&["node", "provider", "list", "--json"]);
    let list: Value = serde_json::from_str(&shown.out).unwrap();
    assert_eq!(list["items"][0]["backends"], info()["info"]["backends"]);

    // A plugin that Kleya publishes has a command that updates it.
    write_exec(&lab.bin_dir.join("kleya-node-aws"), "read -r _; echo '{}'");
    let shown = lab.run(&["node", "provider", "list"]);
    let update = "Run: kleya update. It replaces the plugin too";
    assert!(shown.err.contains(update), "{}", shown.err);
}

#[test]
fn a_list_shows_both_backends_local_names_and_what_is_missing() {
    let both = [
        node("n-1", Some("dev"), "vm"),
        node("n-2", None, "box"),
        node("n-3", None, "box"),
    ];
    let lab = Lab::new(&[("list", nodes(&both, &["cell"]))]);
    lab.bind("n-2", "sandbox", "mock");
    // It can be on the backend that was not read, so nobody is told that it is gone.
    lab.bind("n-9", "away", "mock");
    let shown = lab.run(&["list"]);
    assert_eq!(shown.code, 0);
    let rest = "lab\t2026-12-27T08:00:00Z\t2026-12-27T16:00:00Z\n";
    let expected = [
        format!("n-1\tdev\tRunning\tvm\t4vcpu-16gb\t-\t{rest}"),
        format!("n-2\tsandbox\tRunning\tbox\t4vcpu-16gb\t-\t{rest}"),
        format!("n-3\t-\tRunning\tbox\t4vcpu-16gb\t-\t{rest}"),
    ];
    assert_eq!(shown.out, expected.concat());
    let missing = "the Nodes of the backend 'cell' could not be read and are missing here: access \
                   denied\n";
    assert_eq!(shown.err, missing);

    let shown = lab.run(&["list", "--json"]);
    assert_eq!(shown.err, missing);
    let list: Value = serde_json::from_str(&shown.out).unwrap();
    assert_eq!(list["items"][1]["name"], "sandbox");
    assert_eq!(list["items"][1]["backend"], "box");
    assert_eq!(list["items"][1]["expires_at"], "2026-12-27T16:00:00Z");

    let lab = Lab::new(&[("list", nodes(&both, &[]))]);
    lab.bind("n-9", "away", "mock");
    let shown = lab.run(&["list"]);
    let gone = "paired, but not in this answer: away (";
    assert!(shown.err.starts_with(gone), "{}", shown.err);
}

#[test]
fn a_name_in_two_backends_is_ambiguous_and_ends_nothing() {
    let unknown = refusal("not-found", "none");
    let twice = [
        node("i-0a", Some("dev"), "vm"),
        node("n-2", Some("dev"), "box"),
    ];
    let lab = Lab::new(&[
        ("describe", unknown.clone()),
        ("list", nodes(&twice, &[])),
        ended(),
    ]);
    let shown = lab.run(&["terminate", "dev", "--yes"]);
    assert_eq!(shown.code, 4, "{}", shown.err);
    let choice = "name one by its ID: i-0a (vm, Running), n-2 (box, Running)";
    assert!(shown.err.contains(choice), "{}", shown.err);
    assert_eq!(lab.ended(), [] as [&str; 0]);

    // A backend that could not be read may have the Node, and that is said.
    let lab = Lab::new(&[("describe", unknown), ("list", nodes(&[], &["box"]))]);
    let shown = lab.run(&["terminate", "dev", "--yes"]);
    assert_ne!(shown.code, 0);
    let missing = "backend 'box' could not be read";
    assert!(shown.err.contains(missing), "{}", shown.err);
    assert_eq!(lab.ended(), [] as [&str; 0]);
}

/// `kleya launch --name dev` on `vm`, with these answers to `launch` and `wait-running`.
async fn launched(answer: Value, running: Value) -> (Lab, Shown) {
    let lab = Lab::new(&[
        ("list", nodes(&[], &[])),
        ("describe-provider", info()),
        ("enrollment-preflight", ready("vm", "fingerprint")),
        ("launch", answer),
        ("wait-running", running),
    ]);
    fs::create_dir(&lab.run_dir).unwrap();
    fs::set_permissions(&lab.run_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = PrivateUnixListener::bind(lab.run_dir.join(KLEYAD_SOCKET_NAME)).unwrap();
    let kleyad = tokio::spawn(async move {
        let mut stream = listener.accept().await;
        let _hello: BusHello = read_frame(&mut stream).await.unwrap();
        let asked: BusRequest = read_frame(&mut stream).await.unwrap();
        assert_eq!(asked, BusRequest::HostInfo);
        let info = super::own_host_info("rev1");
        write_frame(&mut stream, &info).await.unwrap();
    });
    let run = tokio::task::spawn_blocking(move || {
        let shown = lab.run(&["launch", "--name", "dev"]);
        (lab, shown)
    });
    let ended = run.await.unwrap();
    kleyad.await.unwrap();
    ended
}

fn started(node: &Value) -> Value {
    json!({"kind": "launched", "id": 0, "dry_run_summary": null, "node": node})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_that_does_not_fit_the_launch_never_hides_the_node() {
    let vm = node("n-1", Some("dev"), "vm");
    let (lab, shown) = launched(started(&vm), described(&vm)).await;
    assert_eq!(
        (shown.code, shown.out.as_str()),
        (0, "running: id=n-1 name=dev\n")
    );
    assert_eq!(lab.bound("dev"), Some("n-1".into()));

    // It runs on another backend than the one that was settled.
    let other = node("n-1", Some("dev"), "box");
    let (lab, shown) = launched(started(&other), described(&other)).await;
    assert_eq!((shown.code, shown.out.as_str()), (74, ""), "{}", shown.err);
    for told in ["backend 'box'", "kleya terminate n-1 --provider mock"] {
        assert!(shown.err.contains(told), "{told}: {}", shown.err);
    }
    assert_eq!(lab.asked("wait-running"), [] as [Value; 0]);
    assert_eq!(lab.bound("dev"), Some("n-1".into()));

    // Nobody asked for a plan, so nobody knows what was done.
    let (_, shown) = launched(planned(), described(&vm)).await;
    assert_eq!((shown.code, shown.out.as_str()), (74, ""), "{}", shown.err);
    let told = "a Node may have been launched all the same: look for it with `kleya list \
                --provider mock`";
    assert!(shown.err.contains(told), "{}", shown.err);

    // Another Node runs, and nothing is known of this one.
    let another = described(&node("n-2", Some("dev"), "vm"));
    let (lab, shown) = launched(started(&vm), another).await;
    assert_eq!((shown.code, shown.out.as_str()), (74, ""), "{}", shown.err);
    assert!(shown.err.contains("launched: id=n-1"), "{}", shown.err);
    assert_eq!(lab.bound("dev"), Some("n-1".into()));
}

/// The other backend can have a Node of the same name, and nothing says that it has not.
#[test]
fn a_name_is_not_settled_by_a_list_that_was_read_in_part() {
    let unknown = ("describe", refusal("not-found", "none"));
    let one = [node("n-1", Some("dev"), "vm")];
    for found in [&one[..], &[]] {
        let lab = Lab::new(&[unknown.clone(), ("list", nodes(found, &["box"])), ended()]);
        for args in [
            &["terminate", "dev", "--yes"][..],
            &["connect", "dev"],
            &["node", "exec", "dev", "--", "true"],
            &["node", "revoke", "dev"],
        ] {
            let shown = lab.run(args);
            assert_eq!(shown.code, 70, "{args:?}: {}", shown.err);
            for told in ["backend 'box' could not be read", "by its ID"] {
                assert!(shown.err.contains(told), "{args:?}: {}", shown.err);
            }
            let known = shown.err.contains("n-1 (vm)");
            assert_eq!(known, !found.is_empty(), "{}", shown.err);
        }
        assert_eq!(lab.ended(), [] as [&str; 0]);
    }

    // One that has ended is not meant, and is no proof that there is no other.
    let mut old = one[0].clone();
    old["state"] = "terminated".into();
    let list = ("list", nodes(&[old], &["box"]));
    let lab = Lab::new(&[unknown.clone(), list, ended()]);
    let shown = lab.run(&["terminate", "dev", "--yes"]);
    assert_eq!(shown.code, 70, "{}", shown.err);
    for told in ["n-1 had this name and has ended\n", "by its ID"] {
        assert!(shown.err.contains(told), "{}", shown.err);
    }
    assert!(!shown.err.contains("It can be"), "{}", shown.err);
    assert_eq!(lab.ended(), [] as [&str; 0]);

    // The ID needs no list, and a name on this host is settled.
    let known = described(&node("n-1", Some("dev"), "vm"));
    let lab = Lab::new(&[("describe", known), ("list", nodes(&[], &["box"])), ended()]);
    assert_eq!(lab.run(&["terminate", "n-1", "--yes"]).code, 0);
    lab.bind("n-1", "sandbox", "mock");
    assert_eq!(lab.run(&["terminate", "sandbox", "--yes"]).code, 0);
    assert_eq!(lab.ended(), ["n-1", "n-1"]);
    assert_eq!(lab.asked("list"), [] as [Value; 0]);
}

#[test]
fn a_dry_run_that_started_a_node_names_it() {
    let lab = Lab::new(&[
        ("list", nodes(&[], &[])),
        ("describe-provider", info()),
        ("enrollment-preflight", ready("vm", "secret")),
        ("launch", started(&node("n-1", Some("dev"), "vm"))),
    ]);
    // Without them the command would look for the Node in another account or region.
    let options = ["--profile", "my lab", "--region", "lab-2"];
    let launch = ["launch", "--name", "dev", "--dry-run"];
    let shown = lab.run(&[&options[..], &launch].concat());
    assert_eq!((shown.code, shown.out.as_str()), (74, ""), "{}", shown.err);
    let told = "kleya --profile 'my lab' --region lab-2 terminate n-1 --provider mock";
    assert!(shown.err.contains(told), "{}", shown.err);
    assert_eq!(lab.asked("wait-running"), [] as [Value; 0]);
}

#[test]
fn a_plugin_that_ends_without_an_answer_hides_no_other() {
    let lab = Lab::new(&[("describe-provider", info())]);
    write_exec(&lab.bin_dir.join("kleya-node-broken"), "exit 1");
    let refuses = refusal("config-invalid", "no settings").to_string();
    let refuses = format!("read -r _; echo '{refuses}'");
    write_exec(&lab.bin_dir.join("kleya-node-refuses"), &refuses);
    let shown = lab.run(&["node", "provider", "list"]);
    assert_eq!(shown.code, 0, "{}", shown.err);
    assert!(shown.out.starts_with("mock\t"), "{}", shown.out);
    assert_eq!(shown.out.lines().count(), 1);
    assert_eq!(shown.err.matches("left out").count(), 2, "{}", shown.err);
    for name in ["broken", "refuses"] {
        assert!(shown.err.contains(name), "{}", shown.err);
    }
}

/// Who may not use a backend can still launch on another, and is told what was not looked at.
#[test]
fn a_backend_that_cannot_be_read_does_not_hide_an_owner_or_stop_a_launch() {
    let launch = ["launch", "--backend", "box", "--name", "dev", "--dry-run"];
    let lab = |found: &[Value]| {
        Lab::new(&[
            ("list", nodes(found, &["vm"])),
            ("describe-provider", info()),
            ("enrollment-preflight", ready("box", "fingerprint")),
            ("launch", planned()),
        ])
    };
    let mut old = node("n-1", Some("dev"), "box");
    old["state"] = "terminated".into();
    for found in [&[][..], &[old]] {
        let lab = lab(found);
        let shown = lab.run(&launch);
        assert_eq!(
            (shown.code, shown.out.as_str()),
            (0, "plan\n"),
            "{}",
            shown.err
        );
        let told = "the backend 'vm' could not be read, so a Node there can have the name 'dev' \
                    too: access denied\n";
        assert!(shown.err.starts_with(told), "{}", shown.err);
    }

    let lab = lab(&[node("n-1", Some("dev"), "box")]);
    let shown = lab.run(&launch);
    assert_eq!((shown.code, shown.out.as_str()), (2, ""), "{}", shown.err);
    let taken = "the name 'dev' is taken at mock by n-1 (Running) in lab";
    assert!(shown.err.contains(taken), "{}", shown.err);
    // Nothing is settled for a launch that is refused.
    for kind in ["describe-provider", "enrollment-preflight", "launch"] {
        assert_eq!(lab.asked(kind), [] as [Value; 0], "{kind}");
    }
}
