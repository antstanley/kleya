use super::*;
use serde_json::json;

const TOML: (ConfigFormat, &[&str]) = (ConfigFormat::Toml, &["mcp_servers"]);
const JSON: (ConfigFormat, &[&str]) = (ConfigFormat::Jsonc, &["mcp", "servers"]);

type Format = (ConfigFormat, &'static [&'static str]);

fn name(raw: &str) -> LibraryServerName {
    LibraryServerName::new(raw).unwrap()
}

#[allow(clippy::needless_pass_by_value)] // `json!` makes a value.
fn fields(value: Value) -> Fields {
    value.as_object().unwrap().clone()
}

/// Text that a server can have, with what could end a string or begin a comment.
fn ours() -> Fields {
    fields(json!({
        "command": "/bin/sh",
        "args": ["-c", "exec \"$@\" # 'x' \\ ''' \"\"\"", "", "ä\u{202e}"],
        "env": { "LOG_LEVEL": "warn", "A_1": "// no comment" },
        "oauth": false,
    }))
}

fn open(text: &str, format: Format) -> Edited<ConfigFile<'static>> {
    ConfigFile::open(Some(text.as_bytes()), format.0, format.1)
}

fn attach(text: &str, format: Format) -> String {
    let mut file = open(text, format).unwrap();
    file.set(&name("ours"), &[], &ours()).unwrap();
    file.set(&name("second"), &[], &fields(json!({ "url": "u" })))
        .unwrap();
    String::from_utf8(file.finish().unwrap()).unwrap()
}

fn detach(text: &str, format: Format, kept: usize) -> String {
    let mut file = open(text, format).unwrap();
    for server in ["ours", "second", "absent"] {
        file.remove(&name(server)).unwrap();
    }
    file.prune(kept).unwrap();
    String::from_utf8(file.finish().unwrap()).unwrap()
}

/// Lines with a comment of the user, without the ones that contain a string of ours.
fn comments(text: &str) -> Vec<&str> {
    let marks = text.match_indices("USER").map(|(at, _)| &text[at..]);
    marks
        .map(|rest| rest.split_whitespace().next().unwrap())
        .collect()
}

/// Attach and detach, and check what a user and a harness see after each step.
fn round_trip(text: &str, format: Format) -> String {
    let before = open(text, format).unwrap();
    let kept = before.depth().unwrap();
    let attached = attach(text, format);
    let file = open(&attached, format).unwrap();
    assert_eq!(
        file.entry(&name("ours")),
        Ok(Some(Entry::Fields(ours()))),
        "{attached}"
    );
    assert_eq!(comments(&attached), comments(text), "{attached}");
    let detached = detach(&attached, format, kept);
    let after = open(&detached, format).unwrap();
    assert_eq!(
        after.document.value(),
        before.document.value(),
        "{detached}"
    );
    assert_eq!(comments(&detached), comments(text), "{detached}");
    detached
}

#[test]
fn toml_is_the_same_after_attach_and_detach() {
    for text in [
        "",
        "# USER1\n",
        "model = \"x\" # USER1\n\n[mcp_servers.mine] # USER2\ncommand = 'a'\n# USER3\n\n[other]\n\
         z = [ 1,\n 2, # USER4\n]\n# USER5\n",
        "mcp_servers = { mine = { command = \"a\" } } # USER1\n",
        "mcp_servers.mine.command = \"a\"\nb = 1979-05-27\n",
        "[mcp_servers]\n# USER1\n\n[z]\n[mcp_servers.b]\nc=1e3\n",
        "[mcp_servers]\n",
        "[mcp_servers.mine.tools.x]\na=1\n[mcp_servers.mine]\ncommand='x'\n",
        "  indented   =   1\n\t[  a . \"b\" ]\n[[list]]\nx=1\n# USER1\n[[list]]\nx=2\n",
        "a = \"\"\"x\r\ny\"\"\"\n",
        "a = 1\r\nb = 2 # USER1\r\n\r\n[x]\r\ny = '''\r\nz'''\r\n",
        "\u{feff}a = 1\n",
        "\"mcp_servers\" = {}\n",
        "[mcp_servers]\nmine.command = 'a'\n",
        "n = nan\ni = inf\nd = 0xff\n",
    ] {
        assert_eq!(round_trip(text, TOML), text);
    }
    // Only the end of the last line is new.
    assert_eq!(round_trip("a = 1", TOML), "a = 1\n");
    assert_eq!(round_trip("a = 1\r\nb = 2", TOML), "a = 1\r\nb = 2\r\n");
}

#[test]
fn json_is_the_same_after_attach_and_detach() {
    for text in [
        "{\n  // USER1\n  \"a\": 1 // USER2\n}\n",
        "{\n  \"mcp\": {\n    // USER1\n    \"servers\": {\n      \"x\": {}, // USER2\n\
         \x20     /* USER3 */\n    }\n  }\n}\n",
        "{\r\n  \"a\": 1\r\n}\r\n",
        "\u{feff}{\n  \"a\": 1\n}\n",
        "{\n\t\"mcp\": {\n\t\t\"timeout\": 5\n\t},\n\t\"z\": 1.50e2\n}",
        "{\n  \"a\": \"\\u00e4\\n // no comment\",\n}",
        "{}",
        "/* USER1 */ {\n  \"a\": [1, 2 /* USER2 */]\n} // USER3\n",
    ] {
        assert_eq!(round_trip(text, JSON), text);
    }
    // An object on one line gets a line for each property. Its values and comments stay.
    for text in [
        "{\"a\":1}",
        "{ \"mcp\": { \"servers\": { \"x\": 1 } } }",
        "{\"mcp\":{\"servers\":{}},\"z\":[1,{\"b\":null}]}",
        "",
        " \n",
        "// USER1\n",
        "{\"a\": 1 /* USER1 */, /* USER2 */ \"b\": true, /* USER3 */ }",
    ] {
        round_trip(text, JSON);
    }
}

#[test]
fn a_new_file_is_blank_again_after_the_last_entry() {
    for format in [TOML, JSON] {
        let mut file = ConfigFile::open(None, format.0, format.1).unwrap();
        assert!(file.is_blank());
        assert_eq!(file.depth(), Ok(0));
        file.set(&name("ours"), &[], &ours()).unwrap();
        assert!(!file.is_blank());
        assert_eq!(file.depth(), Ok(format.1.len()));
        let text = String::from_utf8(file.finish().unwrap()).unwrap();
        assert!(text.ends_with('\n') || format == JSON, "{text}");
        let mut file = open(&text, format).unwrap();
        file.remove(&name("ours")).unwrap();
        file.prune(0).unwrap();
        assert!(file.is_blank());
        // A comment that somebody has added is not blank.
        let mark = if format == TOML {
            "# USER1\n"
        } else {
            "// USER1\n"
        };
        let mut file = open(&format!("{mark}{text}"), format).unwrap();
        file.remove(&name("ours")).unwrap();
        file.prune(0).unwrap();
        assert!(!file.is_blank());
        assert!(String::from_utf8(file.finish().unwrap())
            .unwrap()
            .contains(mark));
    }
}

#[test]
fn only_empty_tables_that_kleya_created_are_removed() {
    let text = "{\"mcp\": {\"servers\": {}}}";
    for (kept, left) in [
        (0, json!({})),
        (1, json!({"mcp": {}})),
        (2, json!({"mcp": {"servers": {}}})),
    ] {
        let mut file = open(text, JSON).unwrap();
        file.prune(kept).unwrap();
        assert_eq!(file.document.value(), Ok(left));
    }
    for text in [
        "{\"mcp\": {\"servers\": { /* USER1 */ }}}",
        "{\"mcp\": {\"servers\": {\"x\": 1}}}",
        "{\"mcp\": {\"timeout\": 1}}",
    ] {
        let mut file = open(text, JSON).unwrap();
        file.prune(0).unwrap();
        assert_eq!(file.finish().unwrap(), text.as_bytes());
    }
    for text in ["# USER1\n[mcp_servers]\n", "[mcp_servers.x]\n"] {
        let mut file = open(text, TOML).unwrap();
        file.prune(0).unwrap();
        assert_eq!(file.finish().unwrap(), text.as_bytes());
    }
}

#[test]
fn an_update_keeps_the_fields_of_others() {
    let next = fields(json!({ "command": "new", "args": [] }));
    for (format, text) in [
        (
            TOML,
            "[mcp_servers.ours]\ncommand = \"old\" # USER1\nenabled = false\nenv = { A = \"1\" }\n\
             \n[mcp_servers.ours.tools.search]\napproval_mode = \"approve\" # USER2\n",
        ),
        (
            TOML,
            "[mcp_servers]\nours = { command = \"old\", enabled = false, env = { A = \"1\" }, \
             tools.search.approval_mode = \"approve\" }\n",
        ),
        (
            TOML,
            "[mcp_servers.ours.env]\nA = \"1\"\n[mcp_servers.ours]\ncommand = \"old\"\n\
             enabled = false\n[mcp_servers.ours.args]\nx = 1\n[mcp_servers.ours.tools.search]\n\
             approval_mode = \"approve\"\n",
        ),
        (
            JSON,
            "{\"mcp\": {\"servers\": {\"ours\": {\"command\": \"old\", // USER1\n\"enabled\": \
             false, \"env\": {\"A\": \"1\"}, \"tools\": {\"search\": {\"approval_mode\": \
             \"approve\" /* USER2 */}}}}}}",
        ),
    ] {
        let mut file = open(text, format).unwrap();
        file.set(&name("ours"), &["env", "absent"], &next).unwrap();
        let after = String::from_utf8(file.finish().unwrap()).unwrap();
        let wanted = json!({
            "command": "new",
            "args": [],
            "enabled": false,
            "tools": { "search": { "approval_mode": "approve" } },
        });
        let entry = open(&after, format).unwrap().entry(&name("ours"));
        assert_eq!(entry, Ok(Some(Entry::Fields(fields(wanted)))), "{after}");
        assert_eq!(comments(&after), comments(text), "{after}");
        // The same once more changes nothing.
        let mut file = open(&after, format).unwrap();
        file.set(&name("ours"), &["env"], &next).unwrap();
        assert_eq!(String::from_utf8(file.finish().unwrap()).unwrap(), after);
    }
}

#[test]
fn a_comment_above_an_entry_stays_when_the_entry_goes() {
    let entry = "[mcp_servers.ours]\ncommand = \"x\"\n";
    for (before, after) in [
        ("# USER1\n", "\n[z]\na = 1\n"),
        (
            "a = 1\n\n# USER1\n# USER2\n",
            "# USER3\n[[z]]\na = 1\n[[z]]\na = 2\n",
        ),
        ("# USER1\n", "# USER2\n"),
        ("# USER1\n", ""),
    ] {
        let text = format!("{before}{entry}{after}");
        assert_eq!(detach(&text, TOML, 0), format!("{before}{after}"));
    }
    // An entry that somebody has written as a key goes with its line, and the comment stays too.
    for (before, line, after) in [
        (
            "[mcp_servers]\n# USER1\n",
            "ours = { a = 1 } # x\n",
            "# USER2\nb.a = 1\n[z]\n",
        ),
        ("[mcp_servers]\n# USER1\n", "ours.a = 1\n", "b.a = 1\n"),
        (
            "[mcp_servers]\nb.a = 1\n# USER1\n",
            "ours.a = 1\n",
            "# USER2\n[z]\na = 1\n",
        ),
        ("[mcp_servers]\nb.a = 1\n\n# USER1\n", "ours.a = 1\n", ""),
        ("a = 1\n# USER1\n", "mcp_servers.ours.a = 1\n", "b = 1\n"),
        ("a = 1\n# USER1\n", "mcp_servers.ours.a = 1\n", "[z]\n"),
    ] {
        let text = format!("{before}{line}{after}");
        assert_eq!(detach(&text, TOML, 1), format!("{before}{after}"));
    }
    let nested = "# USER1\n[mcp_servers.ours.env]\nA = \"1\"\n[b]\n";
    assert_eq!(detach(nested, TOML, 0), "# USER1\n[b]\n");
}

#[test]
fn a_file_that_cannot_be_edited_safely_is_refused() {
    let deep = |open: &str, close: &str| open.repeat(20_000) + &close.repeat(20_000);
    let deep_toml = format!("a = {}", deep("[", "]"));
    let deep_json = format!("{{\"a\": {}}}", deep("[", "]"));
    let deep_objects = deep("{\"a\":", "}");
    for (format, text, cause) in [
        (TOML, "a = 1\na = 2\n", LibraryCause::Syntax),
        (
            TOML,
            "[mcp_servers.x]\n[mcp_servers.x]\n",
            LibraryCause::Syntax,
        ),
        (TOML, "a = \n", LibraryCause::Syntax),
        (TOML, deep_toml.as_str(), LibraryCause::Syntax),
        (TOML, "a = 1\r\nb = 2\n", LibraryCause::Layout),
        (TOML, "a.x = 1\nb = 2\na.y = 3\n", LibraryCause::Layout),
        (TOML, "mcp_servers = 1\n", LibraryCause::Shape),
        (TOML, "[[mcp_servers]]\n", LibraryCause::Shape),
        (JSON, "{\"a\": 1, \"a\": 2}", LibraryCause::Syntax),
        (JSON, "{\"a\": 1, \"\\u0061\": 2}", LibraryCause::Syntax),
        (
            JSON,
            "{\"x\": [{\"a\": 1, \"a\": 1}]}",
            LibraryCause::Syntax,
        ),
        (JSON, "{\"a\": 1", LibraryCause::Syntax),
        (JSON, "{\"a\": 1 \"b\": 2}", LibraryCause::Syntax),
        (JSON, "{'a': 1}", LibraryCause::Syntax),
        (JSON, "{a: 1}", LibraryCause::Syntax),
        (JSON, "{\"a\": 0x10}", LibraryCause::Syntax),
        (JSON, "{\"a\": \"\\ud800\"}", LibraryCause::Syntax),
        (JSON, deep_json.as_str(), LibraryCause::Syntax),
        (JSON, deep_objects.as_str(), LibraryCause::Syntax),
        (JSON, "{} {}", LibraryCause::Syntax),
        (JSON, "[]", LibraryCause::Shape),
        (JSON, "null", LibraryCause::Shape),
        (JSON, "{\"mcp\": []}", LibraryCause::Shape),
        (JSON, "{\"mcp\": {\"servers\": \"x\"}}", LibraryCause::Shape),
    ] {
        let shown = &text[..text.len().min(60)];
        assert_eq!(open(text, format).err(), Some(cause), "{shown}");
    }
    let refused = ConfigFile::open(Some(b"a = '\xff'\n"), TOML.0, TOML.1);
    assert_eq!(refused.err(), Some(LibraryCause::Syntax));
}

#[test]
fn a_document_as_deep_as_the_parser_allows_is_edited() {
    let nested = |depth: usize| format!("{{\"a\": {}{}}}\n", "[".repeat(depth), "]".repeat(depth));
    for depth in [1, 400] {
        round_trip(&nested(depth), JSON);
    }
    assert_eq!(open(&nested(600), JSON).err(), Some(LibraryCause::Syntax));
}

#[test]
fn the_size_is_bounded_before_and_after() {
    let max = LIBRARY_CONFIG_BYTES_MAX;
    for (size, cause) in [
        (max - 1, None),
        (max, None),
        (max + 1, Some(LibraryCause::Size)),
    ] {
        let text = "#".repeat(size - 1) + "\n";
        assert_eq!(open(&text, TOML).err(), cause);
    }
    let small = attach("", TOML).len();
    for (size, fits) in [(max - 1, true), (max, true), (max + 1, false)] {
        let text = "#".repeat(size - small - 1) + "\n";
        let mut file = open(&text, TOML).unwrap();
        file.set(&name("ours"), &[], &ours()).unwrap();
        file.set(&name("second"), &[], &fields(json!({ "url": "u" })))
            .unwrap();
        assert_eq!(
            file.finish().err(),
            (!fits).then_some(LibraryCause::Size),
            "{size}"
        );
    }
}

#[test]
fn what_stands_at_a_name_is_told_apart() {
    let text = "{\"mcp\": {\"docs\": {}, \"timeout\": 5, \"servers\": {\"a\": {}, \"b\": 1}}}";
    let file = open(text, JSON).unwrap();
    assert_eq!(
        file.entry(&name("a")),
        Ok(Some(Entry::Fields(Fields::new())))
    );
    assert_eq!(file.entry(&name("b")), Ok(Some(Entry::Other)));
    assert_eq!(file.entry(&name("c")), Ok(None));
    for (server, found) in [
        ("docs", true),
        ("timeout", false),
        ("servers", false),
        ("a", false),
    ] {
        assert_eq!(
            file.has_server_at(&["mcp"], &name(server)),
            Ok(found),
            "{server}"
        );
    }
    // An entry that is no table cannot get fields, and nothing is lost.
    let mut file = open(text, JSON).unwrap();
    assert!(file.set(&name("b"), &[], &ours()).is_err());
}

#[test]
fn a_document_in_which_another_value_changed_is_never_written() {
    for (format, before, after) in [
        (TOML, "a = 1\n", "a = 2\n"),
        (TOML, "a = 1\n", "a = \"1\"\n"),
        (TOML, "a = 1979-05-27\n", "a = 1979-05-28\n"),
        (TOML, "a = 1\n", ""),
        (
            TOML,
            "[mcp_servers.x]\ncommand = \"a\"\n",
            "[mcp_servers.x]\ncommand = \"b\"\n",
        ),
        (JSON, "{\"a\": 1.0}", "{\"a\": 1}"),
        (JSON, "{\"a\": 1}", "{\"a\": 1, \"b\": null}"),
        (
            JSON,
            "{\"mcp\": {\"servers\": {\"x\": 1}}}",
            "{\"mcp\": {\"servers\": {}}}",
        ),
    ] {
        let mut file = open(before, format).unwrap();
        file.set(&name("ours"), &[], &ours()).unwrap();
        assert!(file.finish().is_ok());
        // As if the editor had done more than it was asked to.
        file.document = parse(after, format.0).unwrap();
        assert_eq!(file.finish().err(), Some(LibraryCause::Layout), "{after}");
    }
}

#[test]
fn fields_are_there_only_with_the_same_value() {
    let entry = fields(json!({ "url": "1", "mine": true }));
    for (wanted, is_there) in [
        (json!({}), true),
        (json!({ "url": "1" }), true),
        (json!({ "url": "2" }), false),
        (json!({ "url": "1", "headers": {} }), false),
    ] {
        assert_eq!(
            has_fields(&entry, &fields(wanted.clone())),
            is_there,
            "{wanted}"
        );
    }
}

#[test]
fn a_table_with_only_spaces_is_empty() {
    let mut file = open("{\"mcp\": {\"servers\": { \n }}}", JSON).unwrap();
    file.prune(0).unwrap();
    assert_eq!(file.document.value(), Ok(json!({})));
}

#[test]
fn a_new_value_stays_at_the_place_of_the_old_one() {
    for (format, text) in [
        (
            TOML,
            "[mcp_servers.ours]\n# USER1\ncommand = \"old\" # USER2\n\n# USER3\nenabled = false\n",
        ),
        (
            TOML,
            "# USER1\nmcp_servers.ours.command = \"old\" # USER2\n# USER3\nb = 1\n",
        ),
        (
            TOML,
            "[mcp_servers]\n# USER1\nours = { enabled = false, command = \"old\" } # USER2\n",
        ),
        (
            JSON,
            "{\n  \"mcp\": {\n    \"servers\": {\n      \"ours\": {\n        // USER1\n        \
             \"command\": \"old\", // USER2\n        \"enabled\": false\n      }\n    }\n  }\n}\n",
        ),
    ] {
        let mut file = open(text, format).unwrap();
        let next = fields(json!({ "command": "new" }));
        file.set(&name("ours"), &[], &next).unwrap();
        let after = String::from_utf8(file.finish().unwrap()).unwrap();
        assert_eq!(after, text.replace("old", "new"));
    }
}

#[test]
fn only_json_that_every_parser_takes_is_strict() {
    for strict in [
        "",
        " \n\t\r",
        "{}",
        "{\"a\": [1, 1e999, \"// \u{e4}\"]}\r\n",
        // Only what is outside of a string counts.
        "{\"url\": \"https://a/*\", \"b\": \"*/ ,} ,]\", \"c\": \"\u{feff}\"}",
        "[]",
    ] {
        assert!(is_strict_json(strict.as_bytes()), "{strict:?}");
    }
    for loose in [
        "{} // a",
        "/* a */ {}",
        "{\"a\": 1,}",
        "[1,]",
        "\u{feff}{}",
        "\u{feff}",
        "// a",
        "{} {}",
        "{",
        "\u{a0}{}",
        "{\"a\": \"\t\"}",
    ] {
        assert!(!is_strict_json(loose.as_bytes()), "{loose:?}");
    }
}

#[test]
fn two_servers_of_one_name_are_mixed_if_a_field_of_the_old_one_stays() {
    let entry = json!({ "command": "ours", "args": [], "env": { "A": "1" } });
    let entries = BTreeMap::from([(name("ours"), entry)]);
    for (text, is_mixed) in [
        ("", false),
        ("x = 1\nmcp_servers = 1", false),
        ("[mcp_servers.other]\nurl = 'x'", false),
        ("[mcp_servers.ours]\ncommand = 'a'\nargs = ['b']", false),
        (
            "[mcp_servers.ours]\ncommand = 'a'\nenv = { A = '2' }",
            false,
        ),
        ("[mcp_servers.ours]\nenabled = false", true),
        ("[mcp_servers.ours.env]\nB = '2'", true),
        ("\u{feff}mcp_servers.ours.url = 'x'", true),
    ] {
        let found = mixed_server(text.as_bytes(), TOML, &entries).unwrap();
        assert_eq!(found.is_some(), is_mixed, "{text}");
    }
    let text = "{ /* a */ \"mcp\": { \"servers\": { \"ours\": { \"url\": \"x\" } }, } }";
    let found = mixed_server(text.as_bytes(), JSON, &entries).unwrap();
    assert_eq!(found, Some(name("ours")));
    let broken = mixed_server(b"[", TOML, &entries);
    assert_eq!(broken, Err(LibraryCause::Syntax));
}

#[test]
fn a_value_becomes_one_line_of_toml_or_nothing() {
    let line = to_toml_line(&Value::Object(ours())).unwrap();
    let text = format!("[mcp_servers]\nours = {line}\n");
    assert!(!line.contains('\n'));
    let file = open(&text, TOML).unwrap();
    assert_eq!(file.entry(&name("ours")), Ok(Some(Entry::Fields(ours()))));
    assert_eq!(to_toml_line(&json!({ "a": null })), None);
    assert_eq!(to_toml_line(&json!("a\nb")), None);
}
