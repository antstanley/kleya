//! Compares what a Library needs with the record and with the disk. Changes nothing.

use super::{
    contents::mode,
    items::{Finding, Items},
    merge::{fields_of, is_as_written, Sides},
    record::{
        digest, entry_digest, ConfigRecord, FileRecord, Record, Seen, SeenFile, Source, VERSION,
    },
    tree::{Found, Tree},
};
use kleya_core::{Error, Result};
use node_core::{
    library::{
        config::{is_strict_json, ConfigFile, Edited, Entry, Fields},
        harness::{config_names, rival_keys, second_file, ConfigTable, FileSource, Rendered},
        limits::{LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_CONFIG_BYTES_MAX},
        HarnessId, Library, LibraryCause, LibraryServerName,
    },
    RemoteMachine,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// What a change would do.
#[derive(Default)]
pub struct Plan {
    pub items: Items,
    /// Changed items that may be overwritten.
    pub seen: Seen,
}

/// The files of a Library, before anything on the disk is known.
pub fn files(library: &Library, rendered: &Rendered) -> Result<BTreeMap<String, FileRecord>> {
    let mut files = BTreeMap::new();
    for (path, file) in &rendered.files {
        let (bytes, source) = match &file.source {
            FileSource::Bundle(from) => {
                let bytes = library.contents(from);
                let bytes = bytes.ok_or_else(|| crate::failure("a file has no contents"))?;
                (bytes, Source::Bundle(from.clone()))
            }
            FileSource::Generated(text) => {
                if text.len() > LIBRARY_CONFIG_BYTES_MAX {
                    return Err(Error::ConfigInvalid {
                        reason: format!("{path} would be larger than 1 MiB"),
                    });
                }
                (text.as_bytes(), Source::Text(text.clone()))
            }
        };
        let record = FileRecord {
            blake3: digest(bytes),
            mode: mode(file.executable),
            source,
        };
        files.insert(path.clone(), record);
    }
    Ok(files)
}

/// The entries of a server table as they are recorded.
pub fn entries(table: &ConfigTable) -> BTreeMap<LibraryServerName, Fields> {
    let entries = table.entries.iter();
    let entries =
        entries.filter_map(|(name, entry)| Some((name.clone(), entry.as_object()?.clone())));
    entries.collect()
}

/// Follow a configuration file that the user has given its other name. `configs` has something for
/// each file by its path.
pub fn follow_names<T>(home: &Tree, configs: &mut BTreeMap<String, T>) -> Result<()> {
    for path in configs.keys().cloned().collect::<Vec<_>>() {
        if exists(home, &path)? {
            continue;
        }
        for other in config_names(&path).unwrap_or_default() {
            if !configs.contains_key(*other) && exists(home, other)? {
                if let Some(config) = configs.remove(&path) {
                    configs.insert((*other).to_owned(), config);
                }
                break;
            }
        }
    }
    Ok(())
}

fn exists(home: &Tree, path: &str) -> Result<bool> {
    Ok(home.read(path, 0)? != Found::Absent)
}

/// The record that this Library will have, and conflicts that keep it from being known.
pub fn next_record(
    home: &Tree,
    library: &Library,
    rendered: &Rendered,
    old: Option<&Record>,
) -> Result<(Record, Items)> {
    let mut items = Items::default();
    let mut configs = BTreeMap::new();
    for table in &rendered.tables {
        let mut present = Vec::new();
        for path in table.files {
            if exists(home, path)? {
                present.push(*path);
            }
        }
        if present.len() > 1 {
            for path in present {
                items.add(path.to_owned(), Finding::Conflict(LibraryCause::Ambiguous));
            }
            continue;
        }
        let known = old.and_then(|old| {
            let mut names = table.files.iter();
            names.find_map(|path| old.configs.get_key_value(*path))
        });
        let path = present
            .first()
            .copied()
            .or(known.map(|(path, _)| path.as_str()));
        let path = path.unwrap_or(table.files[0]);
        let known = known
            .filter(|_| !present.is_empty())
            .map(|(_, config)| config);
        match config_record(home, path, table, known)? {
            Ok(config) => {
                configs.insert(path.to_owned(), config);
            }
            Err(cause) => items.add(path.to_owned(), Finding::Conflict(cause)),
        }
    }
    let digest = library.digest().clone();
    let previous = match old {
        Some(old) if old.digest == digest => old.previous.clone(),
        old => old.map(|old| old.digest.clone()),
    };
    let mut record = Record {
        version: VERSION,
        name: library.index().name.clone(),
        digest,
        previous,
        plugins: library.index().plugins.clone(),
        files: files(library, rendered)?,
        configs,
        directories: old.map_or_default(|old| old.directories.clone()),
    };
    record.directories.extend(new_directories(home, &record)?);
    Ok((record, items))
}

fn config_record(
    home: &Tree,
    path: &str,
    table: &ConfigTable,
    known: Option<&ConfigRecord>,
) -> Result<Edited<ConfigRecord>> {
    let bytes = match read_config(home, path)? {
        Ok(bytes) => bytes,
        Err(cause) => return Ok(Err(cause)),
    };
    let file = ConfigFile::open(bytes.as_deref(), table.format, table.keys);
    let depth = match file.and_then(|file| file.depth()) {
        Ok(depth) => depth,
        Err(cause) => return Ok(Err(cause)),
    };
    // Only here, so that a comment that somebody adds later stops neither `status` nor `detach`.
    if table.is_strict_json && !bytes.as_deref().is_none_or(is_strict_json) {
        return Ok(Err(LibraryCause::Syntax));
    }
    Ok(Ok(ConfigRecord {
        format: table.format,
        keys: table.keys.iter().map(|key| (*key).to_owned()).collect(),
        kept: known.map_or(depth, |known| known.kept),
        created: known.map_or(bytes.is_none(), |known| known.created),
        entries: entries(table),
    }))
}

/// Read a configuration file within its limit.
pub fn read_config(home: &Tree, path: &str) -> Result<Edited<Option<Vec<u8>>>> {
    Ok(match home.read(path, LIBRARY_CONFIG_BYTES_MAX)? {
        Found::Absent => Ok(None),
        Found::File { bytes, .. } => Ok(Some(bytes)),
        Found::Large { .. } => Err(LibraryCause::Size),
        Found::Refused(cause) => Err(cause),
    })
}

/// Every directory that leads to `path`, without the home directory.
pub fn directories_to(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

fn new_directories(home: &Tree, record: &Record) -> Result<BTreeSet<String>> {
    let needed: BTreeSet<&str> = record.paths().flat_map(directories_to).collect();
    let mut new = BTreeSet::new();
    for directory in needed {
        if !home.has_directory(directory)? {
            new.insert(directory.to_owned());
        }
    }
    Ok(new)
}

impl Plan {
    /// Compare every item of both records with the disk. With `force`, what somebody has changed
    /// is overwritten.
    pub fn new(
        home: &Tree,
        old: Option<&Record>,
        next: Option<&Record>,
        force: bool,
    ) -> Result<Self> {
        let mut plan = Self::default();
        let records = || old.into_iter().chain(next);
        let paths: BTreeSet<&String> = records().flat_map(|record| record.files.keys()).collect();
        for path in paths {
            let file = |record: Option<&'_ Record>| {
                record.and_then(|record| record.files.get(path)).cloned()
            };
            let found = home.read(path, LIBRARY_BUNDLE_BYTES_MAX)?;
            let mut finding = assess_file(&found, file(old).as_ref(), file(next).as_ref());
            if force && matches!(finding, Finding::Modified | Finding::Missing) {
                plan.seen
                    .files
                    .extend(SeenFile::of(&found).map(|seen| (path.clone(), seen)));
                finding = forced(finding, file(next).is_some());
            }
            plan.items.add_file(path, finding);
        }
        let paths: BTreeSet<&String> = records().flat_map(|record| record.configs.keys()).collect();
        for path in paths {
            plan.compare_config(home, path, (old, next), force)?;
        }
        Ok(plan)
    }

    fn compare_config(
        &mut self,
        home: &Tree,
        path: &str,
        (old, next): (Option<&Record>, Option<&Record>),
        force: bool,
    ) -> Result<()> {
        let config = |record: Option<&'_ Record>| {
            record.and_then(|record| record.configs.get(path)).cloned()
        };
        let (from, to) = (config(old), config(next));
        let sides = Sides {
            from: from.as_ref(),
            to: to.as_ref(),
            seen: None,
        };
        let assessed = match read_config(home, path)? {
            Ok(bytes) => self.assess_entries(path, bytes.as_deref(), sides, force),
            Err(cause) => Err(cause),
        };
        if let Err(cause) = assessed {
            self.items.add(path.to_owned(), Finding::Conflict(cause));
        }
        if let (Some(to), Some(second)) = (&to, second_file(path)) {
            self.compare_second(home, second, from.as_ref(), to)?;
        }
        Ok(())
    }

    /// Refuse each new server that would hide one of the user in the file `second`. If Kleya does
    /// not read that file, but the harness may, nobody knows what would be hidden.
    fn compare_second(
        &mut self,
        home: &Tree,
        second: &str,
        from: Option<&ConfigRecord>,
        to: &ConfigRecord,
    ) -> Result<()> {
        let is_new =
            |name: &&LibraryServerName| from.is_none_or(|from| !from.entries.contains_key(*name));
        let mut new = to.entries.keys().filter(is_new).peekable();
        if new.peek().is_none() {
            return Ok(());
        }
        let bytes = match read_config(home, second)? {
            Ok(bytes) => bytes.unwrap_or_default(),
            Err(cause) => {
                self.items.add(second.to_owned(), Finding::Conflict(cause));
                return Ok(());
            }
        };
        let keys: Vec<&str> = to.keys.iter().map(String::as_str).collect();
        let hidden = second_servers(&bytes, &keys);
        for name in new.filter(|name| hidden.contains(name.as_str())) {
            let item = format!("{second}#{}.{name}", keys.join("."));
            self.items
                .add(item, Finding::Conflict(LibraryCause::Exists));
        }
        Ok(())
    }

    fn assess_entries(
        &mut self,
        path: &str,
        bytes: Option<&[u8]>,
        sides: Sides<'_>,
        force: bool,
    ) -> Edited<()> {
        let record = sides.record()?;
        let keys: Vec<&str> = record.keys.iter().map(String::as_str).collect();
        let file = ConfigFile::open(bytes, record.format, &keys)?;
        let mut seen = BTreeMap::new();
        let mut is_refused = false;
        for name in sides.names() {
            let entry = file.entry(name)?;
            let (from, to) = (fields_of(sides.from, name), fields_of(sides.to, name));
            let mut finding = assess_entry(entry.as_ref(), from, to);
            if finding == Finding::Create {
                if let Some(rival) = rival_keys(path) {
                    if file.has_server_at(rival, name)? {
                        finding = Finding::Conflict(LibraryCause::Exists);
                    }
                }
            }
            if force && matches!(finding, Finding::Modified | Finding::Missing) {
                seen.insert(name.clone(), entry_digest(entry.as_ref()));
                finding = forced(finding, to.is_some());
            }
            is_refused |= matches!(
                finding,
                Finding::Conflict(_) | Finding::Modified | Finding::Missing
            );
            self.items
                .add(format!("{path}#{}.{name}", keys.join(".")), finding);
        }
        if !is_refused {
            // Whether the file can take it.
            Sides {
                seen: Some(&seen),
                ..sides
            }
            .merge(bytes)?;
        }
        if !seen.is_empty() {
            self.seen.entries.insert(path.to_owned(), seen);
        }
        Ok(())
    }

    /// Add what the machine settings of the Node keep from working.
    pub fn compare_machine(&mut self, library: &Library, next: &Record, machine: &RemoteMachine) {
        for variable in moved(&library.index().harnesses, machine) {
            let conflict = Finding::Conflict(LibraryCause::Machine);
            self.items.add(variable.to_owned(), conflict);
        }
        for path in managed(next.paths(), machine) {
            self.items
                .add(path, Finding::Conflict(LibraryCause::Machine));
        }
    }
}

/// Names of the servers that a harness finds in its second file, which Kleya never changes. The
/// harness takes duplicate keys and a byte order mark. What is no JSON has no servers.
fn second_servers(bytes: &[u8], keys: &[&str]) -> BTreeSet<String> {
    debug_assert!(bytes.len() <= LIBRARY_CONFIG_BYTES_MAX);
    debug_assert_ne!(keys.len(), 0);
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value = serde_json::from_str::<Value>(text).unwrap_or_default();
    let mut table = Some(&value);
    for key in keys {
        table = table.and_then(|table| table.get(key));
    }
    let names = table.and_then(Value::as_object).into_iter();
    names.flat_map(|table| table.keys().cloned()).collect()
}

/// Variables of the machine settings that move the files of one of `harnesses`.
pub fn moved<'a>(
    harnesses: &'a [HarnessId],
    machine: &'a RemoteMachine,
) -> impl Iterator<Item = &'static str> + 'a {
    let variables = harnesses
        .iter()
        .flat_map(|harness| harness.directory_variables().iter().copied());
    let all = ["HOME"].into_iter().chain(variables);
    all.filter(|name| machine.env.contains_key(*name))
}

/// Files of the machine settings that are, or stand in the way of, one of `paths`. Names that
/// differ only by case are one file on most Macs, and count as one everywhere.
pub fn managed<'a>(paths: impl Iterator<Item = &'a str>, machine: &RemoteMachine) -> Vec<String> {
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for path in paths {
        names.insert(path);
        names.extend(config_names(path).unwrap_or_default());
    }
    let ways: BTreeSet<&str> = names.iter().copied().flat_map(directories_to).collect();
    let managed = machine.files.keys().filter(|file| {
        // Written as in the document, which can have more than one spelling of a path.
        let file: Vec<_> = file
            .split('/')
            .filter(|part| !matches!(*part, "" | "."))
            .collect();
        let file = file.join("/").to_ascii_lowercase();
        names.contains(file.as_str()) || ways.contains(file.as_str())
    });
    managed.cloned().collect()
}

const fn forced(finding: Finding, is_wanted: bool) -> Finding {
    match (finding, is_wanted) {
        (Finding::Missing, true) => Finding::Create,
        (_, true) => Finding::Update,
        (_, false) => Finding::Remove,
    }
}

fn assess_file(found: &Found, old: Option<&FileRecord>, next: Option<&FileRecord>) -> Finding {
    match (found, old, next) {
        (Found::Refused(cause), ..) => Finding::Conflict(*cause),
        (Found::Absent, None, Some(_)) => Finding::Create,
        (Found::Absent, _, None) => Finding::Gone,
        (Found::Absent, Some(_), Some(_)) => Finding::Missing,
        (_, None, _) => Finding::Conflict(LibraryCause::Exists),
        (found, Some(old), _) if !old.is_at(found) => Finding::Modified,
        (_, Some(_), None) => Finding::Remove,
        (_, Some(old), Some(next)) if old.is_same(next) => Finding::Same,
        (_, Some(_), Some(_)) => Finding::Update,
    }
}

fn assess_entry(entry: Option<&Entry>, old: Option<&Fields>, next: Option<&Fields>) -> Finding {
    match (entry, old, next) {
        (None, None, Some(_)) => return Finding::Create,
        (None, _, None) => return Finding::Gone,
        (None, Some(_), Some(_)) => return Finding::Missing,
        (Some(_), None, _) => return Finding::Conflict(LibraryCause::Exists),
        _ => {}
    }
    if let (Some(Entry::Fields(now)), Some(old), Some(next)) = (entry, old, next) {
        // Somebody else has set a field that Kleya now needs.
        if next
            .keys()
            .any(|key| now.contains_key(key) && !old.contains_key(key))
        {
            return Finding::Conflict(LibraryCause::Exists);
        }
    }
    if !is_as_written(entry, old) {
        return Finding::Modified;
    }
    match next {
        None => Finding::Remove,
        Some(next) if old == Some(next) => Finding::Same,
        Some(_) => Finding::Update,
    }
}
