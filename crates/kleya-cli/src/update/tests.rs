use super::release::tests::{answering, archive, Reply, Server, TARGET};
use super::*;
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt};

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
    answering(KLEYA, version)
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

/// A directory `kleya` trusts, whatever the umask of the tests is.
fn bin_dir() -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Put `body` in `dir` as the executable `name`.
fn put(dir: &Path, name: &str, body: &str) -> Result<()> {
    let exe = dir.join(name);
    fs::write(&exe, body)?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Every file of a directory and what it holds.
fn contents(dir: &Path) -> Result<BTreeMap<String, String>> {
    let mut all = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        all.insert(name, fs::read_to_string(entry.path()).unwrap_or_default());
    }
    Ok(all)
}

fn downloads(server: &Server) -> Vec<String> {
    let digests = format!("/{}", release::SUMS);
    let mut hits = server.hits();
    hits.retain(|path| path.starts_with("/dl/") && !path.ends_with(&digests));
    hits
}

async fn update_in(
    o: &Options,
    source: &Source,
    target: &str,
    exe: Option<&Path>,
    bin_dir: &Path,
) -> Result<Option<Replaced>> {
    let place = Place {
        target,
        exe,
        bin_dir,
    };
    perform(o, source, &place, &CancellationToken::new()).await
}

/// Update the `kleya` at `exe` and what is beside it, and return the version
/// it was replaced with.
async fn update(o: &Options, source: &Source, exe: &Path) -> Result<Option<Version>> {
    let dir = exe.parent().unwrap_or(exe);
    let done = update_in(o, source, TARGET, Some(exe), dir).await?;
    done.map(|done| release::version(&done.version)).transpose()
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
fn only_a_release_that_is_not_older_or_a_named_one_applies() -> Result<()> {
    let now = release::version("1.2.0")?;
    assert!(applies(&now, &found("1.3.0")?, false));
    // The other binaries are compared with the release `kleya` is from.
    assert!(applies(&now, &found("1.2.0")?, false));
    assert!(!applies(&now, &found("1.1.0")?, false));
    assert!(applies(&now, &found("1.1.0")?, true));
    // A release candidate is older than the release it leads to.
    let candidate = release::version("1.2.0-rc.1")?;
    assert!(applies(&candidate, &found("1.2.0")?, false));
    assert!(!applies(&now, &found("1.2.0-rc.1")?, false));
    Ok(())
}

#[tokio::test]
async fn nothing_is_replaced_without_a_yes_and_never_unasked() {
    let never = || async { Err::<bool, _>(failed("asked")) };
    assert!(agree(true, false, never()).await.is_ok());
    assert!(agree(true, true, never()).await.is_ok());
    // No terminal and no flag: refused, and the question is never put.
    let refused = agree(false, false, never()).await;
    assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    assert!(agree(false, true, async { Ok(true) }).await.is_ok());
    let declined = agree(false, true, async { Ok(false) }).await;
    assert!(matches!(declined, Err(Error::UserAborted)));
    assert!(agree(false, true, never()).await.is_err());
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
    let dir = bin_dir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    let to = update(&options(true), &source, &exe).await?;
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
    let dir = bin_dir()?;
    let exe = installed(dir.path())?;
    let only_beside = format!(
        "#!/bin/sh\ncase \"$0\" in\n'{}'/*) echo kleya {NEWER} ;;\n*) exit 1 ;;\nesac\n",
        dir.path().display()
    );
    server.publish(&format!("v{NEWER}"), &only_beside)?;
    let source = server.source()?;
    let to = update(&options(true), &source, &exe).await?;
    assert_eq!(to, Some(release::version(NEWER)?));
    assert_eq!(fs::read_to_string(&exe)?, only_beside);
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn a_check_and_an_unconfirmed_update_download_and_change_nothing() -> Result<()> {
    let server = Server::start().await?;
    server.publish(&format!("v{NEWER}"), &script(NEWER))?;
    let dir = bin_dir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    let mut check = options(false);
    check.check = true;
    assert_eq!(update(&check, &source, &exe).await?, None);
    // The tests' standard input is no terminal, and no --yes was given.
    if !std::io::stdin().is_terminal() {
        let refused = update(&options(false), &source, &exe).await;
        assert!(matches!(refused, Err(Error::ConfigInvalid { .. })));
    }
    assert_eq!(fs::read_to_string(&exe)?, OLD);
    // The digests are read to say what would be replaced. No archive is.
    assert_eq!(downloads(&server), [""; 0]);
    Ok(())
}

#[tokio::test]
async fn nothing_is_done_when_no_release_is_newer() -> Result<()> {
    let server = Server::start().await?;
    let dir = bin_dir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    // No release at all is an error from the server, not an update.
    assert!(update(&options(true), &source, &exe).await.is_err());
    server.publish(&format!("v{OLDER}"), &script(OLDER))?;
    let now = format!("v{}", env!("CARGO_PKG_VERSION"));
    server.publish(&now, &script(env!("CARGO_PKG_VERSION")))?;
    assert_eq!(update(&options(true), &source, &exe).await?, None);
    let mut same = options(true);
    same.version = Some(now);
    assert_eq!(update(&same, &source, &exe).await?, None);
    assert_eq!(fs::read_to_string(&exe)?, OLD);
    assert!(!server.hits().iter().any(|path| path.starts_with("/dl/")));
    Ok(())
}

#[tokio::test]
async fn a_named_version_is_installed_even_if_it_is_older() -> Result<()> {
    let server = Server::start().await?;
    server.publish(&format!("v{OLDER}"), &script(OLDER))?;
    server.publish(&format!("v{NEWER}"), &script(NEWER))?;
    let dir = bin_dir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    let mut named = options(true);
    named.version = Some(OLDER.into());
    let to = update(&named, &source, &exe).await?;
    assert_eq!(to, Some(release::version(OLDER)?));
    assert_eq!(fs::read_to_string(&exe)?, script(OLDER));
    named.version = Some("v0.0.3".into());
    let missing = text(update(&named, &source, &exe).await);
    assert!(missing.contains("was not found"), "{missing}");
    named.version = Some("newest".into());
    let invalid = update(&named, &source, &exe).await;
    assert!(matches!(invalid, Err(Error::ConfigInvalid { .. })));
    Ok(())
}

#[tokio::test]
async fn a_prerelease_is_installed_over_a_release_only_on_request() -> Result<()> {
    let server = Server::start().await?;
    let tag = format!("v{NEWER}-rc.1");
    server.publish(&tag, &script(&format!("{NEWER}-rc.1")))?;
    let dir = bin_dir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    // This build may itself be a prerelease, which is offered them unasked.
    let candidate = !current()?.pre.is_empty();
    let mut o = options(true);
    if !candidate {
        assert_eq!(update(&o, &source, &exe).await?, None);
        assert_eq!(fs::read_to_string(&exe)?, OLD);
    }
    o.pre = true;
    assert!(update(&o, &source, &exe).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_download_that_is_not_the_release_it_claims_changes_nothing() -> Result<()> {
    let server = Server::start().await?;
    let dir = bin_dir()?;
    let exe = installed(dir.path())?;
    let source = server.source()?;
    let tag = format!("v{NEWER}");
    // The executable runs, as some other version.
    server.publish(&tag, &script("1.0.0"))?;
    let other = text(update(&options(true), &source, &exe).await);
    assert!(other.contains("calls itself"), "{other}");
    // It does not run at all.
    let server = Server::start().await?;
    let source = server.source()?;
    server.publish(&tag, "#!/bin/sh\nexit 1\n")?;
    let broken = text(update(&options(true), &source, &exe).await);
    assert!(broken.contains("does not run here"), "{broken}");
    // Its bytes are not the ones the release published a digest for.
    let server = Server::start().await?;
    let source = server.source()?;
    let bytes = server.publish(&tag, &script(NEWER))?;
    let name = archive(TARGET);
    let mut changed = bytes;
    changed[0] ^= 1;
    let path = format!("/dl/{tag}/{name}");
    server.put(&path, Reply::ok(changed));
    let tampered = text(update(&options(true), &source, &exe).await);
    assert!(tampered.contains("failed verification"), "{tampered}");
    // It publishes no BLAKE3 digest, as the releases before this one.
    let server = Server::start().await?;
    let source = server.source()?;
    let assets: [(&str, &[u8]); 1] = [(&name, b"archive")];
    server.release(&tag, &assets);
    let unverified = text(update(&options(true), &source, &exe).await);
    assert!(unverified.contains("publishes no BLAKE3"), "{unverified}");
    // A check says so too, where it would otherwise offer the update.
    let mut check = options(false);
    check.check = true;
    let offered = text(update(&check, &source, &exe).await);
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
    let dir = bin_dir()?;
    let missing = dir.path().join("kleya");
    assert!(update(&options(true), &source, &missing).await.is_err());
    // x86_64 macOS builds from source but has no release to update from.
    for target in ["wasm32-wasip1", "x86_64-apple-darwin"] {
        let o = options(true);
        let unsupported = text(update_in(&o, &source, target, None, dir.path()).await);
        let expected = format!("no release is published for {target}");
        assert!(unsupported.contains(&expected), "{unsupported}");
    }
    assert_eq!(downloads(&server), [""; 0]);
    Ok(())
}

const COMPANIONS: [&str; 5] = [
    "kleyad",
    "kleya-noded",
    "kleya-spaced",
    "kleya-node-aws",
    "kleya-enroll-aws",
];

/// A `bin_dir` with an old `kleya` and an old copy of every other binary.
fn all_installed(dir: &Path) -> Result<PathBuf> {
    for name in COMPANIONS {
        put(dir, name, &answering(name, OLDER))?;
    }
    installed(dir)
}

#[tokio::test]
async fn every_installed_binary_is_replaced_and_a_third_party_one_is_not() -> Result<()> {
    let server = Server::start().await?;
    let tag = format!("v{NEWER}");
    server.publish(&tag, &script(NEWER))?;
    let dir = bin_dir()?;
    let exe = all_installed(dir.path())?;
    // Even a release that lists it does not make it Kleya's.
    let hetzner = "kleya-node-hetzner";
    put(dir.path(), hetzner, "third party")?;
    let at = format!("/dl/{tag}/{}", release::SUMS);
    let source = server.source()?;
    let from = source.tagged(&release::version(NEWER)?).await?;
    let mut sums = source.fetch_sums(&from).await?;
    sums = format!("{sums}{}  {hetzner}-{TARGET}.tar.xz\n", "a".repeat(64));
    server.put(&at, Reply::ok(sums));
    let done = update_in(&options(true), &source, TARGET, Some(&exe), dir.path()).await?;
    let done = done.ok_or_else(|| failed("nothing was replaced"))?;
    assert_eq!(done.binaries[..5], COMPANIONS);
    assert_eq!(done.binaries[5..], [KLEYA]);
    let mut wanted: BTreeMap<_, _> = COMPANIONS
        .iter()
        .chain([&KLEYA])
        .map(|name| ((*name).to_owned(), answering(name, NEWER)))
        .collect();
    wanted.insert(hetzner.into(), "third party".into());
    assert_eq!(contents(dir.path())?, wanted);
    assert_eq!(downloads(&server).len(), 6);
    Ok(())
}

#[tokio::test]
async fn a_release_that_lacks_an_installed_binary_is_refused() -> Result<()> {
    let server = Server::start().await?;
    server.publish_with(&format!("v{NEWER}"), |binary| {
        (binary != "kleyad").then(|| answering(binary, NEWER))
    })?;
    let source = server.source()?;
    let dir = bin_dir()?;
    let exe = all_installed(dir.path())?;
    let before = contents(dir.path())?;
    let mut check = options(false);
    check.check = true;
    for o in [&options(true), &check] {
        let refused = update(o, &source, &exe).await;
        assert!(matches!(refused, Err(Error::Io(_))));
        let refused = text(refused);
        let archive = format!("kleyad (kleya-daemon-{TARGET}.tar.xz)");
        assert!(refused.contains(&archive), "{refused}");
        assert_eq!(contents(dir.path())?, before);
    }
    assert_eq!(downloads(&server), [""; 0]);
    // The operator who no longer wants it deletes it, and may go on.
    fs::remove_file(dir.path().join("kleyad"))?;
    let to = update(&options(true), &source, &exe).await?;
    assert_eq!(to, Some(release::version(NEWER)?));
    Ok(())
}

#[tokio::test]
async fn each_binary_is_compared_by_its_own_version() -> Result<()> {
    let server = Server::start().await?;
    let now = env!("CARGO_PKG_VERSION");
    server.publish(&format!("v{now}"), &script(now))?;
    let source = server.source()?;
    let dir = bin_dir()?;
    // `kleya` is somewhere else than the binaries it is updated with.
    let elsewhere = bin_dir()?;
    let exe = installed(elsewhere.path())?;
    put(dir.path(), "kleyad", &answering("kleyad", OLDER))?;
    put(dir.path(), "kleya-noded", &answering("kleya-noded", now))?;
    let o = options(true);
    let done = update_in(&o, &source, TARGET, Some(&exe), dir.path()).await?;
    let done = done.ok_or_else(|| failed("nothing was replaced"))?;
    assert_eq!(done.binaries, ["kleyad"]);
    assert_eq!(done.version, now);
    assert_eq!(fs::read_to_string(&exe)?, OLD);
    let after = contents(dir.path())?;
    assert_eq!(after["kleyad"], answering("kleyad", now));
    assert_eq!(after.len(), 2);
    assert_eq!(downloads(&server).len(), 1);
    // Now all are current: not even the digests are read again.
    let hits = |all: Vec<String>| all.iter().filter(|p| p.starts_with("/dl/")).count();
    let before = hits(server.hits());
    let done = update_in(&o, &source, TARGET, Some(&exe), dir.path()).await?;
    assert!(done.is_none());
    assert_eq!(hits(server.hits()), before);
    assert_eq!(contents(dir.path())?, after);
    Ok(())
}

#[tokio::test]
async fn one_binary_that_cannot_be_verified_replaces_none() -> Result<()> {
    let tag = format!("v{NEWER}");
    let dir = bin_dir()?;
    let exe = all_installed(dir.path())?;
    let before = contents(dir.path())?;
    // The last one staged before `kleya` is of another version.
    let server = Server::start().await?;
    server.publish_with(&tag, |binary| {
        let version = if binary == "kleya-enroll-aws" {
            OLDER
        } else {
            NEWER
        };
        Some(answering(binary, version))
    })?;
    let other = text(update(&options(true), &server.source()?, &exe).await);
    assert!(
        other.contains("calls itself \"kleya-enroll-aws 0.0.1\""),
        "{other}"
    );
    assert_eq!(contents(dir.path())?, before);
    // Its bytes are not those of the digest.
    let server = Server::start().await?;
    server.publish(&tag, &script(NEWER))?;
    let name = release::binary_archive("kleya-enroll-aws", TARGET).unwrap_or_default();
    server.put(&format!("/dl/{tag}/{name}"), Reply::ok("junk"));
    let tampered = text(update(&options(true), &server.source()?, &exe).await);
    assert!(tampered.contains("failed verification"), "{tampered}");
    assert_eq!(contents(dir.path())?, before);
    Ok(())
}

#[tokio::test]
async fn an_installed_binary_others_can_change_is_not_run_and_stops_the_update() -> Result<()> {
    let server = Server::start().await?;
    server.publish(&format!("v{NEWER}"), &script(NEWER))?;
    let dir = bin_dir()?;
    let exe = installed(dir.path())?;
    let ran = dir.path().join("ran");
    let body = format!("#!/bin/sh\ntouch '{}'\n", ran.display());
    put(dir.path(), "kleyad", &body)?;
    fs::set_permissions(dir.path().join("kleyad"), fs::Permissions::from_mode(0o777))?;
    let refused = text(update(&options(true), &server.source()?, &exe).await);
    assert!(refused.contains("kleyad cannot be updated"), "{refused}");
    assert!(!ran.exists());
    assert_eq!(fs::read_to_string(&exe)?, OLD);
    assert_eq!(downloads(&server), [""; 0]);
    Ok(())
}

/// A release server that accepts a download and never answers it.
#[tokio::test]
async fn an_interrupt_during_a_download_replaces_nothing() -> Result<()> {
    let server = Server::start().await?;
    let tag = format!("v{NEWER}");
    server.publish(&tag, &script(NEWER))?;
    let silent = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    // The first binary is staged. The download of the second hangs.
    let name = release::binary_archive("kleya-noded", TARGET).unwrap_or_default();
    let hanging = format!("http://{}/", silent.local_addr()?);
    server.put(&format!("/dl/{tag}/{name}"), Reply::to(&hanging));
    let dir = bin_dir()?;
    let exe = all_installed(dir.path())?;
    let before = contents(dir.path())?;
    let source = server.source()?;
    let cancel = CancellationToken::new();
    let place = Place {
        target: TARGET,
        exe: Some(&exe),
        bin_dir: dir.path(),
    };
    let o = options(true);
    let limit = std::time::Duration::from_secs(60);
    let (result, staged) = tokio::join!(perform(&o, &source, &place, &cancel), async {
        let held = tokio::time::timeout(limit, silent.accept()).await;
        let staged = contents(dir.path()).map(|all| all.len());
        cancel.cancel();
        assert!(held.is_ok(), "the second download never began");
        staged
    });
    assert!(matches!(result, Err(Error::UserAborted)));
    assert_eq!(staged?, before.len() + 1);
    assert_eq!(contents(dir.path())?, before);
    // One that comes before anything started is the same.
    let result = perform(&o, &source, &place, &cancel).await;
    assert!(matches!(result, Err(Error::UserAborted)));
    Ok(())
}

async fn install_from(server: &Server, dir: &Path, cancel: &CancellationToken) -> Result<Outcome> {
    let binary = release::published("kleyad").ok_or_else(|| failed("no kleyad"))?;
    install_named_binary(&server.source()?, TARGET, binary, dir, cancel).await
}

async fn install_kleyad(server: &Server, bin_dir: &Path) -> Result<Outcome> {
    install_from(server, bin_dir, &CancellationToken::new()).await
}

#[tokio::test]
async fn one_binary_is_installed_into_an_ordinary_directory() -> Result<()> {
    let now = env!("CARGO_PKG_VERSION");
    let server = Server::start().await?;
    server.publish(&format!("v{now}"), &script(now))?;
    let home = bin_dir()?;
    let dir = home.path().join("bin");
    let exe = dir.join("kleyad");
    let mode = |path: &Path| fs::metadata(path).map(|m| m.permissions().mode() & 0o7777);
    // One that does not exist is created for the owner alone.
    assert_eq!(install_kleyad(&server, &dir).await?, Outcome::Installed);
    assert_eq!(mode(&dir)?, 0o700);
    assert_eq!(mode(&exe)?, 0o755);
    fs::remove_file(&exe)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
    assert_eq!(install_kleyad(&server, &dir).await?, Outcome::Installed);
    assert_eq!(mode(&dir)?, 0o755);
    assert_eq!(install_kleyad(&server, &dir).await?, Outcome::Replaced);
    let wanted = BTreeMap::from([("kleyad".to_owned(), answering("kleyad", now))]);
    assert_eq!(contents(&dir)?, wanted);
    Ok(())
}

#[tokio::test]
async fn one_binary_is_not_installed_where_others_can_write_or_unverified() -> Result<()> {
    let now = env!("CARGO_PKG_VERSION");
    let server = Server::start().await?;
    server.publish(&format!("v{now}"), &script(now))?;
    let home = bin_dir()?;
    let dir = home.path().join("bin");
    fs::create_dir(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o775))?;
    let refused = text(install_kleyad(&server, &dir).await);
    assert!(refused.contains("group/world-writable"), "{refused}");
    assert_eq!(server.hits(), [""; 0]);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
    let name = release::binary_archive("kleyad", TARGET).unwrap_or_default();
    server.put(&format!("/dl/v{now}/{name}"), Reply::ok("junk"));
    let refused = text(install_kleyad(&server, &dir).await);
    assert!(refused.contains("failed verification"), "{refused}");
    // No file is left under its name, nor a staged one.
    assert_eq!(contents(&dir)?, BTreeMap::new());
    let server = Server::start().await?;
    server.publish_with(&format!("v{now}"), |binary| Some(answering(binary, OLDER)))?;
    let refused = text(install_kleyad(&server, &dir).await);
    assert!(refused.contains("calls itself"), "{refused}");
    assert_eq!(contents(&dir)?, BTreeMap::new());
    // Interrupted before the rename: no file either.
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = install_from(&server, &dir, &cancel).await;
    assert!(matches!(result, Err(Error::UserAborted)));
    assert_eq!(contents(&dir)?, BTreeMap::new());
    Ok(())
}
