//! Carries a change out, and puts the earlier state back if it fails.
//!
//! Every write is one atomic step, and the journal is there before the first of them. A change
//! that was stopped anywhere is therefore carried out or undone by looking at each item: it is as
//! before the change, as after it, or was changed by somebody else and is left alone.

use super::{
    contents::Contents,
    merge::Sides,
    originals::{Originals, Whole},
    plan::{follow_names, is_ignore_file},
    record::{
        digest, parse, ConfigRecord, Exchange, FileRecord, Journal, Record, Seen, SeenFile, VERSION,
    },
    tree::{Found, Tree, TEMPORARY},
    FILE_MODE,
};
use crate::{failure, home::Home, ignore::IgnoreRecord, invalid};
use kleya_core::{Blake3Digest, Error, Result};
use node_core::library::{
    harness::IGNORE_FILE,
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
const EXCHANGE: &str = "pending-exchange.json";

/// The files of the user and the state of the Library.
pub struct Disk<'a> {
    pub home: &'a Home,
    pub state: &'a Tree,
    pub contents: Contents<'a>,
    /// Where new ignore files are written, if a program could record a part of one in its place.
    pub nursery: Option<&'a Tree>,
}

/// A last look after everything is written, which can still refuse the change.
pub type LastLook<'a> = &'a dyn Fn() -> Result<()>;

/// What a change left that somebody should know about.
#[derive(Debug, Default)]
pub struct Told {
    /// Configuration files that did not get their original bytes, or will not.
    pub outdated: BTreeSet<String>,
    /// Ignore files that stay, because they hide what somebody else has left beside them.
    pub kept_ignores: BTreeSet<String>,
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
    told: Told,
}

impl Leftover {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.configs.is_empty()
    }
}

fn load<T: for<'a> Deserialize<'a>>(state: &Tree, path: &str) -> Result<Option<T>> {
    match state.read(path, LIBRARY_RECORD_BYTES_MAX)? {
        Found::Absent => Ok(None),
        Found::File { bytes, .. } => parse(&bytes).map(Some),
        Found::Large { .. } | Found::Refused(_) => parse(b"").map(Some),
    }
}

/// The record in the state directory `state`, if anything is attached or in use.
pub fn record_in(state: &Tree) -> Result<Option<Record>> {
    let record: Option<Record> = load(state, RECORD)?;
    if record
        .as_ref()
        .is_some_and(|record| record.version != VERSION)
    {
        return Err(failure(
            "the Library was attached by another version of Kleya",
        ));
    }
    Ok(record)
}

/// Write the record of a new set for one process, which has no journal.
pub fn write_new_record(state: &Tree, record: &Record) -> Result<()> {
    let new = (encode(record)?, FILE_MODE);
    if !state.write(RECORD, (&new.0, new.1), (&Found::Absent, 0))? {
        return Err(failure(
            "another program writes into the state directory of Kleya",
        ));
    }
    Ok(())
}

impl Disk<'_> {
    /// What is attached, if anything.
    pub fn record(&self) -> Result<Option<Record>> {
        record_in(self.state)
    }

    /// The change that was stopped, if any.
    pub fn journal(&self) -> Result<Option<Journal>> {
        let journal: Option<Journal> = self.load(JOURNAL)?;
        if journal
            .as_ref()
            .is_some_and(|journal| journal.version != VERSION)
        {
            return Err(failure(
                "a change of the Library was begun by another version of Kleya",
            ));
        }
        Ok(journal)
    }

    /// The configuration file whose exchange was stopped, if any.
    pub fn exchanged(&self) -> Result<Option<String>> {
        Ok(self
            .load::<Exchange>(EXCHANGE)?
            .map(|exchange| exchange.path))
    }

    /// Whether there is a journal, readable or not.
    pub fn has_journal(&self) -> Result<bool> {
        Ok(self.state.read(JOURNAL, 0)? != Found::Absent)
    }

    fn load<T: for<'a> Deserialize<'a>>(&self, path: &str) -> Result<Option<T>> {
        load(self.state, path)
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
                "another program writes into the state directory of Kleya",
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

    fn originals(&self) -> Originals<'_> {
        Originals(self.state)
    }

    /// Change from one state to the other. If that fails or `last_look` refuses it, the state
    /// before is put back.
    pub fn change(
        &self,
        old: Option<&Record>,
        next: Option<Record>,
        seen: Seen,
        last_look: LastLook<'_>,
    ) -> Result<Told> {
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
        match self.go(way, last_look) {
            Ok((attached, told)) => {
                self.finish(attached.as_ref());
                Ok(told)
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
            record.follow_names(self.home)?;
            follow_names(self.home, &record.places(), &mut seen.entries)?;
        }
        self.settle_exchange()?;
        for path in [RECORD, JOURNAL, EXCHANGE] {
            self.state.remove_leftover(path)?;
        }
        for path in old.iter().chain(&next).flat_map(Record::paths) {
            self.home.remove_leftover(path)?;
        }
        if let Some(nursery) = self.nursery {
            nursery.clear()?;
        }
        let way = Way {
            from: old.as_ref(),
            to: next.as_ref(),
            seen: &seen,
            is_strict: false,
        };
        // A look may need what is not there any more. The next request looks again.
        match self.go(way, &|| Ok(())) {
            Ok((attached, _)) => self.finish(attached.as_ref()),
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
        let ended = self.settle_exchange().and_then(|()| self.forget(JOURNAL));
        if let Err(error) = ended.and_then(|()| self.clean(attached)) {
            tracing::warn!(%error, "old contents of a Library are not removed");
        }
    }

    /// Remove copies and contents that belong to nothing any more.
    pub fn clean(&self, attached: Option<&Record>) -> Result<()> {
        self.state.remove_leftover(RECORD)?;
        // Without a journal, no exchange is under way.
        self.forget(EXCHANGE)?;
        let copies = self.originals().clean(attached);
        self.contents.clean(attached).and(copies)
    }

    /// Put back what the record of the earlier state says.
    fn undo(&self, old: Option<&Record>, next: Option<&Record>) -> Result<()> {
        self.settle_exchange()?;
        for path in old.into_iter().chain(next).flat_map(|r| r.configs.keys()) {
            // New contents that were not exchanged.
            self.home.remove_leftover(path)?;
        }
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

    pub fn save(&self, record: Option<&Record>) -> Result<()> {
        match record {
            Some(record) => self.store(RECORD, record),
            None => self.forget(RECORD),
        }
    }

    /// Change every item, and write the record. Returns what is attached now.
    fn go(&self, way: Way<'_>, last_look: LastLook<'_>) -> Result<(Option<Record>, Told)> {
        let mut leftover = self.converge(way)?;
        if self.home.is_careful {
            // A harness that runs can have written its old copy back since.
            let again = Way {
                is_strict: false,
                ..way
            };
            self.merge_configs(again, &mut leftover)?;
        }
        last_look()?;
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
            if let Some(set) = &mut record.set {
                set.originals
                    .retain(|path, _| !leftover.told.outdated.contains(path));
            }
        } else if !leftover.is_empty() {
            return Err(failure("somebody has changed an item of the Library"));
        }
        self.save(attached.as_ref())?;
        Ok((attached, leftover.told))
    }

    /// Every ignore file is there before what it hides, and goes after it.
    fn converge(&self, way: Way<'_>) -> Result<Leftover> {
        let mut leftover = Leftover::default();
        for hides in [true, false] {
            for (path, lines) in way.to.iter().flat_map(|to| to.ignores()).filter(|_| hides) {
                at(path, self.add_ignore(path, lines, way))?;
            }
            for (path, file) in way.to.iter().flat_map(|to| &to.files) {
                if let Some(to) = way.to.filter(|_| is_ignore_file(path) == hides) {
                    at(path, self.write_file(path, file, to, way))?;
                }
            }
        }
        self.merge_configs(way, &mut leftover)?;
        for hides in [false, true] {
            for (path, file) in way.from.iter().flat_map(|from| &from.files) {
                let is_gone = way.to.is_none_or(|to| !to.files.contains_key(path));
                if is_gone && is_ignore_file(path) == hides {
                    at(path, self.remove_file(path, file, way, &mut leftover))?;
                }
            }
        }
        for (path, lines) in way.from.iter().flat_map(|from| from.ignores()) {
            if way.to.is_none_or(|to| to.ignore(path).is_none()) {
                at(path, self.take_ignore(path, lines, way, &mut leftover.told))?;
            }
        }
        Ok(leftover)
    }

    /// The contents of an ignore file, which are none if it is not there.
    fn ignore_file(&self, path: &str) -> Result<(Found, Vec<u8>)> {
        let found = self.home.read(path, LIBRARY_CONFIG_BYTES_MAX)?;
        let bytes = match &found {
            Found::File { bytes, .. } => bytes.clone(),
            Found::Absent => Vec::new(),
            Found::Large { .. } => return Err(blocked(path, LibraryCause::Size)),
            Found::Refused(cause) => return Err(blocked(path, *cause)),
        };
        Ok((found, bytes))
    }

    /// Add lines to an ignore file, or create it with them.
    fn add_ignore(&self, path: &str, lines: &IgnoreRecord, way: Way<'_>) -> Result<()> {
        let (found, now) = self.ignore_file(path)?;
        if lines.is_in(&now) {
            return Ok(());
        }
        let before = (&found, LIBRARY_CONFIG_BYTES_MAX);
        let old = way.from.and_then(|from| from.ignore(path));
        let is_written = match (&found, old.filter(|old| old.is_in(&now))) {
            (Found::File { mode, .. }, Some(old)) => {
                // Those of another version. The lines before name the temporary file too.
                let mut next = old.removed_from(&now);
                next.extend(lines.added());
                self.home.write(path, (&next, *mode), before)?
            }
            (Found::File { .. }, None) => self.home.append(path, &lines.added(), before)?,
            _ => self
                .home
                .create(path, lines.lines.as_bytes(), self.nursery)?,
        };
        if is_written {
            return Ok(());
        }
        // Whoever wrote it meanwhile, nothing may be written that it does not hide.
        Err(disturbed())
    }

    /// Take the lines out of an ignore file. One without anything else goes, unless it hides what
    /// `OpenCode` has written.
    fn take_ignore(
        &self,
        path: &str,
        lines: &IgnoreRecord,
        way: Way<'_>,
        told: &mut Told,
    ) -> Result<()> {
        let (found, now) = self.ignore_file(path)?;
        let Found::File { mode, .. } = &found else {
            return Ok(());
        };
        if !lines.is_in(&now) {
            return Ok(());
        }
        let left = lines.removed_from(&now);
        let before = (&found, LIBRARY_CONFIG_BYTES_MAX);
        let is_done = if !left.is_empty() {
            self.home.write(path, (&left, *mode), before)?
        } else if self.is_beside(path, way, &|name| lines.hides(name))? {
            told.kept_ignores.insert(path.to_owned());
            true
        } else {
            self.home.remove(path, before)?
        };
        if !is_done && way.is_strict {
            return Err(disturbed());
        }
        Ok(())
    }

    /// Whether something that `is_hidden` is beside the ignore file at `path`, and does not belong
    /// to the repository.
    fn is_beside(
        &self,
        path: &str,
        way: Way<'_>,
        is_hidden: &dyn Fn(&str) -> bool,
    ) -> Result<bool> {
        let directory = path.strip_suffix(IGNORE_FILE).unwrap_or_default();
        let given_up = |name: &str| {
            let sets = way.from.iter().filter_map(|from| from.set.as_ref());
            let path = format!("{directory}{name}");
            let mut all = sets.flat_map(|set| &set.given_up);
            all.any(|one| *one == path || one.starts_with(&format!("{path}/")))
        };
        for name in self.home.names(directory.trim_end_matches('/'))? {
            let is_ours = [IGNORE_FILE, TEMPORARY].contains(&name.as_str());
            // Empty directories go at the end, and Git does not show one.
            if !is_ours
                && is_hidden(&name)
                && !given_up(&name)
                && self.home.has_file(&format!("{directory}{name}"))?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn merge_configs(&self, way: Way<'_>, leftover: &mut Leftover) -> Result<()> {
        let records = way.from.into_iter().chain(way.to);
        let configs: BTreeSet<_> = records.flat_map(|record| record.configs.keys()).collect();
        for path in configs {
            at(path, self.merge_config(path, way, leftover))?;
        }
        Ok(())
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
            is_written = if is_ignore_file(path) && found == Found::Absent {
                self.home.create(path, &bytes, self.nursery)?
            } else {
                let before = (&found, LIBRARY_BUNDLE_BYTES_MAX);
                self.home.write(path, (&bytes, file.mode), before)?
            };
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
        if is_ignore_file(path) && self.is_beside(path, way, &|_| true)? {
            leftover.told.kept_ignores.insert(path.to_owned());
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
            let before = self.home.read_config(path)?;
            let bytes = match &before {
                Found::File { bytes, .. } => Some(bytes.as_slice()),
                Found::Absent => None,
                Found::Large { .. } => return Err(blocked(path, LibraryCause::Size)),
                Found::Refused(cause) => return Err(blocked(path, *cause)),
            };
            match self.originals().whole(path, (way.from, way.to), bytes)? {
                Whole::Done => return Ok(()),
                Whole::Next(next) => {
                    if self.write_config(path, &before, Some(&next))? {
                        return Ok(());
                    }
                    continue;
                }
                Whole::Outdated => {
                    leftover.told.outdated.insert(path.to_owned());
                }
                Whole::Unknown => {}
            }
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
        if self.home.is_careful && *before != Found::Absent {
            return self.exchange_config(path, before, bytes);
        }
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

    /// Exchange a configuration file with the new one, or take it away, and keep what another
    /// program writes at the same moment. Returns whether nobody did.
    fn exchange_config(&self, path: &str, before: &Found, new: Option<&[u8]>) -> Result<bool> {
        let Found::File { bytes: old, .. } = before else {
            return Ok(false);
        };
        self.settle_exchange()?;
        if let Some(new) = new {
            if !self.home.prepare(path, new)? {
                return Ok(false);
            }
        }
        let exchange = Exchange {
            path: path.to_owned(),
            from: digest(old),
            to: new.map(digest),
        };
        self.store(EXCHANGE, &exchange)?;
        self.home.exchange(path, new, before)
    }

    /// End an exchange that was stopped or has failed.
    fn settle_exchange(&self) -> Result<()> {
        let Some(exchange) = self.load::<Exchange>(EXCHANGE)? else {
            return Ok(());
        };
        let is = |found: &Found, wanted: &Blake3Digest| match found {
            Found::File { bytes, .. } => digest(bytes) == *wanted,
            _ => false,
        };
        let is_to = |found: &Found| match &exchange.to {
            Some(to) => is(found, to),
            None => *found == Found::Absent,
        };
        let is_from = |found: &Found| is(found, &exchange.from);
        self.home.settle(&exchange.path, &is_from, &is_to)?;
        self.home.sync()?;
        self.forget(EXCHANGE)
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
        return Err(invalid("the Library needs too large a record"));
    }
    Ok(bytes)
}

fn disturbed() -> Error {
    failure("another program changed an item of the Library at the same time")
}

fn blocked(path: &str, cause: LibraryCause) -> Error {
    failure(&format!("{path} {}", cause.reason()))
}

/// Say at which file the system refused something. An error of Kleya names what it is about.
fn at<T>(path: &str, result: Result<T>) -> Result<T> {
    result.map_err(|error| match error {
        Error::Io(error) if error.get_ref().is_none() => {
            let text = format!("{path}: {error}");
            Error::Io(std::io::Error::new(error.kind(), text))
        }
        other => other,
    })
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
    fn only_an_error_of_the_system_gets_the_name_of_its_file() {
        let system = Error::Io(std::io::Error::from_raw_os_error(13));
        let text = at::<()>("a/b", Err(system)).unwrap_err().to_string();
        assert!(text.contains("a/b: "), "{text}");
        let own = at::<()>("a/b", Err(failure("mine"))).unwrap_err();
        assert_eq!(own.to_string(), failure("mine").to_string());
    }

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
