use crate::fake::{Answer, Call, FakeEc2};
use kleya_core::{
    model::market::{MarketKind, SpotType},
    remote::Enrollment,
};
use kleya_node_aws::{
    backend::LaunchOutcome,
    config::{ArchArtifacts, ArtifactPin, AwsProviderConfig, ReleaseArtifacts},
    AwsPluginError,
};
use node_core::{ArtifactTarget, NodeLaunchSpec, ProviderErrorCode, ReleaseArtifact};
use serde_json::json;
use std::fmt::Write as _;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const GROUP: &str = "<securityGroupInfo><item><groupId>sg-0123456789abcdef0</groupId>\
    <vpcId>vpc-0123456789abcdef0</vpcId><ipPermissionsEgress><item><ipProtocol>-1</ipProtocol>\
    <ipRanges><item><cidrIp>0.0.0.0/0</cidrIp></item></ipRanges></item></ipPermissionsEgress>\
    </item></securityGroupInfo>";
pub const INSTANCE: &str = "<instancesSet><item><instanceId>i-0123456789abcdef0</instanceId>\
    <instanceState><name>pending</name></instanceState><tagSet><item><key>kleya:managed</key>\
    <value>true</value></item></tagSet></item></instancesSet>";

pub fn reply(body: &str) -> Answer {
    Answer::Reply(body.into())
}

fn image(size: u32) -> Answer {
    Answer::Reply(format!(
        "<imagesSet><item><imageId>ami-0123456789abcdef0</imageId>\
         <rootDeviceName>/dev/xvda</rootDeviceName><blockDeviceMapping><item>\
         <deviceName>/dev/xvda</deviceName><ebs><volumeSize>{size}</volumeSize>\
         <volumeType>gp3</volumeType></ebs></item></blockDeviceMapping></item></imagesSet>"
    ))
}

pub fn subnet() -> Answer {
    reply(
        "<subnetSet><item><subnetId>subnet-0123456789abcdef0</subnetId>\
         <vpcId>vpc-0123456789abcdef0</vpcId><availabilityZone>eu-west-1b</availabilityZone>\
         </item></subnetSet>",
    )
}

/// The calls of a launch up to the last one, which gets `last`.
pub fn script(last: Answer) -> Vec<(&'static str, Answer)> {
    vec![
        ("DescribeImages", image(8)),
        ("DescribeSubnets", subnet()),
        ("DescribeSecurityGroups", reply(GROUP)),
        ("RunInstances", last),
    ]
}

pub fn config() -> AwsProviderConfig {
    let pin = |name: &str| ArtifactPin {
        url: format!("https://releases.kleya.dev/test/{name}"),
        sha256: "a".repeat(64),
    };
    let binaries = ArchArtifacts {
        kleyad: pin("kleyad"),
        kleya_noded: pin("kleya-noded"),
        kleya: pin("kleya"),
        kleya_enroll_aws: None,
        kleya_spaced: None,
    };
    AwsProviderConfig {
        ami_id: Some("ami-0123456789abcdef0".into()),
        subnet_id: Some("subnet-0123456789abcdef0".into()),
        artifacts: ReleaseArtifacts {
            arm64: Some(binaries.clone()),
            x86_64: Some(binaries),
        },
        ..AwsProviderConfig::default()
    }
}

pub fn spec() -> NodeLaunchSpec {
    NodeLaunchSpec {
        name: "devbox".into(),
        launch_nonce: "1".repeat(64),
        controller: "2".repeat(64),
        backend: None,
        enrollment: Enrollment::Fingerprint,
        delivery_key: None,
        instance_type: None,
        market: None,
        disk_gib: None,
        enabled_capabilities: vec!["nodes".into()],
        release_artifacts: Vec::new(),
        dry_run: false,
        provider_config: json!({}),
    }
}

pub async fn launch(
    fake: &FakeEc2,
    spec: &NodeLaunchSpec,
    cfg: &AwsProviderConfig,
) -> Result<LaunchOutcome, AwsPluginError> {
    let cancel = CancellationToken::new();
    fake.provider().launch(spec, cfg, &cancel).await
}

/// One parameter for each line, without the bootstrap script, which has snapshots of its own.
fn shown(call: &Call) -> String {
    let mut text = String::new();
    for (key, value) in call {
        let value = if key == "UserData" { "<script>" } else { value };
        writeln!(text, "{key} = {value}").unwrap();
    }
    text
}

async fn request_of(spec: &NodeLaunchSpec, cfg: &AwsProviderConfig) -> String {
    let fake = FakeEc2::answering(script(reply(INSTANCE)));
    let outcome = launch(&fake, spec, cfg).await.unwrap();
    assert!(matches!(outcome, LaunchOutcome::Created(node) if node.managed));
    shown(&fake.call("RunInstances"))
}

#[tokio::test]
async fn the_request_of_each_market() {
    let one_time = request_of(&spec(), &config()).await;
    insta::assert_snapshot!("run_instances_one_time_spot", one_time);

    let mut on_demand = spec();
    on_demand.market = Some(MarketKind::OnDemand);
    on_demand.disk_gib = Some(8);
    let on_demand = request_of(&on_demand, &config()).await;
    insta::assert_snapshot!("run_instances_on_demand", on_demand);

    let mut cfg = config();
    cfg.spot_type = Some(SpotType::Persistent);
    cfg.disk_gib = 250;
    let persistent = request_of(&spec(), &cfg).await;
    insta::assert_snapshot!("run_instances_persistent_spot", persistent);
}

#[tokio::test]
async fn a_node_with_the_binaries_of_a_release_gets_the_disk_that_was_asked_for() {
    let mut cfg = config();
    cfg.artifacts = ReleaseArtifacts::default();
    let mut spec = spec();
    spec.disk_gib = Some(200);

    // Without binaries from anywhere, AWS is not asked for anything.
    let fake = FakeEc2::answering(Vec::new());
    let refused = launch(&fake, &spec, &cfg).await.unwrap_err();
    assert_eq!(refused.code(), ProviderErrorCode::ConfigInvalid);
    assert_eq!(fake.calls(), [] as [Call; 0]);

    let released = |binary: &str| ReleaseArtifact {
        binary: binary.into(),
        target: ArtifactTarget::Aarch64,
        url: format!("https://dl.kleya.dev/releases/v0.1.0/{binary}-aarch64-unknown-linux-gnu"),
        sha256: "a".repeat(64),
    };
    spec.release_artifacts = ["kleyad", "kleya-noded", "kleya"].map(released).into();
    let request = request_of(&spec, &cfg).await;
    let disk = "BlockDeviceMapping.1.Ebs.VolumeSize = 200\n";
    assert!(request.contains(disk), "{request}");
}

#[tokio::test]
async fn a_new_security_group_is_tagged_in_the_call_that_makes_it() {
    let mut calls = script(reply(INSTANCE));
    calls[2].1 = reply("<securityGroupInfo/>");
    let made = ("CreateSecurityGroup", reply("<groupId>sg-0</groupId>"));
    calls.insert(3, made);
    calls.insert(4, ("DescribeSecurityGroups", reply(GROUP)));
    let fake = FakeEc2::answering(calls);
    launch(&fake, &spec(), &config()).await.unwrap();
    insta::assert_snapshot!(shown(&fake.call("CreateSecurityGroup")));
}

#[tokio::test]
async fn a_security_group_that_another_launch_made_first_is_used() {
    let mut calls = script(reply(INSTANCE));
    calls[2].1 = reply("<securityGroupInfo/>");
    let made = Answer::Refusal(400, "InvalidGroup.Duplicate");
    calls.insert(3, ("CreateSecurityGroup", made));
    calls.insert(4, ("DescribeSecurityGroups", reply(GROUP)));
    let fake = FakeEc2::answering(calls);
    launch(&fake, &spec(), &config()).await.unwrap();
    let run = fake.call("RunInstances");
    assert_eq!(run["SecurityGroupId.1"], "sg-0123456789abcdef0");
}

#[tokio::test]
async fn nothing_is_started_without_a_security_group() {
    for last in [Answer::Refusal(403, "UnauthorizedOperation"), Answer::Lost] {
        let mut calls = script(reply(INSTANCE));
        calls.truncate(2);
        calls.push(("DescribeSecurityGroups", reply("<securityGroupInfo/>")));
        calls.push(("CreateSecurityGroup", last));
        let fake = FakeEc2::answering(calls);
        let err = launch(&fake, &spec(), &config()).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Provider);
        assert_eq!(fake.calls().len(), 4);
    }
}

#[tokio::test]
async fn a_dry_run_reads_only_and_shows_the_disk() {
    let mut calls = script(reply(INSTANCE));
    calls.truncate(2);
    let fake = FakeEc2::answering(calls);
    let mut dry = spec();
    dry.dry_run = true;
    dry.disk_gib = Some(42);
    let LaunchOutcome::DryRun(plan) = launch(&fake, &dry, &config()).await.unwrap() else {
        panic!("a dry run starts nothing");
    };
    assert_eq!(fake.calls().len(), 2);
    for part in [
        "backend=ec2",
        "disk_gib=42",
        "market=spot",
        "zone=eu-west-1b",
        "m8g.xlarge",
    ] {
        assert!(plan.contains(part), "{part}: {plan}");
    }
}

#[tokio::test]
async fn a_disk_or_market_that_is_not_possible_makes_no_call() {
    let mut cfg = config();
    for gib in [7, 16_385] {
        let fake = FakeEc2::default();
        let mut wrong = spec();
        wrong.disk_gib = Some(gib);
        let err = launch(&fake, &wrong, &cfg).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid, "{gib}");
        assert_eq!(fake.calls(), Vec::new());
    }
    cfg.market = MarketKind::OnDemand;
    cfg.spot_type = Some(SpotType::OneTime);
    let fake = FakeEc2::default();
    let err = launch(&fake, &spec(), &cfg).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
    assert_eq!(fake.calls(), Vec::new());
}

#[tokio::test]
async fn a_disk_smaller_than_the_image_stops_the_launch() {
    let fake = FakeEc2::answering(vec![("DescribeImages", image(101))]);
    let err = launch(&fake, &spec(), &config()).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::ConfigInvalid);
    assert!(err.to_string().contains("--disk 101"), "{err}");
    assert_eq!(fake.calls().len(), 1);
}

#[tokio::test]
async fn capacity_and_quota_are_told_apart_from_other_refusals() {
    for (status, code, expected) in [
        (
            500,
            "InsufficientInstanceCapacity",
            ProviderErrorCode::Capacity,
        ),
        (400, "SpotMaxPriceTooLow", ProviderErrorCode::Capacity),
        (400, "VcpuLimitExceeded", ProviderErrorCode::Quota),
        (
            400,
            "MaxSpotInstanceCountExceeded",
            ProviderErrorCode::Quota,
        ),
        (400, "InvalidParameterValue", ProviderErrorCode::Provider),
    ] {
        let fake = FakeEc2::answering(script(Answer::Refusal(status, code)));
        let err = launch(&fake, &spec(), &config()).await.unwrap_err();
        assert_eq!(err.code(), expected, "{code}");
        let text = err.sanitized_message();
        assert!(!text.contains("may have been started"), "{code}: {text}");
        if expected != ProviderErrorCode::Provider {
            assert!(text.contains("eu-west-1b") && text.contains(code), "{text}");
        }
        assert_eq!(fake.calls().len(), 4);
    }
}

#[tokio::test]
async fn a_launch_without_a_clear_answer_says_that_a_node_may_run() {
    for last in [
        Answer::Lost,
        Answer::Refusal(503, "Unavailable"),
        reply("<instancesSet/>"),
        reply("<instancesSet><item><instanceId>no-id</instanceId></item></instancesSet>"),
    ] {
        let fake = FakeEc2::answering(script(last.clone()));
        let err = launch(&fake, &spec(), &config()).await.unwrap_err();
        let text = err.sanitized_message();
        assert!(text.contains("may have been started"), "{last:?}: {text}");
        assert!(text.contains("kleya list"), "{text}");
        assert_eq!(fake.calls().len(), 4);
    }
}

#[tokio::test]
async fn a_price_that_is_too_low_names_the_request_that_can_stay_open() {
    for kind in [SpotType::OneTime, SpotType::Persistent] {
        let refused = Answer::Refusal(400, "SpotMaxPriceTooLow");
        let fake = FakeEc2::answering(script(refused));
        let mut cfg = config();
        cfg.spot_type = Some(kind);
        let err = launch(&fake, &spec(), &cfg).await.unwrap_err();
        assert_eq!(err.code(), ProviderErrorCode::Capacity);
        let text = err.sanitized_message();
        for part in [
            "can stay open",
            "aws ec2 describe-spot-instance-requests --region eu-west-1 \
             --filters Name=tag:Name,Values=devbox Name=state,Values=open,active",
            "cancel-spot-instance-requests",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(text.contains("SpotMaxPriceTooLow"), "cut: {text}");
    }
}

/// The calls of a launch that finds its new group at the attempt after `misses` others.
fn late_group(misses: usize) -> Vec<(&'static str, Answer)> {
    let mut calls = script(reply(INSTANCE));
    let missing = ("DescribeSecurityGroups", reply("<securityGroupInfo/>"));
    let made = ("CreateSecurityGroup", reply("<groupId>sg-0</groupId>"));
    let unseen = std::iter::repeat_n(missing.clone(), misses);
    calls.splice(2..2, [missing, made].into_iter().chain(unseen));
    calls
}

#[tokio::test(start_paused = true)]
async fn a_new_security_group_may_take_half_a_minute_to_show() {
    // An attempt each 2 s: the sixteenth is made after exactly 30 s.
    let fake = FakeEc2::answering(late_group(15));
    let start = Instant::now();
    launch(&fake, &spec(), &config()).await.unwrap();
    assert_eq!(start.elapsed().as_secs(), 30);
    fake.calls();

    let mut calls = late_group(16);
    calls.truncate(calls.len() - 2);
    let fake = FakeEc2::answering(calls);
    let err = launch(&fake, &spec(), &config()).await.unwrap_err();
    assert_eq!(err.code(), ProviderErrorCode::Provider);
    assert!(err.to_string().contains("launch again"), "{err}");
    fake.calls();
}

const UNSEEN_PROFILE: Answer = Answer::Because(
    "InvalidParameterValue",
    "Value (arn) for parameter iamInstanceProfile.arn is invalid. Invalid IAM Instance Profile ARN",
);

/// A launch whose secret needs the instance profile that the configuration names.
fn with_profile() -> (NodeLaunchSpec, AwsProviderConfig) {
    let mut cfg = config();
    cfg.enrollment_key_arn = Some("arn:aws:kms:eu-west-1:111122223333:key/k-1".into());
    cfg.instance_profile_arn = Some("arn:aws:iam::111122223333:instance-profile/own".into());
    let artifacts = &mut cfg.artifacts;
    for binaries in [&mut artifacts.arm64, &mut artifacts.x86_64] {
        let binaries = binaries.as_mut().unwrap();
        binaries.kleya_enroll_aws = Some(binaries.kleyad.clone());
    }
    let mut spec = spec();
    spec.enrollment = Enrollment::Secret;
    spec.delivery_key.clone_from(&cfg.enrollment_key_arn);
    (spec, cfg)
}

#[tokio::test(start_paused = true)]
async fn a_launch_waits_for_a_new_instance_profile_with_the_same_token() {
    for (refusals, starts) in [(1, true), (30, true), (31, false)] {
        let mut calls = script(reply(INSTANCE));
        let unseen = std::iter::repeat_n(("RunInstances", UNSEEN_PROFILE), refusals);
        calls.splice(3..3, unseen);
        if !starts {
            calls.pop();
        }
        let fake = FakeEc2::answering(calls);
        let (spec, cfg) = with_profile();
        let outcome = launch(&fake, &spec, &cfg).await;
        assert_eq!(outcome.is_ok(), starts, "{refusals}: {outcome:?}");
        let mut runs = fake.calls();
        runs.retain(|call| call["Action"] == "RunInstances");
        assert_eq!(runs.len(), refusals + usize::from(starts));
        assert!(runs.windows(2).all(|two| two[0] == two[1]), "one request");
        assert_eq!(
            runs[0]["IamInstanceProfile.Arn"],
            "arn:aws:iam::111122223333:instance-profile/own"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn another_wrong_parameter_is_not_tried_again() {
    let wrong = Answer::Because("InvalidParameterValue", "the subnet is wrong");
    let fake = FakeEc2::answering(script(wrong));
    let (spec, cfg) = with_profile();
    assert!(launch(&fake, &spec, &cfg).await.is_err());
    // Without a profile, its error can only come from something else.
    let without = FakeEc2::answering(script(UNSEEN_PROFILE));
    let refused = launch(&without, &self::spec(), &config()).await;
    assert!(refused.is_err());
    assert_eq!((fake.calls().len(), without.calls().len()), (4, 4));
}

/// Its record would not say where the Node is, and could never be removed.
#[tokio::test]
async fn nothing_is_launched_into_an_account_that_nobody_can_name() {
    for dry_run in [false, true] {
        for answer in [Answer::Lost, Answer::Refusal(403, "ExpiredToken")] {
            let fake = FakeEc2::answering(vec![("GetCallerIdentity", answer)]);
            let provider = fake.connected().await;
            let mut spec = spec();
            spec.dry_run = dry_run;
            let cancel = CancellationToken::new();
            let error = provider
                .launch(&spec, &config(), &cancel)
                .await
                .unwrap_err();
            assert_eq!(error.code(), ProviderErrorCode::Provider);
            let text = error.sanitized_message();
            assert!(text.contains("nothing was started"), "{text}");
            assert_eq!(fake.calls().len(), 1, "only STS was asked");
        }
    }
}
