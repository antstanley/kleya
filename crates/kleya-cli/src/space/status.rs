//! `kleya space status`: what a Space has on this host, also without a running daemon.

use super::{
    ask_local_space,
    checkout::Checkouts,
    grants::describe_access,
    host_files, load_space_config,
    local_copy::{self, left_copy},
    map_space_ipc_error,
    owner::access_copy_path,
    place::{both_places, Setting},
    quarantine::Unrestored,
    refused,
    silence::Silence,
    spaces_config_dir,
    unmount::hint_each,
    utc,
};
use crate::{
    bus::{is_invalid_reply, resolve_runtime_paths},
    caller::Kleya,
    envelope::print_json_data,
    output,
};
use kleya_core::{Error, ParsedConfig, Result};
use kleya_ipc::{spaces_state_dir_beside, store_place};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{
        DurabilityStatus, HydrationStatus, KeyId, LocalCopyRecord, LocalCopyStatus,
        LocalStoreRecord, RefusedWrites, SharedPublicationStatus, SpaceGrant, SpaceId,
        SpaceIpcRequest, SpaceIpcResponse, SpaceName, UnpublishedArea, WorkspaceDurability,
        WorkspaceName,
    },
};
use std::io;
use tokio_util::sync::CancellationToken;

/// What `store.json` says of a local store on this host. `None` means that there is no store.
/// Fails if its place is missing.
pub(crate) fn retained_store(space: &SpaceName) -> Result<Option<LocalStoreRecord>> {
    let state_dir = spaces_state_dir_beside(&resolve_runtime_paths()?.runtime_dir)?;
    let store = store_place(&state_dir, space.as_str())?.store();
    LocalStoreRecord::read(&store).map_err(super::map_space_err)
}

/// Where the store is, and where the configuration wants it to be.
struct Places {
    store_dir: String,
    configured: String,
}

impl Places {
    fn find(cfg: &ParsedConfig, space: &SpaceName, told: Option<&str>) -> Result<Self> {
        let (place, mut configured) = both_places(space, &Setting::of(cfg, space)?)?;
        let store_dir = told.map_or_else(|| place.clone(), str::to_owned);
        if configured == place {
            configured.clone_from(&store_dir);
        }
        Ok(Self {
            store_dir,
            configured,
        })
    }

    fn agree(&self) -> bool {
        self.store_dir == self.configured
    }

    /// The attributes of a line.
    fn shown(&self) -> String {
        let shown = format!(" store_dir={}", self.store_dir);
        if self.agree() {
            return shown;
        }
        format!("{shown} configured_store_dir={}", self.configured)
    }

    fn hint_move(&self, space: &SpaceName) {
        if !self.agree() {
            output::hint(format_args!(
                "the local store of space '{space}' is not where the configuration says; \
                 `{Kleya} space store move {space}` moves it there once the Space is unmounted"
            ));
        }
    }
}

/// Dispatch `kleya space status NAME [--json]`.
pub(super) async fn run_status(
    cfg: &ParsedConfig,
    space: &SpaceName,
    json: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    match ask_local_space(space, &request, cancel).await {
        Ok(SpaceIpcResponse::Error { code, reason }) => {
            Err(map_space_ipc_error(code, space.as_str(), None, reason))
        }
        Ok(status) => {
            let told = match &status {
                SpaceIpcResponse::Status { store_dir, .. } => store_dir.as_deref(),
                _ => None,
            };
            let places = Places::find(cfg, space, told)?;
            let unrestored = Unrestored::of(&status).filter(|_| !json);
            let checkouts = Checkouts::here(space, cancel).await;
            print_status(
                space,
                status,
                &places,
                checkouts.as_ref().filter(|_| json),
                json,
            )?;
            if let Some(checkouts) = checkouts.filter(|_| !json) {
                checkouts.warn_of_own_repositories();
            }
            if let Some(unrestored) = unrestored {
                unrestored.hint(space, None);
            }
            places.hint_move(space);
            Ok(0)
        }
        Err(err) if is_invalid_reply(&err) || matches!(err, Error::UserAborted) => Err(err),
        Err(err) => {
            let kept = KeptHere {
                store: retained_store(space)?,
                copy: left_copy(space)?,
            };
            let space_id = kept.space_id().ok_or(err)?;
            let places = Places::find(cfg, space, None)?;
            print_kept(space, space_id, &kept, &places, json)?;
            places.hint_move(space);
            Ok(0)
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

/// What a Space has on this host while no daemon runs.
struct KeptHere {
    store: Option<LocalStoreRecord>,
    copy: Option<LocalCopyRecord>,
}

impl KeptHere {
    fn space_id(&self) -> Option<SpaceId> {
        let of_store = self.store.as_ref().map(|store| store.space_id);
        of_store.or_else(|| self.copy.as_ref().map(|copy| copy.space_id))
    }
}

fn print_kept(
    space: &SpaceName,
    space_id: SpaceId,
    kept: &KeptHere,
    places: &Places,
    json: bool,
) -> Result<()> {
    let flushed = kept.store.as_ref().map(|store| store.flushed);
    let copy = kept.copy.as_ref().map(LocalCopyStatus::of_left);
    if json {
        print_json_data(&serde_json::json!({
            "space_name": space,
            "space_id": space_id,
            "daemon_running": false,
            "mounted": false,
            "mountpoint": null,
            "leased_workspaces": [],
            "online_peers": 0,
            "store_retained": flushed.is_some(),
            "store_flushed": flushed,
            "store_dir": places.store_dir,
            "configured_store_dir": places.configured,
            "durability": null,
            "hydration": null,
            "grant": null,
            "stuck_mount": null,
            "lost_writes": null,
            "refused_writes": [],
            "refused_writes_left_out": 0,
            "copy": copy,
            "quarantines": null,
            "manifest_missing": null,
            "checkouts": null,
        }))?;
        return Ok(());
    }
    let store = store_field(flushed.is_some(), flushed);
    output::line(format_args!(
        "space={space} id={space_id} mounted=false mountpoint=- peers=0 leased=0{store}{}",
        places.shown()
    ))?;
    for line in copy.iter().flat_map(local_copy::lines) {
        output::line(line)?;
    }
    Ok(())
}

/// What the operator can use of a grant, without its keys and signature.
fn grant_json(grant: &SpaceGrant) -> serde_json::Value {
    serde_json::json!({
        "role": grant.role,
        "workspaces": grant.workspaces,
        "shared_write": grant.allows_shared_write(),
        "site": grant.site,
        "issued_at": grant.issued_at,
        "expires_at": grant.expires_at,
    })
}

fn grant_line(grant: &SpaceGrant) -> String {
    format!(
        "grant={} role={} expires={}",
        describe_access(&grant.workspaces, grant.role),
        grant.role.as_str(),
        utc(grant.expires_at)
    )
}

fn print_status(
    space: &SpaceName,
    status: SpaceIpcResponse,
    places: &Places,
    checkouts: Option<&Checkouts>,
    json: bool,
) -> Result<()> {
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
        grant,
        stuck_mount,
        lost_writes,
        refused_writes,
        refused_writes_left_out,
        copy,
        store_dir: _,
        quarantines,
        host_files: outside,
        manifest_missing,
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
            "store_dir": places.store_dir,
            "configured_store_dir": places.configured,
            "durability": durability,
            "hydration": hydration,
            "grant": grant.as_deref().map(grant_json),
            "stuck_mount": stuck_mount,
            "lost_writes": lost_writes,
            "refused_writes": refused_writes,
            "refused_writes_left_out": refused_writes_left_out,
            "copy": copy,
            "quarantines": quarantines,
            "host_files": outside,
            "manifest_missing": manifest_missing,
            "checkouts": checkouts,
        }))?;
        return Ok(());
    }
    let store = store_field(store_retained, flushed);
    output::line(format_args!(
        "space={space_name} id={space_id} mounted={mounted} mountpoint={} peers={online_peers} \
         leased={}{store}{}",
        mountpoint.as_deref().unwrap_or("-"),
        leased_workspaces.len(),
        places.shown()
    ))?;
    if manifest_missing {
        output::line(without_manifest(space, grant.as_deref()))?;
    }
    if let Some(grant) = grant {
        output::line(grant_line(&grant))?;
    }
    let silent = durability.as_ref().and_then(Silence::of);
    for line in copy.iter().flat_map(|copy| local_copy::lines(copy)) {
        output::line(line)?;
    }
    if let Some(durability) = durability {
        print_durability(&durability)?;
    }
    if let Some(hydration) = hydration {
        print_hydration(&hydration)?;
    }
    for status in &outside {
        output::line(host_files::line(status))?;
    }
    let refused = RefusedWrites {
        writes: refused_writes,
        left_out: refused_writes_left_out,
    };
    hint_each([
        stuck_mount,
        lost_writes,
        refused::note(space.as_str(), &refused),
    ]);
    if let Some(silent) = silent {
        silent.hint();
    }
    Ok(())
}

/// What the first line says about a local store that is still there.
fn store_field(is_retained: bool, flushed: Option<bool>) -> String {
    match flushed {
        _ if !is_retained => String::new(),
        Some(flushed) => format!(
            " store=retained unflushed_edits={}",
            unflushed_edits(flushed)
        ),
        None => " store=retained".to_owned(),
    }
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

/// Whether this host has `<name>.access`, with which `init` refuses to finish a Space.
fn has_access_record(space: &SpaceName) -> bool {
    let record = spaces_config_dir().map(|dir| access_copy_path(&dir, space));
    record.is_ok_and(|path| path.symlink_metadata().is_ok())
}

/// What to tell the user of a Space that was attached without a manifest.
fn without_manifest(space: &SpaceName, grant: Option<&SpaceGrant>) -> String {
    let missing =
        format!("the Space '{space}' has no manifest, so its settings are the default ones");
    // `init` can only seal one with the first keys. A grant from before a change still names them.
    let has_later_grant = grant.is_some_and(|grant| grant.key_id != KeyId::FIRST);
    if has_later_grant || has_access_record(space) {
        return missing;
    }
    // A Node has no configuration of the Space.
    let config = load_space_config(space.as_str()).ok();
    let bucket = config.map_or_else(|| "<BUCKET>".into(), |config| config.bucket);
    format!(
        "{missing}. To store one, run on the host with its root key: kleya space init {space} \
         --bucket {bucket}"
    )
}

/// What a daemon says once it has mounted the Space.
#[derive(Default)]
pub(super) struct Mounted {
    /// The place of its local store.
    pub(super) store_dir: Option<String>,
    pub(super) unrestored: Option<Unrestored>,
}

/// Say what the daemon has noted about the Space and its earlier mounts, to somebody who has
/// mounted it.
///
/// That the daemon does not answer is no reason to fail, because the Space is mounted.
pub(super) async fn after_mount(space: &SpaceName, cancel: &CancellationToken) -> Mounted {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let answer = ask_local_space(space, &request, cancel).await;
    let unrestored = answer.as_ref().ok().and_then(Unrestored::of);
    let Ok(SpaceIpcResponse::Status {
        stuck_mount,
        lost_writes,
        store_dir,
        manifest_missing,
        grant,
        ..
    }) = answer
    else {
        return Mounted::default();
    };
    if manifest_missing {
        output::hint(without_manifest(space, grant.as_deref()));
    }
    hint_each([stuck_mount, lost_writes]);
    Mounted {
        store_dir,
        unrestored,
    }
}

/// Say which edits of this host are in quarantine, to somebody who has attached a workspace.
pub(super) async fn after_attach(space: &SpaceName, cancel: &CancellationToken) {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let answer = ask_local_space(space, &request, cancel).await;
    let unrestored = answer.ok().as_ref().and_then(Unrestored::of);
    if let Some(unrestored) = unrestored {
        unrestored.hint(space, None);
    }
}

/// Status after a command that has done its work. That the daemon does not answer any more is no
/// reason to fail.
pub(super) async fn after_command(
    space: &SpaceName,
    cancel: &CancellationToken,
) -> Option<SpaceIpcResponse> {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    ask_local_space(space, &request, cancel).await.ok()
}

/// Say which parts of the repository do not travel with a released workspace. That the daemon does
/// not answer any more is no reason to fail, because the release is done.
pub(super) fn warn_of_local_commits(
    space: &SpaceName,
    workspace: &WorkspaceName,
    status: &SpaceIpcResponse,
) {
    let SpaceIpcResponse::Status {
        durability: Some(durability),
        ..
    } = status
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
    use space_core::{
        crypto::{sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys},
        fakes::first_access,
        model::{GrantRole, IrohEndpointId, KeyId, WorkspaceFlushState},
    };

    #[test]
    fn a_grant_line_has_what_it_allows_and_its_end() {
        let root = HybridSigningKeyPair::generate().unwrap();
        let access = first_access(&SpaceDomainKeys::derive_from_master(&[9; 32], KeyId::FIRST));
        let sign = |role, names: &[&str]| {
            let names = names.iter().map(|name| WorkspaceName::new(*name).unwrap());
            sign_space_grant(
                &root,
                &access,
                IrohEndpointId::from_bytes([7; 32]),
                root.public_key().clone(),
                role,
                names.collect(),
                1_759_990_000,
                1_760_000_000,
            )
            .unwrap()
        };
        let end = "expires=2025-10-09T08:53:20Z";
        for (role, names, line, shared_write) in [
            (GrantRole::Writer, &[][..], "shared-write role=writer", true),
            (GrantRole::Writer, &["a", "b"], "a,b role=writer", false),
            (GrantRole::Reader, &[], "all role=reader", false),
        ] {
            let grant = sign(role, names);
            assert_eq!(grant_line(&grant), format!("grant={line} {end}"));
            let shown = grant_json(&grant);
            assert_eq!(shown["shared_write"], shared_write);
            assert_eq!(shown["workspaces"], serde_json::json!(names));
            assert_eq!(shown["expires_at"], 1_760_000_000);
            assert!(shown["site"].is_null());
            assert_eq!(shown.as_object().unwrap().len(), 6, "no key or signature");
        }
    }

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
