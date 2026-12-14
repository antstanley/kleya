//! Service launches have no SSH key, template or ingress authorization.
use super::{
    e, has_code, sdk, AwsEc2, AwsError, Instance, MarketKind, Result, SecurityGroupId,
    ServiceLaunch, SpotType, SubnetId,
};
use kleya_core::{remote::Enrollment, Error};

fn invalid(reason: &str) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}
fn filter(key: &str, value: &str) -> e::Filter {
    e::Filter::builder().name(key).values(value).build()
}

fn check_group(group: &e::SecurityGroup, vpc: &str) -> Result<SecurityGroupId> {
    let egress = group.ip_permissions_egress().iter().any(|rule| {
        rule.ip_protocol() == Some("-1")
            && rule
                .ip_ranges()
                .iter()
                .any(|r| r.cidr_ip() == Some("0.0.0.0/0"))
    });
    if group.vpc_id() != Some(vpc) || !group.ip_permissions().is_empty() || !egress {
        return Err(invalid("kleya-service must be in the selected VPC with no ingress and unrestricted outbound IPv4"));
    }
    SecurityGroupId::new(group.group_id().ok_or(AwsError::MissingField("group_id"))?)
}

impl AwsEc2 {
    async fn find_group(&self, name: &str, vpc: &str) -> Result<Option<SecurityGroupId>> {
        let out = self
            .ec2
            .describe_security_groups()
            .filters(filter("group-name", name))
            .filters(filter("vpc-id", vpc))
            .send()
            .await
            .map_err(sdk)?;
        match out.security_groups() {
            [] => Ok(None),
            [group] => check_group(group, vpc).map(Some),
            _ => Err(invalid("ambiguous service security group")),
        }
    }

    pub(super) async fn service_group(
        &self,
        name: &str,
        subnet: &SubnetId,
    ) -> Result<SecurityGroupId> {
        let out = self
            .ec2
            .describe_subnets()
            .subnet_ids(subnet.as_str())
            .send()
            .await
            .map_err(sdk)?;
        let vpc = out
            .subnets()
            .first()
            .and_then(e::Subnet::vpc_id)
            .ok_or(AwsError::MissingField("subnet VPC"))?;
        if let Some(group) = self.find_group(name, vpc).await? {
            return Ok(group);
        }
        let result = self
            .ec2
            .create_security_group()
            .vpc_id(vpc)
            .group_name(name)
            .description("Kleya outbound-only service")
            .send()
            .await;
        if let Err(err) = result {
            if !has_code(&err, "InvalidGroup.Duplicate") {
                return Err(sdk(err).into());
            }
        }
        self.find_group(name, vpc)
            .await?
            .ok_or_else(|| AwsError::MissingField("service security group after creation").into())
    }

    pub(super) async fn submit_service(&self, request: &ServiceLaunch) -> Result<Instance> {
        request.validate()?;
        let tags = [
            ("Name", request.instance_name.as_str()),
            ("kleya:managed", "true"),
            ("kleya:transport", "iroh"),
        ]
        .map(|(k, v)| e::Tag::builder().key(k).value(v).build());
        let mut run = self
            .ec2
            .run_instances()
            .min_count(1)
            .max_count(1)
            .image_id(request.ami_id.as_str())
            .instance_type(e::InstanceType::from(request.instance_type.as_str()))
            .subnet_id(request.subnet_id.as_str())
            .security_group_ids(request.group.as_str())
            .client_token(&request.nonce)
            .user_data(&request.user_data_base64)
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
        if request.enrollment == Enrollment::Secret {
            let arn = std::env::var("KLEYA_AWS_ENROLLMENT_PROFILE_ARN")
                .map_err(|_| invalid("missing enrollment instance profile"))?;
            run = run.iam_instance_profile(
                e::IamInstanceProfileSpecification::builder()
                    .arn(arn)
                    .build(),
            );
        }
        if request.market == MarketKind::Spot {
            let options = match request.spot_type {
                Some(SpotType::Persistent) => e::SpotMarketOptions::builder()
                    .spot_instance_type(e::SpotInstanceType::Persistent)
                    .instance_interruption_behavior(e::InstanceInterruptionBehavior::Stop),
                _ => {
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
        let out = run.send().await.map_err(sdk)?;
        let [instance] = out.instances() else {
            return Err(AwsError::MissingField("exactly one instance").into());
        };
        crate::mapping::map_instance(instance)
            .ok_or_else(|| AwsError::MissingField("service instance fields").into())
    }

    pub(super) async fn recover_service(&self, nonce: &str) -> Result<Vec<Instance>> {
        let mut pages = self
            .ec2
            .describe_instances()
            .filters(filter("client-token", nonce))
            .into_paginator()
            .send();
        let mut result = vec![];
        while let Some(page) = pages.next().await {
            let page = page.map_err(sdk)?;
            for instance in page
                .reservations()
                .iter()
                .flat_map(e::Reservation::instances)
            {
                if instance.client_token() != Some(nonce) {
                    return Err(invalid("provider returned an unexpected launch token"));
                }
                result.push(selected(instance)?);
            }
        }
        Ok(result)
    }
}

pub(super) fn selected(instance: &e::Instance) -> Result<Instance> {
    for key in [
        "kleya:transport",
        "kleya:managed",
        "kleya:key",
        "kleya:template",
    ] {
        let mut tags = instance.tags().iter().filter(|t| t.key() == Some(key));
        if let Some(tag) = tags.next() {
            let value = tag
                .value()
                .ok_or_else(|| invalid("missing management tag value"))?;
            if tags.next().is_some() || value.is_empty() {
                return Err(invalid("ambiguous management tags"));
            }
            match key {
                "kleya:key" => {
                    kleya_core::model::key::KeyName::new(value)?;
                }
                "kleya:template" => {
                    kleya_core::model::template::TemplateName::new(value)?;
                }
                "kleya:transport" if value != "iroh" => {
                    return Err(invalid("unsupported transport tag"))
                }
                _ => {}
            }
        }
    }
    crate::mapping::map_instance(instance)
        .ok_or_else(|| AwsError::MissingField("instance fields").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validate_group_before_use() {
        let mut group = e::SecurityGroup::builder()
            .group_id("sg-12345678")
            .vpc_id("test")
            .ip_permissions_egress(
                e::IpPermission::builder()
                    .ip_protocol("-1")
                    .ip_ranges(e::IpRange::builder().cidr_ip("0.0.0.0/0").build())
                    .build(),
            )
            .build();
        assert!(check_group(&group, "test").is_ok());
        assert!(check_group(&group, "other").is_err());
        group.ip_permissions = Some(vec![e::IpPermission::builder().ip_protocol("tcp").build()]);
        assert!(check_group(&group, "test").is_err());
    }
    #[test]
    fn malformed_evidence_never_disappears() {
        let tag = e::Tag::builder()
            .key("kleya:transport")
            .value("iroh")
            .build();
        let instance = e::Instance::builder()
            .instance_id("i-deadbeef")
            .tags(tag.clone())
            .tags(tag)
            .build();
        assert!(selected(&instance).is_err());
    }
}
