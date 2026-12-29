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

#[test]
fn full_access_needs_a_space_and_an_attach_takes_several_workspaces() {
    let full = "--shared-write";
    for accepted in [
        &["kleya", "launch", "--space", "demo", full][..],
        &["kleya", "launch", "--space", "demo", "--ws", "a", full][..],
        &[
            "kleya", "node", "harness", "dev", "--space", "demo", full, "--", "sh",
        ][..],
        &["kleya", "space", "attach", "demo", "--node", "dev", full][..],
    ] {
        let parsed = Cli::try_parse_from(accepted).expect("parses");
        assert!(format!("{parsed:?}").contains("shared_write: true"));
    }
    let several = [
        "kleya", "space", "attach", "demo", "--node", "dev", "--ws", "a", "--ws", "b",
    ];
    let parsed = format!("{:?}", Cli::try_parse_from(several).expect("parses"));
    assert!(parsed.contains(r#"ws: ["a", "b"]"#), "{parsed}");
    assert!(parsed.contains("shared_write: false"), "{parsed}");
    for refused in [
        &["kleya", "launch", full][..],
        &["kleya", "node", "harness", "dev", full, "--", "sh"][..],
        &["kleya", "space", "mount", "demo", full][..],
    ] {
        let refused = Cli::try_parse_from(refused).unwrap_err();
        assert_eq!(refused.exit_code(), 2, "{refused}");
    }
}

#[test]
fn a_site_is_a_label_and_needs_a_space() {
    let site = "aws-eu-west-1";
    for accepted in [
        &["kleya", "launch", "--space", "demo", "--site", site][..],
        &["kleya", "space", "mount", "demo", "--site", site][..],
        &[
            "kleya", "space", "attach", "demo", "--node", "dev", "--site", site,
        ][..],
        &[
            "kleya", "node", "harness", "dev", "--space", "demo", "--site", site, "--", "sh",
        ][..],
    ] {
        let parsed = Cli::try_parse_from(accepted).expect("parses");
        assert!(format!("{parsed:?}").contains(r#"Some(SiteLabel("aws-eu-west-1"))"#));
        for bad in ["s3", "Home", "", "*"] {
            let changed = accepted
                .iter()
                .map(|arg| if *arg == site { bad } else { arg });
            let refused = Cli::try_parse_from(changed).unwrap_err();
            assert_eq!(refused.exit_code(), 2, "{refused}");
        }
    }
    for alone in [
        &["kleya", "launch", "--site", site][..],
        &[
            "kleya", "node", "harness", "dev", "--site", site, "--", "sh",
        ][..],
    ] {
        let refused = Cli::try_parse_from(alone).unwrap_err();
        assert_eq!(refused.exit_code(), 2, "{refused}");
        assert!(refused.to_string().contains("--space"), "{refused}");
    }
}
