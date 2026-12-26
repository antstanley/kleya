//! What a refused `RunInstances` means: no capacity now, or a quota of the account.

use crate::{purchase::Purchase, AwsPluginError};

/// The quota of on-demand vCPUs for the standard instance families.
const QUOTA_ON_DEMAND: &str = "L-1216C47A";
/// The quota of spot vCPUs for the standard instance families.
const QUOTA_SPOT: &str = "L-34B43A08";

/// What the operator asked for, to name it in a message.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wanted<'a> {
    pub instance_type: &'a str,
    pub purchase: Purchase,
    pub region: &'a str,
    pub zone: &'a str,
    pub name: &'a str,
}

/// Whether the vCPUs of this type count towards the quotas of the standard families A, C, D, H,
/// I, M, R, T and Z. Each other family has quotas of its own.
fn is_standard_family(instance_type: &str) -> bool {
    let letters = instance_type
        .find(|c: char| !c.is_ascii_lowercase())
        .unwrap_or(instance_type.len());
    matches!(
        &instance_type[..letters],
        "a" | "c" | "d" | "h" | "i" | "im" | "is" | "m" | "r" | "t" | "z"
    )
}

fn no_capacity(code: &str, wanted: &Wanted<'_>) -> Option<String> {
    let Wanted {
        instance_type,
        purchase,
        region,
        zone,
        name,
    } = wanted;
    let advice = match code {
        "InsufficientInstanceCapacity" => {
            "Try again later, or change --instance-type, --market, or subnet_id for another zone"
                .to_owned()
        }
        "InsufficientFreeAddressesInSubnet" => {
            "The subnet has no free address: set subnet_id to another one".to_owned()
        }
        // The error reference of EC2 says that the request remains open. It would start an
        // instance later.
        "SpotMaxPriceTooLow" => format!(
            "Its spot request can stay open and start one later. Look with: aws ec2 \
             describe-spot-instance-requests --region {region} --filters \
             Name=tag:Name,Values={name} Name=state,Values=open,active and end it with \
             cancel-spot-instance-requests. Then change --instance-type or --market"
        ),
        _ => return None,
    };
    let market = purchase.market();
    Some(format!(
        "no {instance_type} ({market}) in zone {zone} of {region} now, and nothing was started. \
         {advice}"
    ))
}

fn quota_reached(code: &str, wanted: &Wanted<'_>) -> Option<String> {
    if !matches!(
        code,
        "VcpuLimitExceeded" | "InstanceLimitExceeded" | "MaxSpotInstanceCountExceeded"
    ) {
        return None;
    }
    let Wanted {
        instance_type,
        purchase,
        region,
        zone,
        ..
    } = wanted;
    let market = purchase.market();
    let quota = match purchase {
        _ if !is_standard_family(instance_type) => {
            format!("the {market} quota of its instance family")
        }
        Purchase::OnDemand => format!("quota {QUOTA_ON_DEMAND}"),
        Purchase::Spot(_) => format!("quota {QUOTA_SPOT}"),
    };
    Some(format!(
        "the account may not start another {instance_type} ({market}) in {region} (zone {zone}), \
         and nothing was started. Terminate Nodes, choose a smaller --instance-type, or ask for \
         an increase of {quota} in Service Quotas for EC2"
    ))
}

/// Recognize an error code of `RunInstances` that means capacity or a quota and nothing else.
pub(crate) fn classify(
    code: Option<&str>,
    reason: Option<&str>,
    wanted: &Wanted<'_>,
) -> Option<AwsPluginError> {
    assert_ne!(wanted.instance_type, "", "an instance type was asked for");
    let code = code?;
    let reason = reason.unwrap_or("no reason given");
    if let Some(text) = no_capacity(code, wanted) {
        return Some(AwsPluginError::Capacity(format!(
            "{text} (AWS: {code}: {reason})"
        )));
    }
    let text = quota_reached(code, wanted)?;
    Some(AwsPluginError::Quota(format!(
        "{text} (AWS: {code}: {reason})"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::model::market::SpotType;
    use node_core::ProviderErrorCode;

    const SPOT: Purchase = Purchase::Spot(SpotType::OneTime);

    fn refused(code: &str, instance_type: &str, purchase: Purchase) -> Option<AwsPluginError> {
        let wanted = Wanted {
            instance_type,
            purchase,
            region: "eu-west-1",
            zone: "eu-west-1b",
            name: "devbox",
        };
        classify(Some(code), Some("AWS says so."), &wanted)
    }

    #[test]
    fn each_capacity_code_names_the_request_and_a_way_on() {
        for (code, advice) in [
            ("InsufficientInstanceCapacity", "--market"),
            ("InsufficientFreeAddressesInSubnet", "subnet_id"),
            ("SpotMaxPriceTooLow", "--instance-type"),
        ] {
            let err = refused(code, "m8g.xlarge", SPOT).unwrap();
            assert_eq!(err.code(), ProviderErrorCode::Capacity);
            let text = err.sanitized_message();
            for part in ["m8g.xlarge", "(spot)", "eu-west-1b of eu-west-1", advice] {
                assert!(text.contains(part), "{part}: {text}");
            }
            assert!(text.contains(code) && text.contains("AWS says so."));
        }
    }

    #[test]
    fn each_quota_code_names_the_quota_of_the_market() {
        for code in [
            "VcpuLimitExceeded",
            "InstanceLimitExceeded",
            "MaxSpotInstanceCountExceeded",
        ] {
            for (purchase, quota) in [(Purchase::OnDemand, "L-1216C47A"), (SPOT, "L-34B43A08")] {
                let err = refused(code, "c7g.4xlarge", purchase).unwrap();
                assert_eq!(err.code(), ProviderErrorCode::Quota);
                let text = err.sanitized_message();
                for part in ["c7g.4xlarge", purchase.market(), "eu-west-1", quota, code] {
                    assert!(text.contains(part), "{part}: {text}");
                }
            }
        }
    }

    #[test]
    fn the_code_of_a_quota_is_only_given_for_the_families_that_it_covers() {
        for standard in ["m8g.xlarge", "t4g.medium", "im4gn.large", "is4gen.large"] {
            assert!(is_standard_family(standard), "{standard}");
        }
        for own in ["g5g.xlarge", "p5.48xlarge", "inf2.xlarge", "trn1.2xlarge"] {
            assert!(!is_standard_family(own), "{own}");
            let text = refused("VcpuLimitExceeded", own, SPOT).unwrap().to_string();
            assert!(!text.contains("L-"), "{text}");
        }
        for own in [
            "u-6tb1.metal",
            "hpc7g.4xlarge",
            "mac2.metal",
            "x2gd.large",
            "",
        ] {
            assert!(!is_standard_family(own), "{own}");
        }
    }

    #[test]
    fn other_errors_are_not_capacity_or_quota() {
        for code in [
            "InstanceTypeNotSupported",
            "UnauthorizedOperation",
            "Unsupported",
        ] {
            assert!(refused(code, "m8g.xlarge", SPOT).is_none(), "{code}");
        }
        let wanted = Wanted {
            instance_type: "m8g.xlarge",
            purchase: SPOT,
            region: "eu-west-1",
            zone: "eu-west-1b",
            name: "devbox",
        };
        assert!(classify(None, None, &wanted).is_none());
    }
}
