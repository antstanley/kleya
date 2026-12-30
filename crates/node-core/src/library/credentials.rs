//! Values of the credentials of a Library, on their way into the memory of a Node.
//!
//! `kleya` makes a [`LibraryPacket`] and `kleya-noded` keeps it. Both check it with
//! [`LibraryPacket::check`]. No error here repeats a value, or a variable that is not known,
//! because either can be the secret.

use super::{
    limits::LIBRARY_CREDENTIAL_VALUES_MAX, CredentialPlace, Library, LibraryVariable,
    ServerCredential,
};
use crate::config_invalid;
use kleya_core::{sources::unique_map, Result};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeMap, fmt};
use zeroize::{Zeroize as _, Zeroizing};

/// What comes before a token in the header `Authorization`.
const BEARER: &str = "Bearer ";
/// `OpenCode` 1 puts a header into the text of its JSON before it reads that, and Claude Code
/// expands `${NAME}` in it once more.
const REFUSED_IN_HEADERS: [char; 4] = ['"', '\\', '$', '{'];

/// Values for the servers of one Library, and when they end. Wiped when it is dropped.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryPacket {
    /// Unix time in seconds from which on the values are not used.
    pub expires: u64,
    /// Value of each variable.
    #[serde(deserialize_with = "unique_values")]
    pub values: BTreeMap<LibraryVariable, String>,
}

/// Refuse a variable that is there twice.
fn unique_values<'de, D: Deserializer<'de>>(
    from: D,
) -> std::result::Result<BTreeMap<LibraryVariable, String>, D::Error> {
    // As text first, because the error for a name repeats it.
    let values: BTreeMap<String, Zeroizing<String>> = unique_map(from)?;
    let known = |(name, value): (String, Zeroizing<String>)| {
        let name = LibraryVariable::new(name)
            .map_err(|_| serde::de::Error::custom("not a variable of a Library"))?;
        Ok((name, value))
    };
    // All names first: a value that is not in the packet yet is wiped if one is refused.
    let values: Vec<(LibraryVariable, Zeroizing<String>)> = values
        .into_iter()
        .map(known)
        .collect::<std::result::Result<_, D::Error>>(
    )?;
    let taken = values.into_iter();
    Ok(taken
        .map(|(name, mut value)| (name, std::mem::take(&mut *value)))
        .collect())
}

impl fmt::Debug for LibraryPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The variables, and none of their values.
        f.debug_struct("LibraryPacket")
            .field("expires", &self.expires)
            .field("variables", &self.values.keys())
            .finish_non_exhaustive()
    }
}

impl Drop for LibraryPacket {
    fn drop(&mut self) {
        for value in self.values.values_mut() {
            value.zeroize();
        }
        self.values.clear();
    }
}

impl LibraryPacket {
    /// Refuse a packet that is not for the servers of `library`, or has ended at the Unix time
    /// `now`.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for the first rule that is broken.
    pub fn check(&self, library: &Library, now: u64) -> Result<()> {
        if self.values.is_empty() {
            return Err(config_invalid("the packet has no credential"));
        }
        if self.values.len() > LIBRARY_CREDENTIAL_VALUES_MAX {
            return Err(config_invalid("the packet has too many credentials"));
        }
        let mut known = 0;
        for (name, entry) in &library.index().servers {
            for credential in entry.server.credentials(name)? {
                if let Some(value) = self.values.get(&credential.variable) {
                    credential.check(value).map_err(|error| {
                        config_invalid(format!("the server '{name}': {}", reason(&error)))
                    })?;
                    known += 1;
                }
            }
        }
        // No two credentials of a Library have the same variable.
        debug_assert!(known <= self.values.len());
        if known < self.values.len() {
            return Err(config_invalid(
                "the packet has a variable that no server of the Library reads",
            ));
        }
        if self.expires <= now {
            return Err(config_invalid("the credentials have ended"));
        }
        Ok(())
    }
}

fn reason(error: &kleya_core::Error) -> String {
    match error {
        kleya_core::Error::ConfigInvalid { reason } => reason.clone(),
        other => other.to_string(),
    }
}

impl ServerCredential<'_> {
    /// The value of the variable for `secret`, such as `Bearer <secret>`.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if this server cannot get it. The error does
    /// not repeat it.
    pub fn value_for(&self, secret: &str) -> Result<Zeroizing<String>> {
        let prefix = match self.place {
            CredentialPlace::Bearer => BEARER,
            CredentialPlace::Header | CredentialPlace::Variable => "",
        };
        // With all its room at the start, because growing leaves copies behind.
        let mut value = Zeroizing::new(String::with_capacity(prefix.len() + secret.len()));
        value.push_str(prefix);
        value.push_str(secret);
        self.check(&value)?;
        Ok(value)
    }

    fn check(&self, value: &str) -> Result<()> {
        let refused = |what: &str| {
            Err(config_invalid(format!(
                "the credential for '{}' {what}",
                self.name
            )))
        };
        let secret = match self.place {
            CredentialPlace::Bearer => value.strip_prefix(BEARER),
            CredentialPlace::Header | CredentialPlace::Variable => Some(value),
        };
        let Some(secret) = secret else {
            return refused("does not begin with 'Bearer '");
        };
        if secret.trim().is_empty() {
            return refused("is empty");
        }
        if value.chars().any(char::is_control) {
            return refused("has a control character");
        }
        if self.place != CredentialPlace::Variable && value.contains(REFUSED_IN_HEADERS) {
            return refused(
                "has a \", \\, $ or {, which some harnesses do not pass on unchanged in a header. \
                 Use a server with a command, which gets it in env",
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::library::{assemble, LibrarySources};

    const MARKER: &str = "marker-value-0815";
    const DOCS: &str = "KLEYA_MCP_DOCS__AUTHORIZATION";
    const KEY: &str = "KLEYA_MCP_DOCS__X_API_KEY";
    const TOKEN: &str = "KLEYA_MCP_ISSUES__ISSUES_TOKEN";

    fn library() -> Library {
        let manifest = serde_json::json!({
            "version": 1, "name": "team", "harnesses": ["codex"],
            "mcp": {
                "docs": {
                    "url": "https://example.com/docs",
                    "headers": {"X-Api-Key": {"credential": "docs"}},
                    "bearer": {"credential": "docs"},
                },
                "issues": {"command": "sh", "env": {"ISSUES_TOKEN": {"credential": "github"}}},
            },
        });
        let manifest = serde_json::from_value(manifest).unwrap();
        assemble(&manifest, LibrarySources::default()).unwrap().0
    }

    fn packet(values: &[(&str, &str)]) -> LibraryPacket {
        let values = values.iter().map(|(name, value)| {
            let name = LibraryVariable::new(*name).unwrap();
            (name, (*value).to_owned())
        });
        LibraryPacket {
            expires: 100,
            values: values.collect(),
        }
    }

    #[test]
    fn a_packet_is_for_the_servers_of_one_library() {
        let library = library();
        let bearer = format!("Bearer {MARKER}");
        let all = [(DOCS, bearer.as_str()), (KEY, MARKER), (TOKEN, MARKER)];
        assert!(packet(&all).check(&library, 1).is_ok());
        for (now, is_valid) in [(99, true), (100, false), (101, false)] {
            assert_eq!(packet(&all).check(&library, now).is_ok(), is_valid);
        }
        for (values, expected) in [
            (vec![], "no credential"),
            (vec![(DOCS, MARKER)], "does not begin with 'Bearer '"),
            (vec![(DOCS, "Bearer ")], "is empty"),
            (vec![(TOKEN, " ")], "is empty"),
            (
                vec![(TOKEN, MARKER), ("KLEYA_MCP_OTHER__TOKEN", MARKER)],
                "no server of the Library reads",
            ),
        ] {
            let refused = packet(&values).check(&library, 1).unwrap_err().to_string();
            assert!(refused.contains(expected), "{refused}");
            assert!(!refused.contains("marker") && !refused.contains("OTHER"));
        }
    }

    #[test]
    fn a_packet_has_at_most_the_credentials_of_a_full_library() {
        let env = (0..LIBRARY_CREDENTIAL_VALUES_MAX).map(|n| {
            (
                format!("T{n}_TOKEN"),
                serde_json::json!({"credential": "docs"}),
            )
        });
        let env: serde_json::Map<_, _> = env.collect();
        let manifest = serde_json::json!({
            "version": 1, "name": "team", "harnesses": ["codex"],
            "mcp": {"a": {"command": "sh", "env": env}},
        });
        let manifest = serde_json::from_value(manifest).unwrap();
        let library = assemble(&manifest, LibrarySources::default()).unwrap().0;
        for (count, refused) in [
            (LIBRARY_CREDENTIAL_VALUES_MAX - 1, None),
            (LIBRARY_CREDENTIAL_VALUES_MAX, None),
            (LIBRARY_CREDENTIAL_VALUES_MAX + 1, Some("too many")),
        ] {
            let names: Vec<_> = (0..count)
                .map(|n| format!("KLEYA_MCP_A__T{n}_TOKEN"))
                .collect();
            let values: Vec<_> = names.iter().map(|it| (it.as_str(), MARKER)).collect();
            let outcome = packet(&values)
                .check(&library, 1)
                .map_err(|e| e.to_string());
            match refused {
                None => assert_eq!(outcome, Ok(()), "{count}"),
                Some(why) => assert!(outcome.unwrap_err().contains(why), "{count}"),
            }
        }
    }

    #[test]
    fn a_header_has_no_character_that_a_harness_would_expand() {
        let library = library();
        for text in ["\"", "\\", "$", "{"] {
            let value = format!("{MARKER}{text}");
            assert!(packet(&[(TOKEN, &value)]).check(&library, 1).is_ok());
            for (name, value) in [(KEY, value.clone()), (DOCS, format!("Bearer {value}"))] {
                let refused = packet(&[(name, &value)]).check(&library, 1).unwrap_err();
                let refused = refused.to_string();
                assert!(refused.contains("the server 'docs'"), "{refused}");
                assert!(!refused.contains("marker"), "{refused}");
            }
        }
        for text in ["\n", "\0", "\u{7f}", "\u{9b}"] {
            for name in [TOKEN, KEY] {
                let refused = packet(&[(name, &format!("{MARKER}{text}"))]);
                let refused = refused.check(&library, 1).unwrap_err().to_string();
                assert!(refused.contains("control character"), "{refused}");
            }
        }
    }

    #[test]
    fn a_bearer_gets_its_scheme_and_other_values_stay_as_they_are() {
        let library = library();
        for (server, name, expected) in [
            ("docs", "Authorization", format!("Bearer {MARKER}")),
            ("docs", "X-Api-Key", MARKER.to_owned()),
            ("issues", "ISSUES_TOKEN", MARKER.to_owned()),
        ] {
            let mut servers = library.index().servers.iter();
            let (server, entry) = servers.find(|(it, _)| it.as_str() == server).unwrap();
            let credentials = entry.server.credentials(server).unwrap();
            let credential = credentials.iter().find(|it| it.name == name).unwrap();
            assert_eq!(*credential.value_for(MARKER).unwrap(), expected);
            assert!(credential.value_for("").is_err());
        }
    }

    #[test]
    fn neither_debug_output_nor_an_error_has_a_value() {
        let shown = format!("{:?}", packet(&[(TOKEN, MARKER)]));
        assert!(
            shown.contains(TOKEN) && !shown.contains("marker"),
            "{shown}"
        );
        for bad in [
            format!(r#"{{"expires":1,"values":{{"{MARKER}":"x"}}}}"#),
            format!(r#"{{"expires":1,"values":{{"{TOKEN}":"{MARKER}","{TOKEN}":"x"}}}}"#),
        ] {
            let error = serde_json::from_str::<LibraryPacket>(&bad).unwrap_err();
            assert!(!error.to_string().contains("marker"), "{error}");
        }
    }
}
