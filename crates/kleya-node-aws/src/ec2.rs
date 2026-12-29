//! AWS EC2 + SSM provisioning for `kleya-node-aws`.
//!
//! Enforces encrypted root EBS mappings via `ec2:DescribeImages`, zero-ingress
//! `kleya-service` security groups, `IMDSv2` required, idempotent `ClientToken`
//! launches, and zero legacy SSH keypairs or launch templates.

use crate::{
    architecture,
    backend::{Backend, ComputeBackend, LaunchOutcome, Verified},
    bootstrap::{check_binaries, render_encoded_user_data},
    client::asks_aws_itself,
    config::{check_disk_gib, AwsProviderConfig},
    enrollment::{self, SealRequest},
    identity,
    limits::{IAM_PROPAGATION_SECONDS_MAX, SECURITY_GROUP_VISIBLE_SECONDS_MAX},
    mapping::{map_instance, name_tag},
    patience::Patience,
    purchase::Purchase,
    refusal::{classify, Wanted},
    rpc::EnrollmentSealParams,
    run_request::{self, RunPlan},
    setup::{Place, Setup},
    spot::has_ended,
    AwsPluginError, Result,
};
use async_trait::async_trait;
use aws_config::SdkConfig;
use aws_sdk_ec2::{
    error::{ProvideErrorMetadata, SdkError},
    operation::run_instances::RunInstancesError,
    types as e, Client as Ec2Client,
};
use aws_sdk_ssm::Client as SsmClient;
use kleya_core::{
    model::region::{AmiId, SecurityGroupId, SubnetId},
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
    /// The resources that a setup made in this account and region. `None` if AWS does not say
    /// which account that is.
    pub setup: Option<Setup>,
    /// Whether AWS itself is asked, and not an endpoint in its place.
    pub is_aws: bool,
}

/// Where an instance starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// Subnet of the network interface.
    pub subnet: SubnetId,
    /// VPC of the subnet, to which the security group belongs.
    pub vpc: String,
    /// Availability zone of the subnet.
    pub zone: String,
}

impl Placement {
    fn of(subnet: &e::Subnet) -> Result<Self> {
        let id = subnet
            .subnet_id()
            .ok_or(AwsPluginError::MissingField("subnet.subnet_id"))?;
        let vpc = subnet
            .vpc_id()
            .filter(|vpc| !vpc.is_empty())
            .ok_or(AwsPluginError::MissingField("subnet.vpc_id"))?;
        let zone = subnet
            .availability_zone()
            .ok_or(AwsPluginError::MissingField("subnet.availability_zone"))?;
        Ok(Self {
            subnet: SubnetId::new(id)?,
            vpc: vpc.to_owned(),
            zone: zone.to_owned(),
        })
    }
}

pub(crate) fn filter(key: &str, value: &str) -> e::Filter {
    e::Filter::builder().name(key).values(value).build()
}

/// Whether EC2 refused a launch because it does not know the instance profile, or the role in it,
/// yet. IAM needs some seconds to tell it.
fn profile_unseen(err: &SdkError<RunInstancesError>) -> bool {
    let text = err.message().unwrap_or_default();
    has_code(err, "InvalidParameterValue")
        && (text.contains("Invalid IAM Instance Profile")
            || text.contains("has no associated IAM Roles"))
}

pub(crate) fn has_code<E, R>(err: &SdkError<E, R>, code: &str) -> bool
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
        AwsPluginError::NotFound(_) | AwsPluginError::NoInstance { .. } => true,
        AwsPluginError::Sdk(inner) => inner
            .downcast_ref::<DescribeErr>()
            .is_some_and(|e| e.code() == Some("InvalidInstanceID.NotFound")),
        _ => false,
    }
}

/// Say what a failed `RunInstances` leaves behind.
///
/// AWS has refused the request if it answered with a client error. Any other failure can hide an
/// instance that runs.
fn launch_failure(err: SdkError<RunInstancesError>, wanted: &Wanted<'_>) -> AwsPluginError {
    if let Some(refused) = classify(err.code(), err.message(), wanted) {
        return refused;
    }
    let refused = matches!(&err, SdkError::ConstructionFailure(_))
        || err
            .raw_response()
            .is_some_and(|response| response.status().is_client_error());
    let failure = AwsPluginError::sdk(err);
    if refused {
        failure
    } else {
        maybe_started(failure)
    }
}

fn maybe_started(failure: AwsPluginError) -> AwsPluginError {
    failure.leaving(
        "a Node may have been started all the same: look for it with `kleya list`, and terminate \
         it if it is not wanted"
            .into(),
    )
}

/// Deterministically select the preferred subnet by `(availability_zone, subnet_id)`.
#[must_use]
pub fn preferred_subnet(subnets: &[e::Subnet]) -> Option<&e::Subnet> {
    let placed = |s: &&e::Subnet| s.availability_zone().is_some() && s.subnet_id().is_some();
    subnets
        .iter()
        .filter(placed)
        .min_by_key(|s| (s.availability_zone(), s.subnet_id()))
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
/// Preserves the AMI's `RootDeviceName` and root EBS defaults (`VolumeType`, `Iops`,
/// `Throughput`) while setting `VolumeSize` to `disk_gib`, forcing `Encrypted = true`,
/// `DeleteOnTermination = true`, and omitting `KmsKeyId` (selecting AWS-managed `aws/ebs`).
///
/// # Errors
///
/// Returns [`AwsPluginError::MissingField`] if the AMI omits `RootDeviceName`, and
/// [`AwsPluginError::ConfigInvalid`] if `disk_gib` is out of range or smaller than the AMI.
pub fn build_encrypted_root_block_device_mapping(
    image: &e::Image,
    disk_gib: u32,
) -> Result<e::BlockDeviceMapping> {
    let volume_size = i32::try_from(check_disk_gib(disk_gib)?)
        .map_err(|_| AwsPluginError::ConfigInvalid("disk_gib is too large".into()))?;
    let root_name = image
        .root_device_name()
        .filter(|s| !s.is_empty())
        .ok_or(AwsPluginError::MissingField("image.root_device_name"))?;

    let existing_ebs = image
        .block_device_mappings()
        .iter()
        .find(|m| m.device_name() == Some(root_name))
        .and_then(e::BlockDeviceMapping::ebs);

    let image_size = existing_ebs.and_then(e::EbsBlockDevice::volume_size);
    if let Some(needed) = image_size.filter(|needed| *needed > volume_size) {
        return Err(AwsPluginError::ConfigInvalid(format!(
            "a disk of {disk_gib} GiB is too small for the AMI, which needs {needed} GiB: \
             pass --disk {needed} or more, or set disk_gib in [providers.aws]"
        )));
    }

    let mut ebs = e::EbsBlockDevice::builder()
        .volume_size(volume_size)
        .encrypted(true)
        .delete_on_termination(true);

    if let Some(src) = existing_ebs {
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

/// The backend `ec2`: one [`AwsEc2Provider`] for each request.
pub struct Ec2Backend {
    sdk: SdkConfig,
    cfg: AwsProviderConfig,
}

impl Ec2Backend {
    /// The backend for the account and region of `sdk`.
    #[must_use]
    pub const fn new(sdk: SdkConfig, cfg: AwsProviderConfig) -> Self {
        Self { sdk, cfg }
    }

    /// The backend with the credentials that `cfg` names.
    pub async fn connect(cfg: AwsProviderConfig) -> Self {
        Self::new(cfg.sdk().await, cfg)
    }

    async fn provider(&self) -> Result<AwsEc2Provider> {
        AwsEc2Provider::connect(&self.sdk, &self.cfg).await
    }
}

#[async_trait]
impl ComputeBackend for Ec2Backend {
    async fn preflight(&self, enrollment: Enrollment) -> Result<Verified> {
        let (scope, delivery_key) = match enrollment {
            Enrollment::Secret => {
                let (scope, key) = enrollment::preflight(&self.sdk, &self.cfg).await?;
                (scope, Some(key))
            }
            // It needs no setup, but the record of the Node has to say in which account it is.
            Enrollment::Fingerprint => {
                let provider = self.provider().await?;
                (provider.known_scope()?.to_owned(), None)
            }
        };
        Ok(Verified {
            scope,
            delivery_key,
        })
    }

    async fn launch(
        &self,
        spec: &NodeLaunchSpec,
        cancel: &CancellationToken,
    ) -> Result<LaunchOutcome> {
        let provider = self.provider().await?;
        provider.launch(spec, &self.cfg, cancel).await
    }

    async fn wait_running(
        &self,
        node_id: &ProviderNodeId,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<ProviderNode> {
        let provider = self.provider().await?;
        provider.wait_running(node_id, timeout, cancel).await
    }

    async fn list(&self, name: Option<&str>) -> Result<Vec<ProviderNode>> {
        self.provider().await?.list(name).await
    }

    async fn describe(&self, node_id: &ProviderNodeId) -> Result<ProviderNode> {
        self.provider().await?.describe(node_id).await
    }

    async fn find_by_nonce(&self, launch_nonce: &str) -> Result<Vec<ProviderNode>> {
        self.provider().await?.find_by_nonce(launch_nonce).await
    }

    async fn terminate(&self, node_id: &ProviderNodeId) -> Result<()> {
        self.provider().await?.terminate(node_id).await
    }

    async fn seal(&self, params: &EnrollmentSealParams<'_>) -> Result<String> {
        let request = SealRequest {
            region: &self.cfg.region,
            account_id: self.cfg.account_id.as_deref(),
            delivery_key: params.delivery_key,
            host_id: params.host_id.as_str(),
            nonce: params.nonce,
            controller: params.controller,
            node_endpoint: params.node_endpoint,
            secret_b64: params.secret_b64,
        };
        enrollment::seal(&self.sdk, &request).await
    }
}

impl AwsEc2Provider {
    /// The provider for `cfg` with the credentials of `sdk`. If the account is pinned, nothing but
    /// it is asked for before it is known to be the right one.
    ///
    /// # Errors
    ///
    /// Returns an error if the account is pinned, and is another one or not shown.
    pub async fn connect(sdk: &SdkConfig, cfg: &AwsProviderConfig) -> Result<Self> {
        let setup = match identity::resolve(sdk, cfg.account_id.as_deref()).await {
            Ok(identity) => {
                let place = Place::of(&identity, &cfg.region, cfg.profile.as_deref());
                Some(Setup::new(sdk, place))
            }
            Err(err) if cfg.account_id.is_some() => return Err(err),
            Err(_) => None,
        };
        let scope = setup
            .as_ref()
            .map_or_else(|| cfg.region.clone(), |setup| setup.place().scope());
        Ok(Self {
            ec2: Ec2Client::new(sdk),
            ssm: SsmClient::new(sdk),
            region: cfg.region.clone(),
            scope,
            setup,
            is_aws: asks_aws_itself(sdk),
        })
    }

    /// The account and region, if AWS has named the account. Otherwise [`Self::scope`] has only
    /// the region.
    fn verified_scope(&self) -> Option<&str> {
        self.setup.as_ref().map(|_| self.scope.as_str())
    }

    /// The same for a launch, which is refused without an account.
    fn known_scope(&self) -> Result<&str> {
        self.verified_scope().ok_or_else(|| {
            AwsPluginError::MissingField("sts.account").leaving(
                "nothing was started, because AWS did not say to which account these credentials \
                 belong, and the record of the Node would not say where it is. See what \
                 `aws sts get-caller-identity` says, and launch again"
                    .into(),
            )
        })
    }

    /// That EC2 does not know `node_id`. Only AWS itself can say so about a scope: an emulator knows
    /// no instance of the account whose ID it repeats.
    fn no_instance(&self, node_id: &ProviderNodeId) -> AwsPluginError {
        let scope = self.verified_scope().filter(|_| self.is_aws);
        let place = if self.is_aws {
            ""
        } else {
            " at the endpoint that is configured in place of AWS"
        };
        AwsPluginError::NoInstance {
            instance: node_id.to_string(),
            region: format!("{}{place}", self.region),
            scope: scope.map(str::to_owned),
        }
    }

    /// Resolve the AMI ID for `instance_type` from explicit `ami_id` or SSM parameter alias.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] for an unknown alias or one that does not fit the
    /// type, or SDK/SSM errors.
    pub async fn resolve_ami(&self, cfg: &AwsProviderConfig, instance_type: &str) -> Result<AmiId> {
        if let Some(explicit) = &cfg.ami_id {
            return Ok(AmiId::new(explicit)?);
        }
        let param = architecture::image_for(instance_type, cfg)?.ami_parameter();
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
    /// Returns [`AwsPluginError::NotFound`] if the AMI does not exist,
    /// [`AwsPluginError::ConfigInvalid`] if `instance_type` cannot run it, or SDK errors.
    pub async fn resolve_encrypted_root_mapping(
        &self,
        ami_id: &AmiId,
        instance_type: &str,
        disk_gib: u32,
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
        if let Some(found) = image.architecture() {
            architecture::check_image(instance_type, ami_id.as_str(), found.as_str())?;
        }
        build_encrypted_root_block_device_mapping(image, disk_gib)
    }

    /// Resolve the default VPC's deterministic preferred subnet.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::NotFound`] if no default VPC or subnet exists.
    pub async fn resolve_default_placement(&self) -> Result<Placement> {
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
        let subnet = preferred_subnet(subs.subnets()).ok_or_else(|| {
            AwsPluginError::NotFound(format!(
                "no subnet in default VPC of region {}",
                self.region
            ))
        })?;
        Placement::of(subnet)
    }

    /// Resolve the configured subnet, or else the one of the default VPC.
    async fn resolve_placement(&self, cfg: &AwsProviderConfig) -> Result<Placement> {
        let Some(configured) = &cfg.subnet_id else {
            return self.resolve_default_placement().await;
        };
        let subnet = SubnetId::new(configured)?;
        let out = self
            .ec2
            .describe_subnets()
            .subnet_ids(subnet.as_str())
            .send()
            .await
            .map_err(AwsPluginError::sdk)?;
        let found = out.subnets().first();
        Placement::of(found.ok_or(AwsPluginError::MissingField("subnet"))?)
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

    /// Reuse or create the zero-ingress `kleya-service` security group in `vpc`.
    ///
    /// A new group gets kleya's tags in the call that creates it.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::ConfigInvalid`] if an existing group permits ingress.
    pub async fn ensure_service_security_group(
        &self,
        vpc: &str,
        cancel: &CancellationToken,
    ) -> Result<SecurityGroupId> {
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
            .tag_specifications(run_request::group_tags(
                SERVICE_SECURITY_GROUP_NAME,
                &self.region,
            ))
            .send()
            .await;
        if let Err(err) = created {
            if !has_code(&err, "InvalidGroup.Duplicate") {
                return Err(AwsPluginError::sdk(err));
            }
        }
        // EC2 does not show a new group at once.
        let patience = Patience::of(SECURITY_GROUP_VISIBLE_SECONDS_MAX, cancel);
        loop {
            let found = self.find_service_group(SERVICE_SECURITY_GROUP_NAME, vpc);
            if let Some(group) = found.await? {
                return Ok(group);
            }
            if !patience.again().await? {
                let missing = AwsPluginError::MissingField("service security group after creation");
                return Err(missing.leaving(format!(
                    "no Node was started. The security group {SERVICE_SECURITY_GROUP_NAME} was \
                     made in {vpc}, but EC2 does not show it yet: launch again in a minute"
                )));
            }
        }
    }

    /// The instance profile for a launch, which gives a Node the right to open its secret.
    async fn enrollment_profile(
        &self,
        enrollment: Enrollment,
        cfg: &AwsProviderConfig,
    ) -> Result<Option<String>> {
        if enrollment != Enrollment::Secret {
            return Ok(None);
        }
        if let Some(configured) = &cfg.instance_profile_arn {
            return Ok(Some(configured.clone()));
        }
        // The tags are read again here: this is where a Node gets the rights of the role.
        let setup = self.setup.as_ref();
        let setup = setup.ok_or(AwsPluginError::MissingField("sts.account"))?;
        Ok(Some(setup.enrollment().await?.profile_arn))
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
        cancel: &CancellationToken,
    ) -> Result<LaunchOutcome> {
        spec.validate()?;
        cfg.validate()?;
        let purchase = Purchase::resolve(spec.market, cfg)?;
        let disk_gib = check_disk_gib(spec.disk_gib.unwrap_or(cfg.disk_gib))?;
        let instance_type = spec.instance_type.as_deref().unwrap_or(&cfg.instance_type);
        // First, because whoever has set the wrong image may need no other binaries.
        if cfg.ami_id.is_none() {
            architecture::image_for(instance_type, cfg)?;
        }
        check_binaries(spec, cfg, instance_type)?;
        let user_data_b64 = render_encoded_user_data(spec, cfg)?;
        self.known_scope()?;
        let ami_id = self.resolve_ami(cfg, instance_type).await?;
        let root_mapping = self
            .resolve_encrypted_root_mapping(&ami_id, instance_type, disk_gib)
            .await?;
        let placement = self.resolve_placement(cfg).await?;
        let profile_arn = self.enrollment_profile(spec.enrollment, cfg).await?;

        if spec.dry_run {
            let root_dev = root_mapping.device_name().unwrap_or("root");
            return Ok(LaunchOutcome::DryRun(format!(
                "dry-run aws launch name={} backend={} region={} zone={} \
                 instance_type={instance_type} market={} disk_gib={disk_gib} ami={ami_id} subnet={} \
                 root={root_dev}(encrypted=true,delete_on_termination=true)",
                spec.name,
                Backend::Ec2.name(),
                self.region,
                placement.zone,
                purchase.market(),
                placement.subnet,
            )));
        }

        let plan = RunPlan {
            name: &spec.name,
            launch_nonce: &spec.launch_nonce,
            ami_id,
            instance_type,
            purchase,
            subnet_id: placement.subnet.as_str(),
            security_group: self
                .ensure_service_security_group(&placement.vpc, cancel)
                .await?,
            root_mapping,
            profile_arn,
            user_data_b64,
        };
        self.start(plan, &placement.zone, cancel).await
    }

    /// Start the instance. A failure says whether one can run all the same.
    ///
    /// Repeating the request is safe: it was refused, and it has the same client token.
    async fn start(
        &self,
        plan: RunPlan<'_>,
        zone: &str,
        cancel: &CancellationToken,
    ) -> Result<LaunchOutcome> {
        let wanted = Wanted {
            instance_type: plan.instance_type,
            purchase: plan.purchase,
            region: &self.region,
            zone,
            name: plan.name,
        };
        let with_profile = plan.profile_arn.is_some();
        let request = run_request::build(&self.ec2, plan);
        let patience = Patience::of(IAM_PROPAGATION_SECONDS_MAX, cancel);
        let out = loop {
            match request.clone().send().await {
                Ok(out) => break out,
                Err(err) if with_profile && profile_unseen(&err) && patience.again().await? => {}
                Err(err) => return Err(launch_failure(err, &wanted)),
            }
        };
        let [instance] = out.instances() else {
            return Err(maybe_started(AwsPluginError::MissingField(
                "exactly one launched instance",
            )));
        };
        let node = map_instance(instance, &self.scope).map_err(maybe_started)?;
        Ok(LaunchOutcome::Created(node))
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
                // EC2 takes `*` and `?` in the filter for any characters.
                if name.is_none_or(|name| name_tag(instance) == Some(name)) {
                    nodes.push(map_instance(instance, &self.scope)?);
                }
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
        let instance = self.describe_instance(node_id).await?;
        map_instance(&instance, &self.scope)
    }

    async fn describe_instance(&self, node_id: &ProviderNodeId) -> Result<e::Instance> {
        let out = self
            .ec2
            .describe_instances()
            .instance_ids(node_id.as_str())
            .send()
            .await
            .map_err(|err| {
                if has_code(&err, "InvalidInstanceID.NotFound") {
                    self.no_instance(node_id)
                } else if has_code(&err, "InvalidInstanceID.Malformed") {
                    AwsPluginError::NotFound(format!(
                        "instance {node_id} not found in {}",
                        self.region
                    ))
                } else {
                    AwsPluginError::sdk(err)
                }
            })?;
        out.reservations()
            .first()
            .and_then(|r| r.instances().first())
            .cloned()
            .ok_or_else(|| {
                AwsPluginError::NotFound(format!(
                    "instance {} not found in {}",
                    node_id, self.region
                ))
            })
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
                Ok(node) if node.state.has_ended() || node.state == ProviderNodeState::Stopped => {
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
    /// Cancels its spot request first, because AWS answers the end of an instance with a new one
    /// while a persistent request is open. Repeating a call that failed completes it.
    ///
    /// # Errors
    ///
    /// Returns [`AwsPluginError::NoInstance`] if the instance does not exist,
    /// [`AwsPluginError::Unmanaged`] if it has not ended and lacks `kleya:managed=true`, or SDK
    /// errors. Each says what still runs.
    pub async fn terminate(&self, node_id: &ProviderNodeId) -> Result<()> {
        let instance = self.describe_instance(node_id).await?;
        // EC2 takes the tags off an instance that has ended while it still shows it. Its request
        // has tags of its own.
        let was_ended = has_ended(&instance);
        if !was_ended && !map_instance(&instance, &self.scope)?.managed {
            return Err(AwsPluginError::Unmanaged(format!(
                "instance {node_id} is not managed by kleya"
            )));
        }
        let ended = self.end_spot_request(&instance).await.map_err(|err| {
            let request = instance.spot_instance_request_id().unwrap_or("unknown");
            let state = if was_ended {
                "has ended, but"
            } else {
                "was not terminated, because"
            };
            err.leaving(format!(
                "{node_id} {state} it is not certain that its spot request {request} starts no \
                 other instance"
            ))
        })?;
        if !was_ended {
            self.end_instance(node_id, ended.cancelled.as_deref())
                .await?;
        }
        match ended.replacement {
            Some(other) => self.check_replacement(node_id, &other).await,
            None => Ok(()),
        }
    }

    /// Terminate an instance whose spot request, `cancelled`, has just been cancelled, if it had
    /// one.
    async fn end_instance(&self, node_id: &ProviderNodeId, cancelled: Option<&str>) -> Result<()> {
        let request = self.ec2.terminate_instances();
        let answer = request.instance_ids(node_id.as_str()).send().await;
        answer.map(|_| ()).map_err(|err| {
            let cancelled = cancelled.map_or_else(String::new, |request| {
                format!("the spot request {request} is cancelled, but ")
            });
            AwsPluginError::sdk(err).leaving(format!(
                "{cancelled}{node_id} may still run: repeat the command"
            ))
        })
    }

    /// Name the instance that a spot request had started in place of `ended`, unless it has
    /// ended too. It is not touched: nobody asked for its end.
    async fn check_replacement(
        &self,
        ended: &ProviderNodeId,
        other: &ProviderNodeId,
    ) -> Result<()> {
        assert_ne!(ended, other, "a replacement is another instance");
        // One that cannot be read is named as well: it can be too new to be shown.
        let found = self.describe_instance(other).await.ok();
        if found.as_ref().is_some_and(has_ended) {
            return Ok(());
        }
        // AWS does not promise it the tags of a Node, and `kleya` refuses one without them.
        let managed = found
            .and_then(|instance| map_instance(&instance, &self.scope).ok())
            .is_some_and(|node| node.managed);
        let way_on = if managed {
            format!("kleya terminate {other}")
        } else {
            let region = &self.region;
            format!("aws ec2 terminate-instances --region {region} --instance-ids {other}")
        };
        Err(AwsPluginError::Replaced {
            ended: ended.as_str().to_owned(),
            other: other.as_str().to_owned(),
            way_on,
        })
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

        let mapping = build_encrypted_root_block_device_mapping(&img, 100).unwrap();
        assert_eq!(mapping.device_name(), Some("/dev/xvda"));
        let ebs = mapping.ebs().unwrap();
        assert_eq!(ebs.encrypted(), Some(true));
        assert_eq!(ebs.delete_on_termination(), Some(true));
        assert!(ebs.kms_key_id().is_none());
        assert_eq!(ebs.volume_size(), Some(100));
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
        let mapping = build_encrypted_root_block_device_mapping(&minimal, 8).unwrap();
        assert_eq!(mapping.device_name(), Some("/dev/nvme0n1"));
        let ebs = mapping.ebs().unwrap();
        assert_eq!(ebs.encrypted(), Some(true));
        assert_eq!(ebs.delete_on_termination(), Some(true));
        assert!(ebs.kms_key_id().is_none());

        let broken = e::Image::builder()
            .image_id("ami-0123456789abcdef0")
            .build();
        assert!(build_encrypted_root_block_device_mapping(&broken, 8).is_err());
    }

    #[test]
    fn a_disk_may_not_be_smaller_than_the_image() {
        let root = e::EbsBlockDevice::builder().volume_size(30).build();
        let image = e::Image::builder()
            .root_device_name("/dev/xvda")
            .block_device_mappings(
                e::BlockDeviceMapping::builder()
                    .device_name("/dev/xvda")
                    .ebs(root)
                    .build(),
            )
            .build();
        for gib in [30, 31, 16_383, 16_384] {
            let mapping = build_encrypted_root_block_device_mapping(&image, gib).unwrap();
            let size = mapping.ebs().unwrap().volume_size().unwrap();
            assert_eq!(size, i32::try_from(gib).unwrap());
        }
        let err = build_encrypted_root_block_device_mapping(&image, 29).unwrap_err();
        assert_eq!(err.code(), node_core::ProviderErrorCode::ConfigInvalid);
        assert!(err.to_string().contains("--disk 30"), "{err}");
        assert!(build_encrypted_root_block_device_mapping(&image, 16_385).is_err());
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
        assert_eq!(
            preferred_subnet(&list).and_then(e::Subnet::subnet_id),
            Some("subnet-00000002")
        );
        list.reverse();
        assert_eq!(
            preferred_subnet(&list).and_then(e::Subnet::subnet_id),
            Some("subnet-00000002")
        );
        assert!(preferred_subnet(&[]).is_none());
    }
}
