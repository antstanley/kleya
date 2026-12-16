#![allow(missing_docs, clippy::unwrap_used)]
use clap::CommandFactory as _;
use kleya_cli::clap_args::Cli;
use std::process::Command;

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
        "{path:?}"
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
            "service",
            "remote",
            "template",
            "launch",
            "list",
            "connect",
            "terminate",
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

fn check_width(cmd: &mut clap::Command, width: usize) {
    let page = cmd.render_long_help().to_string();
    assert!(
        page.lines().all(|line| line.chars().count() <= width),
        "{} exceeds {width}",
        cmd.get_name()
    );
    if cmd.get_name() == "launch" {
        let words = page.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("on-demand leaves the template market unchanged"));
    }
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
