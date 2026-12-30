//! The set of an operator, whose files come back as they were.

use super::*;
use crate::tree::Step;
use std::{
    cell::Cell, collections::BTreeMap, ffi::OsString, os::unix::fs::MetadataExt as _, rc::Rc,
};

pub(super) const GROK: &str = ".grok/config.toml";
pub(super) const KIRO: &str = ".kiro/settings/mcp.json";
/// Settings that a merge spreads over several lines, and one without a last newline.
const ONE_LINE: &str = "{\"mcpServers\":{\"mine\":{\"command\":\"x\"}},\"a\":1}";
const NO_NEWLINE: &str = "model = \"x\"";

pub(super) const NO_PATH: [PathBuf; 0] = [];

/// The machine of an operator.
pub(super) struct Machine {
    pub(super) node: Node,
    pub(super) variables: BTreeMap<String, OsString>,
    pub(super) spaces: Vec<PathBuf>,
    cannot_exchange: bool,
}

impl Machine {
    pub(super) fn new() -> Self {
        Self {
            node: Node::new(),
            variables: BTreeMap::new(),
            spaces: Vec::new(),
            cannot_exchange: false,
        }
    }

    /// A machine with settings of every kind of file.
    pub(super) fn with_settings() -> Self {
        let machine = Self::new();
        for (path, text) in [
            (CODEX, CODEX_TEXT),
            (OPENCODE, OPENCODE_TEXT),
            (GROK, NO_NEWLINE),
            (KIRO, ONE_LINE),
            (OMP, "\u{feff}{}"),
            (".gemini/config/mcp_config.json", "{\"mcpServers\": {}}\r\n"),
        ] {
            machine.node.write(path, text);
        }
        // OMP needs a file without a byte order mark.
        machine.node.write(OMP, "{ }");
        fs::set_permissions(machine.home(CODEX), Permissions::from_mode(0o640)).unwrap();
        machine
    }

    pub(super) fn home(&self, path: &str) -> PathBuf {
        self.node.home(path)
    }

    /// The same file as a report names it: the temporary directory of macOS is behind a link.
    pub(super) fn real(&self, path: &str) -> PathBuf {
        self.home(path).canonicalize().unwrap()
    }

    pub(super) fn state(&self) -> PathBuf {
        self.home(".config/kleya/in-use/user")
    }

    pub(super) fn with<T>(&self, run: impl FnOnce(&mut UserSet<'_>, &Surroundings<'_>) -> T) -> T {
        let home = self.node.root.path().join("home");
        let state = self.state();
        let is_in_space = |path: &Path| self.spaces.iter().any(|space| path.starts_with(space));
        let around = Surroundings {
            variables: &self.variables,
            is_in_space: &is_in_space,
            search_path: "/bin:/usr/bin",
        };
        let mut set = UserSet::open(&home, &state, &around).unwrap();
        set.set_hook(self.node.hook.as_ref(), self.cannot_exchange);
        run(&mut set, &around)
    }

    pub(super) fn try_use(
        &self,
        library: &Library,
        follow_links: bool,
        options: Options,
    ) -> Result<Used> {
        let request = Request {
            library,
            source: Path::new("/libraries/team"),
            harnesses: None,
            follow_links,
            grants: None,
            options,
        };
        self.with(|set, around| set.install(request, around, &|| Ok(())))
    }

    pub(super) fn install(&self, library: &Library) -> Used {
        let used = self.try_use(library, false, Options::default()).unwrap();
        used.report.validate().unwrap();
        assert_eq!(used.report.outcome, LibraryOutcome::Changed, "{used:?}");
        used
    }

    pub(super) fn refused(
        &self,
        library: &Library,
        follow_links: bool,
    ) -> Vec<(String, Option<LibraryCause>)> {
        let before = self.snapshot();
        let mut all = Vec::new();
        for options in [Options::default(), FORCE, DRY_RUN] {
            let used = self.try_use(library, follow_links, options).unwrap();
            used.report.validate().unwrap();
            assert_eq!(used.report.outcome, LibraryOutcome::Refused, "{used:?}");
            let items = used.report.items.into_iter();
            all.push(
                items
                    .map(|item| (item.item, item.cause))
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(self.snapshot(), before);
        assert_eq!(all[0], all[1]);
        assert_eq!(all[0], all[2]);
        all.remove(0)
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
    pub(super) fn try_status(&self) -> Result<Used> {
        self.with(|set, around| UserSet::status(set, around))
    }

    pub(super) fn status(&self) -> Used {
        let used = self.try_status().unwrap();
        used.report.validate().unwrap();
        used
    }

    /// Every file of the user, without those of Kleya.
    pub(super) fn snapshot(&self) -> BTreeMap<String, (u32, String)> {
        let mut found = self.node.snapshot();
        found.retain(|path, _| !path.starts_with(".config/kleya") && path != ".config");
        found
    }

    /// The names in the directory for copies.
    fn originals(&self) -> usize {
        fs::read_dir(self.state().join("originals")).map_or(0, Iterator::count)
    }
}

/// A Library for every harness.
pub(super) fn for_all(name: &str, skills: &[(&str, &str)], url: &str) -> Library {
    let all = HarnessId::ALL.map(HarnessId::as_str);
    let servers = json!({ "docs": { "url": url }, "local": { "command": "sh" } });
    library_for(json!(all), name, skills, servers)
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
fn everything_comes_back_as_it_was() {
    let machine = Machine::with_settings();
    let before = machine.snapshot();
    let planned = machine.try_use(&one(), false, DRY_RUN).unwrap();
    assert_eq!(planned.report.outcome, LibraryOutcome::Planned);
    // Not even a directory of Kleya is there.
    assert!(!machine.home(".config/kleya").exists());
    assert_eq!(machine.snapshot(), before);

    let used = machine.install(&one());
    assert_eq!(used.report.items, planned.report.items);
    let state = machine.home(".config/kleya/in-use");
    assert_eq!(fs::read_to_string(state.join(".gitignore")).unwrap(), "*\n");
    for path in ["", "user", "user/originals"] {
        assert_eq!(
            fs::metadata(state.join(path)).unwrap().mode() & 0o777,
            0o700
        );
    }
    // One of them exists for each file that did.
    assert_eq!(machine.originals(), 6);
    for copy in fs::read_dir(state.join("user/originals")).unwrap() {
        assert_eq!(copy.unwrap().metadata().unwrap().mode() & 0o777, 0o600);
    }
    let after = machine.snapshot();
    assert_eq!(after[CODEX].0, 0o640);
    assert!(after[KIRO].1.contains("example.com/1") && after[KIRO].1.contains("mine"));
    assert_eq!(machine.status().report.items, []);
    let again = machine.try_use(&one(), false, Options::default()).unwrap();
    assert_eq!(again.report.outcome, LibraryOutcome::Unchanged);

    let used = machine.install(&two());
    assert!(used.outdated.is_empty(), "{used:?}");
    assert_eq!(
        (machine.originals(), machine.status().report.items),
        (6, vec![])
    );
    let removed = machine.remove();
    assert!(removed.outdated.is_empty(), "{removed:?}");
    assert_eq!(machine.snapshot(), before);
    // Nothing of Kleya is left either.
    assert!(!state.exists());
    let none = machine.try_remove(Options::default()).unwrap();
    assert_eq!(none.report.outcome, LibraryOutcome::Unchanged);
    assert_eq!(machine.status().report.name, None);
    assert!(!state.exists());
}

#[test]
fn nothing_is_left_on_a_machine_without_harnesses() {
    let machine = Machine::new();
    let before = machine.snapshot();
    machine.install(&one());
    assert_eq!(machine.originals(), 0);
    machine.install(&two());
    machine.remove();
    assert_eq!(machine.snapshot(), before);
}

#[test]
fn what_a_harness_changed_meanwhile_stays() {
    let machine = Machine::with_settings();
    let before = machine.snapshot();
    machine.install(&one());
    machine.node.replace(KIRO, "\"a\"", "\"b\"");
    assert_eq!(machine.status().report.items, []);
    let used = machine.install(&two());
    assert_eq!(used.outdated, [machine.real(KIRO)]);
    assert_eq!(machine.originals(), 5);
    // It is said when it happens, and not again.
    let removed = machine.remove();
    assert_eq!(removed.outdated, NO_PATH);
    let text = machine.node.read(KIRO);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        value,
        json!({ "mcpServers": { "mine": { "command": "x" } }, "b": 1 })
    );
    let mut after = machine.snapshot();
    after.insert(KIRO.into(), before[KIRO].clone());
    assert_eq!(after, before);

    // Also between the last change and the end.
    let machine = Machine::with_settings();
    machine.install(&one());
    machine
        .node
        .replace(CODEX, "model = \"x\"", "model = \"y\"");
    assert_eq!(machine.remove().outdated, [machine.real(CODEX)]);
    assert_eq!(
        machine.node.read(CODEX),
        CODEX_TEXT.replace("\"x\"", "\"y\"")
    );
}

#[test]
fn an_original_follows_a_file_with_another_name() {
    let machine = Machine::with_settings();
    machine.install(&one());
    let other = ".config/opencode/opencode.json";
    fs::rename(machine.home(OPENCODE), machine.home(other)).unwrap();
    assert_eq!(machine.status().report.items, []);
    machine.install(&two());
    assert_eq!(machine.remove().outdated, NO_PATH);
    assert_eq!(machine.node.read(other), OPENCODE_TEXT);
}

#[test]
fn a_file_keeps_its_attributes() {
    use rustix::fs::{getxattr, setxattr, XattrFlags};
    let machine = Machine::with_settings();
    let value = b"kept\0\xff";
    let config = machine.home(CODEX);
    setxattr(&config, "user.kleya-test", value, XattrFlags::empty()).unwrap();
    let group = fs::metadata(&config).unwrap().gid();
    let is_kept = || {
        let mut buffer = [0; 16];
        let length = getxattr(&config, "user.kleya-test", &mut buffer).unwrap();
        let found = fs::metadata(&config).unwrap();
        assert_eq!((found.mode() & 0o777, found.gid()), (0o640, group));
        assert_eq!(&buffer[..length], value);
    };
    machine.install(&one());
    is_kept();
    machine.install(&two());
    is_kept();
    machine.remove();
    is_kept();
}

#[test]
fn a_file_with_a_second_name_is_refused() {
    let machine = Machine::with_settings();
    fs::hard_link(machine.home(CODEX), machine.home("dotfile")).unwrap();
    let conflict = (CODEX.to_owned(), Some(LibraryCause::Path));
    assert_eq!(machine.refused(&one(), false), [conflict]);
    fs::remove_file(machine.home("dotfile")).unwrap();
    machine.install(&one());
}

#[test]
fn a_directory_with_the_name_of_a_skill_is_refused_if_it_is_not_a_cache() {
    let review = ".agents/skills/review";
    let taken = |prepare: fn(&Path)| {
        let machine = Machine::new();
        prepare(&machine.home(review));
        let is_refused = machine
            .try_use(&one(), false, FORCE)
            .unwrap()
            .report
            .outcome
            == LibraryOutcome::Refused;
        if is_refused {
            let conflict = (review.to_owned(), Some(LibraryCause::Exists));
            assert_eq!(machine.refused(&one(), false), [conflict]);
        }
        is_refused
    };
    let cache = |at: &Path| {
        fs::create_dir_all(at.join("scripts/__pycache__")).unwrap();
        fs::write(at.join("scripts/__pycache__/a.pyc"), "x").unwrap();
    };
    assert!(!taken(cache));
    assert!(taken(|at| fs::create_dir_all(at).unwrap()));
    assert!(taken(|at| fs::create_dir_all(at.join("scripts")).unwrap()));
    assert!(taken(|at| {
        fs::create_dir_all(at.join("__pycache__")).unwrap();
        fs::write(at.join("notes.md"), "mine").unwrap();
    }));
    assert!(taken(|at| {
        fs::create_dir_all(at).unwrap();
        fs::write(at.join("__pycache__"), "mine").unwrap();
    }));
    // A Node only looks at the files.
    let node = Node::new();
    fs::create_dir_all(node.home(review)).unwrap();
    assert_eq!(node.attach(&first()).outcome, LibraryOutcome::Changed);

    // What a script leaves stops neither a change and back nor a use after the end.
    let machine = Machine::new();
    machine.install(&one());
    cache(&machine.home(".agents/skills/gone"));
    machine.install(&two());
    machine.install(&one());
    machine.remove();
    machine.install(&one());
}

#[test]
fn a_directory_that_a_cache_kept_goes_with_the_next_set() {
    let machine = Machine::new();
    machine.install(&one());
    let cache = machine.home(".agents/skills/review/bin/__pycache__");
    fs::create_dir(&cache).unwrap();
    machine.remove();
    assert!(cache.exists());
    machine.install(&one());
    fs::remove_dir(&cache).unwrap();
    machine.remove();
    // An empty one would be taken for a directory of the user, and stop the next use.
    assert!(!machine.home(".agents/skills/review").exists());
    machine.install(&one());
}

#[test]
fn a_plugin_of_the_user_is_not_replaced() {
    let machine = Machine::new();
    machine
        .node
        .write(".claude/skills/kleya-library/README.md", "mine");
    let conflict = (
        ".claude/skills/kleya-library".to_owned(),
        Some(LibraryCause::Exists),
    );
    assert_eq!(machine.refused(&one(), false), [conflict]);
}

#[test]
fn the_set_and_a_library_of_a_controller_stand_side_by_side() {
    let machine = Machine::with_settings();
    let node = &machine.node;
    let attached = library_for(
        json!(["codex"]),
        "attached",
        &[("other", "x")],
        json!({ "api": { "url": "https://example.com/api" } }),
    );
    let before = machine.snapshot();
    node.attach(&attached);
    machine.install(&one());
    node.detach(Options::default());
    assert_eq!(machine.status().report.items, []);
    node.attach(&attached);
    machine.remove();
    assert_eq!(node.status().items, []);
    node.detach(Options::default());
    let mut after = machine.snapshot();
    // The file was changed by another one, so only its values are the same.
    assert!(after[CODEX].1.starts_with(CODEX_TEXT));
    after.insert(CODEX.into(), before[CODEX].clone());
    // Each has left the directory to the other one, and it is empty.
    for path in [".agents/skills", ".agents"] {
        fs::remove_dir(machine.home(path)).unwrap();
        after.remove(path);
    }
    assert_eq!(after, before);

    // The same names exclude each other, whoever comes first.
    machine.install(&one());
    let same = node.try_attach(&one(), FORCE).unwrap();
    assert_eq!(same.outcome, LibraryOutcome::Refused);
    machine.remove();
    node.attach(&first());
    assert!(machine.refused(&one(), false).len() > 2);
}

#[test]
fn only_the_harnesses_of_the_last_use_have_the_set() {
    let machine = Machine::with_settings();
    let before = machine.snapshot();
    machine.install(&one());
    let library = one();
    let with = |harnesses: &[HarnessId]| {
        let request = Request {
            library: &library,
            source: Path::new("/libraries/team"),
            harnesses: Some(harnesses),
            follow_links: false,
            grants: None,
            options: Options::default(),
        };
        machine.with(|set, around| set.install(request, around, &|| Ok(())))
    };
    let used = with(&[HarnessId::Kiro, HarnessId::ClaudeCode]).unwrap();
    assert_eq!(used.harnesses, [HarnessId::ClaudeCode, HarnessId::Kiro]);
    // No harness that is left reads the shared directory.
    assert!(!machine.home(".agents").exists());
    let after = machine.snapshot();
    for path in [CODEX, OPENCODE, GROK, OMP] {
        assert_eq!(after[path], before[path], "{path}");
    }
    assert!(machine.home(".claude/skills/review/SKILL.md").exists());
    assert_eq!(machine.status().report.items, []);
    assert!(!machine.status().report.stale);
    machine.remove();
    assert_eq!(machine.snapshot(), before);

    let library = first();
    let refused = |harness| {
        let request = Request {
            library: &library,
            source: Path::new("/libraries/team"),
            harnesses: Some(&[harness][..]),
            follow_links: false,
            grants: None,
            options: Options::default(),
        };
        machine.with(|set, around| set.install(request, around, &|| Ok(())))
    };
    let error = refused(HarnessId::Kiro).unwrap_err().to_string();
    assert!(error.contains("is not for the harness 'kiro'"), "{error}");
}

#[test]
fn a_server_that_needs_a_credential_is_left_out() {
    let servers = json!({
        "docs": { "url": "https://example.com", "bearer": { "credential": "docs" } },
        "api": { "command": "sh", "env": { "API_TOKEN": { "credential": "api" } } },
        "open": { "command": "absent" },
    });
    let library = library("team", &[], servers);
    let machine = Machine::new();
    let used = machine.install(&library);
    let names = |used: &Used| {
        used.left_out
            .iter()
            .map(|one| one.server.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&used), ["api", "docs"]);
    let needed = used.report.credentials_needed.iter();
    let needed: Vec<_> = needed.map(ToString::to_string).collect();
    assert_eq!(
        needed,
        ["KLEYA_MCP_API__API_TOKEN", "KLEYA_MCP_DOCS__AUTHORIZATION"]
    );
    assert_eq!(used.report.missing_commands.len(), 1);
    let config = machine.node.read(CODEX);
    assert!(
        config.contains("open") && !config.contains("KLEYA_MCP"),
        "{config}"
    );
    let status = machine.status();
    assert_eq!(
        (names(&status), status.report.stale),
        (vec!["api".into(), "docs".into()], false)
    );
    assert_eq!(
        status.report.credentials_needed,
        used.report.credentials_needed
    );
}

#[test]
fn data_of_plugins_goes_with_the_set_only() {
    let machine = Machine::new();
    let data = ".config/kleya/in-use/user/library/data/deploy";
    machine.install(&with_plugin(false));
    fs::write(machine.home(data).join("work/kept"), "x").unwrap();
    machine.install(&two());
    assert!(machine.home(data).join("work/kept").exists());
    let items = |used: Used| {
        states(&used.report)
            .into_iter()
            .map(|(a, b)| (a.to_owned(), b))
            .collect::<Vec<_>>()
    };
    let removed = (data.to_owned(), State::Remove);
    assert!(items(machine.try_remove(DRY_RUN).unwrap()).contains(&removed));
    assert!(machine.home(data).join("work/kept").exists());
    assert!(items(machine.remove()).contains(&removed));
    assert!(!machine.home(data).exists());
}

#[test]
fn a_refusal_right_before_the_first_write_changes_nothing() {
    let machine = Machine::with_settings();
    let stop = || Err(Error::UserAborted);
    let library = one();
    let request = Request {
        library: &library,
        source: Path::new("/libraries/team"),
        harnesses: None,
        follow_links: false,
        grants: None,
        options: Options::default(),
    };
    let before = machine.snapshot();
    let stopped = machine.with(|set, around| set.install(request, around, &stop));
    assert!(matches!(stopped, Err(Error::UserAborted)));
    assert_eq!(machine.snapshot(), before);
    assert!(!machine.home(".config/kleya").exists());
    machine.install(&library);
    let before = machine.snapshot();
    let stopped = machine.with(|set, _| set.remove(Options::default(), &stop));
    assert!(matches!(stopped, Err(Error::UserAborted)));
    assert_eq!(machine.snapshot(), before);
}

/// Write `path` at the given steps of a change, as a harness that keeps running does.
fn write_at(
    machine: &mut Machine,
    path: &'static str,
    step: Step,
    times: usize,
) -> Rc<Cell<usize>> {
    let count = Rc::new(Cell::new(0));
    let (counted, file) = (Rc::clone(&count), machine.home(path));
    machine.node.hook = Some(Rc::new(move |now, at| {
        if now == step && at == path && counted.get() < times {
            counted.set(counted.get() + 1);
            let beside = file.with_extension("harness");
            let text = fs::read_to_string(&file).unwrap_or_default();
            // A harness knows nothing of the entries of Kleya, or everything that was there.
            fs::write(&beside, format!("# {}\n{text}", counted.get())).unwrap();
            fs::rename(&beside, &file).unwrap();
        }
        Ok(())
    }));
    count
}

#[test]
fn what_a_harness_writes_at_the_same_moment_is_kept() {
    for step in [Step::Look, Step::Replace, Step::Compare] {
        for is_removal in [false, true] {
            for times in [1, 3] {
                let context = format!("{step:?} {is_removal} {times}");
                let mut machine = Machine::with_settings();
                if is_removal {
                    machine.install(&one());
                }
                let count = write_at(&mut machine, CODEX, step, times);
                if is_removal {
                    machine.remove();
                } else {
                    machine.install(&one());
                }
                machine.node.hook = None;
                assert!(count.get() > 0, "{context}");
                let text = machine.node.read(CODEX);
                assert!(
                    text.contains(&format!("# {}\n", count.get())),
                    "{context}: {text}"
                );
                assert_eq!(
                    text.contains("example.com/1"),
                    !is_removal,
                    "{context}: {text}"
                );
                assert!(text.contains("model = \"x\" # keep"), "{context}: {text}");
                let left: Vec<_> = fs::read_dir(machine.home(".codex")).unwrap().collect();
                assert_eq!(left.len(), 1, "{context}");
                assert_eq!(machine.status().report.items, [], "{context}");
            }
        }
    }
}

#[test]
fn a_harness_that_never_stops_writing_wins() {
    for is_removal in [false, true] {
        let mut machine = Machine::with_settings();
        if is_removal {
            machine.install(&one());
        }
        let count = write_at(&mut machine, CODEX, Step::Replace, usize::MAX);
        let failed = if is_removal {
            machine.try_remove(Options::default())
        } else {
            machine.try_use(&one(), false, Options::default())
        };
        let failed = failed.unwrap_err().to_string();
        assert!(
            failed.contains("another program keeps changing"),
            "{failed}"
        );
        machine.node.hook = None;
        let last = format!("# {}\n", count.get());
        assert!(machine.node.read(CODEX).contains(&last));
        // The next command ends the change.
        assert_eq!(machine.status().report.items, []);
        assert!(machine.node.read(CODEX).contains(&last));
    }
}

#[test]
fn a_file_system_without_an_exchange_still_has_the_last_look() {
    let mut machine = Machine::with_settings();
    machine.cannot_exchange = true;
    let before = machine.snapshot();
    machine.install(&one());
    machine.install(&two());
    machine.remove();
    assert_eq!(machine.snapshot(), before);
    write_at(&mut machine, CODEX, Step::Look, 1);
    machine.install(&one());
    machine.node.hook = None;
    assert!(machine.node.read(CODEX).starts_with("# 1\n"));
}

#[test]
fn an_old_copy_that_a_harness_writes_back_is_merged_again() {
    for is_removal in [false, true] {
        let mut machine = Machine::with_settings();
        let before = machine.snapshot();
        if is_removal {
            machine.install(&one());
        }
        let copy = machine.node.read(CODEX);
        // The file of another harness is written after it.
        let (file, was_written) = (machine.home(CODEX), Cell::new(false));
        machine.node.hook = Some(Rc::new(move |step, path| {
            if step == Step::Prepare && path == KIRO && !was_written.replace(true) {
                fs::write(&file, &copy).unwrap();
            }
            Ok(())
        }));
        if is_removal {
            assert_eq!(machine.remove().outdated, NO_PATH);
        } else {
            assert_eq!(machine.install(&one()).outdated, NO_PATH);
        }
        machine.node.hook = None;
        assert_eq!(
            machine.node.read(CODEX).contains("example.com"),
            !is_removal
        );
        if !is_removal {
            machine.remove();
        }
        assert_eq!(machine.snapshot(), before);
    }
}

#[test]
fn a_file_that_a_checkout_brought_back_still_has_its_original() {
    let machine = Machine::with_settings();
    let before = machine.snapshot();
    machine.install(&one());
    machine.node.write(KIRO, ONE_LINE);
    let used = machine.try_use(&two(), false, FORCE).unwrap();
    assert_eq!(used.report.outcome, LibraryOutcome::Changed, "{used:?}");
    assert_eq!(used.outdated, NO_PATH);
    assert_eq!(machine.originals(), 6);
    assert!(machine.node.read(KIRO).contains("example.com/2"));
    machine.remove();
    assert_eq!(machine.snapshot(), before);
}

#[test]
fn a_damaged_state_directory_is_named_and_changes_nothing() {
    for name in ["library.json", "pending-library.json"] {
        let machine = Machine::with_settings();
        machine.install(&one());
        let before = machine.snapshot();
        fs::write(machine.state().join(name), "{").unwrap();
        for error in [
            machine.try_status().unwrap_err(),
            machine.try_remove(FORCE).unwrap_err(),
            machine.try_use(&two(), false, FORCE).unwrap_err(),
        ] {
            let text = error.to_string();
            assert!(text.contains(".config/kleya/in-use/user"), "{text}");
            assert!(text.contains("originals/"), "{text}");
        }
        assert_eq!(machine.snapshot(), before);
        assert_eq!(machine.originals(), 6);
    }
    // An exchange without a journal has ended.
    let machine = Machine::with_settings();
    let before = machine.snapshot();
    machine.install(&one());
    fs::write(machine.state().join("pending-exchange.json"), "{").unwrap();
    machine.install(&two());
    machine.remove();
    assert_eq!(machine.snapshot(), before);
}

#[test]
fn a_foreign_directory_among_the_copies_stops_nothing() {
    let machine = Machine::with_settings();
    let before = machine.snapshot();
    machine.install(&one());
    fs::create_dir_all(machine.state().join("originals/0/mine")).unwrap();
    assert_eq!(machine.status().report.items, []);
    machine.remove();
    assert_eq!(machine.snapshot(), before);
    // Every copy is gone all the same.
    assert_eq!(machine.originals(), 1);
}

#[test]
fn the_rest_of_a_stopped_removal_goes_with_the_next_one() {
    for left in [
        &[][..],
        &[".gitignore"],
        &[".gitignore", ".kleya-library.tmp"],
    ] {
        let machine = Machine::new();
        let all = machine.home(".config/kleya/in-use");
        fs::create_dir_all(&all).unwrap();
        for name in left {
            fs::write(all.join(name), "*\n").unwrap();
        }
        machine.try_remove(DRY_RUN).unwrap();
        assert!(all.exists());
        machine.try_remove(Options::default()).unwrap();
        assert!(!all.exists(), "{left:?}");
        // What somebody else has put there stays.
        fs::create_dir_all(&all).unwrap();
        fs::write(all.join("mine"), "x").unwrap();
        fs::write(all.join(".gitignore"), "*\n").unwrap();
        machine.try_remove(Options::default()).unwrap();
        assert!(all.join("mine").exists() && all.join(".gitignore").exists());
    }
}

#[test]
fn an_error_of_the_system_names_the_file() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let machine = Machine::with_settings();
    let before = machine.snapshot();
    let directory = machine.home(".codex");
    fs::set_permissions(&directory, Permissions::from_mode(0o500)).unwrap();
    let error = machine.try_use(&one(), false, Options::default());
    let error = error.unwrap_err().to_string();
    fs::set_permissions(&directory, Permissions::from_mode(0o700)).unwrap();
    assert!(error.contains(CODEX), "{error}");
    assert!(error.contains("the earlier state is back"), "{error}");
    let mut after = machine.snapshot();
    after.retain(|path, _| path != ".codex");
    let mut before = before;
    before.retain(|path, _| path != ".codex");
    assert_eq!(after, before);
}

#[test]
fn an_entry_that_somebody_changes_right_after_it_was_written_is_theirs() {
    let mut machine = Machine::with_settings();
    let (file, is_changed) = (machine.home(CODEX), Cell::new(false));
    machine.node.hook = Some(Rc::new(move |step, path| {
        // The file of Kiro comes after that of Codex.
        if step == Step::Look && path == KIRO && !is_changed.replace(true) {
            let text = fs::read_to_string(&file).unwrap();
            assert!(text.contains("example.com/1"));
            fs::write(&file, text.replace("example.com/1", "example.com/mine")).unwrap();
        }
        Ok(())
    }));
    machine.install(&one());
    machine.node.hook = None;
    assert!(machine.node.read(CODEX).contains("example.com/mine"));
    let items = machine.status().report.items;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].item, ".codex/config.toml#mcp_servers.docs");
}

#[test]
fn a_file_keeps_a_group_that_is_not_the_first_one_of_the_operator() {
    let machine = Machine::with_settings();
    let config = machine.home(CODEX);
    let own = fs::metadata(&config).unwrap().gid();
    let groups = rustix::process::getgroups().unwrap();
    let Some(other) = groups.iter().find(|group| group.as_raw() != own) else {
        eprintln!("skipped: this user is in one group only");
        return;
    };
    rustix::fs::chown(&config, None, Some(*other)).unwrap();
    assert_eq!(
        fs::metadata(&config).unwrap().gid(),
        other.as_raw(),
        "the volume of the temporary directory ignores owners, as external ones do on macOS: {}. \
         Set TMPDIR to a directory on another one, see CONTRIBUTING.md",
        std::env::temp_dir().display()
    );
    machine.install(&one());
    assert_eq!(fs::metadata(&config).unwrap().gid(), other.as_raw());
    machine.remove();
    assert_eq!(fs::metadata(&config).unwrap().gid(), other.as_raw());
}

/// A directory can give each new file an access list, which would open the settings to others.
#[cfg(target_os = "linux")]
#[test]
fn a_file_gets_no_access_list_that_it_did_not_have() {
    use rustix::fs::{getxattr, setxattr, XattrFlags};
    const VERSION: u32 = 2;
    const NOBODY: u32 = u32::MAX;
    let machine = Machine::with_settings();
    let mut list = VERSION.to_le_bytes().to_vec();
    // The owner, another user, the group, the mask and the rest.
    let entries = [
        (1, 7, NOBODY),
        (2, 7, 12345),
        (4, 0, NOBODY),
        (16, 7, NOBODY),
        (32, 0, NOBODY),
    ];
    for (tag, rights, id) in entries {
        list.extend(u16::to_le_bytes(tag));
        list.extend(u16::to_le_bytes(rights));
        list.extend(u32::to_le_bytes(id));
    }
    let directory = machine.home(".codex");
    let name = "system.posix_acl_default";
    if let Err(error) = setxattr(&directory, name, &list, XattrFlags::empty()) {
        assert!(crate::tree::is_unsupported(error), "{error}");
        eprintln!("skipped: the file system has no access lists");
        return;
    }
    let has_list = |path: &Path| getxattr(path, "system.posix_acl_access", &mut [0; 256]).is_ok();
    fs::write(directory.join("other"), "x").unwrap();
    assert!(has_list(&directory.join("other")));
    machine.install(&one());
    assert!(!has_list(&machine.home(CODEX)));
    machine.remove();
    assert!(!has_list(&machine.home(CODEX)));
}

#[test]
fn a_damaged_copy_is_never_written_back() {
    let machine = Machine::with_settings();
    machine.install(&one());
    for copy in fs::read_dir(machine.state().join("originals")).unwrap() {
        fs::write(copy.unwrap().path(), "damaged").unwrap();
    }
    assert_eq!(machine.remove().outdated.len(), 6);
    assert_eq!(machine.node.read(CODEX), CODEX_TEXT);
    let value: Value = serde_json::from_str(&machine.node.read(KIRO)).unwrap();
    assert_eq!(value, serde_json::from_str::<Value>(ONE_LINE).unwrap());
}

#[test]
fn no_state_is_kept_in_a_space() {
    let machine = Machine::new();
    let home = machine.node.root.path().join("home");
    let space = home.canonicalize().unwrap().join(".config");
    let around = Surroundings {
        variables: &machine.variables,
        is_in_space: &|path| path.starts_with(&space),
        search_path: "",
    };
    let state = machine.state();
    let error = UserSet::open(&home, &state, &around).err().unwrap();
    assert!(error.to_string().contains("Space"), "{error}");
    assert!(!state.exists());
}
