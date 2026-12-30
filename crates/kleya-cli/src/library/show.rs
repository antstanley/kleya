//! What `kleya library check` prints.

use crate::output;
use kleya_core::{Blake3Digest, LibraryName, Result};
use node_core::library::{
    harness::{self, Scope, SHARED_SKILLS},
    HarnessId, IndexedServer, Library, LibraryServer, LibraryServerName, Note, Setting, SkillName,
    Transport,
};
use serde::Serialize;
use std::collections::BTreeMap;

/// `data` of `kleya library check --json`.
#[derive(Debug, Serialize)]
pub(super) struct LibraryCheck {
    pub name: LibraryName,
    pub digest: Blake3Digest,
    pub size: usize,
    pub harnesses: Vec<HarnessId>,
    pub skills: Vec<SkillName>,
    pub servers: BTreeMap<LibraryServerName, LibraryServer>,
    /// What is accepted but deserves a look.
    pub notes: Vec<Note>,
}

impl LibraryCheck {
    pub fn new(library: &Library, mut notes: Vec<Note>) -> Result<Self> {
        let index = library.index();
        notes.extend(harness::notes(library)?);
        if !index.skills.is_empty() {
            notes.push(Note {
                item: format!("~/{SHARED_SKILLS}"),
                note: "every other harness that reads this directory gets the skills too, but no \
                       MCP servers"
                    .into(),
            });
        }
        let servers = index.servers.iter();
        Ok(Self {
            name: index.name.clone(),
            digest: library.digest().clone(),
            size: library.bundle().len(),
            harnesses: index.harnesses.clone(),
            skills: index.skills.keys().cloned().collect(),
            servers: servers
                .map(|(name, entry)| (name.clone(), entry.server.clone()))
                .collect(),
            notes,
        })
    }
}

/// Print a valid Library for people. A field that comes from its files never breaks a line.
pub(super) fn print(library: &Library, check: &LibraryCheck) -> Result<()> {
    output::line(format_args!("library '{}' is valid", check.name))?;
    output::row(&[&"digest", &check.digest])?;
    output::row(&[&"size", &format_args!("{} bytes", check.size)])?;
    for (name, directory) in &library.index().skills {
        output::row(&[&"skill", name, &format_args!("from {directory}")])?;
    }
    for (name, entry) in &library.index().servers {
        print_server(name, entry)?;
    }
    for harness in &check.harnesses {
        let skills = format!("skills in ~/{}", harness.skills_directory(Scope::User));
        let servers = format!("servers in ~/{}", harness.servers_file(Scope::User));
        output::row(&[&"harness", harness, &skills, &servers])?;
    }
    for note in &check.notes {
        output::row(&[&"note", &note.item, &note.note])?;
    }
    Ok(())
}

fn print_server(name: &LibraryServerName, entry: &IndexedServer) -> Result<()> {
    let row = |what: &str, value: &str| output::row(&[&"server", name, &what, &value]);
    match &entry.server.transport {
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
            ..
        } => {
            // As JSON, so that the ends of the arguments show.
            let line: Vec<_> = std::iter::once(command).chain(args).collect();
            row("command", &serde_json::json!(line).to_string())?;
            for (variable, value) in env {
                match value {
                    Setting::Literal(text) => row("env", &format!("{variable}={text}"))?,
                    Setting::Credential(_) => {}
                }
            }
            if let Some(cwd) = cwd {
                row("cwd", cwd)?;
            }
        }
        Transport::Http { url, headers, .. } => {
            row("url", url)?;
            for (header, value) in headers {
                if value.credential().is_none() {
                    row("header", header.as_str())?;
                }
            }
        }
    }
    for credential in entry.server.credentials(name)? {
        let source = credential.source;
        let mut text = format!("{} from {}", credential.name, source.credential);
        if let Some(variable) = &source.variable {
            text = format!(
                "{} from {variable} of {}",
                credential.name, source.credential
            );
        }
        row("credential", &text)?;
    }
    if let Some(plugin) = &entry.plugin {
        row("plugin", plugin.as_str())?;
    }
    let harnesses = entry.server.harnesses.iter().flatten();
    let harnesses: Vec<_> = harnesses.map(|harness| harness.as_str()).collect();
    row("harnesses", &harnesses.join(", "))
}
