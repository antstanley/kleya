//! What a teardown asks EC2: whether Nodes are left, and for the security groups of launches.

use super::{
    plan::Tags,
    removal::{Group, Running, RunningKind},
    Place, Stepped,
};
use crate::{
    ec2::{filter, has_code, SERVICE_SECURITY_GROUP_NAME},
    limits::EC2_PAGE_ITEMS_MAX,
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

/// Every instance that `wanted` selects and that is not terminated.
///
/// A state that this version does not know counts as running.
async fn read_instances(ec2: &Client, wanted: e::Filter) -> Result<Vec<Running>> {
    let mut running = Vec::new();
    let mut pages = ec2
        .describe_instances()
        .filters(wanted)
        .into_paginator()
        .page_size(EC2_PAGE_ITEMS_MAX)
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|err| unlisted(AwsPluginError::sdk(err)))?;
        let reservations = page.reservations().iter();
        for instance in reservations.flat_map(e::Reservation::instances) {
            let state = instance.state().and_then(e::InstanceState::name);
            if state == Some(&e::InstanceStateName::Terminated) {
                continue;
            }
            let id = instance.instance_id();
            let tags = tags_of(instance.tags());
            let managed = tags
                .get("kleya:managed")
                .is_some_and(|value| value == "true");
            running.push(Running {
                name: tags.get("Name").cloned().unwrap_or_default(),
                id: id
                    .ok_or(AwsPluginError::MissingField("instance_id"))?
                    .into(),
                state: state.map_or("unknown", e::InstanceStateName::as_str).into(),
                kind: if managed {
                    RunningKind::Node
                } else {
                    RunningKind::Foreign
                },
            });
        }
    }
    Ok(running)
}

/// Every spot request of kleya's that can still start an instance, and that none of `nodes`
/// stands for.
async fn read_requests(ec2: &Client, nodes: &[Running]) -> Result<Vec<Running>> {
    let mut requests = Vec::new();
    let mut pages = ec2
        .describe_spot_instance_requests()
        .filters(filter("tag:kleya:managed", "true"))
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(|err| unlisted(AwsPluginError::sdk(err)))?;
        requests.extend(page.spot_instance_requests().iter().filter_map(|request| {
            use e::SpotInstanceState::{Cancelled, Closed, Failed};
            let ended = matches!(request.state(), Some(Cancelled | Closed | Failed));
            // `kleya terminate` ends the request of a Node with it. A persistent one outlives its
            // instance, and starts another, which need not have the tags of a Node.
            let known = request.instance_id().is_some_and(|id| {
                let mut nodes = nodes.iter();
                nodes.any(|node| node.id == id && node.kind == RunningKind::Node)
            });
            let state = request.state().map_or("unknown", |state| state.as_str());
            (!ended && !known).then(|| Running {
                name: name_of(request.tags()),
                id: request
                    .spot_instance_request_id()
                    .unwrap_or_default()
                    .into(),
                state: format!("{state} spot request"),
                kind: RunningKind::Request,
            })
        }));
    }
    Ok(requests)
}

/// Everything in the region that needs what a teardown removes: the instances of kleya's, those
/// of others with the instance profile of the Nodes, and the spot requests of kleya's that can
/// still start one.
///
/// EC2 shows the profile that an instance has now, also if it got that after its launch.
pub async fn read_running(ec2: &Client, place: &Place) -> Result<Vec<Running>> {
    let mut running = read_instances(ec2, filter("tag:kleya:managed", "true")).await?;
    let profile = filter("iam-instance-profile.arn", &place.node_profile_arn());
    for user in read_instances(ec2, profile).await? {
        // A Node has the tag and the profile.
        if !running.iter().any(|known| known.id == user.id) {
            running.push(user);
        }
    }
    let requests = read_requests(ec2, &running).await?;
    running.extend(requests);
    Ok(running)
}

fn unlisted(err: AwsPluginError) -> AwsPluginError {
    err.leaving(
        "nothing more is removed, because the Nodes and instances of the region cannot be listed"
            .into(),
    )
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
