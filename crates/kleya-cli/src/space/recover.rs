//! `kleya space recover`: check the stored records of a Space, accept a copied bucket, and
//! replace a lease that fails.

use super::{
    find_trusted_spaced, invoke_spaced_worker, load_space_config, map_space_err,
    map_space_ipc_error, mint_worker_authority, parse_ws_name, unlock_key_envelope,
};
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    crypto::{
        sign_space_manifest_with_copy, verify_space_manifest, AttachSubkeys, DecodedKeyEnvelope,
        SpaceDomainKeys,
    },
    limits::{RECOVER_FAILURES_MAX, RECOVER_LOST_FILES_MAX},
    model::{
        worker::{
            ConfirmedPlan, PlanSource, RecordFailure, RecordFailureReason, RecoverPlan,
            WorkerRequest, WorkerResponse,
        },
        IrohEndpointId, LeaseMark, SpaceConfig, SpaceManifest, StoreCopyWindow, WorkspaceName,
    },
};
use std::{
    io::{self, IsTerminal as _},
    path::PathBuf,
};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

/// The Space, its keys and the trusted worker that acts on its bucket.
struct Operator<'a> {
    config: SpaceConfig,
    spaced: PathBuf,
    subkeys: AttachSubkeys,
    root: DecodedKeyEnvelope,
    cancel: &'a CancellationToken,
}

/// Records that failed, and the manifest under which they were judged.
struct Report {
    records_checked: u64,
    failures: Vec<RecordFailure>,
    failures_total: u64,
    window: Option<StoreCopyWindow>,
    manifest: SpaceManifest,
    etag: String,
}

impl<'a> Operator<'a> {
    fn open(cfg: &ParsedConfig, name: &str, cancel: &'a CancellationToken) -> Result<Self> {
        let config = load_space_config(name)?;
        let spaced = find_trusted_spaced(cfg)?;
        let root = unlock_key_envelope(&config)?;
        let subkeys = AttachSubkeys {
            domain_keys: SpaceDomainKeys::derive_from_master(&root.master_key),
            root_public_key: root.signer.public_key().clone(),
            s3_credentials: None,
        };
        Ok(Self {
            config,
            spaced,
            subkeys,
            root,
            cancel,
        })
    }

    /// Send one request to the worker. An `error` response becomes this command's error.
    async fn ask(&self, request: &WorkerRequest) -> Result<WorkerResponse> {
        match invoke_spaced_worker(&self.spaced, request, self.cancel).await? {
            WorkerResponse::Error { code, reason } => {
                let space = self.config.space_name.as_str();
                Err(map_space_ipc_error(code, space, None, reason))
            }
            response => Ok(response),
        }
    }

    async fn check(&self) -> Result<Report> {
        let request = WorkerRequest::RecoverCheck {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys.clone()),
        };
        into_report(self.ask(&request).await?)
    }

    /// Ask for a plan, or with `apply` for the repair that the operator confirmed.
    async fn ask_about_lease(
        &self,
        workspace: &WorkspaceName,
        options: LeaseOptions,
        apply: Option<ConfirmedPlan>,
    ) -> Result<WorkerResponse> {
        // A new grant for each run: the operator may take longer to answer than one lasts.
        let limited_to = vec![workspace.clone()];
        let authority = mint_worker_authority(&self.root.signer, workspace.clone(), limited_to)?;
        let request = WorkerRequest::RecoverLease {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys.clone()),
            authority: Box::new(authority),
            mark: options.mark,
            accept_loss: options.accept_loss,
            apply,
        };
        self.ask(&request).await
    }

    /// Sign the stored manifest again with `window` added. Nothing but the window changes.
    fn accept_window(&self, report: &Report, window: StoreCopyWindow) -> Result<SpaceManifest> {
        let keys = &self.subkeys.domain_keys;
        verify_space_manifest(&report.manifest, &self.config.space_id, keys)
            .map_err(map_space_err)?;
        sign_space_manifest_with_copy(&self.root.signer, &report.manifest, window)
            .map_err(map_space_err)
    }
}

fn unexpected() -> Error {
    Error::Io(io::Error::other("unexpected worker response to recover"))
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
        return Err(unexpected());
    };
    let listed = failures.len();
    if listed > RECOVER_FAILURES_MAX || u64::try_from(listed).is_ok_and(|n| n > failures_total) {
        return Err(unexpected());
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

/// Escape control characters: anyone who can write to the bucket chooses its keys.
fn printable(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for c in key.chars() {
        if c.is_control() {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    debug_assert!(!out.chars().any(char::is_control));
    out
}

/// Print every listed failure and the total. Returns the exit code of the check.
fn print_report(report: &Report) -> i32 {
    for failure in &report.failures {
        println!(
            "failed reason={} key={}",
            failure.reason.as_str(),
            printable(&failure.key)
        );
    }
    let listed = report.failures.len();
    println!(
        "recover records_checked={} failures={} listed={listed}",
        report.records_checked, report.failures_total
    );
    i32::from(report.failures_total > 0)
}

/// Ask for consent on stderr. Without a terminal the answer is no.
async fn confirm_repair(question: String, cancel: &CancellationToken) -> Result<()> {
    let asks = io::stdin().is_terminal();
    if asks && crate::dispatch::confirm_or_cancel(question, cancel).await? {
        return Ok(());
    }
    Err(Error::UserAborted)
}

fn utc(unix: u64) -> String {
    let time = i64::try_from(unix)
        .ok()
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok());
    time.map_or_else(
        || unix.to_string(),
        |t| {
            let (year, month, day) = (t.year(), u8::from(t.month()), t.day());
            let (hour, minute, second) = (t.hour(), t.minute(), t.second());
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
        },
    )
}

/// `kleya space recover <name>`: check every record and change nothing.
pub(super) async fn run_recover_check(
    cfg: &ParsedConfig,
    name: &str,
    cancel: &CancellationToken,
) -> Result<i32> {
    let report = Operator::open(cfg, name, cancel)?.check().await?;
    Ok(print_report(&report))
}

/// `kleya space recover <name> --copied`: accept the storage times of a copied bucket.
pub(super) async fn run_recover_copied(
    cfg: &ParsedConfig,
    name: &str,
    cancel: &CancellationToken,
) -> Result<i32> {
    let operator = Operator::open(cfg, name, cancel)?;
    let report = operator.check().await?;
    let code = print_report(&report);
    let Some(window) = report.window else {
        return Ok(code);
    };
    // Signing also checks the limits on windows, so that nobody is asked in vain.
    let manifest = operator.accept_window(&report, window)?;
    let by_time = |failure: &&RecordFailure| failure.reason == RecordFailureReason::Time;
    let (after, before) = (utc(window.copied_after), utc(window.copied_before));
    eprintln!(
        "{} of the listed records fail because of when they were stored.",
        report.failures.iter().filter(by_time).count()
    );
    eprintln!("Objects stored from {after} to {before} would be accepted as copies.");
    let question = format!("accept copied objects in space '{name}'?");
    confirm_repair(question, cancel).await?;

    let request = WorkerRequest::RecoverCopied {
        config: Box::new(operator.config.clone()),
        subkeys: Box::new(operator.subkeys.clone()),
        manifest: Box::new(manifest),
        if_match: report.etag,
    };
    match operator.ask(&request).await? {
        WorkerResponse::Ok => {
            println!("accepted copied objects in space '{name}' from={after} to={before}");
            Ok(0)
        }
        still_failing => {
            print_report(&into_report(still_failing)?);
            Ok(1)
        }
    }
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
    let operator = Operator::open(cfg, name, cancel)?;
    let plan = match operator.ask_about_lease(&workspace, options, None).await? {
        WorkerResponse::Ok => return Ok(lease_passes(&workspace)),
        WorkerResponse::RecoverPlan(plan) if is_plausible(&plan, &workspace) => plan,
        _ => return Err(unexpected()),
    };
    let findings = describe_findings(&plan);
    if plan.source == PlanSource::None {
        print!("{findings}");
        println!("no complete snapshot of workspace '{workspace}' is left; nothing changed");
        eprintln!(
            "Copy the lost files from a host that still has the workspace, then add --accept-loss \
             to restore the rest."
        );
        return Ok(1);
    }
    eprint!("{findings}");
    confirm_repair(describe_question(&plan, name), cancel).await?;

    let confirmed = Some(plan.confirmed());
    let answer = operator.ask_about_lease(&workspace, options, confirmed);
    match answer.await? {
        WorkerResponse::Ok => Ok(lease_passes(&workspace)),
        WorkerResponse::LeaseRecovered {
            workspace: recovered,
            epoch,
            root_snapshot,
            source,
            files_left_out,
        } if recovered == workspace => {
            println!(
                "recovered workspace '{workspace}' epoch={epoch} root_snapshot={root_snapshot} \
                 source={} files_left_out={files_left_out}",
                source.as_str()
            );
            Ok(0)
        }
        _ => Err(unexpected()),
    }
}

fn lease_passes(workspace: &WorkspaceName) -> i32 {
    println!("lease of workspace '{workspace}' passes; nothing changed");
    0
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

/// Why the lease fails, which files are lost, and the newer snapshot that the plan passes over.
fn describe_findings(plan: &RecoverPlan) -> String {
    let mut lines = vec![format!(
        "lease of workspace '{}' fails: {}",
        plan.workspace,
        plan.reason.as_str()
    )];
    if plan.lost_files_total > 0 {
        let count = count_files(plan.lost_files_total);
        let verb = if plan.lost_files_total == 1 {
            "is"
        } else {
            "are"
        };
        let (at, epoch) = (utc_minute(plan.lost_created_at), plan.lost_epoch);
        lines.push(format!(
            "{count} {verb} lost from its snapshot of {at} (epoch {}):",
            epoch.unwrap_or_default()
        ));
        let listed = plan.lost_files.iter();
        lines.extend(listed.map(|path| format!("  {}", printable(path))));
        let unlisted = plan.lost_files_total - plan.lost_files.len() as u64;
        if unlisted > 0 {
            lines.push(format!("  and {unlisted} more"));
        }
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
    lines.push(String::new());
    lines.join("\n")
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
        format!(" without {}", count_files(plan.lost_files_total))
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

    #[test]
    fn keys_cannot_write_control_characters_to_the_terminal() {
        assert_eq!(printable("leases/ws-ab.sealed"), "leases/ws-ab.sealed");
        assert_eq!(
            printable("a\u{1b}[2J\n\u{9b}é"),
            "a\\u{1b}[2J\\u{a}\\u{9b}é"
        );
    }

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
            lost_digest: Some(digest(9)),
            lease_etag: Some("\"e\"".into()),
        }
    }

    #[test]
    fn a_plan_is_shown_in_full_before_the_question() {
        let mut plan = plan();
        assert_eq!(
            describe_findings(&plan),
            "lease of workspace 'agent-1' fails: incomplete\n\
             2 files are lost from its snapshot of 2025-10-09 09:53 UTC (epoch 7):\n\
             \x20 repo/a.rs\n\
             \x20 repo/\\u{1b}[2J\n"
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
        let shown = describe_findings(&plan);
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
