//! A release server on the loopback interface stands in for GitHub. No test
//! reaches the real one.
use super::*;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

pub(crate) const TARGET: &str = "aarch64-apple-darwin";

#[derive(Clone)]
pub(crate) struct Reply {
    status: u16,
    body: Vec<u8>,
    location: Option<String>,
}
impl Reply {
    pub(crate) fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            location: None,
        }
    }
    pub(crate) fn status(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            location: None,
        }
    }
    pub(crate) fn to(location: &str) -> Self {
        Self {
            status: 302,
            body: Vec::new(),
            location: Some(location.to_owned()),
        }
    }
}

/// An executable that answers `--version` as a release binary does.
pub(crate) fn answering(binary: &str, version: &str) -> String {
    format!("#!/bin/sh\necho {binary} {version}\n")
}

/// The archive of `kleya` for `target`.
pub(crate) fn archive(target: &str) -> String {
    RELEASE_BINARIES[0].archive(target)
}

/// Download the archive of `kleya` as an update does, with the digest that
/// the release lists for it.
async fn download(source: &Source, from: &Release, target: &str, dir: &Path) -> Result<PathBuf> {
    let sums = source.fetch_sums(from).await?;
    let name = archive(target);
    let digest = listed(&sums, &name).unwrap_or_else(|| "0".repeat(64));
    source.download(from, &name, &digest, dir).await
}

type Routes = Arc<Mutex<HashMap<String, Reply>>>;

pub(crate) struct Server {
    pub(crate) base: String,
    routes: Routes,
    hits: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn answer(mut socket: tokio::net::TcpStream, routes: Routes, hits: Arc<Mutex<Vec<String>>>) {
    let mut request = Vec::new();
    let mut byte = [0; 1];
    while !request.ends_with(b"\r\n\r\n") && request.len() < 16 * 1024 {
        if socket.read_exact(&mut byte).await.is_err() {
            return;
        }
        request.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&request);
    let path = text.split_whitespace().nth(1).unwrap_or("/");
    let path = path.split('?').next().unwrap_or(path).to_owned();
    hits.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(path.clone());
    let reply = routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&path)
        .cloned()
        .unwrap_or_else(|| Reply::status(404));
    let location = reply
        .location
        .map_or_default(|to| format!("Location: {to}\r\n"));
    let head = format!(
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n{location}\r\n",
        reply.status,
        reply.body.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(&reply.body).await;
    let _ = socket.shutdown().await;
}

impl Server {
    pub(crate) async fn start() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let base = format!("http://{}", listener.local_addr()?);
        let routes = Routes::default();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let (shared, seen) = (routes.clone(), hits.clone());
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(answer(socket, shared.clone(), seen.clone()));
            }
        });
        Ok(Self {
            base,
            routes,
            hits,
            task,
        })
    }

    pub(crate) fn put(&self, path: &str, reply: Reply) {
        self.routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_owned(), reply);
    }

    pub(crate) fn hits(&self) -> Vec<String> {
        self.hits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn source(&self) -> Result<Source> {
        Source::plain(&self.base)
    }

    /// Publish a release of all six archives for [`TARGET`], with a correct
    /// `blake3.sum`. `script` is the `kleya` in it, and every other binary
    /// reports the version of the tag. Returns the bytes of `kleya`'s archive.
    pub(crate) fn publish(&self, tag: &str, script: &str) -> Result<Vec<u8>> {
        let version = tag.trim_start_matches('v');
        self.publish_with(tag, |binary| {
            Some(if binary == KLEYA {
                script.to_owned()
            } else {
                answering(binary, version)
            })
        })
    }

    /// Publish a release of the binaries `script` returns an executable for.
    /// Returns the bytes of `kleya`'s archive.
    pub(crate) fn publish_with(
        &self,
        tag: &str,
        script: impl Fn(&str) -> Option<String>,
    ) -> Result<Vec<u8>> {
        let dir = tempfile::tempdir()?;
        let mut assets = Vec::new();
        for binary in &RELEASE_BINARIES {
            let Some(script) = script(binary.binary) else {
                continue;
            };
            let packed =
                crate::update::archive::tests::packed(dir.path(), binary, TARGET, &script)?;
            assets.push((binary.archive(TARGET), std::fs::read(packed)?));
        }
        let sums: String = assets
            .iter()
            .flat_map(|(name, bytes)| {
                [blake3::hash(bytes).to_hex().as_str(), "  ", name, "\n"].map(str::to_owned)
            })
            .collect();
        let mut all: Vec<(&str, &[u8])> = assets
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect();
        all.push((SUMS, sums.as_bytes()));
        self.release(tag, &all);
        Ok(assets.swap_remove(0).1)
    }

    /// Publish a release of exactly these assets, and list every release
    /// published so far.
    pub(crate) fn release(&self, tag: &str, assets: &[(&str, &[u8])]) {
        let listed: Vec<_> = assets
            .iter()
            .map(|(name, bytes)| {
                let path = format!("/dl/{tag}/{name}");
                self.put(&path, Reply::ok(*bytes));
                serde_json::json!({
                    "name": name,
                    "size": bytes.len(),
                    "browser_download_url": format!("{}{path}", self.base),
                })
            })
            .collect();
        let entry = serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": tag.contains('-'),
            "assets": listed,
        });
        let root = format!("/repos/{REPOSITORY}/releases");
        self.put(&format!("{root}/tags/{tag}"), Reply::ok(entry.to_string()));
        let mut routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all: Vec<serde_json::Value> = routes
            .get(&root)
            .and_then(|r| serde_json::from_slice(&r.body).ok())
            .unwrap_or_default();
        all.push(entry);
        let body = serde_json::Value::Array(all).to_string();
        routes.insert(root, Reply::ok(body));
    }
}

fn text(result: Result<impl Sized>) -> String {
    result.err().map_or_default(|e| e.to_string())
}

fn named(tag: &str, prerelease: bool) -> Release {
    Release {
        tag: tag.to_owned(),
        version: version(tag).unwrap_or_else(|_| Version::new(0, 0, 0)),
        prerelease,
        assets: Vec::new(),
    }
}

#[test]
fn archives_are_named_after_the_package_and_only_for_release_binaries() {
    let target = "x86_64-unknown-linux-gnu";
    for (binary, package) in [
        ("kleya", "kleya-cli"),
        ("kleyad", "kleya-daemon"),
        ("kleya-noded", "node-daemon"),
        ("kleya-spaced", "space-daemon"),
        ("kleya-node-aws", "kleya-node-aws"),
        ("kleya-enroll-aws", "kleya-enroll-aws"),
    ] {
        let found = published(binary).map(|b| (b.archive(target), b.member(target)));
        let archive = format!("{package}-{target}.tar.xz");
        let member = format!("{package}-{target}/{binary}");
        assert_eq!(binary_archive(binary, target), Some(archive.clone()));
        assert_eq!(found, Some((archive, member)));
    }
    assert_eq!(RELEASE_BINARIES[0].binary, KLEYA);
    for other in ["kleya-node-hetzner", "kleya-auth-aws", "node-daemon", ""] {
        assert_eq!(binary_archive(other, target), None, "{other}");
    }
}

#[test]
fn every_missing_archive_is_named_in_one_error() -> Result<()> {
    let all: Vec<_> = RELEASE_BINARIES.iter().collect();
    let digest = "a".repeat(64);
    let mut from = named("v9.9.9", false);
    let mut sums = String::new();
    for binary in &all {
        let name = binary.archive(TARGET);
        sums.extend([digest.as_str(), "  ", name.as_str(), "\n"]);
        from.assets.push(Asset {
            name,
            url: "https://host/x".into(),
            size: 1,
        });
    }
    let listed = from.archives(&sums, TARGET, &all)?;
    assert_eq!(listed.len(), 6);
    assert_eq!(listed[1].archive, format!("kleya-daemon-{TARGET}.tar.xz"));
    // Listed but not an asset, and an asset but not listed.
    from.assets.retain(|a| !a.name.starts_with("kleya-daemon"));
    let sums: Vec<_> = sums.lines().filter(|l| !l.contains("  node-")).collect();
    let refused = text(from.archives(&sums.join("\n"), TARGET, &all));
    for name in ["kleyad (kleya-daemon-", "kleya-noded (node-daemon-"] {
        assert!(refused.contains(name), "{refused}");
    }
    assert!(!refused.contains("space-daemon"), "{refused}");
    // What need not be replaced need not be there.
    assert!(from.archives("", TARGET, &[]).is_ok_and(|v| v.is_empty()));
    Ok(())
}

#[test]
fn a_prerelease_is_offered_only_to_a_prerelease_or_on_request() -> Result<()> {
    let all = [
        named("v0.1.0-rc.4", true),
        named("v0.1.0", false),
        named("v0.2.0-rc.1", true),
        named("v0.1.1", false),
    ];
    let pick = |current: &str, pre| -> Result<Option<String>> {
        Ok(newest(&all, &version(current)?, pre).map(|r| r.tag.clone()))
    };
    assert_eq!(pick("0.1.0", false)?.as_deref(), Some("v0.1.1"));
    assert_eq!(pick("0.1.0", true)?.as_deref(), Some("v0.2.0-rc.1"));
    assert_eq!(pick("0.1.0-rc.4", false)?.as_deref(), Some("v0.2.0-rc.1"));
    // A release GitHub marks as a prerelease is one whatever its version.
    let marked = [named("v0.3.0", true), named("v0.2.0", false)];
    let stable = newest(&marked, &version("0.1.0")?, false).map(|r| r.tag.as_str());
    assert_eq!(stable, Some("v0.2.0"));
    assert!(newest(&[], &version("0.1.0")?, true).is_none());
    // A release candidate sorts before the release it is a candidate for.
    assert!(version("v0.1.0-rc.4")? < version("0.1.0")?);
    assert!(version("v0.1.0-rc.4")? < version("0.1.0-rc.10")?);
    Ok(())
}

#[test]
fn a_version_is_read_with_or_without_its_prefix() {
    assert_eq!(version("v1.2.3").ok(), Some(Version::new(1, 2, 3)));
    assert_eq!(version("1.2.3").ok(), Some(Version::new(1, 2, 3)));
    for bad in ["", "v", "latest", "1.2", "v1.2.3.4", "../1.2.3"] {
        assert!(
            matches!(version(bad), Err(Error::ConfigInvalid { .. })),
            "{bad}"
        );
    }
}

#[test]
fn a_digest_is_taken_only_for_the_named_file() {
    let a = "a".repeat(64);
    let b = "B".repeat(64);
    let sums = format!("{a}  one.tar.xz\n{b} *two.tar.xz\nshort  three\n{a}  \n");
    assert_eq!(listed(&sums, "one.tar.xz"), Some(a.clone()));
    assert_eq!(listed(&sums, "two.tar.xz"), Some("b".repeat(64)));
    for missing in ["three", "", "one.tar", "one.tar.xz.sig", " one.tar.xz"] {
        assert_eq!(listed(&sums, missing), None, "{missing}");
    }
    assert_eq!(listed(&format!("{a} one.tar.xz"), "one.tar.xz"), None);
    assert_eq!(listed(&format!("{}  x", "g".repeat(64)), "x"), None);
}

#[test]
fn only_https_is_spoken_outside_tests() -> Result<()> {
    let url = |text: &str| reqwest::Url::parse(text).map_err(|_| failed("url"));
    assert!(permitted(&url("https://api.github.com/x")?, true));
    for other in [
        "http://api.github.com/x",
        "ftp://host/x",
        "file:///etc/passwd",
    ] {
        assert!(!permitted(&url(other)?, true), "{other}");
    }
    assert!(permitted(&url("http://127.0.0.1:1/x")?, false));
    assert!(!permitted(&url("file:///etc/passwd")?, false));
    for bad in ["http://127.0.0.1:1", "ftp://host", "not a url", ""] {
        assert!(Source::build(bad, true).is_err(), "{bad}");
    }
    assert!(Source::build("https://mirror.example/api/", true).is_ok());
    assert!(supported("aarch64-unknown-linux-gnu").is_ok());
    assert!(text(supported("riscv64gc-unknown-linux-gnu")).contains("no release is published"));
    assert!(text(supported("x86_64-apple-darwin")).contains("no release is published"));
    Ok(())
}

#[tokio::test]
async fn a_secure_source_refuses_a_download_address_that_is_not_https() -> Result<()> {
    let server = Server::start().await?;
    server.publish("v9.9.9", "x")?;
    // The release is read through the test server, the source is a real one.
    let found = server.source()?.tagged(&version("9.9.9")?).await?;
    let secure = Source::build("https://127.0.0.1:1", true)?;
    let dir = tempfile::tempdir()?;
    let refused = text(download(&secure, &found, TARGET, dir.path()).await);
    assert!(refused.contains("not https"), "{refused}");
    assert!(!server.hits().iter().any(|path| path.starts_with("/dl/")));
    Ok(())
}

#[tokio::test]
async fn releases_are_listed_without_drafts_or_unversioned_tags() -> Result<()> {
    let server = Server::start().await?;
    let body = serde_json::json!([
        {"tag_name": "v1.0.0", "assets": []},
        {"tag_name": "v2.0.0", "draft": true, "assets": []},
        {"tag_name": "nightly", "assets": []},
        {"tag_name": "v1.1.0-rc.1", "prerelease": true, "assets": [], "later": 1},
    ]);
    let root = format!("/repos/{REPOSITORY}/releases");
    server.put(&root, Reply::ok(body.to_string()));
    let all = server.source()?.releases().await?;
    let tags: Vec<_> = all.iter().map(|r| (r.tag.as_str(), r.prerelease)).collect();
    assert_eq!(tags, [("v1.0.0", false), ("v1.1.0-rc.1", true)]);
    server.put(&root, Reply::ok("{not json"));
    assert!(text(server.source()?.releases().await).contains("could not be read"));
    server.put(&root, Reply::status(503));
    assert!(text(server.source()?.releases().await).contains("503"));
    server.put(&root, Reply::ok(vec![b' '; 5 * 1024 * 1024]));
    assert!(text(server.source()?.releases().await).contains("larger than expected"));
    Ok(())
}

#[tokio::test]
async fn a_named_release_must_be_the_one_asked_for() -> Result<()> {
    let server = Server::start().await?;
    server.publish("v9.9.9", "x")?;
    let source = server.source()?;
    assert_eq!(source.tagged(&version("9.9.9")?).await?.tag, "v9.9.9");
    assert!(text(source.tagged(&version("9.9.8")?).await).contains("was not found"));
    // A server that answers with some other release is not believed.
    let other = serde_json::json!({"tag_name": "v1.0.0", "assets": []});
    let path = format!("/repos/{REPOSITORY}/releases/tags/v9.9.8");
    server.put(&path, Reply::ok(other.to_string()));
    assert!(text(source.tagged(&version("9.9.8")?).await).contains("could not be read"));
    Ok(())
}

#[tokio::test]
async fn the_commit_of_a_tag_is_a_full_hash_or_nothing() -> Result<()> {
    let server = Server::start().await?;
    let path = format!("/repos/{REPOSITORY}/commits/v9.9.9");
    let source = server.source()?;
    server.put(&path, Reply::ok(format!("{}\n", "AB".repeat(20))));
    assert_eq!(source.commit("v9.9.9").await?, "ab".repeat(20));
    for bad in [
        "abc123",
        "<html>not a hash, a page of this length</html>",
        "",
    ] {
        server.put(&path, Reply::ok(bad));
        assert!(source.commit("v9.9.9").await.is_err(), "{bad}");
    }
    assert!(text(source.commit("v0.0.1").await).contains("was not found"));
    Ok(())
}

#[tokio::test]
async fn an_artifact_is_kept_only_if_its_published_digest_matches() -> Result<()> {
    let server = Server::start().await?;
    let bytes = server.publish("v9.9.9", "#!/bin/sh\necho kleya 9.9.9\n")?;
    let source = server.source()?;
    let found = source.tagged(&version("9.9.9")?).await?;
    let dir = tempfile::tempdir()?;
    let path = download(&source, &found, TARGET, dir.path()).await?;
    assert_eq!(std::fs::read(&path)?, bytes);
    std::fs::remove_file(&path)?;
    // The same length, one byte changed on the way.
    let mut changed = bytes.clone();
    changed[bytes.len() / 2] ^= 1;
    let name = archive(TARGET);
    server.put(&format!("/dl/v9.9.9/{name}"), Reply::ok(changed));
    let refused = text(download(&source, &found, TARGET, dir.path()).await);
    assert!(refused.contains("failed verification"), "{refused}");
    assert!(refused.contains("Nothing was installed"), "{refused}");
    assert!(!path.exists());
    // Cut short, and longer than the release says.
    for wrong in [
        bytes[..bytes.len() - 1].to_vec(),
        [&bytes[..], b"more"].concat(),
    ] {
        server.put(&format!("/dl/v9.9.9/{name}"), Reply::ok(wrong));
        assert!(download(&source, &found, TARGET, dir.path()).await.is_err());
        assert!(!path.exists());
    }
    server.put(&format!("/dl/v9.9.9/{name}"), Reply::status(500));
    assert!(text(download(&source, &found, TARGET, dir.path()).await).contains("500"));
    Ok(())
}

#[tokio::test]
async fn a_release_without_blake3_digests_is_refused_and_nothing_is_fetched() -> Result<()> {
    let server = Server::start().await?;
    let name = archive(TARGET);
    let sha = format!("{}  {name}\n", "a".repeat(64));
    // As every release before this change: SHA-256 only.
    let assets: [(&str, &[u8]); 2] = [(&name, b"archive"), ("sha256.sum", sha.as_bytes())];
    server.release("v0.1.0-rc.4", &assets);
    let source = server.source()?;
    let found = source.tagged(&version("0.1.0-rc.4")?).await?;
    let dir = tempfile::tempdir()?;
    let refused = text(download(&source, &found, TARGET, dir.path()).await);
    assert!(refused.contains("publishes no BLAKE3 digests"), "{refused}");
    assert!(!server.hits().iter().any(|path| path.starts_with("/dl/")));
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
    // Digests that leave this artifact out are no better.
    let sums = format!("{}  another.tar.xz\n", "a".repeat(64));
    let assets: [(&str, &[u8]); 2] = [(&name, b"archive"), (SUMS, sums.as_bytes())];
    server.release("v0.1.0-rc.5", &assets);
    let found = source.tagged(&version("0.1.0-rc.5")?).await?;
    let refused = text(found.archives(&sums, TARGET, &[&RELEASE_BINARIES[0]]));
    assert!(refused.contains("lists no digest"), "{refused}");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn a_release_without_this_target_or_with_an_absurd_size_is_refused() -> Result<()> {
    let server = Server::start().await?;
    server.publish("v9.9.9", "x")?;
    let source = server.source()?;
    let mut found = source.tagged(&version("9.9.9")?).await?;
    let dir = tempfile::tempdir()?;
    let linux = "x86_64-unknown-linux-gnu";
    let other = text(download(&source, &found, linux, dir.path()).await);
    assert!(other.contains("has no artifact"), "{other}");
    let none = text(found.archives("", "wasm32-wasip1", &[]));
    assert!(none.contains("no release is published"), "{none}");
    for size in [0, ARTIFACT_MAX + 1] {
        for asset in &mut found.assets {
            asset.size = size;
        }
        let refused = text(download(&source, &found, TARGET, dir.path()).await);
        assert!(refused.contains("unusable size"), "{refused}");
    }
    Ok(())
}

#[tokio::test]
async fn a_redirect_is_followed_a_few_times_and_no_further() -> Result<()> {
    let server = Server::start().await?;
    let bytes = server.publish("v9.9.9", "x")?;
    let source = server.source()?;
    let found = source.tagged(&version("9.9.9")?).await?;
    let name = archive(TARGET);
    let at = format!("/dl/v9.9.9/{name}");
    // As GitHub does: the download address answers with another address.
    server.put(&at, Reply::to(&format!("{}/elsewhere", server.base)));
    server.put("/elsewhere", Reply::ok(bytes.clone()));
    let dir = tempfile::tempdir()?;
    let path = download(&source, &found, TARGET, dir.path()).await?;
    assert_eq!(std::fs::read(&path)?, bytes);
    std::fs::remove_file(&path)?;
    server.put(&at, Reply::to(&format!("{}{at}", server.base)));
    let looped = text(download(&source, &found, TARGET, dir.path()).await);
    assert!(looped.contains("redirected"), "{looped}");
    server.put(&at, Reply::to("ftp://127.0.0.1/elsewhere"));
    let scheme = text(download(&source, &found, TARGET, dir.path()).await);
    assert!(scheme.contains("redirected"), "{scheme}");
    Ok(())
}

#[tokio::test]
async fn https_client_sends_tls13_only_and_x25519_mlkem768_key_share() -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let source = Source::build(&format!("https://{addr}"), true)?;
    let (accepted, request) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut socket, _) = listener.accept().await?;
            let mut header = [0u8; 5];
            socket.read_exact(&mut header).await?;
            // TLS record type 0x16 (Handshake)
            assert_eq!(header[0], 0x16);
            let len = usize::from(u16::from_be_bytes([header[3], header[4]]));
            let mut body = vec![0u8; len];
            socket.read_exact(&mut body).await?;
            Ok::<_, std::io::Error>(body)
        }),
        source.releases()
    );
    assert!(request.is_err());
    let hello = accepted.map_err(|_| failed("accept timed out"))??;
    // Handshake type 0x01 (ClientHello)
    assert_eq!(hello.first().copied(), Some(0x01));
    // TLS `key_share` (ext 0x0033) entry for X25519MLKEM768 (0x11ec) with 1216-byte (0x04c0) share
    assert!(
        hello.windows(4).any(|w| w == [0x11, 0xec, 0x04, 0xc0]),
        "ClientHello missing X25519MLKEM768 1216-byte key share"
    );
    // TLS `supported_versions` (ext 0x002b) must offer only TLS 1.3 (0x0304):
    // ext_id 0x002b, ext_len 0x0003, list_len 0x02, version 0x0304.
    assert!(
        hello
            .windows(7)
            .any(|w| w == [0x00, 0x2b, 0x00, 0x03, 0x02, 0x03, 0x04]),
        "ClientHello did not restrict supported_versions strictly to TLS 1.3"
    );
    Ok(())
}
