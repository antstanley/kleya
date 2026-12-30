//! `kleya library use` and `kleya library status` for this machine, as processes. Each test has a
//! home directory of its own, and none has a Node.
#![allow(clippy::unwrap_used, clippy::panic)]

use library_store::{HomeLock, Locking};
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use serde_json::Value;
use std::{
    fs::{self, Permissions},
    os::unix::{
        fs::{symlink, PermissionsExt as _},
        process::ExitStatusExt as _,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;

/// What the operator has in the configuration of Codex, without a newline at its end.
const CONFIG: &str = "# mine\nmodel = \"x\"";
const LOCAL: &str = "[mcp.local]\ncommand = \"sh\"\n";

/// A home directory, and a Library beside it.
struct Machine {
    root: TempDir,
}

/// Exit code, stdout and stderr.
type Answer = (i32, String, String);

impl Machine {
    fn new(servers: &str) -> Self {
        let machine = Self {
            root: tempfile::tempdir().unwrap(),
        };
        fs::create_dir(machine.home()).unwrap();
        machine.write("team", servers, "one");
        machine
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn library(&self, name: &str) -> String {
        self.root.path().join(name).to_str().unwrap().to_owned()
    }

    /// Write the Library `name`, which has a skill of the same name with the text `body`.
    fn write(&self, name: &str, servers: &str, body: &str) {
        let root = self.root.path().join(name);
        fs::create_dir_all(root.join("s")).unwrap();
        let manifest =
            format!("version = 1\nname = \"{name}\"\n[skills.s]\npath = \"s\"\n{servers}");
        let skill = format!("---\nname: {name}\ndescription: d\n---\n{body}\n");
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

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
        command
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
            .env("HOME", self.home())
            .env("PATH", "/usr/bin:/bin")
            .current_dir(self.root.path())
            .arg("library")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Answer {
        answer(self.command(args).output().unwrap())
    }

    /// Every path in the home directory, with the contents of files.
    fn files(&self) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut files = Vec::new();
        let mut directories = vec![self.home()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                let kind = fs::symlink_metadata(&path).unwrap().file_type();
                if kind.is_dir() {
                    directories.push(path.clone());
                }
                let contents = kind.is_file().then(|| fs::read(&path).unwrap());
                files.push((path, contents));
            }
        }
        files.sort();
        files
    }

    fn lock(&self) -> HomeLock {
        match HomeLock::attempt(&self.home()).unwrap() {
            Locking::Held(lock) => lock,
            other => panic!("the lock is not free: {other:?}"),
        }
    }
}

fn answer(output: std::process::Output) -> Answer {
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn first(json: &str) -> Value {
    let json: Value = serde_json::from_str(json).unwrap();
    assert_eq!(json["version"], "1");
    assert_eq!(json["items"].as_array().unwrap().len(), 1);
    json["items"][0].clone()
}

#[test]
fn a_home_without_kleya_is_the_same_after_status_and_after_none() {
    let machine = Machine::new(LOCAL);
    for (args, code, out) in [
        (&["status"][..], 0, "this machine\tnone\n"),
        (&["status", "--here"], 1, "this machine\tnone\n"),
        (&["use", "--none"], 0, "this machine\tunchanged\n"),
        (
            &["use", "--none", "--dry-run"],
            0,
            "this machine\tplanned\n",
        ),
    ] {
        let answer = machine.run(args);
        assert_eq!((answer.0, answer.1.as_str()), (code, out), "{}", answer.2);
        assert_eq!(machine.files(), [], "{args:?}");
    }
    let (code, out, err) = machine.run(&["use", "./team", "--dry-run"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("this machine\tplanned\n"), "{out}");
    assert_eq!(machine.files(), []);
}

#[test]
fn a_library_is_used_changed_and_taken_away_without_a_daemon() {
    let machine = Machine::new(LOCAL);
    let config = machine.home().join(".codex/config.toml");
    fs::create_dir(machine.home().join(".codex")).unwrap();
    fs::write(&config, CONFIG).unwrap();
    // It is for a launch only, and does not exist.
    let settings = machine.home().join(".config/kleya/config.toml");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, "default_library = \"absent\"\n").unwrap();
    let before = machine.files();
    let (code, out, _) = machine.run(&["use"]);
    assert_eq!((code, out.as_str()), (2, ""));

    let (code, out, err) = machine.run(&["use", "./team"]);
    assert_eq!(code, 0, "{err}");
    let digest = out.lines().next().unwrap().rsplit('\t').next().unwrap();
    for row in [
        &format!("this machine\tchanged\tteam\t{digest}"),
        "this machine\tcreate\t.agents/skills/team",
        "this machine\tcreate\t.codex/config.toml#mcp_servers.local",
        "this machine\tcreate\t.claude/skills/kleya-library",
    ] {
        assert!(out.lines().any(|line| line == row), "{row}: {out}");
    }
    assert!(err.contains("codex: has the skills at once"), "{err}");
    let current = format!("this machine\tcurrent\tteam\t{digest}\n");
    // The path was relative, and is found from everywhere.
    let status = machine.command(&["status"]).current_dir("/").output();
    assert_eq!(answer(status.unwrap()).1, current);
    assert_eq!(machine.run(&["status", "--here"]).0, 0);
    let (code, out, err) = machine.run(&["use", "./team"]);
    assert_eq!((code, out), (0, current.replace("current", "unchanged")));
    assert!(!err.contains("harnesses that run"), "{err}");

    machine.write("team", LOCAL, "two");
    assert!(machine.run(&["status"]).1.contains("\toutdated\tteam\t"));
    machine.write("other", "", "one");
    let named = machine.run(&["status", "./other", "--here"]);
    assert!(named.0 == 1 && named.1.contains("\toutdated\tteam\t"));
    fs::rename(machine.library("team"), machine.library("gone")).unwrap();
    assert!(machine.run(&["status"]).1.contains("\tunknown\tteam\t"));
    let (code, out, err) = machine.run(&["use", "./other", "--harness", "codex"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\tremove\t.claude/skills/team\n"), "{out}");
    assert!(out.contains("\tcreate\t.agents/skills/other\n"), "{out}");

    let (code, _, err) = machine.run(&["use", "--none"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("end every harness"), "{err}");
    assert_eq!(machine.files(), before);
}

#[test]
fn json_describes_this_machine() {
    let machine = Machine::new(
        "[mcp.local]\ncommand = \"no-such-program\"\n[mcp.docs]\ncommand = \"sh\"\n\
         env = { KEY = { credential = \"docs\" } }\n",
    );
    let (code, out, err) = machine.run(&["use", "./team", "--json"]);
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("the server 'docs' is left out"), "{err}");
    let item = first(&out);
    assert_eq!(
        (&item["place"], &item["state"]),
        (&"machine".into(), &"current".into())
    );
    assert_eq!(item["path"], machine.home().to_str().unwrap());
    assert!(item["node"].is_null() && item["reason"].is_null());
    assert_eq!(item["report"]["missing_commands"][0], "local");
    assert_eq!(
        item["report"]["credentials_needed"][0],
        "KLEYA_MCP_DOCS__KEY"
    );
    let config = fs::read_to_string(machine.home().join(".codex/config.toml")).unwrap();
    assert!(!config.contains("docs"), "{config}");
    let (code, out, _) = machine.run(&["status", "--here", "--json"]);
    assert_eq!((code, &first(&out)["state"]), (1, &"current".into()));
    let (code, out, _) = machine.run(&["use", "--none", "--json"]);
    assert_eq!((code, &first(&out)["state"]), (0, &"none".into()));
    assert_eq!(machine.files(), []);
}

#[test]
fn a_file_that_kiro_can_ignore_is_named_with_what_to_do() {
    let machine = Machine::new("[mcp.docs]\nurl = \"https://example.com\"\n");
    let moved = machine.home().join("moved");
    fs::create_dir_all(moved.join("settings")).unwrap();
    let file = moved.join("settings/mcp.json");
    fs::write(&file, "// mine\n{}\n").unwrap();
    let run = |args: &[&str]| {
        let output = machine.command(args).env("KIRO_HOME", &moved).output();
        answer(output.unwrap())
    };
    let is_named = |err: &str| {
        let words = ["warning: ~/moved/settings/mcp.json has a comment", "--v3"];
        words.iter().all(|word| err.contains(word))
    };
    let used = ["use", "./team", "--harness", "kiro"];
    for args in [&[&used[..], &["--dry-run"]].concat()[..], &used] {
        let (code, _, err) = run(args);
        assert!(code == 0 && is_named(&err), "{args:?} {code}: {err}");
    }
    let (code, out, err) = run(&["status", "--here", "--json"]);
    assert!(code == 0 && is_named(&err), "{code}: {err}");
    let files = &first(&out)["report"]["loose_files"];
    assert_eq!(*files, serde_json::json!(["moved/settings/mcp.json"]));

    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text.replace("// mine\n", "")).unwrap();
    let (code, _, err) = run(&["status", "--here"]);
    assert_eq!((code, err.as_str()), (0, ""));

    // Outside of the home directory it has its whole path.
    let machine = Machine::new("[mcp.docs]\nurl = \"https://example.com\"\n");
    let outside = tempfile::tempdir().unwrap();
    let outside = outside.path().canonicalize().unwrap();
    let file = outside.join("settings/mcp.json");
    fs::create_dir(outside.join("settings")).unwrap();
    fs::write(&file, "{ \"mcpServers\": {}, }\n").unwrap();
    let mut command = machine.command(&used);
    let (code, _, err) = answer(command.env("KIRO_HOME", &outside).output().unwrap());
    let named = format!("warning: {} has a comment", file.display());
    assert!(code == 0 && err.contains(&named), "{code}: {err}");
}

#[test]
fn arguments_that_do_not_fit_are_refused() {
    let machine = Machine::new(&format!("{LOCAL}harnesses = [\"codex\"]\n"));
    for args in [
        &["use"][..],
        &["use", "absent"],
        &["use", "./team", "--none"],
        &["use", "--none", "--harness", "codex"],
        &["use", "--none", "--follow-links"],
        &["use", "./team", "--harness", "vim"],
        &["status", "absent"],
        &["status", "--here", "--node", "dev"],
    ] {
        let (code, out, err) = machine.run(args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}: {err}");
    }
    assert_eq!(machine.files(), []);
}

#[test]
fn what_is_in_the_way_is_named_and_stays() {
    let machine = Machine::new(LOCAL);
    let home = machine.home();
    let repository = home.join("settings");
    fs::create_dir_all(repository.join(".git")).unwrap();
    symlink("settings", home.join(".codex")).unwrap();
    fs::create_dir_all(home.join(".agents/skills/team")).unwrap();
    fs::write(home.join(".agents/skills/team/mine"), "mine").unwrap();
    let before = machine.files();
    let (code, out, err) = machine.run(&["use", "./team", "--force"]);
    assert_eq!(code, 2, "{err}");
    let row = "this machine\tconflict\t.codex/config.toml\tleads through a symlink";
    assert!(out.contains(row), "{out}");
    assert!(err.contains("--follow-links"), "{err}");
    assert!(!err.contains("a symlink leads to"), "{err}");
    assert!(!err.contains("--force"), "{err}");
    let real = repository.canonicalize().unwrap();
    assert!(err.contains(real.to_str().unwrap()), "{err}");
    let (code, out, err) = machine.run(&["use", "./team", "--follow-links"]);
    assert_eq!(code, 2, "{err}");
    let row = "this machine\tconflict\t.agents/skills/team\t";
    assert!(out.contains(row), "{out}");
    assert!(err.contains("--harness"), "{err}");
    assert_eq!(machine.files(), before);

    fs::remove_dir_all(home.join(".agents")).unwrap();
    let before = machine.files();
    let (code, _, err) = machine.run(&["use", "./team", "--follow-links"]);
    assert_eq!(code, 0, "{err}");
    let said = format!("appear in your repository {}", real.display());
    assert!(err.contains(&said), "{err}");
    assert!(repository.join("config.toml").exists());
    assert!(err.contains("a symlink leads to"), "{err}");
    // The link is known from now on.
    assert_eq!(machine.run(&["use", "./team"]).0, 0);
    let config = repository.join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, text.replace("command", "commands")).unwrap();
    let (code, _, err) = machine.run(&["use", "--none"]);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("--force gives up"), "{err}");
    fs::write(&config, text).unwrap();
    assert_eq!(machine.run(&["use", "--none"]).0, 0);
    assert_eq!(machine.files(), before);
}

#[test]
fn a_variable_of_a_harness_is_followed_and_named() {
    let machine = Machine::new(LOCAL);
    let elsewhere = machine.root.path().join("codex");
    fs::create_dir(&elsewhere).unwrap();
    let real = elsewhere.canonicalize().unwrap();
    let with = |value: &Path, args: &[&str]| {
        let mut command = machine.command(args);
        answer(command.env("CODEX_HOME", value).output().unwrap())
    };
    let (code, out, _) = with(Path::new("relative"), &["use", "./team"]);
    assert_eq!(code, 2);
    let row = "this machine\tconflict\tCODEX_HOME\tmoves the files of a harness to where Kleya";
    assert!(out.contains(row), "{out}");
    assert_eq!(machine.files(), []);
    let (code, _, err) = with(&elsewhere, &["use", "./team"]);
    assert_eq!(code, 0, "{err}");
    let said = format!("CODEX_HOME leads to {}", real.display());
    assert!(err.contains(&said), "{err}");
    assert!(elsewhere.join("config.toml").exists());
    // Without the variable, the harness looks elsewhere.
    let (code, out, err) = machine.run(&["status", "--here"]);
    assert!(code == 1 && out.contains("\tdrifted\tteam\t"), "{out}");
    let now = machine.home().canonicalize().unwrap().join(".codex");
    for directory in [&real, &now] {
        assert!(err.contains(directory.to_str().unwrap()), "{err}");
    }
    assert_eq!(machine.run(&["use", "--none"]).0, 0);
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert_eq!(machine.files(), []);
}

#[test]
fn a_taken_lock_ends_a_command_without_a_change() {
    let machine = Machine::new(LOCAL);
    let held = machine.lock();
    let running = machine.command(&["use", "./team"]).spawn().unwrap();
    // Without a set, there is nothing to wait for.
    assert_eq!(machine.run(&["status"]).1, "this machine\tnone\n");
    let (code, out, _) = answer(running.wait_with_output().unwrap());
    assert_eq!(code, 74);
    assert!(
        out.starts_with("this machine\tfailed\tio: another program"),
        "{out}"
    );
    assert_eq!(machine.files(), []);
    drop(held);

    assert_eq!(machine.run(&["use", "./team"]).0, 0);
    let before = machine.files();
    let held = machine.lock();
    let none = machine
        .command(&["use", "--none", "--json"])
        .spawn()
        .unwrap();
    let (code, out, _) = machine.run(&["status"]);
    assert_eq!(code, 74);
    assert!(
        out.starts_with("this machine\tunreachable\tio: another program"),
        "{out}"
    );
    let (code, out, _) = answer(none.wait_with_output().unwrap());
    let item = first(&out);
    assert!(code == 74 && item["report"].is_null() && item["state"].is_null());
    assert!(item["reason"].as_str().unwrap().contains("try again"));
    drop(held);
    assert_eq!(machine.files(), before);
}

/// Interrupt `running` after `delay` and wait for its end. There is no answer if the system ended
/// the process, because it did not handle the signal yet. On a busy computer, that takes a while.
fn interrupted(running: std::process::Child, delay: Duration) -> Option<Answer> {
    std::thread::sleep(delay);
    let id = Pid::from_raw(i32::try_from(running.id()).unwrap());
    kill(id, Signal::SIGINT).unwrap();
    let output = running.wait_with_output().unwrap();
    if output.status.signal() == Some(Signal::SIGINT as i32) {
        assert!(output.stdout.is_empty(), "{output:?}");
        return None;
    }
    Some(answer(output))
}

#[test]
fn an_interrupt_changes_nothing_or_waits_for_the_whole_change() {
    let machine = Machine::new(LOCAL);
    let held = machine.lock();
    // The wait for the lock takes five seconds, and an interrupt ends it at once. A busy computer
    // can start the process too slowly to see that, so there are three attempts.
    let (code, out, err) = [500, 1_000, 2_000]
        .into_iter()
        .find_map(|delay| {
            let delay = Duration::from_millis(delay);
            let running = machine.command(&["use", "./team"]).spawn().unwrap();
            let begun = Instant::now();
            let answer = interrupted(running, delay)?;
            (begun.elapsed() < delay + Duration::from_secs(2)).then_some(answer)
        })
        .unwrap();
    assert_eq!((code, out.as_str()), (130, ""), "{err}");
    drop(held);
    assert_eq!(machine.files(), []);

    // At whatever moment it comes, there is all of the set or nothing.
    let delays: Vec<_> = (100..400).step_by(20).map(Duration::from_millis).collect();
    for delays in delays.chunks(5) {
        std::thread::scope(|scope| {
            for delay in delays {
                scope.spawn(|| interrupt_after(*delay));
            }
        });
    }
}

/// Interrupt a `use` on a machine of its own.
fn interrupt_after(delay: Duration) {
    let machine = Machine::new(LOCAL);
    let running = machine.command(&["use", "./team"]).spawn().unwrap();
    let Some((code, out, err)) = interrupted(running, delay) else {
        assert_eq!(machine.files(), []);
        return;
    };
    assert!([0, 130].contains(&code), "{code}: {err}");
    let is_changed = out.contains("\tchanged\t");
    assert!(is_changed || (code == 130 && out.is_empty()), "{out}");
    let state = if is_changed { "current" } else { "none" };
    let (_, out, err) = machine.run(&["status", "--here"]);
    let row = format!("this machine\t{state}");
    assert!(out.starts_with(&row), "{out}{err}");
    assert_eq!(machine.run(&["use", "--none"]).0, 0);
    assert_eq!(machine.files(), []);
}

#[test]
fn of_two_at_once_one_is_there_in_the_end() {
    let machine = Machine::new(LOCAL);
    machine.write("other", LOCAL, "two");
    let names = ["./team", "./other"];
    let running = names.map(|name| machine.command(&["use", name]).spawn().unwrap());
    for running in running {
        let (code, _, err) = answer(running.wait_with_output().unwrap());
        assert_eq!(code, 0, "{err}");
    }
    let (code, out, err) = machine.run(&["status", "--here"]);
    assert_eq!(code, 0, "{out}{err}");
    let skills = fs::read_dir(machine.home().join(".agents/skills")).unwrap();
    assert_eq!(skills.count(), 1);
    assert_eq!(machine.run(&["use", "--none"]).0, 0);
    assert_eq!(machine.files(), []);
}
