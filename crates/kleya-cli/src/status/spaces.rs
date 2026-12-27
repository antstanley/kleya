//! What of a Space on a host needs attention.

use super::{
    advice::Place,
    list_names,
    report::{cut, HostStatus, ProblemKind, SpaceReport},
    show::duration,
};
use crate::space::utc;
use kleya_core::limits::{
    STATUS_BUCKET_SILENT_SECONDS, STATUS_END_SECONDS, STATUS_WORKSPACES_SHOWN,
};
use space_core::{
    limits::RECORD_TIME_SKEW_SECONDS,
    model::{
        DurabilityStatus, SharedPublicationState, SharedPublicationStatus, SpaceIpcResponse,
        SpaceName, UnpublishedArea, WorkspaceFlushState,
    },
};

/// The parts of a daemon's `Status` that are looked at.
#[derive(Debug, Clone, Default)]
pub(super) struct SpaceFacts {
    /// Whether the daemon runs. Without it there is only a store that was kept.
    pub(super) is_running: bool,
    pub(super) is_mounted: bool,
    pub(super) mountpoint: Option<String>,
    pub(super) is_retained: bool,
    /// Whether the record of a retained store says that it has nothing that is not stored.
    pub(super) is_flushed: Option<bool>,
    pub(super) durability: Option<DurabilityStatus>,
    /// Begin and end of the grant, in Unix seconds.
    pub(super) grant: Option<(u64, u64)>,
    pub(super) stuck_mount: Option<String>,
    pub(super) lost_writes: Option<String>,
}

impl SpaceFacts {
    /// Read the answer about `space`. An answer about another one says nothing about it.
    pub(super) fn read(space: &SpaceName, answer: SpaceIpcResponse) -> Result<Self, &'static str> {
        let SpaceIpcResponse::Status {
            space_name,
            mounted,
            mountpoint,
            store_retained,
            durability,
            grant,
            stuck_mount,
            lost_writes,
            ..
        } = answer
        else {
            return Err("its daemon has sent another answer than its status");
        };
        if space_name != *space {
            return Err("its daemon has answered for another Space");
        }
        Ok(Self {
            is_running: true,
            is_mounted: mounted,
            mountpoint,
            is_retained: store_retained,
            is_flushed: None,
            durability,
            grant: grant.map(|grant| (grant.issued_at, grant.expires_at)),
            stuck_mount,
            lost_writes,
        })
    }
}

/// Judges one Space for the report of its host.
pub(super) struct Judge<'a> {
    pub(super) host: &'a mut HostStatus,
    pub(super) space: &'a SpaceName,
    pub(super) place: Place<'a>,
    /// Clock of this host, which has signed the grants that it has given.
    pub(super) now: u64,
}

impl Judge<'_> {
    /// Add the Space to the report, with everything that needs attention.
    pub(super) fn judge(mut self, revision: Option<String>, facts: SpaceFacts) {
        let has_access = self.access(&facts);
        self.mount(&facts, has_access);
        if let Some(durability) = &facts.durability {
            self.edits(durability);
            if let Some((issued_at, _)) = facts.grant {
                self.bucket(&durability.shared, issued_at);
            }
        }
        self.kept_store(&facts);
        self.host.spaces.push(SpaceReport {
            running: Some(facts.is_running),
            mounted: Some(facts.is_mounted),
            expires_at: facts.grant.map(|(_, expires_at)| expires_at),
            store_retained: Some(facts.is_retained),
            durability: facts.durability,
            ..SpaceReport::new(self.space.clone(), revision)
        });
    }

    /// Whether the host has access, and for long enough.
    fn access(&mut self, facts: &SpaceFacts) -> bool {
        let renew = self.place.renew(self.space);
        let Some((issued_at, expires_at)) = facts.grant else {
            // Somebody may have stopped the daemon on purpose, and then only its edits matter.
            if facts.is_retained && facts.is_running {
                let text = format!("access has ended. To go on, {renew}");
                self.problem(ProblemKind::AccessEnds, &text);
            }
            return false;
        };
        if issued_at > self.now.saturating_add(RECORD_TIME_SKEW_SECONDS) {
            self.unknown(&format!(
                "when its access ends, because it was given at {}, and that is not over yet. A \
                 clock is wrong. 'date -u' shows that of this host",
                utc(issued_at)
            ));
            return true;
        }
        let left = expires_at.saturating_sub(self.now);
        if left == 0 {
            let text = format!("access has ended. To go on, {renew}");
            self.problem(ProblemKind::AccessEnds, &text);
            return false;
        }
        if left < STATUS_END_SECONDS {
            let text = format!("access ends in {}. Before that, {renew}", duration(left));
            self.problem(ProblemKind::AccessEnds, &text);
        }
        true
    }

    fn mount(&mut self, facts: &SpaceFacts, has_access: bool) {
        if let Some(stuck) = &facts.stuck_mount {
            let text = cut(stuck);
            self.problem(ProblemKind::Mount, &text);
        }
        // Without access it cannot be mounted, and that is said already.
        if has_access && facts.mountpoint.is_some() && !facts.is_mounted {
            let text = format!("it is not mounted. To mount it, {}", self.renew());
            self.problem(ProblemKind::Mount, &text);
        }
    }

    fn edits(&mut self, durability: &DurabilityStatus) {
        for state in [
            WorkspaceFlushState::Failing,
            WorkspaceFlushState::Paused,
            WorkspaceFlushState::Fenced,
            WorkspaceFlushState::Suspended,
        ] {
            self.workspaces(durability, state);
        }
        let shared = &durability.shared;
        if shared.state == SharedPublicationState::Failing {
            let text = format!(
                "changes of its shared data are not stored{}. kleya tries again by itself{}",
                because(shared.last_error.as_deref()),
                self.look("status")
            );
            self.problem(ProblemKind::Edits, &text);
        }
        if durability
            .unpublished_areas
            .contains(&UnpublishedArea::Quarantine)
        {
            let text = format!(
                "edits are in quarantine, because another host has taken their workspace. \
                 Restore or delete them{}",
                self.look("quarantine list")
            );
            self.problem(ProblemKind::Edits, &text);
        }
    }

    /// One line about all workspaces in `state`, which is one that needs attention.
    fn workspaces(&mut self, durability: &DurabilityStatus, state: WorkspaceFlushState) {
        let of_state = || durability.workspaces.iter().filter(|it| it.state == state);
        let names: Vec<String> = of_state().map(|it| it.workspace.to_string()).collect();
        if names.is_empty() {
            return;
        }
        let names = list_names(&names, STATUS_WORKSPACES_SHOWN);
        let error = because(of_state().find_map(|it| it.last_error.as_deref()));
        let look = self.look("status");
        let text = match state {
            WorkspaceFlushState::Failing => {
                format!("edits in {names} are not stored{error}. kleya tries again by itself{look}")
            }
            WorkspaceFlushState::Paused => format!(
                "{names} can only be read until the bucket answers{error}. Check the network of \
                 the host{look}"
            ),
            WorkspaceFlushState::Fenced => format!(
                "another host has taken {names}, which can only be read here now{error}{}",
                self.take_back()
            ),
            WorkspaceFlushState::Suspended => format!(
                "edits in {names} wait until the host has access again. For that, {}",
                self.renew()
            ),
            WorkspaceFlushState::Clean
            | WorkspaceFlushState::Pending
            | WorkspaceFlushState::Flushing => return,
        };
        self.problem(ProblemKind::Edits, &text);
    }

    /// Whether the host still hears from the bucket. It looks there every 30 s, and `state` of the
    /// shared data stays `clean` while it has nothing to store itself.
    fn bucket(&mut self, shared: &SharedPublicationStatus, issued_at: u64) {
        // Access that is new has not had the time.
        let since = shared.last_applied_at.unwrap_or(issued_at);
        if since > self.now.saturating_add(RECORD_TIME_SKEW_SECONDS) {
            self.unknown(&format!(
                "whether it reaches its bucket, because it says that it did at {}, and that is \
                 not over yet. A clock is wrong. 'date -u' shows that of this host",
                utc(since)
            ));
            return;
        }
        let silent = self.now.saturating_sub(since);
        if silent < STATUS_BUCKET_SILENT_SECONDS {
            return;
        }
        let what = format!(
            "nothing complete from its bucket since {} ({})",
            utc(since),
            duration(silent)
        );
        let Some(error) = shared.last_error.as_deref() else {
            // It may be busy with much data, or the machine has just woken up.
            if shared.state != SharedPublicationState::Publishing {
                self.unknown(&format!(
                    "{what}, and no reason is known{}",
                    self.look("status")
                ));
            }
            return;
        };
        let help = if self.place.node.is_none() {
            "Check the network, and renew a login to the store that has expired, for example with \
             'aws sso login'"
                .to_owned()
        } else {
            format!(
                "Check the network of the Node. If its credentials for the store have expired, {}",
                self.renew()
            )
        };
        let text = format!("{what}: {}. {help}", cut(error));
        self.problem(ProblemKind::Bucket, &text);
    }

    /// What a store has that no daemon can store at the moment.
    fn kept_store(&mut self, facts: &SpaceFacts) {
        if let Some(lost) = &facts.lost_writes {
            let text = format!("{}. Check the files that were written last", cut(lost));
            self.problem(ProblemKind::Edits, &text);
        }
        // With a key, the daemon has listed the edits themselves.
        let may_have_edits = facts.is_flushed != Some(true);
        if facts.is_retained && facts.durability.is_none() && may_have_edits {
            let text = format!(
                "its local store may have edits that are stored nowhere else. To store them, {}",
                self.renew()
            );
            self.problem(ProblemKind::Edits, &text);
        }
    }

    fn renew(&self) -> String {
        self.place.renew(self.space)
    }

    /// The command that shows more, as the end of a sentence.
    fn look(&self, what: &str) -> String {
        let command = self.place.space_command(what, self.space);
        command.map_or_else(String::new, |command| format!(". '{command}' shows more"))
    }

    fn take_back(&self) -> String {
        let command = self.place.space_command("ws attach", self.space);
        command.map_or_else(String::new, |command| {
            format!(". '{command} WORKSPACE --takeover' takes one back")
        })
    }

    fn problem(&mut self, kind: ProblemKind, text: &str) {
        self.host.space_problem(kind, self.space, text);
    }

    fn unknown(&mut self, text: &str) {
        self.host.space_unknown(self.space, text);
    }
}

fn because(error: Option<&str>) -> String {
    error.map_or_else(String::new, |error| format!(": {}", cut(error)))
}
