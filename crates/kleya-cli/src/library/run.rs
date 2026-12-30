//! `kleya library run`: start a harness with a Library that only this process has.

mod foreground;
mod mixed;
mod program;

use super::{
    here::{beside, refuse_cancelled, tell_left_out, Machine},
    invalid, load,
    project::new_id,
};
use crate::output;
use kleya_core::{Error, Result};
use library_store::{HomeLock, Locking, Run, Runs};
use node_core::library::{harness::RenderedRun, Library, LibraryServerName};
use program::Program;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// What the harness gets, and what the operator should know about it.
struct Ready {
    run: Run,
    rendered: RenderedRun,
    left_out: Vec<LibraryServerName>,
}

/// Run `kleya library run`: `command` is the harness with its arguments.
pub(super) async fn start(
    library: &str,
    with_skills: bool,
    command: &[String],
    cancel: &CancellationToken,
) -> Result<i32> {
    let Some((name, args)) = command.split_first() else {
        return Err(invalid("name the harness after --"));
    };
    let machine = Machine::new()?;
    let program = Program::find(name, machine.search_path.as_ref())?;
    let (library, _) = load(library)?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        checked = program.check() => checked?,
    }
    let (harness, token) = (program.harness, cancel.clone());
    let others = mixed::Others::new(harness, args, |name| std::env::var_os(name));
    let ready = beside(move || {
        let ready = prepare(&machine, &library, (&others, with_skills), &token);
        (ready, machine)
    });
    let (ready, machine) = ready.await?;
    let ended = match ready {
        Ok(ready) => run(&program, args, ready, cancel).await,
        Err(error) => Err(error),
    };
    clean_up(&machine);
    ended
}

/// Write what the harness needs. Nobody waits for the lock of the home directory afterwards.
fn prepare(
    machine: &Machine,
    library: &Library,
    (others, with_skills): (&mixed::Others, bool),
    cancel: &CancellationToken,
) -> Result<Ready> {
    let _home = machine.lock(cancel)?;
    machine.tidy_runs();
    machine.with_surroundings(|around| {
        let runs = Runs::open(&machine.home, machine.sets(), around)?;
        let planned = runs.plan(&new_id()?, library, others.harness, with_skills)?;
        others.refuse_mixed(machine, &planned.rendered)?;
        refuse_cancelled(cancel)?;
        Ok(Ready {
            run: runs.create(&planned, around.search_path)?,
            left_out: planned.left_out(),
            rendered: planned.rendered,
        })
    })
}

/// Start the harness and wait for its end.
async fn run(
    program: &Program,
    args: &[String],
    ready: Ready,
    cancel: &CancellationToken,
) -> Result<i32> {
    refuse_cancelled(cancel)?;
    tell_left_out(&ready.left_out);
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
