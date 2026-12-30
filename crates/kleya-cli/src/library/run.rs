//! `kleya library run`: start a harness with a Library that only this process has.

mod foreground;
mod program;

use super::{
    here::{beside, refuse_cancelled, tell_left_out, Machine},
    invalid, load,
    project::new_id,
};
use crate::output;
use kleya_core::{Error, Result};
use library_store::{HomeLock, Locking, Run, Runs};
use node_core::library::{
    config::mixed_server,
    harness::{merged_files, moving_variable, RenderedRun, RivalFile},
    limits::LIBRARY_CONFIG_BYTES_MAX,
    HarnessId, Library, LibraryServerName,
};
use program::Program;
use std::{
    fs::File,
    io::{ErrorKind, Read as _},
    path::{Path, PathBuf},
};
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
    let ready = beside(move || {
        let ready = prepare(&machine, &library, (harness, with_skills), &token);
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
    (harness, with_skills): (HarnessId, bool),
    cancel: &CancellationToken,
) -> Result<Ready> {
    let _home = machine.lock(cancel)?;
    machine.tidy_runs();
    machine.with_surroundings(|around| {
        let runs = Runs::open(&machine.home, machine.sets(), around)?;
        let planned = runs.plan(&new_id()?, library, harness, with_skills)?;
        refuse_mixed(machine, harness, &planned.rendered)?;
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

/// Refuse a server that the harness would mix with another one of the same name, because it merges
/// its settings field by field.
fn refuse_mixed(machine: &Machine, harness: HarnessId, rendered: &RenderedRun) -> Result<()> {
    if rendered.merged.is_empty() {
        return Ok(());
    }
    let files = merged_files(harness);
    let user = files.user.iter();
    let user = user.map(|file| (place_of(machine, file.path), file));
    let here = std::env::current_dir()?;
    let project = here.ancestors().flat_map(|directory| {
        let files = files.project.iter();
        files.map(|file| (directory.join(file.path), file))
    });
    for (path, file) in user.chain(project) {
        if let Some(server) = mixed_in(&path, file, rendered)? {
            return Err(invalid(format!(
                "{harness} has a server '{server}' in {}, with settings that the one of the \
                 Library lacks, and would mix the two. Rename one of them",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Where a file of the user is, whose directory a variable can move.
fn place_of(machine: &Machine, path: &str) -> PathBuf {
    let moved = moving_variable(path).and_then(|(name, directory)| {
        let to = machine.directory_in(name)?;
        let below = path.strip_prefix(directory)?.trim_start_matches('/');
        Some(to.join(below))
    });
    moved.unwrap_or_else(|| machine.home.join(path))
}

fn mixed_in(
    path: &Path,
    file: &RivalFile,
    rendered: &RenderedRun,
) -> Result<Option<LibraryServerName>> {
    let unreadable = |why: &str| {
        invalid(format!(
            "{} {why}, so nobody can tell whether it has a server of the same name",
            path.display()
        ))
    };
    let bytes = match read(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error) => return Err(unreadable(&format!("cannot be read ({error})"))),
    };
    if bytes.len() > LIBRARY_CONFIG_BYTES_MAX {
        return Err(unreadable("is larger than 1 MiB"));
    }
    for keys in file.tables {
        let mixed = mixed_server(&bytes, (file.format, keys), &rendered.merged);
        if let Some(server) = mixed.map_err(|_| unreadable("cannot be parsed"))? {
            return Ok(Some(server));
        }
    }
    Ok(None)
}

/// The start of a file, up to one byte above the limit, or none if there is no file.
fn read(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match path.metadata() {
        Ok(found) if found.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    }
    let limit = u64::try_from(LIBRARY_CONFIG_BYTES_MAX).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const USER: &str = "[mcp_servers.a]\nurl = \"x\"\n";

    fn look(path: &Path) -> Result<Option<LibraryServerName>> {
        let name = LibraryServerName::new("a").unwrap();
        let rendered = RenderedRun {
            merged: [(name, json!({"command": "y"}))].into(),
            ..RenderedRun::default()
        };
        mixed_in(path, &merged_files(HarnessId::Codex).user[0], &rendered)
    }

    #[test]
    fn a_file_up_to_the_limit_is_looked_at_and_a_larger_one_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        for (more, is_read) in [(-1, true), (0, true), (1, false)] {
            let size = LIBRARY_CONFIG_BYTES_MAX.checked_add_signed(more).unwrap();
            let comment = "#".repeat(size - USER.len());
            std::fs::write(&path, format!("{USER}{comment}")).unwrap();
            let found = look(&path);
            assert_eq!(found.is_ok(), is_read, "{more}");
            if let Ok(found) = found {
                assert_eq!(found.unwrap().as_str(), "a");
            }
        }
    }

    #[test]
    fn only_what_is_not_there_has_no_server() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, "").unwrap();
        // A harness reads no directory either.
        for path in [
            root.path(),
            &root.path().join("absent"),
            &file.join("below"),
        ] {
            assert_eq!(look(path).unwrap(), None, "{path:?}");
        }
        let circle = root.path().join("circle");
        std::os::unix::fs::symlink(&circle, &circle).unwrap();
        let error = look(&circle).unwrap_err().to_string();
        assert!(error.contains("cannot be read"), "{error}");
    }
}
