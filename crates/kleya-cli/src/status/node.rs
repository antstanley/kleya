//! What a paired Node says of itself, over `kleya/core/1` and through the local `kleyad`.

use super::{
    advice::{about_absent, Place},
    health::{judge_node, Measurer},
    hosts::{Machine, Paired},
    limited,
    report::{cut, HostStatus, ProblemKind, SpaceReport},
    spaces::{Judge, SpaceFacts},
    ASKED,
};
use crate::{
    bus::{state_at, BusFailure, KleyadBus, RemoteAnswer, RuntimePaths, LOCAL_REVISION},
    caller::Kleya,
    space::{read_space_reply, Program},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::{
    limits::{NODES_ASKED_SECONDS, STATUS_SPACES_MAX},
    util::shell_word,
    CapabilityName, Error, PluginName, Result,
};
use kleya_ipc::{
    BusErrorCode, CapabilityDescriptor, CoreErrorCode, CoreFrame, HostBinding, RemoteCoreOptions,
};
use node_core::{NodeControlReply, NodeControlRequest};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
};
use tokio::time::{timeout, Instant};

/// What the requests to all Nodes have in common.
#[derive(Debug)]
pub(super) struct Asker {
    pub(super) paths: RuntimePaths,
    /// Spaces to which this host can give access.
    pub(super) configured: Vec<SpaceName>,
    /// Providers whose plugin is installed, so that it can list their Nodes.
    pub(super) listing: BTreeSet<PluginName>,
    /// Unix time.
    pub(super) now: u64,
}

/// What has not been answered yet.
#[derive(Debug)]
enum Awaited {
    /// Whether the Node is there.
    Node,
    /// Which daemons it has.
    Daemons,
    Spaces(VecDeque<SpaceName>),
    /// How it is.
    Health,
}

/// Ask `machine` for everything. What has arrived when its time is over counts, and the rest is
/// unknown.
pub(super) async fn ask(asker: &Asker, machine: &Machine) -> HostStatus {
    let mut host = HostStatus::of_node(machine, 0);
    let mut awaited = Awaited::Node;
    let work = ask_everything(asker, machine, &mut host, &mut awaited);
    // It drops the connection to `kleyad`, which then ends the request.
    let (why, is_silent) = match timeout(ASKED, Box::pin(work)).await {
        Ok(Ok(())) => return host,
        // That says nothing about the Node.
        Ok(Err(error)) => {
            let error = cut(&error.to_string());
            let why =
                format!("could not be asked, because the kleyad of this host failed: {error}");
            (why, false)
        }
        Err(_) => (
            format!("did not answer within {NODES_ASKED_SECONDS} s"),
            true,
        ),
    };
    match awaited {
        Awaited::Node if is_silent => {
            host.unknown(format!("{why}. {}", asker.about(&machine.names()[0])));
        }
        Awaited::Node => host.unknown(why),
        Awaited::Daemons => host.unknown(format!("which daemons and Spaces it has: it {why}")),
        Awaited::Spaces(spaces) => {
            for space in spaces {
                host.space_unknown(&space, &format!("the Node {why}"));
            }
            // It would have been asked after the Spaces.
            if says_health(&host) {
                health_unknown(&mut host, &format!("the Node {why}"));
            }
        }
        Awaited::Health => health_unknown(&mut host, &format!("the Node {why}")),
    }
    host
}

/// Ask the Node under each of its names, until it accepts one.
async fn ask_everything(
    asker: &Asker,
    machine: &Machine,
    host: &mut HostStatus,
    awaited: &mut Awaited,
) -> Result<()> {
    let Some(mut bus) = KleyadBus::connect_existing(&asker.paths).await? else {
        return Err(Error::Io(io::Error::other(
            "the kleyad of this host has ended",
        )));
    };
    // The command says for all Nodes together which ones it waits for.
    bus.announces_waits = false;
    let begun = Instant::now();
    let mut refusal = None;
    for (index, paired) in machine.names().iter().enumerate() {
        let failure = match send(&mut bus, &paired.binding, CoreFrame::Park).await? {
            Ok(answer) => {
                *host = HostStatus::of_node(machine, index);
                return ask_daemons(asker, paired, &mut bus, answer, host, awaited).await;
            }
            Err(failure) => failure,
        };
        // Another pairing may have replaced this one.
        let is_last = failure.code != BusErrorCode::Unauthorized;
        refusal = refusal.or(Some(describe(&failure, begun, asker, paired)));
        if is_last {
            break;
        }
    }
    host.unknown(refusal.unwrap_or_else(|| "has no name".to_owned()));
    Ok(())
}

/// Why the Node could not be asked at all.
fn describe(failure: &BusFailure, begun: Instant, asker: &Asker, paired: &Paired) -> String {
    let reason = cut(&failure.reason);
    match failure.code {
        BusErrorCode::NoAnswer => {
            let seconds = begun.elapsed().as_secs();
            format!("did not answer within {seconds} s. {}", asker.about(paired))
        }
        BusErrorCode::Unauthorized => format!(
            "does not accept this host: {reason}. 'kleya node enroll --help' says how to pair it \
             again"
        ),
        // It may well be there, so nothing here advises to forget it.
        _ => match asker.listing.get(&paired.binding.provider) {
            Some(provider) => format!("could not be asked: {reason}. {}", state_at(provider)),
            None => format!("could not be asked: {reason}"),
        },
    }
}

/// Ask a Node that has answered `Park` for its daemons, and each of its Spaces.
async fn ask_daemons(
    asker: &Asker,
    paired: &Paired,
    bus: &mut KleyadBus,
    parked: RemoteAnswer,
    host: &mut HostStatus,
    awaited: &mut Awaited,
) -> Result<()> {
    let update = format!("run {Kleya} node update {}", shell_word(&paired.name));
    let revision = cut(&parked.node_revision);
    let is_other = revision != LOCAL_REVISION;
    host.kleyad_revision = Some(revision.clone());
    if is_other {
        // It would refuse everything else.
        host.problem(
            ProblemKind::Revision,
            other_build("kleyad", &revision, &update),
        );
        return Ok(());
    }
    *awaited = Awaited::Daemons;
    let capabilities = match send(bus, &paired.binding, CoreFrame::ListCapabilities).await? {
        Ok(RemoteAnswer {
            frame: CoreFrame::Capabilities { capabilities },
            ..
        }) => capabilities,
        other => {
            let why = refusal(other);
            host.unknown(format!("which daemons and Spaces it has: {why}"));
            return Ok(());
        }
    };
    let mut nodes = capabilities
        .iter()
        .filter(|it| it.capability.as_str() == "nodes");
    if let Some(noded) = nodes.next() {
        let revision = cut(&noded.revision);
        if revision != LOCAL_REVISION {
            let text = other_build("kleya-noded", &revision, &update);
            host.problem(ProblemKind::Revision, text);
        }
        host.noded_revision = Some(revision);
    } else {
        let text = format!(
            "kleya-noded does not run, so that no program can be started. Run {Kleya} cap enable \
             nodes --node {}",
            shell_word(&paired.name)
        );
        host.problem(ProblemKind::NodesStopped, text);
    }
    ask_spaces(asker, paired, bus, &capabilities, host, awaited).await?;
    // Last, because `kleyad` does not give up a request that the Node may act on, and does nothing
    // else for this Node meanwhile. So a `kleya-noded` that hangs would hide the Spaces.
    if says_health(host) {
        *awaited = Awaited::Health;
        ask_health(asker, paired, bus, host).await?;
    }
    Ok(())
}

/// Whether the Node has a `kleya-noded` that this `kleya` understands.
fn says_health(host: &HostStatus) -> bool {
    host.noded_revision.as_deref() == Some(LOCAL_REVISION)
}

fn health_unknown(host: &mut HostStatus, why: &str) {
    host.unknown(format!(
        "how full its disk and memory are, and what runs there: {why}"
    ));
}

/// Ask `kleya-noded` how the Node is.
async fn ask_health(
    asker: &Asker,
    paired: &Paired,
    bus: &mut KleyadBus,
    host: &mut HostStatus,
) -> Result<()> {
    let payload = serde_json::to_vec(&NodeControlRequest::Health {}).map_err(io::Error::other)?;
    let frame = CoreFrame::CapabilityControl {
        capability: CapabilityName::new("nodes")?,
        instance: "default".to_owned(),
        payload_b64: B64.encode(payload),
    };
    let payload_b64 = match send(bus, &paired.binding, frame).await? {
        Ok(RemoteAnswer {
            frame: CoreFrame::CapabilityControlReply { payload_b64 },
            ..
        }) => payload_b64,
        other => {
            health_unknown(host, &refusal(other));
            return Ok(());
        }
    };
    let answer = B64.decode(payload_b64).ok();
    let answer = answer.and_then(|answer| serde_json::from_slice(&answer).ok());
    let Some(NodeControlReply::Health { health, .. }) = answer else {
        health_unknown(host, "the answer cannot be read");
        return Ok(());
    };
    let node = Measurer {
        name: &paired.name,
        kind: paired.binding.node_kind,
        now: asker.now,
    };
    judge_node(host, node, *health);
    Ok(())
}

fn other_build(daemon: &str, revision: &str, update: &str) -> String {
    format!(
        "{daemon} is of build {revision} and this kleya of {LOCAL_REVISION}, so that commands \
         are refused. To give it this one, {update}"
    )
}

/// Ask each Space with a daemon on the Node, and each that this host could have given it. One of
/// the latter may have left a store without a daemon.
async fn ask_spaces(
    asker: &Asker,
    paired: &Paired,
    bus: &mut KleyadBus,
    capabilities: &[CapabilityDescriptor],
    host: &mut HostStatus,
    awaited: &mut Awaited,
) -> Result<()> {
    let spaces = capabilities
        .iter()
        .filter(|it| it.capability.as_str() == "spaces");
    let registered: BTreeMap<SpaceName, String> = spaces
        .filter_map(|it| {
            Some((
                SpaceName::new(it.instance.as_str()).ok()?,
                cut(&it.revision),
            ))
        })
        .collect();
    let running: BTreeSet<SpaceName> = registered.keys().cloned().collect();
    let mut names = running.clone();
    names.extend(asker.configured.iter().cloned());
    let (names, left_out) = limited(names, &running, STATUS_SPACES_MAX);
    if left_out > 0 {
        host.unknown(format!("{left_out} more Spaces, which were not asked"));
    }
    *awaited = Awaited::Spaces(names.into());
    while let Awaited::Spaces(names) = &mut *awaited {
        let Some(space) = names.front().cloned() else {
            break;
        };
        let answer = ask_space(bus, &paired.binding, &space).await?;
        names.pop_front();
        let revision = registered.get(&space).cloned();
        report_space(asker, paired, host, &space, revision, answer);
    }
    assert!(host.spaces.len() <= STATUS_SPACES_MAX);
    Ok(())
}

/// What the Node has said about one Space.
enum Answer {
    Space(Box<SpaceIpcResponse>),
    /// It has neither a daemon nor a store.
    NotThere,
    /// It has a store and no daemon, if the daemon is not on its list.
    Failed(String),
    /// It cannot be read, or `kleyad` could not ask.
    Unknown(String),
}

async fn ask_space(
    bus: &mut KleyadBus,
    binding: &HostBinding,
    space: &SpaceName,
) -> Result<Answer> {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let payload = serde_json::to_vec(&request).map_err(io::Error::other)?;
    let frame = CoreFrame::CapabilityControl {
        capability: CapabilityName::new("spaces")?,
        instance: space.to_string(),
        payload_b64: B64.encode(payload),
    };
    let answer = send(bus, binding, frame).await?;
    Ok(match answer {
        Ok(RemoteAnswer {
            frame: CoreFrame::CapabilityControlReply { payload_b64 },
            ..
        }) => match read_space_reply(&payload_b64) {
            Ok(answer) => Answer::Space(Box::new(answer)),
            Err(_) => Answer::Unknown("the answer cannot be read".to_owned()),
        },
        Ok(RemoteAnswer {
            frame:
                CoreFrame::Error {
                    code: CoreErrorCode::NotFound,
                    ..
                },
            ..
        }) => Answer::NotThere,
        Ok(RemoteAnswer {
            frame:
                CoreFrame::Error {
                    code: CoreErrorCode::Io,
                    reason,
                },
            ..
        }) => Answer::Failed(cut(&reason)),
        other => Answer::Unknown(refusal(other)),
    })
}

fn report_space(
    asker: &Asker,
    paired: &Paired,
    host: &mut HostStatus,
    space: &SpaceName,
    revision: Option<String>,
    answer: Answer,
) {
    let is_listed = revision.is_some();
    let read = match answer {
        Answer::NotThere if !is_listed => return,
        Answer::NotThere => Err("its daemon has just ended".to_owned()),
        Answer::Space(answer) => match *answer {
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::NotFound,
                ..
            } => {
                let mut report = SpaceReport::new(space.clone(), revision);
                report.running = Some(true);
                host.spaces.push(report);
                return;
            }
            SpaceIpcResponse::Error { reason, .. } => Err(cut(&reason)),
            answer => SpaceFacts::read(space, answer).map_err(str::to_owned),
        },
        // Only a store that was kept gives this answer for a Space that has no daemon.
        Answer::Failed(_) if !is_listed => Ok(SpaceFacts {
            is_retained: true,
            ..SpaceFacts::default()
        }),
        Answer::Failed(why) | Answer::Unknown(why) => Err(why),
    };
    let facts = match read {
        Ok(facts) => facts,
        Err(why) => {
            host.space_unknown(space, &why);
            host.spaces.push(SpaceReport::new(space.clone(), revision));
            return;
        }
    };
    let place = Place {
        node: Some(&paired.name),
        is_configured: asker.configured.contains(space),
        mountpoint: None,
        form: facts.form(),
        runs_ours: Program::of(&paired.name, paired.binding.node_kind).runs_ours,
    };
    Judge {
        host,
        space,
        place,
        now: asker.now,
    }
    .judge(revision, facts);
}

impl Asker {
    /// What to do if the Node is not there.
    fn about(&self, paired: &Paired) -> String {
        let provider = &paired.binding.provider;
        about_absent(&paired.name, provider, self.listing.contains(provider))
    }
}

/// Send one frame. The outer error means that the local `kleyad` could not be asked.
async fn send(
    bus: &mut KleyadBus,
    binding: &HostBinding,
    frame: CoreFrame,
) -> Result<std::result::Result<RemoteAnswer, BusFailure>> {
    let options = RemoteCoreOptions {
        // Its answer says which revision that is.
        allow_revision_mismatch: frame == CoreFrame::Park,
        ..RemoteCoreOptions::default()
    };
    bus.try_remote_core(binding.clone(), frame, options).await
}

/// Why there is no answer of the kind that was expected.
fn refusal(answer: std::result::Result<RemoteAnswer, BusFailure>) -> String {
    match answer {
        Err(failure) => cut(&failure.reason),
        Ok(RemoteAnswer {
            frame: CoreFrame::Error { reason, .. },
            ..
        }) => cut(&reason),
        Ok(_) => "the answer cannot be read".to_owned(),
    }
}
