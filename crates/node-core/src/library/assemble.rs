//! From a manifest and the files that it names to a [`Library`].

use super::{
    bundle::{is_skill_file, Library},
    index::{IndexedFile, IndexedServer, LibraryIndex},
    manifest::LibraryManifest,
    names::{LibraryLabel, LibraryServerName, SkillName},
    plugin,
    server::{LibraryServer, Transport},
    skill::{self, in_file, SKILL_FILE},
};
use crate::config_invalid;
use kleya_core::Result;
use serde::Serialize;
use std::collections::BTreeMap;

/// One file that was read from the operator's machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryFile {
    /// Its bytes.
    pub contents: Vec<u8>,
    /// Whether its owner can execute it.
    pub executable: bool,
}

/// Files of one directory by their path below it. Ignored names are already left out.
pub type LibraryTree = BTreeMap<String, LibraryFile>;

/// The directories that a manifest names.
#[derive(Debug, Clone, Default)]
pub struct LibrarySources {
    /// Files of each `[skills.<label>]`.
    pub skills: BTreeMap<LibraryLabel, LibraryTree>,
    /// Files of each `[plugins.<label>]`.
    pub plugins: BTreeMap<LibraryLabel, LibraryTree>,
}

/// Something that is accepted but deserves a look.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Note {
    /// What the note is about.
    pub item: String,
    /// The note.
    pub note: String,
}

impl Note {
    pub(super) fn new(item: &str, note: impl Into<String>) -> Self {
        Self {
            item: item.to_owned(),
            note: note.into(),
        }
    }
}

/// Collects the parts of a Library, none of which can replace another.
#[derive(Default)]
struct Parts {
    skills: BTreeMap<SkillName, String>,
    servers: BTreeMap<LibraryServerName, IndexedServer>,
    files: LibraryTree,
    notes: Vec<Note>,
}

/// Validate a manifest and its files, and pack them.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] for the first rule that is broken.
pub fn assemble(
    manifest: &LibraryManifest,
    mut sources: LibrarySources,
) -> Result<(Library, Vec<Note>)> {
    manifest.validate()?;
    let mut parts = Parts::default();
    for label in manifest.skills.keys() {
        let item = format!("skills.{label}");
        let files = sources.skills.remove(label).unwrap_or_default();
        parts
            .add_skills(&item, files)
            .map_err(|error| in_file(&item, &error))?;
    }
    for (label, entry) in &manifest.plugins {
        let item = format!("plugins.{label}");
        let files = sources.plugins.remove(label).unwrap_or_default();
        let read = plugin::read(label, entry, files, &mut parts.notes);
        read.and_then(|plugin| parts.add_plugin(label, plugin))
            .map_err(|error| in_file(&item, &error))?;
    }
    for (name, server) in &manifest.mcp {
        parts.add_server(name, server.clone(), None)?;
    }
    parts.finish(manifest)
}

/// Whether Codex could read settings of a skill from the file: beside a `SKILL.md` at any depth, and
/// also where case does not matter.
fn is_codex_file(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path == "agents/openai.yaml" || path.ends_with("/agents/openai.yaml")
}

impl Parts {
    /// Add a skill, or each skill of a directory.
    fn add_skills(&mut self, item: &str, files: LibraryTree) -> Result<()> {
        if files.contains_key(SKILL_FILE) {
            return self.add_skill(files);
        }
        let mut skills: BTreeMap<String, LibraryTree> = BTreeMap::new();
        for (path, file) in files {
            match path.split_once('/') {
                Some((directory, below)) => {
                    let skill = skills.entry(directory.to_owned()).or_default();
                    skill.insert(below.to_owned(), file);
                }
                None => self.notes.push(Note::new(
                    item,
                    format!("'{path}' is in no skill and is not sent"),
                )),
            }
        }
        if skills.is_empty() {
            return Err(config_invalid(format!(
                "neither it nor a directory in it has a {SKILL_FILE}"
            )));
        }
        for (directory, files) in skills {
            if directory.starts_with('.') || !files.contains_key(SKILL_FILE) {
                return Err(config_invalid(format!(
                    "the directory '{directory}' is not a skill, because it has no {SKILL_FILE} \
                     or its name begins with '.'"
                )));
            }
            self.add_skill(files)
                .map_err(|error| in_file(&directory, &error))?;
        }
        Ok(())
    }

    fn add_skill(&mut self, files: LibraryTree) -> Result<()> {
        let name = files
            .get(SKILL_FILE)
            .ok_or_else(|| config_invalid(format!("it has no {SKILL_FILE}")))
            .and_then(|file| skill::parse(&file.contents))
            .map_err(|error| in_file(SKILL_FILE, &error))?
            .name;
        let directory = format!("skills/{name}");
        self.register_skill(&name, &directory, &files)?;
        for (path, file) in files {
            self.files.insert(format!("{directory}/{path}"), file);
        }
        Ok(())
    }

    /// Record a skill at `directory` and note what deserves a look in it.
    fn register_skill(
        &mut self,
        name: &SkillName,
        directory: &str,
        files: &LibraryTree,
    ) -> Result<()> {
        if self
            .skills
            .insert(name.clone(), directory.to_owned())
            .is_some()
        {
            return Err(config_invalid(format!("two skills have the name '{name}'")));
        }
        let item = format!("skill {name}");
        for (path, file) in files.iter().filter(|(path, _)| is_skill_file(path)) {
            let nested = path != SKILL_FILE;
            let found = skill::parse(&file.contents).map_err(|error| in_file(path, &error))?;
            if nested {
                let note = format!(
                    "'{path}' is a further skill '{}' for harnesses that look at every depth",
                    found.name
                );
                self.notes.push(Note::new(&item, note));
            }
            for note in found.notes {
                let at = if nested {
                    format!("{path}: {note}")
                } else {
                    note
                };
                self.notes.push(Note::new(&item, at));
            }
        }
        for path in files.keys().filter(|path| is_codex_file(path)) {
            let note = format!("{path} can declare MCP servers and settings to Codex");
            self.notes.push(Note::new(&item, note));
        }
        Ok(())
    }

    fn add_plugin(&mut self, label: &LibraryLabel, plugin: plugin::Plugin) -> Result<()> {
        let mut skills: BTreeMap<String, LibraryTree> = BTreeMap::new();
        for (path, file) in &plugin.files {
            let Some(below) = path.strip_prefix("skills/") else {
                continue;
            };
            let (name, below) = below
                .split_once('/')
                .ok_or_else(|| config_invalid(format!("'{path}' is in no directory of a skill")))?;
            let skill = skills.entry(name.to_owned()).or_default();
            skill.insert(below.to_owned(), file.clone());
        }
        for (directory, files) in skills {
            let name = SkillName::new(directory)?;
            let found = files
                .get(SKILL_FILE)
                .ok_or_else(|| config_invalid(format!("the skill '{name}' has no {SKILL_FILE}")))?;
            let path = format!("skills/{name}");
            let found = skill::parse(&found.contents).map_err(|error| in_file(&path, &error))?;
            if found.name != name {
                return Err(config_invalid(format!(
                    "{path} has the name '{}', which must be that of its directory",
                    found.name
                )));
            }
            self.register_skill(&name, &format!("plugins/{label}/{path}"), &files)?;
        }
        for (name, server) in plugin.servers {
            let prefix = format!("plugins/{label}/");
            let file = server.package_file(label);
            let file = file.as_deref().and_then(|path| path.strip_prefix(&prefix));
            let program = file.and_then(|file| plugin.files.get(file));
            if program.is_some_and(|file| !file.executable) {
                let note = "the file that it starts is not executable";
                self.notes.push(Note::new(&format!("server {name}"), note));
            }
            self.add_server(&name, server, Some(label.clone()))?;
        }
        for (path, file) in plugin.files {
            self.files.insert(format!("plugins/{label}/{path}"), file);
        }
        Ok(())
    }

    fn add_server(
        &mut self,
        name: &LibraryServerName,
        server: LibraryServer,
        plugin: Option<LibraryLabel>,
    ) -> Result<()> {
        if matches!(server.transport, Transport::Stdio { floating: true, .. }) {
            let note = "floating: two Nodes can run different versions of its program";
            self.notes.push(Note::new(&format!("server {name}"), note));
        }
        let server = IndexedServer { server, plugin };
        if self.servers.insert(name.clone(), server).is_some() {
            return Err(config_invalid(format!(
                "two servers have the name '{name}'"
            )));
        }
        Ok(())
    }

    fn finish(mut self, manifest: &LibraryManifest) -> Result<(Library, Vec<Note>)> {
        for entry in self.servers.values_mut() {
            let harnesses = &mut entry.server.harnesses;
            *harnesses = harnesses
                .take()
                .or_else(|| Some(manifest.harnesses.clone()));
        }
        let files = self.files.iter().map(|(path, file)| IndexedFile {
            path: path.clone(),
            size: file.contents.len(),
            executable: file.executable,
        });
        let index = LibraryIndex {
            version: 1,
            name: manifest.name.clone(),
            harnesses: manifest.harnesses.clone(),
            skills: self.skills,
            plugins: manifest.plugins.keys().cloned().collect(),
            servers: self.servers,
            files: files.collect(),
        };
        index.validate()?;
        let files = self.files.into_iter();
        let contents = files.map(|(path, file)| (path, file.contents)).collect();
        let library = Library::pack(&index, &contents)?;
        Ok((library, self.notes))
    }
}

#[cfg(test)]
#[path = "assemble_tests.rs"]
mod tests;
