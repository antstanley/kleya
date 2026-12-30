//! `kleya library use --project` and `status` as processes, in repositories of real Git and `jj`.
#![allow(clippy::unwrap_used, clippy::panic)]

mod refused;
mod several;

use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};
use tempfile::TempDir;

const LOCAL: &str = "[mcp.local]\ncommand = \"sh\"\n";
/// A team that wants everything in its repository, whatever Kleya does.
const TEAM_IGNORE: &str = "!.agents/\n!.agents/**\n!.codex/**\n!.claude/**\n!.opencode/**\n";
/// Settings of `jj` for a test. The operator can have asked for every new file.
const JJ_CONFIG: &str = "user.name = \"a\"\nuser.email = \"a@example.com\"\n\
                         snapshot.auto-track = \"all()\"\nsigning.behavior = \"drop\"\n";

/// Exit code, stdout and stderr.
type Answer = (i32, String, String);
type Files = BTreeMap<PathBuf, Option<Vec<u8>>>;

/// A home directory with projects in it, and a Library beside it.
struct Machine {
    root: TempDir,
    /// Directories with the programs, as in `PATH`.
    search_path: String,
}

fn answer(output: std::process::Output) -> Answer {
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

/// The directory of `jj`, which is not where the system has its programs, and those of the system.
fn search_path() -> String {
    let path = std::env::var_os("PATH").unwrap();
    let mut directories = std::env::split_paths(&path);
    let own = directories.find(|directory| directory.join("jj").exists());
    let own = own.unwrap_or_else(|| panic!("this test needs jj"));
    format!("{}:/usr/bin:/bin", own.display())
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            root: tempfile::tempdir().unwrap(),
            search_path: search_path(),
        };
        fs::create_dir(machine.home()).unwrap();
        fs::write(machine.path("jj.toml"), JJ_CONFIG).unwrap();
        machine.write("team", LOCAL, "one");
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn home(&self) -> PathBuf {
        self.path("home")
    }

    /// Write the Library `name`, which has a skill of the same name with the text `body`.
    fn write(&self, name: &str, servers: &str, body: &str) {
        let root = self.path(name);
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

    fn command(&self, program: &str, at: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
            .env("HOME", self.home())
            .env("PATH", &self.search_path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("JJ_CONFIG", self.path("jj.toml"))
            .current_dir(at)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn kleya(&self, at: &Path, args: &[&str]) -> Command {
        let mut command = self.command(env!("CARGO_BIN_EXE_kleya"), at);
        command.arg("library").args(args);
        command
    }

    fn run(&self, at: &Path, args: &[&str]) -> Answer {
        answer(self.kleya(at, args).output().unwrap())
    }

    /// Use the Library `name` in the project at `at`.
    fn install(&self, at: &Path, name: &str) -> String {
        let library = self.path(name);
        let (code, out, err) = self.run(at, &["use", library.to_str().unwrap(), "--project"]);
        assert_eq!(code, 0, "{out}{err}");
        err
    }

    /// The rows of a refused `use`, which changes nothing in the project.
    fn refused(&self, at: &Path) -> (String, String) {
        let (library, before) = (self.path("team"), files(at));
        let args = ["use", library.to_str().unwrap(), "--project", "--force"];
        let (code, out, err) = self.run(at, &args);
        assert_eq!(code, 2, "{out}{err}");
        assert_eq!(files(at), before);
        (out, err)
    }

    fn remove(&self, at: &Path) -> String {
        let (code, out, err) = self.run(at, &["use", "--none", "--project"]);
        assert_eq!(code, 0, "{out}{err}");
        out
    }

    fn git(&self, at: &Path, args: &[&str]) -> String {
        let mut git = self.command("git", at);
        git.args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
        let (code, out, err) = answer(git.args(args).output().unwrap());
        assert_eq!(code, 0, "git {args:?}: {err}");
        out
    }

    fn jj(&self, at: &Path, args: &[&str]) -> String {
        let done = self.command("jj", at).args(args).output().unwrap();
        let (code, out, err) = answer(done);
        assert_eq!(code, 0, "jj {args:?}: {err}");
        out
    }

    /// A repository of Git with one commit.
    fn repository(&self, name: &str) -> PathBuf {
        let root = self.home().join(name);
        fs::create_dir_all(&root).unwrap();
        self.git(&root, &["init", "-q", "-b", "main"]);
        self.commit(&root, ".gitignore", TEAM_IGNORE);
        root
    }

    fn commit(&self, at: &Path, path: &str, text: &str) {
        put(at, path, text);
        self.git(at, &["add", "-f", path]);
        self.git(at, &["commit", "-q", "-m", "change"]);
    }

    fn state(&self) -> PathBuf {
        self.home().join(".config")
    }
}

fn put(at: &Path, path: &str, text: &str) {
    let path = at.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Every path in `root` with the contents of files, without what Git and `jj` keep for themselves.
fn files(root: &Path) -> Files {
    let mut found = BTreeMap::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.ends_with(".git") || path.ends_with(".jj") {
                continue;
            }
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            if kind.is_dir() {
                directories.push(path.clone());
            }
            let contents = kind.is_file().then(|| fs::read(&path).unwrap());
            found.insert(path, contents);
        }
    }
    found
}

fn items(json: &str) -> Vec<Value> {
    let json: Value = serde_json::from_str(json).unwrap();
    json["items"].as_array().unwrap().clone()
}

/// Use, change and remove a Library in the project at `at`. `is_clean` asks the repository.
fn lives_unseen(machine: &Machine, at: &Path, is_clean: &dyn Fn(&str)) {
    let before = files(at);
    is_clean("before");
    let said = machine.install(at, "team");
    is_clean("after use");
    for path in [
        ".agents/skills/team/SKILL.md",
        ".codex/config.toml",
        ".mcp.json",
    ] {
        assert_eq!(at.join(path).exists(), path != ".mcp.json", "{path}");
    }
    assert!(said.contains("opencode: start it again"), "{said}");
    assert!(!said.contains("appear in your repository"), "{said}");
    machine.install(at, "other");
    is_clean("after a change");
    assert!(!at.join(".agents/skills/team").exists());
    let (code, out, _) = machine.run(at, &["status", "--here"]);
    let row = format!("{}\tcurrent\tother\t", at.display());
    assert!(code == 1 && out.contains(&row), "{out}");
    let removed = machine.remove(at);
    assert!(removed.contains("\tchanged\n"), "{removed}");
    is_clean("after --none");
    assert_eq!(files(at), before);
    assert!(!machine.state().exists());
}

fn git_is_clean(machine: &Machine, at: &Path, when: &str) {
    let status = machine.git(at, &["status", "--porcelain", "-uall"]);
    assert_eq!(status, "", "{when}");
}

fn jj_is_clean(machine: &Machine, at: &Path, when: &str) {
    let status = machine.jj(at, &["status"]);
    assert!(
        status.contains("The working copy has no changes"),
        "{when}: {status}"
    );
}

#[test]
fn git_does_not_see_a_set() {
    let machine = Machine::new();
    machine.write("other", LOCAL, "two");
    let root = machine.repository("project");
    lives_unseen(&machine, &root, &|when| git_is_clean(&machine, &root, when));
    let tree = machine.home().join("tree");
    machine.git(&root, &["worktree", "add", "-q", tree.to_str().unwrap()]);
    lives_unseen(&machine, &tree, &|when| git_is_clean(&machine, &tree, when));
    assert!(machine
        .install(&tree, "team")
        .contains("this is a Git worktree"));
    assert_eq!(files(&root).len(), 1);
}

#[test]
fn jj_does_not_see_a_set() {
    let machine = Machine::new();
    machine.write("other", LOCAL, "two");
    for (name, option) in [("both", "--colocate"), ("alone", "--no-colocate")] {
        let root = machine.home().join(name);
        fs::create_dir(&root).unwrap();
        machine.jj(&root, &["git", "init", "--quiet", option]);
        put(&root, ".gitignore", TEAM_IGNORE);
        machine.jj(&root, &["commit", "--quiet", "-m", "one"]);
        lives_unseen(&machine, &root, &|when| {
            jj_is_clean(&machine, &root, when);
            if root.join(".git").exists() {
                git_is_clean(&machine, &root, when);
            }
        });
        let second = machine.home().join(format!("{name}-2"));
        machine.jj(
            &root,
            &["workspace", "add", "--quiet", second.to_str().unwrap()],
        );
        lives_unseen(&machine, &second, &|when| {
            jj_is_clean(&machine, &second, when);
        });
    }
}

#[test]
fn a_directory_without_a_repository_can_have_a_set() {
    let machine = Machine::new();
    machine.write("other", LOCAL, "two");
    let root = machine.home().join("plain");
    fs::create_dir(&root).unwrap();
    lives_unseen(&machine, &root, &|_| {});
    let said = machine.install(&root, "team");
    assert!(
        said.contains("codex: start it in the root of the project"),
        "{said}"
    );
}

/// Ends the loop of another thread, also if the test fails.
struct SetAtEnd<'a>(&'a AtomicBool);

impl Drop for SetAtEnd<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn jj_that_runs_at_the_same_time_records_no_file() {
    let machine = Machine::new();
    let root = machine.home().join("project");
    fs::create_dir(&root).unwrap();
    machine.jj(&root, &["git", "init", "--quiet", "--colocate"]);
    let is_done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _end = SetAtEnd(&is_done);
        scope.spawn(|| {
            while !is_done.load(Ordering::SeqCst) {
                let status = machine.command("jj", &root).arg("status").output();
                let (code, _, err) = answer(status.unwrap());
                // It gives up if a directory goes while it reads it, whoever removes that.
                let has_vanished = err.contains("No such file or directory");
                assert!(code == 0 || has_vanished, "{err}");
            }
        });
        for _ in 0..5 {
            let library = machine.path("team");
            let args = ["use", library.to_str().unwrap(), "--project"];
            let (code, out, err) = machine.run(&root, &args);
            assert_eq!(code, 0, "{out}{err}");
            machine.remove(&root);
        }
    });
    jj_is_clean(&machine, &root, "at the end");
}

#[test]
fn a_search_adds_no_operation_to_jj_and_records_nothing() {
    let machine = Machine::new();
    let root = machine.home().join("project");
    fs::create_dir(&root).unwrap();
    machine.jj(&root, &["git", "init", "--quiet", "--colocate"]);
    let count = || {
        let args = [
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-T",
            "\"x\"",
        ];
        machine.jj(&root, &args).len()
    };
    let before = count();
    put(&root, "new", "a");
    machine.install(&root, "team");
    machine.run(&root, &["status", "--here"]);
    machine.remove(&root);
    assert_eq!(count(), before);
}

#[test]
fn a_file_that_kiro_can_ignore_is_named_with_the_path_of_the_project() {
    let machine = Machine::new();
    let root = machine.repository("project");
    machine.install(&root, "team");
    let file = root.join(".kiro/settings/mcp.json");
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, format!("// mine\n{text}")).unwrap();
    let (code, out, err) = machine.run(&root, &["status"]);
    assert_eq!(code, 1, "{out}{err}");
    let named = format!("warning: {} has a comment", file.display());
    assert!(err.contains(&named) && !err.contains("~/"), "{err}");
}

#[test]
fn json_describes_a_project() {
    let machine = Machine::new();
    let root = machine.repository("project");
    let below = root.join("a/b");
    fs::create_dir_all(&below).unwrap();
    let library = machine.path("team");
    let library = library.to_str().unwrap();
    let (code, out, err) = machine.run(&below, &["use", library, "--project", "--json"]);
    assert_eq!(code, 0, "{err}");
    let item = &items(&out)[0];
    assert_eq!(item["place"], "project");
    assert_eq!(item["path"], root.to_str().unwrap());
    assert!(item["node"].is_null() && item["state"] == "current");
    // The project is found from below, and by its path from elsewhere.
    let (code, out, _) = machine.run(&below, &["status", "--json"]);
    let places: Vec<_> = items(&out)
        .iter()
        .map(|item| item["place"].clone())
        .collect();
    assert_eq!(
        (code, places),
        (0, vec!["machine".into(), "project".into()])
    );
    let option = format!("--project={}", below.display());
    let (code, out, _) = machine.run(&machine.home(), &["use", "--none", &option, "--json"]);
    assert_eq!((code, &items(&out)[0]["state"]), (0, &"none".into()));
    let (code, out, _) = machine.run(&root, &["use", "--none", "--project"]);
    assert_eq!((code, out), (0, format!("{}\tunchanged\n", root.display())));
    let (_, out, _) = machine.run(&root, &["status"]);
    assert_eq!(out, "this machine\tnone\n");
}
