//! The set of the operator: what `kleya library use` installs for the whole user of this machine.

use crate::{
    failure, invalid, is_rendered,
    items::{Finding, Items},
    needed_variables, outcome_of, plan, private_dir,
    record::{Record, SetRecord},
    report,
    resolve::{leads_elsewhere, path_of, resolve, HomeDirectory, Resolved},
    tree::{Found, Tree},
    Home, LibraryStore, Link, Options, Stored, Surroundings, FILE_MODE,
};
use kleya_core::Result;
use node_core::library::{
    harness::render_here, limits::LIBRARY_CONFIG_BYTES_MAX, HarnessId, Library, LibraryCause,
    LibraryOutcome, LibraryReport, LibraryServerName,
};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

const IGNORE_FILE: &str = ".gitignore";

/// The set of the user, in a home directory whose lock the caller holds.
pub struct UserSet<'a> {
    store: LibraryStore<'a>,
    /// The home directory without links.
    real_home: PathBuf,
    is_present: bool,
}

/// What `kleya library use` was asked for.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The Library.
    pub library: &'a Library,
    /// Absolute path from which it was read.
    pub source: &'a Path,
    /// The harnesses that get it, or none for all of the Library.
    pub harnesses: Option<&'a [HarnessId]>,
    /// Whether links of the operator are followed.
    pub follow_links: bool,
    /// How the change is made.
    pub options: Options,
}

/// A directory or file of a harness that is elsewhere than when it was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    /// What an adapter calls it.
    pub place: String,
    /// Where the items of the set are.
    pub from: PathBuf,
    /// Where the harness looks now.
    pub to: PathBuf,
}

/// What a command did with the set, for the report and for what the operator should know.
#[derive(Debug)]
pub struct Used {
    /// The report. Its items are paths below the home directory, or absolute.
    pub report: LibraryReport,
    /// Absolute path from which the Library was read.
    pub source: Option<PathBuf>,
    /// The harnesses of the set, or those of the set that was removed.
    pub harnesses: Vec<HarnessId>,
    /// Real directories outside of the usual places, with the variable that names each.
    pub led: Vec<(PathBuf, Option<&'static str>)>,
    /// Files that the set has or would have.
    pub files: Vec<PathBuf>,
    /// Links that Kleya may follow only with consent, or cannot follow.
    pub blocked_links: Vec<Link>,
    /// Configuration files that somebody else has changed, so that their layout can differ.
    pub outdated: Vec<PathBuf>,
    /// What has moved since the set was installed.
    pub moved: Vec<Moved>,
    /// Servers that are left out, because they need a credential.
    pub left_out: Vec<LibraryServerName>,
}

impl Used {
    /// The answer to a request for the status if there is no set.
    #[must_use]
    pub fn none() -> Self {
        Self::new(report(LibraryOutcome::Status, None, &Items::default()))
    }

    fn new(report: LibraryReport) -> Self {
        Self {
            report,
            source: None,
            harnesses: Vec::new(),
            led: Vec::new(),
            files: Vec::new(),
            blocked_links: Vec::new(),
            outdated: Vec::new(),
            moved: Vec::new(),
            left_out: Vec::new(),
        }
    }
}

/// The directories of all sets, and of that of the user.
struct State<'a> {
    all: PathBuf,
    user: &'a Path,
}

impl<'a> UserSet<'a> {
    /// Open the set whose state is in `state`, a directory of the one for all sets. Creates
    /// nothing.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a directory cannot be opened or the state directory is not private,
    /// and [`kleya_core::Error::ConfigInvalid`] if the state would be in a mounted Space.
    pub fn open(home: &'a Path, state: &'a Path, around: &Surroundings<'_>) -> Result<Self> {
        let real_home = home.canonicalize()?;
        refuse_state_in_space(home, &real_home, state, around)?;
        let is_present = state.try_exists()?;
        let tree = if is_present {
            private_dir(state)?;
            Tree::open(state)?
        } else {
            Tree::absent()
        };
        let store = LibraryStore {
            home_path: home,
            state_path: state,
            home: Home::new(Tree::open(home)?, true),
            state: tree,
        };
        Ok(Self {
            store,
            real_home,
            is_present,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_hook(&mut self, hook: Option<&crate::tree::Hook>, cannot_exchange: bool) {
        self.store.home.set_hook(hook, cannot_exchange);
        self.store.state.hook = hook.cloned();
    }

    fn home(&self) -> HomeDirectory<'_> {
        HomeDirectory {
            given: self.store.home_path,
            real: &self.real_home,
        }
    }

    /// Create the state directory. Everything in the directory of all sets is ignored by Git, and
    /// that is so before anything else is in it. Returns the directories above it that are new,
    /// which belong to the set until it is removed.
    fn create_state(&mut self) -> Result<BTreeSet<String>> {
        if self.is_present {
            return Ok(BTreeSet::new());
        }
        let created = self.directories_above(|path| fs::symlink_metadata(path).is_err());
        let state = State {
            all: parent(self.store.state_path)?.to_path_buf(),
            user: self.store.state_path,
        };
        private_dir(&state.all)?;
        let all = Tree::open(&state.all)?;
        if all.read(IGNORE_FILE, 0)? == Found::Absent {
            all.write(IGNORE_FILE, (b"*\n", FILE_MODE), (&Found::Absent, 0))?;
            all.sync()?;
        }
        private_dir(state.user)?;
        #[allow(unused_mut)] // Only a test gives it a hook.
        let mut tree = Tree::open(state.user)?;
        #[cfg(test)]
        {
            tree.hook = self.store.state.hook.take();
        }
        self.store.state = tree;
        self.is_present = true;
        Ok(created)
    }

    /// The directories between the home directory and that of all sets for which `is_wanted` holds.
    fn directories_above(&self, is_wanted: impl Fn(&Path) -> bool) -> BTreeSet<String> {
        let home = self.store.home_path;
        let above = self.store.state_path.ancestors().skip(2);
        let above = above.take_while(|path| *path != home && path.starts_with(home));
        let keys = above.filter(|path| is_wanted(path)).filter_map(|path| {
            let key = path.strip_prefix(home).ok()?;
            key.to_str().map(str::to_owned)
        });
        keys.collect()
    }

    /// Remove the state directory if nothing is in it, and the one for all sets likewise. The
    /// directories above go too if they are among those that Kleya `created`.
    fn remove_state(&self, created: &BTreeSet<String>) -> Result<()> {
        let all = parent(self.store.state_path)?;
        let name = self
            .store
            .state_path
            .file_name()
            .and_then(|name| name.to_str());
        let tree = Tree::open(all)?;
        tree.remove_leftover(IGNORE_FILE)?;
        let is_gone = tree.remove_empty_directory(name.unwrap_or_default())?;
        // A removal that was stopped can have taken this file already.
        if is_gone && tree.names("")?.iter().all(|name| name == IGNORE_FILE) {
            let before = tree.read(IGNORE_FILE, LIBRARY_CONFIG_BYTES_MAX)?;
            if before != Found::Absent {
                tree.remove(IGNORE_FILE, (&before, LIBRARY_CONFIG_BYTES_MAX))?;
            }
            let name = all.file_name().and_then(|name| name.to_str());
            Tree::open(parent(all)?)?.remove_empty_directory(name.unwrap_or_default())?;
            // The deepest first.
            for path in self.directories_above(|_| true).iter().rev() {
                if created.contains(path) {
                    // One above it can be a link of the operator.
                    let path = self.store.home_path.join(path);
                    let name = path.file_name().and_then(|name| name.to_str());
                    let above = Tree::open(parent(&path)?)?;
                    above.remove_empty_directory(name.unwrap_or_default())?;
                }
            }
        }
        Ok(())
    }

    /// Make every path known that is outside the home directory and that a record or a stopped
    /// exchange names. After a harness has moved, some are at none of the places of the record.
    fn reach(&mut self, records: &[&Record], exchanged: Option<&str>) -> Result<()> {
        let directories = records.iter().flat_map(|record| &record.directories);
        let created: BTreeSet<String> = directories.cloned().collect();
        for record in records {
            let places = record.places();
            let paths = places.iter().map(|(_, real)| real).chain(record.paths());
            for path in paths {
                self.store.home.add(path, &created)?;
            }
        }
        for path in created.iter().map(String::as_str).chain(exchanged) {
            self.store.home.add(path, &created)?;
        }
        Ok(())
    }

    /// Say where the record is, because nobody can bring the files back without it.
    fn in_state<T>(&self, result: Result<T>) -> Result<T> {
        result.map_err(|error| {
            tracing::debug!(%error, "the state of the set cannot be read");
            failure(&format!(
                "the record in {} cannot be read: it is damaged, or another version of Kleya wrote \
                 it. Copies of your settings are in originals/ there, so keep it",
                self.store.state_path.display()
            ))
        })
    }

    /// End a change that was stopped, and read the record.
    fn settled(&mut self) -> Result<Option<Record>> {
        let (record, journal) = {
            let disk = self.store.disk();
            (
                self.in_state(disk.record())?,
                self.in_state(disk.journal())?,
            )
        };
        if let Some(journal) = journal {
            let exchanged = self.in_state(self.store.disk().exchanged())?;
            let records: Vec<_> = record.iter().chain(&journal.next).collect();
            self.reach(&records, exchanged.as_deref())?;
            self.store.recover()?;
        } else if self.is_present {
            let records: Vec<_> = record.iter().collect();
            self.reach(&records, None)?;
            // A change that ended before its journal was there can have left copies. They are in
            // the way of nothing.
            if let Err(error) = self.store.disk().clean(record.as_ref()) {
                tracing::warn!(%error, "old copies in the state directory are not removed");
            }
        }
        self.store.attached()
    }

    /// Install a Library in place of the one that is in use. `begin` is called right before the
    /// first write and can still refuse.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for a Library that this machine cannot have,
    /// the error of `begin`, and an I/O error if a write failed. The earlier state is back then.
    pub fn install(
        &mut self,
        request: Request<'_>,
        around: &Surroundings<'_>,
        begin: &dyn Fn() -> Result<()>,
    ) -> Result<Used> {
        let library = request.library;
        let harnesses = chosen(library, request.harnesses)?;
        let rendered = render_here(library, &self.store.node_paths()?, &harnesses)?;
        let old = self.settled()?;
        let resolved = resolve(&self.home(), &harnesses, around)?;
        let mut old = old;
        let has_moved = request.follow_links
            && self.follow_directories(old.as_mut(), &resolved, around.is_in_space);
        let refused = Self::refused_places(old.as_ref(), &resolved, request.follow_links);
        if let Some((items, blocked_links)) = refused {
            let report = report(LibraryOutcome::Refused, old.as_ref(), &items);
            let mut used = self.used(report, library, &harnesses, &resolved);
            used.blocked_links = blocked_links;
            return Ok(used);
        }
        let set = SetRecord {
            source: text(request.source)?,
            harnesses: harnesses.clone(),
            places: resolved.to_places(),
            originals: std::collections::BTreeMap::new(),
        };
        for (_, real) in set.places.iter() {
            let created = old.as_ref().map(|old| old.directories.clone());
            self.store.home.add(real, &created.unwrap_or_default())?;
        }
        let store = &self.store;
        let (mut next, conflicts) =
            plan::next_record(&store.home, library, &rendered, old.as_ref(), Some(set))?;
        let mut plan = store.compare(old.as_ref(), Some(&next), request.options.force)?;
        let files: BTreeSet<String> = next.paths().map(str::to_owned).collect();
        plan.items.extend(conflicts);
        let outcome = outcome_of(old.as_ref(), &next, &plan, request.options.dry_run);
        let loose_files = plan::loose_files(&store.home, &next)?;
        let (mut attached, mut outdated) = (old.clone(), BTreeSet::new());
        if has_moved && outcome == LibraryOutcome::Unchanged {
            self.store.disk().save(old.as_ref())?;
        }
        if outcome == LibraryOutcome::Changed {
            begin()?;
            let created = self.create_state()?;
            next.directories.extend(created.iter().cloned());
            if has_moved {
                // The way back leads through the directories as they are now.
                self.store.disk().save(old.as_ref())?;
            }
            let installed = self.store.install(library, old.as_ref(), next, plan.seen);
            if installed.is_err() && old.is_none() {
                // Nothing is in it, unless the change has to be completed later.
                let _ = self.remove_state(&created);
            }
            (attached, outdated) = installed?;
        }
        let mut report = report(outcome, attached.as_ref(), &plan.items);
        report.loose_files = loose_files;
        self.add_needs(&mut report, library, &harnesses, around.search_path);
        let mut used = self.used(report, library, &harnesses, &resolved);
        used.outdated = self.paths(&outdated);
        used.files = self.paths(&files);
        Ok(used)
    }

    /// Remove the set, and bring back what was there before.
    ///
    /// # Errors
    ///
    /// Returns the error of `begin`, and an I/O error if a write failed. The earlier state is back
    /// then.
    pub fn remove(&mut self, options: Options, begin: &dyn Fn() -> Result<()>) -> Result<Used> {
        let old = self.settled()?;
        let Some(old) = old else {
            let all = parent(self.store.state_path)?;
            if !options.dry_run && all.try_exists()? {
                self.remove_state(&BTreeSet::new())?;
            }
            let outcome = if options.dry_run {
                LibraryOutcome::Planned
            } else {
                LibraryOutcome::Unchanged
            };
            return Ok(Used::new(report(outcome, None, &Items::default())));
        };
        let store = &self.store;
        let mut plan = plan::Plan::new(&store.home, Some(&old), None, options.force)?;
        for plugin in store.contents().data()? {
            let path = store.contents().data_path(&plugin);
            let item = path.strip_prefix(store.home_path).unwrap_or(&path);
            let item = item.to_string_lossy();
            plan.items
                .add(old.places().shown(&item, ""), Finding::Remove);
        }
        let outcome = if plan.items.is_refused() {
            LibraryOutcome::Refused
        } else if options.dry_run {
            LibraryOutcome::Planned
        } else {
            LibraryOutcome::Changed
        };
        let (mut attached, mut outdated) = (Some(&old), BTreeSet::new());
        if outcome == LibraryOutcome::Changed {
            begin()?;
            outdated = store.disk().change(Some(&old), None, plan.seen)?;
            attached = None;
            if let Err(error) = self.remove_state(&old.directories) {
                tracing::warn!(%error, "the state directory of the set is not removed");
            }
        }
        let mut used = Used::new(report(outcome, attached, &plan.items));
        used.harnesses = old.set.map_or_default(|set| set.harnesses);
        used.outdated = self.paths(&outdated);
        Ok(used)
    }

    /// Compare the disk with what Kleya wrote. Changes nothing but a change that was stopped.
    ///
    /// # Errors
    ///
    /// Returns an error if a stopped change cannot be completed or a file cannot be read.
    pub fn status(&mut self, around: &Surroundings<'_>) -> Result<Used> {
        let Some(record) = self.settled()? else {
            return Ok(Used::none());
        };
        let Some(set) = record.set.clone() else {
            return Err(failure("the record of the set is damaged"));
        };
        let store = &self.store;
        let mut plan = store.compare(Some(&record), Some(&record), false)?;
        let resolved = resolve(&self.home(), &set.harnesses, around)?;
        for (item, cause) in &resolved.conflicts {
            plan.items.add(item.clone(), Finding::Conflict(*cause));
        }
        let moved = self.moved(&record, &resolved);
        for moved in &moved {
            for (path, finding) in [(&moved.from, Finding::Remove), (&moved.to, Finding::Create)] {
                let item = path.strip_prefix(&self.real_home).unwrap_or(path);
                let shown = record.places().shown(&item.to_string_lossy(), "");
                plan.items.add(shown, finding);
            }
        }
        let mut report = report(LibraryOutcome::Status, Some(&record), &plan.items);
        report.loose_files = plan::loose_files(&store.home, &record)?;
        let mut left_out = Vec::new();
        if let Stored::Whole(library) = store.contents().load(&record.digest)? {
            // A Library that this version refuses is one that it would write differently.
            report.stale = store
                .node_paths()
                .and_then(|paths| render_here(&library, &paths, &set.harnesses))
                .and_then(|rendered| is_rendered(&library, &rendered, &record))
                .map_or(true, |is_rendered| !is_rendered);
            self.add_needs(&mut report, &library, &set.harnesses, around.search_path);
            left_out = servers_left_out(&library, &set.harnesses);
        }
        let mut used = Used::new(report);
        used.source = Some(PathBuf::from(set.source));
        (used.harnesses, used.moved, used.left_out) = (set.harnesses, moved, left_out);
        Ok(used)
    }

    /// Places that cannot be used, and links that need consent. None if every place is usable.
    fn refused_places(
        old: Option<&Record>,
        resolved: &Resolved,
        follow_links: bool,
    ) -> Option<(Items, Vec<Link>)> {
        let mut items = Items::default();
        let mut links = resolved.blocked_links.clone();
        for (item, cause) in &resolved.conflicts {
            items.add(item.clone(), Finding::Conflict(*cause));
        }
        let known = old.map_or_default(Record::places);
        for (place, found) in &resolved.places {
            let is_known = known
                .iter()
                .any(|(old, real)| old == *place && real == found.real);
            if let Some(link) = found.link.as_ref().filter(|_| !follow_links && !is_known) {
                items.add((*place).to_owned(), Finding::Conflict(LibraryCause::Path));
                links.push(link.clone());
            }
        }
        links.sort();
        links.dedup_by(|one, other| one.at == other.at);
        items.is_refused().then_some((items, links))
    }

    /// Follow directories that the operator has moved with the items of the set, and linked to.
    /// Returns whether there was one.
    fn follow_directories(
        &self,
        old: Option<&mut Record>,
        resolved: &Resolved,
        is_in_space: &dyn Fn(&Path) -> bool,
    ) -> bool {
        let Some(old) = old else {
            return false;
        };
        let mut has_moved = false;
        for (place, was) in old.places().iter() {
            let Some(now) = resolved.places.get(place).map(|found| &found.real) else {
                continue;
            };
            let leads = leads_elsewhere(&self.home(), was, is_in_space);
            if now != was && leads.as_ref() == Some(now) {
                old.follow_directory(was, now);
                has_moved = true;
            }
        }
        has_moved
    }

    /// Places with items of the set that are elsewhere now.
    fn moved(&self, record: &Record, resolved: &Resolved) -> Vec<Moved> {
        let places = record.places();
        let paths: Vec<&str> = record.paths().collect();
        let is_used = |real: &str| {
            let below = |path: &str| path == real || path.starts_with(&format!("{real}/"));
            paths.iter().any(|path| below(path))
        };
        let moved = resolved.places.iter().filter_map(|(place, found)| {
            let was = places.real(place);
            (was != found.real && is_used(&was)).then(|| Moved {
                place: (*place).to_owned(),
                from: path_of(&self.real_home, &was),
                to: path_of(&self.real_home, &found.real),
            })
        });
        moved.collect()
    }

    fn paths(&self, keys: &BTreeSet<String>) -> Vec<PathBuf> {
        keys.iter()
            .map(|key| path_of(&self.real_home, key))
            .collect()
    }

    fn used(
        &self,
        report: LibraryReport,
        library: &Library,
        harnesses: &[HarnessId],
        resolved: &Resolved,
    ) -> Used {
        let mut used = Used::new(report);
        let led = resolved.places.values();
        let led = led.filter(|found| found.link.is_some() || found.variable.is_some());
        let led = led.map(|found| (path_of(&self.real_home, &found.real), found.variable));
        let led: BTreeSet<_> = led.collect();
        used.led = led.into_iter().collect();
        used.harnesses = harnesses.to_vec();
        used.left_out = servers_left_out(library, harnesses);
        used
    }

    /// Add the programs that the installed servers lack, and the credentials of those left out.
    fn add_needs(
        &self,
        report: &mut LibraryReport,
        library: &Library,
        harnesses: &[HarnessId],
        search_path: &str,
    ) {
        self.store.add_needs(report, library, search_path);
        let left_out = servers_left_out(library, harnesses);
        report
            .missing_commands
            .retain(|name| is_for(library, name, harnesses) && !left_out.contains(name));
        let needed = needed_variables(library, |name| left_out.contains(name));
        report.credentials_needed = needed.into_iter().collect();
    }
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent()
        .ok_or_else(|| invalid("the state directory has no parent"))
}

fn text(path: &Path) -> Result<String> {
    let text = path.to_str().filter(|_| path.is_absolute());
    text.map(str::to_owned)
        .ok_or_else(|| invalid("the path of the Library is not UTF-8"))
}

/// Every host of a Space would get the record and the copies of configuration files.
fn refuse_state_in_space(
    home: &Path,
    real_home: &Path,
    state: &Path,
    around: &Surroundings<'_>,
) -> Result<()> {
    let home = HomeDirectory {
        given: home,
        real: real_home,
    };
    if crate::resolve::is_reachable(&home, state, around.is_in_space) {
        return Ok(());
    }
    Err(invalid(&format!(
        "{} cannot be used, because it leads into a mounted Space or nowhere",
        state.display()
    )))
}

/// The harnesses of the set, sorted. One that the Library leaves out is refused.
fn chosen(library: &Library, wanted: Option<&[HarnessId]>) -> Result<Vec<HarnessId>> {
    let all = &library.index().harnesses;
    let Some(wanted) = wanted else {
        return Ok(all.clone());
    };
    if let Some(other) = wanted.iter().find(|harness| !all.contains(harness)) {
        return Err(invalid(&format!(
            "the Library '{}' is not for the harness '{other}'",
            library.index().name
        )));
    }
    let chosen = all.iter().filter(|harness| wanted.contains(harness));
    Ok(chosen.copied().collect())
}

/// Whether one of `harnesses` gets the server, apart from its credentials.
fn is_for(library: &Library, name: &LibraryServerName, harnesses: &[HarnessId]) -> bool {
    let entry = library.index().servers.get(name);
    let own = entry.and_then(|entry| entry.server.harnesses.as_deref());
    own.unwrap_or_default()
        .iter()
        .any(|harness| harnesses.contains(harness))
}

/// Servers that these harnesses would get if they did not need a credential.
fn servers_left_out(library: &Library, harnesses: &[HarnessId]) -> Vec<LibraryServerName> {
    let servers = library.index().servers.iter().filter(|(name, entry)| {
        let credentials = entry.server.credentials(name);
        is_for(library, name, harnesses) && credentials.is_ok_and(|all| !all.is_empty())
    });
    servers.map(|(name, _)| name.clone()).collect()
}
