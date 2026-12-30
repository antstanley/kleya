//! The stored contents of a Library: `<state_dir>/library/<digest>/`.
//!
//! Servers of plugins run from there, and a change that fails is undone from there.

use super::{
    record::{digest, FileRecord, Record, Source},
    tree::{Found, Tree},
    FILE_MODE, PROGRAM_MODE,
};
use crate::failure;
use kleya_core::{Blake3Digest, Result};
use node_core::library::{
    harness::plugin_data_directories,
    limits::{LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_INDEX_BYTES_MAX},
    Library, LibraryIndex,
};
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

const LIBRARY: &str = "library";
/// Contents that are not complete yet. No digest and no other name is equal to it.
const INCOMING: &str = "library/incoming";
const DATA: &str = "library/data";
/// An empty directory in which servers with a secret start, so that no file of a project decides
/// what gets it.
const START_NAME: &str = "start";
/// No path of the index is equal to it, because each begins with `skills/` or `plugins/`.
const INDEX: &str = "index.json";

/// The stored contents, and the directories that go with them.
pub struct Contents<'a> {
    pub tree: &'a Tree,
    pub state: &'a Path,
}

/// What is stored for a digest.
pub enum Stored {
    Whole(Box<Library>),
    Damaged,
    Missing,
}

fn directory(digest: &Blake3Digest) -> String {
    format!("{LIBRARY}/{digest}")
}

/// Permission bits of a file that Kleya writes.
pub const fn mode(is_executable: bool) -> u32 {
    if is_executable {
        PROGRAM_MODE
    } else {
        FILE_MODE
    }
}

impl Contents<'_> {
    /// Path of the contents, for a person or a program.
    pub fn path(&self, digest: &Blake3Digest) -> PathBuf {
        self.state.join(directory(digest))
    }

    /// Path of the directory in which a server with a secret starts if nothing names another.
    pub fn start_directory(&self) -> PathBuf {
        self.state.join(LIBRARY).join(START_NAME)
    }

    pub fn has_start_directory(&self) -> Result<bool> {
        self.tree.has_directory(&format!("{LIBRARY}/{START_NAME}"))
    }

    pub fn create_start_directory(&self) -> Result<()> {
        self.tree
            .create_directory(&format!("{LIBRARY}/{START_NAME}"))
    }

    /// Store the contents of a Library, unless they are there and complete.
    pub fn install(&self, library: &Library) -> Result<()> {
        for needed in plugin_data_directories(library) {
            self.tree.create_directory(&format!("{DATA}/{needed}"))?;
        }
        let stored = self.load(library.digest())?;
        if matches!(stored, Stored::Whole(_)) {
            return Ok(());
        }
        self.remove(INCOMING)?;
        let index = library.index().to_canonical_json()?;
        self.write(INDEX, &index, FILE_MODE)?;
        for (file, (path, bytes)) in library.index().files.iter().zip(library.files()) {
            debug_assert_eq!(file.path, path);
            self.write(path, bytes, mode(file.executable))?;
        }
        self.tree.sync()?;
        let to = directory(library.digest());
        // Nothing is there, or something that is damaged.
        self.remove(&to)?;
        self.tree.rename_directory(INCOMING, &to)?;
        self.tree.sync()
    }

    fn write(&self, path: &str, bytes: &[u8], mode: u32) -> Result<()> {
        let path = format!("{INCOMING}/{path}");
        if self.tree.write(&path, (bytes, mode), (&Found::Absent, 0))? {
            return Ok(());
        }
        Err(failure(
            "another program writes into the state directory of Kleya",
        ))
    }

    /// Read the contents for a digest, and check every byte and mode.
    pub fn load(&self, wanted: &Blake3Digest) -> Result<Stored> {
        let at = directory(wanted);
        if !self.tree.has_directory(&at)? {
            return Ok(Stored::Missing);
        }
        let read = |path: &str, mode: u32, max: usize| {
            let found = self.tree.read(&format!("{at}/{path}"), max)?;
            Ok::<_, kleya_core::Error>(match found {
                Found::File { bytes, mode: now } if now == mode => Some(bytes),
                _ => None,
            })
        };
        let Some(json) = read(INDEX, FILE_MODE, LIBRARY_INDEX_BYTES_MAX)? else {
            return Ok(Stored::Damaged);
        };
        let Ok(index) = LibraryIndex::from_canonical_json(&json) else {
            return Ok(Stored::Damaged);
        };
        let Ok(length) = u32::try_from(json.len()) else {
            return Ok(Stored::Damaged);
        };
        let mut bundle = length.to_be_bytes().to_vec();
        bundle.extend_from_slice(&json);
        for file in &index.files {
            let left = LIBRARY_BUNDLE_BYTES_MAX.saturating_sub(bundle.len());
            match read(&file.path, mode(file.executable), left)? {
                Some(bytes) => bundle.extend_from_slice(&bytes),
                None => return Ok(Stored::Damaged),
            }
        }
        if digest(&bundle) != *wanted {
            return Ok(Stored::Damaged);
        }
        Ok(Library::unpack(bundle)
            .map_or(Stored::Damaged, |library| Stored::Whole(Box::new(library))))
    }

    /// The bytes of a file that Kleya writes for `record`.
    pub fn bytes(&self, file: &FileRecord, record: &Record) -> Result<Vec<u8>> {
        let path = match &file.source {
            Source::Text(text) if digest(text.as_bytes()) == file.blake3 => {
                return Ok(text.clone().into_bytes());
            }
            Source::Text(_) => return Err(damaged()),
            Source::Bundle(path) => path,
        };
        // A file that was left over from the Library before is only there.
        for stored in [Some(&record.digest), record.previous.as_ref()]
            .into_iter()
            .flatten()
        {
            let at = format!("{}/{path}", directory(stored));
            if let Found::File { bytes, .. } = self.tree.read(&at, LIBRARY_BUNDLE_BYTES_MAX)? {
                if digest(&bytes) == file.blake3 {
                    return Ok(bytes);
                }
            }
        }
        Err(damaged())
    }

    /// Remove everything that belongs neither to the attached Library nor to the one before it.
    pub fn clean(&self, attached: Option<&Record>) -> Result<()> {
        let Some(record) = attached else {
            return self.remove(LIBRARY);
        };
        let mut kept: BTreeSet<String> = [Some(&record.digest), record.previous.as_ref()]
            .into_iter()
            .flatten()
            .map(ToString::to_string)
            .collect();
        kept.extend(["data".into(), START_NAME.into()]);
        self.keep_only(LIBRARY, &kept)?;
        if record.set.is_some() {
            // An operator who tries another Library for a while gets everything back.
            return Ok(());
        }
        let plugins = record.plugins.iter().map(ToString::to_string).collect();
        self.keep_only(DATA, &plugins)
    }

    /// Names of the plugins that have a data directory.
    pub fn data(&self) -> Result<Vec<String>> {
        self.tree.names(DATA)
    }

    /// Path of the data directory of a plugin.
    pub fn data_path(&self, plugin: &str) -> PathBuf {
        self.state.join(DATA).join(plugin)
    }

    fn keep_only(&self, directory: &str, kept: &BTreeSet<String>) -> Result<()> {
        if !self.tree.has_directory(directory)? {
            return Ok(());
        }
        for entry in fs::read_dir(self.state.join(directory))? {
            let name = entry?.file_name();
            if !name.to_str().is_some_and(|name| kept.contains(name)) {
                remove_all(&self.state.join(directory).join(name))?;
            }
        }
        Ok(())
    }

    fn remove(&self, path: &str) -> Result<()> {
        assert!(
            path.starts_with(LIBRARY),
            "only what belongs to the Library"
        );
        remove_all(&self.state.join(path))
    }
}

/// Remove a file, a link or a directory with its contents. A link is never followed.
pub fn remove_all(path: &Path) -> Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn damaged() -> kleya_core::Error {
    failure("the stored contents of the Library are damaged")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn everything_is_removed_but_nothing_behind_a_link() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        fs::create_dir_all(at("directory/below")).unwrap();
        fs::write(at("directory/below/file"), "x").unwrap();
        fs::write(at("file"), "x").unwrap();
        fs::create_dir(at("outside")).unwrap();
        fs::write(at("outside/kept"), "x").unwrap();
        symlink(at("outside"), at("link")).unwrap();
        for name in ["directory", "file", "link", "absent"] {
            remove_all(&at(name)).unwrap();
            assert!(fs::symlink_metadata(at(name)).is_err(), "{name}");
        }
        assert!(at("outside/kept").exists());
        // Any other failure is one.
        remove_all(&at("outside/kept/below")).unwrap_err();
    }
}
