//! How a host is. This one is measured by `kleya` itself, and a Node by its `kleya-noded` with the
//! same code. What a Node says is a claim, so it is checked for values that no host can have.

use super::{
    report::{cut, HostStatus, ProblemKind},
    show::duration,
};
use crate::{caller::Kleya, space::size};
use kleya_core::{
    limits::{HEALTH_MEASURE_SECONDS, STATUS_END_SECONDS},
    remote::NodeKind,
    util::shell_word,
    volume::VolumeSpace,
};
use kleya_ipc::store_place::answer_within;
use node_core::health::{measure_system, measure_volumes, NodeHealth, Readiness};
use std::{io, path::PathBuf, time::Duration};

const MEASURE: Duration = Duration::from_secs(HEALTH_MEASURE_SECONDS);

/// What was measured. The volumes are apart, because they can fail to answer.
pub(super) type Measured = (NodeHealth, io::Result<Vec<VolumeSpace>>);

/// Measure this host.
pub(super) async fn measure() -> Measured {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let volumes = within(MEASURE, move || {
        let home = home.filter(|path| path.is_absolute());
        let home = home.ok_or_else(|| io::Error::other("HOME is not an absolute path"))?;
        measure_volumes(&[home, PathBuf::from("/tmp")])
    });
    (measure_system(), volumes.await)
}

/// Run `measure` for at most `limit`, because a volume that hangs never answers.
async fn within(
    limit: Duration,
    measure: impl FnOnce() -> io::Result<Vec<VolumeSpace>> + Send + 'static,
) -> io::Result<Vec<VolumeSpace>> {
    let measured = tokio::task::spawn_blocking(move || answer_within(limit, measure));
    let silent = || {
        io::Error::other(format!(
            "a volume did not answer within {} s. 'df' shows which one, or waits for it",
            limit.as_secs()
        ))
    };
    measured
        .await
        .map_err(io::Error::other)?
        .ok_or_else(silent)?
}

/// Add what was measured to the report, and what of it needs attention. What could not be measured
/// is unknown. On macOS memory does not count, because it compresses and swaps before it ends a
/// program.
pub(super) fn judge(host: &mut HostStatus, (mut health, volumes): Measured, memory_counts: bool) {
    match volumes {
        Ok(volumes) => health.volumes = volumes,
        Err(error) => host.unknown(format!("how full its volumes are: {error}")),
    }
    for volume in health.volumes.iter().filter(|it| it.is_nearly_full()) {
        let (free, total) = (size(volume.free_bytes), size(volume.total_bytes));
        let text = format!(
            "disk of {}: {free} of {total} free. Delete what is not needed, for example the \
             output of old builds",
            volume.path
        );
        host.problem(ProblemKind::Disk, text);
    }
    match &health.memory {
        Some(memory) if memory_counts && memory.is_nearly_full() => {
            let free = memory.limit_bytes.saturating_sub(memory.used_bytes);
            let text = format!(
                "memory: {} of {} free. End programs that are not needed, before the system ends \
                 one",
                size(free),
                size(memory.limit_bytes)
            );
            host.problem(ProblemKind::Memory, text);
        }
        Some(_) => {}
        None => host.unknown("how much of its memory is free".to_owned()),
    }
    if health.load.is_none() {
        host.unknown("how busy it is".to_owned());
    }
    host.health = Some(health);
}

/// The Node that has measured itself.
#[derive(Debug, Clone, Copy)]
pub(super) struct Measurer<'a> {
    /// The name that a command takes for it.
    pub(super) name: &'a str,
    pub(super) kind: NodeKind,
    /// Clock of this host, which counts if the Node does not tell its own.
    pub(super) now: u64,
}

/// Add what a Node says about itself, and what of it needs attention.
pub(super) fn judge_node(host: &mut HostStatus, node: Measurer<'_>, claimed: NodeHealth) {
    let mut health = claimed.without_impossible();
    for volume in &mut health.volumes {
        volume.path = claim(&volume.path);
    }
    let reason = health.readiness.as_mut().and_then(|it| it.reason.as_mut());
    if let Some(reason) = reason {
        *reason = claim(reason);
    }
    let volumes = Some(std::mem::take(&mut health.volumes)).filter(|found| !found.is_empty());
    let volumes = volumes.ok_or_else(|| io::Error::other("it gave no usable answer"));
    match &health.readiness {
        Some(readiness) if readiness.ready => {}
        Some(readiness) => host.problem(ProblemKind::NotReady, not_ready(node, readiness)),
        None => host.unknown(format!(
            "whether it is ready, because its check took longer than {HEALTH_MEASURE_SECONDS} s"
        )),
    }
    if health.sessions.is_none() {
        host.unknown("how many programs run there".to_owned());
    }
    if let Some(end) = health.library_credentials_expire_at {
        // The Node wipes them by its own clock, which can differ from that of this host.
        let now = health.measured_at.unwrap_or(node.now);
        judge_library_credentials(host, node.name, end.saturating_sub(now));
    }
    judge(host, (health, volumes), node.kind != NodeKind::Macos);
}

/// Judge credentials that end in `left` seconds, or have ended if that is 0.
fn judge_library_credentials(host: &mut HostStatus, node: &str, left: u64) {
    if left >= STATUS_END_SECONDS {
        return;
    }
    let state = if left == 0 {
        "have ended, and programs start without them".to_owned()
    } else {
        format!("end in {}", duration(left))
    };
    let name = shell_word(node);
    let text = format!(
        "the credentials for the MCP servers of its Library {state}. To send new ones, run \
         {Kleya} library creds sync with that Library and --node {name}. If nobody needs them, \
         run {Kleya} library creds revoke --node {name}"
    );
    host.problem(ProblemKind::CredentialsEnd, text);
}

/// A text of a Node on one line, and cut.
fn claim(text: &str) -> String {
    cut(&text.replace(char::is_control, " "))
}

fn not_ready(node: Measurer<'_>, readiness: &Readiness) -> String {
    let reason = readiness.reason.as_deref().unwrap_or("no reason given");
    let look = format!(
        "{Kleya} node exec {} --ignore-readiness --",
        shell_word(node.name)
    );
    let look = if node.kind == NodeKind::AwsEc2 {
        format!(
            "To see the log of its first boot, run {look} sudo tail -n 50 \
             /var/log/cloud-init-output.log"
        )
    } else {
        format!("To look at it all the same, put a program behind {look}")
    };
    format!("the Node is not ready and refuses programs. Its reason: {reason}. {look}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::status::report::HostState;
    use node_core::health::{MemoryScope, MemoryUse};

    const GIB: u64 = 1024 * 1024 * 1024;

    fn health(used_percent: u64) -> NodeHealth {
        NodeHealth {
            volumes: Vec::new(),
            memory: Some(MemoryUse {
                scope: MemoryScope::Machine,
                limit_bytes: 100,
                used_bytes: used_percent,
            }),
            processors: Some(4),
            load: Some(900.0),
            ..NodeHealth::default()
        }
    }

    fn volume(free_bytes: u64) -> VolumeSpace {
        VolumeSpace {
            path: "/home/me".into(),
            device: 1,
            total_bytes: 100 * GIB,
            free_bytes,
        }
    }

    #[test]
    fn full_volumes_and_memory_are_problems_and_load_is_none() {
        for (free, used, on_linux, kinds) in [
            (10 * GIB, 90, true, &[][..]),
            (4 * GIB - 1, 90, true, &[ProblemKind::Disk]),
            (10 * GIB, 91, true, &[ProblemKind::Memory]),
            (10 * GIB, 91, false, &[]),
        ] {
            let mut host = HostStatus::of_this_host();
            judge(&mut host, (health(used), Ok(vec![volume(free)])), on_linux);
            let found: Vec<_> = host.problems.iter().map(|it| it.kind).collect();
            assert_eq!(found, kinds);
            assert_eq!(host.unknown, Vec::<String>::new());
        }
        let mut host = HostStatus::of_this_host();
        judge(&mut host, (health(0), Ok(vec![volume(4 * GIB - 1)])), true);
        let text = &host.problems[0].text;
        assert!(
            text.starts_with("disk of /home/me: 3.9 GiB of 100 GiB free. "),
            "{text}"
        );
    }

    #[test]
    fn library_credentials_that_end_within_two_hours_are_a_problem() {
        assert_eq!(STATUS_END_SECONDS, 7_200);
        // The clocks of this host and of the Node, which can be hours apart.
        let (here, there) = (1_000_000, 1_020_000);
        let node = Measurer {
            name: "my dev",
            kind: NodeKind::BareMetal,
            now: here,
        };
        for (clock, end, state) in [
            (
                Some(there),
                0,
                Some("have ended, and programs start without them. "),
            ),
            (
                Some(there),
                there,
                Some("have ended, and programs start without them. "),
            ),
            (Some(there), there + 1, Some("end in 1s. ")),
            (Some(there), there + 7_199, Some("end in 1h 59m. ")),
            (Some(there), there + 7_200, None),
            (Some(there), there + 7_201, None),
            (Some(there), u64::MAX, None),
            (Some(0), here, None),
            (
                None,
                here,
                Some("have ended, and programs start without them. "),
            ),
            (None, here + 7_199, Some("end in 1h 59m. ")),
            (None, here + 7_200, None),
        ] {
            let mut host = HostStatus::of_this_host();
            let claimed = NodeHealth {
                library_credentials_expire_at: Some(end),
                measured_at: clock,
                readiness: Some(Readiness {
                    ready: true,
                    reason: None,
                }),
                ..health(50)
            };
            judge_node(&mut host, node, claimed);
            assert_eq!(host.problems.len(), usize::from(state.is_some()), "{end}");
            if let Some(state) = state {
                let problem = &host.problems[0];
                assert_eq!(problem.kind, ProblemKind::CredentialsEnd);
                assert!(problem.text.contains(state), "{}", problem.text);
                let command = "kleya library creds revoke --node 'my dev'";
                assert!(problem.text.ends_with(command), "{}", problem.text);
            }
        }
    }

    #[test]
    fn what_cannot_be_measured_is_unknown() {
        let mut host = HostStatus::of_this_host();
        let refused = Err(io::Error::other("no"));
        judge(&mut host, (NodeHealth::default(), refused), true);
        assert_eq!(host.unknown.len(), 3, "{:?}", host.unknown);
        assert_eq!(host.state(), HostState::Unknown);
    }

    #[tokio::test]
    async fn a_volume_that_hangs_does_not_hold_up_the_rest() {
        assert_eq!(MEASURE, Duration::from_secs(3));
        let (release, held) = std::sync::mpsc::channel::<()>();
        let measured = within(Duration::from_secs(1), move || {
            let _ = held.recv();
            Ok(Vec::new())
        });
        // It ends although nothing lets the volume answer.
        let error = measured.await.unwrap_err().to_string();
        assert!(error.contains("did not answer within 1 s"), "{error}");
        drop(release);
    }
}
