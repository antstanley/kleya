//! AWS EC2 + SSM provisioning for `kleya-node-aws`.
//!
//! Enforces encrypted root EBS mappings via `ec2:DescribeImages`, zero-ingress
//! `kleya-service` security groups, `IMDSv2` required, idempotent `ClientToken`
//! launches, and zero legacy SSH keypairs or launch templates.

use crate::{
    bootstrap::render_encoded_user_data, config::AwsProviderConfig, mapping::map_instance,
    AwsPluginError, Result,
};
use aws_sdk_ec2::{error::ProvideErrorMetadata, types as e, Client as Ec2Client};
use aws_sdk_ssm::Client as SsmClient;
use kleya_core::{
    model::{
        market::{MarketKind, SpotType},
        region::{AmiId, SecurityGroupId, SubnetId},
    },
    remote::Enrollment,
    util::wait_or_cancel,
};
use node_core::{NodeLaunchSpec, ProviderNode, ProviderNodeId, ProviderNodeState};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Name of the zero-ingress outbound-only security group used by Kleya Nodes.
pub const SERVICE_SECURITY_GROUP_NAME: &str = "kleya-service";
/// Poll interval while waiting for an EC2 instance to reach `running`.
pub const WAIT_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// AWS EC2 + SSM client bundle scoped to one region and account/scope string.
pub struct AwsEc2Provider {
    /// AWS EC2 SDK client.
    pub ec2: Ec2Client,
    /// AWS SSM SDK client.
    pub ssm: SsmClient,
    /// Target AWS region name.
    pub region: String,
    /// Provider scope label (`<account>/<region>` or `<region>`).
    pub scope: String,
}

fn filter(key: &str, value: &str) -> e::Filter {
    e::Filter::builder().name(key).values(value).build()
}

fn resolve_enrollment_profile_arn(enrollment: Enrollment) -> Result<Option<String>> {
    if enrollment != Enrollment::Secret {
        return Ok(None);
    }
    let arn = std::env::var("KLEYA_AWS_ENROLLMENT_PROFILE_ARN").map_err(|_| {
        AwsPluginError::ConfigInvalid("missing KLEYA_AWS_ENROLLMENT_PROFILE_ARN".into())
    })?;
    if arn.is_empty() {
        return Err(AwsPluginError::ConfigInvalid(
            "empty KLEYA_AWS_ENROLLMENT_PROFILE_ARN".into(),
        ));
    }
    Ok(Some(arn))
}

fn has_code<E, R>(err: &aws_sdk_ec2::error::SdkError<E, R>, code: &str) -> bool
where
    E: ProvideErrorMetadata,
{
    err.code() == Some(code)
}

fn is_not_found_error(err: &AwsPluginError) -> bool {
    type DescribeErr = aws_sdk_ec2::error::SdkError<
        aws_sdk_ec2::operation::describe_instances::DescribeInstancesError,
    >;
    match err {
        AwsPluginError::NotFound(_) => true,
        AwsPluginError::Sdk(inner) => inner
            .downcast_ref::<DescribeErr>()
            .is_some_and(|e| e.code() == Some("InvalidInstanceID.NotFound")),
        _ => false,
    }
}

/// Deterministically select the preferred subnet by `(availability_zone, subnet_id)`.
#[must_use]
pub fn preferred_subnet(subnets: &[e::Subnet]) -> Option<&str> {
    subnets
        .iter()
        .filter_map(|s| Some((s.availability_zone()?, s.subnet_id()?)))
        .min()
        .map(|(_, id)| id)
}

/// Validate that `kleya-service` belongs to `vpc`, allows zero inbound traffic,
/// and allows unrestricted outbound IPv4 traffic (`-1`, `0.0.0.0/0`).
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if the group violates zero-ingress rules.
///
/// # Panics
///
/// Panics if `vpc` is empty.
pub fn validate_service_group(group: &e::SecurityGroup, vpc: &str) -> Result<SecurityGroupId> {
    assert_ne!(vpc, "", "vpc id must not be empty");
    let has_egress = group.ip_permissions_egress().iter().any(|rule| {
        rule.ip_protocol() == Some("-1")
            && rule
                .ip_ranges()
                .iter()
                .any(|r| r.cidr_ip() == Some("0.0.0.0/0"))
    });
    if group.vpc_id() != Some(vpc) || !group.ip_permissions().is_empty() || !has_egress {
        return Err(AwsPluginError::ConfigInvalid(
            "kleya-service must be in the selected VPC with zero ingress and unrestricted outbound IPv4"
                .into(),
        ));
    }
    let id = group
        .group_id()
        .ok_or(AwsPluginError::MissingField("group_id"))?;
    Ok(SecurityGroupId::new(id)?)
}

/// Build an encrypted root [`e::BlockDeviceMapping`] from `ec2:DescribeImages` metadata.
///
/// Preserves the AMI's `RootDeviceName` and root EBS defaults (`VolumeSize`,
/// `VolumeType`, `Iops`, `Throughput`) while forcing `Encrypted = true`,
/// `DeleteOnTermination = true`, and omitting `KmsKeyId` (selecting AWS-managed `aws/ebs`).
///
/// # Errors
///
/// Returns [`AwsPluginError::MissingField`] if the AMI omits `RootDeviceName`.
pub fn build_encrypted_root_block_device_mapping(
    image: &e::Image,
) -> Result<e::BlockDeviceMapping> {
    let root_name = image
        .root_device_name()
        .filter(|s| !s.is_empty())
        .ok_or(AwsPluginError::MissingField("image.root_device_name"))?;

    let existing_ebs = image
        .block_device_mappings()
        .iter()
        .find(|m| m.device_name() == Some(root_name))
        .and_then(e::BlockDeviceMapping::ebs);

    let mut ebs = e::EbsBlockDevice::builder()
        .encrypted(true)
        .delete_on_termination(true);

    if let Some(src) = existing_ebs {
        if let Some(size) = src.volume_size() {
            ebs = ebs.volume_size(size);
        }
        if let Some(vtype) = src.volume_type() {
            ebs = ebs.volume_type(vtype.clone());
        }
        if let Some(iops) = src.iops() {
            ebs = ebs.iops(iops);
        }
        if let Some(throughput) = src.throughput() {
            ebs = ebs.throughput(throughput);
        }
    }

    let built_ebs = ebs.build();
    debug_assert_eq!(built_ebs.encrypted(), Some(true));
    debug_assert_eq!(built_ebs.delete_on_termination(), Some(true));
    debug_assert!(built_ebs.kms_key_id().is_none());

    Ok(e::BlockDeviceMapping::builder()
        .device_name(root_name)
        .ebs(built_ebs)
        .build())
}

/// Result of `launch`: either a dry-run summary or a live [`ProviderNode`].
#[derive(Debug, Clone)]
pub enum LaunchOutcome {
    /// Dry-run plan validated without calling `RunInstances`.
    DryRun(String),
    /// Live EC2 instance created via `RunInstances`.
    Created(ProviderNode),
}

impl AwsEc2Provider {
    /// Resolve an AMI ID from explicit `ami_id` or SSM parameter alias.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] for unknown aliases or SDK/SSM errors.
    pub async fn resolve_ami(&self, cfg: &AwsProviderConfig) -> Result<AmiId> {
        if let Some(explicit) = &cfg.ami_id {
            return Ok(AmiId::new(explicit)?);
        }
        let param = match cfg.ami_alias.as_str() {
            "amazon-linux-2023-arm64" => {
                "/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-arm64"
            }
            "amazon-linux-2023-x86_64" => {
                "/aws/service/ami-amazon-linux-latest/al2023-ami-kernel-default-x86_64"
            }
            other => {
                return Err(AwsPluginError::ConfigInvalid(format!(
                    "unknown ami alias: {other}"
                )));
            }
        };
        let out = self
            .ssm
            .get_parameter()
            .name(param)
            .send()
            .await
            .map_err(AwsPluginError::sdk)?;
        let val = out
            .parameter()
            .and_then(|p| p.value())
            .ok_or_else(|| AwsPluginError::SsmMissing(param.into()))?;
        Ok(AmiId::new(val)?)
    }

    /// Resolve the root EBS block device mapping for `ami_id` via `ec2:DescribeImages`.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::NotFound`] if the AMI does not exist, or SDK errors.
    pub async fn resolve_encrypted_root_mapping(
        &self,
        ami_id: &AmiId,
    ) -> Result<e::BlockDeviceMapping> {
        let out = self
            .ec2
            .describe_images()
            .image_ids(ami_id.as_str())
            .send()
            .await
            .map_err(|err| {
                if has_code(&err, "InvalidAMIID.NotFound")
                    || has_code(&err, "InvalidAMIID.Malformed")
                {
                    AwsPluginError::NotFound(format!("AMI {ami_id} not found"))
                } else {
                    AwsPluginError::sdk(err)
                }
            })?;
        let image = out
            .images()
            .first()
            .ok_or_else(|| AwsPluginError::NotFound(format!("AMI {ami_id} not found")))?;
        build_encrypted_root_block_device_mapping(image)
    }

    /// Resolve the default VPC's deterministic preferred subnet.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::NotFound`] if no default VPC or subnet exists.
    pub async fn resolve_default_subnet(&self) -> Result<SubnetId> {
        let vpcs = self
            .ec2
            .describe_vpcs()
            .filters(filter("isDefault", "true"))
            .send()
            .await
            .map_err(AwsPluginError::sdk)?;
        let vpc_id = vpcs
            .vpcs()
            .first()
            .and_then(e::Vpc::vpc_id)
            .ok_or_else(|| {
                AwsPluginError::NotFound(format!("no default VPC in region {}", self.region))
            })?;
        let subs = self
            .ec2
            .describe_subnets()
            .filters(filter("vpc-id", vpc_id))
            .send()
            .await
            .map_err(AwsPluginError::sdk)?;
        let id = preferred_subnet(subs.subnets()).ok_or_else(|| {
            AwsPluginError::NotFound(format!(
                "no subnet in default VPC of region {}",
                self.region
            ))
        })?;
        Ok(SubnetId::new(id)?)
    }

    async fn find_service_group(&self, name: &str, vpc: &str) -> Result<Option<SecurityGroupId>> {
        let out = self
            .ec2
            .describe_security_groups()
            .filters(filter("group-name", name))
            .filters(filter("vpc-id", vpc))
            .send()
            .await
            .map_err(AwsPluginError::sdk)?;
        match out.security_groups() {
            [] => Ok(None),
            [group] => validate_service_group(group, vpc).map(Some),
            _ => Err(AwsPluginError::ConfigInvalid(
                "ambiguous kleya-service security group".into(),
            )),
        }
    }

    /// Reuse or create the zero-ingress `kleya-service` security group in `subnet`'s VPC.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] if an existing group permits ingress.
    pub async fn ensure_service_security_group(
        &self,
        subnet: &SubnetId,
    ) -> Result<SecurityGroupId> {
        let out = self
            .ec2
            .describe_subnets()
            .subnet_ids(subnet.as_str())
            .send()
            .await
            .map_err(AwsPluginError::sdk)?;
        let vpc = out
            .subnets()
            .first()
            .and_then(e::Subnet::vpc_id)
            .ok_or(AwsPluginError::MissingField("subnet.vpc_id"))?;
        if let Some(group) = self
            .find_service_group(SERVICE_SECURITY_GROUP_NAME, vpc)
            .await?
        {
            return Ok(group);
        }
        let created = self
            .ec2
            .create_security_group()
            .vpc_id(vpc)
            .group_name(SERVICE_SECURITY_GROUP_NAME)
            .description("Kleya outbound-only service")
            .send()
            .await;
        if let Err(err) = created {
            if !has_code(&err, "InvalidGroup.Duplicate") {
                return Err(AwsPluginError::sdk(err));
            }
        }
        self.find_service_group(SERVICE_SECURITY_GROUP_NAME, vpc)
            .await?
            .ok_or(AwsPluginError::MissingField(
                "service security group after creation",
            ))
    }

    /// Launch (or dry-run plan) an EC2 Node with encrypted root EBS, `IMDSv2` required,
    /// zero-ingress SG, and idempotent `launch_nonce` `ClientToken`.
    ///
    /// # Errors
    ///
    /// Returns validation, lookup, or EC2 `RunInstances` errors.
    pub async fn launch(
        &self,
        spec: &NodeLaunchSpec,
        cfg: &AwsProviderConfig,
    ) -> Result<LaunchOutcome> {
        spec.validate()?;
        cfg.validate()?;
        let user_data_b64 = render_encoded_user_data(spec, cfg)?;
        let ami_id = self.resolve_ami(cfg).await?;
        let root_mapping = self.resolve_encrypted_root_mapping(&ami_id).await?;
        let subnet_id = match &cfg.subnet_id {
            Some(s) => SubnetId::new(s)?,
            None => self.resolve_default_subnet().await?,
        };
        let instance_type = spec.instance_type.as_deref().unwrap_or(&cfg.instance_type);
        let market = spec.market.unwrap_or(cfg.market);
        let profile_arn = resolve_enrollment_profile_arn(spec.enrollment)?;

        if spec.dry_run {
            let root_dev = root_mapping.device_name().unwrap_or("root");
            return Ok(LaunchOutcome::DryRun(format!(
                "dry-run aws launch name={} region={} instance_type={} market={market:?} ami={ami_id} subnet={subnet_id} root={root_dev}(encrypted=true,delete_on_termination=true)",
                spec.name, self.region, instance_type
            )));
        }

        let sg_id = self.ensure_service_security_group(&subnet_id).await?;
        self.submit_run_instances(
            spec,
            cfg,
            &ami_id,
            &subnet_id,
            &sg_id,
            root_mapping,
            instance_type,
            market,
            profile_arn,
            user_data_b64,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit_run_instances(
        &self,
        spec: &NodeLaunchSpec,
        cfg: &AwsProviderConfig,
        ami_id: &AmiId,
        subnet_id: &SubnetId,
        sg_id: &SecurityGroupId,
        root_mapping: e::BlockDeviceMapping,
        instance_type: &str,
        market: MarketKind,
        profile_arn: Option<String>,
        user_data_b64: String,
    ) -> Result<LaunchOutcome> {
        let tags = [
            ("Name", spec.name.as_str()),
            ("kleya:managed", "true"),
            ("kleya:transport", "iroh"),
        ]
        .map(|(k, v)| e::Tag::builder().key(k).value(v).build());

        let mut run = self
            .ec2
            .run_instances()
            .min_count(1)
            .max_count(1)
            .image_id(ami_id.as_str())
            .instance_type(e::InstanceType::from(instance_type))
            .subnet_id(subnet_id.as_str())
            .security_group_ids(sg_id.as_str())
            .block_device_mappings(root_mapping)
            .client_token(&spec.launch_nonce)
            .user_data(user_data_b64)
            .metadata_options(
                e::InstanceMetadataOptionsRequest::builder()
                    .http_tokens(e::HttpTokensState::Required)
                    .http_endpoint(e::InstanceMetadataEndpointState::Enabled)
                    .build(),
            )
            .tag_specifications(
                e::TagSpecification::builder()
                    .resource_type(e::ResourceType::Instance)
                    .set_tags(Some(tags.into()))
                    .build(),
            );

        if let Some(arn) = profile_arn {
            run = run.iam_instance_profile(
                e::IamInstanceProfileSpecification::builder()
                    .arn(arn)
                    .build(),
            );
        }
        if market == MarketKind::Spot {
            let options = match cfg.spot_type {
                SpotType::Persistent => e::SpotMarketOptions::builder()
                    .spot_instance_type(e::SpotInstanceType::Persistent)
                    .instance_interruption_behavior(e::InstanceInterruptionBehavior::Stop),
                SpotType::OneTime => {
                    e::SpotMarketOptions::builder().spot_instance_type(e::SpotInstanceType::OneTime)
                }
            };
            run = run.instance_market_options(
                e::InstanceMarketOptionsRequest::builder()
                    .market_type(e::MarketType::Spot)
                    .spot_options(options.build())
                    .build(),
            );
        }

        let out = run.send().await.map_err(AwsPluginError::sdk)?;
        let [instance] = out.instances() else {
            return Err(AwsPluginError::MissingField(
                "exactly one launched instance",
            ));
        };
        Ok(LaunchOutcome::Created(map_instance(instance, &self.scope)?))
    }

    /// List Kleya-managed EC2 instances, optionally filtered by exact `Name` tag.
    ///
    /// # Errors
    ///
    /// Returns SDK or tag validation errors.
    pub async fn list(&self, name: Option<&str>) -> Result<Vec<ProviderNode>> {
        let mut req = self
            .ec2
            .describe_instances()
            .filters(filter("tag:kleya:managed", "true"));
        if let Some(name) = name {
            req = req.filters(filter("tag:Name", name));
        }
        let mut pages = req.into_paginator().send();
        let mut nodes = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(AwsPluginError::sdk)?;
            for instance in page
                .reservations()
                .iter()
                .flat_map(e::Reservation::instances)
            {
                nodes.push(map_instance(instance, &self.scope)?);
            }
        }
        Ok(nodes)
    }

    /// Describe a single EC2 instance by ID.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::NotFound`] if the instance does not exist.
    pub async fn describe(&self, node_id: &ProviderNodeId) -> Result<ProviderNode> {
        let out = self
            .ec2
            .describe_instances()
            .instance_ids(node_id.as_str())
            .send()
            .await
            .map_err(|err| {
                if has_code(&err, "InvalidInstanceID.NotFound")
                    || has_code(&err, "InvalidInstanceID.Malformed")
                {
                    AwsPluginError::NotFound(format!(
                        "instance {node_id} not found in {}",
                        self.region
                    ))
                } else {
                    AwsPluginError::sdk(err)
                }
            })?;
        let instance = out
            .reservations()
            .first()
            .and_then(|r| r.instances().first())
            .ok_or_else(|| {
                AwsPluginError::NotFound(format!(
                    "instance {} not found in {}",
                    node_id, self.region
                ))
            })?;
        map_instance(instance, &self.scope)
    }

    /// Recover instances launched with a matching idempotency `launch_nonce` (`client-token`).
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] if `launch_nonce` is invalid or AWS returns
    /// a mismatched token.
    pub async fn find_by_nonce(&self, launch_nonce: &str) -> Result<Vec<ProviderNode>> {
        if !node_core::is_lower_hex_64(launch_nonce) {
            return Err(AwsPluginError::ConfigInvalid(
                "launch_nonce must be 64 lowercase hex chars".into(),
            ));
        }
        let mut pages = self
            .ec2
            .describe_instances()
            .filters(filter("client-token", launch_nonce))
            .into_paginator()
            .send();
        let mut result = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(AwsPluginError::sdk)?;
            for instance in page
                .reservations()
                .iter()
                .flat_map(e::Reservation::instances)
            {
                if instance.client_token() != Some(launch_nonce) {
                    return Err(AwsPluginError::ConfigInvalid(
                        "provider returned an unexpected launch token".into(),
                    ));
                }
                result.push(map_instance(instance, &self.scope)?);
            }
        }
        Ok(result)
    }

    /// Poll `describe` until `node_id` reaches [`ProviderNodeState::Running`], honoring
    /// `timeout` and `cancel`.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::Timeout`], [`AwsPluginError::Cancelled`], or SDK errors.
    ///
    /// # Panics
    ///
    /// Panics if `timeout < 1s`.
    pub async fn wait_running(
        &self,
        node_id: &ProviderNodeId,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ProviderNode> {
        assert!(timeout >= Duration::from_secs(1));
        let start = Instant::now();
        let max_attempts =
            u32::try_from(timeout.as_secs() / WAIT_POLL_INTERVAL.as_secs() + 2).unwrap_or(u32::MAX);
        let mut attempts: u32 = 0;
        loop {
            if cancel.is_cancelled() {
                return Err(AwsPluginError::Cancelled(format!(
                    "wait-running cancelled for {node_id}"
                )));
            }
            attempts = attempts.saturating_add(1);
            match self.describe(node_id).await {
                Ok(node) if node.state == ProviderNodeState::Running => return Ok(node),
                Ok(node)
                    if matches!(
                        node.state,
                        ProviderNodeState::Terminated | ProviderNodeState::Stopped
                    ) =>
                {
                    return Err(AwsPluginError::ConfigInvalid(format!(
                        "instance {node_id} entered terminal state {:?}",
                        node.state
                    )));
                }
                Ok(_) => {}
                Err(ref err) if is_not_found_error(err) => {}
                Err(err) => return Err(err),
            }
            if start.elapsed() >= timeout || attempts >= max_attempts {
                return Err(AwsPluginError::Timeout(format!(
                    "instance {node_id} did not reach running within {}s",
                    start.elapsed().as_secs()
                )));
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            let sleep_for = WAIT_POLL_INTERVAL
                .min(remaining)
                .max(Duration::from_millis(1));
            if wait_or_cancel(sleep_for, Some(cancel)).await {
                return Err(AwsPluginError::Cancelled(format!(
                    "wait-running cancelled for {node_id}"
                )));
            }
        }
    }

    /// Authoritatively terminate a Kleya-managed EC2 instance by ID.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::NotFound`] if the instance does not exist,
    /// [`AwsPluginError::Unmanaged`] if it lacks `kleya:managed=true`, or SDK errors.
    pub async fn terminate(&self, node_id: &ProviderNodeId) -> Result<()> {
        let node = self.describe(node_id).await?;
        if !node.managed {
            return Err(AwsPluginError::Unmanaged(format!(
                "instance {node_id} is not managed by kleya"
            )));
        }
        self.ec2
            .terminate_instances()
            .instance_ids(node_id.as_str())
            .send()
            .await
            .map_err(AwsPluginError::sdk)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_root_mapping_preserves_ami_defaults_and_uses_aws_ebs_key() {
        let img = e::Image::builder()
            .image_id("ami-0123456789abcdef0")
            .root_device_name("/dev/xvda")
            .block_device_mappings(
                e::BlockDeviceMapping::builder()
                    .device_name("/dev/xvda")
                    .ebs(
                        e::EbsBlockDevice::builder()
                            .volume_size(30)
                            .volume_type(e::VolumeType::Gp3)
                            .iops(3000)
                            .throughput(125)
                            .encrypted(false)
                            .delete_on_termination(false)
                            .kms_key_id("arn:aws:kms:eu-west-1:111122223333:key/custom")
                            .build(),
                    )
                    .build(),
            )
            .build();

        let mapping = build_encrypted_root_block_device_mapping(&img).unwrap();
        assert_eq!(mapping.device_name(), Some("/dev/xvda"));
        let ebs = mapping.ebs().unwrap();
        assert_eq!(ebs.encrypted(), Some(true));
        assert_eq!(ebs.delete_on_termination(), Some(true));
        assert!(ebs.kms_key_id().is_none());
        assert_eq!(ebs.volume_size(), Some(30));
        assert_eq!(ebs.volume_type(), Some(&e::VolumeType::Gp3));
        assert_eq!(ebs.iops(), Some(3000));
        assert_eq!(ebs.throughput(), Some(125));
    }

    #[test]
    fn encrypted_root_mapping_handles_minimal_ami_and_rejects_missing_root_name() {
        let minimal = e::Image::builder()
            .image_id("ami-0123456789abcdef0")
            .root_device_name("/dev/nvme0n1")
            .build();
        let mapping = build_encrypted_root_block_device_mapping(&minimal).unwrap();
        assert_eq!(mapping.device_name(), Some("/dev/nvme0n1"));
        let ebs = mapping.ebs().unwrap();
        assert_eq!(ebs.encrypted(), Some(true));
        assert_eq!(ebs.delete_on_termination(), Some(true));
        assert!(ebs.kms_key_id().is_none());

        let broken = e::Image::builder()
            .image_id("ami-0123456789abcdef0")
            .build();
        assert!(build_encrypted_root_block_device_mapping(&broken).is_err());
    }

    #[test]
    fn validates_zero_ingress_service_group() {
        let mut group = e::SecurityGroup::builder()
            .group_id("sg-12345678")
            .vpc_id("vpc-1111")
            .ip_permissions_egress(
                e::IpPermission::builder()
                    .ip_protocol("-1")
                    .ip_ranges(e::IpRange::builder().cidr_ip("0.0.0.0/0").build())
                    .build(),
            )
            .build();
        assert!(validate_service_group(&group, "vpc-1111").is_ok());
        assert!(validate_service_group(&group, "vpc-other").is_err());

        group.ip_permissions = Some(vec![e::IpPermission::builder().ip_protocol("tcp").build()]);
        assert!(validate_service_group(&group, "vpc-1111").is_err());
    }

    #[test]
    fn preferred_subnet_is_deterministic() {
        let sub = |az: &str, id: &str| {
            e::Subnet::builder()
                .availability_zone(az)
                .subnet_id(id)
                .build()
        };
        let mut list = [
            sub("eu-west-1b", "subnet-00000001"),
            sub("eu-west-1a", "subnet-00000003"),
            sub("eu-west-1a", "subnet-00000002"),
        ];
        assert_eq!(preferred_subnet(&list), Some("subnet-00000002"));
        list.reverse();
        assert_eq!(preferred_subnet(&list), Some("subnet-00000002"));
        assert_eq!(preferred_subnet(&[]), None);
    }
}
