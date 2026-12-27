//! Which restores of quarantines are under way, and how far each is.

use space_core::{
    model::{QuarantineId, RestoreState, SpaceIpcResponse, WorkspaceName},
    Result, SpaceError,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc, Mutex, MutexGuard, PoisonError,
    },
};

/// How far one restore is.
#[derive(Debug, Default)]
pub(crate) struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    is_storing: AtomicBool,
}

impl Progress {
    /// Note that `bytes` more are to be copied.
    pub(crate) fn expect(&self, bytes: u64) {
        self.total.fetch_add(bytes, Relaxed);
    }

    /// Note that `bytes` were copied, or are not there and need not be waited for.
    pub(crate) fn advance(&self, bytes: u64) {
        self.done.fetch_add(bytes, Relaxed);
    }

    /// Note that nothing is left but to store the workspace.
    pub(crate) fn begin_storing(&self) {
        self.is_storing.store(true, Relaxed);
    }

    fn answer(&self) -> SpaceIpcResponse {
        let total_bytes = self.total.load(Relaxed);
        let state = match (self.is_storing.load(Relaxed), total_bytes) {
            (true, _) => RestoreState::Storing,
            (false, 0) => RestoreState::Reading,
            (false, _) => RestoreState::Copying,
        };
        SpaceIpcResponse::RestoreProgress {
            state,
            // More can have been expected and copied since the total was read.
            done_bytes: self.done.load(Relaxed).min(total_bytes),
            total_bytes,
        }
    }
}

type Key = (QuarantineId, WorkspaceName);

/// The restores of a daemon.
#[derive(Debug, Default)]
pub(crate) struct Restores(Mutex<BTreeMap<Key, Arc<Progress>>>);

impl Restores {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<Key, Arc<Progress>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note that a restore begins. If the same one is under way, the later one is shown.
    pub(crate) fn begin(&self, id: &QuarantineId, workspace: &WorkspaceName) -> Running<'_> {
        let key = (id.clone(), workspace.clone());
        let progress = Arc::new(Progress::default());
        self.lock().insert(key.clone(), Arc::clone(&progress));
        Running {
            all: self,
            key,
            progress,
        }
    }

    /// Say how far a restore is.
    pub(crate) fn progress(
        &self,
        id: QuarantineId,
        workspace: WorkspaceName,
    ) -> Result<SpaceIpcResponse> {
        let not_found = SpaceError::NotFound {
            key: format!("restore of quarantine {id} to workspace '{workspace}'"),
        };
        let all = self.lock();
        let progress = all.get(&(id, workspace));
        progress.map(|it| it.answer()).ok_or(not_found)
    }
}

/// A restore that is under way for as long as this exists.
#[derive(Debug)]
pub(crate) struct Running<'a> {
    all: &'a Restores,
    key: Key,
    progress: Arc<Progress>,
}

impl Running<'_> {
    pub(crate) const fn progress(&self) -> &Arc<Progress> {
        &self.progress
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut all = self.all.lock();
        let shown = all.get(&self.key);
        if shown.is_some_and(|shown| Arc::ptr_eq(shown, &self.progress)) {
            all.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::model::IrohEndpointId;

    fn key() -> Key {
        let id = QuarantineId {
            name: "main@epoch-3".parse().unwrap(),
            host: IrohEndpointId::from_bytes([7; 32]),
        };
        (id, WorkspaceName::new("main").unwrap())
    }

    fn ask(all: &Restores) -> Option<(RestoreState, u64, u64)> {
        let (id, workspace) = key();
        let answer = all.progress(id, workspace).ok()?;
        answer.validate().unwrap();
        match answer {
            SpaceIpcResponse::RestoreProgress {
                state,
                done_bytes,
                total_bytes,
            } => Some((state, done_bytes, total_bytes)),
            other => panic!("expected progress, got {other:?}"),
        }
    }

    #[test]
    fn a_restore_is_shown_from_its_beginning_to_its_end() {
        let all = Restores::default();
        assert_eq!(ask(&all), None);
        let (id, workspace) = key();
        let running = all.begin(&id, &workspace);
        assert_eq!(ask(&all), Some((RestoreState::Reading, 0, 0)));
        running.progress().expect(10);
        running.progress().advance(4);
        assert_eq!(ask(&all), Some((RestoreState::Copying, 4, 10)));
        running.progress().advance(7);
        assert_eq!(ask(&all), Some((RestoreState::Copying, 10, 10)));
        running.progress().begin_storing();
        assert_eq!(ask(&all), Some((RestoreState::Storing, 10, 10)));

        // Of two at the same time, the end of the earlier one does not hide the later one.
        let later = all.begin(&id, &workspace);
        drop(running);
        assert_eq!(ask(&all), Some((RestoreState::Reading, 0, 0)));
        drop(later);
        assert_eq!(ask(&all), None);
    }
}
