//! Flights over several sources: asking them as [`space_core::hydration`] decides.
//!
//! Everything that waits is here: for answers, for a free place at a source, for the time to
//! hedge and for the search in the packlet index. What to do next is decided there.

use crate::{
    limits::{ATTEMPT_TIMEOUT, ATTEMPT_TOTAL_TIMEOUT},
    packlets::{is_unusable, lock},
};
use async_trait::async_trait;
use space_core::{
    hydration::{Answer, FlightPlan, Located, Selector, Step},
    model::{
        Blake3Digest, ChunkSourceId, HydrationPolicy, HydrationSourceStatus, ReaderIdentity,
        SiteLabel,
    },
    progress::Progress,
    Result, SpaceError,
};
use space_nfs::FetchIntent;
use std::{
    collections::BTreeMap,
    future::{poll_fn, Future},
    io,
    ops::ControlFlow,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::Poll,
    time::Duration,
};
use tokio::{sync::watch, task::JoinSet, time::Instant};
use tracing::{debug, warn};

/// What a source says about a chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The chunk. The flight checks it against its digest.
    Chunk(Vec<u8>),
    /// The source does not have it.
    Missing,
    /// The packlet that held it is gone from the store. The index has forgotten it.
    PackletGone,
}

/// A place that chunks can be read from.
#[async_trait]
pub trait ChunkSource: Send + Sync {
    /// Ask once for `digest`, and report to `progress` whenever bytes arrive. The flight limits
    /// the time.
    ///
    /// Dropping the future at any time has to leave the source usable.
    async fn ask(&self, digest: &Blake3Digest, progress: &Progress) -> Result<Reply>;

    /// Label in the verified grant of a peer.
    fn site(&self) -> Option<SiteLabel> {
        None
    }

    /// Whether the source can be asked for `digest` now. Only S3 may have to find it first.
    fn knows(&self, _digest: &Blake3Digest) -> bool {
        true
    }

    /// Find out whether the source has `digest`, so that it can be asked.
    async fn locate(&self, _digest: &Blake3Digest) -> Result<bool> {
        Ok(true)
    }
}

/// The sources that one flight can ask.
pub type Sources = BTreeMap<ChunkSourceId, Arc<dyn ChunkSource>>;

/// What there is to say about `sources`, for [`Selector::set_connected`].
fn sites(sources: &Sources) -> Vec<(ChunkSourceId, Option<SiteLabel>)> {
    let sites = sources.iter().map(|(id, source)| (*id, source.site()));
    sites.collect()
}

type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The [`Selector`] of this host, and a signal for the flights that wait for a place.
struct Shared {
    selector: Mutex<Selector>,
    /// Changes whenever a place may have become free.
    places: watch::Sender<()>,
    origin: Instant,
}

impl Shared {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn selector(&self) -> MutexGuard<'_, Selector> {
        lock(&self.selector)
    }
}

/// Attempts beside a flight, at most one for each source. Dropping this ends them.
struct Probes {
    running: JoinSet<()>,
    is_allowed: bool,
}

/// What the flights of this host know about its sources, and the attempts that find out more.
pub struct Selection {
    shared: Arc<Shared>,
    /// Locked before the selector if both are.
    probes: Mutex<Probes>,
}

impl Selection {
    /// Start without any outcome.
    #[must_use]
    pub fn new(policy: HydrationPolicy, reader: ReaderIdentity) -> Self {
        Self {
            shared: Arc::new(Shared {
                selector: Mutex::new(Selector::new(policy, reader)),
                places: watch::channel(()).0,
                origin: Instant::now(),
            }),
            probes: Mutex::new(Probes {
                running: JoinSet::new(),
                is_allowed: true,
            }),
        }
    }

    fn now(&self) -> Duration {
        self.shared.now()
    }

    fn selector(&self) -> MutexGuard<'_, Selector> {
        self.shared.selector()
    }

    /// Apply other rules, or another label of this host. Outcomes and counters stay.
    pub fn configure(&self, policy: HydrationPolicy, reader: ReaderIdentity) {
        self.selector().configure(policy, reader);
        self.shared.places.send_replace(());
    }

    /// Whether the rules let this host read chunks from the bucket.
    #[must_use]
    pub fn may_use_store(&self) -> bool {
        self.selector().may_use_store()
    }

    /// Note that `digest` could not be read for good. Logs and counts it if the rules exclude a
    /// source that might have had it.
    pub fn read_failed(&self, digest: &Blake3Digest) {
        let excluded = self.selector().read_failed();
        if !excluded.is_empty() {
            let names: Vec<String> = excluded.iter().map(ToString::to_string).collect();
            warn!(
                chunk = %digest.to_hex(),
                excluded = names.join(", "),
                "a chunk was not found, and hydration rules exclude sources with 'never'"
            );
        }
    }

    /// Label of this host, each of `sources`, which are those connected now, and the reads that
    /// failed because of rules.
    #[must_use]
    pub fn status(
        &self,
        sources: &Sources,
    ) -> (Option<SiteLabel>, Vec<HydrationSourceStatus>, u64) {
        let now = self.now();
        let mut selector = self.selector();
        selector.set_connected(now, sites(sources));
        let blocked = selector.policy_blocked_reads();
        (selector.site().cloned(), selector.status(now), blocked)
    }

    /// Ask `sources` for `digest` until one delivers it.
    ///
    /// `Ok(None)` says that none has it. An error says that one that may have it failed, or is
    /// not asked because of the rules. Dropping the future ends every attempt.
    pub async fn fetch(
        &self,
        sources: &Sources,
        digest: &Blake3Digest,
        intent: &FetchIntent,
    ) -> Result<Option<Vec<u8>>> {
        let is_foreground = intent.is_foreground();
        let flight = Flight {
            selection: &self.shared,
            sources,
            digest,
            plan: self.plan(sources, digest, is_foreground),
            attempts: Vec::new(),
            search: None,
            failed: None,
            packlet_gone: false,
        };
        flight.run(intent, is_foreground).await
    }

    /// Plan a flight over `sources`. What is connected, and the plan, change in one step: a source
    /// that another flight or a status request does not know yet must not be left out of this one.
    ///
    /// Sometimes a source that is not the best one is also asked for the chunk of a prefetch
    /// flight. Only the time it takes is of use, so nobody waits for it.
    fn plan(&self, sources: &Sources, digest: &Blake3Digest, is_foreground: bool) -> FlightPlan {
        let store = sources.get(&ChunkSourceId::S3);
        let in_index = store.is_some_and(|store| store.knows(digest));
        let mut probes = lock(&self.probes);
        let mut selector = self.selector();
        let now = self.now();
        selector.set_connected(now, sites(sources));
        let may_probe = !is_foreground && probes.is_allowed;
        let tried = may_probe.then(|| selector.probe(now, in_index)).flatten();
        let plan = FlightPlan::new(&mut selector, is_foreground);
        drop(selector);
        while probes.running.try_join_next().is_some() {}
        if let Some((id, source)) = tried.and_then(|id| sources.get_key_value(&id)) {
            let probe = Probe {
                shared: Arc::clone(&self.shared),
                id: *id,
                began: now,
                answer: None,
            };
            let (source, digest) = (Arc::clone(source), *digest);
            probes
                .running
                .spawn(async move { probe.run(source.as_ref(), &digest).await });
        }
        plan
    }

    /// Say whether a source may be asked although no flight waits for it. If not, every such
    /// attempt ends, because its source must not be used any more.
    pub fn allow_probes(&self, is_allowed: bool) {
        let mut probes = lock(&self.probes);
        probes.is_allowed = is_allowed;
        if !is_allowed {
            probes.running.abort_all();
        }
    }
}

/// An attempt that tries out a source. Dropping it gives its place back.
struct Probe {
    shared: Arc<Shared>,
    id: ChunkSourceId,
    began: Duration,
    answer: Option<Answer>,
}

impl Probe {
    async fn run(mut self, source: &dyn ChunkSource, digest: &Blake3Digest) {
        self.answer = Some(match ask_in_time(source, digest).await {
            Some(Ok(Reply::Chunk(bytes))) if Blake3Digest::hash(&bytes) == *digest => Answer::Chunk,
            Some(Ok(Reply::Missing)) => Answer::Missing,
            Some(Ok(Reply::PackletGone)) => Answer::PackletGone,
            Some(Ok(Reply::Chunk(_)) | Err(_)) => Answer::Failed,
            None => Answer::TimedOut,
        });
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let now = self.shared.now();
        let latency = now.saturating_sub(self.began);
        let mut selector = self.shared.selector();
        selector.probed(now, &self.id, latency, self.answer);
        drop(selector);
        self.shared.places.send_replace(());
    }
}

/// What has happened while a flight waited.
enum Event {
    /// An attempt has ended.
    Answered(ChunkSourceId, Result<Reply>, bool),
    /// The search for the chunk in S3 has ended.
    Located(Result<bool>),
    /// Somebody waits for the chunk now.
    Raised,
    /// It is time to look again.
    Again,
}

struct Flight<'a> {
    selection: &'a Shared,
    sources: &'a Sources,
    digest: &'a Blake3Digest,
    plan: FlightPlan,
    attempts: Vec<(ChunkSourceId, Pending<'a, Option<Result<Reply>>>)>,
    search: Option<Pending<'a, Result<bool>>>,
    /// Why a source that may have the chunk has not delivered it.
    failed: Option<SpaceError>,
    /// Whether S3 has lost the packlet with the chunk, and no search has told more since.
    packlet_gone: bool,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let now = self.selection.now();
        self.plan.close(now, &mut self.selection.selector());
        self.selection.places.send_replace(());
    }
}

impl Flight<'_> {
    async fn run(
        mut self,
        intent: &FetchIntent,
        mut is_foreground: bool,
    ) -> Result<Option<Vec<u8>>> {
        let mut places = self.selection.places.subscribe();
        loop {
            places.borrow_and_update();
            let ControlFlow::Continue(until) = self.advance() else {
                return self.not_found();
            };
            let event = tokio::select! {
                biased;
                (source, reply, late) = answer(&mut self.attempts) => {
                    Event::Answered(source, reply, late)
                }
                located = search(&mut self.search) => Event::Located(located),
                () = intent.raised(), if !is_foreground => Event::Raised,
                // The sender is part of the selection.
                _ = places.changed() => Event::Again,
                () = sleep_until(until.map(|at| self.selection.origin + at)) => Event::Again,
            };
            match event {
                Event::Answered(source, reply, late) => {
                    if let Some(bytes) = self.answered(source, reply, late) {
                        return Ok(Some(bytes));
                    }
                }
                Event::Located(located) => self.located(located),
                Event::Raised => {
                    is_foreground = true;
                    let now = self.selection.now();
                    self.plan.raise(now, &mut self.selection.selector());
                    // It holds no place for prefetch any more.
                    self.selection.places.send_replace(());
                }
                Event::Again => {}
            }
        }
    }

    /// Start whatever can be started now. Goes on with the time at which to look
    /// again at the latest, or breaks off if every source was asked.
    fn advance(&mut self) -> ControlFlow<(), Option<Duration>> {
        loop {
            let store = self.sources.get(&ChunkSourceId::S3);
            let in_index = store.is_some_and(|store| store.knows(self.digest));
            let now = self.selection.now();
            let mut selector = self.selection.selector();
            let step = self.plan.next(now, &mut selector, in_index);
            let is_awaited = selector.is_awaited();
            drop(selector);
            if !self.plan.is_locating() {
                self.search = None;
            }
            match step {
                Step::Ask(id) => {
                    if is_awaited {
                        // Whoever waited behind this flight may have a place now.
                        self.selection.places.send_replace(());
                    }
                    self.ask(id);
                }
                Step::Locate => {
                    let search = store.map(|store| in_time(store.locate(self.digest)));
                    self.search = search.map(|search| Box::pin(search) as Pending<'_, _>);
                }
                Step::Wait(until) => return ControlFlow::Continue(until),
                Step::End => return ControlFlow::Break(()),
            }
        }
    }

    fn ask(&mut self, id: ChunkSourceId) {
        let source = self.sources.get(&id).cloned();
        let digest = self.digest;
        let attempt = async move {
            let Some(source) = source else {
                return Some(Err(failure("the source is not connected any more")));
            };
            ask_in_time(source.as_ref(), digest).await
        };
        self.attempts.push((id, Box::pin(attempt)));
        assert!(self.attempts.len() <= 2);
    }

    /// Note an answer. Returns the chunk if that was it.
    fn answered(
        &mut self,
        source: ChunkSourceId,
        reply: Result<Reply>,
        late: bool,
    ) -> Option<Vec<u8>> {
        let reply = reply.and_then(|reply| match reply {
            Reply::Chunk(bytes) if Blake3Digest::hash(&bytes) != *self.digest => {
                Err(failure("a source has sent something else than the chunk"))
            }
            reply => Ok(reply),
        });
        let (answer, chunk) = match reply {
            Ok(Reply::Chunk(bytes)) => (Answer::Chunk, Some(bytes)),
            Ok(Reply::Missing) => (Answer::Missing, None),
            Ok(Reply::PackletGone) => {
                self.packlet_gone = true;
                (Answer::PackletGone, None)
            }
            Err(err) => {
                debug!(chunk = %self.digest.to_hex(), %source, error = %err, "a source failed");
                self.note_failure(err);
                (
                    if late {
                        Answer::TimedOut
                    } else {
                        Answer::Failed
                    },
                    None,
                )
            }
        };
        let now = self.selection.now();
        let mut selector = self.selection.selector();
        self.plan.answered(now, &mut selector, source, answer);
        drop(selector);
        self.selection.places.send_replace(());
        chunk
    }

    /// Remember why a source has not delivered the chunk. An error that leaves open whether it can
    /// still be had comes before one that says that a source has it damaged, because callers give
    /// up content for the latter.
    fn note_failure(&mut self, err: SpaceError) {
        if self.failed.as_ref().is_none_or(is_unusable) {
            self.failed = Some(err);
        }
    }

    /// The result after every source was asked. One that failed may have the chunk, so it is
    /// missing only if none did.
    fn not_found(&mut self) -> Result<Option<Vec<u8>>> {
        let gone = || failure("the packlets that held the chunk are gone");
        let failed = self.failed.take();
        let failed = failed.or_else(|| self.packlet_gone.then(gone));
        let is_open = failed.as_ref().is_some_and(|err| !is_unusable(err));
        if !is_open && self.plan.is_restricted() {
            let reason = "no source has the chunk, and hydration rules exclude another one";
            return Err(failure(reason));
        }
        failed.map_or(Ok(None), Err)
    }

    fn located(&mut self, located: Result<bool>) {
        self.search = None;
        let result = match located {
            Ok(true) => Located::Found,
            Ok(false) => {
                self.packlet_gone = false;
                Located::NotFound
            }
            Err(err) => {
                debug!(chunk = %self.digest.to_hex(), error = %err, "S3 cannot be asked");
                self.note_failure(err);
                Located::NotFound
            }
        };
        self.plan.located(result);
    }
}

/// Wait for the first of `attempts` to end, for ever if there is none. Returns whether it took too
/// long.
async fn answer(
    attempts: &mut Vec<(ChunkSourceId, Pending<'_, Option<Result<Reply>>>)>,
) -> (ChunkSourceId, Result<Reply>, bool) {
    poll_fn(|cx| {
        for index in 0..attempts.len() {
            if let Poll::Ready(reply) = attempts[index].1.as_mut().poll(cx) {
                let (source, _) = attempts.swap_remove(index);
                let late = reply.is_none();
                let too_late = || Err(failure("reading a chunk took too long"));
                return Poll::Ready((source, reply.unwrap_or_else(too_late), late));
            }
        }
        Poll::Pending
    })
    .await
}

/// Wait for the end of `running`, for ever if there is none.
async fn search(running: &mut Option<Pending<'_, Result<bool>>>) -> Result<bool> {
    match running {
        Some(running) => running.await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Ask `source`. Returns `None` if it takes too long.
async fn ask_in_time(source: &dyn ChunkSource, digest: &Blake3Digest) -> Option<Result<Reply>> {
    let progress = Progress::default();
    let ask = source.ask(digest, &progress);
    let limited = progress.limit(ATTEMPT_TIMEOUT, ATTEMPT_TOTAL_TIMEOUT, ask);
    limited.await
}

async fn in_time(located: impl Future<Output = Result<bool>>) -> Result<bool> {
    let answer = tokio::time::timeout(ATTEMPT_TIMEOUT, located).await;
    answer.unwrap_or_else(|_| Err(failure("packlet discovery took too long")))
}

pub(crate) fn failure(reason: &str) -> SpaceError {
    SpaceError::Io(io::Error::other(reason.to_owned()))
}

#[cfg(test)]
mod tests;
