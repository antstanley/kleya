//! Requests to move the local store: they begin a move, follow it or end it.
//!
//! The move runs beside the requests, so each is answered within `STORE_MOVE_ANSWER_SECONDS`.
//! What it does is in `local_store/transfer.rs`.

use crate::{
    local_store::{stopped, Progress, Stop},
    service::{error_response, SpaceDaemon},
};
use space_core::{
    limits::{STORE_MOVE_ABANDONED_SECONDS, STORE_MOVE_ANSWER_SECONDS},
    model::{SpaceIpcResponse, StoreMoveState},
    Result, SpaceError,
};
use std::{
    convert::Infallible,
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, PoisonError, Weak,
    },
    time::Duration,
};
use tokio::{sync::watch, time::Instant};
use tracing::warn;

/// How long a request waits for the end of the move. The rest is for the way of the answer.
const FOLLOW: Duration = Duration::from_millis(STORE_MOVE_ANSWER_SECONDS * 1_000 / 2);

const ABANDONED: Duration = Duration::from_secs(STORE_MOVE_ABANDONED_SECONDS);

fn busy() -> SpaceError {
    SpaceError::Io(io::Error::other(
        "the local store is being moved; repeat the command when that is done",
    ))
}

fn ending() -> SpaceError {
    SpaceError::Io(io::Error::other(
        "kleya-spaced ends, and with it the move of the local store. The old one counts; repeat \
         the command",
    ))
}

/// Requests for one move that wait for an answer.
#[derive(Debug, Clone, Copy)]
struct Followers {
    open: usize,
    /// When the last one was answered, or the move began.
    last: Instant,
}

impl Followers {
    /// When the move is given up, unless another request comes. `None` while one is open.
    fn give_up_at(self) -> Option<Instant> {
        (self.open == 0).then(|| self.last + ABANDONED)
    }
}

/// One move, from its first request to its last answer.
pub(crate) struct Move {
    /// The setting that the request had.
    pub(crate) dir: Option<PathBuf>,
    pub(crate) progress: Progress,
    followers: Mutex<Followers>,
    /// The answer to whoever asks next, once the move has ended.
    ended: watch::Sender<Option<SpaceIpcResponse>>,
}

/// Counts as an open request until it is dropped.
struct Following<'a>(&'a Move);

impl Drop for Following<'_> {
    fn drop(&mut self) {
        let mut followers = self.0.followers();
        assert!(followers.open > 0);
        followers.open -= 1;
        followers.last = Instant::now();
    }
}

impl Move {
    fn new(dir: Option<PathBuf>, progress: Progress) -> Self {
        let last = Instant::now();
        Self {
            dir,
            progress,
            followers: Mutex::new(Followers { open: 0, last }),
            ended: watch::Sender::new(None),
        }
    }

    fn followers(&self) -> MutexGuard<'_, Followers> {
        let followers = self.followers.lock();
        followers.unwrap_or_else(PoisonError::into_inner)
    }

    fn follow(&self) -> Following<'_> {
        self.followers().open += 1;
        Following(self)
    }

    fn has_ended(&self) -> bool {
        self.ended.borrow().is_some()
    }

    /// Return once nobody has asked for the move in a long time.
    async fn abandoned(&self) {
        loop {
            let give_up_at = self.followers().give_up_at();
            match give_up_at {
                Some(at) if at <= Instant::now() => return,
                Some(at) => tokio::time::sleep_until(at).await,
                None => tokio::time::sleep(FOLLOW).await,
            }
        }
    }

    /// Do `work` to its end, and note the answer for whoever asks then.
    ///
    /// If the move is stopped while it still waits for its turn, as for an unmount, the answer
    /// does not wait. `work` then comes to its end without doing anything.
    async fn carry_out(&self, work: impl std::future::Future<Output = Result<()>>) {
        let mut work = std::pin::pin!(work);
        let give_up = async {
            self.abandoned().await;
            warn!("nobody waits for the move of the local store any more");
            self.progress.stop(Stop::Cancelled);
            std::future::pending::<Infallible>().await
        };
        let worked = tokio::select! {
            biased;
            worked = &mut work => Some(worked),
            () = self.progress.stopped_before_work() => None,
            never = give_up => match never {},
        };
        let goes_on = worked.is_none();
        let answer = self.answer_to(worked.unwrap_or_else(|| Err(stopped())));
        self.ended.send_replace(Some(answer));
        if goes_on {
            let _ = work.await;
        }
    }

    /// The answer after the work has ended with `worked`.
    fn answer_to(&self, worked: Result<()>) -> SpaceIpcResponse {
        match worked {
            Ok(()) => {
                self.progress.show(StoreMoveState::Done);
                self.progress.answer()
            }
            Err(_) if self.progress.stopped_by() == Some(Stop::Cancelled) => {
                self.progress.show(StoreMoveState::Cancelled);
                self.progress.answer()
            }
            Err(_) if self.progress.stopped_by() == Some(Stop::Ending) => error_response(&ending()),
            Err(err) => error_response(&err),
        }
    }

    /// The answer to the end of the move, or `None` if that takes longer than a request may.
    async fn wait(&self) -> Option<SpaceIpcResponse> {
        let mut ended = self.ended.subscribe();
        let end = async { ended.wait_for(Option::is_some).await.ok()?.clone() };
        tokio::time::timeout(FOLLOW, end).await.ok()?
    }
}

/// The move that is under way, or has ended without having told anybody yet.
pub(crate) struct Moves {
    daemon: Weak<SpaceDaemon>,
    last: Mutex<Option<Arc<Move>>>,
    /// Set once the daemon ends. No move begins after that.
    is_ending: AtomicBool,
}

impl Moves {
    pub(crate) fn new(daemon: Weak<SpaceDaemon>) -> Self {
        Self {
            daemon,
            last: Mutex::default(),
            is_ending: AtomicBool::new(false),
        }
    }

    fn last(&self) -> MutexGuard<'_, Option<Arc<Move>>> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fail while a move is under way.
    pub(crate) fn check_idle(&self) -> Result<()> {
        let is_moving = self.last().as_ref().is_some_and(|last| !last.has_ended());
        if is_moving {
            return Err(busy());
        }
        Ok(())
    }

    /// The move to `dir`, which begins if there is none. `None` if there is none to cancel.
    fn find_or_begin(&self, dir: Option<PathBuf>, cancel: bool) -> Result<Option<Arc<Move>>> {
        let mut last = self.last();
        if let Some(known) = last.as_ref() {
            let is_same = known.dir == dir;
            if !known.has_ended() {
                return if is_same {
                    Ok(Some(Arc::clone(known)))
                } else {
                    Err(busy())
                };
            }
            // An old end would be taken for that of the new request.
            let is_old = known.followers().last.elapsed() >= ABANDONED;
            if is_same && !is_old {
                return Ok(Some(Arc::clone(known)));
            }
            *last = None;
        }
        if cancel {
            return Ok(None);
        }
        // Read while `last` is locked, so that `end` finds whatever begins before.
        if self.is_ending.load(Ordering::SeqCst) {
            return Err(ending());
        }
        let daemon = self.daemon.upgrade().ok_or_else(busy)?;
        let begun = Move::new(dir, Progress::new(daemon.shown_place()));
        let begun = Arc::new(begun);
        *last = Some(Arc::clone(&begun));
        let carried = Arc::clone(&begun);
        tokio::spawn(async move {
            let work = daemon.carry_out_move(Arc::clone(&carried));
            carried.carry_out(work).await;
        });
        Ok(Some(begun))
    }

    /// Answer one request.
    pub(crate) async fn handle(
        &self,
        dir: Option<String>,
        cancel: bool,
    ) -> Result<SpaceIpcResponse> {
        let Some(found) = self.find_or_begin(dir.map(PathBuf::from), cancel)? else {
            let daemon = self.daemon.upgrade().ok_or_else(busy)?;
            let progress = Progress::new(daemon.shown_place());
            progress.show(StoreMoveState::Cancelled);
            return Ok(progress.answer());
        };
        let _following = found.follow();
        if cancel {
            found.progress.stop(Stop::Cancelled);
        }
        let Some(end) = found.wait().await else {
            return Ok(found.progress.answer());
        };
        self.last().take_if(|last| Arc::ptr_eq(last, &found));
        Ok(end)
    }

    /// End a move because the daemon ends. Returns whether no thread works for one any more. If one
    /// does, it must not outlive the lock of the Space. A move that only waits for its turn, such
    /// as for the end of an attach, does nothing when that comes.
    pub(crate) async fn end(&self) -> bool {
        let last = {
            let last = self.last();
            self.is_ending.store(true, Ordering::SeqCst);
            last.clone()
        };
        let Some(last) = last.filter(|last| !last.has_ended()) else {
            return true;
        };
        last.progress.stop(Stop::Ending);
        last.wait().await.is_some() || !last.progress.is_working()
    }
}

#[cfg(test)]
mod tests;
