//! Paths of the files of a Library, which can come from someone else.

use super::limits::LIBRARY_PATH_BYTES_MAX;
use crate::config_invalid;
use kleya_core::{Error, Result};
use std::collections::BTreeMap;

/// Names that are left out at every level, before any other rule applies.
pub const IGNORED_NAMES: [&str; 2] = [".git", ".DS_Store"];

/// Whether a file or directory of this name is left out of a Library.
#[must_use]
pub fn is_ignored(name: &str) -> bool {
    IGNORED_NAMES.contains(&name)
}

/// Accept a relative path of printable ASCII without `\`, whose parts are neither empty nor
/// `.` nor `..`.
///
/// # Errors
///
/// Returns [`Error::ConfigInvalid`] for any other path, or one above `LIBRARY_PATH_BYTES_MAX`.
pub fn safe_path(path: &str) -> Result<()> {
    if path.len() > LIBRARY_PATH_BYTES_MAX {
        return Err(config_invalid(format!(
            "a path is longer than {LIBRARY_PATH_BYTES_MAX} bytes: '{path}'"
        )));
    }
    let printable = path.bytes().all(|b| matches!(b, b' '..=b'~') && b != b'\\');
    if !printable || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err(config_invalid(format!(
            "'{path}' is not a relative path of printable ASCII without '\\', '.' and '..'"
        )));
    }
    debug_assert!(!path.is_empty() && !path.starts_with('/'));
    Ok(())
}

/// Accept files that can exist side by side on every file system.
///
/// # Errors
///
/// Returns [`Error::ConfigInvalid`] for an unsafe path, for two that differ only by case, and for
/// a file that is also a directory.
pub fn check_files<'a>(paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
    // The lower case of each file and directory, with its spelling and whether it is a file.
    let mut seen: BTreeMap<String, (&str, bool)> = BTreeMap::new();
    for path in paths {
        safe_path(path)?;
        let parents = path.match_indices('/').map(|(at, _)| (&path[..at], false));
        for (entry, is_file) in parents.chain([(path, true)]) {
            let known = seen.insert(entry.to_ascii_lowercase(), (entry, is_file));
            match known {
                Some((other, _)) if other != entry => {
                    return Err(clash(other, entry, "differ only by case"));
                }
                Some((other, was_file)) if was_file || is_file => {
                    return Err(clash(other, path, "cannot exist together"));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn clash(one: &str, other: &str, why: &str) -> Error {
    config_invalid(format!("the paths '{one}' and '{other}' {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_relative_printable_and_bounded() {
        for good in [
            "a",
            "a/b c/d.e",
            ".claude/skills",
            "a/~$!",
            "..a/b..",
            "a/...",
        ] {
            safe_path(good).unwrap();
        }
        for bad in [
            "",
            "/",
            "/a",
            "a/",
            "a//b",
            ".",
            "./a",
            "a/./b",
            "..",
            "../a",
            "a/../b",
            "a/..",
            "a\\b",
            "a\nb",
            "a\0",
            "a\u{7f}",
            "ä",
            "a\u{202e}b",
        ] {
            assert!(safe_path(bad).is_err(), "{bad:?}");
        }
        for length in [255, 256] {
            safe_path(&"a".repeat(length)).unwrap();
        }
        assert!(safe_path(&"a".repeat(257)).is_err());
    }

    #[test]
    fn files_can_exist_side_by_side_on_every_file_system() {
        check_files(["a/b", "a/c", "ab", "b/a/c"]).unwrap();
        for (files, reason) in [
            (["a/b", "a/B"], "case"),
            (["a/b", "A/c"], "case"),
            (["a/b/c", "a/B/d"], "case"),
            (["a", "a/b"], "together"),
            (["a/b", "a"], "together"),
            (["a", "a"], "together"),
            (["a", "../a"], "relative"),
        ] {
            let refused = check_files(files).unwrap_err().to_string();
            assert!(refused.contains(reason), "{files:?}: {refused}");
        }
    }

    #[test]
    fn only_two_names_are_ignored() {
        assert!(is_ignored(".git") && is_ignored(".DS_Store"));
        for kept in [".gitignore", ".Git", "git", ".claude-plugin", ""] {
            assert!(!is_ignored(kept), "{kept}");
        }
    }
}
