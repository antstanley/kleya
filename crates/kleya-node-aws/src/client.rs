//! AWS SDK configuration loader for `kleya-node-aws`.

use aws_config::BehaviorVersion;
use aws_types::region::Region;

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
    assert!(!region.is_empty(), "AWS region must not be empty");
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
