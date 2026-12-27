//! What tools keep outside the mount: showing it, and deleting it on request.

use super::{
    place::{explain, has_state, OLDER_REASON},
    send_local_space_ipc, start_local_space,
};
use crate::{bus::is_invalid_reply, output};
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{HostFilesStatus, HostFilesTool, SpaceIpcRequest, SpaceIpcResponse, SpaceName},
};
use std::io;
use tokio_util::sync::CancellationToken;

const STATUS: SpaceIpcRequest = SpaceIpcRequest::Status {
    ipc_version: IPC_VERSION_V1,
};
const CLEAN: SpaceIpcRequest = SpaceIpcRequest::CleanHostFiles {
    ipc_version: IPC_VERSION_V1,
};
/// Ends a daemon that has nothing mounted, and keeps a local store.
const END: SpaceIpcRequest = SpaceIpcRequest::Unmount {
    ipc_version: IPC_VERSION_V1,
    force: false,
    offline: true,
    discard: false,
};

/// Say where an unmount has left files that it could not delete.
pub(super) fn left_note(dir: Option<String>) -> Option<String> {
    dir.map(|dir| {
        format!(
            "host files in '{dir}' could not be deleted; the next mount of the Space tries again"
        )
    })
}

/// The line of `kleya space status` for one directory.
pub(super) fn line(status: &HostFilesStatus) -> String {
    if status.left {
        return format!("host-files left path={}", status.path);
    }
    let bound = if status.complete { "" } else { ">" };
    let sizes = HostFilesTool::ALL.map(|tool| {
        let bytes = status.bytes.get(&tool);
        // A tool without files has none, also if the others were not counted to the end.
        bytes.map_or_else(
            || format!("{tool}=0"),
            |bytes| format!("{tool}={bound}{bytes}"),
        )
    });
    format!(
        "host-files ws={} {} path={}",
        status.workspace,
        sizes.join(" "),
        status.path
    )
}

/// Dispatch `kleya space scratch clean NAME --host-files`.
///
/// Without a running daemon this starts one, which also deletes what an earlier one has left, and
/// ends it again.
pub(super) async fn run_clean(
    cfg: &ParsedConfig,
    space: &SpaceName,
    cancel: &CancellationToken,
) -> Result<i32> {
    let name = space.as_str();
    let is_running = match send_local_space_ipc(name, &STATUS).await {
        Ok(_) => true,
        Err(err) => is_invalid_reply(&err),
    };
    if !is_running && !has_state(space)? {
        return Err(Error::InstanceNotFound {
            name: format!("space '{space}'"),
            region: "this host".into(),
        });
    }
    let answer = if is_running {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::UserAborted),
            answer = send_local_space_ipc(name, &CLEAN) => answer,
        }
    } else {
        let answer = start_local_space(cfg, name, &CLEAN, cancel).await;
        end_unused(space).await;
        answer
    };
    match answer? {
        SpaceIpcResponse::Ok => {
            output::line(format_args!("deleted the host files of space '{space}'"))?;
            Ok(0)
        }
        SpaceIpcResponse::Error { reason, .. } if reason.starts_with(OLDER_REASON) => {
            Err(Error::ConfigInvalid {
                reason: format!(
                    "the kleya-spaced that serves space '{space}' is older than this kleya and \
                     has no host files"
                ),
            })
        }
        SpaceIpcResponse::Error { code, reason } => explain(code, space, reason),
        _ => Err(Error::Io(io::Error::other(
            "unexpected SpaceIpcResponse to CleanHostFiles",
        ))),
    }
}

/// End the daemon that was started here, unless something else has mounted the Space meanwhile.
async fn end_unused(space: &SpaceName) {
    let status = send_local_space_ipc(space.as_str(), &STATUS).await;
    let is_used = match &status {
        Ok(SpaceIpcResponse::Status { store_retained, .. }) => !store_retained,
        Ok(_) => false,
        Err(_) => return,
    };
    if is_used {
        return;
    }
    if let Err(err) = send_local_space_ipc(space.as_str(), &END).await {
        output::hint(format_args!(
            "the daemon of space '{space}' goes on running: {err}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::model::WorkspaceName;

    #[test]
    fn a_line_has_every_tool_and_marks_lower_bounds() {
        let mut status = HostFilesStatus {
            workspace: WorkspaceName::new("main").unwrap(),
            path: "/home/me/.cache/kleya/workspaces/ab/main".into(),
            left: false,
            bytes: [(HostFilesTool::Pnpm, 7), (HostFilesTool::Uv, 0)].into(),
            complete: true,
        };
        let path = "path=/home/me/.cache/kleya/workspaces/ab/main";
        let whole = format!("host-files ws=main pnpm=7 uv=0 cargo=0 {path}");
        assert_eq!(line(&status), whole);
        status.complete = false;
        let bounds = format!("host-files ws=main pnpm=>7 uv=>0 cargo=0 {path}");
        assert_eq!(line(&status), bounds);
        status.left = true;
        assert_eq!(line(&status), format!("host-files left {path}"));
    }

    #[test]
    fn a_note_names_what_is_left() {
        assert_eq!(left_note(None), None);
        let note = left_note(Some("/c/kleya/workspaces/ab".into())).unwrap();
        assert!(note.contains("'/c/kleya/workspaces/ab' could not be deleted"));
    }
}
