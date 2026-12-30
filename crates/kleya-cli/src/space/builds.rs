//! A `kleya-spaced` of another build than this `kleya`.
//!
//! `kleya update` leaves the daemon of a mounted Space running. Most requests work all the same, so
//! nothing is compared before them. Only when the two have not understood each other, the build of
//! the daemon is looked up, and the error names both.

use super::{spaces_config_path, NodeAnswer};
use crate::{
    bus::{is_invalid_space_reply, name_of_node, resolve_runtime_paths, KleyadBus, LOCAL_REVISION},
    caller::Kleya,
};
use kleya_core::{util::shell_word, Error, Result};
use kleya_ipc::{CapabilityDescriptor, CoreFrame, HostBinding, NodeKind};
use space_core::{
    format::Outdated,
    model::{SpaceIpcErrorCode, SpaceIpcResponse, SpaceName},
};
use std::{
    fmt::{self, Display},
    time::Duration,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// Limit on asking `kleyad` for the build of a `kleya-spaced` after a failed request.
const REVISION_ASKED_SECONDS: u64 = 2;
const REVISION_ASKED: Duration = Duration::from_secs(REVISION_ASKED_SECONDS);

/// How a `kleya-spaced` of any build begins its answer to a request that it cannot decode.
const REFUSED_REQUEST: &str = "invalid SpaceIpcRequest JSON:";

/// What one of the two could not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unread {
    Request,
    /// The daemon may have done what was asked.
    Answer,
}

impl Unread {
    /// `None` if something else has failed.
    fn in_error(error: &Error) -> Option<Self> {
        match error {
            Error::ConfigInvalid { reason } if reason.starts_with(REFUSED_REQUEST) => {
                Some(Self::Request)
            }
            error => is_invalid_space_reply(error).then_some(Self::Answer),
        }
    }

    fn in_answer(answer: &SpaceIpcResponse) -> Option<Self> {
        let SpaceIpcResponse::Error { code, reason } = answer else {
            return None;
        };
        let is_refused = *code == SpaceIpcErrorCode::Invalid && reason.starts_with(REFUSED_REQUEST);
        is_refused.then_some(Self::Request)
    }
}

/// Where the daemon runs, and so who can give it another build.
#[derive(Debug, Clone, Copy)]
enum Place<'a> {
    /// This host, which can mount the Space itself.
    Here,
    /// This host, which got the Space from the machine of its owner.
    Attached,
    /// A Node that this host knows.
    Node(Program<'a>),
}

/// How the Node `node` gets a newer `kleya-spaced`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Program<'a> {
    pub(crate) node: &'a str,
    /// Whether it can run the programs of this machine, as far as this machine knows.
    pub(crate) runs_ours: bool,
}

impl<'a> Program<'a> {
    pub(crate) fn of(node: &'a str, kind: NodeKind) -> Self {
        let runs_ours = cfg!(target_os = "macos") == (kind == NodeKind::Macos);
        Self { node, runs_ours }
    }

    /// The command that brings it there.
    pub(crate) fn command(self) -> String {
        update_command(&Kleya, &shell_word(self.node), self.runs_ours)
    }
}

/// [`Program::command`] for `node`, a word of the shell. A Mac has no program that a Node with Linux
/// can run, so such a Node fetches the release of this `kleya` itself.
fn update_command(kleya: &dyn Display, node: &str, runs_ours: bool) -> String {
    if runs_ours {
        return format!("{kleya} cap update spaces --node {node}");
    }
    let version = env!("CARGO_PKG_VERSION");
    format!("{kleya} node exec {node} -- kleya update --yes --version {version}")
}

/// What the error says about two builds that do not understand each other.
struct Mismatch<'a> {
    space: &'a SpaceName,
    place: Place<'a>,
    /// Build of the daemon.
    revision: &'a str,
    unread: Unread,
}

impl Display for Mismatch<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (space, revision) = (self.space, self.revision);
        write!(f, "kleya-spaced of space '{space}'")?;
        if let Place::Node(program) = self.place {
            write!(f, " on node '{}'", program.node)?;
        }
        write!(
            f,
            " is of build {revision} and this kleya is {LOCAL_REVISION}, and they do not \
             understand each other in this. {} To give it the new one",
            match self.unread {
                // It may also be a local copy, or a daemon that has not got the Space yet.
                Unread::Request => "The Space stays as it is.",
                Unread::Answer =>
                    "Only the answer could not be read, so what was asked may have been done.",
            }
        )?;
        f.write_str(&self.place.commands(space))
    }
}

impl Place<'_> {
    /// This host.
    fn here(space: &SpaceName) -> Self {
        if is_configured_here(space) {
            Self::Here
        } else {
            Self::Attached
        }
    }

    /// The commands that give the daemon of `space` the build of the `kleya` that is there, after
    /// "To give it the new one".
    fn commands(self, space: &SpaceName) -> String {
        match self {
            Self::Here => format!(
                ": {Kleya} space unmount {space}, then {Kleya} space mount {space} with the \
                 options that it had"
            ),
            Self::Attached => format!(
                ", run on the machine of its owner: {}",
                renewal_by_owner(space, "")
            ),
            Self::Node(program) => format!(": {}", renewal(space, program, "")),
        }
    }
}

/// How the owner of a Space gives a daemon of it a newer build.
pub(super) struct Update<'a> {
    space: &'a SpaceName,
    /// Name and kind of the Node. `None` is this host.
    node: Option<(String, NodeKind)>,
}

impl<'a> Update<'a> {
    pub(super) fn of(space: &'a SpaceName, node: Option<&HostBinding>) -> Self {
        let node = node.map(|node| (name_of_node(&node.host_id), node.node_kind));
        Self { space, node }
    }

    /// Where the daemon runs, if not here, to follow the name of the Space.
    pub(super) fn place(&self) -> String {
        let on_node = |(node, _): &(String, _)| format!(" on node '{node}'");
        self.node.as_ref().map_or_else(String::new, on_node)
    }

    /// The daemon, as the subject of a sentence.
    pub(super) fn daemon(&self) -> String {
        format!("kleya-spaced of space '{}'{}", self.space, self.place())
    }

    /// [`Place::commands`].
    pub(super) fn commands(&self) -> String {
        let node = self.node.as_ref();
        let place = node.map(|(node, kind)| Place::Node(Program::of(node, *kind)));
        place.unwrap_or(Place::Here).commands(self.space)
    }
}

/// `text` of a daemon of `space`, with the commands for the host that it comes from. A daemon that
/// is outdated can only say what to run where it is, and does not know who can mount the Space.
pub(super) fn with_commands_of(
    space: &SpaceName,
    node: Option<&HostBinding>,
    text: String,
) -> String {
    let node = node.map(|node| (name_of_node(&node.host_id), node.node_kind));
    let place = match &node {
        Some((name, kind)) => Place::Node(Program::of(name, *kind)),
        None => Place::here(space),
    };
    with_commands_at(place, space, text)
}

fn with_commands_at(place: Place<'_>, space: &SpaceName, text: String) -> String {
    // The longer text first: the other one is no part of it, because the options differ.
    [true, false].into_iter().fold(text, |text, changes_wait| {
        let offline = if changes_wait { " --offline" } else { "" };
        let commands = match place {
            Place::Here => return text,
            Place::Attached => format!(
                "on the machine of its owner: {}",
                renewal_by_owner(space, offline)
            ),
            Place::Node(program) => renewal(space, program, offline),
        };
        let there = Outdated::advice(space, changes_wait);
        text.replace(&there, &format!("To update it, run {commands}"))
    })
}

/// [`with_commands_of`] for each text in `answer` that can say so.
pub(super) fn answer_of(
    space: &SpaceName,
    node: Option<&HostBinding>,
    mut answer: SpaceIpcResponse,
) -> SpaceIpcResponse {
    let text = match &mut answer {
        SpaceIpcResponse::Error { reason, .. } => Some(reason),
        SpaceIpcResponse::Status { durability, .. }
        | SpaceIpcResponse::Unmounted { durability, .. } => durability
            .as_mut()
            .and_then(|all| all.shared.last_error.as_mut()),
        _ => None,
    };
    if let Some(text) = text {
        *text = with_commands_of(space, node, std::mem::take(text));
    }
    answer
}

/// The commands after which the next attach of a Space to `node` runs the `kleya-spaced` of this
/// machine.
///
/// `kleya node update` leaves out this program, and a daemon that runs goes on with its own.
pub(super) fn replacement_on_node(space: &SpaceName, node: &HostBinding) -> String {
    let name = name_of_node(&node.host_id);
    let update = Program::of(&name, node.node_kind).command();
    replacement(&Kleya, space, (&shell_word(&name), &update), "")
}

/// `node` is a word of the shell, and `option` one of the unmount, with a space before it.
fn replacement(
    kleya: &dyn Display,
    space: &SpaceName,
    (node, update): (&str, &str),
    option: &str,
) -> String {
    format!("`{update}`, then `{kleya} node exec {node} -- kleya space unmount {space}{option}`")
}

/// [`replacement`], and the attach after it.
fn renewal(space: &SpaceName, program: Program<'_>, option: &str) -> String {
    let (node, update) = (shell_word(program.node), program.command());
    renewal_with(&Kleya, space, (&node, &update), option)
}

/// [`renewal`] for the owner of the Space, who reads it on another machine.
fn renewal_by_owner(space: &SpaceName, option: &str) -> String {
    let (kleya, node) = ("kleya", "<NODE>");
    let update = update_command(&kleya, node, true);
    renewal_with(&kleya, space, (node, &update), option)
}

fn renewal_with(
    kleya: &dyn Display,
    space: &SpaceName,
    (node, update): (&str, &str),
    option: &str,
) -> String {
    format!(
        "{}, then `{kleya} space attach {space} --node {node}` with each --ws, or the \
         --shared-write, that it had",
        replacement(kleya, space, (node, update), option)
    )
}

/// `error` of a command that has asked the daemon of `space` on this host, or
/// [`Error::RevisionMismatch`] in its place.
pub(super) async fn explained(
    space: &SpaceName,
    error: Error,
    cancel: &CancellationToken,
) -> Error {
    let Some(unread) = Unread::in_error(&error) else {
        return error;
    };
    let mismatch = mismatch(space, None, unread, cancel).await;
    mismatch.unwrap_or(error)
}

/// `answer` of the daemon of `space` on this host, or on the Node of `node`, unless another build
/// is the reason why it says nothing.
pub(super) async fn explained_answer(
    space: &SpaceName,
    node: Option<&HostBinding>,
    answer: Result<SpaceIpcResponse>,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let unread = match &answer {
        Ok(answer) => Unread::in_answer(answer),
        Err(error) => Unread::in_error(error),
    };
    let Some(unread) = unread else {
        return answer;
    };
    let mismatch = mismatch(space, node, unread, cancel).await;
    mismatch.map_or(answer, Err)
}

/// [`explained_answer`] for all that a Node can say.
pub(super) async fn explained_by_node(
    space: &SpaceName,
    node: &HostBinding,
    answer: NodeAnswer,
    cancel: &CancellationToken,
) -> Result<NodeAnswer> {
    let unread = match &answer {
        NodeAnswer::Space(answer) => Unread::in_answer(answer),
        NodeAnswer::Unreadable => Some(Unread::Answer),
        NodeAnswer::NotAttached | NodeAnswer::Failed { .. } => None,
    };
    let Some(unread) = unread else {
        return Ok(answer);
    };
    let mismatch = mismatch(space, Some(node), unread, cancel).await;
    mismatch.map_or(Ok(answer), Err)
}

/// The error that names both builds. `None` if they are the same, or that of the daemon cannot be
/// found out.
async fn mismatch(
    space: &SpaceName,
    node: Option<&HostBinding>,
    unread: Unread,
    cancel: &CancellationToken,
) -> Option<Error> {
    let asked = timeout(REVISION_ASKED, Box::pin(ask_revision(space, node)));
    let revision = tokio::select! {
        biased;
        () = cancel.cancelled() => return None,
        revision = asked => revision.ok()?.ok()??,
    };
    if revision == LOCAL_REVISION {
        return None;
    }
    let name = node.map(|node| name_of_node(&node.host_id));
    let place = match (&name, node) {
        (Some(name), Some(node)) => Place::Node(Program::of(name, node.node_kind)),
        _ => Place::here(space),
    };
    let mismatch = Mismatch {
        space,
        place,
        revision: &revision,
        unread,
    };
    let reason = mismatch.to_string();
    assert!(reason.contains(&revision) && reason.contains(LOCAL_REVISION));
    Some(Error::RevisionMismatch { reason })
}

/// Whether this host can mount the Space itself.
fn is_configured_here(space: &SpaceName) -> bool {
    let settings = spaces_config_path().map(|dir| dir.join(format!("{space}.json")));
    settings.is_ok_and(|path| path.exists())
}

/// The build with which the daemon of `space` has registered with its `kleyad`. The local `kleyad`
/// is not started for this, because the daemon would not be registered with a new one yet.
async fn ask_revision(space: &SpaceName, node: Option<&HostBinding>) -> Result<Option<String>> {
    let Some(mut bus) = KleyadBus::connect_existing(&resolve_runtime_paths()?).await? else {
        return Ok(None);
    };
    bus.announces_waits = false;
    let capabilities = match node {
        None => bus.list_capabilities().await?,
        Some(node) => {
            let frame = CoreFrame::ListCapabilities;
            match bus.remote_core(node.clone(), frame).await? {
                CoreFrame::Capabilities { capabilities } => capabilities,
                _ => return Ok(None),
            }
        }
    };
    let is_asked = |it: &CapabilityDescriptor| {
        it.capability.as_str() == "spaces" && it.instance == space.as_str()
    };
    let daemon = capabilities.into_iter().find(is_asked);
    Ok(daemon.map(|daemon| daemon.revision))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::bus::{invalid_reply, NODE_SPACED, SPACED, SPACE_REPLY};
    use std::io;

    const LIKE_US: Program<'static> = Program {
        node: "my box",
        runs_ours: true,
    };

    fn told(place: Place<'_>, unread: Unread) -> String {
        let space = SpaceName::new("work").unwrap();
        let mismatch = Mismatch {
            space: &space,
            place,
            revision: "33804d0e7f58",
            unread,
        };
        mismatch.to_string()
    }

    #[test]
    fn both_builds_and_the_commands_of_this_host_are_named() {
        let expected = format!(
            "kleya-spaced of space 'work' is of build 33804d0e7f58 and this kleya is \
             {LOCAL_REVISION}, and they do not understand each other in this. The Space stays \
             as it is. To give it the new one: kleya space unmount work, then kleya space mount \
             work with the options that it had"
        );
        assert_eq!(told(Place::Here, Unread::Request), expected);
        let answer = told(Place::Here, Unread::Answer);
        assert!(answer.contains("what was asked may have been done"));
        assert!(!answer.contains("stays as it is"), "{answer}");
    }

    #[test]
    fn a_node_gets_its_build_from_the_machine_of_the_owner() {
        let from_here = told(Place::Node(LIKE_US), Unread::Request);
        assert!(from_here.contains("of space 'work' on node 'my box' is of build"));
        let there = told(Place::Attached, Unread::Request);
        assert!(there.contains("run on the machine of its owner: "));
        for (text, node) in [(from_here, "'my box'"), (there, "<NODE>")] {
            let commands = format!(
                "`kleya cap update spaces --node {node}`, then `kleya node exec {node} -- kleya \
                 space unmount work`, then `kleya space attach work --node {node}` with each --ws"
            );
            assert!(text.contains(&commands), "{text}");
        }
    }

    /// `cap update` sends a program of this machine, which another system cannot run.
    #[test]
    fn a_node_of_another_system_fetches_the_release_itself() {
        let other = Program {
            runs_ours: false,
            ..LIKE_US
        };
        let text = told(Place::Node(other), Unread::Request);
        let commands = format!(
            "`kleya node exec 'my box' -- kleya update --yes --version {}`, then `kleya node exec \
             'my box' -- kleya space unmount work`, then `kleya space attach work --node 'my box'`",
            env!("CARGO_PKG_VERSION")
        );
        assert!(text.contains(&commands), "{text}");
        assert!(!text.contains("cap update"), "{text}");

        let is_mac = cfg!(target_os = "macos");
        for (kind, runs_ours) in [
            (NodeKind::Macos, is_mac),
            (NodeKind::AwsEc2, !is_mac),
            (NodeKind::BareMetal, !is_mac),
            (NodeKind::Container, !is_mac),
        ] {
            assert_eq!(Program::of("dev", kind).runs_ours, runs_ours, "{kind:?}");
        }
    }

    /// The daemon says the same everywhere. Who reads it on a Node cannot mount the Space there.
    #[test]
    fn an_outdated_daemon_names_the_commands_that_help_where_it_runs() {
        let space = SpaceName::new("work").unwrap();
        for (changes_wait, option) in [(false, ""), (true, " --offline")] {
            let outdated = Outdated {
                space: space.clone(),
                format: 3,
                known: 2,
                changes_wait,
            };
            let said = format!("before: {outdated}; after");
            let at = |place| with_commands_at(place, &space, said.clone());
            assert_eq!(at(Place::Here), said);
            let unmount = |node: &str| {
                format!("`kleya node exec {node} -- kleya space unmount work{option}`, then")
            };
            for (place, begins, node) in [
                (
                    Place::Node(LIKE_US),
                    "To update it, run `kleya cap",
                    "'my box'",
                ),
                (
                    Place::Attached,
                    "To update it, run on the machine of its owner: `kleya cap",
                    "<NODE>",
                ),
            ] {
                let text = at(place);
                assert!(text.contains(begins), "{text}");
                assert!(text.contains(&unmount(node)), "{text}");
                assert!(!text.contains("Update Kleya here"), "{text}");
                assert!(text.starts_with("before: ") && text.ends_with("; after"));
                // What reads the state goes by this.
                assert_eq!(Outdated::says_that_changes_wait(&text), changes_wait);
            }
        }
    }

    #[test]
    fn only_what_was_not_decoded_can_come_from_the_build() {
        let invalid = |reason: &str| Error::ConfigInvalid {
            reason: reason.into(),
        };
        let unknown = "invalid SpaceIpcRequest JSON: unknown variant `x`";
        for (error, expected) in [
            (invalid(unknown), Some(Unread::Request)),
            (invalid("workspace is not attached"), None),
            (invalid(&format!("it said: {unknown}")), None),
            (invalid_reply(SPACED, SPACE_REPLY), Some(Unread::Answer)),
            (
                invalid_reply(NODE_SPACED, SPACE_REPLY),
                Some(Unread::Answer),
            ),
            // Neither comes from the daemon of the Space.
            (invalid_reply("the local kleyad", "BusResponse"), None),
            (invalid_reply("kleya-spaced worker", "WorkerResponse"), None),
            (Error::Io(io::Error::other(unknown)), None),
        ] {
            assert_eq!(Unread::in_error(&error), expected, "{error}");
        }
        for (code, reason, is_unread) in [
            (SpaceIpcErrorCode::Invalid, unknown, true),
            (SpaceIpcErrorCode::Invalid, "another reason", false),
            (SpaceIpcErrorCode::Io, unknown, false),
        ] {
            let reason = reason.to_owned();
            let answer = SpaceIpcResponse::Error { code, reason };
            assert_eq!(Unread::in_answer(&answer).is_some(), is_unread);
        }
        assert_eq!(Unread::in_answer(&SpaceIpcResponse::Ok), None);
    }
}
