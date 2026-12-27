//! What `kleya list` says about paired Nodes that the answer of the provider lacks.

use crate::bindings::BindingStore;
use kleya_core::{limits::LIST_MISSING_NODES_MAX, PluginName, Result};
use kleya_ipc::HostBindingState;
use node_core::ProviderNode;
use std::collections::BTreeSet;

/// One line about the paired Nodes of `provider` that are not among `listed`, if there are any.
///
/// The line is an extra: if the store cannot be read, the list is still right.
pub(crate) fn hint(provider: &PluginName, listed: &[ProviderNode]) -> Option<String> {
    let missing = missing(provider, listed).unwrap_or_else(|error| {
        tracing::debug!(%error, "cannot compare the list with the paired Nodes");
        Vec::new()
    });
    describe(provider, &missing)
}

/// The names and scopes of the missing Nodes, in the order of the store, which sorts by host ID.
fn missing(provider: &PluginName, listed: &[ProviderNode]) -> Result<Vec<String>> {
    let listed: BTreeSet<&str> = listed.iter().map(|node| node.node_id.as_str()).collect();
    let store = BindingStore::open_default()?;
    let mut bindings = store.list()?;
    bindings.retain(|binding| {
        binding.state == HostBindingState::Paired
            && binding.provider == *provider
            && !listed.contains(binding.host_id.as_str())
    });
    let mut missing = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let name = store.name_of(&binding.host_id)?;
        let name = name.unwrap_or(binding.host_id);
        missing.push(format!("{name} ({})", binding.scope));
    }
    Ok(missing)
}

fn describe(provider: &PluginName, missing: &[String]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    let named = &missing[..missing.len().min(LIST_MISSING_NODES_MAX)];
    let others = match missing.len() - named.len() {
        0 => String::new(),
        others => format!(" and {others} more"),
    };
    Some(format!(
        "paired, but not in this answer: {}{others}. They are in another region or account, or \
         were ended without kleya. 'kleya terminate NAME --provider {provider}' with the --region \
         and --profile of its launch removes the record of one that is gone, and asks before it \
         ends one that is not",
        named.join(", ")
    ))
}
