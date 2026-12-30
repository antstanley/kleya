//! The set of the operator: what `kleya library use` installs for the whole user of this machine.

use crate::{
    commands, failure, invalid, is_rendered,
    items::{Finding, Items},
    outcome_of, outcome_of_removal,
    permissions::{needed, Allowed, Grants, NeededSecret},
    plan, private_dir,
    record::Record,
    report,
    resolve::{leads_elsewhere, path_of, resolve, HomeDirectory, Resolved},
    state::State,
    tree::Tree,
    Home, LibraryStore, Link, Options, Stored, Surroundings, Told,
};
use kleya_core::Result;
use node_core::library::{
    harness::render_here, HarnessId, Library, LibraryCause, LibraryOutcome, LibraryReport,
    LibraryServerName,
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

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
    /// The servers that may get secrets. Every other one that needs a credential is left out.
    pub grants: Option<&'a Grants>,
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
    /// Credentials of the servers that are left out for lack of one.
    pub left_out: Vec<NeededSecret>,
    /// Credentials that servers of the set may get at each start.
    pub allowed: Vec<NeededSecret>,
    /// Directories in which an ignore file of Kleya stays, because it hides something.
    pub kept_ignores: Vec<PathBuf>,
    /// Files that Kleya leaves to the repository of the project, which has them now.
    pub given_up: Vec<PathBuf>,
    /// Files of Kleya that were removed, although a commit of the repository has one there. The
    /// next commit would delete that.
    pub removed_from_commit: Vec<PathBuf>,
}

impl Used {
    /// The answer to a request for the status if there is no set.
    #[must_use]
    pub fn none() -> Self {
        Self::new(report(LibraryOutcome::Status, None, &Items::default()))
    }

    /// The answer to a request to remove a set that is not there.
    #[must_use]
    pub fn nothing_to_remove(options: Options) -> Self {
        let outcome = if options.dry_run {
            LibraryOutcome::Planned
        } else {
            LibraryOutcome::Unchanged
        };
        Self::new(report(outcome, None, &Items::default()))
    }

    /// The answer to a request to remove a set whose project is gone.
    #[must_use]
    pub fn forgotten(options: Options) -> Self {
        let mut used = Self::nothing_to_remove(options);
        if !options.dry_run {
            used.report.outcome = LibraryOutcome::Changed;
        }
        used
    }

    pub(crate) fn new(report: LibraryReport) -> Self {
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
            allowed: Vec::new(),
            kept_ignores: Vec::new(),
            given_up: Vec::new(),
            removed_from_commit: Vec::new(),
        }
    }
}

impl Used {
    /// Say which servers may get secrets, and which are left out for lack of one.
    pub(crate) fn tell_secrets(&mut self, library: &Library, allowed: &Allowed) {
        self.left_out = needed(library, &self.harnesses, |name| !allowed.has(name));
        self.allowed = needed(library, &self.harnesses, |name| allowed.has(name));
    }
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
            nursery: None,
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

    fn state(&self) -> Result<State<'a>> {
        Ok(State {
            home: self.store.home_path,
            all: parent(self.store.state_path)?.to_path_buf(),
            own: self.store.state_path,
        })
    }

    /// Create the state directory if it is not there.
    fn create_state(&mut self) -> Result<()> {
        if !self.is_present {
            self.state()?.create()?;
            self.store.open_state()?;
            self.is_present = true;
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

    /// End a change that was stopped, and read the record.
    fn settled(&mut self) -> Result<Option<Record>> {
        let (record, journal) = {
            let disk = self.store.disk();
            (
                self.store.in_state(disk.record())?,
                self.store.in_state(disk.journal())?,
            )
        };
        if let Some(journal) = journal {
            let exchanged = self.store.in_state(self.store.disk().exchanged())?;
            let records: Vec<_> = record.iter().chain(&journal.next).collect();
            self.reach(&records, exchanged.as_deref())?;
            self.store.recover()?;
        } else if self.is_present {
            let records: Vec<_> = record.iter().collect();
            self.reach(&records, None)?;
            self.store.tidy(record.as_ref());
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
        let mut old = self.settled()?;
        let for_library = (library, harnesses.as_slice());
        let dry_run = request.options.dry_run;
        let allowed = Allowed::new(request.grants, for_library, old.as_ref(), dry_run)?;
        let receivers = allowed.receivers(self.store.state_path);
        let paths = self.store.node_paths()?;
        let rendered = render_here(library, &paths, &harnesses, &receivers)?;
        let resolved = resolve(&self.home(), &harnesses, around)?;
        let has_moved = request.follow_links
            && self.follow_directories(old.as_mut(), &resolved, around.is_in_space);
        let refused = Self::refused_places(old.as_ref(), &resolved, request.follow_links);
        if let Some((items, blocked_links)) = refused {
            let report = report(LibraryOutcome::Refused, old.as_ref(), &items);
            let mut used = self.used(report, &harnesses, &resolved);
            used.tell_secrets(library, &allowed);
            used.blocked_links = blocked_links;
            return Ok(used);
        }
        let source = text(request.source)?;
        let set = allowed.set(source, &harnesses, resolved.to_places());
        for (_, real) in set.places.iter() {
            let created = old.as_ref().map(|old| old.directories.clone());
            self.store.home.add(real, &created.unwrap_or_default())?;
        }
        let store = &self.store;
        let (next, conflicts) =
            plan::next_record(&store.home, library, &rendered, old.as_ref(), Some(set))?;
        let mut plan = store.compare(old.as_ref(), Some(&next), request.options.force)?;
        let files: BTreeSet<String> = next.paths().map(str::to_owned).collect();
        plan.items.extend(conflicts);
        let outcome = outcome_of(old.as_ref(), &next, &plan, request.options.dry_run);
        let loose_files = plan::loose_files(&store.home, &next)?;
        let (mut attached, mut told) = (old.clone(), Told::default());
        if has_moved && outcome == LibraryOutcome::Unchanged {
            self.store.disk().save(old.as_ref())?;
        }
        if outcome == LibraryOutcome::Changed {
            begin()?;
            self.create_state()?;
            if has_moved {
                // The way back leads through the directories as they are now.
                self.store.disk().save(old.as_ref())?;
            }
            let next = (next, plan.seen);
            let installed = self.store.install(library, old.as_ref(), next, &|| Ok(()));
            if installed.is_err() && old.is_none() {
                // Nothing is in it, unless the change has to be completed later.
                let _ = self.state()?.remove();
            }
            (attached, told) = installed?;
        }
        let mut report = report(outcome, attached.as_ref(), &plan.items);
        report.loose_files = loose_files;
        self.store
            .add_needs_here(&mut report, for_library, &allowed, around.search_path);
        let mut used = self.used(report, &harnesses, &resolved);
        used.tell_secrets(library, &allowed);
        used.outdated = self.paths(&told.outdated);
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
            if !options.dry_run {
                self.state()?.remove()?;
            }
            return Ok(Used::nothing_to_remove(options));
        };
        let store = &self.store;
        let mut plan = plan::Plan::new(&store.home, Some(&old), None, options.force)?;
        store.add_data(&mut plan, &old)?;
        let outcome = outcome_of_removal(&plan, options.dry_run);
        let (mut attached, mut told) = (Some(&old), Told::default());
        if outcome == LibraryOutcome::Changed {
            begin()?;
            told = store
                .disk()
                .change(Some(&old), None, plan.seen, &|| Ok(()))?;
            attached = None;
            if let Err(error) = self.state()?.remove() {
                tracing::warn!(%error, "the state directory of the set is not removed");
            }
        }
        let mut used = Used::new(report(outcome, attached, &plan.items));
        used.harnesses = old.set.map_or_default(|set| set.harnesses);
        used.outdated = self.paths(&told.outdated);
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
        let allowed = record.allowed();
        let mut library = None;
        if let Stored::Whole(stored) = store.contents().load(&record.digest)? {
            let receivers = allowed.receivers(store.state_path);
            // A Library that this version refuses is one that it would write differently.
            report.stale = store
                .node_paths()
                .and_then(|paths| render_here(&stored, &paths, &set.harnesses, &receivers))
                .and_then(|rendered| is_rendered(&stored, &rendered, &record))
                .map_or(true, |is_rendered| !is_rendered);
            let for_library = (&*stored, set.harnesses.as_slice());
            store.add_needs_here(&mut report, for_library, &allowed, around.search_path);
            library = Some(stored);
        }
        let mut used = Used::new(report);
        used.source = Some(PathBuf::from(set.source));
        (used.harnesses, used.moved) = (set.harnesses, moved);
        if let Some(library) = &library {
            used.tell_secrets(library, &allowed);
        }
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

    fn used(&self, report: LibraryReport, harnesses: &[HarnessId], resolved: &Resolved) -> Used {
        let mut used = Used::new(report);
        let led = resolved.places.values();
        let led = led.filter(|found| found.link.is_some() || found.variable.is_some());
        let led = led.map(|found| (path_of(&self.real_home, &found.real), found.variable));
        let led: BTreeSet<_> = led.collect();
        used.led = led.into_iter().collect();
        used.harnesses = harnesses.to_vec();
        used
    }
}

impl LibraryStore<'_> {
    /// Open the state directory, which was created since.
    pub(crate) fn open_state(&mut self) -> Result<()> {
        #[allow(unused_mut)] // Only a test gives it a hook.
        let mut tree = Tree::open(self.state_path)?;
        #[cfg(test)]
        {
            tree.hook = self.state.hook.take();
        }
        self.state = tree;
        Ok(())
    }

    /// Say where the record is, because nobody can bring the files back without it.
    pub(crate) fn in_state<T>(&self, result: Result<T>) -> Result<T> {
        result.map_err(|error| {
            tracing::debug!(%error, "the state of the set cannot be read");
            failure(&format!(
                "the record in {} cannot be read: it is damaged, or another version of Kleya wrote \
                 it. Copies of your settings are in originals/ there, so keep it",
                self.state_path.display()
            ))
        })
    }

    /// Remove copies of a change that ended before its journal was there. They are in the way of
    /// nothing.
    pub(crate) fn tidy(&self, record: Option<&Record>) {
        if let Err(error) = self.disk().clean(record) {
            tracing::warn!(%error, "old copies in the state directory are not removed");
        }
    }

    /// Name the data directories of plugins, which go with the set.
    pub(crate) fn add_data(&self, plan: &mut plan::Plan, old: &Record) -> Result<()> {
        for plugin in self.contents().data()? {
            let path = self.contents().data_path(&plugin);
            let item = path.strip_prefix(self.home_path).unwrap_or(&path);
            let item = item.to_string_lossy();
            plan.items
                .add(old.places().shown(&item, ""), Finding::Remove);
        }
        Ok(())
    }

    /// Add the programs that the installed servers lack, and the credentials of those left out.
    pub(crate) fn add_needs_here(
        &self,
        report: &mut LibraryReport,
        (library, harnesses): (&Library, &[HarnessId]),
        allowed: &Allowed,
        search_path: &str,
    ) {
        self.add_needs(report, library, search_path);
        report.missing_commands =
            commands::missing_here(&report.missing_commands, library, harnesses, allowed);
        let left_out = needed(library, harnesses, |name| !allowed.has(name)).into_iter();
        let variables: BTreeSet<_> = left_out.map(|one| one.variable).collect();
        report.credentials_needed = variables.into_iter().collect();
    }
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent()
        .ok_or_else(|| invalid("the state directory has no parent"))
}

pub(crate) fn text(path: &Path) -> Result<String> {
    let text = path.to_str().filter(|_| path.is_absolute());
    text.map(str::to_owned)
        .ok_or_else(|| invalid("the path of the Library is not UTF-8"))
}

/// Every host of a Space would get the record and the copies of configuration files.
pub(crate) fn refuse_state_in_space(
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
pub(crate) fn chosen(library: &Library, wanted: Option<&[HarnessId]>) -> Result<Vec<HarnessId>> {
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
pub(crate) fn is_for(library: &Library, name: &LibraryServerName, harnesses: &[HarnessId]) -> bool {
    let entry = library.index().servers.get(name);
    let own = entry.and_then(|entry| entry.server.harnesses.as_deref());
    own.unwrap_or_default()
        .iter()
        .any(|harness| harnesses.contains(harness))
}
