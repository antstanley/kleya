//! `kleya space recover`: check the stored records of a Space, accept a copied bucket, and
//! replace a lease that hosts refuse.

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
    limits::RECOVER_FAILURES_MAX,
    model::{
        worker::{
            RecordFailure, RecordFailureReason, RecoveredSource, WorkerRequest, WorkerResponse,
        },
        LeaseMark, SpaceConfig, SpaceManifest, StoreCopyWindow,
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
fn confirm_repair(action: &str) -> Result<()> {
    if io::stdin().is_terminal() && crate::dispatch::confirm(action)? {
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
    let action = format!("accept copied objects in space '{name}'");
    confirm_repair(&action)?;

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

/// `kleya space recover <name> --ws <ws>`: replace a lease that hosts refuse.
pub(super) async fn run_recover_lease(
    cfg: &ParsedConfig,
    name: &str,
    ws: &str,
    mark: Option<LeaseMark>,
    cancel: &CancellationToken,
) -> Result<i32> {
    let workspace = parse_ws_name(ws)?;
    let from = mark.map_or_else(String::new, |mark| format!(" from mark {mark}"));
    confirm_repair(&format!(
        "recover the lease of workspace '{workspace}' in space '{name}'{from}"
    ))?;
    let operator = Operator::open(cfg, name, cancel)?;
    let limited_to = vec![workspace.clone()];
    let authority = mint_worker_authority(&operator.root.signer, workspace.clone(), limited_to)?;
    let request = WorkerRequest::RecoverLease {
        config: Box::new(operator.config.clone()),
        subkeys: Box::new(operator.subkeys.clone()),
        authority: Box::new(authority),
        mark,
    };
    match operator.ask(&request).await? {
        WorkerResponse::Ok => {
            println!("lease of workspace '{workspace}' passes; nothing changed");
            Ok(0)
        }
        WorkerResponse::LeaseRecovered {
            workspace: recovered,
            epoch,
            root_snapshot,
            source,
        } if recovered == workspace => {
            let source = match source {
                RecoveredSource::Mark => "mark",
                RecoveredSource::Store => "store",
            };
            println!(
                "recovered workspace '{workspace}' epoch={epoch} root_snapshot={root_snapshot} \
                 source={source}"
            );
            Ok(0)
        }
        _ => Err(unexpected()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_cannot_write_control_characters_to_the_terminal() {
        assert_eq!(printable("leases/ws-ab.sealed"), "leases/ws-ab.sealed");
        assert_eq!(
            printable("a\u{1b}[2J\n\u{9b}é"),
            "a\\u{1b}[2J\\u{a}\\u{9b}é"
        );
    }

    #[test]
    fn times_are_shown_in_utc() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_760_000_000), "2025-10-09T08:53:20Z");
        assert_eq!(utc(u64::MAX), u64::MAX.to_string());
    }
}
