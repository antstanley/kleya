//! Writing back what programs have written, and telling who asked for it what was refused.
//!
//! The system says only that something was refused, and says it once. The server knows the files,
//! so they make a command fail, as "Refused writes" in `05-loopback-nfs-and-recovery.md` specifies.

use super::teardown::UNMOUNT_LIMIT;
use super::SpaceDaemon;
use crate::os_mount::{OsMounts, WrittenBack};
use space_core::{
    model::{count_files, RefusedWrites, SpaceName, WorkspaceName},
    Result, SpaceError,
};
use space_nfs::{limits::OS_UNMOUNT_TIMEOUT_SECONDS, SpaceVfs};
use std::{io, path::PathBuf, sync::Arc};
use tokio::time::timeout;
use tracing::warn;

/// Where the system has a Space, and what answers it there.
#[derive(Clone)]
pub(crate) struct Mount {
    pub(crate) at: PathBuf,
    pub(crate) vfs: Arc<SpaceVfs>,
}

/// How the system has written back. Everything has got an answer by then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sent {
    /// The server knows of everything that was refused.
    Known,
    /// The system says that something was refused, and the server has refused nothing.
    Unseen,
}

impl Mount {
    /// Have the system send what programs have written, and find out whether the server knows of
    /// everything that was refused.
    pub(super) async fn write_back(&self, os_mounts: &dyn OsMounts) -> Result<Sent> {
        let refused = self.vfs.refused_files();
        // Another one can ask at the same time, and Linux tells both.
        let explained = refused.explained();
        let written = os_mounts.write_back(&self.at).await?;
        if written == WrittenBack::PartlyRefused && !refused.explains(explained) {
            warn!("the system reports a refused write that kleya-spaced has not seen");
            return Ok(Sent::Unseen);
        }
        Ok(Sent::Known)
    }
}

/// What a command was about to do with a workspace, or with the whole Space.
#[derive(Debug, Clone, Copy)]
pub(super) enum Asked<'a> {
    Flush(&'a WorkspaceName),
    Release(&'a WorkspaceName),
    Restore(&'a WorkspaceName),
    Unmount,
}

impl<'a> Asked<'a> {
    const fn workspace(self) -> Option<&'a WorkspaceName> {
        match self {
            Self::Flush(workspace) | Self::Release(workspace) | Self::Restore(workspace) => {
                Some(workspace)
            }
            Self::Unmount => None,
        }
    }

    /// What has become of everything else.
    const fn rest(self) -> &'static str {
        match self {
            Self::Flush(_) => "Everything else is stored",
            Self::Release(_) => "Nothing was released",
            Self::Restore(_) => "Nothing was restored",
            Self::Unmount => "Nothing was unmounted",
        }
    }

    /// Name the files in a message for people.
    fn complaint(self, space: &SpaceName, refused: &RefusedWrites) -> String {
        assert!(!refused.is_empty());
        let mut whose = format!("space '{space}'");
        let mut root = String::new();
        if let Some(workspace) = self.workspace() {
            let below = format!("ws/{workspace}/");
            // Nothing says whether files that are only counted are in the workspace.
            let is_known = refused.left_out == 0;
            if is_known && refused.writes.iter().all(|it| it.path.starts_with(&below)) {
                (whose, root) = (format!("workspace '{workspace}'"), below);
            }
        }
        let named = refused.named(|write| &write.path[root.len()..]);
        let (lack, these, them) = match refused.count() {
            1 => ("lacks", "this file", "it"),
            _ => ("lack", "these files", "them"),
        };
        format!(
            "{} of {whose} {lack} something that programs have written: {named}. {}. Look at \
             {these}, write {them} again and repeat the command",
            count_files(refused.count()),
            self.rest(),
        )
    }
}

fn failed(reason: String) -> SpaceError {
    SpaceError::Io(io::Error::other(reason))
}

impl SpaceDaemon {
    /// Have the system send what programs have written, for the daemon itself. That tells nobody
    /// what was refused, so a command still finds it.
    ///
    /// Only what may not have been sent yet is a failure: the system does not send again what was
    /// refused.
    pub(super) async fn try_write_back(&self, mount: &Mount) -> Result<Sent> {
        let sent = mount.write_back(&*self.options.os_mounts);
        let sent = timeout(UNMOUNT_LIMIT, sent).await;
        sent.map_err(|_| {
            SpaceError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the mount was not written back within {OS_UNMOUNT_TIMEOUT_SECONDS} s"),
            ))
        })?
    }

    /// The same for a command, if there is a mount. Fails if something is missing of which no file
    /// is known. For files that are known, [`SpaceDaemon::report_refused`] comes next.
    pub(super) async fn write_back(&self, mount: Option<&Mount>) -> Result<()> {
        let Some(mount) = mount else { return Ok(()) };
        let sent = self.try_write_back(mount).await?;
        Self::check_sent(mount, sent)
    }

    pub(super) fn check_sent(mount: &Mount, sent: Sent) -> Result<()> {
        // If a sync has failed, that is the reason, and it is about every file.
        mount.vfs.store().check()?;
        match sent {
            Sent::Known => Ok(()),
            Sent::Unseen => Err(failed(
                "the system reports a write that was refused and that kleya-spaced has not seen, \
                 so some of what programs have written is not stored. Compare the files that were \
                 written last, and repeat the command"
                    .into(),
            )),
        }
    }

    /// Fail for files that lack a refused write and that no command has reported yet. The next
    /// command does not fail for them any more.
    pub(super) fn report_refused(&self, mount: Option<&Mount>, asked: Asked<'_>) -> Result<()> {
        let Some(Mount { vfs, .. }) = mount else {
            return Ok(());
        };
        let unreported = vfs.unreported_writes(asked.workspace());
        if unreported.files.is_empty() {
            return Ok(());
        }
        let complaint = asked.complaint(&self.options.space, &unreported.files);
        vfs.mark_reported(&unreported);
        Err(failed(complaint))
    }

    /// Write back for a command that must not begin while something is missing.
    pub(super) async fn write_back_for(
        &self,
        mount: Option<&Mount>,
        asked: Asked<'_>,
    ) -> Result<()> {
        self.write_back(mount).await?;
        self.report_refused(mount, asked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::model::{RefusedWrite, RefusedWriteReason};

    fn refused(paths: &[&str], left_out: u64) -> RefusedWrites {
        let write = |path: &&str| RefusedWrite {
            path: (*path).into(),
            workspace: None,
            reason: RefusedWriteReason::NoSpace,
            count: 1,
            first_at: 1,
            last_at: 1,
        };
        RefusedWrites {
            writes: paths.iter().map(write).collect(),
            left_out,
        }
    }

    #[test]
    fn a_complaint_names_the_files_and_what_has_become_of_the_rest() {
        let (space, agent) = (
            SpaceName::new("work").unwrap(),
            WorkspaceName::new("agent-1").unwrap(),
        );
        let two = refused(&["ws/agent-1/target.log", "ws/agent-1/src/a.rs"], 0);
        assert_eq!(
            Asked::Flush(&agent).complaint(&space, &two),
            "2 files of workspace 'agent-1' lack something that programs have written: \
             'target.log' (no room on the disk), 'src/a.rs' (no room on the disk). Everything \
             else is stored. Look at these files, write them again and repeat the command"
        );
        let one = refused(&["ws/agent-1/a"], 0);
        assert_eq!(
            Asked::Unmount.complaint(&space, &one),
            "1 file of space 'work' lacks something that programs have written: 'ws/agent-1/a' \
             (no room on the disk). Nothing was unmounted. Look at this file, write it again and \
             repeat the command"
        );
    }

    /// Files outside the workspace can belong to its repository.
    #[test]
    fn a_file_outside_the_workspace_has_its_whole_path() {
        let (space, agent) = (
            SpaceName::new("work").unwrap(),
            WorkspaceName::new("agent-1").unwrap(),
        );
        for (paths, left_out, expected) in [
            (
                &["repo/.git/config", "ws/agent-1/a"][..],
                0,
                "2 files of space 'work' lack something that programs have written: \
                 'repo/.git/config' (no room on the disk), 'ws/agent-1/a' (no room on the disk). \
                 Nothing was released.",
            ),
            (
                &["ws/agent-1/a"][..],
                4,
                "5 files of space 'work' lack something that programs have written: \
                 'ws/agent-1/a' (no room on the disk) and 4 more. Nothing was released.",
            ),
        ] {
            let text = Asked::Release(&agent).complaint(&space, &refused(paths, left_out));
            assert!(text.starts_with(expected), "{text}");
        }
    }
}
