//! A name belongs to one Node, and a new one does not get it as long as that Node is there.
//! `06-launch-and-connect.md` says why under "Names of Nodes".

use crate::{
    backend::some_of,
    bindings::{is_manual, BindingStore},
    output,
    plugin::NodeProviderClient,
};
use kleya_core::{util::shell_word, Error, PluginName, Result};
use kleya_ipc::HostBinding;
use node_core::ProviderNode;
use tokio_util::sync::CancellationToken;

/// Refuse `name` for a new Node if this host knows a Node by it, of whatever provider and state.
/// Creates nothing.
pub(crate) fn refuse_known_here(name: &str) -> Result<()> {
    let known = match BindingStore::open_existing()? {
        Some(store) => store.resolve(name)?,
        None => None,
    };
    known.map_or(Ok(()), |record| Err(taken_here(name, &record)))
}

fn taken_here(name: &str, record: &HostBinding) -> Error {
    let reason = if is_manual(&record.provider) {
        format!(
            "the name '{name}' is taken on this host by a Node that was enrolled by hand. Choose \
             another --name"
        )
    } else {
        format!(
            "the name '{name}' is taken on this host by {} ({}, {}). Choose another --name. If \
             that Node is gone, 'kleya terminate {} --provider {}' with the --region and \
             --profile of its launch removes its record",
            record.host_id,
            record.provider,
            record.scope,
            shell_word(name),
            record.provider
        )
    };
    Error::ConfigInvalid { reason }
}

/// Refuse `name` for a new Node if one at `provider` has it, which another host can have started.
///
/// A backend that could not be read does not stop the launch: who may not use it would otherwise
/// never get a name. Two Nodes can then have this one, and stderr says so. No command ends the
/// wrong one: this host keeps to its own, and others ask for an ID.
pub(crate) async fn refuse_known_at(
    client: &mut NodeProviderClient,
    provider: &PluginName,
    name: &str,
    pcfg: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<()> {
    let listed = client.list(Some(name.to_owned()), pcfg.clone(), cancel);
    let listed = listed.await?;
    if let Some(taken) = taken_at(provider, name, listed.nodes) {
        return Err(taken);
    }
    for unread in &listed.unread {
        output::hint(format_args!(
            "the backend '{}' could not be read, so a Node there can have the name '{name}' too: \
             {}",
            unread.backend, unread.reason
        ));
    }
    Ok(())
}

/// Why `name` cannot be given to a new Node, by what the provider has answered to a request for
/// that name. A plugin can ignore the name or take it for a pattern, so each Node is compared.
fn taken_at(provider: &PluginName, name: &str, mut nodes: Vec<ProviderNode>) -> Option<Error> {
    nodes.retain(|node| node.name.as_deref() == Some(name) && !node.state.has_ended());
    let first = nodes.first()?;
    let owners = some_of(&nodes, |node| {
        format!("{} ({:?})", node.node_id, node.state)
    });
    // It does not suggest to end one, because it can belong to somebody else.
    let reason = format!(
        "the name '{name}' is taken at {provider} by {owners} in {}. Choose another --name",
        first.scope
    );
    Some(Error::ConfigInvalid { reason })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn node(id: usize, name: &str, state: &str) -> ProviderNode {
        serde_json::from_value(serde_json::json!({
            "provider": "mock", "scope": "lab/west", "node_id": format!("n-{id}"), "name": name,
            "state": state, "managed": true, "backend": "vm", "node_kind": "container",
        }))
        .unwrap()
    }

    fn said(nodes: Vec<ProviderNode>) -> Option<String> {
        let mock = PluginName::new("mock").unwrap();
        taken_at(&mock, "dev", nodes).map(|error| error.to_string())
    }

    #[test]
    fn a_name_is_taken_until_its_node_has_ended() {
        for state in ["pending", "running", "stopping", "stopped", "unknown"] {
            let text = said(vec![node(2, "dev", "terminated"), node(1, "dev", state)]).unwrap();
            assert!(text.contains("is taken at mock by n-1 ("), "{text}");
            assert!(
                text.contains(") in lab/west. Choose another --name"),
                "{text}"
            );
            assert!(
                !text.contains("n-2") && !text.contains("terminate"),
                "{text}"
            );
        }
        for state in ["terminating", "terminated"] {
            assert_eq!(said(vec![node(1, "dev", state)]), None);
        }
        for other in ["Dev", "devbox", "dev ", "dev*"] {
            assert_eq!(said(vec![node(1, other, "running")]), None, "{other}");
        }
        assert_eq!(said(Vec::new()), None);
    }

    #[test]
    fn at_most_eight_owners_are_named() {
        let nodes = |count| (1..=count).map(|id| node(id, "dev", "running")).collect();
        assert!(!said(nodes(8)).unwrap().contains("more"));
        let text = said(nodes(9)).unwrap();
        assert!(text.contains("n-8 (Running) and 1 more in"), "{text}");
        assert!(!text.contains("n-9"), "{text}");
    }
}
