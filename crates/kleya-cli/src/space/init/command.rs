//! The `kleya space init` that a message proposes, with every option that the user gave.

use crate::clap_args::SpaceInitArgs;
use clap::ValueEnum;
use space_core::model::{SpaceId, SpaceName};

/// Digits of the `space_id` in a proposed prefix.
const ID_DIGITS: usize = 8;

/// The command of the user again, with `prefix` in place of the one that was given.
pub(super) fn with_prefix(args: &SpaceInitArgs, prefix: Option<&str>) -> String {
    let cache = args.cache_max_gib.map(|gib| gib.to_string());
    let (key_store, vcs) = (spelled(args.key_store.as_ref()), spelled(args.vcs.as_ref()));
    let options = [
        ("--bucket", Some(args.bucket.as_str())),
        ("--prefix", prefix),
        ("--endpoint-url", args.endpoint_url.as_deref()),
        ("--region", args.region.as_deref()),
        ("--key-store", key_store.as_deref()),
        ("--key-selector", args.key_selector.as_deref()),
        ("--vcs", vcs.as_deref()),
        ("--cache-max-gib", cache.as_deref()),
        ("--author-name", args.author_name.as_deref()),
        ("--author-email", args.author_email.as_deref()),
        ("--config", args.config_file.as_deref()),
    ];
    let mut command = format!("kleya space init {}", args.name);
    for (option, value) in options {
        let Some(value) = value else { continue };
        // Otherwise the value would be taken for another option.
        let joint = if value.starts_with('-') { '=' } else { ' ' };
        command = format!("{command} {option}{joint}{}", quoted(value));
    }
    if args.no_commit_signing {
        command.push_str(" --no-commit-signing");
    }
    command
}

/// The `kleya space mount` that a message proposes. It needs the configuration of the user, which
/// can name the place of the local store.
pub(super) fn mount(name: &SpaceName, config_file: Option<&str>) -> String {
    let command = format!("kleya space mount {name}");
    let Some(file) = config_file else {
        return command;
    };
    let joint = if file.starts_with('-') { '=' } else { ' ' };
    format!("{command} --config{joint}{}", quoted(file))
}

/// How a choice is written on the command line.
fn spelled(choice: Option<&impl ValueEnum>) -> Option<String> {
    let value = choice?.to_possible_value()?;
    Some(value.get_name().to_owned())
}

/// `value` as one word of a POSIX shell.
pub(crate) fn quoted(value: &str) -> String {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "_-./:@%+,".contains(c);
    if !value.is_empty() && value.chars().all(is_plain) {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// A prefix for the Space `id` beside `in_use`, which another Space has.
pub(super) fn other_prefix(in_use: &str, name: &SpaceName, id: &SpaceId) -> String {
    let in_use = in_use.trim_matches('/');
    let stem = if in_use.is_empty() {
        name.as_str()
    } else {
        in_use
    };
    let digits: String = id.to_hex().chars().take(ID_DIGITS).collect();
    assert_eq!(digits.len(), ID_DIGITS);
    format!("{stem}-{digits}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::clap_args::{Cli, Cmd, SpaceCommand};
    use clap::Parser as _;
    use space_core::crypto::HybridSigningKeyPair;

    fn parse(words: &[String]) -> SpaceInitArgs {
        let cli = Cli::try_parse_from(words).unwrap();
        let config = cli.config;
        let Cmd::Space {
            action: SpaceCommand::Init(mut args),
        } = cli.command
        else {
            panic!("not an init: {words:?}");
        };
        args.config_file = config;
        args
    }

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
    fn a_printed_command_has_every_option_and_reads_back_the_same() {
        let line = "kleya space init work --bucket my-bucket --prefix 'a b' \
             --endpoint-url 'http://h:1/?a=1&b=$HOME' --region eu-west-1 --key-store file \
             --key-selector 'op://it'\\''s/x' --vcs jj --cache-max-gib 7 --author-name \"A 'B' C\" \
             --author-email a@b.c --config /tmp/~x --no-commit-signing";
        let given = parse(&words(line));
        let printed = with_prefix(&given, Some("-odd prefix"));
        let mut expected = given;
        expected.prefix = Some("-odd prefix".into());
        let read = parse(&words(&printed));
        assert_eq!(format!("{read:?}"), format!("{expected:?}"), "{printed}");
    }

    #[test]
    fn what_was_not_given_is_not_printed() {
        let line = "kleya space init work --bucket my-bucket";
        let mut args = parse(&words(line));
        args.config_file = None;
        assert_eq!(with_prefix(&args, None), line);
        let with = with_prefix(&args, Some("work-5c1e09ab"));
        assert_eq!(with, format!("{line} --prefix work-5c1e09ab"));
    }

    #[test]
    fn a_proposed_mount_reads_the_same_configuration() {
        let name = SpaceName::new("work").unwrap();
        assert_eq!(mount(&name, None), "kleya space mount work");
        for file in ["/tmp/a b/it's.toml", "-odd.toml", "conf.toml"] {
            let cli = Cli::try_parse_from(words(&mount(&name, Some(file)))).unwrap();
            assert_eq!(cli.config.as_deref(), Some(file));
        }
    }

    #[test]
    fn only_words_that_every_shell_leaves_alone_stay_unquoted() {
        for plain in ["eu-west-1", "a/b_c.d", "https://h:9000", "a@b.c"] {
            assert_eq!(quoted(plain), plain);
        }
        for (value, word) in [
            ("", "''"),
            ("~", "'~'"),
            ("=x", "'=x'"),
            ("a b", "'a b'"),
            ("it's", r"'it'\''s'"),
            ("\u{e9}", "'\u{e9}'"),
        ] {
            assert_eq!(quoted(value), word);
        }
    }

    #[test]
    fn a_proposed_prefix_is_beside_the_one_in_use() {
        let name = SpaceName::new("work").unwrap();
        let id = HybridSigningKeyPair::generate().unwrap().space_id();
        let digits = &id.to_hex()[..8];
        for (in_use, stem) in [("", "work"), ("/", "work"), ("team/x/", "team/x")] {
            let proposed = other_prefix(in_use, &name, &id);
            assert_eq!(proposed, format!("{stem}-{digits}"));
        }
    }
}
