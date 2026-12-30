//! How this Node is, for `kleya status`. It is measured when somebody asks, and nothing is kept.

use crate::{
    now_unix,
    readiness::{self, NotReady},
    session::{clean_reason, SessionContext},
};
use kleya_core::{limits::HEALTH_MEASURE_SECONDS, volume::VolumeSpace};
use node_core::health::{measure_system, measure_volumes, NodeHealth, Readiness};
use std::{
    future::Future,
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::{oneshot, Semaphore},
    time::timeout,
};

/// Measures this Node, and counts the programs of its sessions.
#[derive(Debug)]
pub struct Health {
    /// Time for one answer. A value that is not there by then is absent.
    limit: Duration,
    /// The one place for a thread that measures volumes. A thread whose volume hangs keeps it, so
    /// that requests cannot pile up threads.
    volumes: Arc<Semaphore>,
    sessions: Arc<AtomicU64>,
}

impl Default for Health {
    fn default() -> Self {
        Self::with_limit(Duration::from_secs(HEALTH_MEASURE_SECONDS))
    }
}

/// A program of a session that runs. It is counted until this is dropped.
#[derive(Debug)]
pub struct RunningSession(Arc<AtomicU64>);

impl Drop for RunningSession {
    fn drop(&mut self) {
        let before = self.0.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(before > 0, "it was counted");
    }
}

impl Health {
    fn with_limit(limit: Duration) -> Self {
        assert!(!limit.is_zero());
        Self {
            limit,
            volumes: Arc::new(Semaphore::new(1)),
            sessions: Arc::default(),
        }
    }

    /// Count a program that starts now.
    #[must_use]
    pub fn begin_session(&self) -> RunningSession {
        self.sessions.fetch_add(1, Ordering::Relaxed);
        RunningSession(Arc::clone(&self.sessions))
    }

    /// Measure this Node.
    pub async fn measure(&self, ctx: &SessionContext) -> NodeHealth {
        // No path below the mount of a Space, which can wait for another host.
        let paths = [ctx.home_dir.clone(), PathBuf::from("/tmp")];
        let volumes = move || measure_volumes(&paths);
        let measured = self.measure_with(volumes, readiness::evaluate(&ctx.readiness));
        let measured = measured.await;
        let now = now_unix().ok();
        NodeHealth {
            library_credentials_expire_at: ctx.library_credentials.expire_at(now),
            measured_at: now,
            ..measured
        }
    }

    /// Measure with these parts at the same time, for at most the limit.
    async fn measure_with(
        &self,
        volumes: impl FnOnce() -> io::Result<Vec<VolumeSpace>> + Send + 'static,
        readiness: impl Future<Output = Result<(), NotReady>>,
    ) -> NodeHealth {
        let system = timeout(self.limit, tokio::task::spawn_blocking(measure_system));
        let (system, volumes, readiness) = tokio::join!(
            system,
            self.volumes(volumes),
            timeout(self.limit, readiness)
        );
        NodeHealth {
            volumes: volumes.unwrap_or_default(),
            readiness: readiness.ok().map(|found| describe(found.err())),
            sessions: Some(self.sessions.load(Ordering::Relaxed)),
            ..system.ok().and_then(Result::ok).unwrap_or_default()
        }
    }

    /// Run `measure` on a thread of its own, unless that of an earlier request still waits for a
    /// volume when the time is over.
    async fn volumes(
        &self,
        measure: impl FnOnce() -> io::Result<Vec<VolumeSpace>> + Send + 'static,
    ) -> Option<Vec<VolumeSpace>> {
        let measured = async {
            let place = Arc::clone(&self.volumes).acquire_owned().await;
            let place = place.map_err(io::Error::other)?;
            let (answer, answered) = oneshot::channel();
            let thread = std::thread::Builder::new().name("health-volumes".into());
            thread.spawn(move || {
                let measured = measure();
                drop(place);
                // Nobody listens any more if it took too long.
                let _ = answer.send(measured);
            })?;
            answered.await.map_err(io::Error::other)?
        };
        match timeout(self.limit, measured).await {
            Ok(Ok(volumes)) => Some(volumes),
            Ok(Err(error)) => {
                tracing::warn!(%error, "the volumes of this Node cannot be measured");
                None
            }
            Err(_) => {
                tracing::warn!("a volume of this Node does not answer");
                None
            }
        }
    }
}

fn describe(refusal: Option<NotReady>) -> Readiness {
    Readiness {
        ready: refusal.is_none(),
        reason: refusal.map(|found| clean_reason(&found.reason)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::limits::REMOTE_REASON_CHARS_MAX;
    use std::sync::{atomic::AtomicBool, mpsc};
    use tokio::time::{sleep, Instant};

    fn volume() -> VolumeSpace {
        VolumeSpace {
            path: "/tmp".into(),
            device: 1,
            total_bytes: 10,
            free_bytes: 5,
        }
    }

    fn ready() -> impl Future<Output = Result<(), NotReady>> {
        std::future::ready(Ok(()))
    }

    #[tokio::test(start_paused = true)]
    async fn a_readiness_command_that_takes_longer_than_three_seconds_is_left_out() {
        assert_eq!(HEALTH_MEASURE_SECONDS, 3);
        for (seconds, is_known) in [(2, true), (3, true), (4, false), (u64::MAX / 4, false)] {
            let begun = Instant::now();
            let probe = async {
                sleep(Duration::from_secs(seconds)).await;
                Ok(())
            };
            let health = Health::default();
            let measured = health.measure_with(|| Ok(Vec::new()), probe);
            let measured = measured.await;
            assert_eq!(measured.readiness.is_some(), is_known, "{seconds}");
            // A timer of the runtime is exact to a millisecond.
            assert!(begun.elapsed() < Duration::from_millis(3_010));
        }
    }

    #[tokio::test]
    async fn a_volume_that_hangs_holds_up_nothing_and_gets_no_second_thread() {
        let health = Health::with_limit(Duration::from_millis(500));
        let (release, held) = mpsc::channel::<()>();
        let hangs = move || {
            let _ = held.recv();
            Ok(vec![volume()])
        };
        let begun = Instant::now();
        let first = health.measure_with(hangs, ready()).await;
        assert!(begun.elapsed() < Duration::from_secs(5));
        assert_eq!(first.volumes, []);
        assert!(first.readiness.is_some_and(|it| it.ready));
        assert_eq!(first.sessions, Some(0));

        let was_started = Arc::new(AtomicBool::new(false));
        let started = Arc::clone(&was_started);
        let measure = move || {
            started.store(true, Ordering::SeqCst);
            Ok(vec![volume()])
        };
        let second = health.measure_with(measure, ready()).await;
        assert_eq!(second.volumes, []);
        drop(release);
        let third = health.measure_with(|| Ok(vec![volume()]), ready()).await;
        assert_eq!(third.volumes, [volume()]);
        assert!(!was_started.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn what_cannot_be_measured_is_absent_and_the_rest_is_there() {
        let health = Health::default();
        let refusal = NotReady {
            reason: "é\n".repeat(300),
            is_final: false,
        };
        let refused = async { Err(refusal) };
        let measured = health.measure_with(|| Err(io::ErrorKind::NotFound.into()), refused);
        let measured = measured.await;
        assert_eq!(measured.volumes, []);
        assert!(measured.processors.is_some());
        let readiness = measured.readiness.unwrap();
        let reason = readiness.reason.unwrap();
        assert!(!readiness.ready && !reason.contains('\n'));
        assert_eq!(reason.chars().count(), REMOTE_REASON_CHARS_MAX);
    }

    #[test]
    fn a_session_is_counted_until_it_ends() {
        let health = Health::default();
        let count = || health.sessions.load(Ordering::Relaxed);
        let one = health.begin_session();
        let two = health.begin_session();
        assert_eq!(count(), 2);
        drop(one);
        assert_eq!(count(), 1);
        drop(two);
        assert_eq!(count(), 0);
    }
}
