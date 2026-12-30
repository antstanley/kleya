//! Resolve once. Bind public consent to the exact grant before delivery.
use super::{
    allowed, fingerprint, invalid, io, now, parse, source, stores, tool, Error, Grant, Identity,
    Result,
};
use crate::output;
use kleya_core::{
    aws_login::DAMAGED,
    sources::{Provider as P, SessionSource},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

type Fields = BTreeMap<String, String>;

/// Fields of the author that the operator is asked about.
pub(super) struct Git(pub(super) Vec<(String, String)>);

impl Git {
    fn read() -> Result<Self> {
        let mut fields = vec![];
        for (key, suffix) in [("user.name", "NAME"), ("user.email", "EMAIL")] {
            let value = match global_git_setting(key) {
                Ok(v) => v,
                Err(Error::ConfigInvalid { .. }) => continue,
                Err(e) => return Err(e),
            };
            if value.trim().is_empty() || value.chars().any(char::is_control) || value.len() > 256 {
                return Err(denied());
            }
            for role in ["AUTHOR", "COMMITTER"] {
                fields.push((format!("GIT_{role}_{suffix}"), value.clone()));
            }
        }
        if fields.is_empty() {
            return Err(denied());
        }
        Ok(Self(fields))
    }
}

/// Read `key` from the global Git settings of the user. `ConfigInvalid` if it is not set.
///
/// With `--global`, Git follows `include` and `includeIf` only if it is told to.
pub(super) fn global_git_setting(key: &str) -> Result<String> {
    let args = ["config", "--global", "--includes", "--get", key];
    tool::text(tool::local("git", &args))
}

enum Backend<'a> {
    External(PathBuf),
    Builtin(P, &'a str, Option<&'a str>),
}

pub(super) struct Choice<'a> {
    pub(super) preset: &'a str,
    backend: Backend<'a>,
}

fn denied() -> Error {
    invalid("authorization unavailable")
}

impl<'a> Choice<'a> {
    pub(super) fn resolve(
        preset: &'a str,
        external: Option<PathBuf>,
        binding: Option<&'a SessionSource>,
    ) -> Result<Self> {
        let backend = match (external, binding, preset) {
            (Some(path), _, _) if path.is_absolute() => Backend::External(path),
            (Some(_), _, _) => {
                return Err(invalid(
                    "set KLEYA_SESSION_PROVIDER to a trusted absolute path",
                ))
            }
            (_, Some(b), _) => Backend::Builtin(b.provider, &b.selector, Some(&b.identity)),
            (_, _, "git") => Backend::Builtin(P::SshAgent, "current", None),
            (_, _, "github") => Backend::Builtin(P::Gh, "github.com", None),
            _ => {
                return Err(invalid(&format!(
                    "configure credentials.{preset}, install kleya-auth-{preset}, or set KLEYA_SESSION_PROVIDER"
                )))
            }
        };
        Ok(Self { preset, backend })
    }

    pub(super) fn is_external(&self) -> bool {
        matches!(self.backend, Backend::External(_))
    }

    pub(super) fn name(&self) -> &'static str {
        match self.backend {
            Backend::External(_) => "external",
            Backend::Builtin(provider, ..) => provider.name(),
        }
    }

    pub(super) fn diagnostic(&self, e: Error) -> Error {
        let context = format!("{} via {}", self.preset, self.name());
        match e {
            Error::Io(_) => io(&format!(
                "{context}: check helper installation and transport"
            )),
            Error::UserAborted => e,
            // Its words are of `kleya-core`, and name a file and a command.
            Error::ConfigInvalid { reason } if reason.starts_with(DAMAGED) => {
                invalid(&format!("{context}: {reason}"))
            }
            _ => invalid(&format!(
                "{context}: check source, sign-in, identity and expiration"
            )),
        }
    }

    pub(super) fn describe(&self) -> Result<(Identity, Git)> {
        let empty = Git(vec![]);
        let (identity, git) = match &self.backend {
            Backend::External(path) => return Ok((source(path, "describe", self.preset)?, empty)),
            Backend::Builtin(P::SshAgent, _, expected) => {
                let key = fingerprint()?;
                if expected.is_some_and(|e| e != key) {
                    return Err(denied());
                }
                (key, Git::read()?)
            }
            Backend::Builtin(_, _, Some(identity)) => ((*identity).to_owned(), empty),
            Backend::Builtin(P::Gh, "github.com", None) => (unique_login()?, empty),
            Backend::Builtin(_, _, None) => return Err(denied()),
        };
        Ok((
            Identity {
                identity,
                verified: true,
            },
            git,
        ))
    }

    pub(super) fn issue(&self, identity: &str, git: Fields) -> Result<Grant> {
        let Backend::Builtin(provider, selector, _) = self.backend else {
            let Backend::External(ref path) = self.backend else {
                return Err(denied());
            };
            return source(path, "issue", self.preset);
        };
        let grant = match provider {
            P::SshAgent => Grant {
                identity: identity.into(),
                expires: now()?.as_secs() + 900,
                verified: true,
                values: git,
            },
            P::AwsSso | P::Credsd => aws(provider, selector, identity)?,
            P::Gh => github(selector, identity)?,
            P::Gcloud => google(selector)?,
            _ => stores::issue(provider, selector, self.preset, identity)?,
        };
        if !allowed(self.preset, &grant)
            || grant.identity != identity
            || !grant.verified
            || grant.expires <= now()?.as_secs()
        {
            return Err(denied());
        }
        if self.preset == "aws" {
            let expiry = UNIX_EPOCH
                .checked_add(Duration::from_secs(grant.expires))
                .ok_or_else(denied)?;
            tool::run(kleya_auth_aws::verify(
                &grant.values["AWS_ACCESS_KEY_ID"],
                &grant.values["AWS_SECRET_ACCESS_KEY"],
                &grant.values["AWS_SESSION_TOKEN"],
                expiry,
                identity,
            ))?;
        }
        Ok(grant)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Process {
    version: u8,
    access_key_id: String,
    secret_access_key: String,
    session_token: String,
    expiration: String,
}

fn expiry(s: &str) -> Result<u64> {
    let time = OffsetDateTime::parse(s, &Rfc3339).map_err(|_| denied())?;
    u64::try_from(time.unix_timestamp()).map_err(|_| denied())
}

fn aws(provider: P, selector: &str, identity: &str) -> Result<Grant> {
    let (id, secret, token, expires) = if provider == P::Credsd {
        let raw = tool::capture(
            tool::local(
                "creds",
                &[
                    "get",
                    "--credential",
                    selector,
                    "--format",
                    "credential-process",
                ],
            ),
            &[],
        )?;
        let p: Process = parse(&raw)?;
        if p.version != 1 {
            return Err(denied());
        }
        (
            p.access_key_id,
            p.secret_access_key,
            p.session_token,
            expiry(&p.expiration)?,
        )
    } else {
        let c = tool::run(kleya_auth_aws::sso(selector, |repaired| {
            output::hint(repaired);
        }))?;
        (
            c.access_key_id().into(),
            c.secret_access_key().into(),
            c.session_token().ok_or_else(denied)?.into(),
            c.expiry()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .ok_or_else(denied)?
                .as_secs(),
        )
    };
    Ok(Grant {
        identity: identity.into(),
        expires,
        verified: true,
        values: Fields::from([
            ("AWS_ACCESS_KEY_ID".into(), id),
            ("AWS_SECRET_ACCESS_KEY".into(), secret),
            ("AWS_SESSION_TOKEN".into(), token),
        ]),
    })
}

fn unique_login() -> Result<String> {
    #[derive(Deserialize)]
    struct Index {
        #[serde(rename = "github.com")]
        github: Host,
    }
    #[derive(Deserialize)]
    struct Host {
        #[serde(deserialize_with = "kleya_core::sources::unique_map")]
        users: BTreeMap<String, Option<Account>>,
        user: String,
        #[serde(flatten)]
        account: Account,
    }
    #[derive(Deserialize)]
    struct Account {
        oauth_token: Option<serde::de::IgnoredAny>,
        refresh_token: Option<serde::de::IgnoredAny>,
    }
    impl Account {
        fn inline_credentials(&self) -> bool {
            self.oauth_token.is_some() || self.refresh_token.is_some()
        }
    }
    let dir = std::env::var_os("GH_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(|v| Path::new(&v).join("gh")))
        .map_or_else(|| stores::home().map(|p| p.join(".config/gh")), Ok)?;
    if !dir.is_absolute() {
        return Err(denied());
    }
    let data = stores::read(&dir.join("hosts.yml"))?;
    let hosts: Index = serde_saphyr::from_str(std::str::from_utf8(&data).map_err(|_| denied())?)
        .map_err(|_| denied())?;
    let h = hosts.github;
    if h.account.inline_credentials()
        || h.users.len() != 1
        || !h.users.contains_key(&h.user)
        || h.users.values().flatten().any(Account::inline_credentials)
        || !kleya_core::sources::valid_identity("github", &h.user)
    {
        return Err(denied());
    }
    Ok(h.user)
}

fn bearer(s: &str) -> Result<()> {
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
    {
        return Err(denied());
    }
    Ok(())
}

fn github(host: &str, login: &str) -> Result<Grant> {
    let token = tool::text(tool::local(
        "gh",
        &[
            "auth",
            "token",
            "--no-refresh",
            "--hostname",
            host,
            "--user",
            login,
        ],
    ))?;
    bearer(&token)?;
    let url = if host == "github.com" {
        "https://api.github.com/user".into()
    } else {
        format!("https://{host}/api/v3/user")
    };
    let data = tool::capture(
        tool::local(
            "curl",
            &[
                "-q",
                "-fsS",
                "--proto",
                "=https",
                "--suppress-connect-headers",
                "-i",
                "-H",
                "@-",
                &url,
            ],
        ),
        format!("Authorization: Bearer {token}\n").as_bytes(),
    )?;
    github_response(&data, token, login)
}

fn github_response(data: &[u8], token: String, login: &str) -> Result<Grant> {
    #[derive(Deserialize)]
    struct User {
        login: String,
    }
    let (headers, body) = std::str::from_utf8(data)
        .map_err(|_| denied())?
        .split_once("\r\n\r\n")
        .ok_or_else(denied)?;
    if headers.split_whitespace().nth(1) != Some("200") {
        return Err(denied());
    }
    let info: User = parse(body.as_bytes())?;
    if info.login != login {
        return Err(denied());
    }
    let mut dates = headers
        .lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.eq_ignore_ascii_case("github-authentication-token-expiration"));
    let header_value = dates.next().ok_or_else(denied)?.1.trim();
    if dates.next().is_some() {
        return Err(denied());
    }
    let expires = expiry(&header_value.replace(" UTC", "Z").replace(' ', "T"))?;
    Ok(Grant {
        identity: info.login,
        verified: true,
        expires,
        values: Fields::from([("GH_TOKEN".into(), token)]),
    })
}

fn google(account: &str) -> Result<Grant> {
    #[derive(Deserialize)]
    struct Info {
        email: String,
        exp: String,
        email_verified: String,
    }
    let token = tool::text(tool::local(
        "gcloud",
        &["auth", "print-access-token", account, "--quiet"],
    ))?;
    bearer(&token)?;
    let data = tool::capture(
        tool::local(
            "curl",
            &[
                "-q",
                "-fsS",
                "--proto",
                "=https",
                "--get",
                "--data-urlencode",
                "access_token@-",
                "https://oauth2.googleapis.com/tokeninfo",
            ],
        ),
        token.as_bytes(),
    )?;
    let info: Info = parse(&data)?;
    if info.email != account || info.email_verified != "true" {
        return Err(denied());
    }
    Ok(Grant {
        identity: info.email,
        verified: true,
        expires: info.exp.parse().map_err(|_| denied())?,
        values: Fields::from([("CLOUDSDK_AUTH_ACCESS_TOKEN".into(), token)]),
    })
}

#[cfg(test)]
#[test]
fn github_requires_one_authoritative_expiry_and_exact_login() {
    let expiry = "GitHub-Authentication-Token-Expiration: 2100-01-01 00:00:00 UTC\r\n";
    let response = format!("HTTP/2 200 OK\r\n{expiry}\r\n{{\"login\":\"alice\"}}");
    for bad in [
        response.replace("alice", "bob"),
        response.replace(expiry, ""),
        response.replace(expiry, &expiry.repeat(2)),
        response.replace("200", "302"),
    ] {
        assert!(github_response(bad.as_bytes(), "synthetic".into(), "alice").is_err());
    }
}

#[cfg(test)]
#[test]
fn of_the_reasons_of_a_provider_only_a_damaged_login_is_passed_on() {
    let backend = Backend::Builtin(P::AwsSso, "dev", Some("111122223333/Dev"));
    let choice = Choice {
        preset: "aws",
        backend,
    };
    let said = |reason: &str| choice.diagnostic(invalid(reason)).to_string();
    let damaged = format!("{DAMAGED}; run `aws sso login --sso-session corp`, which replaces /f");
    assert!(said(&damaged).ends_with(&format!("aws via aws-sso: {damaged}")));
    for other in ["a secret", &format!("a secret, {DAMAGED}")] {
        assert!(!said(other).contains("a secret"), "{other}");
        assert!(said(other).contains("check source, sign-in"), "{other}");
    }
}
