use super::*;
use crate::library::{
    limits::{
        LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_CREDENTIAL_VALUES_MAX, LIBRARY_FILES_MAX,
        LIBRARY_INDEX_BYTES_MAX, LIBRARY_MANIFEST_BYTES_MAX, LIBRARY_PLUGINS_MAX,
        LIBRARY_SERVERS_MAX, LIBRARY_SKILLS_MAX,
    },
    HarnessId, LibraryServerName,
};
use kleya_core::Blake3Digest;
use serde_json::{json, Value};

const PLUGIN: &str =
    r#"{"$schema":"https://agent-plugins.org/schemas/1.1.0/plugin.schema.json","name":"p"}"#;

fn tree(files: &[(&str, &str)]) -> LibraryTree {
    let files = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), file(text)));
    files.collect()
}

fn file(text: &str) -> LibraryFile {
    LibraryFile {
        contents: text.into(),
        executable: text.starts_with("#!"),
    }
}

fn skill(name: &str) -> String {
    format!("---\nname: {name}\ndescription: d\n---\n")
}

fn mcp(servers: &Value) -> String {
    let schema = "https://agent-plugins.org/schemas/1.0.3/mcp.schema.json";
    json!({ "$schema": schema, "mcpServers": servers }).to_string()
}

/// Assemble with one directory of skills `s` and one plugin `p`, which get `entry` and `files`.
fn build(
    more: &Value,
    skills: Option<LibraryTree>,
    plugin: Option<(Value, LibraryTree)>,
) -> Result<(Library, Vec<Note>)> {
    let mut manifest = json!({ "version": 1, "name": "team" });
    let label = |text: &str| LibraryLabel::new(text).unwrap();
    let mut sources = LibrarySources::default();
    if let Some(files) = skills {
        manifest["skills"] = json!({ "s": { "path": "s" } });
        sources.skills.insert(label("s"), files);
    }
    if let Some((mut entry, files)) = plugin {
        entry["path"] = json!("p");
        manifest["plugins"] = json!({ "p": entry });
        sources.plugins.insert(label("p"), files);
    }
    for (key, value) in more.as_object().unwrap() {
        manifest[key] = value.clone();
    }
    let manifest = serde_json::from_value(manifest).map_err(|e| config_invalid(e.to_string()))?;
    assemble(&manifest, sources)
}

fn with_skills(files: &[(&str, &str)]) -> Result<(Library, Vec<Note>)> {
    build(&json!({}), Some(tree(files)), None)
}

fn with_plugin(entry: Value, files: &[(&str, &str)]) -> Result<(Library, Vec<Note>)> {
    let mut files = tree(files);
    files
        .entry("plugin.json".into())
        .or_insert_with(|| file(PLUGIN));
    build(&json!({}), None, Some((entry, files)))
}

fn reason<T: std::fmt::Debug>(result: Result<T>) -> String {
    result.unwrap_err().to_string()
}

#[test]
fn an_entry_is_one_skill_or_a_directory_of_skills() {
    let (one, notes) =
        with_skills(&[("SKILL.md", &skill("a")), ("x/run.sh", "#!/bin/sh")]).unwrap();
    let index = one.index();
    assert_eq!(index.skills.values().collect::<Vec<_>>(), ["skills/a"]);
    let files: Vec<_> = index
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.executable))
        .collect();
    assert_eq!(
        files,
        [("skills/a/SKILL.md", false), ("skills/a/x/run.sh", true)]
    );
    assert_eq!(notes, Vec::new());

    let (a, b) = (skill("a"), skill("b"));
    // The directory does not decide the name.
    let many = [
        ("one/SKILL.md", &*a),
        ("b/SKILL.md", &*b),
        ("README.md", "x"),
    ];
    let (many, notes) = with_skills(&many).unwrap();
    assert_eq!(many.index().skills.len(), 2);
    assert!(notes[0].note.contains("README.md"));
    assert!(many.contents("skills/README.md").is_none());

    for bad in [
        vec![],
        vec![("README.md", "x")],
        vec![("a/SKILL.md", &*a), ("b/x.md", "x")],
        vec![("a/SKILL.md", &*a), ("b/SKILL.md", &*a)],
        vec![("a/SKILL.md", &*a), (".b/SKILL.md", &*b)],
        vec![("a/b/SKILL.md", &*a)],
    ] {
        assert!(with_skills(&bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_skill_cannot_smuggle_a_plugin_or_hooks() {
    let a = skill("a");
    for hidden in [
        ".claude-plugin/plugin.json",
        ".mcp.json",
        "x/.env",
        "x/.y/z",
    ] {
        let refused = reason(with_skills(&[("SKILL.md", &a), (hidden, "{}")]));
        assert!(refused.contains("begin with '.'"), "{refused}");
        // The same holds for a skill of a plugin.
        let path = format!("skills/a/{hidden}");
        assert!(with_plugin(json!({}), &[("skills/a/SKILL.md", &a), (&path, "{}")]).is_err());
    }
    let hooks = "---\nname: b\ndescription: d\nhooks: {}\n---\n";
    assert!(with_skills(&[("SKILL.md", hooks)]).is_err());
    for nested in ["x/SKILL.md", "x/skill.MD"] {
        assert!(with_skills(&[("SKILL.md", &a), (nested, hooks)]).is_err());
        let (_, notes) = with_skills(&[("SKILL.md", &a), (nested, &skill("b"))]).unwrap();
        assert!(notes[0].note.contains("further skill 'b'"), "{notes:?}");
    }
}

#[test]
fn notes_name_what_a_skill_can_do() {
    let text = "---\nname: a\ndescription: d\nallowed-tools: Bash\nmodel: x\n---\n!`date`\n";
    let (_, notes) = with_skills(&[("SKILL.md", text), ("agents/openai.yaml", "")]).unwrap();
    assert_eq!(notes.len(), 4, "{notes:?}");
    assert!(notes.iter().all(|note| note.item == "skill a"));
}

#[test]
fn settings_for_codex_are_noted_at_every_depth() {
    let (a, b) = (skill("a"), skill("b"));
    for path in [
        "agents/openai.yaml",
        "x/agents/openai.yaml",
        "Agents/OpenAI.yaml",
    ] {
        let files = [("SKILL.md", &*a), ("x/SKILL.md", &*b), (path, "")];
        let (_, notes) = with_skills(&files).unwrap();
        let named = notes.iter().any(|note| note.note.starts_with(path));
        assert!(named, "{path}: {notes:?}");
    }
    let other = [("SKILL.md", &*a), ("x-agents/openai.yaml", "")];
    assert_eq!(with_skills(&other).unwrap().1, Vec::new());
}

#[test]
fn paths_must_work_on_every_file_system() {
    let a = skill("a");
    for bad in ["x\\y", "ä", "../x", "X/a", "SKILL.md/x"] {
        let files = [("SKILL.md", &*a), ("x/A", ""), (bad, "")];
        assert!(with_skills(&files).is_err(), "{bad}");
    }
    let prefix = "skills/a/".len();
    for (length, good) in [(255, true), (256, true), (257, false)] {
        let path = "b".repeat(length - prefix);
        let found = with_skills(&[("SKILL.md", &a), (&path, "")]);
        assert_eq!(found.is_ok(), good, "{length}");
    }
}

#[test]
fn a_plugin_gives_its_skills_and_servers() {
    let servers = mcp(&json!({
        "api": { "type": "stdio", "command": "./bin/api", "cwd": "./data" },
        "web": { "type": "streamable-http", "url": "https://a", "headers": { "X-A": "1" } },
    }));
    let token = json!({ "credential": "github" });
    let entry = json!({ "mcp": {
        "api": { "env": { "A": token }, "harnesses": ["codex"] },
        "web": { "bearer": token, "harnesses": ["codex", "grok"] },
    } });
    let a = skill("a");
    let files = [
        ("skills/a/SKILL.md", &*a),
        ("mcp.json", &*servers),
        ("bin/api", "not executable"),
    ];
    let (library, notes) = with_plugin(entry, &files).unwrap();
    let index = library.index();
    assert_eq!(
        index.skills.values().collect::<Vec<_>>(),
        ["plugins/p/skills/a"]
    );
    assert_eq!(index.servers.len(), 2);
    let named: Vec<_> = notes.iter().map(|note| note.note.as_str()).collect();
    assert_eq!(
        named,
        [
            "'bin/' is sent with the package",
            "the file that it starts is not executable",
        ]
    );
    let missing = [("mcp.json", &*servers)];
    assert!(reason(with_plugin(json!({}), &missing)).contains("no file of the plugin"));
}

#[test]
fn unsupported_parts_need_omit() {
    let sse = mcp(&json!({ "old": { "type": "sse", "url": "https://a" } }));
    let extended = mcp(&json!({ "a": { "type": "stdio", "command": "a", "extensions": {} } }));
    let manifest = PLUGIN.replace("\"name\"", "\"extensions\":{},\"name\"");
    for (path, text, omit) in [
        ("hooks.json", "{}", "hooks"),
        ("plugin.json", &*manifest, "extensions"),
        ("com.example/a", "", "extensions"),
        (".claude-plugin/plugin.json", "{}", "extensions"),
        ("mcp.json", &*sse, "mcp.old"),
        ("mcp.json", &*extended, "extensions"),
    ] {
        let refused = reason(with_plugin(json!({}), &[(path, text)]));
        assert!(
            refused.contains(&format!("omit = [\"{omit}\"]")),
            "{refused}"
        );
        let (library, _) = with_plugin(json!({ "omit": [omit] }), &[(path, text)]).unwrap();
        let sent = matches!(path, "plugin.json" | "mcp.json");
        assert_eq!(
            library.contents(&format!("plugins/p/{path}")).is_some(),
            sent
        );
        let unused = reason(with_plugin(json!({ "omit": [omit] }), &[]));
        assert!(unused.contains("does not have"), "{unused}");
        assert!(with_plugin(json!({ "omit": [omit, omit] }), &[(path, text)]).is_err());
    }
    for unknown in ["skills", "mcp", "mcp.", "hooks.json", ""] {
        assert!(
            with_plugin(json!({ "omit": [unknown] }), &[]).is_err(),
            "{unknown}"
        );
    }
}

#[test]
fn a_directory_that_only_lists_plugins_is_left_out_without_omit() {
    let list = |entry: Value| json!({ "name": "p", "plugins": [entry] }).to_string();
    let source = json!({ "source": "local", "path": "./" });
    let listed = list(json!({ "name": "p", "source": source, "category": "Coding",
        "policy": { "installation": "AVAILABLE", "authentication": "ON_INSTALL" } }));
    for path in [
        ".agents/plugins/marketplace.json",
        ".claude-plugin/marketplace.json",
    ] {
        // An entry that omits it, as was needed before, stays valid.
        for entry in [json!({}), json!({ "omit": ["extensions"] })] {
            let (library, notes) = with_plugin(entry, &[(path, &listed)]).unwrap();
            assert_eq!(library.contents(&format!("plugins/p/{path}")), None);
            let note = &notes[0].note;
            assert!(note.contains("only lists plugins"), "{note}");
        }
    }
    let marketplace = (".agents/plugins/marketplace.json", listed.as_str());
    let adds = |field: &str| list(json!({ "name": "p", "source": "./", field: {} }));
    let (hooks, themes, unknown) = (adds("hooks"), adds("themes"), adds("newParts"));
    for (path, text) in [
        (".agents/skills/a/SKILL.md", "text"),
        (".agents/plugins/other.json", listed.as_str()),
        (".agents/x/marketplace.json", hooks.as_str()),
        (".agents/x/marketplace.json", themes.as_str()),
        (".agents/x/marketplace.json", unknown.as_str()),
        (".agents/x/marketplace.json", "{}"),
        (".agents/x/marketplace.json", "no JSON"),
    ] {
        let refused = reason(with_plugin(json!({}), &[marketplace, (path, text)]));
        for part in [path, "'.agents/'", "omit = [\"extensions\"]"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
        let omitted = json!({ "omit": ["extensions"] });
        let (library, _) = with_plugin(omitted, &[marketplace, (path, text)]).unwrap();
        assert_eq!(library.contents(&format!("plugins/p/{path}")), None);
    }
}

#[test]
fn settings_of_a_plugin_replace_nothing() {
    let servers = mcp(&json!({
        "api": { "type": "stdio", "command": "a", "env": { "A": "1" } },
        "web": { "type": "streamable-http", "url": "https://a", "headers": { "X-A": "1" } },
    }));
    let token = json!({ "credential": "github" });
    for (name, settings) in [
        ("other", json!({})),
        ("api", json!({ "env": { "A": token } })),
        ("api", json!({ "bearer": token })),
        ("api", json!({ "headers": { "X": token } })),
        ("api", json!({ "env": { "B": "literal" } })),
        ("api", json!({ "command": "b" })),
        (
            "web",
            json!({ "headers": { "X-A": token }, "harnesses": ["codex"] }),
        ),
        (
            "web",
            json!({ "headers": { "x-a": token }, "harnesses": ["codex"] }),
        ),
        ("web", json!({ "env": { "A": token } })),
        ("web", json!({ "floating": true })),
    ] {
        let entry = json!({ "mcp": { name: settings } });
        assert!(
            with_plugin(entry, &[("mcp.json", &servers)]).is_err(),
            "{name} {settings}"
        );
    }
}

#[test]
fn a_package_must_be_a_neutral_plugin() {
    let entry = || json!({});
    assert!(build(&json!({}), None, Some((entry(), tree(&[])))).is_err());
    let schema = "https://agent-plugins.org/schemas/1.1.0/plugin.schema.json";
    let mut bad = vec!["{".into(), "[]".into(), format!("{PLUGIN} x")];
    bad.push(PLUGIN.replace("\"name\":\"p\"", "\"name\":\"p\",\"name\":\"q\""));
    for other in [
        "2.0.0/plugin",
        "1.1/plugin",
        "1.1.0/mcp",
        "1.x.0/plugin",
        "1.1.0.0/plugin",
    ] {
        bad.push(PLUGIN.replace("1.1.0/plugin", other));
    }
    for name in ["", "A", "-a", "a.", "a--b", "a..b", "a b", &"a".repeat(65)] {
        bad.push(json!({ "$schema": schema, "name": name }).to_string());
    }
    for text in bad {
        assert!(
            with_plugin(entry(), &[("plugin.json", &text)]).is_err(),
            "{text}"
        );
    }
    let longest = json!({ "$schema": schema, "name": "a".repeat(64), "x": 1 }).to_string();
    let (_, notes) = with_plugin(entry(), &[("plugin.json", &longest)]).unwrap();
    assert!(notes[0].note.contains("unknown field 'x'"));

    let stdio = json!({ "type": "stdio", "command": "a" });
    let mut bad = vec![mcp(&json!([])), "{}".into()];
    bad.push(mcp(&json!({ "a": stdio })).replace("1.0.3", "2.0.3"));
    bad.push(mcp(&json!({ "a": stdio })).replace("}}}", "},\"a\":{\"type\":\"sse\"}}}"));
    bad.push(mcp(
        &json!({ "a": { "type": "stdio", "command": "a", "url": "https://a" } }),
    ));
    bad.push(mcp(&json!({ "a": { "type": "stdio" } })));
    bad.push(mcp(
        &json!({ "a": { "type": "streamable-http", "command": "a" } }),
    ));
    bad.push(mcp(
        &json!({ "a": { "type": "stdio", "command": "a", "x": 1 } }),
    ));
    bad.push(mcp(&json!({ "a": { "command": "a" } })));
    bad.push(mcp(&json!({ "A": stdio })));
    bad.push(mcp(
        &json!({ "a": { "type": "stdio", "command": "a", "env": { "A_TOKEN": "x" } } }),
    ));
    for (kind, field) in [
        ("stdio", json!({ "command": "a", "headers": {} })),
        ("streamable-http", json!({ "url": "https://a", "args": [] })),
        ("streamable-http", json!({ "url": "https://a", "env": {} })),
        (
            "streamable-http",
            json!({ "url": "https://a", "cwd": "./a" }),
        ),
    ] {
        let mut server = field;
        server["type"] = json!(kind);
        bad.push(mcp(&json!({ "a": server })));
    }
    for text in bad {
        assert!(
            with_plugin(entry(), &[("mcp.json", &text)]).is_err(),
            "{text}"
        );
    }
}

#[test]
fn skills_of_a_plugin_have_the_name_of_their_directory() {
    let a = skill("a");
    with_plugin(json!({}), &[("skills/a/SKILL.md", &a)]).unwrap();
    for path in [
        "skills/b/SKILL.md",
        "skills/SKILL.md",
        "skills/A/SKILL.md",
        "skills/a/b/SKILL.md",
    ] {
        assert!(with_plugin(json!({}), &[(path, &a)]).is_err(), "{path}");
    }
}

#[test]
fn an_error_about_json_quotes_nothing() {
    let text = r#"{"$schema":"x","mcpServers":{"a":{"type":"hunter2"}}}"#;
    let refused = reason(with_plugin(json!({}), &[("mcp.json", text)]));
    assert!(
        !refused.contains("hunter2") && refused.contains("line 1"),
        "{refused}"
    );
}

#[test]
fn names_are_used_once_in_the_whole_library() {
    let a = skill("a");
    let both = |skills: LibraryTree, plugin: LibraryTree, more: Value| {
        build(&more, Some(skills), Some((json!({}), plugin)))
    };
    let plugin = tree(&[("plugin.json", PLUGIN), ("skills/a/SKILL.md", &a)]);
    let twice = both(tree(&[("SKILL.md", &a)]), plugin, json!({}));
    assert!(reason(twice).contains("two skills"));
    let servers = mcp(&json!({ "x": { "type": "stdio", "command": "a" } }));
    let plugin = tree(&[("plugin.json", PLUGIN), ("mcp.json", &servers)]);
    let own = json!({ "mcp": { "x": { "command": "b" } } });
    assert!(reason(both(tree(&[("SKILL.md", &a)]), plugin, own)).contains("two servers"));
}

#[test]
fn the_manifest_is_checked() {
    let entry = json!({ "path": "a" });
    let server = json!({ "command": "a", "harnesses": ["grok"] });
    build(&json!({ "harnesses": ["grok", "codex"] }), None, None).unwrap();
    for bad in [
        json!({ "version": 2 }),
        json!({ "version": "1" }),
        json!({ "name": "kleya-library" }),
        json!({ "name": "A" }),
        json!({ "harnesses": [] }),
        json!({ "harnesses": ["codex", "codex"] }),
        json!({ "default": true }),
        json!({ "skills": { "A": entry } }),
        json!({ "skills": { "a": { "path": "../a" } } }),
        json!({ "skills": { "a": { "path": "/a" } } }),
        json!({ "skills": { "a": { "path": "a/.git" } } }),
        json!({ "skills": { "a": { "path": "a", "name": "b" } } }),
        json!({ "plugins": { "a": { "path": "" } } }),
        json!({ "plugins": { "a": {} } }),
        json!({ "mcp": { "kleya-library": { "command": "a" } } }),
        json!({ "harnesses": ["codex"], "mcp": { "a": server } }),
    ] {
        assert!(build(&bad, None, None).is_err(), "{bad}");
    }
}

type Build<'a> = &'a dyn Fn(usize) -> Result<(Library, Vec<Note>)>;

#[test]
fn every_count_is_bounded() {
    let servers = |count: usize| {
        let all = (0..count).map(|at| (format!("s{at}"), json!({ "command": "a" })));
        build(&json!({ "mcp": Value::Object(all.collect()) }), None, None)
    };
    let credentials = |count: usize| {
        let token = json!({ "credential": "github" });
        let env = (0..count).map(|at| (format!("A{at}"), token.clone()));
        let server = json!({ "command": "a", "env": Value::Object(env.collect()) });
        build(&json!({ "mcp": { "a": server } }), None, None)
    };
    let skills = |count: usize| {
        let all = (0..count).map(|at| (format!("s{at}/SKILL.md"), file(&skill(&format!("s{at}")))));
        build(&json!({}), Some(all.collect()), None)
    };
    let files = |count: usize| {
        let mut all = tree(&[("SKILL.md", &skill("a"))]);
        all.extend((1..count).map(|at| (format!("f{at}"), file(""))));
        build(&json!({}), Some(all), None)
    };
    let cases: [(usize, Build<'_>); 5] = [
        (LIBRARY_SERVERS_MAX, &servers),
        (LIBRARY_CREDENTIAL_VALUES_MAX, &credentials),
        (LIBRARY_SKILLS_MAX, &skills),
        (LIBRARY_FILES_MAX, &files),
        (LIBRARY_PLUGINS_MAX, &plugins),
    ];
    for (at, (max, case)) in cases.iter().enumerate() {
        case(max - 1).unwrap();
        case(*max).unwrap();
        let refused = reason(case(max + 1));
        assert!(
            refused.contains(&format!("more than {max}")),
            "case {at}: {refused}"
        );
    }
}

fn plugins(count: usize) -> Result<(Library, Vec<Note>)> {
    let labels = (0..count).map(|at| format!("p{at}"));
    let entries = labels.clone().map(|label| (label, json!({ "path": "p" })));
    let manifest = json!({
        "version": 1,
        "name": "team",
        "plugins": Value::Object(entries.collect()),
    });
    let mut sources = LibrarySources::default();
    for label in labels {
        let files = tree(&[("plugin.json", PLUGIN)]);
        sources.plugins.insert(LibraryLabel::new(label)?, files);
    }
    assemble(&serde_json::from_value(manifest).unwrap(), sources)
}

#[test]
fn files_of_a_package_are_bounded() {
    let padded = |length: usize| format!("{PLUGIN}{}", " ".repeat(length - PLUGIN.len()));
    for (length, good) in [(1, true), (0, true)].map(|(d, g)| (LIBRARY_MANIFEST_BYTES_MAX - d, g)) {
        assert_eq!(
            with_plugin(json!({}), &[("plugin.json", &padded(length))]).is_ok(),
            good
        );
    }
    let large = padded(LIBRARY_MANIFEST_BYTES_MAX + 1);
    assert!(reason(with_plugin(json!({}), &[("plugin.json", &large)])).contains("larger than"));
}

#[test]
fn the_bundle_is_bounded() {
    let sized = |bytes: usize| {
        let mut files = tree(&[("SKILL.md", &skill("a"))]);
        let contents = vec![b'x'; bytes];
        files.insert(
            "data".into(),
            LibraryFile {
                contents,
                executable: false,
            },
        );
        build(&json!({}), Some(files), None)
    };
    // The size has eight digits in the index in each of these cases.
    let rest = sized(10_000_000).unwrap().0.bundle().len() - 10_000_000;
    let largest = LIBRARY_BUNDLE_BYTES_MAX - rest;
    for bytes in [largest - 1, largest] {
        let library = sized(bytes).unwrap().0;
        assert_eq!(library.bundle().len(), bytes + rest);
        library.payload().validate().unwrap();
    }
    assert!(reason(sized(largest + 1)).contains("at most"));
    let mut payload = sized(1).unwrap().0.payload();
    for (size, good) in [(0, false), (1, true), (LIBRARY_BUNDLE_BYTES_MAX + 1, false)] {
        payload.size = size;
        assert_eq!(payload.validate().is_ok(), good, "{size}");
    }
}

#[test]
fn the_index_is_bounded() {
    // Literals of 4,096 characters fill the index. The last one is as long as needed.
    let sized = |last: usize| {
        let long = "x".repeat(4_096);
        let server = |args: Vec<&str>| json!({ "command": "a", "args": args });
        let tail = "x".repeat(last);
        let mut args = vec![&*long; 127];
        args.push(&tail);
        let mcp = json!({ "a": server(vec![&long; 128]), "b": server(args) });
        build(&json!({ "mcp": mcp }), None, None)
    };
    let smallest = sized(1)
        .unwrap()
        .0
        .index()
        .to_canonical_json()
        .unwrap()
        .len();
    let last = LIBRARY_INDEX_BYTES_MAX - smallest + 1;
    assert!((2..4_096).contains(&last), "{last}");
    sized(last - 1).unwrap();
    let library = sized(last).unwrap().0;
    assert_eq!(
        library.index().to_canonical_json().unwrap().len(),
        LIBRARY_INDEX_BYTES_MAX
    );
    assert!(reason(sized(last + 1)).contains("index is larger"));
}

/// A bundle of `index` with the contents of `library`.
fn bundle(index: &str, contents: &[u8]) -> Vec<u8> {
    let length = u32::try_from(index.len()).unwrap().to_be_bytes();
    [&length[..], index.as_bytes(), contents].concat()
}

#[test]
fn a_bundle_survives_the_way_to_a_node() {
    let (library, _) = with_skills(&[("SKILL.md", &skill("a")), ("x", "1")]).unwrap();
    let received = Library::unpack(library.bundle().to_vec()).unwrap();
    assert_eq!(received, library);
    assert_eq!(received.contents("skills/a/x"), Some(&b"1"[..]));
    assert_eq!(
        library.digest().as_str(),
        blake3::hash(library.bundle()).to_hex().as_str()
    );
    // Other contents, an executable bit and another name change the digest.
    let mut executable = tree(&[("SKILL.md", &skill("a")), ("x", "1")]);
    executable.get_mut("x").unwrap().executable = true;
    let others = [
        with_skills(&[("SKILL.md", &skill("a")), ("x", "2")]),
        build(&json!({}), Some(executable), None),
        build(
            &json!({ "name": "b" }),
            Some(tree(&[("SKILL.md", &skill("a")), ("x", "1")])),
            None,
        ),
    ];
    for other in others {
        assert_ne!(other.unwrap().0.digest(), library.digest());
    }
}

#[test]
fn the_digest_of_fixed_contents_never_changes() {
    let (library, _) = with_skills(&[("SKILL.md", &skill("a"))]).unwrap();
    let harnesses = r#"["antigravity","claude-code","codex","grok","kiro","omp","opencode"]"#;
    let files = r#"[{"executable":false,"path":"skills/a/SKILL.md","size":31}]"#;
    let index = format!(
        "{{\"files\":{files},\"harnesses\":{harnesses},\"name\":\"team\",\"plugins\":[],\
         \"servers\":{{}},\"skills\":{{\"a\":\"skills/a\"}},\"version\":1}}"
    );
    assert_eq!(library.bundle(), bundle(&index, skill("a").as_bytes()));
}

fn digest_of(library: &Library, server: &str) -> Blake3Digest {
    let name = LibraryServerName::new(server).unwrap();
    library.server_digest(&name).unwrap().unwrap()
}

#[test]
fn the_digest_of_a_server_covers_its_definition_and_nothing_else() {
    let stdio = json!({"command": "sh", "args": ["-x"], "cwd": "work",
        "env": {"MODE": "a", "KEY": {"credential": "docs"}}});
    let http = json!({"url": "https://a.example", "headers": {"X-Mode": "a"},
        "bearer": {"credential": "docs"}, "harnesses": ["codex"]});
    let of = |server: &Value| {
        let more = json!({"harnesses": ["codex", "grok"], "mcp": {"docs": server}});
        digest_of(&build(&more, None, None).unwrap().0, "docs")
    };
    for (server, field, other) in [
        (&stdio, "command", json!("bash")),
        (&stdio, "args", json!(["-x", "-y"])),
        (&stdio, "cwd", json!("other")),
        (
            &stdio,
            "env",
            json!({"MODE": "b", "KEY": {"credential": "docs"}}),
        ),
        (
            &stdio,
            "env",
            json!({"MODE": "a", "KEY": {"credential": "npm"}}),
        ),
        (
            &stdio,
            "env",
            json!({"MODE": "a", "KEX": {"credential": "docs"}}),
        ),
        (&stdio, "floating", json!(true)),
        (&stdio, "harnesses", json!(["codex"])),
        (&http, "url", json!("https://b.example")),
        (&http, "headers", json!({"X-Mode": "b"})),
        (&http, "bearer", json!({"credential": "npm"})),
    ] {
        let mut changed = server.clone();
        changed[field] = other;
        assert_eq!(of(server), of(server));
        assert_ne!(of(&changed), of(server), "{changed}");
    }
    // Another name, skills and servers around it do not matter.
    let more = json!({"name": "b", "harnesses": ["codex", "grok"],
        "mcp": {"docs": stdio, "web": http}});
    let around = build(&more, Some(tree(&[("SKILL.md", &skill("a"))])), None);
    let around = around.unwrap().0;
    assert_eq!(digest_of(&around, "docs"), of(&stdio));
    assert_eq!(digest_of(&around, "web"), of(&http));
    let unknown = LibraryServerName::new("gone").unwrap();
    assert_eq!(around.server_digest(&unknown).unwrap(), None);
}

#[test]
fn the_digest_of_a_server_of_a_plugin_covers_every_file_of_that_plugin() {
    let servers = mcp(&json!({"api": {"type": "stdio", "command": "./api"}}));
    let of_tree = |files: LibraryTree, label: &str, skills: &str| {
        let own = [
            ("mcp.json", &*servers),
            ("api", "#!a"),
            ("plugin.json", PLUGIN),
        ];
        let mut sources = LibrarySources::default();
        let mut own = tree(&own);
        own.extend(files);
        sources
            .plugins
            .insert(LibraryLabel::new(label).unwrap(), own);
        // Its directory begins with the name of the other one.
        let other = tree(&[("plugin.json", PLUGIN), ("x", skills)]);
        sources
            .plugins
            .insert(LibraryLabel::new("p-2").unwrap(), other);
        sources.skills.insert(
            LibraryLabel::new("s").unwrap(),
            tree(&[("SKILL.md", &skill("a")), ("x", skills)]),
        );
        let manifest = json!({"version": 1, "name": "team", "skills": {"s": {"path": "s"}},
            "plugins": {label: {"path": "p"}, "p-2": {"path": "q"}}});
        let manifest = serde_json::from_value(manifest).unwrap();
        digest_of(&assemble(&manifest, sources).unwrap().0, "api")
    };
    let of = |files: &[(&str, &str)], label, skills| of_tree(tree(files), label, skills);
    let plain = of(&[("x", "12"), ("y", "3")], "p", "1");
    assert_eq!(of(&[("x", "12"), ("y", "3")], "p", "2"), plain);
    for (files, label) in [
        (&[("x", "13"), ("y", "3")][..], "p"),
        // The same bytes, divided in another way or under another path.
        (&[("x", "1"), ("y", "23")], "p"),
        (&[("x", "12"), ("z", "3")], "p"),
        (&[("x", "123")], "p"),
        (&[("x", "12")], "p"),
        (&[("api", "#!b"), ("x", "12"), ("y", "3")], "p"),
        (&[("x", "12"), ("y", "3")], "r"),
    ] {
        assert_ne!(of(files, label, "1"), plain, "{files:?}");
    }
    let mut executable = tree(&[("x", "12"), ("y", "3")]);
    executable.get_mut("x").unwrap().executable = true;
    assert_ne!(of_tree(executable, "p", "1"), plain);
}

#[test]
fn the_digest_of_a_fixed_server_never_changes() {
    let more = json!({"harnesses": ["codex"], "mcp": {"docs": {"command": "sh"}}});
    let (library, _) = build(&more, None, None).unwrap();
    // Otherwise a new version of Kleya would end every approval.
    let definition = r#"{"entry":{"server":{"command":"sh","harnesses":["codex"]}},"files":[]}"#;
    let expected = blake3::hash(&bundle(definition, b""));
    assert_eq!(
        digest_of(&library, "docs").as_str(),
        expected.to_hex().as_str()
    );
}

#[test]
fn a_damaged_bundle_is_refused() {
    let (library, _) = with_skills(&[("SKILL.md", &skill("a")), ("x", "1")]).unwrap();
    let whole = library.bundle();
    for length in [0, 3, 4, 5, 100, whole.len() - 1] {
        assert!(
            Library::unpack(whole[..length].to_vec()).is_err(),
            "{length}"
        );
    }
    assert!(Library::unpack([whole, b"x"].concat()).is_err());
    assert!(Library::unpack(vec![0xff; 64]).is_err());
    assert!(Library::unpack(vec![0; LIBRARY_BUNDLE_BYTES_MAX + 1]).is_err());
}

#[test]
fn a_node_applies_every_rule_again() {
    let a = skill("a");
    let (library, _) = build(
        &json!({ "mcp": { "m": { "command": "a", "env": { "A": "1" } } } }),
        Some(tree(&[("SKILL.md", &a), ("x", "1")])),
        Some((json!({}), tree(&[("plugin.json", PLUGIN)]))),
    )
    .unwrap();
    let json = String::from_utf8(library.index().to_canonical_json().unwrap()).unwrap();
    let contents = [PLUGIN.as_bytes(), a.as_bytes(), b"1"].concat();
    assert_eq!(library.bundle(), bundle(&json, &contents));
    for (from, to) in [
        ("skills/a/x", "skills/a/.x"),
        ("skills/a/x", "skills/b/x"),
        ("skills/a/x", "skills/a/../x"),
        ("skills/a/x", "skills/a/Skill.md"),
        ("skills/a/x", "other"),
        ("skills/a/SKILL.md", "skills/a/OTHER.md"),
        ("\"a\":\"skills/a\"", "\"b\":\"skills/a\""),
        ("\"a\":\"skills/a\"", "\"a\":\"plugins/p\""),
        ("plugins/p/plugin.json", "plugins/p/other.json"),
        ("\"plugins\":[\"p\"]", "\"plugins\":[]"),
        ("\"plugins\":[\"p\"]", "\"plugins\":[\"p\",\"p\"]"),
        ("\"A\":\"1\"", "\"A_TOKEN\":\"1\""),
        ("\"A\":\"1\"", "\"A\":\"$HOME\""),
        ("\"command\":\"a\"", "\"command\":\"npx\""),
        ("\"command\":\"a\"", "\"command\":\"./a\""),
        ("\"version\":1", "\"version\":2"),
        ("\"name\":\"team\"", "\"name\":\"kleya-library\""),
        (
            "\"antigravity\",\"claude-code\"",
            "\"claude-code\",\"antigravity\"",
        ),
        ("\"version\":1", "\"version\":1,\"x\":1"),
        ("\"version\":1", "\"version\": 1"),
        ("\"version\":1", "\"version\":1,\"version\":1"),
        ("\"size\":1}", "\"size\":2}"),
        ("\"size\":1}", "\"size\":18446744073709551615}"),
    ] {
        let changed = json.replacen(from, to, 1);
        assert_ne!(changed, json, "{from}");
        assert!(
            Library::unpack(bundle(&changed, &contents)).is_err(),
            "{to}"
        );
    }
    let name = json
        .replace("skills/a", "skills/b")
        .replace("\"a\":\"", "\"b\":\"");
    assert!(reason(Library::unpack(bundle(&name, &contents))).contains("its name is not 'b'"));
}

#[test]
fn a_server_without_harnesses_gets_those_of_the_library() {
    let more = json!({ "harnesses": ["grok", "codex"], "mcp": { "a": { "command": "a" } } });
    let (library, _) = build(&more, None, None).unwrap();
    let server = library.index().servers.values().next().unwrap();
    let expected = [HarnessId::Codex, HarnessId::Grok];
    assert_eq!(server.server.harnesses.as_deref(), Some(&expected[..]));
}

#[test]
fn a_floating_server_is_noted() {
    let server = json!({ "command": "npx", "args": ["a"], "floating": true });
    let (_, notes) = build(&json!({ "mcp": { "a": server } }), None, None).unwrap();
    assert!(notes[0].item == "server a" && notes[0].note.starts_with("floating"));
}
