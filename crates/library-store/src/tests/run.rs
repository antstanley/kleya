//! A Library for one process, which stays for as long as somebody uses it.

use super::{user::Machine, *};
use crate::lock::SharedLock;
use std::process::{Child, Command, Stdio};

const PATH: &str = "/bin:/usr/bin";

fn sets(machine: &Machine) -> PathBuf {
    machine.home(".config/kleya/in-use")
}

fn with<T>(machine: &Machine, work: impl FnOnce(&Runs<'_>) -> T) -> T {
    let home = machine.node.root.path().join("home");
    let is_in_space = |path: &Path| machine.spaces.iter().any(|space| path.starts_with(space));
    let around = Surroundings {
        variables: &machine.variables,
        is_in_space: &is_in_space,
        search_path: PATH,
    };
    work(&Runs::open(&home, sets(machine), &around).unwrap())
}

fn begin(machine: &Machine, id: &str, library: &Library, harness: HarnessId) -> Run {
    with(machine, |runs| {
        let planned = runs
            .plan(id, library, (harness, true), None, BTreeSet::new())
            .unwrap();
        runs.create(&planned, PATH).unwrap()
    })
}

fn tidy(machine: &Machine) -> Vec<String> {
    with(machine, |runs| runs.tidy().unwrap());
    let entries = fs::read_dir(sets(machine).join("run"));
    let names = entries.into_iter().flatten().map(|entry| {
        let name = entry.unwrap().file_name();
        name.into_string().unwrap()
    });
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}

/// A program that runs until somebody closes its input, and inherits what this process shares.
fn program() -> Child {
    let mut command = Command::new("/bin/cat");
    command.stdin(Stdio::piped()).stdout(Stdio::null());
    command.spawn().unwrap()
}

#[test]
fn a_run_has_everything_and_goes_with_its_last_process() {
    let machine = Machine::new();
    let before = machine.snapshot();
    let library = with_plugin(false);
    let planned = with(&machine, |runs| {
        let planned = runs.plan(
            "a1",
            &library,
            (HarnessId::ClaudeCode, true),
            None,
            BTreeSet::new(),
        );
        planned.unwrap().rendered
    });
    assert_eq!(machine.snapshot(), before);
    let run = begin(&machine, "a1", &library, HarnessId::ClaudeCode);
    assert_eq!(run.missing_commands, []);
    let state = sets(&machine).join("run/a1");
    let plugin = state.join("plugin");
    assert_eq!(planned.args[1], plugin.to_str().unwrap());
    let servers = fs::read_to_string(plugin.join(".mcp.json")).unwrap();
    let contents = state.join(format!("library/{}/plugins/deploy", library.digest()));
    assert!(servers.contains(contents.to_str().unwrap()), "{servers}");
    for (path, mode) in [
        (contents.join("bin/serve"), 0o700),
        (plugin.join(".mcp.json"), 0o600),
        (state.clone(), 0o700),
        (state.join("library/data/deploy/work"), 0o700),
    ] {
        let found = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(found, mode, "{}", path.display());
    }
    assert_eq!(
        fs::read_to_string(sets(&machine).join(".gitignore")).unwrap(),
        "*\n"
    );

    // Before the harness is there, `kleya` alone keeps it.
    assert_eq!(tidy(&machine), ["a1"]);
    assert!(SharedLock::is_held(&state).unwrap());
    let stranger = program();
    run.share().unwrap();
    let harness = program();
    drop(run);
    assert_eq!(tidy(&machine), ["a1"]);
    for (mut child, left) in [(stranger, vec!["a1"]), (harness, vec![])] {
        assert!(SharedLock::is_held(&state).unwrap());
        drop(child.stdin.take());
        child.wait().unwrap();
        // To ask does not take it.
        for _ in 0..2 {
            assert_eq!(SharedLock::is_held(&state).unwrap(), !left.is_empty());
        }
        assert_eq!(tidy(&machine), left);
    }
    assert_eq!(machine.snapshot(), before);
}

#[test]
fn a_run_and_a_set_leave_each_other_alone() {
    let machine = Machine::with_settings();
    let before = machine.snapshot();
    machine.install(&first());
    let run = begin(&machine, "b2", &second(), HarnessId::Opencode);
    let skills = sets(&machine).join("run/b2/opencode/skills");
    assert!(skills.join("fresh/SKILL.md").exists());
    let program = fs::metadata(skills.join("fresh/bin/run")).unwrap();
    assert_eq!(program.permissions().mode() & 0o777, 0o700);
    // Without a plugin, nothing starts in the stored contents.
    assert!(!sets(&machine).join("run/b2/library").exists());
    let used = machine.try_remove(Options::default()).unwrap();
    assert_eq!(used.report.outcome, LibraryOutcome::Changed);
    assert!(!machine.state().exists() && skills.exists());
    assert_eq!(tidy(&machine), ["b2"]);
    drop(run);
    // A run of a process that was killed is in no way of the next one.
    let next = begin(&machine, "c3", &second(), HarnessId::Opencode);
    assert_eq!(tidy(&machine), ["c3"]);
    machine.install(&first());
    drop(next);
    assert_eq!(tidy(&machine), NOTHING);
    assert!(machine.state().exists());
    machine.try_remove(Options::default()).unwrap();
    assert_eq!(machine.snapshot(), before);
}

const NOTHING: [&str; 0] = [];

#[test]
fn a_run_that_fails_or_only_began_leaves_nothing() {
    let machine = Machine::new();
    let before = machine.snapshot();
    let library = first();
    with(&machine, |runs| {
        let planned = runs
            .plan(
                "d4",
                &library,
                (HarnessId::ClaudeCode, true),
                None,
                BTreeSet::new(),
            )
            .unwrap();
        // Something is in the way of a file.
        let state = sets(&machine).join("run/d4");
        for path in [&sets(&machine), &sets(&machine).join("run"), &state] {
            private_dir(path).unwrap();
        }
        fs::write(state.join("plugin"), "x").unwrap();
        runs.create(&planned, PATH).unwrap_err();
    });
    // Nobody can say who made these directories, so they stay.
    assert!(!sets(&machine).exists());
    fs::remove_dir(machine.home(".config/kleya")).unwrap();
    fs::remove_dir(machine.home(".config")).unwrap();
    assert_eq!(machine.snapshot(), before);

    for begun in ["", "run", "run/e5"] {
        private_dir(&sets(&machine).join(begun)).unwrap();
        assert_eq!(tidy(&machine), NOTHING);
        assert!(!sets(&machine).exists(), "{begun}");
    }
}

#[test]
fn a_run_says_what_its_servers_lack() {
    let machine = Machine::new();
    let servers = json!({
        "absent": { "command": "kleya-no-such-program" },
        "elsewhere": { "command": "kleya-no-such-program", "harnesses": ["codex"] },
        "secret": { "command": "kleya-no-such-program", "env": { "A": { "credential": "x" } } },
        "there": { "command": "sh" },
    });
    let library = library("team", &[], servers);
    let left_out = with(&machine, |runs| {
        let planned = runs.plan(
            "f6",
            &library,
            (HarnessId::ClaudeCode, true),
            None,
            BTreeSet::new(),
        );
        planned.unwrap().left_out()
    });
    assert_eq!(left_out[0].server.as_str(), "secret");
    let run = begin(&machine, "f6", &library, HarnessId::ClaudeCode);
    let missing: Vec<_> = run
        .missing_commands
        .iter()
        .map(node_core::library::LibraryServerName::as_str)
        .collect();
    assert_eq!((left_out.len(), missing), (1, vec!["absent"]));
}

#[test]
fn no_run_is_written_into_a_space() {
    let machine = Machine::new();
    let home = machine.node.root.path().join("home");
    let around = Surroundings {
        variables: &machine.variables,
        is_in_space: &|_| true,
        search_path: PATH,
    };
    let refused = Runs::open(&home, sets(&machine), &around).err().unwrap();
    assert!(matches!(refused, Error::ConfigInvalid { .. }));
}

#[test]
fn what_is_no_directory_with_runs_is_an_error_and_stays() {
    let machine = Machine::new();
    let runs = sets(&machine).join("run");
    fs::create_dir_all(sets(&machine)).unwrap();
    fs::write(&runs, "mine").unwrap();
    with(&machine, |runs| runs.tidy().unwrap_err());
    assert_eq!(fs::read_to_string(runs).unwrap(), "mine");
}
