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
