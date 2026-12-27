//! The mount commands of the system, with a record of the calls that the kernel's client makes. A
//! failed test prints it.

use super::super::nfs_client::{kernel::Tap, private_dir};
use async_trait::async_trait;
use space_core::{
    model::{MountSupport, SpaceName},
    Result,
};
use space_daemon::os_mount::{OsMounts, SystemMounts, WrittenBack};
use space_nfs::{MountRequest, NfsAddress, NfsEndpoint, OwnMount, StuckMount};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

/// [`SystemMounts`] with a [`Tap`] between the client and the server of each mount.
#[derive(Default)]
pub struct TappedMounts {
    /// Directories of the sockets, which have to stay as long as the mounts.
    taps: Mutex<Vec<(Tap, tempfile::TempDir)>>,
}

#[async_trait]
impl OsMounts for TappedMounts {
    fn endpoint(&self, run_dir: &Path, space: &SpaceName) -> Result<NfsEndpoint> {
        SystemMounts.endpoint(run_dir, space)
    }

    async fn mount_support(&self, run_dir: &Path, space: &SpaceName) -> MountSupport {
        SystemMounts.mount_support(run_dir, space).await
    }

    async fn prepare(&self, space: &SpaceName, mountpoint: &Path) -> Result<PathBuf> {
        SystemMounts.prepare(space, mountpoint).await
    }

    async fn locate(&self, mountpoint: &Path) -> Result<PathBuf> {
        SystemMounts.locate(mountpoint).await
    }

    async fn is_left_mounted(&self, space: &SpaceName, mountpoint: &Path) -> bool {
        SystemMounts.is_left_mounted(space, mountpoint).await
    }

    async fn mount(&self, address: &NfsAddress, request: MountRequest<'_>) -> Result<()> {
        let dir = private_dir();
        let tap = Tap::start(dir.path(), address);
        let address = tap.address.clone();
        self.taps.lock().unwrap().push((tap, dir));
        SystemMounts.mount(&address, request).await
    }

    async fn write_back(&self, mountpoint: &Path) -> Result<WrittenBack> {
        SystemMounts.write_back(mountpoint).await
    }

    async fn unmount(&self, mountpoint: &Path, limit: Duration) -> Result<()> {
        SystemMounts.unmount(mountpoint, limit).await
    }

    async fn force_unmount(
        &self,
        mount: OwnMount<'_>,
        limit: Duration,
    ) -> Result<Option<StuckMount>> {
        SystemMounts.force_unmount(mount, limit).await
    }
}
