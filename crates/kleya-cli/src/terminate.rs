//! `kleya terminate`: unmount the Spaces of a Node, ask if that may have lost edits, and
//! terminate the Node. `06-launch-and-connect.md` specifies the steps.

use crate::{
    bindings::{can_be_of, is_manual, BindingStore},
    clap_args::{Cli, TerminateArgs},
    creds::{warn_of_deliveries, Parting},
    dispatch::{ask_within, confirm_or_cancel, drop_typed_ahead, Answer},
    exit_code::code_for,
    gone::{enrolled_by_hand, Missing},
    node::{refuse_unmanaged, resolve_provider_node},
    node_revoke::same_machine,
    output,
    plugin::{
        build_provider_config, resolve_active_provider, resolve_node_provider_binary, Described,
        NodeProviderClient,
    },
    space::{configured_spaces, unmount_remote_space, RemoteUnmount},
};
use kleya_core::{
    limits::{
        TERMINATE_PROMPT_TIMEOUT_SECONDS, TERMINATE_RECHECK_SECONDS,
        TERMINATE_UNMOUNT_TIMEOUT_SECONDS,
    },
    util::abridged,
    Error, ParsedConfig, PluginName, Result,
};
use kleya_ipc::{HostBinding, HostBindingState};
use node_core::{ProviderNode, ProviderNodeId};
use space_core::model::SpaceName;
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

/// Longest reason that is printed for one Space, in characters.
const REASON_CHARS_MAX: usize = 300;

/// Time limits of one `kleya terminate`.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// For each Space to unmount, and again to force that.
    pub unmount: Duration,
    /// Before a Space that the Node does not know is asked for once more.
    pub recheck: Duration,
    /// For an answer to the question whether edits may be lost.
    pub answer: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            unmount: Duration::from_secs(TERMINATE_UNMOUNT_TIMEOUT_SECONDS),
            recheck: Duration::from_secs(TERMINATE_RECHECK_SECONDS),
            answer: Duration::from_secs(TERMINATE_PROMPT_TIMEOUT_SECONDS),
        }
    }
}

/// A Space whose edits may not be stored.
struct Unconfirmed {
    space: SpaceName,
    reason: String,
    /// Whether a forced unmount can be tried.
    reachable: bool,
}

/// Why the Node is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    Declined,
    NoAnswer,
    NotAsked,
    Interrupted,
}

/// Dispatch `kleya terminate HANDLE [--yes] [--discard-unflushed]`.
pub async fn run(
    args: &TerminateArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    run_within(args, cli, cfg, cancel, Limits::default()).await
}

/// [`run`] with other time limits.
pub async fn run_within(
    args: &TerminateArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
    limits: Limits,
) -> Result<i32> {
    let store = BindingStore::open_default()?;
    let known = store.resolve(&args.handle)?;
    if let Some(known) = &known {
        check_scope(&known.scope, cli)?;
    }

    // A plugin or Node that is missing is found before any Space is unmounted.
    let provider = resolve_active_provider(cli.provider.as_deref(), cfg)?;
    let binary = resolve_node_provider_binary(cfg, &provider)?;
    if let Some(known) = &known {
        check_provider(known, &provider)?;
    }
    let mut client = NodeProviderClient::spawn(provider.clone(), &binary)?;
    let command = Command {
        args,
        cli,
        cfg,
        cancel,
        limits,
        pcfg: build_provider_config(cfg, &provider),
        provider,
        store,
    };
    let outcome = command.run(&mut client, known).await;
    let _ = client.shutdown().await;
    outcome
}

/// One `kleya terminate`.
struct Command<'a> {
    args: &'a TerminateArgs,
    cli: &'a Cli,
    cfg: &'a ParsedConfig,
    cancel: &'a CancellationToken,
    limits: Limits,
    provider: PluginName,
    pcfg: serde_json::Value,
    store: BindingStore,
}

impl Command<'_> {
    /// End the Node of the record `known`, or else the one that the provider knows by the handle.
    async fn run(
        &self,
        client: &mut NodeProviderClient,
        known: Option<HostBinding>,
    ) -> Result<i32> {
        let handle = &self.args.handle;
        let Some(known) = known else {
            let node = resolve_provider_node(client, handle, &self.pcfg, self.cancel).await?;
            // The provider can know a paired Node by a name that is no alias on this host.
            let record = self.record_of(&node.node_id)?;
            if record.is_none() {
                check_scope(&node.scope, self.cli)?;
            }
            return self.end(client, &node, record).await;
        };
        let id = ProviderNodeId::new(&known.host_id)?;
        let name = self.store.name_of(&known.host_id)?;
        // Taken before the question, because a slow answer can be about an earlier time.
        let asked_at = SystemTime::now();
        let answer = client.describe(id.clone(), self.pcfg.clone(), self.cancel);
        match answer.await {
            Ok(Described::Node(node)) => {
                check_known(&known, &id, &node)?;
                self.end(client, &node, Some(known)).await
            }
            Ok(Described::Absent(absence)) => {
                let missing = Missing {
                    store: &self.store,
                    record: &known,
                    name: name.as_deref(),
                    absence,
                    asked_at,
                };
                missing.settle(self.args.yes, self.cancel).await
            }
            Err(err) => {
                let is_no_id = matches!(err, Error::ConfigInvalid { .. });
                if is_no_id && is_manual(&known.provider) {
                    output::hint(enrolled_by_hand(name.as_deref().unwrap_or(id.as_str())));
                }
                Err(err)
            }
        }
    }

    /// Ask for consent, unmount the Spaces of `node` if it can still have some, and end it.
    async fn end(
        &self,
        client: &mut NodeProviderClient,
        node: &ProviderNode,
        mut record: Option<HostBinding>,
    ) -> Result<i32> {
        let Self { args, cancel, .. } = self;
        if !args.yes {
            drop_typed_ahead()?;
            if !confirm_or_cancel(end_question(&args.handle, node), cancel).await? {
                return Err(Error::UserAborted);
            }
            // It can have been paired and given a Space while nobody answered.
            record = self.record_of(&node.node_id)?;
        }
        if let Some(record) = record.as_ref().filter(|_| !node.state.has_ended()) {
            let spaces = spaces_on(record, args.discard_unflushed)?;
            let ready = release_spaces(args, self.cfg, record, &spaces, self.limits, cancel);
            if let Err(kept) = ready.await? {
                return Ok(report_kept(&args.handle, kept, self.limits));
            }
        }
        let name = self.store.name_of(node.node_id.as_str())?;
        let ended = client.terminate(node.node_id.clone(), self.pcfg.clone(), cancel);
        ended.await?;
        self.forget(node, record.as_ref(), name.as_deref())
    }

    /// Remove the record of `node`, which has ended, and say what is left.
    fn forget(
        &self,
        node: &ProviderNode,
        record: Option<&HostBinding>,
        name: Option<&str>,
    ) -> Result<i32> {
        let id = node.node_id.as_str();
        // Before the record goes, which knows the other names of the machine.
        let host_ids = record.map_or_else(|| vec![id.to_owned()], same_machine);
        assert!(!host_ids.is_empty(), "a machine has an ID");
        let removed = self.store.remove(id);
        let name = name.or(node.name.as_deref()).unwrap_or("-");
        let shown = output::line(format_args!("terminated: id={id} name={name}"));
        warn_of_deliveries(id, &host_ids, Parting::Terminated);
        removed?;
        shown.map(|()| 0)
    }

    /// What this host knows now about the machine to end.
    fn record_of(&self, id: &ProviderNodeId) -> Result<Option<HostBinding>> {
        let record = self.store.of_machine(id.as_str())?;
        if let Some(record) = &record {
            check_scope(&record.scope, self.cli)?;
            check_provider(record, &self.provider)?;
        }
        Ok(record)
    }
}

/// Check that `scope`, where the Node is, is the one that the operator expects.
fn check_scope(scope: &str, cli: &Cli) -> Result<()> {
    match cli.expected_account.as_deref() {
        Some(expected) if scope != expected => Err(Error::ConfigInvalid {
            reason: format!("node scope '{scope}' does not match expected scope '{expected}'"),
        }),
        _ => Ok(()),
    }
}

/// Refuse a Node of another provider. An ID is unique only at its own, and another provider could
/// end some other machine by it.
fn check_provider(binding: &HostBinding, provider: &PluginName) -> Result<()> {
    if can_be_of(binding, provider) {
        return Ok(());
    }
    let known = &binding.provider;
    Err(Error::ConfigInvalid {
        reason: format!(
            "this host knows '{}' as a Node of the compute provider '{known}', not of \
             '{provider}'; to terminate that Node, add --provider {known}",
            binding.host_id
        ),
    })
}

/// Check that `node`, the answer about `id`, is the Node of `record` and that kleya may end it.
fn check_known(record: &HostBinding, id: &ProviderNodeId, node: &ProviderNode) -> Result<()> {
    if node.node_id != *id {
        return Err(Error::Io(std::io::Error::other(format!(
            "the compute provider plugin was asked about the Node {id} and answered with another"
        ))));
    }
    // A provider can take the marks off a machine that has ended. The record then says that kleya
    // started it, but not one that was made by hand.
    if node.state.has_ended() && !is_manual(&record.provider) {
        return Ok(());
    }
    refuse_unmanaged(node)
}

/// The first question: the ID of the Node, its name at the provider, and whether it has ended.
fn end_question(handle: &str, node: &ProviderNode) -> String {
    let id = &node.node_id;
    let has_ended = node.state.has_ended();
    let name = node.name.as_deref();
    let shown = match name {
        Some(name) => format!("'{name}' ({id})"),
        // It can have lost its name with its end.
        None if has_ended => id.to_string(),
        None => format!("{id}, which has no name"),
    };
    let alias = if handle == id.as_str() || name == Some(handle) {
        String::new()
    } else {
        // A name on this host, or one that the provider has changed since it was asked.
        format!(", given as '{handle}'")
    };
    let end = if has_ended {
        ", which has already ended"
    } else {
        ""
    };
    format!("terminate {shown}{alias}{end}?")
}

/// Spaces that this host may have attached on the Node.
fn spaces_on(binding: &HostBinding, discard: bool) -> Result<Vec<SpaceName>> {
    if binding.state == HostBindingState::Pending {
        return Ok(Vec::new());
    }
    let listed = configured_spaces();
    if let Err(err) = &listed {
        output::hint(format_args!(
            "the Spaces configured on this host cannot be listed: {err}"
        ));
        if discard {
            return Ok(Vec::new());
        }
        output::hint("add --discard-unflushed to terminate the Node without unmounting any");
    }
    listed
}

/// Unmount every Space, and settle whether the Node may go although some did not confirm it.
async fn release_spaces(
    args: &TerminateArgs,
    cfg: &ParsedConfig,
    binding: &HostBinding,
    spaces: &[SpaceName],
    limits: Limits,
    cancel: &CancellationToken,
) -> Result<std::result::Result<(), Kept>> {
    let asked = unmount_all(cfg, binding, spaces, limits, cancel).await;
    let unconfirmed = match asked {
        Ok(unconfirmed) => unconfirmed,
        Err(kept) => return Ok(Err(kept)),
    };
    assert!(unconfirmed.len() <= spaces.len());
    if unconfirmed.is_empty() {
        return Ok(Ok(()));
    }
    for Unconfirmed { space, reason, .. } in &unconfirmed {
        output::hint(format_args!("space '{space}': {reason}"));
    }
    if !args.discard_unflushed {
        let question = loss_question(&args.handle, &binding.host_id, &unconfirmed);
        let kept = match ask_within(&question, limits.answer, cancel).await? {
            Answer::Yes => None,
            Answer::No => Some(Kept::Declined),
            Answer::Late => Some(Kept::NoAnswer),
            Answer::NotAsked => Some(Kept::NotAsked),
            Answer::Cancelled => Some(Kept::Interrupted),
        };
        if let Some(kept) = kept {
            return Ok(Err(kept));
        }
    }
    Ok(force_all(cfg, binding, &unconfirmed, limits.unmount, cancel).await)
}

/// Ask every Space to unmount. Returns those that did not confirm it.
///
/// The Node does not know a Space while its daemon registers again, for example after a restart
/// of `kleyad`. So a Space counts as not attached only if that is said twice.
async fn unmount_all(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    spaces: &[SpaceName],
    limits: Limits,
    cancel: &CancellationToken,
) -> std::result::Result<Vec<Unconfirmed>, Kept> {
    let limit = limits.unmount;
    let (mut unconfirmed, absent) = unmount_each(cfg, binding, spaces, limit, cancel).await?;
    if !absent.is_empty() {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Kept::Interrupted),
            () = tokio::time::sleep(limits.recheck) => {}
        }
        let (late, _) = unmount_each(cfg, binding, &absent, limit, cancel).await?;
        unconfirmed.extend(late);
    }
    Ok(unconfirmed)
}

/// Ask Spaces to unmount, one after another. Returns those that did not confirm it, and those
/// that the Node does not know.
async fn unmount_each(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    spaces: &[SpaceName],
    limit: Duration,
    cancel: &CancellationToken,
) -> std::result::Result<(Vec<Unconfirmed>, Vec<SpaceName>), Kept> {
    let (mut unconfirmed, mut absent) = (Vec::new(), Vec::new());
    let mut lost = (binding.state == HostBindingState::Revoked)
        .then(|| "the Node was revoked and is not contacted".to_owned());
    for space in spaces {
        let outcome = match &lost {
            Some(reason) => RemoteUnmount::Unconfirmed {
                reason: reason.clone(),
                reachable: false,
            },
            None => unmount_remote_space(cfg, binding, space, false, limit, cancel)
                .await
                .ok_or(Kept::Interrupted)?,
        };
        let (reason, reachable) = match outcome {
            RemoteUnmount::Confirmed { left } => {
                if let Some(left) = left {
                    let left = shortened(&left);
                    output::hint(format_args!(
                        "space '{space}': {left}; that is lost with the Node"
                    ));
                }
                continue;
            }
            RemoteUnmount::NotAttached => {
                absent.push(space.clone());
                continue;
            }
            RemoteUnmount::Unconfirmed { reason, reachable } => (reason, reachable),
        };
        let mut reason = shortened(&reason);
        if !reachable {
            lost.get_or_insert_with(|| "the Node cannot be reached".to_owned());
            reason.push_str("; it may not be attached there");
        }
        unconfirmed.push(Unconfirmed {
            space: space.clone(),
            reason,
            reachable,
        });
    }
    assert!(unconfirmed.len() + absent.len() <= spaces.len());
    Ok((unconfirmed, absent))
}

/// Force the unmount of each Space that can still be reached. That stores what it can.
async fn force_all(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    unconfirmed: &[Unconfirmed],
    limit: Duration,
    cancel: &CancellationToken,
) -> std::result::Result<(), Kept> {
    for Unconfirmed { space, .. } in unconfirmed.iter().filter(|space| space.reachable) {
        let outcome = unmount_remote_space(cfg, binding, space, true, limit, cancel)
            .await
            .ok_or(Kept::Interrupted)?;
        if let RemoteUnmount::Unconfirmed { reason, .. } = outcome {
            let reason = shortened(&reason);
            output::hint(format_args!(
                "space '{space}' after a forced unmount: {reason}"
            ));
        }
    }
    Ok(())
}

/// A Space on the Node can send a reason of any length. It is escaped when it is printed.
fn shortened(reason: &str) -> String {
    abridged(reason, REASON_CHARS_MAX)
}

fn loss_question(handle: &str, id: &str, unconfirmed: &[Unconfirmed]) -> String {
    assert!(!unconfirmed.is_empty());
    let node = if handle == id {
        format!("'{id}'")
    } else {
        format!("'{handle}' ({id})")
    };
    let names: Vec<String> = unconfirmed
        .iter()
        .map(|space| format!("'{}'", space.space))
        .collect();
    let kind = if names.len() == 1 { "Space" } else { "Spaces" };
    let names = names.join(", ");
    format!(
        "terminate {node} although edits in {kind} {names} may not be stored and would be lost?"
    )
}

/// Say that the Node was not terminated, why, and what can be done. Returns the exit code.
fn report_kept(handle: &str, kept: Kept, limits: Limits) -> i32 {
    let reason = match kept {
        Kept::Declined => "the loss of edits was not accepted".to_owned(),
        Kept::NoAnswer => format!("no answer within {} s", limits.answer.as_secs()),
        Kept::NotAsked => {
            "stdin or stderr is not a terminal, so nobody could be asked about lost edits".into()
        }
        Kept::Interrupted => "interrupted".to_owned(),
    };
    output::hint(format_args!("node '{handle}' was not terminated: {reason}"));
    output::hint(
        "repeat the command once the Spaces can unmount, or add --discard-unflushed to accept \
         that their edits may be lost",
    );
    let node = handle.to_owned();
    code_for(&match kept {
        Kept::Interrupted => Error::NodeWaitCancelled { node },
        Kept::Declined | Kept::NoAnswer | Kept::NotAsked => Error::UserAborted,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn unconfirmed(names: &[&str]) -> Vec<Unconfirmed> {
        let space = |name: &&str| Unconfirmed {
            space: SpaceName::new(*name).unwrap(),
            reason: String::new(),
            reachable: true,
        };
        names.iter().map(space).collect()
    }

    #[test]
    fn the_question_names_the_node_and_every_space() {
        let one = loss_question("dev", "n-1", &unconfirmed(&["docs"]));
        assert!(
            one.contains("terminate 'dev' (n-1) although") && one.contains("in Space 'docs' may")
        );
        let two = loss_question("n-1", "n-1", &unconfirmed(&["docs", "work"]));
        assert!(two.starts_with("terminate 'n-1' although"), "{two}");
        assert!(two.contains("in Spaces 'docs', 'work' may"), "{two}");
    }

    #[test]
    fn long_reasons_from_a_node_are_cut_short() {
        assert_eq!(shortened("busy\u{1b}[2K"), "busy\u{1b}[2K");
        for length in [REASON_CHARS_MAX - 1, REASON_CHARS_MAX, REASON_CHARS_MAX + 1] {
            let printed = shortened(&"ä".repeat(length));
            assert_eq!(printed.chars().count(), length.min(REASON_CHARS_MAX));
        }
    }

    #[test]
    fn a_kept_node_exits_with_10_or_130() {
        let limits = Limits::default();
        assert!(limits.unmount > Duration::from_secs(30));
        for kept in [Kept::Declined, Kept::NoAnswer, Kept::NotAsked] {
            assert_eq!(report_kept("dev", kept, limits), 10);
        }
        assert_eq!(report_kept("dev", Kept::Interrupted, limits), 130);
    }
}
