//! Which hosts `kleya status` asks, and under which names.

use super::report::HostStatus;
use crate::bindings::BindingStore;
use kleya_core::{Error, PluginName, Result};
use kleya_ipc::{HostBinding, HostBindingState};
use std::collections::{BTreeMap, BTreeSet};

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
    let every = store.every()?;
    let host_ids: BTreeSet<String> = every.iter().map(|(host_id, _)| host_id.clone()).collect();
    let mut unreadable = Vec::new();
    let mut paired = Vec::new();
    for (host_id, binding) in every {
        match binding {
            Ok(binding) if binding.state == HostBindingState::Paired => {
                let name = printable_name(&aliases, &host_ids, &host_id);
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

/// How the output calls the Node `host_id`: never by the word for this host, and only by a name
/// that a printed command can use. A command takes a name that is also one of the `host_ids` for
/// that Node, and one that begins with `-` for an option.
fn printable_name(
    aliases: &BTreeMap<String, String>,
    host_ids: &BTreeSet<String>,
    host_id: &str,
) -> String {
    let names = aliases.iter().filter(|(_, id)| *id == host_id);
    let mut names = names.map(|(name, _)| name);
    let is_usable = |name: &String| {
        let is_word = !name.is_empty() && !name.starts_with('-') && *name != THIS_HOST;
        is_word && !host_ids.contains(name)
    };
    let usable = names.find(|name| is_usable(name));
    usable.map_or_else(|| host_id.to_owned(), Clone::clone)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exit_code::code_for;
    use kleya_core::{remote::Enrollment, Blake3Digest, IrohEndpointId};
    use kleya_ipc::NodeKind;

    fn binding(host_id: &str, machine: char, state: HostBindingState) -> HostBinding {
        let digest = |c: char| Blake3Digest::new(c.to_string().repeat(64)).unwrap();
        let endpoint = |c: char| IrohEndpointId::new(c.to_string().repeat(64)).unwrap();
        let is_paired = state != HostBindingState::Pending;
        HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual").unwrap(),
            scope: "lab".into(),
            host_id: host_id.into(),
            nonce: digest('1'),
            delivery_key: None,
            controller: endpoint('a'),
            node_endpoint: is_paired.then(|| endpoint(machine)),
            node_pqc: is_paired.then(|| digest('2')),
            pairing_key: is_paired.then(|| digest('3')),
            enrollment: Enrollment::Fingerprint,
            state,
            revoke_acknowledged: false,
        }
    }

    fn store() -> (tempfile::TempDir, BindingStore) {
        use HostBindingState::{Paired, Pending, Revoked};
        let dir = tempfile::tempdir().unwrap();
        let store = BindingStore::open_at(dir.path().join("bindings")).unwrap();
        for (host_id, machine, state, name) in [
            ("i-3", 'c', Paired, Some("beta")),
            ("i-1", 'b', Paired, Some("zeta")),
            ("i-2", 'b', Paired, Some("alpha")),
            ("i-4", 'd', Paired, Some(THIS_HOST)),
            ("i-5", 'e', Revoked, Some("gone")),
            ("i-6", 'f', Pending, Some("new")),
        ] {
            store.save(&binding(host_id, machine, state), name).unwrap();
        }
        (dir, store)
    }

    fn names(targets: &Targets) -> Vec<Vec<&str>> {
        let machines = targets.machines.iter();
        machines
            .map(|it| {
                it.names()
                    .iter()
                    .map(|paired| paired.name.as_str())
                    .collect()
            })
            .collect()
    }

    fn choose_in(store: &BindingStore, handles: &[&str]) -> Result<Targets> {
        let handles: Vec<String> = handles.iter().map(|it| (*it).to_owned()).collect();
        choose_from(store, &handles)
    }

    #[test]
    fn a_machine_with_two_names_is_asked_once_and_only_paired_ones_are() {
        let (_dir, store) = store();
        let all = choose_in(&store, &[]).unwrap();
        assert!(all.this_host);
        // No Node is called as this host is.
        assert_eq!(names(&all), [&["alpha", "zeta"][..], &["beta"], &["i-4"]]);
        assert_eq!(all.machines[0].names_beside("zeta"), ["alpha"]);
    }

    #[test]
    fn a_name_that_a_command_takes_for_something_else_is_not_used() {
        let host_ids = ["i-1", "i-2", "box"].map(str::to_owned).into();
        for (names, expected) in [
            (&["dev"][..], "dev"),
            (&["box"], "i-1"),
            (&["--yes"], "i-1"),
            (&["--yes", "box", "", THIS_HOST, "zeta"], "zeta"),
            (&[], "i-1"),
        ] {
            let aliases = names.iter().map(|it| ((*it).to_owned(), "i-1".to_owned()));
            let name = printable_name(&aliases.collect(), &host_ids, "i-1");
            assert_eq!(name, expected, "{names:?}");
        }
    }

    #[test]
    fn a_named_node_is_tried_under_that_name_first_and_only_once() {
        let (_dir, store) = store();
        for (handles, expected) in [
            (&["zeta"][..], &[&["zeta", "alpha"][..]][..]),
            (&["zeta", "i-1", "zeta"], &[&["zeta", "alpha"]]),
            (&["beta", "i-2"], &[&["alpha", "zeta"], &["beta"]]),
        ] {
            let targets = choose_in(&store, handles).unwrap();
            assert!(!targets.this_host);
            assert_eq!(names(&targets), expected, "{handles:?}");
        }
    }

    #[test]
    fn a_handle_that_is_not_paired_is_refused_before_anything_is_asked() {
        let (_dir, store) = store();
        for (handle, code) in [("nobody", 3), ("new", 3), ("gone", 2)] {
            let refused = choose_in(&store, &["beta", handle]).unwrap_err();
            assert_eq!(code_for(&refused), code, "{handle}: {refused}");
        }
    }

    #[test]
    fn a_binding_that_cannot_be_read_is_not_forgotten() {
        let (dir, store) = store();
        std::fs::write(dir.path().join("bindings/i-9.json"), b"{").unwrap();
        let all = choose_in(&store, &[]).unwrap();
        assert_eq!(all.unreadable, ["i-9"]);
        assert_eq!(all.machines.len(), 3);
        // It has nothing to do with the Node that was named.
        assert_eq!(choose_in(&store, &["beta"]).unwrap().unreadable, [""; 0]);
        std::fs::write(dir.path().join("bindings/aliases.json"), b"{").unwrap();
        let unnamed = choose_in(&store, &[]).unwrap();
        assert_eq!(names(&unnamed), [&["i-1", "i-2"][..], &["i-3"], &["i-4"]]);
    }
}
