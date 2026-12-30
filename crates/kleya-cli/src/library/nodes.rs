//! `kleya library attach`, `detach` and `status`: requests to paired Nodes.

use super::status::{code_of_error, combined, Asked, At, Here, LibraryNodeStatus, State};
use crate::{
    bindings::{refuse_revoked, BindingStore},
    bus::{resolve_runtime_paths, KleyadBus},
    caller::Kleya,
    clap_args::{Cli, LibraryChangeArgs},
    envelope,
    interrupt::wait_or_cancel,
    node::{random_digest, read_node_frame, resolve_binding_for_handle},
    node_session::open_verified_node_session,
    output,
};
use kleya_core::{Error, LibraryName, ParsedConfig, Result};
use kleya_ipc::{write_frame, HostBinding, HostBindingState, StreamDirection};
use node_core::{
    library::{
        limits::{
            LIBRARY_CHANGE_TIMEOUT_SECONDS, LIBRARY_STATUS_NODES_MAX,
            LIBRARY_STATUS_TIMEOUT_SECONDS,
        },
        Library, LibraryReport,
    },
    NodeFrame, NodeRequest, StreamRole,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncWriteExt as _, sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;

/// Exit code of a command that was interrupted.
pub(super) const INTERRUPTED: i32 = 130;
/// What a refused delivery begins with.
pub(super) const FAILED_TO_TAKE: &str = "the Node did not take the credentials";
const CHANGE_TIMEOUT: Duration = Duration::from_secs(LIBRARY_CHANGE_TIMEOUT_SECONDS);
const STATUS_TIMEOUT: Duration = Duration::from_secs(LIBRARY_STATUS_TIMEOUT_SECONDS);
/// Wait for the reason of a Node that no longer reads the bundle.
const REASON_TIMEOUT: Duration = Duration::from_secs(5);
const _: () = assert!(REASON_TIMEOUT.as_secs() < CHANGE_TIMEOUT.as_secs());

/// The Nodes of one command, each once and with the name to show.
pub(crate) struct Nodes {
    nodes: Vec<(String, HostBinding)>,
    is_named: bool,
}

impl Nodes {
    /// Resolve every handle, so that a wrong one is found before anything is changed.
    pub async fn named(
        handles: &[String],
        cli: &Cli,
        cfg: &ParsedConfig,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let mut seen = BTreeSet::new();
        let mut nodes = Vec::new();
        for handle in handles {
            let binding = resolve_binding_for_handle(handle, cli, cfg, cancel).await?;
            if seen.insert(binding.host_id.clone()) {
                nodes.push((handle.clone(), binding));
            }
        }
        Ok(Self {
            nodes,
            is_named: true,
        })
    }

    /// The Nodes with the names to show.
    pub fn into_vec(self) -> Vec<(String, HostBinding)> {
        self.nodes
    }

    /// Every Node that is paired with this machine.
    pub fn paired() -> Result<Self> {
        let mut nodes = Vec::new();
        let Some(store) = BindingStore::open_existing()? else {
            return Ok(Self {
                nodes,
                is_named: false,
            });
        };
        for binding in store.list()? {
            if binding.state == HostBindingState::Paired && refuse_revoked(&binding).is_ok() {
                let alias = store.name_of(&binding.host_id)?;
                nodes.push((alias.unwrap_or_else(|| binding.host_id.clone()), binding));
            }
        }
        Ok(Self {
            nodes,
            is_named: false,
        })
    }
}

/// A request, and the bundle that goes with it.
struct Message {
    request: NodeRequest,
    bundle: Option<Arc<Library>>,
}

impl Message {
    fn to_attach(library: &Arc<Library>, dry_run: bool, force: bool) -> Self {
        Self {
            request: NodeRequest::LibraryAttach {
                bundle: library.payload(),
                dry_run,
                force,
            },
            bundle: Some(Arc::clone(library)),
        }
    }
}

/// Ask a Node about its Library.
async fn ask(cfg: &ParsedConfig, binding: &HostBinding, message: Message) -> Result<LibraryReport> {
    let (mut bus, session, mut control) = open_verified_node_session(cfg, binding).await?;
    let start = NodeFrame::Start {
        id: random_digest()?.as_str().to_owned(),
        request: message.request,
        ignore_readiness: false,
    };
    write_frame(&mut control, &start).await?;
    let sending = async {
        if let Some(library) = &message.bundle {
            let role = Some(StreamRole::Library.as_u8());
            let opened = bus.open_and_claim_stream(&session, StreamDirection::Uni, role);
            let (_, _, mut stream) = opened.await?;
            stream.write_all(library.bundle()).await?;
            stream.shutdown().await?;
        }
        Ok::<_, Error>(())
    };
    let reading = read_node_frame(&mut control);
    let answer = {
        tokio::pin!(sending, reading);
        // A Node that refuses the bundle answers before it has read all of it.
        tokio::select! {
            answer = &mut reading => answer,
            sent = &mut sending => match sent {
                Ok(()) => reading.await,
                Err(error) => tokio::time::timeout(REASON_TIMEOUT, reading)
                    .await
                    .unwrap_or(Err(error)),
            },
        }
    };
    let _ = bus.close_session(&session).await;
    match answer? {
        NodeFrame::Library { report } => Ok(report),
        NodeFrame::Invalid { reason } => Err(Error::ConfigInvalid { reason }),
        NodeFrame::Failed { reason } => Err(failure(reason)),
        other => Err(failure(format!(
            "unexpected Library reply: {}",
            other.kind()
        ))),
    }
}

pub(super) fn failure(reason: String) -> Error {
    Error::Io(io::Error::other(reason))
}

/// Ask a Node, and refuse an answer that is late or cannot be true.
async fn ask_within(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    (message, asked): (Message, Asked<'_>),
    limit: Duration,
    cancel: &CancellationToken,
) -> Result<LibraryReport> {
    let late = |_| failure(format!("no answer within {} s", limit.as_secs()));
    let work = async {
        tokio::time::timeout(limit, ask(cfg, binding, message))
            .await
            .map_err(late)?
    };
    let report = wait_or_cancel(&binding.host_id, cancel, work).await?;
    if !asked.is_answered_by(&report) {
        return Err(failure(
            "kleya-noded sent a report that does not fit the request".into(),
        ));
    }
    Ok(report)
}

/// What one Node says about its Library.
pub(super) async fn ask_status(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    cancel: &CancellationToken,
) -> Result<LibraryReport> {
    let message = Message {
        request: NodeRequest::LibraryStatus,
        bundle: None,
    };
    let request = (message, Asked::Status);
    ask_within(cfg, binding, request, STATUS_TIMEOUT, cancel).await
}

/// Install `library` on the Node of a launch, and return what the Node reports.
pub(super) async fn attach_at_launch(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    library: &Arc<Library>,
    cancel: &CancellationToken,
) -> Result<LibraryReport> {
    let dry_run = false;
    let message = Message::to_attach(library, dry_run, false);
    let request = (message, Asked::Attach { library, dry_run });
    ask_within(cfg, binding, request, CHANGE_TIMEOUT, cancel).await
}

/// Install `library`, which the operator calls `argument`, on one Node after another.
pub(super) async fn attach(
    cfg: &ParsedConfig,
    nodes: &Nodes,
    (library, argument): (Library, &str),
    args: &LibraryChangeArgs,
    cancel: &CancellationToken,
) -> Result<i32> {
    let library = Arc::new(library);
    let message = || Message::to_attach(&library, args.dry_run, args.force);
    let asked = Asked::Attach {
        library: &library,
        dry_run: args.dry_run,
    };
    let request = Request {
        message: &message,
        asked,
        library: Some(argument),
    };
    change(cfg, nodes, &request, args.json, cancel).await
}

/// Remove the Library from one Node after another.
pub(super) async fn detach(
    cfg: &ParsedConfig,
    nodes: &Nodes,
    args: &LibraryChangeArgs,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (dry_run, force) = (args.dry_run, args.force);
    let message = || Message {
        request: NodeRequest::LibraryDetach { dry_run, force },
        bundle: None,
    };
    let asked = Asked::Detach { dry_run };
    let request = Request {
        message: &message,
        asked,
        library: None,
    };
    change(cfg, nodes, &request, args.json, cancel).await
}

/// What every Node of one command is asked.
struct Request<'a> {
    message: &'a dyn Fn() -> Message,
    asked: Asked<'a>,
    /// How the operator names the Library.
    library: Option<&'a str>,
}

async fn change(
    cfg: &ParsedConfig,
    nodes: &Nodes,
    request: &Request<'_>,
    json: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let mut results = Vec::new();
    let mut codes = Vec::new();
    for (node, binding) in &nodes.nodes {
        let one = ((request.message)(), request.asked);
        let answer = ask_within(cfg, binding, one, CHANGE_TIMEOUT, cancel).await;
        if cancel.is_cancelled() && answer.is_err() {
            output::hint(format_args!(
                "interrupted at node '{node}', which may still complete the change; \
                 to see its state, run: {Kleya} library status --node {node}"
            ));
            // The Nodes before it are done, and nobody else says how that went.
            if json && !results.is_empty() {
                envelope::print_json_list(&results)?;
            }
            return Ok(INTERRUPTED);
        }
        let (result, code) = match answer {
            Ok(report) => {
                let result = LibraryNodeStatus::changed(At::Node(node), report);
                let code = result.code_of_change();
                (result, code)
            }
            Err(error) => {
                let result = LibraryNodeStatus::failed(At::Node(node), None, &error);
                (result, code_of_error(&error))
            }
        };
        if !json {
            result.print_change()?;
        }
        result.advise(request.library);
        results.push(result);
        codes.push(code);
    }
    if json {
        envelope::print_json_list(&results)?;
    }
    Ok(combined(&codes))
}

/// The Libraries of this machine that Nodes are compared with.
struct Shelf {
    /// The one that the operator named.
    named: Option<Library>,
    /// Others by their name, if they are here and valid.
    found: BTreeMap<LibraryName, Option<Library>>,
}

impl Shelf {
    fn compare(&mut self, name: Option<&LibraryName>) -> Here<'_> {
        let library = match (&self.named, name) {
            (Some(named), _) => Some(named),
            (None, None) => None,
            (None, Some(name)) => {
                let found = self.found.entry(name.clone());
                // A Node chooses this name, which is one directory below the Libraries.
                let load = || super::load(name.as_str()).ok().map(|(library, _)| library);
                found.or_insert_with(load).as_ref()
            }
        };
        library.map_or(Here::Unknown, |library| {
            Here::Is(&library.index().name, library.digest())
        })
    }
}

/// Compare the Library of each Node with its files and with the one here. Returns each Node with
/// its exit code, or none after an interrupt. Without a Node, no daemon is started.
pub(super) async fn status(
    cfg: &ParsedConfig,
    nodes: &Nodes,
    named: Option<Library>,
    cancel: &CancellationToken,
) -> Result<Option<Vec<(LibraryNodeStatus, i32)>>> {
    if nodes.nodes.is_empty() {
        return Ok(Some(Vec::new()));
    }
    // Once, or each request would start a daemon of its own.
    let paths = resolve_runtime_paths()?;
    tokio::select! {
        biased;
        bus = KleyadBus::connect_or_start(cfg, &paths) => drop(bus?),
        () = cancel.cancelled() => return Ok(None),
    }
    let answers = ask_all(cfg, nodes, cancel).await?;
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let mut shelf = Shelf {
        named,
        found: BTreeMap::new(),
    };
    let mut results = Vec::new();
    for ((node, _), answer) in nodes.nodes.iter().zip(answers) {
        let at = At::Node(node);
        let result = match answer {
            Ok(report) => {
                let name = report.name.clone();
                LibraryNodeStatus::reported(at, report, shelf.compare(name.as_ref()))
            }
            Err(error) => LibraryNodeStatus::failed(at, Some(State::Unreachable), &error),
        };
        let code = result.code_of_status(nodes.is_named);
        results.push((result, code));
    }
    Ok(Some(results))
}

/// Ask all Nodes, a few at a time. The answers are in the order of the Nodes.
async fn ask_all(
    cfg: &ParsedConfig,
    nodes: &Nodes,
    cancel: &CancellationToken,
) -> Result<Vec<Result<LibraryReport>>> {
    let free = Arc::new(Semaphore::new(LIBRARY_STATUS_NODES_MAX));
    let mut asking = JoinSet::new();
    for (index, (_, binding)) in nodes.nodes.iter().enumerate() {
        let (free, cfg, binding) = (Arc::clone(&free), cfg.clone(), binding.clone());
        let cancel = cancel.clone();
        asking.spawn(async move {
            let _slot = free.acquire().await;
            let answer = ask_status(&cfg, &binding, &cancel).await;
            (index, answer)
        });
    }
    let mut answers = BTreeMap::new();
    while let Some(answer) = asking.join_next().await {
        let (index, answer) = answer.map_err(io::Error::other)?;
        answers.insert(index, answer);
    }
    assert_eq!(answers.len(), nodes.nodes.len());
    Ok(answers.into_values().collect())
}
