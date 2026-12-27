//! Who the credentials of the operator belong to, and the account that a command is pinned to.

use crate::{AwsPluginError, Result};
use aws_config::SdkConfig;

/// Length of an AWS account ID, in digits.
const ACCOUNT_DIGITS: usize = 12;

/// The caller, as `sts:GetCallerIdentity` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// Account ID of 12 digits.
    pub account: String,
    /// Partition of the account: `aws`, `aws-cn` or `aws-us-gov`.
    pub partition: String,
    /// ARN of the caller.
    pub arn: String,
}

/// Check that `account` is an AWS account ID.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if it does not have 12 digits.
pub fn check_account(account: &str) -> Result<()> {
    if account.len() == ACCOUNT_DIGITS && account.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(());
    }
    Err(AwsPluginError::ConfigInvalid(
        "an AWS account ID has 12 digits; in a configuration file it stands in quotes".into(),
    ))
}

/// Ask AWS who the caller is, and refuse any account but `pin`.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] for another account than `pin`,
/// [`AwsPluginError::Sdk`] if STS fails, and [`AwsPluginError::MissingField`] if its answer
/// cannot be used.
pub async fn resolve(cfg: &SdkConfig, pin: Option<&str>) -> Result<Identity> {
    if let Some(pin) = pin {
        check_account(pin)?;
    }
    let out = aws_sdk_sts::Client::new(cfg)
        .get_caller_identity()
        .send()
        .await
        .map_err(|err| AwsPluginError::sdk(err).leaving("cannot ask AWS for the account".into()))?;
    let account = out
        .account()
        .filter(|account| check_account(account).is_ok())
        .ok_or(AwsPluginError::MissingField("valid 12-digit sts.account"))?;
    if let Some(pin) = pin.filter(|pin| *pin != account) {
        return Err(AwsPluginError::ConfigInvalid(format!(
            "the AWS credentials belong to account {account}, and this command is pinned to \
             {pin} by --account or account_id in [providers.aws]. Choose the right --profile"
        )));
    }
    let arn = out.arn().unwrap_or_default();
    let partition = arn
        .strip_prefix("arn:")
        .and_then(|rest| rest.split(':').next())
        .filter(|partition| matches!(*partition, "aws" | "aws-cn" | "aws-us-gov"))
        .ok_or(AwsPluginError::MissingField("known partition in sts.arn"))?;
    Ok(Identity {
        account: account.to_owned(),
        partition: partition.to_owned(),
        arn: arn.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_has_twelve_digits() {
        for (account, valid) in [
            ("11112222333", false),
            ("111122223333", true),
            ("1111222233334", false),
            ("11112222333x", false),
            ("", false),
        ] {
            assert_eq!(check_account(account).is_ok(), valid, "{account}");
        }
    }
}
