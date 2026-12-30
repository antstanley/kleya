//! The store on real directories, with programs and people that interfere.

mod conflicts;
mod harnesses;
mod interrupted;
mod permissions;
mod project;
mod project_interrupted;
mod reports;
mod run;
mod user;
mod user_interrupted;
mod user_links;

use super::{
    tree::{Hook, Step},
    *,
};
use kleya_core::Error;
use node_core::library::{
    assemble, limits::LIBRARY_CONFIG_BYTES_MAX, LibraryCause, LibraryFile,
    LibraryItemState as State, LibraryLabel, LibrarySources, LibraryTree,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, Permissions},
    os::unix::fs::{symlink, PermissionsExt as _},
    path::PathBuf,
};
use tempfile::TempDir;

const CODEX: &str = ".codex/config.toml";
const OPENCODE: &str = ".config/opencode/opencode.jsonc";
const OMP: &str = ".omp/agent/mcp.json";
const SKILL: &str = ".agents/skills/review/SKILL.md";
const FORCE: Options = Options {
    dry_run: false,
    force: true,
};
const DRY_RUN: Options = Options {
    dry_run: true,
    force: false,
};

const CODEX_TEXT: &str = "# mine\nmodel = \"x\" # keep\n\n[mcp_servers.mine]\ncommand = 'a'\n";
const OPENCODE_TEXT: &str = "{\n  // mine\n  \"theme\": \"dark\", // keep\n  \"mcp\": {}\n}\n";

struct Node {
    root: TempDir,
    hook: Option<Hook>,
    machine: Managed,
}

impl Node {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for directory in ["home", "home/.local"] {
            fs::create_dir(root.path().join(directory)).unwrap();
        }
        Self {
            root,
            hook: None,
            machine: Managed::default(),
        }
    }

    /// A Node whose user has configured two harnesses.
    fn with_settings() -> Self {
        let node = Self::new();
        node.write(CODEX, CODEX_TEXT);
        node.write(OPENCODE, OPENCODE_TEXT);
        fs::set_permissions(node.home(CODEX), Permissions::from_mode(0o644)).unwrap();
        node
    }

    fn home(&self, path: &str) -> PathBuf {
        self.root.path().join("home").join(path)
    }

    fn state(&self) -> PathBuf {
        self.home(".local/state")
    }

    fn write(&self, path: &str, text: &str) {
        fs::create_dir_all(self.home(path).parent().unwrap()).unwrap();
        fs::write(self.home(path), text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.home(path)).unwrap()
    }

    fn replace(&self, path: &str, from: &str, to: &str) {
        let text = self.read(path);
        assert!(text.contains(from), "{text}");
        fs::write(self.home(path), text.replace(from, to)).unwrap();
    }

    fn with<T>(&self, run: impl FnOnce(&LibraryStore<'_>) -> T) -> T {
        let (home, state) = (self.home(""), self.state());
        let home = PathBuf::from(home.to_str().unwrap().trim_end_matches('/'));
        let mut store = LibraryStore::open(&home, &state).unwrap();
        store.home.set_hook(self.hook.as_ref(), false);
        store.state.hook.clone_from(&self.hook);
        run(&store)
    }

    fn try_attach(&self, library: &Library, options: Options) -> Result<LibraryReport> {
        self.with(|store| store.attach(library, options, &self.machine, "/bin:/usr/bin"))
    }

    fn attach(&self, library: &Library) -> LibraryReport {
        checked(self.try_attach(library, Options::default()).unwrap())
    }

    fn detach(&self, options: Options) -> LibraryReport {
        checked(self.with(|store| store.detach(options)).unwrap())
    }

    fn status(&self) -> LibraryReport {
        checked(self.with(|store| store.status("/bin:/usr/bin")).unwrap())
    }

    /// Every file and directory of the user, with its mode, and without the state directory.
    fn snapshot(&self) -> BTreeMap<String, (u32, String)> {
        let mut found = BTreeMap::new();
        let mut open = vec![String::new()];
        while let Some(at) = open.pop() {
            for entry in fs::read_dir(self.home(&at)).unwrap() {
                let entry = entry.unwrap();
                let path = format!("{at}{}", entry.file_name().to_str().unwrap());
                let meta = fs::symlink_metadata(entry.path()).unwrap();
                let mut text = String::new();
                if path == ".local/state" {
                    continue;
                }
                if meta.is_dir() {
                    open.push(format!("{path}/"));
                } else if meta.is_file() {
                    let root = self.root.path().to_str().unwrap();
                    text = self.read(&path).replace(root, "<root>");
                }
                found.insert(path, (meta.permissions().mode() & 0o777, text));
            }
        }
        found
    }

    /// The names in the directory of stored contents.
    fn stored(&self) -> Vec<String> {
        let entries = fs::read_dir(self.state().join("library"))
            .into_iter()
            .flatten();
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

/// Call `check` for each step from the first one until it says that there are no more. Most of the
/// time is spent waiting for the disk, so several run at once.
fn for_every_step(check: impl Fn(usize) -> bool + Sync) {
    const WORKERS: usize = 6;
    std::thread::scope(|scope| {
        for worker in 0..WORKERS {
            let check = &check;
            scope.spawn(move || (worker..).step_by(WORKERS).find(|at| !check(*at)));
        }
    });
}

fn checked(report: LibraryReport) -> LibraryReport {
    report.validate().unwrap();
    report
}

fn states(report: &LibraryReport) -> Vec<(&str, State)> {
    report
        .items
        .iter()
        .map(|item| (item.item.as_str(), item.state))
        .collect()
}

fn tree(files: &[(&str, &str)]) -> LibraryTree {
    let files = files.iter().map(|(path, text)| {
        let file = LibraryFile {
            contents: (*text).into(),
            executable: text.starts_with("#!"),
        };
        ((*path).to_owned(), file)
    });
    files.collect()
}

fn skill(name: &str, body: &str) -> LibraryTree {
    let text = format!("---\nname: {name}\ndescription: d\n---\n{body}\n");
    tree(&[("SKILL.md", &text), ("bin/run", "#!/bin/sh\n")])
}

/// A Library with these skills and servers for each harness that has a file of its own.
#[allow(clippy::needless_pass_by_value)] // Called with `json!`.
fn library(name: &str, skills: &[(&str, &str)], servers: Value) -> Library {
    library_for(
        json!(["claude-code", "codex", "opencode"]),
        name,
        skills,
        servers,
    )
}

/// A Library for these harnesses.
#[allow(clippy::needless_pass_by_value)] // Called with `json!`.
fn library_for(harnesses: Value, name: &str, skills: &[(&str, &str)], servers: Value) -> Library {
    let mut sources = LibrarySources::default();
    let mut entries = serde_json::Map::new();
    for (skill_name, body) in skills {
        let label = LibraryLabel::new(*skill_name).unwrap();
        entries.insert((*skill_name).to_owned(), json!({ "path": skill_name }));
        sources.skills.insert(label, skill(skill_name, body));
    }
    let manifest = json!({
        "version": 1,
        "name": name,
        "harnesses": harnesses,
        "skills": entries,
        "mcp": servers,
    });
    assemble(&serde_json::from_value(manifest).unwrap(), sources)
        .unwrap()
        .0
}

fn first() -> Library {
    let servers = json!({
        "docs": { "url": "https://example.com/1", "headers": { "X-A": "1" } },
        "old": { "command": "sh" },
    });
    library("team", &[("review", "one"), ("gone", "one")], servers)
}

fn second() -> Library {
    let servers = json!({
        "docs": { "url": "https://example.com/2" },
        "new": { "command": "sh", "args": ["-c", "true"] },
    });
    library("other", &[("review", "two"), ("fresh", "two")], servers)
}

/// A Library with one plugin, whose server runs from the stored contents.
fn with_plugin(credential: bool) -> Library {
    let mcp = json!({
        "$schema": "https://agent-plugins.org/schemas/1.1.0/mcp.schema.json",
        "mcpServers": { "api": {
            "type": "stdio", "command": "./bin/serve", "cwd": "${PLUGIN_DATA}/work",
        } },
    });
    let plugin = r#"{"$schema": "https://agent-plugins.org/schemas/1.1.0/plugin.schema.json",
        "name": "deploy"}"#;
    let mut entry = json!({ "path": "deploy" });
    if credential {
        entry["mcp"] = json!({ "api": { "env": { "API_TOKEN": { "credential": "deploy" } } } });
    }
    let manifest = json!({ "version": 1, "name": "team", "plugins": { "deploy": entry } });
    let files = tree(&[
        ("plugin.json", plugin),
        ("mcp.json", &mcp.to_string()),
        ("bin/serve", "#!/bin/sh\n"),
    ]);
    let mut sources = LibrarySources::default();
    sources
        .plugins
        .insert(LibraryLabel::new("deploy").unwrap(), files);
    assemble(&serde_json::from_value(manifest).unwrap(), sources)
        .unwrap()
        .0
}

#[test]
fn attach_update_and_detach_leave_everything_else_as_it_was() {
    let node = Node::with_settings();
    let before = node.snapshot();
    let planned = checked(node.try_attach(&first(), DRY_RUN).unwrap());
    assert_eq!(planned.outcome, LibraryOutcome::Planned);
    assert_eq!((&planned.name, node.snapshot()), (&None, before.clone()));

    let report = node.attach(&first());
    assert_eq!(report.outcome, LibraryOutcome::Changed);
    assert_eq!(report.items, planned.items);
    assert_eq!(report.digest.as_ref(), Some(first().digest()));
    let expected = [
        ".agents/skills/gone",
        ".agents/skills/review",
        ".claude/skills/gone",
        ".claude/skills/kleya-library",
        ".claude/skills/review",
        ".codex/config.toml#mcp_servers.docs",
        ".codex/config.toml#mcp_servers.old",
        ".config/opencode/opencode.jsonc#mcp.servers.docs",
        ".config/opencode/opencode.jsonc#mcp.servers.old",
    ];
    assert_eq!(states(&report), expected.map(|item| (item, State::Create)));
    let after = node.snapshot();
    assert_eq!(after[SKILL].0, 0o600);
    assert_eq!(after[".agents/skills/review/bin/run"].0, 0o700);
    assert_eq!(after[".agents/skills"].0, 0o700);
    assert_eq!(after[CODEX].0, 0o644);
    assert!(after[CODEX].1.starts_with(CODEX_TEXT));

    let again = node.attach(&first());
    assert_eq!(
        (again.outcome, again.items.len()),
        (LibraryOutcome::Unchanged, 0)
    );
    let status = node.status();
    assert_eq!(
        (status.outcome, status.stale),
        (LibraryOutcome::Status, false)
    );
    assert_eq!((status.items.len(), node.snapshot()), (0, after));

    let update = node.attach(&second());
    assert_eq!(update.name.as_ref().unwrap().as_str(), "other");
    assert!(states(&update).contains(&(".agents/skills/gone", State::Remove)));
    assert!(states(&update).contains(&(".agents/skills/fresh", State::Create)));
    assert!(states(&update).contains(&(".agents/skills/review", State::Update)));
    assert!(states(&update).contains(&(".codex/config.toml#mcp_servers.docs", State::Update)));
    assert!(!node.home(".agents/skills/gone").exists());
    assert!(!node.read(CODEX).contains("http_headers"));
    assert_eq!(node.status().items, []);
    // The contents of the Library before are kept for servers that still run.
    let mut stored = [first(), second()].map(|library| library.digest().to_string());
    stored.sort();
    assert_eq!(node.stored(), stored);

    assert_eq!(node.detach(DRY_RUN).outcome, LibraryOutcome::Planned);
    let removed = node.detach(Options::default());
    assert_eq!(
        (removed.outcome, removed.digest),
        (LibraryOutcome::Changed, None)
    );
    assert_eq!((node.snapshot(), node.stored().len()), (before, 0));
    assert_eq!(
        node.detach(Options::default()).outcome,
        LibraryOutcome::Unchanged
    );
    assert_eq!(node.status().name, None);
}

#[test]
fn nothing_is_left_on_a_node_without_harnesses() {
    let node = Node::new();
    let before = node.snapshot();
    node.attach(&first());
    assert!(node.home(".config/opencode/opencode.json").exists());
    node.attach(&second());
    node.detach(Options::default());
    assert_eq!(node.snapshot(), before);
}

#[test]
fn what_others_add_stays() {
    let node = Node::new();
    node.attach(&first());
    node.write(".agents/skills/gone/cache/x.pyc", "x");
    node.write(".claude/settings.json", "{}");
    node.replace(
        CODEX,
        "[mcp_servers.docs]\n",
        "[mcp_servers.docs]\nenabled = false\n",
    );
    assert_eq!(node.status().items, []);
    node.attach(&second());
    assert!(node.home(".agents/skills/gone/cache/x.pyc").exists());
    assert!(node.read(CODEX).contains("enabled = false"));
    // A person takes the file over.
    let text = node.read(CODEX);
    node.write(CODEX, &format!("# mine\n{text}"));
    node.detach(Options::default());
    // With the empty line that was between two entries of Kleya.
    assert_eq!(node.read(CODEX), "# mine\n\n");
    assert_eq!(node.read(".claude/settings.json"), "{}");
    let left: Vec<_> = node.snapshot().into_keys().collect();
    let expected = [
        ".agents",
        ".agents/skills",
        ".agents/skills/gone",
        ".agents/skills/gone/cache",
        ".agents/skills/gone/cache/x.pyc",
        ".claude",
        ".claude/settings.json",
        ".codex",
        CODEX,
        ".local",
    ];
    assert_eq!(left, expected);
}

#[test]
fn a_plugin_runs_from_the_stored_contents_and_keeps_its_data() {
    let node = Node::new();
    let library = with_plugin(true);
    let report = node.attach(&library);
    assert_eq!(
        report.credentials_needed[0].as_str(),
        "KLEYA_MCP_API__API_TOKEN"
    );
    assert_eq!(report.missing_commands, []);
    let contents = node.state().join(format!("library/{}", library.digest()));
    let program = contents.join("plugins/deploy/bin/serve");
    assert_eq!(
        fs::metadata(&program).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let data = node.state().join("library/data/deploy/work");
    fs::write(data.join("kept"), "x").unwrap();
    node.attach(&with_plugin(false));
    assert!(data.join("kept").exists());

    // Programs that others have changed are drift, and are put back with consent only.
    node.attach(&library);
    fs::write(&program, "#!/bin/sh\necho other\n").unwrap();
    let item = format!(".local/state/library/{}", library.digest());
    assert_eq!(states(&node.status()), [(item.as_str(), State::Modified)]);
    assert_eq!(node.attach(&library).outcome, LibraryOutcome::Refused);
    let forced = node.try_attach(&library, FORCE).unwrap();
    assert_eq!(states(&forced), [(item.as_str(), State::Update)]);
    assert_eq!(fs::read_to_string(&program).unwrap(), "#!/bin/sh\n");
    fs::remove_dir_all(&contents).unwrap();
    assert_eq!(states(&node.status()), [(item.as_str(), State::Missing)]);
    assert_eq!(
        node.try_attach(&library, FORCE).unwrap().outcome,
        LibraryOutcome::Changed
    );

    // The data goes with the plugin.
    node.attach(&first());
    assert_eq!(
        fs::read_dir(node.state().join("library/data"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn a_command_is_looked_up_where_harnesses_look() {
    let node = Node::new();
    node.write("bin/tool", "#!/bin/sh\n");
    node.write("bin/plain", "x");
    fs::set_permissions(node.home("bin/tool"), Permissions::from_mode(0o755)).unwrap();
    let tool = node.home("bin/tool").to_str().unwrap().to_owned();
    let servers = json!({
        "found": { "command": "tool" },
        "absolute": { "command": tool },
        "not-executable": { "command": "plain" },
        "absent": { "command": "absent" },
        "absent-path": { "command": "/absent" },
        "remote": { "url": "https://example.com" },
    });
    let library = library("team", &[], servers);
    let missing = |path: &str| {
        let names = commands::missing(&library, Path::new("/"), path);
        names
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let path = format!("bin:.::{}", node.home("bin").display());
    assert_eq!(missing(&path), "absent absent-path not-executable");
    assert_eq!(missing("bin"), "absent absent-path found not-executable");
}

#[test]
fn a_record_of_another_adapter_is_stale() {
    let node = Node::new();
    node.attach(&first());
    let path = node.state().join("library.json");
    // As an earlier version would have written it, on the disk too.
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace("https://example.com/1", "https://example.com/0"),
    )
    .unwrap();
    node.replace(CODEX, "example.com/1", "example.com/0");
    node.replace(
        ".config/opencode/opencode.json",
        "example.com/1",
        "example.com/0",
    );
    let status = node.status();
    assert!(status.stale);
    let updated = node.attach(&first());
    assert_eq!(updated.outcome, LibraryOutcome::Changed);
    assert!(!node.status().stale);
}
