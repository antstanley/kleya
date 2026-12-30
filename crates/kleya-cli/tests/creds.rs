//! `kleya creds` as a program: what it takes, refuses and prints. No daemon runs.
//!
//! Not on macOS. There the program has the values in the Keychain of whoever runs the tests, where
//! `store` and `remove` would replace and delete secrets of the same names. The unit tests of
//! `creds` use a Keychain in memory, and run there too.

#![cfg(not(target_os = "macos"))]
#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "on_terminal/mod.rs"]
mod on_terminal;
mod own_config;

use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use on_terminal::{OnTerminal, PATIENCE};
use std::{
    fs,
    io::Write as _,
    os::unix::fs::{symlink, PermissionsExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// No scanner takes it for a real token, and no name or variable can look like it.
const MARKER: &str = "Marker_value.Trailer";
/// Each has letters, because the time in a log line can have any digits.
const MARKER_PARTS: [&str; 3] = ["Marker", "_value", "Trailer"];

struct Home(tempfile::TempDir);

#[derive(Debug)]
struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Home {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        for dir in ["bin", "run"] {
            fs::create_dir(home.path(dir)).unwrap();
            set_mode(&home.path(dir), 0o700);
        }
        let config = format!(
            "[capabilities]\nbin_dir = \"{}\"\n",
            home.path("bin").display()
        );
        fs::write(home.path("config.toml"), config).unwrap();
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path(".config/kleya/creds/secrets")
            .join(format!("{name}.json"))
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
        command
            .env("HOME", self.0.path())
            .env("KLEYA_CONFIG", self.path("config.toml"))
            .env("KLEYA_RUNTIME_DIR", self.path("run"))
            .env_remove("KLEYA_SESSION_PROVIDER")
            .env_remove("KLEYA_SPACES_DIR")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run_with(&self, args: &[&str], input: &str, change: impl FnOnce(&mut Command)) -> Out {
        let mut command = self.command(args);
        command.stdin(Stdio::piped());
        change(&mut command);
        let mut child = command.spawn().unwrap();
        // A command that refuses its arguments does not read.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let done = child.wait_with_output().unwrap();
        Out {
            code: done.status.code().unwrap(),
            stdout: String::from_utf8(done.stdout).unwrap(),
            stderr: own_config::without_config(&String::from_utf8(done.stderr).unwrap()),
        }
    }

    fn run(&self, args: &[&str], input: &str) -> Out {
        self.run_with(args, input, |_| {})
    }

    fn store(&self, name: &str, variable: &str) -> Out {
        let args = ["creds", "store", name, "--variable", variable];
        self.run(&args, MARKER).exits(0)
    }
}

impl Out {
    #[track_caller]
    fn exits(self, code: i32) -> Self {
        assert_eq!(self.code, code, "{self:#?}");
        self
    }

    /// Whether any part of the marker is in the output.
    fn has_marker(&self) -> bool {
        let text = format!("{self:?}");
        MARKER_PARTS.iter().any(|part| text.contains(part))
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_secret_is_stored_shown_and_removed_without_its_value() {
    let home = Home::new();
    let out = home
        .run(&["creds", "store", "agent"], &format!("{MARKER}\n"))
        .exits(0);
    assert!(out
        .stdout
        .starts_with("stored agent as CLAUDE_CODE_OAUTH_TOKEN ("));
    assert!(!out.has_marker());
    assert!(!home.store("npm", "NPM_TOKEN").has_marker());
    assert!(fs::read_to_string(home.file("npm"))
        .unwrap()
        .contains(MARKER));

    let out = home.run(&["creds", "status"], "").exits(0);
    let rows: Vec<Vec<&str>> = out
        .stdout
        .lines()
        .map(|row| row.split('\t').collect())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][..3], ["secret", "agent", "CLAUDE_CODE_OAUTH_TOKEN"]);
    assert_eq!(rows[1][..3], ["secret", "npm", "NPM_TOKEN"]);
    assert_eq!((rows[1][3].len(), rows[1][4]), (16, "not approved"));
    assert!(!out.has_marker());
    let out = home.run(&["creds", "status", "npm"], "").exits(0);
    assert_eq!(out.stdout.lines().count(), 1);

    let json = home.run(&["creds", "status", "--json"], "").exits(0);
    assert!(!json.has_marker());
    let json: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(json["version"], "1");
    let npm = serde_json::json!({
        "name": "npm", "variable": "NPM_TOKEN", "fingerprint": rows[1][3], "approval": null,
    });
    assert_eq!(json["data"]["secrets"][1], npm);
    assert_eq!(json["data"]["complete"], true);
    assert_eq!(json["data"]["deliveries"], serde_json::json!([]));

    for _ in 0..2 {
        home.run(&["creds", "remove", "npm"], "").exits(0);
        assert!(!home.file("npm").exists());
    }
    let out = home.run(&["creds", "status", "npm"], "").exits(0);
    assert_eq!(out.stdout, "");
}

#[test]
fn nothing_that_was_typed_in_the_wrong_place_is_repeated() {
    let home = Home::new();
    for args in [
        &["creds", "store", MARKER][..],
        &["creds", "store", "npm", MARKER],
        &["creds", "store", "npm", "--variable", MARKER],
        &["creds", "store", "npm", "--variable", "NPM_TOKEN", MARKER],
        &["creds", "store", "npm", "--value", MARKER],
        &["creds", "store", "npm", &format!("--variable={MARKER}")],
        &["creds", "store", "npm", &format!("--value={MARKER}")],
        &["creds", "store", "npm", &format!("NPM_TOKEN={MARKER}")],
        &["creds", "remove", MARKER],
        &["creds", "status", MARKER],
        &["creds", MARKER],
        &[
            "space",
            "creds",
            "sync",
            "work",
            &format!("--prest=npm={MARKER}"),
        ],
        &["node", "exec", "dev", &format!("--prest=npm={MARKER}")],
        &["node", "exec", "dev", &format!("--pre=npm={MARKER}")],
        &["node", "exec", "dev", &format!("-preset=npm={MARKER}")],
        &[
            "space",
            "creds",
            "sync",
            "work",
            "--preset",
            &format!("npm={MARKER}"),
        ],
        &["space", "creds", "sync", "work", "--preset", MARKER],
        &["space", "creds", "sync", "work", "--preset", "npm", MARKER],
        &[
            "space",
            "creds",
            "sync",
            "work",
            "--preset",
            "npm",
            "--ttl-hours",
            MARKER,
        ],
        &[
            "node",
            "exec",
            "dev",
            &format!("--preset=npm={MARKER}"),
            "--",
            "true",
        ],
    ] {
        let out = home.run_with(args, MARKER, |command| {
            command.env("RUST_BACKTRACE", "1");
        });
        let out = out.exits(2);
        assert!(!out.has_marker(), "{args:?}: {}", out.stderr);
        assert_eq!(out.stdout, "");
    }
    let wrong = ["creds", "store", "npm", "--variable", MARKER];
    let out = home.run(&wrong, "").exits(2);
    assert!(out.stderr.contains("history of the shell"), "{out:?}");
    let out = home.run(&["creds", "store", "npm", MARKER], "").exits(2);
    assert!(out.stderr.contains("Usage: kleya creds store"), "{out:?}");
    assert!(out.stderr.contains("history of the shell"), "{out:?}");
    assert!(!home.path(".config/kleya/creds").exists());
}

#[test]
fn names_and_values_outside_the_rules_are_refused() {
    let home = Home::new();
    for preset in ["aws", "azure", "cloudflare", "gcp", "git", "github"] {
        let args = ["creds", "store", preset, "--variable", "X_TOKEN"];
        let out = home.run(&args, MARKER).exits(2);
        assert!(out.stderr.contains("has sources of its own"), "{out:?}");
    }
    let out = home.run(&["creds", "store", "mcp-docs"], MARKER).exits(2);
    let example = "kleya creds store mcp-docs --variable MCP_DOCS_TOKEN";
    assert!(out.stderr.contains(example), "{out:?}");
    let args = ["creds", "store", "agent", "--variable", "NPM_TOKEN"];
    let out = home.run(&args, MARKER).exits(2);
    assert!(out.stderr.contains("agent takes only"), "{out:?}");
    let store = ["creds", "store", "npm", "--variable", "NPM_TOKEN"];
    for value in [
        "",
        "\n",
        &format!("{MARKER} x"),
        &format!("{MARKER}\n\n"),
        &"x".repeat(8_193),
    ] {
        let out = home.run(&store, value).exits(2);
        assert!(!out.has_marker(), "{out:?}");
    }
    assert!(!home.file("npm").exists());
    home.run(&store, &"x".repeat(8_192)).exits(0);
}

#[test]
fn a_node_keeps_no_secret_on_its_disk() {
    let home = Home::new();
    let args = ["creds", "store", "npm", "--variable", "NPM_TOKEN"];
    let out = home.run_with(&args, MARKER, |command| {
        command.env("KLEYA_RUNTIME_DIR", "/run/kleya");
    });
    let out = out.exits(2);
    assert!(out.stderr.contains("this machine is a Node"), "{out:?}");
    assert!(!home.path(".config/kleya/creds").exists());
}

#[test]
fn what_is_used_in_place_of_the_secret_is_said() {
    let home = Home::new();
    assert_eq!(home.store("npm", "NPM_TOKEN").stderr, "");
    let hint = "is used for npm in place of the stored secret";
    let plugin = home.path("bin/kleya-auth-npm");
    fs::write(&plugin, "#!/bin/sh\nexit 1\n").unwrap();
    set_mode(&plugin, 0o700);
    assert!(home.store("npm", "NPM_TOKEN").stderr.contains(hint));
    assert!(home
        .run(&["creds", "status"], "")
        .exits(0)
        .stderr
        .contains(hint));
    fs::remove_file(&plugin).unwrap();
    let mut config = fs::read_to_string(home.path("config.toml")).unwrap();
    config +=
        "[credentials.npm]\nprovider = \"macos-keychain\"\nselector = \"a\"\nidentity = \"b\"\n";
    fs::write(home.path("config.toml"), config).unwrap();
    let out = home.store("npm", "NPM_TOKEN");
    assert!(
        out.stderr
            .contains("credentials.npm of the configuration is used"),
        "{out:?}"
    );
    let out = home.run_with(&["creds", "status"], "", |command| {
        command.env("KLEYA_SESSION_PROVIDER", "/bin/false");
    });
    assert!(out
        .exits(0)
        .stderr
        .contains("KLEYA_SESSION_PROVIDER is used for npm"));
}

#[test]
fn status_shows_the_rest_beside_what_it_cannot_use() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    home.store("docs", "DOCS_TOKEN");
    set_mode(&home.file("npm"), 0o644);
    let list = home.path(".config/kleya/creds/deliveries.jsonl");
    let entry = |host: &str, node: &str, time: u64| {
        serde_json::json!({
            "time": time, "node": node, "host_id": host, "name": "docs",
            "variable": "DOCS_TOKEN", "fingerprint": "0123456789abcdef", "approved": false,
        })
    };
    let lines = format!(
        "\n{}\n\n{}\n{MARKER}\n",
        entry("box-1", "de\tv\u{1b}[2J", 60),
        entry("box-2", "dev", 120)
    );
    fs::write(&list, lines).unwrap();
    set_mode(&list, 0o600);
    let out = home.run(&["creds", "status"], "").exits(2);
    let rows: Vec<&str> = out.stdout.lines().collect();
    assert!(rows[0].starts_with("secret\tdocs\t"));
    let sent = "sent\t1970-01-01 00:02 UTC\tdev\tbox-2\tdocs\t\
                DOCS_TOKEN\t0123456789abcdef\tasked\tone program";
    assert_eq!(rows[1], sent);
    assert!(rows[2].starts_with("sent\t1970-01-01 00:01 UTC\tde\\tv\\u001b[2J\tbox-1\t"));
    assert_eq!(rows.len(), 3);
    assert!(
        out.stderr.contains("secrets/npm.json' is not used"),
        "{out:?}"
    );
    assert!(
        out.stderr.contains("lines that cannot be read: 5"),
        "{out:?}"
    );
    assert!(!out.has_marker());
    let out = home.run(&["creds", "status", "--json"], "").exits(2);
    let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(json["data"]["complete"], false);
    // A link in place of the directory refuses everything.
    let creds = home.path(".config/kleya/creds");
    fs::rename(&creds, home.path("moved")).unwrap();
    symlink(home.path("moved"), &creds).unwrap();
    for args in [&["creds", "status"][..], &["creds", "remove", "npm"]] {
        let out = home.run(args, "").exits(2);
        assert!(out.stderr.contains("kleya/creds' is not used"), "{out:?}");
    }
    assert!(home.path("moved/secrets/npm.json").exists());
}

#[tokio::test]
async fn a_terminal_never_shows_the_value_and_is_restored() {
    let home = Home::new();
    let args = ["creds", "store", "npm", "--variable", "NPM_TOKEN"];
    let prompt = "value of npm, which is not shown: ";
    let mut store = OnTerminal::start(home.command(&args), "");
    // At once, as a program or a quick hand does.
    store.wait_for(prompt).await;
    store.enter(&format!("{MARKER}\r"));
    let (code, stdout, screen) = store.end().await;
    assert_eq!(code, 0, "{screen}");
    assert!(stdout.starts_with("stored npm as NPM_TOKEN ("));
    assert!(!screen.contains("Marker") && !stdout.contains("Marker"));
    assert!(fs::read_to_string(home.file("npm"))
        .unwrap()
        .contains(MARKER));

    // `end` checks the modes of the terminal each time. Ctrl-\ would end the command with a
    // signal that nobody catches, and leave the terminal without echo.
    fs::remove_file(home.file("npm")).unwrap();
    let mut store = OnTerminal::start(home.command(&args), "");
    store.wait_for(prompt).await;
    store.enter("Mark\x1c\r");
    let (code, _, screen) = store.end().await;
    assert_eq!(code, 2, "{screen}");
    assert!(!screen.contains("Mark"), "{screen}");
    assert!(!home.file("npm").exists());
    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        let mut store = OnTerminal::start(home.command(&args), "");
        store.wait_for(prompt).await;
        store.enter("Mark");
        if signal == Signal::SIGINT {
            store.interrupt();
        } else {
            let pid = i32::try_from(store.child.id()).unwrap();
            kill(Pid::from_raw(pid), signal).unwrap();
        }
        let (code, _, screen) = store.end().await;
        assert_eq!(code, 10, "{signal}: {screen}");
        assert!(!screen.contains("Mark"), "{screen}");
        assert!(!home.file("npm").exists());
    }
}

#[tokio::test]
async fn an_interrupt_ends_the_wait_for_another_command() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    let secrets = fs::File::open(home.file("npm").parent().unwrap()).unwrap();
    secrets.lock().unwrap();
    let remove = OnTerminal::start(home.command(&["creds", "remove", "npm"]), "");
    let pid = remove.child.id();
    // Its lock is in the list of the kernel once it waits.
    let is_waiting = || {
        let locks = fs::read_to_string("/proc/locks").unwrap();
        let of_it = format!(" {pid} ");
        locks
            .lines()
            .any(|it| it.contains("->") && it.contains(&of_it))
    };
    let begun = Instant::now();
    while !is_waiting() {
        assert!(begun.elapsed() < PATIENCE, "it does not wait");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let begun = Instant::now();
    remove.interrupt();
    let (code, stdout, screen) = remove.end().await;
    assert_eq!((code, stdout.as_str()), (10, ""), "{screen}");
    assert!(begun.elapsed() < Duration::from_secs(5), "{screen}");
    assert!(home.file("npm").exists());
}

const APPROVE: [&str; 4] = ["creds", "approve", "npm", "docs"];
const LIMIT: &str = "? [y/N] (60 s, then no) ";

impl Home {
    fn approval(&self, name: &str) -> PathBuf {
        self.path(".config/kleya/creds/approvals")
            .join(format!("{name}.json"))
    }

    /// The end of the approval that `status` shows, in Unix seconds.
    fn approved(&self, name: &str) -> Option<u64> {
        let out = self.run(&["creds", "status", name, "--json"], "").exits(0);
        assert!(!out.has_marker());
        let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        json["data"]["secrets"][0]["approval"]["expires"].as_u64()
    }

    /// Answer the question of `args` with `answer`.
    async fn answer(&self, args: &[&str], answer: &str) -> (i32, String, String) {
        let mut approve = OnTerminal::start(self.command(args), "");
        approve.wait_for(LIMIT).await;
        // It has read the files with the values. With 1, the kernel gives a dump to nobody.
        #[cfg(target_os = "linux")]
        {
            let limits = format!("/proc/{}/limits", approve.child.id());
            let limits = fs::read_to_string(limits).unwrap();
            let core = limits.lines().find(|it| it.contains("core file size"));
            let core: Vec<_> = core.unwrap().split_whitespace().skip(4).collect();
            assert_eq!(core, ["1", "1", "bytes"]);
        }
        approve.enter(answer);
        approve.end().await
    }
}

fn now() -> u64 {
    let now = std::time::SystemTime::now();
    now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

#[tokio::test]
async fn a_person_approves_the_named_secrets_and_nothing_else_does() {
    let home = Home::new();
    for (name, variable) in [
        ("npm", "NPM_TOKEN"),
        ("docs", "DOCS_KEY"),
        ("other", "O_KEY"),
    ] {
        home.store(name, variable);
    }
    let begun = now();
    let (code, stdout, screen) = home.answer(&APPROVE, "y\n").await;
    assert_eq!(code, 0, "{screen}");
    let means =
        "Programs on these Nodes can read and keep these secrets, and each works until its \
                 issuer ends it, also after this approval has ended:";
    let question = "Send them without asking to every Node that this machine has launched or \
                    launches, for 12 hours, until ";
    for text in [
        means,
        "  npm   NPM_TOKEN  ",
        "  docs  DOCS_KEY   ",
        question,
    ] {
        assert!(screen.contains(text), "{text}: {screen}");
    }
    assert!(!screen.contains("other") && !screen.contains("is approved until"));
    assert_eq!(stdout.matches("approved ").count(), 2, "{stdout}");
    let until = home.approved("npm").unwrap();
    assert!((begun + 43_200..=now() + 43_200).contains(&until));
    assert_eq!(
        (home.approved("docs"), home.approved("other")),
        (Some(until), None)
    );
    let file = fs::read_to_string(home.approval("npm")).unwrap();
    assert!(!file.contains(MARKER) && !screen.contains(MARKER));
    let mode = fs::metadata(home.approval("npm"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let shown = home.run(&["creds", "status", "npm"], "").exits(0).stdout;
    assert!(
        shown.contains("\tapproved until ") && shown.ends_with(" UTC\n"),
        "{shown}"
    );

    // Everything but a yes leaves that as it is.
    for answer in ["n\n", "\n", "yy\n"] {
        let (code, stdout, screen) = home.answer(&APPROVE, answer).await;
        assert_eq!((code, stdout.as_str()), (10, ""), "{screen}");
        assert!(screen.contains("npm is approved until "), "{screen}");
    }
    let typed_ahead = OnTerminal::start(home.command(&APPROVE), "y\n");
    typed_ahead.wait_for(LIMIT).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    typed_ahead.interrupt();
    assert_eq!(typed_ahead.end().await.0, 10);
    assert_eq!(home.approved("npm"), Some(until));
}

#[tokio::test]
async fn an_approval_ends_with_its_value_and_when_the_person_says_so() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    home.store("docs", "DOCS_KEY");
    let (code, _, screen) = home.answer(&APPROVE, "y\n").await;
    assert_eq!(code, 0, "{screen}");
    let until = home.approved("docs").unwrap();
    assert_eq!(home.approved("npm"), Some(until));

    // Storing one again, with the same value, ends its approval and no other.
    let out = home.store("npm", "NPM_TOKEN");
    assert!(
        out.stderr.contains("the approval of npm has ended"),
        "{out:?}"
    );
    assert_eq!(
        (home.approved("npm"), home.approved("docs")),
        (None, Some(until))
    );
    let (code, _, screen) = home
        .answer(&["creds", "approve", "npm", "--hours", "1"], "y\n")
        .await;
    assert_eq!(code, 0, "{screen}");
    assert!(screen.contains("for 1 hour, until "), "{screen}");
    let ends = home.approved("npm").unwrap();
    assert!(
        (3_500..=3_600).contains(&(ends - now())),
        "it has replaced the other"
    );

    let out = home.run(&["creds", "approve", "--end", "npm"], "").exits(0);
    assert_eq!(out.stdout, "not approved any more: npm\n");
    assert!(out.stderr.contains("can still use it"), "{out:?}");
    assert_eq!(
        (home.approved("npm"), home.approved("docs")),
        (None, Some(until))
    );
    for _ in 0..2 {
        let out = home.run(&["creds", "approve", "--end"], "").exits(0);
        assert_eq!(out.stdout, "no secret is approved any more\n");
        assert_eq!(home.approved("docs"), None);
    }
}

#[test]
fn nothing_is_approved_outside_the_rules_or_without_a_terminal() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    home.store("docs", "DOCS_TOKEN");
    let approve = ["creds", "approve"];
    for (more, words) in [
        (&[][..], "required arguments"),
        (&["npm", "--hours", "0"], "1 to 168 hours"),
        (&["npm", "--hours", "169"], "1 to 168 hours"),
        (&["npm", "--hours", MARKER], "is not repeated"),
        (&["npm", "--end", "--hours", "3"], "cannot be used with"),
        (&["npm", "--yes"], "unexpected argument"),
        (
            &["npm", "gone"],
            "kleya creds store gone --variable GONE_TOKEN",
        ),
        (&["npm", "aws"], "aws has sources of its own"),
        (&["npm", MARKER], "SecretName"),
        (&["--end", MARKER], "SecretName"),
    ] {
        let out = home.run(&[&approve[..], more].concat(), "y\n").exits(2);
        assert!(!out.has_marker(), "{out:?}");
        let words = if words == "SecretName" { "" } else { words };
        assert!(out.stderr.contains(words), "{more:?}: {out:?}");
    }
    // An answer that no person has given.
    let out = home.run(&APPROVE, "y\n").exits(10);
    assert!(out.stderr.contains("only a person can approve"), "{out:?}");
    for limit in ["1", "168"] {
        let args = ["creds", "approve", "npm", "--hours", limit];
        home.run(&args, "y\n").exits(10);
    }

    let on_node = |command: &mut Command| {
        command.env("KLEYA_RUNTIME_DIR", "/run/kleya");
    };
    let out = home.run_with(&APPROVE, "y\n", on_node).exits(2);
    assert!(out.stderr.contains("this machine is a Node"), "{out:?}");
}

/// Which program it is, where it lies and how the stored secret is used.
#[test]
fn a_credential_of_another_source_is_not_approved_and_named() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    let provided = |command: &mut Command| {
        command.env("KLEYA_SESSION_PROVIDER", "/bin/false");
    };
    let out = home.run_with(&APPROVE, "y\n", provided).exits(2);
    assert!(
        out.stderr.contains("only a stored secret can be"),
        "{out:?}"
    );
    for part in ["'/bin/false'", "unset KLEYA_SESSION_PROVIDER"] {
        assert!(out.stderr.contains(part), "{part}: {out:?}");
    }
    let plugin = home.path("bin/kleya-auth-npm");
    fs::write(&plugin, "#!/bin/sh\nexit 1\n").unwrap();
    set_mode(&plugin, 0o700);
    let out = home.run(&APPROVE, "y\n").exits(2);
    let bin = home.path("bin");
    for part in [
        format!("the plugin '{}' is used for npm", plugin.display()),
        format!(
            "To use the stored one, move that program out of the directory '{}', and repeat",
            bin.display()
        ),
    ] {
        assert!(out.stderr.contains(&part), "{part}: {out:?}");
    }
    fs::remove_file(&plugin).unwrap();
    let mut config = fs::read_to_string(home.path("config.toml")).unwrap();
    config +=
        "[credentials.npm]\nprovider = \"macos-keychain\"\nselector = \"a\"\nidentity = \"b\"\n";
    fs::write(home.path("config.toml"), config).unwrap();
    let out = home.run(&APPROVE, "y\n").exits(2);
    assert!(out.stderr.contains("credentials.npm of the"), "{out:?}");
    let way_out = "remove credentials.npm from ";
    assert!(out.stderr.contains(way_out), "{out:?}");
    assert!(!home.path(".config/kleya/creds/approvals").exists());
}

#[tokio::test]
async fn half_a_terminal_is_none() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    for typed in [true, false] {
        let pty = nix::pty::openpty(None, None).unwrap();
        let mut command = home.command(&["creds", "approve", "npm"]);
        if typed {
            command.stdin(Stdio::from(pty.slave));
        } else {
            command.stderr(Stdio::from(pty.slave));
        }
        let status = command.spawn().unwrap().wait().unwrap();
        assert_eq!(status.code(), Some(10), "{typed}");
    }
    assert!(!home.approval("npm").exists());
}

#[tokio::test]
async fn a_secret_that_changes_while_the_question_waits_is_not_approved() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    home.store("docs", "DOCS_TOKEN");
    for again in [true, false] {
        let mut approve = OnTerminal::start(home.command(&APPROVE), "");
        approve.wait_for(LIMIT).await;
        if again {
            home.store("docs", "DOCS_TOKEN");
        } else {
            home.run(&["creds", "remove", "docs"], "").exits(0);
        }
        approve.enter("y\n");
        let (code, stdout, screen) = approve.end().await;
        assert_eq!((code, stdout.as_str()), (2, ""), "{screen}");
        assert!(screen.contains("docs has been stored again"), "{screen}");
        assert_eq!(home.approved("npm"), None);
    }
}

const APPROVE_FOR: [&str; 5] = ["creds", "approve", "docs", "--library", "team"];

impl Home {
    /// Write the Library `team`, whose server `docs` has this path in its URL.
    fn library(&self, path: &str) {
        let root = self.path(".config/kleya/libraries/team");
        fs::create_dir_all(&root).unwrap();
        set_mode(&root, 0o700);
        let manifest = format!(
            "version = 1\nname = \"team\"\nharnesses = [\"codex\"]\n\
             [mcp.docs]\nurl = \"https://mcp.example.com/{path}\"\n\
             bearer = {{ credential = \"docs\" }}\n\
             [mcp.issues]\ncommand = \"sh\"\nenv = {{ TOKEN = {{ credential = \"github\" }} }}\n\
             [mcp.search]\ncommand = \"sh\"\nargs = [\"-x\"]\n\
             env = {{ SEARCH_HOST = \"a.example\", SEARCH_KEY = {{ credential = \"docs\" }} }}\n"
        );
        fs::write(root.join("library.toml"), manifest).unwrap();
        set_mode(&root.join("library.toml"), 0o600);
    }

    /// The servers in the file of the approval, with their digests.
    fn servers(&self, name: &str) -> serde_json::Value {
        let file = fs::read(self.approval(name)).unwrap();
        let file: serde_json::Value = serde_json::from_slice(&file).unwrap();
        file["servers"].clone()
    }
}

#[tokio::test]
async fn an_approval_for_a_library_names_its_servers_and_replaces_the_other_kind() {
    let home = Home::new();
    home.store("docs", "DOCS_KEY");
    home.library("one");
    let (code, _, screen) = home.answer(&["creds", "approve", "docs"], "y\n").await;
    assert_eq!(code, 0, "{screen}");

    let mut approve = OnTerminal::start(home.command(&APPROVE_FOR), "");
    approve.wait_for(LIMIT).await;
    // The approval is for the servers of the question, whatever happens to the Library.
    home.library("two");
    approve.enter("y\n");
    let (code, stdout, screen) = approve.end().await;
    assert_eq!(code, 0, "{screen}");
    for text in [
        " UTC for programs, and a yes replaces that",
        "Programs on these Nodes can read and keep these secrets",
        "  for docs (https://mcp.example.com/one)",
        "  for search (sh -x)",
        "Look at them first in the Library, or with kleya library check team:",
        "  search has the variable SEARCH_HOST",
        "has launched or launches, for these servers as they are now, for 12 hours, until ",
    ] {
        assert!(screen.contains(text), "{text}: {screen}");
    }
    assert!(!screen.contains("issues") && !screen.contains("DOCS_KEY"));
    assert!(!screen.contains(MARKER) && !stdout.contains(MARKER));
    let servers = " UTC for the servers docs, search\n";
    assert!(stdout.starts_with("approved docs until ") && stdout.ends_with(servers));
    let first = home.servers("docs");
    assert_eq!(first.as_object().unwrap().len(), 2);
    assert!(!fs::read_to_string(home.approval("docs"))
        .unwrap()
        .contains(MARKER));

    let out = home.run(&["creds", "status"], "").exits(0);
    assert!(out.stdout.contains("\tapproved until "), "{out:?}");
    assert!(out.stdout.ends_with(servers), "{out:?}");
    let out = home.run(&["creds", "status", "--json"], "").exits(0);
    let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let approval = &json["data"]["secrets"][0]["approval"];
    assert_eq!(approval["servers"], serde_json::json!(["docs", "search"]));

    // Only the server that has changed has another digest.
    let (code, _, screen) = home.answer(&APPROVE_FOR, "y\n").await;
    assert_eq!(code, 0, "{screen}");
    assert!(
        screen.contains("for the servers docs, search, and a yes"),
        "{screen}"
    );
    let second = home.servers("docs");
    assert_ne!(second["docs"], first["docs"]);
    assert_eq!(second["search"], first["search"]);
    for answer in ["n\n", "\n"] {
        assert_eq!(home.answer(&APPROVE_FOR, answer).await.0, 10);
        assert_eq!(home.servers("docs"), second);
    }

    let out = home.store("docs", "DOCS_KEY");
    let again = "kleya creds approve docs --library <LIBRARY>";
    assert!(out.stderr.contains(again), "{out:?}");
    assert_eq!(home.approved("docs"), None);
    let (code, _, screen) = home.answer(&["creds", "approve", "docs"], "y\n").await;
    assert_eq!(code, 0, "{screen}");
    assert_eq!(home.servers("docs"), serde_json::Value::Null);
    let out = home.run(&["creds", "status", "--json"], "").exits(0);
    let json: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    let approval = json["data"]["secrets"][0]["approval"].as_object().unwrap();
    assert_eq!(approval.keys().collect::<Vec<_>>(), ["expires"]);
}

#[test]
fn what_a_library_does_not_allow_is_refused_before_a_question() {
    let home = Home::new();
    for name in ["docs", "npm", "agent"] {
        home.store(
            name,
            if name == "agent" {
                "OPENAI_API_KEY"
            } else {
                "A_KEY"
            },
        );
    }
    home.library("one");
    let unused = "no server of the Library 'team' uses npm; nothing was approved";
    for (args, words) in [
        (&["npm", "--library", "team"][..], unused),
        (&["docs", "npm", "--library", "team"], unused),
        (&["agent", "--library", "team"], "uses agent;"),
        (
            &["github", "--library", "team"],
            "github has sources of its own",
        ),
        (&["docs", "--library", "gone"], "gone"),
        (
            &["docs", "--library", "team", "--hours", "169"],
            "1 to 168 hours",
        ),
        (
            &["docs", "--end", "--library", "team"],
            "cannot be used with",
        ),
    ] {
        let args = [&["creds", "approve"], args].concat();
        let out = home.run(&args, "y\n").exits(2);
        assert!(out.stderr.contains(words), "{args:?}: {out:?}");
        assert!(!out.has_marker(), "{out:?}");
    }
    let out = home.run(&APPROVE_FOR, "y\n").exits(10);
    assert!(out.stderr.contains("only a person can approve"), "{out:?}");
    let manifest = home.path(".config/kleya/libraries/team/library.toml");
    fs::write(&manifest, "version = 2\n").unwrap();
    home.run(&APPROVE_FOR, "y\n").exits(2);
    assert!(!home.path(".config/kleya/creds/approvals").exists());
}

#[tokio::test]
async fn no_answer_within_a_minute_means_no() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    let approve = OnTerminal::start(home.command(&["creds", "approve", "npm"]), "");
    approve.wait_for(LIMIT).await;
    let asked = Instant::now();
    tokio::time::sleep(Duration::from_secs(55)).await;
    assert!(!approve.screen().contains("no answer"), "too early");
    approve
        .wait_for("no answer within 60 s; nothing was approved")
        .await;
    assert!(asked.elapsed() > Duration::from_secs(58));
    assert_eq!(approve.end().await.0, 10);
    assert_eq!(home.approved("npm"), None);
}

#[test]
fn status_names_an_approval_that_is_not_used_and_shows_the_rest() {
    let home = Home::new();
    home.store("npm", "NPM_TOKEN");
    home.store("docs", "DOCS_TOKEN");
    let approvals = home.path(".config/kleya/creds/approvals");
    fs::create_dir(&approvals).unwrap();
    set_mode(&approvals, 0o700);
    fs::write(home.approval("npm"), "{}").unwrap();
    set_mode(&home.approval("npm"), 0o600);
    let out = home.run(&["creds", "status"], "").exits(2);
    assert_eq!(out.stdout.matches("\tnot approved\n").count(), 2, "{out:?}");
    assert!(
        out.stderr.contains("approvals/npm.json' is not used"),
        "{out:?}"
    );
    assert!(!out.stderr.contains("not complete"), "{out:?}");
    home.run(&["creds", "approve", "--end", "npm"], "").exits(0);
    home.run(&["creds", "status"], "").exits(0);
}
