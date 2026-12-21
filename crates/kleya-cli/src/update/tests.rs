use super::release::tests::{Server, TARGET};
use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

const OLD: &str = "#!/bin/sh\necho the executable before the update\n";

fn options(yes: bool) -> Options {
    Options {
        check: false,
        yes,
        pre: false,
        version: None,
        json: false,
    }
}

fn script(version: &str) -> String {
    format!("#!/bin/sh\necho kleya {version}\n")
}

/// A version no release of this binary will reach, and one below any.
const NEWER: &str = "999.0.0";
const OLDER: &str = "0.0.1";

fn installed(dir: &Path) -> Result<std::path::PathBuf> {
    let exe = dir.join("kleya");
    fs::write(&exe, OLD)?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    Ok(exe)
}

fn text(result: Result<impl Sized>) -> String {
    result.err().map_or_default(|e| e.to_string())
}

fn found(version: &str) -> Result<Release> {
    Ok(Release {
        tag: format!("v{version}"),
        version: release::version(version)?,
        prerelease: false,
        assets: Vec::new(),
    })
}

#[test]
fn only_a_newer_release_or_a_named_one_is_installed() -> Result<()> {
    let now = release::version("1.2.0")?;
    let same = Decision::Current(Some(now.clone()));
    assert_eq!(
        decide(&now, Some(&found("1.3.0")?), false),
        Decision::Install
    );
    assert_eq!(decide(&now, Some(&found("1.2.0")?), false), same);
    // Named, it is the one installed, whatever else is published: it is
    // not called the newest release.
    assert_eq!(
        decide(&now, Some(&found("1.2.0")?), true),
        Decision::Installed
    );
    let older = Decision::Current(Some(release::version("1.1.0")?));
    assert_eq!(decide(&now, Some(&found("1.1.0")?), false), older);
    assert_eq!(
        decide(&now, Some(&found("1.1.0")?), true),
        Decision::Install
    );
    assert_eq!(decide(&now, None, false), Decision::Current(None));
    // A release candidate is older than the release it leads to.
    let candidate = release::version("1.2.0-rc.1")?;
    assert_eq!(
        decide(&candidate, Some(&found("1.2.0")?), false),
        Decision::Install
    );
    Ok(())
}

#[test]
fn nothing_is_replaced_without_a_yes_and_never_unasked() {
    let never = || -> Result<bool> { Err(failed("asked")) };
    assert!(agree(true, false, never).is_ok());
    assert!(agree(true, true, never).is_ok());
    // No terminal and no flag: refused, and the question is never put.
    assert!(matches!(
        agree(false, false, never),
        Err(Error::ConfigInvalid { .. })
    ));
    assert!(agree(false, true, || Ok(true)).is_ok());
    assert!(matches!(
        agree(false, true, || Ok(false)),
        Err(Error::UserAborted)
    ));
    assert!(agree(false, true, never).is_err());
}

#[test]
fn this_build_names_its_version_and_a_target() -> Result<()> {
    assert_eq!(current()?.to_string(), env!("CARGO_PKG_VERSION"));
    assert!(TARGET.split('-').count() >= 3, "{TARGET}");
    Ok(())
}

#[tokio::test]
async fn a_newer_release_replaces_the_executable_and_keeps_its_mode() -> Result<()> {
    let server = Server::start().await?;
    server.publish("v0.0.2", &script("0.0.2"))?;
    server.publish(&format!("v{NEWER}"), &script(NEWER))?;
    let dir = tempfile::tempdir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    let to = perform(&options(true), &source, TARGET, Some(&exe)).await?;
    assert_eq!(to, Some(release::version(NEWER)?));
    assert_eq!(fs::read_to_string(&exe)?, script(NEWER));
    assert_eq!(fs::metadata(&exe)?.permissions().mode() & 0o7777, 0o700);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

/// The directory a download is unpacked in may forbid running anything, as
/// a `noexec` temporary directory does. The new executable is tried beside
/// the one it replaces, where executables do run. This one answers only
/// when it is run from there.
#[tokio::test]
async fn the_new_executable_is_tried_where_it_is_installed() -> Result<()> {
    let server = Server::start().await?;
    let dir = tempfile::tempdir()?;
    let exe = installed(dir.path())?;
    let only_beside = format!(
        "#!/bin/sh\ncase \"$0\" in\n'{}'/*) echo kleya {NEWER} ;;\n*) exit 1 ;;\nesac\n",
        dir.path().display()
    );
    server.publish(&format!("v{NEWER}"), &only_beside)?;
    let source = server.source()?;
    let to = perform(&options(true), &source, TARGET, Some(&exe)).await?;
    assert_eq!(to, Some(release::version(NEWER)?));
    assert_eq!(fs::read_to_string(&exe)?, only_beside);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn a_check_and_an_unconfirmed_update_download_and_change_nothing() -> Result<()> {
    let server = Server::start().await?;
    server.publish(&format!("v{NEWER}"), &script(NEWER))?;
    let dir = tempfile::tempdir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    let mut check = options(false);
    check.check = true;
    assert_eq!(perform(&check, &source, TARGET, Some(&exe)).await?, None);
    // The tests' standard input is no terminal, and no --yes was given.
    if !std::io::stdin().is_terminal() {
        let refused = perform(&options(false), &source, TARGET, Some(&exe)).await;
        assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    }
    assert_eq!(fs::read_to_string(&exe)?, OLD);
    assert!(!server.hits().iter().any(|path| path.starts_with("/dl/")));
    Ok(())
}

#[tokio::test]
async fn nothing_is_done_when_no_release_is_newer() -> Result<()> {
    let server = Server::start().await?;
    let dir = tempfile::tempdir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    // No release at all is an error from the server, not an update.
    assert!(perform(&options(true), &source, TARGET, Some(&exe))
        .await
        .is_err());
    server.publish(&format!("v{OLDER}"), &script(OLDER))?;
    let now = format!("v{}", env!("CARGO_PKG_VERSION"));
    server.publish(&now, &script(env!("CARGO_PKG_VERSION")))?;
    assert_eq!(
        perform(&options(true), &source, TARGET, Some(&exe)).await?,
        None
    );
    let mut same = options(true);
    same.version = Some(now);
    assert_eq!(perform(&same, &source, TARGET, Some(&exe)).await?, None);
    assert_eq!(fs::read_to_string(&exe)?, OLD);
    assert!(!server.hits().iter().any(|path| path.starts_with("/dl/")));
    Ok(())
}

#[tokio::test]
async fn a_named_version_is_installed_even_if_it_is_older() -> Result<()> {
    let server = Server::start().await?;
    server.publish(&format!("v{OLDER}"), &script(OLDER))?;
    server.publish(&format!("v{NEWER}"), &script(NEWER))?;
    let dir = tempfile::tempdir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    let mut named = options(true);
    named.version = Some(OLDER.into());
    let to = perform(&named, &source, TARGET, Some(&exe)).await?;
    assert_eq!(to, Some(release::version(OLDER)?));
    assert_eq!(fs::read_to_string(&exe)?, script(OLDER));
    named.version = Some("v0.0.3".into());
    let missing = text(perform(&named, &source, TARGET, Some(&exe)).await);
    assert!(missing.contains("was not found"), "{missing}");
    named.version = Some("newest".into());
    let invalid = perform(&named, &source, TARGET, Some(&exe)).await;
    assert!(matches!(invalid, Err(Error::ConfigInvalid { .. })));
    Ok(())
}

#[tokio::test]
async fn a_prerelease_is_installed_over_a_release_only_on_request() -> Result<()> {
    let server = Server::start().await?;
    let tag = format!("v{NEWER}-rc.1");
    server.publish(&tag, &script(&format!("{NEWER}-rc.1")))?;
    let dir = tempfile::tempdir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    // This build may itself be a prerelease, which is offered them unasked.
    let candidate = !current()?.pre.is_empty();
    let mut o = options(true);
    if !candidate {
        assert_eq!(perform(&o, &source, TARGET, Some(&exe)).await?, None);
        assert_eq!(fs::read_to_string(&exe)?, OLD);
    }
    o.pre = true;
    assert!(perform(&o, &source, TARGET, Some(&exe)).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_download_that_is_not_the_release_it_claims_changes_nothing() -> Result<()> {
    let server = Server::start().await?;
    let dir = tempfile::tempdir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    let tag = format!("v{NEWER}");
    // The executable runs, as some other version.
    server.publish(&tag, &script("1.0.0"))?;
    let other = text(perform(&options(true), &source, TARGET, Some(&exe)).await);
    assert!(other.contains("calls itself"), "{other}");
    // It does not run at all.
    let server = Server::start().await?;
    let source = server.source()?;
    server.publish(&tag, "#!/bin/sh\nexit 1\n")?;
    let broken = text(perform(&options(true), &source, TARGET, Some(&exe)).await);
    assert!(broken.contains("does not run here"), "{broken}");
    // Its bytes are not the ones the release published a digest for.
    let server = Server::start().await?;
    let source = server.source()?;
    let bytes = server.publish(&tag, &script(NEWER))?;
    let name = release::archive(TARGET);
    let mut changed = bytes;
    changed[0] ^= 1;
    let path = format!("/dl/{tag}/{name}");
    server.put(&path, super::release::tests::Reply::ok(changed));
    let tampered = text(perform(&options(true), &source, TARGET, Some(&exe)).await);
    assert!(tampered.contains("failed verification"), "{tampered}");
    // It publishes no BLAKE3 digest, as the releases before this one.
    let server = Server::start().await?;
    let source = server.source()?;
    let assets: [(&str, &[u8]); 1] = [(&name, b"archive")];
    server.release(&tag, &assets);
    let unverified = text(perform(&options(true), &source, TARGET, Some(&exe)).await);
    assert!(unverified.contains("publishes no BLAKE3"), "{unverified}");
    // A check says so too, where it would otherwise offer the update.
    let mut check = options(false);
    check.check = true;
    let offered = text(perform(&check, &source, TARGET, Some(&exe)).await);
    assert!(offered.contains("publishes no BLAKE3"), "{offered}");
    assert!(!server.hits().iter().any(|path| path.starts_with("/dl/")));
    assert_eq!(fs::read_to_string(&exe)?, OLD);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn an_executable_that_cannot_be_replaced_is_found_out_before_asking() -> Result<()> {
    let server = Server::start().await?;
    server.publish(&format!("v{NEWER}"), &script(NEWER))?;
    let source = server.source()?;
    let dir = tempfile::tempdir()?;
    let missing = dir.path().join("kleya");
    assert!(perform(&options(true), &source, TARGET, Some(&missing))
        .await
        .is_err());
    // x86_64 macOS builds from source but has no release to update from.
    for target in ["wasm32-wasip1", "x86_64-apple-darwin"] {
        let unsupported = text(perform(&options(true), &source, target, None).await);
        let expected = format!("no release is published for {target}");
        assert!(unsupported.contains(&expected), "{unsupported}");
    }
    assert!(!server.hits().iter().any(|path| path.starts_with("/dl/")));
    Ok(())
}
