//! The look at the prefix in the bucket, before `init` writes anything.

use super::{
    super::{map_space_ipc_error, owner::unexpected},
    ask, command, config_path, key_place,
};
use crate::clap_args::SpaceInitArgs;
use kleya_core::{Error, Result};
use space_core::{
    crypto::AttachSubkeys,
    model::{
        worker::{WorkerRequest, WorkerResponse},
        InitState, LayoutName, SpaceConfig, SpaceIpcErrorCode,
    },
};
use std::{io, path::Path};
use tokio_util::sync::CancellationToken;

/// What a `kleya-spaced` says that is older than this request, or than its field for a repeat.
const UNKNOWN_REQUEST: [&str; 2] = ["unknown variant `init-check`", "unknown field `is_repeat`"];

/// Fail unless the prefix of `config` is known to have nothing of a Space.
pub(super) async fn require_empty(
    spaced: &Path,
    args: &SpaceInitArgs,
    config: &SpaceConfig,
    subkeys: AttachSubkeys,
    cancel: &CancellationToken,
) -> Result<()> {
    match look(spaced, config, subkeys, false, cancel).await? {
        (InitState::Empty, None) => Ok(()),
        (InitState::Occupied, Some(found)) => Err(in_use(args, config, found)),
        _ => Err(unexpected("init-check")),
    }
}

/// Ask what the prefix of `config` is for this Space, whose keys exist already if `is_repeat`.
pub(super) async fn look(
    spaced: &Path,
    config: &SpaceConfig,
    subkeys: AttachSubkeys,
    is_repeat: bool,
    cancel: &CancellationToken,
) -> Result<(InitState, Option<LayoutName>)> {
    let request = WorkerRequest::InitCheck {
        config: Box::new(config.clone()),
        subkeys: Box::new(subkeys),
        is_repeat,
    };
    match ask(spaced, &request, cancel).await {
        Ok(WorkerResponse::InitState { state, found }) if state.fits(found) => Ok((state, found)),
        Ok(WorkerResponse::Error { reason, .. })
            if UNKNOWN_REQUEST.iter().any(|said| reason.contains(said)) =>
        {
            Err(Error::ConfigInvalid {
                reason: "this kleya-spaced is older than kleya and cannot look at the bucket. \
                         Nothing was changed. Run: kleya cap update spaces"
                    .into(),
            })
        }
        Ok(WorkerResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason,
        }) => Err(unknown(config, is_repeat, &reason)),
        Ok(WorkerResponse::Error { code, reason }) => {
            let name = config.space_name.as_str();
            Err(map_space_ipc_error(code, name, None, reason))
        }
        Ok(_) => Err(unexpected("init-check")),
        Err(Error::Io(e)) => Err(unknown(config, is_repeat, &e.to_string())),
        Err(other) => Err(other),
    }
}

/// The prefix as messages name it.
pub(super) fn place(config: &SpaceConfig) -> String {
    let (bucket, prefix) = (&config.bucket, config.prefix.trim_matches('/'));
    let slash = if prefix.is_empty() { "" } else { "/" };
    format!("s3://{bucket}/{prefix}{slash}")
}

fn in_use(args: &SpaceInitArgs, config: &SpaceConfig, found: LayoutName) -> Error {
    let other = command::other_prefix(&config.prefix, &config.space_name, &config.space_id);
    Error::ConfigInvalid {
        reason: format!(
            "'{}' is in use: it has '{found}'. Nothing was changed. For a new Space, use another \
             prefix: {}",
            place(config),
            command::with_prefix(args, Some(&other))
        ),
    }
}

fn unknown(config: &SpaceConfig, is_repeat: bool, reason: &str) -> Error {
    let needed = match config.prefix.trim_matches('/') {
        "" => format!("the bucket '{}'", config.bucket),
        prefix => format!("the prefix '{prefix}/*'"),
    };
    let place = place(config);
    let (question, rights) = if is_repeat {
        let question = format!("cannot tell what is in '{place}'");
        (question, "s3:ListBucket and s3:GetObject")
    } else {
        let question = format!("cannot tell whether '{place}' is empty");
        (question, "s3:ListBucket")
    };
    Error::Io(io::Error::other(format!(
        "{question}: {reason}. Nothing was changed. This needs {rights} for {needed}"
    )))
}

/// The refusal of an `init` whose files are on this host, but whose prefix is of others.
pub(super) fn taken(args: &SpaceInitArgs, dir: &Path, config: &SpaceConfig) -> Error {
    let name = &config.space_name;
    let other = command::other_prefix(&config.prefix, name, &config.space_id);
    Error::ConfigInvalid {
        reason: format!(
            "another host has made a Space in '{}'. The root key in {} stays and opens nothing \
             there. Set \"prefix\" in '{}' to '{other}', then run: {}",
            place(config),
            key_place(dir, config),
            config_path(dir, name).display(),
            command::with_prefix(args, None)
        ),
    }
}

/// Why nothing was uploaded: `path` is not known to be on the disk.
pub(super) fn unsettled(
    args: &SpaceInitArgs,
    config: &SpaceConfig,
    path: &Path,
    failure: &io::Error,
) -> String {
    format!(
        "'{}' is not known to be on the disk: {failure}. Nothing was stored in '{}'. The \
         configuration and the root key stay. To finish, run: {}",
        path.display(),
        place(config),
        command::with_prefix(args, args.prefix.as_deref())
    )
}

/// What is left to do after an upload of which nobody knows whether it took effect.
pub(super) fn unconfirmed(args: &SpaceInitArgs, config: &SpaceConfig, reason: &str) -> String {
    format!(
        "the manifest is not known to be in '{}': {reason}. The configuration and the root key \
         stay. To finish, run: {}",
        place(config),
        command::with_prefix(args, args.prefix.as_deref())
    )
}
