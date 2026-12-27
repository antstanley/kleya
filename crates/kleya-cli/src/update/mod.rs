//! `kleya update`: multi-binary release updater verified against `blake3.sum`
//! over TLS 1.3 (`X25519MLKEM768` preferred).
//!
//! Replaces `kleya` and every other release binary installed in
//! `capabilities.bin_dir`. All of them are downloaded, verified, staged and
//! tried before the first one is renamed into place, and `kleya` is renamed
//! last. Active `kleya-spaced` mounts keep the executable they run
//! (`stage-only`). `kleya cap` and `kleya node provider` install single release
//! binaries through the same steps.

pub mod archive;
pub mod first_boot;
pub mod install;
pub mod plan;
pub mod release;

use crate::{
    bus::{
        resolve_bin_dir, resolve_runtime_paths, stop_local_kleyad, DaemonHalt, KleyadBus,
        LOCAL_REVISION,
    },
    caller::Kleya,
    envelope::{print_json_data, BinaryUpdateAction, UpdatePlan},
    output,
};
use install::Staged;
use kleya_core::{Error, ParsedConfig, Result};
use kleya_ipc::{verify_trusted_bin_dir, verify_trusted_executable};
pub use plan::build_update_plan;
use release::{failed, Listed, Release, ReleaseBinary, Source, KLEYA};
use semver::Version;
use std::{
    fmt, fs,
    future::Future,
    io::IsTerminal as _,
    os::unix::fs::DirBuilderExt as _,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

/// The target this binary was built for, set by `build.rs`.
pub const TARGET: &str = env!("KLEYA_TARGET");

#[allow(clippy::struct_excessive_bools)]
pub struct Options {
    /// Report the update plan and change nothing.
    pub check: bool,
    /// Do not ask for confirmation.
    pub yes: bool,
    /// Consider prereleases from a release that is not one.
    pub pre: bool,
    /// Install this version, which may be an older one.
    pub version: Option<String>,
    /// Emit `UpdatePlan` as a versioned JSON envelope.
    pub json: bool,
}

/// The version of this binary.
pub fn current() -> Result<Version> {
    release::version(env!("CARGO_PKG_VERSION"))
}

/// The release the binaries are moved to: the one the operator named, or the
/// newest unless it is older than the running `kleya`.
#[must_use]
pub fn applies(current: &Version, found: &Release, named: bool) -> bool {
    named || found.version >= *current
}

/// Agree to a change. Without a terminal to ask on, only `--yes` agrees.
///
/// `ask` puts the question once it is awaited.
pub async fn agree(
    yes: bool,
    terminal: bool,
    ask: impl Future<Output = Result<bool>>,
) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !terminal {
        return Err(Error::ConfigInvalid {
            reason: "standard input is not a terminal, so the update cannot be confirmed: \
                     pass --yes to update without being asked"
                .into(),
        });
    }
    if ask.await? {
        Ok(())
    } else {
        Err(Error::UserAborted)
    }
}

async fn find(source: &Source, o: &Options, current: &Version) -> Result<Option<Release>> {
    if let Some(named) = &o.version {
        return Ok(Some(source.tagged(&release::version(named)?).await?));
    }
    let all = source.releases().await?;
    Ok(release::newest(&all, current, o.pre).cloned())
}

async fn has_mounted_spaces() -> bool {
    let Ok(paths) = resolve_runtime_paths() else {
        return false;
    };
    let Ok(Some(mut bus)) = KleyadBus::connect_existing(&paths).await else {
        return false;
    };
    bus.list_capabilities()
        .await
        .is_ok_and(|caps| caps.iter().any(|c| c.capability.as_str() == "spaces"))
}

/// Where the binaries of one update are.
struct Place<'a> {
    target: &'a str,
    /// The `kleya` to replace, or the running one.
    exe: Option<&'a Path>,
    bin_dir: &'a Path,
}

/// A plan and the verified new binaries that carry it out, `kleya` last.
struct Prepared {
    plan: UpdatePlan,
    staged: Vec<Staged>,
}

/// What an update replaced.
#[derive(Debug)]
struct Replaced {
    binaries: Vec<&'static str>,
    version: String,
    /// Whether the plan that `--json` asks for could be printed.
    shown: Result<()>,
}

/// Print a result for a person. With `--json`, stdout holds the plan alone.
fn report(json: bool, text: &str) -> Result<()> {
    if json {
        output::hint(text);
        Ok(())
    } else {
        output::line(text)
    }
}

/// The plan as the result of the command, without a change made.
fn show(o: &Options, plan: &UpdatePlan) -> Result<()> {
    if o.json {
        return print_json_data(plan);
    }
    for line in plan::lines(plan) {
        output::line(&line)?;
    }
    Ok(())
}

/// Every binary the plan replaces and where it is, `kleya` last, checked to be
/// one Kleya may replace.
fn destinations(
    plan: &UpdatePlan,
    place: &Place<'_>,
) -> Result<Vec<(&'static ReleaseBinary, PathBuf)>> {
    let mut all = Vec::new();
    let (kleya, others) = plan
        .entries
        .split_first()
        .ok_or_else(|| failed("the update plan is empty"))?;
    assert_eq!(kleya.binary, KLEYA);
    for entry in others.iter().chain([kleya]) {
        if entry.action == BinaryUpdateAction::Unchanged {
            continue;
        }
        let binary = release::published(&entry.binary)
            .ok_or_else(|| failed(format!("no release publishes {}", entry.binary)))?;
        let exe = match place.exe {
            _ if binary.binary != KLEYA => install::check(&place.bin_dir.join(binary.binary))?,
            Some(exe) => install::check(exe)?,
            None => install::target()?,
        };
        all.push((binary, exe));
    }
    Ok(all)
}

/// Download, verify and unpack one binary, put it beside `exe`, and require
/// it to report the version of the release there.
async fn stage(
    source: &Source,
    found: &Release,
    listed: &Listed,
    target: &str,
    exe: &Path,
) -> Result<Staged> {
    let binary = listed.binary;
    let work = tempfile::tempdir()?;
    let packed = source
        .download(found, &listed.archive, listed.blake3.as_str(), work.path())
        .await?;
    let new = archive::extract(&packed, binary, target, work.path()).await?;
    // Not in another thread: an interrupted update would leave it behind, and its file.
    let file = install::copy(exe, &new)?;
    let wanted = plan::version_line(binary.binary, &found.version);
    let said = archive::says(&file, &["--version"]).await.map_err(|e| {
        failed(format!(
            "{}: {e}. Nothing was installed or replaced",
            listed.archive
        ))
    })?;
    if said != wanted {
        return Err(failed(format!(
            "the executable in {} of release {} calls itself \"{said}\", not \"{wanted}\". \
             Nothing was installed or replaced",
            listed.archive, found.tag
        )));
    }
    Ok(Staged {
        binary: binary.binary,
        exe: exe.to_owned(),
        file,
    })
}

/// Rename the staged binaries into place. This is not cancelled.
async fn commit(staged: Vec<Staged>) -> Result<()> {
    tokio::task::spawn_blocking(move || install::commit(staged))
        .await
        .map_err(|_| failed("replacing the binaries was interrupted"))?
}

/// Compare the installed binaries with the target release.
async fn compare(
    source: &Source,
    found: &Release,
    now: &Version,
    place: &Place<'_>,
) -> Result<(UpdatePlan, String)> {
    let installed = plan::installed_binaries(place.bin_dir, &found.version).await?;
    let others = plan::third_party_binaries(place.bin_dir);
    if !others.is_empty() {
        let others = others.join(", ");
        output::hint(format_args!(
            "left unchanged, because no Kleya release contains them: {others}"
        ));
    }
    let current = found.version == *now && installed.iter().all(|i| i.current);
    let sums = if current {
        String::new()
    } else {
        source.fetch_sums(found).await?
    };
    let mounted = has_mounted_spaces().await;
    let plan = build_update_plan(now, found, &sums, place.target, &installed, mounted)?;
    Ok((plan, sums))
}

/// Everything before the first change: find the release, compare, ask, and
/// stage every new binary. Returns nothing if there is nothing to replace.
/// Dropping the future removes what it staged.
async fn prepare(
    o: &Options,
    source: &Source,
    place: &Place<'_>,
    cancel: &CancellationToken,
) -> Result<Option<Prepared>> {
    release::supported(place.target)?;
    let now = current()?;
    output::hint(format_args!("current: {now} (revision {LOCAL_REVISION})"));
    let found = find(source, o, &now).await?;
    let newest = found
        .as_ref()
        .map_or_else(|| "none".to_owned(), |f| f.version.to_string());
    let Some(found) = found.filter(|f| applies(&now, f, o.version.is_some())) else {
        report(o.json, &format!("newest release: {newest}"))?;
        report(o.json, &format!("kleya {now} is up to date"))?;
        if o.json {
            print_json_data(&plan::no_release(&now, place.target))?;
        }
        return Ok(None);
    };
    let (plan, sums) = compare(source, &found, &now, place).await?;
    let changes = plan
        .entries
        .iter()
        .any(|e| e.action != BinaryUpdateAction::Unchanged);
    if o.check || !changes {
        show(o, &plan)?;
        return Ok(None);
    }
    let all = destinations(&plan, place)?;
    let paths: Vec<_> = all.iter().map(|(_, e)| e.display().to_string()).collect();
    let question = format!(
        "replace {} with release {}?",
        paths.join(", "),
        found.version
    );
    let asked = crate::dispatch::confirm_or_cancel(question, cancel);
    agree(o.yes, std::io::stdin().is_terminal(), asked).await?;
    let binaries: Vec<_> = all.iter().map(|(binary, _)| *binary).collect();
    let archives = found.archives(&sums, place.target, &binaries)?;
    let mut staged = Vec::with_capacity(all.len());
    for (listed, (_, exe)) in archives.iter().zip(&all) {
        staged.push(stage(source, &found, listed, place.target, exe).await?);
    }
    assert_eq!(staged.len(), all.len());
    Ok(Some(Prepared { plan, staged }))
}

/// Carry out the update and say what was replaced, if anything was.
async fn perform(
    o: &Options,
    source: &Source,
    place: &Place<'_>,
    cancel: &CancellationToken,
) -> Result<Option<Replaced>> {
    let prepared = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        result = prepare(o, source, place, cancel) => result?,
    };
    let Some(Prepared { plan, staged }) = prepared else {
        return Ok(None);
    };
    // The last chance to stop. The renames run to their end.
    if cancel.is_cancelled() {
        return Err(Error::UserAborted);
    }
    let binaries = staged.iter().map(|s| s.binary).collect();
    commit(staged).await?;
    // The local kleyad still has to be replaced, whether or not anybody reads this.
    let shown = if o.json {
        print_json_data(&plan)
    } else {
        Ok(())
    };
    let stage_only =
        |e: &&crate::envelope::BinaryUpdateEntry| e.action == BinaryUpdateAction::StageOnly;
    for entry in plan.entries.iter().filter(stage_only) {
        output::hint(format_args!(
            "staged {} on disk (active mounts kept running until unmount)",
            entry.binary
        ));
    }
    Ok(Some(Replaced {
        binaries,
        version: plan.target_version,
        shown,
    }))
}

/// Stop local `kleyad` if idle so the next command starts the updated version.
async fn retire_daemon(json: bool) -> Result<()> {
    let Ok(paths) = resolve_runtime_paths() else {
        return Ok(());
    };
    match stop_local_kleyad(&paths, true).await {
        Ok(DaemonHalt::Stopped) => {
            report(json, "stopped the local kleyad of the previous version")?;
        }
        Ok(DaemonHalt::Absent) => (),
        Ok(DaemonHalt::Service) => {
            return report(
                json,
                "kleyad is a service of this Node: run `sudo systemctl restart kleyad` when ready \
                 to switch to the updated daemon",
            )
        }
        Ok(DaemonHalt::Busy) => {
            return report(
                json,
                &format!(
                    "local kleyad has active capabilities running: run `{Kleya} daemon stop` \
             when ready to switch to the updated daemon"
                ),
            )
        }
        Err(e) => output::hint(format_args!(
            "the local kleyad of the previous version could not be stopped ({e}): \
             run `{Kleya} daemon stop`"
        )),
    }
    Ok(())
}

pub async fn run(o: &Options, cfg: &ParsedConfig, cancel: &CancellationToken) -> Result<i32> {
    let bin_dir = resolve_bin_dir(cfg)?;
    let source = Source::from_env()?;
    let place = Place {
        target: TARGET,
        exe: None,
        bin_dir: &bin_dir,
    };
    if let Some(done) = perform(o, &source, &place, cancel).await? {
        let retired = retire_daemon(o.json).await;
        done.shown.and(retired)?;
        let names = done.binaries.join(", ");
        report(o.json, &format!("updated {names} to {}", done.version))?;
        report(
            o.json,
            &format!("Now run `{Kleya} node update HANDLE` for each paired Node. No other command reaches a \
             Node of another revision before that."),
        )?;
    }
    Ok(0)
}

/// What became of the one binary `kleya cap` or `kleya node provider` was
/// asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    Replaced,
    /// It reported the version of this `kleya` already.
    Current,
    /// Not a release binary: its trust was checked and nothing else.
    ThirdParty,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let version = env!("CARGO_PKG_VERSION");
        match self {
            Self::Installed => write!(f, "installed {version}"),
            Self::Replaced => write!(f, "replaced with {version}"),
            Self::Current => write!(f, "already at {version}"),
            Self::ThirdParty => f.write_str("third-party binary, left as it is"),
        }
    }
}

/// Create `dir` for its owner alone if it does not exist, and require it to
/// be a trusted `bin_dir`.
fn trusted_dir(dir: &Path) -> Result<()> {
    if dir.is_absolute() && !plan::present(dir)? {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    verify_trusted_bin_dir(dir)
}

/// Install the release binary of this `kleya`'s own version in `bin_dir`, in
/// place of the one there if there is one. A failure leaves `bin_dir` as it
/// was.
async fn install_named_binary(
    source: &Source,
    target: &str,
    binary: &'static ReleaseBinary,
    bin_dir: &Path,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    release::supported(target)?;
    trusted_dir(bin_dir)?;
    let exe = bin_dir.join(binary.binary);
    let replaces = plan::present(&exe)?;
    if replaces {
        verify_trusted_executable(bin_dir, binary.binary)?;
    }
    install::check_place(&exe)?;
    let work = async {
        let found = source.tagged(&current()?).await?;
        let sums = source.fetch_sums(&found).await?;
        let archives = found.archives(&sums, target, &[binary])?;
        stage(source, &found, &archives[0], target, &exe).await
    };
    let staged = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        result = work => result?,
    };
    commit(vec![staged]).await?;
    Ok(if replaces {
        Outcome::Replaced
    } else {
        Outcome::Installed
    })
}

/// Bring one release binary in `bin_dir` to the version of this `kleya`. A
/// binary Kleya does not publish is refused.
pub async fn update_binary(
    name: &str,
    bin_dir: &Path,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    let binary = release::published(name).ok_or_else(|| Error::ConfigInvalid {
        reason: format!("Kleya does not publish {name}, so it cannot install or update it"),
    })?;
    if plan::present(&bin_dir.join(name))? {
        let path = verify_trusted_executable(bin_dir, name)?;
        let now = current()?;
        let same = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Error::UserAborted),
            same = plan::reports(&path, name, &now) => same,
        };
        if same {
            return Ok(Outcome::Current);
        }
    }
    install_named_binary(&Source::from_env()?, TARGET, binary, bin_dir, cancel).await
}

/// As [`update_binary`], but a third-party binary that is present is only
/// checked to be trusted.
pub async fn enable_binary(
    name: &str,
    bin_dir: &Path,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    if release::published(name).is_some() {
        return update_binary(name, bin_dir, cancel).await;
    }
    if !plan::present(&bin_dir.join(name))? {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "{name} is not in {}, and Kleya does not publish it: install it there yourself",
                bin_dir.display()
            ),
        });
    }
    verify_trusted_executable(bin_dir, name)?;
    Ok(Outcome::ThirdParty)
}

#[cfg(test)]
mod tests;
