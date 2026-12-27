//! `kleya status`: how this host and all paired Nodes are, and what needs attention.
//!
//! The command changes nothing. Everything that another host says is a claim: it is checked for its
//! form, cut to a length, and never becomes a part of a command that is printed.

mod advice;
mod health;
mod hosts;
mod node;
mod report;
mod show;
mod spaces;
mod this_host;

use crate::{
    bus::{resolve_runtime_paths, RuntimePaths},
    interrupt::wait_or_cancel,
    output,
    plugin::resolve_node_provider_binary,
    space::{configured_spaces_here, now_unix},
};
use hosts::{Machine, Targets};
use kleya_core::{
    limits::{
        LIST_MISSING_NODES_MAX, NODES_ASKED_AT_ONCE, NODES_ASKED_SECONDS, NODE_WAIT_HINT_SECONDS,
    },
    Error, ParsedConfig, Result,
};
use node::Asker;
use report::{HostState, HostStatus};
pub(crate) use show::duration;
use space_core::model::SpaceName;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;

/// Time that a Node, and every part of this host, has for its answers.
const ASKED: Duration = Duration::from_secs(NODES_ASKED_SECONDS);
const WAIT_HINT: Duration = Duration::from_secs(NODE_WAIT_HINT_SECONDS);

/// Dispatch `kleya status [HANDLE...] [--json]`.
pub(crate) async fn run(
    handles: &[String],
    json: bool,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let now = now_unix()?;
    let work = async {
        let targets = hosts::choose(handles)?;
        ask(targets, cfg, now).await
    };
    let hosts = Box::pin(wait_or_cancel("kleya status", cancel, work)).await?;
    let status = exit_status(&hosts);
    // On a thread of its own, because a reader that does not read on would hold up an interrupt.
    let printed = async {
        let printing = tokio::task::spawn_blocking(move || show::print(&hosts, json, now));
        printing.await.map_err(|e| Error::Io(io::Error::other(e)))?
    };
    wait_or_cancel("kleya status", cancel, printed).await?;
    Ok(status)
}

/// `1` for a problem, also beside something unknown, which must not hide it.
fn exit_status(hosts: &[HostStatus]) -> i32 {
    let any = |state| hosts.iter().any(|host| host.state() == state);
    match (any(HostState::Problem), any(HostState::Unknown)) {
        (true, _) => 1,
        (false, true) => 74,
        (false, false) => 0,
    }
}

/// Ask this host and the Nodes at the same time. The hosts are in the order in which they are
/// shown: this one, and then by name.
async fn ask(targets: Targets, cfg: &ParsedConfig, now: u64) -> Result<Vec<HostStatus>> {
    let paths = resolve_runtime_paths()?;
    let configured = configured_spaces_here()?;
    let kleyad = this_host::look_at_kleyad(cfg, &paths, !targets.machines.is_empty()).await;
    let refusal = kleyad.refusal();
    let this_host = async {
        if !targets.this_host {
            return None;
        }
        Some(this_host::look(&paths, &kleyad, &configured, now).await)
    };
    let nodes = async {
        if let Some(why) = refusal {
            let machines = targets.machines.iter();
            return Ok(machines.map(|it| it.not_asked(&why)).collect());
        }
        let asker = asker(&targets.machines, cfg, &paths, &configured, now);
        ask_nodes(asker, targets.machines.clone(), hint_waiting).await
    };
    let (this_host, nodes) = tokio::join!(this_host, nodes);
    let mut nodes: Vec<HostStatus> = nodes?;
    nodes.extend(
        targets
            .unreadable
            .iter()
            .map(|id| HostStatus::unreadable(id)),
    );
    nodes.sort_by(|a, b| a.host.cmp(&b.host));
    Ok(this_host.into_iter().chain(nodes).collect())
}

fn asker(
    machines: &[Machine],
    cfg: &ParsedConfig,
    paths: &RuntimePaths,
    configured: &[SpaceName],
    now: u64,
) -> Asker {
    let providers = machines.iter().flat_map(Machine::providers);
    let listing = providers.filter(|name| resolve_node_provider_binary(cfg, name).is_ok());
    Asker {
        paths: paths.clone(),
        configured: configured.to_vec(),
        listing: listing.cloned().collect(),
        now,
    }
}

/// Ask each Node on a connection of its own, at most [`NODES_ASKED_AT_ONCE`] at a time. `hint`
/// gets the names of those that are still awaited after [`WAIT_HINT`], once.
async fn ask_nodes(
    asker: Asker,
    machines: Vec<Machine>,
    hint: impl FnOnce(&[String]),
) -> Result<Vec<HostStatus>> {
    let (asker, places) = (
        Arc::new(asker),
        Arc::new(Semaphore::new(NODES_ASKED_AT_ONCE)),
    );
    let count = machines.len();
    let mut awaited: BTreeMap<usize, String> = BTreeMap::new();
    // They end when this is dropped, and with them their requests.
    let mut requests = JoinSet::new();
    for (index, machine) in machines.into_iter().enumerate() {
        awaited.insert(index, machine.name().to_owned());
        let (asker, places) = (Arc::clone(&asker), Arc::clone(&places));
        requests.spawn(async move {
            let _place = places.acquire_owned().await;
            (index, node::ask(&asker, &machine).await)
        });
    }
    let mut hosts = Vec::with_capacity(count);
    let mut hint = Some(hint);
    let mut slow = std::pin::pin!(tokio::time::sleep(WAIT_HINT));
    loop {
        let ended = tokio::select! {
            biased;
            ended = requests.join_next() => ended,
            () = &mut slow, if hint.is_some() => {
                let names: Vec<String> = awaited.values().cloned().collect();
                if let Some(hint) = hint.take() {
                    hint(&names);
                }
                continue;
            }
        };
        let Some(ended) = ended else { break };
        let (index, host) = ended.map_err(|e| Error::Io(io::Error::other(e)))?;
        awaited.remove(&index);
        hosts.push(host);
    }
    assert_eq!(hosts.len(), count, "a Node is missing");
    assert!(awaited.is_empty());
    Ok(hosts)
}

fn hint_waiting(names: &[String]) {
    output::hint(format_args!(
        "waiting for {} to answer",
        list_names(names, LIST_MISSING_NODES_MAX)
    ));
}

/// The first `most` of `names`, and the number of the others.
fn list_names(names: &[String], most: usize) -> String {
    assert!(most > 0);
    let shown = &names[..names.len().min(most)];
    match names.len() - shown.len() {
        0 => shown.join(", "),
        others => format!("{} and {others} more", shown.join(", ")),
    }
}

/// Take at most `most` of `names`, and count the others.
fn limited(
    names: BTreeSet<SpaceName>,
    first: &BTreeSet<SpaceName>,
    most: usize,
) -> (Vec<SpaceName>, usize) {
    let (mut chosen, others): (Vec<_>, Vec<_>) =
        names.into_iter().partition(|name| first.contains(name));
    chosen.extend(others);
    let left_out = chosen.len().saturating_sub(most);
    chosen.truncate(most);
    assert!(chosen.len() <= most);
    (chosen, left_out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use report::ProblemKind;

    #[test]
    fn a_problem_decides_the_exit_code_before_what_is_unknown() {
        let host = |has_problem: bool, is_unknown: bool| {
            let mut host = HostStatus::of_this_host();
            if has_problem {
                host.problem(ProblemKind::Disk, "full".into());
            }
            if is_unknown {
                host.unknown("silent".into());
            }
            host
        };
        for (hosts, code) in [
            (vec![], 0),
            (vec![host(false, false)], 0),
            (vec![host(false, false), host(false, true)], 74),
            (vec![host(true, false)], 1),
            (vec![host(false, true), host(true, false)], 1),
            (vec![host(true, true)], 1),
        ] {
            assert_eq!(exit_status(&hosts), code, "{hosts:?}");
        }
    }

    #[test]
    fn a_long_list_is_cut_and_counted() {
        let names = |count: usize| (0..count).map(|i| format!("n{i}")).collect::<Vec<_>>();
        for (count, text) in [
            (1, "n0"),
            (2, "n0, n1"),
            (3, "n0, n1 and 1 more"),
            (9, "n0, n1 and 7 more"),
        ] {
            assert_eq!(list_names(&names(count), 2), text);
        }
    }

    #[test]
    fn sixteen_spaces_are_asked_and_those_that_run_come_first() {
        assert_eq!(kleya_core::limits::STATUS_SPACES_MAX, 16);
        let space = |i: usize| SpaceName::new(format!("s-{i:02}")).unwrap();
        for (count, asked, expected) in [(15, 15, 0), (16, 16, 0), (17, 16, 1)] {
            let names: BTreeSet<_> = (0..count).map(space).collect();
            let running = BTreeSet::from([space(count - 1)]);
            let (chosen, left_out) = limited(names, &running, 16);
            assert_eq!((chosen.len(), left_out), (asked, expected));
            assert_eq!(chosen[0], space(count - 1));
        }
    }
}
