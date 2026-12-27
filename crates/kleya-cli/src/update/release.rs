//! Releases as GitHub publishes them, the binaries they contain, and the one
//! artifact that a binary of a given target is replaced from.
//!
//! Everything is fetched over HTTPS, and a redirect to any other scheme is
//! refused. An artifact is accepted only if its BLAKE3 digest is the one the
//! release publishes in `blake3.sum`. A release without that file is refused:
//! nothing falls back to another digest or to no check.
use kleya_core::{limits::RELEASE_SUMS_BYTES_MAX, Blake3Digest, Error, Result};
use semver::Version;
use serde::Deserialize;
use std::{
    io::{self, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

/// The repository whose releases replace this binary.
pub const REPOSITORY: &str = "antstanley/kleya";
/// Names another API endpoint than GitHub's, for a mirror. It must be HTTPS.
pub const ENDPOINT: &str = "KLEYA_UPDATE_API_URL";
/// The release asset that lists the BLAKE3 digest of every other asset.
pub const SUMS: &str = "blake3.sum";
/// The release asset that lists the SHA-256 digest of every other asset, for `sha256sum`.
pub const SHA256_SUMS: &str = "SHA256SUMS";
/// The targets a release is built for, as `dist` is configured. Intel
/// macOS is not one: a `kleya` built for it from source cannot update.
pub const TARGETS: [&str; 3] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
];

/// One executable a Kleya release publishes, and the Cargo package that
/// builds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseBinary {
    /// File name of the executable, in the archive and where it is installed.
    pub binary: &'static str,
    /// Cargo package. `dist` names the archive and its top directory after it.
    pub package: &'static str,
}

const fn built_by(package: &'static str, binary: &'static str) -> ReleaseBinary {
    ReleaseBinary { binary, package }
}

/// Every binary a release publishes, `kleya` first. This is the only source
/// of archive names. CI compares it with what `dist` would publish. Any other
/// `kleya-*` executable is third-party and is never downloaded or replaced.
pub const RELEASE_BINARIES: [ReleaseBinary; 6] = [
    built_by("kleya-cli", KLEYA),
    built_by("kleya-daemon", "kleyad"),
    built_by("node-daemon", "kleya-noded"),
    built_by("space-daemon", "kleya-spaced"),
    built_by("kleya-node-aws", "kleya-node-aws"),
    built_by("kleya-enroll-aws", "kleya-enroll-aws"),
];
/// The binary that runs the update and is replaced last.
pub const KLEYA: &str = "kleya";
const API: &str = "https://api.github.com";
const JSON_MAX: u64 = 4 * 1024 * 1024;
/// No artifact is anywhere near this. A larger one is not downloaded.
pub const ARTIFACT_MAX: u64 = 256 * 1024 * 1024;
const REDIRECTS: usize = 5;

pub fn failed(reason: impl Into<String>) -> Error {
    Error::Io(std::io::Error::other(reason.into()))
}

fn transport(e: &reqwest::Error) -> Error {
    // The URL is left out: the reason already says what was being fetched.
    let kind = if e.is_timeout() {
        "timed out"
    } else if e.is_redirect() {
        "was redirected somewhere it may not go"
    } else if e.is_connect() {
        "could not connect"
    } else {
        "failed"
    };
    failed(format!("the release server request {kind}"))
}

/// The table entry of a binary, or nothing for one Kleya does not publish.
#[must_use]
pub fn published(binary: &str) -> Option<&'static ReleaseBinary> {
    RELEASE_BINARIES.iter().find(|b| b.binary == binary)
}

impl ReleaseBinary {
    /// The archive a release publishes for this binary on `target`.
    #[must_use]
    pub fn archive(&self, target: &str) -> String {
        format!("{}-{target}.tar.xz", self.package)
    }

    /// The path of the executable inside that archive.
    #[must_use]
    pub fn member(&self, target: &str) -> String {
        format!("{}-{target}/{}", self.package, self.binary)
    }
}

/// The archive a release publishes for a binary on `target`, or nothing for a
/// binary Kleya does not publish.
#[must_use]
pub fn binary_archive(binary: &str, target: &str) -> Option<String> {
    published(binary).map(|b| b.archive(target))
}

/// Refuse a target no release is built for, before anything is fetched.
pub fn supported(target: &str) -> Result<()> {
    if TARGETS.contains(&target) {
        return Ok(());
    }
    Err(failed(format!(
        "no release is published for {target}: releases cover {}",
        TARGETS.join(", ")
    )))
}

/// A version as a tag or an operator writes it, with or without the `v`.
pub fn version(text: &str) -> Result<Version> {
    Version::parse(text.strip_prefix('v').unwrap_or(text)).map_err(|_| Error::ConfigInvalid {
        reason: format!("{text} is not a version such as 0.1.0 or v0.1.0-rc.4"),
    })
}

#[derive(Clone, Debug, Deserialize)]
pub struct Asset {
    pub name: String,
    #[serde(rename = "browser_download_url")]
    pub url: String,
    pub size: u64,
}

#[derive(Clone, Debug, Deserialize)]
struct Published {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Clone, Debug)]
pub struct Release {
    pub tag: String,
    pub version: Version,
    /// By its version or by GitHub's own mark.
    pub prerelease: bool,
    pub assets: Vec<Asset>,
}

impl Release {
    fn new(p: Published) -> Option<Self> {
        if p.draft {
            return None;
        }
        let version = version(&p.tag_name).ok()?;
        Some(Self {
            prerelease: p.prerelease || !version.pre.is_empty(),
            tag: p.tag_name,
            version,
            assets: p.assets,
        })
    }

    /// The asset of this name.
    #[must_use]
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }

    /// The asset that lists the digests, without which nothing of this
    /// release is installed.
    pub fn sums(&self) -> Result<&Asset> {
        self.asset(SUMS).ok_or_else(|| {
            failed(format!(
                "release {} publishes no BLAKE3 digests ({SUMS}), so its artifacts cannot be \
                 verified and it is not installed. Releases made before kleya could update \
                 itself have none: install such a release with its installer script",
                self.tag
            ))
        })
    }
}

/// The archive a release lists for one binary, with the digest it must have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub binary: &'static ReleaseBinary,
    pub archive: String,
    pub blake3: Blake3Digest,
}

impl Release {
    /// The archives of `binaries` for `target`, in the same order. Each must
    /// be an asset of this release and be listed in `sums`, the text of its
    /// `blake3.sum`. One error names every binary that is not.
    pub fn archives(
        &self,
        sums: &str,
        target: &str,
        binaries: &[&'static ReleaseBinary],
    ) -> Result<Vec<Listed>> {
        supported(target)?;
        let mut found = Vec::with_capacity(binaries.len());
        let mut missing = Vec::new();
        for &binary in binaries {
            let archive = binary.archive(target);
            let digest = self.asset(&archive).and_then(|_| listed(sums, &archive));
            match digest {
                Some(digest) => found.push(Listed {
                    binary,
                    blake3: Blake3Digest::new(digest)?,
                    archive,
                }),
                None => missing.push(format!("{} ({archive})", binary.binary)),
            }
        }
        if !missing.is_empty() {
            return Err(failed(format!(
                "release {} does not contain, or lists no digest for: {}. \
                 Nothing was installed or replaced",
                self.tag,
                missing.join(", ")
            )));
        }
        assert_eq!(found.len(), binaries.len());
        Ok(found)
    }
}

/// The newest release this binary may move to. A prerelease is considered
/// only by a binary that is itself one, or when the operator asks.
#[must_use]
pub fn newest<'a>(all: &'a [Release], current: &Version, pre: bool) -> Option<&'a Release> {
    let pre = pre || !current.pre.is_empty();
    all.iter()
        .filter(|r| pre || !r.prerelease)
        .max_by(|a, b| a.version.cmp(&b.version))
}

/// The digest that `blake3.sum` or `SHA256SUMS` gives for one file, in the form both tools write:
/// 64 hexadecimal digits, then the name after two spaces or a space and `*`.
#[must_use]
pub fn listed(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (digest, rest) = line.split_once(' ')?;
        let listed = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('*'))?;
        let hex = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
        (hex && !name.is_empty() && listed == name).then(|| digest.to_ascii_lowercase())
    })
}

/// Whether a request or a redirect may go to this URL.
fn permitted(url: &reqwest::Url, secure: bool) -> bool {
    url.scheme() == "https" || (!secure && url.scheme() == "http")
}

fn redirects(secure: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= REDIRECTS {
            attempt.error("too many redirects")
        } else if permitted(attempt.url(), secure) {
            attempt.follow()
        } else {
            attempt.error("redirect to a scheme other than https")
        }
    })
}

pub struct Source {
    api: String,
    secure: bool,
    client: reqwest::Client,
}

impl Source {
    fn build(api: &str, secure: bool) -> Result<Self> {
        let url = reqwest::Url::parse(api).ok();
        if !url.is_some_and(|url| permitted(&url, secure)) {
            return Err(Error::ConfigInvalid {
                reason: format!("{ENDPOINT} must be an https:// URL"),
            });
        }
        assert_ne!(api, "");
        // Both of rustls's providers are compiled in, so one must be named.
        // Require the active provider to prioritize X25519MLKEM768 over TLS 1.3.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let first_kx = rustls::crypto::CryptoProvider::get_default()
            .and_then(|p| p.kx_groups.first())
            .map(|g| g.name());
        if first_kx != Some(rustls::NamedGroup::X25519MLKEM768) {
            return Err(failed("post-quantum TLS key exchange unavailable"));
        }
        debug_assert_eq!(first_kx, Some(rustls::NamedGroup::X25519MLKEM768));
        let client = reqwest::Client::builder()
            .https_only(secure)
            .min_tls_version(reqwest::tls::Version::TLS_1_3)
            .redirect(redirects(secure))
            .user_agent(concat!("kleya/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| transport(&e))?;
        Ok(Self {
            api: api.trim_end_matches('/').to_owned(),
            secure,
            client,
        })
    }

    /// GitHub, or the HTTPS endpoint named in [`ENDPOINT`].
    pub fn from_env() -> Result<Self> {
        match std::env::var(ENDPOINT) {
            Ok(api) if !api.is_empty() => Self::build(&api, true),
            _ => Self::build(API, true),
        }
    }

    /// A local server without TLS, for tests only.
    #[cfg(test)]
    pub fn plain(api: &str) -> Result<Self> {
        Self::build(api, false)
    }

    async fn open(&self, url: &str, accept: &str, what: &str) -> Result<reqwest::Response> {
        let url = reqwest::Url::parse(url).map_err(|_| failed(format!("{what}: invalid URL")))?;
        if !permitted(&url, self.secure) {
            return Err(failed(format!("{what}: refusing a URL that is not https")));
        }
        let response = self
            .client
            .get(url)
            .header("Accept", accept)
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|e| transport(&e))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            let reason = format!("{what} was not found");
            return Err(Error::Io(io::Error::new(io::ErrorKind::NotFound, reason)));
        }
        if !status.is_success() {
            return Err(failed(format!(
                "{what}: the release server answered {status}"
            )));
        }
        Ok(response)
    }

    async fn get(&self, url: &str, accept: &str, what: &str, max: u64) -> Result<Vec<u8>> {
        let mut response = self.open(url, accept, what).await?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| transport(&e))? {
            if (body.len() + chunk.len()) as u64 > max {
                return Err(failed(format!("{what} is larger than expected")));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    fn repository(&self) -> String {
        format!("{}/repos/{REPOSITORY}", self.api)
    }

    /// Every published release that carries a version. Drafts are left out.
    pub async fn releases(&self) -> Result<Vec<Release>> {
        let url = format!("{}/releases?per_page=100", self.repository());
        let json = "application/vnd.github+json";
        let body = self
            .get(&url, json, "the list of releases", JSON_MAX)
            .await?;
        let all: Vec<Published> = serde_json::from_slice(&body)
            .map_err(|_| failed("the list of releases could not be read"))?;
        Ok(all.into_iter().filter_map(Release::new).collect())
    }

    /// The release of one version.
    pub async fn tagged(&self, wanted: &Version) -> Result<Release> {
        let what = format!("release v{wanted}");
        let url = format!("{}/releases/tags/v{wanted}", self.repository());
        let json = "application/vnd.github+json";
        let body = self.get(&url, json, &what, JSON_MAX).await?;
        serde_json::from_slice(&body)
            .ok()
            .and_then(Release::new)
            .filter(|r| r.version == *wanted)
            .ok_or_else(|| failed(format!("{what} could not be read")))
    }

    /// The full commit a tag names.
    pub async fn commit(&self, tag: &str) -> Result<String> {
        let what = format!("the commit of release {tag}");
        let url = format!("{}/commits/{tag}", self.repository());
        let sha = "application/vnd.github.sha";
        let body = self.get(&url, sha, &what, 256).await?;
        let text = String::from_utf8(body).unwrap_or_default();
        let text = text.trim();
        if text.len() < 40 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(failed(format!("{what} could not be read")));
        }
        Ok(text.to_ascii_lowercase())
    }

    /// Fetch and return the full `blake3.sum` text for this release.
    pub async fn fetch_sums(&self, release: &Release) -> Result<String> {
        self.fetch_list(release, release.sums()?).await
    }

    /// Fetch and return the full `SHA256SUMS` text for this release.
    pub async fn fetch_sha256_sums(&self, release: &Release) -> Result<String> {
        let sums = release.asset(SHA256_SUMS).ok_or_else(|| {
            let tag = &release.tag;
            failed(format!("release {tag} publishes no {SHA256_SUMS}"))
        })?;
        self.fetch_list(release, sums).await
    }

    async fn fetch_list(&self, release: &Release, list: &Asset) -> Result<String> {
        let what = format!("{} of release {}", list.name, release.tag);
        let accept = "application/octet-stream";
        let body = self.get(&list.url, accept, &what, RELEASE_SUMS_BYTES_MAX);
        String::from_utf8(body.await?).map_err(|_| failed(format!("{what} is not text")))
    }

    /// Download an archive of `release` into `dir` and keep it only if its
    /// length is the asset's and its BLAKE3 digest is `expected`, which the
    /// caller has read from the release's `blake3.sum`.
    pub async fn download(
        &self,
        release: &Release,
        name: &str,
        expected: &str,
        dir: &Path,
    ) -> Result<PathBuf> {
        let tag = &release.tag;
        let asset = release
            .asset(name)
            .ok_or_else(|| failed(format!("release {tag} has no artifact {name}")))?;
        if asset.size == 0 || asset.size > ARTIFACT_MAX {
            return Err(failed(format!(
                "{name} of release {tag} has an unusable size"
            )));
        }
        let what = format!("{name} of release {tag}");
        let path = dir.join(name);
        let fetched = self.fetch(asset, &what, expected, &path).await;
        if fetched.is_err() {
            let _ = std::fs::remove_file(&path);
        }
        fetched.map(|()| path)
    }

    async fn fetch(&self, asset: &Asset, what: &str, expected: &str, path: &Path) -> Result<()> {
        let mut response = self
            .open(&asset.url, "application/octet-stream", what)
            .await?;
        let mut file = std::fs::File::create_new(path)?;
        let mut hash = blake3::Hasher::new();
        let mut size = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(|e| transport(&e))? {
            size += chunk.len() as u64;
            if size > asset.size {
                return Err(failed(format!("{what} is longer than the release says")));
            }
            hash.update(&chunk);
            file.write_all(&chunk)?;
        }
        file.sync_all()?;
        let actual = hash.finalize().to_hex().to_string();
        if size != asset.size || actual != expected {
            return Err(failed(format!(
                "{what} failed verification: BLAKE3 {actual} over {size} bytes, where the \
                 release publishes {expected} over {} bytes. Nothing was installed",
                asset.size
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
