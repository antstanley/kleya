//! The place of the local store, as requests see it.

use super::attach::daemon_is_stopping;
use super::place::Place;
use super::{ActiveLease, Setting, SpaceDaemon, SpaceState, StoreDir, Wish};
use crate::{local_store::Settled, store_move::Move};
use kleya_ipc::{is_system_runtime_dir, store_place::quoted};
use space_core::{
    model::{LeaseMode, SiteLabel, SpaceIpcResponse, StorePlaceState, WorkspaceName},
    Result, SpaceError,
};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};
use tracing::warn;

type Leases = BTreeMap<WorkspaceName, ActiveLease>;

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
    pub(crate) fn shown_place(&self) -> String {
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
        dir: Option<String>,
    ) -> Result<SpaceIpcResponse> {
        let _alone = self.attaching.lock().await;
        let settled = self.settle(Setting::Is(dir.map(PathBuf::from))).await?;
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

    /// Move the store, unless this daemon has it open. Nobody else changes the store or its place
    /// meanwhile.
    pub(crate) async fn carry_out_move(&self, begun: Arc<Move>) -> Result<()> {
        // In this order everywhere.
        let _attaching = self.attaching.lock().await;
        let _teardown = self.teardown.lock().await;
        if let Some(reason) = self.why_store_is_open().await? {
            let settled = self.settle(Setting::Is(begun.dir.clone())).await?;
            if settled.agrees() {
                return Ok(());
            }
            return Err(SpaceError::Validation { reason });
        }
        let _placing = self.placing.lock().await;
        self.beside(move |store| store.transfer(begun.dir.as_deref(), &begun.progress))
            .await
    }

    /// `None` unless this daemon has the store open. Otherwise how to unmount the Space, move the
    /// store and mount the Space again as it was.
    async fn why_store_is_open(&self) -> Result<Option<String>> {
        let state = self.state.lock().await;
        if state.ended || state.closing {
            return Err(daemon_is_stopping());
        }
        let (how, mountpoint, lease_mode, site) = match &state.space {
            SpaceState::Detached => return Ok(None),
            SpaceState::Attached(space) if space.copied_to().is_some() => {
                let site = space.grant.site.as_ref();
                let options = mount_options(space.copied_to().as_deref(), space.lease_mode, site);
                return Ok(Some(self.why_copy_is_open(
                    "a local copy",
                    &space.leases,
                    &options,
                )));
            }
            // Only a local copy can go on with files that are left. They stay where they are.
            SpaceState::Suspended(space) if self.has_copy_files() => {
                let copied_to = self.copy_record()?.map(|record| record.path);
                let options = mount_options(copied_to.as_deref(), space.lease_mode, None);
                let how = "suspended, and files of its local copy are left";
                return Ok(Some(self.why_copy_is_open(how, &space.leases, &options)));
            }
            SpaceState::Attached(space) => (
                if space.mountpoint.is_some() {
                    "mounted"
                } else {
                    "attached"
                },
                space.mountpoint.as_deref(),
                space.lease_mode,
                space.grant.site.as_ref(),
            ),
            SpaceState::Suspended(space) => (
                "suspended",
                space.mountpoint.as_deref(),
                space.lease_mode,
                None,
            ),
        };
        // Only an attach from another machine goes without a mount.
        let again = if is_system_runtime_dir(&self.options.run_dir) || mountpoint.is_none() {
            let headless = if mountpoint.is_none() {
                " --no-mount"
            } else {
                ""
            };
            self.attach_again(headless)
        } else {
            let options = mount_options(mountpoint, lease_mode, site);
            format!("  kleya space mount {}{options}", self.options.space)
        };
        Ok(Some(self.how_to_move(how, &again)))
    }

    /// The same for a Space that is a local copy, or was one. `options` are those of its last mount.
    fn why_copy_is_open(&self, how: &str, leases: &Leases, options: &str) -> String {
        // Whoever has a copy by `kleya space mount` holds the workspace that it names.
        let again = match leases.keys().next() {
            Some(workspace) if !is_system_runtime_dir(&self.options.run_dir) => {
                let space = &self.options.space;
                format!("  kleya space mount {space} --copy --ws {workspace}{options}")
            }
            _ => self.attach_again(" --copy"),
        };
        self.how_to_move(how, &again)
    }

    fn attach_again(&self, option: &str) -> String {
        format!(
            "and on the machine that controls this Node, repeat the `kleya space attach \
             {}{option}` command with all options that it had, each --ws among them",
            self.options.space
        )
    }

    fn how_to_move(&self, how: &str, again: &str) -> String {
        let space = &self.options.space;
        format!(
            "space '{space}' is {how}. Its local store can be moved once it is unmounted. No edit \
             is lost by that:\n  kleya space unmount {space} --offline\n  kleya space store move \
             {space}\n{again}"
        )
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
            // The mount itself checks the directory that it chooses, and so does a copy.
            Place::Usual | Place::Nowhere | Place::CopiedTo(_) => Ok(()),
        }
    }

    /// Fail if a mount at `mountpoint` would hide the store, or would be inside its place.
    pub(super) fn check_mountpoint(&self, mountpoint: &Path) -> Result<()> {
        self.check_apart(mountpoint, "be the mountpoint")
    }

    /// Fail if `dir`, which is to play `role`, has the place of the store or is inside it.
    pub(super) fn check_apart(&self, dir: &Path, role: &str) -> Result<()> {
        let place = self.store_dir.place();
        let hides = |place: &Path| dir.starts_with(place) || place.starts_with(dir);
        if !hides(&place) && !hides(&self.store_dir.resolved_place()) {
            return Ok(());
        }
        Err(SpaceError::Validation {
            reason: format!(
                "'{}' cannot {role}, because the local store of the Space is at '{}'",
                dir.display(),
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

/// The options of the last mount, for a shell. The workspaces are in the store.
fn mount_options(
    mountpoint: Option<&Path>,
    lease_mode: Option<LeaseMode>,
    site: Option<&SiteLabel>,
) -> String {
    let mountpoint = mountpoint.map(|path| format!(" --mountpoint {}", quoted(path)));
    let lease_mode = lease_mode.map(|mode| match mode {
        LeaseMode::Optimistic => " --lease-mode optimistic".to_owned(),
        LeaseMode::Strict => " --lease-mode strict".to_owned(),
    });
    let site = site.map(|site| format!(" --site {site}"));
    let options = [mountpoint, lease_mode, site];
    options.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_mounts_a_space_as_it_was() {
        let site = SiteLabel::new("home").unwrap();
        let mountpoint = Path::new("/Users/me/my 'own'");
        assert_eq!(
            mount_options(Some(mountpoint), Some(LeaseMode::Strict), Some(&site)),
            r" --mountpoint '/Users/me/my '\''own'\''' --lease-mode strict --site home"
        );
        assert_eq!(mount_options(None, None, None), "");
    }
}
