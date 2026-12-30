//! The format of the shared data of a Space, which this machine raises with its root key before it
//! gives anyone access who may store data of a newer one.
//!
//! "Format of the shared data" in `03-sparse-storage-and-s3.md` specifies the cases.

use super::{
    builds::{self, Update},
    map_space_err,
    owner::{unexpected, Owner},
};
use crate::output;
use kleya_core::{Error, Result};
use kleya_ipc::HostBinding;
use space_core::{
    crypto::sign_space_format,
    format::Outdated,
    limits::{SPACE_FORMAT, SPACE_FORMAT_FIRST},
    model::{
        worker::{WorkerRequest, WorkerResponse},
        KeyId, SpaceIpcResponse, SpaceName,
    },
    SpaceError,
};
use tokio_util::sync::CancellationToken;

/// Whether a daemon gets a grant for a Space whose record says a format of at least its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Current,
    /// It gets one, because edits wait there, and it knows itself what it must not do.
    Outdated,
    /// It would not notice that it is outdated.
    Unaware,
}

/// Judge a daemon that names `daemon` as its format, for a Space whose format is `space`.
const fn judge(daemon: Option<u32>, space: u32) -> Verdict {
    match daemon {
        Some(daemon) if daemon < space => Verdict::Outdated,
        None if space > SPACE_FORMAT_FIRST => Verdict::Unaware,
        Some(_) | None => Verdict::Current,
    }
}

/// Raise the format of the Space to that of the daemon that is about to get a grant, and refuse the
/// grant if the daemon could do harm with it. `node` is where the daemon runs, or this host.
///
/// Nothing is signed if this fails. Returns whether the format has to be raised once more after the
/// attach, because the bucket has nothing of the Space yet.
pub(super) async fn prepare_grant(
    owner: &Owner,
    enrolled: &SpaceIpcResponse,
    node: Option<&HostBinding>,
    cancel: &CancellationToken,
) -> Result<Option<u32>> {
    let SpaceIpcResponse::EnrollInfo { format: daemon, .. } = enrolled else {
        // The caller says what is wrong with the answer.
        return Ok(None);
    };
    let space = &owner.config.space_name;
    let update = Update::of(space, node);
    if let Some(format) = daemon.filter(|format| *format > SPACE_FORMAT) {
        // A Node could name any number, and so stop all other hosts.
        return Err(Error::ConfigInvalid {
            reason: format!(
                "{} is newer than this kleya and stores data of format {format}, while this one \
                 knows {SPACE_FORMAT}. It got no access. First update this one with `kleya \
                 update`, then repeat the command",
                update.daemon()
            ),
        });
    }
    let format = owner.raise_format(*daemon, cancel).await?;
    match (judge(*daemon, format), daemon) {
        (Verdict::Unaware, _) => Err(Error::ConfigInvalid {
            reason: format!(
                "{} is older than what the Space is used with, whose shared branches and files it \
                 could damage. It got no access. To give it the new one{}. If the unmount is \
                 refused because edits wait, repeat it with --offline, which keeps them there for \
                 the next mount",
                update.daemon(),
                update.commands()
            ),
        }),
        (Verdict::Outdated, Some(known)) => {
            hint_outdated(space, node, format, *known);
            Ok(None)
        }
        _ => Ok(daemon.filter(|daemon| *daemon > format)),
    }
}

/// Say what the status of the Space will say there.
fn hint_outdated(space: &SpaceName, node: Option<&HostBinding>, format: u32, known: u32) {
    let outdated = Outdated {
        space: space.clone(),
        format,
        known,
        changes_wait: false,
    };
    let text = builds::with_commands_of(space, node, outdated.to_string());
    let place = Update::of(space, node).place();
    output::hint(format_args!("space '{space}'{place}: {text}"));
}

impl Owner {
    /// Have the store say at least the format `wanted`, and return what it says then. That is lower
    /// if nothing at all is where the Space should be, because nothing is stored there then. `None`
    /// changes nothing, and so does format 1, which has no record.
    pub(super) async fn raise_format(
        &self,
        wanted: Option<u32>,
        cancel: &CancellationToken,
    ) -> Result<u32> {
        let wanted = wanted.filter(|format| *format > SPACE_FORMAT_FIRST);
        let sign = |format| sign_space_format(&self.root.signer, format).map(Box::new);
        let record = wanted.map(sign).transpose().map_err(map_space_err)?;
        let request = WorkerRequest::RaiseFormat {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys(KeyId::FIRST)),
            record,
        };
        match self.invoke(&request, Some(cancel)).await? {
            WorkerResponse::FormatState { format } if format >= SPACE_FORMAT_FIRST => Ok(format),
            _ => Err(unexpected("raise-format")),
        }
    }

    /// Raise the format to that of this `kleya`, before it stores signed records itself. Fails if
    /// the Space has a newer one.
    pub(super) async fn raise_own_format(&self, cancel: &CancellationToken) -> Result<()> {
        let format = self.raise_format(Some(SPACE_FORMAT), cancel).await?;
        if format <= SPACE_FORMAT {
            return Ok(());
        }
        Err(map_space_err(SpaceError::OutdatedCommand {
            space: self.config.space_name.clone(),
            format,
            known: SPACE_FORMAT,
        }))
    }

    /// The format of the Space. If this `kleya` does not know it, say that what the command cannot
    /// read may be newer and not damaged.
    pub(super) async fn read_format(&self, cancel: &CancellationToken) -> Result<u32> {
        let format = self.raise_format(None, cancel).await?;
        if format > SPACE_FORMAT {
            output::hint(newer_note(&self.config.space_name, format));
        }
        Ok(format)
    }
}

fn newer_note(space: &SpaceName, format: u32) -> String {
    format!(
        "this kleya is outdated: Space '{space}' is used with a newer one (format {format}, this \
         kleya has {SPACE_FORMAT}). What it reports as unreadable may be newer and not damaged. \
         Update it with `kleya update`, and delete nothing before that"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grant_is_refused_only_to_a_daemon_that_would_not_notice() {
        use Verdict::{Current, Outdated, Unaware};
        for (daemon, space, expected) in [
            (None, 1, Current),
            (None, 2, Unaware),
            (None, u32::MAX, Unaware),
            (Some(2), 2, Current),
            (Some(2), 3, Outdated),
            (Some(3), 3, Current),
        ] {
            assert_eq!(judge(daemon, space), expected, "{daemon:?} {space}");
        }
    }
}
