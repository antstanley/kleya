//! The Library of `kleya launch`: which one it is, and what attaches it if the launch does not.

use super::{
    invalid, load, nodes,
    status::{At, LibraryNodeStatus},
};
use crate::{
    clap_args::{EnrollmentArg, LaunchArgs},
    config_loader::file_to_edit,
    launch_rest::{commands_from, Step},
    output,
};
use kleya_core::{Error, LibraryName, ParsedConfig, Result};
use kleya_ipc::HostBinding;
use node_core::{
    library::{machine::conflicts_with, Library, LibraryOutcome},
    RemoteMachine,
};
use std::{cell::Cell, sync::Arc};
use tokio_util::sync::CancellationToken;

/// The Library that a launch attaches, as it was when the command began.
pub(crate) struct LaunchLibrary {
    name: LibraryName,
    /// `None` if it is the default one and the launch ends before a Node could take it.
    library: Option<Arc<Library>>,
    /// The Node that was started and does not have it, and nobody has said so yet.
    awaited_by: Cell<Option<String>>,
    /// The first step that is not known to be done.
    next: Cell<Step>,
}

/// Whether the launch waits until its Node could take a Library.
fn waits(args: &LaunchArgs) -> bool {
    let by_fingerprint = matches!(args.enrollment, Some(EnrollmentArg::Fingerprint));
    !(args.no_wait_bootstrap || by_fingerprint)
}

impl LaunchLibrary {
    /// Read and check the Library of `--library`, or else `default_library`.
    ///
    /// Later changes of its files do not reach the Node.
    pub(crate) fn choose(args: &LaunchArgs, cfg: &ParsedConfig) -> Result<Option<Self>> {
        assert!(args.library.is_none() || !args.no_library);
        let library = match (&args.library, &cfg.default_library) {
            (Some(argument), _) => load(argument)?.0,
            (None, Some(name)) if !args.no_library => {
                if waits(args) {
                    load_default(name, cfg)?
                } else {
                    // Not read, because a mistake in it must not stop a launch without it.
                    output::hint(format_args!(
                        "this launch does not attach the Library '{name}', which is \
                         default_library{}, because it does not wait for its Node",
                        place(cfg)
                    ));
                    return Ok(Some(Self::new(name.clone(), None)));
                }
            }
            _ => return Ok(None),
        };
        let name = library.index().name.clone();
        if args.dry_run {
            output::hint(format_args!("the Library '{name}' is valid"));
        }
        Ok(Some(Self::new(name, Some(Arc::new(library)))))
    }

    fn new(name: LibraryName, library: Option<Arc<Library>>) -> Self {
        Self {
            name,
            library,
            awaited_by: Cell::new(None),
            next: Cell::new(Step::Space),
        }
    }

    /// Refuse machine settings with which the Node would refuse the Library.
    pub(crate) fn check_machine(&self, machine: &RemoteMachine) -> Result<()> {
        let Some(library) = &self.library else {
            return Ok(());
        };
        let conflicts = conflicts_with(library, machine)?;
        if conflicts.is_empty() {
            return Ok(());
        }
        Err(invalid(format!(
            "the settings of --machine and the Library '{}' exclude each other: {}. Change one of \
             them, or launch with --no-library",
            self.name,
            conflicts.join(", ")
        )))
    }

    /// How the operator names the Library.
    fn argument<'a>(&'a self, args: &'a LaunchArgs) -> &'a str {
        args.library.as_deref().unwrap_or(self.name.as_str())
    }

    /// Note that the Node `handle` was started, which does not have the Library yet.
    pub(crate) fn node_started(&self, handle: &str) {
        self.awaited_by.set(Some(handle.to_owned()));
    }

    /// Note that every step before `next` is done.
    pub(crate) fn reached(&self, next: Step) {
        debug_assert!(next > self.next.get() && next <= Step::Library);
        self.next.set(next);
    }

    /// Attach the Library. If that fails, say what does it and the rest of the launch.
    pub(crate) async fn attach(
        &self,
        args: &LaunchArgs,
        cfg: &ParsedConfig,
        (handle, binding): (&str, &HostBinding),
        cancel: &CancellationToken,
    ) -> Result<()> {
        let name = &self.name;
        let Some(library) = &self.library else {
            return Err(invalid(format!("the Library '{name}' was not read")));
        };
        output::hint(format_args!("attaching the Library '{name}'"));
        let answer = nodes::attach_at_launch(cfg, binding, library, cancel).await;
        // From now on it is there, or this says what to do.
        self.awaited_by.set(None);
        let error = match answer {
            Ok(report) => {
                let is_refused = report.outcome == LibraryOutcome::Refused;
                LibraryNodeStatus::changed(At::Node(handle), report)
                    .tell_at_launch(self.argument(args));
                if !is_refused {
                    return Ok(());
                }
                invalid(format!("the Node refused the Library '{name}'"))
            }
            Err(error) => error,
        };
        output::hint(
            "the Node keeps running, and nothing after this step was done. To go on, run again:",
        );
        name_commands(&commands_from(Step::Library, args, cfg, handle));
        Err(error)
    }

    /// Say what attaches the Library, and does all else that is left, if the launch has ended
    /// before it came to that.
    pub(crate) fn say_if_left_out(&self, args: &LaunchArgs, cfg: &ParsedConfig) {
        if let Some(handle) = self.awaited_by.take() {
            output::hint(format_args!(
                "the Node does not have the Library '{}'. Once it is paired and ready, run:",
                self.name
            ));
            name_commands(&commands_from(self.next.get(), args, cfg, &handle));
        }
    }
}

fn name_commands(commands: &[String]) {
    debug_assert!(!commands.is_empty(), "one of them attaches the Library");
    for command in commands {
        output::hint(format_args!("  {command}"));
    }
}

/// Where `default_library` is, for the end of a phrase.
fn place(cfg: &ParsedConfig) -> String {
    // The setting comes from a file, so this is the one that was read.
    format!(" in {}", file_to_edit(cfg.file.as_deref()).display())
}

/// Read the Library that nobody has named on the command line. Whoever set it may have forgotten
/// it, so that is said before it is read, and once more if it stops the launch.
fn load_default(name: &LibraryName, cfg: &ParsedConfig) -> Result<Library> {
    let place = place(cfg);
    output::hint(format_args!(
        "using the Library '{name}', which is default_library{place}; --no-library leaves it out"
    ));
    let loaded = load(name.as_str()).map(|(library, _)| library);
    loaded.map_err(|error| match error {
        Error::ConfigInvalid { reason } => invalid(format!(
            "nothing was launched, because the Library '{name}' cannot be used: {reason}. Correct \
             it, or change default_library{place}, or launch with --no-library"
        )),
        other => other,
    })
}
