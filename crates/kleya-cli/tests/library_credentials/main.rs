//! Secrets for the MCP servers on this machine: the question of `kleya library use`, what
//! `start-server` gives to whom, and `kleya library run`. The value must be nowhere else.
//!
//! Not on macOS, for the reason that `creds.rs` has: these tests store secrets, and there they
//! would do so in the Keychain of whoever runs them.

#![cfg(not(target_os = "macos"))]
#![allow(clippy::unwrap_used, clippy::panic)]

mod asked;
mod on_start;
#[path = "../on_terminal/mod.rs"]
#[allow(dead_code)] // It has more than these tests need.
mod on_terminal;
#[path = "../own_config/mod.rs"]
mod own_config;
mod run;

use on_terminal::OnTerminal;
use std::{
    fs::{self, Permissions},
    io::Write as _,
    os::unix::fs::{symlink, PermissionsExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::TempDir;

/// No scanner takes it for a real token, and nothing else here contains it.
const MARKER: &str = "marker-value-0815";
/// What starts, with a secret, the program `docs-mcp`.
const DOCS: &str = "[mcp.docs]\ncommand = \"docs-mcp\"\nargs = [\"--one\"]\n\
                    env = { DOCS_KEY = { credential = \"docs\" }, MODE = \"fast\" }\n";
/// A server that says what it got. Its arguments are those that every user of the machine sees.
const TELL: &str = r#"echo "key:$DOCS_KEY:$TRACKER_KEY"
echo "mode:$MODE"
echo "in:$(pwd -P):$PWD"
echo "args:$(tr '\0' ' ' < /proc/$$/cmdline)"
echo "path:$PATH"
env | grep -E '^(KLEYA_MCP_|npm_|INIT_CWD|NODE_|EDITOR)' | sed 's/=.*//; s/^/has:/' | sort
"#;

/// Exit code, stdout and stderr.
type Answer = (i32, String, String);

/// A home directory, a project, a directory with programs, and a Library.
struct Machine {
    root: TempDir,
}

impl Machine {
    fn new(servers: &str) -> Self {
        let machine = Self {
            root: tempfile::tempdir().unwrap(),
        };
        for directory in ["home", "project", "bin", "run", "team"] {
            fs::create_dir(machine.path(directory)).unwrap();
            set_mode(&machine.path(directory), 0o700);
        }
        symlink(env!("CARGO_BIN_EXE_kleya"), machine.path("bin/kleya")).unwrap();
        machine.program("bin/docs-mcp", TELL);
        machine.put("config.toml", "");
        machine.write(servers);
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn put(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        set_mode(&path, 0o600);
    }

    fn program(&self, name: &str, script: &str) {
        self.put(name, &format!("#!/bin/sh\n{script}"));
        set_mode(&self.path(name), 0o700);
    }

    /// Write the Library `team`.
    fn write(&self, servers: &str) {
        let manifest = format!("version = 1\nname = \"team\"\n{servers}");
        self.put("team/library.toml", &manifest);
    }

    fn state(&self) -> PathBuf {
        self.path("home/.config/kleya/in-use")
    }

    /// `program` with nothing of the environment of these tests.
    fn bare(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
            .env("HOME", self.path("home"))
            .env("KLEYA_RUNTIME_DIR", self.path("run"))
            .env("KLEYA_CONFIG", self.path("config.toml"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .current_dir(self.path("project"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn kleya(&self, args: &[&str]) -> Command {
        let mut command = self.bare(&self.path("bin/kleya"));
        command.args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Answer {
        answer(&mut self.kleya(args))
    }

    /// `kleya library use` with this Library and `more`.
    fn using(&self, more: &[&str]) -> Command {
        let library = self.path("team");
        let mut command = self.kleya(&["library", "use", library.to_str().unwrap()]);
        command.args(more);
        command
    }

    /// The same at a terminal, where a person enters `line` after the question.
    async fn answered(&self, more: &[&str], line: &str) -> Answer {
        let mut terminal = OnTerminal::start(self.using(more), "");
        terminal.wait_for(QUESTION).await;
        terminal.enter(line);
        terminal.end().await
    }

    fn store(&self, name: &str) {
        self.store_value(name, MARKER);
    }

    fn store_value(&self, name: &str, value: &str) {
        let variable = format!("{}_TOKEN", name.to_uppercase().replace('-', "_"));
        let mut command = self.kleya(&["creds", "store", name, "--variable", &variable]);
        let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(value.as_bytes()).unwrap();
        drop(input);
        let done = child.wait_with_output().unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    /// The entry of the server `name` for Claude Code, or none.
    fn entry(&self, name: &str) -> Option<Vec<String>> {
        let file = "home/.claude/skills/kleya-library/.mcp.json";
        entry_in(&fs::read_to_string(self.path(file)).ok()?, name)
    }

    /// Start a server as a harness does.
    fn started(&self, entry: &[String], change: impl FnOnce(&mut Command)) -> Answer {
        let mut command = self.bare(Path::new(&entry[0]));
        command.args(&entry[1..]);
        change(&mut command);
        answer(&mut command)
    }

    /// The value is in the files of the secrets `names`, and nowhere else.
    #[track_caller]
    fn only_in(&self, names: &[&str]) {
        let directory = self.path("home/.config/kleya/creds/secrets");
        let wanted = names
            .iter()
            .map(|name| directory.join(format!("{name}.json")));
        assert_eq!(
            files_with_marker(&self.path("")),
            wanted.collect::<Vec<_>>()
        );
    }
}

/// The end of the question about secrets.
const QUESTION: &str = "? [y/N] ";

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

/// Command and arguments of the server `name` in a file for Claude Code.
fn entry_in(text: &str, name: &str) -> Option<Vec<String>> {
    let json: serde_json::Value = serde_json::from_str(text).unwrap();
    let server = json["mcpServers"].get(name)?;
    let args = server["args"].as_array()?.iter();
    let words = [&server["command"]].into_iter().chain(args);
    Some(
        words
            .map(|word| word.as_str().unwrap().to_owned())
            .collect(),
    )
}

fn answer(command: &mut Command) -> Answer {
    let output = command.output().unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// Files below `directory` that have the value.
fn files_with_marker(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let (path, kind) = (entry.path(), entry.file_type().unwrap());
        if kind.is_dir() {
            found.extend(files_with_marker(&path));
        } else if kind.is_file() {
            let bytes = fs::read(&path).unwrap();
            if String::from_utf8_lossy(&bytes).contains(MARKER) {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}
