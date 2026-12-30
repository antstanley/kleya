//! Lightweight AWS SSO and STS `GetCallerIdentity` verifier for `kleya` session grants.
//!
//! Session grants never consult the ambient provisioning credential chain and this crate
//! links zero EC2, SSM, IAM, KMS, or S3 SDKs.

use aws_config::sso::SsoCredentialsProvider;
use aws_credential_types::{provider::ProvideCredentials, Credentials};
use aws_types::{
    os_shim_internal::{Env, Fs},
    region::Region,
};
use kleya_core::{
    aws_login::{LoginError, LoginFile, Repaired},
    Error, Result,
};
use std::time::SystemTime;

fn denied() -> Error {
    Error::ConfigInvalid {
        reason: "check AWS session login, expiry and confirmed role".into(),
    }
}

/// Read SSO credentials exclusively from the explicitly named profile.
///
/// Never consults `source_profile`, `credential_process`, static keys, or ambient
/// environment credential providers. `on_repair` hears of it if the file with the login was damaged
/// and has been repaired.
///
/// # Errors
///
/// Returns [`Error::ConfigInvalid`] if the profile is missing, lacks required SSO fields,
/// or fails SSO credential retrieval. If the reason for that is a damaged file, the error says so,
/// with the words of [`kleya_core::aws_login::DAMAGED`].
pub async fn sso(name: &str, on_repair: impl Fn(&Repaired)) -> Result<Credentials> {
    if name.is_empty() {
        return Err(denied());
    }
    let profiles = aws_config::profile::load(
        &Fs::real(),
        &Env::real(),
        &aws_runtime::env_config::file::EnvConfigFiles::builder()
            .include_default_config_file(true)
            .build(),
        None,
    )
    .await
    .map_err(|_| denied())?;
    let p = profiles.get_profile(name).ok_or_else(denied)?;
    let mut auth = SsoCredentialsProvider::builder()
        .account_id(p.get("sso_account_id").ok_or_else(denied)?)
        .role_name(p.get("sso_role_name").ok_or_else(denied)?);
    let session = p.get("sso_session");
    let (region, url) = if let Some(session) = session {
        let fields = profiles.sso_session(session).ok_or_else(denied)?;
        auth = auth.session_name(session);
        (fields.get("sso_region"), fields.get("sso_start_url"))
    } else {
        (p.get("sso_region"), p.get("sso_start_url"))
    };
    let region = region
        .filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .ok_or_else(denied)?;
    let provider = auth
        .region(Region::new(region.to_owned()))
        .start_url(url.ok_or_else(denied)?)
        .build();
    let Some(file) = session.and_then(LoginFile::of_session) else {
        return provider.provide_credentials().await.map_err(|_| denied());
    };
    let answer = file.guard(|| provider.provide_credentials(), on_repair);
    answer.await.map_err(|error| match error {
        LoginError::Damaged(damaged) => Error::ConfigInvalid {
            reason: damaged.to_string(),
        },
        LoginError::Other(_) => denied(),
    })
}

fn matches_role(arn: &str, account: &str, expected: &str) -> bool {
    let parts: Vec<_> = arn.split(':').collect();
    let ["arn", "aws", "sts", "", owner, path] = parts.as_slice() else {
        return false;
    };
    let role: Vec<_> = path.split('/').collect();
    matches!(
        role.as_slice(),
        ["assumed-role", name, session]
            if !session.is_empty() && *owner == account && format!("{account}/{name}") == expected
    )
}

/// Verify short-lived STS temporary credentials against `expected` (`<account>/<role>`)
/// using an isolated STS client that ignores all ambient SDK settings.
///
/// # Errors
///
/// Returns [`Error::ConfigInvalid`] if credentials are expired, not STS temporary (`ASIA*`),
/// fail `GetCallerIdentity`, or resolve to a different account or role than `expected`.
pub async fn verify(
    access: &str,
    secret: &str,
    token: &str,
    expiry: SystemTime,
    expected: &str,
) -> Result<()> {
    if expiry <= SystemTime::now()
        || !access.starts_with("ASIA")
        || secret.is_empty()
        || token.is_empty()
    {
        return Err(denied());
    }
    let credentials = Credentials::new(
        access,
        secret,
        Some(token.to_owned()),
        Some(expiry),
        "session",
    );
    let config = aws_sdk_sts::Config::builder()
        .behavior_version_latest()
        .region(Region::new("us-east-1"))
        .credentials_provider(credentials)
        .build();
    let result = aws_sdk_sts::Client::from_conf(config)
        .get_caller_identity()
        .send()
        .await
        .map_err(|_| denied())?;
    if !matches_role(
        result.arn().ok_or_else(denied)?,
        result.account().ok_or_else(denied)?,
        expected,
    ) {
        return Err(denied());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_exact_assumed_role() {
        let expected = "111122223333/Dev";
        let check = |arn| matches_role(arn, "111122223333", expected);
        assert!(check("arn:aws:sts::111122223333:assumed-role/Dev/work"));
        for arn in [
            "arn:aws:sts::111122223333:assumed-role/Admin/work",
            "arn:aws:sts::444455556666:assumed-role/Dev/work",
            "arn:aws:iam::111122223333:user/Dev",
            "arn:aws:sts::111122223333:assumed-role/Dev/",
        ] {
            assert!(!check(arn));
        }
    }
}
