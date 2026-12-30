//! `kleya library attach`, `detach` and `status` over a real `kleyad` and `kleya-noded`.

// It stores a secret. On macOS that would go to the Keychain of whoever runs the tests.
#[cfg(not(target_os = "macos"))]
pub mod credentials;

use super::{kleya_bin, save_paired_binding, UPDATED_NODE};
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use serde_json::Value;
use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt as _,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

type Kleya<'a> = &'a dyn Fn(&[&str]) -> Command;

const CONFIG: &str = "# mine\nmodel = \"x\"\n";

/// Exit code, stdout and stderr.
fn run(kleya: Kleya<'_>, args: &[&str]) -> (i32, String, String) {
    let output = kleya(&[&["library"], args].concat()).output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// Write the Library `team` below the home directory of the controller.
fn write(home: &Path, command: &str, body: &str) {
    let root = home.join(".config/kleya/libraries/team");
    fs::create_dir_all(root.join("s")).unwrap();
    let manifest = format!(
        "version = 1\nname = \"team\"\nharnesses = [\"codex\"]\n[skills.s]\npath = \"s\"\n\
         [mcp.local]\ncommand = \"{command}\"\n"
    );
    let skill = format!("---\nname: review\ndescription: d\n---\n{body}\n");
    fs::write(root.join("library.toml"), manifest).unwrap();
    fs::write(root.join("s/SKILL.md"), skill).unwrap();
    for (path, mode) in [
        ("", 0o700),
        ("s", 0o700),
        ("library.toml", 0o600),
        ("s/SKILL.md", 0o600),
    ] {
        fs::set_permissions(root.join(path), Permissions::from_mode(mode)).unwrap();
    }
}

fn columns(row: &str) -> Vec<&str> {
    row.split('\t').collect()
}

/// Run every check. `kleya` makes a command for a controller with the home directory `home`,
/// which is paired with the Node `studio`, whose home directory is `node`.
pub fn check(kleya: Kleya<'_>, home: &Path, node: &Path) {
    assert!(Path::new(kleya_bin()).exists());
    fs::create_dir_all(node.join(".codex")).unwrap();
    fs::write(node.join(".codex/config.toml"), CONFIG).unwrap();
    write(home, "sh", "one");
    attach_and_detach(kleya, node);
    a_node_that_is_also_the_own_machine(kleya, home, node);
    changes_on_the_node(kleya, home, node);
    errors_change_nothing(kleya, node);
    a_file_that_kiro_can_ignore(kleya, home, node);
    a_node_that_does_not_answer(kleya, home);
    let (code, _, err) = run(kleya, &["detach", "--node", "studio", "--force"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        fs::read_to_string(node.join(".codex/config.toml")).unwrap(),
        CONFIG
    );
}

fn attach_and_detach(kleya: Kleya<'_>, node: &Path) {
    let config = || fs::read_to_string(node.join(".codex/config.toml")).unwrap();
    let (code, out, err) = run(kleya, &["status"]);
    assert_eq!(
        (code, out.as_str()),
        (0, "this machine\tnone\nstudio\tnone\n"),
        "{err}"
    );
    let (code, out, _) = run(kleya, &["status", "--node", "studio"]);
    assert_eq!((code, out.as_str()), (1, "studio\tnone\n"));

    let (code, out, err) = run(kleya, &["attach", "team", "--node", "studio", "--dry-run"]);
    let items = "studio\tcreate\t.agents/skills/review\n\
                 studio\tcreate\t.codex/config.toml#mcp_servers.local\n";
    assert_eq!(
        (code, out),
        (0, format!("studio\tplanned\n{items}")),
        "{err}"
    );
    assert_eq!(config(), CONFIG);

    // A Node that is named twice is changed once.
    let (code, out, err) = run(
        kleya,
        &["attach", "team", "--node", "studio", "--node", "studio"],
    );
    let (first, rest) = out.split_once('\n').unwrap();
    assert_eq!(
        (code, columns(first)[..3].to_vec()),
        (0, vec!["studio", "changed", "team"])
    );
    assert_eq!((rest, err.as_str()), (items, ""));
    let digest = columns(first)[3].to_owned();
    assert!(config().contains("[mcp_servers.local]"));

    let (code, out, _) = run(kleya, &["attach", "team", "--node", "studio"]);
    assert_eq!(
        (code, out),
        (0, format!("studio\tunchanged\tteam\t{digest}\n"))
    );
    let (code, out, _) = run(kleya, &["status", "team"]);
    let current = format!("studio\tcurrent\tteam\t{digest}\n");
    assert_eq!((code, out), (0, format!("this machine\tnone\n{current}")));
    assert_eq!(run(kleya, &["status", "--here"]).1, "this machine\tnone\n");

    let (code, out, _) = run(kleya, &["detach", "--node", "studio", "--json"]);
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((code, &json["version"]), (0, &Value::from("1")));
    assert_eq!(json["items"][0]["state"], "none");
    assert_eq!(json["items"][0]["report"]["outcome"], "changed");
    assert_eq!(config(), CONFIG);
}

/// An operator uses a Library in the home directory that the Node serves.
fn a_node_that_is_also_the_own_machine(kleya: Kleya<'_>, home: &Path, node: &Path) {
    let config = || fs::read_to_string(node.join(".codex/config.toml")).unwrap();
    let library = home.join(".config/kleya/libraries/team");
    let here = |args: &[&str]| {
        let args = [&["library"], args].concat();
        let output = kleya(&args).env("HOME", node).output().unwrap();
        let said = String::from_utf8(output.stderr).unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            said,
        )
    };
    let team = library.to_str().unwrap();
    let (code, _, err) = run(kleya, &["attach", "team", "--node", "studio"]);
    assert_eq!(code, 0, "{err}");
    let attached = config();
    // The same names are taken, whichever came first.
    let (code, out, err) = here(&["use", team, "--force"]);
    assert_eq!(code, 2, "{err}");
    let taken = "\tconflict\t.agents/skills/review\t";
    assert!(out.contains(taken), "{out}");
    assert!(err.contains("--harness"), "{err}");
    assert_eq!(here(&["use", "--none", "--force"]).0, 0);
    assert_eq!(config(), attached);
    let (code, _, err) = run(kleya, &["detach", "--node", "studio"]);
    assert_eq!(code, 0, "{err}");

    let (code, _, err) = here(&["use", team]);
    assert_eq!(code, 0, "{err}");
    let used = config();
    let (code, out, err) = run(kleya, &["attach", "team", "--node", "studio", "--force"]);
    assert_eq!(code, 2, "{err}");
    assert!(out.contains(taken), "{out}");
    let (code, _, err) = run(kleya, &["detach", "--node", "studio", "--force"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(config(), used);
    let (code, _, err) = here(&["use", "--none"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(config(), CONFIG);
}

/// The Node says it, and `kleya` names the Node.
fn a_file_that_kiro_can_ignore(kleya: Kleya<'_>, home: &Path, node: &Path) {
    let manifest = home.join(".config/kleya/libraries/team/library.toml");
    let of_codex = fs::read_to_string(&manifest).unwrap();
    let of_kiro = of_codex.replace("\"codex\"", "\"kiro\"");
    fs::write(&manifest, of_kiro).unwrap();
    let file = node.join(".kiro/settings/mcp.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "// mine\n{}\n").unwrap();
    let named = "warning: ~/.kiro/settings/mcp.json on node 'studio' has a comment";
    for (args, is_named) in [
        (&["attach", "team", "--node", "studio", "--force"][..], true),
        (&["status", "team", "--node", "studio"], true),
        (&["detach", "--node", "studio"], false),
    ] {
        let (_, out, err) = run(kleya, args);
        assert_eq!(
            err.matches(named).count(),
            usize::from(is_named),
            "{args:?}: {out}{err}"
        );
    }
    fs::write(&manifest, of_codex).unwrap();
    let (_, out, err) = run(kleya, &["attach", "team", "--node", "studio"]);
    assert!(out.starts_with("studio\tchanged\t"), "{out}{err}");
}

fn changes_on_the_node(kleya: Kleya<'_>, home: &Path, node: &Path) {
    let skill = node.join(".agents/skills/review/SKILL.md");
    write(home, "no-such-program", "two");
    let (code, out, _) = run(kleya, &["attach", "team", "--node", "studio"]);
    assert_eq!(code, 1);
    assert!(out.ends_with("studio\tmissing-command\tlocal\n"), "{out}");
    // Another Library is on the Node than here, which is invalid or gone a little later.
    write(home, "sh", "three");
    let node_row = || {
        let (_, out, _) = run(kleya, &["status"]);
        out.lines().nth(1).unwrap().to_owned()
    };
    assert!(node_row().starts_with("studio\toutdated\tteam\t"));
    let here = home.join(".config/kleya/libraries/team");
    fs::rename(&here, home.join("team")).unwrap();
    assert!(node_row().starts_with("studio\tunknown\tteam\t"));
    let by_path = home.join("team");
    let (_, out, _) = run(kleya, &["status", by_path.to_str().unwrap()]);
    assert!(out.contains("\nstudio\toutdated\t"), "{out}");
    fs::rename(home.join("team"), &here).unwrap();

    fs::write(&skill, "mine").unwrap();
    let (code, out, _) = run(kleya, &["status", "--json"]);
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (code, &json["items"][1]["state"]),
        (1, &Value::from("drifted"))
    );
    assert_eq!(json["items"][0]["place"], "machine");
    assert_eq!(json["items"][1]["place"], "node");
    assert_eq!(json["items"][1]["report"]["items"][0]["state"], "modified");
    for args in [
        &["attach", "team", "--node", "studio"][..],
        &["detach", "--node", "studio"],
    ] {
        let (code, out, err) = run(kleya, args);
        assert_eq!(code, 2, "{err}");
        assert!(out.starts_with("studio\trefused\tteam\t"), "{out}");
        assert!(
            out.contains("studio\tmodified\t.agents/skills/review\n"),
            "{out}"
        );
        assert!(
            err.contains("nothing was changed") && err.contains("--force"),
            "{err}"
        );
    }
    assert_eq!(fs::read_to_string(&skill).unwrap(), "mine");
    let (code, _, err) = run(kleya, &["attach", "team", "--node", "studio", "--force"]);
    assert_eq!(code, 0, "{err}");
    assert!(fs::read_to_string(&skill).unwrap().contains("three"));
}

fn errors_change_nothing(kleya: Kleya<'_>, node: &Path) {
    let config = node.join(".codex/config.toml");
    let before = fs::read(&config).unwrap();
    // A wrong handle or Library is found before a Node is changed.
    let (code, out, _) = run(kleya, &["detach", "--node", "studio", "--node", "absent"]);
    assert!(code != 0 && out.is_empty(), "{code} {out}");
    for args in [
        &["attach", "absent", "--node", "studio"][..],
        &["attach", "team"],
        &["detach"],
        &["status", "absent"],
    ] {
        let (code, out, err) = run(kleya, args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}: {err}");
    }
    assert_eq!(fs::read(&config).unwrap(), before);

    // Settings that would move the Library are refused, and named.
    let machine = node.join("moved.json");
    fs::write(&machine, r#"{"version":1,"env":{"CODEX_HOME":"/x"}}"#).unwrap();
    let configure = ["node", "configure", "studio", machine.to_str().unwrap()];
    let refused = kleya(&configure).output().unwrap();
    let said = String::from_utf8(refused.stderr).unwrap();
    assert_eq!(refused.status.code(), Some(2), "{said}");
    assert!(
        said.contains("CODEX_HOME") && said.contains("detach it first"),
        "{said}"
    );

    // A conflict says why.
    let whole = String::from_utf8(before.clone()).unwrap();
    fs::write(&config, whole + "[broken\n").unwrap();
    let (code, out, err) = run(kleya, &["detach", "--node", "studio", "--force"]);
    assert_eq!(code, 2, "{err}");
    let row = "studio\tconflict\t.codex/config.toml\tcannot be parsed or has duplicate keys\n";
    assert!(out.contains(row), "{out}");
    fs::write(&config, before).unwrap();
}

/// Another Node is paired, and nothing listens at its endpoint.
fn a_node_that_does_not_answer(kleya: Kleya<'_>, home: &Path) {
    let bindings = home.join(".config/kleya/bindings");
    save_paired_binding(&bindings);
    let (code, out, err) = run(kleya, &["status"]);
    assert_eq!(code, 74, "{err}");
    let rows: Vec<_> = out.lines().map(|row| columns(row)[..2].to_vec()).collect();
    assert_eq!(rows.len(), 3, "{out}");
    assert_eq!(rows[0], ["this machine", "none"]);
    assert!(rows.contains(&vec!["studio", "current"]), "{out}");
    assert!(rows.contains(&vec![UPDATED_NODE, "unreachable"]), "{out}");

    // An interrupt ends the wait, and the Node after it is not changed.
    let args = [
        "library",
        "detach",
        "--node",
        UPDATED_NODE,
        "--node",
        "studio",
    ];
    let mut command = kleya(&args);
    let command = command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().unwrap();
    std::thread::sleep(Duration::from_millis(700));
    let id = Pid::from_raw(i32::try_from(child.id()).unwrap());
    kill(id, Signal::SIGINT).unwrap();
    let output = child.wait_with_output().unwrap();
    let said = crate::own_config::without_config(&String::from_utf8(output.stderr).unwrap());
    assert_eq!(output.status.code(), Some(130), "{said}");
    assert!(said.contains("kleya library status --node"), "{said}");
    assert_eq!(output.stdout, b"");
    assert_eq!(run(kleya, &["status", "--node", "studio"]).0, 0);

    // What is known of the Nodes before it is still said, also as JSON.
    let first = ["library", "detach", "--dry-run", "--json"];
    let nodes = ["--node", "studio", "--node", UPDATED_NODE];
    let mut command = kleya(&[&first[..], &nodes].concat());
    let command = command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let id = Pid::from_raw(i32::try_from(child.id()).unwrap());
    kill(id, Signal::SIGINT).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["items"].as_array().unwrap().len(), 1, "{json}");
    assert_eq!(json["items"][0]["report"]["outcome"], "planned");

    // A Node that fails does not keep the next one from being changed. This one is not enrolled.
    let store = kleya_cli::bindings::BindingStore::open_at(bindings.clone()).unwrap();
    let mut binding = store.resolve(UPDATED_NODE).unwrap().unwrap();
    binding.state = kleya_ipc::HostBindingState::Pending;
    binding.node_endpoint = None;
    (binding.node_pqc, binding.pairing_key) = (None, None);
    store.save(&binding, None).unwrap();
    let detach = ["detach", "--node", UPDATED_NODE, "--node", "studio"];
    let (code, out, err) = run(kleya, &detach);
    assert_eq!(code, 2, "{err}");
    let rows: Vec<_> = out.lines().map(|row| columns(row)[..2].to_vec()).collect();
    assert!(rows.len() > 1, "{out}{err}");
    assert_eq!(rows[..2], [[UPDATED_NODE, "failed"], ["studio", "changed"]]);
    fs::remove_file(bindings.join(format!("{UPDATED_NODE}.json"))).unwrap();
}
