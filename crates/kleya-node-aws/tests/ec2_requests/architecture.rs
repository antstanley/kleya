//! The image of a launch fits its instance type, or nothing is made.

use crate::{
    fake::{Answer, Call, FakeEc2},
    launch::{config, launch, reply, script, spec, subnet, INSTANCE},
};
use kleya_node_aws::{backend::LaunchOutcome, config::AwsProviderConfig};
use node_core::ProviderErrorCode;

const AMI: &str = "ami-0123456789abcdef0";
const PARAMETERS: &str = "/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default";

fn image(architecture: &str) -> Answer {
    reply(&format!(
        "<imagesSet><item><imageId>{AMI}</imageId><architecture>{architecture}</architecture>\
         <rootDeviceName>/dev/xvda</rootDeviceName></item></imagesSet>"
    ))
}

fn without_image() -> AwsProviderConfig {
    AwsProviderConfig {
        ami_id: None,
        ..config()
    }
}

#[tokio::test]
async fn a_launch_without_an_image_gets_the_one_for_its_type() {
    for (instance_type, architecture) in [("c7i.large", "x86_64"), ("m8g.xlarge", "arm64")] {
        for dry_run in [false, true] {
            let mut calls = script(reply(INSTANCE));
            calls[0].1 = image(architecture);
            calls.insert(0, ("GetParameter", Answer::Parameter(AMI)));
            if dry_run {
                calls.truncate(3);
            }
            let fake = FakeEc2::answering(calls);
            let mut wanted = spec();
            wanted.instance_type = Some(instance_type.into());
            wanted.dry_run = dry_run;
            let outcome = launch(&fake, &wanted, &without_image()).await.unwrap();
            assert_eq!(matches!(outcome, LaunchOutcome::DryRun(_)), dry_run);
            let asked = fake.call("GetParameter");
            assert_eq!(asked["Name"], format!("{PARAMETERS}-{architecture}"));
        }
    }
}

#[tokio::test]
async fn an_alias_for_the_other_architecture_makes_no_call() {
    for dry_run in [false, true] {
        let mut cfg = without_image();
        cfg.ami_alias = Some("amazon-linux-2023-arm64".into());
        let mut wanted = spec();
        wanted.instance_type = Some("c7i.large".into());
        wanted.dry_run = dry_run;
        let fake = FakeEc2::default();
        let err = launch(&fake, &wanted, &cfg).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
        let text = err.sanitized_message();
        for part in ["c7i.large", "ami_alias", "amazon-linux-2023-arm64"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(fake.calls(), [] as [Call; 0]);
    }
}

#[tokio::test]
async fn an_image_for_the_other_architecture_is_only_read() {
    let mut wanted = spec();
    wanted.instance_type = Some("c7i.large".into());
    let fake = FakeEc2::answering(vec![("DescribeImages", image("arm64"))]);
    let err = launch(&fake, &wanted, &config()).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
    let text = err.sanitized_message();
    for part in ["c7i.large", "ami_id", AMI, "arm64"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(fake.calls().len(), 1);

    wanted.dry_run = true;
    let fits = vec![
        ("DescribeImages", image("x86_64")),
        ("DescribeSubnets", subnet()),
    ];
    let fake = FakeEc2::answering(fits);
    launch(&fake, &wanted, &config()).await.unwrap();
    assert_eq!(fake.calls().len(), 2);
}

#[tokio::test]
async fn a_type_without_binaries_for_it_makes_no_call() {
    let mut cfg = without_image();
    cfg.artifacts.x86_64 = None;
    let mut wanted = spec();
    wanted.instance_type = Some("c7i.large".into());
    let fake = FakeEc2::default();
    let err = launch(&fake, &wanted, &cfg).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
    let text = err.sanitized_message();
    assert!(text.contains("[providers.aws.artifacts.x86_64]"), "{text}");
    // An alias that does not fit either is the first thing to change.
    cfg.ami_alias = Some("amazon-linux-2023-arm64".into());
    let err = launch(&fake, &wanted, &cfg).await.unwrap_err();
    let text = err.sanitized_message();
    assert!(text.contains("remove ami_alias"), "{text}");
    assert_eq!(fake.calls(), [] as [Call; 0]);
}
