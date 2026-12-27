//! How this host is: measured by `kleya` itself, with the code that a Node will use.

use super::{
    report::{HostStatus, ProblemKind},
    show::gibibytes,
};
use kleya_core::{limits::HEALTH_MEASURE_SECONDS, volume::VolumeSpace};
use node_core::health::{measure_system, measure_volumes, NodeHealth};
use std::{io, path::PathBuf, time::Duration};
use tokio::sync::oneshot;

const MEASURE: Duration = Duration::from_secs(HEALTH_MEASURE_SECONDS);

/// What was measured. The volumes are apart, because they can fail to answer.
pub(super) type Measured = (NodeHealth, io::Result<Vec<VolumeSpace>>);

/// Measure this host.
pub(super) async fn measure() -> Measured {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let volumes = within_limit(move || {
        let home = home.filter(|path| path.is_absolute());
        let home = home.ok_or_else(|| io::Error::other("HOME is not an absolute path"))?;
        measure_volumes(&[home, PathBuf::from("/tmp")])
    });
    (measure_system(), volumes.await)
}

/// Run `measure` on a thread of its own, because a volume that hangs never answers. The thread is
/// left behind then, and ends with the process.
async fn within_limit(
    measure: impl FnOnce() -> io::Result<Vec<VolumeSpace>> + Send + 'static,
) -> io::Result<Vec<VolumeSpace>> {
    let (sender, measured) = oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = sender.send(measure());
    })?;
    match tokio::time::timeout(MEASURE, measured).await {
        Ok(Ok(volumes)) => volumes,
        Ok(Err(_)) => Err(io::Error::other("the measurement has failed")),
        Err(_) => Err(io::Error::other(format!(
            "a volume did not answer within {HEALTH_MEASURE_SECONDS} s. 'df' shows which one, or \
             waits for it"
        ))),
    }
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
        let (free, total) = (gibibytes(volume.free_bytes), gibibytes(volume.total_bytes));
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
                gibibytes(free),
                gibibytes(memory.limit_bytes)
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
            text.starts_with("disk of /home/me: 3.9 GiB of 100.0 GiB free. "),
            "{text}"
        );
    }

    #[test]
    fn what_cannot_be_measured_is_unknown() {
        let mut host = HostStatus::of_this_host();
        let refused = Err(io::Error::other("no"));
        judge(&mut host, (NodeHealth::default(), refused), true);
        assert_eq!(host.unknown.len(), 3, "{:?}", host.unknown);
        assert_eq!(host.state(), HostState::Unknown);
    }

    #[tokio::test(start_paused = true)]
    async fn a_volume_that_hangs_does_not_hold_up_the_rest() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let begun = tokio::time::Instant::now();
        let measured = within_limit(move || {
            let _ = held.recv();
            Ok(Vec::new())
        });
        let error = measured.await.unwrap_err().to_string();
        assert_eq!(begun.elapsed(), MEASURE);
        assert!(error.contains("did not answer within 3 s"), "{error}");
        drop(release);
    }
}
