//! A Library for one process of a harness.

use super::*;
use serde_json::json;

const STATE: &str = "/home/dev/.config/kleya/in-use/run/0";

fn run(harness: HarnessId, with_skills: bool) -> Result<RenderedRun> {
    let paths = NodePaths::new("/home/dev", STATE).unwrap();
    render_run(
        &everything(),
        &paths,
        harness,
        with_skills,
        &Receivers::default(),
    )
}

fn library(manifest: Value, sources: LibrarySources) -> Library {
    let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
    assemble(&manifest, sources).unwrap().0
}

#[test]
fn a_process_gets_what_it_can_read_from_outside() {
    let digest = everything().digest().to_string();
    for harness in [HarnessId::ClaudeCode, HarnessId::Codex, HarnessId::Opencode] {
        let run = run(harness, harness != HarnessId::Codex).unwrap();
        let mut text = String::new();
        for arg in &run.args {
            text.extend([arg, "\n"]);
        }
        if let Some((name, value)) = &run.variable {
            text.extend([name, "=", value, "\n"]);
        }
        for (path, file) in &run.files {
            match &file.source {
                FileSource::Generated(contents) => text.extend(["== ", path, "\n", contents]),
                FileSource::Bundle(from) => text.extend(["== ", path, " from ", from, "\n"]),
            }
        }
        // A server with a credential is left out, and nothing names its variable.
        assert!(!text.contains("KLEYA_MCP_"), "{text}");
        for name in ["docs", "issues", "deploy-api"] {
            assert!(!text.contains(&format!("\"{name}\"")), "{text}");
            assert!(!text.contains(&format!("mcp_servers.{name}=")), "{text}");
        }
        assert!(text.contains(STATE));
        insta::assert_snapshot!(format!("run-{harness}"), text.replace(&digest, "<digest>"));
    }
}

#[test]
fn a_harness_that_would_get_less_than_expected_is_refused() {
    use HarnessId::{Antigravity, ClaudeCode, Codex, Grok, Kiro, Omp, Opencode};
    let refused = |harness, with_skills| run(harness, with_skills).unwrap_err().to_string();
    let error = refused(HarnessId::Codex, true);
    assert!(error.contains("--without-skills"), "{error}");
    for harness in [Antigravity, Grok, Kiro, Omp] {
        let error = refused(harness, false);
        assert!(
            error.contains("cannot get a Library for one process"),
            "{error}"
        );
        assert_eq!(merged_files(harness).user, []);
    }
    for harness in [ClaudeCode, Opencode] {
        let files = run(harness, false).unwrap().files;
        assert!(
            files.keys().all(|path| !path.contains("skills")),
            "{files:?}"
        );
    }

    let paths = NodePaths::new("/home/dev", STATE).unwrap();
    let secret = json!({ "command": "a", "env": { "TOKEN": credential("docs") } });
    let manifest = json!({
        "version": 1,
        "name": "team",
        "harnesses": ["claude-code", "codex"],
        "skills": { "s": { "path": "s" } },
        "mcp": { "secret": secret },
    });
    let mut sources = LibrarySources::default();
    let skill = tree(&[("SKILL.md", "---\nname: s\ndescription: d\n---\n")]);
    sources
        .skills
        .insert(LibraryLabel::new("s").unwrap(), skill);
    let library = library(manifest, sources);
    let answer = |harness, with_skills| {
        let run = render_run(
            &library,
            &paths,
            harness,
            with_skills,
            &Receivers::default(),
        );
        run.map_err(|error| error.to_string())
    };
    assert!(answer(ClaudeCode, true).is_ok());
    for harness in [ClaudeCode, Codex] {
        let error = answer(harness, false).unwrap_err();
        assert!(error.contains("has nothing for"), "{error}");
    }
    // Naming it in the Library would not help.
    let error = answer(Grok, true).unwrap_err();
    assert!(error.contains("for one process"), "{error}");
    let error = answer(Opencode, true).unwrap_err();
    assert!(
        error.contains("is not for the harness 'opencode'"),
        "{error}"
    );
}

#[test]
fn an_argument_of_codex_is_one_line_with_the_same_value() {
    let hostile = "a 'b' \"c\" \\ '''\"\"\" # {} = é";
    let manifest = json!({
        "version": 1,
        "name": "team",
        "mcp": {
            "a": { "command": "x", "args": [hostile, ""], "env": { "A": hostile } },
            "b-1": { "url": "https://example.com/?a=b", "headers": { "X-A": hostile } },
        },
    });
    let library = library(manifest, LibrarySources::default());
    let paths = NodePaths::new("/home/dev", STATE).unwrap();
    let run = render_run(
        &library,
        &paths,
        HarnessId::Codex,
        true,
        &Receivers::default(),
    )
    .unwrap();
    assert_eq!(run.args.len(), 4);
    assert_eq!(run.merged.len(), 2);
    for (pair, (name, entry)) in run.args.chunks(2).zip(&run.merged) {
        assert_eq!(pair[0], "-c");
        // Codex divides it at the first '=' and reads the rest as TOML.
        let (key, value) = pair[1].split_once('=').unwrap();
        assert_eq!(key, format!("mcp_servers.{name}"));
        assert!(!value.contains('\n'));
        let read: toml_edit::DocumentMut = format!("x = {value}").parse().unwrap();
        let read = read["x"].as_inline_table().unwrap();
        for (field, expected) in entry.as_object().unwrap() {
            match expected {
                Value::String(text) => assert_eq!(read[field].as_str(), Some(text.as_str())),
                Value::Array(items) => {
                    let read = read[field].as_array().unwrap().iter();
                    let read: Vec<_> = read.map(|item| item.as_str().unwrap()).collect();
                    assert_eq!(json!(read), json!(items));
                }
                _ => {
                    let (key, text) = expected.as_object().unwrap().iter().next().unwrap();
                    let read = read[field].as_inline_table().unwrap();
                    assert_eq!(read[key].as_str(), text.as_str());
                }
            }
        }
    }
}
