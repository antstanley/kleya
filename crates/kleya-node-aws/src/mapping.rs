//! Mapping between EC2 instances and provider-neutral [`ProviderNode`] records.

use crate::{backend::Backend, AwsPluginError, Result};
use aws_sdk_ec2::{primitives::DateTimeFormat, types as e};
use kleya_core::{
    model::{instance::InstanceId, market::MarketKind},
    remote::NodeKind,
};
use node_core::{is_node_name, ProviderNode, ProviderNodeId, ProviderNodeState};

/// The `Name` tag of an instance, as it is.
pub(crate) fn name_tag(instance: &e::Instance) -> Option<&str> {
    let mut tags = instance.tags().iter();
    tags.find(|tag| tag.key() == Some("Name"))
        .and_then(e::Tag::value)
}

/// The market of an instance. AWS names a life cycle only for one that is not on demand.
fn market_of(instance: &e::Instance) -> Option<MarketKind> {
    match instance.instance_lifecycle() {
        None => Some(MarketKind::OnDemand),
        Some(e::InstanceLifecycleType::Spot) => Some(MarketKind::Spot),
        Some(_) => None,
    }
}

/// When the instance was started last, in RFC 3339.
fn started_at(instance: &e::Instance) -> Result<Option<String>> {
    let started = instance.launch_time();
    let shown = started.map(|time| time.fmt(DateTimeFormat::DateTime));
    shown.transpose().map_err(AwsPluginError::sdk)
}

/// Validate management tags and map one EC2 instance to [`ProviderNode`].
///
/// Rejects duplicate management tags or unsupported `kleya:transport` values.
///
/// # Errors
///
/// Returns [`AwsPluginError::MissingField`] if `instance_id` is absent or malformed,
/// or [`AwsPluginError::ConfigInvalid`] if Kleya management tags are ambiguous.
///
/// # Panics
///
/// Panics if `scope` is empty.
pub fn map_instance(instance: &e::Instance, scope: &str) -> Result<ProviderNode> {
    assert_ne!(scope, "", "scope must not be empty");
    let raw_id = instance
        .instance_id()
        .ok_or(AwsPluginError::MissingField("instance_id"))?;
    InstanceId::new(raw_id)?;
    let node_id = ProviderNodeId::new(raw_id)?;

    let mut managed = false;
    for key in ["kleya:managed", "kleya:transport"] {
        let mut tags = instance.tags().iter().filter(|t| t.key() == Some(key));
        if let Some(tag) = tags.next() {
            let value = tag.value().ok_or_else(|| {
                AwsPluginError::ConfigInvalid("missing management tag value".into())
            })?;
            if tags.next().is_some() || value.is_empty() {
                return Err(AwsPluginError::ConfigInvalid(
                    "ambiguous management tags".into(),
                ));
            }
            match key {
                "kleya:managed" => managed = value == "true",
                "kleya:transport" if value != "iroh" => {
                    return Err(AwsPluginError::ConfigInvalid(
                        "unsupported kleya:transport tag".into(),
                    ));
                }
                _ => {}
            }
        }
    }

    // Somebody can have renamed it to what `kleya launch` would refuse.
    let name = name_tag(instance).filter(|name| is_node_name(name));

    let instance_type = instance.instance_type().map(|ty| ty.as_str().to_owned());

    let node = ProviderNode {
        provider: "aws".into(),
        scope: scope.to_owned(),
        node_id,
        name: name.map(str::to_owned),
        backend: Backend::Ec2.wire_name()?,
        node_kind: NodeKind::AwsEc2,
        state: state_of(instance),
        managed,
        instance_type: instance_type.clone(),
        market: market_of(instance),
        started_at: started_at(instance)?,
        expires_at: None,
        reclaimed: is_reclaimed(instance),
        summary: instance_type,
    };
    node.validate()?;
    Ok(node)
}

/// Whether EC2 has stopped or terminated a spot instance to have its capacity back.
fn is_reclaimed(instance: &e::Instance) -> bool {
    let reason = instance.state_reason().and_then(e::StateReason::code);
    matches!(
        reason,
        Some("Server.SpotInstanceTermination" | "Server.SpotInstanceShutdown")
    )
}

fn state_of(instance: &e::Instance) -> ProviderNodeState {
    match instance.state().and_then(e::InstanceState::name) {
        Some(e::InstanceStateName::Pending) => ProviderNodeState::Pending,
        Some(e::InstanceStateName::Running) => ProviderNodeState::Running,
        Some(e::InstanceStateName::Stopping) => ProviderNodeState::Stopping,
        Some(e::InstanceStateName::Stopped) => ProviderNodeState::Stopped,
        Some(e::InstanceStateName::ShuttingDown) => ProviderNodeState::Terminating,
        Some(e::InstanceStateName::Terminated) => ProviderNodeState::Terminated,
        Some(_) | None => ProviderNodeState::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_managed_iroh_instance() {
        let inst = e::Instance::builder()
            .instance_id("i-0123456789abcdef0")
            .instance_type(e::InstanceType::M8gXlarge)
            .state(
                e::InstanceState::builder()
                    .name(e::InstanceStateName::Running)
                    .build(),
            )
            .tags(e::Tag::builder().key("Name").value("devbox").build())
            .tags(e::Tag::builder().key("kleya:managed").value("true").build())
            .tags(
                e::Tag::builder()
                    .key("kleya:transport")
                    .value("iroh")
                    .build(),
            )
            .build();
        let node = map_instance(&inst, "123456789012/eu-west-1").unwrap();
        assert_eq!(node.provider, "aws");
        assert_eq!(node.node_id.as_str(), "i-0123456789abcdef0");
        assert_eq!(node.name.as_deref(), Some("devbox"));
        assert_eq!(node.state, ProviderNodeState::Running);
        assert!(node.managed);
        assert_eq!(node.summary.as_deref(), Some("m8g.xlarge"));
        assert_eq!(node.instance_type.as_deref(), Some("m8g.xlarge"));
        assert_eq!(node.backend.as_str(), "ec2");
        assert_eq!(node.node_kind, NodeKind::AwsEc2);
        assert_eq!((node.started_at, node.expires_at), (None, None));
    }

    #[test]
    fn market_and_start_of_an_instance_are_shown() {
        use e::InstanceLifecycleType::{Scheduled, Spot};
        for (lifecycle, market) in [
            (None, Some(MarketKind::OnDemand)),
            (Some(Spot), Some(MarketKind::Spot)),
            (Some(Scheduled), None),
        ] {
            let instance = e::Instance::builder()
                .instance_id("i-0123456789abcdef0")
                .set_instance_lifecycle(lifecycle)
                .launch_time(aws_sdk_ec2::primitives::DateTime::from_secs(1_798_358_400))
                .build();
            let node = map_instance(&instance, "acct/eu-west-1").unwrap();
            assert_eq!(node.market, market);
            assert_eq!(node.started_at.as_deref(), Some("2026-12-27T08:00:00Z"));
        }
    }

    #[test]
    fn only_a_reason_of_spot_says_that_the_capacity_was_taken_back() {
        for (code, expected) in [
            (Some("Server.SpotInstanceTermination"), true),
            (Some("Server.SpotInstanceShutdown"), true),
            (Some("Client.UserInitiatedShutdown"), false),
            (Some("Client.InstanceInitiatedShutdown"), false),
            (None, false),
        ] {
            let reason = code.map(|code| e::StateReason::builder().code(code).build());
            let instance = e::Instance::builder()
                .instance_id("i-0123456789abcdef0")
                .set_state_reason(reason)
                .build();
            let node = map_instance(&instance, "123456789012/eu-west-1").unwrap();
            assert_eq!(node.reclaimed, expected, "{code:?}");
        }
    }

    /// An instance that shuts down never comes back, and one that stops can.
    #[test]
    fn every_state_of_an_instance_is_told_apart() {
        use e::InstanceStateName as Name;
        for (name, state) in [
            (Name::Pending, ProviderNodeState::Pending),
            (Name::Running, ProviderNodeState::Running),
            (Name::Stopping, ProviderNodeState::Stopping),
            (Name::Stopped, ProviderNodeState::Stopped),
            (Name::ShuttingDown, ProviderNodeState::Terminating),
            (Name::Terminated, ProviderNodeState::Terminated),
            (Name::from("resting"), ProviderNodeState::Unknown),
        ] {
            let shown = e::InstanceState::builder().name(name.clone()).build();
            let instance = e::Instance::builder()
                .instance_id("i-0123456789abcdef0")
                .state(shown)
                .build();
            let node = map_instance(&instance, "123456789012/eu-west-1").unwrap();
            assert_eq!(node.state, state, "{name:?}");
        }
    }

    #[test]
    fn rejects_duplicate_or_unsupported_transport_tags() {
        let dup_tag = e::Tag::builder()
            .key("kleya:transport")
            .value("iroh")
            .build();
        let dup = e::Instance::builder()
            .instance_id("i-deadbeef")
            .tags(dup_tag.clone())
            .tags(dup_tag)
            .build();
        assert!(map_instance(&dup, "acct/eu-west-1").is_err());

        let ssh = e::Instance::builder()
            .instance_id("i-deadbeef")
            .tags(
                e::Tag::builder()
                    .key("kleya:transport")
                    .value("ssh")
                    .build(),
            )
            .build();
        assert!(map_instance(&ssh, "acct/eu-west-1").is_err());
    }
}
