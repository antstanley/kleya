//! Deleting a copy itself, once its trees have ended or because its user has given them up.
//!
//! Its `copy-id` goes last. Until then every later try can tell that the directory is the copy.

use super::{
    disk::{at, is_replaced, Disk, COPY_ID_FILE, OWN_DIR},
    end::{delete_all, delete_but, keep_leaving, kept_aside},
    names::TRIAL_FILES,
    place::with_open_dir,
};
use space_core::{
    local_copy::{CopyProblem, CopyProblemReason},
    model::LocalCopyRecord,
    Result, SpaceError,
};
use space_nfs::{crash_point, QUARANTINE_PATH};
use std::{fs, io, os::unix::fs::PermissionsExt, path::Path};

/// Directories of a copy that has no `copy-id`.
const SHELL_DIRS: [&str; 2] = [OWN_DIR, "ws"];
const OWNER_ALL: u32 = 0o700;
/// Files that a daemon can leave beside the `copy-id` if it is killed.
const OWN_FILES: [&str; 4] = ["clock", "signers", TRIAL_FILES[0], TRIAL_FILES[1]];
/// Directories that are empty once all trees have ended, the inner ones first.
const EMPTY_DIRS: [&str; 4] = [".kleya/ended/ws", ".kleya/ended", QUARANTINE_PATH, "ws"];

fn fail(path: &str, err: &io::Error) -> SpaceError {
    at("delete", path, err)
}

fn is_gone(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
}

/// Whether nothing is at `path` but directories that a copy has before its `copy-id` is there, and
/// after it is gone.
fn is_shell(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(err) if is_gone(&err) => return Ok(true),
        Err(err) => return Err(err),
        Ok(there) if !there.is_dir() => return Ok(false),
        Ok(_) => {}
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let is_own = SHELL_DIRS.iter().any(|dir| entry.file_name() == *dir);
        if !is_own || !entry.file_type()?.is_dir() || fs::read_dir(entry.path())?.next().is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Open the copy in `record`. `None` if nothing of it is left, as after a crash at its very end or
/// its very beginning.
///
/// Fails with `Validation` if the directory is not the copy. Then nothing in it may be deleted.
pub fn open_left(record: &LocalCopyRecord) -> Result<Option<Disk>> {
    let path = &record.path;
    if !is_shell(path).map_err(|err| fail(&path.display().to_string(), &err))? {
        return Disk::open(path, &record.copy_id).map(Some);
    }
    if path.is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(OWNER_ALL))?;
        for dir in SHELL_DIRS {
            delete_empty(&path.join(dir))?;
        }
        delete_empty(path)?;
    }
    Ok(None)
}

fn delete_empty(path: &Path) -> Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if is_gone(&err) => Ok(()),
        // The directory above belongs to somebody else, who has made this one for the copy.
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(err) => Err(fail(&path.display().to_string(), &err)),
    }
}

/// Delete the copy at `path`, whose trees have all ended. If a program has put anything else into
/// it, that is returned, and the copy stays.
pub fn close(disk: &Disk, path: &Path) -> Result<Vec<CopyProblem>> {
    delete_all(disk, &format!("{OWN_DIR}/new"))?;
    keep_leaving(disk)?;
    let aside = kept_aside(disk)?;
    if aside.count() > 0 {
        return Ok(aside.named().to_vec());
    }
    let mut kept = Vec::new();
    for dir in EMPTY_DIRS {
        let above = dir.rsplit_once('/').map_or("", |(above, _)| above);
        let delete = || disk.delete_dir(dir);
        let deleted = if matches!(above, "" | "ws") {
            with_open_dir(disk, above, delete)
        } else {
            delete()
        };
        match deleted {
            Ok(()) => {}
            Err(err) if is_replaced(&err) => {}
            Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {
                let names = disk.names(dir).map_err(|err| fail(dir, &err))?;
                kept.extend(names.iter().map(|name| format!("{dir}/{name}")));
            }
            Err(err) => return Err(fail(dir, &err)),
        }
    }
    // The directories above are reported by what is in them.
    kept.retain(|path| !EMPTY_DIRS.contains(&path.as_str()));
    let names = disk.names("").map_err(|err| fail("", &err))?;
    let own = [OWN_DIR, "ws"];
    kept.extend(
        names
            .into_iter()
            .filter(|name| !own.contains(&name.as_str())),
    );
    if !kept.is_empty() {
        let reason = CopyProblemReason::Kept;
        let problem = |path| CopyProblem { path, reason };
        return Ok(kept.into_iter().map(problem).collect());
    }
    delete_shell(disk, path)?;
    Ok(Vec::new())
}

/// Delete the copy at `path` with everything in it, also what is stored nowhere else.
pub fn discard(disk: &Disk, path: &Path) -> Result<()> {
    delete_but(disk, COPY_ID_FILE)?;
    crash_point();
    delete_shell(disk, path)
}

/// Delete the `copy-id`, and the directories that are then empty.
fn delete_shell(disk: &Disk, path: &Path) -> Result<()> {
    for file in OWN_FILES {
        match disk.delete_file(&format!("{OWN_DIR}/{file}")) {
            Err(err) if !is_replaced(&err) => return Err(fail(OWN_DIR, &err)),
            _ => {}
        }
    }
    crash_point();
    disk.delete_file(COPY_ID_FILE)
        .map_err(|err| fail(COPY_ID_FILE, &err))?;
    crash_point();
    with_open_dir(disk, "", || disk.delete_dir(OWN_DIR)).map_err(|err| fail(OWN_DIR, &err))?;
    delete_empty(path)
}
