//! Service launches do not depend on template or SSH resources.
#![cfg(feature = "test-support")]
use kleya_core::{
    model::{
        instance::InstanceName,
        launch::ServiceLaunch,
        market::{MarketKind, SpotType},
        region::AmiId,
    },
    ports::cloud_compute::CloudCompute,
    remote::Enrollment,
    test_support::in_memory_compute::InMemoryCompute,
    Result,
};

#[tokio::test]
async fn service_recovery_is_idempotent_and_keyless() -> Result<()> {
    let cloud = InMemoryCompute::new();
    let subnet = cloud.resolve_default_subnet().await?;
    let group = cloud
        .ensure_service_security_group("kleya-service", &subnet)
        .await?;
    let mut request = ServiceLaunch {
        nonce: "a".repeat(64),
        instance_name: InstanceName::new("box")?,
        ami_id: AmiId::new("ami-01234567")?,
        instance_type: "m8g.xlarge".into(),
        subnet_id: subnet,
        group,
        market: MarketKind::OnDemand,
        spot_type: None,
        user_data_base64: "aGVsbG8=".into(),
        enrollment: Enrollment::Fingerprint,
    };
    let one = cloud.instance_launch_service(&request).await?;
    assert_eq!(cloud.instance_launch_service(&request).await?.id, one.id);
    assert_eq!(
        cloud.instances_by_launch_nonce(&request.nonce).await?.len(),
        1
    );
    assert!(one
        .tags
        .iter()
        .all(|tag| !matches!(tag.key(), "kleya:key" | "kleya:template")));
    assert!(one.public_dns.is_none());
    request.nonce = "b".repeat(64);
    request.spot_type = Some(SpotType::OneTime);
    assert!(cloud.instance_launch_service(&request).await.is_err());
    request.market = MarketKind::Spot;
    assert_ne!(cloud.instance_launch_service(&request).await?.id, one.id);
    Ok(())
}

#[test]
fn never_route_ambiguous_instances_to_ssh() -> Result<()> {
    use kleya_core::{
        commands::service::{transport, Transport},
        model::{
            instance::{Instance, InstanceId, InstanceState},
            tag::Tag,
        },
    };
    let mut instance = Instance {
        id: InstanceId::new("i-01234567")?,
        name: None,
        state: InstanceState::Running,
        public_dns: None,
        public_ip: None,
        tags: vec![Tag::new("kleya:managed", "true")?],
    };
    assert!(transport(&instance, false).is_err());
    instance.tags.push(Tag::new("kleya:template", "default")?);
    assert_eq!(transport(&instance, false)?, Transport::Ssh);
    assert!(transport(&instance, true).is_err());
    instance.tags.push(Tag::new("kleya:transport", "iroh")?);
    assert!(transport(&instance, false).is_err());
    instance.tags.remove(1);
    assert_eq!(transport(&instance, true)?, Transport::Service);
    instance.tags.push(Tag::new("kleya:transport", "iroh")?);
    assert!(transport(&instance, false).is_err());
    Ok(())
}
