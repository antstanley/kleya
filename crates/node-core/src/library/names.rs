//! Validated names of a Library.

use super::limits::{
    LIBRARY_ENV_NAME_BYTES_MAX, LIBRARY_HEADER_NAME_BYTES_MAX, LIBRARY_LABEL_BYTES_MAX,
    LIBRARY_SERVER_NAME_BYTES_MAX, LIBRARY_SKILL_NAME_BYTES_MAX, LIBRARY_VARIABLE_BYTES_MAX,
};
use crate::config_invalid;
use kleya_core::{model::primitives::LIBRARY_RESERVED_NAME, sources::is_mcp_preset, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Coding harnesses that a Library can configure, in the order of their names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HarnessId {
    /// Antigravity CLI.
    Antigravity,
    /// Claude Code.
    ClaudeCode,
    /// Codex.
    Codex,
    /// Grok Build.
    Grok,
    /// `OpenCode`.
    Opencode,
}

impl HarnessId {
    /// Every supported harness, in the order of the names.
    pub const ALL: [Self; 5] = [
        Self::Antigravity,
        Self::ClaudeCode,
        Self::Codex,
        Self::Grok,
        Self::Opencode,
    ];

    /// The name in a manifest.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Opencode => "opencode",
        }
    }
}

impl fmt::Display for HarnessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Define a name: a string that one function accepts.
macro_rules! name {
    ($(#[$doc:meta])* $name:ident, $what:literal, $valid:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Validate the name.
            ///
            /// # Errors
            ///
            /// Returns [`kleya_core::Error::ConfigInvalid`] if `raw` breaks the pattern.
            pub fn new(raw: impl Into<String>) -> Result<Self> {
                let raw = raw.into();
                let valid: fn(&str) -> bool = $valid;
                if !valid(&raw) {
                    return Err(config_invalid(format!("'{raw}' is not a valid {}", $what)));
                }
                debug_assert!(raw.is_ascii() && !raw.is_empty());
                Ok(Self(raw))
            }

            /// Borrow the validated name.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl TryFrom<String> for $name {
            type Error = kleya_core::Error;
            fn try_from(raw: String) -> Result<Self> {
                Self::new(raw)
            }
        }

        impl From<$name> for String {
            fn from(name: $name) -> Self {
                name.0
            }
        }
    };
}

name!(
    /// Name of a skill (`^[a-z0-9]+(-[a-z0-9]+)*$`, at most 64 bytes, not `kleya-library`).
    SkillName,
    "skill name (a-z, 0-9 and single inner hyphens, at most 64)",
    |raw| segments(raw, LIBRARY_SKILL_NAME_BYTES_MAX, "-", is_lower)
        && raw != LIBRARY_RESERVED_NAME
);
name!(
    /// Name of an MCP server (`^[a-z][a-z0-9]*(-[a-z0-9]+)*$`, at most 32 bytes, not
    /// `kleya-library`).
    LibraryServerName,
    "server name (a-z, 0-9 and single inner hyphens, a letter first, at most 32)",
    |raw| raw.starts_with(|c: char| c.is_ascii_lowercase())
        && segments(raw, LIBRARY_SERVER_NAME_BYTES_MAX, "-", is_lower)
        && raw != LIBRARY_RESERVED_NAME
);
name!(
    /// Key of a skill or plugin entry (`^[a-z][a-z0-9-]{0,63}$`).
    LibraryLabel,
    "label (a-z, 0-9 and hyphens, a letter first, at most 64)",
    |raw| raw.starts_with(|c: char| c.is_ascii_lowercase())
        && raw.len() <= LIBRARY_LABEL_BYTES_MAX
        && raw.bytes().all(|b| is_lower(b) || b == b'-')
);
name!(
    /// Name of an environment variable (`^[A-Za-z_][A-Za-z0-9_]*$`, at most 128 bytes).
    EnvName,
    "environment variable (letters, digits and _, no digit first, at most 128)",
    |raw| raw.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && raw.len() <= LIBRARY_ENV_NAME_BYTES_MAX
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
);
name!(
    /// Name of an HTTP header (`^[A-Za-z0-9]+([-_][A-Za-z0-9]+)*$`, at most 64 bytes).
    HeaderName,
    "header name (letters, digits and single inner - or _, at most 64)",
    |raw| segments(raw, LIBRARY_HEADER_NAME_BYTES_MAX, "-_", |b| b
        .is_ascii_alphanumeric())
);
name!(
    /// Variable on a Node that holds a credential (`^KLEYA_MCP_[A-Z0-9_]+$`, at most 180 bytes).
    LibraryVariable,
    "variable of a Library",
    |raw| raw.len() <= LIBRARY_VARIABLE_BYTES_MAX
        && raw.strip_prefix("KLEYA_MCP_").is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
);
name!(
    /// Session preset that can hold a credential of an MCP server.
    CredentialPreset,
    "credential (github, aws, gcp, azure, cloudflare or mcp-<name>)",
    |raw| matches!(raw, "github" | "aws" | "gcp" | "azure" | "cloudflare") || is_mcp_preset(raw)
);

impl LibraryVariable {
    /// The variable for the environment variable or header `name` of `server`.
    ///
    /// Different servers never share one, because the name of a server has no `_` and no `--`.
    ///
    /// # Errors
    ///
    /// Never for valid names, whose lengths the limits bound.
    pub fn of(server: &LibraryServerName, name: &str) -> Result<Self> {
        let part = |text: &str| text.to_ascii_uppercase().replace('-', "_");
        Self::new(format!(
            "KLEYA_MCP_{}__{}",
            part(server.as_str()),
            part(name)
        ))
    }
}

const fn is_lower(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

/// Whether `raw` consists of nonempty parts of `allowed` bytes between single `separators`.
fn segments(raw: &str, max: usize, separators: &str, allowed: fn(u8) -> bool) -> bool {
    assert!(max > 0 && !separators.is_empty());
    raw.len() <= max
        && raw
            .split(|c| separators.contains(c))
            .all(|part| !part.is_empty() && part.bytes().all(allowed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(accepts: fn(&str) -> bool, max: usize, good: &[&str], bad: &[&str]) {
        for length in [1, max - 1, max] {
            assert!(accepts(&"a".repeat(length)), "{length}");
        }
        assert!(!accepts(&"a".repeat(max + 1)), "{}", max + 1);
        for raw in good {
            assert!(accepts(raw), "{raw:?} is refused");
        }
        for raw in ["", " a", "a ", "a\n", "a/b", "a.b", "ä", "a\0"]
            .iter()
            .chain(bad)
        {
            assert!(!accepts(raw), "{raw:?} is accepted");
        }
    }

    #[test]
    fn names_enforce_their_patterns_and_bounds() {
        let reserved = LIBRARY_RESERVED_NAME;
        let hyphens = ["-a", "a-", "a--b", "a_b", "A", reserved];
        check(
            |r| SkillName::new(r).is_ok(),
            64,
            &["1a", "a-b-1"],
            &hyphens,
        );
        let digit = ["-a", "a-", "a--b", "a_b", "A", "1a", reserved];
        check(
            |r| LibraryServerName::new(r).is_ok(),
            32,
            &["a-1", "a1-b"],
            &digit,
        );
        let label = ["-a", "1a", "A", "a_b"];
        check(
            |r| LibraryLabel::new(r).is_ok(),
            64,
            &["a--b", "a-", reserved],
            &label,
        );
        check(
            |r| EnvName::new(r).is_ok(),
            128,
            &["_", "A_1", "a__b"],
            &["1A", "A-B", "$A"],
        );
        let header = ["-A", "A-", "A--B", "A:", "A-_B"];
        check(
            |r| HeaderName::new(r).is_ok(),
            64,
            &["X-Api_Key", "1"],
            &header,
        );
    }

    #[test]
    fn credentials_name_a_preset_that_a_library_can_use() {
        for good in ["github", "aws", "gcp", "azure", "cloudflare", "mcp-docs"] {
            CredentialPreset::new(good).unwrap();
        }
        for bad in ["", "git", "agent", "mcp", "mcp-", "docs", "GITHUB"] {
            assert!(CredentialPreset::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn variables_have_a_prefix_and_hold_the_longest_names() {
        let server = LibraryServerName::new("my-docs").unwrap();
        let variable = LibraryVariable::of(&server, "X-Api-key").unwrap();
        assert_eq!(variable.as_str(), "KLEYA_MCP_MY_DOCS__X_API_KEY");
        let longest = LibraryServerName::new("a".repeat(32)).unwrap();
        LibraryVariable::of(&longest, &"b".repeat(128)).unwrap();
        for length in [179, 180] {
            LibraryVariable::new(format!("KLEYA_MCP_{}", "A".repeat(length - 10))).unwrap();
        }
        let long = format!("KLEYA_MCP_{}", "A".repeat(171));
        for bad in [
            "",
            "KLEYA_MCP_",
            "PATH",
            "KLEYA_MCP_a",
            "KLEYA_MCP_A-B",
            &long,
        ] {
            assert!(LibraryVariable::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn harnesses_sort_like_their_names() {
        let names = HarnessId::ALL.map(HarnessId::as_str);
        assert!(names.is_sorted());
        for id in HarnessId::ALL {
            assert_eq!(serde_json::to_value(id).unwrap(), id.as_str());
            assert_eq!(id.to_string(), id.as_str());
        }
        assert!(serde_json::from_str::<HarnessId>("\"cursor\"").is_err());
    }
}
