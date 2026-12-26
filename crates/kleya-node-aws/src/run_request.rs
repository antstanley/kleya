//! The `RunInstances` request of one launch.

use crate::{purchase::Purchase, setup::plan::ownership_tags};
use aws_sdk_ec2::{
    operation::run_instances::builders::RunInstancesFluentBuilder, types as e, Client as Ec2Client,
};
use kleya_core::model::region::{AmiId, SecurityGroupId};

/// Everything that a launch has settled before it starts an instance.
pub(crate) struct RunPlan<'a> {
    pub name: &'a str,
    pub launch_nonce: &'a str,
    pub ami_id: AmiId,
    pub instance_type: &'a str,
    pub purchase: Purchase,
    pub subnet_id: &'a str,
    pub security_group: SecurityGroupId,
    pub root_mapping: e::BlockDeviceMapping,
    pub profile_arn: Option<String>,
    pub user_data_b64: String,
}

fn tag(key: &str, value: &str) -> e::Tag {
    e::Tag::builder().key(key).value(value).build()
}

/// The tags of everything that a launch makes.
fn tags_of(resource: e::ResourceType, name: &str) -> e::TagSpecification {
    assert_ne!(name, "", "a resource of kleya has a name");
    let tags = [
        tag("Name", name),
        tag("kleya:managed", "true"),
        tag("kleya:transport", "iroh"),
    ];
    e::TagSpecification::builder()
        .resource_type(resource)
        .set_tags(Some(tags.into()))
        .build()
}

/// The tags of the security group, which all Nodes of a VPC share. They are those of a launch and
/// those of a setup, whose teardown removes the group.
pub(crate) fn group_tags(name: &str, region: &str) -> e::TagSpecification {
    let mut all = tags_of(e::ResourceType::SecurityGroup, name);
    let tags = all.tags.get_or_insert_default();
    for (key, value) in ownership_tags(region) {
        if tags.iter().all(|tag| tag.key() != Some(key)) {
            tags.push(tag(key, &value));
        }
    }
    all
}

/// The tags of the instance and of each resource that `RunInstances` makes with it.
fn tag_specifications(name: &str, purchase: Purchase) -> Vec<e::TagSpecification> {
    let mut resources = vec![
        e::ResourceType::Instance,
        e::ResourceType::Volume,
        e::ResourceType::NetworkInterface,
    ];
    if matches!(purchase, Purchase::Spot(_)) {
        // EC2 refuses these tags on a launch without a spot request.
        resources.push(e::ResourceType::SpotInstancesRequest);
    }
    let specifications = resources.into_iter().map(|r| tags_of(r, name));
    specifications.collect()
}

/// Build the request. It sends nothing.
pub(crate) fn build(ec2: &Ec2Client, plan: RunPlan<'_>) -> RunInstancesFluentBuilder {
    assert_eq!(plan.launch_nonce.len(), 64, "the client token of a launch");
    let metadata = e::InstanceMetadataOptionsRequest::builder()
        .http_tokens(e::HttpTokensState::Required)
        .http_endpoint(e::InstanceMetadataEndpointState::Enabled)
        .build();
    let profile = plan.profile_arn.map(|arn| {
        e::IamInstanceProfileSpecification::builder()
            .arn(arn)
            .build()
    });
    ec2.run_instances()
        .min_count(1)
        .max_count(1)
        .image_id(plan.ami_id.as_str())
        .instance_type(e::InstanceType::from(plan.instance_type))
        .subnet_id(plan.subnet_id)
        .security_group_ids(plan.security_group.as_str())
        .block_device_mappings(plan.root_mapping)
        .client_token(plan.launch_nonce)
        .user_data(plan.user_data_b64)
        .metadata_options(metadata)
        .instance_initiated_shutdown_behavior(plan.purchase.shutdown_behavior())
        .set_tag_specifications(Some(tag_specifications(plan.name, plan.purchase)))
        .set_iam_instance_profile(profile)
        .set_instance_market_options(plan.purchase.market_options())
}
