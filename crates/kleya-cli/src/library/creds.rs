//! `kleya library creds`: give the servers of an attached Library their credentials, for a time.

use super::{
    invalid, load,
    nodes::{self, FAILED_TO_TAKE},
};
use crate::{
    bus::{resolve_runtime_paths, KleyadBus},
    caller::Kleya,
    clap_args::{Cli, LibraryCredsCommand, LibraryCredsSyncArgs},
    creds::utc_minutes,
    interrupt::{refuse_interrupted, wait_or_cancel},
    launch_rest::operand,
    node::resolve_binding_for_handle,
    node_session::paired,
    output,
    session::{
        ask_noded, check_takes_secrets, check_ttl, needs_of, unreadable, AtTerminal, ForServers,
        Named, Need, Purpose, Receiver, Taken, Terms, ToServers, NOT_KNOWN,
    },
};
use kleya_core::{util::shell_word, ParsedConfig, Result, SecretName};
use kleya_ipc::HostBinding;
use node_core::{
    library::{Library, LibraryReport},
    NodeControlReply, NodeControlRequest,
};
use std::collections::BTreeSet;
use tokio_util::sync::CancellationToken;

pub(super) async fn run(
    command: &LibraryCredsCommand,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match command {
        LibraryCredsCommand::Sync(args) => sync(args, cli, cfg, cancel).await,
        LibraryCredsCommand::Revoke { node } => revoke(node, cli, cfg, cancel).await,
    }
}

/// The Node `handle`, paired. What follows keeps to this one, even if another gets the name.
async fn paired_node(
    handle: &str,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<HostBinding> {
    let binding = resolve_binding_for_handle(handle, cli, cfg, cancel).await?;
    let pairing = Box::pin(paired(cfg, binding));
    wait_or_cancel(handle, cancel, pairing).await
}

async fn sync(
    args: &LibraryCredsSyncArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    check_ttl(args.ttl_hours)?;
    // Once: the questions, the packet and its digest are all about what was read here.
    let (library, _) = load(&args.library)?;
    let needs = needs_of(&library)?;
    let (name, handle) = (&library.index().name, args.node.as_str());
    if needs.is_empty() {
        output::line(format_args!("the Library '{name}' needs no credentials"))?;
        return Ok(0);
    }
    let secrets: BTreeSet<SecretName> = needs.iter().map(|it| it.secret().clone()).collect();
    let named = Named::for_servers(secrets, cfg)?;
    let plan = named.plan_for_servers()?;
    let binding = paired_node(handle, cli, cfg, cancel).await?;
    let report = nodes::ask_status(cfg, &binding, cancel).await?;
    check_attached(&report, &library, args)?;
    let changed_on_node = report.items_total > 0;

    list(&needs, (handle, &binding), &library);
    let to = ToServers {
        library: &args.library,
        needs: &needs,
        changed_on_node,
    };
    let terms = Terms {
        receiver: Receiver::node(handle, &binding),
        purpose: Purpose::Servers {
            to,
            ttl_hours: args.ttl_hours,
        },
    };
    let consented = plan.ask(&terms, &mut AtTerminal { cancel }).await?;
    let values = ForServers::issue(&consented, &library, to)?;
    let expires = deliver(values, (handle, &binding), cfg, cancel).await?;
    let count = needs.len();
    let credentials = if count == 1 {
        "credential"
    } else {
        "credentials"
    };
    output::line(format_args!(
        "sent {count} {credentials} for the Library '{name}' to node '{handle}'"
    ))?;
    output::hint(format_args!(
        "harnesses, terminals and shells that start on the Node now get them until {}. What runs \
         already has to be started again, and the service of OpenCode 2 ends with: opencode \
         service stop",
        utc_minutes(expires)
    ));
    Ok(0)
}

/// Refuse a Node that has another Library, because its servers are not those of the question.
fn check_attached(
    report: &LibraryReport,
    library: &Library,
    args: &LibraryCredsSyncArgs,
) -> Result<()> {
    let handle = args.node.as_str();
    let word = shell_word(handle);
    if report.digest.as_ref() == Some(library.digest()) {
        if report.items_total > 0 {
            output::hint(format_args!(
                "somebody has changed files of the Library on node '{handle}', which can be what \
                 gets the credentials. To see them, run: {Kleya} library status --node {word}"
            ));
        }
        return Ok(());
    }
    let has = match &report.name {
        None => "no Library".to_owned(),
        Some(name) if *name == library.index().name => {
            format!("another version of the Library '{name}'")
        }
        Some(name) => format!("the Library '{name}'"),
    };
    Err(invalid(format!(
        "node '{handle}' has {has}; nothing was sent. Attach this one first: {Kleya} library \
         attach {} --node {word}",
        operand(&args.library)
    )))
}

/// Say what gets what, before the first question.
fn list(needs: &[Need<'_>], (handle, binding): (&str, &HostBinding), library: &Library) {
    debug_assert!(!needs.is_empty());
    output::hint(format_args!(
        "servers of the Library '{}' on node '{handle}' ({}) that need credentials:",
        library.index().name,
        binding.host_id
    ));
    for need in needs {
        output::hint(format_args!(
            "  {} gets {}",
            need.server(),
            need.credential()
        ));
    }
}

/// Send the values, and return when the Node wipes them.
async fn deliver(
    values: ForServers<'_>,
    (handle, binding): (&str, &HostBinding),
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<u64> {
    // Boxed, because the futures are large.
    let mut bus = Box::pin(open_bus(handle, binding, cfg, cancel)).await?;
    refuse_interrupted(handle, cancel).await?;
    let ready = values.prepare((handle, binding))?;
    let expires = ready.expires;
    let sending = Box::pin(ready.send(&mut bus, binding));
    let taken = wait_or_cancel(handle, cancel, sending).await;
    match taken {
        Ok(Taken::Yes) => Ok(expires),
        Ok(Taken::No(reason)) => Err(nodes::failure(format!("{FAILED_TO_TAKE}: {reason}"))),
        Err(error) => {
            output::hint(format_args!(
                "node '{handle}' can have got the credentials. To wipe them there, run: {Kleya} \
                 library creds revoke --node {}",
                shell_word(handle)
            ));
            Err(error)
        }
    }
}

/// The way to `kleya-noded` on a Node that can take credentials.
async fn open_bus(
    handle: &str,
    binding: &HostBinding,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<KleyadBus> {
    let paths = resolve_runtime_paths()?;
    let opening = async {
        let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
        check_takes_secrets(&mut bus, binding).await?;
        Ok(bus)
    };
    wait_or_cancel(handle, cancel, opening).await
}

async fn revoke(
    handle: &str,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let binding = paired_node(handle, cli, cfg, cancel).await?;
    let mut bus = Box::pin(open_bus(handle, &binding, cfg, cancel)).await?;
    let request = NodeControlRequest::LibraryCredentialsRevoke {};
    let asking = Box::pin(ask_noded(&mut bus, &binding, &request, NOT_KNOWN));
    match wait_or_cancel(handle, cancel, asking).await? {
        NodeControlReply::Ok => {}
        NodeControlReply::Invalid { reason } => {
            return Err(nodes::failure(format!(
                "the Node did not wipe the credentials: {reason}"
            )))
        }
        NodeControlReply::Health { .. } => return Err(unreadable(NOT_KNOWN)),
    }
    output::line(format_args!(
        "node '{handle}' has no credentials for its Library any more"
    ))?;
    output::hint(
        "programs that run there keep what they got, and a stored secret works until its issuer \
         ends it",
    );
    Ok(0)
}
