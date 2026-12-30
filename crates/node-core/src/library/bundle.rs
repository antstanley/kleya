//! A Library with its contents, and the bundle that carries it to a Node.
//!
//! A bundle is the length of the index as four bytes, big-endian, the index as canonical JSON,
//! and the bytes of each file in the order of the index.

use super::{
    index::{canonical_json, IndexedFile, IndexedServer, LibraryIndex},
    limits::{LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_INDEX_BYTES_MAX},
    names::{LibraryServerName, SkillName},
    skill::{self, SKILL_FILE},
};
use crate::config_invalid;
use kleya_core::{Blake3Digest, Error, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::Range};

const LENGTH_BYTES: usize = 4;

/// A valid Library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    index: LibraryIndex,
    bundle: Vec<u8>,
    /// Where the contents of each file are in the bundle, in the order of the index.
    ranges: Vec<Range<usize>>,
    digest: Blake3Digest,
}

/// What the digest of a server covers, apart from the contents of the files.
#[derive(Serialize)]
struct ServerDefinition<'a> {
    entry: &'a IndexedServer,
    /// Every file of its plugin, in the order of the index.
    files: Vec<&'a IndexedFile>,
}

/// Size and digest of a bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryPayload {
    /// Size in bytes (`1..=16_777_216`).
    pub size: usize,
    /// The Library digest.
    pub blake3: Blake3Digest,
}

impl LibraryPayload {
    /// Check the size.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if it is zero or above `LIBRARY_BUNDLE_BYTES_MAX`.
    pub fn validate(&self) -> Result<()> {
        if !(1..=LIBRARY_BUNDLE_BYTES_MAX).contains(&self.size) {
            return Err(too_large());
        }
        Ok(())
    }
}

fn too_large() -> Error {
    config_invalid(format!(
        "the Library must have at most {LIBRARY_BUNDLE_BYTES_MAX} bytes with its index"
    ))
}

impl Library {
    /// Pack an index and the contents of its files, and check them like a received bundle.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] for a broken rule or a Library that is too large.
    ///
    /// # Panics
    ///
    /// Never, unless the size of the bundle was counted wrongly.
    pub fn pack(index: &LibraryIndex, contents: &BTreeMap<String, Vec<u8>>) -> Result<Self> {
        let json = index.to_canonical_json()?;
        let length = u32::try_from(json.len()).map_err(|_| too_large())?;
        let files: usize = contents.values().map(Vec::len).sum();
        let size = LENGTH_BYTES + json.len() + files;
        if size > LIBRARY_BUNDLE_BYTES_MAX {
            return Err(too_large());
        }
        let mut bundle = Vec::with_capacity(size);
        bundle.extend_from_slice(&length.to_be_bytes());
        bundle.extend_from_slice(&json);
        for file in contents.values() {
            bundle.extend_from_slice(file);
        }
        assert_eq!(bundle.len(), size);
        let library = Self::unpack(bundle)?;
        debug_assert_eq!(library.index, *index);
        Ok(library)
    }

    /// Read a bundle and apply every rule for its index, literals, paths and skills.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if the bundle is damaged or breaks a rule.
    pub fn unpack(bundle: Vec<u8>) -> Result<Self> {
        if bundle.len() > LIBRARY_BUNDLE_BYTES_MAX {
            return Err(too_large());
        }
        let damaged = || config_invalid("the bundle does not match its index");
        let (length, rest) = bundle
            .split_first_chunk::<LENGTH_BYTES>()
            .ok_or_else(damaged)?;
        let length = usize::try_from(u32::from_be_bytes(*length)).map_err(|_| damaged())?;
        if length > LIBRARY_INDEX_BYTES_MAX {
            return Err(damaged());
        }
        let index = LibraryIndex::from_canonical_json(rest.get(..length).ok_or_else(damaged)?)?;
        let mut ranges = Vec::with_capacity(index.files.len());
        let mut at = LENGTH_BYTES + length;
        for file in &index.files {
            let end = at.checked_add(file.size).filter(|end| *end <= bundle.len());
            let end = end.ok_or_else(damaged)?;
            ranges.push(at..end);
            at = end;
        }
        if at != bundle.len() {
            return Err(damaged());
        }
        let digest = Blake3Digest::from_bytes(blake3::hash(&bundle).as_bytes());
        let library = Self {
            index,
            bundle,
            ranges,
            digest,
        };
        library.check_skills()?;
        Ok(library)
    }

    /// Check the files of every skill. A skill may contain more than instructions.
    fn check_skills(&self) -> Result<()> {
        for (name, directory) in &self.index.skills {
            let prefix = format!("{directory}/");
            for (path, contents) in self.files() {
                let Some(below) = path.strip_prefix(&prefix) else {
                    continue;
                };
                check_skill_file(name, path, below, contents)?;
            }
        }
        Ok(())
    }

    /// The index.
    #[must_use]
    pub fn index(&self) -> &LibraryIndex {
        &self.index
    }

    /// The bytes that are sent to a Node.
    #[must_use]
    pub fn bundle(&self) -> &[u8] {
        &self.bundle
    }

    /// The Library digest: the BLAKE3 digest of the bundle.
    #[must_use]
    pub fn digest(&self) -> &Blake3Digest {
        &self.digest
    }

    /// The digest of the whole definition of one server, or `None` if there is none of this name.
    ///
    /// It is that of a small bundle: the length of the definition as four bytes, big-endian, the
    /// definition as canonical JSON, and the bytes of each file of the plugin. Nothing else of the
    /// Library changes it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if the definition cannot be written as JSON.
    pub fn server_digest(&self, name: &LibraryServerName) -> Result<Option<Blake3Digest>> {
        let Some(entry) = self.index.servers.get(name) else {
            return Ok(None);
        };
        let prefix = entry.plugin.as_ref().map(|it| format!("plugins/{it}/"));
        let is_own = |path: &str| prefix.as_ref().is_some_and(|it| path.starts_with(it));
        let files = self.index.files.iter();
        let json = canonical_json(&ServerDefinition {
            entry,
            files: files.filter(|file| is_own(&file.path)).collect(),
        })?;
        let length = u32::try_from(json.len()).map_err(|_| too_large())?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(&length.to_be_bytes()).update(json.as_bytes());
        for (_, contents) in self.files().filter(|(path, _)| is_own(path)) {
            hasher.update(contents);
        }
        let digest = hasher.finalize();
        Ok(Some(Blake3Digest::from_bytes(digest.as_bytes())))
    }

    /// Size and digest of the bundle.
    #[must_use]
    pub fn payload(&self) -> LibraryPayload {
        LibraryPayload {
            size: self.bundle.len(),
            blake3: self.digest.clone(),
        }
    }

    /// The path and contents of every file, in the order of the index.
    pub fn files(&self) -> impl Iterator<Item = (&str, &[u8])> {
        let paths = self.index.files.iter().map(|file| file.path.as_str());
        paths.zip(self.ranges.iter().map(|range| &self.bundle[range.clone()]))
    }

    /// The contents of one file.
    #[must_use]
    pub fn contents(&self, path: &str) -> Option<&[u8]> {
        let files = &self.index.files;
        let at = files
            .binary_search_by(|file| file.path.as_str().cmp(path))
            .ok()?;
        self.bundle.get(self.ranges.get(at)?.clone())
    }
}

/// Check one file of the skill `name`, whose path in the skill is `below`.
fn check_skill_file(name: &SkillName, path: &str, below: &str, contents: &[u8]) -> Result<()> {
    if let Some(hidden) = below.split('/').find(|part| part.starts_with('.')) {
        return Err(config_invalid(format!(
            "the skill '{name}' contains '{hidden}'. Names that begin with '.' are refused, \
             because Claude Code loads '.claude-plugin' as a plugin"
        )));
    }
    if !is_skill_file(below) {
        return Ok(());
    }
    // Some harnesses look for skills at every depth, so the rules hold for each of these files.
    let found = skill::parse(contents).map_err(|error| skill::in_file(path, &error))?;
    if below == SKILL_FILE && found.name != *name {
        return Err(config_invalid(format!("{path}: its name is not '{name}'")));
    }
    Ok(())
}

/// Whether a harness could take the file for a `SKILL.md`, also where case does not matter.
pub(super) fn is_skill_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.eq_ignore_ascii_case(SKILL_FILE)
}
