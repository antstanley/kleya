#![allow(missing_docs, clippy::unwrap_used)]

use clap::Parser as _;
use kleya_cli::clap_args::{Cli, Cmd, NodeCommand, ProviderCommand};

#[test]
fn completions_subcommand_parses() {
    let cli = Cli::try_parse_from(["kleya", "completions", "zsh"]).expect("parses");
    match cli.command {
        Cmd::Completions(args) => {
            assert_eq!(args.shell, clap_complete::Shell::Zsh);
        }
        other => panic!("expected Completions variant, got {other:?}"),
    }
}

#[test]
fn unified_subcommands_parse_and_legacy_flags_are_rejected() {
    let cli = Cli::try_parse_from(["kleya", "node", "provider", "list", "--json"]).expect("parses");
    assert!(matches!(
        cli.command,
        Cmd::Node {
            action: NodeCommand::Provider {
                action: ProviderCommand::List { json: true }
            }
        }
    ));

    let launch = Cli::try_parse_from([
        "kleya",
        "launch",
        "--provider",
        "aws",
        "--space",
        "my-space",
        "--ws",
        "main",
        "--dry-run",
    ])
    .expect("launch parses");
    assert_eq!(launch.provider.as_deref(), Some("aws"));

    // Legacy SSH, template, and service verbs must be rejected.
    for rejected in [
        &["kleya", "template", "list"][..],
        &["kleya", "service"][..],
        &["kleya", "remote", "exec", "box", "--", "true"][..],
        &["kleya", "launch", "--ssh"][..],
        &["kleya", "daemon", "serve"][..],
    ] {
        assert!(
            Cli::try_parse_from(rejected).is_err(),
            "expected legacy invocation to be rejected: {rejected:?}"
        );
    }
}
