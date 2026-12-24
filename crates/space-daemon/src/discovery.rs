//! Packlet discovery: finding out in the background which packlet holds which chunk.
//!
//! One task for each installed S3 access lists `packlets/` and reads the headers that are not in
//! the [`PackletIndex`] yet. Flights ask it for runs and wait for them. They never list
//! themselves, so that many cold reads cause one listing.
//!
//! Runs are numbered. Only a run that began after a flight did can show that the store does not
//! have a chunk, because the chunk may have been stored after an earlier listing.

use crate::{
    hydrate::PackletIndex,
    limits::{FETCH_TIMEOUT, PACKLET_LIST_TIMEOUT},
    packlets::{all_ended, is_damage, lock, read_packlet_header, Reader},
};
use space_core::{
    crypto::{s3_keys, SpaceDomainKeys},
    limits::{PACKLET_DISCOVERY_CONCURRENCY, PACKLET_DISCOVERY_INTERVAL_MS},
    model::{Blake3Digest, KeyId},
    ports::ObjectStore,
    Result, SpaceError,
};
use std::{
    future::Future,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle, time::Instant};
use tracing::{debug, warn};

const INTERVAL: Duration = Duration::from_millis(PACKLET_DISCOVERY_INTERVAL_MS);

/// Which runs had begun and ended when a flight began.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    begun: u64,
    ended: u64,
}

/// Runs are numbered from 1, so 0 means that there was none.
#[derive(Debug, Default)]
struct Progress {
    /// Latest run that somebody waits for.
    wanted: u64,
    /// Latest run whose listing has begun.
    begun: u64,
    /// Latest run that has ended.
    ended: u64,
    /// Whether the run in progress has its listing and still reads headers.
    reading_headers: bool,
    /// Latest run that has read every header it listed.
    complete: u64,
    /// Key generation of a packlet that the run `complete` could not open.
    unknown: Option<KeyId>,
    /// Latest run that failed, and why.
    failed: u64,
    reason: String,
    /// Latest run that had begun when a packlet was forgotten. What it and the ones before it
    /// have found no longer shows that a chunk is missing.
    forgotten: u64,
    /// Set once the keys or the access are taken away.
    stopped: bool,
}

struct Shared {
    index: Arc<PackletIndex>,
    store: Arc<dyn ObjectStore>,
    keys: Arc<SpaceDomainKeys>,
    /// Locked before the index wherever both are.
    progress: watch::Sender<Progress>,
}

/// The background task and what it has found out. It ends with [`Discovery::stop`] or when this is
/// dropped.
pub struct Discovery {
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Discovery {
    /// Begin the first run at once.
    #[must_use]
    pub fn start(
        index: Arc<PackletIndex>,
        store: Arc<dyn ObjectStore>,
        keys: Arc<SpaceDomainKeys>,
    ) -> Self {
        let first = Progress {
            wanted: 1,
            ..Progress::default()
        };
        let shared = Arc::new(Shared {
            index,
            store,
            keys,
            progress: watch::channel(first).0,
        });
        let task = tokio::spawn(run_when_wanted(Arc::clone(&shared)));
        Self { shared, task }
    }

    /// End the task. Whoever waits is told at once.
    pub fn stop(&self) {
        self.shared.progress.send_modify(|now| now.stopped = true);
        self.task.abort();
    }

    /// The state of discovery now, which a flight takes when it begins.
    ///
    /// # Panics
    ///
    /// Never: a run ends only after it has begun.
    #[must_use]
    pub fn mark(&self) -> Mark {
        let now = self.shared.progress.borrow();
        assert!(now.ended <= now.begun);
        Mark {
            begun: now.begun,
            ended: now.ended,
        }
    }

    /// Forget the packlet `gone`, which no longer exists. The next run reads every header again,
    /// because another packlet may hold the same chunks.
    ///
    /// From now on [`Self::locate`] waits for that run, also if the caller's mark is older.
    pub fn forget(&self, gone: &Blake3Digest) {
        self.shared.progress.send_if_modified(|now| {
            let known = self.shared.index.forget(gone);
            if known {
                now.forgotten = now.begun;
            }
            known
        });
    }

    /// Wait until `digest` is indexed (`true`), or a run that began after `mark` shows that no
    /// packlet holds it (`false`).
    ///
    /// Fails if a run fails meanwhile, and with `UnknownKeyId` if the chunk is not found but a
    /// packlet is of a generation that this host does not have. The caller limits the time.
    pub async fn locate(&self, digest: &Blake3Digest, mark: Mark) -> Result<bool> {
        let mut progress = self.shared.progress.subscribe();
        loop {
            let needed = {
                let now = progress.borrow_and_update();
                if let Some(verdict) = self.shared.judge(&now, digest, mark) {
                    return verdict;
                }
                now.needed(mark)
            };
            self.shared.progress.send_if_modified(|now| {
                let sooner = now.wanted < needed;
                now.wanted = now.wanted.max(needed);
                sooner
            });
            // The sender is part of `self`.
            let _ = progress.changed().await;
        }
    }

    /// Whether `digest` is not indexed, but the run in progress has headers left to read.
    #[must_use]
    pub fn may_still_find(&self, digest: &Blake3Digest) -> bool {
        let now = self.shared.progress.borrow();
        now.reading_headers && !now.stopped && !self.shared.index.contains(digest)
    }
}

impl Progress {
    /// First run whose result counts for a flight that began at `mark`.
    fn needed(&self, mark: Mark) -> u64 {
        mark.begun.max(self.forgotten) + 1
    }
}

impl Shared {
    /// What `now` says about `digest`, or `None` if that has to be waited for.
    ///
    /// `now` stays borrowed while the index is asked, so nothing is forgotten in between.
    fn judge(&self, now: &Progress, digest: &Blake3Digest, mark: Mark) -> Option<Result<bool>> {
        if self.index.contains(digest) {
            return Some(Ok(true));
        }
        if now.stopped {
            return Some(Err(failure("the store access was taken away".into())));
        }
        if now.complete >= now.needed(mark) {
            let missing = now
                .unknown
                .map_or(Ok(false), |key_id| Err(SpaceError::UnknownKeyId { key_id }));
            return Some(missing);
        }
        (now.failed > mark.ended).then(|| Err(failure(now.reason.clone())))
    }

    fn is_stopped(&self) -> bool {
        self.progress.borrow().stopped
    }

    /// List the packlets and read every header that is not known. Returns the generation of a
    /// packlet that could not be opened for lack of its key.
    ///
    /// A reader ends with its first failed request. The others go on, or a packlet that can never
    /// be read, such as an archived one, would hide those that are listed after it.
    async fn run(&self) -> Result<Option<KeyId>> {
        let known_before = self.index.begin_listing();
        let listing = self.store.list("packlets/");
        let listed = in_time(PACKLET_LIST_TIMEOUT, "listing the packlets", listing).await?;
        if let Some(before) = known_before {
            self.index.keep_listed(&before, &listed);
        }
        let unread = Mutex::new(self.index.unread(&listed).into_iter());
        self.progress.send_modify(|now| now.reading_headers = true);
        let unknown = Mutex::new(None);
        let read_next = || async {
            while !self.is_stopped() {
                let next = lock(&unread).next();
                let Some((packlet, size)) = next else { break };
                if let Some(key_id) = self.read_header(&packlet, size).await? {
                    *lock(&unknown) = Some(key_id);
                }
            }
            Ok(())
        };
        let readers = (0..PACKLET_DISCOVERY_CONCURRENCY)
            .map(|_| -> Reader<'_> { Box::pin(read_next()) })
            .collect();
        all_ended(readers).await?;
        let unknown = *lock(&unknown);
        Ok(unknown)
    }

    /// Index one packlet. One that was collected since it was listed, or that is damaged, is
    /// skipped, because the others still count.
    async fn read_header(&self, packlet: &Blake3Digest, size: u64) -> Result<Option<KeyId>> {
        let key = s3_keys::packlet(packlet);
        let (store, keys) = (self.store.as_ref(), &self.keys);
        let reading = read_packlet_header(store, keys, &key, packlet, Some(size));
        match in_time(FETCH_TIMEOUT, "reading a packlet header", reading).await {
            Ok(read) => {
                // A full index fails the run, or it would be mistaken for a missing chunk.
                let mut indexed = Ok(0);
                self.progress.send_modify(|now| {
                    if !now.stopped {
                        indexed = self.index.insert(packlet, &read);
                    }
                });
                indexed.map(|_| None)
            }
            Err(err) if matches!(err, SpaceError::NotFound { .. }) || is_damage(&err) => {
                if self.index.skip(packlet) {
                    warn!(%key, error = %err, "packlet skipped");
                } else {
                    debug!(%key, error = %err, "packlet skipped again");
                }
                match err {
                    SpaceError::UnknownKeyId { key_id } => Ok(Some(key_id)),
                    _ => Ok(None),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Publish how the run in progress has ended.
    fn end_run(&self, result: Result<Option<KeyId>>) {
        self.progress.send_modify(|now| {
            now.reading_headers = false;
            now.ended = now.begun;
            match result {
                Ok(unknown) => {
                    now.complete = now.begun;
                    now.unknown = unknown;
                }
                Err(err) => {
                    now.failed = now.begun;
                    now.reason = err.to_string();
                }
            }
        });
    }
}

/// Do one run after another, as long as some are wanted, at most one in each `INTERVAL`.
async fn run_when_wanted(shared: Arc<Shared>) {
    let mut progress = shared.progress.subscribe();
    let mut last_begun: Option<Instant> = None;
    let mut last_failed = false;
    loop {
        // The sender is part of `shared`.
        let _ = progress.wait_for(|now| now.wanted > now.begun).await;
        if let Some(last) = last_begun {
            tokio::time::sleep_until(last + INTERVAL).await;
        }
        last_begun = Some(Instant::now());
        shared.progress.send_modify(|now| now.begun += 1);
        let result = shared.run().await;
        // Cold reads ask again and again while the store cannot be reached.
        match &result {
            Err(err) if !last_failed => warn!(error = %err, "packlet discovery failed"),
            Err(err) => debug!(error = %err, "packlet discovery failed again"),
            Ok(_) => {}
        }
        last_failed = result.is_err();
        shared.end_run(result);
    }
}

async fn in_time<T>(
    limit: Duration,
    what: &str,
    request: impl Future<Output = Result<T>>,
) -> Result<T> {
    let answer = tokio::time::timeout(limit, request).await;
    answer.unwrap_or_else(|_| Err(failure(format!("{what} took too long"))))
}

fn failure(reason: String) -> SpaceError {
    SpaceError::storage("packlet discovery", io::Error::other(reason))
}
