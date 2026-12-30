//! What the file system of a copy takes for the same name.
//!
//! Most disks of Linux tell all names apart. ext4 does not in a directory with the attribute
//! `casefold`, and XFS does not if it was made with `-n version=ci`. So this is tried, and not
//! taken from the system or the kind of the file system.

use super::disk::{at, is_replaced, Disk, OWN_DIR};
use space_core::{shared::Folding, Result};

/// A file that is created for a moment, and another spelling of its name.
type Trial = (&'static str, &'static str);

/// Files that [`find_folding`] can leave after a crash, in the directory of the daemon.
pub(super) const TRIAL_FILES: [&str; 2] = [CASE.0, FORM.0];

const CASE: Trial = ("case", "CASE");
/// The same letter in one character, and in two.
const FORM: Trial = ("form-\u{e9}", "form-e\u{301}");

/// Find out what the disk ignores in the names of files. One at a time may do this for a copy.
pub fn find_folding(disk: &Disk) -> Result<Folding> {
    Ok(Folding {
        ignores_case: is_one_file(disk, CASE)?,
        ignores_form: is_one_file(disk, FORM)?,
    })
}

fn is_one_file(disk: &Disk, (name, other): Trial) -> Result<bool> {
    let [path, other] = [name, other].map(|name| format!("{OWN_DIR}/{name}"));
    let tried = || {
        delete_if_there(disk, &path)?;
        drop(disk.create_file(&path)?);
        let found = disk.state(&other);
        delete_if_there(disk, &path)?;
        found
    };
    let found = tried().map_err(|err| at("try names with", &path, &err))?;
    Ok(found.is_some())
}

fn delete_if_there(disk: &Disk, path: &str) -> std::io::Result<()> {
    match disk.delete_file(path) {
        Err(err) if !is_replaced(&err) => Err(err),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The answer is that of the disk on which the tests run, whichever that is.
    #[test]
    fn it_is_found_out_what_the_disk_ignores() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(OWN_DIR)).unwrap();
        let disk = Disk::open_root(dir.path()).unwrap();
        fs::write(dir.path().join("Foo"), "").unwrap();
        fs::write(dir.path().join("e\u{301}"), "").unwrap();
        let expected = Folding {
            ignores_case: dir.path().join("fOO").exists(),
            ignores_form: dir.path().join("\u{e9}").exists(),
        };
        // An earlier try has left its file.
        fs::write(dir.path().join(OWN_DIR).join(CASE.0), "").unwrap();
        for _ in 0..2 {
            assert_eq!(find_folding(&disk).unwrap(), expected);
        }
        let left = fs::read_dir(dir.path().join(OWN_DIR)).unwrap();
        assert_eq!(left.count(), 0);
        fs::remove_dir(dir.path().join(OWN_DIR)).unwrap();
        assert!(find_folding(&disk).is_err());
    }
}
