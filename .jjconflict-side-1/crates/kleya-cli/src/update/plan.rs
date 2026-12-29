//! What an update would do: which release binaries are installed, whether each
//! reports the target version, and the archive each other one is replaced from.
//! Nothing here changes a file.
use super::{
    archive,
    release::{failed, Release, ReleaseBinary, KLEYA, RELEASE_BINARIES},
};
use crate::envelope::{BinaryUpdateAction, BinaryUpdateEntry, UpdatePlan};
use kleya_core::{CapabilityName, Error, PluginName, Result};
use kleya_ipc::verify_trusted_executable;
use semver::Version;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// A release binary found in `capabilities.bin_dir`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledBinary {
    pub binary: &'static ReleaseBinary,
    pub path: PathBuf,
    /// Whether it reports the target version.
    pub current: bool,
}

/// Whether anything is at `path`, a dangling symbolic link included.
pub fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(failed(format!("cannot read {}: {e}", path.display()))),
    }
}

/// The line a release binary answers `--version` with.
#[must_use]
pub fn version_line(binary: &str, version: &Version) -> String {
    format!("{binary} {version}")
}

/// Whether the trusted executable at `path` reports `version`. One that
/// answers anything else, or does not answer, counts as another version.
pub async fn reports(path: &Path, binary: &str, version: &Version) -> bool {
    let said = archive::says(path, &["--version"]).await;
    said.is_ok_and(|said| said == version_line(binary, version))
}

/// Every release binary in `bin_dir` other than `kleya`, which is the running
/// process and need not be there. Each is run only after it has passed the
/// trusted executable check, and one that does not pass stops the update.
pub async fn installed_binaries(bin_dir: &Path, version: &Version) -> Result<Vec<InstalledBinary>> {
    let mut found = Vec::new();
    for binary in RELEASE_BINARIES.iter().filter(|b| b.binary != KLEYA) {
        let path = bin_dir.join(binary.binary);
        if !present(&path)? {
            continue;
        }
        let path = verify_trusted_executable(bin_dir, binary.binary).map_err(|e| match e {
            Error::Io(e) => failed(format!(
                "{} cannot be updated: {e}. Nothing was replaced",
                path.display()
            )),
            other => other,
        })?;
        found.push(InstalledBinary {
            current: reports(&path, binary.binary, version).await,
            binary,
            path,
        });
    }
    assert!(found.len() < RELEASE_BINARIES.len());
    Ok(found)
}

/// Whether `name` is that of a capability daemon or plugin Kleya does not
/// publish.
fn is_third_party(name: &str) -> bool {
    if super::release::published(name).is_some() {
        return false;
    }
    let Some(rest) = name.strip_prefix("kleya-") else {
        return false;
    };
    let plugin = ["node-", "enroll-", "auth-"]
        .iter()
        .filter_map(|kind| rest.strip_prefix(kind))
        .any(|slug| PluginName::new(slug).is_ok());
    let capability = rest
        .strip_suffix('d')
        .is_some_and(|cap| CapabilityName::new(cap).is_ok());
    plugin || capability
}

/// The third-party `kleya-*` binaries in `bin_dir`, sorted.
#[must_use]
pub fn third_party_binaries(bin_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(bin_dir) else {
        return Vec::new();
    };
    let mut found: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_third_party(name))
        .collect();
    found.sort();
    found
}

/// The plan that moves `kleya`, which runs as `now`, and every binary in
/// `installed` to release `found`. `sums` is the release's `blake3.sum`, which
/// is not read if every binary is current.
pub fn build_update_plan(
    now: &Version,
    found: &Release,
    sums: &str,
    target: &str,
    installed: &[InstalledBinary],
    spaces_mounted: bool,
) -> Result<UpdatePlan> {
    let kleya = (&RELEASE_BINARIES[0], *now == found.version);
    assert_eq!(kleya.0.binary, KLEYA);
    let all: Vec<_> = std::iter::once(kleya)
        .chain(installed.iter().map(|i| (i.binary, i.current)))
        .collect();
    let old: Vec<_> = all.iter().filter(|(_, c)| !c).map(|(b, _)| *b).collect();
    let mut archives = found.archives(sums, target, &old)?.into_iter();
    let mut entries = Vec::with_capacity(all.len());
    for (binary, current) in all {
        if current {
            entries.push(unchanged(binary, target));
            continue;
        }
        let listed = archives
            .next()
            .ok_or_else(|| failed("a binary has no archive"))?;
        assert_eq!(listed.binary, binary);
        entries.push(BinaryUpdateEntry {
            binary: binary.binary.into(),
            target: target.to_owned(),
            archive: listed.archive,
            blake3: Some(listed.blake3),
            action: if binary.binary == "kleya-spaced" && spaces_mounted {
                BinaryUpdateAction::StageOnly
            } else {
                BinaryUpdateAction::Replace
            },
        });
    }
    assert_eq!(entries.len(), installed.len() + 1);
    Ok(UpdatePlan {
        current_version: now.to_string(),
        target_version: found.version.to_string(),
        entries,
    })
}

fn unchanged(binary: &ReleaseBinary, target: &str) -> BinaryUpdateEntry {
    BinaryUpdateEntry {
        binary: binary.binary.into(),
        target: target.to_owned(),
        archive: binary.archive(target),
        blake3: None,
        action: BinaryUpdateAction::Unchanged,
    }
}

/// The plan when no release applies: `kleya` stays as it is, and no other
/// binary was compared.
#[must_use]
pub fn no_release(now: &Version, target: &str) -> UpdatePlan {
    UpdatePlan {
        current_version: now.to_string(),
        target_version: now.to_string(),
        entries: vec![unchanged(&RELEASE_BINARIES[0], target)],
    }
}

/// One line for each entry, for a person to read.
#[must_use]
pub fn lines(plan: &UpdatePlan) -> Vec<String> {
    let version = &plan.target_version;
    plan.entries
        .iter()
        .map(|e| match e.action {
            BinaryUpdateAction::Unchanged => format!("{}: unchanged at {version}", e.binary),
            BinaryUpdateAction::Replace => {
                format!("{}: replace with {version} from {}", e.binary, e.archive)
            }
            BinaryUpdateAction::StageOnly => format!(
                "{}: stage {version} from {} (mounted Spaces keep the old one until unmounted)",
                e.binary, e.archive
            ),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_binaries_no_release_publishes_are_third_party() -> Result<()> {
        for name in [
            "kleya-node-hetzner",
            "kleya-enroll-lab",
            "kleya-auth-github",
            "kleya-queued",
        ] {
            assert!(is_third_party(name), "{name}");
        }
        for binary in RELEASE_BINARIES {
            assert!(!is_third_party(binary.binary), "{}", binary.binary);
        }
        for name in [
            "kleya-",
            "kleya-d",
            "kleya-node-",
            "kleya-node-Bad\u{1b}[2J",
            "kleya-tool",
            "other",
            ".kleya-update-abcd",
        ] {
            assert!(!is_third_party(name), "{name}");
        }
        let dir = tempfile::tempdir()?;
        for name in ["kleyad", "kleya-queued", "kleya-node-hetzner", "notes"] {
            fs::write(dir.path().join(name), "x")?;
        }
        fs::create_dir(dir.path().join("kleya-node-dir"))?;
        assert_eq!(
            third_party_binaries(dir.path()),
            ["kleya-node-hetzner", "kleya-queued"]
        );
        assert_eq!(
            third_party_binaries(&dir.path().join("absent")),
            Vec::<String>::new()
        );
        Ok(())
    }

    #[test]
    fn without_a_release_the_plan_holds_kleya_alone() -> Result<()> {
        let now = super::super::release::version("0.3.0")?;
        let plan = no_release(&now, "aarch64-apple-darwin");
        assert_eq!(plan.current_version, plan.target_version);
        assert_eq!(lines(&plan), ["kleya: unchanged at 0.3.0"]);
        assert_eq!(plan.entries[0].blake3, None);
        Ok(())
    }
}
