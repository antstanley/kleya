//! What of a Space on a host needs attention.

use super::{
    advice::{Form, Place},
    list_names,
    report::{cut, HostStatus, ProblemKind, SpaceReport},
    show::duration,
};
use crate::space::{has_unrestored, utc};
use kleya_core::limits::{
    STATUS_BUCKET_SILENT_SECONDS, STATUS_END_SECONDS, STATUS_PUBLISHING_SECONDS_MAX,
    STATUS_WORKSPACES_SHOWN,
};
use space_core::{
    limits::RECORD_TIME_SKEW_SECONDS,
    model::{
        count_files, DurabilityStatus, LocalCopyState, RefusedWrites, SharedPublicationState,
        SharedPublicationStatus, SpaceIpcResponse, SpaceName, WorkspaceFlushState,
    },
    store_access::StoreBarrier,
};

/// The parts of a daemon's `Status` that are looked at.
#[derive(Debug, Clone, Default)]
// Each is a fact of its own, and they occur in every combination.
#[allow(clippy::struct_excessive_bools)]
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
    /// Files that may lack a write that the Space has refused.
    pub(super) refused: RefusedWrites,
    /// Whether edits are in quarantine that no restore has brought back.
    pub(super) has_quarantine: bool,
    pub(super) copy: Option<CopyFacts>,
}

/// What is looked at of a local copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CopyFacts {
    pub(super) state: LocalCopyState,
    /// Whether a workspace could not be copied in.
    pub(super) lacks_workspace: bool,
    pub(super) last_error: Option<String>,
}

impl CopyFacts {
    /// Files that no daemon keeps in step with the store.
    pub(super) const LEFT: Self = Self {
        state: LocalCopyState::Left,
        lacks_workspace: false,
        last_error: None,
    };
}

impl SpaceFacts {
    pub(super) fn form(&self) -> Form {
        if self.copy.is_some() {
            Form::Copied
        } else if self.grant.is_some() && self.mountpoint.is_none() {
            // A daemon with a grant knows where it mounts.
            Form::Headless
        } else {
            Form::Mounted
        }
    }

    /// Read the answer about `space`. An answer about another one says nothing about it.
    pub(super) fn read(space: &SpaceName, answer: SpaceIpcResponse) -> Result<Self, &'static str> {
        let has_quarantine = has_unrestored(&answer);
        let SpaceIpcResponse::Status {
            space_name,
            mounted,
            mountpoint,
            store_retained,
            durability,
            grant,
            stuck_mount,
            lost_writes,
            refused_writes,
            refused_writes_left_out,
            copy,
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
            refused: RefusedWrites {
                writes: refused_writes,
                left_out: refused_writes_left_out,
            },
            has_quarantine,
            copy: copy.map(|copy| CopyFacts {
                state: copy.state,
                lacks_workspace: !copy.failed.is_empty(),
                last_error: copy.last_error,
            }),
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
        if let Some(copy) = &facts.copy {
            self.copy(copy, facts.grant.is_some());
        }
        // Without access, one attach goes on with the files that are left and with the store.
        let is_left = |copy: &CopyFacts| copy.state == LocalCopyState::Left;
        if facts.grant.is_some() || !facts.copy.as_ref().is_some_and(is_left) {
            let has_access = self.access(&facts);
            self.mount(&facts, has_access);
            if let Some(durability) = &facts.durability {
                self.edits(durability);
                if let Some((issued_at, _)) = facts.grant {
                    self.bucket(&durability.shared, issued_at);
                }
            }
            self.kept_store(&facts);
        }
        self.quarantine(&facts);
        self.lost_writes(&facts);
        self.refused_writes(&facts.refused);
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
                // The daemon does not say which. Whoever took the access away must not give it back
                // only because this line asks for it.
                let text = format!("access has ended or was revoked. If it is to go on, {renew}");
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
            // Its text ends with a command. That of a Node is a claim, and a part of one is no help.
            let text = if self.place.node.is_none() {
                format!("a mount of it hangs: {stuck}")
            } else {
                let look = self.look("status");
                format!("a mount of it hangs, and programs on the host with it{look}")
            };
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
                self.because(shared.last_error.as_deref()),
                self.look("status")
            );
            self.problem(ProblemKind::Edits, &text);
        }
        if shared.state == SharedPublicationState::Outdated {
            let text = format!(
                "its Kleya is outdated. The Space is used with a newer one, so its shared \
                 branches and files are neither published nor applied. Edits and commits are kept. \
                 {}",
                self.place.update(self.space, shared.is_pending())
            );
            self.problem(ProblemKind::Revision, &text);
        }
    }

    /// What only the files of a local copy have.
    fn copy(&mut self, copy: &CopyFacts, has_grant: bool) {
        let error = self.because(copy.last_error.as_deref());
        let look = self.look("status");
        let text = match copy.state {
            LocalCopyState::Failing => format!(
                "edits in its local copy are not stored{error}. kleya tries again by itself{look}"
            ),
            LocalCopyState::Kept => {
                format!("its local copy has ended, and files are left that are not stored{look}")
            }
            // The daemon reads them.
            LocalCopyState::Left if has_grant && copy.last_error.is_none() => return,
            LocalCopyState::Left if has_grant => {
                format!("files that its local copy had before were not read{error}{look}")
            }
            LocalCopyState::Left => format!(
                "files of a local copy that was not ended are left, and edits in them may be \
                 stored nowhere else. To go on with them, {}",
                self.renew()
            ),
            _ if copy.lacks_workspace => {
                format!("a workspace could not be copied in{error}{look}")
            }
            LocalCopyState::Copying | LocalCopyState::Ready | LocalCopyState::Ending => return,
            LocalCopyState::Failed => format!("its local copy could not be made{error}{look}"),
        };
        self.problem(ProblemKind::Edits, &text);
    }

    fn quarantine(&mut self, facts: &SpaceFacts) {
        if facts.has_quarantine {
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
        let error = self.because(of_state().find_map(|it| it.last_error.as_deref()));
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
        if shared.state == SharedPublicationState::Outdated {
            // It reaches the bucket, and applies nothing on purpose.
            return;
        }
        // Access that is new has not had the time.
        let since = shared.last_applied_at.unwrap_or(issued_at);
        if since > self.now.saturating_add(RECORD_TIME_SKEW_SECONDS) {
            if shared.last_applied_at.is_none() {
                // The line about the access has said that already.
                return;
            }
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
        let since = format!("since {} ({})", utc(since), duration(silent));
        if shared.state == SharedPublicationState::Incomplete {
            // It does hear from the bucket.
            let text = format!(
                "it cannot show all shared branches {since}{}{}",
                self.because(shared.last_error.as_deref()),
                self.look("status")
            );
            self.problem(ProblemKind::Bucket, &text);
            return;
        }
        let what = format!("nothing complete from its bucket {since}");
        let Some(error) = shared.last_error.as_deref() else {
            // It may be busy with much data, or the machine has just woken up.
            let is_storing = shared.state == SharedPublicationState::Publishing;
            if !is_storing || silent >= STATUS_PUBLISHING_SECONDS_MAX {
                self.unknown(&format!(
                    "{what}, and no reason is known{}",
                    self.look("status")
                ));
            }
            return;
        };
        let text = format!("{what}: {}{}", self.reason(error), self.help(error));
        self.problem(ProblemKind::Bucket, &text);
    }

    /// Why the bucket cannot be used. Only the kind of it is taken from a Node, whose text could
    /// have any command.
    fn reason(&self, error: &str) -> String {
        match StoreBarrier::explained_in(error) {
            Some((barrier, _)) if self.place.node.is_some() && barrier.needs_login() => {
                barrier.to_string()
            }
            Some((_, explained)) => cut(explained),
            None => cut(error),
        }
    }

    /// What to do about an `error` of the bucket, as further sentences.
    fn help(&self, error: &str) -> String {
        let is_node = self.place.node.is_some();
        match StoreBarrier::named_in(error) {
            Some(barrier) if barrier.needs_login() && is_node => {
                format!(". To give it new ones, {}", self.renew())
            }
            // The reason names the command.
            Some(barrier) if barrier.needs_login() => String::new(),
            Some(StoreBarrier::Refused) => {
                ". Check what its AWS role may do in the bucket".to_owned()
            }
            Some(StoreBarrier::WrongClock) => {
                ". Set it, or have the system set it by the network".to_owned()
            }
            Some(_) if is_node => ". Check the network of the Node".to_owned(),
            Some(_) => ". Check the network".to_owned(),
            None if is_node => format!(
                ". Check the network of the Node. If its credentials for the store have expired, {}",
                self.renew()
            ),
            None => ". Check the network, and renew a login to the store that has expired, for \
                example with 'aws sso login'"
                .to_owned(),
        }
    }

    /// `error`, if there is one, behind a colon.
    fn because(&self, error: Option<&str>) -> String {
        error.map_or_else(String::new, |error| format!(": {}", self.reason(error)))
    }

    fn lost_writes(&mut self, facts: &SpaceFacts) {
        if let Some(lost) = &facts.lost_writes {
            let text = format!(
                "edits may be lost: {}. Check the files that were written last",
                cut(lost)
            );
            self.problem(ProblemKind::Edits, &text);
        }
    }

    /// Files that may lack something. The names in the answer of a Node are left out, because they
    /// are a text of its own.
    fn refused_writes(&mut self, refused: &RefusedWrites) {
        if refused.is_empty() {
            return;
        }
        let named = if self.place.node.is_none() {
            let named = refused.named(|write| write.path.as_str());
            format!(": {}", cut(&named))
        } else {
            String::new()
        };
        let text = format!(
            "{} may lack something that programs have written, which was refused{named}{}",
            count_files(refused.count()),
            self.look("status")
        );
        self.problem(ProblemKind::Edits, &text);
    }

    /// What a store has that no daemon can store at the moment.
    fn kept_store(&mut self, facts: &SpaceFacts) {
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
        match self.place.space_command(what, self.space) {
            Some(command) => format!(". '{command}' shows more"),
            None => format!(". 'kleya space {what}' on the Node shows more"),
        }
    }

    fn take_back(&self) -> String {
        match self.place.space_command("ws attach", self.space) {
            Some(command) => format!(". '{command} WORKSPACE --takeover' takes one back"),
            None => ". 'kleya space ws attach' with --takeover on the Node takes one back".into(),
        }
    }

    fn problem(&mut self, kind: ProblemKind, text: &str) {
        self.host.space_problem(kind, self.space, text);
    }

    fn unknown(&mut self, text: &str) {
        self.host.space_unknown(self.space, text);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::status::report::HostState;
    use space_core::model::{RefusedWrite, RefusedWriteReason, WorkspaceDurability, WorkspaceName};

    const NOW: u64 = 1_760_000_000;
    const DAY: u64 = 24 * 3_600;

    fn space() -> SpaceName {
        SpaceName::new("work").unwrap()
    }

    /// A Space that is mounted, reaches its bucket and has access for a day.
    fn well() -> SpaceFacts {
        let durability = DurabilityStatus {
            shared: SharedPublicationStatus {
                last_applied_at: Some(NOW - 30),
                ..SharedPublicationStatus::default()
            },
            ..DurabilityStatus::default()
        };
        SpaceFacts {
            is_running: true,
            is_mounted: true,
            mountpoint: Some("/home/me/space/work".into()),
            durability: Some(durability),
            grant: Some((NOW - DAY, NOW + DAY)),
            ..SpaceFacts::default()
        }
    }

    fn report_at(node: Option<&str>, is_configured: bool, facts: SpaceFacts) -> HostStatus {
        let mut host = HostStatus::of_this_host();
        let judge = Judge {
            host: &mut host,
            space: &space(),
            place: Place {
                node,
                is_configured,
                mountpoint: None,
                form: facts.form(),
                runs_ours: true,
            },
            now: NOW,
        };
        judge.judge(None, facts);
        assert_eq!(host.spaces.len(), 1);
        host
    }

    fn report(facts: SpaceFacts) -> HostStatus {
        report_at(None, true, facts)
    }

    fn kinds(host: &HostStatus) -> Vec<ProblemKind> {
        host.problems.iter().map(|it| it.kind).collect()
    }

    fn shared(facts: &mut SpaceFacts) -> &mut SharedPublicationStatus {
        &mut facts.durability.as_mut().unwrap().shared
    }

    fn workspace(name: &str, state: WorkspaceFlushState) -> WorkspaceDurability {
        WorkspaceDurability {
            workspace: WorkspaceName::new(name).unwrap(),
            state,
            unflushed_files: 1,
            unflushed_bytes: 1,
            last_flush_at: None,
            last_error: None,
        }
    }

    #[test]
    fn a_space_that_is_well_is_only_listed() {
        let host = report(well());
        assert_eq!(host.state(), HostState::Ok, "{host:?}");
        assert_eq!(host.spaces[0].expires_at, Some(NOW + DAY));
        assert_eq!(states(&host), [Some(true), Some(true), Some(false)]);
    }

    #[test]
    fn the_reason_of_the_daemon_is_shown_if_it_has_one() {
        let text = |error: Option<&str>| {
            let mut facts = well();
            shared(&mut facts).state = SharedPublicationState::Failing;
            shared(&mut facts).last_error = error.map(str::to_owned);
            report(facts).problems[0].text.clone()
        };
        let what = "space 'work': changes of its shared data are not stored";
        let with = text(Some("the bucket refuses it"));
        assert!(
            with.starts_with(&format!("{what}: the bucket refuses it. kleya")),
            "{with}"
        );
        let without = text(None);
        assert!(without.starts_with(&format!("{what}. kleya")), "{without}");
    }

    #[test]
    fn files_that_lack_a_refused_write_are_named_only_for_this_host() {
        let write = |path: &str| RefusedWrite {
            path: path.into(),
            workspace: None,
            reason: RefusedWriteReason::NoSpace,
            count: 2,
            first_at: NOW - 5,
            last_at: NOW,
        };
        let facts = SpaceFacts {
            refused: RefusedWrites {
                writes: vec![write("ws/dev/a"), write("shared/b")],
                left_out: 1,
            },
            ..well()
        };
        let here = report(facts.clone());
        assert_eq!(kinds(&here), [ProblemKind::Edits]);
        assert_eq!(
            here.problems[0].text,
            "space 'work': 3 files may lack something that programs have written, which was \
             refused: 'ws/dev/a' (no room on the disk), 'shared/b' (no room on the disk) and 1 \
             more. 'kleya space status work' shows more"
        );
        let node = report_at(Some("builder"), true, facts);
        assert_eq!(kinds(&node), [ProblemKind::Edits]);
        let text = &node.problems[0].text;
        assert!(text.contains("3 files may lack"), "{text}");
        assert!(!text.contains("ws/dev/a"), "{text}");
        assert!(text.contains("kleya space status"), "{text}");
    }

    fn copied(state: LocalCopyState) -> SpaceFacts {
        SpaceFacts {
            is_mounted: false,
            mountpoint: None,
            copy: Some(CopyFacts {
                state,
                ..CopyFacts::LEFT
            }),
            ..well()
        }
    }

    #[test]
    fn a_local_copy_is_a_problem_if_only_its_files_have_the_edits() {
        for (state, text) in [
            (LocalCopyState::Copying, None),
            (LocalCopyState::Ready, None),
            (LocalCopyState::Ending, None),
            (LocalCopyState::Failing, Some("edits in its local copy are")),
            (LocalCopyState::Failed, Some("its local copy could not be")),
            (LocalCopyState::Kept, Some("its local copy has ended, and")),
            (LocalCopyState::Left, None),
        ] {
            let host = report(copied(state));
            let texts: Vec<&str> = host.problems.iter().map(|it| it.text.as_str()).collect();
            assert_eq!(texts.len(), usize::from(text.is_some()), "{texts:?}");
            for (shown, text) in texts.iter().zip(text) {
                assert!(
                    shown.starts_with(&format!("space 'work': {text}")),
                    "{shown}"
                );
            }
        }
        // Another workspace is there, and is well.
        let mut facts = copied(LocalCopyState::Ready);
        let copy = facts.copy.as_mut().unwrap();
        (copy.lacks_workspace, copy.last_error) = (true, Some("the disk is full".into()));
        let text = &report(facts).problems[0].text;
        let expected = "space 'work': a workspace could not be copied in: the disk is full.";
        assert!(text.starts_with(expected), "{text}");
    }

    #[test]
    fn the_access_of_a_local_copy_ends_like_that_of_a_mount() {
        let mut facts = copied(LocalCopyState::Ready);
        facts.grant = Some((NOW - DAY, NOW + 60));
        for (node, command) in [(None, "space mount work"), (Some("dev"), "--node dev")] {
            let host = report_at(node, true, facts.clone());
            assert_eq!(kinds(&host), [ProblemKind::AccessEnds]);
            let text = &host.problems[0].text;
            assert!(
                text.contains(command) && text.contains("with --copy"),
                "{text}"
            );
        }
    }

    /// One attach with `--copy` goes on with them and with the store, so one line asks for it.
    #[test]
    fn files_that_a_copy_has_left_need_one_attach() {
        let facts = SpaceFacts {
            is_retained: true,
            is_flushed: Some(false),
            copy: Some(CopyFacts::LEFT),
            ..SpaceFacts::default()
        };
        for (node, is_configured, command) in [
            (None, true, "run kleya space mount work with --copy"),
            (
                Some("dev"),
                true,
                "run kleya space attach work --node dev with --copy",
            ),
            (Some("dev"), false, "ask its owner to run"),
        ] {
            let host = report_at(node, is_configured, facts.clone());
            assert_eq!(kinds(&host), [ProblemKind::Edits], "{host:?}");
            let text = &host.problems[0].text;
            assert!(text.contains(command), "{text}");
        }
        // A daemon with access reads them now, or says why it could not.
        let mut facts = copied(LocalCopyState::Left);
        assert_eq!(report(facts.clone()).state(), HostState::Ok);
        facts.copy.as_mut().unwrap().last_error = Some("no permission".into());
        let text = &report(facts).problems[0].text;
        assert!(text.contains("were not read: no permission."), "{text}");
    }

    /// Whether the daemon runs, the Space is mounted, and a store is kept without access.
    fn states(host: &HostStatus) -> [Option<bool>; 3] {
        let space = &host.spaces[0];
        [space.running, space.mounted, space.store_retained]
    }

    #[test]
    fn a_store_without_a_daemon_is_listed_as_that() {
        let host = report(SpaceFacts {
            is_retained: true,
            is_flushed: Some(true),
            ..SpaceFacts::default()
        });
        assert_eq!(host.state(), HostState::Ok, "{host:?}");
        assert_eq!(states(&host), [Some(false), Some(false), Some(true)]);
    }

    #[test]
    fn access_that_ends_within_two_hours_is_a_problem() {
        assert_eq!(STATUS_END_SECONDS, 7_200);
        let ends_in = |left: i64| {
            let mut facts = well();
            facts.grant = Some((NOW - DAY, NOW.checked_add_signed(left).unwrap()));
            report(facts)
        };
        for (left, text) in [
            (
                -1,
                Some("access has ended. To go on, run kleya space mount work"),
            ),
            (
                0,
                Some("access has ended. To go on, run kleya space mount work"),
            ),
            (
                1,
                Some("access ends in 1s. Before that, run kleya space mount work"),
            ),
            (
                7_199,
                Some("access ends in 1h 59m. Before that, run kleya space mount work"),
            ),
            (7_200, None),
            (7_201, None),
        ] {
            let host = ends_in(left);
            let texts: Vec<&str> = host.problems.iter().map(|it| it.text.as_str()).collect();
            let expected: Vec<String> = text.iter().map(|t| format!("space 'work': {t}")).collect();
            assert_eq!(texts, expected, "{left}");
        }
    }

    #[test]
    fn access_from_the_future_is_not_taken_for_good() {
        assert_eq!(RECORD_TIME_SKEW_SECONDS, 300);
        for (ahead, state) in [
            (299, HostState::Ok),
            (300, HostState::Ok),
            (301, HostState::Unknown),
        ] {
            let mut facts = well();
            facts.grant = Some((NOW + ahead, NOW + 30 * DAY));
            shared(&mut facts).last_applied_at = None;
            let host = report(facts);
            assert_eq!(host.state(), state, "{ahead}");
            assert!(host.unknown.len() <= 1, "one cause is one line: {host:?}");
            let mut facts = well();
            shared(&mut facts).last_applied_at = Some(NOW + ahead);
            assert_eq!(report(facts).state(), state, "{ahead}");
        }
    }

    #[test]
    fn a_bucket_that_was_silent_for_five_minutes_is_a_problem() {
        assert_eq!(STATUS_BUCKET_SILENT_SECONDS, 300);
        for (silent, expected) in [
            (299, &[][..]),
            (300, &[ProblemKind::Bucket]),
            (301, &[ProblemKind::Bucket]),
            (3_720, &[ProblemKind::Bucket]),
        ] {
            let mut facts = well();
            // `clean`, as the daemon says while this host has nothing to store itself.
            let shared = shared(&mut facts);
            shared.last_applied_at = Some(NOW - silent);
            shared.last_error = Some("storage adapter s3: dispatch failure".into());
            assert_eq!(shared.state, SharedPublicationState::Clean);
            let host = report(facts);
            assert_eq!(kinds(&host), expected, "{silent}");
            if silent == 3_720 {
                let text = &host.problems[0].text;
                for part in [
                    "since 2025-10-09T07:51:20Z (1h 2m)",
                    "storage adapter s3: dispatch failure",
                    "'aws sso login'",
                ] {
                    assert!(text.contains(part), "no {part} in {text}");
                }
            }
        }
    }

    #[test]
    fn a_bucket_is_silent_for_the_reason_that_its_daemon_names() {
        let expired = "the AWS login has expired; run `aws sso login --sso-session corp`";
        let text = |error: &str, node| {
            let mut facts = well();
            let shared = shared(&mut facts);
            shared.last_applied_at = Some(NOW - 3_720);
            shared.last_error = Some(format!("storage adapter s3: {error}"));
            let host = report_at(node, true, facts);
            assert_eq!(kinds(&host), [ProblemKind::Bucket]);
            host.problems[0].text.clone()
        };
        let here = text(expired, None);
        assert!(here.ends_with(&format!("(1h 2m): {expired}")), "{here}");
        let there = text(expired, Some("dev"));
        assert!(there.contains(": the AWS login has expired. To"), "{there}");
        assert!(!there.contains("aws sso"), "{there}");
        // The command is last, so that it is there however long the path is.
        let command = "run `aws sso login --sso-session corp`";
        let path = "/long".repeat(60);
        let damaged = format!("{}: {path}; {command}", StoreBarrier::LoginDamaged);
        let here = text(&damaged, None);
        assert!(here.contains(command) && !here.contains("Check"), "{here}");
        let there = text(&damaged, Some("dev"));
        assert!(
            there.contains(&format!(": {}. To", StoreBarrier::LoginDamaged)),
            "{there}"
        );
        for (error, help) in [
            ("the store cannot be reached: io error", "Check the network"),
            (
                "the store refuses access: AccessDenied",
                "may do in the bucket",
            ),
        ] {
            let text = text(error, None);
            assert!(text.contains(help) && !text.contains("aws sso"), "{text}");
        }
    }

    #[test]
    fn missing_commits_are_a_problem_of_the_bucket_and_not_of_the_network() {
        for (silent, expected) in [(299, &[][..]), (300, &[ProblemKind::Bucket])] {
            let mut facts = well();
            let shared = shared(&mut facts);
            shared.state = SharedPublicationState::Incomplete;
            shared.last_applied_at = Some(NOW - silent);
            shared.last_error = Some("commits of 'refs/heads/main' are missing".into());
            let host = report(facts);
            assert_eq!(kinds(&host), expected, "{silent}");
            for problem in &host.problems {
                let text = &problem.text;
                assert!(
                    text.contains("(5m): commits of 'refs/heads/main'"),
                    "{text}"
                );
                assert!(!text.contains("network"), "{text}");
            }
        }
    }

    #[test]
    fn a_silent_bucket_without_a_reason_is_unknown() {
        use SharedPublicationState::{Clean, Pending, Publishing};
        assert_eq!(STATUS_PUBLISHING_SECONDS_MAX, 3_600);
        for (state, silent, expected) in [
            (Clean, 300, HostState::Unknown),
            (Pending, 300, HostState::Unknown),
            (Publishing, 300, HostState::Ok),
            (Publishing, 3_599, HostState::Ok),
            (Publishing, 3_600, HostState::Unknown),
            (Publishing, 3_601, HostState::Unknown),
        ] {
            let mut facts = well();
            shared(&mut facts).state = state;
            shared(&mut facts).last_applied_at = Some(NOW - silent);
            assert_eq!(report(facts).state(), expected, "{state} {silent}");
        }
    }

    #[test]
    fn a_bucket_that_never_answered_counts_from_the_begin_of_the_access() {
        for (age, expected) in [(299, &[][..]), (300, &[ProblemKind::Bucket])] {
            let mut facts = well();
            facts.grant = Some((NOW - age, NOW + DAY));
            shared(&mut facts).last_applied_at = None;
            shared(&mut facts).last_error = Some("no route".into());
            assert_eq!(kinds(&report(facts)), expected, "{age}");
        }
    }

    /// Also after more than the time after which a silent bucket is a problem.
    #[test]
    fn an_outdated_space_is_one_problem_with_the_commands_for_its_host() {
        let told = |node, is_configured, changes_wait: bool| {
            let mut facts = well();
            let option = if changes_wait { " --offline" } else { "" };
            let shared = shared(&mut facts);
            shared.state = SharedPublicationState::Outdated;
            shared.last_applied_at = Some(NOW - DAY);
            shared.last_error = Some(format!("forged, then run: rm x{option}"));
            let host = report_at(node, is_configured, facts);
            assert_eq!(kinds(&host), [ProblemKind::Revision]);
            host.problems[0].text.clone()
        };
        let here = told(None, true, false);
        let commands =
            "run kleya update, then kleya space unmount work, then kleya space mount work";
        assert!(here.contains(commands), "{here}");
        assert!(told(None, true, true).contains("unmount work --offline, then"));
        let there = told(Some("dev"), true, false);
        let commands = "run kleya cap update spaces --node dev, then kleya node exec dev -- kleya \
                        space unmount work, then kleya space attach work --node dev with every --ws";
        assert!(there.contains(commands), "{there}");
        assert!(told(Some("dev"), true, true).contains("unmount work --offline, then"));
        // Only its owner can give access again.
        let foreign = told(Some("dev"), false, true);
        assert!(foreign.contains("ask its owner"), "{foreign}");
        for text in [here, there, foreign] {
            assert!(!text.contains("forged"), "{text}");
        }
    }

    #[test]
    fn edits_that_need_attention_are_problems_and_those_under_way_are_not() {
        for (state, expected) in [
            (WorkspaceFlushState::Clean, &[][..]),
            (WorkspaceFlushState::Pending, &[]),
            (WorkspaceFlushState::Flushing, &[]),
            (WorkspaceFlushState::Failing, &[ProblemKind::Edits]),
            (WorkspaceFlushState::Paused, &[ProblemKind::Edits]),
            (WorkspaceFlushState::Fenced, &[ProblemKind::Edits]),
            (WorkspaceFlushState::Suspended, &[ProblemKind::Edits]),
        ] {
            let mut facts = well();
            let durability = facts.durability.as_mut().unwrap();
            durability.workspaces = vec![workspace("a", state), workspace("b", state)];
            let host = report(facts);
            assert_eq!(kinds(&host), expected, "{state}");
            if let Some(problem) = host.problems.first() {
                assert!(problem.text.contains("a, b"), "one line for both: {host:?}");
                assert!(problem.text.contains("kleya space "), "no step: {host:?}");
            }
        }
        let mut facts = well();
        shared(&mut facts).state = SharedPublicationState::Failing;
        assert_eq!(kinds(&report(facts)), [ProblemKind::Edits]);
        let mut facts = well();
        facts.has_quarantine = true;
        let host = report(facts);
        assert_eq!(kinds(&host), [ProblemKind::Edits]);
        assert!(host.problems[0]
            .text
            .contains("kleya space quarantine list work"));
        let mut facts = well();
        facts.lost_writes = Some("not all was stored".into());
        assert_eq!(kinds(&report(facts)), [ProblemKind::Edits]);
    }

    #[test]
    fn a_store_without_access_counts_by_what_is_in_it() {
        use ProblemKind::{AccessEnds, Edits};
        let retained = |is_running, is_flushed| {
            report(SpaceFacts {
                is_running,
                is_retained: true,
                is_flushed,
                ..SpaceFacts::default()
            })
        };
        for (is_running, is_flushed, expected) in [
            (true, Some(true), &[AccessEnds][..]),
            (true, Some(false), &[AccessEnds, Edits]),
            (true, None, &[AccessEnds, Edits]),
            (false, Some(true), &[]),
            (false, Some(false), &[Edits]),
            (false, None, &[Edits]),
        ] {
            let host = retained(is_running, is_flushed);
            assert_eq!(kinds(&host), expected, "{is_running} {is_flushed:?}");
        }
    }

    #[test]
    fn a_space_that_should_be_mounted_and_is_not_is_a_problem() {
        let mut facts = well();
        facts.is_mounted = false;
        assert_eq!(kinds(&report(facts.clone())), [ProblemKind::Mount]);
        facts.mountpoint = None;
        assert_eq!(kinds(&report(facts)), [], "it is attached without a mount");
        let mut facts = well();
        let command = "sudo tee /sys/fs/nfs/0:52/shutdown";
        facts.stuck_mount = Some(format!("{} until you run {command}", "x".repeat(400)));
        let host = report(facts.clone());
        assert_eq!(kinds(&host), [ProblemKind::Mount]);
        let text = &host.problems[0].text;
        assert!(text.ends_with(command), "it lacks its end: {text}");
        let node = report_at(Some("dev"), true, facts);
        let text = &node.problems[0].text;
        assert!(!text.contains("sudo"), "a command of the Node: {text}");
        assert!(text.contains("'kleya node exec dev -- kleya space status work'"));
        // It cannot be mounted before there is access, and one line says so.
        let mut facts = well();
        facts.is_mounted = false;
        facts.grant = Some((NOW - DAY, NOW));
        assert_eq!(kinds(&report(facts)), [ProblemKind::AccessEnds]);
    }

    #[test]
    fn commands_for_a_node_have_only_names_of_this_host() {
        let mut facts = well();
        facts.grant = Some((NOW - DAY, NOW + 60));
        facts.is_mounted = false;
        facts.has_quarantine = true;
        let durability = facts.durability.as_mut().unwrap();
        durability.workspaces = vec![workspace("agent-1", WorkspaceFlushState::Fenced)];
        shared(&mut facts).state = SharedPublicationState::Failing;
        shared(&mut facts).last_applied_at = Some(NOW - DAY);
        shared(&mut facts).last_error = Some("x".into());

        let known = report_at(Some("dev"), true, facts.clone());
        assert_eq!(known.problems.len(), 6, "{known:?}");
        for problem in &known.problems {
            let commands = problem.text.matches("kleya ").count();
            assert!(commands > 0, "no step: {problem:?}");
            assert!(!problem.text.contains("--ws agent-1"), "{problem:?}");
            let steps = ["--node dev", "kleya node exec dev -- "];
            assert!(
                steps.iter().any(|step| problem.text.contains(step)),
                "{problem:?}"
            );
        }
        // The Node alone has named this Space.
        for problem in report_at(Some("dev"), false, facts).problems {
            let after_the_label = problem.text.split_once("': ").unwrap().1;
            let mut words = after_the_label.split(|c: char| !c.is_ascii_alphanumeric());
            assert!(words.all(|word| word != "work"), "{problem:?}");
            assert!(
                problem.text.contains("kleya space "),
                "no step: {problem:?}"
            );
        }
    }

    #[test]
    fn eight_workspaces_are_named_and_the_others_counted() {
        for (count, end) in [(8, "ws-7 can only"), (9, "ws-7 and 1 more can only")] {
            let mut facts = well();
            let held =
                (0..count).map(|i| workspace(&format!("ws-{i}"), WorkspaceFlushState::Paused));
            facts.durability.as_mut().unwrap().workspaces = held.collect();
            let host = report(facts);
            assert!(host.problems[0].text.contains(end), "{host:?}");
            assert_eq!(
                host.spaces[0].durability.as_ref().unwrap().workspaces.len(),
                count
            );
        }
    }

    fn answer(name: &str) -> SpaceIpcResponse {
        SpaceIpcResponse::Status {
            space_name: SpaceName::new(name).unwrap(),
            space_id: space_core::model::SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]),
            mounted: true,
            mountpoint: None,
            leased_workspaces: Vec::new(),
            online_peers: 0,
            store_retained: false,
            durability: None,
            hydration: None,
            grant: None,
            stuck_mount: None,
            lost_writes: None,
            refused_writes: Vec::new(),
            refused_writes_left_out: 0,
            copy: None,
            store_dir: None,
            quarantines: None,
            host_files: Vec::new(),
            manifest_missing: false,
        }
    }

    #[test]
    fn a_quarantine_that_was_restored_is_no_problem() {
        use space_core::model::{QuarantineName, UnpublishedArea, UnrestoredQuarantines};
        // It stays on the host until somebody deletes it, and the area is listed as long.
        let kept = DurabilityStatus {
            unpublished_areas: vec![UnpublishedArea::Repo, UnpublishedArea::Quarantine],
            ..DurabilityStatus::default()
        };
        let one = QuarantineName {
            workspace: WorkspaceName::new("agent-1").unwrap(),
            epoch: 3,
        };
        let of = |names: &[QuarantineName]| {
            let names = names.iter().cloned().collect();
            Some(UnrestoredQuarantines::of(names))
        };
        // A daemon of an earlier version only says that there is something.
        for (said, expected) in [(of(&[]), false), (of(&[one]), true), (None, true)] {
            let mut answer = answer("work");
            if let SpaceIpcResponse::Status {
                durability,
                quarantines,
                ..
            } = &mut answer
            {
                (*durability, *quarantines) = (Some(kept.clone()), said.clone());
            }
            let facts = SpaceFacts::read(&space(), answer).unwrap();
            assert_eq!(facts.has_quarantine, expected, "{said:?}");
        }
    }

    #[test]
    fn an_answer_about_another_space_is_refused() {
        assert!(
            SpaceFacts::read(&space(), answer("work"))
                .unwrap()
                .is_running
        );
        assert!(SpaceFacts::read(&space(), answer("other")).is_err());
        assert!(SpaceFacts::read(&space(), SpaceIpcResponse::Ok).is_err());
    }
}
