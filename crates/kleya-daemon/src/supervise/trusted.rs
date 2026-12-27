//! Files and directories on which the supervisor relies because nobody else can change them.

use super::{account::Account, refuse};
use kleya_core::{limits::SUPERVISE_CONFIG_BYTES_MAX, Result};
use kleya_ipc::supervise::SuperviseConfig;
use rustix::process::geteuid;
use std::{
    fs::{self, DirBuilder, Metadata, OpenOptions},
    io::{ErrorKind, Read as _},
    os::unix::fs::{lchown, DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::Path,
};

const WRITABLE_BY_OTHERS: u32 = 0o022;

/// Whether only root and the account of this process can change what `meta` describes.
fn is_safe(meta: &Metadata) -> bool {
    let is_own = meta.uid() == 0 || meta.uid() == geteuid().as_raw();
    is_own && meta.mode() & WRITABLE_BY_OTHERS == 0
}

fn unsafe_path(path: &Path) -> kleya_core::Error {
    refuse(format!(
        "{} must belong to {} and be writable by nobody else",
        path.display(),
        if geteuid().is_root() {
            "root"
        } else {
            "root or this account"
        }
    ))
}

fn check_dir(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| refuse(format!("cannot read {}: {e}", dir.display())))?;
    if meta.is_dir() && is_safe(&meta) {
        return Ok(());
    }
    Err(unsafe_path(dir))
}

/// Refuse to go on as root from an executable that another account could replace.
pub(super) fn check_own_executable() -> Result<()> {
    if !geteuid().is_root() {
        return Ok(());
    }
    let own = std::env::current_exe()?.canonicalize()?;
    if !is_safe(&fs::metadata(&own)?) {
        return Err(unsafe_path(&own));
    }
    own.parent().map_or(Ok(()), check_dir)
}

/// Read the configuration if nobody else can change it or put another in its place.
pub(super) fn read_config(path: &Path) -> Result<SuperviseConfig> {
    let cannot = |e: &dyn std::fmt::Display| refuse(format!("{}: {e}", path.display()));
    if !path.is_absolute() {
        return Err(cannot(&"the configuration needs an absolute path"));
    }
    path.parent().map_or(Ok(()), check_dir)?;
    let no_follow = i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits()).unwrap_or_default();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(no_follow)
        .open(path)
        .map_err(|e| cannot(&e))?;
    // What was opened is looked at, and not what has the name by now.
    let meta = file.metadata()?;
    if !meta.is_file() || !is_safe(&meta) {
        return Err(unsafe_path(path));
    }
    let mut text = Vec::new();
    file.take(SUPERVISE_CONFIG_BYTES_MAX + 1)
        .read_to_end(&mut text)?;
    if text.len() as u64 > SUPERVISE_CONFIG_BYTES_MAX {
        return Err(cannot(&format!(
            "it is longer than {SUPERVISE_CONFIG_BYTES_MAX} bytes"
        )));
    }
    SuperviseConfig::parse(&text).map_err(|e| cannot(&e))
}

fn make(dir: &Path, mode: u32) -> Result<bool> {
    match DirBuilder::new().mode(mode).create(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(refuse(format!("cannot make {}: {e}", dir.display()))),
    }
}

/// Make a directory in which nobody else can put, replace or remove a file.
pub(super) fn make_own_dir(dir: &Path, mode: u32) -> Result<()> {
    make(dir, mode)?;
    check_dir(dir)
}

/// Make a directory that only `account` can use, as `RuntimeDirectory=` of systemd does. Its
/// parent belongs to root, so nobody can put another file in its place meanwhile.
pub(super) fn make_dir_for(dir: &Path, account: &Account) -> Result<()> {
    if make(dir, 0o700)? && geteuid().is_root() {
        lchown(dir, Some(account.uid), Some(account.gid))?;
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.is_dir() && meta.uid() == account.uid && meta.mode().trailing_zeros() >= 6 {
        return Ok(());
    }
    Err(refuse(format!(
        "{} must be a directory of {} with mode 0700",
        dir.display(),
        account.name
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    const CONFIG: &str = r#"{"version":1,"user":"dev","units":[{"name":"kleyad",
        "argv":["/bin/true"],"restart":"never","stop_seconds":1,"output":"log"}]}"#;

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_configuration_that_others_can_change_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        set_mode(tmp.path(), 0o755);
        let path = tmp.path().join("supervise.json");
        fs::write(&path, CONFIG).unwrap();
        for (file, dir, allowed) in [
            (0o644, 0o755, true),
            (0o600, 0o700, true),
            (0o664, 0o755, false),
            (0o646, 0o755, false),
            (0o644, 0o775, false),
            (0o644, 0o757, false),
        ] {
            set_mode(&path, file);
            set_mode(tmp.path(), dir);
            let read = read_config(&path);
            assert_eq!(read.is_ok(), allowed, "{file:o} in {dir:o}");
            if let Err(error) = read {
                assert!(error.to_string().contains("writable by nobody else"));
            }
        }
        set_mode(&path, 0o644);
        set_mode(tmp.path(), 0o755);
        let link = tmp.path().join("link.json");
        symlink(&path, &link).unwrap();
        for refused in [
            &link,
            &tmp.path().join("missing"),
            Path::new("supervise.json"),
        ] {
            assert!(read_config(refused).is_err(), "{}", refused.display());
        }
        assert!(read_config(tmp.path()).is_err());
    }

    #[test]
    fn a_configuration_has_a_largest_size() {
        let tmp = tempfile::tempdir().unwrap();
        set_mode(tmp.path(), 0o755);
        let path = tmp.path().join("supervise.json");
        for (extra, allowed) in [(-1, true), (0, true), (1, false)] {
            let size = usize::try_from(65_536 + extra).unwrap();
            let blanks = " ".repeat(size - CONFIG.len());
            fs::write(&path, format!("{CONFIG}{blanks}")).unwrap();
            set_mode(&path, 0o644);
            assert_eq!(read_config(&path).is_ok(), allowed, "{size}");
        }
    }

    #[test]
    fn directories_are_made_once_and_never_taken_from_others() {
        let tmp = tempfile::tempdir().unwrap();
        let own = tmp.path().join("own");
        for _ in 0..2 {
            make_own_dir(&own, 0o755).unwrap();
        }
        set_mode(&own, 0o777);
        assert!(make_own_dir(&own, 0o755).is_err());
        let link = tmp.path().join("link");
        symlink(tmp.path(), &link).unwrap();
        assert!(make_own_dir(&link, 0o755).is_err());
        assert!(make_own_dir(&tmp.path().join("a/b"), 0o755).is_err());
    }
}
