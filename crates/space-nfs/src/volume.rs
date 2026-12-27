//! Free space of the volume that holds the local store.

use nix::sys::statvfs::fstatvfs;
use space_core::{
    limits::{DISK_RESERVE_BYTES_MAX, DISK_RESERVE_PERCENT},
    SpaceError,
};
use std::{
    fs::File,
    io::{self, ErrorKind},
    path::Path,
};

/// Size and free space of a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeSpace {
    /// Size of the volume in bytes.
    pub total_bytes: u64,
    /// Free bytes, including those that only root may use.
    pub free_bytes: u64,
    /// Free bytes that the owner of the store may use.
    pub available_bytes: u64,
    /// Files that the volume can hold.
    pub total_files: u64,
    /// Files that can still be created, including those that only root may create.
    pub free_files: u64,
    /// Files that the owner of the store can still create.
    pub available_files: u64,
}

impl VolumeSpace {
    /// Free space that the chunk cache leaves on this volume, in bytes.
    #[must_use]
    pub fn cache_reserve(&self) -> u64 {
        let share = self.total_bytes / 100 * DISK_RESERVE_PERCENT;
        share.min(DISK_RESERVE_BYTES_MAX)
    }
}

/// Measures a volume.
pub(crate) type Measure = Box<dyn Fn() -> io::Result<VolumeSpace> + Send + Sync>;

/// Measure the volume that holds `dir`.
pub fn measure_volume(dir: &Path) -> io::Result<VolumeSpace> {
    measure(&File::open(dir)?)
}

fn measure(dir: &File) -> io::Result<VolumeSpace> {
    let stat = fstatvfs(dir)?;
    // The kernel counts in fragments. The types of the counts differ between systems.
    #[allow(clippy::useless_conversion)]
    let bytes = |fragments| u64::from(fragments).saturating_mul(stat.fragment_size());
    #[allow(clippy::useless_conversion)]
    Ok(VolumeSpace {
        total_bytes: bytes(stat.blocks()),
        free_bytes: bytes(stat.blocks_free()),
        available_bytes: bytes(stat.blocks_available()),
        total_files: u64::from(stat.files()),
        free_files: u64::from(stat.files_free()),
        available_files: u64::from(stat.files_available()),
    })
}

/// The same, as often as it is asked for. `dir` stays open. If the volume is gone, this fails and
/// does not measure the one below its mountpoint.
pub(crate) fn measure_volume_of(dir: &Path) -> io::Result<Measure> {
    let dir = File::open(dir)?;
    Ok(Box::new(move || measure(&dir)))
}

fn is_full(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::StorageFull | ErrorKind::QuotaExceeded)
}

/// Whether an operation failed because the volume, or the user's share of it, is full.
#[must_use]
pub fn is_out_of_space(err: &SpaceError) -> bool {
    matches!(err, SpaceError::Io(err) if is_full(err.kind()))
}

pub(crate) fn out_of_space() -> SpaceError {
    let message = "the volume of the local store is full";
    SpaceError::Io(io::Error::new(ErrorKind::StorageFull, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reserve_is_a_share_of_a_small_volume_and_bounded_on_a_large_one() {
        let space = |total_bytes| VolumeSpace {
            total_bytes,
            free_bytes: 0,
            available_bytes: 0,
            total_files: 0,
            free_files: 0,
            available_files: 0,
        };
        assert_eq!(space(0).cache_reserve(), 0);
        assert_eq!(space(1_000).cache_reserve(), 50);
        let equal = DISK_RESERVE_BYTES_MAX * 100 / DISK_RESERVE_PERCENT;
        assert_eq!(
            space(equal - 100).cache_reserve(),
            DISK_RESERVE_BYTES_MAX - 5
        );
        assert_eq!(space(equal).cache_reserve(), DISK_RESERVE_BYTES_MAX);
        assert_eq!(space(equal + 100).cache_reserve(), DISK_RESERVE_BYTES_MAX);
        assert_eq!(space(u64::MAX).cache_reserve(), DISK_RESERVE_BYTES_MAX);
    }

    #[test]
    fn a_volume_is_measured_in_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let space = measure_volume_of(dir.path()).unwrap()().unwrap();
        assert!(space.total_bytes > 1024 * 1024, "{space:?}");
        assert!(space.available_bytes <= space.total_bytes, "{space:?}");
        assert!(space.free_bytes <= space.total_bytes, "{space:?}");
        let gone = measure_volume_of(&dir.path().join("gone")).err();
        assert_eq!(gone.map(|err| err.kind()), Some(ErrorKind::NotFound));
    }

    #[test]
    fn a_full_volume_is_told_from_other_failures() {
        assert!(is_out_of_space(&out_of_space()));
        for (kind, full) in [
            (ErrorKind::QuotaExceeded, true),
            (ErrorKind::PermissionDenied, false),
        ] {
            assert_eq!(is_out_of_space(&SpaceError::Io(kind.into())), full);
        }
        // Both errors as the operating system reports them.
        let no_space = SpaceError::Io(nix::errno::Errno::ENOSPC.into());
        assert!(is_out_of_space(&no_space));
        assert!(is_out_of_space(&SpaceError::Io(
            nix::errno::Errno::EDQUOT.into()
        )));
    }
}
