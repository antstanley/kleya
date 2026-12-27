use super::*;
use std::{cell::Cell, rc::Rc};
use tree::Step;

/// Attach, which must be refused because of one item and change nothing.
fn refused(
    node: &Node,
    library: &Library,
    options: Options,
) -> (String, State, Option<LibraryCause>) {
    let before = node.snapshot();
    let report = checked(node.try_attach(library, options).unwrap());
    assert_eq!(report.outcome, LibraryOutcome::Refused, "{report:?}");
    assert_eq!(node.snapshot(), before);
    let item = report.items.first().unwrap();
    (item.item.clone(), item.state, item.cause)
}

#[test]
fn what_kleya_did_not_write_is_never_replaced() {
    let entry = "[mcp_servers.docs]\nurl = \"mine\"\n";
    let rival = "{\"mcp\": {\"docs\": {\"type\": \"local\", \"command\": [\"x\"]}}}";
    for (path, text, item, cause) in [
        (SKILL, "mine", ".agents/skills/review", LibraryCause::Exists),
        (
            CODEX,
            entry,
            ".codex/config.toml#mcp_servers.docs",
            LibraryCause::Exists,
        ),
        (
            CODEX,
            "[mcp_servers]\ndocs = 1\n",
            ".codex/config.toml#mcp_servers.docs",
            LibraryCause::Exists,
        ),
        (CODEX, "a = 1\na = 2\n", CODEX, LibraryCause::Syntax),
        (CODEX, "a = 1\r\nb = 2\n", CODEX, LibraryCause::Layout),
        (CODEX, "mcp_servers = []\n", CODEX, LibraryCause::Shape),
        (OPENCODE, "{", OPENCODE, LibraryCause::Syntax),
        (
            OPENCODE,
            rival,
            ".config/opencode/opencode.jsonc#mcp.servers.docs",
            LibraryCause::Exists,
        ),
    ] {
        for options in [Options::default(), FORCE, DRY_RUN] {
            let node = Node::new();
            node.write(path, text);
            let conflict = (item.to_owned(), State::Conflict, Some(cause));
            assert_eq!(refused(&node, &first(), options), conflict, "{text}");
            assert_eq!(node.status().name, None);
            assert_eq!(node.stored(), [""; 0]);
        }
    }
    // Even an equal file is not Kleya's, or a detach would remove it.
    let node = Node::new();
    node.attach(&first());
    let text = node.read(SKILL);
    node.detach(Options::default());
    node.write(SKILL, &text);
    assert_eq!(refused(&node, &first(), FORCE).1, State::Conflict);
}

#[test]
fn both_names_of_a_configuration_file_are_ambiguous() {
    let node = Node::new();
    node.write(OPENCODE, "{}");
    node.attach(&first());
    let other = ".config/opencode/opencode.json";
    node.write(other, "{}");
    // A detach only needs the file that Kleya wrote into.
    assert_eq!(node.status().items, []);
    let conflict = (
        other.to_owned(),
        State::Conflict,
        Some(LibraryCause::Ambiguous),
    );
    assert_eq!(refused(&node, &second(), FORCE), conflict);
    node.detach(Options::default());
    assert_eq!(node.read(other), "{}");

    // The user gives the file its other name, and Kleya follows.
    fs::remove_file(node.home(other)).unwrap();
    node.attach(&first());
    fs::rename(node.home(OPENCODE), node.home(other)).unwrap();
    assert_eq!(node.status().items, []);
    node.attach(&second());
    assert!(node.read(other).contains("example.com/2"));
    node.detach(Options::default());
    assert!(!node.read(other).contains("example.com"));
}

#[test]
fn the_size_of_a_configuration_file_is_bounded() {
    let max = LIBRARY_CONFIG_BYTES_MAX;
    let added = {
        let node = Node::new();
        node.write(CODEX, "#\n");
        node.attach(&first());
        node.read(CODEX).len() - 2
    };
    for (size, fits) in [
        (max - added - 1, true),
        (max - added, true),
        (max - added + 1, false),
        (max, false),
        (max + 1, false),
    ] {
        let node = Node::new();
        node.write(CODEX, &("#".repeat(size - 1) + "\n"));
        if fits {
            node.attach(&first());
            node.detach(Options::default());
            assert_eq!(node.read(CODEX).len(), size);
        } else {
            let conflict = (CODEX.to_owned(), State::Conflict, Some(LibraryCause::Size));
            assert_eq!(refused(&node, &first(), FORCE), conflict);
        }
    }
}

#[test]
fn no_link_is_followed_anywhere() {
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("config.toml"), "a = 1\n").unwrap();
    for (link, item) in [
        (".agents", ".agents/skills/gone"),
        (".agents/skills", ".agents/skills/gone"),
        (".agents/skills/review", ".agents/skills/review"),
        (".claude", ".claude/skills/gone"),
        (".codex", CODEX),
        (
            ".config/opencode/opencode.json",
            ".config/opencode/opencode.json",
        ),
    ] {
        let node = Node::new();
        fs::create_dir_all(node.home(link).parent().unwrap()).unwrap();
        symlink(outside.path(), node.home(link)).unwrap();
        let conflict = (item.to_owned(), State::Conflict, Some(LibraryCause::Path));
        assert_eq!(refused(&node, &first(), FORCE), conflict, "{link}");
    }
    // A link that is put in place later is not followed by a removal either.
    let node = Node::new();
    node.attach(&first());
    let moved = outside.path().join("moved");
    fs::rename(node.home(".agents"), &moved).unwrap();
    symlink(&moved, node.home(".agents")).unwrap();
    for options in [Options::default(), FORCE] {
        assert_eq!(node.detach(options).outcome, LibraryOutcome::Refused);
    }
    assert!(moved.join("skills/review/SKILL.md").exists());
    fs::remove_file(node.home(".agents")).unwrap();
    assert_eq!(
        node.detach(Options::default()).outcome,
        LibraryOutcome::Changed
    );
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 2);

    // Neither is anything else than a regular file read or replaced.
    let node = Node::new();
    fs::create_dir_all(node.home(CODEX)).unwrap();
    assert_eq!(refused(&node, &first(), FORCE).2, Some(LibraryCause::Path));
    let pipe = Node::new();
    fs::create_dir_all(pipe.home(".codex")).unwrap();
    let mode = nix::sys::stat::Mode::S_IRWXU;
    nix::unistd::mkfifo(&pipe.home(CODEX), mode).unwrap();
    assert_eq!(refused(&pipe, &first(), FORCE).2, Some(LibraryCause::Path));
}

/// Its name, what somebody does, and the item and state that a status then has.
type Edit = (&'static str, fn(&Node), &'static str, State);

#[test]
fn a_changed_item_is_overwritten_with_consent_only() {
    let changes: [Edit; 5] = [
        (
            "edited",
            |node| node.write(SKILL, "mine"),
            ".agents/skills/review",
            State::Modified,
        ),
        (
            "mode",
            |node| fs::set_permissions(node.home(SKILL), Permissions::from_mode(0o644)).unwrap(),
            ".agents/skills/review",
            State::Modified,
        ),
        (
            "removed",
            |node| fs::remove_dir_all(node.home(".agents/skills/review")).unwrap(),
            ".agents/skills/review",
            State::Missing,
        ),
        (
            "entry",
            |node| node.replace(CODEX, "example.com/1", "example.com/mine"),
            ".codex/config.toml#mcp_servers.docs",
            State::Modified,
        ),
        (
            "file",
            |node| fs::write(node.home(CODEX), CODEX_TEXT).unwrap(),
            ".codex/config.toml#mcp_servers.docs",
            State::Missing,
        ),
    ];
    for (what, change, item, state) in changes {
        let node = Node::with_settings();
        node.attach(&first());
        change(&node);
        assert_eq!(states(&node.status())[0], (item, state), "{what}");
        assert_eq!(
            refused(&node, &first(), Options::default()).1,
            state,
            "{what}"
        );
        assert_eq!(refused(&node, &second(), DRY_RUN).1, state, "{what}");
        if state == State::Modified {
            let edited = node.snapshot();
            assert_eq!(
                node.detach(Options::default()).outcome,
                LibraryOutcome::Refused
            );
            assert_eq!(node.snapshot(), edited, "{what}");
        }
        let forced = node.try_attach(&second(), FORCE).unwrap();
        assert_eq!(
            forced.outcome,
            LibraryOutcome::Changed,
            "{what}: {forced:?}"
        );
        assert_eq!(node.status().items, [], "{what}");
        change_back(&node);
        // For a detach, only something changed needs consent, and not something that is gone.
        node.attach(&first());
        change(&node);
        let options = if state == State::Modified {
            FORCE
        } else {
            Options::default()
        };
        assert_eq!(
            node.detach(options).outcome,
            LibraryOutcome::Changed,
            "{what}"
        );
        let after = node.snapshot();
        assert_eq!(after[CODEX].1, CODEX_TEXT, "{what}");
        assert!(!after.contains_key(".agents"), "{what}: {after:?}");
    }
}

fn change_back(node: &Node) {
    assert_eq!(
        node.detach(Options::default()).outcome,
        LibraryOutcome::Changed
    );
}

#[test]
fn a_field_of_somebody_else_is_not_taken_over() {
    let node = Node::new();
    let bare = library(
        "team",
        &[],
        json!({ "docs": { "url": "https://example.com/1" } }),
    );
    node.attach(&bare);
    node.replace(
        CODEX,
        "[mcp_servers.docs]\n",
        "[mcp_servers.docs]\nhttp_headers = { A = \"1\" }\n",
    );
    assert_eq!(node.status().items, []);
    let conflict = refused(&node, &first(), FORCE);
    assert_eq!(conflict.2, Some(LibraryCause::Exists));
    assert_eq!(conflict.0, ".codex/config.toml#mcp_servers.docs");
}

#[test]
fn an_entry_that_became_something_else_is_modified() {
    let node = Node::new();
    node.attach(&first());
    node.write(
        CODEX,
        "[mcp_servers]\ndocs = 1\n[mcp_servers.old]\ncommand = \"sh\"\nargs = []\n",
    );
    let docs = ".codex/config.toml#mcp_servers.docs";
    assert_eq!(states(&node.status()), [(docs, State::Modified)]);
    node.try_attach(&first(), FORCE).unwrap();
    assert_eq!(node.status().items, []);
}

#[test]
fn machine_settings_and_the_library_refuse_each_other() {
    let document = |text: &str| RemoteMachine::parse(text.as_bytes()).unwrap();
    for (machine, item) in [
        (r#"{"version":1,"env":{"HOME":"/x"}}"#, "HOME"),
        (r#"{"version":1,"env":{"CODEX_HOME":"/x"}}"#, "CODEX_HOME"),
        (
            r#"{"version":1,"env":{"CLAUDE_CONFIG_DIR":"/x"}}"#,
            "CLAUDE_CONFIG_DIR",
        ),
        (
            r#"{"version":1,"env":{"XDG_CONFIG_HOME":"/x"}}"#,
            "XDG_CONFIG_HOME",
        ),
        (
            r#"{"version":1,"files":{".config/opencode/opencode.json":"{}"}}"#,
            ".config/opencode/opencode.json",
        ),
        (
            r#"{"version":1,"files":{".config/opencode/opencode.jsonc":"{}"}}"#,
            ".config/opencode/opencode.jsonc",
        ),
        (
            r#"{"version":1,"files":{".config/opencode":"x"}}"#,
            ".config/opencode",
        ),
        // The same file on a Mac.
        (
            r#"{"version":1,"files":{".config/OpenCode/opencode.JSON":"x"}}"#,
            ".config/OpenCode/opencode.JSON",
        ),
    ] {
        let mut node = Node::new();
        node.machine = document(machine);
        let conflict = (
            item.to_owned(),
            State::Conflict,
            Some(LibraryCause::Machine),
        );
        assert_eq!(refused(&node, &first(), FORCE), conflict);
        node.with(|store| store.check_machine(&node.machine))
            .unwrap();
        node.machine = document(r#"{"version":1}"#);
        node.attach(&first());
        let refused = node.with(|store| store.check_machine(&document(machine)));
        let error = refused.unwrap_err();
        assert!(matches!(error, Error::ConfigInvalid { .. }));
        assert!(error.to_string().contains(item), "{error}");
        node.detach(Options::default());
        node.with(|store| store.check_machine(&document(machine)))
            .unwrap();
    }
    // A harness that the Library leaves out does not matter, and neither does another file.
    let mut node = Node::new();
    node.machine = document(
        r#"{"version":1,"env":{"GROK_HOME":"/x"},"files":{".config/opencode/theme":"x"}}"#,
    );
    node.attach(&first());
    node.with(|store| store.check_machine(&node.machine))
        .unwrap();
}

#[test]
fn machine_settings_are_refused_although_the_stored_contents_are_gone() {
    let node = Node::new();
    let library = first();
    node.attach(&library);
    let contents = node.state().join(format!("library/{}", library.digest()));
    fs::remove_dir_all(contents).unwrap();
    for name in ["HOME", "CODEX_HOME"] {
        let text = json!({ "version": 1, "env": { name: "/x" } }).to_string();
        let machine = RemoteMachine::parse(text.as_bytes()).unwrap();
        let error = node
            .with(|store| store.check_machine(&machine))
            .unwrap_err();
        assert!(error.to_string().contains(name), "{error}");
    }
    node.with(|store| store.check_machine(&node.machine))
        .unwrap();
}

/// A Node on which another program changes `CODEX` before each of the first `times` last looks.
fn disturbed(times: usize, change: fn(usize) -> String) -> Node {
    let mut node = Node::with_settings();
    let (path, left) = (node.home(CODEX), Cell::new(times));
    node.hook = Some(Rc::new(move |step, at| {
        if step == Step::Look && at == CODEX && left.get() > 0 {
            left.set(left.get() - 1);
            fs::write(&path, change(left.get())).unwrap();
        }
        Ok(())
    }));
    node
}

#[test]
fn a_file_that_a_harness_writes_meanwhile_is_merged_again() {
    let text = |at: usize| format!("{CODEX_TEXT}# written {at}\n");
    for times in [1, 3] {
        let node = disturbed(times, text);
        node.attach(&first());
        assert!(
            node.read(CODEX).contains("# written 0"),
            "{}",
            node.read(CODEX)
        );
        assert_eq!(node.status().items, []);
    }
    // The change is given up after four attempts, and what the harness wrote stays.
    let node = disturbed(4, text);
    let error = node
        .try_attach(&first(), Options::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("keeps changing .codex/config.toml"),
        "{error}"
    );
    let mut expected = Node::with_settings().snapshot();
    expected.get_mut(CODEX).unwrap().1 = text(0);
    assert_eq!((node.snapshot(), node.status().name), (expected, None));

    // An entry of the same name that appears meanwhile is not overwritten.
    let node = disturbed(1, |_| "[mcp_servers.docs]\nurl = \"mine\"\n".into());
    node.try_attach(&first(), Options::default()).unwrap_err();
    assert_eq!(node.read(CODEX), "[mcp_servers.docs]\nurl = \"mine\"\n");
    assert!(!node.home(".agents").exists());
}

#[test]
fn a_new_file_never_replaces_one_that_appears_meanwhile() {
    for (step, path) in [
        (Step::Look, SKILL),
        (Step::Replace, SKILL),
        (Step::Replace, CODEX),
    ] {
        let mut node = Node::new();
        let to = node.home(path);
        let done = Cell::new(false);
        node.hook = Some(Rc::new(move |at, name| {
            if (at, name) == (step, path) && !done.replace(true) {
                fs::write(&to, "mine = 1\n").unwrap();
            }
            Ok(())
        }));
        let attached = node.try_attach(&first(), Options::default());
        assert!(node.read(path).contains("mine = 1"));
        // A configuration file is merged, and anything else is a conflict.
        assert_eq!(attached.is_ok(), path == CODEX);
        node.hook = None;
        node.detach(Options::default());
        assert_eq!(node.read(path), "mine = 1\n");
    }
}

#[test]
fn a_file_that_somebody_changes_meanwhile_is_not_removed() {
    let mut node = Node::new();
    node.attach(&first());
    let path = node.home(SKILL);
    node.hook = Some(Rc::new(move |step, at| {
        if step == Step::Look && at == SKILL {
            fs::write(&path, "mine").unwrap();
        }
        Ok(())
    }));
    node.with(|store| store.detach(Options::default()))
        .unwrap_err();
    node.hook = None;
    assert_eq!(node.read(SKILL), "mine");
    assert_eq!(
        states(&node.status()),
        [(".agents/skills/review", State::Modified)]
    );
}

#[test]
fn a_damaged_record_changes_nothing() {
    let node = Node::new();
    node.attach(&first());
    let before = node.snapshot();
    let path = node.state().join("library.json");
    let whole = fs::read_to_string(&path).unwrap();
    let newer = whole.replacen("\"version\":1", "\"version\":2", 1);
    for text in ["", "{}", &whole[..whole.len() - 1], &newer] {
        fs::write(&path, text).unwrap();
        for outcome in [
            node.with(|store| store.status("")),
            node.with(|store| store.detach(FORCE)),
            node.try_attach(&second(), FORCE),
        ] {
            assert!(matches!(outcome, Err(Error::Io(_))), "{outcome:?}");
        }
        assert_eq!(node.snapshot(), before);
    }
    fs::write(&path, whole.replace(SKILL, "../../outside")).unwrap();
    node.with(|store| store.detach(FORCE)).unwrap_err();
    fs::write(&path, whole).unwrap();
    assert_eq!(node.status().items, []);
}
