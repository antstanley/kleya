//! Copies of configuration files from before the first change: `<state_dir>/originals/`.
//!
//! To merge an entry can change the layout of a file. While the file is as Kleya wrote it, a new
//! set is therefore merged into the copy, and the bytes of the copy are written back at the end. A copy
//! can hold a secret of the operator. No error quotes it.

use crate::{
    failure,
    merge::Sides,
    record::{digest, ConfigRecord, OriginalRecord, Record},
    tree::{Found, Tree},
    FILE_MODE,
};
use kleya_core::{Blake3Digest, Result};
use node_core::library::limits::LIBRARY_CONFIG_BYTES_MAX;
use std::collections::BTreeMap;

const DIRECTORY: &str = "originals";

/// The copies in a state directory.
pub struct Originals<'a>(pub &'a Tree);

/// What to do with a configuration file as a whole.
#[derive(Debug, PartialEq, Eq)]
pub enum Whole {
    /// It is as it should be.
    Done,
    /// It is as Kleya left it, and gets these contents.
    Next(Vec<u8>),
    /// Somebody else has changed it, so only the entries of Kleya change.
    Outdated,
    /// There was no copy of it.
    Unknown,
}

/// A copy has its digest as its name, so that it is found again after its file was moved.
fn name_of(copy: &Blake3Digest) -> String {
    format!("{DIRECTORY}/{copy}")
}

/// The file with the entries of `config`, made from the one without any.
fn with_entries(original: &[u8], config: &ConfigRecord) -> Option<Vec<u8>> {
    let sides = Sides {
        from: None,
        to: Some(config),
        seen: None,
    };
    let merged = sides.merge(Some(original)).ok()?;
    merged.bytes.filter(|_| merged.strange.is_empty())
}

impl Originals<'_> {
    fn read(&self, record: &OriginalRecord) -> Result<Option<Vec<u8>>> {
        let found = self
            .0
            .read(&name_of(&record.blake3), LIBRARY_CONFIG_BYTES_MAX)?;
        Ok(match found {
            Found::File { bytes, .. } if digest(&bytes) == record.blake3 => Some(bytes),
            _ => None,
        })
    }

    /// What becomes of the file at `path`, which has the contents `now`, on the way from one record
    /// to another.
    pub fn whole(
        &self,
        path: &str,
        (from, to): (Option<&Record>, Option<&Record>),
        now: Option<&[u8]>,
    ) -> Result<Whole> {
        let copy =
            |record: Option<&'_ Record>| record.and_then(|record| record.original(path)).cloned();
        let (before, after) = (copy(from), copy(to));
        let Some(any) = after.as_ref().or(before.as_ref()) else {
            return Ok(Whole::Unknown);
        };
        let config = to.and_then(|to| to.configs.get(path));
        let Some(now) = now.map(digest) else {
            // Without a file, there is nothing left to bring back.
            return Ok(if config.is_some() {
                Whole::Outdated
            } else {
                Whole::Unknown
            });
        };
        let is_done = match config {
            Some(_) => after.as_ref().is_some_and(|after| after.written == now),
            None => before.as_ref().is_some_and(|before| before.blake3 == now),
        };
        if is_done {
            return Ok(Whole::Done);
        }
        let has_entries = from.is_some_and(|from| from.configs.contains_key(path));
        let is_before = if has_entries {
            // Also as it was before Kleya, which a checkout of a repository brings back.
            before
                .as_ref()
                .is_some_and(|before| before.written == now || before.blake3 == now)
        } else {
            after.as_ref().is_some_and(|after| after.blake3 == now)
        };
        if !is_before || (config.is_some() && after.is_none()) {
            return Ok(Whole::Outdated);
        }
        let Some(original) = self.read(any)? else {
            return Ok(Whole::Outdated);
        };
        let next = match config {
            Some(config) => with_entries(&original, config),
            None => Some(original),
        };
        Ok(next.map_or(Whole::Outdated, Whole::Next))
    }

    /// Say in `next` which copies will be of use, and return those that are not stored yet. `read`
    /// gives the contents that a file has now.
    pub fn plan(
        &self,
        old: Option<&Record>,
        next: &mut Record,
        read: impl Fn(&str) -> Result<Option<Vec<u8>>>,
    ) -> Result<Vec<Vec<u8>>> {
        let mut new = Vec::new();
        let mut originals = BTreeMap::new();
        for (path, config) in &next.configs {
            let Some(now) = read(path)? else {
                continue;
            };
            let has_entries = old.is_some_and(|old| old.configs.contains_key(path));
            let original = if has_entries {
                let known = old.and_then(|old| old.original(path));
                let now = digest(&now);
                match known.filter(|known| known.written == now || known.blake3 == now) {
                    Some(known) => self.read(known)?,
                    None => None,
                }
            } else {
                Some(now)
            };
            let Some(original) = original else {
                continue;
            };
            let Some(written) = with_entries(&original, config) else {
                continue;
            };
            let record = OriginalRecord {
                blake3: digest(&original),
                written: digest(&written),
            };
            originals.insert(path.clone(), record);
            if !has_entries {
                new.push(original);
            }
        }
        if let Some(set) = &mut next.set {
            set.originals = originals;
        }
        Ok(new)
    }

    /// Store new copies. They are of no use until a record names them.
    pub fn store(&self, new: &[Vec<u8>]) -> Result<()> {
        for bytes in new {
            let name = name_of(&digest(bytes));
            let before = self.0.read(&name, LIBRARY_CONFIG_BYTES_MAX)?;
            let before = (&before, LIBRARY_CONFIG_BYTES_MAX);
            if !self.0.write(&name, (bytes, FILE_MODE), before)? {
                return Err(failure(
                    "another program writes into the state directory of Kleya",
                ));
            }
        }
        self.0.sync()
    }

    /// Remove every copy that `attached` does not name.
    pub fn clean(&self, attached: Option<&Record>) -> Result<()> {
        let set = attached.and_then(|record| record.set.as_ref());
        let kept = set.into_iter().flat_map(|set| set.originals.values());
        let kept: Vec<String> = kept.map(|copy| name_of(&copy.blake3)).collect();
        self.0.remove_leftover(&format!("{DIRECTORY}/x"))?;
        let mut cleaned = Ok(());
        for name in self.0.names(DIRECTORY)? {
            let path = format!("{DIRECTORY}/{name}");
            if !kept.contains(&path) {
                // What cannot be removed does not keep the others, which can hold secrets.
                let removed = self.0.read(&path, LIBRARY_CONFIG_BYTES_MAX);
                let removed = removed
                    .and_then(|found| self.0.remove(&path, (&found, LIBRARY_CONFIG_BYTES_MAX)));
                cleaned = cleaned.and(removed.map(|_| ()));
            }
        }
        cleaned?;
        if kept.is_empty() {
            self.0.remove_empty_directory(DIRECTORY)?;
        }
        self.0.sync()
    }
}
