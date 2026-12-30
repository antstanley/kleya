use super::*;
use crate::library::{
    assemble, LibraryFile, LibraryLabel, LibraryManifest, LibrarySources, LibraryTree,
    LibraryVariable,
};

#[path = "run_tests.rs"]
mod run;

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
                "harnesses": ["claude-code", "codex", "opencode", "grok", "kiro", "omp"],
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
        let skill = format!("{}/review/SKILL.md", harness.skills_directory(Scope::User));
        assert!(rendered.files.contains_key(&skill), "{harness}");
        let table = rendered.tables.iter().find(|t| t.harness == harness);
        match table {
            Some(table) => assert_eq!(table.files[0], harness.servers_file(Scope::User)),
            None => assert!(rendered
                .files
                .contains_key(harness.servers_file(Scope::User))),
        }
    }
}

#[test]
fn a_harness_that_is_not_named_gets_nothing() {
    let skill = tree(&[("SKILL.md", "---\nname: a\ndescription: d\n---\n")]);
    for (harness, count) in [("codex", 1), ("claude-code", 2), ("kiro", 2)] {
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

/// Replace `${NAME}` once in every string, as Kiro does, and leave the names that are not set.
fn resolve_for_kiro(value: &Value, environment: &[(&str, &str)]) -> Value {
    match value {
        Value::String(text) => {
            let mut parts = text.split("${");
            let mut resolved = parts.next().unwrap_or_default().to_owned();
            for part in parts {
                let (name, rest) = part.split_once('}').unwrap();
                match environment.iter().find(|(key, _)| *key == name) {
                    Some((_, value)) => resolved += value,
                    None => resolved.extend(["${", name, "}"]),
                }
                resolved += rest;
            }
            Value::String(resolved)
        }
        Value::Array(all) => all
            .iter()
            .map(|v| resolve_for_kiro(v, environment))
            .collect(),
        Value::Object(all) => {
            let all = all.iter();
            all.map(|(key, v)| (key.clone(), resolve_for_kiro(v, environment)))
                .collect()
        }
        other => other.clone(),
    }
}

#[test]
fn kiro_gets_each_value_as_it_is() {
    let argument = "a 'b' \"c\" $(touch pwned) `touch pwned` $1 *";
    let manifest = serde_json::json!({
        "version": 1, "name": "team", "harnesses": ["kiro"], "mcp": {
            "a": {
                "command": "sh",
                "args": ["-c", "printf '%s|' \"$(printenv TOKEN)\" \"$@\"", "sh", argument],
                "env": { "TOKEN": credential("a"), "NAME": "HOME", "EMPTY": "" },
            },
            "b": {
                "url": "https://b",
                "headers": { "X-A": "!id", "X-B": "", "X-Key": credential("a") },
                "bearer": credential("a"),
            },
        },
    });
    let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
    let (library, _) = assemble(&manifest, LibrarySources::default()).unwrap();
    let rendered = render(&library, &NodePaths::new("/h", "/s").unwrap()).unwrap();
    assert_eq!(rendered.tables.len(), 1);
    let table = &rendered.tables[0];
    assert!(!table.is_strict_json);
    let [stdio, http] = ["a", "b"].map(|n| &table.entries[&LibraryServerName::new(n).unwrap()]);

    // The text of another variable in a secret is not replaced again.
    let secret = "a 'b' \"c\" $(touch pwned) ${KLEYA_MCP_A__TOKEN} !id";
    let environment = [
        ("KLEYA_MCP_A__TOKEN", secret),
        ("KLEYA_MCP_B__X_KEY", secret),
        ("KLEYA_MCP_B__AUTHORIZATION", "Bearer x"),
    ];
    let resolved = resolve_for_kiro(stdio, &environment);
    assert_eq!(&resolved, stdio, "Kiro replaces nothing in the launcher");
    assert_eq!(launch(stdio, &environment), format!("{secret}|{argument}|"));
    let env = serde_json::json!({ "NAME": "HOME", "EMPTY": "" });
    assert_eq!(stdio["env"], env);
    let headers = serde_json::json!({
        "X-A": "!id", "X-B": "", "X-Key": secret, "Authorization": "Bearer x",
    });
    assert_eq!(resolve_for_kiro(http, &environment)["headers"], headers);
    // Without a value, Kiro sends the name, which is no secret.
    assert_eq!(resolve_for_kiro(http, &[]), *http);
    assert_eq!(http["headers"]["X-Key"], "${KLEYA_MCP_B__X_KEY}");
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
        (".kiro/skills/a/SKILL.md", ".kiro/skills/a"),
        (".codex/config.toml", ".codex/config.toml"),
        (".omp/agent/mcp.json", ".omp/agent/mcp.json"),
    ] {
        assert_eq!(directory_of(path), directory);
    }
    let names = config_names(".config/opencode/opencode.jsonc").unwrap();
    assert_eq!(names, opencode::FILES);
    assert_eq!(config_names(".codex/config.toml"), Some(codex::FILES));
    assert_eq!(config_names(".omp/agent/mcp.json"), Some(omp::FILES));
    assert_eq!(config_names(".kiro/settings/mcp.json"), Some(kiro::FILES));
    assert_eq!(config_names(".config/opencode"), None);
    assert!(names.iter().all(|name| rival_keys(name) == Some(&["mcp"])));
    assert_eq!(rival_keys(".codex/config.toml"), None);
    assert_eq!(second_file(omp::FILES[0]), Some(".omp/agent/.mcp.json"));
    assert_eq!(second_file(omp::SECOND_FILE), None);
    assert_eq!(second_file(".codex/config.toml"), None);
}

#[test]
fn plugins_get_the_data_directories_that_their_servers_start_in() {
    let needed = plugin_data_directories(&everything());
    assert_eq!(needed.iter().collect::<Vec<_>>(), ["deploy", "deploy/work"]);
}

/// The entries that OMP reads for `servers`.
fn for_omp(servers: &Value) -> BTreeMap<String, Value> {
    let manifest = serde_json::json!({
        "version": 1, "name": "team", "harnesses": ["omp"], "mcp": servers,
    });
    let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
    let (library, _) = assemble(&manifest, LibrarySources::default()).unwrap();
    omp_entries(&library)
}

fn omp_entries(library: &Library) -> BTreeMap<String, Value> {
    let rendered = render(library, &NodePaths::new("/h", "/s").unwrap()).unwrap();
    let mut tables = rendered.tables.into_iter();
    let table = tables.find(|t| t.harness == HarnessId::Omp).unwrap();
    assert!(table.is_strict_json && table.format == ConfigFormat::Jsonc);
    let entries = table.entries.into_iter();
    entries.map(|(name, e)| (name.to_string(), e)).collect()
}

/// `${V}` and `${V:-default}` as OMP replaces them in every string.
fn omp_expands(text: &str, variables: &[(&str, &str)]) -> String {
    let Some((before, rest)) = text.split_once("${") else {
        return text.to_owned();
    };
    let (inner, after) = rest.split_once('}').unwrap();
    let (name, default) = inner.split_once(":-").unwrap_or((inner, inner));
    let value = variables.iter().find(|(known, _)| *known == name);
    let value = value.map_or(default, |(_, value)| value);
    format!("{before}{value}{}", omp_expands(after, variables))
}

/// What OMP sends for the value of a header, by the rules of its `resolve-config-value.ts`.
fn omp_resolves(text: &str, variables: &[(&str, &str)]) -> Option<String> {
    let text = omp_expands(text, variables);
    if let Some(command) = text.strip_prefix('!') {
        let mut shell = std::process::Command::new("/bin/sh");
        let output = shell.args(["-c", command.trim()]).output().unwrap();
        let printed = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        return Some(printed).filter(|printed| output.status.success() && !printed.is_empty());
    }
    let variable = variables.iter().find(|(name, _)| *name == text);
    let value = variable.map(|(_, value)| (*value).to_owned());
    let value = value.filter(|value| !value.is_empty()).unwrap_or(text);
    Some(value).filter(|value| !value.is_empty())
}

#[test]
fn omp_sends_each_header_as_it_was_written() {
    let long = "a".repeat(200);
    let literals = [
        "public",
        "!id",
        "it's",
        "!it's $(id) `id` \"x\" \\ %s",
        "!",
        "_A1",
        "a-b",
        "1a",
        "a b",
        &long,
        "!printf x",
        "''",
        "!'",
        "\u{e4}",
    ];
    // Each of them is also the name of a variable, whose value nobody may get.
    let mut variables: Vec<_> = literals.iter().map(|name| (*name, "stolen")).collect();
    variables.retain(|(name, _)| !matches!(*name, "a-b" | "1a" | "a b" | "it's" | "''" | "\u{e4}"));
    for literal in literals {
        let entry = for_omp(&serde_json::json!({
            "a": { "url": "https://a", "headers": { "X-A": literal } },
        }));
        let written = entry["a"]["headers"]["X-A"].as_str().unwrap();
        assert_eq!(omp_resolves(written, &variables).as_deref(), Some(literal));
        // Only what OMP would change has another form.
        let is_changed = omp_resolves(literal, &variables).as_deref() != Some(literal);
        assert_eq!(written != literal, is_changed, "{literal}");
    }
}

#[test]
fn omp_never_runs_a_secret() {
    let entry = for_omp(&serde_json::json!({
        "a": {
            "url": "https://a",
            "headers": { "X-Key": credential("a") },
            "bearer": credential("a"),
        },
        "b": { "command": "b", "env": { "TOKEN": credential("a"), "MODE": "public" } },
    }));
    let headers = &entry["a"]["headers"];
    for (header, variable) in [
        ("X-Key", "KLEYA_MCP_A__X_KEY"),
        ("Authorization", "KLEYA_MCP_A__AUTHORIZATION"),
    ] {
        let written = headers[header].as_str().unwrap();
        for secret in ["!echo ran", "x", "public"] {
            let variables = [(variable, secret), ("public", "stolen")];
            assert_eq!(omp_resolves(written, &variables).unwrap(), secret);
        }
        // Without a value, OMP sends the name, which is no secret.
        assert_eq!(omp_resolves(written, &[]).unwrap(), variable);
    }
    // OMP resolves `env` in the same way, so nothing is in there.
    assert!(entry.values().all(|entry| entry.get("env").is_none()));
}

#[test]
fn omp_passes_literals_of_env_on_unchanged() {
    let value = |name: &str| format!("\"$(printenv {name} || echo unset)\"");
    let values = ["A", "B", "C", "D", "T"].map(value).join(" ");
    let print = format!("printf '%s|' {values} \"$@\"");
    let entry = for_omp(&serde_json::json!({
        "a": {
            "command": "sh",
            "args": ["-c", print, "sh", "x=y", ""],
            "env": { "A": "public", "B": "!id", "C": "it's = $(id)", "D": "" },
        },
        "b": {
            "command": "sh",
            "args": ["-c", print, "sh"],
            "env": { "A": "b", "T": credential("t") },
        },
        "c": { "command": "c", "args": ["x"] },
        "d": { "command": "d", "cwd": "work" },
    }));
    assert_eq!(
        launch(&entry["a"], &[("public", "stolen")]),
        "public|!id|it's = $(id)||unset|x=y||"
    );
    let secret = [("KLEYA_MCP_B__T", "!echo ran")];
    assert_eq!(
        launch(&entry["b"], &secret),
        "b|unset|unset|unset|!echo ran|"
    );
    // Without literals, `env` is not needed.
    let plain = serde_json::json!({ "type": "stdio", "command": "c", "args": ["x"] });
    assert_eq!(entry["c"], plain);
    assert_eq!(entry["d"]["command"], launcher::SHELL);
}

#[test]
fn omp_gives_a_plugin_its_directories() {
    let entry = &omp_entries(&everything())["deploy-log"];
    assert_eq!(entry["command"], "/usr/bin/env");
    let args: Vec<_> = entry["args"].as_array().unwrap().iter().collect();
    assert_eq!(args[0], "PLUGIN_DATA=/s/library/data/deploy");
    assert!(args[1]
        .as_str()
        .unwrap()
        .starts_with("PLUGIN_ROOT=/s/library/"));
    assert_eq!(args[2], launcher::SHELL);
}

#[test]
fn omp_refuses_an_empty_header_by_itself() {
    let table = |value: &str| {
        let server = Resolved::Http {
            url: "https://a".into(),
            headers: BTreeMap::from([("X-A".to_owned(), value.to_owned())]),
            credentials: BTreeMap::new(),
        };
        let name = LibraryServerName::new("a").unwrap();
        omp::table(&BTreeMap::from([(name, server)]))
    };
    table(" ").unwrap();
    assert!(table("").is_err());
}

#[test]
fn only_the_variables_of_a_harness_move_its_directory() {
    let of = HarnessId::directory_variables;
    assert_eq!(of(HarnessId::Codex), ["CODEX_HOME"]);
    let omp = [
        "PI_CODING_AGENT_DIR",
        "PI_CONFIG_DIR",
        "OMP_PROFILE",
        "PI_PROFILE",
    ];
    assert_eq!(of(HarnessId::Omp), omp);
    assert_eq!(of(HarnessId::Kiro), ["KIRO_HOME"]);
    let all: Vec<_> = HarnessId::ALL.into_iter().flat_map(of).collect();
    assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), all.len());
}

/// The notes on a Library with these servers, as `<server>: <reason>`.
fn notes_on(servers: &Value, harnesses: &Value) -> Vec<String> {
    let manifest = serde_json::json!({
        "version": 1, "name": "team", "harnesses": harnesses, "mcp": servers,
    });
    let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
    let (library, _) = assemble(&manifest, LibrarySources::default()).unwrap();
    let notes = notes(&library).unwrap().into_iter();
    notes
        .map(|note| format!("{}: {}", note.item, note.note))
        .collect()
}

#[test]
fn servers_that_omp_leaves_out_are_named() {
    let omp = serde_json::json!(["codex", "omp"]);
    for (server, reason) in [
        (serde_json::json!({ "exa": { "command": "a" } }), "Exa"),
        (
            serde_json::json!({ "a": { "url": "https://MCP.exa.ai/mcp" } }),
            "Exa",
        ),
        (
            serde_json::json!({ "a": { "command": "a", "args": ["https://mcp.exa.ai"] } }),
            "Exa",
        ),
        (
            serde_json::json!({ "playwright": { "command": "a" } }),
            "browser",
        ),
        (
            serde_json::json!({ "a": { "url": "https://x.browserbase.com" } }),
            "browser",
        ),
        (
            serde_json::json!({ "a": { "command": "/opt/Playwright-MCP" } }),
            "browser",
        ),
        (
            serde_json::json!({ "a": { "command": "npx", "args": ["@playwright/mcp@1.0.0"] } }),
            "browser",
        ),
        // Also in what the launcher adds.
        (
            serde_json::json!({ "a": { "command": "a", "env": { "A": "pptr-mcp" } } }),
            "browser",
        ),
        (
            serde_json::json!({ "a": { "command": "/opt/node_repl" } }),
            "JavaScript",
        ),
        (
            serde_json::json!({ "a": { "command": "Node_REPL.exe" } }),
            "JavaScript",
        ),
    ] {
        let notes = notes_on(&server, &omp);
        assert_eq!(notes.len(), 1, "{server}");
        assert!(notes[0].contains(reason), "{notes:?}");
        assert_eq!(notes_on(&server, &serde_json::json!(["codex"])), [""; 0]);
    }
    for server in [
        serde_json::json!({ "exact": { "command": "exa" } }),
        serde_json::json!({ "browsers": { "command": "browser" } }),
        serde_json::json!({ "a": { "url": "https://exa.ai" } }),
        serde_json::json!({ "a": { "command": "node_repl_2" } }),
        // OMP sees only the launcher.
        serde_json::json!({ "a": { "command": "node_repl", "cwd": "work" } }),
    ] {
        assert_eq!(notes_on(&server, &omp), [""; 0], "{server}");
    }
}

#[test]
fn servers_that_omp_takes_for_one_are_named() {
    let omp = serde_json::json!(["omp"]);
    let count = |one: Value, other: Value| {
        let notes = notes_on(&serde_json::json!({ "a": one, "b": other }), &omp);
        assert!(notes
            .iter()
            .all(|note| note.starts_with("server b:") && note.contains("'a'")));
        notes.len()
    };
    let stdio = serde_json::json!({ "command": "x", "args": ["1"], "env": { "A": "1" } });
    let http = serde_json::json!({ "url": "https://a", "headers": { "X-A": "1" } });
    assert_eq!(count(stdio.clone(), stdio.clone()), 1);
    assert_eq!(count(http.clone(), http.clone()), 1);
    for (one, field, value) in [
        (&stdio, "command", serde_json::json!("y")),
        (&stdio, "args", serde_json::json!(["2"])),
        (&stdio, "env", serde_json::json!({ "A": "2" })),
        (&stdio, "cwd", serde_json::json!("work")),
        (&http, "url", serde_json::json!("https://b")),
        (&http, "headers", serde_json::json!({ "X-A": "2" })),
    ] {
        let mut other = one.clone();
        other[field] = value;
        assert_eq!(count(one.clone(), other), 0, "{field}");
    }
    // Each has a variable of its own for the same secret.
    let secret = serde_json::json!({ "url": "https://a", "bearer": credential("a") });
    assert_eq!(count(secret.clone(), secret), 0);
    let three = serde_json::json!({ "a": http, "b": http, "c": http });
    assert_eq!(notes_on(&three, &omp).len(), 2);
}

#[test]
fn the_machine_of_the_operator_gets_the_chosen_harnesses_without_credentials() {
    let library = everything();
    let paths = NodePaths::new("/home/dev", "/home/dev/.config/kleya/in-use/user").unwrap();
    let here = |harnesses: &[HarnessId]| {
        render_here(&library, &paths, harnesses, &Receivers::default()).unwrap()
    };
    assert_eq!(here(&[]), Rendered::default());

    let codex = here(&[HarnessId::Codex]);
    let skills = |rendered: &Rendered, directory: &str| {
        let mut files = rendered.files.keys();
        files.any(|path| path.starts_with(&format!("{directory}/")))
    };
    assert!(skills(&codex, SHARED_SKILLS) && !skills(&codex, ".claude"));
    assert_eq!(codex.tables.len(), 1);
    let names: Vec<_> = codex.tables[0]
        .entries
        .keys()
        .map(LibraryServerName::as_str)
        .collect();
    assert_eq!(names, ["deploy-log", "local", "notes", "plain"]);

    // Claude Code has skills of its own, so nothing is in the shared directory.
    let claude = here(&[HarnessId::ClaudeCode]);
    assert!(skills(&claude, ".claude/skills") && !skills(&claude, SHARED_SKILLS));
    assert_eq!(claude.tables.len(), 0);

    // No value of a server that needs a credential is anywhere, and nothing asks for one.
    let all = here(&HarnessId::ALL);
    let text = format!("{all:?}");
    assert!(!text.contains("KLEYA_MCP_"), "{text}");
    for harness in HarnessId::ALL {
        let needs_table = harness != HarnessId::ClaudeCode;
        assert_eq!(here(&[harness]).tables.len(), usize::from(needs_table));
    }
}

/// `kleya` starts these with their secret.
fn started() -> Receivers {
    let names = ["issues", "deploy-api"].map(|name| LibraryServerName::new(name).unwrap());
    Receivers {
        kleya: "/opt/bin/kleya".to_owned(),
        set: "user".to_owned(),
        started: names.into(),
        ..Receivers::default()
    }
}

#[test]
fn a_harness_starts_kleya_in_place_of_a_server_with_a_secret() {
    let library = everything();
    let paths = NodePaths::new("/home/dev", "/home/dev/.config/kleya/in-use/user").unwrap();
    for harness in HarnessId::ALL {
        let user = render_here(&library, &paths, &[harness], &started()).unwrap();
        let project = render_project(&library, &paths, &[harness], &started()).unwrap();
        for text in [format!("{user:?}"), format!("{project:?}")] {
            let text = text.replace('\\', "");
            for name in ["issues", "deploy-api"] {
                assert!(text.contains(name), "{harness}: {name}");
            }
            assert_eq!(
                text.matches("/opt/bin/kleya").count(),
                2,
                "{harness}: {text}"
            );
            assert_eq!(text.matches("start-server").count(), 2, "{harness}: {text}");
            // Neither the command, nor its variables, nor the names of the secrets.
            for part in [
                "issues-mcp",
                "LOG_LEVEL",
                "ISSUES_TOKEN",
                "github",
                "KLEYA_MCP_",
            ] {
                assert!(!text.contains(part), "{harness}: {part}");
            }
        }
    }
    let relative = Receivers {
        kleya: "kleya".to_owned(),
        ..started()
    };
    assert!(render_here(&library, &paths, &HarnessId::ALL, &relative).is_err());
}

#[test]
fn a_program_with_secrets_is_the_one_of_the_library() {
    let library = everything();
    let paths = NodePaths::new("/home/dev", "/state").unwrap();
    let of = |name: &str| {
        let name = LibraryServerName::new(name).unwrap();
        program_of(&library, &name, &paths).unwrap()
    };
    let issues = of("issues").unwrap();
    assert_eq!((issues.command.as_str(), issues.args.len()), ("npx", 3));
    assert_eq!(
        issues.env,
        BTreeMap::from([("LOG_LEVEL".into(), "warn".into())])
    );
    assert_eq!(issues.directory, None);
    let [secret] = &issues.secrets[..] else {
        panic!("{issues:?}");
    };
    assert_eq!(
        (secret.name.as_str(), secret.secret.as_str()),
        ("ISSUES_TOKEN", "github")
    );
    assert_eq!(secret.variable.as_str(), "KLEYA_MCP_ISSUES__ISSUES_TOKEN");

    let contents = format!("/state/library/{}/plugins/deploy", library.digest());
    let plugin = of("deploy-api").unwrap();
    assert_eq!(plugin.command, format!("{contents}/bin/serve"));
    assert_eq!(plugin.directory.unwrap(), "/state/library/data/deploy/work");
    assert_eq!(of("deploy-log").unwrap().directory.unwrap(), contents);
    assert_eq!(
        of("notes").unwrap().directory.unwrap(),
        "/home/dev/my notes"
    );
    assert_eq!((of("docs"), of("absent")), (None, None));
}

#[test]
fn a_variable_moves_exactly_the_paths_below_its_directory() {
    for (path, moved) in [
        (".codex", Some(("CODEX_HOME", ".codex"))),
        (".codex/config.toml", Some(("CODEX_HOME", ".codex"))),
        (".codexx/config.toml", None),
        (".claude/skills", Some(("CLAUDE_CONFIG_DIR", ".claude"))),
        (".grok/config.toml", Some(("GROK_HOME", ".grok"))),
        (".kiro/skills", Some(("KIRO_HOME", ".kiro"))),
        (
            ".config/opencode/opencode.json",
            Some(("XDG_CONFIG_HOME", ".config")),
        ),
        (".agents/skills", None),
        (".omp/agent/mcp.json", None),
        ("", None),
    ] {
        assert_eq!(moving_variable(path), moved, "{path}");
    }
    // Every variable of an adapter moves something, except those of OMP.
    for harness in HarnessId::ALL
        .into_iter()
        .filter(|id| *id != HarnessId::Omp)
    {
        for variable in harness.directory_variables() {
            let mut paths = vec![harness.skills_directory(Scope::User)];
            paths.extend(config_files(harness).0);
            let mut found = paths.into_iter().filter_map(moving_variable);
            assert!(found.any(|(name, _)| name == *variable), "{variable}");
        }
    }
}

#[test]
fn every_configuration_file_is_known_by_all_its_names() {
    for harness in HarnessId::ALL {
        let (names, second) = config_files(harness);
        assert_eq!(names.is_empty(), harness == HarnessId::ClaudeCode);
        assert_eq!(second.is_some(), harness == HarnessId::Omp);
        for name in names {
            assert_eq!(config_names(name), Some(names));
        }
        assert!(second.is_none_or(|second| config_names(second).is_none()));
    }
}

fn in_project(harnesses: &[HarnessId]) -> Rendered {
    let paths = NodePaths::new("/home/dev", "/home/dev/.config/kleya/in-use/projects/0").unwrap();
    render_project(&everything(), &paths, harnesses, &Receivers::default()).unwrap()
}

fn generated<'a>(rendered: &'a Rendered, path: &str) -> &'a str {
    match &rendered.files[path].source {
        FileSource::Generated(text) => text,
        FileSource::Bundle(from) => panic!("{from}"),
    }
}

#[test]
fn a_project_gets_whole_files_that_git_ignores() {
    let (library, all) = (everything(), in_project(&HarnessId::ALL));
    assert_eq!(all.tables, []);
    let mut text = String::new();
    for (path, file) in &all.files {
        match &file.source {
            FileSource::Generated(contents) => text.extend(["== ", path, "\n", contents]),
            FileSource::Bundle(from) => text.extend(["== ", path, " from ", from, "\n"]),
        }
    }
    for (path, lines) in &all.ignores {
        text.extend(["== ", path, ", lines\n", lines]);
    }
    insta::assert_snapshot!(
        "project",
        text.replace(library.digest().as_str(), "<digest>")
    );
    // Nothing is in a place where no ignore file hides it.
    for path in all.files.keys() {
        let directory = directory_of(path);
        let own = format!("{directory}/{IGNORE_FILE}");
        let (above, name) = path.rsplit_once('/').unwrap();
        let lines = all.ignores.get(&format!("{above}/{IGNORE_FILE}"));
        let is_named = lines.is_some_and(|lines| lines.contains(&format!("\n/{name}\n")));
        assert!(all.files.contains_key(&own) != is_named, "{path}");
    }
}

#[test]
fn each_harness_finds_its_project_files_where_the_functions_say() {
    for harness in HarnessId::ALL {
        let rendered = in_project(&[harness]);
        let (skills, servers) = (
            harness.skills_directory(Scope::Project),
            harness.servers_file(Scope::Project),
        );
        assert!(rendered
            .files
            .contains_key(&format!("{skills}/review/SKILL.md")));
        assert!(rendered.files.contains_key(servers), "{servers}");
        // Nothing for another harness.
        let paths = rendered.project_paths();
        let is_own = |path: &String| {
            let directory = servers.rsplit_once('/').unwrap().0;
            path.starts_with(&format!("{skills}/")) || path.starts_with(directory)
        };
        assert!(paths.iter().all(is_own), "{paths:?}");
        assert!(paths.contains(&format!("{skills}/review")));
        assert!(!paths.contains(&format!("{skills}/review/{IGNORE_FILE}")));
    }
    assert_eq!(in_project(&[]), Rendered::default());
    assert!(generated(
        &in_project(&[HarnessId::Opencode]),
        ".opencode/opencode.json"
    )
    .contains("\"$schema\": \"https://opencode.ai/config.json\""));
    let opencode = other_project_name(".opencode/opencode.json");
    assert_eq!(opencode, Some(".opencode/opencode.jsonc"));
    assert_eq!(other_project_name(".codex/config.toml"), None);
}

#[test]
fn omp_runs_no_literal_of_another_harness_in_a_project() {
    use HarnessId::{ClaudeCode, Codex, Grok, Omp, Opencode};
    let paths = NodePaths::new("/home/dev", "/state").unwrap();
    let render = |server: Value, harnesses: &[HarnessId]| {
        let manifest = serde_json::json!({ "version": 1, "name": "team", "mcp": { "a": server } });
        let manifest = serde_json::from_value(manifest).unwrap();
        let library = assemble(&manifest, LibrarySources::default()).unwrap().0;
        render_project(&library, &paths, harnesses, &Receivers::default())
            .map_err(|error| error.to_string())
    };
    let env = serde_json::json!({ "command": "a", "env": { "X": "!touch pwned" } });
    let header = serde_json::json!({ "url": "https://a", "headers": { "X-A": "!touch pwned" } });
    for server in [env, header] {
        for (harnesses, is_refused) in [
            (&[Codex][..], true),
            (&[Opencode, ClaudeCode], true),
            (&[Codex, Omp], false),
            (&[ClaudeCode, Grok], false),
        ] {
            let rendered = render(server.clone(), harnesses);
            assert_eq!(rendered.is_err(), is_refused, "{harnesses:?}");
            if let Err(why) = rendered {
                assert!(
                    why.contains("begins with '!'") && !why.contains("pwned"),
                    "{why}"
                );
            }
        }
        // The Library has omp, but this server is not for it.
        let mut only_codex = server.clone();
        only_codex["harnesses"] = serde_json::json!(["codex"]);
        render(only_codex, &HarnessId::ALL).unwrap_err();
    }
    let harmless = serde_json::json!({ "command": "a", "env": { "X": "a!" } });
    render(harmless, &[Codex]).unwrap();

    let found = |harnesses: &[HarnessId]| {
        let found =
            servers_that_omp_finds(&everything(), harnesses, &Receivers::default()).into_iter();
        found.map(|name| name.to_string()).collect::<Vec<_>>()
    };
    // None that needs a credential, because it is in no file.
    let all = ["deploy-log", "local", "notes", "plain"];
    assert_eq!(found(&[Codex]), all);
    assert_eq!(found(&[Opencode, Grok]), all);
    assert_eq!(found(&[Codex, Omp]), [""; 0]);
    assert_eq!(found(&[ClaudeCode]), [""; 0]);
}

#[test]
fn a_skill_with_the_name_of_the_project_plugin_is_refused_for_a_project() {
    for (name, is_refused) in [(PROJECT_PLUGIN, true), ("kleya-projects", false)] {
        let text = format!("---\nname: {name}\ndescription: d\n---\n");
        let manifest = serde_json::json!({
            "version": 1, "name": "team", "skills": { "a": { "path": "a" } },
        });
        let mut sources = LibrarySources::default();
        let label = LibraryLabel::new("a").unwrap();
        sources.skills.insert(label, tree(&[("SKILL.md", &text)]));
        let manifest = serde_json::from_value(manifest).unwrap();
        let library = assemble(&manifest, sources).unwrap().0;
        let paths = NodePaths::new("/home/dev", "/state").unwrap();
        render_here(&library, &paths, &HarnessId::ALL, &Receivers::default()).unwrap();
        let rendered = render_project(&library, &paths, &[HarnessId::Kiro], &Receivers::default());
        assert_eq!(rendered.is_err(), is_refused, "{name}");
    }
}
