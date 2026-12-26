//! The look at the prefix in the bucket, before `init` writes anything.

use super::{
    super::{map_space_ipc_error, owner::unexpected},
    ask, command,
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

/// What a `kleya-spaced` says that is older than this request.
const UNKNOWN_REQUEST: &str = "unknown variant `init-check`";

/// Fail unless the prefix of `config` is known to have nothing of a Space.
pub(super) async fn require_empty(
    spaced: &Path,
    args: &SpaceInitArgs,
    config: &SpaceConfig,
    subkeys: AttachSubkeys,
    cancel: &CancellationToken,
) -> Result<()> {
    match look(spaced, config, subkeys, cancel).await? {
        (InitState::Empty, None) => Ok(()),
        (InitState::Occupied, Some(found)) => Err(in_use(args, config, found)),
        _ => Err(unexpected("init-check")),
    }
}

async fn look(
    spaced: &Path,
    config: &SpaceConfig,
    subkeys: AttachSubkeys,
    cancel: &CancellationToken,
) -> Result<(InitState, Option<LayoutName>)> {
    let request = WorkerRequest::InitCheck {
        config: Box::new(config.clone()),
        subkeys: Box::new(subkeys),
    };
    match ask(spaced, &request, cancel).await {
        Ok(WorkerResponse::InitState { state, found }) if state.fits(found) => Ok((state, found)),
        Ok(WorkerResponse::Error { reason, .. }) if reason.contains(UNKNOWN_REQUEST) => {
            Err(Error::ConfigInvalid {
                reason: "this kleya-spaced is older than kleya and cannot look at the bucket. \
                         Nothing was changed. Run: kleya cap update spaces"
                    .into(),
            })
        }
        Ok(WorkerResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason,
        }) => Err(unknown(config, &reason)),
        Ok(WorkerResponse::Error { code, reason }) => {
            let name = config.space_name.as_str();
            Err(map_space_ipc_error(code, name, None, reason))
        }
        Ok(_) => Err(unexpected("init-check")),
        Err(Error::Io(e)) => Err(unknown(config, &e.to_string())),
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

fn unknown(config: &SpaceConfig, reason: &str) -> Error {
    let needed = match config.prefix.trim_matches('/') {
        "" => format!("the bucket '{}'", config.bucket),
        prefix => format!("the prefix '{prefix}/*'"),
    };
    Error::Io(io::Error::other(format!(
        "cannot tell whether '{}' is empty: {reason}. Nothing was changed. This needs \
         s3:ListBucket for {needed}",
        place(config)
    )))
}
