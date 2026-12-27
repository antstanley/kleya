//! What a settings file of pnpm or uv says about where packages go.

use space_core::model::HostFilesTool;
use std::collections::BTreeMap;

/// Settings of pnpm that decide where packages go, without hyphens and in lower case.
const PNPM_CHOICES: [&str; 5] = [
    "virtualstoretype",
    "enableglobalvirtualstore",
    "globalvirtualstoredir",
    "virtualstoredir",
    "storedir",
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
    /// It keeps the environment of uv in the project.
    pub(super) keeps_venv: bool,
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
    let settings: Option<BTreeMap<String, serde_json::Value>> =
        serde_saphyr::from_str(text).ok()?;
    let is_choice = settings.unwrap_or_default().into_keys().any(|key| {
        let plain = key.replace('-', "").to_ascii_lowercase();
        key == YAML_MERGE || PNPM_CHOICES.contains(&plain.as_str())
    });
    Some(Said {
        is_choice,
        keeps_venv: false,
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
    let is_feature = |feature: &toml::Value| feature.as_str() == Some(UV_FEATURE);
    let lacks_feature = settings.get("preview-features").is_some_and(|features| {
        let features = features.as_array();
        !features.is_some_and(|features| features.iter().any(is_feature))
    });
    let is_off = settings.get("preview").and_then(toml::Value::as_bool) == Some(false);
    Some(Said {
        is_choice: settings.contains_key(UV_CACHE),
        keeps_venv: lacks_feature || is_off,
    })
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
            "<<: {storeDir: /x}",
        ] {
            assert_eq!(read(choice), Some(true), "{choice}");
        }
        for other in [
            "",
            "# nothing",
            "packages:\n  - 'web/*'",
            "nodeLinker: hoisted",
            "catalog: {storeDir: 1.0.0}",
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
    fn other_preview_features_keep_the_environment_in_the_project() {
        let keeps = |text: &str| {
            let said = read(HostFilesTool::Uv, text, false).unwrap();
            assert!(!said.is_choice);
            said.keeps_venv
        };
        for kept in [
            "preview-features = []",
            "preview-features = ['format']",
            "preview-features = true",
            "preview = false",
        ] {
            assert!(keeps(kept), "{kept}");
        }
        for moved in [
            "",
            "preview = true",
            "preview-features = ['format', 'centralized-project-envs']",
        ] {
            assert!(!keeps(moved), "{moved}");
        }
    }
}
