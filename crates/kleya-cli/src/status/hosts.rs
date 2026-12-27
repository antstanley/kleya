//! Which hosts `kleya status` asks, and under which names.

use super::report::HostStatus;
use crate::bindings::BindingStore;
use kleya_core::{Error, PluginName, Result};
use kleya_ipc::{HostBinding, HostBindingState};
use std::collections::BTreeMap;

/// How the output calls the host that runs the command.
pub(super) const THIS_HOST: &str = "this-host";

/// One name under which a machine is paired.
#[derive(Debug, Clone)]
pub(super) struct Paired {
    pub(super) name: String,
    pub(super) binding: HostBinding,
}

/// A paired machine. One that is paired under several names is asked once.
#[derive(Debug, Clone)]
pub(super) struct Machine {
    /// In the order in which they are tried. A Node can refuse a name that another pairing has
    /// replaced. There is at least one.
    names: Vec<Paired>,
}

/// What is asked.
#[derive(Debug, Default)]
pub(super) struct Targets {
    pub(super) this_host: bool,
    pub(super) machines: Vec<Machine>,
    /// Host IDs of bindings that cannot be read.
    pub(super) unreadable: Vec<String>,
}

impl Machine {
    pub(super) fn names(&self) -> &[Paired] {
        &self.names
    }

    /// The name that is preferred.
    pub(super) fn name(&self) -> &str {
        self.names.first().map_or("-", |paired| &paired.name)
    }

    /// The names other than `name`.
    pub(super) fn names_beside(&self, name: &str) -> Vec<String> {
        let names = self.names.iter().map(|paired| paired.name.clone());
        names.filter(|other| other != name).collect()
    }

    pub(super) fn providers(&self) -> impl Iterator<Item = &PluginName> {
        self.names.iter().map(|paired| &paired.binding.provider)
    }

    /// What is shown if the Node is not asked at all.
    pub(super) fn not_asked(&self, why: &str) -> HostStatus {
        let mut host = HostStatus::of_node(self, 0);
        host.unknown(format!("was not asked, because {why}"));
        host
    }

    fn is(&self, binding: &HostBinding) -> bool {
        self.names.iter().any(|paired| {
            paired.binding.host_id == binding.host_id
                || (binding.node_endpoint.is_some()
                    && paired.binding.node_endpoint == binding.node_endpoint)
        })
    }
}

/// This host and every paired Node, or the Nodes that `handles` name.
pub(super) fn choose(handles: &[String]) -> Result<Targets> {
    let Some(store) = BindingStore::open_existing()? else {
        return match handles.first() {
            Some(handle) => Err(not_paired(handle)),
            None => Ok(Targets {
                this_host: true,
                ..Targets::default()
            }),
        };
    };
    choose_from(&store, handles)
}

fn choose_from(store: &BindingStore, handles: &[String]) -> Result<Targets> {
    let mut named = Vec::with_capacity(handles.len());
    for handle in handles {
        let binding = store.resolve(handle)?.ok_or_else(|| not_paired(handle))?;
        crate::bindings::refuse_revoked(&binding)?;
        if binding.state != HostBindingState::Paired {
            return Err(not_paired(handle));
        }
        named.push(binding);
    }
    // Without them, the Nodes still have their host IDs.
    let aliases = store.aliases().unwrap_or_else(|error| {
        tracing::warn!(%error, "the names of the Nodes cannot be read");
        BTreeMap::new()
    });
    let mut unreadable = Vec::new();
    let mut paired = Vec::new();
    for (host_id, binding) in store.every()? {
        match binding {
            Ok(binding) if binding.state == HostBindingState::Paired => {
                let name = printable_name(&aliases, &host_id);
                paired.push(Paired { name, binding });
            }
            Ok(_) => {}
            Err(_) => unreadable.push(host_id),
        }
    }
    paired.sort_by(|a, b| a.name.cmp(&b.name));
    if handles.is_empty() {
        return Ok(Targets {
            this_host: true,
            machines: by_machine(paired),
            unreadable,
        });
    }
    // Those that were named come first, so that they are also tried first.
    paired.sort_by_key(|it| {
        !named
            .iter()
            .any(|named| named.host_id == it.binding.host_id)
    });
    let mut machines = by_machine(paired);
    machines.retain(|machine| named.iter().any(|binding| machine.is(binding)));
    assert!(!machines.is_empty(), "each handle is paired");
    Ok(Targets {
        this_host: false,
        machines,
        unreadable: Vec::new(),
    })
}

fn not_paired(handle: &str) -> Error {
    Error::InstanceNotFound {
        name: handle.to_owned(),
        region: "local-bindings".into(),
    }
}

/// Put the names of each machine together, and keep their order.
fn by_machine(paired: Vec<Paired>) -> Vec<Machine> {
    let count = paired.len();
    let mut machines: Vec<Machine> = Vec::with_capacity(count);
    for paired in paired {
        match machines.iter_mut().find(|it| it.is(&paired.binding)) {
            Some(machine) => machine.names.push(paired),
            None => machines.push(Machine {
                names: vec![paired],
            }),
        }
    }
    assert_eq!(
        machines.iter().map(|it| it.names.len()).sum::<usize>(),
        count
    );
    machines
}

/// How the output calls the Node `host_id`: never by the word for this host.
fn printable_name(aliases: &BTreeMap<String, String>, host_id: &str) -> String {
    let names = aliases.iter().filter(|(_, id)| *id == host_id);
    let mut names = names.map(|(name, _)| name);
    let usable = names.find(|name| !name.is_empty() && *name != THIS_HOST);
    usable.map_or_else(|| host_id.to_owned(), Clone::clone)
}
