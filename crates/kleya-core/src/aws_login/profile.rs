//! Which login the AWS SDK uses for a profile.

/// Profiles that are followed by `source_profile` before the search for a login is given up.
const SOURCE_PROFILES_MAX: usize = 16;

/// The profile in which the credentials of another one begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaseProfile<'a> {
    /// Its name. Nothing says that there is such a profile.
    pub name: &'a str,
    /// Whether the SDK uses its keys, or another source that comes before a login.
    pub is_without_login: bool,
}

/// Whether the environment of this process has keys, which the SDK prefers to every profile.
#[must_use]
pub fn has_environment_keys() -> bool {
    has_keys(|name| std::env::var(name).ok())
}

fn has_keys(variable: impl Fn(&str) -> Option<String>) -> bool {
    let is_set = |name| variable(name).is_some_and(|value| !value.trim().is_empty());
    // The SDK goes on to the profile if one of the two is missing.
    is_set("AWS_ACCESS_KEY_ID") && (is_set("AWS_SECRET_ACCESS_KEY") || is_set("SECRET_ACCESS_KEY"))
}

/// Follow the `source_profile` of the profile `selected`, as the SDK does. `key` gives the value
/// of a key of a profile.
#[must_use]
pub fn base_profile<'a>(
    selected: &'a str,
    key: impl Fn(&str, &str) -> Option<&'a str>,
) -> Option<BaseProfile<'a>> {
    let mut name = selected;
    for step in 0..SOURCE_PROFILES_MAX {
        let has = |field| key(name, field).is_some();
        // The SDK prefers the keys of such a profile to a login that it names too.
        let has_keys = step > 0 && has("aws_access_key_id") && has("aws_secret_access_key");
        let has_token_file = has("web_identity_token_file");
        let source = key(name, "source_profile").filter(|source| *source != name);
        match source {
            Some(source) if has("role_arn") && !has_keys && !has_token_file => name = source,
            _ => {
                let is_without_login = has_keys || has_token_file || has("credential_source");
                return Some(BaseProfile {
                    name,
                    is_without_login,
                });
            }
        }
    }
    None
}

/// A login in a file that the AWS SDK renews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenewedLogin<'a> {
    /// `aws sso login` for the `[sso-session]` with this name.
    Session(&'a str),
    /// `aws login`.
    Console {
        /// The profile that names the login.
        profile: &'a str,
        /// Its `login_session`.
        session: &'a str,
    },
}

/// The login that gives the credentials of the profile `selected`, if the SDK renews it.
#[must_use]
pub fn login_of_profile<'a>(
    selected: &'a str,
    key: impl Fn(&str, &str) -> Option<&'a str>,
) -> Option<RenewedLogin<'a>> {
    let base = base_profile(selected, &key)?;
    if base.is_without_login {
        return None;
    }
    if let Some(session) = key(base.name, "sso_session") {
        return Some(RenewedLogin::Session(session));
    }
    // The SDK prefers this login, which nobody renews.
    if key(base.name, "sso_start_url").is_some() {
        return None;
    }
    let session = key(base.name, "login_session")?;
    let profile = base.name;
    Some(RenewedLogin::Console { profile, session })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Keys = &'static [(&'static str, &'static str)];

    const PROFILES: [(&str, Keys); 17] = [
        ("session", &[("sso_session", "corp")]),
        ("role", &[("role_arn", "r"), ("source_profile", "session")]),
        ("far", &[("role_arn", "r"), ("source_profile", "role")]),
        // Without a role, the source is not used.
        ("alone", &[("source_profile", "session")]),
        (
            "both",
            &[
                ("sso_session", "corp"),
                ("aws_access_key_id", "example-id"),
                ("aws_secret_access_key", "example-key"),
            ],
        ),
        ("keys", &[("role_arn", "r"), ("source_profile", "both")]),
        (
            "half",
            &[("sso_session", "corp"), ("aws_access_key_id", "example-id")],
        ),
        ("halfway", &[("role_arn", "r"), ("source_profile", "half")]),
        (
            "own",
            &[
                ("role_arn", "r"),
                ("source_profile", "own"),
                ("sso_session", "corp"),
            ],
        ),
        (
            "token",
            &[
                ("role_arn", "r"),
                ("source_profile", "session"),
                ("web_identity_token_file", "/f"),
                ("sso_session", "corp"),
            ],
        ),
        ("process", &[("credential_process", "p")]),
        ("console", &[("login_session", "me")]),
        ("deep", &[("role_arn", "r"), ("source_profile", "console")]),
        ("first", &[("login_session", "me"), ("sso_session", "corp")]),
        ("legacy", &[("login_session", "me"), ("sso_start_url", "u")]),
        (
            "signed",
            &[
                ("login_session", "me"),
                ("credential_source", "Environment"),
            ],
        ),
        (
            "machine",
            &[
                ("role_arn", "r"),
                ("credential_source", "Ec2InstanceMetadata"),
                ("sso_session", "corp"),
            ],
        ),
    ];

    fn key(profile: &str, key: &str) -> Option<&'static str> {
        let (_, keys) = PROFILES.iter().find(|(name, _)| *name == profile)?;
        keys.iter().find(|(name, _)| *name == key).map(|(_, v)| *v)
    }

    #[test]
    fn the_login_is_found_as_the_sdk_finds_it() {
        let corp = Some(RenewedLogin::Session("corp"));
        for with in ["session", "role", "far", "both", "halfway", "own", "first"] {
            assert_eq!(login_of_profile(with, key), corp, "{with}");
        }
        let console = Some(RenewedLogin::Console {
            profile: "console",
            session: "me",
        });
        for with in ["console", "deep"] {
            assert_eq!(login_of_profile(with, key), console, "{with}");
        }
        for without in [
            "alone", "keys", "token", "process", "machine", "legacy", "signed", "absent",
        ] {
            assert_eq!(login_of_profile(without, key), None, "{without}");
        }
        assert_eq!(base_profile("far", key).unwrap().name, "session");
        assert_eq!(base_profile("absent", key).unwrap().name, "absent");
    }

    #[test]
    fn keys_of_the_environment_count_only_together() {
        const ID: &str = "AWS_ACCESS_KEY_ID";
        const SECRET: &str = "AWS_SECRET_ACCESS_KEY";
        let with = |set: &[(&str, &str)]| {
            has_keys(|name| {
                let found = set.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| (*value).to_owned())
            })
        };
        assert!(with(&[(ID, "example-id"), (SECRET, "example-key")]));
        assert!(with(&[
            (ID, "example-id"),
            ("SECRET_ACCESS_KEY", "example-key")
        ]));
        for without in [
            &[][..],
            &[(ID, "example-id")],
            &[(SECRET, "example-key")],
            &[(ID, "example-id"), (SECRET, " ")],
            &[(ID, ""), (SECRET, "example-key")],
        ] {
            assert!(!with(without), "{without:?}");
        }
    }

    #[test]
    fn a_chain_is_followed_up_to_its_limit() {
        const NAMES: [&str; SOURCE_PROFILES_MAX + 1] = [
            "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15",
            "16",
        ];
        let chain = |profile: &str, key: &str| {
            let at = NAMES.iter().position(|name| *name == profile)?;
            match key {
                "role_arn" if at + 1 < NAMES.len() => Some("r"),
                "source_profile" => NAMES.get(at + 1).copied(),
                "sso_session" if at + 1 == NAMES.len() => Some("corp"),
                _ => None,
            }
        };
        assert_eq!(
            login_of_profile("1", chain),
            Some(RenewedLogin::Session("corp"))
        );
        assert_eq!(login_of_profile("0", chain), None);
        // And one that never ends.
        let ring = |profile: &str, key: &str| match (profile, key) {
            (_, "role_arn") => Some("r"),
            ("a", "source_profile") => Some("b"),
            ("b", "source_profile") => Some("a"),
            _ => None,
        };
        assert_eq!(base_profile("a", ring), None);
    }
}
