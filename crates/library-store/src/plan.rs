//! Compares what a Library needs with the record and with the disk. Changes nothing.

use super::{
    contents::mode,
    items::{Finding, Items},
    merge::{fields_of, is_as_written, Sides},
    record::{
        digest, entry_digest, ConfigRecord, FileRecord, Record, Seen, SeenFile, SetRecord, Source,
        VERSION,
    },
    tree::Found,
};
use crate::{
    home::Home,
    ignore::{usable, IgnoreRecord},
    places::Places,
};
use kleya_core::{Error, Result};
use node_core::library::{
    config::{is_strict_json, ConfigFile, Edited, Entry, Fields},
    harness::{
        may_ignore_loose_json, rival_keys, second_file, ConfigFormat, ConfigTable, FileSource,
        Rendered, RenderedFile, Scope, IGNORE_FILE,
    },
    limits::{LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_CONFIG_BYTES_MAX},
    machine::{directories_to, managed, moved, Managed},
    HarnessId, Library, LibraryCause, LibraryServerName,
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

/// The bytes of the file that an adapter writes to `path`, and where they come from.
pub fn contents_of<'l>(
    library: &'l Library,
    path: &str,
    file: &'l RenderedFile,
) -> Result<(&'l [u8], Source)> {
    match &file.source {
        FileSource::Bundle(from) => {
            let bytes = library.contents(from);
            let bytes = bytes.ok_or_else(|| crate::failure("a file has no contents"))?;
            Ok((bytes, Source::Bundle(from.clone())))
        }
        FileSource::Generated(text) => {
            if text.len() > LIBRARY_CONFIG_BYTES_MAX {
                return Err(Error::ConfigInvalid {
                    reason: format!("{path} would be larger than 1 MiB"),
                });
            }
            Ok((text.as_bytes(), Source::Text(text.clone())))
        }
    }
}

/// The files of a Library by their real paths, before anything on the disk is known.
pub fn files(
    library: &Library,
    rendered: &Rendered,
    places: &Places,
) -> Result<BTreeMap<String, FileRecord>> {
    let mut files = BTreeMap::new();
    for (path, file) in &rendered.files {
        let (bytes, source) = contents_of(library, path, file)?;
        let record = FileRecord {
            blake3: digest(bytes),
            mode: mode(file.executable),
            source,
        };
        // Two places can be one directory, and both then get the same skills.
        files.insert(places.real(path), record);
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
pub fn follow_names<T>(
    home: &Home,
    places: &Places,
    configs: &mut BTreeMap<String, T>,
) -> Result<()> {
    for path in configs.keys().cloned().collect::<Vec<_>>() {
        if exists(home, &path)? {
            continue;
        }
        for other in places.real_names(places.names(&path).unwrap_or_default()) {
            if !configs.contains_key(&other) && exists(home, &other)? {
                if let Some(config) = configs.remove(&path) {
                    configs.insert(other, config);
                }
                break;
            }
        }
    }
    Ok(())
}

fn exists(home: &Home, path: &str) -> Result<bool> {
    Ok(home.read(path, 0)? != Found::Absent)
}

/// The record that this Library will have, and conflicts that keep it from being known.
pub fn next_record(
    home: &Home,
    library: &Library,
    rendered: &Rendered,
    old: Option<&Record>,
    set: Option<SetRecord>,
) -> Result<(Record, Items)> {
    let places = set.as_ref().map(|set| set.places.clone());
    let places = places.unwrap_or_default();
    let (configs, items) = next_configs(home, rendered, old, &places)?;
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
        files: files(library, rendered, &places)?,
        configs,
        directories: old.map_or_default(|old| old.directories.clone()),
        set,
    };
    record
        .directories
        .extend(new_directories(home, old, &record)?);
    Ok((record, items))
}

/// The entries of every configuration file by its real path.
fn next_configs(
    home: &Home,
    rendered: &Rendered,
    old: Option<&Record>,
    places: &Places,
) -> Result<(BTreeMap<String, ConfigRecord>, Items)> {
    let mut items = Items::default();
    let mut configs = BTreeMap::new();
    for table in &rendered.tables {
        let names = places.real_names(table.files);
        let mut present = Vec::new();
        for path in &names {
            if exists(home, path)? {
                present.push(path);
            }
        }
        if present.len() > 1 {
            for path in present {
                let conflict = Finding::Conflict(LibraryCause::Ambiguous);
                items.add(places.shown(path, ""), conflict);
            }
            continue;
        }
        let known = old.and_then(|old| {
            let mut names = names.iter();
            names.find_map(|path| old.configs.get_key_value(path))
        });
        let path = present.first().copied().or(known.map(|(path, _)| path));
        let path = path.unwrap_or(&names[0]);
        let known = known
            .filter(|_| !present.is_empty())
            .map(|(_, config)| config);
        let config = match config_record(home, path, table, known)? {
            // Links can make one file of the settings of two harnesses, which nobody can read.
            Ok(_) if configs.contains_key(path) => Err(LibraryCause::Path),
            config => config,
        };
        match config {
            Ok(config) => {
                configs.insert(path.clone(), config);
            }
            Err(cause) => items.add(places.shown(path, ""), Finding::Conflict(cause)),
        }
    }
    Ok((configs, items))
}

fn config_record(
    home: &Home,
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

/// The configuration files of a Library that Kleya reads, but an engine of their harness ignores
/// as a whole, because they are not strict JSON. A file that nobody can read is a conflict instead.
pub fn loose_files(home: &Home, record: &Record) -> Result<Vec<String>> {
    let places = record.places();
    let mut loose = Vec::new();
    for (path, config) in &record.configs {
        let names = places.names(path).unwrap_or_default();
        let keys: Vec<&str> = config.keys.iter().map(String::as_str).collect();
        if names.iter().any(|name| may_ignore_loose_json(name))
            && is_loose(home, path, config.format, &keys)?
        {
            loose.push(places.shown(path, ""));
        }
    }
    debug_assert!(loose.len() <= record.configs.len());
    Ok(loose)
}

/// Like [`loose_files`], for a project, whose configuration files are whole files of Kleya.
/// Somebody can have added a comment since.
pub fn loose_project_files(home: &Home, record: &Record) -> Result<Vec<String>> {
    let mut loose = Vec::new();
    for harness in HarnessId::ALL {
        let path = harness.servers_file(Scope::Project);
        if record.files.contains_key(path)
            && may_ignore_loose_json(path)
            && is_loose(home, path, ConfigFormat::Jsonc, &["mcpServers"])?
        {
            loose.push(path.to_owned());
        }
    }
    debug_assert!(loose.len() <= record.files.len());
    Ok(loose)
}

/// Whether Kleya reads the configuration file at `path`, although it is not strict JSON.
fn is_loose(home: &Home, path: &str, format: ConfigFormat, keys: &[&str]) -> Result<bool> {
    let Ok(Some(bytes)) = read_config(home, path)? else {
        return Ok(false);
    };
    let is_read = ConfigFile::open(Some(&bytes), format, keys).is_ok();
    Ok(is_read && !is_strict_json(&bytes))
}

/// Read a configuration file within its limit.
pub fn read_config(home: &Home, path: &str) -> Result<Edited<Option<Vec<u8>>>> {
    Ok(match home.read_config(path)? {
        Found::Absent => Ok(None),
        Found::File { bytes, .. } => Ok(Some(bytes)),
        Found::Large { .. } => Err(LibraryCause::Size),
        Found::Refused(cause) => Err(cause),
    })
}

fn new_directories(home: &Home, old: Option<&Record>, record: &Record) -> Result<BTreeSet<String>> {
    let needed: BTreeSet<&str> = record.paths().flat_map(directories_to).collect();
    let mut new = BTreeSet::new();
    if home.is_careful {
        // The directory of a new skill is refused if somebody has one. If it is there, it is the
        // rest of an earlier set, and goes with this one.
        let places = record.places();
        let is_new = |path: &&String| old.is_none_or(|old| !old.files.contains_key(*path));
        for path in record.files.keys().filter(is_new) {
            let own = places.directory_of(path);
            let ways = directories_to(path).filter(|way| way.len() >= own.len());
            new.extend(ways.map(str::to_owned));
        }
    }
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
        home: &Home,
        old: Option<&Record>,
        next: Option<&Record>,
        force: bool,
    ) -> Result<Self> {
        let mut plan = Self::default();
        let records = || old.into_iter().chain(next);
        let places = [next, old].map(|record| record.map_or_default(Record::places));
        let places_with = |path: &String| {
            let is_new = next.is_some_and(|next| next.files.contains_key(path));
            &places[usize::from(!is_new)]
        };
        let paths: BTreeSet<&String> = records().flat_map(|record| record.files.keys()).collect();
        for path in paths {
            let file = |record: Option<&'_ Record>| {
                record.and_then(|record| record.files.get(path)).cloned()
            };
            let found = home.read(path, LIBRARY_BUNDLE_BYTES_MAX)?;
            let mut finding = assess_file(&found, file(old).as_ref(), file(next).as_ref());
            if is_ignore_file(path)
                && file(old).is_none()
                && file(next).is_some_and(|next| next.is_at(&found))
            {
                // It stayed when an earlier set went, because something was beside it.
                finding = Finding::Create;
            }
            if force && matches!(finding, Finding::Modified | Finding::Missing) {
                plan.seen
                    .files
                    .extend(SeenFile::of(&found).map(|seen| (path.clone(), seen)));
                finding = forced(finding, file(next).is_some());
            }
            let places = places_with(path);
            let directory = places.directory_of(path);
            plan.items.add(places.shown(directory, ""), finding);
        }
        if let Some(next) = next.filter(|_| home.is_careful) {
            plan.compare_directories(home, old, next, &places[0])?;
        }
        let paths = records().flat_map(|record| record.ignores().map(|(path, _)| path));
        for path in paths.collect::<BTreeSet<_>>() {
            let found = home.read(path, LIBRARY_CONFIG_BYTES_MAX)?;
            let sides = [old, next].map(|record| record.and_then(|record| record.ignore(path)));
            let mut finding = assess_ignore(&found, sides);
            if force && finding == Finding::Missing {
                finding = Finding::Create;
            }
            plan.items.add(path.clone(), finding);
        }
        let paths: BTreeSet<&String> = records().flat_map(|record| record.configs.keys()).collect();
        for path in paths {
            plan.compare_config(home, path, (old, next), force)?;
        }
        Ok(plan)
    }

    /// Refuse the directory of a new skill or plugin if somebody has one with its name.
    fn compare_directories(
        &mut self,
        home: &Home,
        old: Option<&Record>,
        next: &Record,
        places: &Places,
    ) -> Result<()> {
        let directories = |record: &Record| -> BTreeSet<String> {
            let all = record.files.keys().map(|path| places.directory_of(path));
            all.map(str::to_owned).collect()
        };
        let known = old.map_or_default(directories);
        for directory in directories(next).difference(&known) {
            let ignore = format!("{directory}/{IGNORE_FILE}");
            let has_ignore_file = match next.files.get(&ignore) {
                Some(file) => file.is_at(&home.read(&ignore, LIBRARY_CONFIG_BYTES_MAX)?),
                None => false,
            };
            if home.is_taken(directory, has_ignore_file)? {
                let conflict = Finding::Conflict(LibraryCause::Exists);
                self.items.add(places.shown(directory, ""), conflict);
            }
        }
        Ok(())
    }

    fn compare_config(
        &mut self,
        home: &Home,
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
        let record = next.filter(|_| to.is_some()).or(old);
        let places = record.map_or_default(Record::places);
        let assessed = match read_config(home, path)? {
            Ok(bytes) => self.assess_entries((path, &places), bytes.as_deref(), sides, force),
            Err(cause) => Err(cause),
        };
        if let Err(cause) = assessed {
            let item = places.shown(path, "");
            self.items.add(item, Finding::Conflict(cause));
        }
        if let (Some(to), Some(second)) = (&to, second_file(&places.named(path))) {
            self.compare_second(home, (second, &places), from.as_ref(), to)?;
        }
        Ok(())
    }

    /// Refuse each new server that would hide one of the user in the file `second`. If Kleya does
    /// not read that file, but the harness may, nobody knows what would be hidden.
    fn compare_second(
        &mut self,
        home: &Home,
        (second, places): (&str, &Places),
        from: Option<&ConfigRecord>,
        to: &ConfigRecord,
    ) -> Result<()> {
        let is_new =
            |name: &&LibraryServerName| from.is_none_or(|from| !from.entries.contains_key(*name));
        let mut new = to.entries.keys().filter(is_new).peekable();
        if new.peek().is_none() {
            return Ok(());
        }
        let second = places.real(second);
        // Kleya only reads it, so it may have a second name.
        let found = match home.read(&second, LIBRARY_CONFIG_BYTES_MAX)? {
            Found::Absent => Ok(Vec::new()),
            Found::File { bytes, .. } => Ok(bytes),
            Found::Large { .. } => Err(LibraryCause::Size),
            Found::Refused(cause) => Err(cause),
        };
        let bytes = match found {
            Ok(bytes) => bytes,
            Err(cause) => {
                let item = places.shown(&second, "");
                self.items.add(item, Finding::Conflict(cause));
                return Ok(());
            }
        };
        let keys: Vec<&str> = to.keys.iter().map(String::as_str).collect();
        let hidden = second_servers(&bytes, &keys);
        for name in new.filter(|name| hidden.contains(name.as_str())) {
            let item = places.shown(&second, &format!("#{}.{name}", keys.join(".")));
            self.items
                .add(item, Finding::Conflict(LibraryCause::Exists));
        }
        Ok(())
    }

    fn assess_entries(
        &mut self,
        (path, places): (&str, &Places),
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
                if let Some(rival) = rival_keys(&places.named(path)) {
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
            let entry = format!("#{}.{name}", keys.join("."));
            self.items.add(places.shown(path, &entry), finding);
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

    /// Add what the settings of the machine keep from working.
    pub fn compare_machine(&mut self, library: &Library, next: &Record, machine: &Managed) {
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

/// Whether `path` is an ignore file in the directory of a skill or plugin. No skill has one of its
/// own.
pub fn is_ignore_file(path: &str) -> bool {
    path.rsplit('/').next() == Some(IGNORE_FILE)
}

/// Compare an ignore file with the lines that Kleya has added, and with those that it will add.
fn assess_ignore(found: &Found, [old, next]: [Option<&IgnoreRecord>; 2]) -> Finding {
    let now = match found {
        Found::File { bytes, .. } => bytes.as_slice(),
        _ => &[],
    };
    let is_in = |record: Option<&IgnoreRecord>| record.is_some_and(|record| record.is_in(now));
    match (old, next) {
        (_, None) if is_in(old) => Finding::Remove,
        (_, None) => Finding::Gone,
        (Some(_), Some(_)) if is_in(next) => Finding::Same,
        (Some(_), Some(_)) if is_in(old) => Finding::Update,
        (Some(_), Some(_)) => match found {
            Found::Refused(cause) => Finding::Conflict(*cause),
            Found::Large { .. } => Finding::Conflict(LibraryCause::Size),
            Found::Absent | Found::File { .. } => Finding::Missing,
        },
        (None, Some(_)) if is_in(next) => Finding::Create,
        (None, Some(_)) => usable(found).map_or_else(Finding::Conflict, |_| Finding::Create),
    }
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
