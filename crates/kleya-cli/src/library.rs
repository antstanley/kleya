//! `kleya library ...`: a set of skills, MCP servers and plugins for coding harnesses.

mod files;
pub(crate) mod mounts;
mod show;

use crate::{clap_args::LibraryCommand, envelope};
use files::LibraryDir;
use kleya_core::{Error, LibraryName, Result};
use node_core::library::{
    assemble, limits::LIBRARY_MANIFEST_BYTES_MAX, Library, LibraryManifest, LibrarySources, Note,
};
use std::path::PathBuf;

const MANIFEST_FILE: &str = "library.toml";

/// Run a `kleya library` command.
pub fn run(action: &LibraryCommand) -> Result<i32> {
    match action {
        LibraryCommand::Check { library, json } => {
            let (library, notes) = load(library)?;
            let check = show::LibraryCheck::new(&library, notes);
            if *json {
                envelope::print_json_data(&check)?;
            } else {
                show::print(&library, &check)?;
            }
            Ok(0)
        }
    }
}

fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

/// Read, validate and pack the Library that `argument` names. Changes nothing.
pub fn load(argument: &str) -> Result<(Library, Vec<Note>)> {
    let (path, expected) = locate(argument)?;
    // Before anything looks at the path, because a Space whose daemon is gone never answers.
    mounts::refuse_path_into_space(&path)?;
    let dir = LibraryDir::open(&path)?;
    mounts::refuse_mounted_space(dir.path())?;
    let manifest = parse_manifest(&dir.read_file(MANIFEST_FILE, LIBRARY_MANIFEST_BYTES_MAX)?)?;
    if expected.is_some_and(|name| name != manifest.name) {
        return Err(invalid(format!(
            "{MANIFEST_FILE} has the name '{}', which must be '{argument}' like its directory",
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
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let home = home
        .filter(|home| home.is_absolute())
        .ok_or_else(|| invalid("HOME must be set to an absolute path"))?;
    let libraries = home.join(".config/kleya/libraries");
    Ok((libraries.join(name.as_str()), Some(name)))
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
