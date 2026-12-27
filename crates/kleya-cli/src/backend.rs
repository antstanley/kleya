//! The backend of a compute provider that a launch uses, and the Nodes of all of its backends.

use crate::{
    bindings::BindingStore,
    caller::Kleya,
    node::refuse_unmanaged,
    output,
    plugin::{Listed, NodeProviderClient},
};
use kleya_core::{
    model::instance::InstanceId, remote::Enrollment, util::shell_word, Error, ParsedConfig, Result,
};
use node_core::{
    BackendName, NodeBackendInfo, NodeProviderInfo, ProviderNode, ProviderNodeId, SpacesSupport,
};
use tokio_util::sync::CancellationToken;

/// The capability that holds Spaces on a Node.
const SPACES: &str = "spaces";

/// Most Nodes that are named if a name fits several.
const CHOICES_SHOWN_MAX: usize = 8;

/// What the operator chose for a launch. The plugin settles the rest.
pub(crate) struct Wanted<'a> {
    pub backend: Option<&'a BackendName>,
    pub enrollment: Option<Enrollment>,
    /// Whether a Space is to be attached to the Node.
    pub space: bool,
}

/// The backend of a launch and how its Node is enrolled.
#[derive(Debug)]
pub(crate) struct Settled {
    pub backend: NodeBackendInfo,
    pub enrollment: Enrollment,
    pub delivery_key: Option<String>,
}

/// Let the plugin settle backend and enrollment mode, and refuse what cannot work on that
/// backend. Nothing is started.
pub(crate) async fn settle(
    client: &mut NodeProviderClient,
    wanted: &Wanted<'_>,
    provider_config: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<Settled> {
    // It is asked first, so that a plugin of another version is found out before it starts a Node
    // in a reply that nobody could read.
    let info = client.describe_provider(cancel).await?;
    let (name, mode) = (wanted.backend, wanted.enrollment);
    let ready = client
        .enrollment_preflight(name.cloned(), mode, provider_config.clone(), cancel)
        .await?;
    let kept = name.is_none_or(|name| *name == ready.backend)
        && mode.is_none_or(|mode| mode == ready.enrollment);
    let backend = info
        .backend(&ready.backend)
        .filter(|backend| kept && backend.enrollment_modes.contains(&ready.enrollment))
        .ok_or_else(|| client.contradiction())?;
    if wanted.space && !can_mount(backend) {
        return Err(no_space(backend, &info));
    }
    Ok(Settled {
        backend: backend.clone(),
        enrollment: ready.enrollment,
        delivery_key: ready.delivery_key,
    })
}

/// Whether this kleya can put a Space on a Node of `backend`. It cannot make a local copy yet.
const fn can_mount(backend: &NodeBackendInfo) -> bool {
    match backend.spaces {
        SpacesSupport::Mount => true,
        SpacesSupport::Copy | SpacesSupport::None => false,
    }
}

fn no_space(backend: &NodeBackendInfo, info: &NodeProviderInfo) -> Error {
    let able = info.backends.iter().filter(|other| can_mount(other));
    let able: Vec<_> = able.map(|b| format!("--backend {}", b.name)).collect();
    let other = if able.is_empty() {
        String::new()
    } else {
        format!(", or choose {}", able.join(" or "))
    };
    Error::ConfigInvalid {
        reason: format!(
            "a Node of the backend '{}' cannot mount a Space, so none was launched: leave out \
             --space{other}",
            backend.name
        ),
    }
}

/// The capabilities to install on a Node of `backend`. `spaces` is left out, and stderr says so,
/// if the configuration enables it but the backend cannot use it.
pub(crate) fn capabilities(
    cfg: &ParsedConfig,
    space: bool,
    backend: &NodeBackendInfo,
) -> Vec<String> {
    assert!(!space || can_mount(backend), "refused before");
    let configured = cfg.enabled_capabilities.iter();
    let mut enabled: Vec<_> = configured.map(|c| c.as_str().to_owned()).collect();
    let named = enabled.iter().any(|name| name == SPACES);
    if space && !named {
        enabled.push(SPACES.into());
    } else if named && !can_mount(backend) {
        enabled.retain(|name| name != SPACES);
        output::hint(format_args!(
            "capability '{SPACES}' is not installed: a Node of the backend '{}' cannot mount a \
             Space",
            backend.name
        ));
    }
    enabled
}

/// Check that the Node runs on the backend that was settled. It is started by now, so the error
/// says how to end it. The caller has saved its binding before.
pub(crate) fn check_launched(
    node: &ProviderNode,
    settled: &BackendName,
    provider: &str,
) -> Result<()> {
    if node.backend == *settled {
        return Ok(());
    }
    let id = &node.node_id;
    Err(Error::Io(std::io::Error::other(format!(
        "compute provider plugin kleya-node-{provider} started the Node {id} on the backend '{}' \
         and not as settled on '{settled}'. It may cost money. To end it, run: {}",
        node.backend,
        terminate_command(id, provider)
    ))))
}

/// The command that ends the Node `id`, also if `provider` is not the configured one. The Node was
/// just launched with the options of the caller, so they find it.
pub(crate) fn terminate_command(id: &ProviderNodeId, provider: &str) -> String {
    let id = shell_word(id.as_str());
    format!("{Kleya} terminate {id} --provider {provider}")
}

/// The only Node called `handle` that has not ended, by what the provider answered to a request
/// for that name.
///
/// A plugin can ignore the name or take it for a pattern, so each Node is compared. One match
/// settles nothing if a backend was not read: that can have a Node of the same name.
pub(crate) fn only_named(listed: Listed, handle: &str, provider: &str) -> Result<ProviderNode> {
    let whole = listed.unread.is_empty();
    let (ended, nodes) = called(read_nodes(listed), handle);
    if nodes.is_empty() && !ended.is_empty() {
        output::hint(former_owners(&ended));
    }
    match nodes.as_slice() {
        many @ [_, _, ..] => {
            output::hint(choices(many));
            Err(ambiguous(handle, many))
        }
        [one] if whole => refuse_unmanaged(one).map(|()| one.clone()),
        [] if whole => Err(Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "provider".into(),
        }),
        found => Err(uncertain(found, handle, provider)),
    }
}

/// The Nodes with exactly this name: those that have ended, and the others.
fn called(mut nodes: Vec<ProviderNode>, name: &str) -> (Vec<ProviderNode>, Vec<ProviderNode>) {
    nodes.retain(|node| node.name.as_deref() == Some(name));
    nodes.into_iter().partition(|node| node.state.has_ended())
}

/// Not every backend was read, so `found` can lack the Node that is meant.
fn uncertain(found: &[ProviderNode], handle: &str, provider: &str) -> Error {
    let found = found
        .iter()
        .map(|node| format!(" It can be {} ({}).", node.node_id, node.backend));
    Error::PluginFailed {
        plugin: provider.to_owned(),
        code: "provider".into(),
        message: format!(
            "not every backend could be read, so it is not certain which Node is called \
             '{handle}'.{} Name the Node by its ID",
            found.collect::<String>()
        ),
    }
}

fn ambiguous(handle: &str, nodes: &[ProviderNode]) -> Error {
    let ids = nodes.iter().map(|node| node.node_id.as_str());
    let name = handle.to_owned();
    match ids.clone().map(InstanceId::new).collect() {
        Ok(candidates) => Error::AmbiguousHandle { name, candidates },
        Err(_) => Error::AmbiguousNodeHandle {
            name,
            candidates: ids.map(str::to_owned).collect(),
        },
    }
}

/// The Nodes that were read. stderr names each backend whose Nodes are missing among them.
pub(crate) fn read_nodes(listed: Listed) -> Vec<ProviderNode> {
    for unread in &listed.unread {
        output::hint(format_args!(
            "the Nodes of the backend '{}' could not be read and are missing here: {}",
            unread.backend, unread.reason
        ));
    }
    listed.nodes
}

/// The IDs to choose from if several Nodes have the name that was given, also in two backends.
fn choices(nodes: &[ProviderNode]) -> String {
    assert!(nodes.len() > 1, "there is something to choose");
    let shown = some_of(nodes, |node| {
        format!("{} ({}, {:?})", node.node_id, node.backend, node.state)
    });
    format!("name one by its ID: {shown}")
}

/// Which Nodes had the name that was given until they ended.
fn former_owners(ended: &[ProviderNode]) -> String {
    assert!(ended.iter().all(|node| node.state.has_ended()));
    let shown = some_of(ended, |node| node.node_id.to_string());
    let have = if ended.len() == 1 { "has" } else { "have" };
    format!("{shown} had this name and {have} ended")
}

/// The first [`CHOICES_SHOWN_MAX`] of `nodes`, each as `show` writes it, and how many more.
pub(crate) fn some_of(nodes: &[ProviderNode], show: impl Fn(&ProviderNode) -> String) -> String {
    let shown: Vec<_> = nodes.iter().take(CHOICES_SHOWN_MAX).map(show).collect();
    let more = nodes.len() - shown.len();
    let rest = if more == 0 {
        String::new()
    } else {
        let provider = &nodes[0].provider;
        format!(" and {more} more in `{Kleya} list --provider {provider}`")
    };
    format!("{}{rest}", shown.join(", "))
}

/// Give a Node that has no name at its provider the one that this host knows it by.
pub(crate) fn add_local_names(nodes: &mut [ProviderNode]) {
    if nodes.iter().all(|node| node.name.is_some()) {
        return;
    }
    let store = match BindingStore::open_default() {
        Ok(store) => store,
        Err(err) => {
            tracing::warn!(error = %err, "the names of Nodes on this host cannot be read");
            return;
        }
    };
    for node in nodes.iter_mut().filter(|node| node.name.is_none()) {
        let found = store.name_at(&node.provider, node.node_id.as_str());
        node.name = found.unwrap_or_else(|err| {
            tracing::warn!(node = %node.node_id, error = %err, "its binding cannot be read");
            None
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_core::remote::NodeKind;

    fn backend(name: &str, spaces: SpacesSupport) -> NodeBackendInfo {
        NodeBackendInfo {
            name: BackendName::new(name).unwrap(),
            node_kind: NodeKind::Container,
            enrollment_modes: vec![Enrollment::Fingerprint],
            markets: Vec::new(),
            spaces,
        }
    }

    #[test]
    fn the_refusal_of_a_space_names_the_backends_that_take_one() {
        let (none, copy) = (SpacesSupport::None, SpacesSupport::Copy);
        let mut info = NodeProviderInfo {
            provider: "mock".into(),
            protocol: node_core::NODE_PROVIDER_PROTOCOL.into(),
            version: "1".into(),
            backends: vec![backend("box", none), backend("cell", copy)],
        };
        let alone = no_space(&info.backends[0], &info).to_string();
        assert!(alone.ends_with("leave out --space"), "{alone}");
        for name in ["vm", "metal"] {
            info.backends.push(backend(name, SpacesSupport::Mount));
        }
        let text = no_space(&info.backends[0], &info).to_string();
        let way_on = "backend 'box' cannot mount a Space, so none was launched: leave out \
                      --space, or choose --backend vm or --backend metal";
        assert!(text.ends_with(way_on), "{text}");
    }

    #[test]
    fn at_most_eight_nodes_are_named_to_choose_from() {
        let node = |n: usize| -> ProviderNode {
            serde_json::from_value(serde_json::json!({
                "provider": "mock", "scope": "lab", "node_id": format!("n-{n}"),
                "backend": "vm", "node_kind": "container", "state": "running", "managed": true,
            }))
            .unwrap()
        };
        for (count, end) in [
            (2, "n-0 (vm, Running), n-1 (vm, Running)"),
            (CHOICES_SHOWN_MAX - 1, "n-6 (vm, Running)"),
            (CHOICES_SHOWN_MAX, "n-7 (vm, Running)"),
            (
                CHOICES_SHOWN_MAX + 1,
                "n-7 (vm, Running) and 1 more in `kleya list --provider mock`",
            ),
        ] {
            let nodes: Vec<_> = (0..count).map(node).collect();
            let text = choices(&nodes);
            assert!(text.ends_with(end), "{text}");
        }
    }

    #[test]
    fn nodes_that_had_a_name_are_named_by_their_ids() {
        let node = |n: usize| -> ProviderNode {
            serde_json::from_value(serde_json::json!({
                "provider": "mock", "scope": "lab", "node_id": format!("n-{n}"),
                "backend": "vm", "node_kind": "container", "state": "terminated", "managed": true,
            }))
            .unwrap()
        };
        let text = |count: usize| former_owners(&(0..count).map(node).collect::<Vec<_>>());
        assert_eq!(text(1), "n-0 had this name and has ended");
        assert_eq!(text(2), "n-0, n-1 had this name and have ended");
        let most = text(CHOICES_SHOWN_MAX + 1);
        let end = "n-7 and 1 more in `kleya list --provider mock` had this name and have ended";
        assert!(most.ends_with(end), "{most}");
    }

    #[test]
    fn a_node_on_another_backend_is_named_with_the_way_to_end_it() {
        let node: ProviderNode = serde_json::from_value(serde_json::json!({
            "provider": "mock", "scope": "lab", "node_id": "n 1", "backend": "vm",
            "node_kind": "container", "state": "pending", "managed": true,
        }))
        .unwrap();
        check_launched(&node, &BackendName::new("vm").unwrap(), "mock").unwrap();
        let other = BackendName::new("box").unwrap();
        let err = check_launched(&node, &other, "mock").unwrap_err();
        let told = "run: kleya terminate 'n 1' --provider mock";
        assert!(err.to_string().ends_with(told), "{err}");
    }

    #[test]
    fn spaces_are_installed_where_they_can_be_mounted() {
        let cfg = |enabled: &[&str]| {
            let mut raw = kleya_core::Config::default();
            raw.capabilities.enabled = enabled.iter().map(|&name| name.to_owned()).collect();
            raw.parse().unwrap()
        };
        let (vm, both) = (backend("vm", SpacesSupport::Mount), ["nodes", "spaces"]);
        assert_eq!(capabilities(&cfg(&both), false, &vm), both);
        assert_eq!(capabilities(&cfg(&both), true, &vm), both);
        assert_eq!(capabilities(&cfg(&["nodes"]), true, &vm), both);
        assert_eq!(capabilities(&cfg(&["nodes"]), false, &vm), ["nodes"]);
        for spaces in [SpacesSupport::None, SpacesSupport::Copy] {
            let other = backend("box", spaces);
            assert_eq!(capabilities(&cfg(&both), false, &other), ["nodes"]);
        }
    }
}
