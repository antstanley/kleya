//! Requests about host files, and the moments at which they are deleted.

use super::{state::AttachedSpace, SpaceDaemon};
use crate::{
    host_files::{HostFiles, Left},
    limits::{
        HOST_FILES_ANSWER_LIMIT, HOST_FILES_CREATE_TIMEOUT, HOST_FILES_ENV_ATTEMPTS_MAX,
        HOST_FILES_LAST_WAIT, HOST_FILES_STATUS_SLACK, HOST_FILES_UNMOUNT_WAIT,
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
use tokio::{sync::Semaphore, time::timeout};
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

/// The answer for a directory that can be used.
fn place(path: PathBuf, created: bool, tools: BTreeSet<HostFilesTool>) -> HostFilesPlace {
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

/// Whether there is time to go on with adding up sizes.
fn may_count(elapsed: Duration) -> bool {
    elapsed < COUNT_LIMIT
}

/// How long the answer to an unmount that began `elapsed` ago waits for the deletion.
fn unmount_wait(elapsed: Duration) -> Duration {
    HOST_FILES_UNMOUNT_WAIT.min(HOST_FILES_ANSWER_LIMIT.saturating_sub(elapsed))
}

fn too_slow(limit: Duration) -> io::Error {
    let why = format!("the disk has not answered within {} s", limit.as_secs());
    io::Error::new(io::ErrorKind::TimedOut, why)
}

/// Run `work` on a thread of its own as soon as one of `turns` is free, which it then has until
/// it ends. Waits for at most `limit` in all.
async fn in_turn<T: Send + 'static>(
    turns: Arc<Semaphore>,
    limit: Duration,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let working = async {
        let turn = turns.acquire_owned().await.map_err(io::Error::other)?;
        let working = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            work()
        });
        working.await.map_err(io::Error::other)?
    };
    let worked = timeout(limit, working).await;
    worked.unwrap_or_else(|_| Err(too_slow(limit)))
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
    /// Run `work` of a request on a thread that a volume may hold up.
    async fn ask_host_files<T: Send + 'static>(
        &self,
        limit: Duration,
        work: impl FnOnce(&HostFiles) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let host_files = Arc::clone(&self.host_files);
        let turns = Arc::clone(&host_files.turns);
        in_turn(turns, limit, move || work(&host_files)).await
    }

    /// The same for what a daemon does once, which waits for no request.
    async fn on_host_files<T: Send + 'static>(
        &self,
        limit: Duration,
        work: impl FnOnce(&HostFiles) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let host_files = Arc::clone(&self.host_files);
        let working = tokio::task::spawn_blocking(move || work(&host_files));
        match timeout(limit, working).await {
            Ok(worked) => worked.map_err(io::Error::other)?,
            Err(_) => Err(too_slow(limit)),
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
            let creating = self.ask_host_files(HOST_FILES_CREATE_TIMEOUT, move |host_files| {
                host_files.create(space, &name)
            });
            let (path, created) = match creating.await {
                Ok(created) => created,
                Err(err) => return Some(unusable(&err)),
            };
            is_new |= created;
            let Some(after) = self.holder_of(workspace).await else {
                self.host_files.give_up(space, Some(workspace));
                return None;
            };
            if after == holder {
                return Some(place(path, is_new, holder.tools));
            }
            holder = after;
        }
        let changes = io::Error::other("the workspace changes hands; repeat the command");
        Some(unusable(&changes))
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

    pub(super) async fn handle_status_with_host_files(&self) -> Result<SpaceIpcResponse> {
        let status = self.handle_status().await?;
        Ok(self.add_host_files(status).await)
    }

    /// Add to the status what each workspace takes outside the mount. Without an answer from the
    /// disk in time, it says nothing about that.
    async fn add_host_files(&self, mut status: SpaceIpcResponse) -> SpaceIpcResponse {
        if let SpaceIpcResponse::Status {
            space_id,
            host_files,
            ..
        } = &mut status
        {
            let space = *space_id;
            let limit = COUNT_LIMIT + HOST_FILES_STATUS_SLACK;
            let counting = self.ask_host_files(limit, move |host_files| {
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

    /// Delete the host files of a Space that has ended here, by an unmount that began at `since`.
    /// Returns the directory in which some are left, if that is known in time. Otherwise the
    /// daemon goes on while it ends.
    pub(super) async fn delete_after_unmount(&self, since: Instant) -> Option<String> {
        let deleting = self.on_host_files(unmount_wait(since.elapsed()), |it| Ok(it.delete()));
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
    use crate::limits::HOST_FILES_TURNS_MAX;

    #[test]
    fn sizes_are_added_up_until_the_limit() {
        let at = |ms: u64| may_count(Duration::from_millis(ms));
        let limit = HOST_FILES_COUNT_TIMEOUT_MS;
        assert!(at(limit - 1));
        assert!(!at(limit));
        assert!(!at(limit + 1));
    }

    #[test]
    fn a_slow_unmount_waits_less_for_the_deletion() {
        let ms = |time: Duration| u64::try_from(time.as_millis()).unwrap();
        let (wait, limit) = (ms(HOST_FILES_UNMOUNT_WAIT), ms(HOST_FILES_ANSWER_LIMIT));
        for (elapsed, left) in [
            (0, wait),
            (limit - wait, wait),
            (limit - wait + 1, wait - 1),
            (limit - 1, 1),
            (limit, 0),
            (limit + 1, 0),
        ] {
            assert_eq!(ms(unmount_wait(Duration::from_millis(elapsed))), left);
        }
    }

    #[tokio::test]
    async fn a_disk_that_hangs_holds_up_only_so_many_threads() {
        let turns = Arc::new(Semaphore::new(HOST_FILES_TURNS_MAX));
        let limit = Duration::from_millis(50);
        let ask = |work: Box<dyn FnOnce() + Send>| {
            in_turn(Arc::clone(&turns), limit, move || {
                work();
                Ok(())
            })
        };
        let (ended, hangs) = std::sync::mpsc::channel::<()>();
        let hangs = Arc::new(std::sync::Mutex::new(hangs));
        for asked in 1..=HOST_FILES_TURNS_MAX + 1 {
            let (begun, has_begun) = std::sync::mpsc::channel();
            let hangs = Arc::clone(&hangs);
            let late = ask(Box::new(move || {
                begun.send(()).unwrap();
                let _ = hangs.lock().unwrap().recv();
            }));
            assert_eq!(late.await.unwrap_err().kind(), io::ErrorKind::TimedOut);
            // The work that got no turn is gone, and with it the sender.
            let is_started = has_begun.recv_timeout(Duration::from_secs(20)).is_ok();
            assert_eq!(is_started, asked <= HOST_FILES_TURNS_MAX, "{asked}");
        }
        drop(ended);
        // Each thread gives its turn back.
        let all = u32::try_from(HOST_FILES_TURNS_MAX).unwrap();
        let _all = turns.acquire_many(all).await.unwrap();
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
