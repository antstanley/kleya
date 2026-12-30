//! `kleya library run`: start a harness with a Library that only this process has.

mod foreground;
mod given;
mod mixed;
mod program;

use super::{
    here::{beside, refuse_cancelled, Machine},
    invalid, load,
    project::new_id,
    secrets::Secrets,
};
use crate::output;
use given::{Given, Values};
use kleya_core::{Error, ParsedConfig, Result};
use library_store::{Grants, HomeLock, Locking, NeededSecret, PlannedRun, Run, Runs, Surroundings};
use node_core::library::{harness::RenderedRun, Library, LibraryServerName};
use program::Program;
use std::{collections::BTreeSet, sync::Arc};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// What the harness gets, and what the operator should know about it.
struct Ready {
    run: Run,
    rendered: RenderedRun,
    left_out: Vec<NeededSecret>,
}

/// What a run is made of, for the threads that work on files.
struct Wanted {
    machine: Machine,
    library: Arc<Library>,
    others: mixed::Others,
    with_skills: bool,
    /// Servers that `kleya` starts with a secret.
    grants: Option<Grants>,
    /// Servers with a URL, for which the harness has the credentials.
    in_environment: BTreeSet<LibraryServerName>,
}

/// Run `kleya library run`: `command` is the harness with its arguments.
pub(super) async fn start(
    (library, with_skills): (&str, bool),
    command: &[String],
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let Some((name, args)) = command.split_first() else {
        return Err(invalid("name the harness after --"));
    };
    let machine = Machine::new()?;
    let program = Program::find(name, machine.search_path.as_ref())?;
    let (loaded, _) = load(library)?;
    let loaded = Arc::new(loaded);
    tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        checked = program.check() => checked?,
    }
    let secrets = Secrets::open(cfg)?;
    let given = Given::find(&loaded, program.harness, &secrets)?;
    let wanted = Arc::new(Wanted {
        grants: given.grants(&machine)?,
        in_environment: given.in_environment(),
        others: mixed::Others::new(program.harness, args, |name| std::env::var_os(name)),
        library: Arc::clone(&loaded),
        with_skills,
        machine,
    });
    if given.needs_answer() {
        // Nobody is asked about a harness that is refused anyway.
        let wanted = Arc::clone(&wanted);
        beside(move || wanted.check()).await??;
    }
    let values = given.ask((library, name), &secrets, cancel).await?;
    let (work, token) = (Arc::clone(&wanted), cancel.clone());
    let ready = beside(move || work.prepare(&token)).await?;
    let ended = match ready {
        Ok(ready) => {
            given.tell_left_out(&ready.left_out, &secrets);
            given.tell_directories();
            run((&program, args), ready, values, cancel).await
        }
        Err(error) => Err(error),
    };
    clean_up(&wanted.machine);
    ended
}

impl Wanted {
    /// Plan the run. Refuses what the harness could not get as it is.
    fn plan(&self, runs: &Runs<'_>) -> Result<PlannedRun<'_>> {
        let planned = runs.plan(
            &new_id()?,
            &self.library,
            (self.others.harness, self.with_skills),
            self.grants.as_ref(),
            self.in_environment.clone(),
        )?;
        self.others.refuse_mixed(&self.machine, &planned.rendered)?;
        Ok(planned)
    }

    fn runs(&self, around: &Surroundings<'_>) -> Result<Runs<'_>> {
        Runs::open(&self.machine.home, self.machine.sets(), around)
    }

    /// Write nothing, and only see whether the harness can get all this.
    fn check(&self) -> Result<()> {
        self.machine
            .with_surroundings(|around| self.plan(&self.runs(around)?).map(drop))
    }

    /// Write what the harness needs. Nobody waits for the lock of the home directory afterwards.
    fn prepare(&self, cancel: &CancellationToken) -> Result<Ready> {
        let _home = self.machine.lock(cancel)?;
        self.machine.tidy_runs();
        self.machine.with_surroundings(|around| {
            let runs = self.runs(around)?;
            let planned = self.plan(&runs)?;
            refuse_cancelled(cancel)?;
            Ok(Ready {
                run: runs.create(&planned, around.search_path)?,
                left_out: planned.left_out(),
                rendered: planned.rendered,
            })
        })
    }
}

/// Start the harness and wait for its end.
async fn run(
    (program, args): (&Program, &[String]),
    ready: Ready,
    values: Option<Values>,
    cancel: &CancellationToken,
) -> Result<i32> {
    refuse_cancelled(cancel)?;
    for server in &ready.run.missing_commands {
        output::hint(format_args!(
            "the server '{server}' cannot start, because its program is not on this machine"
        ));
    }
    let mut command = Command::new(&program.path);
    command.args(&ready.rendered.args).args(args);
    if let Some((name, value)) = &ready.rendered.variable {
        command.env(name, value);
    }
    if let Some(values) = values {
        values.give_to(&mut command);
    }
    ready.run.share()?;
    foreground::run(command).await
}

/// Remove what this run has written, unless a process still uses it. Then a later command does it.
fn clean_up(machine: &Machine) {
    match HomeLock::attempt(&machine.home) {
        Ok(Locking::Held(_lock)) => machine.tidy_runs(),
        Ok(Locking::Taken | Locking::Unsupported) => {}
        Err(error) => tracing::warn!(%error, "the files for the harness are not removed"),
    }
}
