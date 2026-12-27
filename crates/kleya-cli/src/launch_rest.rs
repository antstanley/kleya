//! The commands that do what a launch has left out, for its operator to copy into a shell.

use crate::{clap_args::LaunchArgs, config_loader::unusual_file, space::DEFAULT_WORKSPACE};
use clap::{builder::PossibleValue, ValueEnum as _};
use kleya_core::{util::shell_word, LibraryName, ParsedConfig};

/// What a launch does when its Node is ready, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Step {
    Space,
    Machine,
    Library,
    Job,
    Shell,
}

/// The commands that do `first` and every later step that `args` and `cfg` ask for.
pub(crate) fn commands_from(
    first: Step,
    args: &LaunchArgs,
    cfg: &ParsedConfig,
    handle: &str,
) -> Vec<String> {
    let kleya = kleya_again(cfg);
    // A new Node can have any name.
    let handle = shell_word(handle);
    let mut presets = String::new();
    for preset in &args.secrets.presets {
        presets.push_str(" --preset ");
        presets.push_str(preset);
    }
    let space = args.space.as_deref().map(shell_word);
    let machine = args.machine.as_ref().map(|it| it.to_string_lossy());
    let job = args.remote_job.as_ref().map(|it| it.to_string_lossy());
    let default = cfg.default_library.as_ref().filter(|_| !args.no_library);
    let library = args.library.as_deref();
    let library = library.or(default.map(LibraryName::as_str));
    let shell = args.connect.then(|| match &space {
        None => format!("connect {handle}{presets}"),
        Some(space) => {
            let ws = option("--ws", args.ws.as_deref());
            format!("node harness {handle} --pty --space {space}{ws}{presets} -- bash -l")
        }
    });
    let steps = [
        (
            Step::Space,
            space.as_deref().map(|it| attach_space(args, it, &handle)),
        ),
        (
            Step::Machine,
            machine.map(|file| format!("node configure {handle} {}", operand(&file))),
        ),
        (
            Step::Library,
            library.map(|it| format!("library attach {} --node {handle}", operand(it))),
        ),
        (
            Step::Job,
            job.map(|file| format!("node apply {handle} {}{presets}", operand(&file))),
        ),
        (Step::Shell, shell),
    ];
    debug_assert!(steps.is_sorted_by_key(|(step, _)| *step));
    let left = steps.into_iter().filter(|(step, _)| *step >= first);
    left.filter_map(|(_, command)| Some(format!("{kleya} {}", command?)))
        .collect()
}

/// `kleya` with the options that every command needs to work like the one with `cfg`: a Node that
/// is not paired yet is paired with them, and `--preset` looks for its sources there.
fn kleya_again(cfg: &ParsedConfig) -> String {
    let file = unusual_file(cfg).map(|file| file.to_string_lossy());
    let overrides = &cfg.provider_overrides;
    format!(
        "kleya{}{}{}",
        option("--config", file.as_deref()),
        option("--profile", overrides.profile.as_deref()),
        option("--region", overrides.region.as_deref())
    )
}

/// The `kleya space attach` that attaches `space` as the launch would have done.
fn attach_space(args: &LaunchArgs, space: &str, handle: &str) -> String {
    let mode = args.lease_mode.and_then(|mode| mode.to_possible_value());
    let site = args.site.as_ref().map(ToString::to_string);
    format!(
        "space attach {space} --node {handle}{}{}{}{}",
        option(
            "--ws",
            Some(args.ws.as_deref().unwrap_or(DEFAULT_WORKSPACE))
        ),
        if args.shared_write {
            " --shared-write"
        } else {
            ""
        },
        option("--lease-mode", mode.as_ref().map(PossibleValue::get_name)),
        option("--site", site.as_deref())
    )
}

/// ` <flag> <value>`, or nothing without a value.
fn option(flag: &str, value: Option<&str>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    // Otherwise the value would be taken for another option.
    let joint = if value.starts_with('-') { '=' } else { ' ' };
    format!(" {flag}{joint}{}", shell_word(value))
}

/// The name of a Library or a path, which would be taken for an option if it began with `-`.
fn operand(value: &str) -> String {
    if value.starts_with('-') {
        return shell_word(&format!("./{value}"));
    }
    shell_word(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::clap_args::{Cli, Cmd, LibraryCommand, NodeCommand, SpaceCommand};
    use clap::Parser as _;
    use kleya_core::{Config, ProviderOverrides};
    use std::{ffi::OsString, os::unix::ffi::OsStringExt as _, path::Path, process::Command};

    const JOB: &str = "it's a job.json";
    const FILE: &str = "/my conf/it's.toml";

    fn launch(options: &[&str]) -> LaunchArgs {
        let words = ["kleya", "launch"].iter().chain(options);
        match Cli::try_parse_from(words).unwrap().command {
            Cmd::Launch(args) => args,
            other => panic!("{other:?}"),
        }
    }

    /// The configuration of `--config`, `--profile` and `--region`.
    fn odd() -> ParsedConfig {
        let mut cfg = Config::default().parse().unwrap();
        cfg.file = Some(FILE.into());
        cfg.provider_overrides = ProviderOverrides {
            region: Some("eu-west-1".into()),
            profile: Some("-my admin's".into()),
        };
        cfg
    }

    /// What `kleya` gets if somebody copies `command` into a shell.
    fn run_in_shell(command: &str) -> Cli {
        let script = format!("kleya() {{ printf '%s\\0' kleya \"$@\"; }}\n{command}");
        let output = Command::new("sh").args(["-c", &script]).output().unwrap();
        assert!(output.status.success(), "{command}: {output:?}");
        let words = output.stdout.split_inclusive(|byte| *byte == 0);
        let words = words.map(|word| OsString::from_vec(word[..word.len() - 1].to_vec()));
        Cli::try_parse_from(words).unwrap_or_else(|error| panic!("{command}: {error}"))
    }

    #[test]
    fn every_command_means_the_same_to_a_shell_and_to_kleya() {
        let args = launch(&[
            "--space=work",
            "--ws=a-1",
            "--shared-write",
            "--lease-mode=optimistic",
            "--site=lab",
            "--machine=-m $x.json",
            "--library=-my libs/it's",
            "--remote-job",
            JOB,
            "--connect",
            "--preset=npm",
            "--preset=docs=DOCS_KEY",
        ]);
        let commands = commands_from(Step::Space, &args, &odd(), "dev; x");
        let parsed: Vec<_> = commands
            .iter()
            .map(|command| run_in_shell(command))
            .collect();
        for cli in &parsed {
            assert_eq!(cli.config.as_deref(), Some(FILE));
            assert_eq!(cli.region.as_deref(), Some("eu-west-1"));
            assert_eq!(cli.profile.as_deref(), Some("-my admin's"));
        }
        let [space, machine, library, job, shell] = &parsed[..] else {
            panic!("{commands:?}");
        };
        let Cmd::Space {
            action:
                SpaceCommand::Attach {
                    name,
                    node,
                    ws,
                    shared_write: true,
                    lease_mode: crate::clap_args::LeaseModeArg::Optimistic,
                    site: Some(site),
                    ..
                },
        } = &space.command
        else {
            panic!("{space:?}");
        };
        assert_eq!((name.as_str(), node.as_str()), ("work", "dev; x"));
        assert_eq!(
            (&ws[..], site.to_string()),
            (&["a-1".to_owned()][..], "lab".into())
        );
        let Cmd::Node {
            action: NodeCommand::Configure { handle, file },
        } = &machine.command
        else {
            panic!("{machine:?}");
        };
        assert_eq!(
            (handle.as_str(), file.as_path()),
            ("dev; x", Path::new("./-m $x.json"))
        );
        let Cmd::Library {
            action: LibraryCommand::Attach { library, change },
        } = &library.command
        else {
            panic!("{library:?}");
        };
        assert_eq!(
            (library.as_str(), &change.nodes[..]),
            ("./-my libs/it's", &["dev; x".to_owned()][..])
        );
        let presets = ["npm", "docs=DOCS_KEY"];
        let Cmd::Node {
            action:
                NodeCommand::Apply {
                    handle,
                    file,
                    secrets,
                    ..
                },
        } = &job.command
        else {
            panic!("{job:?}");
        };
        assert_eq!(
            (handle.as_str(), file.as_path()),
            ("dev; x", Path::new(JOB))
        );
        assert_eq!(secrets.presets, presets);
        let Cmd::Node {
            action: NodeCommand::Harness { .. },
        } = &shell.command
        else {
            panic!("{shell:?}");
        };
        let end = "node harness 'dev; x' --pty --space work --ws a-1 --preset npm --preset \
                   docs=DOCS_KEY -- bash -l";
        assert!(commands[4].ends_with(end), "{}", commands[4]);
    }

    #[test]
    fn only_the_steps_that_are_left_and_wanted_are_named() {
        let mut cfg = Config::default().parse().unwrap();
        let args = launch(&[
            "--space=work",
            "--machine=m",
            "--library=l",
            "--remote-job=j",
            "--connect",
        ]);
        let all = [
            "kleya space attach work --node dev --ws main",
            "kleya node configure dev m",
            "kleya library attach l --node dev",
            "kleya node apply dev j",
            "kleya node harness dev --pty --space work -- bash -l",
        ];
        for (done, first) in [
            Step::Space,
            Step::Machine,
            Step::Library,
            Step::Job,
            Step::Shell,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(commands_from(first, &args, &cfg, "dev"), all[done..]);
        }
        let named = |options: &[&str], cfg: &ParsedConfig| {
            commands_from(Step::Space, &launch(options), cfg, "dev")
        };
        assert_eq!(named(&["--connect"], &cfg), ["kleya connect dev"]);
        cfg.default_library = Some(LibraryName::new("team").unwrap());
        assert_eq!(named(&[], &cfg), ["kleya library attach team --node dev"]);
        assert_eq!(named(&["--library=l"], &cfg), [all[2]]);
        assert_eq!(named(&["--no-library"], &cfg), [""; 0]);
    }
}
