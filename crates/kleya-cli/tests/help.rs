#![allow(missing_docs, clippy::unwrap_used)]
use clap::CommandFactory as _;
use kleya_cli::clap_args::Cli;
use kleya_core::display_text::is_unsafe;
use std::process::{Command, Output};

fn check(cmd: &clap::Command, path: &mut Vec<String>) {
    assert!(cmd.get_about().is_some(), "{path:?}");
    for arg in cmd.get_arguments() {
        assert!(arg.get_help().is_some(), "{path:?} {arg}");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_kleya"))
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
        .env("KLEYA_CONFIG", "/private/config-from-env.toml")
        .args(["--config", "/missing-kleya-config.toml"])
        .args(&*path)
        .arg("--help")
        .output()
        .unwrap();
    assert!(
        out.status.success() && out.stderr.is_empty() && !out.stdout.is_empty(),
        "{path:?} stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let help = String::from_utf8(out.stdout).unwrap();
    assert!(help.contains("KLEYA_CONFIG") && !help.contains("/private/config-from-env.toml"));
    for child in cmd.get_subcommands().filter(|c| c.get_name() != "help") {
        path.push(child.get_name().into());
        check(child, path);
        path.pop();
    }
}

#[test]
fn complete_tree_before_setup() {
    let mut cmd = Cli::command();
    assert_eq!(
        cmd.get_subcommands()
            .map(clap::Command::get_name)
            .collect::<Vec<_>>(),
        [
            "daemon",
            "cap",
            "launch",
            "list",
            "status",
            "connect",
            "terminate",
            "node",
            "task",
            "space",
            "creds",
            "library",
            "config",
            "completions",
            "update"
        ]
    );
    cmd.build();
    check(&cmd, &mut vec![]);
    let output = Command::new(env!("CARGO_BIN_EXE_kleya"))
        .args(["launch", "--bad-flag"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// The help must not send anybody to a value that the command refuses.
#[test]
fn the_help_of_space_init_says_which_key_stores_it_refuses() {
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
        command.args(["space", "init"]).args(args);
        let home = tempfile::tempdir().unwrap();
        let output = command.env("HOME", home.path()).output().unwrap();
        let text = [output.stdout, output.stderr].concat();
        (output.status.code(), String::from_utf8(text).unwrap())
    };
    let (_, help) = run(&["--help"]);
    let words = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!words.contains("required when --key-store op"), "{help}");
    assert!(
        words.contains("`init` refuses `op`, so set `key_selector` in"),
        "{help}"
    );
    for store in ["op", "windows-credential-manager"] {
        let bucket = ["alpha", "--bucket", "no-such-bucket"];
        let (code, said) = run(&[&bucket[..], &["--key-store", store]].concat());
        assert_eq!(code, Some(2), "{said}");
        assert!(said.contains("--key-store file"), "{said}");
        assert!(said.contains(&format!("'{store}'")), "{said}");
    }
}

fn check_width(cmd: &mut clap::Command, width: usize) {
    let page = cmd.render_long_help().to_string();
    assert!(
        page.lines().all(|line| line.chars().count() <= width),
        "{} exceeds {width}:\n{page}",
        cmd.get_name()
    );
    for child in cmd.get_subcommands_mut().filter(|c| c.get_name() != "help") {
        check_width(child, width);
    }
}

#[test]
fn plain_widths() {
    for width in [60, 120] {
        let mut root = Cli::command()
            .term_width(width)
            .color(clap::ColorChoice::Never);
        root.build();
        check_width(&mut root, width);
    }
}

/// Run `kleya` where clap would colour its output even in a pipe.
fn coloured(args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kleya"));
    command.env("CLICOLOR_FORCE", "1").args(args);
    command.output().unwrap()
}

#[track_caller]
fn assert_plain(text: &[u8]) -> &str {
    let text = std::str::from_utf8(text).unwrap();
    let found = text.chars().find(|c| is_unsafe(*c) && *c != '\n');
    assert_eq!(found, None, "{text:?}");
    text
}

#[test]
fn help_and_usage_errors_have_no_colour() {
    for (args, line) in [
        (&["--help"][..], "Usage: kleya"),
        (&["node", "exec", "--help"], "Usage: kleya node exec"),
        (&["help", "space"], "Usage: kleya space"),
        (&["--version"], "kleya "),
    ] {
        let output = coloured(args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert_eq!(output.stderr, b"", "{args:?}");
        let text = assert_plain(&output.stdout);
        assert!(text.contains(line) && text.ends_with('\n'), "{text}");
    }
    for args in [&["launch", "--bad-flag"][..], &["node", "exec"], &["nope"]] {
        let output = coloured(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(output.stdout, b"", "{args:?}");
        let text = assert_plain(&output.stderr);
        assert!(
            text.starts_with("error: ") && text.contains("--help"),
            "{text}"
        );
    }
}

#[test]
fn a_refused_argument_is_shown_escaped() {
    let output = coloured(&["launch", "--שלום\u{9b}2J\u{202e}\u{2028}\r\tend"]);
    assert_eq!(output.status.code(), Some(2));
    let text = assert_plain(&output.stderr);
    let shown = "'--שלום\\u009b2J\\u202e\\u2028\\r\\tend'";
    assert!(text.contains(shown), "{text}");
}

#[test]
fn the_wait_of_a_launch_is_explained_by_its_enrollment() {
    let mut root = Cli::command();
    let launch = root.find_subcommand_mut("launch").unwrap();
    let is_wait = |arg: &&clap::Arg| arg.get_long() == Some("wait-bootstrap");
    let help = launch.get_arguments().find(is_wait).unwrap().get_help();
    let help = help.unwrap().to_string();
    assert!(
        help.contains("--enrollment secret waits anyway"),
        "a launch waits without this option too: {help}"
    );
}
