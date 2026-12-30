//! Credentials for one process of a harness.

use super::{on_terminal::OnTerminal, Machine, DOCS, MARKER, QUESTION};
use std::process::Command;

/// Beside [`DOCS`]: one with a URL, and one whose value is issued anew.
const OTHERS: &str = "[mcp.web]\nurl = \"https://example.com/mcp\"\n\
                      bearer = { credential = \"web\" }\n\
                      harnesses = [\"claude-code\", \"codex\", \"opencode\"]\n\
                      [mcp.hub]\ncommand = \"docs-mcp\"\n\
                      env = { TRACKER_KEY = { credential = \"github\" }, TRACKER_URL = \"x\" }\n";
/// A harness that shows its arguments and files, the names in its environment and their values if
/// they are the right ones, and starts every program with a secret.
const HARNESS: &str = r#"echo "args:$(tr '\0' ' ' < /proc/$$/cmdline)"
echo "kleya:$(tr '\0' ' ' < /proc/$PPID/cmdline)"
for name in $(env | grep ^KLEYA_MCP_ | sed 's/=.*//' | sort); do
  echo "env:$name:$(printenv $name)"
done
grep -rl marker-value "$HOME/.config/kleya/in-use" && echo "in a file"
grep -rq --include=.mcp.json --include="opencode.json*" "https://example.com/mcp" "$HOME/.config/kleya/in-use/run" && echo "has web"
for id in $(ls "$HOME/.config/kleya/in-use/run"); do
  echo "id:$id"
  for name in docs hub; do
    echo "start:$name"; kleya library start-server $id $name 2>&1
  done
done
exit 0
"#;
/// Issues a value for `github`, and knows nothing else. The file does not have the value itself.
const PLUGIN: &str = r#"case "$1 $2" in
  "describe github") echo '{"identity":"someone","verified":true}' ;;
  "issue github") echo '{"identity":"someone","verified":true,"expires":4102444800,' \
    '"values":{"GH_TOKEN":"marker-''value-0815"}}' ;;
  *) exit 1 ;;
esac
"#;

fn machine(servers: &str) -> Machine {
    let machine = Machine::new(servers);
    machine.program("bin/claude", HARNESS);
    machine.program("bin/codex", HARNESS);
    let opencode = format!("if [ \"$1\" = --version ]; then echo 1.19.6; exit; fi\n{HARNESS}");
    machine.program("bin/opencode", &opencode);
    machine.program("bin/kleya-auth-github", PLUGIN);
    let config = format!(
        "[capabilities]\nbin_dir = \"{}\"\n",
        machine.path("bin").display()
    );
    machine.put("config.toml", &config);
    machine
}

fn starting(machine: &Machine, harness: &str) -> Command {
    let library = machine.path("team");
    machine.kleya(&[
        "library",
        "run",
        library.to_str().unwrap(),
        "--",
        harness,
        "hi",
    ])
}

/// The part of `out` after `start:<name>`.
fn part<'a>(out: &'a str, name: &str) -> &'a str {
    let (_, part) = out.split_once(&format!("start:{name}\n")).unwrap();
    part.split("\nstart:").next().unwrap()
}

#[tokio::test]
async fn a_harness_and_its_servers_get_both_kinds_for_one_process() {
    let machine = machine(&format!("{DOCS}{OTHERS}"));
    machine.store("docs");
    machine.store("web");
    for harness in ["claude", "opencode"] {
        let mut terminal = OnTerminal::start(starting(&machine, harness), "");
        let first = format!("Allow this for library 'team' until {harness} ends? [y/N] ");
        terminal.wait_for(&first).await;
        terminal.enter("y\n");
        terminal.wait_for("Authorize github someone").await;
        terminal
            .wait_for("for hub (docs-mcp) on this machine? [y/N] ")
            .await;
        terminal.enter("y\n");
        let last = format!("Send them to this machine for {harness} and these servers");
        terminal.wait_for(&last).await;
        terminal.enter("y\n");
        let (code, out, screen) = terminal.end().await;
        assert_eq!(code, 0, "{out}{screen}");
        assert!(!screen.contains(MARKER), "{screen}");
        assert!(
            screen.contains("for web (https://example.com/mcp)"),
            "{screen}"
        );

        // The stored one of a program is not in the environment of the harness.
        let env: Vec<_> = out
            .lines()
            .filter(|line| line.starts_with("env:"))
            .collect();
        let hub = format!("env:KLEYA_MCP_HUB__TRACKER_KEY:{MARKER}");
        let web = format!("env:KLEYA_MCP_WEB__AUTHORIZATION:Bearer {MARKER}");
        assert_eq!(env, [hub, web]);
        for line in out
            .lines()
            .filter(|line| line.contains("args:") || line.contains("kleya:"))
        {
            assert!(!line.contains(MARKER), "{line}");
        }
        // What the line of a server does not show is named before the question about it.
        let rest = screen.find("  hub has the variable TRACKER_URL").unwrap();
        assert!(rest < screen.find("Authorize github").unwrap(), "{screen}");
        for name in ["docs", "hub"] {
            let line = format!("the server '{name}' starts in an empty directory");
            assert_eq!(screen.matches(&line).count(), 1, "{screen}");
        }
        assert!(!screen.contains("'web' starts in"), "{screen}");
        assert!(!out.contains("in a file"), "{out}");
        assert!(!screen.contains("is left out"), "{screen}");
        assert!(out.contains("\nhas web\n"), "{out}");
        assert!(
            part(&out, "docs").contains(&format!("key:{MARKER}:\n")),
            "{out}"
        );
        assert!(
            part(&out, "hub").contains(&format!("key::{MARKER}\n")),
            "{out}"
        );
        // Neither server has a variable that is for another one.
        assert!(!part(&out, "docs").contains("has:"), "{out}");
        assert!(!part(&out, "hub").contains("has:"), "{out}");
        assert!(part(&out, "hub").contains("/library/start:"), "{out}");
        assert!(!machine.state().exists());

        // The permission has ended with the run.
        let id = out
            .lines()
            .find_map(|line| line.strip_prefix("id:"))
            .unwrap();
        let (code, out, err) = machine.run(&["library", "start-server", id, "docs"]);
        assert_eq!((code, out.as_str()), (2, ""), "{err}");
    }
    machine.only_in(&["docs", "web"]);
}

/// `kleya` cannot remove what it has written then.
#[tokio::test]
async fn a_permission_ends_with_the_harness_also_if_kleya_was_killed() {
    let machine = machine(DOCS);
    machine.store("docs");
    // Without `kleya`, the harness still has the lock.
    let script = "kill -9 $PPID; sleep 1; id=$(ls \"$HOME/.config/kleya/in-use/run\")\n\
                  kleya library start-server $id docs > \"$HOME/got\" 2>&1\n";
    machine.program("bin/claude", script);
    let mut terminal = OnTerminal::start(starting(&machine, "claude"), "");
    terminal.wait_for(QUESTION).await;
    terminal.enter("y\n");
    let runs = machine.state().join("run");
    let library = machine.path("home/got");
    let has_ended = || {
        let got = std::fs::read_to_string(&library).unwrap_or_default();
        got.contains("path:")
    };
    for _ in 0..600 {
        if has_ended() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let got = std::fs::read_to_string(&library).unwrap();
    assert!(got.contains(&format!("key:{MARKER}:")), "{got}");
    let run = std::fs::read_dir(&runs).unwrap().next().unwrap().unwrap();
    let id = run.file_name().into_string().unwrap();
    let mut last = (0, String::new(), String::new());
    for _ in 0..600 {
        last = machine.run(&["library", "start-server", &id, "docs"]);
        if last.0 != 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!((last.0, last.1.as_str()), (2, ""), "{}", last.2);
    let why = "the harness of this run has ended";
    assert!(last.2.contains(why), "{}", last.2);
    assert!(run.path().exists());
}

#[tokio::test]
async fn without_an_answer_no_harness_is_started() {
    let machine = machine(&format!("{DOCS}{OTHERS}"));
    machine.store("docs");
    machine.store("web");
    let (code, out, err) = super::answer(&mut starting(&machine, "claude"));
    assert_eq!((code, out.as_str()), (10, ""), "{err}");
    assert!(err.contains("No program was started"), "{err}");
    // A no to any question is one to all.
    for answers in [&["n\n"][..], &["y\n", "n\n"], &["y\n", "y\n", "\n"]] {
        let mut terminal = OnTerminal::start(starting(&machine, "claude"), "");
        for (count, line) in answers.iter().enumerate() {
            while terminal.screen().matches(QUESTION).count() <= count {
                terminal.wait_for(QUESTION).await;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            terminal.enter(line);
        }
        let (code, out, screen) = terminal.end().await;
        assert_eq!((code, out.as_str()), (10, ""), "{answers:?}: {screen}");
    }
    assert!(!machine.state().exists());

    // Only servers with a URL: the words for a machine and not for a Node.
    machine.write(OTHERS.split("[mcp.hub]").next().unwrap());
    let (code, _, err) = super::answer(&mut starting(&machine, "claude"));
    assert_eq!(code, 10, "{err}");
    assert!(
        err.contains("web") && err.contains("No program was started"),
        "{err}"
    );
}

#[tokio::test]
async fn codex_gets_no_value_in_its_environment() {
    let machine = machine(&format!("{DOCS}{OTHERS}"));
    machine.store("docs");
    machine.store("web");
    let mut terminal = OnTerminal::start(starting(&machine, "codex"), "");
    terminal.wait_for("until codex ends? [y/N] ").await;
    terminal.enter("y\n");
    let (code, out, screen) = terminal.end().await;
    assert_eq!(code, 0, "{screen}");
    assert!(!out.contains("env:"), "{out}");
    assert!(
        part(&out, "docs").contains(&format!("key:{MARKER}:")),
        "{out}"
    );
    assert!(part(&out, "hub").contains("nobody has allowed it"), "{out}");
    let args = out.lines().next().unwrap();
    assert!(
        args.contains("start-server") && !args.contains("docs-mcp"),
        "{args}"
    );
    for name in ["hub", "web"] {
        let said = format!("the server '{name}' is left out");
        assert!(screen.contains(&said), "{screen}");
    }
}

/// A refusal that no answer changes comes before the question, and so does a missing source.
#[test]
fn nobody_is_asked_in_vain() {
    let machine = machine(DOCS);
    let (code, out, err) = super::answer(&mut starting(&machine, "claude"));
    // The Library has nothing else for it.
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    machine.write(&format!("{DOCS}[mcp.plain]\ncommand = \"docs-mcp\"\n"));
    let (code, _, err) = super::answer(&mut starting(&machine, "claude"));
    assert_eq!(code, 0, "{err}");
    let why = "'docs' is left out: docs is not stored on this machine. Store it with: ";
    assert!(err.contains(why), "{err}");
    machine.store("docs");
    let mixed = "[mcp_servers.docs]\nenv = { A = \"b\" }\ncommand = \"x\"\n";
    machine.put("home/.codex/config.toml", mixed);
    let (code, _, err) = super::answer(&mut starting(&machine, "codex"));
    assert_eq!(code, 2, "{err}");
    assert!(!err.contains("can read and keep"), "{err}");
}
