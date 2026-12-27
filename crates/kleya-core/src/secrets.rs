//! Names and variables of secrets that programs on a Node get.
//!
//! No error here repeats what it refuses. Whoever types a secret in the wrong place would
//! otherwise find it on the screen and in every log of the command.

use crate::{
    error::{Error, Result},
    limits::{SECRET_NAME_BYTES_MAX, SECRET_VARIABLE_BYTES_MAX},
    model::primitives::SecretName,
};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

mod packet;

pub use packet::{other_logins, SessionPacket};

/// The one preset whose credential can also be a stored secret.
pub const AGENT_PRESET: &str = "agent";

/// Names with sources and rules of their own.
pub const SESSION_PRESETS: &[&str] = &[
    AGENT_PRESET,
    "aws",
    "azure",
    "cloudflare",
    "gcp",
    "git",
    "github",
];

/// Presets with several values. None of them can get another variable.
const PRESETS_OF_SEVERAL: &[&str] = &["aws", "azure", "git"];

/// Variables of the `agent` preset, each of which is a login. A program gets one of them.
pub const AGENT_VARIABLES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CODEX_API_KEY",
    "OPENAI_API_KEY",
];

/// Variable of a stored `agent` secret, unless the operator names another.
pub const AGENT_VARIABLE_DEFAULT: &str = "CLAUDE_CODE_OAUTH_TOKEN";

const SECRET_ENDINGS: &[&str] = &["TOKEN", "KEY", "SECRET", "PASSWORD"];
const SECRET_FULL_NAMES: &[&str] = &[
    "DATABASE_URL",
    "MONGODB_URI",
    "MYSQL_PWD",
    "POSTGRES_URL",
    "REDIS_URL",
];
/// These control the loader, Git, `jj`, SSH and Kleya itself.
const REFUSED_PREFIXES: &[&str] = &["DYLD_", "GIT_", "JJ_", "KLEYA_", "LD_", "SSH_"];

/// Variables of presets that no other secret can have.
const PRESET_VARIABLES: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AZURE_CLIENT_ID",
    "AZURE_TENANT_ID",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_NAME",
];

fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

/// Whether `name` is a preset, with sources and rules of its own.
#[must_use]
pub fn is_preset(name: &str) -> bool {
    SESSION_PRESETS.contains(&name)
}

/// Whether a packet of credentials may have a value for `variable`.
///
/// Whoever receives a packet does not know the presets in it, so the variables that only they
/// may have are allowed here.
#[must_use]
pub fn is_credential_variable(variable: &str) -> bool {
    PRESET_VARIABLES.contains(&variable) || is_secret_variable(variable)
}

fn is_secret_variable(raw: &str) -> bool {
    let is_word = raw.starts_with(|first: char| first.is_ascii_uppercase())
        && raw
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !is_word || raw.len() > SECRET_VARIABLE_BYTES_MAX {
        return false;
    }
    if REFUSED_PREFIXES.iter().any(|it| raw.starts_with(it)) {
        return false;
    }
    let ends_like_a_secret = SECRET_ENDINGS
        .iter()
        .any(|ending| raw.len() > ending.len() && raw.ends_with(ending));
    ends_like_a_secret || SECRET_FULL_NAMES.contains(&raw)
}

/// Environment variable that has the value of a secret, such as `NPM_TOKEN`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SecretVariable(String);

impl SecretVariable {
    /// Validate the variable of a secret. The error never repeats `raw`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let raw = raw.into();
        if !is_secret_variable(&raw) {
            return Err(invalid(format!(
                "the name of an environment variable belongs there. It has at most \
                 {SECRET_VARIABLE_BYTES_MAX} characters of A-Z, 0-9 and _, begins with a letter, \
                 and ends with TOKEN, KEY, SECRET or PASSWORD after at least one other character, \
                 or is DATABASE_URL, MONGODB_URI, MYSQL_PWD, POSTGRES_URL or REDIS_URL. It does \
                 not begin with DYLD_, GIT_, JJ_, KLEYA_, LD_ or SSH_. What was given is not \
                 repeated: if it was a secret, that is now in the history of the shell"
            )));
        }
        assert!((1..=SECRET_VARIABLE_BYTES_MAX).contains(&raw.len()));
        Ok(Self(raw))
    }

    /// Borrow the name of the variable.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this variable is a login of the `agent` preset.
    #[must_use]
    pub fn is_agent_login(&self) -> bool {
        AGENT_VARIABLES.contains(&self.as_str())
    }
}

impl fmt::Display for SecretVariable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for SecretVariable {
    type Error = Error;
    fn try_from(value: String) -> Result<Self> {
        Self::new(value)
    }
}

impl From<SecretVariable> for String {
    fn from(value: SecretVariable) -> Self {
        value.0
    }
}

/// Refuse `variable` for `name` if the rules of its preset do not allow it.
pub fn check_variable_of(name: &SecretName, variable: &SecretVariable) -> Result<()> {
    if PRESETS_OF_SEVERAL.contains(&name.as_str()) {
        return Err(invalid(format!(
            "{name} has several values, so it cannot get another variable"
        )));
    }
    if name.as_str() == AGENT_PRESET && !variable.is_agent_login() {
        return Err(invalid(format!(
            "agent takes only one of the variables {}. Store another secret under another name",
            AGENT_VARIABLES.join(", ")
        )));
    }
    Ok(())
}

/// One secret for programs, as in `--preset NAME[=VARIABLE]`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PresetUse {
    /// Which secret.
    pub name: SecretName,
    /// Variable for this one use, in place of that of the secret.
    pub variable: Option<SecretVariable>,
}

impl FromStr for PresetUse {
    type Err = Error;

    /// Parse `NAME` or `NAME=VARIABLE`. The error never repeats `raw`.
    fn from_str(raw: &str) -> Result<Self> {
        let (name, variable) = match raw.split_once('=') {
            Some((name, variable)) => (name, Some(variable)),
            None => (raw, None),
        };
        let name = SecretName::new(name)?;
        let variable = variable.map(SecretVariable::new).transpose()?;
        if let Some(variable) = &variable {
            check_variable_of(&name, variable)?;
        }
        assert!(name.as_str().len() <= SECRET_NAME_BYTES_MAX);
        Ok(Self { name, variable })
    }
}

impl fmt::Display for PresetUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.variable {
            Some(variable) => write!(f, "{}={variable}", self.name),
            None => write!(f, "{}", self.name),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const MARKER: &str = "marker-value-0815";

    fn refusal(raw: &str) -> String {
        raw.parse::<PresetUse>().unwrap_err().to_string()
    }

    #[test]
    fn a_variable_looks_like_that_of_a_secret() {
        for good in [
            "NPM_TOKEN",
            "NODE_AUTH_TOKEN",
            "XKEY",
            "X_SECRET",
            "A1PASSWORD",
            "DATABASE_URL",
            "MONGODB_URI",
            "MYSQL_PWD",
            "POSTGRES_URL",
            "REDIS_URL",
            "AWS_SECRET_ACCESS_KEY",
            "GH_TOKEN",
        ] {
            assert!(SecretVariable::new(good).is_ok(), "{good}");
            assert!(is_credential_variable(good), "{good}");
        }
        for bad in [
            "",
            "TOKEN",
            "KEY",
            "SECRET",
            "PASSWORD",
            "npm_TOKEN",
            "1_TOKEN",
            "_TOKEN",
            "NPM-TOKEN",
            "NPM TOKEN",
            "NPM_TOKEN\n",
            "NPM_TOKEN=x",
            "ÄTOKEN",
            "PATH",
            "HOME",
            "NODE_OPTIONS",
            "HTTPS_PROXY",
            "ANTHROPIC_BASE_URL",
            "SENTRY_DSN",
            "DOCKER_AUTH_CONFIG",
            "BASH_ENV",
            "EDITOR",
            "PAGER",
            "LESSOPEN",
            "PYTHONSTARTUP",
            "PYTHONPATH",
            "PERL5OPT",
            "RUBYOPT",
            "JAVA_TOOL_OPTIONS",
            "RUSTC_WRAPPER",
            "MAKEFLAGS",
            "GLIBC_TUNABLES",
            "NPM_CONFIG_REGISTRY",
            "NODE_EXTRA_CA_CERTS",
            "RESTIC_PASSWORD_COMMAND",
            "GIT_SSL_KEY",
            "MY_DATABASE_URL",
            "DATABASE_URL_2",
            "DYLD_X_KEY",
            "GIT_TOKEN",
            "JJ_TOKEN",
            "KLEYA_TOKEN",
            "LD_X_TOKEN",
            "SSH_PRIVATE_KEY",
        ] {
            assert!(SecretVariable::new(bad).is_err(), "{bad:?}");
            assert!(!is_credential_variable(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_variable_has_at_most_128_characters() {
        let of = |length: usize| "X".repeat(length - "TOKEN".len()) + "TOKEN";
        for (length, is_valid) in [(127, true), (128, true), (129, false)] {
            assert_eq!(SecretVariable::new(of(length)).is_ok(), is_valid);
        }
    }

    #[test]
    fn seven_variables_belong_to_presets_alone() {
        assert_eq!(PRESET_VARIABLES.len(), 7);
        for variable in PRESET_VARIABLES {
            assert!(is_credential_variable(variable), "{variable}");
            assert!(SecretVariable::new(*variable).is_err(), "{variable}");
            assert!(refusal(&format!("npm={variable}")).contains("belongs there"));
        }
    }

    #[test]
    fn a_use_is_a_name_and_perhaps_a_variable() {
        for good in ["npm", "npm=NODE_AUTH_TOKEN", "agent=CODEX_API_KEY", "aws"] {
            assert_eq!(good.parse::<PresetUse>().unwrap().to_string(), good);
        }
        for bad in [
            "",
            "=NPM_TOKEN",
            "npm=",
            "Npm",
            "npm=X_TOKEN=Y",
            "a/b",
            "..",
        ] {
            assert!(bad.parse::<PresetUse>().is_err(), "{bad:?}");
        }
        for several in ["aws=X_TOKEN", "azure=X_TOKEN", "git=X_TOKEN"] {
            assert!(refusal(several).contains("several values"), "{several}");
        }
        assert!(refusal("agent=NPM_TOKEN").contains("agent takes only"));
    }

    #[test]
    fn a_name_has_at_most_32_characters() {
        for (length, is_valid) in [(0, false), (1, true), (31, true), (32, true), (33, false)] {
            assert_eq!("a".repeat(length).parse::<PresetUse>().is_ok(), is_valid);
        }
    }

    #[test]
    fn no_refusal_repeats_what_was_typed() {
        let long = MARKER.repeat(9);
        for raw in [
            format!("npm={MARKER}"),
            format!("{MARKER}="),
            format!("{MARKER}!"),
            format!("agent={MARKER}"),
            format!("aws={MARKER}"),
            long,
        ] {
            let text = refusal(&raw);
            assert!(!text.contains("marker") && !text.contains("0815"), "{text}");
        }
        let parsed = serde_json::from_str::<SecretVariable>(&format!("\"{MARKER}\""));
        assert!(!parsed.unwrap_err().to_string().contains("marker"));
        let json = serde_json::to_string(&SecretVariable::new("NPM_TOKEN").unwrap()).unwrap();
        assert_eq!(json, "\"NPM_TOKEN\"");
    }

    #[test]
    fn every_agent_variable_is_that_of_a_secret() {
        for variable in AGENT_VARIABLES {
            assert!(SecretVariable::new(*variable).unwrap().is_agent_login());
        }
        assert!(AGENT_VARIABLES.contains(&AGENT_VARIABLE_DEFAULT));
        assert!(!SecretVariable::new("NPM_TOKEN").unwrap().is_agent_login());
        assert!(SESSION_PRESETS.iter().all(|it| is_preset(it)));
        assert!(!is_preset("npm") && !is_preset("codex"));
    }
}
