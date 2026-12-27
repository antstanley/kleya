//! What a settings file of pnpm, uv or Cargo says about where packages and build files go.

use super::{CARGO_BUILD_DIR, CARGO_CHOICES};
use space_core::model::HostFilesTool;
use std::{collections::BTreeMap, path::Path};

/// Settings of pnpm that decide where packages go, without hyphens and in lower case.
const PNPM_CHOICES: [&str; 6] = [
    "virtualstoretype",
    "enableglobalvirtualstore",
    "globalvirtualstoredir",
    "virtualstoredir",
    "storedir",
    "cachedir",
];
/// Takes in the settings of another place in the file.
const YAML_MERGE: &str = "<<";
/// The setting of uv for its cache, in which it makes the environments.
const UV_CACHE: &str = "cache-dir";
/// The feature with which uv makes environments outside the project.
pub(super) const UV_FEATURE: &str = "centralized-project-envs";

/// Settings of Cargo for the place of its files, under `[build]`.
const CARGO_DIRS: [&str; 2] = ["build-dir", "target-dir"];

/// Words of a build script that starts another Cargo, as in `env!("CARGO")`.
const CARGO_PROGRAMS: [&str; 2] = ["\"CARGO\"", "\"cargo\""];
/// Words with which that one builds something. `cargo metadata`, which many scripts run, does not.
const CARGO_BUILDS: [&str; 13] = [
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

/// What a file says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Said {
    /// It decides where packages or build files go, so Kleya must not.
    pub(super) is_choice: bool,
    /// What it says about the environment of uv. `None` if uv takes no settings from it, and goes
    /// on to the directory above.
    pub(super) uv: Option<Environment>,
    /// The project says that uv does not manage it.
    pub(super) is_unmanaged: bool,
    /// The project is the root of a workspace of uv.
    pub(super) workspace: Option<Workspace>,
}

/// The projects that share the environment of a root, as patterns for paths from there on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Workspace {
    members: Vec<String>,
    exclude: Vec<String>,
}

impl Workspace {
    fn of(settings: &toml::Table) -> Option<Self> {
        let workspace = settings.get("workspace")?;
        let patterns = |name: &str| -> Vec<String> {
            let list = workspace.get(name).and_then(toml::Value::as_array);
            let list = list.into_iter().flatten().filter_map(toml::Value::as_str);
            list.map(str::to_owned).collect()
        };
        Some(Self {
            members: patterns("members"),
            exclude: patterns("exclude"),
        })
    }

    /// Whether the project in `dir`, a path from the root on, is surely a member.
    ///
    /// Versions of uv differ about `*` and a `/`. The narrow meaning counts for members and the
    /// wide one for what is excluded, so that a deletion is rather told once too often.
    pub(super) fn has(&self, dir: &Path) -> bool {
        let Some(dir) = dir.to_str().filter(|dir| !dir.is_empty()) else {
            return false;
        };
        let is_any = |patterns: &[String], is_wide| {
            let mut patterns = patterns.iter();
            patterns.any(|pattern| is_match(pattern, dir, is_wide))
        };
        is_any(&self.members, false) && !is_any(&self.exclude, true)
    }
}

/// Whether `pattern` fits `path`. Its `*` stands for a `/` too if `is_wide`. Sets of characters
/// are not known: a member is then none, and an excluded directory is one.
fn is_match(pattern: &str, path: &str, is_wide: bool) -> bool {
    if pattern.contains('[') {
        return is_wide;
    }
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
    let pattern = pattern.trim_end_matches('/').as_bytes();
    let path = path.as_bytes();
    let (mut at, mut from) = (0, 0);
    // Where to go on with one more byte for the last `*`.
    let mut retry = None;
    while from < path.len() {
        match pattern.get(at) {
            Some(b'*') => {
                retry = Some((at + 1, from));
                at += 1;
            }
            Some(b'?') if path[from] != b'/' => (at, from) = (at + 1, from + 1),
            Some(byte) if *byte == path[from] => (at, from) = (at + 1, from + 1),
            _ => match retry {
                Some((after, taken)) if is_wide || path[taken] != b'/' => {
                    retry = Some((after, taken + 1));
                    (at, from) = (after, taken + 1);
                }
                _ => return false,
            },
        }
    }
    pattern[at..].iter().all(|byte| *byte == b'*')
}

/// Settings that decide where uv makes the environment. What one file leaves open, the next one
/// decides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Environment {
    /// Whether the preview features have the one that makes it outside the project.
    pub(super) is_outside: Option<bool>,
    /// Whether uv works without its cache, in which it would be.
    pub(super) is_without_cache: Option<bool>,
}

/// Read the text of a settings file of `tool`. `None` if it cannot be parsed.
///
/// `is_project` is for `pyproject.toml`, in which other tools have settings too.
pub(super) fn read(tool: HostFilesTool, text: &str, is_project: bool) -> Option<Said> {
    match tool {
        HostFilesTool::Pnpm => pnpm(text),
        HostFilesTool::Uv => uv(text, is_project),
        HostFilesTool::Cargo => cargo(text),
    }
}

fn pnpm(text: &str) -> Option<Said> {
    let settings: Option<BTreeMap<String, serde_json::Value>> =
        serde_saphyr::from_str(text).ok()?;
    let is_choice = settings.unwrap_or_default().into_keys().any(|key| {
        let plain = key.replace('-', "").to_ascii_lowercase();
        key == YAML_MERGE || PNPM_CHOICES.contains(&plain.as_str())
    });
    Some(Said {
        is_choice,
        ..Said::default()
    })
}

/// A file that another one includes is not read, so naming one is a choice. Cargo accepts them
/// from 1.94 on.
fn cargo(text: &str) -> Option<Said> {
    let file: toml::Table = toml::from_str(text).ok()?;
    // Cargo ends with an error if one of these is something else.
    let table = |name: &str| match file.get(name) {
        None => Some(None),
        Some(value) => value.as_table().map(Some),
    };
    let (build, env) = (table("build")?, table("env")?);
    let has_dir = build.is_some_and(|build| CARGO_DIRS.iter().any(|dir| build.contains_key(*dir)));
    // Cargo hands these to what it starts, which can be another Cargo.
    let sets_dir = env.is_some_and(|env| CARGO_CHOICES.iter().any(|name| env.contains_key(*name)));
    Some(Said {
        is_choice: has_dir || sets_dir || file.contains_key("include"),
        ..Said::default()
    })
}

/// Whether the build script `text` seems to start a Cargo that builds something.
///
/// If that is a part of the same workspace, both use one build directory outside the mount. The
/// inner Cargo then waits for the lock of the outer one, which waits for the script. A script that
/// names the variable knows of it.
pub(super) fn builds_with_cargo(text: &str) -> bool {
    let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
    has(&CARGO_PROGRAMS) && has(&CARGO_BUILDS) && !has(&[CARGO_BUILD_DIR])
}

fn uv(text: &str, is_project: bool) -> Option<Said> {
    let file: toml::Table = toml::from_str(text).ok()?;
    let tool = file.get("tool").and_then(|tool| tool.get("uv"));
    let settings = if is_project {
        tool.and_then(toml::Value::as_table)
    } else {
        Some(&file)
    };
    let Some(settings) = settings else {
        return Some(Said::default());
    };
    let is = |name: &str| settings.get(name).and_then(toml::Value::as_bool);
    let environment = Environment {
        is_outside: is_outside(settings)?,
        is_without_cache: is("no-cache"),
    };
    Some(Said {
        is_choice: settings.contains_key(UV_CACHE),
        uv: Some(environment),
        is_unmanaged: is_project && is("managed") == Some(false),
        workspace: Workspace::of(settings).filter(|_| is_project),
    })
}

/// What `settings` say about the feature. `None` if uv does not accept them, and then ignores the
/// whole file.
#[allow(clippy::option_option)] // The two say different things, and only the caller above sees it.
fn is_outside(settings: &toml::Table) -> Option<Option<bool>> {
    match (settings.get("preview"), settings.get("preview-features")) {
        (None, None) => Some(None),
        (Some(all), None) | (None, Some(all @ toml::Value::Boolean(_))) => all.as_bool().map(Some),
        (None, Some(toml::Value::Array(features))) => {
            let is_feature = |feature: &toml::Value| feature.as_str() == Some(UV_FEATURE);
            Some(Some(features.iter().any(is_feature)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(tool: HostFilesTool, text: &str, is_project: bool) -> Option<bool> {
        read(tool, text, is_project).map(|said| said.is_choice)
    }

    #[test]
    fn a_setting_of_pnpm_for_the_place_of_packages_is_a_choice() {
        let read = |text: &str| chosen(HostFilesTool::Pnpm, text, false);
        for choice in [
            "virtualStoreType: project",
            "packages: [a]\nenableGlobalVirtualStore: false",
            "globalVirtualStoreDir: /x",
            "virtualStoreDir: .pnpm",
            "storeDir: ~/store",
            "store-dir: ~/store",
            "storeDir:",
            "cacheDir: /x",
            "base: &b {storeDir: /x}\n<<: *b",
            "<<: {storeDir: /x}",
        ] {
            assert_eq!(read(choice), Some(true), "{choice}");
        }
        for other in [
            "",
            "# nothing",
            "packages:\n  - 'web/*'",
            "nodeLinker: hoisted",
            "catalog: {storeDir: 1.0.0, 1: 2, true: [~]}",
        ] {
            assert_eq!(read(other), Some(false), "{other}");
        }
        for broken in ["a: [", "- a", "text", "storeDir: a\nstoreDir: b"] {
            assert_eq!(read(broken), None, "{broken}");
        }
    }

    #[test]
    fn a_cache_directory_of_uv_is_a_choice_where_uv_reads_it() {
        let own = |text: &str| chosen(HostFilesTool::Uv, text, false);
        let project = |text: &str| chosen(HostFilesTool::Uv, text, true);
        assert_eq!(own("cache-dir = '/x'"), Some(true));
        assert_eq!(own("offline = true"), Some(false));
        assert_eq!(own(""), Some(false));
        assert_eq!(project("[tool.uv]\ncache-dir = '/x'"), Some(true));
        for other in [
            "",
            "cache-dir = '/x'",
            "[tool.ruff]\ncache-dir = '/x'",
            "[tool.uv.pip]\ncache-dir = '/x'",
            "[project]\nname = 'a'",
        ] {
            assert_eq!(project(other), Some(false), "{other}");
        }
        assert_eq!(own("cache-dir ="), None);
        assert_eq!(project("[tool.uv"), None);
    }

    #[test]
    fn a_directory_for_the_files_of_cargo_is_a_choice() {
        let read = |text: &str| chosen(HostFilesTool::Cargo, text, false);
        for choice in [
            "[build]\nbuild-dir = 'target'",
            "build.build-dir = '{workspace-root}/x'",
            "[build]\njobs = 2\ntarget-dir = '/x'",
            "build = {target-dir = ''}",
            "include = ['other.toml']",
            "include = []",
            "[env]\nCARGO_TARGET_DIR = '/x'",
            "[env]\nCARGO_BUILD_BUILD_DIR = {value = 'x', relative = true}",
            "env.CARGO_BUILD_TARGET_DIR = 'x'",
        ] {
            assert_eq!(read(choice), Some(true), "{choice}");
        }
        for other in [
            "",
            "build-dir = 'x'",
            "[build]\nrustc-wrapper = 'sccache'\ntarget = 'x86_64-unknown-linux-gnu'",
            "[target.x86_64-unknown-linux-gnu]\ntarget-dir = 'x'",
            "[env]\nCARGO_TARGET = 'x'",
            "[alias]\nb = 'build --target-dir x'",
            "[profile.dev]\nincremental = false",
        ] {
            assert_eq!(read(other), Some(false), "{other}");
        }
        for broken in ["[build", "build = 'x'", "env = 1", "[build]\n[build]"] {
            assert_eq!(read(broken), None, "{broken}");
        }
    }

    #[test]
    fn a_build_script_that_builds_with_cargo_is_recognized() {
        for script in [
            r#"Command::new(env!("CARGO")).args(["build", "--target-dir", out])"#,
            r#"Command::new(env::var_os("CARGO").unwrap()).arg("rustc")"#,
            r#"Command::new("cargo").arg("+nightly").env("CARGO_TARGET_DIR", out)"#,
        ] {
            assert!(builds_with_cargo(script), "{script}");
        }
        for word in CARGO_BUILDS {
            for program in CARGO_PROGRAMS {
                let script = format!("Command::new({program}).arg({word})");
                assert!(builds_with_cargo(&script), "{script}");
                let script = format!("{script}.env_remove(\"CARGO_BUILD_BUILD_DIR\")");
                assert!(!builds_with_cargo(&script), "{script}");
            }
            assert!(!builds_with_cargo(&format!("Command::new({word})")));
        }
        for script in [
            "",
            r#"fn main() { println!("cargo:rerun-if-changed=build.rs"); }"#,
            r#"Command::new(env!("CARGO")).args(["metadata", "--no-deps"])"#,
            r#"Command::new("make").arg("build")"#,
            r#"env::var("CARGO_PKG_VERSION"); cc::Build::new().file("a.c")"#,
        ] {
            assert!(!builds_with_cargo(script), "{script}");
        }
    }

    #[test]
    fn preview_features_decide_as_uv_reads_them() {
        let said = |text: &str| {
            let said = read(HostFilesTool::Uv, text, false)?;
            assert!(!said.is_choice);
            said.uv.unwrap().is_outside
        };
        for inside in [
            "preview-features = []",
            "preview-features = ['format']",
            "preview-features = false",
            "preview = false",
        ] {
            assert_eq!(said(inside), Some(false), "{inside}");
        }
        for outside in [
            "preview = true",
            "preview-features = true",
            "preview-features = ['format', 'centralized-project-envs']",
        ] {
            assert_eq!(said(outside), Some(true), "{outside}");
        }
        assert_eq!(said("offline = true"), None);
        // uv ignores a file with one of these.
        for refused in [
            "preview = false\npreview-features = []",
            "preview = 'no'",
            "preview-features = 'centralized-project-envs'",
        ] {
            assert_eq!(read(HostFilesTool::Uv, refused, false), None, "{refused}");
        }
    }

    #[test]
    fn only_a_project_with_settings_for_uv_has_an_environment_to_decide_about() {
        let project = |text: &str| read(HostFilesTool::Uv, text, true).unwrap();
        assert_eq!(project("[project]\nname = 'a'").uv, None);
        let cache = |text: &str| project(text).uv.unwrap().is_without_cache;
        assert_eq!(cache("[tool.uv]"), None);
        assert_eq!(cache("[tool.uv]\nno-cache = true"), Some(true));
        assert_eq!(cache("[tool.uv]\nno-cache = false"), Some(false));
        assert!(project("[tool.uv]\nmanaged = false").is_unmanaged);
        assert!(!project("[tool.uv]\nmanaged = true").is_unmanaged);
    }

    /// Each was tried with uv 0.11.25 and 0.14.0. They differ for `*` and `p/a`.
    #[test]
    fn a_member_of_a_workspace_is_one_as_uv_finds_them() {
        let has = |members: &str, exclude: &str, dir: &str| {
            let text =
                format!("[tool.uv.workspace]\nmembers = ['{members}']\nexclude = ['{exclude}']");
            let said = read(HostFilesTool::Uv, &text, true).unwrap();
            said.workspace.unwrap().has(Path::new(dir))
        };
        for (members, dir) in [
            ("a", "a"),
            ("./a", "a"),
            ("a/", "a"),
            ("p/*", "p/a"),
            ("p/*-x", "p/a-b-x"),
            ("p/?", "p/a"),
            ("*", ".a"),
        ] {
            assert!(has(members, "", dir), "{members} {dir}");
        }
        for (members, exclude, dir) in [
            ("c*", "", "b"),
            ("a", "", "ab"),
            ("ab", "", "a"),
            ("*", "", "p/a"),
            ("p?a", "", "p/a"),
            ("p/*", "p/a", "p/a"),
            ("p/x/*", "p/*", "p/x/a"),
            ("p/[ab]", "", "p/a"),
            ("p/*", "p/[ab]", "p/a"),
            ("*", "", ""),
        ] {
            assert!(!has(members, exclude, dir), "{members} {exclude} {dir}");
        }
        let none = read(HostFilesTool::Uv, "[tool.uv.workspace]", true).unwrap();
        assert!(!none.workspace.unwrap().has(Path::new("a")));
        // `uv.toml` cannot make a workspace.
        let other = read(HostFilesTool::Uv, "workspace = {members = ['a']}", false);
        assert_eq!(other.unwrap().workspace, None);
    }

    /// These files come from other hosts, and an overflow of the stack would end `kleya`.
    #[test]
    fn a_file_with_very_deep_values_is_refused_and_ends_nothing() {
        let deep = space_core::limits::HOST_FILES_SETTINGS_BYTES_MAX / 4;
        let keys = format!("{}a = 1", "a.".repeat(deep));
        let header = format!("[{}a]", "a.".repeat(deep));
        let list = format!("a = {}", "[".repeat(deep));
        let closed = format!("a = {}{}", "[".repeat(deep), "]".repeat(deep));
        let table = format!("a = {}", "{a=".repeat(deep));
        for text in [&keys, &header, &list, &closed, &table] {
            for is_project in [false, true] {
                let _ = read(HostFilesTool::Uv, text, is_project);
            }
            let _ = read(HostFilesTool::Cargo, text, false);
        }
        for text in [
            format!("a: {}", "[".repeat(deep)),
            format!("a: {}{}", "[".repeat(deep), "]".repeat(deep)),
            format!("a: {}", "{a: ".repeat(deep)),
            format!("a:\n{}", " - ".repeat(deep)),
            format!("a: {}", "- ".repeat(deep)),
        ] {
            let _ = read(HostFilesTool::Pnpm, &text, false);
        }
    }
}
