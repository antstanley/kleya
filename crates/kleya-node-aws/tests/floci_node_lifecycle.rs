//! Optional Floci integration tests exercising `kleya-node-aws` EC2 lifecycle.
//!
//! Run with `KLEYA_TEST_FLOCI=1` (and optional `KLEYA_TEST_FLOCI_ENDPOINT=http://localhost:4566`).

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used)]

use kleya_core::{model::market::MarketKind, remote::Enrollment};
use kleya_node_aws::{
    backend::LaunchOutcome,
    client::load_sdk_config,
    config::{ArchArtifacts, ArtifactPin, AwsProviderConfig, ReleaseArtifacts},
    ec2::AwsEc2Provider,
    enrollment, identity,
    setup::{self, Place, Setup, Stepped},
};
use node_core::{NodeLaunchSpec, ProviderNodeState, SetupAction, SetupDirection, SetupSpec};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const FLOCI_ENABLE_ENV: &str = "KLEYA_TEST_FLOCI";
const FLOCI_ENDPOINT_ENV: &str = "KLEYA_TEST_FLOCI_ENDPOINT";

fn floci_endpoint() -> Option<String> {
    if std::env::var(FLOCI_ENABLE_ENV).is_err() {
        return None;
    }
    Some(std::env::var(FLOCI_ENDPOINT_ENV).unwrap_or_else(|_| "http://localhost:4566".into()))
}

fn pin(name: &str) -> ArtifactPin {
    ArtifactPin {
        url: format!("https://releases.kleya.dev/test/{name}"),
        sha256: "a".repeat(64),
    }
}

fn pins() -> ArchArtifacts {
    ArchArtifacts {
        kleyad: pin("kleyad"),
        kleya_noded: pin("kleya-noded"),
        kleya: pin("kleya"),
        kleya_enroll_aws: None,
        kleya_spaced: None,
    }
}

/// Check the size of the root disk, and the tags of the instance and of that disk.
async fn check_disk_and_tags(ec2: &aws_sdk_ec2::Client, instance_id: &str) {
    let attached = aws_sdk_ec2::types::Filter::builder()
        .name("attachment.instance-id")
        .values(instance_id)
        .build();
    let volumes = ec2.describe_volumes().filters(attached).send().await;
    let volumes = volumes.expect("describe volumes");
    assert_eq!(volumes.volumes().len(), 1, "{:?}", volumes.volumes());
    let root = &volumes.volumes()[0];
    assert_eq!(root.size(), Some(20));
    let instances = ec2.describe_instances().instance_ids(instance_id);
    let instances = instances.send().await.expect("describe the instance");
    let instance = &instances.reservations()[0].instances()[0];
    for tags in [root.tags(), instance.tags()] {
        for (key, value) in [
            ("Name", "floci-node-test"),
            ("kleya:managed", "true"),
            ("kleya:transport", "iroh"),
        ] {
            let found = tags.iter().find(|tag| tag.key() == Some(key));
            assert_eq!(found.and_then(|tag| tag.value()), Some(value), "{key}");
        }
    }
}

#[tokio::test]
#[ignore = "requires KLEYA_TEST_FLOCI=1 and a running floci endpoint"]
async fn floci_node_launch_describe_find_by_nonce_and_terminate() {
    let Some(endpoint) = floci_endpoint() else {
        return;
    };
    let sdk = load_sdk_config("eu-west-1", Some(&endpoint), None).await;
    let ec2 = aws_sdk_ec2::Client::new(&sdk);
    let ssm = aws_sdk_ssm::Client::new(&sdk);

    let provider = AwsEc2Provider {
        ec2: ec2.clone(),
        ssm,
        region: "eu-west-1".into(),
        scope: "000000000000/eu-west-1".into(),
        setup: None,
    };

    let cfg = AwsProviderConfig {
        region: "eu-west-1".into(),
        endpoint_url: Some(endpoint),
        ami_id: Some("ami-00000000000000001".into()),
        instance_type: "t3.micro".into(),
        market: MarketKind::OnDemand,
        install_ghostty_terminfo: false,
        artifacts: ReleaseArtifacts {
            arm64: Some(pins()),
            x86_64: Some(pins()),
        },
        ..AwsProviderConfig::default()
    };

    let nonce = "1".repeat(64);
    let spec = NodeLaunchSpec {
        name: "floci-node-test".into(),
        launch_nonce: nonce.clone(),
        controller: "2".repeat(64),
        backend: None,
        enrollment: Enrollment::Fingerprint,
        delivery_key: None,
        instance_type: None,
        market: Some(MarketKind::OnDemand),
        disk_gib: Some(20),
        enabled_capabilities: vec!["nodes".into()],
        release_artifacts: Vec::new(),
        dry_run: false,
        provider_config: json!({}),
    };

    let LaunchOutcome::Created(node) = provider
        .launch(&spec, &cfg, &CancellationToken::new())
        .await
        .expect("launch node")
    else {
        panic!("expected live node creation");
    };
    assert_eq!(node.name.as_deref(), Some("floci-node-test"));
    assert!(node.managed);

    check_disk_and_tags(&ec2, node.node_id.as_str()).await;

    let described = provider.describe(&node.node_id).await.expect("describe");
    assert_eq!(described.node_id, node.node_id);

    let listed = provider.list(Some("floci-node-test")).await.expect("list");
    assert!(listed.iter().any(|n| n.node_id == node.node_id));

    let recovered = provider.find_by_nonce(&nonce).await.expect("find_by_nonce");
    assert!(recovered.iter().any(|n| n.node_id == node.node_id));

    // Unmanaged EC2 instances must NOT be terminated by `AwsEc2Provider::terminate`!
    let unmanaged_out = ec2
        .run_instances()
        .min_count(1)
        .max_count(1)
        .image_id("ami-00000000000000001")
        .instance_type(aws_sdk_ec2::types::InstanceType::T3Micro)
        .send()
        .await
        .expect("launch unmanaged instance");
    let unmanaged_raw_id = unmanaged_out.instances()[0]
        .instance_id()
        .expect("unmanaged instance id")
        .to_owned();
    let unmanaged_id = node_core::ProviderNodeId::new(&unmanaged_raw_id).unwrap();
    let unmanaged_err = provider
        .terminate(&unmanaged_id)
        .await
        .expect_err("unmanaged instance termination must be refused");
    assert_eq!(
        unmanaged_err.code(),
        node_core::ProviderErrorCode::Unmanaged
    );
    let _ = ec2
        .terminate_instances()
        .instance_ids(&unmanaged_raw_id)
        .send()
        .await;

    provider.terminate(&node.node_id).await.expect("terminate");
    let after = provider.describe(&node.node_id).await;
    assert!(
        after.is_err()
            || matches!(
                after.unwrap().state,
                ProviderNodeState::Stopping | ProviderNodeState::Terminated
            )
    );
}

/// Not every version of the emulator has each KMS and IAM call that a setup makes.
#[tokio::test]
#[ignore = "requires KLEYA_TEST_FLOCI=1 and a running floci endpoint"]
async fn floci_setup_twice_and_launch_with_a_secret() {
    let Some(endpoint) = floci_endpoint() else {
        return;
    };
    let region = "eu-west-1";
    let sdk = load_sdk_config(region, Some(&endpoint), None).await;
    let binaries = ArchArtifacts {
        kleya_enroll_aws: Some(pin("kleya-enroll-aws")),
        ..pins()
    };
    let cfg = AwsProviderConfig {
        region: region.into(),
        ami_id: Some("ami-00000000000000001".into()),
        instance_type: "t3.micro".into(),
        market: MarketKind::OnDemand,
        artifacts: ReleaseArtifacts {
            arm64: Some(binaries.clone()),
            x86_64: Some(binaries),
        },
        ..AwsProviderConfig::default()
    };
    let wanted = SetupSpec::setup(None, Vec::new());
    let cancel = CancellationToken::new();
    let (prepared, plan) = setup::prepare(&sdk, &wanted, &cfg).await.expect("plan");
    for step in plan.changes() {
        prepared.step(&step.id, &cancel).await.expect(&step.id);
    }
    let (_, again) = setup::prepare(&sdk, &wanted, &cfg).await.expect("plan");
    let kept = again.steps.iter().all(|s| s.action == SetupAction::Keep);
    assert!(kept, "{:?}", again.steps);

    let (scope, key) = enrollment::preflight(&sdk, &cfg).await.expect("preflight");
    let identity = identity::resolve(&sdk, None).await.expect("identity");
    let provider = AwsEc2Provider {
        ec2: aws_sdk_ec2::Client::new(&sdk),
        ssm: aws_sdk_ssm::Client::new(&sdk),
        region: region.into(),
        scope,
        setup: Some(Setup::new(&sdk, Place::of(&identity, region, None))),
    };
    let spec = NodeLaunchSpec {
        name: "floci-setup-test".into(),
        launch_nonce: "3".repeat(64),
        controller: "2".repeat(64),
        backend: None,
        enrollment: Enrollment::Secret,
        delivery_key: Some(key),
        instance_type: None,
        market: None,
        disk_gib: None,
        enabled_capabilities: vec!["nodes".into()],
        release_artifacts: Vec::new(),
        dry_run: false,
        provider_config: json!({}),
    };
    let launched = provider.launch(&spec, &cfg, &cancel).await.expect("launch");
    let LaunchOutcome::Created(node) = launched else {
        panic!("expected live node creation");
    };
    let mut removal = SetupSpec::setup(None, Vec::new());
    removal.direction = SetupDirection::Teardown;
    let refused = setup::prepare(&sdk, &removal, &cfg).await.unwrap_err();
    let text = refused.to_string();
    assert!(text.contains(node.node_id.as_str()), "{text}");
    provider.terminate(&node.node_id).await.expect("terminate");
}

/// Not every version of the emulator has each S3 call that a setup makes.
#[tokio::test]
#[ignore = "requires KLEYA_TEST_FLOCI=1 and a running floci endpoint"]
async fn floci_setup_of_a_space_twice() {
    let Some(endpoint) = floci_endpoint() else {
        return;
    };
    // Another region than the other tests, which can run at the same time.
    let region = "eu-central-1";
    let sdk = load_sdk_config(region, Some(&endpoint), None).await;
    let cfg = AwsProviderConfig {
        region: region.into(),
        ..AwsProviderConfig::default()
    };
    let mut wanted = SetupSpec::setup(None, Vec::new());
    wanted.spaces = vec!["work".into()];
    let cancel = CancellationToken::new();
    let (prepared, plan) = setup::prepare(&sdk, &wanted, &cfg).await.expect("plan");
    for step in plan.changes() {
        prepared.step(&step.id, &cancel).await.expect(&step.id);
    }
    let (_, again) = setup::prepare(&sdk, &wanted, &cfg).await.expect("plan");
    let kept = again.steps.iter().all(|s| s.action == SetupAction::Keep);
    assert!(kept, "{:?}", again.steps);
    let bucket = plan.steps.iter().find(|step| step.id == "space-bucket");
    let config = aws_sdk_s3::config::Builder::from(&sdk)
        .force_path_style(true)
        .build();
    let s3 = aws_sdk_s3::Client::from_conf(config);
    let versioning = s3.get_bucket_versioning().bucket(&bucket.unwrap().name);
    let versioning = versioning.send().await.expect("the bucket is there");
    let status = versioning.status().map(|status| status.as_str().to_owned());
    assert_eq!(status.as_deref(), Some("Enabled"));
}

#[tokio::test]
#[ignore = "requires KLEYA_TEST_FLOCI=1 and a running floci endpoint"]
async fn floci_teardown_and_the_way_back() {
    let Some(endpoint) = floci_endpoint() else {
        return;
    };
    // Another region than the other tests, which can run at the same time.
    let region = "us-west-2";
    let sdk = load_sdk_config(region, Some(&endpoint), None).await;
    let cfg = AwsProviderConfig {
        region: region.into(),
        ..AwsProviderConfig::default()
    };
    let cancel = CancellationToken::new();
    let apply = async |spec: &SetupSpec| {
        let (prepared, plan) = setup::prepare(&sdk, spec, &cfg).await.expect("plan");
        assert_eq!(plan.conflicts().count(), 0, "{plan:?}");
        for step in plan.changes() {
            let stepped = prepared.step(&step.id, &cancel).await.expect(&step.id);
            assert_eq!(stepped, Stepped::Done);
        }
        plan
    };
    let mut wanted = SetupSpec::setup(None, Vec::new());
    wanted.spaces = vec!["work".into()];
    let made = apply(&wanted).await;
    let bucket = made.steps.iter().find(|step| step.id == "space-bucket");
    let bucket = &bucket.unwrap().name;

    let config = aws_sdk_s3::config::Builder::from(&sdk)
        .force_path_style(true)
        .build();
    let s3 = aws_sdk_s3::Client::from_conf(config);
    let object = s3.put_object().bucket(bucket).key("work/a");
    let version = object.send().await.expect("put").version_id;
    let mut removal = SetupSpec::setup(None, Vec::new());
    removal.direction = SetupDirection::Teardown;
    removal.delete_space_bucket = Some(bucket.clone());
    removal.delete_enrollment_key = true;
    let (_, full) = setup::prepare(&sdk, &removal, &cfg).await.expect("plan");
    let conflicts: Vec<_> = full.conflicts().map(|step| step.id.as_str()).collect();
    assert_eq!(conflicts, ["space-bucket"], "{full:?}");
    let object = s3.delete_object().bucket(bucket).key("work/a");
    let object = object.set_version_id(version);
    object.send().await.expect("delete the version");

    assert_eq!(apply(&removal).await.changes().count(), 6);
    assert_eq!(apply(&removal).await.changes().count(), 0);
    let back = apply(&wanted).await;
    let key = back.steps.iter().find(|step| step.id == "enrollment-key");
    let key = key.unwrap();
    assert_eq!(key.action, SetupAction::Update, "the same key: {key:?}");
    apply(&removal).await;
}
