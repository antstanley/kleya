//! Requests about host files, and the moments at which they are deleted.

use super::{state::AttachedSpace, SpaceDaemon};
use crate::{
    host_files::{HostFiles, Left},
    limits::{
        HOST_FILES_CREATE_TIMEOUT, HOST_FILES_ENV_ATTEMPTS_MAX, HOST_FILES_LAST_WAIT,
        HOST_FILES_STATUS_SLACK, HOST_FILES_UNMOUNT_WAIT,
    },
};
use space_core::{
    limits::{HOST_FILES_COUNT_TIMEOUT_MS, HOST_FILES_ERROR_CHARS_MAX},
    model::{
        HostFilesPlace, HostFilesStatus, HostFilesTool, SpaceId, SpaceIpcResponse, WorkspaceName,
    },
    Result, SpaceError,
};
use std::{
    collections::BTreeSet,
    io,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::timeout;
use tracing::warn;

const COUNT_LIMIT: Duration = Duration::from_millis(HOST_FILES_COUNT_TIMEOUT_MS);

/// A workspace whose programs may have host files.
#[derive(Debug, PartialEq, Eq)]
struct Holder {
    space: SpaceId,
    /// Of its lease. A workspace that was given up and attached again has a later one.
    epoch: u64,
    tools: BTreeSet<HostFilesTool>,
}

/// Whether there is time to go on with adding up sizes.
fn may_count(elapsed: Duration) -> bool {
    elapsed < COUNT_LIMIT
}

/// The reason why no host files can be used, as short as an answer may have it.
fn short(why: &io::Error) -> String {
    let why = why.to_string();
    if why.is_empty() {
        return "unknown error".into();
    }
    why.chars().take(HOST_FILES_ERROR_CHARS_MAX).collect()
}

fn unusable(why: &io::Error) -> HostFilesPlace {
    HostFilesPlace {
        path: None,
        created: false,
        error: Some(short(why)),
        tools: BTreeSet::new(),
    }
}

impl AttachedSpace {
    /// `None` unless `workspace` is mounted here, and programs may change it.
    fn holder_of(&self, workspace: &WorkspaceName) -> Option<Holder> {
        let active = self.leases.get(workspace)?;
        let is_held = !active.is_superseded && self.check_permitted(workspace).is_ok();
        if !is_held || self.mounted_at().is_none() {
            return None;
        }
        let config = self.config.host_files.as_ref();
        let is_on = |tool: &HostFilesTool| config.is_none_or(|it| !it.disabled.contains(tool));
        Some(Holder {
            space: self.config.space_id,
            epoch: active.held.lease().epoch,
            tools: HostFilesTool::ALL.into_iter().filter(is_on).collect(),
        })
    }
}

impl SpaceDaemon {
    /// Run `work` on a thread that a volume may hold up.
    async fn on_host_files<T: Send + 'static>(
        &self,
        limit: Duration,
        work: impl FnOnce(&HostFiles) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let host_files = Arc::clone(&self.host_files);
        let working = tokio::task::spawn_blocking(move || work(&host_files));
        match timeout(limit, working).await {
            Ok(worked) => worked.map_err(io::Error::other)?,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the disk has not answered within {} s", limit.as_secs()),
            )),
        }
    }

    async fn holder_of(&self, workspace: &WorkspaceName) -> Option<Holder> {
        let attached = self.lock_attached().await.ok()?;
        attached.holder_of(workspace)
    }

    /// The directory of `workspace`, created if there is none. `None` if this host does not hold
    /// the workspace, or has not mounted it.
    ///
    /// The state is not locked while the disk works. So the workspace can be given up meanwhile,
    /// and what was created is then deleted again.
    pub(super) async fn host_files_for(&self, workspace: &WorkspaceName) -> Option<HostFilesPlace> {
        let mut holder = self.holder_of(workspace).await?;
        let mut is_new = false;
        for _ in 0..HOST_FILES_ENV_ATTEMPTS_MAX {
            let (space, name) = (holder.space, workspace.clone());
            let creating = self.on_host_files(HOST_FILES_CREATE_TIMEOUT, move |host_files| {
                host_files.create(space, &name)
            });
            let (path, created) = match creating.await {
                Ok(created) => created,
                Err(err) => return Some(unusable(&err)),
            };
            is_new |= created;
            let before = std::mem::replace(
                &mut holder,
                match self.holder_of(workspace).await {
                    Some(after) => after,
                    None => {
                        self.host_files.give_up(space, Some(workspace));
                        return None;
                    }
                },
            );
            if holder == before {
                return Some(self.place(path, is_new, holder.tools));
            }
        }
        let changes = io::Error::other("the workspace changes hands; repeat the command");
        Some(unusable(&changes))
    }

    fn place(
        &self,
        path: PathBuf,
        created: bool,
        tools: BTreeSet<HostFilesTool>,
    ) -> HostFilesPlace {
        match path.into_os_string().into_string() {
            Ok(path) => HostFilesPlace {
                path: Some(path),
                created,
                error: None,
                tools,
            },
            Err(_) => unusable(&io::Error::other("the path of the directory is not UTF-8")),
        }
    }

    /// Delete the host files of every workspace on this host.
    pub(super) async fn handle_clean_host_files(&self) -> Result<SpaceIpcResponse> {
        let host_files = Arc::clone(&self.host_files);
        let cleaning = tokio::task::spawn_blocking(move || {
            host_files.doom_all();
            host_files.delete()
        });
        let left = cleaning.await.map_err(io::Error::other)?;
        match left.into_iter().next() {
            None => Ok(SpaceIpcResponse::Ok),
            Some(Left { dir, why, .. }) => Err(SpaceError::Io(io::Error::other(format!(
                "host files are left in '{}': {why}",
                dir.display()
            )))),
        }
    }

    /// Add to the status what each workspace takes outside the mount. Without an answer from the
    /// disk in time, it says nothing about that.
    pub(super) async fn add_host_files(&self, mut status: SpaceIpcResponse) -> SpaceIpcResponse {
        if let SpaceIpcResponse::Status {
            space_id,
            host_files,
            ..
        } = &mut status
        {
            let space = *space_id;
            let limit = COUNT_LIMIT + HOST_FILES_STATUS_SLACK;
            let counting = self.on_host_files(limit, move |host_files| {
                let since = Instant::now();
                host_files.status(space, &mut || may_count(since.elapsed()))
            });
            let counted: io::Result<Vec<HostFilesStatus>> = counting.await;
            match counted {
                Ok(counted) => *host_files = counted,
                Err(err) => warn!(error = %err, "the size of the host files is not known"),
            }
        }
        status
    }

    /// Delete what an earlier daemon of the Space has left, without holding anything up.
    pub(crate) fn delete_earlier_host_files(&self) {
        let host_files = Arc::clone(&self.host_files);
        tokio::task::spawn_blocking(move || {
            host_files.doom_earlier();
            host_files.delete();
        });
    }

    /// Delete the host files of a Space that has ended here. Returns the directory in which some
    /// are left, if that is known in time. Otherwise the daemon goes on while it ends.
    pub(super) async fn delete_after_unmount(&self) -> Option<String> {
        let deleting = self.on_host_files(HOST_FILES_UNMOUNT_WAIT, |it| Ok(it.delete()));
        let left = deleting.await.ok()?;
        let left = left.into_iter().find(|left| !left.is_in_use)?;
        left.dir.into_os_string().into_string().ok()
    }

    /// Let the next daemon use the directory of the Space. What is to be deleted has another name
    /// by then.
    pub(crate) async fn release_host_files(&self) {
        let releasing = self.on_host_files(HOST_FILES_CREATE_TIMEOUT, |host_files| {
            host_files.release();
            Ok(())
        });
        if let Err(err) = releasing.await {
            warn!(error = %err, "host files are left for the next start");
        }
    }

    /// The last act of a daemon: delete what programs have written since the Space ended.
    pub(crate) async fn delete_last_host_files(&self) {
        let deleting = self.on_host_files(HOST_FILES_LAST_WAIT, |it| Ok(it.delete()));
        if let Err(err) = deleting.await {
            warn!(error = %err, "host files are left for the next start");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_added_up_until_the_limit() {
        let step = Duration::from_millis(1);
        assert!(may_count(COUNT_LIMIT - step));
        assert!(!may_count(COUNT_LIMIT));
        assert!(!may_count(COUNT_LIMIT + step));
    }

    #[test]
    fn a_reason_fits_into_an_answer() {
        for chars in [
            HOST_FILES_ERROR_CHARS_MAX - 1,
            HOST_FILES_ERROR_CHARS_MAX,
            HOST_FILES_ERROR_CHARS_MAX + 1,
        ] {
            let place = unusable(&io::Error::other("\u{e9}".repeat(chars)));
            place.validate().unwrap();
            let kept = place.error.unwrap().chars().count();
            assert_eq!(kept, chars.min(HOST_FILES_ERROR_CHARS_MAX));
        }
        unusable(&io::Error::other("")).validate().unwrap();
    }
}
