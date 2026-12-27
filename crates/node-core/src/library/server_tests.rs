use super::*;
use serde_json::{json, Value};

fn server(value: Value) -> Result<LibraryServer> {
    serde_json::from_value(value).map_err(|error| config_invalid(error.to_string()))
}

fn valid(value: Value, plugin: Option<&str>) -> Result<()> {
    let name = LibraryServerName::new("docs").unwrap();
    let plugin = plugin.map(|label| LibraryLabel::new(label).unwrap());
    server(value)?.validate(&name, plugin.as_ref())
}

fn own(value: Value) -> Result<()> {
    valid(value, None)
}

fn of_plugin(value: Value) -> Result<()> {
    valid(value, Some("deploy"))
}

fn token() -> Value {
    json!({ "credential": "docs" })
}

const WITHOUT_ANTIGRAVITY: [&str; 2] = ["codex", "claude-code"];

#[test]
fn a_server_has_the_fields_of_one_kind() {
    for good in [
        json!({ "command": "a" }),
        json!({ "command": "a", "args": [], "env": {}, "cwd": "b", "floating": false }),
        json!({ "url": "https://a" }),
        json!({ "url": "https://a", "headers": {}, "harnesses": ["codex"] }),
    ] {
        own(good.clone()).unwrap_or_else(|e| panic!("{good}: {e}"));
    }
    for bad in [
        json!({}),
        json!({ "command": "a", "url": "https://a" }),
        json!({ "command": "a", "headers": {} }),
        json!({ "command": "a", "bearer": token() }),
        json!({ "url": "https://a", "args": [] }),
        json!({ "url": "https://a", "env": {} }),
        json!({ "url": "https://a", "cwd": "b" }),
        json!({ "url": "https://a", "floating": false }),
        json!({ "command": "a", "type": "stdio" }),
        json!({ "command": "a", "env": { "A": 1 } }),
        json!({ "command": "a", "env": { "A": { "variable": "T" } } }),
        json!({ "command": "a", "harnesses": [] }),
        json!({ "command": "a", "harnesses": ["codex", "codex"] }),
        json!({ "command": "a", "harnesses": ["cursor"] }),
    ] {
        assert!(own(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn equal_servers_are_equal_text() {
    let long = json!({ "command": "a", "args": [], "env": {}, "floating": false });
    let text = serde_json::to_value(server(long).unwrap()).unwrap();
    assert_eq!(text, json!({ "command": "a" }));
    let sorted = server(json!({ "url": "https://a", "harnesses": WITHOUT_ANTIGRAVITY })).unwrap();
    let text = serde_json::to_value(sorted).unwrap();
    assert_eq!(text["harnesses"], json!(["claude-code", "codex"]));
}

#[test]
fn commands_are_names_or_known_paths() {
    let with = |command: &str| json!({ "command": command });
    for good in ["npx-tool", "/opt/a b", "a.b"] {
        own(with(good)).unwrap();
    }
    for bad in ["", "./a", "a/b", "~/a", "-c", "$SHELL", "a\nb", "{{a}}"] {
        assert!(own(with(bad)).is_err(), "{bad:?}");
    }
    for good in ["./bin/a", "node"] {
        of_plugin(with(good)).unwrap();
    }
    for bad in [
        "/bin/a",
        "bin/a",
        "./../a",
        "./",
        "./a//b",
        "${PLUGIN_ROOT}/a",
    ] {
        assert!(of_plugin(with(bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn a_working_directory_stays_below_its_base() {
    let with = |cwd: &str| json!({ "command": "a", "cwd": cwd });
    for good in ["a", "my work/b"] {
        own(with(good)).unwrap();
    }
    for bad in [
        "",
        ".",
        "/a",
        "../a",
        "a/../..",
        "$HOME",
        "${PLUGIN_ROOT}",
        "./a",
    ] {
        assert!(own(with(bad)).is_err(), "{bad:?}");
    }
    for good in [
        "./",
        "./a",
        "${PLUGIN_ROOT}",
        "${PLUGIN_ROOT}/",
        "${PLUGIN_ROOT}/a",
        "${PLUGIN_DATA}/a b",
    ] {
        of_plugin(with(good)).unwrap();
    }
    for bad in [
        "",
        "a",
        "/a",
        "./..",
        ".//a",
        "${PLUGIN_ROOT}/../a",
        "${PLUGIN_ROOT}a",
        "${PLUGIN_DATA}/${PLUGIN_ROOT}",
        "${HOME}/a",
    ] {
        assert!(of_plugin(with(bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn the_working_directory_of_a_plugin_is_bounded_as_a_whole() {
    for (length, good) in [(255, true), (256, true), (257, false)] {
        let cwd = format!("${{PLUGIN_ROOT}}/{}", "a".repeat(length - 15));
        assert_eq!(cwd.len(), length);
        let server = json!({ "command": "a", "cwd": cwd });
        assert_eq!(of_plugin(server).is_ok(), good, "{length}");
    }
}

#[test]
fn placeholders_of_a_plugin_need_a_plugin() {
    let server = json!({
        "command": "a",
        "args": ["${PLUGIN_ROOT}/a"],
        "env": { "A": "${PLUGIN_DATA}" },
    });
    of_plugin(server.clone()).unwrap();
    assert!(own(server).is_err());
    let headers = json!({ "url": "https://a", "headers": { "A": "${PLUGIN_ROOT}" } });
    assert!(of_plugin(headers).is_err());
    for reserved in ["PLUGIN_ROOT", "PLUGIN_DATA"] {
        let server = json!({ "command": "a", "env": { reserved: "/a" } });
        own(server.clone()).unwrap();
        assert!(of_plugin(server).is_err(), "{reserved}");
    }
}

#[test]
fn secrets_must_be_credentials() {
    for name in ["API_TOKEN", "db_password"] {
        let refused = own(json!({ "command": "a", "env": { name: "hunter2" } })).unwrap_err();
        assert!(!refused.to_string().contains("hunter2"));
        own(json!({ "command": "a", "env": { name: token() } })).unwrap();
    }
    for name in ["Authorization", "Cookie", "X-Api-Key"] {
        let with = |value: Value| {
            let headers = json!({ name: value });
            json!({ "url": "https://a", "headers": headers, "harnesses": WITHOUT_ANTIGRAVITY })
        };
        assert!(own(with(json!("x"))).is_err(), "{name}");
        own(with(token())).unwrap();
    }
    assert!(own(json!({ "url": "https://a?api_key=x" })).is_err());
}

#[test]
fn a_credential_names_one_value() {
    let env = |source: Value| own(json!({ "command": "a", "env": { "A": source } }));
    let bearer = |source: Value| {
        own(json!({ "url": "https://a", "bearer": source, "harnesses": ["codex"] }))
    };
    let with = |name: &str| json!({ "credential": name, "variable": "AWS_SESSION_TOKEN" });
    for name in ["docs", "mcp-docs", "github", "gcp", "cloudflare"] {
        env(json!({ "credential": name })).unwrap();
        bearer(json!({ "credential": name })).unwrap();
        let refused = env(with(name)).unwrap_err().to_string();
        assert!(refused.contains("takes no variable"), "{refused}");
        assert!(bearer(with(name)).is_err(), "{name}");
    }
    for name in ["aws", "azure"] {
        env(with(name)).unwrap();
        bearer(with(name)).unwrap();
        let refused = env(json!({ "credential": name })).unwrap_err().to_string();
        assert!(refused.contains("needs a variable"), "{refused}");
    }
    for name in ["agent", "git"] {
        for source in [json!({ "credential": name }), with(name)] {
            let refused = env(source).unwrap_err().to_string();
            assert!(refused.contains("cannot use the preset"), "{refused}");
        }
    }
}

#[test]
fn an_error_about_a_credential_never_repeats_it() {
    const MARKER: &str = "sk-Marker";
    let sources = [
        json!(MARKER),
        json!([MARKER]),
        json!({ "credential": MARKER }),
        json!({ "credential": "aws", "variable": MARKER }),
        json!({ "credential": "docs", "variable": "Marker" }),
        json!({ "credential": "docs", MARKER: "" }),
    ];
    for source in &sources {
        let server = json!({ "url": "https://a", "bearer": source, "harnesses": ["codex"] });
        let refused = own(server).unwrap_err().to_string();
        assert!(!refused.contains("Marker"), "{refused}");
    }
    for source in &sources[1..] {
        let refused = own(json!({ "command": "a", "env": { "A": source } })).unwrap_err();
        assert!(!refused.to_string().contains("Marker"), "{refused}");
    }
}

#[test]
fn headers_are_set_once() {
    let with = |headers: Value, bearer: bool| {
        let mut server = json!({ "url": "https://a", "headers": headers });
        server["harnesses"] = json!(["codex"]);
        if bearer {
            server["bearer"] = token();
        }
        own(server)
    };
    with(json!({ "X-A": "1", "X-B": "1" }), true).unwrap();
    assert!(with(json!({ "X-A": "1", "x-a": "1" }), false).is_err());
    assert!(with(json!({ "authorization": token() }), true).is_err());
    with(json!({ "authorization": token() }), false).unwrap();
}

#[test]
fn names_that_share_a_variable_are_refused() {
    let env = json!({ "command": "a", "env": { "KEY": token(), "key": token() } });
    let refused = own(env).unwrap_err().to_string();
    assert!(refused.contains("KLEYA_MCP_DOCS__KEY"), "{refused}");
    let mixed = json!({ "command": "a", "env": { "KEY": token(), "key": "public" } });
    own(mixed).unwrap();
    let headers = json!({ "X-A": token(), "X_A": token() });
    assert!(
        own(json!({ "url": "https://a", "headers": headers, "harnesses": ["codex"] })).is_err()
    );
}

#[test]
fn antigravity_gets_no_credential_in_a_header() {
    let secret = json!({ "url": "https://a", "bearer": token() });
    // All harnesses are meant. The message names both ways out.
    let refused = own(secret.clone()).unwrap_err().to_string();
    let advice = "Leave it out with harnesses, or give it a server with a command, which gets the \
                  credential in env";
    assert!(refused.contains(advice), "{refused}");
    let mut without = secret.clone();
    without["harnesses"] = json!(WITHOUT_ANTIGRAVITY);
    own(without).unwrap();
    let mut only = secret;
    only["harnesses"] = json!(["antigravity"]);
    assert!(own(only).is_err());
    own(json!({ "url": "https://a", "headers": { "X-A": "1" } })).unwrap();
    own(json!({ "command": "a", "env": { "A": token() } })).unwrap();
}

#[test]
fn omp_gets_no_empty_header() {
    let mut server = json!({ "url": "https://a", "headers": { "X-A": "1", "X-B": "" } });
    let refused = own(server.clone()).unwrap_err().to_string();
    assert!(
        refused.contains("omp leaves out the header 'X-B'"),
        "{refused}"
    );
    server["harnesses"] = json!(["omp"]);
    assert!(own(server.clone()).is_err());
    assert!(of_plugin(server.clone()).is_err());
    server["harnesses"] = json!(["codex", "antigravity"]);
    own(server.clone()).unwrap();
    server["harnesses"] = json!(["omp"]);
    server["headers"] = json!({ "X-A": " ", "X-B": token() });
    own(server).unwrap();
    own(json!({ "command": "a", "env": { "A": "" } })).unwrap();
}

#[test]
fn a_program_is_pinned_or_floating() {
    let mut server = json!({ "command": "npx", "args": ["-y", "a"] });
    assert!(own(server.clone()).is_err());
    server["floating"] = json!(true);
    own(server).unwrap();
    own(json!({ "command": "npx", "args": ["-y", "a@1.2.3"] })).unwrap();
}

#[test]
fn every_list_and_text_is_bounded() {
    let text = |length: usize| "a".repeat(length);
    let map = |count: usize| -> Value {
        let entries = (0..count).map(|at| (format!("A{at}"), json!("x")));
        Value::Object(entries.collect())
    };
    let cases: [(usize, &dyn Fn(usize) -> Value); 7] = [
        (
            LIBRARY_COMMAND_CHARS_MAX,
            &|n| json!({ "command": text(n) }),
        ),
        (
            LIBRARY_COMMAND_CHARS_MAX,
            &|n| json!({ "command": "a", "cwd": text(n) }),
        ),
        (
            LIBRARY_ARGS_MAX,
            &|n| json!({ "command": "a", "args": vec!["x"; n] }),
        ),
        (
            LIBRARY_ENV_MAX,
            &|n| json!({ "command": "a", "env": map(n) }),
        ),
        (
            LIBRARY_HEADERS_MAX,
            &|n| json!({ "url": "https://a", "headers": map(n) }),
        ),
        (4_096, &|n| json!({ "command": "a", "args": [text(n)] })),
        (
            4_096,
            &|n| json!({ "command": "a", "env": { "A": text(n) } }),
        ),
    ];
    for (at, (max, case)) in cases.iter().enumerate() {
        own(case(max - 1)).unwrap();
        own(case(*max)).unwrap();
        assert!(own(case(max + 1)).is_err(), "case {at}");
    }
}

#[test]
fn credentials_are_listed_with_their_variables() {
    let name = LibraryServerName::new("docs").unwrap();
    let server = server(json!({
        "url": "https://a",
        "headers": { "X-Key": token(), "X-Public": "1" },
        "bearer": { "credential": "github" },
    }));
    let server = server.unwrap();
    let found = server.credentials(&name).unwrap();
    let found: Vec<_> = found
        .iter()
        .map(|c| (c.name, c.source.credential.as_str(), c.variable.as_str()))
        .collect();
    let expected = [
        ("Authorization", "github", "KLEYA_MCP_DOCS__AUTHORIZATION"),
        ("X-Key", "docs", "KLEYA_MCP_DOCS__X_KEY"),
    ];
    assert_eq!(found, expected);
}
