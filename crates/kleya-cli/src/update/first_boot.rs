//! The binaries that a launched Node downloads on first boot, with the digests that the
//! release of this `kleya` publishes for them in `SHA256SUMS`.
//!
//! A Node must run the revision of the `kleya` that controls it. So the binaries come from the
//! release that this `kleya` is, or, for a development build, from the configuration.
use super::{
    current,
    release::{failed, listed, Source, SHA256_SUMS},
};
use kleya_core::{Error, PluginName, Result};
use node_core::{ArtifactTarget, ReleaseArtifact, RELEASE_ARTIFACTS_MAX};
use semver::Version;
use serde_json::Value;
use std::io::ErrorKind;
use tokio_util::sync::CancellationToken;

/// Where every release binary is published, below `v<version>/`.
const DOWNLOADS: &str = "https://dl.kleya.dev/releases";
/// The binaries that a Node may need.
const BINARIES: [&str; 5] = [
    "kleyad",
    "kleya-noded",
    "kleya",
    "kleya-spaced",
    "kleya-enroll-aws",
];
/// The architectures that `[providers.<name>.artifacts]` can name.
const ARCHITECTURES: [&str; 2] = ["arm64", "x86_64"];
/// The shortest abbreviation of a commit that is taken for that commit.
const REVISION_HEX_MIN: usize = 12;

const _: () = assert!(BINARIES.len() * ArtifactTarget::ALL.len() <= RELEASE_ARTIFACTS_MAX);

/// How many architectures the configuration of a provider names binaries for.
fn configured(provider_config: &Value) -> usize {
    let artifacts = &provider_config["artifacts"];
    let named = ARCHITECTURES
        .iter()
        .filter(|arch| !artifacts[**arch].is_null());
    named.count()
}

/// Whether `revision` names a commit. That of a binary built from changed sources, or from no
/// checkout, does not.
fn names_commit(revision: &str) -> bool {
    revision.len() >= REVISION_HEX_MIN && revision.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The binaries that `sums`, the `SHA256SUMS` of release `version`, lists for Nodes. One error
/// names every binary that it does not list.
fn from_sums(sums: &str, version: &Version) -> Result<Vec<ReleaseArtifact>> {
    let mut found = Vec::with_capacity(BINARIES.len() * ArtifactTarget::ALL.len());
    let mut missing = Vec::new();
    for target in ArtifactTarget::ALL {
        for binary in BINARIES {
            let name = format!("{binary}-{}", target.triple());
            match listed(sums, &name) {
                Some(sha256) => found.push(ReleaseArtifact {
                    binary: binary.to_owned(),
                    target,
                    url: format!("{DOWNLOADS}/v{version}/{name}"),
                    sha256,
                }),
                None => missing.push(name),
            }
        }
    }
    if !missing.is_empty() {
        return Err(failed(format!(
            "{SHA256_SUMS} of release v{version} lists no digest for: {}",
            missing.join(", ")
        )));
    }
    assert_eq!(found.len(), BINARIES.len() * ArtifactTarget::ALL.len());
    Ok(found)
}

/// The binaries of release `version` if `revision` is its commit, or nothing for a
/// development build.
async fn of_release(
    source: &Source,
    version: &Version,
    revision: &str,
) -> Result<Option<Vec<ReleaseArtifact>>> {
    if !names_commit(revision) {
        return Ok(None);
    }
    let release = match source.tagged(version).await {
        Ok(release) => release,
        Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !source.commit(&release.tag).await?.starts_with(revision) {
        return Ok(None);
    }
    let sums = source.fetch_sha256_sums(&release).await?;
    from_sums(&sums, version).map(Some)
}

/// `source` is made only if the configuration leaves something to ask it, so that a faulty
/// endpoint does not end a launch without that need.
async fn resolve(
    source: impl FnOnce() -> Result<Source>,
    version: &Version,
    revision: &str,
    provider: &PluginName,
    provider_config: &Value,
) -> Result<Vec<ReleaseArtifact>> {
    let configured = configured(provider_config);
    if configured == ARCHITECTURES.len() {
        return Ok(Vec::new());
    }
    if let Some(found) = of_release(&source()?, version, revision).await? {
        return Ok(found);
    }
    if configured == 0 {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "this kleya ({version}, revision {revision}) is a development build, and a Node \
                 with the binaries of a release would be refused as another revision. Build the \
                 Linux binaries from the same commit, and name them in \
                 [providers.{provider}.artifacts.arm64] or [providers.{provider}.artifacts.x86_64]"
            ),
        });
    }
    Ok(Vec::new())
}

/// The release binaries for a Node of `provider`. Empty if the configuration names binaries
/// for every architecture, or for one and this `kleya` is a development build.
///
/// # Errors
///
/// [`Error::ConfigInvalid`] for a development build without configured binaries, and
/// [`Error::Io`] if the release cannot be read or lacks a binary.
pub async fn release_artifacts(
    provider: &PluginName,
    provider_config: &Value,
    revision: &str,
    cancel: &CancellationToken,
) -> Result<Vec<ReleaseArtifact>> {
    let version = current()?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        found = resolve(Source::from_env, &version, revision, provider, provider_config) => found,
    }
}

#[cfg(test)]
mod tests;
