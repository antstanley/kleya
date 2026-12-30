//! Applies a Library to a home directory: skills, plugins and MCP servers for coding harnesses.
//!
//! [`LibraryStore`] writes into directories and configuration files that belong to the user and to
//! programs that run at the same time. It records each item that it writes in `library.json`,
//! changes nothing that is not in there, and never follows a link below the home directory. The
//! caller holds the [`HomeLock`], and keeps everybody else out of the state directory.
//!
//! [`ProjectSet`] is the set of one project of the operator, whose files are kept out of the
//! repository. This crate starts no program: a [`Repository`] says what is tracked.
//!
//! [`Runs`] keeps what one process of a harness gets, until it has ended.
//!
//! [`UserSet`] is the store for the machine of the operator. It also follows the links and
//! variables that the operator allows, and brings configuration files back as they were.

mod attributes;
mod change;
mod commands;
mod contents;
mod home;
mod ignore;
mod items;
mod lock;
mod merge;
mod originals;
mod permissions;
mod places;
mod plan;
mod private_dir;
mod project;
mod projects;
mod record;
mod resolve;
mod run;
mod state;
mod tree;
mod user;

use change::{Disk, LastLook, Told};
use contents::{Contents, Stored};
use home::Home;
use ignore::IgnoreRecord;
use items::{Finding, Items};
use kleya_core::{Blake3Digest, Error, LibraryName, Result};
use node_core::library::{
    harness::{render, NodePaths, Rendered},
    limits::LIBRARY_REPORT_ITEM_BYTES_MAX,
    machine::Managed,
    HarnessId, Library, LibraryOutcome, LibraryReport, LibraryVariable,
};
use originals::Originals;
use plan::Plan;
use record::{Record, Seen};
use std::{collections::BTreeSet, path::Path};
use tree::{Found, Tree};

pub use lock::{HomeLock, Locking};
pub use permissions::{
    allowed_start, permissions_in, AllowedStart, Grants, NeededSecret, Permission, Permissions,
    SET_ID_DIGITS, USER_SET,
};
pub use private_dir::private_dir;
pub use project::{ProjectSet, Repository};
pub use projects::{KnownProject, Projects};
pub use resolve::{Link, Surroundings};
pub use run::{PlannedRun, Run, Runs};
pub use user::{Moved, Request, Used, UserSet};

const FILE_MODE: u32 = 0o600;
const PROGRAM_MODE: u32 = 0o700;

fn failure(msg: &str) -> Error {
    Error::Io(std::io::Error::other(msg))
}

fn invalid(msg: &str) -> Error {
    Error::ConfigInvalid { reason: msg.into() }
}

/// How a change is made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Only say what would change.
    pub dry_run: bool,
    /// Overwrite or remove what somebody has changed since Kleya wrote it.
    pub force: bool,
}

/// The Library of one user on this machine.
pub struct LibraryStore<'a> {
    home_path: &'a Path,
    state_path: &'a Path,
    home: Home,
    state: Tree,
    /// A directory that neither Git nor `jj` looks at, on the way to a new ignore file.
    nursery: Option<Tree>,
}

impl<'a> LibraryStore<'a> {
    /// Open the home directory of the development user and the state directory of the
    /// program that keeps the record.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a directory cannot be opened or the state directory is not private.
    pub fn open(home: &'a Path, state: &'a Path) -> Result<Self> {
        private_dir(state)?;
        Ok(Self {
            home_path: home,
            state_path: state,
            home: Home::new(Tree::open(home)?, false),
            state: Tree::open(state)?,
            nursery: None,
        })
    }

    fn disk(&self) -> Disk<'_> {
        Disk {
            home: &self.home,
            state: &self.state,
            contents: self.contents(),
            nursery: self.nursery.as_ref(),
        }
    }

    fn contents(&self) -> Contents<'_> {
        Contents {
            tree: &self.state,
            state: self.state_path,
        }
    }

    fn node_paths(&self) -> Result<NodePaths> {
        let text = |path: &'a Path| path.to_str().ok_or_else(|| invalid("a path is not UTF-8"));
        NodePaths::new(text(self.home_path)?, text(self.state_path)?)
    }

    /// Whether a change was stopped, or its journal cannot be read.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if nothing can tell.
    pub fn is_interrupted(&self) -> Result<bool> {
        self.disk().has_journal()
    }

    /// Complete or undo a change that was stopped. Does nothing if there is none.
    ///
    /// # Errors
    ///
    /// Returns an error if neither is possible now. The next call tries again.
    pub fn recover(&self) -> Result<()> {
        self.disk().recover()
    }

    /// Install a Library in place of the attached one.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for a Library that this Node cannot have, and
    /// an I/O error if a write failed. The earlier state is back then.
    pub fn attach(
        &self,
        library: &Library,
        options: Options,
        machine: &Managed,
        path: &str,
    ) -> Result<LibraryReport> {
        let rendered = render(library, &self.node_paths()?)?;
        self.recover()?;
        let old = self.attached()?;
        let (next, conflicts) =
            plan::next_record(&self.home, library, &rendered, old.as_ref(), None)?;
        let mut plan = self.compare(old.as_ref(), Some(&next), options.force)?;
        plan.items.extend(conflicts);
        plan.compare_machine(library, &next, machine);
        let outcome = outcome_of(old.as_ref(), &next, &plan, options.dry_run);
        let loose_files = plan::loose_files(&self.home, &next)?;
        let mut attached = old.clone();
        if outcome == LibraryOutcome::Changed {
            let seen = std::mem::take(&mut plan.seen);
            attached = self
                .install(library, old.as_ref(), (next, seen), &|| Ok(()))?
                .0;
        }
        let mut report = report(outcome, attached.as_ref(), &plan.items);
        report.loose_files = loose_files;
        self.add_needs(&mut report, library, path);
        Ok(report)
    }

    /// Carry out what was planned. Returns what is attached then.
    fn install(
        &self,
        library: &Library,
        old: Option<&Record>,
        (mut next, seen): (Record, Seen),
        last_look: LastLook<'_>,
    ) -> Result<(Option<Record>, Told)> {
        let disk = self.disk();
        let change = || {
            self.contents().install(library)?;
            if !next.allowed().permissions.is_empty() {
                self.contents().create_start_directory()?;
            }
            if next.set.is_some() {
                let read = |path: &str| match self.home.read_config(path)? {
                    Found::File { bytes, .. } => Ok(Some(bytes)),
                    _ => Ok(None),
                };
                let originals = Originals(&self.state);
                originals.store(&originals.plan(old, &mut next, read)?)?;
            }
            disk.change(old, Some(next), seen, last_look)
        };
        match change() {
            Ok(told) => Ok((disk.record()?, told)),
            Err(error) => {
                self.clean_after_failure(old);
                Err(error)
            }
        }
    }

    /// Remove the attached Library.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a write failed. The earlier state is back then.
    pub fn detach(&self, options: Options) -> Result<LibraryReport> {
        self.recover()?;
        let Some(old) = self.attached()? else {
            let outcome = if options.dry_run {
                LibraryOutcome::Planned
            } else {
                LibraryOutcome::Unchanged
            };
            return Ok(report(outcome, None, &Items::default()));
        };
        let plan = Plan::new(&self.home, Some(&old), None, options.force)?;
        let outcome = outcome_of_removal(&plan, options.dry_run);
        if outcome != LibraryOutcome::Changed {
            return Ok(report(outcome, Some(&old), &plan.items));
        }
        self.disk()
            .change(Some(&old), None, plan.seen, &|| Ok(()))?;
        Ok(report(outcome, None, &plan.items))
    }

    /// Compare the disk with what Kleya wrote. Changes nothing but a change that was stopped.
    ///
    /// # Errors
    ///
    /// Returns an error if a stopped change cannot be completed or a file cannot be read.
    pub fn status(&self, path: &str) -> Result<LibraryReport> {
        self.recover()?;
        let Some(record) = self.attached()? else {
            return Ok(report(LibraryOutcome::Status, None, &Items::default()));
        };
        let plan = self.compare(Some(&record), Some(&record), false)?;
        let mut report = report(LibraryOutcome::Status, Some(&record), &plan.items);
        report.loose_files = plan::loose_files(&self.home, &record)?;
        if let Stored::Whole(library) = self.contents().load(&record.digest)? {
            // A Library that this version refuses is one that it would write differently.
            report.stale = self
                .node_paths()
                .and_then(|paths| render(&library, &paths))
                .and_then(|rendered| is_rendered(&library, &rendered, &record))
                .map_or(true, |is_rendered| !is_rendered);
            self.add_needs(&mut report, &library, path);
        }
        Ok(report)
    }

    /// The digest of the attached Library. There is none while a stopped change is pending, because
    /// nobody knows then which one it will be.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the record cannot be read.
    pub fn attached_digest(&self) -> Result<Option<Blake3Digest>> {
        if self.is_interrupted()? {
            return Ok(None);
        }
        Ok(self.disk().record()?.map(|record| record.digest))
    }

    /// The attached Library, as it was attached. There is none if a stopped change is pending, or
    /// if its stored contents are gone or damaged.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the record or the contents cannot be read.
    pub fn attached_library(&self) -> Result<Option<Library>> {
        let Some(digest) = self.attached_digest()? else {
            return Ok(None);
        };
        Ok(match self.contents().load(&digest)? {
            Stored::Whole(library) => {
                debug_assert_eq!(*library.digest(), digest);
                Some(*library)
            }
            Stored::Damaged | Stored::Missing => None,
        })
    }

    /// What is attached, and then what a stopped change was going to attach.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the record or the journal cannot be read.
    pub fn attached_or_pending(&self) -> Result<Vec<Attached<'_>>> {
        let disk = self.disk();
        let next = disk.journal()?.and_then(|journal| journal.next);
        let records = disk.record()?.into_iter().chain(next);
        let attached = records.map(|record| Attached {
            contents: self.contents(),
            record,
        });
        Ok(attached.collect())
    }

    /// The record, with the names that the configuration files have now.
    fn attached(&self) -> Result<Option<Record>> {
        let mut record = self.disk().record()?;
        if let Some(record) = &mut record {
            record.follow_names(&self.home)?;
        }
        Ok(record)
    }

    /// Compare the items, and the stored contents if both records are for them.
    fn compare(&self, old: Option<&Record>, next: Option<&Record>, force: bool) -> Result<Plan> {
        let mut plan = Plan::new(&self.home, old, next, force)?;
        if let (Some(old), Some(next)) = (old, next) {
            if old.digest == next.digest {
                let needs_start = !old.allowed().permissions.is_empty();
                let lacks_start = needs_start && !self.contents().has_start_directory()?;
                let finding = match self.contents().load(&old.digest)? {
                    Stored::Whole(_) if !lacks_start => Finding::Same,
                    Stored::Whole(_) if !force => Finding::Missing,
                    Stored::Whole(_) => Finding::Update,
                    Stored::Damaged | Stored::Missing if force => Finding::Update,
                    Stored::Damaged => Finding::Modified,
                    Stored::Missing => Finding::Missing,
                };
                plan.items.add(self.contents_item(old), finding);
            }
        }
        Ok(plan)
    }

    /// The name of the stored contents in a report.
    fn contents_item(&self, record: &Record) -> String {
        let path = self.contents().path(&record.digest);
        let below = path.strip_prefix(self.home_path).ok();
        let shown = below.and_then(Path::to_str).filter(|shown| {
            shown.len() <= LIBRARY_REPORT_ITEM_BYTES_MAX
                && shown.bytes().all(|byte| matches!(byte, b' '..=b'~'))
        });
        shown.map_or_else(|| format!("library/{}", record.digest), str::to_owned)
    }

    /// Remove the contents of a Library that was not attached.
    fn clean_after_failure(&self, old: Option<&Record>) {
        // With a journal, the next request may still need them.
        if matches!(self.disk().journal(), Ok(None)) {
            if let Err(error) = self.disk().clean(old) {
                tracing::warn!(%error, "the contents of a Library are not removed");
            }
        }
    }

    /// Add the programs and credentials that the servers of a Library do not have.
    fn add_needs(&self, report: &mut LibraryReport, library: &Library, path: &str) {
        let contents = self.contents().path(library.digest());
        report.missing_commands = commands::missing(library, &contents, path);
        if matches!(
            report.outcome,
            LibraryOutcome::Planned | LibraryOutcome::Refused
        ) {
            // Its own programs are not on the Node yet.
            report.missing_commands.retain(|name| {
                let entry = &library.index().servers[name];
                let label = entry.plugin.as_ref();
                let file = label.and_then(|label| entry.server.package_file(label));
                let file = file.and_then(|file| library.index().file(&file));
                !file.is_some_and(|file| file.executable)
            });
        }
        let servers = library.index().servers.iter();
        let credentials = servers.filter_map(|(name, entry)| entry.server.credentials(name).ok());
        let variables = credentials.flatten().map(|credential| credential.variable);
        let variables: BTreeSet<LibraryVariable> = variables.collect();
        report.credentials_needed = variables.into_iter().collect();
    }
}

/// What becomes of a request to install a Library, before anything is written.
fn outcome_of(old: Option<&Record>, next: &Record, plan: &Plan, dry_run: bool) -> LibraryOutcome {
    let is_same = old.is_some_and(|old| old.is_same_request(next));
    if plan.items.is_refused() {
        LibraryOutcome::Refused
    } else if dry_run {
        LibraryOutcome::Planned
    } else if is_same && plan.items.is_empty() {
        LibraryOutcome::Unchanged
    } else {
        LibraryOutcome::Changed
    }
}

/// What a request to remove everything does.
fn outcome_of_removal(plan: &Plan, dry_run: bool) -> LibraryOutcome {
    if plan.items.is_refused() {
        LibraryOutcome::Refused
    } else if dry_run {
        LibraryOutcome::Planned
    } else {
        LibraryOutcome::Changed
    }
}

/// A Library in a home directory, as the record of the store describes it.
pub struct Attached<'a> {
    contents: Contents<'a>,
    record: Record,
}

impl Attached<'_> {
    /// Name of the Library.
    #[must_use]
    pub fn name(&self) -> &LibraryName {
        &self.record.name
    }

    /// Every file that it has or shares, below the home directory.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.record.paths()
    }

    /// The harnesses that it serves, or every harness if its stored contents are gone and nothing
    /// says any more which they are.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the stored contents cannot be read.
    pub fn harnesses(&self) -> Result<Vec<HarnessId>> {
        Ok(match self.contents.load(&self.record.digest)? {
            Stored::Whole(library) => library.index().harnesses.clone(),
            Stored::Damaged | Stored::Missing => HarnessId::ALL.to_vec(),
        })
    }
}

/// Whether the adapters still write what the record says.
fn is_rendered(library: &Library, rendered: &Rendered, record: &Record) -> Result<bool> {
    let places = record.places();
    let files = plan::files(library, rendered, &places)?;
    let mut both = files.iter().zip(&record.files);
    let has_files = files.len() == record.files.len()
        && both.all(|((path, now), (known, file))| path == known && now.is_same(file));
    let has_table = |path: &String, config: &record::ConfigRecord| {
        let mut tables = rendered.tables.iter();
        tables.any(|table| {
            places.names(path) == Some(table.files) && plan::entries(table) == config.entries
        })
    };
    let has_configs = rendered.tables.len() == record.configs.len()
        && record
            .configs
            .iter()
            .all(|(path, config)| has_table(path, config));
    let lines = record.ignores().map(|(path, record)| (path, &record.lines));
    Ok(has_files && has_configs && lines.eq(&rendered.ignores))
}

fn report(outcome: LibraryOutcome, attached: Option<&Record>, items: &Items) -> LibraryReport {
    let (items, items_total) = items.list(outcome == LibraryOutcome::Refused);
    LibraryReport {
        name: attached.map(|record| record.name.clone()),
        digest: attached.map(|record| record.digest.clone()),
        outcome,
        stale: false,
        items,
        items_total,
        missing_commands: Vec::new(),
        credentials_needed: Vec::new(),
        credentials_expire: None,
        loose_files: Vec::new(),
    }
}

#[cfg(test)]
mod tests;
