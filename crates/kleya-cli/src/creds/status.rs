//! `kleya creds status`: what is stored, and which Nodes got it.

use super::{
    deliveries::{self, SecretDelivery},
    hint_at_other_sources, utc_minutes, SecretFingerprint, SecretInfo, SecretStore,
};
use crate::{envelope::print_json_data, output};
use kleya_core::{
    model::primitives::SecretName, secrets::SecretVariable, Error, ParsedConfig, Result,
};
use serde::Serialize;

/// Exit code if a file or a line could not be used.
const INCOMPLETE: i32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SecretStatus {
    name: SecretName,
    variable: SecretVariable,
    fingerprint: SecretFingerprint,
    /// `null`: nothing is sent without a question.
    approval: (),
}

/// Data of `kleya creds status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CredsStatus {
    secrets: Vec<SecretStatus>,
    /// Whether every file and line of the list of deliveries could be read.
    complete: bool,
    deliveries: Vec<SecretDelivery>,
}

impl From<SecretInfo> for SecretStatus {
    fn from(info: SecretInfo) -> Self {
        Self {
            name: info.name,
            variable: info.variable,
            fingerprint: info.fingerprint,
            approval: (),
        }
    }
}

pub(super) fn run(name: Option<&str>, json: bool, cfg: &ParsedConfig) -> Result<i32> {
    let name = name.map(SecretName::new).transpose()?;
    let store = SecretStore::open_default()?;
    let (status, problems) = read(&store, name.as_ref())?;
    for problem in &problems {
        output::hint(problem);
    }
    if !status.complete {
        output::hint("the list of deliveries is not complete");
    }
    for secret in &status.secrets {
        hint_at_other_sources(&secret.name, cfg);
    }
    if json {
        print_json_data(&status)?;
    } else {
        print(&status)?;
    }
    Ok(if problems.is_empty() { 0 } else { INCOMPLETE })
}

/// What is known, about `only` one name if that is given, and why something is missing.
fn read(store: &SecretStore, only: Option<&SecretName>) -> Result<(CredsStatus, Vec<String>)> {
    let mut problems = Vec::new();
    let mut secrets = Vec::new();
    let infos = match only {
        Some(name) => store.info(name).transpose().into_iter().collect(),
        None => store.list()?,
    };
    for info in infos {
        match info {
            Ok(info) => secrets.push(info.into()),
            Err(Error::ConfigInvalid { reason }) => problems.push(reason),
            Err(other) => return Err(other),
        }
    }
    let mut list = deliveries::read(store.root())?;
    list.entries
        .retain(|entry| only.is_none_or(|name| entry.name == *name));
    let status = CredsStatus {
        secrets,
        complete: list.problems.is_empty(),
        deliveries: list.entries,
    };
    problems.append(&mut list.problems);
    Ok((status, problems))
}

fn print(status: &CredsStatus) -> Result<()> {
    for secret in &status.secrets {
        let (name, variable) = (&secret.name, &secret.variable);
        output::row(&[
            &"secret",
            name,
            variable,
            &secret.fingerprint,
            &"not approved",
        ])?;
    }
    for sent in &status.deliveries {
        let consent = if sent.approved { "approved" } else { "asked" };
        let copy = match sent.copy_until {
            Some(until) => format!("copy until {}", utc_minutes(until)),
            None => "one program".to_owned(),
        };
        output::row(&[
            &"sent",
            &utc_minutes(sent.time),
            &sent.node,
            &sent.host_id,
            &sent.name,
            &sent.variable,
            &sent.fingerprint,
            &consent,
            &copy,
        ])?;
    }
    Ok(())
}
