//! The place of the local store, as requests see it.

use super::attach::daemon_is_stopping;
use super::place::Place;
use super::{Setting, SpaceDaemon, SpaceState, StoreDir, Wish};
use crate::local_store::Settled;
use space_core::{
    model::{SpaceIpcResponse, StorePlaceState},
    Result, SpaceError,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};
use tracing::warn;

impl SpaceDaemon {
    /// Run `work` on the local store's directory, on a thread that a volume may hold up.
    pub(super) async fn beside<T: Send + 'static>(
        &self,
        work: impl FnOnce(&StoreDir) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let dir = self.store_dir.clone();
        let worked = tokio::task::spawn_blocking(move || work(&dir)).await;
        worked.map_err(|err| SpaceError::Io(io::Error::other(err)))?
    }

    /// The place, for a reply.
    pub(super) fn shown_place(&self) -> String {
        self.store_dir.place().display().to_string()
    }

    /// Decide which place counts. Nothing is changed while the store is open.
    async fn settle(&self, setting: Setting<PathBuf>) -> Result<Settled> {
        let state = self.state.lock().await;
        if state.ended || state.closing {
            return Err(daemon_is_stopping());
        }
        let is_open = !matches!(state.space, SpaceState::Detached);
        // In this order everywhere. Whoever opens the store afterwards waits for this.
        let _alone = self.placing.lock().await;
        drop(state);
        self.beside(move |dir| {
            let setting = match &setting {
                Setting::Unknown => Setting::Unknown,
                Setting::Is(dir) => Setting::Is(dir.as_deref()),
            };
            dir.settle(Wish { setting, is_open })
        })
        .await
    }

    /// Compare `dir`, the setting of this host, with the record, and use the place that it names
    /// if no store has to be moved for that.
    pub(super) async fn handle_use_store_dir(
        &self,
        dir: Option<PathBuf>,
    ) -> Result<SpaceIpcResponse> {
        let _alone = self.attaching.lock().await;
        let settled = self.settle(Setting::Is(dir)).await?;
        let shown = |place: &Path| place.display().to_string();
        Ok(SpaceIpcResponse::StorePlace {
            state: if settled.agrees() {
                StorePlaceState::Ready
            } else {
                StorePlaceState::Differs
            },
            store_dir: shown(&settled.place),
            configured_store_dir: shown(&settled.configured),
            has_store: settled.has_store,
            was_recorded: settled.was_recorded,
            taken_over: settled.taken_over,
            volume: settled.volume,
        })
    }

    /// Get the place ready for an attach, which goes by the record alone, and refuse a mount that
    /// would hide the store.
    pub(super) async fn settle_for_attach(&self, wanted: &Place) -> Result<()> {
        if self.is_tidying.load(Ordering::SeqCst) {
            return Err(SpaceError::Io(io::Error::other(
                "what is left of an old local store is still being deleted; repeat the command in \
                 a moment",
            )));
        }
        if matches!(self.state.lock().await.space, SpaceState::Detached) {
            let _alone = self.attaching.lock().await;
            self.settle(Setting::Unknown).await?;
        }
        match wanted {
            Place::At(mountpoint) => self.check_mountpoint(mountpoint),
            // The mount itself checks the directory that it chooses.
            Place::Usual | Place::Nowhere => Ok(()),
        }
    }

    /// Fail if a mount at `mountpoint` would hide the store, or would be inside its place.
    pub(super) fn check_mountpoint(&self, mountpoint: &Path) -> Result<()> {
        let place = self.store_dir.place();
        let hides = |place: &Path| mountpoint.starts_with(place) || place.starts_with(mountpoint);
        if !hides(&place) && !hides(&self.store_dir.resolved_place()) {
            return Ok(());
        }
        Err(SpaceError::Validation {
            reason: format!(
                "'{}' cannot be the mountpoint, because the local store of the Space is at '{}'",
                mountpoint.display(),
                place.display()
            ),
        })
    }

    /// Delete what an interrupted change of the place has left. An attach is refused until that
    /// is done, and `use-store-dir` waits.
    pub fn tidy_place(self: &Arc<Self>) {
        if !self.store_dir.has_leftover() {
            return;
        }
        self.is_tidying.store(true, Ordering::SeqCst);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let _alone = this.attaching.lock().await;
            let _placing = this.placing.lock().await;
            // Whoever opens the store does this again, and is refused if it fails.
            if let Err(err) = this.beside(StoreDir::tidy).await {
                warn!(error = %err, "what is left of an old local store was not deleted");
            }
            this.is_tidying.store(false, Ordering::SeqCst);
        });
    }
}
