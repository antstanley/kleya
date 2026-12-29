//! Carries a change out, and puts the earlier state back if it fails.
//!
//! Every write is one atomic step, and the journal is there before the first of them. A change
//! that was stopped anywhere is therefore carried out or undone by looking at each item: it is as
//! before the change, as after it, or was changed by somebody else and is left alone.

use super::{
    contents::Contents,
    merge::Sides,
    plan::follow_names,
    record::{parse, ConfigRecord, FileRecord, Journal, Record, Seen, SeenFile, VERSION},
    tree::{Found, Tree},
    FILE_MODE,
};
use crate::{failure, invalid};
use kleya_core::{Error, Result};
use node_core::library::{
    limits::{
        LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_CONFIG_BYTES_MAX, LIBRARY_MERGE_ATTEMPTS_MAX,
        LIBRARY_RECORD_BYTES_MAX,
    },
    machine::directories_to,
    LibraryCause,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const RECORD: &str = "library.json";
const JOURNAL: &str = "pending-library.json";

/// The files of the user and the state of the Library.
pub struct Disk<'a> {
    pub home: &'a Tree,
    pub state: &'a Tree,
    pub contents: Contents<'a>,
}

/// The way from one state to another.
#[derive(Clone, Copy)]
struct Way<'a> {
    from: Option<&'a Record>,
    to: Option<&'a Record>,
    seen: &'a Seen,
    /// Whether an item that somebody changes meanwhile ends the change.
    is_strict: bool,
}

/// Items of the state before that were left as they are, because somebody has changed them.
#[derive(Default)]
struct Leftover {
    files: BTreeMap<String, FileRecord>,
    configs: BTreeMap<String, ConfigRecord>,
}

impl Leftover {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.configs.is_empty()
    }
}

impl Disk<'_> {
    /// What is attached, if anything.
    pub fn record(&self) -> Result<Option<Record>> {
        let record: Option<Record> = self.load(RECORD)?;
        if record
            .as_ref()
            .is_some_and(|record| record.version != VERSION)
        {
            return Err(failure(
                "the Library was attached by another version of kleya-noded",
            ));
        }
        Ok(record)
    }

    /// The change that was stopped, if any.
    pub fn journal(&self) -> Result<Option<Journal>> {
        let journal: Option<Journal> = self.load(JOURNAL)?;
        if journal
            .as_ref()
            .is_some_and(|journal| journal.version != VERSION)
        {
            return Err(failure(
                "a change of the Library was begun by another version of kleya-noded",
            ));
        }
        Ok(journal)
    }

    /// Whether there is a journal, readable or not.
    pub fn has_journal(&self) -> Result<bool> {
        Ok(self.state.read(JOURNAL, 0)? != Found::Absent)
    }

    fn load<T: for<'a> Deserialize<'a>>(&self, path: &str) -> Result<Option<T>> {
        match self.state.read(path, LIBRARY_RECORD_BYTES_MAX)? {
            Found::Absent => Ok(None),
            Found::File { bytes, .. } => parse(&bytes).map(Some),
            Found::Large { .. } | Found::Refused(_) => parse(b"").map(Some),
        }
    }

    fn store<T: Serialize>(&self, path: &str, value: &T) -> Result<()> {
        self.replace(path, &encode(value)?)
    }

    fn replace(&self, path: &str, bytes: &[u8]) -> Result<()> {
        let before = self.state.read(path, LIBRARY_RECORD_BYTES_MAX)?;
        let is_written = self.state.write(
            path,
            (bytes, FILE_MODE),
            (&before, LIBRARY_RECORD_BYTES_MAX),
        )?;
        if !is_written {
            return Err(failure(
                "another program writes into the state directory of kleya-noded",
            ));
        }
        self.state.sync()
    }

    fn forget(&self, path: &str) -> Result<()> {
        let before = self.state.read(path, LIBRARY_RECORD_BYTES_MAX)?;
        if before != Found::Absent {
            self.state
                .remove(path, (&before, LIBRARY_RECORD_BYTES_MAX))?;
        }
        self.state.sync()
    }

    /// Change from one state to the other. If that fails, the state before is put back.
    pub fn change(&self, old: Option<&Record>, next: Option<Record>, seen: Seen) -> Result<()> {
        let journal = Journal {
            version: VERSION,
            next,
            seen,
        };
        // Before anything is written, because it is written again at the end.
        let bytes = encode(&journal)?;
        if let Err(error) = self.replace(JOURNAL, &bytes) {
            self.forget(JOURNAL)?;
            return Err(error);
        }
        let way = Way {
            from: old,
            to: journal.next.as_ref(),
            seen: &journal.seen,
            is_strict: true,
        };
        match self.go(way) {
            Ok(attached) => {
                self.finish(attached.as_ref());
                Ok(())
            }
            Err(error) => {
                self.undo(old, journal.next.as_ref()).map_err(|undone| {
                    tracing::warn!(%error, %undone, "a change of the Library is not complete");
                    failure(&format!(
                        "{}; the earlier state is not back yet: {}",
                        reason(&error),
                        reason(&undone)
                    ))
                })?;
                Err(failure(&format!(
                    "{}; the earlier state is back",
                    reason(&error)
                )))
            }
        }
    }

    /// Carry out or undo a change that was stopped.
    pub fn recover(&self) -> Result<()> {
        let Some(Journal {
            mut next, mut seen, ..
        }) = self.journal()?
        else {
            return Ok(());
        };
        let mut old = self.record()?;
        // The user can have renamed a file before the change or since it stopped.
        for record in old.iter_mut().chain(&mut next) {
            follow_names(self.home, &mut record.configs)?;
        }
        follow_names(self.home, &mut seen.entries)?;
        for path in [RECORD, JOURNAL] {
            self.state.remove_leftover(path)?;
        }
        for path in old.iter().chain(&next).flat_map(Record::paths) {
            self.home.remove_leftover(path)?;
        }
        let way = Way {
            from: old.as_ref(),
            to: next.as_ref(),
            seen: &seen,
            is_strict: false,
        };
        match self.go(way) {
            Ok(attached) => self.finish(attached.as_ref()),
            Err(error) => {
                tracing::warn!(%error, "a change of the Library cannot be completed and is undone");
                self.undo(old.as_ref(), next.as_ref())?;
            }
        }
        Ok(())
    }

    /// The change is complete, and what is left is only in the way of nobody.
    fn finish(&self, attached: Option<&Record>) {
        // Without the journal gone, the next request finds that nothing is left to do.
        let ended = self.forget(JOURNAL);
        if let Err(error) = ended.and_then(|()| self.contents.clean(attached)) {
            tracing::warn!(%error, "old contents of a Library are not removed");
        }
    }

    /// Put back what the record of the earlier state says.
    fn undo(&self, old: Option<&Record>, next: Option<&Record>) -> Result<()> {
        // First, so that the journal still leads from this state to the other one.
        if self.record()?.as_ref() != old {
            self.save(old)?;
        }
        let way = Way {
            from: next,
            to: old,
            seen: &Seen::default(),
            is_strict: false,
        };
        self.converge(way)?;
        self.remove_directories(way)?;
        self.home.sync()?;
        self.finish(old);
        Ok(())
    }

    fn save(&self, record: Option<&Record>) -> Result<()> {
        match record {
            Some(record) => self.store(RECORD, record),
            None => self.forget(RECORD),
        }
    }

    /// Change every item, and write the record. Returns what is attached now.
    fn go(&self, way: Way<'_>) -> Result<Option<Record>> {
        let leftover = self.converge(way)?;
        let mut attached = way.to.cloned();
        let mut kept = self.remove_directories(way)?;
        self.home.sync()?;
        if let Some(record) = &mut attached {
            std::mem::swap(&mut record.directories, &mut kept);
            record.files.extend(leftover.files);
            for (path, config) in leftover.configs {
                let now = record.configs.entry(path).or_insert_with(|| ConfigRecord {
                    entries: BTreeMap::new(),
                    ..config.clone()
                });
                now.entries.extend(config.entries);
            }
        } else if !leftover.is_empty() {
            return Err(failure("somebody has changed an item of the Library"));
        }
        self.save(attached.as_ref())?;
        Ok(attached)
    }

    fn converge(&self, way: Way<'_>) -> Result<Leftover> {
        let mut leftover = Leftover::default();
        if let Some(to) = way.to {
            for (path, file) in &to.files {
                self.write_file(path, file, to, way)?;
            }
        }
        let records = || way.from.into_iter().chain(way.to);
        let configs: BTreeSet<_> = records().flat_map(|record| record.configs.keys()).collect();
        for path in configs {
            self.merge_config(path, way, &mut leftover)?;
        }
        for (path, file) in way.from.iter().flat_map(|from| &from.files) {
            if way.to.is_none_or(|to| !to.files.contains_key(path)) {
                self.remove_file(path, file, way, &mut leftover)?;
            }
        }
        Ok(leftover)
    }

    /// Whether a file is as it was when the change began.
    fn is_before(path: &str, found: &Found, way: Way<'_>) -> bool {
        let from = way.from.and_then(|from| from.files.get(path));
        let is_from = from.map_or(*found == Found::Absent, |from| from.is_at(found));
        let seen = way.seen.files.get(path);
        is_from || (seen.is_some() && SeenFile::of(found).as_ref() == seen)
    }

    fn write_file(&self, path: &str, file: &FileRecord, to: &Record, way: Way<'_>) -> Result<()> {
        let found = self.home.read(path, LIBRARY_BUNDLE_BYTES_MAX)?;
        if file.is_at(&found) {
            return Ok(());
        }
        let mut is_written = false;
        if Self::is_before(path, &found, way) {
            let bytes = self.contents.bytes(file, to)?;
            let before = (&found, LIBRARY_BUNDLE_BYTES_MAX);
            is_written = self.home.write(path, (&bytes, file.mode), before)?;
        }
        if !is_written && way.is_strict {
            return Err(disturbed());
        }
        Ok(())
    }

    fn remove_file(
        &self,
        path: &str,
        file: &FileRecord,
        way: Way<'_>,
        leftover: &mut Leftover,
    ) -> Result<()> {
        let found = self.home.read(path, LIBRARY_BUNDLE_BYTES_MAX)?;
        if found == Found::Absent {
            return Ok(());
        }
        if Self::is_before(path, &found, way)
            && self.home.remove(path, (&found, LIBRARY_BUNDLE_BYTES_MAX))?
        {
            return Ok(());
        }
        if way.is_strict {
            return Err(disturbed());
        }
        leftover.files.insert(path.to_owned(), file.clone());
        Ok(())
    }

    /// Merge the entries into a file that another program may write at the same time.
    fn merge_config(&self, path: &str, way: Way<'_>, leftover: &mut Leftover) -> Result<()> {
        let config = |record: Option<&'_ Record>| {
            record.and_then(|record| record.configs.get(path)).cloned()
        };
        let (from, to) = (config(way.from), config(way.to));
        let sides = Sides {
            from: from.as_ref(),
            to: to.as_ref(),
            seen: way.seen.entries.get(path),
        };
        for _ in 0..LIBRARY_MERGE_ATTEMPTS_MAX {
            let before = self.home.read(path, LIBRARY_CONFIG_BYTES_MAX)?;
            let bytes = match &before {
                Found::File { bytes, .. } => Some(bytes.as_slice()),
                Found::Absent => None,
                Found::Large { .. } => return Err(blocked(path, LibraryCause::Size)),
                Found::Refused(cause) => return Err(blocked(path, *cause)),
            };
            let merged = sides.merge(bytes).map_err(|cause| blocked(path, cause))?;
            if !merged.strange.is_empty() && way.is_strict {
                return Err(disturbed());
            }
            let is_written =
                !merged.is_changed || self.write_config(path, &before, merged.bytes.as_deref())?;
            if !is_written {
                continue;
            }
            if let Some(from) = &from {
                let mut kept = from.clone();
                kept.entries.retain(|name, _| {
                    merged.strange.contains(name)
                        && !to.as_ref().is_some_and(|to| to.entries.contains_key(name))
                });
                if !kept.entries.is_empty() {
                    leftover.configs.insert(path.to_owned(), kept);
                }
            }
            return Ok(());
        }
        Err(failure(&format!("another program keeps changing {path}")))
    }

    fn write_config(&self, path: &str, before: &Found, bytes: Option<&[u8]>) -> Result<bool> {
        let (max, mode) = match before {
            Found::File { mode, .. } => (LIBRARY_CONFIG_BYTES_MAX, *mode),
            _ => (LIBRARY_CONFIG_BYTES_MAX, FILE_MODE),
        };
        match bytes {
            Some(bytes) => self.home.write(path, (bytes, mode), (before, max)),
            None if *before == Found::Absent => Ok(true),
            None => self.home.remove(path, (before, max)),
        }
    }

    /// Remove directories that Kleya created, if they are empty and not needed. Returns the rest.
    fn remove_directories(&self, way: Way<'_>) -> Result<BTreeSet<String>> {
        let records = || way.from.into_iter().chain(way.to);
        let created: BTreeSet<_> = records().flat_map(|record| &record.directories).collect();
        let paths = way.to.into_iter().flat_map(Record::paths);
        let needed: BTreeSet<&str> = paths.flat_map(directories_to).collect();
        let mut kept = BTreeSet::new();
        // A directory sorts before those below it.
        for directory in created.into_iter().rev() {
            if needed.contains(directory.as_str())
                || !self.home.remove_empty_directory(directory)?
            {
                kept.insert(directory.clone());
            }
        }
        Ok(kept)
    }
}

/// The JSON of a record or journal, within its limit.
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(|_| failure("a record cannot be written"))?;
    if bytes.len() > LIBRARY_RECORD_BYTES_MAX {
        return Err(invalid("the Library needs too large a record on the Node"));
    }
    Ok(bytes)
}

fn disturbed() -> Error {
    failure("another program changed an item of the Library at the same time")
}

fn blocked(path: &str, cause: LibraryCause) -> Error {
    failure(&format!("{path} {}", cause.reason()))
}

/// The words of an error without its category.
fn reason(error: &Error) -> String {
    match error {
        Error::ConfigInvalid { reason } => reason.clone(),
        Error::Io(error) => error.to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_of_a_record_is_bounded() {
        // JSON puts the text in quotation marks.
        for (length, is_valid) in [
            (LIBRARY_RECORD_BYTES_MAX - 1, true),
            (LIBRARY_RECORD_BYTES_MAX, true),
            (LIBRARY_RECORD_BYTES_MAX + 1, false),
        ] {
            assert_eq!(encode(&"x".repeat(length - 2)).is_ok(), is_valid);
        }
    }
}
