//! Which entries of a configuration file change, whoever else has changed the file.

use super::record::{entry_digest, ConfigRecord};
use kleya_core::Blake3Digest;
use node_core::library::{
    config::{has_fields, ConfigFile, Edited, Entry, Fields},
    LibraryCause, LibraryServerName,
};
use std::collections::{BTreeMap, BTreeSet};

type SeenEntries = BTreeMap<LibraryServerName, Option<Blake3Digest>>;

/// The entries of one file before and after a change.
#[derive(Clone, Copy)]
pub struct Sides<'a> {
    pub from: Option<&'a ConfigRecord>,
    pub to: Option<&'a ConfigRecord>,
    pub seen: Option<&'a SeenEntries>,
}

/// The file after a change.
#[derive(Debug, PartialEq, Eq)]
pub struct Merged {
    /// New contents, or none if the file is to be removed.
    pub bytes: Option<Vec<u8>>,
    /// Whether they differ from those on the disk.
    pub is_changed: bool,
    /// Entries that are neither as before nor as after the change. They are left as they are.
    pub strange: Vec<LibraryServerName>,
}

/// Where an entry is on its way from one side to the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Begins,
    Done,
    Strange,
}

impl<'a> Sides<'a> {
    pub fn names(&self) -> BTreeSet<&'a LibraryServerName> {
        let sides = self.from.into_iter().chain(self.to);
        sides.flat_map(|side| side.entries.keys()).collect()
    }

    /// The record that says how the file and its tables came to be.
    pub fn record(&self) -> Edited<&'a ConfigRecord> {
        self.to.or(self.from).ok_or(LibraryCause::Shape)
    }

    /// Carry the change out in `bytes`, which is none if there is no file.
    pub fn merge(&self, bytes: Option<&[u8]>) -> Edited<Merged> {
        let record = self.record()?;
        let keys: Vec<&str> = record.keys.iter().map(String::as_str).collect();
        let mut file = ConfigFile::open(bytes, record.format, &keys)?;
        let mut is_changed = false;
        let mut strange = Vec::new();
        for name in self.names() {
            let entry = file.entry(name)?;
            match self.progress(name, entry.as_ref()) {
                Progress::Done => continue,
                Progress::Strange => {
                    strange.push(name.clone());
                    continue;
                }
                Progress::Begins => is_changed = true,
            }
            let (from, to) = (fields_of(self.from, name), fields_of(self.to, name));
            let Some(to) = to else {
                file.remove(name)?;
                continue;
            };
            if entry == Some(Entry::Other) {
                file.remove(name)?;
            }
            // An entry that somebody has removed or replaced has no field left to take away.
            let from = from.filter(|_| matches!(entry, Some(Entry::Fields(_))));
            let gone = from.into_iter().flat_map(Fields::keys);
            let gone: Vec<&str> = gone
                .filter(|key| !to.contains_key(*key))
                .map(String::as_str)
                .collect();
            file.set(name, &gone, to)?;
        }
        if !is_changed {
            let bytes = bytes.map(<[u8]>::to_vec);
            return Ok(Merged {
                bytes,
                is_changed,
                strange,
            });
        }
        file.prune(record.kept)?;
        let is_removed = record.created && file.is_blank();
        let bytes = if is_removed {
            None
        } else {
            Some(file.finish()?)
        };
        Ok(Merged {
            bytes,
            is_changed,
            strange,
        })
    }

    fn progress(&self, name: &LibraryServerName, entry: Option<&Entry>) -> Progress {
        let (from, to) = (fields_of(self.from, name), fields_of(self.to, name));
        let is_obsolete = |now: &Fields| {
            let mut before = from.into_iter().flat_map(Fields::keys);
            before.any(|key| now.contains_key(key) && !to.is_some_and(|to| to.contains_key(key)))
        };
        let is_done = match (entry, to) {
            (None, None) => true,
            (Some(Entry::Fields(now)), Some(to)) => has_fields(now, to) && !is_obsolete(now),
            _ => false,
        };
        if is_done {
            return Progress::Done;
        }
        let was_seen = self.seen.and_then(|seen| seen.get(name));
        if is_as_written(entry, from) || was_seen.is_some_and(|seen| *seen == entry_digest(entry)) {
            return Progress::Begins;
        }
        Progress::Strange
    }
}

pub fn fields_of<'a>(
    record: Option<&'a ConfigRecord>,
    name: &LibraryServerName,
) -> Option<&'a Fields> {
    record.and_then(|record| record.entries.get(name))
}

/// Whether an entry has the fields that Kleya wrote, or is not there if Kleya wrote none.
pub fn is_as_written(entry: Option<&Entry>, written: Option<&Fields>) -> bool {
    match (entry, written) {
        (None, None) => true,
        (Some(Entry::Fields(now)), Some(written)) => has_fields(now, written),
        _ => false,
    }
}
