use super::*;
use crate::update::release::{
    tests::{Reply, Server},
    REPOSITORY,
};
use kleya_core::limits::RELEASE_SUMS_BYTES_MAX;
use serde_json::json;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const VERSION: &str = "9.8.7";

/// `SHA256SUMS` of a release that has every binary, among other files.
fn sums() -> String {
    let mut sums = format!("{}  install.sh\n", "f".repeat(64));
    for target in ArtifactTarget::ALL {
        for (index, binary) in BINARIES.iter().enumerate() {
            let digest = format!("{index}").repeat(64);
            sums.extend([&digest, "  ", *binary, "-", target.triple(), "\n"]);
        }
    }
    sums
}

/// A release of [`COMMIT`] with these files.
async fn serving(assets: &[(&str, &[u8])]) -> Result<Server> {
    let server = Server::start().await?;
    server.release(&format!("v{VERSION}"), assets);
    let commit = format!("/repos/{REPOSITORY}/commits/v{VERSION}");
    server.put(&commit, Reply::ok(COMMIT));
    Ok(server)
}

async fn ask(server: &Server, revision: &str, config: &Value) -> Result<Vec<ReleaseArtifact>> {
    let version = crate::update::release::version(VERSION)?;
    let provider = PluginName::new("aws")?;
    resolve(|| server.source(), &version, revision, &provider, config).await
}

fn io_error(result: Result<Vec<ReleaseArtifact>>) -> String {
    match result {
        Err(Error::Io(e)) => e.to_string(),
        other => format!("not an I/O error: {other:?}"),
    }
}

#[tokio::test]
async fn a_release_gives_every_binary_for_both_targets() -> Result<()> {
    let server = serving(&[(SHA256_SUMS, sums().as_bytes())]).await?;
    let found = ask(&server, &COMMIT[..12], &json!({})).await?;
    assert_eq!(found.len(), 10);
    for artifact in &found {
        artifact.validate()?;
        let name = format!("{}-{}", artifact.binary, artifact.target.triple());
        let url = format!("https://dl.kleya.dev/releases/v9.8.7/{name}");
        assert_eq!(artifact.url, url);
        let index = BINARIES.iter().position(|b| *b == artifact.binary);
        assert_eq!(
            index.map(|i| i.to_string().repeat(64)),
            Some(artifact.sha256.clone())
        );
    }
    // One configured architecture leaves the other to the release.
    let one = json!({"artifacts": {"arm64": {}, "x86_64": null}});
    assert_eq!(ask(&server, COMMIT, &one).await?, found);
    Ok(())
}

#[tokio::test]
async fn a_configuration_for_both_architectures_asks_nobody() -> Result<()> {
    let server = serving(&[(SHA256_SUMS, sums().as_bytes())]).await?;
    let both = json!({"artifacts": {"arm64": {}, "x86_64": {}}});
    assert_eq!(ask(&server, COMMIT, &both).await?, []);
    assert_eq!(server.hits(), [""; 0]);
    Ok(())
}

#[tokio::test]
async fn a_development_build_needs_configured_binaries() -> Result<()> {
    let other_commit = "f".repeat(12);
    let released = serving(&[(SHA256_SUMS, sums().as_bytes())]).await?;
    let unreleased = Server::start().await?;
    let dirty = format!("{}-dirty", &COMMIT[..12]);
    for (server, revision, asked) in [
        (&released, other_commit.as_str(), true),
        (&unreleased, &COMMIT[..12], true),
        (&released, dirty.as_str(), false),
        (&released, "unknown", false),
        (&released, &COMMIT[..11], false),
        (&released, "", false),
    ] {
        let before = server.hits().len();
        let refused = ask(server, revision, &json!({})).await;
        let Err(Error::ConfigInvalid { reason }) = refused else {
            return Err(failed(format!("{revision}: {refused:?}")));
        };
        assert!(reason.contains("development build"), "{reason}");
        assert!(
            reason.contains("[providers.aws.artifacts.arm64]"),
            "{reason}"
        );
        assert_eq!(server.hits().len() > before, asked, "{revision}");
        // The configuration names what this architecture needs, so nothing is added to it.
        let one = json!({"artifacts": {"x86_64": {}}});
        assert_eq!(ask(server, revision, &one).await?, []);
    }
    assert!(!released
        .hits()
        .iter()
        .any(|path| path.ends_with(SHA256_SUMS)));
    Ok(())
}

#[tokio::test]
async fn a_release_that_cannot_be_read_is_not_taken_for_a_development_build() -> Result<()> {
    let server = serving(&[]).await?;
    let refused = io_error(ask(&server, COMMIT, &json!({})).await);
    assert!(refused.contains("publishes no SHA256SUMS"), "{refused}");

    server.release(&format!("v{VERSION}"), &[(SHA256_SUMS, b"\xff")]);
    let refused = io_error(ask(&server, COMMIT, &json!({})).await);
    assert!(refused.contains("is not text"), "{refused}");

    let root = format!("/repos/{REPOSITORY}");
    for path in [
        format!("{root}/commits/v{VERSION}"),
        format!("{root}/releases/tags/v{VERSION}"),
    ] {
        server.put(&path, Reply::status(503));
        let refused = io_error(ask(&server, COMMIT, &json!({})).await);
        assert!(refused.contains("503"), "{refused}");
    }
    Ok(())
}

#[tokio::test]
async fn the_list_of_digests_has_a_largest_size() -> Result<()> {
    let largest = usize::try_from(RELEASE_SUMS_BYTES_MAX).unwrap_or(usize::MAX);
    for (size, valid) in [(largest - 1, true), (largest, true), (largest + 1, false)] {
        let mut sums = sums();
        sums.extend(std::iter::repeat_n('#', size - sums.len()));
        assert_eq!(sums.len(), size);
        let server = serving(&[(SHA256_SUMS, sums.as_bytes())]).await?;
        let found = ask(&server, COMMIT, &json!({})).await;
        assert_eq!(found.is_ok(), valid, "{size}");
        if !valid {
            assert!(io_error(found).contains("larger than expected"));
        }
    }
    Ok(())
}

#[test]
fn every_missing_binary_is_named_in_one_error() {
    let version = Version::new(9, 8, 7);
    let whole = sums();
    assert!(from_sums(&whole, &version).is_ok());
    let gone = ["  kleyad-x86_64", "  kleya-spaced-aarch64"];
    let kept = |line: &&str| !gone.iter().any(|name| line.contains(name));
    let some: Vec<_> = whole.lines().filter(kept).collect();
    let refused = io_error(from_sums(&some.join("\n"), &version));
    assert!(
        refused.contains("kleyad-x86_64-unknown-linux-gnu"),
        "{refused}"
    );
    assert!(
        refused.contains("kleya-spaced-aarch64-unknown-linux-gnu"),
        "{refused}"
    );
    assert!(!refused.contains("kleya-noded"), "{refused}");
    // The archive of a package is not the binary.
    let archives = whole.replace("linux-gnu\n", "linux-gnu.tar.xz\n");
    assert!(from_sums(&archives, &version).is_err());
}

#[tokio::test]
async fn an_interrupt_ends_the_search_for_the_release() -> Result<()> {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let both = json!({"artifacts": {"arm64": {}, "x86_64": {}}});
    let ended = release_artifacts(&PluginName::new("aws")?, &both, COMMIT, &cancel).await;
    assert!(matches!(ended, Err(Error::UserAborted)));
    Ok(())
}
