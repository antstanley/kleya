//! The claims of the attached Space: the files that `shared/claims/` shows, and what programs do
//! to them.
//!
//! [`Claims`] never needs the daemon's state, which a flush can hold for long. It is given what it
//! needs as a [`ClaimSource`]. No lock but that of one name is held while the store is asked, and
//! what was checked before is decided by the store's answer: every write names the object that it
//! replaces.

use crate::{
    access::{AccessFollower, AccessSource, Followed},
    lease_watch::LeaseWatch,
    limits::CLAIM_RETRY_PAUSE,
    packlets::lock,
    store_time::StoreClock,
};
use async_trait::async_trait;
use space_core::{
    access::KnownAccess,
    authority::RecordAuthority,
    claims::{claimant, may_change, ClaimManager},
    crypto::{HybridSigningKeyPair, SpaceDomainKeys},
    limits::CLAIM_TIMEOUT_SECONDS,
    model::{ClaimName, IrohEndpointId, SpaceGrant, SpaceName, StoreCopyWindow, WorkspaceName},
    ports::Clock,
    Result, SpaceError,
};
use space_nfs::{
    ClaimEdit, ClaimFile, ClaimMode, ClaimRefusal, DirChange, EncryptedLocalStore, SharedClaims,
};
use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, Weak,
    },
    time::Duration,
};
use tokio::sync::{Notify, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

mod board;
mod intents;
mod pass;
mod requests;
#[cfg(test)]
mod tests;

use board::{Board, Caller, Shown};

const TIMEOUT: Duration = Duration::from_secs(CLAIM_TIMEOUT_SECONDS);

/// What claims are read and signed with while a Space is attached.
pub(crate) struct ClaimSource {
    pub(crate) access: Arc<AccessSource>,
    pub(crate) space_name: SpaceName,
    /// Keys of the newest generation that this host has.
    pub(crate) keys: SpaceDomainKeys,
    pub(crate) store_copies: Vec<StoreCopyWindow>,
    pub(crate) grant: SpaceGrant,
    pub(crate) endpoint: IrohEndpointId,
    pub(crate) signer: Arc<HybridSigningKeyPair>,
    /// Where creations are noted before they are sent.
    pub(crate) local: Arc<EncryptedLocalStore>,
}

/// A source together with the access record that records are judged by.
struct Judge {
    source: Arc<ClaimSource>,
    followed: Arc<Followed>,
    known: KnownAccess,
}

impl Judge {
    fn authority(&self) -> RecordAuthority<'_> {
        let source = &self.source;
        RecordAuthority {
            space_id: source.access.space_id,
            space_name: &source.space_name,
            root_public_key: &source.access.root_public_key,
            keys: &source.keys,
            store_copies: source.store_copies.as_slice(),
            access: &self.known,
        }
    }

    fn manager(&self) -> ClaimManager<'_> {
        ClaimManager::new(self.authority(), self.source.access.store.as_ref())
    }

    /// Fail unless this host has every key with which a claim may be sealed by now. It would take
    /// a claim that it cannot open for damage, and replace it.
    fn check_writable(&self) -> Result<()> {
        self.known.revocations().check_grant(&self.source.grant)?;
        self.followed.check_no_conflict()?;
        let key_id = self.followed.state().key_id();
        if self.source.keys.key_id != key_id {
            return Err(SpaceError::KeysNotDelivered { key_id });
        }
        Ok(())
    }
}

/// Why one attempt to change a claim did not succeed.
enum Failure {
    /// The change is refused.
    Refused(ClaimRefusal),
    /// The store or a record was not as expected.
    Error(SpaceError),
}

impl From<SpaceError> for Failure {
    fn from(err: SpaceError) -> Self {
        Self::Error(err)
    }
}

impl From<ClaimRefusal> for Failure {
    fn from(refusal: ClaimRefusal) -> Self {
        Self::Refused(refusal)
    }
}

/// One lock for each name that is being changed.
#[derive(Default)]
struct NameLocks(Mutex<HashMap<ClaimName, Arc<tokio::sync::Mutex<()>>>>);

impl NameLocks {
    async fn lock(&self, name: &ClaimName) -> OwnedMutexGuard<()> {
        let own = {
            let mut locks = lock(&self.0);
            locks.retain(|_, own| Arc::strong_count(own) > 1);
            Arc::clone(locks.entry(name.clone()).or_default())
        };
        own.lock_owned().await
    }
}

/// The attached Space, and a way to stop what goes on in it.
struct Attached {
    source: Arc<ClaimSource>,
    ended: CancellationToken,
}

/// Reads and changes the claims of the attached Space.
pub(crate) struct Claims {
    this: Weak<Self>,
    clock: Arc<dyn Clock>,
    store_clock: Arc<StoreClock>,
    access: Arc<AccessFollower>,
    leases: Arc<LeaseWatch>,
    attached: Mutex<Option<Attached>>,
    /// Whether the Space is no longer attached because the grant of this host has ended.
    has_grant_ended: AtomicBool,
    board: Mutex<Board>,
    names: NameLocks,
    /// Read by each operation as long as it goes on.
    running: Arc<tokio::sync::RwLock<()>>,
    /// One pass at a time.
    passing: tokio::sync::Mutex<()>,
    /// Wakes the task that calls [`Claims::pass`].
    due: Notify,
}

impl Claims {
    pub(crate) fn new(
        clock: Arc<dyn Clock>,
        store_clock: Arc<StoreClock>,
        access: Arc<AccessFollower>,
        leases: Arc<LeaseWatch>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            this: Weak::clone(this),
            clock,
            store_clock,
            access,
            leases,
            attached: Mutex::default(),
            has_grant_ended: AtomicBool::new(false),
            board: Mutex::default(),
            names: NameLocks::default(),
            running: Arc::default(),
            passing: tokio::sync::Mutex::default(),
            due: Notify::new(),
        })
    }

    /// Use `source` from now on. With `None`, stop at once and forget every claim and key.
    pub(crate) fn set_source(&self, source: Option<ClaimSource>) {
        // In this order, because whoever has the board may ask for the source.
        let mut board = lock(&self.board);
        let mut attached = lock(&self.attached);
        let Some(source) = source else {
            if let Some(attached) = attached.take() {
                // Before anything is cut off, so that it is refused for the right reason.
                let has_ended = self.has_ended(&attached.source.grant);
                self.has_grant_ended.store(has_ended, Ordering::SeqCst);
                attached.ended.cancel();
            }
            board.clear(self.now_nanos());
            return;
        };
        self.has_grant_ended.store(false, Ordering::SeqCst);
        let before = attached.as_ref();
        if before.is_none_or(|before| before.source.keys.key_id != source.keys.key_id) {
            // With other keys, more of the objects may turn out to be claims.
            board.forget_unread();
        }
        let ended = before.map_or_else(CancellationToken::new, |before| before.ended.clone());
        *attached = Some(Attached {
            source: Arc::new(source),
            ended,
        });
        drop((attached, board));
        self.due.notify_one();
    }

    fn has_ended(&self, grant: &SpaceGrant) -> bool {
        let followed = self.access.followed();
        let is_revoked = followed.is_some_and(|followed| {
            let known = followed.known();
            known.revocations().check_grant(grant).is_err()
        });
        is_revoked || self.clock.now_unix() >= grant.expires_at
    }

    /// Why a request fails that could not be decided.
    fn undecided(&self) -> ClaimRefusal {
        if self.has_grant_ended.load(Ordering::SeqCst) {
            ClaimRefusal::Denied
        } else {
            ClaimRefusal::Undecided
        }
    }

    fn source(&self) -> Option<Arc<ClaimSource>> {
        let attached = lock(&self.attached);
        attached.as_ref().map(|it| Arc::clone(&it.source))
    }

    fn judge(&self) -> Option<Judge> {
        let (source, followed) = (self.source()?, self.access.followed()?);
        let known = followed.known();
        Some(Judge {
            source,
            followed,
            known,
        })
    }

    /// Like [`Claims::judge`], for something that is to be stored.
    fn writer(&self) -> std::result::Result<Judge, Failure> {
        if !self.leases.is_online() {
            return Err(ClaimRefusal::Undecided.into());
        }
        let judge = self.judge().ok_or(ClaimRefusal::Undecided)?;
        judge.check_writable()?;
        Ok(judge)
    }

    /// Nanoseconds since the epoch by the clock of this host, for what clients see.
    fn now_nanos(&self) -> u64 {
        self.clock.now_unix().saturating_mul(1_000_000_000)
    }

    /// The claims as they count now.
    fn board(&self) -> MutexGuard<'_, Board> {
        let now = self.store_clock.estimate();
        let now = now.unwrap_or_else(|| self.clock.now_unix());
        let followed = self.access.followed();
        let mut board = lock(&self.board);
        board.settle(now, followed.as_ref(), self.now_nanos());
        board
    }

    /// Run `work` whether or not its caller goes on waiting, until it is done, the time for it
    /// has passed, or the Space is no longer attached. Once the grant has ended, whatever could
    /// not be decided is refused with `Denied`.
    async fn detached<T: Send + 'static>(
        &self,
        work: impl Future<Output = std::result::Result<T, ClaimRefusal>> + Send + 'static,
    ) -> std::result::Result<T, ClaimRefusal> {
        let ended = lock(&self.attached).as_ref().map(|it| it.ended.clone());
        let ended = ended.ok_or_else(|| self.undecided())?;
        let running = Arc::clone(&self.running);
        let task = tokio::spawn(async move {
            let _running = running.read().await;
            tokio::select! {
                biased;
                () = ended.cancelled() => Err(ClaimRefusal::Undecided),
                done = tokio::time::timeout(TIMEOUT, work) => {
                    done.unwrap_or(Err(ClaimRefusal::Undecided))
                }
            }
        });
        let done = task.await.unwrap_or(Err(ClaimRefusal::Undecided));
        done.map_err(|refusal| match refusal {
            ClaimRefusal::Undecided => self.undecided(),
            other => other,
        })
    }

    /// Decide what follows from a failed attempt. Returns when it is time for the next one.
    async fn before_repeat(
        &self,
        failure: Failure,
        is_first: bool,
    ) -> std::result::Result<(), ClaimRefusal> {
        let err = match failure {
            Failure::Refused(refusal) => return Err(refusal),
            Failure::Error(err) => err,
        };
        match &err {
            SpaceError::GrantRevoked { .. }
            | SpaceError::GrantExpired { .. }
            | SpaceError::Unauthorized { .. } => {
                warn!(error = %err, "a change in shared/claims was refused");
                return Err(ClaimRefusal::Denied);
            }
            SpaceError::AccessChanged => {
                if let Some(source) = self.source() {
                    if let Err(err) = self.access.refresh(&source.access).await {
                        debug!(error = %err, "the access record was not read");
                    }
                }
            }
            // Another host was faster, and what it has stored can be read at once.
            SpaceError::AlreadyExists { .. } | SpaceError::PreconditionFailed { .. }
                if is_first =>
            {
                return Ok(());
            }
            // The same again, or the Git lock is held, or the store has not answered well.
            SpaceError::AlreadyExists { .. }
            | SpaceError::PreconditionFailed { .. }
            | SpaceError::Conflict { .. }
            | SpaceError::Storage { .. }
            | SpaceError::KeysNotDelivered { .. } => {
                debug!(error = %err, "a change in shared/claims is tried again");
            }
            SpaceError::Outdated(_) => {
                warn!(error = %err, "a new claim was refused");
                return Err(ClaimRefusal::ReadOnly);
            }
            _ => {
                warn!(error = %err, "a change in shared/claims failed");
                return Err(ClaimRefusal::Undecided);
            }
        }
        tokio::time::sleep(CLAIM_RETRY_PAUSE).await;
        Ok(())
    }

    /// The workspace for which this host claims now.
    fn claimant(&self, grant: &SpaceGrant) -> Option<WorkspaceName> {
        claimant(grant, &self.leases.leased()).cloned()
    }

    fn file_of(&self, shown: &Shown<'_>) -> ClaimFile {
        let source = self.source();
        let is_changeable =
            source.is_some_and(|source| may_change(&source.grant, shown.record.workspace.as_ref()));
        shown.to_file(is_changeable)
    }

    fn strong(&self) -> std::result::Result<Arc<Self>, ClaimRefusal> {
        self.this.upgrade().ok_or(ClaimRefusal::Undecided)
    }

    /// Undo what no program knows of, before the Space ends on this host. No client can ask for
    /// anything any more. What cannot be undone within `CLAIM_TIMEOUT_SECONDS` stays.
    pub(crate) async fn settle(&self) {
        let settled = tokio::time::timeout(TIMEOUT, async {
            // Each of them ends within the same time.
            drop(self.running.write().await);
            self.undo_failed_creations().await;
            self.release_abandoned(Duration::ZERO).await;
        });
        if settled.await.is_err() {
            warn!("a claim that no program knows of may stay until the grant of this host ends");
        }
    }

    fn note_told(&self, name: &ClaimName, caller: &Caller) {
        lock(&self.board).note_told(name, caller);
    }
}

#[async_trait]
impl SharedClaims for Claims {
    fn changed_at(&self) -> u64 {
        self.board().changed_at()
    }

    fn files(&self) -> Vec<ClaimFile> {
        let board = self.board();
        board.shown().map(|shown| self.file_of(&shown)).collect()
    }

    fn file(&self, number: u64) -> Option<ClaimFile> {
        let board = self.board();
        board.by_number(number).map(|shown| self.file_of(&shown))
    }

    fn find(&self, name: &ClaimName) -> Option<ClaimFile> {
        let board = self.board();
        board.by_name(name).map(|shown| self.file_of(&shown))
    }

    async fn create(
        &self,
        name: ClaimName,
        mode: ClaimMode,
        size: usize,
    ) -> std::result::Result<(ClaimFile, DirChange), ClaimRefusal> {
        let (this, own) = (self.strong()?, name.clone());
        let waiting = Arc::new(());
        let caller = Arc::downgrade(&waiting);
        let its = Weak::clone(&caller);
        let created = self.detached(async move { this.create_claim(&own, mode, size, &its).await });
        let created = created.await?;
        self.note_told(&name, &caller);
        drop(waiting);
        Ok(created)
    }

    async fn change(
        &self,
        number: u64,
        edit: ClaimEdit,
    ) -> std::result::Result<[ClaimFile; 2], ClaimRefusal> {
        let this = self.strong()?;
        self.detached(async move { this.change_claim(number, &edit).await })
            .await
    }

    async fn release(&self, name: ClaimName) -> std::result::Result<DirChange, ClaimRefusal> {
        let (this, own) = (self.strong()?, name.clone());
        let waiting = Arc::new(());
        let caller = Arc::downgrade(&waiting);
        let its = Weak::clone(&caller);
        let released = self.detached(async move { this.release_claim(&own, &its).await });
        let change = released.await?;
        self.note_told(&name, &caller);
        drop(waiting);
        Ok(change)
    }
}
