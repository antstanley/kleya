use super::*;
use std::process::Command;

/// A repository of Git, in which nothing of the operator counts.
struct Repo {
    root: tempfile::TempDir,
}

impl Repo {
    fn new() -> Self {
        let repo = Self {
            root: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(repo.top()).unwrap();
        repo.git(&["init", "-q", "-b", "main"]);
        repo.commit("readme", "one");
        repo
    }

    fn top(&self) -> PathBuf {
        self.root.path().canonicalize().unwrap().join("top")
    }

    fn git(&self, args: &[&str]) {
        run_git(&self.top(), args);
    }

    fn commit(&self, path: &str, text: &str) {
        let path = self.top().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        self.git(&["add", "-A", "-f"]);
        self.git(&["commit", "-q", "-m", "change"]);
    }

    fn copy(&self) -> WorkingCopy {
        around(&self.top())
    }
}

fn run_git(directory: &Path, args: &[&str]) {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            git.env_remove(name);
        }
    }
    git.envs([
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ]);
    git.args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
    git.args([
        "-c",
        "protocol.file.allow=always",
        "-c",
        "commit.gpgSign=false",
    ]);
    let done = git.current_dir(directory).args(args).output().unwrap();
    assert!(done.status.success(), "{args:?}: {done:?}");
}

fn around(root: &Path) -> WorkingCopy {
    let path = std::env::var_os("PATH").unwrap();
    WorkingCopy::around(root, &path).unwrap().unwrap()
}

fn paths(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

fn ever(copy: &WorkingCopy, wanted: &[&str]) -> BTreeSet<String> {
    copy.ever_tracked(&paths(wanted), &|| false).unwrap()
}

const SKILL: &str = ".agents/skills/review";
const CONFIG: &str = ".codex/config.toml";

#[test]
fn a_path_that_any_commit_has_is_found() {
    let repo = Repo::new();
    assert_eq!(ever(&repo.copy(), &[SKILL, CONFIG]), paths(&[]));
    // On a branch that is merged without the file and is gone.
    repo.git(&["switch", "-q", "-c", "side"]);
    repo.commit(".agents/skills/review/notes.md", "a");
    repo.git(&["rm", "-q", "-r", SKILL]);
    repo.git(&["commit", "-q", "-m", "gone"]);
    repo.git(&["switch", "-q", "main"]);
    repo.commit("other", "a");
    repo.git(&["merge", "-q", "--no-edit", "side"]);
    repo.git(&["branch", "-d", "side"]);
    assert_eq!(ever(&repo.copy(), &[SKILL, CONFIG]), paths(&[SKILL]));
    assert_eq!(repo.copy().tracked(&paths(&[SKILL])).unwrap(), paths(&[]));
    // Neither a longer name nor a part of one is the same path.
    let other = [
        ".agents/skills/rev",
        ".agents/skills/review-all",
        ".agents/skill*",
    ];
    assert_eq!(ever(&repo.copy(), &other), paths(&[]));
    // In the index only.
    std::fs::create_dir(repo.top().join(".codex")).unwrap();
    std::fs::write(repo.top().join(CONFIG), "a").unwrap();
    repo.git(&["add", CONFIG]);
    assert_eq!(
        ever(&repo.copy(), &[SKILL, CONFIG]),
        paths(&[SKILL, CONFIG])
    );
    assert_eq!(
        repo.copy().tracked(&paths(&[CONFIG])).unwrap(),
        paths(&[CONFIG])
    );
    assert_eq!(
        repo.copy().way_to_untrack("a b"),
        "'git rm --cached -r -- a b'"
    );
}

#[test]
fn a_file_of_the_first_commit_is_found_whatever_the_settings_say() {
    let repo = Repo::new();
    repo.git(&["checkout", "-q", "--orphan", "first"]);
    repo.commit(CONFIG, "a");
    repo.git(&["switch", "-q", "main"]);
    repo.git(&["config", "log.showRoot", "false"]);
    repo.git(&["config", "log.showSignature", "true"]);
    assert_eq!(ever(&repo.copy(), &[SKILL, CONFIG]), paths(&[CONFIG]));
}

#[test]
fn a_project_can_be_a_part_of_a_repository() {
    let repo = Repo::new();
    repo.commit("a b/.codex/config.toml", "a");
    let below = repo.top().join("a b");
    assert_eq!(ever(&around(&below), &[CONFIG]), paths(&[CONFIG]));
    assert_eq!(ever(&repo.copy(), &[CONFIG]), paths(&[]));
    assert!(!repo.copy().is_worktree());
    let tree = repo.root.path().join("tree");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "tree",
        tree.to_str().unwrap(),
    ]);
    let tree = around(&tree.canonicalize().unwrap());
    assert!(tree.is_worktree());
    let private = tree.private_directory();
    assert!(
        private.starts_with(repo.top().join(".git/worktrees")),
        "{private:?}"
    );
}

#[test]
fn a_program_of_the_repository_is_not_started() {
    let repo = Repo::new();
    repo.commit(CONFIG, "a");
    let mark = repo.root.path().join("started");
    let script = repo.root.path().join("script");
    std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", mark.display())).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(&script, mode).unwrap();
    for setting in [
        "core.fsmonitor",
        "core.pager",
        "diff.external",
        "gpg.program",
    ] {
        repo.git(&["config", setting, script.to_str().unwrap()]);
    }
    assert_eq!(ever(&repo.copy(), &[SKILL, CONFIG]), paths(&[CONFIG]));
    assert!(!mark.exists());
    run_git(&repo.top(), &["ls-files"]);
    assert!(mark.exists(), "the test shows nothing");
}

#[test]
fn a_clone_that_lacks_commits_is_searched_and_one_that_lacks_trees_is_refused() {
    let repo = Repo::new();
    repo.commit(CONFIG, "a");
    repo.git(&["rm", "-q", CONFIG]);
    repo.git(&["commit", "-q", "-m", "gone"]);
    repo.commit("other", "a");
    repo.git(&["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", repo.top().display());
    let clone = |name: &str, option: &str| {
        let path = repo.root.path().join(name);
        run_git(repo.root.path(), &["clone", "-q", option, &url, name]);
        around(&path.canonicalize().unwrap())
    };
    assert_eq!(
        ever(&clone("whole", "--no-local"), &[CONFIG]),
        paths(&[CONFIG])
    );
    assert_eq!(ever(&clone("shallow", "--depth=1"), &[CONFIG]), paths(&[]));
    assert_eq!(
        ever(&clone("blobs", "--filter=blob:none"), &[CONFIG]),
        paths(&[CONFIG])
    );
    let refused = clone("trees", "--filter=tree:0").ever_tracked(&paths(&[CONFIG]), &|| false);
    assert_eq!(crate::exit_code::code_for(&refused.unwrap_err()), 2);
}

#[test]
fn a_damaged_repository_is_not_taken_for_the_one_above() {
    let repo = Repo::new();
    let below = repo.top().join("below");
    std::fs::create_dir_all(below.join(".git")).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let refused = WorkingCopy::around(&below, &path).map(|_| ()).unwrap_err();
    assert_eq!(crate::exit_code::code_for(&refused), 2);
    let refused = WorkingCopy::around(&repo.top(), OsStr::new("/absent")).map(|_| ());
    assert!(refused.unwrap_err().to_string().contains("git is needed"));
}

#[test]
fn a_search_ends_when_the_operator_wants() {
    let repo = Repo::new();
    let stopped = repo.copy().ever_tracked(&paths(&[SKILL]), &|| true);
    assert!(matches!(stopped, Err(Error::UserAborted)), "{stopped:?}");
}

#[test]
fn a_submodule_or_link_in_the_way_is_found() {
    let repo = Repo::new();
    let url = repo.top().display().to_string();
    repo.git(&["submodule", "--quiet", "add", &url, ".agents"]);
    std::os::unix::fs::symlink("/absent", repo.top().join(".codex")).unwrap();
    repo.git(&["add", ".codex"]);
    let wanted = paths(&[SKILL, CONFIG, ".grok/config.toml"]);
    let found = repo.copy().tracked(&wanted).unwrap();
    assert_eq!(found, paths(&[SKILL, CONFIG]));
}

#[test]
fn a_set_can_have_more_files_than_a_command_line() {
    let repo = Repo::new();
    repo.commit(".agents/skills/review/7", "a");
    let directory = "d".repeat(200);
    let name = |number: u32| format!("{SKILL}/{directory}/{number}");
    let mut wanted: BTreeSet<String> = (0..16_384).map(name).collect();
    wanted.insert(format!("{SKILL}/7"));
    let found = repo.copy().tracked(&wanted).unwrap();
    assert_eq!(found, paths(&[".agents/skills/review/7"]));
}
