//! Refuses a Library in a mounted Space, because every host that can write to the Space could
//! change what the operator's other Nodes run.

use super::invalid;
use kleya_core::{Error, Result};
use std::{
    ffi::OsString,
    net::IpAddr,
    os::unix::ffi::OsStringExt as _,
    path::{Component, Path, PathBuf},
};

/// Where macOS also shows the volume that holds `/Users`.
const MACOS_DATA_VOLUME: &str = "/System/Volumes/Data";

/// Refuse the directory `library`, whose links are resolved, if it is in a mounted Space or a
/// Space is mounted in it. The mount table also shows a Space whose daemon does not answer.
pub(super) fn refuse_mounted_space(library: &Path) -> Result<()> {
    refuse_mounts_of(&mount_table()?, library)
}

/// Refuse a path that leads into a mounted Space, without looking at any file on the way.
///
/// To resolve its links would wait for ever if the daemon of the Space is gone.
pub(super) fn refuse_path_into_space(path: &Path) -> Result<()> {
    refuse_path_of(&mount_table()?, &std::path::absolute(path)?)
}

fn refuse_path_of(table: &[u8], path: &Path) -> Result<()> {
    assert!(path.is_absolute(), "it was made absolute");
    // Only with its links resolved is it known where `..` leads.
    if path.components().any(|part| part == Component::ParentDir) {
        return Ok(());
    }
    let mounts = space_mounts(table);
    let mount = mounts.iter().find(|mount| is_below(path, mount));
    mount.map_or(Ok(()), |mount| Err(in_space(mount)))
}

fn refuse_mounts_of(table: &[u8], library: &Path) -> Result<()> {
    assert!(library.is_absolute(), "links are resolved");
    let mounts = space_mounts(table);
    let mount = mounts
        .iter()
        .find(|mount| is_below(library, mount) || is_below(mount, library));
    mount.map_or(Ok(()), |mount| Err(in_space(mount)))
}

fn in_space(mount: &Path) -> Error {
    invalid(format!(
        "the Library is in the Space that is mounted at {}. Every host that can write to the \
         Space could change it, so copy it to a directory outside",
        mount.display()
    ))
}

/// Where Spaces are mounted now, also those whose daemon does not answer.
pub(crate) fn of_spaces() -> Result<Vec<PathBuf>> {
    Ok(space_mounts(&mount_table()?))
}

/// Whether `path` is `directory` or below it.
pub(crate) fn is_below(path: &Path, directory: &Path) -> bool {
    if cfg!(target_os = "linux") {
        path.starts_with(directory)
    } else {
        macos_path(path).starts_with(macos_path(directory))
    }
}

/// One spelling for a path of macOS, where case rarely matters and a volume shows in two places.
fn macos_path(path: &Path) -> PathBuf {
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    let (path, volume) = (lower(path), lower(Path::new(MACOS_DATA_VOLUME)));
    match path.strip_prefix(volume) {
        Ok(below) => Path::new("/").join(below),
        Err(_) => path,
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
        return Err(Error::Io(error));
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

/// Whether the server of `host:/path` is a loopback address.
fn is_loopback(source: &str) -> bool {
    let Some((host, _)) = source.split_once(":/") else {
        return false;
    };
    let address = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || address
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// A row is `id parent device root mountpoint options [more] - type source options`.
fn linux_mount(row: &[u8]) -> Option<PathBuf> {
    let mut fields = row.split(|b| *b == b' ');
    let mountpoint = fields.nth(4)?;
    fields.find(|field| *field == b"-")?;
    let kind = fields.next()?;
    let source = String::from_utf8_lossy(fields.next()?);
    (kind.starts_with(b"nfs") && is_loopback(&source)).then(|| unescape(mountpoint))
}

/// A row is `source on mountpoint (type, options)`. A Space is mounted through a Unix socket there,
/// and its source is `<socket>:/path`.
fn macos_mount(row: &[u8]) -> Option<PathBuf> {
    let row = std::str::from_utf8(row).ok()?;
    // The path of a socket can contain " on ", but never ">:/".
    let (host, export) = row.split_once(":/")?;
    let (_, rest) = export.split_once(" on /")?;
    let (mountpoint, options) = rest.rsplit_once(" (")?;
    let on_this_host = host.is_empty() || host.starts_with('<') || is_loopback(row);
    (options.starts_with("nfs") && on_this_host).then(|| Path::new("/").join(mountpoint))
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
        for (source, mountpoint) in [
            (
                "</Users/a/.kleya/nfs/work.sock>:/work/000102",
                "/Users/a/work",
            ),
            (
                "</Users/a/my on /x/work.sock>:/work/000102",
                "/Users/a/work",
            ),
            (":/work/000102", "/Users/a/work"),
            ("localhost:/work/000102", "/Users/a/work"),
        ] {
            let row = format!("{source} on {mountpoint} (nfs, nodev, nosuid, mounted by a)");
            let found = macos_mount(row.as_bytes());
            assert_eq!(found, Some(PathBuf::from(mountpoint)), "{row}");
        }
        for other in [
            &b"server:/work on /Volumes/a (nfs)"[..],
            b"//a@server/work on /Volumes/a (smbfs)",
            b"map auto_home on /System/Volumes/Data/home (autofs, automounted)",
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
            b"/dev/a on / (apfs, local)\n</a/work.sock>:/work/1 on /home/a/work (nfs, nodev)\n"
        };
        for inside in ["/home/a/work", "/home/a/work/ws/lib", "/home/a", "/"] {
            let refused = refuse_mounts_of(table, Path::new(inside)).unwrap_err();
            assert_eq!(crate::exit_code::code_for(&refused), 2);
            assert!(refused.to_string().contains("mounted at /home/a/work"));
        }
        for outside in ["/home/a/works", "/home/a/lib", "/home/b"] {
            refuse_mounts_of(table, Path::new(outside)).unwrap();
        }
        // Before links are resolved, only the way into the Space counts.
        for inside in ["/home/a/work", "/home/a/work/ws/lib"] {
            let refused = refuse_path_of(table, Path::new(inside)).unwrap_err();
            assert!(refused.to_string().contains("mounted at /home/a/work"));
        }
        for unknown in ["/home/a", "/home/a/works", "/home/a/work/../lib"] {
            refuse_path_of(table, Path::new(unknown)).unwrap();
        }
    }

    #[test]
    fn macos_paths_have_one_spelling() {
        for same in [
            "/Users/a/Work",
            "/users/A/work",
            "/System/Volumes/Data/Users/a/work",
        ] {
            assert_eq!(macos_path(Path::new(same)), Path::new("/users/a/work"));
        }
        assert_eq!(macos_path(Path::new("/")), Path::new("/"));
    }

    #[test]
    fn the_mount_table_of_this_host_is_read() {
        let table = String::from_utf8_lossy(&mount_table().unwrap()).into_owned();
        assert!(table.lines().any(|row| row.contains(" / ")), "{table}");
    }

    #[test]
    fn every_loopback_address_counts() {
        for source in [
            "127.0.0.1:/a",
            "127.0.0.2:/a",
            "127.1.2.3:/",
            "localhost:/a",
            "LocalHost:/a",
            "[::1]:/a",
            "::1:/a",
        ] {
            assert!(is_loopback(source), "{source}");
        }
        for source in [
            "",
            "128.0.0.1:/a",
            "127.0.0.1.example.com:/a",
            "server:/127.0.0.1:/a",
            "[::2]:/a",
            "/dev/127.0.0.1",
        ] {
            assert!(!is_loopback(source), "{source}");
        }
    }

    #[test]
    fn a_damaged_escape_is_kept() {
        assert_eq!(unescape(b"/a\\04"), PathBuf::from("/a\\04"));
        assert_eq!(unescape(b"/a\\999\\"), PathBuf::from("/a\\999\\"));
    }
}
