//! AWS SDK configuration loader for `kleya-node-aws`.

use aws_config::{identity::IdentityCache, profile, BehaviorVersion, SdkConfig};
use aws_credential_types::{
    provider::{
        error::CredentialsError, future, ProvideCredentials, Result as Provided,
        SharedCredentialsProvider,
    },
    Credentials,
};
use aws_runtime::env_config::file::EnvConfigFiles;
use aws_types::{
    os_shim_internal::{Env, Fs},
    region::Region,
    service_config::ServiceConfigKey,
};
use kleya_core::{
    aws_login::{has_environment_keys, session_of_profile, LoginError, LoginFile},
    limits::AWS_CREDENTIALS_SECONDS,
};
use std::time::Duration;

/// Asks the SDK for credentials that depend on the login in a file, which other programs use too.
#[derive(Debug)]
struct Guarded {
    file: LoginFile,
    inner: SharedCredentialsProvider,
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

/// The file with the login that `profile`, or else the profile of the environment, depends on, if
/// it is one that the SDK renews.
async fn login_file(profile: Option<&str>) -> Option<LoginFile> {
    if has_environment_keys() {
        return None;
    }
    let files = EnvConfigFiles::default();
    let selected = profile.map(|name| name.to_owned().into());
    let profiles = profile::load(&Fs::real(), &Env::real(), &files, selected)
        .await
        .ok()?;
    let key = |name: &str, key: &str| profiles.get_profile(name)?.get(key);
    LoginFile::of_session(session_of_profile(profiles.selected_profile(), key)?)
}

/// `sdk` with care for the `file` of a login that the SDK renews.
fn guarded(sdk: SdkConfig, file: Option<LoginFile>) -> SdkConfig {
    let (Some(file), Some(inner)) = (file, sdk.credentials_provider()) else {
        return sdk;
    };
    let provider = SharedCredentialsProvider::new(Guarded { file, inner });
    // The SDK would not count the wait for other programs.
    let limit = Duration::from_secs(AWS_CREDENTIALS_SECONDS);
    let cache = IdentityCache::lazy().load_timeout(limit).build();
    let builder = sdk.into_builder().credentials_provider(provider);
    builder.identity_cache(cache).build()
}

/// Load an AWS SDK configuration using the operator's normal AWS credential chain
/// (`aws login`, `aws sso login`, profiles, environment variables).
///
/// # Panics
///
/// Panics if `region` is empty.
pub async fn load_sdk_config(
    region: &str,
    endpoint_url: Option<&str>,
    profile: Option<&str>,
) -> SdkConfig {
    assert_ne!(region, "", "AWS region must not be empty");
    let mut loader =
        aws_config::defaults(BehaviorVersion::latest()).region(Region::new(region.to_owned()));
    if let Some(url) = endpoint_url {
        loader = loader.endpoint_url(url);
    }
    if let Some(name) = profile {
        loader = loader.profile_name(name);
    }
    guarded(loader.load().await, login_file(profile).await)
}

/// Whether EC2 and STS are asked at AWS itself, and not at an endpoint that the configuration, the
/// environment or the profile names. An emulator can answer for any account, and either of the two
/// services can be redirected alone.
#[must_use]
pub fn asks_aws_itself(sdk: &SdkConfig) -> bool {
    if sdk.endpoint_url().is_some() {
        return false;
    }
    let is_redirected = |service: &str| {
        let key = ServiceConfigKey::builder()
            .service_id(service)
            .env("AWS_ENDPOINT_URL")
            .profile("endpoint_url")
            .build();
        // The clients read the same key. One that cannot be made proves nothing.
        key.map_or(true, |key| {
            let config = sdk.service_config();
            config.is_some_and(|config| config.load_config(key).is_some())
        })
    };
    !["EC2", "STS"].into_iter().any(is_redirected)
}
