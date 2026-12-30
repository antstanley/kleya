//! `kleya library run` as a process, with shell scripts in the place of the harnesses.
#![allow(clippy::unwrap_used, clippy::panic)]

use library_store::{HomeLock, Locking};
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use std::{
    fs::{self, Permissions},
    os::unix::{fs::PermissionsExt as _, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;

const SERVERS: &str = "[mcp.local]\ncommand = \"sh\"\nargs = [\"-c\", \"a 'b'\"]\n\
                       [mcp.absent]\ncommand = \"kleya-test-absent\"\n\
                       [mcp.closed]\nurl = \"https://example.com/mcp\"\n\
                       bearer = { credential = \"tracker\" }\n\
                       harnesses = [\"claude-code\", \"codex\", \"opencode\"]\n";
/// Says what it got, and what the files for it have.
const TELL: &str = r#"for arg in "$@"; do echo "arg:$arg"; done
echo "config:$OPENCODE_CONFIG_DIR"
for file in $(find "$HOME/.config/kleya/in-use/run" -type f | sort); do
  echo "file:$file"; cat "$file"
done
"#;
/// Says that it runs, and waits for a file to appear, or for the end of a test that was killed.
const WAIT: &str = "echo $$ > \"$HOME/pid\"\n\
                    while [ -d \"$HOME\" ] && [ ! -e \"$HOME/end\" ]; do sleep 0.05; done\n";
const LIMIT: Duration = Duration::from_secs(15);

/// Exit code, stdout and stderr.
type Answer = (i32, String, String);

/// A home directory, a project, a directory with harnesses, and a Library.
struct Machine {
    root: TempDir,
}

impl Machine {
    fn new(script: &str) -> Self {
        let machine = Self {
            root: tempfile::tempdir().unwrap(),
        };
        for directory in ["home", "project", "bin", "team/s"] {
            fs::create_dir_all(machine.path(directory)).unwrap();
        }
        for name in ["claude", "codex"] {
            machine.program(name, script);
        }
        machine.opencode("echo 1.19.6", script);
        let skill = "---\nname: one\ndescription: d\n---\nbody of one\n";
        let manifest = format!("version = 1\nname = \"team\"\n[skills.s]\npath = \"s\"\n{SERVERS}");
        machine.put("team/library.toml", &manifest);
        machine.put("team/s/SKILL.md", skill);
        for (path, mode) in [
            ("team", 0o700),
            ("team/s", 0o700),
            ("team/library.toml", 0o600),
            ("team/s/SKILL.md", 0o600),
        ] {
            fs::set_permissions(machine.path(path), Permissions::from_mode(mode)).unwrap();
        }
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn put(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn program(&self, name: &str, script: &str) {
        let path = format!("bin/{name}");
        self.put(&path, &format!("#!/bin/sh\n{script}"));
        fs::set_permissions(self.path(&path), Permissions::from_mode(0o700)).unwrap();
    }

    fn opencode(&self, version: &str, script: &str) {
        let script = format!("if [ \"$1\" = --version ]; then {version}; exit; fi\n{script}");
        self.program("opencode", &script);
    }

    fn kleya(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
        command
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
            .env("HOME", self.path("home"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .current_dir(self.path("project"))
            .arg("library")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// `kleya library run` with the Library and `args`, in a process group of its own.
    fn command(&self, args: &[&str]) -> Command {
        let library = self.path("team");
        let mut command = self.kleya(&["run", library.to_str().unwrap()]);
        command.args(args).process_group(0);
        command
    }

    fn run(&self, args: &[&str]) -> Answer {
        answer(self.command(args).output().unwrap())
    }

    /// Start a harness that waits, and return it with the process of the script.
    fn begin(&self) -> (Child, Pid) {
        let mut child = self.command(&["--", "claude"]).spawn().unwrap();
        let mut pid = None;
        wait_until(|| {
            assert_eq!(child.try_wait().unwrap(), None);
            let text = fs::read_to_string(self.path("home/pid")).unwrap_or_default();
            pid = text.strip_suffix('\n').and_then(|text| text.parse().ok());
            pid.is_some()
        });
        (child, Pid::from_raw(pid.unwrap()))
    }

    /// The directories of runs that are there.
    fn runs(&self) -> usize {
        let runs = fs::read_dir(self.path("home/.config/kleya/in-use/run"));
        runs.map_or(0, Iterator::count)
    }

    fn refused(&self, args: &[&str], why: &str) {
        let (code, out, err) = self.run(args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}: {err}");
        assert!(err.contains(why), "{args:?}: {err}");
        assert!(!self.path("home/.config").exists(), "{args:?}");
    }
}

fn answer(output: std::process::Output) -> Answer {
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn wait_until(mut is_done: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !is_done() {
        assert!(begun.elapsed() < LIMIT, "it takes too long");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn is_empty(directory: &Path) -> bool {
    fs::read_dir(directory).unwrap().next().is_none()
}

#[test]
fn each_harness_gets_the_library_in_its_own_way_and_nothing_stays() {
    let machine = Machine::new(TELL);
    let given = ["--print", "a b", "", "--", "*"];
    let own = "arg:--print\narg:a b\narg:\narg:--\narg:*\n";
    for (harness, option, wanted) in [
        ("claude", "--with", "arg:--plugin-dir\n"),
        ("opencode", "--with", "/opencode\nfile:"),
        ("codex", "--without-skills", "arg:mcp_servers.local="),
    ] {
        let mut args = vec![option, "--", harness];
        args.retain(|arg| *arg != "--with");
        args.extend(given);
        let (code, out, err) = machine.run(&args);
        assert_eq!(code, 0, "{err}");
        assert!(out.contains(wanted), "{harness}: {out}");
        // Those of the operator are last, and as they were.
        assert!(out.contains(&format!("{own}config:")), "{harness}: {out}");
        assert_eq!(out.contains("body of one"), harness != "codex", "{out}");
        assert!(out.contains("a 'b'"), "{out}");
        assert!(!out.contains("example.com"), "{out}");
        assert!(
            err.contains("'closed'") && err.contains("'absent'"),
            "{err}"
        );
        assert_eq!(machine.runs(), 0);
        assert!(is_empty(&machine.path("project")));
        // Neither `kleyad` nor a file of the harness.
        assert!(!machine.path("home/.config/kleya/in-use").exists());
        assert!(!machine.path("home/.claude").exists());
    }
}

#[test]
fn the_status_is_that_of_the_harness() {
    for (script, code) in [("exit 0", 0), ("exit 7", 7), ("kill -KILL $$", 137)] {
        let machine = Machine::new(script);
        let (ended, out, _) = machine.run(&["--", "claude"]);
        assert_eq!((ended, out.as_str(), machine.runs()), (code, "", 0));
        // A path works too, also a relative one.
        let ended = machine.run(&["--", "../bin/claude"]).0;
        assert_eq!(ended, code);
    }
}

#[test]
fn a_signal_for_kleya_reaches_the_harness_once() {
    for (kind, name) in [
        (Signal::SIGTERM, "TERM"),
        (Signal::SIGHUP, "HUP"),
        (Signal::SIGINT, "INT"),
        (Signal::SIGQUIT, "QUIT"),
        (Signal::SIGUSR1, "USR1"),
        (Signal::SIGUSR2, "USR2"),
    ] {
        let trap = format!("trap 'echo got; touch \"$HOME/end\"' {name}\n{WAIT}exit 5\n");
        let machine = Machine::new(&trap);
        let (child, _) = machine.begin();
        kill(Pid::from_raw(i32::try_from(child.id()).unwrap()), kind).unwrap();
        let (code, out, err) = answer(child.wait_with_output().unwrap());
        assert_eq!((code, out.as_str()), (5, "got\n"), "{name}: {err}");
        assert_eq!(machine.runs(), 0, "{name}");
    }
}

#[test]
fn a_harness_whose_kleya_was_killed_keeps_its_files_until_it_ends() {
    let machine = Machine::new(WAIT);
    let (mut child, script) = machine.begin();
    child.kill().unwrap();
    child.wait().unwrap();
    let library = machine.path("team");
    let install = ["use", library.to_str().unwrap()];
    // Others go on beside it, and leave it alone.
    let (code, _, err) = answer(machine.kleya(&install).output().unwrap());
    assert_eq!(code, 1, "{err}");
    assert_eq!(machine.runs(), 1);
    machine.put("home/end", "");
    wait_until(|| kill(script, None).is_err());
    // A question does not remove it, and neither does a plan.
    for args in [&["status"][..], &["use", "--none", "--dry-run"]] {
        answer(machine.kleya(args).output().unwrap());
        assert_eq!(machine.runs(), 1, "{args:?}");
    }
    let none = machine.kleya(&["use", "--none"]).output().unwrap();
    assert_eq!(answer(none).0, 0);
    assert_eq!(machine.runs(), 0);
    assert!(!machine.path("home/.config/kleya/in-use").exists());
}

#[test]
fn a_program_that_outlives_the_harness_keeps_the_files() {
    let machine = Machine::new(&format!("({WAIT}) > /dev/null 2>&1 &\nexit 3\n"));
    assert_eq!(machine.run(&["--", "claude"]).0, 3);
    assert_eq!(machine.runs(), 1);
    machine.put("home/end", "");
    wait_until(|| {
        let none = machine.kleya(&["use", "--none"]).output().unwrap();
        assert_eq!(answer(none).0, 0);
        machine.runs() == 0
    });
}

#[test]
fn what_cannot_get_a_library_for_one_process_is_refused() {
    let machine = Machine::new("echo started");
    for name in ["grok", "omp", "agy", "kiro-cli"] {
        machine.program(name, "echo started");
        machine.refused(&["--", name], "cannot get a Library for one process");
    }
    machine.refused(&["--", "sh"], "'sh' is no harness");
    machine.refused(&["--", "./claude"], "is no program there");
    machine.refused(&["--", "codex"], "--without-skills");
    fs::remove_file(machine.path("bin/codex")).unwrap();
    machine.refused(
        &["--without-skills", "--", "codex"],
        "is no program in PATH",
    );
    for args in [&["claude"][..], &["--"], &[]] {
        assert_eq!(machine.run(args).0, 2, "{args:?}");
    }
    machine.put("team/library.toml", "version = 1\nname = \"team\"\n");
    machine.refused(&["--", "claude"], "");
}

#[test]
fn only_the_first_version_of_opencode_is_started() {
    let machine = Machine::new("");
    for (version, why) in [
        ("echo opencode v2.6.7", "this is version 2 of opencode"),
        ("echo 0.0.0-beta", "this is version 0 of opencode"),
        ("echo unknown", "does not say which version"),
        ("exit 1", "does not say which version"),
        ("yes", "does not say which version"),
    ] {
        machine.opencode(version, "echo started");
        machine.refused(&["--", "opencode"], why);
    }
    machine.opencode("echo 1.19.6", "echo started");
    for (value, code) in [("/other", 2), ("", 0)] {
        let mut command = machine.command(&["--", "opencode"]);
        command.env("OPENCODE_CONFIG_DIR", value);
        assert_eq!(answer(command.output().unwrap()).0, code, "{value}");
    }
}

#[test]
fn a_server_that_the_harness_would_mix_is_refused() {
    let machine = Machine::new("echo started");
    let codex = ["--without-skills", "--", "codex"];
    let user = "[mcp_servers.local]\ncommand = \"x\"\nenv = { A = \"b\" }\n";
    machine.put("home/.codex/config.toml", user);
    machine.refused(&codex, "a server 'local' in ");
    machine.put("home/.codex/config.toml", "[mcp_servers");
    machine.refused(&codex, "cannot be parsed");
    // The same fields, all of which are replaced, or another name.
    let same = "[mcp_servers.local]\ncommand = \"x\"\n[mcp_servers.other]\nurl = \"y\"\n";
    machine.put("home/.codex/config.toml", same);
    assert_eq!(machine.run(&codex).0, 0);
    // The variable names another directory, and the first one does not count any more.
    machine.put("home/.codex/config.toml", user);
    let mut command = machine.command(&codex);
    command.env("CODEX_HOME", machine.path("moved"));
    assert_eq!(answer(command.output().unwrap()).0, 0);
    machine.put("moved/config.toml", user);
    let mut command = machine.command(&codex);
    command.env("CODEX_HOME", machine.path("moved"));
    assert_eq!(answer(command.output().unwrap()).0, 2);

    fs::remove_dir_all(machine.path("home/.config")).unwrap_or_default();
    let project = r#"{"mcp": {"local": {"type": "local", "environment": {"A": "b"}}}}"#;
    machine.put("project/opencode.json", project);
    machine.refused(&["--", "opencode"], "project/opencode.json");
    // Claude Code keeps the two apart.
    assert_eq!(machine.run(&["--", "claude"]).0, 0);
}

#[test]
fn a_local_copy_of_a_space_gets_no_file() {
    let machine = Machine::new("echo started");
    machine.put("project/.kleya/copy-id", "");
    let library = machine.path("team");
    let install = ["use", library.to_str().unwrap(), "--project"];
    let (code, _, err) = answer(machine.kleya(&install).output().unwrap());
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("run kleya library run"), "{err}");
    assert_eq!(machine.run(&["--", "claude"]).0, 0);
    let project = fs::read_dir(machine.path("project")).unwrap();
    assert_eq!(project.count(), 1);
}

#[test]
fn an_interrupt_before_the_start_starts_nothing() {
    let machine = Machine::new("touch \"$HOME/started\"");
    let Locking::Held(lock) = HomeLock::attempt(&machine.path("home")).unwrap() else {
        panic!("nobody else has the lock");
    };
    let child = machine.command(&["--", "claude"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let pid = Pid::from_raw(i32::try_from(child.id()).unwrap());
    kill(pid, Signal::SIGINT).unwrap();
    let (code, out, err) = answer(child.wait_with_output().unwrap());
    drop(lock);
    assert_eq!((code, out.as_str()), (130, ""), "{err}");
    assert!(is_empty(&machine.path("home")));
}
