//! `kleya space recover --lost-record`: replace an access record of which no copy is left.
//!
//! "Replacing a lost access record" in `06-ipc-and-daemon.md` specifies the steps and exits. The
//! rest of a change of the access record is as in [`super::access`].

use super::{
    access::{
        confirm, interrupted, open_owner, Attempt, Change, Command, Nodes, PublishOptions,
        Recovered,
    },
    map_space_err,
    owner::{overtaken, unexpected, Query},
    utc,
};
use crate::caller::Kleya;
use crate::output;
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    access::{AccessHeads, AccessRecovery, NextAccess},
    limits::{ACCESS_ATTEMPTS_MAX, ACCESS_UNLISTED_MAX, ACCESS_WRITINGS_MAX},
    model::{
        worker::{LeaseFailureReason, WorkerResponse},
        AccessFound, Blake3Digest, GenerationProof, IrohEndpointId, KeyId, RemovedMember,
        StoredWriting, UnlistedGeneration, UnprovenWriter, WorkspaceName,
    },
};
use std::collections::HashSet;
use tokio_util::sync::CancellationToken;

/// Options of `kleya space recover <name> --lost-record`.
#[derive(Debug, Clone)]
pub(super) struct Options {
    /// Say what is lost and change nothing.
    pub(super) dry_run: bool,
    /// Lost revocations that the owner remembers.
    pub(super) removed: Vec<RemovedMember>,
    /// Hosts that the owner says had access whenever they stored something.
    pub(super) keep: Vec<IrohEndpointId>,
}

impl Options {
    fn validate(&self) -> Result<()> {
        RemovedMember::validate_all(&self.removed).map_err(map_space_err)?;
        match self.keep.iter().find(|host| self.is_removed(host)) {
            Some(host) => Err(Error::ConfigInvalid {
                reason: format!("{host} is given with --keep and with --revoked"),
            }),
            None => Ok(()),
        }
    }

    /// Whether the operator says that `endpoint` had lost access.
    fn is_removed(&self, endpoint: &IrohEndpointId) -> bool {
        let mut removed = self.removed.iter();
        removed.any(|removed| removed.endpoint_id == *endpoint)
    }

    /// Whether the operator has said what counts of the records of `endpoint`.
    fn is_decided(&self, endpoint: &IrohEndpointId) -> bool {
        self.keep.contains(endpoint) || self.is_removed(endpoint)
    }
}

/// The records that are known, and what a search with their keys has found.
struct Found {
    heads: AccessHeads,
    answer: AccessFound,
}

/// The part of a [`Found`] that the operator agrees to.
#[derive(Debug, PartialEq, Eq)]
struct Agreed {
    known: Vec<KeyId>,
    lost: Vec<KeyId>,
    writings: Vec<AgreedWriting>,
    unproven: Vec<IrohEndpointId>,
}

/// Object key, writer, snapshot, and why it fails.
type AgreedWriting = (
    String,
    Option<IrohEndpointId>,
    Option<Blake3Digest>,
    Option<LeaseFailureReason>,
);

impl Found {
    fn agreed(&self) -> Agreed {
        let of_writing = |writing: &StoredWriting| {
            let (writer, snapshot) = (writing.writer, writing.snapshot);
            (writing.key.clone(), writer, snapshot, writing.reason)
        };
        Agreed {
            known: self.heads.generations(),
            lost: self.answer.proven(),
            writings: self.answer.writings.iter().map(of_writing).collect(),
            unproven: self.answer.unproven.iter().map(|w| w.endpoint_id).collect(),
        }
    }

    /// Workspaces whose lease does not count, with the reason.
    fn failing(&self) -> Vec<(WorkspaceName, LeaseFailureReason)> {
        let writings = self.answer.writings.iter();
        let failing = writings.filter_map(|w| Some((w.workspace.clone()?, w.reason?)));
        failing.collect()
    }

    fn count(&self, proof: GenerationProof) -> usize {
        let unlisted = self.answer.unlisted.iter();
        unlisted.filter(|found| found.proof == proof).count()
    }
}

/// One run of the command.
struct Recovery<'a> {
    command: Command<'a>,
    name: &'a str,
    options: Options,
    /// Generations that the last search named, which the next one can test at once.
    candidates: Vec<KeyId>,
}

/// `kleya space recover <name> --lost-record`.
pub(super) async fn run_lost_record(
    cfg: &ParsedConfig,
    name: &str,
    options: Options,
    cancel: &CancellationToken,
) -> Result<i32> {
    options.validate()?;
    let Some(owner) = open_owner(cfg, name, cancel).await? else {
        return Ok(interrupted());
    };
    let mut recovery = Recovery {
        command: Command::recovery(cfg, owner, Nodes::load()?),
        name,
        options,
        candidates: Vec::new(),
    };
    // A record that a host still has is not lost.
    recovery.command.collect_records(cancel).await;
    match recovery.run(cancel).await {
        Err(_) if cancel.is_cancelled() => Ok(interrupted()),
        Err(err) => Err(err),
        Ok(Outcome::Looked(code)) => Ok(code),
        Ok(Outcome::Changed(change)) => change.exit_code(),
    }
}

/// How a run ended. If it failed instead, nothing was changed.
enum Outcome {
    /// There was nothing to ask, or only a look was wanted.
    Looked(i32),
    Changed(Change),
}

impl Recovery<'_> {
    /// Search, show, ask, and search again: only what the operator has seen is carried out.
    async fn run(mut self, cancel: &CancellationToken) -> Result<Outcome> {
        let mut seen = self.search(cancel).await?;
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            if let Some(code) = self.show(&seen, cancel).await? {
                return Ok(Outcome::Looked(code));
            }
            let options = PublishOptions {
                allow_undelivered: true,
                yes: false,
            };
            if !confirm(self.question(&seen), options, cancel).await? {
                return Ok(Outcome::Changed(Change::Interrupted));
            }
            let now = self.search(cancel).await?;
            if now.agreed() != seen.agreed() {
                output::hint("The Space has changed since you were asked. It is now as follows.");
                seen = now;
                continue;
            }
            let change = match self.publish(&now, cancel).await? {
                Attempt::InForce(published) => self.command.finish(published, cancel).await,
                Attempt::Interrupted => Change::Interrupted,
                Attempt::Unclear(err) => Change::Unclear(err),
                Attempt::Overtaken => {
                    seen = self.search(cancel).await?;
                    continue;
                }
            };
            return Ok(Outcome::Changed(change));
        }
        Err(overtaken())
    }

    /// Read the access record, and search until every unlisted generation was tested.
    async fn search(&mut self, cancel: &CancellationToken) -> Result<Found> {
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let owner = &mut self.command.owner;
            let (heads, _) = owner.read(Query::default(), Some(cancel)).await?;
            let request = owner.search_request(&heads, &self.candidates, &self.options.removed);
            let answer = match owner.invoke(&request, Some(cancel)).await? {
                WorkerResponse::AccessFound(answer) if is_plausible(&answer) => *answer,
                WorkerResponse::AccessChanged { .. } => continue,
                _ => return Err(unexpected("access-search")),
            };
            self.candidates = answer.unlisted.iter().map(|found| found.key_id).collect();
            let is_open = |found: &UnlistedGeneration| found.proof == GenerationProof::Untested;
            if !answer.unlisted.iter().any(is_open) {
                return Ok(Found { heads, answer });
            }
        }
        Err(Error::Io(std::io::Error::other(
            "the bucket changed during each search: another machine changes the access record, or \
             someone stores objects of key generations that are not known; nothing was changed. \
             Remove the bucket access of whoever should not have it, and repeat the command",
        )))
    }

    /// Print what was found. Returns an exit code if there is nothing to ask the operator.
    async fn show(&mut self, found: &Found, cancel: &CancellationToken) -> Result<Option<i32>> {
        self.print(found)?;
        let answer = &found.answer;
        let (lost, unopened) = (
            found.count(GenerationProof::Opens),
            found.count(GenerationProof::Fails),
        );
        if answer.unlisted_total > answer.unlisted.len() as u64 {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "objects name {} key generations that are not known, more than the \
                     {ACCESS_UNLISTED_MAX} that one run tests; nothing was changed. Remove the \
                     bucket access of whoever stored them, delete the objects whose keys are on \
                     the 'unopened' lines, and repeat the command until this message is gone",
                    answer.unlisted_total
                ),
            });
        }
        if lost == 0 {
            return self.nothing_lost(unopened, cancel).await.map(Some);
        }
        self.advise(found);
        if self.options.dry_run {
            output::hint("Nothing was changed.");
            return Ok(Some(1));
        }
        match self.undecided(found).count() {
            0 => Ok(None),
            hosts => Err(Error::ConfigInvalid {
                reason: format!(
                    "say for each of the {hosts} hosts named above whether it had access, with \
                     --keep or --revoked; nothing was changed"
                ),
            }),
        }
    }

    fn print(&self, found: &Found) -> Result<()> {
        let answer = &found.answer;
        for generation in &answer.unlisted {
            output::line(describe_generation(generation))?;
        }
        let named: HashSet<&str> = answer.unlisted.iter().map(|g| g.example.as_str()).collect();
        for key in answer
            .unopened
            .iter()
            .filter(|key| !named.contains(key.as_str()))
        {
            output::line(format_args!("unopened key={key}"))?;
        }
        for key in &answer.unreadable {
            output::line(format_args!("unreadable key={key}"))?;
        }
        for writing in &answer.writings {
            output::line(describe_writing(writing, &self.command.nodes))?;
        }
        for writer in self.undecided(found) {
            let node = self.command.nodes.name(&writer.endpoint_id).unwrap_or("-");
            output::line(format_args!(
                "undecided writer={} node={node} records={} last={} key={}",
                writer.endpoint_id,
                writer.objects,
                utc(writer.last_stored_at),
                writer.example
            ))?;
        }
        for host in self.hosts(found) {
            let node = self.command.nodes.name(&host).unwrap_or("-");
            output::line(format_args!("host endpoint={host} node={node}"))?;
        }
        output::line(format_args!(
            "recover lost={} unopened={} unreadable={} writings={} hosts={} undecided={}",
            found.count(GenerationProof::Opens),
            found.count(GenerationProof::Fails),
            answer.unreadable_total,
            answer.writings_total,
            self.hosts(found).len(),
            self.undecided(found).count()
        ))
    }

    /// Hosts about whose records the operator has still to decide.
    fn undecided<'f>(&'f self, found: &'f Found) -> impl Iterator<Item = &'f UnprovenWriter> {
        let unproven = found.answer.unproven.iter();
        unproven.filter(|writer| !self.options.is_decided(&writer.endpoint_id))
    }

    /// Hosts that seem to have access, without those that had lost it.
    fn hosts(&self, found: &Found) -> Vec<IrohEndpointId> {
        let mut hosts = found.answer.hosts.clone();
        hosts.retain(|host| !self.options.is_removed(host));
        hosts
    }

    /// Say what the operator has to look at before agreeing.
    fn advise(&self, found: &Found) {
        let answer = &found.answer;
        if answer
            .unlisted
            .iter()
            .any(|g| g.proof == GenerationProof::Fails)
        {
            output::hint(
                "The unopened generations were never keys of this Space, or their objects are \
                 damaged. They are left as they are.",
            );
        }
        if answer.writings_total > answer.writings.len() as u64 {
            output::hint(format_args!(
                "Only {ACCESS_WRITINGS_MAX} of {} leases and shared roots are listed. The others \
                 cannot be read.",
                answer.writings_total
            ));
        }
        for writer in self.undecided(found) {
            self.ask_about(writer, &answer.writings);
        }
        output::hint(
            "If you remember that you had revoked a host, add --revoked ENDPOINT_ID@TIME for it, \
             whether it is named here or not: a revocation leaves no trace if nothing was stored \
             after it.",
        );
    }

    /// Ask the operator to decide about one host.
    fn ask_about(&self, writer: &UnprovenWriter, writings: &[StoredWriting]) {
        let endpoint = &writer.endpoint_id;
        let own = writings.iter().filter(|w| w.writer == Some(*endpoint));
        let mut late = own.filter_map(|w| Some((w, w.overtaken?)));
        let mut time = "TIME".to_owned();
        if let Some((writing, overtaken)) = late.next() {
            time = utc(overtaken.since);
            output::hint(format_args!(
                "{} was stored under older keys although newer ones were in use since {time}.",
                name_writing(writing)
            ));
        }
        output::hint(format_args!(
            "Nothing shows whether {} still had access when it stored '{}' at {}. If it had, add \
             --keep {endpoint}. If you had revoked it, add --revoked {endpoint}@{time} with the \
             time when you did, and what it stored later does not count.",
            self.command.nodes.describe(endpoint),
            writer.example,
            utc(writer.last_stored_at)
        ));
    }

    fn question(&self, found: &Found) -> String {
        let lost = found.count(GenerationProof::Opens);
        let noun = if lost == 1 {
            "generation"
        } else {
            "generations"
        };
        format!(
            "replace the lost access records of {lost} key {noun} of Space '{}'? Every host loses \
             access, and its edits that are not stored, until you attach it again. What hosts \
             have stored so far counts, except what those given with --revoked stored after \
             their time. Whom you had revoked is not known any more. Do this only if no host and \
             no other machine with the root key has the records any more.",
            self.name
        )
    }

    /// No generation is lost. A run that was interrupted may have left leases of ended members.
    async fn nothing_lost(&mut self, unopened: usize, cancel: &CancellationToken) -> Result<i32> {
        let query = Query {
            with_members: true,
            revoked: None,
        };
        let (_, reading) = self.command.owner.read(query, Some(cancel)).await?;
        output::line(format_args!(
            "no lost key generation of Space '{}' was found; nothing changed",
            self.name
        ))?;
        output::hint(format_args!(
            "An access record can be lost without a trace if nothing was stored after it. If a \
             host should not have access, run `{Kleya} space revoke --member` for it."
        ));
        for lease in &reading.leases {
            output::hint(format_args!(
                "a member without access holds workspace '{}'; run `{Kleya} space rotate-keys`, \
                 which releases it",
                lease.workspace
            ));
        }
        Ok(i32::from(unopened > 0 || !reading.leases.is_empty()))
    }

    /// Sign the record that replaces everything known and found, and store it.
    async fn publish(&mut self, found: &Found, cancel: &CancellationToken) -> Result<Attempt> {
        let lost = found.answer.proven();
        let recovery = AccessRecovery {
            found: &lost,
            removed: &self.options.removed,
        };
        let owner = &self.command.owner;
        let (id, master) = (owner.config.space_id, &owner.root.master_key);
        let reading = &found.answer.reading;
        let next = NextAccess::prepare_recovery(id, master, &found.heads, reading, recovery);
        let next = next.map_err(map_space_err)?;
        self.command.recovers(Recovered {
            generations: lost.len(),
            hosts: self.hosts(found),
            failing: found.failing(),
        });
        self.command
            .store(&found.heads, reading, next, cancel)
            .await
    }
}

/// Whether an answer keeps to the limits on its lists.
fn is_plausible(answer: &AccessFound) -> bool {
    let counted = |listed: usize, total: u64| listed as u64 <= total;
    answer.unlisted.len() <= ACCESS_UNLISTED_MAX
        && answer.writings.len() <= ACCESS_WRITINGS_MAX
        && counted(answer.unlisted.len(), answer.unlisted_total)
        && counted(answer.unopened.len(), answer.unopened_total)
        && counted(answer.unreadable.len(), answer.unreadable_total)
        && counted(answer.writings.len(), answer.writings_total)
}

fn describe_generation(generation: &UnlistedGeneration) -> String {
    let found = match generation.proof {
        GenerationProof::Opens => "lost",
        GenerationProof::Fails | GenerationProof::Untested => "unopened",
    };
    format!(
        "{found} generation={} objects={} first={} last={} key={}",
        generation.key_id,
        generation.objects,
        utc(generation.first_stored_at),
        utc(generation.last_stored_at),
        generation.example
    )
}

fn describe_writing(writing: &StoredWriting, nodes: &Nodes) -> String {
    let known = |value: Option<String>| value.unwrap_or_else(|| "-".to_owned());
    let result = writing.reason.map_or("passes", LeaseFailureReason::as_str);
    let what = match &writing.workspace {
        Some(workspace) => format!("lease workspace={workspace}"),
        None => "record".to_owned(),
    };
    let node = writing
        .writer
        .as_ref()
        .and_then(|writer| nodes.name(writer));
    let writer = if writing.by_owner {
        "owner".to_owned()
    } else {
        known(writing.writer.map(|writer| writer.to_string()))
    };
    format!(
        "{what} writer={writer} node={} stored={} epoch={} snapshot={} result={result} key={}",
        node.unwrap_or("-"),
        known(writing.stored_at.map(utc)),
        known(writing.epoch.map(|epoch| epoch.to_string())),
        known(writing.snapshot.map(|snapshot| snapshot.to_string())),
        writing.key
    )
}

fn name_writing(writing: &StoredWriting) -> String {
    match &writing.workspace {
        Some(workspace) => format!("The lease of workspace '{workspace}'"),
        None => format!("'{}'", writing.key),
    }
}
