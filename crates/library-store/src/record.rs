//! What Kleya wrote on this Node, and the journal of a change that is under way.

use super::tree::Found;
use crate::{
    failure,
    home::Home,
    ignore::IgnoreRecord,
    permissions::{Allowed, Permissions},
    places::{moved, Places},
    plan::follow_names,
};
use kleya_core::{Blake3Digest, LibraryName, Result};
use node_core::library::{
    config::{Entry, Fields},
    harness::ConfigFormat,
    HarnessId, LibraryLabel, LibraryServerName,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Version of `library.json` and of the journal.
pub const VERSION: u8 = 1;

/// The Library that is attached, and every item that Kleya wrote for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub version: u8,
    pub name: LibraryName,
    pub digest: Blake3Digest,
    /// The Library before this one, whose servers may still run.
    pub previous: Option<Blake3Digest>,
    pub plugins: Vec<LibraryLabel>,
    /// Files by their path below the home directory.
    pub files: BTreeMap<String, FileRecord>,
    /// Entries by the path of their configuration file below the home directory.
    pub configs: BTreeMap<String, ConfigRecord>,
    /// Directories that Kleya created, below the home directory.
    pub directories: BTreeSet<String>,
    /// What only the set of an operator has, on their own machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<SetRecord>,
}

/// What `kleya library use` was asked for, and what it needs to bring back the files from before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetRecord {
    /// Absolute path from which the Library was read.
    pub source: String,
    /// The harnesses that got it, sorted.
    pub harnesses: Vec<HarnessId>,
    /// Where their files are. Every path of the record is a real one.
    pub places: Places,
    /// Absolute path of `kleya` in the entries of servers that get secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kleya: Option<String>,
    /// Servers that may get secrets.
    #[serde(default, skip_serializing_if = "Permissions::is_empty")]
    pub permissions: Permissions,
    /// Copies of configuration files from before the first change, by the path of the file.
    pub originals: BTreeMap<String, OriginalRecord>,
    /// What Kleya added to ignore files, by their path. Only in a project.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ignores: BTreeMap<String, IgnoreRecord>,
    /// Paths that Kleya has given up, because the repository of the project has them now.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub given_up: BTreeSet<String>,
}

/// The copy of a configuration file, which is of use while the file is as Kleya wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginalRecord {
    /// Digest of the copy.
    pub blake3: Blake3Digest,
    /// Digest of the file with the entries of Kleya.
    pub written: Blake3Digest,
}

/// Two files that are about to be exchanged. If the process ends right after it, this says whether
/// the file that came out is one that another program had just written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exchange {
    pub path: String,
    /// The file that the new contents were made from.
    pub from: Blake3Digest,
    /// The new contents, or none if the file is removed.
    pub to: Option<Blake3Digest>,
}

/// A file that belongs to Kleya as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRecord {
    pub blake3: Blake3Digest,
    pub mode: u32,
    pub source: Source,
}

/// Where the bytes of a file come from if it has to be written again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// A file of the stored contents.
    Bundle(String),
    /// Text that an adapter wrote.
    Text(String),
}

/// Entries of servers in a file that also holds the settings of the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigRecord {
    pub format: ConfigFormat,
    pub keys: Vec<String>,
    /// How many of the tables that lead to the servers were there before.
    pub kept: usize,
    /// Whether Kleya created the file.
    pub created: bool,
    /// The fields that Kleya wrote for each server.
    pub entries: BTreeMap<LibraryServerName, Fields>,
}

/// A change that has begun. The state before it is in `library.json` until it is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub version: u8,
    /// The state after the change, which is none for a detach.
    pub next: Option<Record>,
    /// Items that were changed on the Node and that the operator agreed to overwrite.
    pub seen: Seen,
}

/// Items as they were when the change began, if that was not as Kleya wrote them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seen {
    pub files: BTreeMap<String, SeenFile>,
    /// Digest of each entry with all its fields, or none if it was gone.
    pub entries: BTreeMap<String, BTreeMap<LibraryServerName, Option<Blake3Digest>>>,
}

/// Enough of a file to know it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SeenFile {
    Absent,
    File { blake3: Blake3Digest, mode: u32 },
    Large { size: u64, mode: u32 },
}

pub fn digest(bytes: &[u8]) -> Blake3Digest {
    Blake3Digest::from_bytes(blake3::hash(bytes).as_bytes())
}

impl FileRecord {
    /// Whether the file on the disk is as Kleya wrote it.
    pub fn is_at(&self, found: &Found) -> bool {
        matches!(found, Found::File { bytes, mode }
            if *mode == self.mode && digest(bytes) == self.blake3)
    }

    /// Whether both stand for the same file, wherever its bytes come from.
    pub fn is_same(&self, other: &Self) -> bool {
        self.blake3 == other.blake3 && self.mode == other.mode
    }
}

impl SeenFile {
    /// Describe a file, unless it is something that is never replaced.
    pub fn of(found: &Found) -> Option<Self> {
        match found {
            Found::Absent => Some(Self::Absent),
            Found::File { bytes, mode } => Some(Self::File {
                blake3: digest(bytes),
                mode: *mode,
            }),
            Found::Large { size, mode } => Some(Self::Large {
                size: *size,
                mode: *mode,
            }),
            Found::Refused(_) => None,
        }
    }
}

/// Digest of an entry with all its fields. The entry itself can hold a secret of the user, so the
/// journal does not repeat it.
pub fn entry_digest(entry: Option<&Entry>) -> Option<Blake3Digest> {
    entry.map(|entry| match entry {
        Entry::Fields(fields) => digest(serde_json::json!(fields).to_string().as_bytes()),
        Entry::Other => digest(b"other"),
    })
}

impl Record {
    /// Where the files are. Those of a Node are where the adapters say.
    pub fn places(&self) -> Places {
        let set = self.set.as_ref();
        set.map_or_default(|set| set.places.clone())
    }

    /// Who may get secrets.
    pub fn allowed(&self) -> Allowed {
        self.set.as_ref().map_or_default(Allowed::of)
    }

    /// Whether both are for the same Library in the same harnesses and places.
    pub fn is_same_request(&self, other: &Self) -> bool {
        let request = |record: &Self| {
            let set = record.set.clone();
            set.map(|set| {
                let allowed = Allowed::of(&set);
                (set.source, set.harnesses, set.places, allowed)
            })
        };
        self.digest == other.digest && request(self) == request(other)
    }

    /// Rename every item at or below `from`, because its directory was moved to `to`.
    pub fn follow_directory(&mut self, from: &str, to: &str) {
        fn follow<T>(items: &mut BTreeMap<String, T>, from: &str, to: &str) {
            let old = std::mem::take(items).into_iter();
            items.extend(old.map(|(path, item)| (moved(&path, from, to).unwrap_or(path), item)));
        }
        follow(&mut self.files, from, to);
        follow(&mut self.configs, from, to);
        let directories = std::mem::take(&mut self.directories).into_iter();
        let directories = directories.map(|path| moved(&path, from, to).unwrap_or(path));
        self.directories = directories.collect();
        if let Some(set) = &mut self.set {
            set.places.follow(from, to);
            follow(&mut set.originals, from, to);
        }
    }

    /// Follow configuration files that the user has given their other name.
    pub fn follow_names(&mut self, home: &Home) -> Result<()> {
        let places = self.places();
        follow_names(home, &places, &mut self.configs)?;
        match &mut self.set {
            Some(set) => follow_names(home, &places, &mut set.originals),
            None => Ok(()),
        }
    }

    /// The copy of the configuration file at `path` from before the first change.
    pub fn original(&self, path: &str) -> Option<&OriginalRecord> {
        self.set.as_ref()?.originals.get(path)
    }

    /// Ignore files with lines of Kleya.
    pub fn ignores(&self) -> impl Iterator<Item = (&String, &IgnoreRecord)> {
        self.set.iter().flat_map(|set| &set.ignores)
    }

    pub fn ignore(&self, path: &str) -> Option<&IgnoreRecord> {
        self.set.as_ref()?.ignores.get(path)
    }

    /// Every path that the record names, below the home directory.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files
            .keys()
            .chain(self.configs.keys())
            .chain(self.ignores().map(|(path, _)| path))
            .map(String::as_str)
    }
}

/// Read a record or journal that only Kleya writes.
pub fn parse<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    let damaged = || {
        failure("the record of the Library is damaged or was written by another version of Kleya")
    };
    serde_json::from_slice(bytes).map_err(|_| damaged())
}
