//! The host that runs `kleya status`: its `kleyad`, its Spaces and its volumes.

use super::{
    advice::Place,
    health, limited,
    report::{HostStatus, ProblemKind, SpaceReport},
    spaces::{CopyFacts, Judge, SpaceFacts},
    ASKED,
};
use crate::{
    bus::{ask_space, is_invalid_reply, KleyadBus, RuntimePaths, LOCAL_REVISION},
    caller::Kleya,
    space::{left_copy, retained_store, usual_mountpoint},
};
use kleya_core::{
    limits::{NODES_ASKED_SECONDS, STATUS_SPACES_MAX},
    CapabilityName, Error, ParsedConfig, Result,
};
use kleya_ipc::{
    capability_socket_path, has_local_store, is_system_runtime_dir, spaces_state_dir_beside,
    spaces_with_state, CapabilityDescriptor,
};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};
use tokio::{task::JoinSet, time::timeout};

/// Where the `kleyad` of a launched Node listens.
const NODE_SOCKET: &str = "/run/kleya/kleyad.sock";

/// What the `kleyad` of this host says.
#[derive(Debug)]
pub(super) enum Kleyad {
    /// It does not run, and nothing needs it.
    Absent,
    /// It cannot be asked, for the reason given.
    Silent(String),
    Running {
        revision: String,
        capabilities: Vec<CapabilityDescriptor>,
    },
}

impl Kleyad {
    /// Why no Node can be asked, if that is so.
    pub(super) fn refusal(&self) -> Option<String> {
        match self {
            Self::Silent(why) => Some(why.clone()),
            Self::Running { revision, .. } if revision != LOCAL_REVISION => Some(format!(
                "the kleyad of this host is of another build than this kleya. Run {Kleya} daemon \
                 stop, and the next command starts the right one"
            )),
            Self::Absent | Self::Running { .. } => None,
        }
    }
}

/// Ask the `kleyad` of this host, and start it only if a Node `needs_it`.
pub(super) async fn look_at_kleyad(
    cfg: &ParsedConfig,
    paths: &RuntimePaths,
    needs_it: bool,
) -> Kleyad {
    let asked = async {
        let bus = if needs_it {
            Some(KleyadBus::connect_or_start(cfg, paths).await?)
        } else {
            KleyadBus::connect_existing(paths).await?
        };
        let Some(mut bus) = bus else {
            return Ok(Kleyad::Absent);
        };
        let revision = bus.host_info().await?.revision;
        let capabilities = bus.list_capabilities().await?;
        Ok::<_, Error>(Kleyad::Running {
            revision,
            capabilities,
        })
    };
    let help = if is_system_runtime_dir(&paths.runtime_dir) {
        "'systemctl status kleyad' shows why".to_owned()
    } else {
        format!("'{Kleya} daemon stop' ends it, and the next command that needs it starts it again")
    };
    match timeout(ASKED, asked).await {
        Ok(Ok(kleyad)) => kleyad,
        Ok(Err(error)) => Kleyad::Silent(format!("the kleyad of this host has failed: {error}")),
        Err(_) => Kleyad::Silent(format!(
            "the kleyad of this host did not answer within {NODES_ASKED_SECONDS} s. {help}"
        )),
    }
}

/// Look at this host. `configured` are the Spaces to which it can give access.
pub(super) async fn look(
    paths: &RuntimePaths,
    kleyad: &Kleyad,
    configured: &[SpaceName],
    now: u64,
) -> HostStatus {
    let mut host = HostStatus::of_this_host();
    let is_node = is_system_runtime_dir(&paths.runtime_dir);
    judge_kleyad(&mut host, kleyad, is_node);
    let is_overridden = std::env::var_os("KLEYA_RUNTIME_DIR").is_some_and(|dir| !dir.is_empty());
    let may_miss = matches!(kleyad, Kleyad::Absent) && !is_node && !is_overridden;
    if may_miss && Path::new(NODE_SOCKET).exists() {
        host.unknown(format!(
            "this is a Node, and its daemons were not asked. Run KLEYA_RUNTIME_DIR=/run/kleya \
             {Kleya} status"
        ));
    }
    let (spaces, measured) = tokio::join!(ask_spaces(paths, kleyad), health::measure());
    match spaces {
        Err(error) => host.unknown(format!("which Spaces it has: {error}")),
        Ok((spaces, left_out)) => {
            if left_out > 0 {
                host.unknown(format!("{left_out} more Spaces, which were not asked"));
            }
            for local in spaces {
                judge_space(&mut host, local, configured, now);
            }
        }
    }
    health::judge(&mut host, measured, cfg!(target_os = "linux"));
    host
}

fn judge_kleyad(host: &mut HostStatus, kleyad: &Kleyad, is_node: bool) {
    let (revision, capabilities) = match kleyad {
        Kleyad::Absent if is_node => {
            let text = "its kleyad does not run. 'systemctl status kleyad' shows why";
            return host.unknown(text.to_owned());
        }
        Kleyad::Absent => return,
        Kleyad::Silent(why) => return host.unknown(why.clone()),
        Kleyad::Running {
            revision,
            capabilities,
        } => (revision, capabilities),
    };
    host.kleyad_revision = Some(revision.clone());
    let mut nodes = capabilities
        .iter()
        .filter(|it| it.capability.as_str() == "nodes");
    host.noded_revision = nodes.next().map(|noded| noded.revision.clone());
    if is_node {
        // The programs of a Node need no `kleyad` of their own build.
        if host.noded_revision.is_none() {
            let text = "kleya-noded does not run, so that no program can be started here. \
                        'systemctl status kleya-noded' shows why";
            host.problem(ProblemKind::NodesStopped, text.to_owned());
        }
    } else if revision != LOCAL_REVISION {
        let text = format!(
            "kleyad is of build {revision} and this kleya of {LOCAL_REVISION}, so that commands \
             are refused. Run {Kleya} daemon stop, and the next command starts the right one"
        );
        host.problem(ProblemKind::Revision, text);
    }
}

/// What a Space on this host has said.
#[derive(Debug)]
struct Local {
    space: SpaceName,
    revision: Option<String>,
    answer: Answer,
}

#[derive(Debug)]
enum Answer {
    Facts(Box<SpaceFacts>),
    /// The daemon runs and has no Space.
    Idle,
    /// There is neither a daemon nor a store.
    Nothing,
    Unknown(String),
}

/// Ask the daemon of every Space that has one here, or that has left a store. Also the number of
/// Spaces that were not asked.
async fn ask_spaces(paths: &RuntimePaths, kleyad: &Kleyad) -> Result<(Vec<Local>, usize)> {
    let mut registered = BTreeMap::new();
    if let Kleyad::Running { capabilities, .. } = kleyad {
        let spaces = capabilities
            .iter()
            .filter(|it| it.capability.as_str() == "spaces");
        registered.extend(spaces.filter_map(|it| {
            let space = SpaceName::new(it.instance.as_str()).ok()?;
            Some((space, it.revision.clone()))
        }));
    }
    // A daemon goes on without a `kleyad`, and its Space is mounted all the same.
    let mut running: BTreeSet<SpaceName> = registered.keys().cloned().collect();
    running.extend(spaces_with_socket(&paths.runtime_dir)?);
    let mut names = running.clone();
    names.extend(spaces_with_only_a_store(&paths.runtime_dir, &running).await?);
    let (names, left_out) = limited(names, &running, STATUS_SPACES_MAX);

    let mut asked = JoinSet::new();
    for space in names {
        let revision = registered.get(&space).cloned();
        let runtime_dir = paths.runtime_dir.clone();
        asked.spawn(async move {
            let answer = ask_one(&runtime_dir, &space, revision.is_some()).await;
            Local {
                space,
                revision,
                answer,
            }
        });
    }
    let mut spaces = asked.join_all().await;
    spaces.sort_by(|a, b| a.space.cmp(&b.space));
    assert!(spaces.len() <= STATUS_SPACES_MAX);
    Ok((spaces, left_out))
}

/// Spaces that are not `running` and have a local store here, or may have one. The disk of a store
/// can be another one, and one that does not answer holds up only its own Space.
async fn spaces_with_only_a_store(
    runtime_dir: &Path,
    running: &BTreeSet<SpaceName>,
) -> Result<Vec<SpaceName>> {
    let state_dir = spaces_state_dir_beside(runtime_dir)?;
    let known = spaces_with_state(&state_dir)?.into_iter();
    let mut looks = JoinSet::new();
    for space in known.filter_map(|name| SpaceName::new(name).ok()) {
        if running.contains(&space) {
            continue;
        }
        let state_dir = state_dir.clone();
        looks.spawn_blocking(move || {
            let has_store = has_local_store(&state_dir, space.as_str());
            has_store.then_some(space)
        });
    }
    Ok(looks.join_all().await.into_iter().flatten().collect())
}

/// Spaces with a control socket in `runtime_dir`. A daemon that was killed leaves its own.
fn spaces_with_socket(runtime_dir: &Path) -> Result<Vec<SpaceName>> {
    let entries = match fs::read_dir(runtime_dir.join("caps/spaces")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut spaces = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let space = name.to_str().and_then(|name| name.strip_suffix(".sock"));
        spaces.extend(space.and_then(|space| SpaceName::new(space).ok()));
    }
    Ok(spaces)
}

async fn ask_one(runtime_dir: &Path, space: &SpaceName, is_registered: bool) -> Answer {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let asked = async {
        let spaces = CapabilityName::new("spaces")?;
        let socket = capability_socket_path(runtime_dir, &spaces, space.as_str())?;
        ask_space(&socket, &request).await
    };
    let error = match timeout(ASKED, asked).await {
        Err(_) => {
            let text = format!("its daemon did not answer within {NODES_ASKED_SECONDS} s");
            return Answer::Unknown(text);
        }
        Ok(Ok(SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::NotFound,
            ..
        })) => {
            return Answer::Idle;
        }
        Ok(Ok(SpaceIpcResponse::Error { reason, .. })) => return Answer::Unknown(reason),
        Ok(Ok(answer)) => return read_answer(space, answer).await,
        Ok(Err(error)) => error,
    };
    let has_no_daemon = matches!(&error, Error::Io(e)
        if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused));
    if is_invalid_reply(&error) || !has_no_daemon {
        return Answer::Unknown(format!("its daemon cannot be asked: {error}"));
    }
    match is_flushed(space).await {
        Ok(Some(is_flushed)) => Answer::Facts(Box::new(SpaceFacts {
            is_retained: true,
            is_flushed: Some(is_flushed),
            copy: has_left_copy(space).await.then_some(CopyFacts::LEFT),
            ..SpaceFacts::default()
        })),
        Ok(None) if is_registered => Answer::Unknown("its daemon does not answer".to_owned()),
        Ok(None) => Answer::Nothing,
        // The reason says what to do, for example if the disk of the store is not connected.
        Err(Error::ConfigInvalid { reason: why }) => cannot_read(&why),
        Err(error) => cannot_read(&error.to_string()),
    }
}

fn cannot_read(why: &str) -> Answer {
    Answer::Unknown(format!("its local store cannot be read: {why}"))
}

async fn read_answer(space: &SpaceName, answer: SpaceIpcResponse) -> Answer {
    let mut facts = match SpaceFacts::read(space, answer) {
        Ok(facts) => facts,
        Err(why) => return Answer::Unknown(why.to_owned()),
    };
    if facts.is_retained && facts.durability.is_none() {
        // Without a key, the daemon knows no more than this file does.
        facts.is_flushed = is_flushed(space).await.ok().flatten();
    }
    Answer::Facts(Box::new(facts))
}

/// Whether everything in the local store of `space` is in the bucket too. `None` if there is no
/// store. Its disk may not answer for a while, so another thread looks.
async fn is_flushed(space: &SpaceName) -> Result<Option<bool>> {
    let space = space.clone();
    let looked = tokio::task::spawn_blocking(move || retained_store(&space));
    let record = looked.await.map_err(|e| Error::Io(io::Error::other(e)))??;
    Ok(record.map(|record| record.flushed))
}

/// Whether files of a local copy are here that no daemon has ended. A record that cannot be read
/// is one of them.
async fn has_left_copy(space: &SpaceName) -> bool {
    let space = space.clone();
    let looked = tokio::task::spawn_blocking(move || !matches!(left_copy(&space), Ok(None)));
    looked.await.unwrap_or(true)
}

fn judge_space(host: &mut HostStatus, local: Local, configured: &[SpaceName], now: u64) {
    let Local {
        space,
        revision,
        answer,
    } = local;
    let facts = match answer {
        Answer::Nothing => return,
        Answer::Idle => {
            let mut report = SpaceReport::new(space, revision);
            report.running = Some(true);
            host.spaces.push(report);
            return;
        }
        Answer::Unknown(why) => {
            host.space_unknown(&space, &why);
            host.spaces.push(SpaceReport::new(space, revision));
            return;
        }
        Answer::Facts(facts) => *facts,
    };
    let usual = usual_mountpoint(&space);
    let mountpoint = facts.mountpoint.clone();
    let elsewhere = mountpoint.filter(|path| Some(Path::new(path)) != usual.as_deref());
    let place = Place {
        node: None,
        is_configured: configured.contains(&space),
        mountpoint: elsewhere.as_deref(),
        form: facts.form(),
        runs_ours: true,
    };
    Judge {
        host,
        space: &space,
        place,
        now,
    }
    .judge(revision, facts);
}
