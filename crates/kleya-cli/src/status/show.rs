//! `kleya status` as text and as JSON.

use super::{
    list_names,
    report::{HostState, HostStatus, SpaceReport},
};
use crate::{envelope::print_json_list, output};
use kleya_core::{
    limits::STATUS_WORKSPACES_SHOWN,
    volume::{percent_used, VolumeSpace},
    Result,
};
use node_core::health::NodeHealth;
use serde::Serialize;
use space_core::model::{SharedPublicationState, WorkspaceDurability};

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
/// What stands for a value that is not known or does not apply.
const NOT_KNOWN: &str = "-";

/// One item of the JSON document.
#[derive(Serialize)]
struct Item<'a> {
    #[serde(flatten)]
    host: &'a HostStatus,
    state: HostState,
}

/// Print everything. What needs attention comes first, in one line each.
pub(super) fn print(hosts: &[HostStatus], json: bool, now: u64) -> Result<()> {
    if json {
        let items = hosts.iter().map(|host| Item {
            host,
            state: host.state(),
        });
        return print_json_list(&items.collect::<Vec<_>>());
    }
    for host in hosts {
        for problem in &host.problems {
            output::row(&[&"problem", &host.host, &problem.text])?;
        }
    }
    for host in hosts {
        for unknown in &host.unknown {
            output::row(&[&"unknown", &host.host, unknown])?;
        }
    }
    for host in hosts {
        let state = host.state().as_str();
        let [disk, memory, load] = columns(host.health.as_ref());
        let work = work(host.health.as_ref().and_then(|health| health.sessions));
        output::row(&[&"host", &host.host, &state, &disk, &memory, &load, &work])?;
    }
    for host in hosts {
        for space in &host.spaces {
            let (access, workspaces) = (access(space, now), workspaces(space));
            output::row(&[&"space", &host.host, &space.space, &access, &workspaces])?;
        }
    }
    Ok(())
}

/// Disk, memory and load.
fn columns(health: Option<&NodeHealth>) -> [String; 3] {
    let Some(health) = health else {
        return [NOT_KNOWN; 3].map(str::to_owned);
    };
    let used = |volume: &VolumeSpace| {
        let used = volume.total_bytes.checked_sub(volume.free_bytes)?;
        percent_used(used, volume.total_bytes)
    };
    let percent = |label: &str, used: Option<u64>| {
        used.map_or_else(|| NOT_KNOWN.to_owned(), |used| format!("{label} {used}%"))
    };
    let memory = health.memory.as_ref();
    let memory =
        memory.and_then(|it| percent_used(it.used_bytes.min(it.limit_bytes), it.limit_bytes));
    let load = health.load.map(|load| match health.processors {
        Some(processors) => format!("load {load:.1}/{processors}"),
        None => format!("load {load:.1}"),
    });
    [
        percent("disk", health.volumes.iter().filter_map(used).max()),
        percent("memory", memory),
        load.unwrap_or_else(|| NOT_KNOWN.to_owned()),
    ]
}

/// The running work of a Node. This host does not count its own.
fn work(sessions: Option<u64>) -> String {
    match sessions {
        None => NOT_KNOWN.to_owned(),
        Some(0) => "idle".to_owned(),
        Some(1) => "1 session".to_owned(),
        Some(sessions) => format!("{sessions} sessions"),
    }
}

/// How long the host has access to the Space.
fn access(space: &SpaceReport, now: u64) -> String {
    match space.expires_at {
        Some(end) if end > now => format!("{} left", duration(end - now)),
        Some(_) => "ended".to_owned(),
        None if space.running == Some(false) => "stopped".to_owned(),
        None if space.store_retained == Some(true) => "ended".to_owned(),
        None => NOT_KNOWN.to_owned(),
    }
}

/// The workspaces that the host holds, and which have edits that are not stored. After them,
/// whether the host is outdated for the shared data.
fn workspaces(space: &SpaceReport) -> String {
    let Some(durability) = &space.durability else {
        return NOT_KNOWN.to_owned();
    };
    let held: Vec<String> = durability.workspaces.iter().map(workspace).collect();
    let mut parts = Vec::new();
    if !held.is_empty() {
        parts.push(list_names(&held, STATUS_WORKSPACES_SHOWN));
    }
    if durability.shared.state == SharedPublicationState::Outdated {
        parts.push(format!("shared data {}", durability.shared.state));
    }
    if parts.is_empty() {
        return NOT_KNOWN.to_owned();
    }
    parts.join(", ")
}

fn workspace(held: &WorkspaceDurability) -> String {
    let (name, state) = (&held.workspace, held.state);
    match held.unflushed_files {
        0 => format!("{name} {state}"),
        1 => format!("{name} {state} 1 file"),
        files => format!("{name} {state} {files} files"),
    }
}

/// `seconds` in the two largest units, rounded down.
pub(crate) fn duration(seconds: u64) -> String {
    match seconds {
        0..MINUTE => format!("{seconds}s"),
        MINUTE..HOUR => format!("{}m", seconds / MINUTE),
        HOUR..DAY => format!("{}h {}m", seconds / HOUR, seconds % HOUR / MINUTE),
        DAY.. => format!("{}d {}h", seconds / DAY, seconds % DAY / HOUR),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use space_core::model::{DurabilityStatus, SpaceName, WorkspaceFlushState, WorkspaceName};

    #[test]
    fn times_have_their_two_largest_units() {
        for (seconds, text) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m"),
            (3_599, "59m"),
            (3_600, "1h 0m"),
            (6_000, "1h 40m"),
            (86_399, "23h 59m"),
            (86_400, "1d 0h"),
            (100_000, "1d 3h"),
        ] {
            assert_eq!(duration(seconds), text);
        }
        assert!(duration(u64::MAX).ends_with('h'));
    }

    #[test]
    fn the_fullest_volume_is_shown_and_a_missing_value_is_a_dash() {
        let volume = |free_bytes| VolumeSpace {
            path: "/tmp".into(),
            device: 1,
            total_bytes: 1_000,
            free_bytes,
        };
        let health = NodeHealth {
            volumes: vec![volume(900), volume(41)],
            load: Some(2.1),
            ..NodeHealth::default()
        };
        assert_eq!(columns(Some(&health)), ["disk 96%", "-", "load 2.1"]);
        let health = NodeHealth {
            processors: Some(10),
            ..health
        };
        assert_eq!(columns(Some(&health))[2], "load 2.1/10");
        assert_eq!(columns(None), ["-", "-", "-"]);
        assert_eq!(columns(Some(&NodeHealth::default())), ["-", "-", "-"]);
    }

    #[test]
    fn running_programs_are_counted() {
        for (sessions, text) in [
            (None, "-"),
            (Some(0), "idle"),
            (Some(1), "1 session"),
            (Some(2), "2 sessions"),
        ] {
            assert_eq!(work(sessions), text);
        }
    }

    #[test]
    fn a_space_line_has_the_time_left_and_its_workspaces() {
        let mut space = SpaceReport::new(SpaceName::new("work").unwrap(), None);
        assert_eq!(
            (access(&space, 100), workspaces(&space)),
            ("-".into(), "-".into())
        );
        space.running = Some(true);
        space.store_retained = Some(true);
        assert_eq!(access(&space, 100), "ended");
        space.running = Some(false);
        assert_eq!(access(&space, 100), "stopped");
        for (end, text) in [(99, "ended"), (100, "ended"), (101, "1s left")] {
            space.expires_at = Some(end);
            assert_eq!(access(&space, 100), text);
        }
        let held = |name: &str, state, unflushed_files| WorkspaceDurability {
            workspace: WorkspaceName::new(name).unwrap(),
            state,
            unflushed_files,
            unflushed_bytes: 0,
            last_flush_at: None,
            last_error: None,
        };
        space.durability = Some(DurabilityStatus {
            workspaces: vec![
                held("api", WorkspaceFlushState::Pending, 3),
                held("one", WorkspaceFlushState::Flushing, 1),
                held("web", WorkspaceFlushState::Clean, 0),
            ],
            ..DurabilityStatus::default()
        });
        assert_eq!(
            workspaces(&space),
            "api pending 3 files, one flushing 1 file, web clean"
        );
        let durability = space.durability.as_mut().unwrap();
        durability.shared.state = SharedPublicationState::Outdated;
        assert_eq!(
            workspaces(&space),
            "api pending 3 files, one flushing 1 file, web clean, shared data outdated"
        );
        space.durability.as_mut().unwrap().workspaces.clear();
        assert_eq!(workspaces(&space), "shared data outdated");
        space.durability = Some(DurabilityStatus::default());
        assert_eq!(workspaces(&space), "-");
    }
}
