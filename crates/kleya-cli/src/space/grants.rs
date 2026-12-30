//! What a grant for a Node allows, and what a new one takes away from the Node.
//!
//! A grant for a Node is limited to workspaces that the operator has named, unless the operator
//! asks for `--shared-write`. The Node says what it has now. Nothing that it says is put into a
//! grant, because it could name more than it was given.

use super::{
    access::INTERRUPTED,
    ask_space_on_node, attach_space, builds, check_can_run_on_node,
    checkout::{self, Checkouts},
    expect_space_ok,
    local_copy::{Asked, Followed},
    now_unix, parse_space_name, parse_ws_name,
    quarantine::Unrestored,
    send_remote_space_ipc, utc, AttachHost, AttachOptions, NodeAnswer, Owner, GRANT_TTL_HOURS,
    UNREADABLE,
};
use crate::{
    bindings::BindingStore,
    caller::{option, Kleya},
    node_session, output,
};
use kleya_core::{util::shell_word, Error, ParsedConfig, Result};
use kleya_ipc::HostBinding;
use space_core::{
    access::Revocations,
    crypto::verify_space_grant,
    limits::{GRANT_WORKSPACES_MAX, IPC_VERSION_V1},
    model::{
        GrantRole, LeaseMode, SiteLabel, SpaceGrant, SpaceIpcErrorCode, SpaceIpcRequest,
        SpaceIpcResponse, SpaceName, WorkspaceDurability, WorkspaceFlushState, WorkspaceName,
    },
};
use tokio_util::sync::CancellationToken;

/// Workspace of a command that enters a Space on a Node without `--ws`.
pub(crate) const DEFAULT_WORKSPACE: &str = "main";
/// Workspaces that one message lists. A Node could name any number of them.
const NAMED_WORKSPACES_MAX: usize = 16;
/// Why a Node that has never had the Space does not say what it has of it.
const NOT_ATTACHED: &str = "the Space is not attached there";

/// What a grant allows, and the workspace that is attached with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scope {
    /// The first one is attached. It is empty only with `shared_write`.
    workspaces: Vec<WorkspaceName>,
    /// Whether the grant is not limited to workspaces.
    shared_write: bool,
}

impl Scope {
    /// The scope that `--ws` and `--shared-write` ask for. `None` if neither was given.
    pub(crate) fn from_flags(ws: &[String], shared_write: bool) -> Result<Option<Self>> {
        let refused = |reason: String| Err(Error::ConfigInvalid { reason });
        let mut workspaces: Vec<WorkspaceName> = Vec::with_capacity(ws.len());
        for name in ws {
            let name = parse_ws_name(name)?;
            if !workspaces.contains(&name) {
                workspaces.push(name);
            }
        }
        if shared_write && workspaces.len() > 1 {
            return refused(
                "with --shared-write the grant covers every workspace, and --ws names the one to \
                 attach; give it once"
                    .into(),
            );
        }
        if workspaces.len() > GRANT_WORKSPACES_MAX {
            return refused(format!(
                "a grant can name at most {GRANT_WORKSPACES_MAX} workspaces; --shared-write \
                 covers all of them"
            ));
        }
        Ok((shared_write || !workspaces.is_empty()).then_some(Self {
            workspaces,
            shared_write,
        }))
    }

    /// The scope for a command that enters a Space on a Node: `main` unless `--ws` was given.
    pub(crate) fn to_enter(ws: Option<&str>, shared_write: bool) -> Result<Self> {
        let workspace = parse_ws_name(ws.unwrap_or(DEFAULT_WORKSPACE))?;
        Ok(Self {
            workspaces: vec![workspace],
            shared_write,
        })
    }

    /// The scope of the owner's own mount. This machine can sign any grant, so a limit would
    /// protect nothing.
    pub(super) fn of_owner(workspace: Option<WorkspaceName>) -> Self {
        Self {
            workspaces: workspace.into_iter().collect(),
            shared_write: true,
        }
    }

    /// The scope of a local copy. With another one, a mistake about a file that is missing on the
    /// disk would delete it for every host.
    pub(super) fn of_copy(workspace: WorkspaceName) -> Self {
        Self {
            workspaces: vec![workspace],
            shared_write: false,
        }
    }

    /// The workspace to attach.
    pub(super) fn attached(&self) -> Option<&WorkspaceName> {
        self.workspaces.first()
    }

    /// The list that is signed. An empty one permits everything.
    pub(super) fn signed(&self) -> Vec<WorkspaceName> {
        assert!(self.shared_write || !self.workspaces.is_empty());
        assert!(self.workspaces.len() <= GRANT_WORKSPACES_MAX);
        if self.shared_write {
            Vec::new()
        } else {
            self.workspaces.clone()
        }
    }

    /// Whether `grant` allows all that a new one would, which would have the label `site`.
    fn is_covered_by(&self, grant: &SpaceGrant, site: Option<&SiteLabel>) -> bool {
        let permits = |workspace| grant.allows_workspace_write(workspace);
        self.workspaces.iter().all(permits)
            && (!self.shared_write || grant.allows_shared_write())
            && (site.is_none() || site == grant.site.as_ref())
    }
}

/// A grant's workspaces as an attribute.
pub(super) fn describe_access(workspaces: &[WorkspaceName], role: GrantRole) -> String {
    if !workspaces.is_empty() {
        return joined(workspaces, "", ",");
    }
    let access = match role {
        GrantRole::Writer => "shared-write",
        GrantRole::Reader => "all",
    };
    access.to_owned()
}

fn joined(workspaces: &[WorkspaceName], quote: &str, separator: &str) -> String {
    let names = workspaces
        .iter()
        .map(|name| format!("{quote}{name}{quote}"));
    names.collect::<Vec<_>>().join(separator)
}

/// The first of `workspaces`, and how many more there are.
fn listed(workspaces: &[WorkspaceName]) -> String {
    let (named, rest) = workspaces.split_at(workspaces.len().min(NAMED_WORKSPACES_MAX));
    let named = joined(named, "'", ", ");
    if rest.is_empty() {
        named
    } else {
        format!("{named} and {} more", rest.len())
    }
}

/// What a Node says that it has of a Space.
struct Found {
    is_mounted: bool,
    /// Whether it has edits for which it needs a new grant. It may not know of which workspaces.
    is_suspended: bool,
    held: Vec<WorkspaceName>,
    grant: Option<SpaceGrant>,
    workspaces: Vec<WorkspaceDurability>,
    /// Whether some branches, commits or artifacts are on that Node only, if it says so.
    has_unstored_commits: bool,
    unrestored: Option<Unrestored>,
}

impl Found {
    /// Whether programs can edit `workspace` there now. If it was paused or lost, an attach finds
    /// out whether that is still so, and why.
    fn can_edit(&self, workspace: &WorkspaceName) -> bool {
        let is_stopped = |status: &WorkspaceDurability| {
            use WorkspaceFlushState::{Fenced, Paused};
            status.workspace == *workspace && matches!(status.state, Fenced | Paused)
        };
        self.held.contains(workspace) && !self.workspaces.iter().any(is_stopped)
    }
}

/// Commands for one Space on one Node.
struct Attaching<'a> {
    cfg: &'a ParsedConfig,
    space: SpaceName,
    /// Name by which the operator calls the Node.
    node: &'a str,
    binding: &'a HostBinding,
    cancel: &'a CancellationToken,
}

/// `kleya space attach <space> --node <node>`. `scope` is what its options ask for.
pub(super) async fn run_attach(
    cfg: &ParsedConfig,
    space: &str,
    node: &str,
    (ws, shared_write): (&[String], bool),
    options: impl FnOnce(Scope) -> AttachOptions,
    cancel: &CancellationToken,
) -> Result<i32> {
    let scope = Scope::from_flags(ws, shared_write)?;
    let binding = BindingStore::open_default()?.resolve_trusted(node)?;
    let Some(scope) = scope else {
        let attaching = Attaching::new(cfg, space, node, &binding, cancel)?;
        return Err(attaching.refuse_without_scope().await);
    };
    check_can_run_on_node(space)?;
    // A new Node may never have been reached. Its endpoint has to be known before a grant is signed.
    let binding = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        binding = Box::pin(node_session::paired(cfg, binding)) => binding?,
    };
    let attaching = Attaching::new(cfg, space, node, &binding, cancel)?;
    let found = attaching.known().await?;
    let mut owner = Owner::open(cfg, space, cancel).await?;
    let options = options(scope);
    attaching.replace_grant(&mut owner, &options, found).await?;
    if let Some(workspace) = options.scope.attached().filter(|_| options.copy) {
        if attaching.asked().follow(workspace).await? == Followed::Interrupted {
            return Ok(INTERRUPTED);
        }
    }
    attaching.hint_begin(&options).await;
    output::line(format_args!("attached space '{space}' to node '{node}'"))?;
    Ok(0)
}

/// Attach a Space on a Node that was just launched.
pub(crate) async fn attach_new_node(
    cfg: &ParsedConfig,
    space: &str,
    (node, binding): (&str, &HostBinding),
    options: &AttachOptions,
    cancel: &CancellationToken,
) -> Result<()> {
    let attaching = Attaching::new(cfg, space, node, binding, cancel)?;
    let mut owner = Owner::open(cfg, space, cancel).await?;
    let host = AttachHost::Node(binding);
    attach_space(cfg, &mut owner, host, options, cancel).await?;
    attaching.hint_begin(options).await;
    Ok(())
}

/// Have a workspace attached on a Node before a harness starts there.
///
/// A live grant that covers `options` is kept: it may allow more, and last longer, than the one
/// that this command would sign.
pub(crate) async fn enter_on_node(
    cfg: &ParsedConfig,
    space: &str,
    (node, binding): (&str, &HostBinding),
    options: &AttachOptions,
    cancel: &CancellationToken,
) -> Result<()> {
    let attaching = Attaching::new(cfg, space, node, binding, cancel)?;
    let found = attaching.known().await?;
    let mut owner = Owner::open(cfg, space, cancel).await?;
    if let Some(found) = &found {
        if attaching.keep_grant(&mut owner, options, found).await? {
            attaching.hint_begin(options).await;
            return Ok(());
        }
    }
    attaching.replace_grant(&mut owner, options, found).await?;
    attaching.hint_begin(options).await;
    Ok(())
}

impl<'a> Attaching<'a> {
    fn new(
        cfg: &'a ParsedConfig,
        space: &str,
        node: &'a str,
        binding: &'a HostBinding,
        cancel: &'a CancellationToken,
    ) -> Result<Self> {
        check_can_run_on_node(space)?;
        Ok(Self {
            cfg,
            space: parse_space_name(space)?,
            node,
            binding,
            cancel,
        })
    }

    const fn asked(&self) -> Asked<'_> {
        Asked {
            cfg: self.cfg,
            host: AttachHost::Node(self.binding),
            space: &self.space,
            cancel: self.cancel,
        }
    }

    /// What the Node has of the Space. If it does not tell, a grant that it has cannot be kept, and
    /// nobody can say what the new one takes away. So the user hears why.
    async fn known(&self) -> Result<Option<Found>> {
        let answer = self.ask_status().await?;
        if let Err(reason) = answer.as_ref().map(drop) {
            if reason != NOT_ATTACHED {
                output::hint(format_args!(
                    "node '{}' does not say what it has of space '{}', so it gets a new grant: \
                     {reason}",
                    self.node, self.space
                ));
            }
        }
        Ok(answer.ok())
    }

    /// Ask the Node what it has of the Space. The inner error says why it does not tell.
    async fn ask_status(&self) -> Result<std::result::Result<Found, String>> {
        let request = SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        };
        let answer = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(Error::UserAborted),
            answer = ask_space_on_node(self.cfg, self.binding, &self.space, &request) => answer?,
        };
        let (space, node) = (&self.space, self.binding);
        let answer = builds::explained_by_node(space, node, answer, self.cancel).await;
        let answer = match answer {
            Err(Error::RevisionMismatch { reason }) => return Ok(Err(reason)),
            answer => answer?,
        };
        let answer = match answer {
            NodeAnswer::Space(answer) => *answer,
            NodeAnswer::Failed { reason, .. } => return Ok(Err(reason)),
            NodeAnswer::Unreadable => return Ok(Err(UNREADABLE.to_owned())),
            NodeAnswer::NotAttached => {
                return Ok(Err(NOT_ATTACHED.to_owned()));
            }
        };
        let unrestored = Unrestored::of(&answer);
        Ok(match answer {
            SpaceIpcResponse::Status {
                mounted,
                mountpoint,
                leased_workspaces,
                store_retained,
                durability,
                grant,
                copy,
                ..
            } => Ok(Found {
                // One without a mount says that it is as it was asked to be.
                is_mounted: mounted && mountpoint.is_some()
                    || copy.is_some_and(|copy| copy.state.is_in_use()),
                is_suspended: store_retained,
                held: leased_workspaces,
                grant: grant.map(|grant| *grant),
                has_unstored_commits: durability
                    .as_ref()
                    .is_some_and(|all| all.shared.is_pending()),
                workspaces: durability.map_or_else(Vec::new, |all| all.workspaces),
                unrestored,
            }),
            // Its daemon can run without the Space, for example after an attach that failed.
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::NotFound,
                ..
            } => Err(NOT_ATTACHED.to_owned()),
            SpaceIpcResponse::Error { reason, .. } => Err(reason),
            _ => Err(UNREADABLE.to_owned()),
        })
    }

    /// Say how to begin in the workspace that `options` attach, if it is empty. The attach is done,
    /// so nothing here makes the command fail.
    async fn hint_begin(&self, options: &AttachOptions) {
        let Some(workspace) = options.scope.attached().filter(|_| !options.copy) else {
            return;
        };
        let answer = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return,
            answer = ask_space_on_node(self.cfg, self.binding, &self.space, &checkout::REQUEST) => {
                answer
            }
        };
        if let Ok(NodeAnswer::Space(answer)) = answer {
            if let Some(found) = Checkouts::read(*answer) {
                found.hint_begin(checkout::Host::Node(self.node), &self.space, workspace);
            }
        }
    }

    /// Why nothing is signed without `--ws` and `--shared-write`.
    async fn refuse_without_scope(&self) -> Error {
        let node = self.node;
        let found = match self.ask_status().await {
            Err(Error::UserAborted) => return Error::UserAborted,
            // The command is refused, whatever keeps this machine from asking.
            Err(err) => Err(err.to_string()),
            Ok(found) => found,
        };
        let holds = match found {
            Ok(found) if found.held.is_empty() && found.is_suspended => format!(
                "node '{node}' may have edits, and cannot say of which workspaces without a grant"
            ),
            Ok(found) if found.held.is_empty() => format!("node '{node}' holds no workspace"),
            Ok(found) => {
                format!("node '{node}' says that it holds {}", listed(&found.held))
            }
            Err(reason) => format!("node '{node}' does not say what it holds: {reason}"),
        };
        Error::ConfigInvalid {
            reason: format!(
                "name each workspace that the node may change with --ws, or let it change \
                 everything in the Space with --shared-write; {holds}"
            ),
        }
    }

    /// The grant in `found` if the Node can use it now.
    fn live_grant<'f>(
        &self,
        owner: &Owner,
        revocations: &Revocations,
        found: &'f Found,
        now: u64,
    ) -> Option<&'f SpaceGrant> {
        let grant = found.grant.as_ref()?;
        let (id, root) = (&owner.config.space_id, owner.root.signer.public_key());
        let member = self.binding.node_endpoint.as_ref()?;
        let is_its_own = member.as_str() == grant.member.to_hex();
        let verified = verify_space_grant(grant, id, root, revocations, now);
        (is_its_own && verified.is_ok()).then_some(grant)
    }

    /// Go on with the live grant of the Node if it covers `options`. Returns whether it does.
    async fn keep_grant(
        &self,
        owner: &mut Owner,
        options: &AttachOptions,
        found: &Found,
    ) -> Result<bool> {
        let covers = |grant: &SpaceGrant| {
            let site = options.site.as_ref();
            found.is_mounted && options.scope.is_covered_by(grant, site)
        };
        if !found.grant.as_ref().is_some_and(covers) {
            return Ok(false);
        }
        // The access record may end the grant.
        let current = owner.current(self.cancel).await?;
        let revocations = current.state.revocations();
        let Some(grant) = self.live_grant(owner, revocations, found, now_unix()?) else {
            return Ok(false);
        };
        if let Some(workspace) = options.scope.attached().filter(|it| !found.can_edit(it)) {
            self.attach_workspace(workspace, options.lease_mode).await?;
        }
        output::hint(format_args!(
            "node '{}' keeps its grant for space '{}', which allows {} and ends at {}",
            self.node,
            self.space,
            allowed(grant),
            utc(grant.expires_at)
        ));
        self.report_quarantines(Some(found));
        Ok(true)
    }

    async fn attach_workspace(
        &self,
        workspace: &WorkspaceName,
        mode: Option<LeaseMode>,
    ) -> Result<()> {
        let request = SpaceIpcRequest::WsAttach {
            ipc_version: IPC_VERSION_V1,
            workspace: workspace.clone(),
            mode,
            takeover: false,
        };
        let (cfg, space) = (self.cfg, self.space.as_str());
        let answer = send_remote_space_ipc(cfg, self.binding, space, &request, self.cancel);
        expect_space_ok(space, Some(workspace.as_str()), answer.await?)
    }

    /// Sign a new grant, attach with it, and say what the Node can no longer do.
    async fn replace_grant(
        &self,
        owner: &mut Owner,
        options: &AttachOptions,
        found: Option<Found>,
    ) -> Result<()> {
        let host = AttachHost::Node(self.binding);
        let (new, access) = attach_space(self.cfg, owner, host, options, self.cancel).await?;
        let mut again = None;
        if let Some(found) = &found {
            let before = self.live_grant(owner, access.revocations(), found, new.issued_at);
            self.report_lost(before, &new);
            again = before.and_then(|before| Again::of(options, before));
        }
        // With a grant, the Node knows what it holds and what became of the edits.
        let now = match self.ask_status().await {
            Err(Error::UserAborted) => return Err(Error::UserAborted),
            answer => answer.ok().and_then(std::result::Result::ok),
        };
        self.report_quarantines(now.as_ref());
        if !new.allows_shared_write() {
            self.report_left_out(&new, (found, now), again.as_ref());
        }
        Ok(())
    }

    fn report_quarantines(&self, found: Option<&Found>) {
        if let Some(unrestored) = found.and_then(|found| found.unrestored.as_ref()) {
            unrestored.hint(&self.space, Some(self.node));
        }
    }

    fn report_lost(&self, before: Option<&SpaceGrant>, new: &SpaceGrant) {
        let lost = before.map_or_else(Vec::new, |before| lost_access(before, new));
        if lost.is_empty() {
            return;
        }
        output::hint(format_args!(
            "the new grant of node '{}' for space '{}' takes away what the last one gave: {}",
            self.node,
            self.space,
            lost.join("; ")
        ));
    }

    /// Say what has become of workspaces that the Node holds and `new` does not permit.
    /// `before` is what it said before it had the grant, and `after` since. `again` allows the
    /// workspaces of the last grant and those of this one.
    fn report_left_out(
        &self,
        new: &SpaceGrant,
        (before, after): (Option<Found>, Option<Found>),
        again: Option<&Again>,
    ) {
        let left_out = |found: &Found| -> Vec<WorkspaceName> {
            let held = found.held.iter();
            let left_out = held.filter(|workspace| !new.allows_workspace_write(workspace));
            left_out.cloned().collect()
        };
        let known = before.as_ref().filter(|found| !found.is_suspended);
        if known.is_some_and(|found| left_out(found).is_empty()) {
            return;
        }
        // What it said of the edits before is out of date.
        let forget_edits = |found: Found| Found {
            workspaces: Vec::new(),
            has_unstored_commits: false,
            ..found
        };
        let Some(found) = after.or_else(|| before.map(forget_edits)) else {
            return;
        };
        let left_out = left_out(&found);
        for workspace in left_out.iter().take(NAMED_WORKSPACES_MAX) {
            output::hint(format_args!(
                "workspace '{workspace}' is read-only on node '{}' now; {}",
                self.node,
                describe_edits(&found.workspaces, workspace)
            ));
        }
        if left_out.len() > NAMED_WORKSPACES_MAX {
            output::hint(format_args!(
                "so are {} more; `kleya space status {}` there says what is stored",
                left_out.len() - NAMED_WORKSPACES_MAX,
                self.space
            ));
        }
        if !left_out.is_empty() && found.has_unstored_commits {
            output::hint(format_args!(
                "node '{}' has branches, commits or artifacts that are not stored yet, and keeps \
                 them until they are; `kleya space status {}` there says more",
                self.node, self.space
            ));
        }
        if !left_out.is_empty() {
            self.hint_at_attach(&left_out, again);
        }
    }

    /// Say how the Node can change the workspaces in `left_out` as well as those of its new grant.
    fn hint_at_attach(&self, left_out: &[WorkspaceName], again: Option<&Again>) {
        // The Node can name workspaces that the last grant did not allow. Those are its claim.
        let known = again.filter(|again| left_out.iter().all(|it| again.allows(it)));
        if let Some(again) = known {
            output::hint(format_args!(
                "to let the node go on there: {Kleya} space attach {} --node {}{}",
                self.space,
                shell_word(self.node),
                again.options
            ));
        } else {
            output::hint(format_args!(
                "to let the node go on there, repeat `{Kleya} space attach` with a --ws for each \
                 workspace that it is to change, also for those of this command: each attach \
                 replaces the last grant"
            ));
        }
    }
}

/// The options of an attach that also allows the workspaces of the last grant.
struct Again {
    /// Each with a space before it.
    options: String,
    /// The workspaces that they allow.
    workspaces: Vec<WorkspaceName>,
}

impl Again {
    /// The options of `new`, with the workspaces of the verified grant `before`. `None` if one of
    /// the two allows the whole Space, or if a grant cannot name so many.
    ///
    /// A Node that was tampered with can show an older grant that is still valid. So nothing but
    /// workspaces is taken from it, and never full access.
    fn of(new: &AttachOptions, before: &SpaceGrant) -> Option<Self> {
        let is_shared = new.scope.shared_write || before.allows_shared_write();
        if is_shared || before.role != GrantRole::Writer {
            return None;
        }
        let mut named = new.scope.workspaces.clone();
        let left_out = before.workspaces.iter();
        let left_out = left_out.filter(|it| !new.scope.workspaces.contains(it));
        named.extend(left_out.cloned());
        if named.len() > GRANT_WORKSPACES_MAX {
            return None;
        }
        let mut options = String::new();
        let mut add = |flag: &str, value: Option<&str>| {
            options.push(' ');
            options.push_str(&value.map_or_else(|| flag.to_owned(), |it| option(flag, it)));
        };
        for workspace in &named {
            add("--ws", Some(workspace.as_str()));
        }
        // The other one is the default of the command.
        let mode = new
            .lease_mode
            .filter(|mode| *mode == LeaseMode::Optimistic)
            .map(|_| "optimistic".to_owned());
        let hours = Some(new.grant_ttl_hours).filter(|hours| *hours != GRANT_TTL_HOURS);
        for (flag, is_set) in [("--no-mount", new.headless), ("--copy", new.copy)] {
            if is_set {
                add(flag, None);
            }
        }
        for (flag, value) in [
            ("--mountpoint", new.mountpoint.clone()),
            ("--lease-mode", mode),
            ("--grant-ttl-hours", hours.map(|hours| hours.to_string())),
            ("--site", new.site.as_ref().map(ToString::to_string)),
        ] {
            if value.is_some() {
                add(flag, value.as_deref());
            }
        }
        debug_assert!(named.len() >= new.scope.workspaces.len());
        Some(Self {
            options,
            workspaces: named,
        })
    }

    fn allows(&self, workspace: &WorkspaceName) -> bool {
        self.workspaces.contains(workspace)
    }
}

/// Where the edits of a workspace are that its host may not store any more.
fn describe_edits(known: &[WorkspaceDurability], workspace: &WorkspaceName) -> &'static str {
    let status = known.iter().find(|known| known.workspace == *workspace);
    match status {
        Some(status) if status.has_unflushed_edits() => {
            "it has edits that are stored nowhere else, and keeps them until a grant permits \
             storing them"
        }
        Some(_) => "all edits of its files are stored",
        None => "whether its edits are stored is not known",
    }
}

/// What a grant allows, for a sentence.
fn allowed(grant: &SpaceGrant) -> String {
    if grant.allows_shared_write() {
        return "changing the whole Space (--shared-write)".into();
    }
    format!("changing {}", listed(&grant.workspaces))
}

/// What `before` allowed and `new` does not.
fn lost_access(before: &SpaceGrant, new: &SpaceGrant) -> Vec<String> {
    let mut lost = Vec::new();
    if before.allows_shared_write() && !new.allows_shared_write() {
        lost.push(allowed(before));
    }
    let is_lost = |workspace: &&WorkspaceName| !new.allows_workspace_write(workspace);
    let workspaces: Vec<_> = before.workspaces.iter().filter(is_lost).cloned().collect();
    if !workspaces.is_empty() {
        lost.push(format!("changing {}", listed(&workspaces)));
    }
    if let Some(site) = before.site.as_ref().filter(|_| before.site != new.site) {
        lost.push(format!("the network location '{site}' (--site)"));
    }
    if new.expires_at < before.expires_at {
        let (new, before) = (utc(new.expires_at), utc(before.expires_at));
        lost.push(format!("time: it ends at {new} and not at {before}"));
    }
    lost
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::{
        crypto::{sign_space_grant, HybridSigningKeyPair, SpaceDomainKeys},
        fakes::first_access,
        model::{IrohEndpointId, KeyId},
    };

    fn flags(names: &[&str], shared_write: bool) -> Result<Option<Scope>> {
        let names: Vec<String> = names.iter().map(ToString::to_string).collect();
        Scope::from_flags(&names, shared_write)
    }

    #[test]
    fn a_grant_that_ends_no_earlier_takes_no_time_away() {
        let root = HybridSigningKeyPair::generate().unwrap();
        let access = first_access(&SpaceDomainKeys::derive_from_master(&[9; 32], KeyId::FIRST));
        let (member, key) = (IrohEndpointId::from_bytes([7; 32]), root.public_key());
        let ends_at = |end| {
            let (role, start) = (GrantRole::Writer, 1_759_990_000);
            sign_space_grant(
                &root,
                &access,
                member,
                key.clone(),
                role,
                vec![],
                start,
                end,
            )
            .unwrap()
        };
        let before = ends_at(1_760_000_000);
        assert_eq!(lost_access(&before, &before), [] as [String; 0]);
        assert_eq!(lost_access(&before, &ends_at(1_760_000_001)).len(), 0);
        let lost = lost_access(&before, &ends_at(1_759_999_999));
        assert_eq!(
            lost,
            ["time: it ends at 2025-10-09T08:53:19Z and not at 2025-10-09T08:53:20Z"]
        );
    }

    #[test]
    fn the_command_for_both_grants_can_be_typed_as_it_is() {
        use crate::clap_args::{Cli, Cmd, SpaceCommand};
        use clap::Parser as _;
        let root = HybridSigningKeyPair::generate().unwrap();
        let access = first_access(&SpaceDomainKeys::derive_from_master(&[9; 32], KeyId::FIRST));
        let before_as = |role, names: &[&str]| {
            let names = names.iter().map(|name| parse_ws_name(name).unwrap());
            let (member, key) = (IrohEndpointId::from_bytes([7; 32]), root.public_key());
            let names = names.collect();
            sign_space_grant(&root, &access, member, key.clone(), role, names, 10, 20).unwrap()
        };
        let before = |names: &[&str]| before_as(GrantRole::Writer, names);
        let new = |names: &[&str], shared_write| {
            AttachOptions::to_enter(flags(names, shared_write).unwrap().unwrap(), None)
        };
        let again = Again::of(&new(&["b"], false), &before(&["a", "b"])).unwrap();
        assert_eq!(again.options, " --ws b --ws a");
        assert!(again.allows(&parse_ws_name("a").unwrap()));
        // The Node can show an older grant, so no command gives it full access again.
        assert!(Again::of(&new(&["b"], false), &before(&[])).is_none());
        assert!(Again::of(&new(&["b"], true), &before(&["a"])).is_none());
        // Nor the place in the network that the last grant had.
        let mut placed = before(&["a"]);
        placed.site = Some("lab".parse().unwrap());
        let again = Again::of(&new(&["b"], false), &placed).unwrap();
        assert_eq!(again.options, " --ws b --ws a");
        let mut full = new(&["b"], false);
        full.mountpoint = Some("/my dir".into());
        full.lease_mode = Some(LeaseMode::Optimistic);
        full.grant_ttl_hours = GRANT_TTL_HOURS + 1;
        full.site = Some("lab".parse().unwrap());
        let again = Again::of(&full, &before(&["a"])).unwrap();
        assert!(!again.allows(&parse_ws_name("c").unwrap()));
        let script = format!(
            "printf '%s\\0' kleya space attach s --node n{}",
            again.options
        );
        let sh = std::process::Command::new("sh")
            .args(["-c", &script])
            .output();
        let words = String::from_utf8(sh.unwrap().stdout).unwrap();
        let typed = Cli::try_parse_from(words.split_terminator('\0'))
            .unwrap()
            .command;
        let Cmd::Space {
            action: SpaceCommand::Attach { ws, mountpoint, .. },
        } = typed
        else {
            panic!("{typed:?}");
        };
        assert_eq!(
            (ws, mountpoint),
            (vec!["b".into(), "a".into()], full.mountpoint.clone())
        );

        // An attach lets the host write, so it cannot give a right to read.
        let reader = before_as(GrantRole::Reader, &["a"]);
        assert!(Again::of(&new(&["b"], false), &reader).is_none());

        // A grant names only so many workspaces.
        let many: Vec<_> = (0..GRANT_WORKSPACES_MAX)
            .map(|it| format!("w{it}"))
            .collect();
        let many: Vec<_> = many.iter().map(String::as_str).collect();
        assert!(Again::of(&full, &before(&many)).is_none());
        assert!(Again::of(&full, &before(&many[1..])).is_some());
    }

    fn signed(scope: &Scope) -> Vec<String> {
        scope.signed().iter().map(ToString::to_string).collect()
    }

    #[test]
    fn a_scope_needs_a_workspace_or_full_access() {
        assert_eq!(flags(&[], false).unwrap(), None);
        let limited = flags(&["b", "a", "b"], false).unwrap().unwrap();
        assert_eq!(signed(&limited), ["b", "a"]);
        assert_eq!(limited.attached().unwrap().as_str(), "b");
        let full = flags(&[], true).unwrap().unwrap();
        assert_eq!((signed(&full), full.attached()), (Vec::new(), None));
        let full = flags(&["a", "a"], true).unwrap().unwrap();
        assert_eq!(signed(&full), Vec::<String>::new());
        assert_eq!(full.attached().unwrap().as_str(), "a");

        for refused in [
            flags(&["a", "b"], true),
            flags(&["../a"], false),
            flags(&[""], true),
        ] {
            assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
        }
    }

    #[test]
    fn a_grant_names_a_limited_number_of_workspaces() {
        let names: Vec<String> = (0..=GRANT_WORKSPACES_MAX)
            .map(|n| format!("ws-{n}"))
            .collect();
        for count in [GRANT_WORKSPACES_MAX - 1, GRANT_WORKSPACES_MAX] {
            let scope = Scope::from_flags(&names[..count], false).unwrap();
            assert_eq!(scope.unwrap().signed().len(), count);
        }
        let mut repeated = names[..GRANT_WORKSPACES_MAX].to_vec();
        repeated.push(names[0].clone());
        assert!(Scope::from_flags(&repeated, false).is_ok());
        let refused = Scope::from_flags(&names, false).unwrap_err().to_string();
        assert!(refused.contains("at most 64"), "{refused}");
    }

    #[test]
    fn a_command_that_enters_a_space_defaults_to_main() {
        let scope = Scope::to_enter(None, false).unwrap();
        assert_eq!(signed(&scope), ["main"]);
        let scope = Scope::to_enter(Some("agent-1"), true).unwrap();
        assert_eq!(signed(&scope), Vec::<String>::new());
        assert_eq!(scope.attached().unwrap().as_str(), "agent-1");
        assert!(Scope::to_enter(Some("a/b"), false).is_err());
    }
}
