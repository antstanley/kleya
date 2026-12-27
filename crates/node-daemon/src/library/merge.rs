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

#[cfg(test)]
mod tests {
    use super::*;
    use node_core::library::harness::ConfigFormat;
    use serde_json::{json, Value};

    fn config(entry: &Value) -> ConfigRecord {
        let name = LibraryServerName::new("docs").unwrap();
        ConfigRecord {
            format: ConfigFormat::Jsonc,
            keys: vec!["servers".into()],
            kept: 1,
            created: false,
            entries: BTreeMap::from([(name, entry.as_object().unwrap().clone())]),
        }
    }

    /// Merge into a file with the entry `now`. Returns the entry after it, if the file changes.
    fn merge(
        now: &Value,
        (from, to): (Option<&Value>, Option<&Value>),
        seen: Option<&Value>,
    ) -> (Option<Value>, usize) {
        let (from, to) = (from.map(config), to.map(config));
        let seen = seen.map(|seen| {
            let entry = Entry::Fields(seen.as_object().unwrap().clone());
            let name = LibraryServerName::new("docs").unwrap();
            BTreeMap::from([(name, entry_digest(Some(&entry)))])
        });
        let sides = Sides {
            from: from.as_ref(),
            to: to.as_ref(),
            seen: seen.as_ref(),
        };
        let text = json!({ "servers": { "docs": now } }).to_string();
        let merged = sides.merge(Some(text.as_bytes())).unwrap();
        let bytes = merged.bytes.unwrap();
        assert_eq!(merged.is_changed, bytes != text.as_bytes());
        let after: Value = serde_json::from_slice(&bytes).unwrap();
        let entry = after["servers"]["docs"].clone();
        (merged.is_changed.then_some(entry), merged.strange.len())
    }

    #[test]
    fn an_entry_changes_only_on_its_way() {
        let (one, both) = (json!({ "url": "1" }), json!({ "url": "1", "headers": "h" }));
        let with_own = json!({ "url": "1", "mine": true });
        let sides = (Some(&both), Some(&one));
        // An update that only drops a field drops it.
        assert_eq!(merge(&both, sides, None), (Some(one.clone()), 0));
        // It is complete, with a field of the user too, or it needs nothing.
        assert_eq!(merge(&one, sides, None), (None, 0));
        assert_eq!(merge(&with_own, sides, None), (None, 0));
        assert_eq!(merge(&with_own, (Some(&one), Some(&one)), None), (None, 0));
        assert_eq!(merge(&one, (None, Some(&one)), None), (None, 0));
    }

    #[test]
    fn consent_is_only_for_the_entry_that_was_seen() {
        let (old, new) = (json!({ "url": "1" }), json!({ "url": "2" }));
        let (seen, other) = (json!({ "url": "mine" }), json!({ "url": "later" }));
        let sides = (Some(&old), Some(&new));
        assert_eq!(merge(&seen, sides, None), (None, 1));
        assert_eq!(merge(&seen, sides, Some(&seen)), (Some(new.clone()), 0));
        assert_eq!(merge(&other, sides, Some(&seen)), (None, 1));
    }
}
