//! `kleya space members`, `kleya space revoke` and `kleya space rotate-keys`.
//!
//! "Revoking access and rotating keys" in `06-ipc-and-daemon.md` specifies the steps and exits.

use super::{
    ask_space_on_node, builds, confirm_on_terminal,
    grants::describe_access,
    map_space_err, mint_worker_authority,
    owner::{overtaken, unexpected, Owner, Query},
    parse_ws_name, send_local_space_ipc, utc, NodeAnswer, UNREADABLE,
};
use crate::{
    bindings::BindingStore,
    bus::{is_invalid_reply, resolve_runtime_paths},
    caller::Kleya,
    clap_args::SpacePublishArgs,
    creds,
    envelope::print_json_list,
    output::{self, Results},
};
use kleya_core::{CapabilityName, Error, ParsedConfig, Result};
use kleya_ipc::{capability_socket_path, HostBinding, HostBindingState};
use space_core::{
    access::{AccessChange, AccessHeads, AccessReading, NextAccess, VerifiedAccess},
    limits::{
        ACCESS_ATTEMPTS_MAX, ACCESS_BRANCHES_MAX, ACCESS_NOTICE_TIMEOUT_SECONDS, IPC_VERSION_V1,
    },
    model::{
        worker::{LeaseFailureReason, UnreleasedLease, WorkerRequest, WorkerResponse},
        AccessMember, GrantRole, IrohEndpointId, KeyId, SpaceIpcErrorCode, SpaceIpcRequest,
        SpaceIpcResponse, SpaceMember, UndeliveredMember, UndeliveredReason, WorkspaceName,
    },
};
use std::{collections::BTreeSet, time::Duration};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Exit code of a command that was interrupted.
pub(super) const INTERRUPTED: i32 = 130;

/// The bindings of this host, to give endpoints the names of Nodes.
pub(super) struct Nodes(Vec<HostBinding>);

impl Nodes {
    pub(super) fn load() -> Result<Self> {
        Ok(Self(BindingStore::open_default()?.list()?))
    }

    /// Host ID of the Node at `endpoint`, preferably of a binding that is still trusted.
    pub(super) fn name(&self, endpoint: &IrohEndpointId) -> Option<&str> {
        let hex = endpoint.to_hex();
        let has_it = |binding: &&HostBinding| {
            let node = binding.node_endpoint.as_ref();
            node.is_some_and(|node| node.as_str() == hex)
        };
        let is_paired = |binding: &&HostBinding| binding.state == HostBindingState::Paired;
        let mut bindings = self.0.iter().filter(has_it);
        let trusted = bindings.clone().find(is_paired);
        trusted
            .or_else(|| bindings.next())
            .map(|b| b.host_id.as_str())
    }

    /// Every host ID under which this machine knows the Node at `endpoint`.
    fn host_ids(&self, endpoint: &IrohEndpointId) -> Vec<String> {
        let hex = endpoint.to_hex();
        let is_it = |binding: &&HostBinding| {
            let node = binding.node_endpoint.as_ref();
            node.is_some_and(|node| node.as_str() == hex)
        };
        let found = self.0.iter().filter(is_it);
        found.map(|binding| binding.host_id.clone()).collect()
    }

    /// One trusted binding for each endpoint.
    fn paired(&self) -> Vec<HostBinding> {
        let mut seen = BTreeSet::new();
        let mut paired = self.0.clone();
        paired.retain(|binding| {
            binding.state == HostBindingState::Paired
                && binding
                    .node_endpoint
                    .clone()
                    .is_some_and(|node| seen.insert(node))
        });
        paired
    }

    pub(super) fn describe(&self, endpoint: &IrohEndpointId) -> String {
        match self.name(endpoint) {
            Some(node) => format!("{endpoint} (node '{node}')"),
            None => endpoint.to_string(),
        }
    }
}

/// `kleya space members <name>`: list the live members, and name records that may belong to one
/// and cannot be read.
pub(super) async fn run_members(
    cfg: &ParsedConfig,
    name: &str,
    json: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let mut owner = Owner::open(cfg, name, cancel).await?;
    let nodes = Nodes::load()?;
    let query = Query {
        with_members: true,
        revoked: None,
    };
    let (heads, reading) = owner.read(query, Some(cancel)).await?;
    let format = owner.read_format(cancel).await?;
    let current = owner.current_of(&heads)?.state.key_id();
    let member = |found: &AccessMember| SpaceMember {
        endpoint_id: found.endpoint_id,
        node: nodes.name(&found.endpoint_id).map(str::to_owned),
        role: found.role,
        workspaces: found.workspaces.clone(),
        shared_write: found.role == GrantRole::Writer && found.workspaces.is_empty(),
        expires_at: found.expires_at,
        current_keys: found.key_id == current && found.member_keys_digest.is_some(),
        revision: found.revision.clone(),
        format: found.format,
        outdated: found.format < format,
    };
    let members: Vec<SpaceMember> = reading.members.iter().map(member).collect();
    if json {
        print_json_list(&members)?;
    } else {
        members.iter().try_for_each(print_member)?;
        let (total, listed) = (reading.members_total, members.len());
        output::line(format_args!("members={total} listed={listed}"))?;
    }
    if json && reading.members_total > members.len() {
        let total = reading.members_total;
        let listed = members.len();
        output::hint(format_args!("{listed} of {total} live members are listed"));
    }
    let is_open = |left: &&UndeliveredMember| {
        let reason = left.reason;
        matches!(
            reason,
            UndeliveredReason::Unreadable | UndeliveredReason::UnknownKey
        )
    };
    let unread: Vec<&UndeliveredMember> = reading.undelivered.iter().filter(is_open).collect();
    for left in &unread {
        report_undelivered(left, &nodes);
    }
    Ok(i32::from(!unread.is_empty()))
}

fn print_member(member: &SpaceMember) -> Result<()> {
    let workspaces = describe_access(&member.workspaces, member.role);
    output::line(format_args!(
        "member={} node={} role={} workspaces={workspaces} expires={} current_keys={} build={} \
         format={}{}",
        member.endpoint_id,
        member.node.as_deref().unwrap_or("-"),
        member.role.as_str(),
        utc(member.expires_at),
        member.current_keys,
        member.revision.as_deref().unwrap_or("-"),
        member.format,
        if member.outdated { " outdated" } else { "" }
    ))
}

/// Name one live member without keys, or a record that may belong to one, and what helps.
fn report_undelivered(left: &UndeliveredMember, nodes: &Nodes) {
    let member = left.endpoint_id.as_ref();
    let member = member.map_or_else(|| "unknown member".to_owned(), |id| nodes.describe(id));
    let look_for_record = format!(
        "an access record is missing; repeat after two minutes, in which a host that has it puts \
         it back. If no host and no other machine with the root key has it any more, run `{Kleya} \
         space recover <SPACE> --lost-record`, which ends the access of every host"
    );
    let advice = match left.reason {
        UndeliveredReason::Unreadable => {
            "attach that host again, or delete the object if no host uses it"
        }
        UndeliveredReason::UnknownKey => &look_for_record,
        UndeliveredReason::NoPresence => "attach that host again, or unmount the Space there",
        UndeliveredReason::OverLimit => "unmount the Space on hosts that no longer need it",
        UndeliveredReason::NotInRecord => "attach that host again",
    };
    let (key, reason) = (&left.key, left.reason.as_str());
    output::hint(format_args!(
        "no keys for {member}: {reason} at '{key}'; {advice}"
    ));
}

/// Member that `kleya space revoke` names.
pub(super) enum Target<'a> {
    Node(&'a str),
    Member(&'a str),
}

impl Target<'_> {
    /// The endpoint. A Node counts whether this host still trusts it or not.
    fn resolve(&self) -> Result<IrohEndpointId> {
        let invalid = |reason: String| Error::ConfigInvalid { reason };
        let hex = match self {
            Self::Member(hex) => (*hex).to_owned(),
            Self::Node(handle) => {
                let binding = BindingStore::open_default()?.resolve(handle)?;
                let binding = binding
                    .ok_or_else(|| invalid(format!("no node '{handle}' is known on this host")))?;
                let endpoint = binding.node_endpoint.ok_or_else(|| {
                    invalid(format!(
                        "node '{handle}' was never paired and has no endpoint"
                    ))
                })?;
                endpoint.as_str().to_owned()
            }
        };
        IrohEndpointId::from_hex(&hex).map_err(map_space_err)
    }
}

/// Options of both commands that publish an access record.
#[derive(Debug, Clone, Copy)]
pub(super) struct PublishOptions {
    pub(super) allow_undelivered: bool,
    pub(super) yes: bool,
}

impl From<SpacePublishArgs> for PublishOptions {
    fn from(args: SpacePublishArgs) -> Self {
        Self {
            allow_undelivered: args.allow_undelivered,
            yes: args.yes,
        }
    }
}

/// `kleya space revoke <name>`: end every grant of one member and change the keys.
pub(super) async fn run_revoke(
    cfg: &ParsedConfig,
    name: &str,
    target: Target<'_>,
    options: PublishOptions,
    cancel: &CancellationToken,
) -> Result<i32> {
    let Some(owner) = open_owner(cfg, name, cancel).await? else {
        return Ok(interrupted());
    };
    let member = target.resolve()?;
    let nodes = Nodes::load()?;
    let question = format!(
        "revoke {} from Space '{name}' and change its keys? Edits it has not stored will not be \
         accepted.",
        nodes.describe(&member)
    );
    if !confirm(question, options, cancel).await? {
        return Ok(interrupted());
    }
    let host_ids = nodes.host_ids(&member);
    let mut command = Command::new(cfg, owner, nodes, Some(member));
    command.allow_undelivered = options.allow_undelivered;
    let published = command.run(cancel).await;
    if let Some(node) = host_ids.first() {
        creds::warn_of_deliveries(node, &host_ids, creds::Parting::Revoked);
    }
    published?.exit_code()
}

/// `kleya space rotate-keys <name>`: change the keys, and end any conflict of access records.
pub(super) async fn run_rotate_keys(
    cfg: &ParsedConfig,
    name: &str,
    options: PublishOptions,
    cancel: &CancellationToken,
) -> Result<i32> {
    let Some(owner) = open_owner(cfg, name, cancel).await? else {
        return Ok(interrupted());
    };
    let mut command = Command::new(cfg, owner, Nodes::load()?, None);
    command.allow_undelivered = options.allow_undelivered;
    let question = format!("change the keys of Space '{name}'?");
    if !confirm(question, options, cancel).await? {
        return Ok(interrupted());
    }
    command.run(cancel).await?.exit_code()
}

/// [`Owner::open`]. Returns nothing if the operator interrupted.
pub(super) async fn open_owner(
    cfg: &ParsedConfig,
    name: &str,
    cancel: &CancellationToken,
) -> Result<Option<Owner>> {
    match Owner::open(cfg, name, cancel).await {
        Err(Error::UserAborted) => Ok(None),
        opened => opened.map(Some),
    }
}

/// Get the operator's yes. Returns whether to go on: `false` if the operator interrupted.
pub(super) async fn confirm(
    question: String,
    options: PublishOptions,
    cancel: &CancellationToken,
) -> Result<bool> {
    if options.yes {
        return Ok(true);
    }
    match confirm_on_terminal(question, cancel).await {
        Err(_) if cancel.is_cancelled() => Ok(false),
        answer => answer.map(|()| true),
    }
}

/// What became of the record that one attempt has signed.
pub(super) enum Attempt {
    InForce(Published),
    /// Something else came first. Nothing has changed.
    Overtaken,
    Interrupted,
    /// The worker gave no answer that says so, and the store does not have the record, or cannot
    /// be asked.
    Unclear(Error),
}

/// A record in force, and the worker's report if it lived to give one.
pub(super) struct Published {
    record: VerifiedAccess,
    report: Option<Report>,
    /// Whether more records were in conflict than one can replace.
    may_conflict: bool,
}

struct Report {
    released: Vec<WorkspaceName>,
    unreleased: Vec<UnreleasedLease>,
    undelivered: Option<Vec<UndeliveredMember>>,
}

/// How a run of [`Command`] ended. If it failed instead, nothing was changed.
#[derive(Debug)]
pub(crate) enum Change {
    /// The change is in force.
    InForce {
        /// Whether steps are left, which stderr names.
        left: bool,
        /// Whether every line of the result could be printed.
        shown: Result<()>,
    },
    /// The operator interrupted before anything was changed.
    Interrupted,
    /// It is not known whether the change is or will be in force.
    Unclear(Error),
}

impl Change {
    pub(super) fn exit_code(self) -> Result<i32> {
        match self {
            // That a step is left matters more than that nobody reads the result.
            Self::InForce { left: true, .. } => Ok(1),
            Self::InForce { shown, .. } => shown.map(|()| 0),
            Self::Interrupted => Ok(interrupted()),
            Self::Unclear(err) => Err(err),
        }
    }
}

/// How far a [`Command`] has come, which is what is known once its time is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Nothing is changed.
    Reading,
    /// The worker has been asked to store the record, and has not answered.
    Storing,
    InForce,
}

/// What `kleya space recover --lost-record` has to say after its record is in force.
pub(super) struct Recovered {
    /// Number of generations that are readable again.
    pub(super) generations: usize,
    /// Hosts that had access, as far as the bucket showed.
    pub(super) hosts: Vec<IrohEndpointId>,
    /// Workspaces whose lease does not count, and why.
    pub(super) failing: Vec<(WorkspaceName, LeaseFailureReason)>,
}

/// One run of a command that publishes an access record, after the operator's yes.
pub(super) struct Command<'a> {
    cfg: &'a ParsedConfig,
    pub(super) owner: Owner,
    pub(super) nodes: Nodes,
    revoked: Option<IrohEndpointId>,
    /// Set by a recovery only.
    recovered: Option<Recovered>,
    allow_undelivered: bool,
    pub(super) results: Results,
    stage: Stage,
    /// Whether anything is left to do, which is what exit `1` says.
    left: bool,
    /// Whether every line of the result could be printed.
    shown: Result<()>,
}

impl<'a> Command<'a> {
    pub(super) fn new(
        cfg: &'a ParsedConfig,
        owner: Owner,
        nodes: Nodes,
        revoked: Option<IrohEndpointId>,
    ) -> Self {
        Self {
            cfg,
            owner,
            nodes,
            revoked,
            recovered: None,
            allow_undelivered: false,
            results: Results::Stdout,
            stage: Stage::Reading,
            left: false,
            shown: Ok(()),
        }
    }

    /// A command that replaces lost records. It delivers its keys to nobody.
    pub(super) fn recovery(cfg: &'a ParsedConfig, owner: Owner, nodes: Nodes) -> Self {
        let mut command = Self::new(cfg, owner, nodes, None);
        command.allow_undelivered = true;
        command
    }

    /// Say what the recovery that is about to be published is for.
    pub(super) fn recovers(&mut self, recovered: Recovered) {
        assert!(self.revoked.is_none() && recovered.generations > 0);
        self.recovered = Some(recovered);
    }

    /// [`Self::run`] for at most `limit`. If that is over, the result says what is known by then.
    pub(super) async fn run_within(
        mut self,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<Change> {
        let done = tokio::time::timeout(limit, self.run(cancel)).await;
        done.unwrap_or_else(|_| self.cut_off(limit))
    }

    fn cut_off(&mut self, limit: Duration) -> Result<Change> {
        let late = format!("no result within {} s", limit.as_secs());
        let failed = |known| Error::Io(std::io::Error::other(format!("{late}; {known}")));
        match self.stage {
            Stage::Reading => Err(failed("nothing was changed")),
            Stage::Storing => Ok(Change::Unclear(failed(
                "it is not known whether the change is in force, and it may still arrive",
            ))),
            Stage::InForce => {
                self.remains(&format!(
                    "{late}; some hosts may not have been told and notice within two minutes"
                ));
                self.advise();
                Ok(self.in_force())
            }
        }
    }

    fn in_force(&mut self) -> Change {
        assert_eq!(self.stage, Stage::InForce);
        Change::InForce {
            left: self.left,
            shown: std::mem::replace(&mut self.shown, Ok(())),
        }
    }

    pub(super) async fn run(&mut self, cancel: &CancellationToken) -> Result<Change> {
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let attempt = self.publish(cancel).await;
            match attempt {
                Ok(Attempt::InForce(published)) => {
                    return Ok(self.finish(published, cancel).await);
                }
                Ok(Attempt::Overtaken) => {}
                Ok(Attempt::Interrupted) => return Ok(Change::Interrupted),
                Err(_) if cancel.is_cancelled() => return Ok(Change::Interrupted),
                Ok(Attempt::Unclear(err)) => return Ok(Change::Unclear(err)),
                Err(err) => return Err(err),
            }
        }
        Err(overtaken())
    }

    /// Steps 1 to 4: read, sign, store, and release what the ended members held.
    async fn publish(&mut self, cancel: &CancellationToken) -> Result<Attempt> {
        self.stage = Stage::Reading;
        let query = Query {
            with_members: true,
            revoked: self.revoked.as_ref(),
        };
        let (heads, reading) = self.owner.read(query, Some(cancel)).await?;
        self.check_undelivered(&reading)?;
        let change = AccessChange {
            revoked: self.revoked.as_ref(),
            allow_undelivered: self.allow_undelivered,
        };
        let (id, master) = (self.owner.config.space_id, &self.owner.root.master_key);
        let next = NextAccess::prepare(id, master, &heads, &reading, change);
        let next = next.map_err(map_space_err)?;
        self.store(&heads, &reading, next, cancel).await
    }

    /// Steps 2 to 4: sign `next`, store it, and release what the ended members held.
    pub(super) async fn store(
        &mut self,
        heads: &AccessHeads,
        reading: &AccessReading,
        next: NextAccess,
        cancel: &CancellationToken,
    ) -> Result<Attempt> {
        let left_out = next.leases_left_out();
        for lease in left_out {
            let (workspace, mark) = (&lease.workspace, lease.mark);
            output::hint(format_args!(
                "the access record has no room for the last good lease of workspace \
                 '{workspace}'; if it needs repair, add --mark {mark}"
            ));
        }
        let record = next.sign(&self.owner.root.signer).map_err(map_space_err)?;
        if cancel.is_cancelled() {
            return Ok(Attempt::Interrupted);
        }
        self.owner.raise_own_format(cancel).await?;
        let request = self.replacement(heads, reading, &record)?;
        self.stage = Stage::Storing;
        // From here on the worker is not interrupted, because the write may already be on its way.
        let answer = self.owner.invoke(&request, None).await;
        let may_conflict = heads.records().len() == ACCESS_BRANCHES_MAX;
        self.judge(answer, record, may_conflict).await
    }

    /// Report the members that cannot get keys. Fails unless the operator accepts them.
    fn check_undelivered(&mut self, reading: &AccessReading) -> Result<()> {
        if reading.undelivered_total == 0 {
            return Ok(());
        }
        for left in &reading.undelivered {
            report_undelivered(left, &self.nodes);
        }
        self.left = true;
        if self.allow_undelivered {
            return Ok(());
        }
        Err(Error::ConfigInvalid {
            reason: format!(
                "{} live members could not get the new keys; nothing was changed. Repair what is \
                 listed, or add --allow-undelivered and attach those hosts again afterwards",
                reading.undelivered_total
            ),
        })
    }

    fn replacement(
        &self,
        heads: &AccessHeads,
        reading: &AccessReading,
        record: &VerifiedAccess,
    ) -> Result<WorkerRequest> {
        let subkeys = self.owner.subkeys(record.key_id());
        let next = AccessHeads::join(None, Some(record), &[], &subkeys.domain_keys);
        let state = next.single(&subkeys.domain_keys).map_err(map_space_err)?;
        let signer = &self.owner.root.signer;
        let authority = mint_worker_authority(signer, &state, parse_ws_name("access")?, vec![])?;
        Ok(WorkerRequest::AccessReplace {
            config: Box::new(self.owner.config.clone()),
            subkeys: Box::new(subkeys),
            branches: self.owner.branches(heads),
            record: Box::new(record.record().clone()),
            if_match: reading.etag.clone(),
            authority: Box::new(authority),
            allow_undelivered: self.allow_undelivered,
        })
    }

    /// Say what the worker's answer means for `record`. If there is none, look whether the store
    /// has the record.
    async fn judge(
        &mut self,
        answer: Result<WorkerResponse>,
        record: VerifiedAccess,
        may_conflict: bool,
    ) -> Result<Attempt> {
        let failure = match answer {
            Ok(WorkerResponse::AccessReplaced {
                released,
                unreleased,
                undelivered,
                ..
            }) => {
                let report = Report {
                    released,
                    unreleased,
                    undelivered,
                };
                return Ok(Attempt::InForce(Published {
                    record,
                    report: Some(report),
                    may_conflict,
                }));
            }
            Ok(WorkerResponse::AccessChanged { .. }) => return Ok(Attempt::Overtaken),
            Ok(_) => unexpected("access-replace"),
            Err(err @ Error::ConfigInvalid { .. }) => return Err(err),
            Err(err) => err,
        };
        let unknown = |err: &Error| {
            Error::Io(std::io::Error::other(format!(
                "it is not known whether the change is in force: {failure}; {err}. Repeat the \
                 command"
            )))
        };
        let seen = self.owner.read(Query::default(), None).await;
        Ok(match seen {
            Ok((heads, _)) if heads.includes(&record.key_id()) => Attempt::InForce(Published {
                record,
                report: None,
                may_conflict,
            }),
            Ok(_) => Attempt::Unclear(Error::Io(std::io::Error::other(format!(
                "the change is not in force: {failure}. It may still arrive; repeat the command"
            )))),
            Err(err) => Attempt::Unclear(unknown(&err)),
        })
    }

    /// Steps 5 and 6, and the report of everything that is left.
    pub(super) async fn finish(
        &mut self,
        published: Published,
        cancel: &CancellationToken,
    ) -> Change {
        assert_eq!(self.stage, Stage::Storing);
        self.stage = Stage::InForce;
        let Published {
            record,
            report,
            may_conflict,
        } = published;
        // After a lost answer the store may already have a newer one, which was saved then.
        if report.is_some() {
            if let Err(err) = self.owner.save(&record) {
                self.remains(&format!("the local copy could not be saved: {err}"));
            }
        }
        self.announce(&record);
        if let Some(report) = report {
            self.report(&report, &record);
        } else {
            let (name, again) = (self.owner.name().to_owned(), self.again());
            self.remains(&format!(
                "the worker ended early; {again} for the steps left"
            ));
            self.report_failing(&[], &name);
        }
        if may_conflict {
            self.look_for_conflict().await;
        }
        if cancel.is_cancelled() {
            self.remains("interrupted; the hosts were not told and notice within two minutes");
        } else {
            self.tell_hosts(record.key_id(), cancel).await;
        }
        self.advise();
        self.in_force()
    }

    /// What finishes the steps that are left. A second recovery finds nothing to recover.
    fn again(&self) -> String {
        if self.recovered.is_some() {
            format!("run `{Kleya} space rotate-keys`")
        } else {
            "repeat the command".to_owned()
        }
    }

    fn remains(&mut self, what: &str) {
        output::hint(what);
        self.left = true;
    }

    /// Print one line of the result. If it is lost, the steps that are left still follow, and the
    /// command fails at its end.
    fn show(&mut self, text: impl std::fmt::Display) {
        let shown = self.results.line(text);
        if self.shown.is_ok() {
            self.shown = shown;
        }
    }

    fn announce(&mut self, record: &VerifiedAccess) {
        let (name, generation) = (self.owner.name(), record.generation());
        let done = match (&self.revoked, &self.recovered) {
            (Some(member), _) => format!("revoked {member} from Space '{name}'"),
            (None, Some(recovered)) => {
                let count = recovered.generations;
                let noun = if count == 1 {
                    "generation"
                } else {
                    "generations"
                };
                format!("recovered {count} lost key {noun} of Space '{name}'")
            }
            (None, None) => format!("changed the keys of Space '{name}'"),
        };
        self.show(format_args!("{done} (key generation {generation})"));
    }

    fn report(&mut self, report: &Report, record: &VerifiedAccess) {
        for workspace in &report.released {
            self.show(format_args!("released workspace '{workspace}'"));
        }
        if self.recovered.is_none() {
            let count = record.record().deliveries.len();
            let noun = if count == 1 { "member" } else { "members" };
            self.show(format_args!("new keys for {count} {noun}"));
        }
        let (name, again) = (self.owner.name().to_owned(), self.again());
        for lease in &report.unreleased {
            self.remains(&describe_unreleased(lease, &name, &again));
        }
        self.report_failing(&report.unreleased, &name);
        let Some(undelivered) = &report.undelivered else {
            self.remains(&format!("the look after the change failed; {again}"));
            return;
        };
        if self.recovered.is_some() {
            // Nobody has access until it is attached again, which is said in the end.
            return;
        }
        for left in undelivered {
            report_undelivered(left, &self.nodes);
            self.left = true;
        }
    }

    /// Name the workspaces that a recovery leaves without a lease that counts, apart from those
    /// in `reported`. Nobody may hold them, so the worker does not look at them.
    fn report_failing(&mut self, reported: &[UnreleasedLease], space: &str) {
        let failing = self
            .recovered
            .as_mut()
            .map(|r| std::mem::take(&mut r.failing));
        for (workspace, reason) in failing.unwrap_or_default() {
            if reported.iter().all(|lease| lease.workspace != workspace) {
                self.remains(&format!(
                    "the lease of workspace '{workspace}' fails: {}; run: {Kleya} space recover \
                     {space} --ws {workspace}",
                    reason.as_str()
                ));
            }
        }
    }

    /// More records were in conflict than one can replace, so see whether any is left.
    async fn look_for_conflict(&mut self) {
        match self.owner.read(Query::default(), None).await {
            Ok((heads, _)) if !heads.in_conflict() => {}
            Ok(_) => self.remains(&format!(
                "access records are still in conflict; run `{Kleya} space rotate-keys` again"
            )),
            Err(err) => self.remains(&format!(
                "whether access records are still in conflict could not be read: {err}"
            )),
        }
    }

    /// Ask the local daemon and every trusted Node to read the record now.
    async fn tell_hosts(&mut self, key_id: KeyId, cancel: &CancellationToken) {
        let mut notices = self.ask_hosts(key_id);
        loop {
            let told = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    self.remains("interrupted; some hosts may not have been told");
                    return;
                }
                told = notices.join_next() => told,
            };
            match told {
                None => return,
                Some(Ok((host, notice))) => self.note(&host, notice),
                Some(Err(err)) => output::hint(format_args!("a host could not be told: {err}")),
            }
        }
    }

    /// Have the local daemon and every trusted Node read the access record, and put back what
    /// they have if the store lacks it.
    pub(super) async fn collect_records(&mut self, cancel: &CancellationToken) {
        let mut notices = self.ask_hosts(KeyId::FIRST);
        loop {
            let asked = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                asked = notices.join_next() => asked,
            };
            let (host, reason) = match asked {
                None => return,
                Some(Ok((_, Notice::Followed | Notice::NotAttached))) => continue,
                Some(Ok((host, Notice::NotTold(reason) | Notice::Refused(reason)))) => {
                    (host, reason)
                }
                Some(Err(err)) => ("a host".to_owned(), err.to_string()),
            };
            output::hint(format_args!(
                "whether {host} has an access record that is missing here is not known: {reason}"
            ));
        }
    }

    /// Ask the local daemon and every trusted Node to read the record with `key_id`.
    fn ask_hosts(&self, key_id: KeyId) -> JoinSet<(String, Notice)> {
        let mut notices = JoinSet::new();
        let name = self.owner.config.space_name.clone();
        let request = SpaceIpcRequest::RefreshAccess {
            ipc_version: IPC_VERSION_V1,
            key_id,
        };
        let limit = Duration::from_secs(ACCESS_NOTICE_TIMEOUT_SECONDS);
        // An interrupt drops the tasks.
        let never = CancellationToken::new();
        if has_local_daemon(name.as_str()) {
            let (name, request, never) = (name.clone(), request.clone(), never.clone());
            notices.spawn(async move {
                let told = send_local_space_ipc(name.as_str(), &request);
                let told = tokio::time::timeout(limit, told).await;
                // Not within the limit, which would hide the reason.
                let told = match told {
                    Ok(told) => Ok(builds::explained_answer(&name, None, told, &never).await),
                    late => late,
                };
                ("this host".to_owned(), Notice::of_local(told))
            });
        }
        for binding in self.nodes.paired() {
            let (cfg, name, request) = (self.cfg.clone(), name.clone(), request.clone());
            let never = never.clone();
            notices.spawn(async move {
                let told = ask_space_on_node(&cfg, &binding, &name, &request);
                let told = tokio::time::timeout(limit, told).await;
                let told = match told {
                    Ok(Ok(told)) => {
                        Ok(builds::explained_by_node(&name, &binding, told, &never).await)
                    }
                    other => other,
                };
                (format!("node '{}'", binding.host_id), Notice::of_node(told))
            });
        }
        notices
    }

    fn note(&mut self, host: &str, notice: Notice) {
        match notice {
            Notice::Followed | Notice::NotAttached => {}
            Notice::NotTold(reason) => {
                output::hint(format_args!(
                    "{host} could not be told and notices by itself: {reason}"
                ));
            }
            Notice::Refused(reason) => self.remains(&format!(
                "{host} does not follow the new access record: {reason}. If it has a record that \
                 this machine had not seen, run `{Kleya} space rotate-keys`"
            )),
        }
    }

    fn advise(&self) {
        if self.revoked.is_some() {
            output::hint(
                "The member may still have credentials: remove its access to the bucket, and \
                 replace the session credentials that it received.",
            );
        }
        if let Some(recovered) = &self.recovered {
            output::hint(
                "Every host has lost access. Attach again only those that should have it: nothing \
                 stored says any more whose access had ended.",
            );
            for host in &recovered.hosts {
                output::hint(format_args!("had access: {}", self.nodes.describe(host)));
            }
        }
        if self.left {
            output::hint("The change is in force, but the steps named above are left.");
        }
    }
}

pub(super) fn interrupted() -> i32 {
    output::hint("interrupted; nothing was changed");
    INTERRUPTED
}

/// What a host said to `refresh-access`.
#[derive(Debug, PartialEq, Eq)]
enum Notice {
    /// It has the record and its keys, or has ended its own access.
    Followed,
    NotAttached,
    NotTold(String),
    Refused(String),
}

type Timed<T> = std::result::Result<Result<T>, tokio::time::error::Elapsed>;

impl Notice {
    fn of(answer: SpaceIpcResponse) -> Self {
        match answer {
            SpaceIpcResponse::Ok => Self::Followed,
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::NotFound,
                ..
            } => Self::NotAttached,
            SpaceIpcResponse::Error { reason, .. } => Self::Refused(reason),
            _ => Self::Refused(UNREADABLE.into()),
        }
    }

    fn of_local(told: Timed<SpaceIpcResponse>) -> Self {
        match told {
            Ok(Ok(answer)) => Self::of(answer),
            Ok(Err(err)) => Self::of_failure(&err),
            Err(_) => Self::no_answer(),
        }
    }

    fn of_node(told: Timed<NodeAnswer>) -> Self {
        match told {
            Ok(Ok(NodeAnswer::Space(answer))) => Self::of(*answer),
            Ok(Ok(NodeAnswer::NotAttached)) => Self::NotAttached,
            Ok(Ok(NodeAnswer::Unreadable)) => Self::Refused(UNREADABLE.into()),
            Ok(Ok(NodeAnswer::Failed { reason, .. })) => Self::NotTold(reason),
            Ok(Err(err)) => Self::of_failure(&err),
            Err(_) => Self::no_answer(),
        }
    }

    /// An answer that breaks the protocol is one, and does not say that the host follows.
    fn of_failure(err: &Error) -> Self {
        if is_invalid_reply(err) || matches!(err, Error::RevisionMismatch { .. }) {
            Self::Refused(err.to_string())
        } else {
            Self::NotTold(err.to_string())
        }
    }

    fn no_answer() -> Self {
        Self::NotTold(format!(
            "no answer within {ACCESS_NOTICE_TIMEOUT_SECONDS} s"
        ))
    }
}

/// Whether a daemon of the Space `name` has a control socket on this host.
fn has_local_daemon(name: &str) -> bool {
    let socket = resolve_runtime_paths().and_then(|paths| {
        capability_socket_path(&paths.runtime_dir, &CapabilityName::new("spaces")?, name)
    });
    socket.is_ok_and(|path| path.exists())
}

/// Why a workspace is not free, and the command or step that frees it.
fn describe_unreleased(lease: &UnreleasedLease, space: &str, again: &str) -> String {
    let (workspace, key) = (&lease.workspace, &lease.key);
    let Some(reason) = lease.reason else {
        return format!("workspace '{workspace}' was not released; {again}");
    };
    let why = format!(
        "the lease of workspace '{workspace}' fails: {}",
        reason.as_str()
    );
    let repair = format!("{Kleya} space recover {space} --ws {workspace}");
    if lease.marked {
        return format!("{why}; run: {repair}");
    }
    format!(
        "{why}, and no last good lease is known. If another host has used the workspace, run \
         `{repair} --mark` with the value that this host prints. If it was new, delete the object \
         '{key}'"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(marked: bool, reason: Option<LeaseFailureReason>) -> String {
        let lease = UnreleasedLease {
            workspace: WorkspaceName::new("agent-1").unwrap(),
            key: "leases/ws-ab.sealed".into(),
            marked,
            reason,
        };
        describe_unreleased(&lease, "work", "repeat the command")
    }

    #[test]
    fn a_workspace_that_is_not_released_comes_with_what_frees_it() {
        let marked = lease(true, Some(LeaseFailureReason::Revoked));
        assert!(marked.ends_with("fails: revoked; run: kleya space recover work --ws agent-1"));
        let unmarked = lease(false, Some(LeaseFailureReason::Revoked));
        assert!(unmarked.contains("--mark") && unmarked.contains("'leases/ws-ab.sealed'"));
        assert!(lease(true, None).ends_with("repeat the command"));
    }

    #[test]
    fn only_a_host_that_answers_can_leave_something_to_do() {
        let error = |code| SpaceIpcResponse::Error {
            code,
            reason: "why".into(),
        };
        let refused = Notice::Refused("why".into());
        assert_eq!(Notice::of(SpaceIpcResponse::Ok), Notice::Followed);
        assert_eq!(
            Notice::of(error(SpaceIpcErrorCode::NotFound)),
            Notice::NotAttached
        );
        assert_eq!(Notice::of(error(SpaceIpcErrorCode::Unauthorized)), refused);
        let failed = NodeAnswer::Failed {
            reason: "why".into(),
            reachable: false,
        };
        assert_eq!(
            Notice::of_node(Ok(Ok(failed))),
            Notice::NotTold("why".into())
        );
    }
}
