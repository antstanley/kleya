//! What is known of the wish for one chunk: who waits for it, and how it comes.
//!
//! A request to a source may bring more than the chunk it is made for. Such a chunk is a
//! [`Rider`]. It either arrives, or its flight goes on as if there had been no such request.

use space_core::model::{Blake3Digest, ChunkSourceId};
use std::sync::{Arc, Weak};
use tokio::{sync::watch, time::Instant};
use tracing::debug;

/// How a chunk comes that its own flight has not asked for.
#[derive(Default)]
enum Ride {
    #[default]
    Never,
    /// With a request to this source, sent at this time.
    Underway(ChunkSourceId, Instant),
    Arrived(Arc<Vec<u8>>),
    /// The request has ended without it. No other one takes it along.
    Over,
}

impl Ride {
    const fn underway(&self) -> Option<(ChunkSourceId, Instant)> {
        match self {
            Self::Underway(source, began) => Some((*source, *began)),
            Self::Never | Self::Arrived(_) | Self::Over => None,
        }
    }
}

#[derive(Default)]
struct Wish {
    is_foreground: bool,
    /// Whether the flight of the chunk has asked a source for it.
    is_asked: bool,
    ride: Ride,
}

impl Wish {
    /// Whether the chunk is one for prefetch that nobody has asked a source for.
    const fn is_waiting(&self) -> bool {
        !self.is_foreground && !self.is_asked && matches!(self.ride, Ride::Never)
    }
}

/// The chunks that others want at the same time.
pub(super) trait Waiting: Send + Sync {
    /// Some of those that nobody waits for yet and that no source was asked for, in the order in
    /// which they were asked for here.
    fn waiting(&self) -> Vec<Blake3Digest>;

    /// The intent of the flight for `digest`, if there is one.
    fn intent(&self, digest: &Blake3Digest) -> Option<FetchIntent>;
}

/// Whether somebody waits for a chunk now, and which other chunks its request may bring as well.
///
/// Prefetch becomes foreground when a read joins it, also while the fetch runs, and never the
/// other way round.
#[derive(Clone)]
pub struct FetchIntent {
    wish: Arc<watch::Sender<Wish>>,
    others: Option<Weak<dyn Waiting>>,
}

impl std::fmt::Debug for FetchIntent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not the content of the chunk.
        f.debug_struct("FetchIntent")
            .field("is_foreground", &self.is_foreground())
            .finish_non_exhaustive()
    }
}

impl FetchIntent {
    fn new(is_foreground: bool) -> Self {
        let wish = Wish {
            is_foreground,
            ..Wish::default()
        };
        Self {
            wish: Arc::new(watch::channel(wish).0),
            others: None,
        }
    }

    /// Intent of a read or a flush.
    #[must_use]
    pub fn foreground() -> Self {
        Self::new(true)
    }

    /// Intent of a fetch that nobody waits for yet.
    #[must_use]
    pub fn prefetch() -> Self {
        Self::new(false)
    }

    /// The same intent, for a fetch that may bring chunks for `others` as well.
    pub(super) fn among(&self, others: Weak<dyn Waiting>) -> Self {
        Self {
            wish: Arc::clone(&self.wish),
            others: Some(others),
        }
    }

    /// Make this, and every clone of it, a foreground intent.
    pub fn raise(&self) {
        self.wish.send_if_modified(|wish| {
            let is_raised = !wish.is_foreground;
            wish.is_foreground = true;
            is_raised
        });
    }

    /// Whether somebody waits for the chunk.
    #[must_use]
    pub fn is_foreground(&self) -> bool {
        self.wish.borrow().is_foreground
    }

    /// Wait until somebody does.
    pub async fn raised(&self) {
        // The sender is part of `self`, so this cannot fail.
        let _ = self.wish.subscribe().wait_for(|w| w.is_foreground).await;
    }

    /// Note that a source is about to be asked for the chunk itself. No request for another one
    /// takes it along from now on.
    ///
    /// Returns the [`FetchIntent::ride`] that the chunk has already. The caller may have looked
    /// before a request took the chunk along, and had better wait for that one then: what it asks
    /// for itself is dropped as soon as the ride brings the chunk.
    #[must_use]
    pub fn note_asked(&self) -> Option<(ChunkSourceId, Instant)> {
        let mut ride = None;
        self.wish.send_if_modified(|wish| {
            wish.is_asked = true;
            ride = wish.ride.underway();
            false
        });
        ride
    }

    /// The source whose answer to another request will bring the chunk as well, and when it was
    /// asked.
    #[must_use]
    pub fn ride(&self) -> Option<(ChunkSourceId, Instant)> {
        self.wish.borrow().ride.underway()
    }

    /// Whether another request may take the chunk along: nobody waits for it, no source was asked
    /// for it, and no request brings it. One that somebody waits for is asked for at once, and must
    /// not wait for what lies before it in the request of another.
    pub(super) fn is_waiting(&self) -> bool {
        self.wish.borrow().is_waiting()
    }

    /// Wait for what another request has brought.
    pub(super) async fn delivered(&self) -> Arc<Vec<u8>> {
        let mut wish = self.wish.subscribe();
        loop {
            if let Ride::Arrived(bytes) = &wish.borrow_and_update().ride {
                return Arc::clone(bytes);
            }
            // The sender is part of `self`, so this cannot fail.
            let _ = wish.changed().await;
        }
    }

    /// Follow what happens to the wish from now on.
    #[must_use]
    pub fn changes(&self) -> Changes {
        Changes(self.wish.subscribe())
    }

    /// Other chunks that are queued for prefetch and that no source was asked for, those first that
    /// have waited longest.
    #[must_use]
    pub fn waiting(&self) -> Vec<Blake3Digest> {
        let others = self.others.as_ref().and_then(Weak::upgrade);
        others.map_or_else(Vec::new, |others| others.waiting())
    }

    /// Take `digest` along with a request to `source` that is made now. `None` if it is not one of
    /// [`FetchIntent::waiting`] any more.
    #[must_use]
    pub fn take(&self, digest: &Blake3Digest, source: ChunkSourceId) -> Option<Rider> {
        let others = self.others.as_ref().and_then(Weak::upgrade)?;
        let intent = others.intent(digest)?;
        let is_taken = intent.wish.send_if_modified(|wish| {
            let is_waiting = wish.is_waiting();
            if is_waiting {
                wish.ride = Ride::Underway(source, Instant::now());
            }
            is_waiting
        });
        // Not built otherwise, because dropping it would end the ride with another request.
        is_taken.then(|| Rider {
            digest: *digest,
            wish: intent.wish,
        })
    }
}

/// Tells when somebody begins to wait for a chunk, and what becomes of a request that brings it.
pub struct Changes(watch::Receiver<Wish>);

impl Changes {
    /// Wait for the next change since the last one that was waited for.
    pub async fn next(&mut self) {
        if self.0.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// A chunk that comes along with a request for another one. Dropping this says that it does not
/// come after all, and its flight then asks for it.
pub struct Rider {
    digest: Blake3Digest,
    wish: Arc<watch::Sender<Wish>>,
}

impl Rider {
    /// The chunk.
    #[must_use]
    pub const fn digest(&self) -> &Blake3Digest {
        &self.digest
    }

    /// Whether its flight still waits for it.
    #[must_use]
    pub fn is_wanted(&self) -> bool {
        !self.wish.is_closed()
    }

    /// Hand over the chunk. Anything else than its content counts as if nothing had come.
    pub fn arrived(self, bytes: Vec<u8>) {
        if Blake3Digest::hash(&bytes) == self.digest {
            self.wish.send_modify(|wish| {
                assert!(matches!(wish.ride, Ride::Underway(..)));
                wish.ride = Ride::Arrived(Arc::new(bytes));
            });
        }
    }
}

impl Drop for Rider {
    fn drop(&mut self) {
        self.wish.send_if_modified(|wish| {
            let is_underway = matches!(wish.ride, Ride::Underway(..));
            if is_underway {
                debug!(chunk = %self.digest.to_hex(), "a request has ended without a chunk it took along");
                wish.ride = Ride::Over;
            }
            is_underway
        });
    }
}
