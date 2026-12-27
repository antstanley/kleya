//! The Library of this Node: skills, plugins and MCP servers for its coding harnesses.
//!
//! [`LibraryStore`] writes into directories and configuration files that belong to the user and to
//! programs that run at the same time. It records each item that it writes in `library.json`,
//! changes nothing that is not in there, and never follows a link below the home directory. The
//! caller holds the lock of the machine settings.

mod change;
mod commands;
mod contents;
mod items;
mod merge;
mod plan;
mod record;
mod tree;

use crate::{invalid, storage::private_dir};
use change::Disk;
use contents::{Contents, Stored};
use items::{Finding, Items};
use kleya_core::Result;
use node_core::{
    library::{
        harness::{config_names, render, NodePaths, Rendered},
        limits::LIBRARY_REPORT_ITEM_BYTES_MAX,
        machine::{managed, moved},
        HarnessId, Library, LibraryOutcome, LibraryReport, LibraryVariable,
    },
    RemoteMachine,
};
use plan::Plan;
use record::Record;
use std::{collections::BTreeSet, path::Path};
use tree::Tree;

const FILE_MODE: u32 = 0o600;
const PROGRAM_MODE: u32 = 0o700;

/// How a change is made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Only say what would change.
    pub dry_run: bool,
    /// Overwrite or remove what somebody has changed since Kleya wrote it.
    pub force: bool,
}

/// The Library of one user on this Node.
pub struct LibraryStore<'a> {
    home_path: &'a Path,
    state_path: &'a Path,
    home: Tree,
    state: Tree,
}

impl<'a> LibraryStore<'a> {
    /// Open the home directory of the development user and the state directory of `kleya-noded`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a directory cannot be opened or the state directory is not private.
    pub fn open(home: &'a Path, state: &'a Path) -> Result<Self> {
        private_dir(state)?;
        Ok(Self {
            home_path: home,
            state_path: state,
            home: Tree::open(home)?,
            state: Tree::open(state)?,
        })
    }

    fn disk(&self) -> Disk<'_> {
        Disk {
            home: &self.home,
            state: &self.state,
            contents: self.contents(),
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
        machine: &RemoteMachine,
        path: &str,
    ) -> Result<LibraryReport> {
        let rendered = render(library, &self.node_paths()?)?;
        self.recover()?;
        let old = self.attached()?;
        let (next, conflicts) = plan::next_record(&self.home, library, &rendered, old.as_ref())?;
        let mut plan = self.compare(old.as_ref(), Some(&next), options.force)?;
        plan.items.extend(conflicts);
        plan.compare_machine(library, &next, machine);
        let is_same = old.as_ref().is_some_and(|old| old.digest == next.digest);
        let outcome = if plan.items.is_refused() {
            LibraryOutcome::Refused
        } else if options.dry_run {
            LibraryOutcome::Planned
        } else if is_same && plan.items.is_empty() {
            LibraryOutcome::Unchanged
        } else {
            LibraryOutcome::Changed
        };
        let mut attached = old.clone();
        if outcome == LibraryOutcome::Changed {
            attached = Some(next.clone());
            let changed = self
                .contents()
                .install(library)
                .and_then(|()| self.disk().change(old.as_ref(), Some(next), plan.seen));
            if let Err(error) = changed {
                self.clean_after_failure(old.as_ref());
                return Err(error);
            }
        }
        let mut report = report(outcome, attached.as_ref(), &plan.items);
        self.add_needs(&mut report, library, path);
        Ok(report)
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
        let outcome = if plan.items.is_refused() {
            LibraryOutcome::Refused
        } else if options.dry_run {
            LibraryOutcome::Planned
        } else {
            LibraryOutcome::Changed
        };
        if outcome != LibraryOutcome::Changed {
            return Ok(report(outcome, Some(&old), &plan.items));
        }
        self.disk().change(Some(&old), None, plan.seen)?;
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

    /// Refuse machine settings that manage a file of the Library or move the directory of one of
    /// its harnesses.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] that names the file or the variable.
    pub fn check_machine(&self, machine: &RemoteMachine) -> Result<()> {
        let disk = self.disk();
        // What a stopped change was going to write counts too.
        let next = disk.journal()?.and_then(|journal| journal.next);
        for record in disk.record()?.iter().chain(&next) {
            // The Node does not know the name that the operator has for it, so no command is named.
            let refused = |what: &str| {
                let name = &record.name;
                Err(invalid(&format!(
                    "{what} the attached Library '{name}'; detach it first"
                )))
            };
            if let Some(file) = managed(record.paths(), machine).first() {
                return refused(&format!("'{file}' has servers of"));
            }
            let harnesses = match self.contents().load(&record.digest)? {
                Stored::Whole(library) => library.index().harnesses.clone(),
                // Nothing says any more which they are.
                Stored::Damaged | Stored::Missing => HarnessId::ALL.to_vec(),
            };
            let first = moved(&harnesses, machine).next();
            if let Some(name) = first {
                return refused(&format!("{name} moves files of"));
            }
        }
        Ok(())
    }

    /// The record, with the names that the configuration files have now.
    fn attached(&self) -> Result<Option<Record>> {
        let mut record = self.disk().record()?;
        if let Some(record) = &mut record {
            plan::follow_names(&self.home, &mut record.configs)?;
        }
        Ok(record)
    }

    /// Compare the items, and the stored contents if both records are for them.
    fn compare(&self, old: Option<&Record>, next: Option<&Record>, force: bool) -> Result<Plan> {
        let mut plan = Plan::new(&self.home, old, next, force)?;
        if let (Some(old), Some(next)) = (old, next) {
            if old.digest == next.digest {
                let finding = match self.contents().load(&old.digest)? {
                    Stored::Whole(_) => Finding::Same,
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
            if let Err(error) = self.contents().clean(old) {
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
        report.credentials_needed = needed_variables(library).into_iter().collect();
    }
}

/// The variables of every credential. No Node has a value for one yet.
fn needed_variables(library: &Library) -> BTreeSet<LibraryVariable> {
    let servers = library.index().servers.iter();
    let credentials = servers.filter_map(|(name, entry)| entry.server.credentials(name).ok());
    credentials
        .flatten()
        .map(|credential| credential.variable)
        .collect()
}

/// Whether the adapters still write what the record says.
fn is_rendered(library: &Library, rendered: &Rendered, record: &Record) -> Result<bool> {
    let files = plan::files(library, rendered)?;
    let mut both = files.iter().zip(&record.files);
    let has_files = files.len() == record.files.len()
        && both.all(|((path, now), (known, file))| path == known && now.is_same(file));
    let has_table = |path: &String, config: &record::ConfigRecord| {
        let mut tables = rendered.tables.iter();
        tables.any(|table| {
            config_names(path) == Some(table.files) && plan::entries(table) == config.entries
        })
    };
    let has_configs = rendered.tables.len() == record.configs.len()
        && record
            .configs
            .iter()
            .all(|(path, config)| has_table(path, config));
    Ok(has_files && has_configs)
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
    }
}

#[cfg(test)]
mod tests;
