//! `kleya creds approve`: the operator allows in advance, at the terminal, that stored secrets go
//! to Nodes without a question.

use super::{
    approval_in_force, can_be_stored, files::invalid, hint_at_sources_of_spaces, is_node, missing,
    other_source, table, utc_minutes, OtherSource, SecretApproval, SecretInfo, SecretStore,
    ServerDigests, Standing,
};
use crate::{
    caller::Kleya,
    dispatch::{ask_within, can_ask, Answer},
    launch_rest::operand,
    library, output,
    session::{self, needs_of, rest_of_servers, servers_with, table_of_servers, Need},
};
use kleya_core::{
    limits::{APPROVAL_HOURS, APPROVAL_PROMPT_SECONDS},
    model::primitives::SecretName,
    Error, ParsedConfig, Result,
};
use kleya_ipc::forbid_core_dumps;
use node_core::library::Library;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The names, each once, in the order in which they were typed.
fn parse(names: &[String]) -> Result<Vec<SecretName>> {
    let mut parsed = Vec::new();
    for raw in names {
        let name = SecretName::new(raw.as_str())?;
        if !parsed.contains(&name) {
            parsed.push(name);
        }
    }
    Ok(parsed)
}

/// The stored secret `name`, if that is what a command would send.
fn approvable(store: &SecretStore, name: &SecretName, cfg: &ParsedConfig) -> Result<SecretInfo> {
    if !can_be_stored(name) {
        return Err(invalid(format!(
            "{name} has sources of its own, and only a stored secret can be approved; nothing was \
             approved"
        )));
    }
    if let Some(OtherSource { what, way_out }) = other_source(name, cfg)? {
        return Err(invalid(format!(
            "{what}, and only a stored secret can be approved; nothing was approved. To use the \
             stored one, {way_out}, and repeat the command"
        )));
    }
    store.info(name)?.ok_or_else(|| missing(name))
}

/// What is to get the secrets.
#[derive(Clone, Copy)]
enum Takers<'a> {
    Programs,
    Servers {
        library: &'a Library,
        /// The Library, as the operator named it.
        argument: &'a str,
        needs: &'a [Need<'a>],
    },
}

impl Takers<'_> {
    /// The servers that may get `name`, or `None` for programs.
    fn servers_with(&self, name: &SecretName) -> Result<Option<ServerDigests>> {
        let Self::Servers { library, needs, .. } = self else {
            return Ok(None);
        };
        let servers = servers_with(needs, name);
        if servers.is_empty() {
            return Err(invalid(format!(
                "no server of the Library '{}' uses {name}; nothing was approved",
                library.index().name
            )));
        }
        Ok(Some(servers))
    }
}

/// Ask for an approval of `names`, and store it: for the servers that the Library `library` has
/// now, or for programs.
pub(super) async fn give(
    names: &[String],
    library: Option<&str>,
    hours: Option<u64>,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let names = parse(names)?;
    if names.is_empty() {
        return Err(invalid("name each secret that is to be approved"));
    }
    if is_node() {
        return Err(invalid(
            "this machine is a Node, which keeps no secrets; approve them on your own machine",
        ));
    }
    // Once: the question and the approval are both about what is read here.
    let read = library.map(library::load).transpose()?;
    let needs = match &read {
        Some((library, _)) => needs_of(library)?,
        None => Vec::new(),
    };
    let takers = match (&read, library) {
        (Some((library, _)), Some(argument)) => Takers::Servers {
            library,
            argument,
            needs: &needs,
        },
        _ => Takers::Programs,
    };
    give_to(takers, &names, hours.unwrap_or(APPROVAL_HOURS), cfg, cancel).await
}

async fn give_to(
    takers: Takers<'_>,
    names: &[SecretName],
    hours: u64,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let servers: Result<Vec<_>> = names.iter().map(|it| takers.servers_with(it)).collect();
    let servers = servers?;
    // The file of a secret has its value, and the question keeps this process waiting.
    forbid_core_dumps()?;
    let store = SecretStore::open_default()?;
    let infos: Result<Vec<_>> = names.iter().map(|it| approvable(&store, it, cfg)).collect();
    let infos = infos?;
    let now = session::now_unix()?;
    let approvals = infos
        .iter()
        .zip(servers)
        .map(|(info, servers)| SecretApproval::new(info, servers, hours, now));
    let approvals = approvals.collect::<Result<Vec<_>>>()?;
    if !can_ask() {
        output::hint(
            "only a person can approve secrets, at a terminal: stdin and stderr have to be one, \
             and no option answers the question. Nothing was approved",
        );
        return Err(Error::UserAborted);
    }
    let until = approvals[0].expires;
    ask(&store, &infos, takers, (hours, until), cancel).await?;
    check_unchanged(&store, &infos, &approvals, session::now_unix()?)?;
    put_in_force(&store, &infos, &approvals)
}

/// Say what the approval means, and ask for it. Everything but a yes in time is an error.
async fn ask(
    store: &SecretStore,
    infos: &[SecretInfo],
    takers: Takers<'_>,
    (hours, until): (u64, u64),
    cancel: &CancellationToken,
) -> Result<()> {
    assert!(!infos.is_empty() && hours > 0);
    let now = session::now_unix()?;
    for info in infos {
        // A Library is for no Space.
        if matches!(takers, Takers::Programs) {
            hint_at_sources_of_spaces(&info.name);
        }
        if let Some(approval) = approval_in_force(store, &info.name, now) {
            let takers = approval.servers().map_or(" for programs", |_| "");
            output::hint(format_args!(
                "{} is approved {}{takers}, and a yes replaces that",
                info.name,
                approval.shown()
            ));
        }
    }
    output::hint(
        "Programs on these Nodes can read and keep these secrets, and each works until its issuer \
         ends it, also after this approval has ended:",
    );
    let (lines, servers) = match takers {
        Takers::Programs => (table(infos.iter()), ""),
        Takers::Servers { needs, .. } => (
            table_of_servers(infos.iter(), needs),
            " for these servers as they are now,",
        ),
    };
    for line in lines {
        output::hint(line);
    }
    if let Takers::Servers {
        needs, argument, ..
    } = takers
    {
        say_rest(&rest_of_servers(infos, needs), argument);
    }
    let unit = if hours == 1 { "hour" } else { "hours" };
    let until = utc_minutes(until);
    let question = format!(
        "Send them without asking to every Node that this machine has launched or launches,\
         {servers} for {hours} {unit}, until {until}?"
    );
    let limit = Duration::from_secs(APPROVAL_PROMPT_SECONDS);
    match ask_within(&question, limit, cancel).await? {
        Answer::Yes => return Ok(()),
        Answer::Late => output::hint(format_args!(
            "no answer within {APPROVAL_PROMPT_SECONDS} s; nothing was approved"
        )),
        Answer::No | Answer::Cancelled | Answer::NotAsked => {}
    }
    Err(Error::UserAborted)
}

/// Name what else the approval fixes, because a variable or a file can send a secret elsewhere too.
fn say_rest(rest: &[String], library: &str) {
    if rest.is_empty() {
        return;
    }
    output::hint(format_args!(
        "The approval is for these parts of them too. Look at them first in the Library, or with \
         {Kleya} library check {}:",
        operand(library)
    ));
    for line in rest {
        output::hint(line);
    }
}

/// Refuse what the operator has not seen: another value, an end that has passed while the machine
/// slept, or a beginning that is still to come because the clock was set back.
fn check_unchanged(
    store: &SecretStore,
    infos: &[SecretInfo],
    approvals: &[SecretApproval],
    now: u64,
) -> Result<()> {
    assert_eq!(infos.len(), approvals.len());
    for (info, approval) in infos.iter().zip(approvals) {
        if store.info(&info.name)?.as_ref() != Some(info) {
            return Err(invalid(format!(
                "{} has been stored again or removed while the question waited; nothing was \
                 approved. Repeat the command",
                info.name
            )));
        }
        let why = match approval.standing(Some(&info.fingerprint), now) {
            Standing::InForce => continue,
            Standing::Ended => "the approval has ended before it was given",
            Standing::NotYet => "the clock was set back while the question waited",
            Standing::OtherValue => "the approval is for another value",
        };
        return Err(invalid(format!(
            "{why}; nothing was approved. Repeat the command"
        )));
    }
    Ok(())
}

/// Store every approval, and say which are in force, also if one of them cannot be stored.
fn put_in_force(
    store: &SecretStore,
    infos: &[SecretInfo],
    approvals: &[SecretApproval],
) -> Result<i32> {
    assert_eq!(infos.len(), approvals.len());
    let mut stored = Ok(());
    let mut shown = Ok(());
    for (info, approval) in infos.iter().zip(approvals) {
        match store.approve(&info.name, approval) {
            Ok(()) => {
                let until = approval.shown();
                let line = output::line(format_args!("approved {} {until}", info.name));
                shown = shown.and(line);
            }
            Err(error) => stored = stored.and(Err(error)),
        }
    }
    stored?;
    output::hint(format_args!(
        "every program that runs as you on this machine can use that. To end it early: {Kleya} \
         creds approve --end"
    ));
    shown.map(|()| 0)
}

/// End the approvals of `names`, or all. Needs no terminal, because it allows nothing.
pub(super) fn end(names: &[String]) -> Result<i32> {
    let names = parse(names)?;
    SecretStore::open_default()?.end_approvals(&names)?;
    let shown = if names.is_empty() {
        output::line("no secret is approved any more")
    } else {
        let names: Vec<_> = names.iter().map(SecretName::as_str).collect();
        output::line(format_args!("not approved any more: {}", names.join(", ")))
    };
    output::hint(format_args!(
        "Nodes that got a secret can still use it: {Kleya} creds status names them, and only its \
         issuer can end it"
    ));
    shown.map(|()| 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::creds::store_tests::{name, value, variable};

    #[test]
    fn a_clock_that_changes_while_the_question_waits_approves_nothing() {
        const NOW: u64 = 1_000_000;
        const HOUR: u64 = 3_600;
        let tmp = tempfile::tempdir().unwrap();
        let store = SecretStore::at(tmp.path().join("creds"), None);
        let put = |raw| store.store(&name(raw), variable("NPM_TOKEN"), value("marker"), 7);
        let infos = [put("npm").unwrap(), put("docs").unwrap()];
        let approvals = infos
            .each_ref()
            .map(|it| SecretApproval::new(it, None, 1, NOW).unwrap());
        for (now, refusal) in [
            (NOW - 1, Some("set back")),
            (NOW, None),
            (NOW + HOUR - 1, None),
            (NOW + HOUR, Some("has ended before")),
        ] {
            let checked = check_unchanged(&store, &infos, &approvals, now);
            let text = checked.err().map(|error| error.to_string());
            assert_eq!(text.is_some(), refusal.is_some(), "{now}: {text:?}");
            assert!(text
                .unwrap_or_default()
                .contains(refusal.unwrap_or_default()));
        }
        put("docs").unwrap();
        let changed = check_unchanged(&store, &infos, &approvals, NOW).unwrap_err();
        assert!(changed.to_string().contains("docs has been stored again"));
    }
}
