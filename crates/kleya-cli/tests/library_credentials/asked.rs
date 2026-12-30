//! The question of `kleya library use`, and what gets no secret from it.

use super::{on_terminal::OnTerminal, Machine, DOCS, MARKER, QUESTION};
use serde_json::Value;
use std::fs;

#[tokio::test]
async fn without_a_yes_at_a_terminal_nothing_is_changed() {
    let machine = Machine::new(DOCS);
    machine.store("docs");
    let (code, out, err) = super::answer(&mut machine.using(&[]));
    assert_eq!((code, out.as_str()), (10, ""), "{err}");
    for part in [
        "for docs (docs-mcp --one)",
        "docs has the variable MODE",
        "Nothing was changed",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert!(!err.contains(MARKER), "{err}");
    // A yes that no person has entered counts for nothing either.
    let mut piped = machine.using(&[]);
    let yes = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut &yes, b"y\n").unwrap();
    std::io::Seek::rewind(&mut &yes).unwrap();
    assert_eq!(super::answer(piped.stdin(yes)).0, 10);
    for line in ["\n", "n\n", "yes please\n"] {
        let (code, out, screen) = machine.answered(&[], line).await;
        assert_eq!((code, out.as_str()), (10, ""), "{line:?}: {screen}");
        assert!(screen.contains("Nothing was changed"), "{screen}");
    }
    // What was typed before the question is no answer to it.
    let mut early = OnTerminal::start(machine.using(&[]), "y\n");
    early.wait_for(QUESTION).await;
    early.enter("\n");
    assert_eq!(early.end().await.0, 10);
    let asked = OnTerminal::start(machine.using(&[]), "");
    asked.wait_for(QUESTION).await;
    asked.interrupt();
    assert_eq!(asked.end().await.0, 130);
    assert!(!machine.state().exists() && !machine.path("home/.claude").exists());
    machine.only_in(&["docs"]);
}

#[tokio::test]
async fn a_plan_and_a_refused_change_ask_nothing() {
    let machine = Machine::new(DOCS);
    machine.store("docs");
    let (code, out, err) = super::answer(&mut machine.using(&["--dry-run"]));
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("this machine\tplanned\n"), "{out}");
    machine.put("home/.codex/config.toml", "[mcp_servers");
    let (code, _, err) = super::answer(&mut machine.using(&[]));
    assert_eq!(code, 2, "{err}");
    assert!(!err.contains("can read and keep"), "{err}");
    assert!(!machine.state().exists());
}

#[tokio::test]
async fn a_yes_counts_for_these_servers_until_one_is_changed() {
    let machine = Machine::new(DOCS);
    machine.store("docs");
    let (code, out, screen) = machine.answered(&["--json"], "y\n").await;
    assert_eq!(code, 0, "{screen}");
    let question = "Allow this for user library 'team' until it is changed or removed? [y/N] ";
    assert!(screen.contains(question), "{screen}");
    assert!(
        screen.contains("each works until its issuer ends it"),
        "{screen}"
    );
    assert!(
        screen.contains("the server 'docs' starts in an empty directory"),
        "{screen}"
    );
    assert!(
        !screen.contains(MARKER) && !out.contains(MARKER),
        "{screen}"
    );
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        json["items"][0]["report"]["credentials_needed"],
        Value::from(Vec::<u8>::new())
    );
    let kleya = machine.path("bin/kleya").to_str().unwrap().to_owned();
    let entry = [&kleya, "library", "start-server", "user", "docs"].map(str::to_owned);
    assert_eq!(machine.entry("docs").unwrap(), entry);
    machine.only_in(&["docs"]);

    // The same again, also with another value of the secret.
    assert_eq!(super::answer(&mut machine.using(&[])).0, 0);
    machine.store_value("docs", &format!("{MARKER}-2"));
    let (code, _, err) = super::answer(&mut machine.using(&[]));
    assert_eq!(code, 0, "{err}");
    assert!(!err.contains("can read and keep"), "{err}");

    // Each change of the definition needs an answer, and so does another server.
    for changed in [
        DOCS.replace("--one", "--two"),
        DOCS.replace("fast", "slow"),
        DOCS.replace("docs-mcp", "other-mcp"),
        DOCS.replace("DOCS_KEY", "OTHER_KEY"),
    ] {
        machine.write(&changed);
        let (code, _, err) = super::answer(&mut machine.using(&[]));
        assert_eq!(code, 10, "{changed}: {err}");
    }
    let second = DOCS.replace("mcp.docs", "mcp.second");
    machine.write(&format!("{DOCS}{second}"));
    let (code, _, err) = super::answer(&mut machine.using(&[]));
    assert_eq!(code, 10, "{err}");
    assert!(
        err.contains("for second (") && !err.contains("for docs ("),
        "{err}"
    );
    assert_eq!(machine.entry("second"), None);
    assert_eq!(machine.answered(&[], "y\n").await.0, 0);
    assert_eq!(machine.entry("second").unwrap()[4], "second");

    // Taken away and used again, it is a new set.
    assert_eq!(machine.run(&["library", "use", "--none"]).0, 0);
    assert!(!machine.state().exists());
    assert_eq!(super::answer(&mut machine.using(&[])).0, 10);
}

#[tokio::test]
async fn a_permission_is_only_for_one_set() {
    let machine = Machine::new(DOCS);
    machine.store("docs");
    assert_eq!(machine.answered(&[], "y\n").await.0, 0);
    let (code, _, err) = super::answer(&mut machine.using(&["--project"]));
    assert_eq!(code, 10, "{err}");
    let (code, _, screen) = machine.answered(&["--project"], "y\n").await;
    assert_eq!(code, 0, "{screen}");
    let project = machine.path("project");
    let question = format!(
        "for library 'team' in the project {} until",
        project.display()
    );
    // A terminal without a width breaks no line.
    assert!(screen.contains(&question), "{screen}");
    let file = project.join(".claude/skills/kleya-project/.mcp.json");
    let entry = super::entry_in(&fs::read_to_string(file).unwrap(), "docs").unwrap();
    assert_eq!((entry[2].as_str(), entry[3].len()), ("start-server", 32));
    let (code, out, err) = machine.started(&entry, |_| {});
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(&format!("key:{MARKER}:")), "{out}");
    // A set that is gone allows nothing, and the other one stays.
    assert_eq!(machine.run(&["library", "use", "--none", "--project"]).0, 0);
    let (code, out, err) = machine.started(&entry, |_| {});
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert_eq!(
        machine.started(&machine.entry("docs").unwrap(), |_| {}).0,
        0
    );
    machine.only_in(&["docs"]);
}

#[tokio::test]
async fn a_change_by_another_command_during_the_question_is_seen() {
    let machine = Machine::new(DOCS);
    machine.store("docs");
    assert_eq!(machine.answered(&[], "y\n").await.0, 0);
    let second = DOCS.replace("mcp.docs", "mcp.second");
    machine.write(&format!("{DOCS}{second}"));
    let mut asked = OnTerminal::start(machine.using(&[]), "");
    asked.wait_for(QUESTION).await;
    assert_eq!(machine.run(&["library", "use", "--none"]).0, 0);
    asked.enter("y\n");
    let (code, out, screen) = asked.end().await;
    assert_eq!(code, 74, "{screen}");
    assert!(
        out.contains("nobody was asked whether the server 'docs'"),
        "{out}"
    );
    assert!(!machine.state().exists());
}

#[test]
fn a_server_whose_secret_cannot_be_read_at_each_start_is_left_out() {
    let servers = format!(
        "{DOCS}[mcp.web]\nurl = \"https://example.com/mcp\"\nbearer = {{ credential = \"web\" }}\n\
         harnesses = [\"codex\", \"claude-code\"]\n\
         [mcp.hub]\ncommand = \"docs-mcp\"\nenv = {{ KEY = {{ credential = \"github\" }} }}\n\
         [mcp.gone]\ncommand = \"docs-mcp\"\nenv = {{ KEY = {{ credential = \"gone\" }} }}\n\
         [mcp.plain]\ncommand = \"docs-mcp\"\n"
    );
    let machine = Machine::new(&servers);
    machine.store("web");
    machine.store("docs");
    let config = "[credentials.docs]\nprovider = \"macos-keychain\"\nselector = \"a\"\n\
                  identity = \"b\"\n";
    machine.put("config.toml", config);
    // Nothing is left to ask about.
    let (code, out, err) = super::answer(&mut machine.using(&["--json"]));
    assert_eq!(code, 1, "{err}");
    for part in [
        "'web' is left out: a harness would have to keep the value of web for a header",
        "'hub' is left out: github is issued anew each time",
        "'gone' is left out: gone is not stored on this machine. Store it with: ",
        "'docs' is left out: credentials.docs of the configuration",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
    let json: Value = serde_json::from_str(&out).unwrap();
    let needed = &json["items"][0]["report"]["credentials_needed"];
    assert_eq!(needed.as_array().unwrap().len(), 4, "{needed}");
    assert!(machine.entry("plain").is_some());
    for name in ["docs", "web", "hub", "gone"] {
        assert_eq!(machine.entry(name), None);
    }
    // A program that supplies every name comes first too.
    machine.put("config.toml", "");
    let mut provided = machine.using(&[]);
    let (code, _, err) = super::answer(provided.env("KLEYA_SESSION_PROVIDER", "/bin/false"));
    assert_eq!(code, 1, "{err}");
    assert!(err.contains("of KLEYA_SESSION_PROVIDER"), "{err}");
}

#[test]
fn of_two_secrets_only_the_missing_one_is_named_as_the_reason() {
    let key = "{ credential = \"docs\" }, OTHER = { credential = \"gone\" }";
    let machine = Machine::new(&format!(
        "[mcp.two]\ncommand = \"docs-mcp\"\nenv = {{ KEY = {key} }}\n"
    ));
    machine.store("docs");
    let (code, _, err) = super::answer(&mut machine.using(&[]));
    assert_eq!(code, 1, "{err}");
    assert!(
        err.contains("'two' is left out: gone is not stored"),
        "{err}"
    );
    assert!(!err.contains("not allowed to have"), "{err}");
    // Now nothing is missing but the answer.
    machine.store("gone");
    let (_, _, err) = machine.run(&["library", "status", "--here"]);
    for name in ["docs", "gone"] {
        let part = format!("'two' is left out: it is not allowed to have {name} yet.");
        assert!(err.contains(&part), "{part}: {err}");
    }
}

#[tokio::test]
async fn status_finds_nothing_wrong_with_a_server_that_gets_its_secret() {
    let machine = Machine::new(DOCS);
    machine.store("docs");
    let (code, _, err) = machine.answered(&["--harness", "claude-code"], "y\n").await;
    assert_eq!(code, 0, "{err}");
    let team = machine.path("team");
    let status = ["library", "status", team.to_str().unwrap(), "--here"];
    let (code, out, err) = machine.run(&status);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!err.contains("cannot start"), "{err}");
    machine.only_in(&["docs"]);
}

#[test]
fn nobody_is_asked_for_a_harness_that_does_not_get_the_server() {
    let machine = Machine::new(&format!("{DOCS}harnesses = [\"codex\"]\n"));
    machine.store("docs");
    let (code, _, err) = super::answer(&mut machine.using(&["--harness", "claude-code"]));
    assert_eq!(code, 0, "{err}");
    assert_eq!(machine.entry("docs"), None);
}
