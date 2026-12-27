//! The second part of `kleya node revoke`: the access of the Node to the Spaces of this host.
//!
//! Nothing here changes what has become of the Node's own revocation, which is complete or has
//! failed by then.

use super::Limits;
use crate::{
    caller::Kleya,
    dispatch::{ask_within, Answer},
    envelope::{SpaceRevocation, SpaceRevocationOutcome as Outcome},
    output::{self, Results},
    space::{configured_spaces, find_node, Change, NodeAccess, NodeMember},
};
use kleya_core::{ParsedConfig, Result};
use kleya_ipc::HostBinding;
use space_core::model::{IrohEndpointId, SpaceName};
use std::future::Future;
use tokio_util::sync::CancellationToken;

const INTERRUPTED: &str = "interrupted";

/// What to do about the Spaces of a Node, whose own revocation is over.
pub(super) struct Offer<'a> {
    pub(super) cfg: &'a ParsedConfig,
    pub(super) node: &'a HostBinding,
    /// Whether the operator has agreed on the command line.
    pub(super) agreed: bool,
    pub(super) results: Results,
    pub(super) limits: Limits,
    pub(super) cancel: &'a CancellationToken,
}

/// What became of every Space.
pub(super) struct Report {
    /// `None` if the configured Spaces cannot be listed.
    pub(super) spaces: Option<Vec<SpaceRevocation>>,
    /// Whether the operator has agreed that the Node loses its access.
    agreed: bool,
    /// Whether every line of the result could be printed.
    pub(super) shown: Result<()>,
}

impl Report {
    /// Whether the operator wanted the Node's access ended and it may have some, or a step is
    /// left.
    pub(super) fn is_left(&self) -> bool {
        let is_settled = |space: &SpaceRevocation| {
            matches!(space.outcome, Outcome::Revoked | Outcome::NotListed)
        };
        let spaces = self.spaces.as_ref();
        self.agreed && !spaces.is_some_and(|spaces| spaces.iter().all(is_settled))
    }

    /// What the end of a change means for its Space.
    fn judge(&mut self, change: Result<Change>) -> (Outcome, Option<String>) {
        assert!(self.agreed);
        match change {
            Ok(Change::InForce { left, shown }) => {
                if self.shown.is_ok() {
                    self.shown = shown;
                }
                if left {
                    let steps = "the steps named above are left".to_owned();
                    (Outcome::StepsLeft, Some(steps))
                } else {
                    (Outcome::Revoked, None)
                }
            }
            Ok(Change::Interrupted) => (Outcome::NotRevoked, Some(INTERRUPTED.to_owned())),
            Ok(Change::Unclear(err)) => (Outcome::Unknown, Some(err.to_string())),
            Err(err) => (Outcome::NotRevoked, Some(err.to_string())),
        }
    }

    fn add(&mut self, node: &str, space: SpaceName, outcome: Outcome, reason: Option<String>) {
        let says_all = matches!(outcome, Outcome::Revoked | Outcome::NotListed);
        assert_eq!(reason.is_none(), says_all);
        let settled = SpaceRevocation {
            space,
            outcome,
            reason,
        };
        if let Some(hint) = describe(node, &settled) {
            output::hint(hint);
        }
        self.spaces.get_or_insert_default().push(settled);
    }
}

/// What the operator still has to know about a Space, with the command for it.
fn describe(node: &str, settled: &SpaceRevocation) -> Option<String> {
    let space = &settled.space;
    let reason = settled.reason.as_deref().unwrap_or_default();
    let said = match settled.outcome {
        Outcome::Revoked => return None,
        Outcome::StepsLeft => {
            format!("space '{space}': node '{node}' has no access any more, but {reason}; repeat")
        }
        Outcome::NotListed => format!(
            "space '{space}': node '{node}' is not listed as a member, and nothing was changed; \
             to end a grant that it may still hold, run"
        ),
        Outcome::Unchecked => format!(
            "space '{space}': whether node '{node}' has access is not known: {reason}; to end \
             it, run"
        ),
        Outcome::NotRevoked => format!(
            "space '{space}': node '{node}' was not revoked: {reason}; to end its access, run"
        ),
        Outcome::Unknown => format!(
            "space '{space}': whether node '{node}' has lost its access is not known: {reason}; \
             to end it, run"
        ),
    };
    Some(format!(
        "{said}: {Kleya} space revoke {space} --node {node}"
    ))
}

impl Offer<'_> {
    /// Find the Spaces in which the Node has access, and end it if the operator agrees.
    pub(super) async fn run(self) -> Report {
        let mut report = Report {
            spaces: Some(Vec::new()),
            agreed: self.agreed,
            shown: Ok(()),
        };
        let names = match configured_spaces() {
            Ok(names) => names,
            Err(err) => {
                let node = &self.node.host_id;
                output::hint(format_args!(
                    "the Spaces configured on this host cannot be listed: {err}; for each Space, \
                     run: {Kleya} space revoke <space> --node {node}"
                ));
                report.spaces = None;
                return report;
            }
        };
        let count = names.len();
        let members = self.search(names, &mut report).await;
        if !members.is_empty() {
            let refusal = self.refusal(&members, &mut report).await;
            self.revoke_each(members, refusal, &mut report).await;
        }
        let spaces = report.spaces.get_or_insert_default();
        assert_eq!(spaces.len(), count);
        spaces.sort_by(|a, b| a.space.cmp(&b.space));
        report
    }

    /// Look for the Node in each Space. Returns those in which it has access, and settles the
    /// others.
    async fn search(
        &self,
        names: Vec<SpaceName>,
        report: &mut Report,
    ) -> Vec<(SpaceName, Box<NodeMember>)> {
        let node = &self.node.host_id;
        if !names.is_empty() {
            let count = names.len();
            let noun = if count == 1 { "Space" } else { "Spaces" };
            output::hint(format_args!(
                "looking for node '{node}' in {count} {noun} configured on this host"
            ));
        }
        let endpoint = self.node.node_endpoint.as_ref();
        let endpoint = endpoint.and_then(|id| IrohEndpointId::from_hex(id.as_str()).ok());
        let mut members = Vec::new();
        for space in names {
            let found = match endpoint {
                Some(endpoint) => {
                    let limit = self.limits.check;
                    let search = find_node(self.cfg, &space, endpoint, self.cancel);
                    self.within(limit, search).await
                }
                None => Err("its endpoint is not known on this host".to_owned()),
            };
            match found {
                Ok(NodeAccess::Member(member)) => members.push((space, member)),
                Ok(NodeAccess::NotListed) => report.add(node, space, Outcome::NotListed, None),
                Err(reason) => report.add(node, space, Outcome::Unchecked, Some(reason)),
            }
        }
        members
    }

    /// Wait for `work` until it takes too long or the operator interrupts. An error says why
    /// there is no result.
    async fn within<T>(
        &self,
        limit: std::time::Duration,
        work: impl Future<Output = Result<T>>,
    ) -> std::result::Result<T, String> {
        let done = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return Err(INTERRUPTED.to_owned()),
            done = tokio::time::timeout(limit, work) => done,
        };
        match done {
            Ok(Ok(result)) => Ok(result),
            // A worker that Ctrl-C has ended first reports its own failure.
            Ok(Err(_)) if self.cancel.is_cancelled() => Err(INTERRUPTED.to_owned()),
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err(format!("no result within {} s", limit.as_secs())),
        }
    }

    /// Get the operator's yes unless it was given on the command line. Returns why there is
    /// none.
    async fn refusal(
        &self,
        members: &[(SpaceName, Box<NodeMember>)],
        report: &mut Report,
    ) -> Option<String> {
        if self.agreed {
            return None;
        }
        let names: Vec<&SpaceName> = members.iter().map(|(space, _)| space).collect();
        let question = question(self.node, &names);
        let refusal = match ask_within(&question, self.limits.answer, self.cancel).await {
            Ok(Answer::Yes) => {
                report.agreed = true;
                return None;
            }
            Ok(Answer::No) => "declined".to_owned(),
            Ok(Answer::Late) => format!("no answer within {} s", self.limits.answer.as_secs()),
            Ok(Answer::Cancelled) => INTERRUPTED.to_owned(),
            Ok(Answer::NotAsked) => "nobody could be asked".to_owned(),
            Err(err) => format!("the question could not be asked: {err}"),
        };
        Some(refusal)
    }

    /// End the Node's access to one Space after another. None of them stops the next.
    async fn revoke_each(
        &self,
        members: Vec<(SpaceName, Box<NodeMember>)>,
        refusal: Option<String>,
        report: &mut Report,
    ) {
        assert_eq!(report.agreed, refusal.is_none());
        let node = &self.node.host_id;
        for (space, member) in members {
            let interrupted = || self.cancel.is_cancelled().then(|| INTERRUPTED.to_owned());
            if let Some(reason) = refusal.clone().or_else(interrupted) {
                report.add(node, space, Outcome::NotRevoked, Some(reason));
                continue;
            }
            let limit = self.limits.change;
            // It reacts to an interruption itself: a change that is on its way is not given up.
            let change = member.revoke(self.cfg, self.results, limit, self.cancel);
            let (outcome, reason) = report.judge(change.await);
            report.add(node, space, outcome, reason);
        }
    }
}

fn question(node: &HostBinding, spaces: &[&SpaceName]) -> String {
    assert_ne!(spaces.len(), 0);
    let endpoint = node.node_endpoint.as_ref();
    let endpoint = endpoint.map_or("no endpoint", |id| id.as_str());
    let names: Vec<String> = spaces.iter().map(|space| format!("'{space}'")).collect();
    let (kind, keys) = if names.len() == 1 {
        ("Space", "its keys")
    } else {
        ("Spaces", "the keys of each")
    };
    format!(
        "node '{}' ({endpoint}) still has access to {kind} {}. End that and change {keys}? Edits \
         that the Node has not stored will not be accepted.",
        node.host_id,
        names.join(", ")
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn settled(outcome: Outcome, reason: Option<&str>) -> SpaceRevocation {
        SpaceRevocation {
            space: SpaceName::new("docs").unwrap(),
            outcome,
            reason: reason.map(str::to_owned),
        }
    }

    fn report(agreed: bool, outcomes: &[Outcome]) -> Report {
        let spaces = outcomes.iter().map(|outcome| settled(*outcome, None));
        Report {
            spaces: Some(spaces.collect()),
            agreed,
            shown: Ok(()),
        }
    }

    #[test]
    fn after_a_yes_everything_that_is_not_settled_is_left() {
        use Outcome::{NotListed, NotRevoked, Revoked, StepsLeft, Unchecked, Unknown};
        assert!(!report(true, &[]).is_left());
        assert!(!report(true, &[Revoked, NotListed]).is_left());
        for open in [StepsLeft, Unchecked, NotRevoked, Unknown] {
            assert!(report(true, &[Revoked, open]).is_left(), "{open:?}");
            assert!(!report(false, &[Revoked, open]).is_left(), "{open:?}");
        }
        let mut unlisted = report(true, &[]);
        unlisted.spaces = None;
        assert!(unlisted.is_left());
    }

    #[test]
    fn every_space_that_is_not_revoked_comes_with_the_command() {
        assert_eq!(describe("dev", &settled(Outcome::Revoked, None)), None);
        for (outcome, reason) in [
            (Outcome::StepsLeft, Some("why")),
            (Outcome::NotListed, None),
            (Outcome::Unchecked, Some("why")),
            (Outcome::NotRevoked, Some("why")),
            (Outcome::Unknown, Some("why")),
        ] {
            let said = describe("dev", &settled(outcome, reason)).unwrap();
            assert!(said.ends_with(": kleya space revoke docs --node dev"));
            assert_eq!(said.contains("why"), reason.is_some(), "{said}");
        }
    }
}
