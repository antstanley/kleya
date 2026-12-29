//! AWS SDK configuration loader for `kleya-node-aws`.

use aws_config::BehaviorVersion;
use aws_types::{region::Region, service_config::ServiceConfigKey};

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
) -> aws_config::SdkConfig {
    assert_ne!(region, "", "AWS region must not be empty");
    let mut loader =
        aws_config::defaults(BehaviorVersion::latest()).region(Region::new(region.to_owned()));
    if let Some(url) = endpoint_url {
        loader = loader.endpoint_url(url);
    }
    if let Some(name) = profile {
        loader = loader.profile_name(name);
    }
    loader.load().await
}

/// Whether EC2 and STS are asked at AWS itself, and not at an endpoint that the configuration, the
/// environment or the profile names. An emulator can answer for any account, and either of the two
/// services can be redirected alone.
#[must_use]
pub fn asks_aws_itself(sdk: &aws_config::SdkConfig) -> bool {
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
