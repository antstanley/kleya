//! Optional Floci integration tests exercising `kleya-node-aws` EC2 lifecycle.
//!
//! Run with `KLEYA_TEST_FLOCI=1` (and optional `KLEYA_TEST_FLOCI_ENDPOINT=http://localhost:4566`).

#![allow(missing_docs, clippy::unwrap_used, clippy::expect_used)]

use kleya_core::{model::market::MarketKind, remote::Enrollment};
use kleya_node_aws::{
    client::load_sdk_config,
    config::{ArchArtifacts, ArtifactPin, AwsProviderConfig, ReleaseArtifacts},
    ec2::{AwsEc2Provider, LaunchOutcome},
};
use node_core::{NodeLaunchSpec, ProviderNodeState};
use serde_json::json;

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

/// Check the size of the root disk, and the tags of the instance and of that disk.
async fn check_disk_and_tags(ec2: &aws_sdk_ec2::Client, instance_id: &str) {
    let attached = aws_sdk_ec2::types::Filter::builder()
        .name("attachment.instance-id")
        .values(instance_id)
        .build();
    let volumes = ec2.describe_volumes().filters(attached).send().await;
    let volumes = volumes.expect("describe volumes");
    let [root] = volumes.volumes() else {
        panic!("expected one volume, got {:?}", volumes.volumes());
    };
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
    };

    let cfg = AwsProviderConfig {
        region: "eu-west-1".into(),
        endpoint_url: Some(endpoint),
        ami_id: Some("ami-00000000000000001".into()),
        instance_type: "t3.micro".into(),
        market: MarketKind::OnDemand,
        install_ghostty_terminfo: false,
        artifacts: ReleaseArtifacts {
            arm64: Some(ArchArtifacts {
                kleyad: pin("kleyad"),
                kleya_noded: pin("kleya-noded"),
                kleya: pin("kleya"),
                kleya_enroll_aws: None,
                kleya_spaced: None,
            }),
            x86_64: Some(ArchArtifacts {
                kleyad: pin("kleyad"),
                kleya_noded: pin("kleya-noded"),
                kleya: pin("kleya"),
                kleya_enroll_aws: None,
                kleya_spaced: None,
            }),
        },
        ..AwsProviderConfig::default()
    };

    let nonce = "1".repeat(64);
    let spec = NodeLaunchSpec {
        name: "floci-node-test".into(),
        launch_nonce: nonce.clone(),
        controller: "2".repeat(64),
        enrollment: Enrollment::Fingerprint,
        delivery_key: None,
        instance_type: None,
        market: Some(MarketKind::OnDemand),
        disk_gib: Some(20),
        enabled_capabilities: vec!["nodes".into()],
        dry_run: false,
        provider_config: json!({}),
    };

    let LaunchOutcome::Created(node) = provider.launch(&spec, &cfg).await.expect("launch node")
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
