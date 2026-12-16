//! `kleya update`: replace this executable with a published release.
//!
//! The order is fixed. Find the release, show both versions, check that the
//! executable can be replaced at all, ask, and only then download. The
//! download is verified against the BLAKE3 digest the release publishes and
//! run once before it takes the place of the running executable.
pub mod archive;
pub mod install;
pub mod release;

use crate::remote::{
    broker::{self, Halt},
    revision,
};
use kleya_core::{Error, Result};
use release::{failed, Release, Source};
use semver::Version;
use std::{io::IsTerminal as _, path::Path};
use tokio_util::sync::CancellationToken;

/// The target this binary was built for, set by `build.rs`.
pub const TARGET: &str = env!("KLEYA_TARGET");

pub struct Options {
    /// Report what would be installed and change nothing.
    pub check: bool,
    /// Do not ask.
    pub yes: bool,
    /// Consider prereleases from a release that is not one.
    pub pre: bool,
    /// Install this version, which may be an older one.
    pub version: Option<String>,
}

/// The version of this binary.
pub fn current() -> Result<Version> {
    release::version(env!("CARGO_PKG_VERSION"))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Nothing newer is published. Holds the newest that is, if any.
    Current(Option<Version>),
    /// The version the operator named is the one that runs. Newer ones may
    /// well be published.
    Installed,
    Install,
}

/// Whether `found` replaces `current`. A version the operator named is
/// installed even if it is older. Otherwise only a newer one is.
#[must_use]
pub fn decide(current: &Version, found: Option<&Release>, named: bool) -> Decision {
    match found {
        Some(r) if named && r.version == *current => Decision::Installed,
        Some(r) if r.version == *current => Decision::Current(Some(r.version.clone())),
        Some(r) if named || r.version > *current => Decision::Install,
        Some(r) => Decision::Current(Some(r.version.clone())),
        None => Decision::Current(None),
    }
}

/// Agree to a change. Without a terminal to ask on, only `--yes` agrees:
/// the change is refused, never made unasked.
pub fn agree(yes: bool, terminal: bool, ask: impl FnOnce() -> Result<bool>) -> Result<()> {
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
    if ask()? {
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

/// Download, verify and unpack the release's executable, try it beside
/// `exe`, and put it in the place of `exe`.
pub async fn install(source: &Source, found: &Release, target: &str, exe: &Path) -> Result<()> {
    let interrupted = |_| failed("the update was interrupted");
    let work = tempfile::tempdir()?;
    let packed = source.download(found, target, work.path()).await?;
    let new = archive::extract(&packed, target, work.path()).await?;
    let beside = exe.to_owned();
    let staged = tokio::task::spawn_blocking(move || install::copy(&beside, &new))
        .await
        .map_err(interrupted)??;
    let wanted = format!("kleya {}", found.version);
    let said = archive::says(&staged, &["--version"]).await?;
    if said != wanted {
        return Err(failed(format!(
            "the executable in release {} calls itself \"{said}\", not \"{wanted}\". \
             Nothing was installed",
            found.tag
        )));
    }
    let exe = exe.to_owned();
    tokio::task::spawn_blocking(move || install::promote(staged, &exe))
        .await
        .map_err(interrupted)?
}

/// A daemon started by the replaced executable still runs it. It is asked
/// to stop so that the next command starts the new one. Failing to is not
/// a failure of the update, and the next command says what to do.
async fn retire_daemon() {
    match broker::retire().await {
        Halt::Stopped => println!("stopped the local daemon of the previous version"),
        Halt::Absent => (),
        Halt::Busy => println!(
            "the local daemon of the previous version is still running: run kleya daemon stop \
             when no command is using it"
        ),
    }
}

fn after(from: &Version, to: &Version) {
    println!("updated kleya {from} to {to}");
    println!(
        "A box runs the service of the kleya that launched it. This kleya refuses a service \
         of another revision, so push the new one to each box with: kleya remote update BOX"
    );
}

/// The version installed, or none if nothing was to be done or only a
/// check was asked for.
async fn perform(
    o: &Options,
    source: &Source,
    target: &str,
    exe: Option<&Path>,
) -> Result<Option<Version>> {
    let now = current()?;
    let found = find(source, o, &now).await?;
    println!("current: {now} (revision {})", revision::LOCAL);
    match decide(&now, found.as_ref(), o.version.is_some()) {
        Decision::Installed => {
            println!("kleya {now} is already installed");
            return Ok(None);
        }
        Decision::Current(Some(newest)) if newest == now => {
            println!("kleya {now} is the newest release");
            return Ok(None);
        }
        Decision::Current(newest) => {
            let newest = newest.map_or_else(|| "none".to_owned(), |v| v.to_string());
            println!("newest release: {newest}\nkleya {now} is up to date");
            return Ok(None);
        }
        Decision::Install => (),
    }
    let found = found.ok_or_else(|| failed("no release was found"))?;
    println!("available: {} ({})", found.version, found.tag);
    release::supported(target)?;
    // Said now, before a check reports an update that would then be refused.
    found.sums()?;
    if o.check {
        println!("run kleya update to install it");
        return Ok(None);
    }
    let exe = match exe {
        Some(exe) => install::check(exe)?,
        None => install::target()?,
    };
    let question = format!("replace {} with kleya {}", exe.display(), found.version);
    agree(o.yes, std::io::stdin().is_terminal(), || {
        crate::dispatch::confirm(&question)
    })?;
    install(source, &found, target, &exe).await?;
    Ok(Some(found.version))
}

pub async fn run(o: &Options, cancel: &CancellationToken) -> Result<i32> {
    let source = Source::from_env()?;
    let installed = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        result = perform(o, &source, TARGET, None) => result,
    }?;
    if let Some(to) = installed {
        retire_daemon().await;
        after(&current()?, &to);
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
