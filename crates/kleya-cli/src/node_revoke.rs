//! `kleya node revoke`: stop trusting a Node on this host first, then tell the Node, and then
//! see to its access to the Spaces of this host.

use crate::{
    bindings::BindingStore,
    bus::{resolve_runtime_paths, KleyadBus},
    caller::Kleya,
    creds::{self, Parting},
    dispatch::can_ask,
    envelope::{print_json_data, NodeRevocation, SpaceRevocation},
    exit_code::code_for,
    output::{self, Results},
    space,
};
use kleya_core::{
    limits::{
        REVOKE_SPACES_PROMPT_TIMEOUT_SECONDS, REVOKE_SPACE_CHANGE_TIMEOUT_SECONDS,
        REVOKE_SPACE_CHECK_TIMEOUT_SECONDS,
    },
    Error, ParsedConfig, Result,
};
use kleya_ipc::{BusErrorCode, CoreFrame, HostBinding, HostBindingState, RemoteCoreOptions};
use std::{io, time::Duration};
use tokio_util::sync::CancellationToken;

mod spaces;

use spaces::{Offer, Report};

/// Exit code if the Node's revocation is complete, but it may still have access to a Space that
/// it was to lose, or a step is left there.
const SPACES_LEFT: i32 = 1;

/// Options of `kleya node revoke`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// End the Node's access to Spaces without a question.
    pub spaces: bool,
    pub json: bool,
}

/// Time limits for the Spaces of the Node.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// For each Space in which the Node is looked for.
    pub check: Duration,
    /// For an answer to the question.
    pub answer: Duration,
    /// For each Space in which its access is ended.
    pub change: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            check: Duration::from_secs(REVOKE_SPACE_CHECK_TIMEOUT_SECONDS),
            answer: Duration::from_secs(REVOKE_SPACES_PROMPT_TIMEOUT_SECONDS),
            change: Duration::from_secs(REVOKE_SPACE_CHANGE_TIMEOUT_SECONDS),
        }
    }
}

/// A revocation that is complete on this host.
struct Revoked {
    closed_sessions: u64,
    /// Why the Node did not acknowledge it. Not empty.
    reason: Option<String>,
    /// Whether every line of the result could be printed.
    shown: Result<()>,
}

fn incomplete(reason: &str) -> Error {
    Error::Io(io::Error::other(reason.to_owned()))
}

/// Run `kleya node revoke` for `binding`, which may already be revoked.
///
/// `cancel` ends the notice to the Node and what follows it, never the local step.
pub async fn run(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    options: Options,
    cancel: &CancellationToken,
) -> Result<i32> {
    run_within(cfg, binding, options, cancel, Limits::default()).await
}

/// [`run`] with other time limits.
pub async fn run_within(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    options: Options,
    cancel: &CancellationToken,
    limits: Limits,
) -> Result<i32> {
    let mut node = binding.clone();
    let revoked = match revoke(cfg, &mut node, Results::beside(options.json), cancel).await {
        Err(never_paired @ Error::ConfigInvalid { .. }) => return Err(never_paired),
        revoked => revoked,
    };
    // Shown before anything is asked, and nothing that follows changes this exit code.
    let failure = match &revoked {
        Ok(revoked) => revoked.reason.as_ref().map(|reason| {
            show_failure(&Error::RevokeNotAcknowledged {
                node: node.host_id.clone(),
                reason: reason.clone(),
            })
        }),
        Err(err) => Some(show_failure(err)),
    };
    if revoked.as_ref().is_ok_and(|it| it.reason.is_some()) {
        output::hint(
            "programs that were started there with --detach may go on with the secrets that they \
             have",
        );
    }
    creds::warn_of_deliveries(&node.host_id, &same_machine(&node), Parting::Revoked);
    let report = see_to_spaces(cfg, &node, options, cancel, limits).await;
    let is_left = report.as_ref().is_some_and(Report::is_left);
    let (spaces, spaces_shown) = report.map_or((None, Ok(())), |r| (r.spaces, r.shown));
    let shown = revoked.and_then(|revoked| {
        let document = if options.json {
            print_document(&node, &revoked, spaces)
        } else {
            Ok(())
        };
        revoked.shown.and(spaces_shown).and(document)
    });
    // What is left to do matters more than that nobody reads the result.
    match failure {
        Some(code) => Ok(code),
        None if is_left => Ok(SPACES_LEFT),
        None => shown.map(|()| 0),
    }
}

/// Every host ID under which this user knows the machine of `node`.
pub(crate) fn same_machine(node: &HostBinding) -> Vec<String> {
    let known = BindingStore::open_default().and_then(|store| store.list());
    let mut host_ids = vec![node.host_id.clone()];
    for binding in known.unwrap_or_default() {
        let is_same =
            binding.node_endpoint.is_some() && binding.node_endpoint == node.node_endpoint;
        if is_same && binding.host_id != node.host_id {
            host_ids.push(binding.host_id);
        }
    }
    host_ids
}

/// Print an error as `main` does, and return its exit code.
fn show_failure(error: &Error) -> i32 {
    tracing::error!(%error);
    let code = code_for(error);
    assert_ne!(code, 0);
    code
}

/// End the Node's access to Spaces if the operator wants that. Without anybody to ask, say how
/// to do it.
async fn see_to_spaces(
    cfg: &ParsedConfig,
    node: &HostBinding,
    options: Options,
    cancel: &CancellationToken,
    limits: Limits,
) -> Option<Report> {
    if options.spaces || (!options.json && can_ask()) {
        let offer = Offer {
            cfg,
            node,
            agreed: options.spaces,
            results: Results::beside(options.json),
            limits,
            cancel,
        };
        return Some(offer.run().await);
    }
    if space::any_space_configured() {
        output::hint(format_args!(
            "kleya node revoke does not end the Space grants of node '{0}' unless you add \
             --spaces. They are valid until they expire unless revoked separately; for each \
             Space, run: {Kleya} space revoke <space> --node {0}",
            node.host_id
        ));
    }
    None
}

/// Revoke `node`, which afterwards is the binding as `kleyad` knows it.
async fn revoke(
    cfg: &ParsedConfig,
    node: &mut HostBinding,
    results: Results,
    cancel: &CancellationToken,
) -> Result<Revoked> {
    let store = BindingStore::open_default()?;
    let was_acknowledged = node.revoke_acknowledged;
    let marked = store.revoke_machine(node);
    let (mut bus, revoked, closed_sessions) = match revoke_in_kleyad(cfg, node).await {
        Ok(done) => done,
        Err(e @ Error::ConfigInvalid { .. }) => return Err(e),
        Err(e) => return Err(unconfirmed(&e, marked.err().as_ref())),
    };
    // kleyad can know more than the local binding: a pairing, or an earlier acknowledgement.
    *node = revoked;
    // Whether or not anybody reads this, the revocation goes on.
    let shown = results.line(format_args!(
        "revoked node '{}' (closed {closed_sessions} sessions)",
        node.host_id
    ));
    marked
        .and_then(|()| store.revoke_machine(node))
        .and_then(|()| store.save(node, None))
        .map_err(|e| not_stored(node, &e))?;

    let mut done = Revoked {
        closed_sessions,
        reason: None,
        shown,
    };
    if !(was_acknowledged || node.revoke_acknowledged) {
        match notify(&mut bus, node, cancel).await {
            Ok(told) => {
                let stored = store.save(&told, None);
                stored.map_err(|e| not_stored(node, &e))?;
            }
            // The schema wants a reason of at least one character.
            Err(reason) if reason.is_empty() => done.reason = Some("no reason given".into()),
            Err(reason) => done.reason = Some(reason),
        }
    }
    if done.reason.is_none() {
        let line = results.line("node acknowledged the revocation");
        done.shown = done.shown.and(line);
    }
    Ok(done)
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

fn print_document(
    node: &HostBinding,
    revoked: &Revoked,
    spaces: Option<Vec<SpaceRevocation>>,
) -> Result<()> {
    assert_eq!(node.state, HostBindingState::Revoked);
    let node_endpoint = node.node_endpoint.clone();
    print_json_data(&NodeRevocation {
        host_id: node.host_id.clone(),
        node_endpoint: node_endpoint
            .ok_or_else(|| incomplete("the revoked binding names no endpoint"))?,
        closed_sessions: revoked.closed_sessions,
        node_acknowledged: revoked.reason.is_none(),
        reason: revoked.reason.clone(),
        spaces,
    })
}

fn unconfirmed(error: &Error, unmarked: Option<&Error>) -> Error {
    let also = unmarked.map_or_else(String::new, |e| {
        format!("; the binding of this user could not be stored either: {e}")
    });
    incomplete(&format!(
        "kleyad did not confirm the revocation: {error}{also}; sessions with the node may still \
         be open, and `{Kleya} daemon stop` closes them; then repeat the command"
    ))
}

fn not_stored(revoked: &HostBinding, error: &Error) -> Error {
    incomplete(&format!(
        "kleyad revoked node '{}' and closed its sessions, but the binding of this user could \
         not be stored: {error}; repeat the command",
        revoked.host_id
    ))
}
