//! What the machine settings and the Library of a Node have to do with each other, and the locks.

use super::*;
use kleya_core::Error;
use node_core::library::{assemble, HarnessId, LibraryOutcome, LibrarySources};
use serde_json::{json, Value};
use std::{
    fs::{self, Permissions},
    os::unix::fs::{symlink, PermissionsExt as _},
    path::PathBuf,
};
use tempfile::TempDir;

const EMPTY: &str = r#"{"version":1}"#;

/// A Library with one server, whose program is `npx`, for these harnesses.
fn library(harnesses: &[HarnessId]) -> Library {
    let manifest = json!({
        "version": 1,
        "name": "team",
        "harnesses": harnesses,
        "mcp": { "issues": { "command": "npx", "args": ["-y", "a@1.2.3"] } },
    });
    let manifest = serde_json::from_value(manifest).unwrap();
    assemble(&manifest, LibrarySources::default()).unwrap().0
}

fn machine(text: &str) -> RemoteMachine {
    RemoteMachine::parse(text.as_bytes()).unwrap()
}

/// The directories of a Node.
struct Node {
    _root: TempDir,
    home: PathBuf,
    state: PathBuf,
}

impl Node {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let (home, state) = (root.path().join("home"), root.path().join("state"));
        fs::create_dir(&home).unwrap();
        Self {
            _root: root,
            home,
            state,
        }
    }

    fn store(&self) -> LibraryStore<'_> {
        LibraryStore::open(&self.home, &self.state).unwrap()
    }

    fn attach(&self, library: &Library) {
        let options = Options::default();
        let report = self
            .store()
            .attach(library, options, &Managed::default(), "")
            .unwrap();
        assert_eq!(report.outcome, LibraryOutcome::Changed);
    }

    fn check(&self, text: &str) -> Result<()> {
        check_machine(&self.store(), &Managed::from(&machine(text)))
    }

    /// Bring the Node into the state that a stop after the first write leaves behind.
    fn interrupt(&self) {
        let record = fs::read_to_string(self.state.join("library.json")).unwrap();
        let journal = json!({
            "version": 1,
            "next": serde_json::from_str::<Value>(&record).unwrap(),
            "seen": { "files": {}, "entries": {} },
        });
        fs::write(self.journal(), journal.to_string()).unwrap();
        fs::remove_file(self.state.join("library.json")).unwrap();
    }

    fn journal(&self) -> PathBuf {
        self.state.join("pending-library.json")
    }
}

fn assert_refused(refused: Result<()>, item: &str) {
    let error = refused.unwrap_err();
    assert!(matches!(error, Error::ConfigInvalid { .. }));
    assert!(error.to_string().contains(item), "{error}");
}

#[test]
fn settings_that_are_in_the_way_of_the_attached_library_are_refused() {
    for (settings, item) in [
        (r#""env":{"HOME":"/x"}"#, "HOME"),
        (r#""env":{"CODEX_HOME":"/x"}"#, "CODEX_HOME"),
        (r#""env":{"CLAUDE_CONFIG_DIR":"/x"}"#, "CLAUDE_CONFIG_DIR"),
        (r#""env":{"XDG_CONFIG_HOME":"/x"}"#, "XDG_CONFIG_HOME"),
        (
            r#""files":{".config/opencode/opencode.json":"{}"}"#,
            ".config/opencode/opencode.json",
        ),
        (
            r#""files":{".config/opencode/opencode.jsonc":"{}"}"#,
            ".config/opencode/opencode.jsonc",
        ),
        (r#""files":{".config/opencode":"x"}"#, ".config/opencode"),
        // The same file on a Mac.
        (
            r#""files":{".config/OpenCode/opencode.JSON":"x"}"#,
            ".config/OpenCode/opencode.JSON",
        ),
    ] {
        let text = format!(r#"{{"version":1,{settings}}}"#);
        let node = Node::new();
        node.check(&text).unwrap();
        node.attach(&library(&[
            HarnessId::ClaudeCode,
            HarnessId::Codex,
            HarnessId::Opencode,
        ]));
        assert_refused(node.check(&text), item);
        node.interrupt();
        assert_refused(node.check(&text), item);
        node.store().recover().unwrap();
        node.store().detach(Options::default()).unwrap();
        node.check(&text).unwrap();
    }
    // A harness that the Library leaves out does not matter, and neither does another file.
    let node = Node::new();
    node.attach(&library(&[HarnessId::Opencode]));
    let other = r#"{"version":1,"env":{"GROK_HOME":"/x"},"files":{".config/opencode/theme":"x"}}"#;
    node.check(other).unwrap();
}

#[test]
fn settings_are_refused_although_the_stored_contents_are_gone() {
    let node = Node::new();
    let library = library(&[HarnessId::Opencode]);
    node.attach(&library);
    fs::remove_dir_all(node.state.join(format!("library/{}", library.digest()))).unwrap();
    for name in ["HOME", "CODEX_HOME"] {
        let text = json!({ "version": 1, "env": { name: "/x" } }).to_string();
        assert_refused(node.check(&text), name);
    }
    node.check(EMPTY).unwrap();
}

#[test]
fn each_variable_is_refused_only_for_its_harness() {
    let mut count = 0;
    for harness in HarnessId::ALL {
        for name in harness.directory_variables() {
            count += 1;
            let text = json!({ "version": 1, "env": { *name: "x" } }).to_string();
            let others = HarnessId::ALL.into_iter().filter(|other| *other != harness);
            let node = Node::new();
            node.attach(&library(&others.collect::<Vec<_>>()));
            node.check(&text).unwrap();
            node.attach(&library(&[harness]));
            assert_refused(node.check(&text), name);
        }
    }
    assert!(count >= 9, "{count}");
}

#[test]
fn a_command_of_mise_is_missing_until_its_shim_has_a_target() {
    let node = Node::new();
    node.attach(&library(&[HarnessId::Codex]));
    let is_missing = |machine: &RemoteMachine| {
        let run_dir = Path::new("/run/kleya");
        let settings = Settings::resolve(&node.home, run_dir, machine, None).unwrap();
        // The system that runs the test can have an `npx` of its own.
        let directories = settings.search_path().split(':');
        let own: Vec<_> = directories
            .filter(|directory| Path::new(directory).starts_with(&node.home))
            .collect();
        let status = node.store().status(&own.join(":")).unwrap();
        !status.missing_commands.is_empty()
    };
    let mut machine = machine(EMPTY);
    assert!(is_missing(&machine));
    let (shims, program) = (
        node.home.join(".local/share/mise/shims"),
        node.home.join("mise"),
    );
    fs::create_dir_all(&shims).unwrap();
    symlink(&program, shims.join("npx")).unwrap();
    assert!(is_missing(&machine), "the target of the shim is gone");
    fs::write(&program, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();
    assert!(!is_missing(&machine));
    // A `PATH` of the user replaces all of it.
    let path = node.home.join("bin").to_str().unwrap().to_owned();
    machine.env.insert("PATH".into(), path);
    assert!(is_missing(&machine));
}

#[test]
fn an_interrupted_change_waits_until_the_home_directory_is_free() {
    let node = Node::new();
    node.attach(&library(&[HarnessId::Codex]));
    node.interrupt();
    let recover = |access: &HomeAccess| recover(&node.home, &node.state, access);
    let other = HomeLock::attempt(&node.home).unwrap();
    assert!(matches!(other, Locking::Held(_)));
    recover(&HomeAccess::Unlocked);
    assert!(node.journal().exists());
    drop(other);
    recover(&HomeAccess::Unlocked);
    assert!(!node.journal().exists());
    // It has given the lock back, and a request that already has it does not wait for itself.
    node.interrupt();
    let access = lock_home(&node.home).unwrap();
    let again = HomeLock::attempt(&node.home).unwrap();
    assert!(matches!(again, Locking::Taken));
    recover(&access);
    assert!(!node.journal().exists());
}

#[test]
fn credentials_that_waited_too_long_are_refused() {
    let tick = Duration::from_nanos(1);
    for (waited, is_taken) in [
        (CONTROL_WAIT.saturating_sub(tick), true),
        (CONTROL_WAIT, true),
        (CONTROL_WAIT + tick, false),
    ] {
        assert_eq!(refuse_late(waited).is_ok(), is_taken, "{waited:?}");
    }
}
