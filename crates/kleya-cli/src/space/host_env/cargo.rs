//! What the files of a crate say about a build script that starts another Cargo.
//!
//! If that one builds the same workspace in the same profile, both use one build directory outside
//! the mount. The inner one then waits for the lock of the outer one, which waits for the script.
//! In the mount Cargo on Linux takes no locks. `cargo metadata` and `cargo tree` take none either.

use super::CARGO_BUILD_DIR;
use std::collections::BTreeMap;
use toml::{Table, Value};

/// The name that a build script has unless `Cargo.toml` says otherwise.
pub(super) const SCRIPT: &str = "build.rs";
/// Settings of cbindgen beside `Cargo.toml`, where it looks for them by itself.
pub(super) const CBINDGEN_SETTINGS: &str = "cbindgen.toml";
/// Writes headers for C. It builds with Cargo only to expand macros, which few ask for.
const CBINDGEN: &str = "cbindgen";

/// Crates that build with Cargo for a build script and leave the variable in its environment, as
/// their source says.
///
/// Not here are those that remove it (`risc0-build`, `openvm-build`), that build a workspace of
/// their own (`substrate-wasm-builder`), and that only ask for `metadata` or `tree`
/// (`cargo_metadata`, `vergen`, `shadow-rs`, `tauri-build`, `uniffi_build`, `wdk-build`).
const BUILDERS: [&str; 12] = [
    "artifact-dependency",
    "aya-build",
    "cargo-near-build",
    "contract-build",
    "cuda_builder",
    "escargot",
    "ptx-builder",
    "sp1-build",
    "sp1-helper",
    "spirv-builder",
    "test-binary",
    "test-cdylib",
];

/// Words of a build script that starts another Cargo, as in `env!("CARGO")`.
const PROGRAMS: [&str; 2] = ["\"CARGO\"", "\"cargo\""];
/// Words with which that one builds something. `cargo metadata`, which many scripts run, does not.
const BUILDS: [&str; 13] = [
    "\"build\"",
    "\"b\"",
    "\"check\"",
    "\"clippy\"",
    "\"rustc\"",
    "\"run\"",
    "\"test\"",
    "\"bench\"",
    "\"doc\"",
    "\"rustdoc\"",
    "\"install\"",
    "target-dir",
    "TARGET_DIR",
];

/// Those that are also programs, which many scripts ask for their version.
const COMPILERS: [&str; 2] = ["\"rustc\"", "\"rustdoc\""];
/// What is before the name of a program: it is started, or used if a variable names none.
const PROGRAM_STARTS: [&str; 4] = ["new(", "unwrap_or(", "||", "from("];
/// How scripts name the usual settings of cbindgen, alone or after a directory.
const USUAL_SETTINGS: [&str; 4] = [
    "\"cbindgen.toml\"",
    "\"./cbindgen.toml\"",
    "\"/cbindgen.toml\"",
    "}/cbindgen.toml\"",
];

/// Whether `text` has a word with which Cargo builds something.
fn has_build(text: &str) -> bool {
    let is_program = |at: usize| {
        let before = text[..at].trim_end();
        PROGRAM_STARTS.iter().any(|start| before.ends_with(start))
    };
    BUILDS.iter().any(|word| {
        let mut places = text.match_indices(word);
        places.any(|(at, _)| !(COMPILERS.contains(word) && is_program(at)))
    })
}

/// What the text of a build script says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Script {
    /// It names the variable, and so takes care of it.
    pub(super) is_aware: bool,
    /// It seems to start a Cargo that builds something.
    is_builder: bool,
    /// It asks cbindgen to expand macros, or to read a file that is not the usual one and can do
    /// so.
    is_expanding: bool,
}

impl Script {
    pub(super) fn of(text: &str) -> Self {
        let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
        let has_other_settings = text.contains("from_file") && !has(&USUAL_SETTINGS);
        Self {
            is_aware: text.contains(CARGO_BUILD_DIR),
            is_builder: has(&PROGRAMS) && has_build(text),
            is_expanding: text.contains("expand") || has_other_settings,
        }
    }

    /// Whether it could wait for ever.
    pub(super) const fn is_doubtful(self) -> bool {
        self.is_builder && !self.is_aware
    }

    /// Whether cbindgen could build with Cargo for it. `settings` are those beside `Cargo.toml`.
    pub(super) fn is_expanding(self, settings: Option<&str>) -> bool {
        self.is_expanding || settings.is_some_and(asks_to_expand)
    }
}

/// Whether settings of cbindgen name crates whose macros it is to expand.
fn asks_to_expand(settings: &str) -> bool {
    let Ok(file) = toml::from_str::<Table>(settings) else {
        return true;
    };
    let expand = file.get("parse").and_then(|parse| parse.get("expand"));
    // The list can also be there without a table around it.
    let crates = expand.map(|expand| expand.get("crates").unwrap_or(expand));
    match crates {
        Some(Value::Array(crates)) => !crates.is_empty(),
        // A table without the list names none.
        Some(Value::Table(_)) | None => false,
        Some(_) => true,
    }
}

/// A crate that a build script uses.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dependency {
    /// Its name in `Cargo.toml`, or in the registry if that is another one.
    name: String,
    /// The root of the workspace says which crate it is.
    is_inherited: bool,
}

/// What `Cargo.toml` says about build scripts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Manifest {
    /// Paths of the scripts from the directory of the crate on, whether or not they are there.
    pub(super) scripts: Vec<String>,
    dependencies: Vec<Dependency>,
    /// Crates that members inherit under another name.
    renamed: Renamed,
}

/// The crates with another name in a workspace, by that name.
pub(super) type Renamed = BTreeMap<String, String>;

impl Manifest {
    /// Read the text of `Cargo.toml`. If it is a template or broken, Cargo refuses it as well, and
    /// only a script in the usual place counts.
    pub(super) fn of(text: &str) -> Self {
        let file: Table = toml::from_str(text).unwrap_or_default();
        // The old name is still accepted.
        let package = file.get("package").or_else(|| file.get("project"));
        let usual = || vec![SCRIPT.to_owned()];
        let scripts = match package.and_then(|package| package.get("build")) {
            Some(Value::Boolean(false)) => Vec::new(),
            Some(Value::String(script)) => vec![script.clone()],
            Some(Value::Array(scripts)) => {
                let scripts = scripts.iter().filter_map(Value::as_str);
                scripts.map(str::to_owned).collect()
            }
            _ => usual(),
        };
        let shared = file.get("workspace");
        let shared = shared.and_then(|shared| shared.get("dependencies"));
        let shared = shared.and_then(Value::as_table).into_iter().flatten();
        let renamed = shared.filter_map(|(key, value)| {
            let package = value.get("package")?.as_str()?;
            Some((key.clone(), package.to_owned()))
        });
        Self {
            scripts,
            dependencies: dependencies(&file),
            renamed: renamed.collect(),
        }
    }

    /// Crates that its members inherit under another name.
    pub(super) const fn renamed(&self) -> &Renamed {
        &self.renamed
    }

    /// The crates for its build script, by the names in the registry. A project can have several
    /// workspaces in which one name stands for different crates, so each of them counts.
    fn crates<'a>(&'a self, renamed: &'a [Renamed]) -> impl Iterator<Item = &'a str> {
        self.dependencies.iter().flat_map(move |dependency| {
            let others = renamed.iter().filter(|_| dependency.is_inherited);
            let others = others.filter_map(|names| names.get(&dependency.name));
            others.chain([&dependency.name]).map(String::as_str)
        })
    }

    /// A crate that builds with Cargo for its build script.
    pub(super) fn builder<'a>(&'a self, renamed: &'a [Renamed]) -> Option<&'a str> {
        self.crates(renamed).find(|name| BUILDERS.contains(name))
    }

    /// cbindgen, if its build script uses it.
    pub(super) fn cbindgen<'a>(&'a self, renamed: &'a [Renamed]) -> Option<&'a str> {
        self.crates(renamed).find(|name| *name == CBINDGEN)
    }
}

/// The crates for the build script, for every platform and also under the old name of the table.
fn dependencies(file: &Table) -> Vec<Dependency> {
    let targets = file.get("target").and_then(Value::as_table);
    let targets = targets.into_iter().flatten();
    let targets = targets.filter_map(|(_, target)| target.as_table());
    let tables = [file].into_iter().chain(targets);
    let tables = tables.flat_map(|table| {
        let names = ["build-dependencies", "build_dependencies"];
        names.into_iter().filter_map(|name| table.get(name))
    });
    let entries = tables.filter_map(Value::as_table).flatten();
    let entries = entries.map(|(key, value)| Dependency {
        name: value
            .get("package")
            .and_then(Value::as_str)
            .unwrap_or(key)
            .to_owned(),
        is_inherited: value.get("workspace").and_then(Value::as_bool) == Some(true),
    });
    entries.collect()
}

#[cfg(test)]
mod tests;
