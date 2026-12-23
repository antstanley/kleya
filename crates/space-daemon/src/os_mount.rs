//! What the daemon asks of the operating system for a mountpoint.

use async_trait::async_trait;
use space_core::{model::SpaceName, Result, SpaceError};
use space_nfs::{
    is_space_left_mounted, is_space_mounted, mount_space, prepare_mountpoint, unmount_space,
    MountRequest, NfsAddress, NfsEndpoint,
};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

/// Mount commands and write-back of one host. Tests replace them.
#[async_trait]
pub trait OsMounts: Send + Sync {
    /// Where the server of a mount listens. `run_dir` is the private runtime directory.
    fn endpoint(&self, run_dir: &Path, space: &SpaceName) -> Result<NfsEndpoint>;

    /// Get `mountpoint` ready for a mount of `space`, and return the path to mount and later
    /// unmount.
    async fn prepare(&self, space: &SpaceName, mountpoint: &Path) -> Result<PathBuf> {
        let _ = space;
        Ok(mountpoint.to_path_buf())
    }

    /// Whether a mount of `space` is still at `mountpoint`, although its daemon has ended.
    async fn is_left_mounted(&self, space: &SpaceName, mountpoint: &Path) -> bool {
        let _ = (space, mountpoint);
        false
    }

    /// Mount the server at `address`.
    async fn mount(&self, address: &NfsAddress, request: MountRequest<'_>) -> Result<()>;

    /// Send what the kernel has cached for `mountpoint` to its server.
    async fn write_back(&self, mountpoint: &Path) -> Result<()>;

    /// Unmount `mountpoint` within `limit`, or `force` it although files on it are open.
    async fn unmount(&self, mountpoint: &Path, force: bool, limit: Duration) -> Result<()>;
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

    /// The path has no symbolic links, so that a changed link cannot hide a mount.
    async fn prepare(&self, space: &SpaceName, mountpoint: &Path) -> Result<PathBuf> {
        prepare_mountpoint(space, mountpoint).await
    }

    async fn is_left_mounted(&self, space: &SpaceName, mountpoint: &Path) -> bool {
        is_space_left_mounted(space, mountpoint).await
    }

    async fn mount(&self, address: &NfsAddress, request: MountRequest<'_>) -> Result<()> {
        mount_space(address, request).await
    }

    async fn write_back(&self, mountpoint: &Path) -> Result<()> {
        if !is_space_mounted(mountpoint).await {
            return Ok(());
        }
        let mountpoint = mountpoint.to_path_buf();
        // The thread cannot be cancelled. The caller stops waiting for it at its own limit.
        tokio::task::spawn_blocking(move || sync_file_system(&mountpoint))
            .await
            .map_err(|err| SpaceError::Io(io::Error::other(err)))?
    }

    async fn unmount(&self, mountpoint: &Path, force: bool, limit: Duration) -> Result<()> {
        unmount_space(mountpoint, force, limit).await
    }
}

#[cfg(target_os = "linux")]
fn sync_file_system(mountpoint: &Path) -> Result<()> {
    let root = File::open(mountpoint)?;
    nix::unistd::syncfs(&root).map_err(|errno| SpaceError::Io(errno.into()))
}

/// macOS can only write back every file system at once.
#[cfg(not(target_os = "linux"))]
fn sync_file_system(mountpoint: &Path) -> Result<()> {
    let _root = File::open(mountpoint)?;
    nix::unistd::sync();
    Ok(())
}
