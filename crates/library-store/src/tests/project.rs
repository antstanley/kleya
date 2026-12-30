//! The set of a project, which no program finds in the repository.

use super::{
    user::{for_all, Machine, KIRO},
    *,
};
use std::{cell::RefCell, collections::BTreeSet, process::Command, rc::Rc};

pub(super) const REVIEW: &str = ".agents/skills/review/SKILL.md";
pub(super) const OPENCODE_IGNORE: &str = ".opencode/.gitignore";

/// The repository of a test, with real Git.
pub(super) struct Git {
    root: PathBuf,
    private: PathBuf,
}

impl Git {
    pub(super) fn run(root: &Path, args: &[&str]) -> String {
        let mut git = Command::new("git");
        let own = [
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ];
        git.envs(own).current_dir(root);
        git.args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
        let output = git.args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Repository for Git {
    fn tracked(&self, paths: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        let tracked = Self::run(&self.root, &["ls-files"]);
        let is_tracked = |path: &&String| {
            let below = format!("{path}/");
            let mut lines = tracked.lines();
            lines.any(|line| line == path.as_str() || line.starts_with(&below))
        };
        Ok(paths.iter().filter(is_tracked).cloned().collect())
    }

    fn private_directory(&self) -> &Path {
        &self.private
    }

    fn way_to_untrack(&self, paths: &str) -> String {
        format!("git rm --cached -r {paths}")
    }
}

/// A project of an operator, in the home directory of a machine.
pub(super) struct Project {
    pub(super) machine: Machine,
    pub(super) root: PathBuf,
    pub(super) has_repository: bool,
}

impl Project {
    pub(super) fn new() -> Self {
        let project = Self::without_repository();
        Git::run(&project.root, &["init", "-q", "-b", "main"]);
        fs::write(project.root.join("README"), "x").unwrap();
        project.commit();
        Self {
            has_repository: true,
            ..project
        }
    }

    pub(super) fn without_repository() -> Self {
        let machine = Machine::new();
        fs::create_dir(machine.home("work")).unwrap();
        let root = machine.home("work").canonicalize().unwrap();
        Self {
            machine,
            root,
            has_repository: false,
        }
    }

    pub(super) fn commit(&self) {
        Git::run(&self.root, &["add", "-A"]);
        Git::run(&self.root, &["commit", "-q", "-m", "x"]);
    }

    pub(super) fn write(&self, path: &str, text: &str) {
        fs::create_dir_all(self.root.join(path).parent().unwrap()).unwrap();
        fs::write(self.root.join(path), text).unwrap();
    }

    pub(super) fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap()
    }

    fn all(&self) -> PathBuf {
        self.machine.home(".config/kleya/in-use")
    }

    fn state(&self, home: &Path, root: &Path) -> PathBuf {
        let projects = Projects::new(home, self.all());
        projects.tidy().unwrap();
        let found = projects.find(root).unwrap();
        let count = projects.list().unwrap().len();
        found.unwrap_or_else(|| projects.new_state(&format!("ab{count}")).unwrap())
    }

    pub(super) fn with<T>(
        &self,
        run: impl FnOnce(&mut ProjectSet<'_>, &Surroundings<'_>) -> T,
    ) -> T {
        let home = self.machine.node.root.path().join("home");
        let state = self.state(&home, &self.root);
        let git = Git {
            root: self.root.clone(),
            private: self.root.join(".git"),
        };
        let git: Option<&dyn Repository> = self.has_repository.then_some(&git as _);
        let around = Surroundings {
            variables: &self.machine.variables,
            is_in_space: &|_| false,
            search_path: "/bin:/usr/bin",
        };
        let mut set = ProjectSet::open(&home, &self.root, &state, git).unwrap();
        set.set_hook(self.machine.node.hook.as_ref());
        run(&mut set, &around)
    }

    pub(super) fn try_use(&self, library: &Library, options: Options) -> Result<Used> {
        self.try_use_with(library, None, options, &BTreeSet::new())
    }

    fn try_use_with(
        &self,
        library: &Library,
        harnesses: Option<&[HarnessId]>,
        options: Options,
        ever_tracked: &BTreeSet<String>,
    ) -> Result<Used> {
        let request = Request {
            library,
            source: Path::new("/libraries/team"),
            harnesses,
            follow_links: false,
            grants: None,
            options,
        };
        self.with(|set, around| set.install(request, ever_tracked, around, &|| Ok(())))
    }

    pub(super) fn install(&self, library: &Library) -> Used {
        let used = self.try_use(library, Options::default()).unwrap();
        used.report.validate().unwrap();
        assert_eq!(used.report.outcome, LibraryOutcome::Changed, "{used:?}");
        used
    }

    fn refused(&self, library: &Library) -> Vec<(String, Option<LibraryCause>)> {
        let before = self.snapshot();
        let used = self.try_use(library, FORCE).unwrap();
        assert_eq!(used.report.outcome, LibraryOutcome::Refused, "{used:?}");
        assert_eq!(self.snapshot(), before);
        let items = used.report.items.into_iter();
        items.map(|item| (item.item, item.cause)).collect()
    }

    pub(super) fn try_remove(&self, options: Options) -> Result<Used> {
        self.with(|set, _| set.remove(options, &|| Ok(())))
    }

    pub(super) fn remove(&self) -> Used {
        let used = self.try_remove(Options::default()).unwrap();
        assert_eq!(used.report.outcome, LibraryOutcome::Changed, "{used:?}");
        used
    }

    #[allow(clippy::redundant_closure)] // The method alone is for one lifetime only.
    pub(super) fn status(&self) -> Used {
        let used = self.with(|set, around| ProjectSet::status(set, around));
        let used = used.unwrap();
        used.report.validate().unwrap();
        used
    }

    /// Every file and directory of the project, without the data of Git.
    pub(super) fn snapshot(&self) -> BTreeMap<String, (u32, String)> {
        let mut found = BTreeMap::new();
        let mut open = vec![String::new()];
        while let Some(at) = open.pop() {
            for entry in fs::read_dir(self.root.join(&at)).unwrap() {
                let entry = entry.unwrap();
                let path = format!("{at}{}", entry.file_name().to_str().unwrap());
                let meta = fs::symlink_metadata(entry.path()).unwrap();
                let mut text = String::new();
                if path == ".git" {
                    continue;
                }
                if meta.is_dir() {
                    open.push(format!("{path}/"));
                } else if meta.is_file() {
                    let home = self.machine.node.root.path().to_str().unwrap();
                    let state = self.machine.home(".config/kleya/in-use/projects");
                    let state = fs::read_dir(state).ok().and_then(|mut all| all.next());
                    text = self.read(&path).replace(home, "<root>");
                    if let Some(state) = state {
                        let name = state.unwrap().file_name();
                        text = text.replace(name.to_str().unwrap(), "<id>");
                    }
                }
                found.insert(path, (meta.permissions().mode() & 0o777, text));
            }
        }
        found
    }

    pub(super) fn git_status(&self) -> String {
        Git::run(&self.root, &["status", "--porcelain", "-uall"])
    }

    /// Nothing of Kleya is on this machine.
    pub(super) fn assert_no_state(&self) {
        assert!(!self.machine.home(".config").exists());
    }
}

pub(super) fn one() -> Library {
    for_all(
        "team",
        &[("review", "one"), ("gone", "one")],
        "https://example.com/1",
    )
}

pub(super) fn two() -> Library {
    for_all(
        "other",
        &[("review", "two"), ("fresh", "two")],
        "https://example.com/2",
    )
}

#[test]
fn a_project_is_as_before_and_git_never_sees_a_file() {
    let mut project = Project::new();
    let before = project.snapshot();
    let (root, seen) = (project.root.clone(), Rc::new(RefCell::new(0)));
    let (count, is_first) = (Rc::clone(&seen), Rc::new(RefCell::new(true)));
    let is_new = Rc::clone(&is_first);
    project.machine.node.hook = Some(Rc::new(move |step, path| {
        assert_eq!(
            Git::run(&root, &["status", "--porcelain", "-uall"]),
            "",
            "{step:?} {path}"
        );
        // `jj` would record an ignore file that comes after its directory.
        for directory in [".codex", ".agents", ".grok/skills/gone", ".omp"] {
            let directory = root.join(directory);
            let is_hidden = directory.join(".gitignore").exists();
            assert!(
                is_hidden || !directory.exists() || !*is_new.borrow(),
                "{step:?} {path}: {directory:?}"
            );
        }
        *count.borrow_mut() += 1;
        Ok(())
    }));
    let planned = project.try_use(&one(), DRY_RUN).unwrap();
    assert_eq!(planned.report.outcome, LibraryOutcome::Planned);
    assert_eq!(project.snapshot(), before);
    project.assert_no_state();

    let used = project.install(&one());
    is_first.replace(false);
    let created = |path: &str| {
        let mut items = used.report.items.iter();
        items.any(|item| item.item == path && item.state == State::Create)
    };
    for path in [
        ".agents/skills/review",
        ".claude/skills/kleya-project",
        ".grok/skills/gone",
        ".codex/config.toml",
        ".codex/.gitignore",
        ".opencode/opencode.json",
        ".kiro/settings/mcp.json",
        ".agents/mcp_config.json",
        ".omp/mcp.json",
    ] {
        assert!(created(path), "{path}: {used:?}");
    }
    assert_eq!(project.git_status(), "");
    // Git knows them only as ignored.
    let ignored = Git::run(&project.root, &["status", "--porcelain", "--ignored"]);
    assert!(ignored.contains("!! .codex/"), "{ignored}");
    assert_eq!(project.status().report.items, []);
    let again = project.try_use(&one(), Options::default()).unwrap();
    assert_eq!(again.report.outcome, LibraryOutcome::Unchanged);

    project.install(&two());
    assert!(project.read(REVIEW).contains("two"));
    assert!(!project.root.join(".agents/skills/gone").exists());
    assert_eq!(project.git_status(), "");
    let used = project.remove();
    assert_eq!((used.kept_ignores, used.given_up), (vec![], vec![]));
    assert_eq!(project.snapshot(), before);
    project.assert_no_state();
    assert!(*seen.borrow() > 100);
    let nothing = project.try_remove(Options::default()).unwrap();
    assert_eq!(nothing.report.outcome, LibraryOutcome::Unchanged);
}

#[test]
fn a_directory_without_a_repository_can_have_a_set() {
    let project = Project::without_repository();
    project.install(&one());
    assert!(project.root.join(".codex/.gitignore").exists());
    project.remove();
    assert_eq!(project.snapshot(), BTreeMap::new());
}

#[test]
fn a_file_of_the_project_is_never_changed() {
    let project = Project::new();
    for (path, item) in [
        (".codex/config.toml", ".codex/config.toml"),
        (".opencode/opencode.jsonc", ".opencode/opencode.jsonc"),
        (".codex/.gitignore", ".codex/.gitignore"),
        (".agents/skills/review/notes", ".agents/skills/review"),
    ] {
        project.write(path, "mine\n");
        let refused = project.refused(&one());
        let exists = (item.to_owned(), Some(LibraryCause::Exists));
        assert!(refused.contains(&exists), "{path}: {refused:?}");
        fs::remove_dir_all(project.root.join(path.split('/').next().unwrap())).unwrap();
    }
    // A link of the repository could lead to any file of the operator.
    symlink(
        project.machine.home("elsewhere"),
        project.root.join(".codex"),
    )
    .unwrap();
    let refused = project.refused(&one());
    let path = (".codex/config.toml".to_owned(), Some(LibraryCause::Path));
    assert!(refused.contains(&path), "{refused:?}");
}

#[test]
fn a_file_that_kiro_can_ignore_is_named_after_an_edit() {
    let project = Project::new();
    project.install(&one());
    let status = || project.status().report;
    assert_eq!(status().loose_files, [""; 0]);
    let strict = project.read(KIRO);
    project.write(KIRO, &format!("// mine\n{strict}"));
    // OpenCode reads its own with a comment.
    let opencode = ".opencode/opencode.json";
    project.write(opencode, &format!("// mine\n{}", project.read(opencode)));
    let told = status();
    assert_eq!(told.loose_files, [KIRO]);
    let modified = [(KIRO, State::Modified), (opencode, State::Modified)];
    assert_eq!(states(&told), modified);
    // What no engine reads is not named, nor what belongs to the repository now.
    project.write(KIRO, "{");
    assert_eq!(status().loose_files, [""; 0]);
    project.write(KIRO, "// ours\n{}\n");
    assert_eq!(status().loose_files, [KIRO]);
    Git::run(&project.root, &["add", "-f", KIRO]);
    assert_eq!(status().loose_files, [""; 0]);
}

#[test]
fn an_edited_file_goes_only_with_force() {
    let project = Project::new();
    let before = project.snapshot();
    project.install(&one());
    project.write(".codex/config.toml", "mine\n");
    let modified = [(".codex/config.toml", State::Modified)];
    assert_eq!(states(&project.status().report), modified);
    let refused = project.try_remove(Options::default()).unwrap();
    assert_eq!(refused.report.outcome, LibraryOutcome::Refused);
    let used = project.try_remove(FORCE).unwrap();
    assert_eq!(used.report.outcome, LibraryOutcome::Changed);
    assert_eq!(project.snapshot(), before);

    // `git clean -x` takes everything.
    project.install(&one());
    let whole = project.snapshot();
    Git::run(&project.root, &["clean", "-fdxq"]);
    let missing = project.status().report;
    assert!(missing
        .items
        .iter()
        .all(|item| item.state == State::Missing));
    assert!(missing.items_total > 10);
    let refused = project.try_use(&one(), Options::default()).unwrap();
    assert_eq!(refused.report.outcome, LibraryOutcome::Refused);
    project.try_use(&one(), FORCE).unwrap();
    assert_eq!(project.snapshot(), whole);
    assert_eq!(project.git_status(), "");
}

#[test]
fn an_ignore_file_that_hides_itself_gets_lines_and_loses_them() {
    // As OpenCode writes it, without a newline at the end.
    for text in ["node_modules\npackage.json\n.gitignore", "*\n"] {
        let project = Project::new();
        project.write(OPENCODE_IGNORE, text);
        project.install(&one());
        assert!(project.read(OPENCODE_IGNORE).starts_with(text));
        assert!(project.read(OPENCODE_IGNORE).contains("/opencode.json\n"));
        assert_eq!(project.git_status(), "");
        assert_eq!(project.status().report.items, []);
        project.install(&two());
        assert_eq!(project.read(OPENCODE_IGNORE).matches("begin").count(), 1);

        // The operator adds a line of their own, and somebody takes out those of Kleya.
        let whole = project.read(OPENCODE_IGNORE);
        project.write(OPENCODE_IGNORE, &format!("{whole}mine\n"));
        assert_eq!(project.status().report.items, []);
        project.write(OPENCODE_IGNORE, text);
        let missing = [(OPENCODE_IGNORE, State::Missing)];
        assert_eq!(states(&project.status().report), missing);
        project.try_use(&two(), FORCE).unwrap();
        assert_eq!(project.read(OPENCODE_IGNORE), whole);
        project.remove();
        assert_eq!(project.read(OPENCODE_IGNORE), text);
    }
    let project = Project::new();
    project.write(OPENCODE_IGNORE, &format!("*\n{}", "x".repeat(65_536)));
    let size = (OPENCODE_IGNORE.to_owned(), Some(LibraryCause::Size));
    assert_eq!(project.refused(&one()), [size]);
}

#[test]
fn what_opencode_and_scripts_leave_stays_hidden() {
    let project = Project::new();
    project.install(&one());
    project.write(".opencode/package.json", "{}");
    project.write(".opencode/node_modules/a/b", "x");
    project.write(".agents/skills/review/bin/__pycache__/run.pyc", "x");
    project.write(".claude/skills/mine/SKILL.md", "x");
    assert_eq!(project.git_status(), "?? .claude/skills/mine/SKILL.md\n");
    let used = project.remove();
    let kept = [".agents/skills/review", ".opencode"].map(|path| project.root.join(path));
    assert_eq!(used.kept_ignores, kept);
    assert_eq!(project.git_status(), "?? .claude/skills/mine/SKILL.md\n");
    // It is no conflict for the next one, nor for a change to another Library and back.
    project.install(&one());
    project.install(&for_all(
        "small",
        &[("fresh", "x")],
        "https://example.com/3",
    ));
    assert_eq!(project.git_status(), "?? .claude/skills/mine/SKILL.md\n");
    project.install(&one());
    assert_eq!(project.status().report.items, []);
    fs::remove_dir_all(project.root.join(".agents/skills/review/bin/__pycache__")).unwrap();
    fs::remove_dir_all(project.root.join(".opencode/node_modules")).unwrap();
    fs::remove_file(project.root.join(".opencode/package.json")).unwrap();
    assert_eq!(project.remove().kept_ignores, NO_PATH);
    assert!(!project.root.join(".agents/skills/review").exists());
    // These were there before the last set, and are empty now.
    for path in [".agents/skills", ".opencode"] {
        assert_eq!(fs::read_dir(project.root.join(path)).unwrap().count(), 0);
    }
}

const NO_PATH: [PathBuf; 0] = [];

#[test]
fn a_path_of_the_repository_is_refused_and_later_given_up() {
    let project = Project::new();
    let ever = BTreeSet::from([".agents/skills/review".to_owned()]);
    let used = project.try_use_with(&one(), None, FORCE, &ever).unwrap();
    assert_eq!(used.report.outcome, LibraryOutcome::Refused);
    assert_eq!(used.report.items[0].cause, Some(LibraryCause::Tracked));
    project.assert_no_state();

    project.install(&one());
    // Another branch has two of the files. Git replaces an ignored file without a word.
    Git::run(&project.root, &["switch", "-q", "-c", "other"]);
    for path in [REVIEW, ".codex/config.toml"] {
        let ours = project.read(path);
        project.write(path, "theirs\n");
        Git::run(&project.root, &["add", "--force", path]);
        Git::run(&project.root, &["commit", "-q", "-m", "x"]);
        project.write(path, &ours);
    }
    let tracked = [
        (".agents/skills/review", State::Conflict),
        (".codex/config.toml", State::Conflict),
    ];
    assert_eq!(states(&project.status().report), tracked);
    // The file is still the one of Kleya, and goes.
    Git::run(
        &project.root,
        &["checkout", "-q", "--", ".codex/config.toml"],
    );
    assert_eq!(states(&project.status().report), tracked);
    let used = project.remove();
    assert_eq!(used.given_up, [project.root.join(".codex/config.toml")]);
    assert_eq!(project.read(".codex/config.toml"), "theirs\n");
    assert_eq!(project.git_status(), format!(" D {REVIEW}\n"));
    assert!(!project.root.join(".codex/.gitignore").exists());
    assert!(!project.root.join(".agents").exists());
    project.assert_no_state();
}

#[test]
fn a_change_is_undone_if_a_program_tracks_a_file_meanwhile() {
    let mut project = Project::new();
    let before = project.snapshot();
    let (root, is_done) = (project.root.clone(), RefCell::new(false));
    project.machine.node.hook = Some(Rc::new(move |step, path| {
        if step == Step::RemoveDirectory || path != ".omp/mcp.json" || step != Step::Prepare {
            return Ok(());
        }
        if !is_done.replace(true) {
            Git::run(&root, &["add", "--force", ".codex/config.toml"]);
        }
        Ok(())
    }));
    let error = project.try_use(&one(), Options::default()).unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("git rm --cached -r .codex/config.toml"),
        "{text}"
    );
    assert!(text.contains("the earlier state is back"), "{text}");
    assert_eq!(project.snapshot(), before);
    project.assert_no_state();
}

#[test]
fn servers_of_the_team_are_not_hidden() {
    let refused = |path: &str, text: &str, harness: HarnessId| {
        let project = Project::new();
        project.write(path, text);
        let harnesses = [harness];
        let used = project.try_use_with(&one(), Some(&harnesses), FORCE, &BTreeSet::new());
        let items = used.unwrap().report.items.into_iter();
        let conflicts = items.filter(|item| item.state == State::Conflict);
        let conflicts = conflicts.map(|item| (item.item, item.cause.unwrap()));
        conflicts.collect::<Vec<_>>()
    };
    let json = r#"{"mcpServers": {"docs": {"url": "https://example.com"}, "x": {}}}"#;
    for (path, text, harness, key) in [
        (".mcp.json", json, HarnessId::Grok, "mcpServers"),
        ("mcp.json", json, HarnessId::Omp, "mcpServers"),
        (
            ".codex/config.toml",
            "[mcp_servers.docs]\r\nurl='a'\n",
            HarnessId::Omp,
            "mcp_servers",
        ),
        (
            "opencode.json",
            "{/* a */ \"mcp\": {\"docs\": {},},}",
            HarnessId::Opencode,
            "mcp",
        ),
        (
            "opencode.jsonc",
            "{\"mcp\": {\"servers\": {\"docs\": {}}}}",
            HarnessId::Opencode,
            "mcp.servers",
        ),
    ] {
        let expected = (format!("{path}#{key}.docs"), LibraryCause::Exists);
        assert_eq!(refused(path, text, harness), [expected]);
    }
    // Claude Code loads both.
    assert_eq!(refused(".mcp.json", json, HarnessId::ClaudeCode), []);
    let other = r#"{"mcpServers": {"other": {}}}"#;
    assert_eq!(refused(".mcp.json", other, HarnessId::Grok), []);
    let broken = (".mcp.json".to_owned(), LibraryCause::Syntax);
    assert_eq!(refused(".mcp.json", "{", HarnessId::Grok), [broken]);
}

#[test]
fn a_skill_that_claude_code_would_not_use_is_refused() {
    let project = Project::new();
    let theirs = ".claude/skills/review/SKILL.md";
    project.machine.node.write(theirs, "mine");
    let hidden = (
        ".claude/skills/review".to_owned(),
        Some(LibraryCause::Hidden),
    );
    assert_eq!(project.refused(&one()), [hidden]);
    // The other harnesses do not mind.
    let codex = [HarnessId::Codex];
    let used = project.try_use_with(&one(), Some(&codex), Options::default(), &BTreeSet::new());
    assert_eq!(used.unwrap().report.outcome, LibraryOutcome::Changed);
    project.remove();

    // The same Library for the user is no reason, and another one later is.
    fs::remove_dir_all(project.machine.home(".claude")).unwrap();
    project.machine.install(&one());
    project.install(&one());
    assert_eq!(project.status().report.items, []);
    project.machine.install(&two());
    let conflict = [(".claude/skills/review", State::Conflict)];
    assert_eq!(states(&project.status().report), conflict);
    // Two sets, and each goes alone.
    project.remove();
    assert_eq!(project.machine.status().report.items, []);
    project.machine.remove();
    project.assert_no_state();
}

#[test]
fn a_set_goes_with_its_project_and_not_with_a_copy_or_a_new_one() {
    let mut project = Project::new();
    project.install(&one());
    let (old, new) = (project.root.clone(), project.machine.home("moved"));
    let home = project.machine.home("").canonicalize().unwrap();
    let new = home.join(new.file_name().unwrap());
    let find = |root: &Path| Projects::new(&home, home.join(".config/kleya/in-use")).find(root);
    let state = find(&old).unwrap();
    assert!(state.is_some());

    let copied = Command::new("cp").arg("-a").args([&old, &new]).status();
    assert!(copied.unwrap().success());
    assert_eq!(find(&new).unwrap(), None);
    project.root.clone_from(&new);
    let refused = project.try_use(&one(), Options::default()).unwrap().report;
    assert_eq!(refused.outcome, LibraryOutcome::Refused);
    assert_eq!(refused.items[0].cause, Some(LibraryCause::Exists));
    fs::remove_dir_all(&new).unwrap();

    fs::rename(&old, &new).unwrap();
    assert_eq!(find(&new).unwrap(), state);
    // Not if somebody has changed it on the way.
    let text = fs::read_to_string(new.join(REVIEW)).unwrap();
    fs::write(new.join(REVIEW), "other").unwrap();
    assert_eq!(find(&new).unwrap(), None);
    fs::write(new.join(REVIEW), text).unwrap();
    // Nor if there is still something at the old path.
    fs::create_dir(&old).unwrap();
    assert_eq!(find(&new).unwrap(), None);
    fs::remove_dir(&old).unwrap();
    assert_eq!(project.status().report.items, []);
    let known = Projects::new(&home, home.join(".config/kleya/in-use")).list();
    assert_eq!(known.unwrap()[0].path.as_ref(), Some(&new));
    // A new project at the old path has nothing to do with it.
    fs::create_dir(&old).unwrap();
    assert_eq!(find(&old).unwrap(), None);

    // Another one takes the place of this one.
    fs::remove_dir_all(&new).unwrap();
    let projects = Projects::new(&home, home.join(".config/kleya/in-use"));
    assert_eq!(projects.gone(&new).unwrap(), Vec::from_iter(state.clone()));
    fs::create_dir(&new).unwrap();
    if fs::metadata(&new).unwrap().created().is_ok() {
        assert_eq!(find(&new).unwrap(), None);
        assert_eq!(projects.gone(&new).unwrap(), Vec::from_iter(state.clone()));
    }
    assert_eq!(projects.gone(&old).unwrap(), NO_PATH);
    projects.forget(&state.unwrap()).unwrap();
    project.assert_no_state();
}

#[test]
fn a_project_that_was_put_back_from_a_copy_keeps_its_set() {
    let project = Project::new();
    project.install(&one());
    let copy = project.machine.home("copy");
    let copied = Command::new("cp")
        .arg("-a")
        .args([&project.root, &copy])
        .status();
    assert!(copied.unwrap().success());
    fs::remove_dir_all(&project.root).unwrap();
    fs::rename(&copy, &project.root).unwrap();
    project.write(".codex/config.toml", "mine\n");
    let modified = [(".codex/config.toml", State::Modified)];
    assert_eq!(states(&project.status().report), modified);
}

#[test]
fn the_number_of_projects_is_bounded() {
    use node_core::library::limits::LIBRARY_PROJECTS_MAX;
    let home = tempfile::tempdir().unwrap();
    let all = home.path().join("in-use");
    let projects = Projects::new(home.path(), all.clone());
    for count in 0..LIBRARY_PROJECTS_MAX {
        assert!(projects.new_state("ab").is_ok(), "{count}");
        let state = all.join(format!("projects/{count}"));
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("project.json"), "damaged").unwrap();
    }
    let error = projects.new_state("ab").unwrap_err().to_string();
    assert!(error.contains("status --here"), "{error}");
    assert!(projects
        .list()
        .unwrap()
        .iter()
        .all(|known| known.path.is_none()));
}
