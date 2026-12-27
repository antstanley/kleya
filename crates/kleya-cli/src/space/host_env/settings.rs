//! What a settings file of pnpm or uv says about where packages go.

use serde::de::IgnoredAny;
use space_core::model::HostFilesTool;
use std::collections::BTreeMap;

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

/// What a file says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Said {
    /// It decides where packages go, so Kleya must not.
    pub(super) is_choice: bool,
    /// What it says about the environment of uv. `None` if uv takes no settings from it, and goes
    /// on to the directory above.
    pub(super) uv: Option<Environment>,
    /// The project says that uv does not manage it.
    pub(super) is_unmanaged: bool,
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
        HostFilesTool::Cargo => None,
    }
}

fn pnpm(text: &str) -> Option<Said> {
    let settings: Option<BTreeMap<String, IgnoredAny>> = serde_saphyr::from_str(text).ok()?;
    let is_choice = settings.unwrap_or_default().into_keys().any(|key| {
        let plain = key.replace('-', "").to_ascii_lowercase();
        key == YAML_MERGE || PNPM_CHOICES.contains(&plain.as_str())
    });
    Some(Said {
        is_choice,
        ..Said::default()
    })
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
}
