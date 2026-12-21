//! `kleya update`: multi-binary release updater verified against `blake3.sum`
//! over TLS 1.3 (`X25519MLKEM768` preferred).
//!
//! Coordinates atomic replacement of `kleya`, `kleyad`, and any locally installed
//! first-party capability or plugin binaries (`kleya-spaced`, `kleya-noded`,
//! `kleya-node-*`, `kleya-enroll-*`, `kleya-auth-*`) without killing active
//! `kleya-spaced` mounts (`stage-only`).

pub mod archive;
pub mod install;
pub mod release;

use crate::{
    bus::{
        resolve_bin_dir, resolve_runtime_paths, stop_local_kleyad, DaemonHalt, KleyadBus,
        LOCAL_REVISION,
    },
    envelope::{print_json_data, BinaryUpdateAction, BinaryUpdateEntry, UpdatePlan},
};
use kleya_core::{Blake3Digest, Error, ParsedConfig, Result};
use kleya_ipc::ensure_private_dir;
use release::{failed, Release, Source};
use semver::Version;
use std::{
    fs,
    io::IsTerminal as _,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

/// The target this binary was built for, set by `build.rs`.
pub const TARGET: &str = env!("KLEYA_TARGET");

/// Candidate first-party companion binaries updated alongside `kleya` when present in `bin_dir`.
const COMPANION_BINARIES: [&str; 5] = [
    "kleyad",
    "kleya-noded",
    "kleya-spaced",
    "kleya-node-aws",
    "kleya-enroll-aws",
];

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

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Nothing newer is published. Holds the newest that is, if any.
    Current(Option<Version>),
    /// The version the operator named is the one that runs.
    Installed,
    Install,
}

/// Whether `found` replaces `current`.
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

/// Agree to a change. Without a terminal to ask on, only `--yes` agrees.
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

/// Discover locally installed managed companion binaries in `bin_dir`.
#[must_use]
pub fn discover_installed_companions(bin_dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for name in COMPANION_BINARIES {
        if bin_dir.join(name).is_file() {
            found.push(name.to_owned());
        }
    }
    if let Ok(entries) = fs::read_dir(bin_dir) {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let is_plugin = name.starts_with("kleya-node-")
                || name.starts_with("kleya-enroll-")
                || name.starts_with("kleya-auth-");
            if is_plugin && entry.path().is_file() && !found.contains(&name) {
                found.push(name);
            }
        }
    }
    found.sort();
    found
}

/// Build a canonical [`UpdatePlan`] covering `kleya` plus all installed companion binaries
/// published in `found`'s `blake3.sum`.
pub fn build_update_plan(
    now: &Version,
    found: &Release,
    sums_text: &str,
    target: &str,
    bin_dir: Option<&Path>,
    spaces_mounted: bool,
) -> Result<UpdatePlan> {
    let mut entries = Vec::new();
    let kleya_archive = release::binary_archive("kleya", target);
    let kleya_digest = release::listed(sums_text, &kleya_archive).ok_or_else(|| {
        failed(format!(
            "{} of release {} lists no digest for {kleya_archive}",
            release::SUMS,
            found.tag
        ))
    })?;
    entries.push(BinaryUpdateEntry {
        binary: "kleya".into(),
        target: target.to_owned(),
        archive: kleya_archive,
        blake3: Blake3Digest::new(kleya_digest)?,
        action: BinaryUpdateAction::Replace,
    });

    if let Some(dir) = bin_dir {
        for binary in discover_installed_companions(dir) {
            let archive_name = release::binary_archive(&binary, target);
            if let Some(digest) = release::listed(sums_text, &archive_name) {
                let action = if binary == "kleya-spaced" && spaces_mounted {
                    BinaryUpdateAction::StageOnly
                } else {
                    BinaryUpdateAction::Replace
                };
                entries.push(BinaryUpdateEntry {
                    binary,
                    target: target.to_owned(),
                    archive: archive_name,
                    blake3: Blake3Digest::new(digest)?,
                    action,
                });
            }
        }
    }

    Ok(UpdatePlan {
        current_version: now.to_string(),
        target_version: found.version.to_string(),
        entries,
    })
}

/// Download, verify, and atomically install one named binary into `bin_dir`
/// (used by `kleya cap enable` and `kleya node provider enable`).
pub async fn install_named_binary(
    binary: &str,
    bin_dir: &Path,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let source = Source::from_env()?;
    let now = current()?;
    let found = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        res = source.tagged(&now) => res,
    }?;
    release::supported(TARGET)?;
    ensure_private_dir(bin_dir)?;
    let work = tempfile::tempdir()?;
    let archive_name = release::binary_archive(binary, TARGET);
    let packed = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        res = source.download_named(&found, &archive_name, TARGET, work.path()) => res?,
    };
    let extracted = archive::extract_binary(&packed, binary, TARGET, work.path()).await?;
    let dest = bin_dir.join(binary);
    if !dest.exists() {
        fs::write(&dest, b"")?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?;
    }
    let dest_clone = dest.clone();
    tokio::task::spawn_blocking(move || install::replace(&dest_clone, &extracted))
        .await
        .map_err(|_| failed("binary install task interrupted"))??;
    Ok(dest)
}

/// Download, verify and unpack the release's `kleya` executable, try it beside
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

/// Stop local `kleyad` if idle so the next command starts the updated version.
async fn retire_daemon() {
    let Ok(paths) = resolve_runtime_paths() else {
        return;
    };
    match stop_local_kleyad(&paths, true).await {
        Ok(DaemonHalt::Stopped) => println!("stopped the local kleyad of the previous version"),
        Ok(DaemonHalt::Absent) | Err(_) => (),
        Ok(DaemonHalt::Busy) => println!(
            "local kleyad has active capabilities running: run `kleya daemon stop` \
             when ready to switch to the updated daemon"
        ),
    }
}

fn after(from: &Version, to: &Version) {
    println!("updated kleya {from} to {to}");
    println!(
        "Paired remote Nodes can be updated with `kleya node update HANDLE` or \
         `kleya cap update --node HANDLE`."
    );
}

/// Execute the update plan, returning the installed version if binaries were replaced.
async fn perform(
    o: &Options,
    source: &Source,
    target: &str,
    exe: Option<&Path>,
) -> Result<Option<Version>> {
    let now = current()?;
    let found = find(source, o, &now).await?;
    if !o.json {
        println!("current: {now} (revision {LOCAL_REVISION})");
    }
    match decide(&now, found.as_ref(), o.version.is_some()) {
        Decision::Installed => {
            if !o.json {
                println!("kleya {now} is already installed");
            }
            return Ok(None);
        }
        Decision::Current(Some(newest)) if newest == now => {
            if !o.json {
                println!("kleya {now} is the newest release");
            }
            return Ok(None);
        }
        Decision::Current(newest) => {
            if !o.json {
                let newest = newest.map_or_else(|| "none".to_owned(), |v| v.to_string());
                println!("newest release: {newest}\nkleya {now} is up to date");
            }
            return Ok(None);
        }
        Decision::Install => (),
    }
    let found = found.ok_or_else(|| failed("no release was found"))?;
    release::supported(target)?;
    found.sums()?;

    if o.check {
        if o.json {
            let sums_text = source.fetch_sums(&found).await?;
            let bin_dir = exe.and_then(Path::parent);
            let spaces_mounted = has_mounted_spaces().await;
            let plan =
                build_update_plan(&now, &found, &sums_text, target, bin_dir, spaces_mounted)?;
            print_json_data(&plan)?;
        } else {
            println!("available: {} ({})", found.version, found.tag);
            println!("run kleya update to install it");
        }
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

    let sums_text = source.fetch_sums(&found).await?;
    let bin_dir = exe.parent();
    let spaces_mounted = has_mounted_spaces().await;
    let plan = build_update_plan(&now, &found, &sums_text, target, bin_dir, spaces_mounted)?;

    install(source, &found, target, &exe).await?;

    // Also replace/stage any locally installed companion binaries included in the release plan.
    if let Some(dir) = exe.parent() {
        let work = tempfile::tempdir()?;
        for entry in plan.entries.iter().filter(|e| e.binary != "kleya") {
            let dest = dir.join(&entry.binary);
            if !dest.is_file() {
                continue;
            }
            let packed = source
                .download_named(&found, &entry.archive, target, work.path())
                .await?;
            let extracted =
                archive::extract_binary(&packed, &entry.binary, target, work.path()).await?;
            let dest_clone = dest.clone();
            tokio::task::spawn_blocking(move || install::replace(&dest_clone, &extracted))
                .await
                .map_err(|_| failed("companion update interrupted"))??;
            if entry.action == BinaryUpdateAction::StageOnly {
                eprintln!(
                    "staged {} on disk (active mounts kept running until unmount)",
                    entry.binary
                );
            }
        }
    }
    Ok(Some(found.version))
}

pub async fn run(o: &Options, cfg: &ParsedConfig, cancel: &CancellationToken) -> Result<i32> {
    let _ = resolve_bin_dir(cfg);
    let source = Source::from_env()?;
    let installed = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        result = perform(o, &source, TARGET, None) => result,
    }?;
    if let Some(to) = installed {
        retire_daemon().await;
        if !o.json {
            after(&current()?, &to);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests;
