//! Read-write locks of single inodes.
//!
//! A mutation of a file's content takes the lock of its inode exclusively, from its look at the
//! local extents until its commit. Work that needs the extents to stay as they are for a while,
//! but does not change them, shares the lock. Only the removal of a file does not wait for it, see
//! [`SpaceVfs::inode_locks`](crate::SpaceVfs::inode_locks).
//!
//! The lock of an inode exists only while somebody holds it or waits for it. Memory therefore
//! follows the requests in progress, each of which has one lock at a time, and not the number of
//! files.
//!
//! A holder that waits for something else, such as a remote chunk, keeps everybody behind it
//! waiting for as long. It says so with [`ExclusiveInodeLock::wait_long`], and whoever shares a
//! lock counts as one that does. Every other holder gives the lock back without waiting.
//!
//! Lock order: an inode lock comes before the metadata lock of the file system. A task that has
//! an inode lock takes no second one, except with `try_exclusive` or `try_shared`, which never
//! wait.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::sync::{watch, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// Lock of one inode, and how many tasks hold it or wait for it.
struct Entry {
    lock: Arc<RwLock<()>>,
    users: usize,
    /// Number of holders that wait for something else.
    waiting_holders: watch::Sender<usize>,
}

type Entries = Mutex<BTreeMap<u64, Entry>>;

/// Every change of the map is complete when its guard is dropped, so a panic cannot spoil it.
fn locked(entries: &Entries) -> MutexGuard<'_, BTreeMap<u64, Entry>> {
    entries.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The locks of all inodes of one file system. Clones share them.
#[derive(Clone, Default)]
pub struct InodeLocks {
    entries: Arc<Entries>,
}

/// One task that holds or awaits the lock of `ino`. The last one takes the lock away.
struct User {
    entries: Arc<Entries>,
    ino: u64,
}

impl User {
    fn wait_long(&self) -> LongWait {
        let entries = locked(&self.entries);
        let entry = entries.get(&self.ino);
        // The entry stays for as long as it has this user.
        debug_assert!(entry.is_some());
        let unknown = watch::Sender::default();
        LongWait::new(entry.map_or(&unknown, |entry| &entry.waiting_holders))
    }
}

impl Drop for User {
    fn drop(&mut self) {
        let mut entries = locked(&self.entries);
        if let Some(entry) = entries.get_mut(&self.ino) {
            debug_assert!(entry.users > 0);
            entry.users -= 1;
            if entry.users == 0 {
                entries.remove(&self.ino);
            }
        }
    }
}

/// A holder of a lock waits for something else until this is dropped.
#[must_use = "the wait is over when this is dropped"]
pub struct LongWait(watch::Sender<usize>);

impl LongWait {
    fn new(waiting_holders: &watch::Sender<usize>) -> Self {
        waiting_holders.send_modify(|count| *count += 1);
        Self(waiting_holders.clone())
    }
}

impl Drop for LongWait {
    fn drop(&mut self) {
        self.0.send_modify(|count| {
            debug_assert!(*count > 0);
            *count -= 1;
        });
    }
}

/// The lock of an inode, shared with others. It is given back when this is dropped.
#[must_use = "the lock is given back when this is dropped"]
pub struct SharedInodeLock {
    _wait: LongWait,
    // Dropped in this order, so that a lock without users is free.
    _guard: OwnedRwLockReadGuard<()>,
    user: User,
}

impl SharedInodeLock {
    /// Inode that is locked.
    #[must_use]
    pub const fn ino(&self) -> u64 {
        self.user.ino
    }
}

/// The lock of an inode, held alone. It is given back when this is dropped.
#[must_use = "the lock is given back when this is dropped"]
pub struct ExclusiveInodeLock {
    // Dropped in this order, so that a lock without users is free.
    _guard: OwnedRwLockWriteGuard<()>,
    user: User,
}

impl ExclusiveInodeLock {
    /// Inode that is locked.
    #[must_use]
    pub const fn ino(&self) -> u64 {
        self.user.ino
    }

    /// Say that the holder is about to wait for something else than this lock.
    pub fn wait_long(&self) -> LongWait {
        self.user.wait_long()
    }
}

impl InodeLocks {
    /// Lock `ino` together with others that share it.
    ///
    /// Locks are given in the order in which they were asked for, so a stream of shared holders
    /// does not keep a mutation waiting. A task that already shares the lock must therefore not
    /// ask for it again. It does not wait if the lock can be had at once, and dropping the future
    /// gives up the place in the queue.
    pub async fn shared(&self, ino: u64) -> SharedInodeLock {
        let (user, lock) = self.enter(ino);
        let guard = match Arc::clone(&lock).try_read_owned() {
            Ok(guard) => guard,
            Err(_) => lock.read_owned().await,
        };
        SharedInodeLock {
            _wait: user.wait_long(),
            _guard: guard,
            user,
        }
    }

    /// Lock `ino` alone. Waiting works as in [`InodeLocks::shared`].
    pub async fn exclusive(&self, ino: u64) -> ExclusiveInodeLock {
        let (user, lock) = self.enter(ino);
        let guard = match Arc::clone(&lock).try_write_owned() {
            Ok(guard) => guard,
            Err(_) => lock.write_owned().await,
        };
        ExclusiveInodeLock {
            _guard: guard,
            user,
        }
    }

    /// Lock `ino` together with others, or return `None` if that would have to wait.
    #[must_use]
    pub fn try_shared(&self, ino: u64) -> Option<SharedInodeLock> {
        let (user, lock) = self.enter(ino);
        let guard = lock.try_read_owned().ok()?;
        Some(SharedInodeLock {
            _wait: user.wait_long(),
            _guard: guard,
            user,
        })
    }

    /// Lock `ino` alone, or return `None` if that would have to wait.
    #[must_use]
    pub fn try_exclusive(&self, ino: u64) -> Option<ExclusiveInodeLock> {
        let (user, lock) = self.enter(ino);
        let guard = lock.try_write_owned().ok()?;
        Some(ExclusiveInodeLock {
            _guard: guard,
            user,
        })
    }

    /// Number of inodes whose lock is held or awaited.
    #[must_use]
    pub fn in_use(&self) -> usize {
        locked(&self.entries).len()
    }

    /// Number of tasks that hold the lock of `ino` or wait for it.
    #[must_use]
    pub fn users(&self, ino: u64) -> usize {
        locked(&self.entries)
            .get(&ino)
            .map_or(0, |entry| entry.users)
    }

    /// Return once a wait for the lock of `ino` can take long, because a holder waits for
    /// something else, or at once if nobody uses the lock.
    pub(crate) async fn held_long(&self, ino: u64) {
        let waiting_holders = {
            let entries = locked(&self.entries);
            entries
                .get(&ino)
                .map(|entry| entry.waiting_holders.subscribe())
        };
        if let Some(mut waiting_holders) = waiting_holders {
            // An error means that nobody uses the lock any more.
            let _ = waiting_holders.wait_for(|count| *count > 0).await;
        }
    }

    /// Count the caller among the users of the lock of `ino`, which may be new.
    fn enter(&self, ino: u64) -> (User, Arc<RwLock<()>>) {
        let mut entries = locked(&self.entries);
        let entry = entries.entry(ino).or_insert_with(|| Entry {
            lock: Arc::new(RwLock::new(())),
            users: 0,
            waiting_holders: watch::Sender::new(0),
        });
        entry.users += 1;
        assert!(entry.users > 0);
        let user = User {
            entries: Arc::clone(&self.entries),
            ino,
        };
        (user, Arc::clone(&entry.lock))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::{poll_fn, Future},
        pin::{pin, Pin},
        task::Poll,
    };

    /// Whether `future` ends when it is polled once.
    async fn ends<F: Future>(mut future: Pin<&mut F>) -> Option<F::Output> {
        poll_fn(|cx| match future.as_mut().poll(cx) {
            Poll::Ready(output) => Poll::Ready(Some(output)),
            Poll::Pending => Poll::Ready(None),
        })
        .await
    }

    #[tokio::test]
    async fn an_exclusive_lock_keeps_others_out_of_its_own_inode_only() {
        let locks = InodeLocks::default();
        let held = locks.exclusive(20).await;
        assert_eq!(held.ino(), 20);
        assert!(locks.try_shared(20).is_none());
        assert!(locks.try_exclusive(20).is_none());
        let mut waiting = pin!(locks.shared(20));
        assert!(ends(waiting.as_mut()).await.is_none());
        assert_eq!((locks.users(20), locks.users(21)), (2, 0));

        let other = locks.try_exclusive(21).unwrap();
        assert_eq!(locks.in_use(), 2);
        drop(other);
        drop(held);
        assert_eq!(ends(waiting).await.unwrap().ino(), 20);
        assert_eq!(locks.in_use(), 0);
    }

    #[tokio::test]
    async fn shared_locks_coexist_and_let_a_waiting_mutation_go_first() {
        let locks = InodeLocks::default();
        let first = locks.shared(20).await;
        let second = locks.try_shared(20).unwrap();
        let mut mutation = pin!(locks.exclusive(20));
        assert!(ends(mutation.as_mut()).await.is_none());
        let mut late = pin!(locks.shared(20));
        assert!(ends(late.as_mut()).await.is_none());
        assert!(locks.try_shared(20).is_none());

        drop(first);
        assert!(ends(mutation.as_mut()).await.is_none());
        drop(second);
        assert!(ends(late.as_mut()).await.is_none());
        let mutation = ends(mutation).await.unwrap();
        assert!(ends(late.as_mut()).await.is_none());
        drop(mutation);
        assert!(ends(late).await.is_some());
    }

    #[tokio::test]
    async fn no_lock_is_kept_without_a_user() {
        let locks = InodeLocks::default();
        for ino in 0..1_000 {
            let _held = locks.exclusive(ino).await;
            assert_eq!(locks.in_use(), 1);
        }
        assert_eq!(locks.in_use(), 0);

        let held = locks.exclusive(20).await;
        assert!(locks.try_exclusive(20).is_none());
        {
            // This one gives up while it waits.
            let mut waiting = pin!(locks.exclusive(20));
            assert!(ends(waiting.as_mut()).await.is_none());
        }
        assert_eq!(locks.in_use(), 1);
        assert!(locks.try_shared(20).is_none());
        drop(held);
        assert_eq!(locks.in_use(), 0);
        assert!(locks.try_exclusive(20).is_some());
    }

    #[tokio::test]
    async fn a_wait_is_long_only_while_a_holder_waits_for_something_else() {
        let locks = InodeLocks::default();
        assert!(
            ends(pin!(locks.held_long(20))).await.is_some(),
            "it is free"
        );
        let held = locks.exclusive(20).await;
        let mut long = pin!(locks.held_long(20));
        assert!(ends(long.as_mut()).await.is_none());
        let (first, second) = (held.wait_long(), held.wait_long());
        assert!(ends(long).await.is_some());
        drop(first);
        assert!(ends(pin!(locks.held_long(20))).await.is_some());
        drop(second);
        assert!(ends(pin!(locks.held_long(20))).await.is_none());
        drop(held);

        let shared = [locks.shared(20).await, locks.try_shared(20).unwrap()];
        assert!(ends(pin!(locks.held_long(20))).await.is_some());
        drop(shared);
        let _held = locks.exclusive(20).await;
        let mut long = pin!(locks.held_long(20));
        assert!(ends(long.as_mut()).await.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mutations_from_many_threads_take_turns() {
        let locks = InodeLocks::default();
        let turns = Arc::new(Mutex::new(0_u32));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let (locks, turns) = (locks.clone(), Arc::clone(&turns));
            tasks.spawn(async move {
                for _ in 0..200 {
                    let _held = locks.exclusive(20).await;
                    let before = *turns.lock().unwrap();
                    tokio::task::yield_now().await;
                    *turns.lock().unwrap() = before + 1;
                }
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.unwrap();
        }
        assert_eq!(*turns.lock().unwrap(), 1_600);
        assert_eq!(locks.in_use(), 0);
    }
}
