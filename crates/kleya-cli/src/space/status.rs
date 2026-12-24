//! `kleya space status`: what a Space has on this host, also without a running daemon.

use super::{map_space_ipc_error, send_local_space_ipc, utc};
use crate::{bus::is_invalid_reply, envelope::print_json_data, output};
use kleya_core::{Error, Result};
use kleya_ipc::spaces_state_dir;
use space_core::{
    limits::IPC_VERSION_V1,
    model::{
        DurabilityStatus, HydrationStatus, LocalStoreRecord, SharedPublicationStatus,
        SpaceIpcRequest, SpaceIpcResponse, SpaceName, UnpublishedArea, WorkspaceDurability,
        WorkspaceName,
    },
};
use std::io;

/// What `store.json` says of a local store on this host. `None` means that there is no store.
pub(super) fn retained_store(space: &SpaceName) -> Result<Option<LocalStoreRecord>> {
    let store = LocalStoreRecord::store_dir(&spaces_state_dir(false), space);
    LocalStoreRecord::read(&store).map_err(super::map_space_err)
}

/// Dispatch `kleya space status NAME [--json]`.
pub(super) async fn run_status(space: &SpaceName, json: bool) -> Result<i32> {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    match send_local_space_ipc(space.as_str(), &request).await {
        Ok(SpaceIpcResponse::Error { code, reason }) => {
            Err(map_space_ipc_error(code, space.as_str(), None, reason))
        }
        Ok(status) => print_status(space, status, json),
        Err(err) if is_invalid_reply(&err) => Err(err),
        Err(err) => {
            let record = retained_store(space)?.ok_or(err)?;
            print_store(space, &record, json)
        }
    }
}

/// Whether a retained store may have edits that are not in the bucket, as an attribute.
const fn unflushed_edits(flushed: bool) -> &'static str {
    if flushed {
        "none"
    } else {
        "possible"
    }
}

fn print_store(space: &SpaceName, record: &LocalStoreRecord, json: bool) -> Result<i32> {
    if json {
        print_json_data(&serde_json::json!({
            "space_name": space,
            "space_id": record.space_id,
            "daemon_running": false,
            "mounted": false,
            "mountpoint": null,
            "leased_workspaces": [],
            "online_peers": 0,
            "store_retained": true,
            "store_flushed": record.flushed,
            "durability": null,
            "hydration": null,
        }))?;
    } else {
        output::line(format_args!(
            "space={space} id={} mounted=false mountpoint=- peers=0 leased=0 store=retained \
             unflushed_edits={}",
            record.space_id,
            unflushed_edits(record.flushed)
        ))?;
    }
    Ok(0)
}

fn print_status(space: &SpaceName, status: SpaceIpcResponse, json: bool) -> Result<i32> {
    let SpaceIpcResponse::Status {
        space_name,
        space_id,
        mounted,
        mountpoint,
        leased_workspaces,
        online_peers,
        store_retained,
        durability,
        hydration,
    } = status
    else {
        return Err(Error::Io(io::Error::other(
            "unexpected SpaceIpcResponse to Status",
        )));
    };
    // Without a key, the daemon knows no more than this file does.
    let record = if store_retained {
        retained_store(space).ok().flatten()
    } else {
        None
    };
    let flushed = record.map(|record| record.flushed);
    if json {
        print_json_data(&serde_json::json!({
            "space_name": space_name,
            "space_id": space_id,
            "daemon_running": true,
            "mounted": mounted,
            "mountpoint": mountpoint,
            "leased_workspaces": leased_workspaces,
            "online_peers": online_peers,
            "store_retained": store_retained,
            "store_flushed": flushed,
            "durability": durability,
            "hydration": hydration,
        }))?;
        return Ok(0);
    }
    let store = match flushed {
        _ if !store_retained => String::new(),
        Some(flushed) => format!(
            " store=retained unflushed_edits={}",
            unflushed_edits(flushed)
        ),
        None => " store=retained".to_owned(),
    };
    output::line(format_args!(
        "space={space_name} id={space_id} mounted={mounted} mountpoint={} peers={online_peers} \
         leased={}{store}",
        mountpoint.as_deref().unwrap_or("-"),
        leased_workspaces.len()
    ))?;
    if let Some(durability) = durability {
        print_durability(&durability)?;
    }
    if let Some(hydration) = hydration {
        print_hydration(&hydration)?;
    }
    Ok(0)
}

fn print_durability(durability: &DurabilityStatus) -> Result<()> {
    for workspace in &durability.workspaces {
        output::line(workspace_line(workspace))?;
    }
    if !durability.unpublished_areas.is_empty() {
        let areas = durability.unpublished_areas.iter();
        let areas: Vec<&str> = areas.map(|area| area.dir()).collect();
        output::line(format_args!("unpublished={}", areas.join(",")))?;
    }
    if durability.shared != SharedPublicationStatus::default() {
        output::line(shared_line(&durability.shared))?;
    }
    Ok(())
}

/// Show one line for each source of chunks, and one for the local cache.
fn print_hydration(hydration: &HydrationStatus) -> Result<()> {
    let or_dash = |value: Option<String>| value.unwrap_or_else(|| "-".into());
    for source in &hydration.sources {
        let millis = |latency: Option<u64>| or_dash(latency.map(|ms| ms.to_string()));
        output::line(format_args!(
            "source={} site={} strategy={} inflight={} hits={} misses={} failures={} \
             hedge_wins={} p50_ms={} p95_ms={}",
            source.source,
            or_dash(source.site.as_ref().map(ToString::to_string)),
            source.strategy,
            source.inflight,
            source.hits,
            source.misses,
            source.failures,
            source.hedge_wins,
            millis(source.latency_p50_ms),
            millis(source.latency_p95_ms),
        ))?;
    }
    let cache = &hydration.cache;
    output::line(format_args!(
        "site={} policy_blocked_reads={} cache_used_bytes={} cache_limit_bytes={} \
         cache_evicted_chunks={} cache_uncached_chunks={}",
        or_dash(hydration.site.as_ref().map(ToString::to_string)),
        hydration.policy_blocked_reads,
        cache.used_bytes,
        cache.limit_bytes,
        cache.evicted_chunks,
        cache.uncached_chunks,
    ))
}

/// What has become of branches, commits and artifacts. Lists that are empty are left out.
fn shared_line(status: &SharedPublicationStatus) -> String {
    let time = |at: Option<u64>| at.map_or_else(|| "-".to_owned(), utc);
    let mut line = format!(
        "shared state={} last_published={} last_applied={}",
        status.state,
        time(status.last_published_at),
        time(status.last_applied_at)
    );
    for (label, names) in [
        ("diverged_refs", &status.diverged_refs),
        ("conflict_paths", &status.conflict_paths),
        ("local_only", &status.unpublished),
    ] {
        if !names.is_empty() {
            line.extend([" ", label, "=", &names.join(",")]);
        }
    }
    if let Some(error) = &status.last_error {
        line.push_str(" last_error=");
        line.push_str(error);
    }
    line
}

fn workspace_line(status: &WorkspaceDurability) -> String {
    let last_flush = status.last_flush_at.map_or_else(|| "-".to_owned(), utc);
    let error = status.last_error.as_deref();
    let error = error.map_or_else(String::new, |error| format!(" last_error={error}"));
    format!(
        "workspace={} state={} unflushed_files={} unflushed_bytes={} \
         last_flush={last_flush}{error}",
        status.workspace, status.state, status.unflushed_files, status.unflushed_bytes
    )
}

/// Say which parts of the repository do not travel with a released workspace. That the daemon does not
/// answer any more is no reason to fail, because the release is done.
pub(super) async fn warn_of_local_commits(space: &SpaceName, workspace: &WorkspaceName) {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let Ok(SpaceIpcResponse::Status {
        durability: Some(durability),
        ..
    }) = send_local_space_ipc(space.as_str(), &request).await
    else {
        return;
    };
    if durability
        .unpublished_areas
        .contains(&UnpublishedArea::Repo)
    {
        let local = &durability.shared.unpublished;
        if local.is_empty() {
            output::hint(format_args!(
                "repo/ of space '{space}' has local changes that are not stored in the bucket; a \
                 host that attaches '{workspace}' will not have the commits made here"
            ));
        } else {
            output::hint(format_args!(
                "these parts of repo/ of space '{space}' stay on this host, and a host that \
                 attaches '{workspace}' will not have them: {}",
                local.join(", ")
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::model::WorkspaceFlushState;

    #[test]
    fn a_workspace_line_has_its_state_counts_and_last_flush() {
        let mut status = WorkspaceDurability {
            workspace: WorkspaceName::new("main").unwrap(),
            state: WorkspaceFlushState::Clean,
            unflushed_files: 0,
            unflushed_bytes: 0,
            last_flush_at: None,
            last_error: None,
        };
        let line = workspace_line(&status);
        assert_eq!(
            line,
            "workspace=main state=clean unflushed_files=0 unflushed_bytes=0 last_flush=-"
        );
        status.state = WorkspaceFlushState::Failing;
        (status.unflushed_files, status.unflushed_bytes) = (2, 70_000);
        status.last_flush_at = Some(1_760_000_000);
        status.last_error = Some("connection cut".into());
        let line = workspace_line(&status);
        assert!(line.contains("state=failing unflushed_files=2 unflushed_bytes=70000"));
        assert!(line.contains("last_flush=2025-10-09T08:53:20Z last_error=connection cut"));
    }
}
