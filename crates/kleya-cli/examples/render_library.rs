//! Write what the adapters make of a Library into an empty home directory.
//!
//! `tools/library-harness-check/check.py` runs it. It merges with nothing, so it refuses to write
//! where a file exists. Usage: `render_library <LIBRARY> <HOME> <STATE_DIR>`.

use kleya_core::{Error, Result};
use node_core::library::harness::{render, ConfigFormat, ConfigTable, FileSource, NodePaths};
use serde_json::{Map, Value};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [library, home, state_dir] = args.as_slice() else {
        return Err(Error::ConfigInvalid {
            reason: "usage: render_library <LIBRARY> <HOME> <STATE_DIR>".into(),
        });
    };
    let (library, _) = kleya_cli::library::load(library)?;
    let paths = NodePaths::new(home, state_dir)?;
    let contents = paths.contents(library.digest());
    for (file, (path, bytes)) in library.index().files.iter().zip(library.files()) {
        write_new(&Path::new(&contents).join(path), bytes, file.executable)?;
    }
    for label in &library.index().plugins {
        fs::create_dir_all(paths.plugin_data(label))?;
    }
    let rendered = render(&library, &paths)?;
    for (path, file) in &rendered.files {
        let bytes = match &file.source {
            FileSource::Bundle(source) => library.contents(source).unwrap_or_default(),
            FileSource::Generated(text) => text.as_bytes(),
        };
        write_new(&Path::new(home).join(path), bytes, file.executable)?;
    }
    for table in &rendered.tables {
        let text = document(table)?;
        write_new(
            &Path::new(home).join(table.files[0]),
            text.as_bytes(),
            false,
        )?;
    }
    Ok(())
}

/// A configuration file that holds only the servers of the Library.
fn document(table: &ConfigTable) -> Result<String> {
    let entries = table.entries.iter();
    let entries: Map<_, _> = entries.map(|(k, v)| (k.to_string(), v.clone())).collect();
    let mut value = Value::Object(entries);
    for key in table.keys.iter().rev() {
        value = Value::Object(Map::from_iter([((*key).to_owned(), value)]));
    }
    match table.format {
        ConfigFormat::Jsonc => Ok(format!("{value:#}\n")),
        ConfigFormat::Toml => {
            toml::to_string(&value).map_err(|error| Error::Io(io::Error::other(error)))
        }
    }
}

fn write_new(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mode = if executable { 0o700 } else { 0o600 };
    let mut options = OpenOptions::new();
    let mut file = options.write(true).create_new(true).mode(mode).open(path)?;
    file.write_all(bytes)?;
    Ok(())
}
