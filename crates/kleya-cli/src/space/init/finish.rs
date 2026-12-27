//! Finishing an `init` that ended before its manifest was stored, with the same root key.

use super::{
    super::{
        load_space_config_in, map_key_store_arg, unlock_key_envelope_in, INTERRUPT_NOTICE_TIMEOUT,
    },
    command, config_path, first_keys, missing_key, prefix, to_bucket, usable_spaced, Existing,
};
use crate::{clap_args::SpaceInitArgs, output};
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    crypto::DecodedKeyEnvelope,
    model::{InitState, KeyStoreKind, SpaceConfig, SpaceName},
};
use std::{io, path::Path};
use tokio_util::sync::CancellationToken;

/// The configuration of a Space on this host that an earlier `init` may have left unfinished.
///
/// `None` if there is no usable one, no root key for it, or an access record, which only a
/// Space that was used has.
pub(super) fn candidate(dir: &Path, name: &SpaceName) -> Result<Option<SpaceConfig>> {
    let existing = Existing::find(dir, name)?;
    if existing.config.is_none() || existing.access.is_some() {
        return Ok(None);
    }
    let Ok(config) = load_space_config_in(dir, name.as_str()) else {
        return Ok(None);
    };
    let has_key = config.key_store != KeyStoreKind::WindowsCredentialManager
        && missing_key(dir, &config, &existing).is_none();
    Ok(has_key.then_some(config))
}

/// Store the manifest of the Space `config`, unless the prefix says that it has one already or
/// is not of this Space. Never makes a key.
pub(super) async fn run(
    args: &SpaceInitArgs,
    cfg: &ParsedConfig,
    dir: &Path,
    config: &SpaceConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    check_options(args, config, &config_path(dir, &config.space_name))?;
    let spaced = usable_spaced(cfg)?;
    let root = unlock(dir, config);
    if is_interrupted(root.is_err(), config.key_store, cancel).await {
        return Ok(super::interrupted());
    }
    let root = root?;
    let keys = (&root.signer, &*root.master_key);

    let looked = prefix::look(&spaced, config, first_keys(keys), true, cancel).await;
    if cancel.is_cancelled() || matches!(looked, Err(Error::UserAborted)) {
        return Ok(super::interrupted());
    }
    let name = &config.space_name;
    let config_file = args.config_file.as_deref();
    let refusal = match looked?.0 {
        InitState::Empty | InitState::Unfinished => {
            output::hint(format_args!(
                "finishing space '{name}' with the root key that is on this host"
            ));
            return to_bucket(&spaced, args, dir, config, keys, cancel).await;
        }
        InitState::Occupied => return Err(prefix::taken(args, dir, config)),
        InitState::Complete => {
            format!(
                "space '{name}' is complete. To use it, run: {}",
                command::mount(name, config_file)
            )
        }
        InitState::KeysChanged => format!(
            "space '{name}' has changed its keys since it was made, so init cannot store a \
             manifest for it. It can be used without one, with default settings: {}",
            command::mount(name, config_file)
        ),
    };
    Err(Error::ConfigInvalid { reason: refusal })
}

/// Whether the user has pressed Ctrl-C while the key was read.
///
/// It ends `op` too, and this process can see that before it sees its own signal.
async fn is_interrupted(failed: bool, store: KeyStoreKind, cancel: &CancellationToken) -> bool {
    if failed && store == KeyStoreKind::Op {
        let noticed = tokio::time::timeout(INTERRUPT_NOTICE_TIMEOUT, cancel.cancelled());
        return noticed.await.is_ok();
    }
    cancel.is_cancelled()
}

/// The root key that belongs to `config`.
fn unlock(dir: &Path, config: &SpaceConfig) -> Result<DecodedKeyEnvelope> {
    let name = &config.space_name;
    let about = |reason: String| {
        format!(
            "the root key of space '{name}', which this host already has, cannot be used: \
             {reason}. Nothing was changed. Do not delete a key"
        )
    };
    let root = unlock_key_envelope_in(dir, config).map_err(|failure| match failure {
        Error::ConfigInvalid { reason } => Error::ConfigInvalid {
            reason: about(reason),
        },
        other => Error::Io(io::Error::other(about(other.to_string()))),
    })?;
    if root.signer.space_id() != config.space_id {
        return Err(Error::ConfigInvalid {
            reason: about("it is that of another Space than the configuration".into()),
        });
    }
    Ok(root)
}

/// Fail if the user gives an option that the configuration at `path` contradicts.
///
/// Only the manifest has `--vcs`, so that it applies as it is given.
fn check_options(args: &SpaceInitArgs, config: &SpaceConfig, path: &Path) -> Result<()> {
    let given = |option: &Option<String>, stored: Option<&String>| {
        option.is_none() || option.as_ref() == stored
    };
    let prefix = args
        .prefix
        .as_deref()
        .map(|prefix| prefix.trim_matches('/'));
    let store = args.key_store.map(map_key_store_arg);
    let author = config.author_template.as_ref();
    let options = [
        ("--bucket", args.bucket == config.bucket),
        (
            "--prefix",
            prefix.is_none_or(|prefix| prefix == config.prefix.trim_matches('/')),
        ),
        (
            "--endpoint-url",
            given(&args.endpoint_url, config.endpoint_url.as_ref()),
        ),
        (
            "--region (or KLEYA_REGION)",
            given(&args.region, config.region.as_ref()),
        ),
        (
            "--key-store",
            store.is_none_or(|store| store == config.key_store),
        ),
        (
            "--key-selector",
            given(&args.key_selector, config.key_selector.as_ref()),
        ),
        (
            "--cache-max-gib",
            args.cache_max_gib
                .is_none_or(|gib| gib == config.cache_max_gib),
        ),
        (
            "--no-commit-signing",
            !(args.no_commit_signing && config.commit_signing),
        ),
        (
            "--author-name",
            given(&args.author_name, author.map(|author| &author.author_name)),
        ),
        (
            "--author-email",
            given(
                &args.author_email,
                author.map(|author| &author.author_email),
            ),
        ),
    ];
    let Some((option, _)) = options.iter().find(|(_, agrees)| !agrees) else {
        return Ok(());
    };
    let name = &config.space_name;
    Err(Error::ConfigInvalid {
        reason: format!(
            "this host already has a Space '{name}', and {option} is not what its configuration \
             '{}' says. Nothing was changed. To finish that Space, leave the option out or give \
             it as the file has it; for a new Space, choose another name",
            path.display()
        ),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::clap_args::{Cli, Cmd, SpaceCommand};
    use clap::Parser as _;

    const PLAIN: [&str; 6] = ["kleya", "space", "init", "work", "--bucket", "b"];

    fn args(options: &[&str]) -> SpaceInitArgs {
        let cli = Cli::try_parse_from([&PLAIN[..], options].concat()).unwrap();
        match cli.command {
            Cmd::Space {
                action: SpaceCommand::Init(args),
            } => args,
            other => panic!("not an init: {other:?}"),
        }
    }

    fn stored() -> SpaceConfig {
        let root = space_core::crypto::HybridSigningKeyPair::generate().unwrap();
        let config = serde_json::json!({
            "space_name": "work", "space_id": root.space_id(), "bucket": "b",
            "prefix": "team/x/", "region": "eu-west-1", "key_store": "file",
            "cache_max_gib": 7, "commit_signing": true,
            "author_template": {"author_name": "A", "author_email": "a@example.com"},
        });
        serde_json::from_value(config).unwrap()
    }

    #[test]
    fn options_that_agree_with_the_file_or_are_left_out_are_accepted() {
        let all = [
            "--prefix",
            "/team/x",
            "--region",
            "eu-west-1",
            "--key-store",
            "file",
            "--cache-max-gib",
            "7",
            "--author-name",
            "A",
            "--author-email",
            "a@example.com",
        ];
        for options in [&[][..], &all, &["--vcs", "jj"], &["--vcs", "git"]] {
            let given = args(options);
            check_options(&given, &stored(), Path::new("work.json")).unwrap();
        }
    }

    #[test]
    fn every_option_that_the_file_contradicts_is_named() {
        let cases = [
            &["--prefix", "team"][..],
            &["--prefix", ""],
            &["--endpoint-url", "http://localhost:9000"],
            &["--region", "us-east-1"],
            &["--key-store", "op"],
            &["--key-selector", "op://vault/item"],
            &["--cache-max-gib", "8"],
            &["--no-commit-signing"],
            &["--author-name", "B"],
            &["--author-email", "b@example.com"],
        ];
        for options in cases {
            let refused = check_options(&args(options), &stored(), Path::new("dir/work.json"));
            let refused = refused.unwrap_err();
            assert_eq!(crate::exit_code::code_for(&refused), 2);
            let said = refused.to_string();
            assert!(
                said.contains(options[0]) && said.contains("'dir/work.json'"),
                "{said}"
            );
        }
        let mut elsewhere = stored();
        elsewhere.bucket = "c".into();
        let refused = check_options(&args(&[]), &elsewhere, Path::new("work.json"));
        assert!(refused.unwrap_err().to_string().contains("--bucket"));
    }

    #[test]
    fn the_unsigned_space_accepts_the_option_that_made_it_so() {
        let mut unsigned = stored();
        unsigned.commit_signing = false;
        for options in [&[][..], &["--no-commit-signing"]] {
            check_options(&args(options), &unsigned, Path::new("work.json")).unwrap();
        }
    }
}
