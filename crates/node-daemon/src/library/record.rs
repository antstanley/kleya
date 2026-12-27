//! What Kleya wrote on this Node, and the journal of a change that is under way.

use super::tree::Found;
use crate::failure;
use kleya_core::{Blake3Digest, LibraryName, Result};
use node_core::library::{
    config::{Entry, Fields},
    harness::ConfigFormat,
    LibraryLabel, LibraryServerName,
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
    /// Every path that the record names, below the home directory.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files
            .keys()
            .chain(self.configs.keys())
            .map(String::as_str)
    }
}

/// Read a record or journal that only Kleya writes.
pub fn parse<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    let damaged = || {
        failure(
            "the record of the Library is damaged or was written by another version of kleya-noded",
        )
    };
    serde_json::from_slice(bytes).map_err(|_| damaged())
}
