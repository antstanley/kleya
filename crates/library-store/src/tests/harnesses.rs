//! Rules that hold for one harness only, and hosts with different releases of Kleya.

use super::*;

/// Harnesses that the release before Kiro and OMP knew.
const BEFORE: [&str; 5] = ["antigravity", "claude-code", "codex", "grok", "opencode"];
const KIRO: &str = ".kiro/settings/mcp.json";
const TEXT: &str =
    "{\n  \"theme\": 1,\n  \"mcpServers\": { \"mine\": { \"command\": \"a\" } }\n}\n";
/// The other file for servers that OMP reads.
const SECOND: &str = ".omp/agent/.mcp.json";
const ENTRY: &str = ".omp/agent/mcp.json#mcpServers.docs";

#[allow(clippy::needless_pass_by_value)] // Called with `json!`.
fn docs_for(harnesses: Value) -> Library {
    let servers = json!({ "docs": { "url": "https://example.com/1" } });
    library_for(harnesses, "team", &[("review", "one")], servers)
}

fn every() -> Library {
    docs_for(json!(HarnessId::ALL))
}

fn omp() -> Library {
    docs_for(json!(["omp"]))
}

fn is_strict(node: &Node, path: &str) -> bool {
    serde_json::from_str::<Value>(&node.read(path)).is_ok()
}

#[test]
fn a_file_that_omp_would_ignore_is_refused_for_an_attach() {
    for text in [
        "{\n  // mine\n  \"mcpServers\": {}\n}\n",
        "{ \"mcpServers\": {}, }",
        "{ \"mcpServers\": { \"mine\": { \"args\": [1,] } } }",
        "// mine\n",
        "\u{feff}{}",
    ] {
        for options in [Options::default(), FORCE, DRY_RUN] {
            let node = Node::new();
            node.write(OMP, text);
            let report = checked(node.try_attach(&omp(), options).unwrap());
            assert_eq!(report.outcome, LibraryOutcome::Refused, "{text}");
            assert_eq!(states(&report)[0], (OMP, State::Conflict));
            assert_eq!(report.items[0].cause, Some(LibraryCause::Syntax));
            assert_eq!(node.read(OMP), text);
        }
        // It does not matter for a Library without OMP.
        let node = Node::new();
        node.write(OMP, text);
        let changed = node.attach(&docs_for(json!(["codex"])));
        assert_eq!(changed.outcome, LibraryOutcome::Changed);
    }
}

#[test]
fn a_server_in_the_second_file_of_omp_is_not_hidden() {
    // OMP reads this file too, and takes a server that is in both from `mcp.json`.
    let docs = r#"{"mcpServers": {"docs": {"command": "mine"}}}"#;
    for options in [Options::default(), FORCE, DRY_RUN] {
        let node = Node::new();
        node.write(SECOND, docs);
        let before = node.snapshot();
        let report = checked(node.try_attach(&omp(), options).unwrap());
        assert_eq!(report.outcome, LibraryOutcome::Refused);
        let item = report.items.first().unwrap();
        assert_eq!(item.item, format!("{SECOND}#mcpServers.docs"));
        assert_eq!(item.cause, Some(LibraryCause::Exists));
        assert_eq!(node.snapshot(), before);
        // It does not matter for a Library without OMP.
        node.attach(&docs_for(json!(["codex"])));
    }
    // Other servers stay, and OMP ignores a file that is no plain JSON.
    let other = docs.replace("docs", "mine");
    let ignored = format!("// {docs}\n{docs}");
    for text in [
        other.as_str(),
        ignored.as_str(),
        "{}",
        "",
        "{\"mcpServers\": 1}",
    ] {
        let node = Node::new();
        node.write(SECOND, text);
        assert_eq!(
            node.attach(&omp()).outcome,
            LibraryOutcome::Changed,
            "{text}"
        );
        node.detach(Options::default());
        assert_eq!(node.read(SECOND), text);
    }
    // One that comes later is hidden by Kleya's, and stops neither an update nor a detach.
    let node = Node::new();
    node.attach(&omp());
    node.write(SECOND, docs);
    assert_eq!(node.status().items, []);
    let servers = json!({ "docs": { "url": "https://example.com/2" } });
    let update = library_for(json!(["omp"]), "team", &[], servers);
    assert_eq!(node.attach(&update).outcome, LibraryOutcome::Changed);
    node.detach(Options::default());
    assert_eq!(node.read(SECOND), docs);
}

#[test]
fn what_omp_can_read_in_its_second_file_counts() {
    // Kleya refuses these in a file that it changes. OMP reads them.
    let docs = r#"{"mcpServers": {"docs": {"command": "mine"}}}"#;
    for text in [
        format!("\u{feff}{docs}"),
        docs.replace("{\"docs\"", "{\"docs\": {\"command\": \"a\"}, \"docs\""),
        docs.replacen('{', "{\"mcpServers\": {}, ", 1),
    ] {
        let node = Node::new();
        node.write(SECOND, &text);
        let report = checked(node.try_attach(&omp(), FORCE).unwrap());
        assert_eq!(report.outcome, LibraryOutcome::Refused, "{text}");
        assert_eq!(report.items[0].item, format!("{SECOND}#mcpServers.docs"));
        assert_eq!(node.read(SECOND), text);
    }

    // It also follows a link, and has no limit of 1 MiB.
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("mcp.json");
    fs::write(&target, docs).unwrap();
    let linked = |node: &Node| {
        fs::create_dir_all(node.home(SECOND).parent().unwrap()).unwrap();
        symlink(&target, node.home(SECOND)).unwrap();
    };
    let large = |node: &Node| node.write(SECOND, &format!("{docs}{}", " ".repeat(1_048_576)));
    for (is_link, cause) in [(true, LibraryCause::Path), (false, LibraryCause::Size)] {
        let put = |node: &Node| if is_link { linked(node) } else { large(node) };
        let node = Node::new();
        put(&node);
        let report = checked(node.try_attach(&omp(), FORCE).unwrap());
        assert_eq!(states(&report), [(SECOND, State::Conflict)]);
        assert_eq!(report.items[0].cause, Some(cause));
        assert!(!node.home(OMP).exists());
        // It does not matter for a Library without a server for OMP.
        node.attach(&library_for(
            json!(["omp"]),
            "team",
            &[("a", "one")],
            json!({}),
        ));
        node.detach(Options::default());

        // One that comes later stops neither a status nor an update nor a detach.
        let node = Node::new();
        node.attach(&omp());
        put(&node);
        assert_eq!(node.status().items, []);
        let servers = json!({ "docs": { "url": "https://example.com/2" } });
        let update = library_for(json!(["omp"]), "team", &[], servers);
        assert_eq!(node.attach(&update).outcome, LibraryOutcome::Changed);
        let detached = node.detach(Options::default());
        assert_eq!(detached.outcome, LibraryOutcome::Changed);
        assert!(node.home(SECOND).exists());
    }
    assert_eq!(fs::read_to_string(&target).unwrap(), docs);
}

#[test]
fn what_omp_reads_stays_strict() {
    for text in [
        TEXT,
        "",
        " \n",
        "{}",
        "{\"mcpServers\":{\"mine\":{\"url\":\"u\"}}}",
        "{ }\r\n",
    ] {
        let node = Node::new();
        node.write(OMP, text);
        node.attach(&omp());
        assert!(is_strict(&node, OMP), "{}", node.read(OMP));
        assert_eq!(node.status().items, []);
        node.detach(Options::default());
        assert!(text.trim().is_empty() || is_strict(&node, OMP), "{text}");
    }
    let node = Node::new();
    node.write(OMP, TEXT);
    node.attach(&omp());
    node.detach(Options::default());
    let value = |text: &str| serde_json::from_str::<Value>(text).unwrap();
    assert_eq!(value(&node.read(OMP)), value(TEXT));
}

#[test]
fn a_comment_that_comes_later_stops_only_an_attach() {
    let node = Node::new();
    node.write(OMP, TEXT);
    node.attach(&omp());
    let text = node.read(OMP);
    node.write(OMP, &text.replacen('{', "{ // mine", 1));
    let status = node.status();
    assert_eq!((status.items.len(), status.stale), (0, false));
    for library in [omp(), every()] {
        let report = checked(node.try_attach(&library, FORCE).unwrap());
        assert_eq!(report.items[0].cause, Some(LibraryCause::Syntax));
    }
    // A Library that leaves OMP out takes the entry away.
    node.attach(&docs_for(json!(["codex"])));
    let text = node.read(OMP);
    assert!(
        text.contains("// mine") && !text.contains("example.com"),
        "{text}"
    );

    let node = Node::new();
    node.attach(&omp());
    let text = node.read(OMP);
    node.write(OMP, &format!("// mine\n{text}"));
    let removed = node.detach(Options::default());
    assert_eq!(removed.outcome, LibraryOutcome::Changed);
    assert!(node.read(OMP).starts_with("// mine"));
    assert!(!node.read(OMP).contains("example.com"));
}

#[test]
fn only_a_file_that_kiro_can_ignore_is_named() {
    let library = docs_for(json!(["kiro", "opencode"]));
    let node = Node::new();
    // Every engine of OpenCode reads comments.
    node.write(".config/opencode/opencode.jsonc", "// mine\n{}\n");
    node.write(KIRO, "{ \"mcpServers\": {} }\n");
    assert_eq!(node.attach(&library).loose_files, [""; 0]);
    let strict = node.read(KIRO);
    for loose in [format!("// mine\n{strict}"), format!("\u{feff}{strict}")] {
        node.write(KIRO, &loose);
        assert_eq!(node.status().loose_files, [KIRO], "{loose}");
    }
    // Not even V3 reads this one, which is a conflict.
    node.write(KIRO, "{");
    let status = node.status();
    assert_eq!(status.loose_files, [""; 0]);
    assert_eq!(states(&status), [(KIRO, State::Conflict)]);
}

#[test]
fn kiro_keeps_the_comments_and_skills_of_the_user() {
    let library = docs_for(json!(["kiro"]));
    let text = "{
  // mine
  \"mcpServers\": {
    \"mine\": { \"command\": \"a\", },
  },
}
";
    let node = Node::new();
    node.write(KIRO, text);
    node.write(".kiro/skills/mine/SKILL.md", "mine");
    let report = node.attach(&library);
    assert_eq!(report.loose_files, [KIRO]);
    let attached = node.read(KIRO);
    assert!(attached.contains("// mine") && attached.contains("example.com"));
    for skills in [".kiro/skills", ".agents/skills"] {
        let skill = node.read(&format!("{skills}/review/SKILL.md"));
        assert!(skill.contains("one"), "{skill}");
    }
    assert_eq!(node.status().items, []);
    assert_eq!(node.status().loose_files, [KIRO]);
    let report = node.detach(Options::default());
    assert_eq!((report.loose_files, node.read(KIRO)), (vec![], text.into()));
    assert_eq!(node.read(".kiro/skills/mine/SKILL.md"), "mine");
    assert!(!node.home(".kiro/skills/review").exists());

    // A skill of the same name is the user's, also with `--force`.
    let node = Node::new();
    node.write(".kiro/skills/review/SKILL.md", "mine");
    let report = checked(node.try_attach(&library, FORCE).unwrap());
    assert_eq!(report.outcome, LibraryOutcome::Refused);
    assert_eq!(states(&report), [(".kiro/skills/review", State::Conflict)]);
    assert_eq!(node.read(".kiro/skills/review/SKILL.md"), "mine");
}

#[test]
fn each_variable_conflicts_only_with_its_harness() {
    let mut count = 0;
    for harness in HarnessId::ALL {
        for name in harness.directory_variables() {
            count += 1;
            let mut node = Node::new();
            node.machine.variables.insert((*name).to_owned());
            let others: Vec<_> = HarnessId::ALL
                .into_iter()
                .filter(|h| *h != harness)
                .collect();
            let without = docs_for(json!(others));
            assert_eq!(node.attach(&without).outcome, LibraryOutcome::Changed);

            let report = node.attach(&docs_for(json!([harness])));
            assert_eq!(report.outcome, LibraryOutcome::Refused, "{name}");
            assert_eq!(states(&report)[0].0, *name);
            assert_eq!(report.items[0].cause, Some(LibraryCause::Machine));
            node.machine = Managed::default();
            node.attach(&docs_for(json!([harness])));
        }
    }
    assert!(count >= 9, "{count}");
}

#[test]
fn a_library_of_an_earlier_release_stays_until_the_next_attach() {
    // The index names every harness, so both releases pack the same directory differently.
    let (before, now) = (docs_for(json!(BEFORE)), every());
    assert_ne!(before.digest(), now.digest());
    let node = Node::with_settings();
    let settings = node.snapshot();
    node.attach(&before);
    let attached = node.snapshot();
    let status = node.status();
    // The digest alone tells the operator that it is outdated. The Node finds nothing wrong.
    assert_eq!(
        (status.digest.as_ref(), status.stale),
        (Some(before.digest()), false)
    );
    assert_eq!((status.items.len(), node.snapshot()), (0, attached.clone()));

    let updated = node.attach(&now);
    let added = states(&updated);
    for item in [
        ENTRY,
        ".kiro/settings/mcp.json#mcpServers.docs",
        ".kiro/skills/review",
    ] {
        assert!(added.contains(&(item, State::Create)), "{added:?}");
    }
    assert!(
        added.iter().all(|(_, state)| *state == State::Create),
        "{added:?}"
    );
    assert_eq!(node.status().digest.as_ref(), Some(now.digest()));

    // A machine with the earlier release takes the new files away and nothing else.
    let reverted = node.attach(&before);
    let removed = states(&reverted);
    assert!(removed.contains(&(ENTRY, State::Remove)), "{removed:?}");
    assert!(
        removed.iter().all(|(_, state)| *state == State::Remove),
        "{removed:?}"
    );
    assert_eq!(node.snapshot(), attached);
    node.detach(Options::default());
    assert_eq!(node.snapshot(), settings);
}

#[test]
fn the_record_keeps_a_form_that_an_earlier_release_reads() {
    let node = Node::new();
    node.attach(&every());
    let text = fs::read_to_string(node.state().join("library.json")).unwrap();
    let record: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(record["version"], 1);
    for file in [OMP, KIRO] {
        let config = record["configs"][file].as_object().unwrap();
        let fields: Vec<_> = config.keys().map(String::as_str).collect();
        assert_eq!(fields, ["created", "entries", "format", "kept", "keys"]);
        assert_eq!(config["format"], "jsonc");
    }
}
