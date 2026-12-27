//! What a teardown asks EC2: whether Nodes are left, and for the security groups of launches.

use super::{
    plan::Tags,
    removal::{Group, Running},
    Place, Stepped,
};
use crate::{
    ec2::{filter, has_code, SERVICE_SECURITY_GROUP_NAME},
    AwsPluginError, Result,
};
use aws_sdk_ec2::{types as e, Client};

fn tags_of(tags: &[e::Tag]) -> Tags {
    let text = |part: Option<&str>| part.unwrap_or_default().to_owned();
    let pairs = tags.iter();
    pairs
        .map(|tag| (text(tag.key()), text(tag.value())))
        .collect()
}

fn name_of(tags: &[e::Tag]) -> String {
    tags_of(tags).remove("Name").unwrap_or_default()
}

/// Every instance of kleya's in the region that is not terminated, and every spot request that
/// can still start one.
///
/// A state that this version does not know counts as running.
pub async fn read_running(ec2: &Client) -> Result<Vec<Running>> {
    let managed = || filter("tag:kleya:managed", "true");
    let mut running = Vec::<Running>::new();
    let mut pages = ec2
        .describe_instances()
        .filters(managed())
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|err| unlisted(AwsPluginError::sdk(err)))?;
        let reservations = page.reservations().iter();
        for instance in reservations.flat_map(e::Reservation::instances) {
            let id = instance.instance_id().unwrap_or_default();
            let state = instance.state().and_then(e::InstanceState::name);
            if state != Some(&e::InstanceStateName::Terminated) {
                running.push(Running {
                    name: name_of(instance.tags()),
                    id: id.to_owned(),
                    state: state.map_or("unknown", e::InstanceStateName::as_str).into(),
                    request: false,
                });
            }
        }
    }
    let request = ec2.describe_spot_instance_requests().filters(managed());
    let mut requests = Vec::new();
    let mut pages = request.into_paginator().send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|err| unlisted(AwsPluginError::sdk(err)))?;
        requests.extend(page.spot_instance_requests().iter().filter_map(|request| {
            use e::SpotInstanceState::{Cancelled, Closed, Failed};
            let ended = matches!(request.state(), Some(Cancelled | Closed | Failed));
            // One with an instance is named by that. A persistent one outlives its instance, and
            // starts another.
            let known = request
                .instance_id()
                .is_some_and(|id| running.iter().any(|node| node.id == id));
            let state = request.state().map_or("unknown", |state| state.as_str());
            (!ended && !known).then(|| Running {
                name: name_of(request.tags()),
                id: request
                    .spot_instance_request_id()
                    .unwrap_or_default()
                    .into(),
                state: format!("{state} spot request"),
                request: true,
            })
        }));
    }
    running.extend(requests);
    Ok(running)
}

fn unlisted(err: AwsPluginError) -> AwsPluginError {
    err.leaving("nothing more is removed, because the Nodes of the region cannot be listed".into())
}

/// Read every security group with the name that a launch uses, in all VPCs of the region.
pub async fn read_groups(ec2: &Client) -> Result<Vec<Group>> {
    let mut groups = Vec::new();
    let mut pages = ec2
        .describe_security_groups()
        .filters(filter("group-name", SERVICE_SECURITY_GROUP_NAME))
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|err| {
            AwsPluginError::sdk(err).leaving("cannot list the security groups".into())
        })?;
        for group in page.security_groups() {
            let id = group.group_id();
            groups.push(Group {
                id: id.ok_or(AwsPluginError::MissingField("group_id"))?.into(),
                vpc: group.vpc_id().unwrap_or("no VPC").into(),
                tags: tags_of(group.tags()),
            });
        }
    }
    groups.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(groups)
}

/// Delete the security group `id`, unless something still uses it.
pub async fn delete_group(ec2: &Client, place: &Place, id: &str) -> Result<Stepped> {
    assert!(id.starts_with("sg-"), "a security group has an ID");
    match ec2.delete_security_group().group_id(id).send().await {
        Ok(_) => Ok(Stepped::Done),
        Err(err) if has_code(&err, "InvalidGroup.NotFound") => Ok(Stepped::Done),
        Err(err) if has_code(&err, "DependencyViolation") => Ok(Stepped::Pending(format!(
            "something still uses it. An instance lets go of it some minutes after its end. To \
             see what else does, run: aws ec2 describe-network-interfaces{} --region {} --filters \
             Name=group-id,Values={id}",
            place.profile_option(),
            place.region
        ))),
        Err(err) => Err(AwsPluginError::sdk(err)),
    }
}
