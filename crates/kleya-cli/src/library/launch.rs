//! The Library of `kleya launch`: which one it is, and what attaches it if the launch does not.

use super::{invalid, load, nodes, status::LibraryNodeStatus};
use crate::{clap_args::LaunchArgs, node_secrets::commands_for_rest, output};
use kleya_core::{util::shell_word, ParsedConfig, Result};
use kleya_ipc::HostBinding;
use node_core::{
    library::{machine::conflicts_with, Library, LibraryOutcome},
    RemoteMachine,
};
use std::{cell::Cell, sync::Arc};
use tokio_util::sync::CancellationToken;

/// The Library that a launch attaches, as it was when the command began.
pub(crate) struct LaunchLibrary {
    library: Arc<Library>,
    /// How the operator names it.
    argument: String,
    /// The Node that was started and does not have it, and nobody has said so yet.
    awaited_by: Cell<Option<String>>,
}

impl LaunchLibrary {
    /// Read and check the Library of `--library`, or else `default_library`.
    ///
    /// Later changes of its files do not reach the Node.
    pub(crate) fn choose(args: &LaunchArgs, cfg: &ParsedConfig) -> Result<Option<Self>> {
        assert!(args.library.is_none() || !args.no_library);
        let argument = match (&args.library, &cfg.default_library) {
            (Some(argument), _) => argument.clone(),
            (None, Some(name)) if !args.no_library => {
                let file = cfg.file.as_deref();
                let place = file.map(|file| format!(" in {}", file.display()));
                // Before it is read, so that an error about it is no surprise.
                output::hint(format_args!(
                    "using the Library '{name}', which is default_library{}; \
                     --no-library leaves it out",
                    place.unwrap_or_default()
                ));
                name.to_string()
            }
            _ => return Ok(None),
        };
        let (library, _) = load(&argument)?;
        if args.dry_run {
            let name = &library.index().name;
            output::hint(format_args!("the Library '{name}' is valid"));
        }
        Ok(Some(Self {
            library: Arc::new(library),
            argument,
            awaited_by: Cell::new(None),
        }))
    }

    /// Refuse machine settings with which the Node would refuse the Library.
    pub(crate) fn check_machine(&self, machine: &RemoteMachine) -> Result<()> {
        let conflicts = conflicts_with(&self.library, machine)?;
        if conflicts.is_empty() {
            return Ok(());
        }
        Err(invalid(format!(
            "the settings of --machine and the Library '{}' exclude each other: {}. Change one of \
             them, or launch with --no-library",
            self.library.index().name,
            conflicts.join(", ")
        )))
    }

    /// Note that the Node `handle` was started, which does not have the Library yet.
    pub(crate) fn node_started(&self, handle: &str) {
        self.awaited_by.set(Some(handle.to_owned()));
    }

    /// Attach the Library. If that fails, say what does it and the rest of the launch.
    pub(crate) async fn attach(
        &self,
        args: &LaunchArgs,
        cfg: &ParsedConfig,
        (handle, binding): (&str, &HostBinding),
        cancel: &CancellationToken,
    ) -> Result<()> {
        let name = &self.library.index().name;
        output::hint(format_args!("attaching the Library '{name}'"));
        let answer = nodes::attach_at_launch(cfg, binding, &self.library, cancel).await;
        // From now on it is there, or this says what to do.
        self.awaited_by.set(None);
        let error = match answer {
            Ok(report) => {
                let is_refused = report.outcome == LibraryOutcome::Refused;
                LibraryNodeStatus::changed(handle, report).tell_at_launch();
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
        output::hint(format_args!("  {}", self.command(handle)));
        for command in commands_for_rest(args, handle, true) {
            output::hint(format_args!("  {command}"));
        }
        Err(error)
    }

    /// Say what attaches the Library if the launch has ended before it came to that.
    pub(crate) fn say_if_left_out(&self) {
        if let Some(handle) = self.awaited_by.take() {
            output::hint(format_args!(
                "the Node does not have the Library '{}'. Once it is paired and ready, run: {}",
                self.library.index().name,
                self.command(&handle)
            ));
        }
    }

    fn command(&self, handle: &str) -> String {
        let library = shell_word(&self.argument);
        format!(
            "kleya library attach {library} --node {}",
            shell_word(handle)
        )
    }
}
