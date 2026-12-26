//! What the daemon asks of the operating system for a mountpoint.

use async_trait::async_trait;
#[cfg(target_os = "linux")]
use nix::errno::Errno;
use space_core::{
    model::{MountSupport, SpaceName},
    Result, SpaceError,
};
use space_nfs::{
    force_unmount_space, is_space_left_mounted, is_space_mounted, locate_mountpoint, mount_space,
    prepare_mountpoint, try_mounting, unmount_space, MountRequest, NfsAddress, NfsEndpoint,
    OwnMount, StuckMount,
};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

/// Directory below the runtime directory in which it is tried whether the host can mount.
const MOUNT_TRIALS_DIR: &str = "mount-trials";

/// Mount commands and write-back of one host. Tests replace them.
#[async_trait]
pub trait OsMounts: Send + Sync {
    /// Where the server of a mount listens. `run_dir` is the private runtime directory.
    fn endpoint(&self, run_dir: &Path, space: &SpaceName) -> Result<NfsEndpoint>;

    /// Find out whether this host can mount a Space. `run_dir` is the private runtime directory.
    async fn mount_support(&self, run_dir: &Path, space: &SpaceName) -> MountSupport {
        let _ = (run_dir, space);
        MountSupport::Yes
    }

    /// Get `mountpoint` ready for a mount of `space`, and return the path to mount and later
    /// unmount.
    async fn prepare(&self, space: &SpaceName, mountpoint: &Path) -> Result<PathBuf> {
        let _ = space;
        Ok(mountpoint.to_path_buf())
    }

    /// The path under which [`OsMounts::prepare`] would mount at `mountpoint`. Changes nothing.
    async fn locate(&self, mountpoint: &Path) -> Result<PathBuf> {
        Ok(mountpoint.to_path_buf())
    }

    /// Whether a mount of `space` is still at `mountpoint`, although its daemon has ended.
    async fn is_left_mounted(&self, space: &SpaceName, mountpoint: &Path) -> bool {
        let _ = (space, mountpoint);
        false
    }

    /// Mount the server at `address`.
    async fn mount(&self, address: &NfsAddress, request: MountRequest<'_>) -> Result<()>;

    /// Send what the kernel has cached for `mountpoint` to its server. An error means that some of
    /// it may not have been sent.
    async fn write_back(&self, mountpoint: &Path) -> Result<WrittenBack>;

    /// Unmount `mountpoint` within `limit`, unless files on it are open.
    async fn unmount(&self, mountpoint: &Path, limit: Duration) -> Result<()>;

    /// Take `mount` away within `limit`, although files on it are open. Returns what may still
    /// make programs wait.
    async fn force_unmount(
        &self,
        mount: OwnMount<'_>,
        limit: Duration,
    ) -> Result<Option<StuckMount>>;
}

/// What the server has said to everything that the kernel had cached for a mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrittenBack {
    /// It took it, as far as the system tells. macOS does not.
    Stored,
    /// It refused some of it, in any workspace of the Space. The kernel has dropped that, and has
    /// told the programs or will do so.
    PartlyRefused,
}

/// The mount commands of Linux and macOS.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemMounts;

#[async_trait]
impl OsMounts for SystemMounts {
    /// Only Linux tells who owns the other end of a TCP connection.
    #[cfg(target_os = "linux")]
    fn endpoint(&self, _run_dir: &Path, _space: &SpaceName) -> Result<NfsEndpoint> {
        Ok(NfsEndpoint::LoopbackTcp)
    }

    #[cfg(not(target_os = "linux"))]
    fn endpoint(&self, run_dir: &Path, space: &SpaceName) -> Result<NfsEndpoint> {
        let dir = run_dir.join("nfs");
        kleya_ipc::ensure_private_dir(&dir)
            .map_err(|err| SpaceError::Io(io::Error::other(err.to_string())))?;
        Ok(NfsEndpoint::UnixSocket(dir.join(format!("{space}.sock"))))
    }

    /// Two daemons of one user can ask at once, so each tries at a directory of its own.
    async fn mount_support(&self, run_dir: &Path, space: &SpaceName) -> MountSupport {
        try_mounting(space, &run_dir.join(MOUNT_TRIALS_DIR).join(space.as_str())).await
    }

    /// The path has no symbolic links, so that a changed link cannot hide a mount.
    async fn prepare(&self, space: &SpaceName, mountpoint: &Path) -> Result<PathBuf> {
        prepare_mountpoint(space, mountpoint).await
    }

    async fn locate(&self, mountpoint: &Path) -> Result<PathBuf> {
        locate_mountpoint(mountpoint).await
    }

    async fn is_left_mounted(&self, space: &SpaceName, mountpoint: &Path) -> bool {
        is_space_left_mounted(space, mountpoint).await
    }

    async fn mount(&self, address: &NfsAddress, request: MountRequest<'_>) -> Result<()> {
        mount_space(address, request).await
    }

    async fn write_back(&self, mountpoint: &Path) -> Result<WrittenBack> {
        if !is_space_mounted(mountpoint).await {
            return Ok(WrittenBack::Stored);
        }
        let mountpoint = mountpoint.to_path_buf();
        // The thread cannot be cancelled. The caller stops waiting for it at its own limit.
        tokio::task::spawn_blocking(move || sync_file_system(&mountpoint))
            .await
            .map_err(|err| SpaceError::Io(io::Error::other(err)))?
    }

    async fn unmount(&self, mountpoint: &Path, limit: Duration) -> Result<()> {
        unmount_space(mountpoint, limit).await
    }

    async fn force_unmount(
        &self,
        mount: OwnMount<'_>,
        limit: Duration,
    ) -> Result<Option<StuckMount>> {
        force_unmount_space(mount, limit).await
    }
}

#[cfg(target_os = "linux")]
fn sync_file_system(mountpoint: &Path) -> Result<WrittenBack> {
    let root = File::open(mountpoint)?;
    match nix::unistd::syncfs(&root) {
        Ok(()) => Ok(WrittenBack::Stored),
        // Linux sends everything first, and has no other errors for what was refused.
        Err(Errno::EIO | Errno::ENOSPC) => Ok(WrittenBack::PartlyRefused),
        Err(errno) => Err(SpaceError::Io(errno.into())),
    }
}

/// macOS can only write back every file system at once.
#[cfg(not(target_os = "linux"))]
fn sync_file_system(mountpoint: &Path) -> Result<WrittenBack> {
    let _root = File::open(mountpoint)?;
    nix::unistd::sync();
    Ok(WrittenBack::Stored)
}
