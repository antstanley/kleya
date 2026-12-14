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
        .args(["--config", "/missing-kleya-config.toml"])
        .args(&*path)
        .arg("--help")
        .output()
        .unwrap();
    assert!(
        out.status.success() && out.stderr.is_empty() && !out.stdout.is_empty(),
        "{path:?}"
    );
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
            "template",
            "launch",
            "list",
            "connect",
            "terminate",
            "config",
            "completions"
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

#[test]
fn plain_widths() {
    for width in [60, 120] {
        let mut root = Cli::command()
            .term_width(width)
            .color(clap::ColorChoice::Never);
        root.build();
        for name in ["launch", "terminate", "connect", "template"] {
            let page = root
                .find_subcommand_mut(name)
                .unwrap()
                .render_long_help()
                .to_string();
            println!("{page}");
            assert!(
                page.lines().all(|line| line.chars().count() <= width),
                "{name} exceeds {width}"
            );
        }
    }
}
