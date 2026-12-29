//! Why the connection to a Node was lost, if its provider knows.
//!
//! Only a command that has lost its connection asks, so one that works sends no request more.

use crate::{
    bindings::{is_manual, BindingStore},
    bus::name_of_node,
    plugin::{build_provider_config, resolve_node_provider_binary, Described, NodeProviderClient},
};
use kleya_core::{limits::LOST_NODE_ASKED_SECONDS, Error, ParsedConfig, Result};
use node_core::{ProviderNode, ProviderNodeId, ProviderNodeState};
use std::{fmt, io, time::Duration};
use tokio_util::sync::CancellationToken;

/// The end of a session without an answer, as the error inside of an [`Error::Io`].
#[derive(Debug)]
struct Lost {
    host_id: String,
    /// What has ended.
    what: String,
    /// What is probably the reason if the provider says nothing.
    guess: &'static str,
}

impl fmt::Display for Lost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}. {}", self.what, self.guess)
    }
}

impl std::error::Error for Lost {}

fn eof(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::UnexpectedEof, error))
}

/// The error of a session with the Node `host_id` whose program had not ended.
pub(crate) fn unfinished(host_id: &str) -> Error {
    let node = name_of_node(host_id);
    let what = format!("the connection to Node '{node}' ended before the program did");
    let guess = "kleyad or kleya-noded may have restarted there, and the program was then ended";
    lost(host_id, what, guess)
}

fn lost(host_id: &str, what: String, guess: &'static str) -> Error {
    eof(Lost {
        host_id: host_id.to_owned(),
        what,
        guess,
    })
}

/// The error of a session with the Node `host_id` that ended while a request had no answer.
pub(crate) fn unanswered(host_id: &str) -> Error {
    let node = name_of_node(host_id);
    let what = format!("the connection to Node '{node}' ended before it answered");
    lost(
        host_id,
        what,
        "kleyad or kleya-noded may have restarted there",
    )
}

/// Add what the provider says to an `error` that a lost session has caused. Every other one, and
/// one of which the provider knows nothing in time, stays as it is.
pub(crate) async fn explained(
    error: Error,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Error {
    let Error::Io(inner) = &error else {
        return error;
    };
    let Some(lost) = inner.get_ref().and_then(|e| e.downcast_ref::<Lost>()) else {
        return error;
    };
    let limit = Duration::from_secs(LOST_NODE_ASKED_SECONDS);
    let asked = Box::pin(ask_provider(&lost.host_id, cfg, cancel));
    // Whatever keeps the provider from answering is not why the command has failed.
    let Ok(Ok(Some(node))) = tokio::time::timeout(limit, asked).await else {
        return error;
    };
    match fate(&node) {
        Some(fate) => eof(format!("{}: {fate}", lost.what)),
        None => error,
    }
}

async fn ask_provider(
    host_id: &str,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<Option<ProviderNode>> {
    let record = BindingStore::open_default()?.read_by_id(host_id)?;
    let Some(record) = record.filter(|record| !is_manual(&record.provider)) else {
        return Ok(None);
    };
    let id = ProviderNodeId::new(host_id)?;
    let binary = resolve_node_provider_binary(cfg, &record.provider)?;
    let config = build_provider_config(cfg, &record.provider);
    let mut client = NodeProviderClient::spawn(record.provider, &binary)?;
    let found = client.describe(id.clone(), config, cancel).await?;
    Ok(match found {
        Described::Node(node) if node.node_id == id => Some(node),
        Described::Node(_) | Described::Absent(_) => None,
    })
}

/// What became of `node`, or `None` if it runs as far as its provider knows.
fn fate(node: &ProviderNode) -> Option<String> {
    let state = match node.state {
        ProviderNodeState::Stopping => "is being stopped",
        ProviderNodeState::Stopped => "was stopped",
        ProviderNodeState::Terminating => "is being terminated",
        ProviderNodeState::Terminated => "was terminated",
        ProviderNodeState::Pending | ProviderNodeState::Running | ProviderNodeState::Unknown => {
            return None;
        }
    };
    let provider = &node.provider;
    let why = if node.reclaimed {
        ", because the provider has taken its spot capacity back"
    } else {
        ""
    };
    Some(format!("{provider} says that the Node {state}{why}"))
}
