//! Where the credentials for the store come from, and why there are none.
//!
//! The error of the SDK is only `dispatch failure` for a login that has expired, for one that was
//! never made, and for a network that is down.

use crate::config::S3StoreConfig;
use aws_config::profile::{self, ProfileSet};
use aws_credential_types::{
    provider::{
        error::CredentialsError, future, ProvideCredentials, Result as Provided,
        SharedCredentialsProvider,
    },
    Credentials,
};
use aws_runtime::env_config::file::EnvConfigFiles;
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_types::os_shim_internal::{Env, Fs};
use kleya_core::{
    aws_login::{base_profile, has_environment_keys, DamagedLogin, LoginError, LoginFile},
    util::shell_word,
};
use space_core::store_access::StoreBarrier;
use std::error::Error;

/// What the SDK and AWS say if a login or a session has ended. The types of these errors are
/// private to the SDK, or belong to the client of another service.
const EXPIRED: [&str; 6] = [
    // `GetRoleCredentials` of IAM Identity Center.
    "UnauthorizedException",
    "the SSO token has expired",
    // `aws login`.
    "cached Login token is expired",
    "Your session has expired",
    "Please reauthenticate",
    // `AssumeRole` with credentials of a session.
    "ExpiredToken",
];

/// What the SDK says if the program of a `credential_process` gave no login, or was not run.
const PROGRAM_FAILED: [&str; 2] = ["external process", "credentials-process"];

/// What AWS says to a login that may not have the role of the profile.
const REFUSED: [&str; 2] = ["ForbiddenException", "AccessDenied"];

/// Codes with which a store or another service answers to credentials that have ended.
const EXPIRED_CODES: [&str; 3] = [
    "ExpiredToken",
    "ExpiredTokenException",
    "TokenRefreshRequired",
];

/// Codes with which they answer to a request whose time is too far from their own.
const CLOCK_CODES: [&str; 2] = ["RequestTimeTooSkewed", "RequestExpired"];

/// The same in the text of an error, also from STS, which has no code of its own for it.
const CLOCK: [&str; 4] = [
    "RequestTimeTooSkewed",
    "RequestExpired",
    "Signature expired",
    "Signature not yet current",
];

/// Where the credentials come from, in the order in which the SDK looks for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Login {
    /// They came with the grant of this host.
    Given,
    /// Variables of the process, which keeps them until it ends.
    Environment,
    /// `aws sso login` for this `[sso-session]`.
    SsoSession(String),
    /// `aws sso login` for a profile that names its start URL itself.
    SsoProfile(String),
    /// `aws login` for this profile, which names this `login_session`.
    Console { profile: String, session: String },
    /// The program that this profile names as its `credential_process`.
    Process(String),
    /// A profile that gets them in another way.
    Profile(String),
    /// Nothing is configured, so that at most the machine itself can have some.
    Machine,
}

impl Login {
    pub(crate) async fn find(cfg: &S3StoreConfig) -> Self {
        if cfg.static_credentials.is_some() {
            return Self::Given;
        }
        if has_environment_keys() {
            return Self::Environment;
        }
        let files = EnvConfigFiles::default();
        match profile::load(&Fs::real(), &Env::real(), &files, None).await {
            Ok(profiles) => Self::of_profile(&profiles),
            Err(_) => Self::Machine,
        }
    }

    /// The login that the selected profile, or the one that it takes its role from, depends on.
    fn of_profile(profiles: &ProfileSet) -> Self {
        let key = |name: &str, key: &str| profiles.get_profile(name)?.get(key);
        let base = base_profile(profiles.selected_profile(), key);
        let Some(base) = base.filter(|base| profiles.get_profile(base.name).is_some()) else {
            return Self::Machine;
        };
        let name = base.name.to_owned();
        if base.is_without_login {
            return Self::Profile(name);
        }
        if let Some(session) = key(&name, "sso_session") {
            return Self::SsoSession(session.to_owned());
        }
        if key(&name, "sso_start_url").is_some() {
            return Self::SsoProfile(name);
        }
        if let Some(session) = key(&name, "login_session") {
            let session = session.to_owned();
            return Self::Console {
                profile: name,
                session,
            };
        }
        if key(&name, "credential_process").is_some() {
            return Self::Process(name);
        }
        Self::Profile(name)
    }

    /// The file with the login, if it is one that the SDK renews.
    pub(crate) fn file(&self) -> Option<LoginFile> {
        match self {
            Self::SsoSession(name) => LoginFile::of_session(name),
            Self::Console { profile, session } => LoginFile::of_console(profile, session),
            _ => None,
        }
    }

    /// What gives the host credentials again after `barrier`.
    fn renewal(&self, barrier: StoreBarrier) -> String {
        match self {
            Self::Given => "attach the Space to this host again, which gives it new ones".into(),
            Self::Environment => "kleya-spaced has them from the environment that it was started \
                in. Unmount the Space with --offline, and mount it with new ones"
                .into(),
            Self::SsoSession(name) => {
                format!("run `aws sso login --sso-session {}`", shell_word(name))
            }
            Self::SsoProfile(name) => format!("run `aws sso login --profile {}`", shell_word(name)),
            Self::Console { profile, .. } => {
                format!("run `aws login --profile {}`", shell_word(profile))
            }
            Self::Process(name) => format!(
                "check the credential_process of the AWS profile {}. A daemon runs it without \
                 most variables of your shell, and without the programs of a project",
                shell_word(name)
            ),
            Self::Profile(name) => {
                format!("renew those of the AWS profile {}", shell_word(name))
            }
            Self::Machine if barrier == StoreBarrier::LoginExpired => {
                "they are those of the machine itself, which has to get new ones. On an EC2 \
                 instance, check its instance profile and its clock"
                    .into()
            }
            Self::Machine => "kleya-spaced was started without an AWS profile, and the machine \
                itself has none. On an EC2 instance, check its instance profile. Elsewhere, \
                unmount the Space with --offline, and mount it with AWS_PROFILE set"
                .into(),
        }
    }

    /// Name `barrier`, with what helps.
    fn asks_for(&self, barrier: StoreBarrier) -> String {
        assert!(barrier.needs_login());
        format!("{barrier}; {}", self.renewal(barrier))
    }

    /// What an answer of the store with this status and code says to the operator.
    pub(crate) fn explain_answer(&self, status: u16, code: Option<&str>) -> String {
        if code.is_some_and(|code| EXPIRED_CODES.contains(&code)) {
            return self.asks_for(StoreBarrier::LoginExpired);
        }
        let said = code.map_or_else(
            || format!("HTTP status {status}"),
            |code| format!("{code} (HTTP status {status})"),
        );
        if code.is_some_and(|code| CLOCK_CODES.contains(&code)) {
            return format!("{}: {said}", StoreBarrier::WrongClock);
        }
        if matches!(status, 401 | 403) {
            return format!("{}: {said}", StoreBarrier::Refused);
        }
        said
    }

    /// What a request that got no answer says to the operator.
    pub(crate) fn explain_failure(&self, error: &(dyn Error + 'static)) -> String {
        // Its text names the file and what helps.
        if let Some(damaged) = causes(error).find_map(|it| it.downcast_ref::<DamagedLogin>()) {
            return damaged.to_string();
        }
        // The SDK ends an error that it does not know with all its fields. One is the request ID,
        // which helps nobody.
        let said = causes(error).map(|cause| {
            let text = cause.to_string();
            let text = text.split("Error {").next().unwrap_or_default();
            text.trim_end_matches([':', ' ']).to_owned()
        });
        let said = said.filter(|text| !text.is_empty());
        let said = said.collect::<Vec<_>>().join(": ");
        let credentials = causes(error).find_map(|it| it.downcast_ref::<CredentialsError>());
        // The service that gives the credentials is reached over the same network.
        if is_unanswered(error, credentials) {
            return format!("{}: {said}", StoreBarrier::Unreachable);
        }
        let Some(credentials) = credentials else {
            return said;
        };
        if CLOCK.iter().any(|it| said.contains(it)) {
            return format!("{}: {said}", StoreBarrier::WrongClock);
        }
        let is_expired = EXPIRED.iter().any(|it| said.contains(it));
        // Only the program knows what is wrong, so its own words are needed.
        if matches!(self, Self::Process(_)) && PROGRAM_FAILED.iter().any(|it| said.contains(it)) {
            let barrier = if is_expired {
                StoreBarrier::LoginExpired
            } else {
                StoreBarrier::NoCredentials
            };
            return format!("{}: {said}", self.asks_for(barrier));
        }
        if is_expired {
            return self.asks_for(StoreBarrier::LoginExpired);
        }
        let is_missing = matches!(credentials, CredentialsError::CredentialsNotLoaded(_))
            || said.contains("failed to load the cached SSO token")
            || (matches!(self, Self::Console { .. }) && is_file_missing(error));
        if is_missing {
            return self.asks_for(StoreBarrier::NoCredentials);
        }
        if REFUSED.iter().any(|it| said.contains(it)) {
            let refused = StoreBarrier::Refused;
            return format!("{refused}: the login may not have the role of its AWS profile");
        }
        said
    }
}

/// Asks the SDK for credentials that depend on the login in a file, which other programs use too.
#[derive(Debug)]
pub(crate) struct Guarded {
    pub(crate) file: LoginFile,
    pub(crate) inner: SharedCredentialsProvider,
}

impl Guarded {
    async fn credentials(&self) -> Provided {
        let ask = || self.inner.provide_credentials();
        let answer = self
            .file
            .guard(ask, |repaired| tracing::warn!("{repaired}"));
        answer.await.map_err(|error| match error {
            LoginError::Damaged(damaged) => CredentialsError::provider_error(damaged),
            LoginError::Other(error) => error,
        })
    }
}

impl ProvideCredentials for Guarded {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::new(self.credentials())
    }

    fn fallback_on_interrupt(&self) -> Option<Credentials> {
        self.inner.fallback_on_interrupt()
    }
}

fn causes<'a>(
    error: &'a (dyn Error + 'static),
) -> impl Iterator<Item = &'a (dyn Error + 'static)> + 'a {
    std::iter::successors(Some(error), |error: &&'a (dyn Error + 'static)| {
        (*error).source()
    })
}

/// Whether a file is not there. For `aws login`, the SDK says no more than that.
fn is_file_missing(error: &(dyn Error + 'static)) -> bool {
    let mut files = causes(error).filter_map(|it| it.downcast_ref::<std::io::Error>());
    files.any(|it| it.kind() == std::io::ErrorKind::NotFound)
}

/// Whether nobody has answered in time, or at all.
fn is_unanswered(error: &(dyn Error + 'static), credentials: Option<&CredentialsError>) -> bool {
    let mut connections = causes(error).filter_map(|it| it.downcast_ref::<ConnectorError>());
    connections.any(|it| it.is_io() || it.is_timeout())
        || matches!(credentials, Some(CredentialsError::ProviderTimedOut(_)))
        || causes(error).any(|it| it.to_string() == "request has timed out")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn explain(login: &Login, said: &str) -> String {
        login.explain_failure(&CredentialsError::provider_error(said.to_owned()))
    }

    #[test]
    fn a_program_is_blamed_only_for_what_it_has_said() {
        let login = Login::Process("work".into());
        let ended = "Error retrieving credentials: external process exited with code 1. Stderr: ";
        for (words, barrier) in [
            ("VAULT_ADDR is not set", StoreBarrier::NoCredentials),
            ("AccessDenied by the vault", StoreBarrier::NoCredentials),
            ("Your session has expired", StoreBarrier::LoginExpired),
        ] {
            let text = explain(&login, &format!("{ended}{words}"));
            assert_eq!(StoreBarrier::named_in(&text), Some(barrier), "{text}");
            assert!(text.contains("credential_process of the AWS profile work"));
            assert!(text.contains(words), "{text}");
        }
        // It gave a login, which AWS does not let take the role.
        let text = explain(&login, "AssumeRole: AccessDenied");
        assert_eq!(StoreBarrier::named_in(&text), Some(StoreBarrier::Refused));
        assert!(!text.contains("credential_process"), "{text}");
    }
}
