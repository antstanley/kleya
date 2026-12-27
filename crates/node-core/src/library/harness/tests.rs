use super::*;
use crate::library::{
    assemble, LibraryFile, LibraryManifest, LibrarySources, LibraryTree, LibraryVariable,
};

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

fn credential(name: &str) -> Value {
    serde_json::json!({ "credential": name })
}

/// One Library that uses every feature.
fn everything() -> Library {
    let manifest = serde_json::json!({
        "version": 1,
        "name": "team",
        "skills": { "review": { "path": "review" } },
        "mcp": {
            "docs": {
                "url": "https://mcp.example.com/docs",
                "headers": { "X-Tenant": "public", "X-Api-Key": credential("docs") },
                "bearer": credential("docs"),
                "harnesses": ["claude-code", "codex", "opencode", "grok"],
            },
            "issues": {
                "command": "npx",
                "args": ["-y", "@example/issues-mcp@2.1.0", "a 'b' \"c\" $(d) `e` $1"],
                "env": { "LOG_LEVEL": "warn", "ISSUES_TOKEN": credential("github") },
            },
            "plain": { "command": "plain-mcp" },
            "local": { "url": "http://localhost:8080/mcp", "headers": { "X-Tenant": "public" } },
            "notes": { "command": "/opt/notes", "cwd": "my notes" },
        },
        "plugins": {
            "deploy": {
                "path": "deploy",
                "omit": ["hooks", "extensions", "mcp.old"],
                "mcp": { "deploy-api": { "env": { "API_TOKEN": credential("deploy") } } },
            },
        },
    });
    let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
    let mcp = serde_json::json!({
        "$schema": "https://agent-plugins.org/schemas/1.1.0/mcp.schema.json",
        "mcpServers": {
            "deploy-api": {
                "type": "stdio",
                "command": "./bin/serve",
                "args": ["--root", "${PLUGIN_ROOT}/x", "--data=${PLUGIN_DATA}"],
                "env": { "CACHE": "${PLUGIN_DATA}/cache" },
                "cwd": "${PLUGIN_DATA}/work",
            },
            "deploy-log": { "type": "stdio", "command": "deploy-log" },
            "old": { "type": "sse", "url": "https://old.example.com" },
        },
    });
    let plugin = r#"{"$schema": "https://agent-plugins.org/schemas/1.1.0/plugin.schema.json",
        "name": "com.example.deploy", "extensions": {"com.example": {}}}"#;
    let skill = |name: &str| format!("---\nname: {name}\ndescription: d\n---\n");
    let mut sources = LibrarySources::default();
    let review = tree(&[
        ("SKILL.md", &skill("review")),
        ("scripts/run.sh", "#!/bin/sh\n"),
    ]);
    let deploy = tree(&[
        ("plugin.json", plugin),
        ("mcp.json", &mcp.to_string()),
        ("hooks.json", "{}"),
        ("com.example/hidden.json", "{}"),
        ("bin/serve", "#!/bin/sh\n"),
        ("skills/deploy/SKILL.md", &skill("deploy")),
    ]);
    let labels = |label: &str| LibraryLabel::new(label).unwrap();
    sources.skills.insert(labels("review"), review);
    sources.plugins.insert(labels("deploy"), deploy);
    assemble(&manifest, sources).unwrap().0
}

fn rendered() -> (Library, Rendered) {
    let library = everything();
    let paths = NodePaths::new("/home/dev", "/home/dev/.local/state/kleya/nodes").unwrap();
    let rendered = render(&library, &paths).unwrap();
    (library, rendered)
}

/// What a harness reads, as text that a person can review.
fn show(rendered: &Rendered, harness: HarnessId, digest: &Blake3Digest) -> String {
    let text = match rendered
        .tables
        .iter()
        .find(|table| table.harness == harness)
    {
        Some(table) => {
            let entries: serde_json::Map<_, _> = table
                .entries
                .iter()
                .map(|(name, entry)| (name.to_string(), entry.clone()))
                .collect();
            let (files, keys, entries) = (table.files, table.keys, Value::Object(entries));
            format!("{files:?} {:?} {keys:?}\n{entries:#}", table.format)
        }
        None => match &rendered.files[claude_code::MCP_FILE].source {
            FileSource::Generated(text) => text.clone(),
            FileSource::Bundle(path) => panic!("{path}"),
        },
    };
    text.replace(digest.as_str(), "<digest>")
}

#[test]
fn every_adapter_writes_what_its_harness_reads() {
    let (library, rendered) = rendered();
    for harness in HarnessId::ALL {
        let text = show(&rendered, harness, library.digest());
        insta::assert_snapshot!(harness.as_str(), text);
    }
    let files: Vec<_> = rendered
        .files
        .iter()
        .map(|(path, file)| {
            let source = match &file.source {
                FileSource::Bundle(source) => source.as_str(),
                FileSource::Generated(_) => "generated",
            };
            format!(
                "{path} <- {source}{}",
                if file.executable { " *" } else { "" }
            )
        })
        .collect();
    insta::assert_snapshot!("files", files.join("\n"));
}

#[test]
fn no_rendered_text_has_a_dollar_before_a_name() {
    let (_, rendered) = rendered();
    let mut texts: Vec<String> = rendered
        .tables
        .iter()
        .flat_map(|table| table.entries.values().map(Value::to_string))
        .collect();
    texts.extend(
        rendered
            .files
            .values()
            .filter_map(|file| match &file.source {
                FileSource::Generated(text) => Some(text.clone()),
                FileSource::Bundle(_) => None,
            }),
    );
    assert!(texts.len() > 5);
    for text in texts {
        for (at, _) in text.match_indices('$') {
            let after = text[at + 1..].chars().next().unwrap_or(' ');
            assert!(
                !after.is_ascii_alphabetic() && after != '_',
                "{}",
                &text[at..]
            );
        }
    }
}

/// The arguments and variables that a server gets from the entry of `harness`.
fn launch(entry: &Value, environment: &[(&str, &str)]) -> String {
    let command = entry["command"].as_str().unwrap();
    let args = entry["args"].as_array().unwrap();
    let output = std::process::Command::new(command)
        .args(args.iter().map(|arg| arg.as_str().unwrap()))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(environment.iter().copied())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn the_launcher_passes_hostile_values_on_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().canonicalize().unwrap();
    std::fs::create_dir(home.join("my work")).unwrap();
    let print = "printf '%s|' \"$(pwd)\" \"$(printenv TOKEN || echo unset)\" \"$@\"";
    let argument = "a 'b' \"c\" $(touch pwned) `touch pwned` $1 *";
    let manifest = serde_json::json!({
        "version": 1,
        "name": "team",
        "mcp": { "a": {
            "command": "sh",
            "args": ["-c", print, "sh", argument],
            "env": { "TOKEN": credential("a") },
            "cwd": "my work",
        }},
    });
    let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
    let (library, _) = assemble(&manifest, LibrarySources::default()).unwrap();
    let home = home.to_str().unwrap();
    let paths = NodePaths::new(home, "/state").unwrap();
    let rendered = render(&library, &paths).unwrap();
    let grok = rendered
        .tables
        .iter()
        .find(|t| t.harness == HarnessId::Grok);
    let entry = grok.unwrap().entries.values().next().unwrap();

    for secret in [
        "x",
        "a 'b' \"c\" $(touch pwned) `touch pwned` $HOME \\ * ä",
        " lead and trail ",
    ] {
        let got = launch(entry, &[("KLEYA_MCP_A__TOKEN", secret)]);
        assert_eq!(got, format!("{home}/my work|{secret}|{argument}|"));
    }
    // Without a value, the server starts without the variable.
    assert_eq!(
        launch(entry, &[]),
        format!("{home}/my work|unset|{argument}|")
    );
    assert!(!std::path::Path::new(home).join("my work/pwned").exists());
}

#[test]
fn a_harness_gets_only_its_servers() {
    let manifest = serde_json::json!({
        "version": 1,
        "name": "team",
        "harnesses": ["codex", "grok"],
        "mcp": { "a": { "command": "a", "harnesses": ["codex"] } },
    });
    let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
    let (library, _) = assemble(&manifest, LibrarySources::default()).unwrap();
    let rendered = render(&library, &NodePaths::new("/h", "/s").unwrap()).unwrap();
    assert_eq!(rendered.tables.len(), 1);
    assert_eq!(rendered.tables[0].harness, HarnessId::Codex);
    assert!(rendered.files.is_empty());
}

#[test]
fn check_names_the_places_that_the_adapters_write() {
    let (_, rendered) = rendered();
    for harness in HarnessId::ALL {
        let skill = format!("{}/review/SKILL.md", harness.skills_directory());
        assert!(rendered.files.contains_key(&skill), "{harness}");
        let table = rendered.tables.iter().find(|t| t.harness == harness);
        match table {
            Some(table) => assert_eq!(table.files[0], harness.servers_file()),
            None => assert!(rendered.files.contains_key(harness.servers_file())),
        }
    }
}

#[test]
fn a_harness_that_is_not_named_gets_nothing() {
    let skill = tree(&[("SKILL.md", "---\nname: a\ndescription: d\n---\n")]);
    for (harness, count) in [("codex", 1), ("claude-code", 2)] {
        let manifest = serde_json::json!({
            "version": 1,
            "name": "team",
            "harnesses": [harness],
            "skills": { "a": { "path": "a" } },
        });
        let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
        let mut sources = LibrarySources::default();
        let label = LibraryLabel::new("a").unwrap();
        sources.skills.insert(label, skill.clone());
        let (library, _) = assemble(&manifest, sources).unwrap();
        let rendered = render(&library, &NodePaths::new("/h", "/s").unwrap()).unwrap();
        // The shared directory is written for every Library.
        assert!(rendered.files.contains_key(".agents/skills/a/SKILL.md"));
        assert_eq!(rendered.files.len(), count, "{harness}");
    }
}

#[test]
fn antigravity_refuses_a_credential_by_itself() {
    let table = |credentials: BTreeMap<_, _>| {
        let server = Resolved::Http {
            url: "https://a".into(),
            headers: BTreeMap::new(),
            credentials,
        };
        let name = LibraryServerName::new("a").unwrap();
        antigravity::table(&BTreeMap::from([(name, server)]))
    };
    table(BTreeMap::new()).unwrap();
    let variable = LibraryVariable::new("KLEYA_MCP_A__B").unwrap();
    assert!(table(BTreeMap::from([("B".to_owned(), variable)])).is_err());
}

#[test]
fn directories_of_the_node_are_absolute_and_literal() {
    NodePaths::new("/home/my dev", "/s").unwrap();
    for bad in [
        "",
        "home",
        "/",
        "/a/",
        "/a//b",
        "/a/../b",
        "/a/$HOME",
        "/a/{env:B}",
        "/a\nb",
    ] {
        assert!(NodePaths::new(bad, "/s").is_err(), "{bad:?}");
        assert!(NodePaths::new("/h", bad).is_err(), "{bad:?}");
    }
}

#[test]
fn files_are_grouped_by_what_a_person_knows_them_as() {
    for (path, directory) in [
        (".agents/skills/review/SKILL.md", ".agents/skills/review"),
        (".claude/skills/a/b/c/d", ".claude/skills/a"),
        (".codex/config.toml", ".codex/config.toml"),
    ] {
        assert_eq!(directory_of(path), directory);
    }
    let names = config_names(".config/opencode/opencode.jsonc").unwrap();
    assert_eq!(names, opencode::FILES);
    assert_eq!(config_names(".codex/config.toml"), Some(codex::FILES));
    assert_eq!(config_names(".config/opencode"), None);
    assert!(names.iter().all(|name| rival_keys(name) == Some(&["mcp"])));
    assert_eq!(rival_keys(".codex/config.toml"), None);
}

#[test]
fn plugins_get_the_data_directories_that_their_servers_start_in() {
    let needed = plugin_data_directories(&everything());
    assert_eq!(needed.iter().collect::<Vec<_>>(), ["deploy", "deploy/work"]);
}
