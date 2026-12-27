//! How full a volume is.

use crate::limits::{STATUS_DISK_FREE_BYTES_MIN, STATUS_DISK_FREE_PERCENT_MIN};
use serde::{Deserialize, Serialize};

/// Longest path of a [`VolumeSpace`], in bytes.
pub const VOLUME_PATH_BYTES_MAX: usize = 1024;

/// Whether `part` is less than `percent` of `whole`. Exact for every number of bytes.
#[must_use]
pub fn is_below_percent(part: u64, whole: u64, percent: u64) -> bool {
    u128::from(part) * 100 < u128::from(whole) * u128::from(percent)
}

/// `used` of `whole` in percent, rounded up, so that a shortage never looks smaller than it is.
/// `None` if there is no whole, or if less than nothing would be free.
#[must_use]
pub fn percent_used(used: u64, whole: u64) -> Option<u64> {
    if whole == 0 || used > whole {
        return None;
    }
    let percent = (u128::from(used) * 100).div_ceil(u128::from(whole));
    assert!(percent <= 100);
    u64::try_from(percent).ok()
}

/// Size and free space of the volume that has a directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSpace {
    /// The directory that was measured.
    pub path: String,
    /// Tells whether two paths are on one volume.
    pub device: u64,
    /// Size of the volume.
    pub total_bytes: u64,
    /// What a user without privileges can still write.
    pub free_bytes: u64,
}

impl VolumeSpace {
    /// Whether the values can be those of a volume.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.path.starts_with('/')
            && self.path.len() <= VOLUME_PATH_BYTES_MAX
            && self.total_bytes > 0
            && self.free_bytes <= self.total_bytes
    }

    /// Whether so little is free that work is about to fail. A share alone would report a large
    /// volume with plenty of space, and an amount alone every small one.
    #[must_use]
    pub fn is_nearly_full(&self) -> bool {
        self.free_bytes < STATUS_DISK_FREE_BYTES_MIN
            && is_below_percent(
                self.free_bytes,
                self.total_bytes,
                STATUS_DISK_FREE_PERCENT_MIN,
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn volume(free_bytes: u64, total_bytes: u64) -> VolumeSpace {
        VolumeSpace {
            path: "/tmp".into(),
            device: 1,
            total_bytes,
            free_bytes,
        }
    }

    #[test]
    fn a_volume_is_nearly_full_only_below_both_limits() {
        assert_eq!(STATUS_DISK_FREE_PERCENT_MIN, 10);
        assert_eq!(STATUS_DISK_FREE_BYTES_MIN, 20 * GIB);
        for (free, total, expected) in [
            (9 * GIB, 100 * GIB, true),
            (10 * GIB - 1, 100 * GIB, true),
            (10 * GIB, 100 * GIB, false),
            (11 * GIB, 100 * GIB, false),
            (20 * GIB - 1, 2_000 * GIB, true),
            (20 * GIB, 2_000 * GIB, false),
            (20 * GIB + 1, 2_000 * GIB, false),
            (0, u64::MAX, true),
            (u64::MAX, u64::MAX, false),
        ] {
            let volume = volume(free, total);
            assert!(volume.is_valid());
            assert_eq!(volume.is_nearly_full(), expected, "{free} of {total}");
        }
    }

    #[test]
    fn shares_are_exact_also_for_the_largest_numbers() {
        let tenth = u64::MAX / 10;
        assert!(is_below_percent(tenth, u64::MAX, 10));
        assert!(!is_below_percent(tenth + 1, u64::MAX, 10));
        for (used, whole, percent) in [
            (0, 100, Some(0)),
            (1, 1_000, Some(1)),
            (89, 100, Some(89)),
            (901, 1_000, Some(91)),
            (100, 100, Some(100)),
            (u64::MAX, u64::MAX, Some(100)),
            (0, 0, None),
            (101, 100, None),
        ] {
            assert_eq!(percent_used(used, whole), percent, "{used} of {whole}");
        }
    }

    #[test]
    fn impossible_volumes_are_refused() {
        assert!(volume(1, 1).is_valid());
        assert!(!volume(2, 1).is_valid(), "more free than there is");
        assert!(!volume(0, 0).is_valid());
        let at = |path: String| VolumeSpace {
            path,
            ..volume(1, 1)
        };
        assert!(!at("tmp".into()).is_valid());
        for (bytes, expected) in [(1_023, true), (1_024, true), (1_025, false)] {
            let path = format!("/{}", "x".repeat(bytes - 1));
            assert_eq!(at(path).is_valid(), expected, "{bytes}");
        }
    }
}
