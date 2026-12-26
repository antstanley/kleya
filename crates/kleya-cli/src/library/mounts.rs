//! Refuses a Library in a mounted Space, because every host that can write to the Space could
//! change what the operator's other Nodes run.

use super::invalid;
use kleya_core::Result;
use std::{
    ffi::OsString,
    os::unix::ffi::OsStringExt as _,
    path::{Path, PathBuf},
};

/// Refuse the directory `library`, whose links are resolved, if it is in a mounted Space or a
/// Space is mounted in it. The mount table also shows a Space whose daemon does not answer.
pub(super) fn refuse_mounted_space(library: &Path) -> Result<()> {
    refuse_mounts_of(&mount_table()?, library)
}

fn refuse_mounts_of(table: &[u8], library: &Path) -> Result<()> {
    assert!(library.is_absolute(), "links are resolved");
    let mount = space_mounts(table)
        .into_iter()
        .find(|mount| library.starts_with(mount) || mount.starts_with(library));
    match mount {
        Some(mount) => Err(invalid(format!(
            "the Library is in the Space that is mounted at {}. Every host that can write to the \
             Space could change it, so copy it to a directory outside",
            mount.display()
        ))),
        None => Ok(()),
    }
}

#[cfg(target_os = "linux")]
fn mount_table() -> Result<Vec<u8>> {
    Ok(std::fs::read("/proc/self/mountinfo")?)
}

#[cfg(not(target_os = "linux"))]
fn mount_table() -> Result<Vec<u8>> {
    let listed = std::process::Command::new("/sbin/mount")
        .stdin(std::process::Stdio::null())
        .output()?;
    if !listed.status.success() {
        let error = std::io::Error::other("cannot list the mounted file systems");
        return Err(kleya_core::Error::Io(error));
    }
    Ok(listed.stdout)
}

/// Where Spaces are mounted. Their file system is NFS from a server on this host.
fn space_mounts(table: &[u8]) -> Vec<PathBuf> {
    let rows = table.split(|b| *b == b'\n');
    let mounts = rows.filter_map(|row| {
        if cfg!(target_os = "linux") {
            linux_mount(row)
        } else {
            macos_mount(row)
        }
    });
    mounts.collect()
}

fn is_loopback(source: &[u8]) -> bool {
    let hosts: [&[u8]; 3] = [b"127.0.0.1:/", b"localhost:/", b"[::1]:/"];
    hosts.iter().any(|host| source.starts_with(host))
}

/// A row is `id parent device root mountpoint options [more] - type source options`.
fn linux_mount(row: &[u8]) -> Option<PathBuf> {
    let mut fields = row.split(|b| *b == b' ');
    let mountpoint = fields.nth(4)?;
    fields.find(|field| *field == b"-")?;
    let kind = fields.next()?;
    let source = fields.next()?;
    (kind.starts_with(b"nfs") && is_loopback(source)).then(|| unescape(mountpoint))
}

/// A row is `source on mountpoint (type, options)`.
fn macos_mount(row: &[u8]) -> Option<PathBuf> {
    let row = std::str::from_utf8(row).ok()?;
    let (source, rest) = row.split_once(" on ")?;
    let (mountpoint, options) = rest.rsplit_once(" (")?;
    let nfs = options.starts_with("nfs");
    (nfs && is_loopback(source.as_bytes())).then(|| PathBuf::from(mountpoint))
}

/// Undo the octal escapes `\040`, `\011`, `\012` and `\134` of the kernel.
fn unescape(field: &[u8]) -> PathBuf {
    let mut path = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((first, after)) = rest.split_first() {
        let escape = after.first_chunk::<3>().filter(|_| *first == b'\\');
        let digits = escape.and_then(|digits| std::str::from_utf8(digits).ok());
        let byte = digits.and_then(|digits| u8::from_str_radix(digits, 8).ok());
        path.push(byte.unwrap_or(*first));
        rest = if byte.is_some() { &after[3..] } else { after };
    }
    debug_assert!(path.len() <= field.len());
    PathBuf::from(OsString::from_vec(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_rows_of_loopback_nfs_are_spaces() {
        let space = b"42 30 0:40 / /home/a/my\\040sp\\134ace rw,nosuid shared:1 master:2 - nfs \
                      127.0.0.1:/work/000102 rw,vers=3";
        assert_eq!(
            linux_mount(space),
            Some(PathBuf::from("/home/a/my sp\\ace"))
        );
        for other in [
            &b"42 30 0:40 / /mnt rw - nfs server:/work/000102 rw"[..],
            b"42 30 0:40 / /mnt rw - ext4 /dev/sda1 rw",
            b"42 30 0:40 / /mnt rw - tmpfs 127.0.0.1:/a rw",
            b"42 30 0:40 / /mnt",
            b"",
        ] {
            assert_eq!(linux_mount(other), None);
        }
    }

    #[test]
    fn macos_rows_of_loopback_nfs_are_spaces() {
        let space = b"127.0.0.1:/work/000102 on /Users/a/my on (1) (nfs, nodev, mounted by a)";
        assert_eq!(
            macos_mount(space),
            Some(PathBuf::from("/Users/a/my on (1)"))
        );
        for other in [
            &b"server:/work on /Volumes/a (nfs)"[..],
            b"/dev/disk3s1 on / (apfs, local)",
            b"",
        ] {
            assert_eq!(macos_mount(other), None);
        }
    }

    #[test]
    fn a_library_in_or_around_a_space_is_refused() {
        let table: &[u8] = if cfg!(target_os = "linux") {
            b"1 0 0:1 / / rw - ext4 /dev/a rw\n\
              2 1 0:2 / /home/a/work rw - nfs 127.0.0.1:/work/1 rw\n"
        } else {
            b"/dev/a on / (apfs, local)\n127.0.0.1:/work/1 on /home/a/work (nfs, nodev)\n"
        };
        for inside in ["/home/a/work", "/home/a/work/ws/lib", "/home/a", "/"] {
            let refused = refuse_mounts_of(table, Path::new(inside)).unwrap_err();
            assert_eq!(crate::exit_code::code_for(&refused), 2);
            assert!(refused.to_string().contains("mounted at /home/a/work"));
        }
        for outside in ["/home/a/works", "/home/a/lib", "/home/b"] {
            refuse_mounts_of(table, Path::new(outside)).unwrap();
        }
    }

    #[test]
    fn the_mount_table_of_this_host_is_read() {
        let table = String::from_utf8_lossy(&mount_table().unwrap()).into_owned();
        assert!(table.lines().any(|row| row.contains(" / ")), "{table}");
    }

    #[test]
    fn a_damaged_escape_is_kept() {
        assert_eq!(unescape(b"/a\\04"), PathBuf::from("/a\\04"));
        assert_eq!(unescape(b"/a\\999\\"), PathBuf::from("/a\\999\\"));
    }
}
