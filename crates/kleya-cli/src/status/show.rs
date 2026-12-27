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
use space_core::model::WorkspaceDurability;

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
        // The programs of a Node are not counted yet.
        output::row(&[
            &"host", &host.host, &state, &disk, &memory, &load, &NOT_KNOWN,
        ])?;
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

/// The workspaces that the host holds, and which have edits that are not stored.
fn workspaces(space: &SpaceReport) -> String {
    let durability = space.durability.as_ref();
    let held = durability.map_or(&[][..], |durability| &durability.workspaces);
    if held.is_empty() {
        return NOT_KNOWN.to_owned();
    }
    let held: Vec<String> = held.iter().map(workspace).collect();
    list_names(&held, STATUS_WORKSPACES_SHOWN)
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
pub(super) fn duration(seconds: u64) -> String {
    match seconds {
        0..MINUTE => format!("{seconds}s"),
        MINUTE..HOUR => format!("{}m", seconds / MINUTE),
        HOUR..DAY => format!("{}h {}m", seconds / HOUR, seconds % HOUR / MINUTE),
        DAY.. => format!("{}d {}h", seconds / DAY, seconds % DAY / HOUR),
    }
}

/// `bytes` in GiB with one digit, rounded down.
pub(super) fn gibibytes(bytes: u64) -> String {
    const GIB: u128 = 1024 * 1024 * 1024;
    let tenths = u128::from(bytes) * 10 / GIB;
    format!("{}.{} GiB", tenths / 10, tenths % 10)
}
