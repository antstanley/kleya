//! The volume on which a place for a local store lies.

use kleya_ipc::store_place::STORE_FILE_SYSTEMS;
use nix::sys::statvfs::fstatvfs;
use space_core::{model::StoreVolume, Result, SpaceError};
use std::{fs::File, io, path::Path};

/// What is known of the mount that holds a file.
pub(crate) struct MountOf {
    pub(crate) mountpoint: String,
    pub(crate) file_system: String,
    /// What is mounted, such as a device or an export of a server.
    pub(crate) source: String,
    pub(crate) ignores_owners: bool,
    /// Whether other hosts can have the same files.
    pub(crate) is_remote: bool,
}

/// File systems of Linux whose files another host has or can have too.
#[cfg(any(target_os = "linux", test))]
const REMOTE_FILE_SYSTEMS: &[&str] = &[
    "9p", "afs", "ceph", "cifs", "gfs2", "gpfs", "lustre", "ncpfs", "nfs", "nfs4", "ocfs2", "smb3",
    "smbfs", "virtiofs",
];
/// Parts of the types of such file systems that run as a program.
#[cfg(any(target_os = "linux", test))]
const REMOTE_FUSE: &[&str] = &["ceph", "gcsfuse", "gluster", "rclone", "s3", "sshfs"];

/// Whether another host can have the files of a volume of the type `file_system`.
#[cfg(any(target_os = "linux", test))]
fn is_remote(file_system: &str) -> bool {
    let by_program = file_system.strip_prefix("fuse.");
    REMOTE_FILE_SYSTEMS.contains(&file_system)
        || by_program.is_some_and(|name| REMOTE_FUSE.iter().any(|part| name.contains(part)))
}

/// Whether a new place may lie on `file_system`.
pub(super) fn is_accepted(file_system: &str) -> bool {
    STORE_FILE_SYSTEMS.contains(&file_system)
}

/// The accepted file systems, for a message.
pub(super) fn accepted() -> String {
    STORE_FILE_SYSTEMS.join(" or ")
}

/// What is known of the volume that holds the directory `dir`.
pub(super) fn volume_of(dir: &Path) -> Result<StoreVolume> {
    let dir = File::open(dir)?;
    let stat = fstatvfs(&dir).map_err(io::Error::from)?;
    // The types of the counts differ between systems.
    #[allow(clippy::useless_conversion)]
    let free = u64::from(stat.blocks_available());
    let mount = mount_of(&dir)?;
    Ok(StoreVolume {
        mountpoint: mount.mountpoint,
        file_system: mount.file_system,
        available_bytes: free.saturating_mul(stat.fragment_size()),
        ignores_owners: mount.ignores_owners,
    })
}

fn unknown(what: &str) -> SpaceError {
    SpaceError::Io(io::Error::other(format!(
        "the volume of the local store cannot be determined: {what}"
    )))
}

/// The mount that holds `dir`. `statfs` cannot serve on Linux, because ext2,
/// ext3 and ext4 have the same number.
#[cfg(target_os = "linux")]
pub(crate) fn mount_of(dir: &File) -> Result<MountOf> {
    let id = mount_id(dir)?;
    let table = std::fs::read_to_string("/proc/self/mountinfo")?;
    find_mount(&table, &id).ok_or_else(|| unknown("it is not in the mount table"))
}

/// The ID of the mount that holds `file`. A directory that is mounted a second time has another.
#[cfg(target_os = "linux")]
pub(crate) fn mount_id(file: &File) -> Result<String> {
    use std::os::fd::AsRawFd as _;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"));
    let id = id.ok_or_else(|| unknown("no mount ID"))?;
    Ok(id.trim().to_owned())
}

/// The mount in the line of `/proc/self/mountinfo` with the mount ID `id`.
#[cfg(target_os = "linux")]
fn find_mount(table: &str, id: &str) -> Option<MountOf> {
    let line = table
        .lines()
        .find(|line| line.split(' ').next() == Some(id))?;
    let (mount, source) = line.split_once(" - ")?;
    let mut fields = source.split(' ');
    let file_system = fields.next()?.to_owned();
    Some(MountOf {
        mountpoint: unescaped(mount.split(' ').nth(4)?),
        is_remote: is_remote(&file_system),
        file_system,
        source: unescaped(fields.next()?),
        ignores_owners: false,
    })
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
pub(crate) fn mount_of(dir: &File) -> Result<MountOf> {
    let stat = rustix::fs::fstatfs(dir).map_err(io::Error::from)?;
    let text = |field: &[std::ffi::c_char]| {
        let bytes = field.iter().map(|c| c.to_ne_bytes()[0]);
        let bytes: Vec<u8> = bytes.take_while(|byte| *byte != 0).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let has = |flag: nix::mount::MntFlags| i64::from(stat.f_flags) & i64::from(flag.bits()) != 0;
    let mountpoint = text(&stat.f_mntonname);
    if mountpoint.is_empty() {
        return Err(unknown("it has no mountpoint"));
    }
    Ok(MountOf {
        mountpoint,
        file_system: text(&stat.f_fstypename),
        source: text(&stat.f_mntfromname),
        ignores_owners: has(nix::mount::MntFlags::MNT_IGNORE_OWNERSHIP),
        is_remote: !has(nix::mount::MntFlags::MNT_LOCAL),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_has_a_volume_with_a_type_and_room() {
        let volume = volume_of(Path::new("/")).unwrap();
        assert_eq!(volume.mountpoint, "/");
        assert_ne!(volume.file_system, "");
        assert!(volume_of(Path::new("/no-such-directory")).is_err());
    }

    #[test]
    fn only_listed_file_systems_are_accepted() {
        for refused in [
            "tmpfs", "ext2", "ext3", "nfs", "nfs4", "overlay", "fuse", "vfat", "",
        ] {
            assert!(!is_accepted(refused), "{refused}");
        }
        assert!(STORE_FILE_SYSTEMS.iter().all(|listed| is_accepted(listed)));
        #[cfg(target_os = "linux")]
        assert!(!is_accepted(
            &volume_of(Path::new("/dev/shm")).unwrap().file_system
        ));
    }

    #[test]
    fn a_volume_that_other_hosts_can_have_is_remote() {
        for remote in [
            "nfs",
            "nfs4",
            "cifs",
            "smb3",
            "fuse.sshfs",
            "fuse.glusterfs",
        ] {
            assert!(is_remote(remote), "{remote}");
        }
        for local in [
            "ext4",
            "xfs",
            "btrfs",
            "tmpfs",
            "overlay",
            "fuse.fuse-overlayfs",
        ] {
            assert!(!is_remote(local), "{local}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_line_of_the_mount_table_is_found_by_its_id() {
        let table = "22 1 8:1 / / rw,noatime shared:1 - ext4 /dev/sda1 rw\n\
                     2 22 0:5 / /dev rw - devtmpfs devtmpfs rw\n\
                     220 22 7:0 /sub /mnt/my\\040disk\\134x rw master:1 - xfs /dev/loop0 rw\n";
        let of = |id| {
            let found = find_mount(table, id)?;
            Some([found.mountpoint, found.file_system, found.source])
        };
        let some = |found: [&str; 3]| Some(found.map(str::to_owned));
        assert_eq!(of("22"), some(["/", "ext4", "/dev/sda1"]));
        assert_eq!(of("2"), some(["/dev", "devtmpfs", "devtmpfs"]));
        assert_eq!(of("220"), some(["/mnt/my disk\\x", "xfs", "/dev/loop0"]));
        assert_eq!(of("3"), None);
        assert_eq!(unescaped("a\\9z\\"), "a\\9z\\");
    }
}
