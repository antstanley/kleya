//! The credentials for one process of a harness: which servers can get theirs, and the questions.
//!
//! A program with stored secrets starts through `kleya library start-server`, as in an installed
//! set. For everything else the harness has the values in its environment, as on a Node.

use super::super::{
    here::Machine,
    secrets::{
        has_no_directory, is_for, path_of_kleya, permissions_of, tell_directory, Secrets, Startable,
    },
};
use crate::{
    creds::{can_be_stored, other_source},
    output,
    session::{
        needs_of_some, rest_of_needs, AtTerminal, ForServers, Named, Need, Purpose, Receiver,
        Terms, ToServers,
    },
};
use kleya_core::{Result, SecretName};
use library_store::{Grants, NeededSecret};
use node_core::library::{HarnessId, Library, LibraryPacket, LibraryServerName, Transport};
use std::collections::{BTreeMap, BTreeSet};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// The servers that get credentials.
pub(super) struct Given<'l> {
    library: &'l Library,
    startable: Option<Startable<'l>>,
    /// Of the servers whose values the harness has.
    needs: Vec<Need<'l>>,
    /// Why another server gets none.
    reasons: Vec<String>,
    /// Whether the harness can have values in its environment.
    can_have_values: bool,
}

/// Values for the environment of the harness.
pub(super) struct Values(LibraryPacket);

impl Values {
    pub fn give_to(self, command: &mut Command) {
        for (variable, value) in &self.0.values {
            command.env(variable.as_str(), value);
        }
    }
}

/// Why no source has the secret `name` now. None if one can be asked.
fn problem_with(name: &SecretName, secrets: &Secrets<'_>) -> Result<Option<String>> {
    let named = Named::for_servers(BTreeSet::from([name.clone()]), secrets.cfg)?;
    let Err(error) = named.plan_for_servers() else {
        return Ok(None);
    };
    let is_stored_or_nothing =
        can_be_stored(name) && matches!(other_source(name, secrets.cfg), Ok(None));
    Ok(Some(match secrets.for_each_start(name) {
        // Says what helps.
        Err(why) if is_stored_or_nothing => why,
        _ => error.to_string(),
    }))
}

impl<'l> Given<'l> {
    /// Find the servers of `library` for `harness`. Nobody is asked, and no value is read.
    pub fn find(library: &'l Library, harness: HarnessId, secrets: &Secrets<'_>) -> Result<Self> {
        let startable = Startable::find(library, Some(&[harness]), secrets)?;
        let mut given = Self {
            library,
            startable,
            needs: Vec::new(),
            reasons: Vec::new(),
            can_have_values: matches!(harness, HarnessId::ClaudeCode | HarnessId::Opencode),
        };
        if !given.can_have_values {
            return Ok(given);
        }
        let mut problems: BTreeMap<SecretName, Option<String>> = BTreeMap::new();
        let mut chosen = BTreeSet::new();
        for (name, entry) in &library.index().servers {
            let credentials = entry.server.credentials(name)?;
            let is_started = given.startable.as_ref().is_some_and(|it| it.has(name));
            if credentials.is_empty() || is_started || !is_for(&entry.server, &[harness]) {
                continue;
            }
            let mut has_all = true;
            for one in &credentials {
                let secret = &one.source.credential;
                if !problems.contains_key(secret) {
                    problems.insert(secret.clone(), problem_with(secret, secrets)?);
                }
                if let Some(Some(why)) = problems.get(secret) {
                    has_all = false;
                    let reason = format!("the server '{name}' is left out: {why}");
                    given.reasons.push(reason);
                }
            }
            if has_all {
                chosen.insert(name);
            }
        }
        given.needs = needs_of_some(library, |name, _| chosen.contains(name))?;
        Ok(given)
    }

    pub const fn needs_answer(&self) -> bool {
        self.startable.is_some() || !self.needs.is_empty()
    }

    fn is_program(&self, need: &Need<'_>) -> bool {
        let entry = self.library.index().servers.get(need.server_name());
        entry.is_some_and(|entry| matches!(entry.server.transport, Transport::Stdio { .. }))
    }

    /// The servers that `kleya` starts. Those whose values the harness has are among them, so that
    /// they too start outside the project.
    pub fn grants(&self, machine: &Machine) -> Result<Option<Grants>> {
        let programs = self.needs.iter().filter(|need| self.is_program(need));
        let programs: Vec<Need<'_>> = programs.cloned().collect();
        if self.startable.is_none() && programs.is_empty() {
            return Ok(None);
        }
        let mut permissions = permissions_of(&programs, true);
        if let Some(startable) = &self.startable {
            permissions.extend(startable.permissions());
        }
        Ok(Some(Grants {
            kleya: path_of_kleya(&machine.search_path)?,
            // Nothing is written before `ask` has an answer for each of them.
            agreed: permissions.keys().cloned().collect(),
            permissions,
        }))
    }

    /// The servers that the harness itself reaches with a credential.
    pub fn in_environment(&self) -> BTreeSet<LibraryServerName> {
        let needs = self.needs.iter().filter(|need| !self.is_program(need));
        needs.map(|need| need.server_name().clone()).collect()
    }

    /// Ask about every credential, and only then get the values for the harness.
    pub async fn ask(
        &self,
        (library, program): (&str, &str),
        secrets: &Secrets<'_>,
        cancel: &CancellationToken,
    ) -> Result<Option<Values>> {
        let program = program.rsplit('/').next().unwrap_or(program);
        if let Some(startable) = &self.startable {
            let name = &self.library.index().name;
            let question = format!("Allow this for library '{name}' until {program} ends?");
            let open = startable.permissions().into_keys().collect();
            let undone = "No program was started";
            startable
                .ask(&open, (&question, undone), secrets, cancel)
                .await?;
        }
        if self.needs.is_empty() {
            return Ok(None);
        }
        let wanted = self.needs.iter().map(|need| need.secret().clone());
        let named = Named::for_servers(wanted.collect(), secrets.cfg)?;
        let plan = named.plan_for_servers()?;
        let to = ToServers {
            library,
            needs: &self.needs,
            changed_on_node: false,
        };
        let terms = Terms {
            receiver: Receiver::ThisMachine,
            purpose: Purpose::Harness { to, program },
        };
        // No question about these credentials shows it.
        let rest = rest_of_needs(self.needs.iter());
        if !rest.is_empty() {
            output::hint("Look at these parts of the servers first in the Library:");
            rest.iter().for_each(output::hint);
        }
        let consented = plan.ask(&terms, &mut AtTerminal { cancel }).await?;
        let values = ForServers::issue(&consented, self.library, to)?;
        Ok(Some(Values(values.for_harness()?)))
    }

    /// Say which servers do not start in the directory of the harness.
    pub fn tell_directories(&self) {
        if let Some(startable) = &self.startable {
            startable.tell_directories();
        }
        let needs = self.needs.iter().map(Need::server_name);
        let names: BTreeSet<_> = needs
            .filter(|name| has_no_directory(self.library, name))
            .collect();
        names.into_iter().for_each(tell_directory);
    }

    /// Say why each server without its credentials is left out.
    pub fn tell_left_out(&self, credentials: &[NeededSecret], secrets: &Secrets<'_>) {
        if self.can_have_values {
            self.reasons.iter().for_each(output::hint);
        } else {
            secrets.tell_left_out(credentials);
        }
    }
}
