//! The commands that messages propose, with the global options of the caller.
//!
//! A command that is copied from a message has to see the same configuration, profile and region.
//! So every message writes `{Kleya}` where it proposes a command for this host. A command for
//! another machine, or for one that runs on a Node, is written out, because the options of this
//! host mean nothing there.

use crate::config_loader::unusual_file;
use kleya_core::{util::shell_word, ParsedConfig};
use std::{fmt, path::Path, sync::OnceLock};

/// The options of the caller, for a shell. Empty until [`remember`] is called.
static OPTIONS: OnceLock<String> = OnceLock::new();

/// `kleya` and the global options of the caller, as the beginning of a command for a shell.
pub(crate) struct Kleya;

impl fmt::Display for Kleya {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("kleya")?;
        options().map_or(Ok(()), |options| write!(f, " {options}"))
    }
}

/// The options that a proposed command has after `kleya`, if it needs any.
pub(crate) fn options() -> Option<&'static str> {
    let options = OPTIONS.get().map(String::as_str);
    options.filter(|options| !options.is_empty())
}

/// Keep the options with which `cfg` was made. `has_region` says whether its region is that of the
/// provider: `kleya space init` has a `--region` of its own, for the bucket.
pub(crate) fn remember(cfg: &ParsedConfig, has_region: bool) {
    // One process runs one command.
    let _ = OPTIONS.set(options_of(cfg, has_region));
}

/// The options with which `cfg` was made. See [`remember`].
pub(crate) fn options_of(cfg: &ParsedConfig, has_region: bool) -> String {
    let given = &cfg.provider_overrides;
    let region = given.region.as_deref().filter(|_| has_region);
    spelled(unusual_file(cfg), given.profile.as_deref(), region)
}

fn spelled(config: Option<&Path>, profile: Option<&str>, region: Option<&str>) -> String {
    let config = config.map(|file| file.display().to_string());
    let options = [
        ("--config", config.as_deref()),
        ("--profile", profile),
        ("--region", region),
    ];
    let given = options
        .iter()
        .filter_map(|(name, value)| Some((name, (*value)?)));
    let words = given.map(|(name, value)| option(name, value));
    words.collect::<Vec<_>>().join(" ")
}

/// The option `name` with `value`, as a part of a command for a shell.
pub(crate) fn option(name: &str, value: &str) -> String {
    // Otherwise the value would be taken for another option.
    let joint = if value.starts_with('-') { '=' } else { ' ' };
    format!("{name}{joint}{}", shell_word(value))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::clap_args::Cli;
    use clap::Parser as _;

    /// The words that `sh` makes of `line`.
    fn words(line: &str) -> Vec<String> {
        let script = format!("set -- {line}; printf '%s\\0' \"$@\"");
        let sh = std::process::Command::new("sh")
            .args(["-c", &script])
            .output();
        let said = String::from_utf8(sh.unwrap().stdout).unwrap();
        said.split_terminator('\0').map(str::to_owned).collect()
    }

    #[test]
    fn a_shell_reads_back_the_options_that_were_given() {
        for (config, profile, region) in [
            (None, None, None),
            (Some("/tmp/a b/it's.toml"), None, None),
            (None, Some("-odd"), None),
            (None, Some("my admin's"), Some("eu-west-1")),
            (Some("/k.toml"), Some("$HOME"), Some("-r")),
        ] {
            let options = spelled(config.map(Path::new), profile, region);
            let line = format!("kleya {options} space mount work");
            let cli = Cli::try_parse_from(words(&line)).unwrap();
            let read = [cli.config, cli.profile, cli.region];
            let given = [config, profile, region].map(|it| it.map(str::to_owned));
            assert_eq!(read, given, "{line}");
        }
    }

    #[test]
    fn plain_values_are_not_quoted() {
        let options = spelled(Some(Path::new("/k.toml")), Some("lab"), Some("eu-west-1"));
        assert_eq!(options, "--config /k.toml --profile lab --region eu-west-1");
        assert_eq!(spelled(None, None, None), "");
        // Nothing is remembered in a test, so messages have the bare name there.
        assert_eq!(
            (super::options(), Kleya.to_string()),
            (None, "kleya".into())
        );
    }
}
