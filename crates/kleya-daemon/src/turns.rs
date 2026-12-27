//! Whose turn it is among the requests of the local `kleya` to its Nodes.
//!
//! A request waits for these, always in this order, and holds at most one of each:
//!
//! 1. the turn of its handle (`provider`, `host_id`), so that a second request finds the session,
//!    or the pairing, that the first one leaves;
//! 2. the turn of the Node's endpoint, if it is known. One machine can be paired under two
//!    handles, and their requests would take each other's connections;
//! 3. for an enrollment, the one turn of all enrollments, because it does not know its Node's
//!    endpoint for certain and greets the held connections of others too;
//! 4. a place among [`CORE_SETUPS_MAX`].
//!
//! Whoever waits holds only things of a lower number, so no cycle can form. Whoever has a place
//! waits for the network alone. 3 and 4 end with the handshake. 1 and 2 last until the answer,
//! or until a push begins to send its body. A reused session needs neither 3 nor 4.
//!
//! All of them are guards: a request that is dropped at any `await` leaves its queue or gives back
//! what it holds. A connection that it was greeting closes with it, and the Node dials again.
//!
//! The local step of a revocation takes none of them, so it never waits for a request. A request
//! that has waited meanwhile is refused when it reads the record or asks for the Node's role. The
//! notice to the revoked Node waits like any other request, within its own limit.
//!
//! The locks on held dials, trust records, peers and parked sessions are taken
//! inside a turn, and nobody waits for a turn, a place or the network while holding one of them.

use kleya_core::{limits::CORE_SETUPS_MAX, PluginName};
use kleya_ipc::HostBinding;
use kleya_net::EndpointId;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::sync::{AcquireError, Mutex as TurnLock, OwnedMutexGuard, Semaphore, SemaphorePermit};

/// The queue for one key.
#[derive(Default)]
struct Line {
    lock: Arc<TurnLock<()>>,
    /// The holder and all who wait. The line is removed with the last of them, so nobody has
    /// `lock` any more when a new line for the same key begins.
    users: usize,
}

/// One lock for each key, which exists while somebody holds it or waits for it.
struct Turns<K: Eq + Hash>(Mutex<HashMap<K, Line>>);

/// A turn, or a place in the queue for it. Dropping it gives up either.
pub(crate) struct Turn<'a, K: Eq + Hash> {
    turns: &'a Turns<K>,
    key: K,
    held: Option<OwnedMutexGuard<()>>,
}

impl<K: Eq + Hash> Default for Turns<K> {
    fn default() -> Self {
        Self(Mutex::new(HashMap::new()))
    }
}

impl<K: Eq + Hash + Clone> Turns<K> {
    /// Wait for the turn of `key`. Requests get it in the order in which they came.
    async fn take(&self, key: K) -> Turn<'_, K> {
        let lock = {
            let mut lines = self.lines();
            let line = lines.entry(key.clone()).or_default();
            line.users += 1;
            Arc::clone(&line.lock)
        };
        // Exists before the wait, so that a request dropped in it leaves the line.
        let mut turn = Turn {
            turns: self,
            key,
            held: None,
        };
        turn.held = Some(lock.lock_owned().await);
        turn
    }
}

impl<K: Eq + Hash> Turns<K> {
    fn lines(&self) -> MutexGuard<'_, HashMap<K, Line>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether somebody holds the turn of `key` or waits for it.
    fn has(&self, key: &K) -> bool {
        self.lines().contains_key(key)
    }

    fn len(&self) -> usize {
        self.lines().len()
    }
}

impl<K: Eq + Hash> Drop for Turn<'_, K> {
    fn drop(&mut self) {
        self.held = None;
        let mut lines = self.turns.lines();
        if let Some(line) = lines.get_mut(&self.key) {
            line.users -= 1;
            if line.users == 0 {
                lines.remove(&self.key);
            }
        }
    }
}

/// `provider` and `host_id` of a binding.
type Handle = (PluginName, String);

/// What a request holds while it sets up a session.
pub(crate) struct Setup<'a> {
    _enrollment: Option<tokio::sync::MutexGuard<'a, ()>>,
    _place: SemaphorePermit<'a>,
}

/// The turns and places of all requests of one `kleyad`.
pub(crate) struct RequestTurns {
    handles: Turns<Handle>,
    endpoints: Turns<EndpointId>,
    enrollment: TurnLock<()>,
    places: Semaphore,
}

impl Default for RequestTurns {
    fn default() -> Self {
        Self {
            handles: Turns::default(),
            endpoints: Turns::default(),
            enrollment: TurnLock::new(()),
            places: Semaphore::new(CORE_SETUPS_MAX),
        }
    }
}

impl RequestTurns {
    /// First: wait for the other requests about the handle of `binding`.
    pub(crate) async fn handle(&self, binding: &HostBinding) -> Turn<'_, Handle> {
        let handle = (binding.provider.clone(), binding.host_id.clone());
        self.handles.take(handle).await
    }

    /// Second: wait for the requests about `node` under any other handle.
    pub(crate) async fn endpoint(&self, node: Option<EndpointId>) -> Option<Turn<'_, EndpointId>> {
        match node {
            Some(node) => Some(self.endpoints.take(node).await),
            None => None,
        }
    }

    /// Third and fourth: wait for the other enrollments if this request `enrolls`, and then for a
    /// place. The semaphore is never closed, so this does not fail.
    pub(crate) async fn setup(&self, enrolls: bool) -> Result<Setup<'_>, AcquireError> {
        let enrollment = if enrolls {
            Some(self.enrollment.lock().await)
        } else {
            None
        };
        Ok(Setup {
            _enrollment: enrollment,
            _place: self.places.acquire().await?,
        })
    }

    /// Whether a request about the Node `node` is under way or waits.
    pub(crate) fn wants(&self, node: &EndpointId) -> bool {
        self.endpoints.has(node)
    }

    /// Handles with a request that is under way or waits.
    pub(crate) fn handles_in_use(&self) -> usize {
        self.handles.len()
    }

    /// Requests that have a place.
    pub(crate) fn setups(&self) -> usize {
        CORE_SETUPS_MAX - self.places.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{future::Future, pin::pin, task::Poll};

    /// Poll `future` once, as a request that has just begun to wait.
    async fn begin<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        std::future::poll_fn(|cx| Poll::Ready(std::pin::Pin::new(&mut *future).poll(cx))).await
    }

    #[tokio::test]
    async fn one_key_is_served_in_order_and_others_do_not_wait() {
        let turns = Turns::default();
        let first = turns.take("a").await;
        let mut second = pin!(turns.take("a"));
        let mut third = pin!(turns.take("a"));
        assert!(begin(&mut second).await.is_pending());
        assert!(begin(&mut third).await.is_pending());
        let other = turns.take("b").await;
        assert_eq!(turns.len(), 2);
        drop(first);
        assert!(begin(&mut third).await.is_pending());
        let Poll::Ready(second) = begin(&mut second).await else {
            unreachable!("the second request must follow the first");
        };
        assert!(begin(&mut third).await.is_pending());
        drop(second);
        assert!(begin(&mut third).await.is_ready());
        drop(other);
        assert!(!turns.has(&"b"));
    }

    #[tokio::test]
    async fn a_line_ends_with_its_last_user_however_that_one_leaves() {
        let turns = Turns::default();
        let holder = turns.take(1).await;
        {
            // Dropped in the middle of its wait.
            let mut waiting = Box::pin(turns.take(1));
            assert!(begin(&mut waiting).await.is_pending());
            assert_eq!(turns.lines()[&1].users, 2);
        }
        assert_eq!(turns.lines()[&1].users, 1);
        {
            // Dropped after the turn was given to it and before it noticed.
            let mut waiting = Box::pin(turns.take(1));
            assert!(begin(&mut waiting).await.is_pending());
            drop(holder);
            assert!(turns.has(&1), "somebody still waits");
        }
        assert_eq!(turns.len(), 0);
        let again = Box::pin(turns.take(1));
        assert_eq!(turns.len(), 0, "a request that never ran is no user");
        drop(again.await);
        assert_eq!(turns.len(), 0);
    }

    #[tokio::test]
    async fn the_request_after_the_last_place_waits() {
        for (requests, waits) in [
            (CORE_SETUPS_MAX - 1, false),
            (CORE_SETUPS_MAX, false),
            (CORE_SETUPS_MAX + 1, true),
        ] {
            let turns = RequestTurns::default();
            let mut held = Vec::new();
            for _ in 1..requests {
                held.push(turns.setup(false).await.unwrap());
            }
            let mut last = pin!(turns.setup(false));
            // Kept, because its place ends with it.
            let begun = begin(&mut last).await;
            assert_eq!(begun.is_pending(), waits, "{requests}");
            assert_eq!(turns.setups(), requests.min(CORE_SETUPS_MAX));
            if waits {
                held.pop();
                assert!(begin(&mut last).await.is_ready());
            }
        }
    }

    #[tokio::test]
    async fn a_second_enrollment_waits_without_a_place_and_leaves_nothing() {
        let turns = RequestTurns::default();
        let first = turns.setup(true).await.unwrap();
        {
            let mut second = Box::pin(turns.setup(true));
            assert!(begin(&mut second).await.is_pending());
            assert_eq!(turns.setups(), 1);
            let _paired = turns.setup(false).await.unwrap();
            assert_eq!(turns.setups(), 2);
        }
        assert_eq!(turns.setups(), 1);
        drop(first);
        assert!(begin(&mut Box::pin(turns.setup(true))).await.is_ready());
        assert_eq!(turns.setups(), 0);
    }

    #[tokio::test]
    async fn an_enrollment_dropped_while_it_waits_for_a_place_ends_its_turn() {
        let turns = RequestTurns::default();
        let mut held = Vec::new();
        for _ in 0..CORE_SETUPS_MAX {
            held.push(turns.setup(false).await.unwrap());
        }
        {
            let mut enrolling = Box::pin(turns.setup(true));
            assert!(begin(&mut enrolling).await.is_pending());
            assert!(turns.enrollment.try_lock().is_err());
        }
        assert!(turns.enrollment.try_lock().is_ok());
        assert_eq!(turns.setups(), CORE_SETUPS_MAX);
    }
}
