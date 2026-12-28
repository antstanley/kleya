//! Which Node a handle means, above all for `kleya terminate`: its ID or its exact name.

use super::{kleya_bin, setup_env_dir, write_exec};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt::Write as _, fs, path::PathBuf, process::Command};

mod gone;
mod taken;

/// `kleya` with a scripted provider plugin called `mock`.
pub struct Lab {
    pub tmp: tempfile::TempDir,
    pub bin_dir: PathBuf,
    pub run_dir: PathBuf,
    cfg_path: PathBuf,
}

pub struct Shown {
    pub code: i32,
    pub out: String,
    pub err: String,
}

fn node(id: &str, name: Option<&str>) -> Value {
    json!({
        "provider": "mock", "scope": "lab", "node_id": id, "name": name, "state": "running",
        "managed": true, "backend": "vm", "node_kind": "container",
    })
}

fn nodes(nodes: &[Value]) -> Value {
    json!({"kind": "nodes", "id": 0, "nodes": nodes, "unread": []})
}

pub fn described(node: &Value) -> Value {
    json!({"kind": "node", "id": 0, "node": node})
}

pub fn refusal(code: &str, message: &str) -> Value {
    json!({"kind": "error", "id": 0, "code": code, "message": message})
}

pub fn ended() -> (&'static str, Value) {
    ("terminate", json!({"kind": "ok", "id": 0}))
}

impl Lab {
    /// A plugin that answers a request of each `kind` with the reply beside it, in which
    /// `"id":0` stands for the ID of the request.
    pub fn new(replies: &[(&str, Value)]) -> Self {
        Self::doing(replies, "")
    }

    /// The same, and the shell command `before` runs after a request and before its answer.
    fn doing(replies: &[(&str, Value)], before: &str) -> Self {
        let to_request = |reply: &Value| reply.to_string().replace(r#""id":0"#, r#""id":'$id'"#);
        Self::with_script(replies, to_request, before)
    }

    /// A plugin that answers no request in particular.
    fn unaddressed(replies: &[(&str, Value)]) -> Self {
        Self::with_script(replies, Value::to_string, "")
    }

    fn with_script(
        replies: &[(&str, Value)],
        shown: impl Fn(&Value) -> String,
        before: &str,
    ) -> Self {
        let (tmp, bin_dir, run_dir, cfg_path) = setup_env_dir();
        let mut cases = String::new();
        for (kind, reply) in replies {
            let reply = shown(reply);
            writeln!(cases, "*'\"kind\":\"{kind}\"'*) echo '{reply}' ;;").unwrap();
        }
        let dir = tmp.path().display().to_string();
        let script = format!(
            "cd '{dir}'\nwhile IFS= read -r line; do printf '%s\\n' \"$line\" >> requests\n\
             id=${{line#*'\"id\":'}}; id=${{id%%[!0-9]*}}\n{before}\n\
             case \"$line\" in\n{cases}esac\ndone"
        );
        write_exec(&bin_dir.join("kleya-node-mock"), &script);
        Self {
            tmp,
            bin_dir,
            run_dir,
            cfg_path,
        }
    }

    /// Run `kleya` without anything on stdin, so that no question is answered with yes.
    pub fn run(&self, args: &[&str]) -> Shown {
        let out = self
            .command(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        Shown {
            code: out.status.code().unwrap(),
            out: String::from_utf8(out.stdout).unwrap(),
            err: crate::own_config::without_config(&String::from_utf8(out.stderr).unwrap()),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(kleya_bin());
        command
            .env("HOME", self.tmp.path())
            .env("KLEYA_RUNTIME_DIR", &self.run_dir)
            .env("KLEYA_BINDINGS_DIR", self.tmp.path().join("bindings"))
            .env("KLEYA_SPACES_DIR", self.tmp.path().join("spaces"))
            .args(["--config", self.cfg_path.to_str().unwrap()])
            .args(["--provider", "mock"])
            .args(args);
        command
    }

    /// The requests of one kind that the plugin got.
    pub fn asked(&self, kind: &str) -> Vec<Value> {
        let log = fs::read_to_string(self.tmp.path().join("requests")).unwrap_or_default();
        let all = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        all.filter(|request| request["kind"] == kind).collect()
    }

    /// The IDs of the Nodes that the plugin was told to end.
    pub fn ended(&self) -> Vec<String> {
        let asked = self.asked("terminate");
        let ids = asked.iter().map(|asked| asked["node_id"].as_str().unwrap());
        ids.map(str::to_owned).collect()
    }

    /// Know the Node `id` of `provider` as `name`.
    pub fn bind(&self, id: &str, name: &str, provider: &str) {
        super::save_paired_binding(&self.tmp.path().join("bindings"));
        let store = kleya_cli::bindings::BindingStore::open_at(self.tmp.path().join("bindings"));
        let store = store.unwrap();
        let mut binding = store.resolve(super::UPDATED_NODE).unwrap().unwrap();
        binding.host_id = id.into();
        binding.provider = kleya_core::PluginName::new(provider).unwrap();
        store.save(&binding, Some(name)).unwrap();
    }
}

impl Lab {
    /// Each file of the store with its content.
    fn records(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let files = fs::read_dir(self.tmp.path().join("bindings")).unwrap();
        let read = |path: PathBuf| (path.clone(), fs::read(path).unwrap());
        files.map(|file| read(file.unwrap().path())).collect()
    }
}

/// Every command that asks a provider which Node a handle means.
const COMMANDS: [&[&str]; 5] = [
    &["terminate", "dev", "--yes"],
    &["connect", "dev"],
    &["node", "exec", "dev", "--", "true"],
    &["node", "copy", "dev", "/dev/null", ":x"],
    &["node", "revoke", "dev"],
];

/// A plugin can ignore the name that it is asked for, or take it for a pattern.
#[test]
fn a_node_of_another_name_is_never_taken() {
    let unknown = ("describe", refusal("config-invalid", "that is no ID"));
    for other in [
        Some("devbox"),
        Some("DEV"),
        Some(" dev"),
        Some("dev,x"),
        None,
    ] {
        let lab = Lab::new(&[
            unknown.clone(),
            ("list", nodes(&[node("n-1", other)])),
            ended(),
        ]);
        // This host knows the wrong Node, so no command fails only for want of a binding.
        lab.bind("n-1", "elsewhere", "mock");
        for args in COMMANDS {
            let shown = lab.run(args);
            assert_eq!(shown.code, 3, "{args:?} {other:?}: {}", shown.err);
            assert!(shown.err.contains("dev"), "{}", shown.err);
        }
        assert_eq!(lab.ended(), [] as [&str; 0]);
    }
    let both = [node("n-1", Some("devbox")), node("n-2", Some("dev"))];
    let lab = Lab::new(&[unknown.clone(), ("list", nodes(&both)), ended()]);
    assert_eq!(lab.run(&["terminate", "dev", "--yes"]).code, 0);
    assert_eq!(lab.ended(), ["n-2"]);

    // A pattern stands for itself, and so does each other name that somebody gave a Node.
    let lab = Lab::new(&[unknown.clone(), ("list", nodes(&both)), ended()]);
    for pattern in ["dev*", "de?", "*", "d\\ev", "dev,devbox", "dev ", "Dev"] {
        let shown = lab.run(&["terminate", pattern, "--yes"]);
        assert_eq!(shown.code, 3, "{pattern}: {}", shown.err);
    }
    assert_eq!(lab.ended(), [] as [&str; 0]);
    for name in ["dev*", "My Box, 2"] {
        let found = nodes(&[node("n-1", Some("devbox")), node("n-3", Some(name))]);
        let lab = Lab::new(&[unknown.clone(), ("list", found), ended()]);
        assert_eq!(lab.run(&["terminate", name, "--yes"]).code, 0, "{name}");
        assert_eq!(lab.ended(), ["n-3"]);
    }
}

#[test]
fn a_name_of_two_nodes_ends_neither() {
    let twice = [node("n-1", Some("dev")), node("n-2", Some("dev"))];
    let lab = Lab::new(&[
        ("describe", refusal("not-found", "none")),
        ("list", nodes(&twice)),
        ended(),
    ]);
    for args in COMMANDS {
        let shown = lab.run(args);
        assert_eq!(shown.code, 4, "{args:?}: {}", shown.err);
        let choice = "name one by its ID: n-1 (vm, Running), n-2 (vm, Running)";
        assert!(shown.err.contains(choice), "{}", shown.err);
    }
    assert_eq!(lab.ended(), [] as [&str; 0]);
}

fn in_state(id: &str, name: &str, state: &str) -> Value {
    let mut node = node(id, Some(name));
    node["state"] = state.into();
    node
}

/// EC2 shows a terminated instance for about an hour, with its name.
#[test]
fn a_node_that_has_ended_has_given_up_its_name() {
    let unknown = ("describe", refusal("not-found", "none"));
    for end in ["terminating", "terminated"] {
        // The new one is meant, whatever the order.
        for old_first in [true, false] {
            let mut both = [
                in_state("n-1", "dev", end),
                in_state("n-2", "dev", "running"),
            ];
            if !old_first {
                both.reverse();
            }
            let lab = Lab::new(&[unknown.clone(), ("list", nodes(&both)), ended()]);
            let shown = lab.run(&["terminate", "dev", "--yes"]);
            assert_eq!(shown.code, 0, "{}", shown.err);
            assert_eq!(lab.ended(), ["n-2"]);
            // Who had the name before is of no use to somebody whose Node was found.
            assert!(!shown.err.contains("had this name"), "{}", shown.err);
        }

        let gone = [in_state("n-1", "dev", end)];
        let lab = Lab::new(&[unknown.clone(), ("list", nodes(&gone)), ended()]);
        lab.bind("n-1", "elsewhere", "mock");
        for args in COMMANDS {
            let shown = lab.run(args);
            assert_eq!(shown.code, 3, "{args:?}: {}", shown.err);
            let said = "n-1 had this name and has ended\n";
            assert!(shown.err.contains(said), "{}", shown.err);
        }
        assert_eq!(lab.ended(), [] as [&str; 0]);
    }
    // Only the end counts: each of these can run again, or nobody knows.
    for state in ["pending", "stopping", "stopped", "unknown"] {
        let both = [
            in_state("n-1", "dev", state),
            in_state("n-2", "dev", "running"),
        ];
        let lab = Lab::new(&[unknown.clone(), ("list", nodes(&both)), ended()]);
        let shown = lab.run(&["terminate", "dev", "--yes"]);
        assert_eq!(shown.code, 4, "{state}: {}", shown.err);
        assert_eq!(lab.ended(), [] as [&str; 0]);
    }
}

#[test]
fn an_id_finds_a_node_that_has_ended() {
    let gone = described(&in_state("n-1", "dev", "terminated"));
    let lab = Lab::new(&[("describe", gone), ended()]);
    let shown = lab.run(&["terminate", "n-1", "--yes"]);
    assert_eq!(shown.code, 0, "{}", shown.err);
    assert_eq!(lab.ended(), ["n-1"]);
}

/// Otherwise a Node whose name looks like the ID would be taken for the one that was meant.
#[test]
fn an_id_that_could_not_be_looked_up_is_not_taken_for_a_name() {
    let named = nodes(&[node("n-9", Some("dev"))]);
    for (reply, code) in [
        (refusal("provider", "throttled"), 70),
        (refusal("timeout", "slow"), 70),
        (refusal("capacity", "full"), 71),
        (refusal("quota", "reached"), 72),
        (refusal("cancelled", "stopped"), 10),
        (refusal("unmanaged", "dev is of others"), 9),
        (json!({"kind": "node"}), 74),
        (json!({"kind": "ok", "id": 0}), 74),
    ] {
        let lab = Lab::new(&[("describe", reply), ("list", named.clone()), ended()]);
        lab.bind("n-9", "elsewhere", "mock");
        for args in COMMANDS {
            let shown = lab.run(args);
            assert_eq!(shown.code, code, "{args:?}: {}", shown.err);
        }
        assert_eq!(lab.asked("list"), [] as [Value; 0]);
        assert_eq!(lab.ended(), [] as [&str; 0]);
    }
}

#[test]
fn only_the_answer_that_it_is_no_id_leads_to_a_name() {
    for reply in [
        refusal("not-found", "none"),
        refusal("config-invalid", "that is no ID"),
        // One that answers with another Node did not take it for an ID.
        described(&node("n-7", Some("x"))),
    ] {
        let named = nodes(&[node("n-9", Some("dev"))]);
        let lab = Lab::new(&[("describe", reply), ("list", named), ended()]);
        assert_eq!(lab.run(&["terminate", "dev", "--yes"]).code, 0);
        assert_eq!(lab.ended(), ["n-9"]);
    }
    // An ID needs no list.
    let known = described(&node("n-1", Some("dev")));
    let lab = Lab::new(&[("describe", known), ("list", nodes(&[])), ended()]);
    assert_eq!(lab.run(&["terminate", "n-1", "--yes"]).code, 0);
    assert_eq!(lab.ended(), ["n-1"]);
    assert_eq!(lab.asked("list"), [] as [Value; 0]);
}

#[test]
fn the_question_names_the_id_and_the_name() {
    for (handle, name, question) in [
        ("n-1", Some("dev"), "terminate 'dev' (n-1)? [y/N]"),
        ("n-1", None, "terminate n-1, which has no name? [y/N]"),
        (
            "box",
            Some("dev"),
            "terminate 'dev' (n-1), given as 'box'? [y/N]",
        ),
    ] {
        let lab = Lab::new(&[("describe", described(&node("n-1", name))), ended()]);
        lab.bind("n-1", "box", "mock");
        let shown = lab.run(&["terminate", handle]);
        assert_eq!((shown.code, shown.out.as_str()), (10, ""), "{}", shown.err);
        assert!(shown.err.contains(question), "{}", shown.err);
        assert_eq!(lab.ended(), [] as [&str; 0]);
    }
}

/// Nobody can say what it is, or whether it is gone. That holds with `--yes` too.
#[test]
fn a_known_node_that_cannot_be_shown_is_not_asked_about() {
    let another = described(&node("n-2", Some("box")));
    for (reply, code) in [
        (refusal("not-found", "none"), 3),
        (refusal("provider", "throttled"), 70),
        (another, 74),
    ] {
        // Another host has started a Node of the same name since.
        let named = nodes(&[node("n-2", Some("box"))]);
        let lab = Lab::new(&[("describe", reply), ("list", named), ended()]);
        lab.bind("n-1", "box", "mock");
        let before = lab.records();
        for args in [&["terminate", "box"][..], &["terminate", "box", "--yes"]] {
            let shown = lab.run(args);
            assert_eq!(
                (shown.code, shown.out.as_str()),
                (code, ""),
                "{}",
                shown.err
            );
            assert!(!shown.err.contains("[y/N]"), "{}", shown.err);
        }
        assert_eq!(lab.asked("list"), [] as [Value; 0]);
        assert_eq!(lab.ended(), [] as [&str; 0]);
        assert_eq!(lab.records(), before);
    }
}

/// Two providers can each have a Node with the ID `7`.
#[test]
fn a_node_of_another_provider_is_not_ended_by_its_id() {
    let lab = Lab::new(&[("describe", described(&node("7", Some("web")))), ended()]);
    lab.bind("7", "box", "other");
    for handle in ["box", "7"] {
        let shown = lab.run(&["terminate", handle, "--yes"]);
        assert_eq!(shown.code, 2, "{}", shown.err);
        assert!(shown.err.contains("--provider other"), "{}", shown.err);
    }
    assert_eq!(lab.ended(), [] as [&str; 0]);

    // One that was enrolled by hand names no provider.
    lab.bind("7", "box", "manual");
    let shown = lab.run(&["terminate", "box", "--yes"]);
    let told = (shown.code, shown.out.as_str());
    assert_eq!(told, (0, "terminated: id=7 name=box\n"), "{}", shown.err);
    assert_eq!(lab.ended(), ["7"]);
}

/// A plugin can show machines that `kleya` did not start, and need not refuse to end one.
#[test]
fn a_machine_that_is_not_managed_is_never_taken() {
    let mut foreign = node("n-1", Some("dev"));
    foreign["managed"] = false.into();
    let by_name = [
        ("describe", refusal("not-found", "none")),
        ("list", nodes(std::slice::from_ref(&foreign))),
        ended(),
    ];
    let lab = Lab::new(&by_name);
    for args in COMMANDS {
        let shown = lab.run(args);
        assert_eq!(shown.code, 9, "{args:?}: {}", shown.err);
        assert!(shown.err.contains("n-1"), "{}", shown.err);
    }
    assert_eq!(lab.ended(), [] as [&str; 0]);

    let lab = Lab::new(&[("describe", described(&foreign)), ended()]);
    assert_eq!(lab.run(&["terminate", "n-1", "--yes"]).code, 9);
    // The question is not asked either, and no Space is unmounted for nothing.
    lab.bind("n-1", "box", "mock");
    let shown = lab.run(&["terminate", "box"]);
    assert_eq!(shown.code, 9, "{}", shown.err);
    assert!(!shown.err.contains("[y/N]"), "{}", shown.err);
    assert_eq!(lab.ended(), [] as [&str; 0]);
}

/// The provider names the Node `n-1`. This host knows another one by that text, or one of another
/// provider.
#[test]
fn a_node_found_by_name_is_not_taken_for_another_one_of_this_host() {
    for (id, name, provider) in [("n-9", "n-1", "mock"), ("n-1", "box", "other")] {
        let lab = Lab::new(&[
            ("describe", refusal("not-found", "none")),
            ("list", nodes(&[node("n-1", Some("dev"))])),
        ]);
        lab.bind(id, name, provider);
        for args in &COMMANDS[1..] {
            let shown = lab.run(args);
            assert_eq!(shown.code, 3, "{args:?}: {}", shown.err);
            assert!(shown.err.contains("local-bindings"), "{}", shown.err);
        }
    }
}

/// No record on this host can have such an ID, so there is none to remove.
#[test]
fn a_node_whose_id_is_no_file_name_is_ended_without_an_error() {
    let lab = Lab::new(&[
        ("describe", refusal("not-found", "none")),
        ("list", nodes(&[node("zone/7", Some("dev"))])),
        ended(),
    ]);
    let shown = lab.run(&["terminate", "dev", "--yes"]);
    let told = (shown.code, shown.out.as_str());
    assert_eq!(
        told,
        (0, "terminated: id=zone/7 name=dev\n"),
        "{}",
        shown.err
    );
    assert_eq!(lab.ended(), ["zone/7"]);
}
