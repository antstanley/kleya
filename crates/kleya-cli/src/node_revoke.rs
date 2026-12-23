//! `kleya node revoke`: stop trusting a Node on this host first, then tell the Node.

use crate::{
    bindings::BindingStore,
    bus::{resolve_runtime_paths, KleyadBus},
    envelope::{print_json_data, NodeRevocation},
    output, space,
};
use kleya_core::{Error, ParsedConfig, Result};
use kleya_ipc::{BusErrorCode, CoreFrame, HostBinding, HostBindingState, RemoteCoreOptions};
use std::io;
use tokio_util::sync::CancellationToken;

fn incomplete(reason: &str) -> Error {
    Error::Io(io::Error::other(reason.to_owned()))
}

/// Run `kleya node revoke` for `binding`, which may already be revoked.
///
/// `cancel` ends only the notice to the Node.
pub async fn run(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    json: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let outcome = revoke(cfg, binding, json, cancel).await;
    let never_paired = matches!(outcome, Err(Error::ConfigInvalid { .. }));
    if !never_paired && space::any_space_configured() {
        output::hint(format_args!(
            "kleya node revoke does not end the Space grants of node '{0}', which are valid until \
             they expire unless revoked separately; for each Space, run: \
             kleya space revoke <space> --node {0}",
            binding.host_id
        ));
    }
    outcome.map(|()| 0)
}

async fn revoke(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    json: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let store = BindingStore::open_default()?;
    let marked = store.revoke_machine(binding);
    let (mut bus, revoked, closed_sessions) = match revoke_in_kleyad(cfg, binding).await {
        Ok(done) => done,
        Err(e @ Error::ConfigInvalid { .. }) => return Err(e),
        Err(e) => return Err(unconfirmed(&e, marked.err().as_ref())),
    };
    // Whether or not anybody reads this, the revocation goes on.
    let shown = if json {
        Ok(())
    } else {
        output::line(format_args!(
            "revoked node '{}' (closed {closed_sessions} sessions)",
            revoked.host_id
        ))
    };
    // kleyad can know more than the local binding: a pairing, or an earlier acknowledgement.
    marked
        .and_then(|()| store.revoke_machine(&revoked))
        .and_then(|()| store.save(&revoked, None))
        .map_err(|e| not_stored(&revoked, &e))?;

    let acknowledged = binding.revoke_acknowledged || revoked.revoke_acknowledged;
    let reason = if acknowledged {
        None
    } else {
        match notify(&mut bus, &revoked, cancel).await {
            Ok(told) => {
                let stored = store.save(&told, None);
                stored.map_err(|e| not_stored(&revoked, &e))?;
                None
            }
            Err(reason) => Some(reason),
        }
    };
    report(&revoked, closed_sessions, reason, json)?;
    shown
}

/// The local step in `kleyad`. `ConfigInvalid` means that the Node was never paired, and nothing
/// else: every other failure leaves open whether `kleyad` still trusts the Node.
async fn revoke_in_kleyad(
    cfg: &ParsedConfig,
    binding: &HostBinding,
) -> Result<(KleyadBus, HostBinding, u64)> {
    let failed = |e: Error| incomplete(&e.to_string());
    let paths = resolve_runtime_paths().map_err(failed)?;
    let bus = KleyadBus::connect_or_start(cfg, &paths).await;
    let mut bus = bus.map_err(failed)?;
    match bus.revoke_host(binding.clone()).await.map_err(failed)? {
        Ok((revoked, closed)) => {
            if revoked.state != HostBindingState::Revoked {
                return Err(incomplete("kleyad returned a binding that is not revoked"));
            }
            Ok((bus, revoked, closed))
        }
        Err(refusal)
            if refusal.code == BusErrorCode::Invalid
                && binding.state == HostBindingState::Pending =>
        {
            Err(Error::ConfigInvalid {
                reason: format!("node '{}' was never paired", binding.host_id),
            })
        }
        Err(refusal) => Err(incomplete(&refusal.reason)),
    }
}

/// Send the notice. An error is the reason why the Node did not acknowledge it.
async fn notify(
    bus: &mut KleyadBus,
    revoked: &HostBinding,
    cancel: &CancellationToken,
) -> std::result::Result<HostBinding, String> {
    assert_eq!(revoked.state, HostBindingState::Revoked);
    let options = RemoteCoreOptions::default();
    let answer = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err("interrupted".into()),
        answer = bus.try_remote_core(revoked.clone(), CoreFrame::Revoke, options) => answer,
    };
    let answer = answer
        .map_err(|e| e.to_string())?
        .map_err(|refusal| refusal.reason)?;
    match (answer.frame, answer.binding) {
        (CoreFrame::Ok, Some(told)) if told.revoke_acknowledged => Ok(told),
        (CoreFrame::Error { reason, .. }, _) => Err(reason),
        _ => Err("unexpected answer to the notice".into()),
    }
}

fn report(
    revoked: &HostBinding,
    closed_sessions: u64,
    reason: Option<String>,
    json: bool,
) -> Result<()> {
    // The schema wants a reason of at least one character.
    let reason = reason.map(|r| {
        if r.is_empty() {
            "no reason given".into()
        } else {
            r
        }
    });
    let shown = if json {
        let node_endpoint = revoked.node_endpoint.clone();
        print_json_data(&NodeRevocation {
            host_id: revoked.host_id.clone(),
            node_endpoint: node_endpoint
                .ok_or_else(|| incomplete("the revoked binding names no endpoint"))?,
            closed_sessions,
            node_acknowledged: reason.is_none(),
            reason: reason.clone(),
        })
    } else if reason.is_none() {
        output::line("node acknowledged the revocation")
    } else {
        Ok(())
    };
    let node = revoked.host_id.clone();
    // That the Node does not know matters more than that nobody reads the result.
    reason.map_or(shown, |reason| {
        Err(Error::RevokeNotAcknowledged { node, reason })
    })
}

fn unconfirmed(error: &Error, unmarked: Option<&Error>) -> Error {
    let also = unmarked.map_or_else(String::new, |e| {
        format!("; the binding of this user could not be stored either: {e}")
    });
    incomplete(&format!(
        "kleyad did not confirm the revocation: {error}{also}; sessions with the node may still \
         be open, and `kleya daemon stop` closes them; then repeat the command"
    ))
}

fn not_stored(revoked: &HostBinding, error: &Error) -> Error {
    incomplete(&format!(
        "kleyad revoked node '{}' and closed its sessions, but the binding of this user could \
         not be stored: {error}; repeat the command",
        revoked.host_id
    ))
}
