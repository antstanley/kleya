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
use space_nfs::{Changes, FetchIntent, Rider};
use std::{
    collections::BTreeMap,
    future::{poll_fn, Future},
    io,
    ops::ControlFlow,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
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

/// What remains of a request after its own chunk has arrived: receiving the others. The result
/// is an error if the source has failed, and not if a chunk is damaged or missing.
pub type Rest = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

/// One request to a source, as the source sees it.
pub struct Request {
    source: ChunkSourceId,
    progress: Arc<Progress>,
    /// Knows the other chunks that are wanted, if the request may bring any.
    intent: Option<FetchIntent>,
    rest: Mutex<Option<Rest>>,
    /// Chunks that the rest has brought.
    brought: Arc<AtomicU64>,
}

impl Request {
    /// A request to `source` that brings one chunk.
    #[must_use]
    pub fn single(source: ChunkSourceId) -> Self {
        Self::new(source, None)
    }

    fn new(source: ChunkSourceId, intent: Option<FetchIntent>) -> Self {
        Self {
            source,
            progress: Arc::default(),
            intent,
            rest: Mutex::default(),
            brought: Arc::default(),
        }
    }

    /// Where to report the arrival of bytes, also for the rest.
    #[must_use]
    pub const fn progress(&self) -> &Arc<Progress> {
        &self.progress
    }

    /// Other chunks that are wanted now and that nobody was asked for, those first that have
    /// waited longest. None if the request must not bring any.
    #[must_use]
    pub fn waiting(&self) -> Vec<Blake3Digest> {
        self.intent
            .as_ref()
            .map_or_else(Vec::new, FetchIntent::waiting)
    }

    /// Bring `digest` as well, if it is still waiting. Its flight waits for this request then.
    #[must_use]
    pub fn take(&self, digest: &Blake3Digest) -> Option<Passenger> {
        let rider = self.intent.as_ref()?.take(digest, self.source)?;
        let brought = Arc::clone(&self.brought);
        Some(Passenger { rider, brought })
    }

    /// Go on with `rest` after the answer. It may be dropped at any time.
    pub fn go_on(&self, rest: Rest) {
        *lock(&self.rest) = Some(rest);
    }
}

/// A chunk that a request brings beside its own. Dropping it leaves the chunk to its own flight.
pub struct Passenger {
    rider: Rider,
    brought: Arc<AtomicU64>,
}

impl Passenger {
    /// The chunk.
    #[must_use]
    pub const fn digest(&self) -> &Blake3Digest {
        self.rider.digest()
    }

    /// Whether the chunk is still wanted.
    #[must_use]
    pub fn is_wanted(&self) -> bool {
        self.rider.is_wanted()
    }

    /// Hand over the chunk.
    pub fn arrived(self, bytes: Vec<u8>) {
        self.brought.fetch_add(1, Ordering::Relaxed);
        self.rider.arrived(bytes);
    }
}

/// A place that chunks can be read from.
#[async_trait]
pub trait ChunkSource: Send + Sync {
    /// Ask once for `digest`, and report to [`Request::progress`] whenever bytes arrive. The
    /// flight limits the time. The same request may bring other chunks as well, but the answer
    /// must not wait for them.
    ///
    /// Dropping the future at any time has to leave the source usable.
    async fn ask(&self, digest: &Blake3Digest, request: &Request) -> Result<Reply>;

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

/// Requests that no flight waits for: attempts that try a source out, at most one for each, and
/// what remains of requests that bring several chunks. Dropping this ends them.
struct Beside {
    running: JoinSet<()>,
    is_allowed: bool,
}

/// What the flights of this host know about its sources, and the requests beside them.
pub struct Selection {
    shared: Arc<Shared>,
    /// Locked before the selector if both are.
    beside: Mutex<Beside>,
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
            beside: Mutex::new(Beside {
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
        let changes = intent.changes();
        let is_foreground = intent.is_foreground();
        let flight = Flight {
            beside: &self.beside,
            selection: &self.shared,
            sources,
            digest,
            intent,
            plan: self.plan(sources, digest, is_foreground),
            attempts: Vec::new(),
            search: None,
            failed: None,
            packlet_gone: false,
        };
        flight.run(changes, is_foreground).await
    }

    /// Plan a flight over `sources`. What is connected, and the plan, change in one step: a source
    /// that another flight or a status request does not know yet must not be left out of this one.
    ///
    /// Sometimes a source that is not the best one is also asked for the chunk of a prefetch
    /// flight. Only the time it takes is of use, so nobody waits for it.
    fn plan(&self, sources: &Sources, digest: &Blake3Digest, is_foreground: bool) -> FlightPlan {
        let store = sources.get(&ChunkSourceId::S3);
        let in_index = store.is_some_and(|store| store.knows(digest));
        let mut beside = lock(&self.beside);
        let mut selector = self.selector();
        let now = self.now();
        selector.set_connected(now, sites(sources));
        let may_probe = !is_foreground && beside.is_allowed;
        let tried = may_probe.then(|| selector.probe(now, in_index)).flatten();
        let plan = FlightPlan::new(&mut selector, is_foreground);
        drop(selector);
        while beside.running.try_join_next().is_some() {}
        if let Some((id, source)) = tried.and_then(|id| sources.get_key_value(&id)) {
            let probe = Probe {
                shared: Arc::clone(&self.shared),
                id: *id,
                began: now,
                answer: None,
            };
            let (source, digest) = (Arc::clone(source), *digest);
            beside
                .running
                .spawn(async move { probe.run(source.as_ref(), &digest).await });
        }
        plan
    }

    /// Say whether there may be requests that no flight waits for. If not, every one of them ends,
    /// because its source must not be used any more.
    pub fn allow_beside(&self, is_allowed: bool) {
        let mut beside = lock(&self.beside);
        beside.is_allowed = is_allowed;
        if !is_allowed {
            beside.running.abort_all();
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
        let request = Request::single(self.id);
        self.answer = Some(match ask_in_time(source, digest, &request).await {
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

/// The rest of a request, which has a place of its own. Dropping it gives that back.
struct Carrier {
    shared: Arc<Shared>,
    id: ChunkSourceId,
    began: Duration,
    brought: Arc<AtomicU64>,
    answer: Option<Answer>,
}

impl Carrier {
    async fn run(mut self, progress: Arc<Progress>, rest: Rest) {
        let limited = progress.limit(ATTEMPT_TIMEOUT, ATTEMPT_TOTAL_TIMEOUT, rest);
        self.answer = match limited.await {
            Some(Ok(())) => None,
            Some(Err(err)) => {
                debug!(source = %self.id, error = %err, "a source failed after its first chunk");
                Some(Answer::Failed)
            }
            None => Some(Answer::TimedOut),
        };
    }
}

impl Drop for Carrier {
    fn drop(&mut self) {
        let hits = self.brought.load(Ordering::Relaxed);
        let mut selector = self.shared.selector();
        let now = self.shared.now();
        selector.carried(now, &self.id, self.began, hits, self.answer);
        drop(selector);
        self.shared.places.send_replace(());
    }
}

/// What has happened while a flight waited.
enum Event {
    /// An attempt has ended.
    Answered(Ended),
    /// The search for the chunk in S3 has ended.
    Located(Result<bool>),
    /// Somebody may wait for the chunk now, a place may be free, or it is time to look again.
    Again,
}

/// An attempt that has ended, and its reply.
struct Ended {
    source: ChunkSourceId,
    reply: Result<Reply>,
    /// Whether it took too long.
    late: bool,
    request: Request,
}

type Asked<'a> = Pending<'a, (Option<Result<Reply>>, Request)>;

struct Flight<'a> {
    /// Locked before the selector if both are.
    beside: &'a Mutex<Beside>,
    selection: &'a Arc<Shared>,
    sources: &'a Sources,
    digest: &'a Blake3Digest,
    intent: &'a FetchIntent,
    plan: FlightPlan,
    attempts: Vec<(ChunkSourceId, Asked<'a>)>,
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
        mut changes: Changes,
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
                ended = answer(&mut self.attempts) => Event::Answered(ended),
                located = search(&mut self.search) => Event::Located(located),
                () = changes.next() => Event::Again,
                // The sender is part of the selection.
                _ = places.changed() => Event::Again,
                () = sleep_until(until.map(|at| self.selection.origin + at)) => Event::Again,
            };
            match event {
                Event::Answered(ended) => {
                    if let Some(bytes) = self.answered(ended) {
                        return Ok(Some(bytes));
                    }
                }
                Event::Located(located) => self.located(located),
                Event::Again => {}
            }
            if !is_foreground && self.intent.is_foreground() {
                is_foreground = true;
                let now = self.selection.now();
                self.plan.raise(now, &mut self.selection.selector());
                // It holds no place for prefetch any more.
                self.selection.places.send_replace(());
            }
        }
    }

    /// Start whatever can be started now. Goes on with the time at which to look
    /// again at the latest, or breaks off if every source was asked.
    fn advance(&mut self) -> ControlFlow<(), Option<Duration>> {
        self.follow_ride();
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
                    if !self.rides_instead(id) {
                        self.ask(id);
                    }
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

    /// Tell the plan whether the chunk comes along with the request of another flight.
    fn follow_ride(&mut self) {
        match self.intent.ride() {
            Some((source, began)) if !self.plan.is_riding() => {
                let began = began.saturating_duration_since(self.selection.origin);
                let now = self.selection.now();
                let mut selector = self.selection.selector();
                self.plan.ride(now, &mut selector, source, began);
                drop(selector);
                if self.plan.is_riding() {
                    // Whoever waited behind this flight may have a place now.
                    self.selection.places.send_replace(());
                }
            }
            None if self.plan.is_riding() => self.plan.ride_over(),
            _ => {}
        }
    }

    /// Whether the request of another flight has taken the chunk along just before `id` is to be
    /// asked for it. Then `id` is not asked. The ride would end that request together with its
    /// flight, and leave every chunk that it was to bring as well to a request of its own.
    fn rides_instead(&mut self, id: ChunkSourceId) -> bool {
        let Some((source, began)) = self.intent.note_asked() else {
            return false;
        };
        if self.plan.is_riding() {
            // The ride is slow, and a read waits for the chunk.
            return false;
        }
        let began = began.saturating_duration_since(self.selection.origin);
        let now = self.selection.now();
        let mut selector = self.selection.selector();
        let is_riding = self
            .plan
            .ride_instead(now, &mut selector, id, source, began);
        drop(selector);
        if is_riding {
            self.selection.places.send_replace(());
        }
        is_riding
    }

    fn ask(&mut self, id: ChunkSourceId) {
        let is_foreground = self.intent.is_foreground();
        let may_carry = self.selection.selector().may_carry(&id, is_foreground);
        let request = Request::new(id, may_carry.then(|| self.intent.clone()));
        let source = self.sources.get(&id).cloned();
        let digest = self.digest;
        let attempt = async move {
            let reply = match source {
                Some(source) => ask_in_time(source.as_ref(), digest, &request).await,
                None => Some(Err(failure("the source is not connected any more"))),
            };
            (reply, request)
        };
        self.attempts.push((id, Box::pin(attempt)));
        assert!(self.attempts.len() <= 2);
    }

    /// Let the rest of `request` go on without this flight. If it may not, the chunks that it was
    /// to bring are left to their own flights.
    fn let_go_on(&self, request: Request) {
        let Some(rest) = lock(&request.rest).take() else {
            return;
        };
        let mut beside = lock(self.beside);
        if !beside.is_allowed || !self.selection.selector().carry(&request.source) {
            debug!(source = %request.source, "a request may not go on for the chunks it took along");
            return;
        }
        let carrier = Carrier {
            shared: Arc::clone(self.selection),
            id: request.source,
            began: self.selection.now(),
            brought: request.brought,
            answer: None,
        };
        beside.running.spawn(carrier.run(request.progress, rest));
    }

    /// Note an answer. Returns the chunk if that was it.
    fn answered(&mut self, ended: Ended) -> Option<Vec<u8>> {
        let Ended {
            source,
            reply,
            late,
            request,
        } = ended;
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
        self.let_go_on(request);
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

/// Wait for the first of `attempts` to end, for ever if there is none.
async fn answer(attempts: &mut Vec<(ChunkSourceId, Asked<'_>)>) -> Ended {
    poll_fn(|cx| {
        for index in 0..attempts.len() {
            if let Poll::Ready((reply, request)) = attempts[index].1.as_mut().poll(cx) {
                let (source, _) = attempts.swap_remove(index);
                let late = reply.is_none();
                let too_late = || Err(failure("reading a chunk took too long"));
                return Poll::Ready(Ended {
                    source,
                    reply: reply.unwrap_or_else(too_late),
                    late,
                    request,
                });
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
async fn ask_in_time(
    source: &dyn ChunkSource,
    digest: &Blake3Digest,
    request: &Request,
) -> Option<Result<Reply>> {
    let ask = source.ask(digest, request);
    let limited = request
        .progress
        .limit(ATTEMPT_TIMEOUT, ATTEMPT_TOTAL_TIMEOUT, ask);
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
