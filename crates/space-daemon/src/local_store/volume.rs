//! The volume on which a place for a local store lies.

use nix::sys::statvfs::fstatvfs;
use space_core::{model::StoreVolume, Result, SpaceError};
use std::{fs::File, io, path::Path};

/// File systems on which a store can rely on `fsync`, atomic renames, modes and names that
/// survive a power failure. Whatever is not on the list is refused for a new place.
const ACCEPTED: &[&str] = if cfg!(target_os = "macos") {
    &["apfs"]
} else {
    &["ext4", "xfs"]
};

/// Whether a new place may lie on `file_system`.
pub(super) fn is_accepted(file_system: &str) -> bool {
    ACCEPTED.contains(&file_system)
}

/// The accepted file systems, for a message.
pub(super) fn accepted() -> String {
    ACCEPTED.join(" or ")
}

/// What is known of the volume that holds the directory `dir`.
pub(super) fn volume_of(dir: &Path) -> Result<StoreVolume> {
    let dir = File::open(dir)?;
    let stat = fstatvfs(&dir).map_err(io::Error::from)?;
    // The types of the counts differ between systems.
    #[allow(clippy::useless_conversion)]
    let free = u64::from(stat.blocks_available());
    let (mountpoint, file_system, ignores_owners) = mount_of(&dir)?;
    Ok(StoreVolume {
        mountpoint,
        file_system,
        available_bytes: free.saturating_mul(stat.fragment_size()),
        ignores_owners,
    })
}

fn unknown(what: &str) -> SpaceError {
    SpaceError::Io(io::Error::other(format!(
        "the volume of the local store cannot be determined: {what}"
    )))
}

/// Mountpoint, type and whether owners are ignored. `statfs` cannot serve on Linux, because ext2,
/// ext3 and ext4 have the same number.
#[cfg(target_os = "linux")]
fn mount_of(dir: &File) -> Result<(String, String, bool)> {
    use std::os::fd::AsRawFd as _;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"));
    let id = id.ok_or_else(|| unknown("no mount ID"))?.trim();
    let table = std::fs::read_to_string("/proc/self/mountinfo")?;
    let (mountpoint, file_system) =
        find_mount(&table, id).ok_or_else(|| unknown("it is not in the mount table"))?;
    Ok((mountpoint, file_system, false))
}

/// Mountpoint and type in the line of `/proc/self/mountinfo` with the mount ID `id`.
#[cfg(target_os = "linux")]
fn find_mount(table: &str, id: &str) -> Option<(String, String)> {
    let line = table
        .lines()
        .find(|line| line.split(' ').next() == Some(id))?;
    let (mount, source) = line.split_once(" - ")?;
    let mountpoint = unescaped(mount.split(' ').nth(4)?);
    Some((mountpoint, source.split(' ').next()?.to_owned()))
}

/// Decode the octal escapes that the kernel writes for blanks and backslashes.
#[cfg(target_os = "linux")]
fn unescaped(field: &str) -> String {
    let mut parts = field.split('\\');
    let mut bytes = parts.next().unwrap_or_default().as_bytes().to_vec();
    for part in parts {
        let code = part.get(..3).map(|code| u8::from_str_radix(code, 8));
        if let Some(Ok(byte)) = code {
            bytes.push(byte);
            bytes.extend_from_slice(&part.as_bytes()[3..]);
        } else {
            bytes.push(b'\\');
            bytes.extend_from_slice(part.as_bytes());
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(target_os = "macos")]
fn mount_of(dir: &File) -> Result<(String, String, bool)> {
    let stat = rustix::fs::fstatfs(dir).map_err(io::Error::from)?;
    let text = |field: &[std::ffi::c_char]| {
        let bytes = field.iter().map(|c| c.to_ne_bytes()[0]);
        let bytes: Vec<u8> = bytes.take_while(|byte| *byte != 0).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let ignores = nix::mount::MntFlags::MNT_IGNORE_OWNERSHIP.bits();
    let has_flag = i64::from(stat.f_flags) & i64::from(ignores) != 0;
    let mountpoint = text(&stat.f_mntonname);
    if mountpoint.is_empty() {
        return Err(unknown("it has no mountpoint"));
    }
    Ok((mountpoint, text(&stat.f_fstypename), has_flag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_has_a_volume_with_a_type_and_room() {
        let volume = volume_of(Path::new("/")).unwrap();
        assert_eq!(volume.mountpoint, "/");
        assert!(!volume.file_system.is_empty());
        assert!(volume_of(Path::new("/no-such-directory")).is_err());
    }

    #[test]
    fn only_listed_file_systems_are_accepted() {
        for refused in [
            "tmpfs", "ext2", "ext3", "nfs", "nfs4", "overlay", "fuse", "vfat", "",
        ] {
            assert!(!is_accepted(refused), "{refused}");
        }
        assert!(ACCEPTED.iter().all(|listed| is_accepted(listed)));
        #[cfg(target_os = "linux")]
        assert!(!is_accepted(
            &volume_of(Path::new("/dev/shm")).unwrap().file_system
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_line_of_the_mount_table_is_found_by_its_id() {
        let table = "22 1 8:1 / / rw,noatime shared:1 - ext4 /dev/sda1 rw\n\
                     2 22 0:5 / /dev rw - devtmpfs devtmpfs rw\n\
                     220 22 7:0 /sub /mnt/my\\040disk\\134x rw master:1 - xfs /dev/loop0 rw\n";
        let of = |id| find_mount(table, id);
        let some = |at: &str, kind: &str| Some((at.to_owned(), kind.to_owned()));
        assert_eq!(of("22"), some("/", "ext4"));
        assert_eq!(of("2"), some("/dev", "devtmpfs"));
        assert_eq!(of("220"), some("/mnt/my disk\\x", "xfs"));
        assert_eq!(of("3"), None);
        assert_eq!(unescaped("a\\9z\\"), "a\\9z\\");
    }
}
