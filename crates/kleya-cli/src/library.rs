//! `kleya library ...`: a set of skills, MCP servers and plugins for coding harnesses.

mod advice;
mod creds;
mod files;
mod here;
mod launch;
pub(crate) mod mounts;
mod nodes;
mod project;
mod repository;
mod run;
mod secrets;
mod show;
mod start;
mod status;

use crate::{
    clap_args::{Cli, LibraryCommand},
    envelope,
};
use files::LibraryDir;
use kleya_core::{Error, LibraryName, ParsedConfig, Result};
pub(crate) use launch::LaunchLibrary;
use node_core::library::{
    assemble, limits::LIBRARY_MANIFEST_BYTES_MAX, Library, LibraryManifest, LibrarySources, Note,
};
pub(crate) use nodes::Nodes;
pub(crate) use start::start_server;
use status::{combined, LibraryNodeStatus, REFUSED};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

const MANIFEST_FILE: &str = "library.toml";

/// Run a `kleya library` command.
pub async fn run(
    action: &LibraryCommand,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match execute(action, cli, cfg, cancel).await {
        // An interrupted question is one that was declined. No other command here asks one.
        Err(Error::UserAborted) if matches!(action, LibraryCommand::Creds(_)) => {
            Err(Error::UserAborted)
        }
        Err(Error::UserAborted) if cancel.is_cancelled() => Ok(nodes::INTERRUPTED),
        done => done,
    }
}

async fn execute(
    action: &LibraryCommand,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        LibraryCommand::Check { library, json } => {
            let (library, notes) = load(library)?;
            let check = show::LibraryCheck::new(&library, notes)?;
            if *json {
                envelope::print_json_data(&check)?;
            } else {
                show::print(&library, &check)?;
            }
            Ok(0)
        }
        LibraryCommand::Attach {
            library: argument,
            change,
        } => {
            let (library, _) = load(argument)?;
            let nodes = nodes::Nodes::named(&change.nodes, cli, cfg, cancel).await?;
            nodes::attach(cfg, &nodes, (library, argument), change, cancel).await
        }
        LibraryCommand::Detach { change } => {
            let nodes = nodes::Nodes::named(&change.nodes, cli, cfg, cancel).await?;
            nodes::detach(cfg, &nodes, change, cancel).await
        }
        LibraryCommand::Creds(command) => Box::pin(creds::run(command, cli, cfg, cancel)).await,
        LibraryCommand::Use(args) => here::change(args, cfg, cancel).await,
        LibraryCommand::Run {
            library,
            without_skills,
            command,
        } => run::start((library, !without_skills), command, cfg, cancel).await,
        LibraryCommand::StartServer { set, server } => Err(start_server(set, server)),
        LibraryCommand::Status {
            library,
            here,
            nodes,
            json,
        } => {
            let library = library.as_deref().map(load).transpose()?;
            let library = library.map(|(library, _)| library);
            let asked = if *here {
                None
            } else if nodes.is_empty() {
                Some(nodes::Nodes::paired()?)
            } else {
                Some(nodes::Nodes::named(nodes, cli, cfg, cancel).await?)
            };
            let mut results = Vec::new();
            if nodes.is_empty() {
                let places = here::status(library.as_ref(), *here, cfg, cancel).await?;
                results.extend(places.into_iter().map(|place| {
                    let code = place.code_of_status(*here);
                    (place, code)
                }));
            }
            if let Some(asked) = &asked {
                let Some(answers) = nodes::status(cfg, asked, library, cancel).await? else {
                    return Ok(nodes::INTERRUPTED);
                };
                results.extend(answers);
            }
            show_status(results, *json)
        }
    }
}

/// Print every place, and return the exit code for all of them.
fn show_status(results: Vec<(LibraryNodeStatus, i32)>, json: bool) -> Result<i32> {
    let (results, codes): (Vec<_>, Vec<_>) = results.into_iter().unzip();
    if json {
        envelope::print_json_list(&results)?;
    } else {
        results
            .iter()
            .try_for_each(LibraryNodeStatus::print_status)?;
    }
    results
        .iter()
        .for_each(LibraryNodeStatus::warn_of_loose_files);
    let code = combined(&codes);
    debug_assert_ne!(code, REFUSED);
    Ok(code)
}

fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

/// Read, validate and pack the Library that `argument` names. Changes nothing.
pub fn load(argument: &str) -> Result<(Library, Vec<Note>)> {
    let (path, expected) = locate(argument)?;
    load_from(&path, expected.as_ref())
}

/// Read, validate and pack the Library in the directory `path`, which must have the name
/// `expected` if there is one.
fn load_from(path: &Path, expected: Option<&LibraryName>) -> Result<(Library, Vec<Note>)> {
    // Before anything looks at the path, because a Space whose daemon is gone never answers.
    mounts::refuse_path_into_space(path)?;
    let dir = LibraryDir::open(path)?;
    mounts::refuse_mounted_space(dir.path())?;
    let manifest = parse_manifest(&dir.read_file(MANIFEST_FILE, LIBRARY_MANIFEST_BYTES_MAX)?)?;
    if let Some(name) = expected.filter(|name| **name != manifest.name) {
        return Err(invalid(format!(
            "{MANIFEST_FILE} has the name '{}', which must be '{name}' like its directory",
            manifest.name
        )));
    }
    manifest.validate()?;
    let mut reader = dir.reader();
    let mut sources = LibrarySources::default();
    for (label, entry) in &manifest.skills {
        sources
            .skills
            .insert(label.clone(), reader.read_tree(&entry.path)?);
    }
    for (label, entry) in &manifest.plugins {
        sources
            .plugins
            .insert(label.clone(), reader.read_tree(&entry.path)?);
    }
    assemble(&manifest, sources)
}

/// The directory of a Library, and its name if the argument is one.
fn locate(argument: &str) -> Result<(PathBuf, Option<LibraryName>)> {
    if argument.contains('/') {
        return Ok((PathBuf::from(argument), None));
    }
    let name = LibraryName::new(argument).map_err(|error| {
        invalid(format!(
            "{error}. Write ./{argument} for a directory that is here"
        ))
    })?;
    let libraries = home()?.join(".config/kleya/libraries");
    Ok((libraries.join(name.as_str()), Some(name)))
}

/// The home directory of the operator, as the environment has it.
fn home() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    home.filter(|home| home.is_absolute())
        .ok_or_else(|| invalid("HOME must be set to an absolute path"))
}

/// Parse `library.toml`. An error never quotes a value that could be a secret.
fn parse_manifest(bytes: &[u8]) -> Result<LibraryManifest> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| invalid(format!("{MANIFEST_FILE} is not UTF-8")))?;
    toml::from_str(text).map_err(|error| {
        let start = error.span().map_or(0, |span| span.start);
        let before = text.get(..start).unwrap_or_default();
        let line = before.matches('\n').count() + 1;
        let message = error.message();
        let quotes = ["invalid type", "invalid value", "invalid length"];
        // It quotes the value before the names that are known.
        let variant = message.strip_prefix("unknown variant ");
        let why = if let Some((_, known)) = variant.and_then(|v| v.rsplit_once(", expected ")) {
            format!("a value is not known, expected {known}")
        } else if variant.is_some() || quotes.iter().any(|quote| message.contains(quote)) {
            "a value has the wrong type".to_owned()
        } else {
            message.to_owned()
        };
        invalid(format!("{MANIFEST_FILE}, line {line}: {why}"))
    })
}

#[cfg(test)]
mod tests;
