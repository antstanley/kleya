//! Requests that give, take or move names in `shared/`, from a program to the stored root.
//!
//! Like [`crate::claims`], this never needs the state of the daemon, which an attach can hold for
//! long. It is given what it needs as a [`JobSource`].

use super::{publish::JobSource, SpaceDaemon};
use crate::{
    limits::{CLAIM_REPEAT_LIMIT, CLAIM_RETRY_PAUSE, NAME_CALLS_MAX, NAME_CALLS_UNTOLD_MAX},
    packlets::lock,
    publication::{is_conflict, NameChange, NameStep, Progress, SliceJob},
};
use async_trait::async_trait;
use space_core::{limits::CLAIM_TIMEOUT_SECONDS, ports::Moment, Result, SpaceError};
use space_nfs::{is_out_of_space, proto::NfsStat3, NameCall, NameReply, NameStore, SpaceVfs};
use std::{
    hash::{BuildHasher, RandomState},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    sync::{watch, Mutex as AsyncMutex, Semaphore},
    time::{sleep, timeout, Instant},
};
use tracing::{debug, warn};

const TIMEOUT: Duration = Duration::from_secs(CLAIM_TIMEOUT_SECONDS);

/// A request that was asked for and whose answer no program may have.
struct Call {
    asked: NameCall,
    /// Dead once the client that waited for it has gone.
    caller: Mutex<Weak<()>>,
    /// The answer, and when it was found.
    answer: watch::Sender<Option<(NameReply, Moment)>>,
}

impl Call {
    fn has_caller(&self) -> bool {
        lock(&self.caller).strong_count() > 0
    }

    fn answered_at(&self) -> Option<Moment> {
        self.answer.borrow().as_ref().map(|(_, at)| *at)
    }

    /// Whether the change that it reports is still what this host has.
    fn is_current(&self, vfs: &SpaceVfs) -> bool {
        let answer = self.answer.borrow();
        let Some((reply, _)) = answer.as_ref() else {
            // It goes on.
            return true;
        };
        vfs.shows(&self.asked, reply)
    }
}

/// Requests about names in `shared/` of the attached Space.
pub(super) struct NameCalls {
    daemon: Weak<SpaceDaemon>,
    source: Mutex<Option<Arc<JobSource>>>,
    calls: Mutex<Vec<Arc<Call>>>,
    /// One for each request that goes on, whether or not anybody waits for it.
    running: Arc<Semaphore>,
    /// What requests have uploaded that did not succeed in time. It is taken before the turn to
    /// replace the root.
    uploads: AsyncMutex<Progress>,
}

/// What follows from a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Try again after this time at most.
    Repeat(Duration),
    /// Read the access record, and try again.
    ReadAccess,
    Refuse(NfsStat3),
}

fn next_after(error: &SpaceError, attempt: u32) -> Next {
    match error {
        SpaceError::GrantRevoked { .. }
        | SpaceError::GrantExpired { .. }
        | SpaceError::Unauthorized { .. } => Next::Refuse(NfsStat3::Acces),
        // As on a host whose grant is limited, until Kleya is updated here.
        SpaceError::Outdated(_) => Next::Refuse(NfsStat3::RoFs),
        SpaceError::AccessChanged | SpaceError::UnknownKeyId { .. } => Next::ReadAccess,
        // What another host has stored can be read at once. If several go on writing, each of
        // them waits for a random time.
        error if is_conflict(error) => {
            let doubled = CLAIM_RETRY_PAUSE.saturating_mul(attempt.saturating_sub(1));
            Next::Repeat(doubled.min(4 * CLAIM_RETRY_PAUSE))
        }
        SpaceError::Conflict { .. }
        | SpaceError::Storage { .. }
        | SpaceError::KeysNotDelivered { .. }
        | SpaceError::PublicationIncomplete { .. }
        | SpaceError::RecordTimeRejected { .. } => Next::Repeat(CLAIM_RETRY_PAUSE),
        error if is_out_of_space(error) => Next::Refuse(NfsStat3::NoSpc),
        _ => Next::Refuse(NfsStat3::Io),
    }
}

/// A random time up to `longest`, so that hosts do not go on at the same time.
fn part_of(longest: Duration, attempt: u32) -> Duration {
    let longest_ns = u64::try_from(longest.as_nanos()).unwrap_or(u64::MAX);
    let random = RandomState::new().hash_one(attempt);
    Duration::from_nanos(random.checked_rem(longest_ns).unwrap_or(0))
}

impl NameCalls {
    pub(super) fn new(daemon: Weak<SpaceDaemon>) -> Arc<Self> {
        Arc::new(Self {
            daemon,
            source: Mutex::default(),
            calls: Mutex::default(),
            running: Arc::new(Semaphore::new(NAME_CALLS_MAX as usize)),
            uploads: AsyncMutex::default(),
        })
    }

    /// Use `source` from now on. With `None`, no further attempt begins.
    pub(super) fn set_source(&self, source: Option<JobSource>) {
        *lock(&self.source) = source.map(Arc::new);
        if lock(&self.source).is_none() {
            lock(&self.calls).clear();
        }
    }

    fn source(&self) -> Option<Arc<JobSource>> {
        lock(&self.source).clone()
    }

    /// Wait until no request goes on. No client can ask for anything any more.
    pub(super) async fn settle(&self) {
        let idle = self.running.acquire_many(NAME_CALLS_MAX);
        if timeout(TIMEOUT, idle).await.is_err() {
            warn!("a change in shared/ that nobody waits for goes on");
        }
    }

    /// Join an equal request whose client has gone, or begin a new one. `None` if too many go on.
    fn join_or_begin(self: &Arc<Self>, call: &NameCall, caller: &Arc<()>) -> Option<Arc<Call>> {
        let daemon = self.daemon.upgrade()?;
        let source = self.source()?;
        let now = daemon.options.clock.moment();
        let mut calls = lock(&self.calls);
        calls.retain(|known| {
            let answered_at = known.answered_at();
            answered_at.is_none_or(|at| now.since(at) < CLAIM_REPEAT_LIMIT)
        });
        let left = calls
            .iter()
            .position(|known| known.asked == *call && !known.has_caller());
        if let Some(at) = left {
            let known = Arc::clone(&calls[at]);
            if known.is_current(&source.vfs) {
                *lock(&known.caller) = Arc::downgrade(caller);
                return Some(known);
            }
            calls.remove(at);
        }
        let permit = Arc::clone(&self.running).try_acquire_owned().ok()?;
        let new = Arc::new(Call {
            asked: call.clone(),
            caller: Mutex::new(Arc::downgrade(caller)),
            answer: watch::Sender::new(None),
        });
        let untold = calls.iter().filter(|known| known.answered_at().is_some());
        if untold.count() >= NAME_CALLS_UNTOLD_MAX {
            let oldest = calls.iter().position(|known| known.answered_at().is_some());
            oldest.map(|at| calls.remove(at));
        }
        calls.push(Arc::clone(&new));
        let (this, own) = (Arc::clone(self), Arc::clone(&new));
        tokio::spawn(async move {
            let _permit = permit;
            let reply = this.carry_out(&daemon, own.asked.clone()).await;
            let now = daemon.options.clock.moment();
            own.answer.send_replace(Some((reply, now)));
        });
        Some(new)
    }

    fn forget(&self, told: &Arc<Call>) {
        lock(&self.calls).retain(|known| !Arc::ptr_eq(known, told));
    }

    /// Try until the store has decided, or for `CLAIM_TIMEOUT_SECONDS`.
    async fn carry_out(&self, daemon: &SpaceDaemon, call: NameCall) -> NameReply {
        let deadline = Instant::now() + TIMEOUT;
        let (keys, stop) = daemon.flushes.keys().await;
        let refused = |stat| call.refused(stat);
        let given_up = |why: &str| {
            warn!(why, "a change in shared/ was not made");
            call.refused(NfsStat3::Io)
        };
        let Some(source) = self.source() else {
            return given_up("the Space stops");
        };
        let now_ns = source.vfs.store().next_monotonic_ns();
        let mut change = NameChange::new(call.clone(), now_ns, deadline);
        let mut attempt = 0_u32;
        loop {
            attempt += 1;
            let Some(source) = self.source() else {
                return given_up("the Space stops");
            };
            if !daemon.leases.is_online() {
                return given_up("the store cannot be reached");
            }
            let tried = async {
                let job = daemon.name_job(&source, &keys)?;
                self.try_once(daemon, &job, &mut change).await
            };
            let tried = tokio::select! {
                biased;
                () = stop.cancelled() => return given_up("the Space stops"),
                tried = Box::pin(tried) => tried,
            };
            let error = match tried {
                Ok(Some(reply)) => return *reply,
                Ok(None) => continue,
                Err(error) => error,
            };
            let pause = match next_after(&error, attempt) {
                Next::Refuse(stat) => {
                    if matches!(error, SpaceError::Outdated(_)) {
                        // The next pass has the workspaces take over what waits.
                        daemon.publications.ask();
                    }
                    warn!(%error, "a change in shared/ failed");
                    return refused(stat);
                }
                Next::ReadAccess => {
                    if let Err(error) = daemon.access.refresh(&source.access).await {
                        debug!(%error, "the access record was not read");
                    }
                    CLAIM_RETRY_PAUSE
                }
                Next::Repeat(longest) => part_of(longest, attempt),
            };
            debug!(attempt, %error, "a change in shared/ is tried again");
            if Instant::now() + pause >= deadline {
                warn!(attempt, %error, "a change in shared/ took too long");
                return refused(NfsStat3::Io);
            }
            sleep(pause).await;
        }
    }

    /// `None` if the next attempt can begin at once.
    async fn try_once(
        &self,
        daemon: &SpaceDaemon,
        job: &SliceJob,
        change: &mut NameChange,
    ) -> Result<Option<Box<NameReply>>> {
        let now = daemon.options.clock.now_unix();
        match job.change_names(change, &self.uploads, now).await? {
            NameStep::Done(reply) => Ok(Some(reply)),
            NameStep::Again => Ok(None),
            NameStep::NeedsRoots => daemon.create_roots().await.map(|()| None),
        }
    }
}

#[async_trait]
impl NameStore for NameCalls {
    async fn change(&self, call: NameCall) -> NameReply {
        let waiting = Arc::new(());
        let begun = self.daemon.upgrade().and_then(|daemon| {
            let this = Arc::clone(&daemon.names);
            this.join_or_begin(&call, &waiting)
        });
        let Some(own) = begun else {
            warn!("a change in shared/ was not begun: too many go on, or the Space stops");
            return call.refused(NfsStat3::Io);
        };
        let mut answer = own.answer.subscribe();
        let answered = timeout(TIMEOUT, answer.wait_for(Option::is_some)).await;
        let reply = match answered {
            Ok(Ok(answer)) => answer.as_ref().map(|(reply, _)| reply.clone()),
            _ => None,
        };
        // From now on somebody knows. A request that is still under way goes on by itself.
        self.forget(&own);
        drop(waiting);
        reply.unwrap_or_else(|| {
            warn!("a change in shared/ has no outcome in time");
            call.refused(NfsStat3::Io)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflict() -> SpaceError {
        SpaceError::PreconditionFailed { key: "root".into() }
    }

    #[test]
    fn only_what_may_end_by_itself_is_tried_again() {
        assert_eq!(next_after(&conflict(), 1), Next::Repeat(Duration::ZERO));
        assert_eq!(next_after(&conflict(), 2), Next::Repeat(CLAIM_RETRY_PAUSE));
        let longest = Next::Repeat(4 * CLAIM_RETRY_PAUSE);
        assert_eq!(next_after(&conflict(), 5), longest);
        assert_eq!(next_after(&conflict(), u32::MAX), longest);
        assert_eq!(next_after(&SpaceError::AccessChanged, 1), Next::ReadAccess);
        let reason = || "test".to_owned();
        let ended = SpaceError::Unauthorized { reason: reason() };
        assert_eq!(next_after(&ended, 1), Next::Refuse(NfsStat3::Acces));
        let damaged = SpaceError::Validation { reason: reason() };
        assert_eq!(next_after(&damaged, 1), Next::Refuse(NfsStat3::Io));
        let busy = SpaceError::Conflict { reason: reason() };
        assert_eq!(next_after(&busy, 9), Next::Repeat(CLAIM_RETRY_PAUSE));
    }

    #[test]
    fn a_pause_is_shorter_than_its_limit() {
        assert_eq!(part_of(Duration::ZERO, 1), Duration::ZERO);
        for attempt in 0..100 {
            assert!(part_of(CLAIM_RETRY_PAUSE, attempt) < CLAIM_RETRY_PAUSE);
        }
    }
}
