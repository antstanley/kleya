//! `kleya creds approve`: the operator allows in advance, at the terminal, that stored secrets go
//! to Nodes without a question.

use super::{
    approved_until, can_be_stored, files::invalid, hint_at_sources_of_spaces, is_node, missing,
    other_source, table, utc_minutes, OtherSource, SecretApproval, SecretInfo, SecretStore,
    Standing,
};
use crate::{
    caller::Kleya,
    dispatch::{ask_within, can_ask, Answer},
    output, session,
};
use kleya_core::{
    limits::{APPROVAL_HOURS, APPROVAL_PROMPT_SECONDS},
    model::primitives::SecretName,
    Error, ParsedConfig, Result,
};
use kleya_ipc::forbid_core_dumps;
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

/// Ask for an approval of `names`, and store it.
pub(super) async fn give(
    names: &[String],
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
    // The file of a secret has its value, and the question keeps this process waiting.
    forbid_core_dumps()?;
    let store = SecretStore::open_default()?;
    let infos: Result<Vec<_>> = names.iter().map(|it| approvable(&store, it, cfg)).collect();
    let infos = infos?;
    let hours = hours.unwrap_or(APPROVAL_HOURS);
    let now = session::now_unix()?;
    let approvals = infos
        .iter()
        .map(|info| SecretApproval::new(info, hours, now));
    let approvals = approvals.collect::<Result<Vec<_>>>()?;
    if !can_ask() {
        output::hint(
            "only a person can approve secrets, at a terminal: stdin and stderr have to be one, \
             and no option answers the question. Nothing was approved",
        );
        return Err(Error::UserAborted);
    }
    let until = approvals[0].expires;
    ask(&store, &infos, (hours, until), cancel).await?;
    check_unchanged(&store, &infos, &approvals, session::now_unix()?)?;
    put_in_force(&store, &infos, &approvals)
}

/// Say what the approval means, and ask for it. Everything but a yes in time is an error.
async fn ask(
    store: &SecretStore,
    infos: &[SecretInfo],
    (hours, until): (u64, u64),
    cancel: &CancellationToken,
) -> Result<()> {
    assert!(!infos.is_empty() && hours > 0);
    let now = session::now_unix()?;
    for info in infos {
        hint_at_sources_of_spaces(&info.name);
        if let Some(until) = approved_until(store, &info.name, now) {
            let until = utc_minutes(until);
            output::hint(format_args!("{} is approved until {until}", info.name));
        }
    }
    output::hint(
        "Programs on these Nodes can read and keep these secrets, and each works until its issuer \
         ends it, also after this approval has ended:",
    );
    for line in table(infos.iter()) {
        output::hint(line);
    }
    let unit = if hours == 1 { "hour" } else { "hours" };
    let until = utc_minutes(until);
    let question = format!(
        "Send them without asking to every Node that this machine has launched or launches, for \
         {hours} {unit}, until {until}?"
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
                let until = utc_minutes(approval.expires);
                let line = output::line(format_args!("approved {} until {until}", info.name));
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
            .map(|it| SecretApproval::new(it, 1, NOW).unwrap());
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
