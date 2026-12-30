//! `kleya creds status`: what is stored, and which Nodes got it.

use super::{
    approvals::shown,
    deliveries::{self, SecretDelivery},
    hint_at_other_sources, utc_minutes, SecretApproval, SecretFingerprint, SecretInfo, SecretStore,
    Standing,
};
use crate::{envelope::print_json_data, output, session};
use kleya_core::{
    model::primitives::SecretName, secrets::SecretVariable, Error, ParsedConfig, Result,
};
use node_core::library::LibraryServerName;
use serde::Serialize;

/// Exit code if a file or a line could not be used.
const INCOMPLETE: i32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SecretStatus {
    name: SecretName,
    variable: SecretVariable,
    fingerprint: SecretFingerprint,
    /// `null` if none is in force, and nothing is sent without a question.
    approval: Option<ApprovalStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ApprovalStatus {
    /// Unix time.
    expires: u64,
    /// The only receivers, which are servers of a Library. Absent if it is for programs.
    #[serde(skip_serializing_if = "Option::is_none")]
    servers: Option<Vec<LibraryServerName>>,
}

/// Data of `kleya creds status --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CredsStatus {
    secrets: Vec<SecretStatus>,
    /// Whether every file and line of the list of deliveries could be read.
    complete: bool,
    deliveries: Vec<SecretDelivery>,
}

impl SecretStatus {
    fn new(info: SecretInfo, approval: Option<&SecretApproval>, now: u64) -> Self {
        let approval = approval.filter(|approval| {
            approval.standing(Some(&info.fingerprint), now) == Standing::InForce
        });
        Self {
            name: info.name,
            variable: info.variable,
            fingerprint: info.fingerprint,
            approval: approval.map(|approval| ApprovalStatus {
                expires: approval.expires,
                servers: approval
                    .servers()
                    .map(|servers| servers.keys().cloned().collect()),
            }),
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
        let Some(info) = usable(info, &mut problems)? else {
            continue;
        };
        let approval = usable(store.approval(&info.name), &mut problems)?.flatten();
        // After the file, so that this is not earlier than an approval that has just been given.
        let now = session::now_unix()?;
        secrets.push(SecretStatus::new(info, approval.as_ref(), now));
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

/// What was read, or `None` for a file that is not used, whose reason goes to `problems`.
fn usable<T>(read: Result<T>, problems: &mut Vec<String>) -> Result<Option<T>> {
    match read {
        Ok(read) => Ok(Some(read)),
        Err(Error::ConfigInvalid { reason }) => {
            problems.push(reason);
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

fn print(status: &CredsStatus) -> Result<()> {
    for secret in &status.secrets {
        let (name, variable) = (&secret.name, &secret.variable);
        let approval = secret.approval.as_ref().map_or_else(
            || "not approved".to_owned(),
            |it| {
                let servers = it.servers.iter().flatten();
                format!("approved {}", shown(it.expires, servers))
            },
        );
        output::row(&[&"secret", name, variable, &secret.fingerprint, &approval])?;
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
