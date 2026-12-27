//! Since when a Space has not reached its bucket, and what helps.

use super::{send_local_space_ipc, utc};
use crate::{output, status::duration};
use kleya_core::Error;
use space_core::{
    limits::IPC_VERSION_V1,
    model::{DurabilityStatus, SpaceIpcRequest, SpaceIpcResponse, SpaceName},
    store_access::StoreBarrier,
};
use std::time::Duration;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// Limit on the question to the daemon after a command has failed.
const SILENCE_ASKED_TIMEOUT: Duration = Duration::from_secs(2);

/// A Space that does not reach its bucket, and why.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Silence {
    /// When it last did, in Unix seconds, if it did since the daemon has attached it.
    since: Option<u64>,
    /// The reason, with what helps.
    reason: String,
}

impl Silence {
    /// `None` if the bucket is reached, or something else than access to it has failed.
    pub(super) fn of(durability: &DurabilityStatus) -> Option<Self> {
        let shared = &durability.shared;
        let of_workspaces = durability.workspaces.iter();
        let errors = of_workspaces.filter_map(|it| it.last_error.as_deref());
        let mut errors = errors.chain(shared.last_error.as_deref());
        let (_, reason) = errors.find_map(StoreBarrier::explained_in)?;
        let flushes = durability.workspaces.iter().map(|it| it.last_flush_at);
        let since = flushes
            .chain([shared.last_published_at, shared.last_applied_at])
            .flatten()
            .max();
        Some(Self {
            since,
            reason: reason.to_owned(),
        })
    }

    /// The time, as the subject of a sentence about the bucket. `now` is `None` if this host has
    /// no clock.
    fn since(&self, now: Option<u64>) -> String {
        let Some(since) = self.since else {
            return "nothing has been stored in the bucket or read from it since the Space was \
                    attached"
                .into();
        };
        let ago = now.and_then(|now| now.checked_sub(since));
        let ago = ago.map_or_else(String::new, |ago| format!(" ({})", duration(ago)));
        format!(
            "nothing has been stored in the bucket or read from it since {}{ago}",
            utc(since)
        )
    }

    pub(super) fn hint(&self) {
        let since = self.since(super::now_unix().ok());
        output::hint(format_args!("{since}: {}", self.reason));
    }
}

/// After a command about `space` has failed because the bucket cannot be used, say since when. The
/// error itself has the reason. Nothing is said if no daemon knows it.
pub(super) async fn hint_after(space: &SpaceName, failed: &Error, cancel: &CancellationToken) {
    if StoreBarrier::named_in(&failed.to_string()).is_none() {
        return;
    }
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let asked = timeout(
        SILENCE_ASKED_TIMEOUT,
        send_local_space_ipc(space.as_str(), &request),
    );
    let answer = tokio::select! {
        biased;
        () = cancel.cancelled() => return,
        answer = asked => answer,
    };
    let Ok(Ok(SpaceIpcResponse::Status {
        durability: Some(durability),
        ..
    })) = answer
    else {
        return;
    };
    if let Some(silence) = Silence::of(&durability) {
        output::hint(silence.since(super::now_unix().ok()));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use space_core::model::{
        SharedPublicationStatus, WorkspaceDurability, WorkspaceFlushState, WorkspaceName,
    };

    const NOW: u64 = 1_760_000_000;

    fn durability(workspace_error: Option<&str>, shared_error: Option<&str>) -> DurabilityStatus {
        DurabilityStatus {
            workspaces: vec![WorkspaceDurability {
                workspace: WorkspaceName::new("main").unwrap(),
                state: WorkspaceFlushState::Failing,
                unflushed_files: 1,
                unflushed_bytes: 1,
                last_flush_at: Some(NOW - 7_200),
                last_error: workspace_error.map(str::to_owned),
            }],
            shared: SharedPublicationStatus {
                last_applied_at: Some(NOW - 3_720),
                last_error: shared_error.map(str::to_owned),
                ..SharedPublicationStatus::default()
            },
            ..DurabilityStatus::default()
        }
    }

    #[test]
    fn the_last_contact_and_the_reason_are_told() {
        let reason = "the AWS login has expired; run `aws sso login --profile dev`";
        let text = format!("flush of 'main' is incomplete: storage adapter s3: {reason}");
        for status in [
            durability(Some(&text), None),
            durability(Some("x"), Some(&text)),
        ] {
            let silence = Silence::of(&status).unwrap();
            assert_eq!(silence.reason, reason);
            let since = silence.since(Some(NOW));
            assert!(
                since.ends_with("since 2025-10-09T07:51:20Z (1h 2m)"),
                "{since}"
            );
            // A clock that was set back tells no time.
            let since = silence.since(Some(NOW - 7_200));
            assert!(since.ends_with("07:51:20Z"), "{since}");
        }
        let mut never = durability(Some(&text), None);
        never.workspaces[0].last_flush_at = None;
        never.shared.last_applied_at = None;
        let since = Silence::of(&never).unwrap().since(Some(NOW));
        assert!(since.ends_with("since the Space was attached"), "{since}");
    }

    #[test]
    fn another_error_is_no_silence() {
        assert_eq!(Silence::of(&durability(None, None)), None);
        let other = durability(Some("snapshot CBOR exceeds limit"), None);
        assert_eq!(Silence::of(&other), None);
    }
}
