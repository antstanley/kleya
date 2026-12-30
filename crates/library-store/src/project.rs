//! The set of one project: what `kleya library use --project` installs there.
//!
//! Kleya only creates files in a project, never changes one, and keeps each out of the repository.

use crate::{
    failure, is_rendered,
    items::{Finding, Items},
    outcome_of, outcome_of_removal,
    permissions::{Allowed, Grants},
    places::Places,
    plan, private_dir, projects,
    record::{Record, SetRecord},
    report,
    resolve::{path_of, resolve, HomeDirectory},
    tree::{Found, Tree},
    user::{chosen, text, Request, Used},
    Home, IgnoreRecord, LibraryStore, Options, Stored, Surroundings, Told,
};
use kleya_core::Result;
use node_core::library::{
    config::{server_names, Edited},
    harness::{
        other_project_name, project_servers, render_project, rival_files, NodePaths, Receivers,
        Rendered, RivalFile, Scope, IGNORE_FILE,
    },
    limits::{LIBRARY_BUNDLE_BYTES_MAX, LIBRARY_CONFIG_BYTES_MAX},
    HarnessId, Library, LibraryCause, LibraryOutcome, LibraryServerName,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

/// The repository around a project. This crate starts no program, so the caller asks Git and `jj`.
pub trait Repository {
    /// Those of `paths`, below the root of the project, that are tracked now. A directory is if
    /// anything in it is.
    ///
    /// # Errors
    ///
    /// Returns an error if nobody can tell.
    fn tracked(&self, paths: &BTreeSet<String>) -> Result<BTreeSet<String>>;
    /// A directory of the repository that is never part of a commit.
    fn private_directory(&self) -> &Path;
    /// What to do, in the root of the project, so that `paths` are in no commit any more after they
    /// were tracked and are gone again.
    fn way_to_untrack(&self, paths: &str) -> String;
}

/// The set of a project. The caller holds the locks of the home directory and of the project.
pub struct ProjectSet<'a> {
    store: LibraryStore<'a>,
    root: &'a Path,
    all: PathBuf,
    is_present: bool,
    repository: Option<&'a dyn Repository>,
}

impl<'a> ProjectSet<'a> {
    /// Open the set in the directory `state` for the project at `root`, whose path has no links.
    /// Creates nothing.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a directory cannot be opened or the state directory is not private.
    pub fn open(
        home: &'a Path,
        root: &'a Path,
        state: &'a Path,
        repository: Option<&'a dyn Repository>,
    ) -> Result<Self> {
        let all = state.ancestors().nth(2).unwrap_or(state).to_path_buf();
        let is_present = state.try_exists()?;
        let tree = if is_present {
            private_dir(state)?;
            Tree::open(state)?
        } else {
            Tree::absent()
        };
        let nursery = repository.map(|found| Tree::open(found.private_directory()));
        let store = LibraryStore {
            home_path: home,
            state_path: state,
            home: Home::new(Tree::open(root)?, true),
            state: tree,
            nursery: nursery.transpose()?,
        };
        Ok(Self {
            store,
            root,
            all,
            is_present,
            repository,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_hook(&mut self, hook: Option<&crate::tree::Hook>) {
        self.store.home.set_hook(hook, false);
        self.store.state.hook = hook.cloned();
    }

    /// What the files of `library` would be called in a project: the directory of each skill and
    /// plugin, and every other file. The repository must never have had one of them.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for a Library that a project cannot have.
    pub fn paths_of(
        library: &Library,
        harnesses: Option<&[HarnessId]>,
        grants: Option<&Grants>,
    ) -> Result<BTreeSet<String>> {
        // The names do not depend on these.
        let paths = NodePaths::new("/home/user", "/home/user/state")?;
        let harnesses = chosen(library, harnesses)?;
        // A file for servers is only there if a server is in it.
        let allowed = Allowed::new(grants, (library, &harnesses), None, true)?;
        let receivers = allowed.receivers(Path::new("0"));
        Ok(render_project(library, &paths, &harnesses, &receivers)?.project_paths())
    }

    fn tracked(&self, paths: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        match self.repository {
            Some(repository) if !paths.is_empty() => repository.tracked(paths),
            _ => Ok(BTreeSet::new()),
        }
    }

    fn create_state(&mut self) -> Result<()> {
        if !self.is_present {
            projects::Projects::new(self.store.home_path, self.all.clone())
                .state(self.store.state_path)
                .create()?;
            self.store.open_state()?;
            self.is_present = true;
        }
        // Before anything is in the project, so that the set is found if this process ends.
        projects::write_record(&self.store.state, self.root)
    }

    fn remove_state(&self) -> Result<()> {
        if self.is_present && !self.store.is_interrupted()? {
            projects::remove_record(&self.store.state)?;
        }
        projects::Projects::new(self.store.home_path, self.all.clone())
            .state(self.store.state_path)
            .remove()
    }

    /// End a change that was stopped, and read the record. If the project was moved, its new place
    /// is recorded.
    fn settled(&self) -> Result<Option<Record>> {
        if !self.is_present {
            return Ok(None);
        }
        let store = &self.store;
        store.in_state(store.disk().record())?;
        let journal = store.in_state(store.disk().journal())?;
        store.recover()?;
        let record = store.attached()?;
        if journal.is_none() {
            store.tidy(record.as_ref());
        }
        if record.is_some() {
            projects::write_record(&store.state, self.root)?;
        }
        Ok(record)
    }

    /// Give up each file that the repository has now and that is not the one that Kleya wrote.
    /// Returns those, and the others that the repository has.
    fn give_up(&self, record: &mut Record) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
        let paths = record.paths().map(str::to_owned).collect();
        let (mut given_up, mut ours) = (BTreeSet::new(), BTreeSet::new());
        for path in self.tracked(&paths)? {
            let found = self.store.home.read(&path, LIBRARY_BUNDLE_BYTES_MAX)?;
            let is_ours = match (record.files.get(&path), record.ignore(&path), &found) {
                (Some(file), _, found) => file.is_at(found),
                (_, Some(lines), Found::File { bytes, .. }) => lines.is_in(bytes),
                _ => false,
            };
            let list = if is_ours { &mut ours } else { &mut given_up };
            list.insert(path);
        }
        record.files.retain(|path, _| !given_up.contains(path));
        if let Some(set) = &mut record.set {
            set.ignores.retain(|path, _| !given_up.contains(path));
            set.given_up.extend(given_up.iter().cloned());
        }
        debug_assert!(given_up.is_disjoint(&ours));
        Ok((given_up, ours))
    }

    /// The lines for each ignore file, as they fit to what is there now.
    fn ignores(
        &self,
        rendered: &Rendered,
        old: Option<&Record>,
    ) -> Result<BTreeMap<String, IgnoreRecord>> {
        let mut ignores = BTreeMap::new();
        for (path, lines) in &rendered.ignores {
            let known = old.and_then(|old| old.ignore(path));
            let now = match self.store.home.read(path, LIBRARY_CONFIG_BYTES_MAX)? {
                Found::File { bytes, .. } => bytes,
                _ => Vec::new(),
            };
            let new = match known {
                Some(known) if known.lines == *lines => known.clone(),
                Some(known) => IgnoreRecord::new(lines, &known.removed_from(&now)),
                None => IgnoreRecord::new(lines, &now),
            };
            ignores.insert(path.clone(), new);
        }
        Ok(ignores)
    }

    /// Install a Library in place of the one that the project has. `ever_tracked` names those of
    /// [`Self::paths_of`] that the repository has or had. `begin` is called right before the first
    /// write and can still refuse.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for a Library that a project cannot have, the
    /// error of `begin`, and an I/O error if a write failed or another program has begun to track
    /// a file meanwhile. The earlier state is back then.
    pub fn install(
        &mut self,
        request: Request<'_>,
        ever_tracked: &BTreeSet<String>,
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
        let rendered = render_project(library, &paths, &harnesses, &receivers)?;
        let given_up = match &mut old {
            Some(old) => self.give_up(old)?.0,
            None => BTreeSet::new(),
        };
        let set = SetRecord {
            ignores: self.ignores(&rendered, old.as_ref())?,
            ..allowed.set(text(request.source)?, &harnesses, Places::default())
        };
        let store = &self.store;
        let (next, _) =
            plan::next_record(&store.home, library, &rendered, old.as_ref(), Some(set))?;
        let mut plan = store.compare(old.as_ref(), Some(&next), request.options.force)?;
        for path in ever_tracked {
            plan.items
                .add(path.clone(), Finding::Conflict(LibraryCause::Tracked));
        }
        let records = (old.as_ref(), &next);
        self.add_rivals(&mut plan.items, for_library, &receivers, records)?;
        self.add_hidden(&mut plan.items, library, &harnesses, around)?;
        let outcome = outcome_of(old.as_ref(), &next, &plan, request.options.dry_run);
        let (mut attached, mut told) = (old.clone(), Told::default());
        if outcome == LibraryOutcome::Changed {
            begin()?;
            self.create_state()?;
            if !given_up.is_empty() {
                self.store.disk().save(old.as_ref())?;
            }
            let paths = rendered.project_paths();
            let last_look = || self.refuse_tracked(&paths);
            let next = (next, plan.seen);
            let installed = self.store.install(library, old.as_ref(), next, &last_look);
            if installed.is_err() && old.is_none() {
                // Nothing is in it, unless the change has to be completed later.
                let _ = self.remove_state();
            }
            (attached, told) = installed?;
        }
        let mut report = report(outcome, attached.as_ref(), &plan.items);
        self.store
            .add_needs_here(&mut report, for_library, &allowed, around.search_path);
        let mut used = Used::new(report);
        used.harnesses = harnesses;
        used.tell_secrets(library, &allowed);
        self.tell(&mut used, &told, &given_up);
        Ok(used)
    }

    /// Fail if a program has begun to track one of `paths` while Kleya wrote them.
    fn refuse_tracked(&self, paths: &BTreeSet<String>) -> Result<()> {
        let tracked = self.tracked(paths)?;
        let (Some(first), Some(repository)) = (tracked.first(), self.repository) else {
            return Ok(());
        };
        Err(failure(&format!(
            "another program has added {first} to the repository meanwhile. To end that, run {} in \
             the root of the project",
            repository.way_to_untrack(&tracked.iter().cloned().collect::<Vec<_>>().join(" "))
        )))
    }

    fn tell(&self, used: &mut Used, told: &Told, given_up: &BTreeSet<String>) {
        let directories = told.kept_ignores.iter();
        let directories = directories.map(|path| path.trim_end_matches(IGNORE_FILE));
        used.kept_ignores = directories
            .map(|path| self.root.join(path.trim_end_matches('/')))
            .collect();
        used.given_up = given_up.iter().map(|path| self.root.join(path)).collect();
    }

    /// Remove the set. What the repository has now stays.
    ///
    /// # Errors
    ///
    /// Returns the error of `begin`, and an I/O error if a write failed. The earlier state is back
    /// then.
    pub fn remove(&self, options: Options, begin: &dyn Fn() -> Result<()>) -> Result<Used> {
        let Some(mut old) = self.settled()? else {
            if !options.dry_run {
                self.remove_state()?;
            }
            return Ok(Used::nothing_to_remove(options));
        };
        let store = &self.store;
        let (given_up, tracked) = self.give_up(&mut old)?;
        let mut plan = plan::Plan::new(&store.home, Some(&old), None, options.force)?;
        store.add_data(&mut plan, &old)?;
        let outcome = outcome_of_removal(&plan, options.dry_run);
        let (mut attached, mut told) = (Some(&old), Told::default());
        let mut left = BTreeSet::new();
        if outcome == LibraryOutcome::Changed {
            begin()?;
            if !given_up.is_empty() {
                store.disk().save(Some(&old))?;
            }
            told = store
                .disk()
                .change(Some(&old), None, plan.seen, &|| Ok(()))?;
            attached = None;
            left = tracked;
            if let Err(error) = self.remove_state() {
                tracing::warn!(%error, "the state directory of the set is not removed");
            }
        }
        let mut used = Used::new(report(outcome, attached, &plan.items));
        used.harnesses = old.set.map_or_default(|set| set.harnesses);
        self.tell(&mut used, &told, &given_up);
        used.removed_from_commit = left.iter().map(|path| self.root.join(path)).collect();
        Ok(used)
    }

    /// Compare the project with what Kleya wrote and with the repository. Changes nothing but a
    /// change that was stopped.
    ///
    /// # Errors
    ///
    /// Returns an error if a stopped change cannot be completed, a file cannot be read, or nobody
    /// can tell what the repository has.
    pub fn status(&self, around: &Surroundings<'_>) -> Result<Used> {
        let Some(mut record) = self.settled()? else {
            // Left by a first use that was stopped and is undone now.
            self.remove_state()?;
            return Ok(Used::none());
        };
        let Some(set) = record.set.clone() else {
            return Err(failure("the record of the set is damaged"));
        };
        let whole = record.clone();
        // What the repository has is tracked, and not a change of a file of Kleya.
        self.give_up(&mut record)?;
        let store = &self.store;
        let mut plan = store.compare(Some(&record), Some(&record), false)?;
        for path in self.tracked(&paths_in(&whole))? {
            plan.items
                .add(path, Finding::Conflict(LibraryCause::Tracked));
        }
        let allowed = whole.allowed();
        let mut stale = false;
        let stored = store.contents().load(&whole.digest)?;
        if let Stored::Whole(library) = &stored {
            self.add_hidden(&mut plan.items, library, &set.harnesses, around)?;
            let receivers = allowed.receivers(store.state_path);
            // A Library that this version refuses is one that it would write differently.
            stale = store
                .node_paths()
                .and_then(|paths| render_project(library, &paths, &set.harnesses, &receivers))
                .and_then(|rendered| is_rendered(library, &rendered, &whole))
                .map_or(true, |is_rendered| !is_rendered);
        }
        let mut report = report(LibraryOutcome::Status, Some(&whole), &plan.items);
        report.stale = stale;
        report.loose_files = plan::loose_project_files(&store.home, &record)?;
        if let Stored::Whole(library) = &stored {
            let for_library = (&**library, set.harnesses.as_slice());
            store.add_needs_here(&mut report, for_library, &allowed, around.search_path);
        }
        let mut used = Used::new(report);
        used.source = Some(PathBuf::from(set.source));
        used.harnesses = set.harnesses;
        if let Stored::Whole(library) = &stored {
            used.tell_secrets(library, &allowed);
        }
        Ok(used)
    }

    /// Refuse a new file if the harness would find a server in it and one of the same name in
    /// another file of the project.
    fn add_rivals(
        &self,
        items: &mut Items,
        (library, harnesses): (&Library, &[HarnessId]),
        receivers: &Receivers,
        (old, next): (Option<&Record>, &Record),
    ) -> Result<()> {
        let home = &self.store.home;
        let is_ours = |path: &str| old.is_some_and(|old| old.files.contains_key(path));
        for path in next.files.keys().filter(|path| !is_ours(path)) {
            let other = other_project_name(path);
            if other.is_some_and(|other| home.read(other, 0).is_ok_and(|now| now != Found::Absent))
            {
                let other = other.unwrap_or_default().to_owned();
                items.add(other, Finding::Conflict(LibraryCause::Exists));
            }
        }
        for harness in harnesses {
            let path = harness.servers_file(Scope::Project);
            let Some(file) = next.files.get(path) else {
                continue;
            };
            let known = old.and_then(|old| old.files.get(path));
            if known.is_some_and(|known| known.is_same(file)) {
                continue;
            }
            for rival in rival_files(*harness) {
                if is_ours(rival.path) || next.files.contains_key(rival.path) {
                    continue;
                }
                let names = project_servers(library, *harness, receivers);
                match find_servers(home, rival, &names)? {
                    Ok(found) => {
                        for key in found {
                            let item = format!("{}#{key}", rival.path);
                            items.add(item, Finding::Conflict(LibraryCause::Exists));
                        }
                    }
                    Err(cause) => items.add(rival.path.to_owned(), Finding::Conflict(cause)),
                }
            }
        }
        Ok(())
    }

    /// Refuse a skill in whose place Claude Code would use that of the user.
    fn add_hidden(
        &self,
        items: &mut Items,
        library: &Library,
        harnesses: &[HarnessId],
        around: &Surroundings<'_>,
    ) -> Result<()> {
        let claude = HarnessId::ClaudeCode;
        if !harnesses.contains(&claude) {
            return Ok(());
        }
        let real_home = self.store.home_path.canonicalize()?;
        let home = HomeDirectory {
            given: self.store.home_path,
            real: &real_home,
        };
        // What leads into a Space is not looked at, because that could wait for ever.
        let resolved = resolve(&home, &[claude], around)?;
        let place = claude.skills_directory(Scope::User);
        let Some(found) = resolved.places.get(place) else {
            return Ok(());
        };
        let skills = path_of(&real_home, &found.real);
        for (name, source) in &library.index().skills {
            let own = skills.join(name.as_str());
            let is_reachable =
                crate::resolve::is_reachable(&home, &own.join("SKILL.md"), around.is_in_space);
            if is_reachable && own.join("SKILL.md").is_file() && !is_same(library, source, &own) {
                let item = format!("{}/{name}", claude.skills_directory(Scope::Project));
                items.add(item, Finding::Conflict(LibraryCause::Hidden));
            }
        }
        Ok(())
    }
}

/// What a set has in its project, as [`ProjectSet::paths_of`] names it.
fn paths_in(record: &Record) -> BTreeSet<String> {
    let places = record.places();
    let files = record.files.keys().map(|path| places.directory_of(path));
    let ignores = record.ignores().map(|(path, _)| path.as_str());
    files.chain(ignores).map(str::to_owned).collect()
}

/// Whether the directory `own` of the user has every file of the skill at `source` as it is there.
fn is_same(library: &Library, source: &str, own: &Path) -> bool {
    let prefix = format!("{source}/");
    let mut files = library.files().filter_map(|(path, bytes)| {
        let below = path.strip_prefix(&prefix)?;
        Some((below, bytes))
    });
    files.all(|(path, bytes)| {
        let path = own.join(path);
        let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let is_file = fs::metadata(&path).is_ok_and(|now| now.is_file() && now.len() == length);
        is_file && fs::read(&path).is_ok_and(|now| now == bytes)
    })
}

/// The servers with one of `names` in another file of the project, by the key that leads to each.
fn find_servers(
    home: &Home,
    rival: &RivalFile,
    names: &BTreeSet<LibraryServerName>,
) -> Result<Edited<Vec<String>>> {
    let bytes = match plan::read_config(home, rival.path)? {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(Ok(Vec::new())),
        Err(cause) => return Ok(Err(cause)),
    };
    let mut found = Vec::new();
    for keys in rival.tables {
        let there = match server_names(&bytes, rival.format, keys) {
            Ok(there) => there,
            Err(cause) => return Ok(Err(cause)),
        };
        let same = names.iter().filter(|name| there.contains(name.as_str()));
        found.extend(same.map(|name| format!("{}.{name}", keys.join("."))));
    }
    Ok(Ok(found))
}
