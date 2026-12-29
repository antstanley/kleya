//! Writes a file that takes the place of another one with everything but its contents: mode, group,
//! extended attributes and access list.

use crate::tree::{create_temporary, io, is_unsupported, sync};
use kleya_core::Result;
use rustix::{
    fs::{fchmod, fstat, Mode, RawMode, Stat},
    io::Errno,
};
use std::{fs::File, io::Write as _, os::fd::OwnedFd};

/// Create `name` in `parent` with `bytes` and the attributes of `old`.
pub fn write_like(old: &OwnedFd, parent: &OwnedFd, name: &str, bytes: &[u8]) -> Result<()> {
    let found = fstat(old).map_err(io)?;
    let mut file = begin(old, parent, name)?;
    file.write_all(bytes)?;
    // After the contents, because a write can take rights away.
    keep_attributes(old, &found, &file)?;
    sync(&file)
}

fn mode_of(found: &Stat) -> Mode {
    Mode::from_raw_mode(found.st_mode & 0o777 as RawMode)
}

#[cfg(not(target_vendor = "apple"))]
fn begin(_: &OwnedFd, parent: &OwnedFd, name: &str) -> Result<File> {
    Ok(File::from(create_temporary(parent, name).map_err(io)?))
}

/// A clone has the attributes and the access list, which no other safe call copies.
#[cfg(target_vendor = "apple")]
fn begin(old: &OwnedFd, parent: &OwnedFd, name: &str) -> Result<File> {
    use crate::tree::permissions;
    use rustix::fs::{chmodat, fclonefileat, openat, AtFlags, CloneFlags, OFlags};
    match fclonefileat(old, parent, name, CloneFlags::empty()) {
        Ok(()) => {}
        // Only APFS has clones. Elsewhere the access list is lost.
        Err(error) if is_unsupported(error) => {
            return Ok(File::from(create_temporary(parent, name).map_err(io)?));
        }
        Err(error) => return Err(io(error)),
    }
    // The file can be read-only for its owner.
    chmodat(parent, name, permissions(0o600), AtFlags::empty()).map_err(io)?;
    let flags = OFlags::WRONLY | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = openat(parent, name, flags, Mode::empty()).map_err(io)?;
    Ok(File::from(file))
}

/// Give `file` the group, mode and extended attributes of `old`, and no others.
fn keep_attributes(old: &OwnedFd, found: &Stat, file: &File) -> Result<()> {
    use rustix::fs::{fchown, fgetxattr, fremovexattr, fsetxattr, Gid, XattrFlags};
    if fstat(file).map_err(io)?.st_gid != found.st_gid {
        fchown(file, None, Some(Gid::from_raw(found.st_gid))).map_err(io)?;
    }
    fchmod(file, mode_of(found)).map_err(io)?;
    let wanted = names(old)?;
    for name in names(file)?.iter().filter(|name| !wanted.contains(name)) {
        // One of the directory, such as its access list for new files.
        fremovexattr(file, name.as_slice()).or_else(unless_ours(name))?;
    }
    for name in &wanted {
        let mut value = Vec::with_capacity(ATTRIBUTE_BYTES_MAX);
        match fgetxattr(
            old,
            name.as_slice(),
            rustix::buffer::spare_capacity(&mut value),
        ) {
            Ok(_) => fsetxattr(file, name.as_slice(), &value, XattrFlags::empty())
                .or_else(unless_ours(name))?,
            Err(error) => unless_ours(name)(error)?,
        }
    }
    Ok(())
}

/// Longest value of an attribute and longest list of names, in bytes. It is the limit of Linux.
const ATTRIBUTE_BYTES_MAX: usize = 65_536;

/// Pass over a failure for an attribute of the system, which it sets by itself and may keep from
/// us.
fn unless_ours(name: &[u8]) -> impl Fn(Errno) -> Result<()> + '_ {
    let is_ours = name.starts_with(b"user.") || name.starts_with(b"system.posix_acl");
    move |error| if is_ours { Err(io(error)) } else { Ok(()) }
}

/// Names of the extended attributes, of which a file system can have none.
fn names(file: impl std::os::fd::AsFd) -> Result<Vec<Vec<u8>>> {
    let mut list = Vec::with_capacity(ATTRIBUTE_BYTES_MAX);
    match rustix::fs::flistxattr(file, rustix::buffer::spare_capacity(&mut list)) {
        Ok(_) => {}
        Err(error) if is_unsupported(error) => return Ok(Vec::new()),
        Err(error) => return Err(io(error)),
    }
    let names = list
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty());
    Ok(names.map(<[u8]>::to_vec).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_attribute_of_the_system_may_be_lost() {
        for (name, is_ours) in [
            ("user.mine", true),
            ("system.posix_acl_access", true),
            ("security.selinux", false),
            ("trusted.x", false),
        ] {
            let result = unless_ours(name.as_bytes())(Errno::PERM);
            assert_eq!(result.is_err(), is_ours, "{name}");
        }
    }
}
