//! `kleya space recover`: check the stored records of a Space, accept a copied bucket, and
//! replace a lease or the roots of the shared slices that fail.

pub(super) mod shared;

use super::{
    confirm_on_terminal, map_space_err, mint_worker_authority,
    owner::{overtaken, unexpected, CurrentAccess, Owner},
    parse_ws_name, utc,
};
use crate::{clap_args::RecoverMark, output};
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    crypto::{sign_space_manifest_with_copy, verify_space_manifest, SpaceDomainKeys},
    limits::{ACCESS_ATTEMPTS_MAX, RECOVER_FAILURES_MAX, RECOVER_LOST_FILES_MAX},
    model::{
        worker::{
            ConfirmedPlan, PlanSource, RecordFailure, RecordFailureReason, RecoverPlan,
            WorkerRequest, WorkerResponse,
        },
        IrohEndpointId, LeaseMark, NamedRootMark, SpaceManifest, StoreCopyWindow, WorkspaceName,
    },
};
use tokio_util::sync::CancellationToken;

/// Records that failed, and the manifest under which they were judged.
struct Report {
    records_checked: u64,
    failures: Vec<RecordFailure>,
    failures_total: u64,
    window: Option<StoreCopyWindow>,
    manifest: SpaceManifest,
    etag: String,
}

fn check_request(owner: &Owner, current: CurrentAccess) -> WorkerRequest {
    WorkerRequest::RecoverCheck {
        config: Box::new(owner.config.clone()),
        subkeys: Box::new(current.subkeys),
    }
}

/// Ask for a plan, or with `apply` for the repair that the operator confirmed.
fn lease_request(
    owner: &Owner,
    current: CurrentAccess,
    workspace: &WorkspaceName,
    options: LeaseOptions,
    apply: Option<ConfirmedPlan>,
) -> Result<WorkerRequest> {
    // A new grant for each run: the operator may take longer to answer than one lasts.
    let (signer, limited_to) = (&owner.root.signer, vec![workspace.clone()]);
    let authority = mint_worker_authority(signer, &current.state, workspace.clone(), limited_to)?;
    Ok(WorkerRequest::RecoverLease {
        config: Box::new(owner.config.clone()),
        subkeys: Box::new(current.subkeys),
        authority: Box::new(authority),
        mark: options.mark,
        accept_loss: options.accept_loss,
        apply,
    })
}

/// Sign the stored manifest again with `window` added. Nothing but the window changes.
fn accept_window(
    owner: &Owner,
    keys: &SpaceDomainKeys,
    report: &Report,
    window: StoreCopyWindow,
) -> Result<SpaceManifest> {
    verify_space_manifest(&report.manifest, &owner.config.space_id, keys).map_err(map_space_err)?;
    sign_space_manifest_with_copy(&owner.root.signer, &report.manifest, window)
        .map_err(map_space_err)
}

fn into_report(response: WorkerResponse) -> Result<Report> {
    let WorkerResponse::RecoverReport {
        records_checked,
        failures,
        failures_total,
        proposed_window,
        manifest,
        manifest_etag,
    } = response
    else {
        return Err(unexpected("recover"));
    };
    let listed = failures.len();
    if listed > RECOVER_FAILURES_MAX || u64::try_from(listed).is_ok_and(|n| n > failures_total) {
        return Err(unexpected("recover"));
    }
    Ok(Report {
        records_checked,
        failures,
        failures_total,
        window: proposed_window,
        manifest: *manifest,
        etag: manifest_etag,
    })
}

/// Print every listed failure and the total. Returns the exit code of the check.
fn print_report(report: &Report) -> Result<i32> {
    for failure in &report.failures {
        output::line(format_args!(
            "failed reason={} key={}",
            failure.reason.as_str(),
            failure.key
        ))?;
    }
    let listed = report.failures.len();
    output::line(format_args!(
        "recover records_checked={} failures={} listed={listed}",
        report.records_checked, report.failures_total
    ))?;
    Ok(i32::from(report.failures_total > 0))
}

/// `kleya space recover <name>`: check every record and change nothing.
pub(super) async fn run_recover_check(
    cfg: &ParsedConfig,
    name: &str,
    cancel: &CancellationToken,
) -> Result<i32> {
    let mut owner = Owner::open(cfg, name, cancel).await?;
    let build = |owner: &Owner, current| Ok(check_request(owner, current));
    let report = into_report(owner.ask(build, cancel).await?)?;
    owner.read_format(cancel).await?;
    print_report(&report)
}

/// `kleya space recover <name> --copied`: accept the storage times of a copied bucket.
pub(super) async fn run_recover_copied(
    cfg: &ParsedConfig,
    name: &str,
    cancel: &CancellationToken,
) -> Result<i32> {
    let mut owner = Owner::open(cfg, name, cancel).await?;
    // The operator agrees to what the report shows, so a report of an earlier generation, which a
    // newer access record overtakes, is shown again.
    for _ in 0..ACCESS_ATTEMPTS_MAX {
        if let Some(code) = accept_copied(&mut owner, name, cancel).await? {
            return Ok(code);
        }
    }
    Err(overtaken())
}

/// One report, question and answer. Returns nothing if the access record changed meanwhile.
async fn accept_copied(
    owner: &mut Owner,
    name: &str,
    cancel: &CancellationToken,
) -> Result<Option<i32>> {
    let build = |owner: &Owner, current| Ok(check_request(owner, current));
    let report = into_report(owner.ask(build, cancel).await?)?;
    let code = print_report(&report)?;
    let Some(window) = report.window else {
        return Ok(Some(code));
    };
    let current = owner.current(cancel).await?;
    // Signing also checks the limits on windows, so that nobody is asked in vain.
    let manifest = accept_window(owner, &current.subkeys.domain_keys, &report, window)?;
    let by_time = |failure: &&RecordFailure| failure.reason == RecordFailureReason::Time;
    let (after, before) = (utc(window.copied_after), utc(window.copied_before));
    output::hint(format_args!(
        "{} of the listed records fail because of when they were stored.",
        report.failures.iter().filter(by_time).count()
    ));
    output::hint(format_args!(
        "Objects stored from {after} to {before} would be accepted as copies."
    ));
    let question = format!("accept copied objects in space '{name}'?");
    confirm_on_terminal(question, cancel).await?;

    owner.raise_own_format(cancel).await?;
    let request = WorkerRequest::RecoverCopied {
        config: Box::new(owner.config.clone()),
        subkeys: Box::new(current.subkeys),
        manifest: Box::new(manifest),
        if_match: report.etag,
    };
    match owner.invoke(&request, Some(cancel)).await? {
        WorkerResponse::Ok => {
            output::line(format_args!(
                "accepted copied objects in space '{name}' from={after} to={before}"
            ))?;
            Ok(Some(0))
        }
        WorkerResponse::AccessChanged { .. } => Ok(None),
        still_failing => {
            print_report(&into_report(still_failing)?)?;
            Ok(Some(1))
        }
    }
}

/// The value of `--mark` beside `--ws`.
pub(super) fn lease_mark(given: &[RecoverMark]) -> Result<Option<LeaseMark>> {
    match given {
        [] => Ok(None),
        [RecoverMark::Lease(mark)] => Ok(Some(*mark)),
        _ => Err(Error::ConfigInvalid {
            reason: "--ws takes one --mark, written EPOCH:UPDATED_AT:ROOT_SNAPSHOT".into(),
        }),
    }
}

/// The values of `--mark` beside `--shared`.
pub(super) fn root_marks(given: &[RecoverMark]) -> Result<Vec<NamedRootMark>> {
    let marks = given.iter().map(|mark| match mark {
        RecoverMark::Root(mark) => Ok(*mark),
        RecoverMark::Lease(_) => Err(Error::ConfigInvalid {
            reason: "--shared takes --mark with a slice, written \
                     SLICE:SEQ:UPDATED_AT:ROOT_SNAPSHOT"
                .into(),
        }),
    });
    marks.collect()
}

/// Options of `kleya space recover <name> --ws <ws>`.
#[derive(Debug, Clone, Copy)]
pub(super) struct LeaseOptions {
    pub(super) mark: Option<LeaseMark>,
    pub(super) accept_loss: bool,
}

/// `kleya space recover <name> --ws <ws>`: replace a lease that fails.
///
/// The worker first makes a plan. Only what the operator has seen is carried out: the worker
/// makes the plan again and compares the two.
pub(super) async fn run_recover_lease(
    cfg: &ParsedConfig,
    name: &str,
    ws: &str,
    options: LeaseOptions,
    cancel: &CancellationToken,
) -> Result<i32> {
    let workspace = parse_ws_name(ws)?;
    let mut owner = Owner::open(cfg, name, cancel).await?;
    for _ in 0..ACCESS_ATTEMPTS_MAX {
        let repaired = repair_lease(&mut owner, name, &workspace, options, cancel).await?;
        if let Some(code) = repaired {
            return Ok(code);
        }
    }
    Err(overtaken())
}

/// One plan, question and repair. Returns nothing if the access record changed meanwhile, so that
/// the operator is asked again about a plan that takes account of it.
async fn repair_lease(
    owner: &mut Owner,
    name: &str,
    workspace: &WorkspaceName,
    options: LeaseOptions,
    cancel: &CancellationToken,
) -> Result<Option<i32>> {
    let build = |owner: &Owner, current| lease_request(owner, current, workspace, options, None);
    let plan = match owner.ask(build, cancel).await? {
        WorkerResponse::Ok => return lease_passes(workspace).map(Some),
        WorkerResponse::RecoverPlan(plan) if is_plausible(&plan, workspace) => plan,
        _ => return Err(unexpected("recover")),
    };
    let findings = describe_findings(&plan);
    if plan.source == PlanSource::None {
        for finding in &findings {
            output::line(finding)?;
        }
        output::line(format_args!(
            "no complete snapshot of workspace '{workspace}' is left; nothing changed"
        ))?;
        output::hint(
            "Copy the lost files from a host that still has the workspace, then add --accept-loss \
             to restore the rest.",
        );
        return Ok(Some(1));
    }
    findings.iter().for_each(output::hint);
    confirm_on_terminal(describe_question(&plan, name), cancel).await?;

    owner.raise_own_format(cancel).await?;
    let current = owner.current(cancel).await?;
    let confirmed = Some(plan.confirmed());
    let request = lease_request(owner, current, workspace, options, confirmed)?;
    match owner.invoke(&request, Some(cancel)).await? {
        WorkerResponse::Ok => lease_passes(workspace).map(Some),
        WorkerResponse::AccessChanged { .. } => Ok(None),
        WorkerResponse::LeaseRecovered {
            workspace: recovered,
            epoch,
            root_snapshot,
            source,
            files_left_out,
        } if recovered == *workspace => {
            output::line(format_args!(
                "recovered workspace '{workspace}' epoch={epoch} root_snapshot={root_snapshot} \
                 source={} files_left_out={files_left_out}",
                source.as_str()
            ))?;
            Ok(Some(0))
        }
        _ => Err(unexpected("recover")),
    }
}

fn lease_passes(workspace: &WorkspaceName) -> Result<i32> {
    output::line(format_args!(
        "lease of workspace '{workspace}' passes; nothing changed"
    ))?;
    Ok(0)
}

/// Whether `plan` answers the question that was asked and keeps to the limits on its list.
fn is_plausible(plan: &RecoverPlan, workspace: &WorkspaceName) -> bool {
    let listed = plan.lost_files.len();
    let counted = u64::try_from(listed).is_ok_and(|listed| listed <= plan.lost_files_total);
    let restores = matches!(
        plan.source,
        PlanSource::Mark | PlanSource::Store | PlanSource::Other
    );
    plan.workspace == *workspace
        && listed <= RECOVER_LOST_FILES_MAX
        && counted
        && restores == plan.base_snapshot.is_some()
}

/// Date and time in UTC to the minute, for sentences.
fn utc_minute(unix: Option<u64>) -> String {
    let Some(unix) = unix else {
        return "unknown time".into();
    };
    // `YYYY-MM-DDTHH:MM:SSZ`, or a plain number if no calendar has the time.
    let exact = utc(unix);
    match (exact.split_once('T'), exact.rsplit_once(':')) {
        (Some((date, time)), Some(_)) => {
            let minute = time.rsplit_once(':').map_or(time, |(minute, _)| minute);
            format!("{date} {minute} UTC")
        }
        _ => exact,
    }
}

/// First four and last two characters of an endpoint identifier.
fn short_endpoint(endpoint: &IrohEndpointId) -> String {
    let hex = endpoint.to_hex();
    let (head, tail) = (hex.get(..4), hex.get(hex.len().saturating_sub(2)..));
    format!("{}…{}", head.unwrap_or_default(), tail.unwrap_or_default())
}

fn count_files(count: u64) -> String {
    let noun = if count == 1 { "file" } else { "files" };
    format!("{count} {noun}")
}

fn count_parts(count: u64) -> String {
    let noun = if count == 1 { "part" } else { "parts" };
    format!("{count} {noun}")
}

/// What a snapshot is restored without: files, and parts `of` a list.
fn without_lost(files: u64, parts: u64, of: &str) -> String {
    match (files, parts) {
        (0, 0) => String::new(),
        (files, 0) => format!(" without {}", count_files(files)),
        (0, parts) => format!(" without {} of {of}", count_parts(parts)),
        (files, parts) => {
            let (files, parts) = (count_files(files), count_parts(parts));
            format!(" without {files} and {parts} of {of}")
        }
    }
}

/// Parts of a list that a snapshot has lost. Nothing tells what exactly was in them.
struct LostParts {
    count: u64,
    /// What they are parts of.
    of: &'static str,
    /// What such a part names.
    named: &'static str,
}

/// Say how much is lost `from` a snapshot, and name those of the `total` files that are `listed`.
fn list_lost(total: u64, listed: &[String], parts: &LostParts, from: &str) -> Vec<String> {
    let (count, of, named) = (count_parts(parts.count), parts.of, parts.named);
    if total == 0 && parts.count > 0 {
        return vec![format!(
            "all {named} that {count} of {of} named are lost from {from}"
        )];
    }
    let verb = if total == 1 { "is" } else { "are" };
    let mut lines = vec![format!("{} {verb} lost from {from}:", count_files(total))];
    lines.extend(listed.iter().map(|path| format!("  {path}")));
    let unlisted = total.saturating_sub(listed.len() as u64);
    if unlisted > 0 {
        lines.push(format!("  and {unlisted} more"));
    }
    if parts.count > 0 {
        lines.push(format!("  and all {named} that {count} of {of} named"));
    }
    lines
}

/// Why the lease fails, which files are lost, and the newer snapshot that the plan passes over.
fn describe_findings(plan: &RecoverPlan) -> Vec<String> {
    let mut lines = vec![format!(
        "lease of workspace '{}' fails: {}",
        plan.workspace,
        plan.reason.as_str()
    )];
    if plan.lost_files_total > 0 || plan.lost_parts > 0 {
        let (at, epoch) = (utc_minute(plan.lost_created_at), plan.lost_epoch);
        let from = format!("its snapshot of {at} (epoch {})", epoch.unwrap_or_default());
        let parts = LostParts {
            count: plan.lost_parts,
            of: "its contribution",
            named: "commits and artifacts",
        };
        let (total, listed) = (plan.lost_files_total, &plan.lost_files);
        lines.extend(list_lost(total, listed, &parts, &from));
    }
    if let Some(newer) = &plan.newer {
        lines.push(format!(
            "a newer complete snapshot exists: {} (epoch {}, written by {})",
            utc_minute(Some(newer.created_at)),
            newer.epoch,
            short_endpoint(&newer.author)
        ));
        lines.push(format!(
            "  to use it, answer no and add --mark {}",
            newer.mark
        ));
    }
    lines
}

/// The question to which only a clear yes lets the worker write.
fn describe_question(plan: &RecoverPlan, space: &str) -> String {
    let target = format!("recover workspace '{}' in Space '{space}'", plan.workspace);
    let (Some(epoch), Some(author)) = (plan.base_epoch, &plan.base_author) else {
        return format!("{target}? The workspace will be empty.");
    };
    let at = utc_minute(plan.base_created_at);
    let author = short_endpoint(author);
    let loses = plan.lost_from.is_some() && plan.lost_from == plan.base_snapshot;
    let without = if loses {
        without_lost(plan.lost_files_total, plan.lost_parts, "its contribution")
    } else {
        String::new()
    };
    format!(
        "{target} from the snapshot of {at} (epoch {epoch}, written by {author}){without}? \
         Later changes are not kept."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::model::{
        worker::{LeaseFailureReason, NewerSnapshot},
        Blake3Digest,
    };

    fn digest(n: u8) -> Blake3Digest {
        Blake3Digest::from_bytes([n; 32])
    }

    fn plan() -> RecoverPlan {
        RecoverPlan {
            workspace: WorkspaceName::new("agent-1").unwrap(),
            reason: LeaseFailureReason::Incomplete,
            source: PlanSource::Other,
            base_snapshot: Some(digest(1)),
            base_epoch: Some(6),
            base_created_at: Some(1_760_000_000),
            base_author: Some(IrohEndpointId::from_bytes([0x3f; 32])),
            newer: None,
            lost_from: Some(digest(2)),
            lost_epoch: Some(7),
            lost_created_at: Some(1_760_003_600),
            lost_files: vec!["repo/a.rs".into(), "repo/\u{1b}[2J".into()],
            lost_files_total: 2,
            lost_parts: 0,
            lost_digest: Some(digest(9)),
            lease_etag: Some("\"e\"".into()),
        }
    }

    #[test]
    fn a_plan_is_shown_in_full_before_the_question() {
        let mut plan = plan();
        assert_eq!(
            describe_findings(&plan),
            [
                "lease of workspace 'agent-1' fails: incomplete",
                "2 files are lost from its snapshot of 2025-10-09 09:53 UTC (epoch 7):",
                "  repo/a.rs",
                // Escaped when it is printed.
                "  repo/\u{1b}[2J",
            ]
        );
        assert_eq!(
            describe_question(&plan, "work"),
            "recover workspace 'agent-1' in Space 'work' from the snapshot of \
             2025-10-09 08:53 UTC (epoch 6, written by 3f3f…3f)? Later changes are not kept."
        );

        plan.lost_files_total = 3;
        let mark = LeaseMark {
            epoch: 7,
            updated_at: 1_760_000_001,
            root_snapshot: digest(3),
        };
        plan.newer = Some(NewerSnapshot {
            snapshot: digest(3),
            epoch: 7,
            created_at: 1_760_000_000,
            author: IrohEndpointId::from_bytes([0xab; 32]),
            mark,
        });
        let shown = describe_findings(&plan).join("\n") + "\n";
        assert!(shown.contains("\n  and 1 more\n"), "{shown}");
        assert!(shown.contains(&format!("add --mark {mark}\n")), "{shown}");
        assert!(shown.contains("(epoch 7, written by abab…ab)"), "{shown}");
    }

    #[test]
    fn the_question_says_what_is_left_out() {
        let mut plan = plan();
        plan.lost_from = plan.base_snapshot;
        let question = describe_question(&plan, "work");
        assert!(question.contains(" without 2 files?"), "{question}");
        plan.lost_parts = 1;
        let question = describe_question(&plan, "work");
        let without = " without 2 files and 1 part of its contribution?";
        assert!(question.contains(without), "{question}");
        assert_eq!(
            describe_findings(&plan).last().unwrap(),
            "  and all commits and artifacts that 1 part of its contribution named"
        );
        (plan.lost_files, plan.lost_files_total) = (Vec::new(), 0);
        let question = describe_question(&plan, "work");
        let without = " without 1 part of its contribution?";
        assert!(question.contains(without), "{question}");
        let findings = describe_findings(&plan);
        assert_eq!(
            findings[1..],
            [
                "all commits and artifacts that 1 part of its contribution named are lost from \
                 its snapshot of 2025-10-09 09:53 UTC (epoch 7)",
            ]
        );
        // Neither the empty-workspace digest nor an empty plan has an epoch.
        (plan.base_epoch, plan.base_created_at, plan.base_author) = (None, None, None);
        let question = describe_question(&plan, "work");
        assert!(
            question.ends_with("The workspace will be empty."),
            "{question}"
        );
    }

    #[test]
    fn an_implausible_plan_is_not_shown() {
        let ws = WorkspaceName::new("agent-1").unwrap();
        assert!(is_plausible(&plan(), &ws));
        assert!(!is_plausible(
            &plan(),
            &WorkspaceName::new("other").unwrap()
        ));
        let mut uncounted = plan();
        uncounted.lost_files_total = 1;
        assert!(!is_plausible(&uncounted, &ws));
        let mut baseless = plan();
        baseless.base_snapshot = None;
        assert!(!is_plausible(&baseless, &ws));
    }

    #[test]
    fn times_are_shown_in_utc() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_760_000_000), "2025-10-09T08:53:20Z");
        assert_eq!(utc(u64::MAX), u64::MAX.to_string());
        assert_eq!(utc_minute(Some(1_760_000_000)), "2025-10-09 08:53 UTC");
        assert_eq!(utc_minute(Some(u64::MAX)), u64::MAX.to_string());
    }
}
