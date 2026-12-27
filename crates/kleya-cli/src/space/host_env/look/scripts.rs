//! The look at build scripts of Cargo. One that starts another Cargo could wait for ever if the
//! build files are outside the mount. Only text is read: nothing is built or started for that.

use super::{Content, Finding, Look, CARGO_BUILD_DIR, CARGO_MANIFEST, PLACES_MAX};
use crate::space::host_env::cargo::{Manifest, Renamed, Script, CBINDGEN_SETTINGS, SCRIPT};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    time::Instant,
};

/// Build scripts that are read, with those in the start directory and above it.
pub(super) const CARGO_SCRIPTS_MAX: usize = PLACES_MAX;
/// `Cargo.toml` that are read to find them. A project can have many crates without a script.
pub(super) const CARGO_MANIFESTS_MAX: usize = 4 * CARGO_SCRIPTS_MAX;
const _: () = assert!(CARGO_MANIFESTS_MAX > CARGO_SCRIPTS_MAX);

/// A crate with the paths of its build scripts that are there.
struct Crate {
    path: PathBuf,
    manifest: Manifest,
    scripts: Vec<PathBuf>,
}

/// `path` without `.` and `..`, which does not ask the disk. `None` if it leads above `/`.
fn without_dots(path: &Path) -> Option<PathBuf> {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !plain.pop() {
                    return None;
                }
            }
            part => plain.push(part),
        }
    }
    Some(plain)
}

/// An error if it is `until` or later. Each question to the disk can take long.
fn check_time(until: Instant) -> Result<(), String> {
    if Instant::now() >= until {
        return Err("to look for build scripts took too long".to_owned());
    }
    Ok(())
}

fn is_there(file: &Path) -> bool {
    std::fs::symlink_metadata(file).is_ok()
}

/// The end of each line about a script that could wait for ever.
fn way_out(who: &str) -> String {
    format!(
        "which could wait for this one for ever; if {who} removes {CARGO_BUILD_DIR} from the \
         environment of that one, both work outside the mount"
    )
}

impl Look {
    /// Whether a build script speaks against a build directory outside the mount. `listed` are
    /// the files of the project, as paths from its root on. What is not read by `until` is a
    /// doubt.
    pub(super) fn judge_scripts(&self, listed: &[PathBuf], until: Instant) -> Finding {
        let judged = self.crates(listed, until).and_then(|crates| {
            let scripts = self.scripts(&crates, until)?;
            let renamed = crates.iter().map(|one| one.manifest.renamed().clone());
            let renamed: Vec<Renamed> = renamed.filter(|names| !names.is_empty()).collect();
            let mut crates = crates.iter();
            crates.try_for_each(|one| {
                check_time(until)?;
                self.judge_helpers(one, &scripts, &renamed)
            })
        });
        judged.err().map_or(Finding::Free, Finding::Doubt)
    }

    /// Read a file of the project. `None` if it is not there, and an error if it cannot be read.
    fn text_of(&self, file: &Path, until: Instant) -> Result<Option<String>, String> {
        check_time(until)?;
        match self.read_settings(file, false) {
            Content::Text(text) => Ok(Some(text)),
            Content::Absent => Ok(None),
            Content::Refused(why) => Err(why),
        }
    }

    /// How a message calls `file`.
    fn name_of(&self, file: &Path) -> String {
        let name = file.strip_prefix(self.root()).unwrap_or(file);
        format!("'{}'", name.display())
    }

    /// The crates of the project that have a build script, and those that others inherit from.
    fn crates(&self, listed: &[PathBuf], until: Instant) -> Result<Vec<Crate>, String> {
        let root = self.root();
        let names = [CARGO_MANIFEST, SCRIPT];
        let of_project = listed.iter();
        let of_project = of_project.filter(|file| names.iter().any(|name| file.ends_with(name)));
        // Git may know only the script. Without a manifest beside it, that is a module.
        let of_project = of_project.map(|file| root.join(file).with_file_name(CARGO_MANIFEST));
        let above = self.start.ancestors().filter(|dir| dir.starts_with(&root));
        let above = above.map(|dir| dir.join(CARGO_MANIFEST));
        let possible: BTreeSet<PathBuf> = of_project.chain(above).collect();
        let mut manifests = Vec::new();
        for path in possible {
            check_time(until)?;
            // Only one that is there counts for the limit.
            if is_there(&path) {
                manifests.push(path);
            }
            if manifests.len() > CARGO_MANIFESTS_MAX {
                return Err(format!(
                    "the project has more than {CARGO_MANIFESTS_MAX} crates, and a build script \
                     of one may start another Cargo"
                ));
            }
        }
        let mut crates = Vec::new();
        for path in manifests {
            let Some(text) = self.text_of(&path, until)? else {
                continue;
            };
            let manifest = Manifest::of(&text);
            let scripts = self.scripts_of(&path, &manifest, until)?;
            if !scripts.is_empty() || !manifest.renamed().is_empty() {
                crates.push(Crate {
                    path,
                    manifest,
                    scripts,
                });
            }
        }
        Ok(crates)
    }

    /// The build scripts that the manifest at `path` names and that are there.
    fn scripts_of(
        &self,
        path: &Path,
        manifest: &Manifest,
        until: Instant,
    ) -> Result<Vec<PathBuf>, String> {
        let root = self.root();
        let dir = path.parent().unwrap_or(path);
        let mut scripts = Vec::new();
        for name in &manifest.scripts {
            check_time(until)?;
            let script = without_dots(&dir.join(name)).filter(|script| script.starts_with(&root));
            let script = script.ok_or_else(|| {
                let path = self.name_of(path);
                format!("the build script of {path} is outside the workspace")
            })?;
            if is_there(&script) {
                scripts.push(script);
            }
        }
        Ok(scripts)
    }

    /// What the scripts of `crates` say. An error if one seems to start another Cargo.
    fn scripts(
        &self,
        crates: &[Crate],
        until: Instant,
    ) -> Result<BTreeMap<PathBuf, Script>, String> {
        let paths: BTreeSet<&PathBuf> = crates.iter().flat_map(|one| &one.scripts).collect();
        if paths.len() > CARGO_SCRIPTS_MAX {
            return Err(format!(
                "the project has more than {CARGO_SCRIPTS_MAX} build scripts, and one of them may \
                 start another Cargo"
            ));
        }
        let mut scripts = BTreeMap::new();
        for path in paths {
            let Some(text) = self.text_of(path, until)? else {
                continue;
            };
            let script = Script::of(&text);
            if script.is_doubtful() {
                return Err(format!(
                    "{} seems to start another Cargo, {}",
                    self.name_of(path),
                    way_out("it")
                ));
            }
            scripts.insert(path.clone(), script);
        }
        Ok(scripts)
    }

    /// An error if a crate that `one` has for its build scripts could start another Cargo.
    fn judge_helpers(
        &self,
        one: &Crate,
        scripts: &BTreeMap<PathBuf, Script>,
        renamed: &[Renamed],
    ) -> Result<(), String> {
        let own = one.scripts.iter();
        let own = own.filter_map(|path| Some((path, scripts.get(path)?)));
        let Some((path, _)) = own.clone().find(|(_, script)| !script.is_aware) else {
            return Ok(());
        };
        let doubt = |name: &str, does: &str| {
            Err(format!(
                "{} uses '{name}' in a build script, and that {does} another Cargo, {}",
                self.name_of(&one.path),
                way_out(&self.name_of(path))
            ))
        };
        if let Some(name) = one.manifest.builder(renamed) {
            return doubt(name, "starts");
        }
        let Some(name) = one.manifest.cbindgen(renamed) else {
            return Ok(());
        };
        let settings = one.path.with_file_name(CBINDGEN_SETTINGS);
        let settings = match self.read_settings(&settings, false) {
            Content::Text(text) => Some(text),
            Content::Absent => None,
            Content::Refused(why) => return Err(why),
        };
        let mut own = own.map(|(_, script)| script);
        if own.any(|script| script.is_expanding(settings.as_deref())) {
            return doubt(name, "expands macros with");
        }
        Ok(())
    }
}
