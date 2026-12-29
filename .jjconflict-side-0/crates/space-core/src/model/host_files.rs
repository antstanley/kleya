//! Files that tools keep on the disk of the host, outside the mount.

use crate::{
    error::{Result, SpaceError},
    limits::{HOST_FILES_ERROR_CHARS_MAX, HOST_FILES_PATH_BYTES_MAX},
    model::identifiers::WorkspaceName,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// A tool that can keep its files outside the mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostFilesTool {
    /// The package manager `pnpm` for Node.js.
    Pnpm,
    /// The package manager `uv` for Python.
    Uv,
    /// The build tool `cargo` for Rust.
    Cargo,
}

impl HostFilesTool {
    /// Every tool, in the order in which they are shown.
    pub const ALL: [Self; 3] = [Self::Pnpm, Self::Uv, Self::Cargo];

    /// Its name, which is also that of its directory.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pnpm => "pnpm",
            Self::Uv => "uv",
            Self::Cargo => "cargo",
        }
    }
}

impl fmt::Display for HostFilesTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a Space says about host files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostFilesConfig {
    /// Tools that keep their files in the mount.
    #[serde(default, deserialize_with = "unique_tools")]
    pub disabled: BTreeSet<HostFilesTool>,
}

/// Read a list of tools in which none stands twice.
fn unique_tools<'de, D: serde::Deserializer<'de>>(
    from: D,
) -> std::result::Result<BTreeSet<HostFilesTool>, D::Error> {
    let listed = Vec::<HostFilesTool>::deserialize(from)?;
    let tools: BTreeSet<HostFilesTool> = listed.iter().copied().collect();
    if tools.len() == listed.len() {
        return Ok(tools);
    }
    Err(serde::de::Error::custom("a tool is listed twice"))
}

/// What one workspace has outside the mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostFilesStatus {
    /// The workspace.
    pub workspace: WorkspaceName,
    /// Its directory.
    pub path: String,
    /// Whether this is what a deletion could not remove.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
    /// What each tool takes on the disk. A tool without files is absent.
    pub bytes: BTreeMap<HostFilesTool, u64>,
    /// `false` if the sizes are lower bounds.
    pub complete: bool,
}

impl HostFilesStatus {
    /// Check the path.
    pub fn validate(&self) -> Result<()> {
        validate_host_path(&self.path)
    }
}

/// The directory for the host files of a workspace, for `kleya space exec`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostFilesPlace {
    /// Where it is. Absent if it cannot be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Whether this request has created it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub created: bool,
    /// Why it cannot be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The tools that the Space has not disabled.
    pub tools: BTreeSet<HostFilesTool>,
}

impl HostFilesPlace {
    /// Check that it has a path or a reason, and not both.
    pub fn validate(&self) -> Result<()> {
        let invalid = |reason: &str| SpaceError::Validation {
            reason: reason.into(),
        };
        match (&self.path, &self.error) {
            (Some(path), None) => validate_host_path(path),
            (None, Some(error)) if error.is_empty() => {
                Err(invalid("host files that cannot be used need a reason"))
            }
            (None, Some(error)) if error.chars().count() > HOST_FILES_ERROR_CHARS_MAX => Err(
                invalid("the reason why host files cannot be used is too long"),
            ),
            (None, Some(_)) if self.created || !self.tools.is_empty() => {
                Err(invalid("host files that cannot be used are for no tool"))
            }
            (None, Some(_)) => Ok(()),
            (Some(_), Some(_)) | (None, None) => {
                Err(invalid("host files have either a path or an error"))
            }
        }
    }
}

/// Check the path of a directory for host files.
pub(super) fn validate_host_path(path: &str) -> Result<()> {
    if path.starts_with('/') && path.len() <= HOST_FILES_PATH_BYTES_MAX {
        return Ok(());
    }
    Err(SpaceError::Validation {
        reason: format!(
            "a directory for host files must be an absolute path of at most \
             {HOST_FILES_PATH_BYTES_MAX} bytes"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(path: Option<String>, error: Option<&str>) -> HostFilesPlace {
        HostFilesPlace {
            path,
            error: error.map(str::to_owned),
            ..HostFilesPlace::default()
        }
    }

    #[test]
    fn a_path_is_absolute_and_within_its_limit() {
        for (bytes, accepted) in [
            (HOST_FILES_PATH_BYTES_MAX - 1, true),
            (HOST_FILES_PATH_BYTES_MAX, true),
            (HOST_FILES_PATH_BYTES_MAX + 1, false),
        ] {
            let path = format!("/{}", "h".repeat(bytes - 1));
            assert_eq!(validate_host_path(&path).is_ok(), accepted, "{bytes}");
            let status = HostFilesStatus {
                workspace: WorkspaceName::new("main").unwrap(),
                path: path.clone(),
                left: false,
                bytes: BTreeMap::new(),
                complete: true,
            };
            assert_eq!(status.validate().is_ok(), accepted);
            assert_eq!(place(Some(path), None).validate().is_ok(), accepted);
        }
        assert!(validate_host_path("cache/kleya").is_err());
        assert!(validate_host_path("").is_err());
    }

    #[test]
    fn a_place_has_a_path_or_a_reason() {
        place(None, Some("the disk is full")).validate().unwrap();
        for refused in [
            place(None, None),
            place(None, Some("")),
            place(Some("/a".into()), Some("why")),
            HostFilesPlace {
                created: true,
                ..place(None, Some("why"))
            },
            HostFilesPlace {
                tools: [HostFilesTool::Uv].into(),
                ..place(None, Some("why"))
            },
        ] {
            assert!(refused.validate().is_err(), "{refused:?}");
        }
    }

    #[test]
    fn a_reason_is_within_its_limit() {
        for (chars, accepted) in [
            (HOST_FILES_ERROR_CHARS_MAX - 1, true),
            (HOST_FILES_ERROR_CHARS_MAX, true),
            (HOST_FILES_ERROR_CHARS_MAX + 1, false),
        ] {
            let why = "\u{e9}".repeat(chars);
            assert_eq!(
                place(None, Some(&why)).validate().is_ok(),
                accepted,
                "{chars}"
            );
        }
    }

    #[test]
    fn a_space_names_each_disabled_tool_once() {
        let read = |text: &str| serde_json::from_str::<HostFilesConfig>(text);
        assert_eq!(read("{}").unwrap(), HostFilesConfig::default());
        let all = read(r#"{"disabled":["uv","pnpm","cargo"]}"#).unwrap();
        assert_eq!(all.disabled, HostFilesTool::ALL.into());
        for refused in [
            r#"{"disabled":["uv","uv"]}"#,
            r#"{"disabled":["npm"]}"#,
            r#"{"enabled":["uv"]}"#,
        ] {
            assert!(read(refused).is_err(), "{refused}");
        }
        for tool in HostFilesTool::ALL {
            let shown = serde_json::to_value(tool).unwrap();
            assert_eq!(shown, tool.as_str());
        }
    }
}
