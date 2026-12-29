//! Operator rules for the sources that chunks are read from, and what `status` reports on them.

use crate::{
    error::{Result, SpaceError},
    limits::{
        HYDRATION_RULES_MAX, HYDRATION_SOURCE_CONCURRENCY_DEFAULT,
        HYDRATION_SOURCE_CONCURRENCY_MAX, SITE_LABEL_BYTES_MAX,
    },
    model::identifiers::IrohEndpointId,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// How S3 is written where a source is named.
const S3: &str = "s3";
/// How a selector that matches everything is written.
const ANY: &str = "*";

/// Network location of a Space member, used only for hydration rules:
/// `^[a-z0-9][a-z0-9-]{0,62}$`, and not `s3`, which names the store.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SiteLabel(String);

impl SiteLabel {
    /// Validate and construct a `SiteLabel`.
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        let invalid = |reason: String| SpaceError::InvalidIdentifier {
            kind: "SiteLabel",
            reason,
        };
        if s.is_empty() || s.len() > SITE_LABEL_BYTES_MAX {
            return Err(invalid(format!(
                "length must be in 1..={SITE_LABEL_BYTES_MAX}"
            )));
        }
        if s == S3 {
            return Err(invalid("'s3' names the object store".into()));
        }
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let first_ok = s.bytes().next().is_some_and(plain);
        if !first_ok || !s.bytes().all(|b| plain(b) || b == b'-') {
            return Err(invalid("must match ^[a-z0-9][a-z0-9-]{0,62}$".into()));
        }
        Ok(Self(s))
    }

    /// Borrow the validated label.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SiteLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for SiteLabel {
    type Err = SpaceError;

    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

impl<'de> Deserialize<'de> for SiteLabel {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

/// How a reader uses a hydration source.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum HydrationStrategy {
    /// Ahead of every `adaptive` source.
    Prefer,
    /// Ranked by measured cost.
    #[default]
    Adaptive,
    /// Only after every `prefer` and `adaptive` source has missed or failed.
    Fallback,
    /// Not used for chunks.
    Never,
}

impl fmt::Display for HydrationStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Prefer => "prefer",
            Self::Adaptive => "adaptive",
            Self::Fallback => "fallback",
            Self::Never => "never",
        })
    }
}

/// Which members a rule is for: `*`, a [`SiteLabel`] or an [`IrohEndpointId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HydrationReader {
    /// Every member.
    Any,
    /// The members whose grant carries this label.
    Site(SiteLabel),
    /// One member.
    Endpoint(IrohEndpointId),
}

impl HydrationReader {
    /// Whether this selects the member at `endpoint`, whose grant carries `site`.
    #[must_use]
    pub fn matches(&self, endpoint: &IrohEndpointId, site: Option<&SiteLabel>) -> bool {
        match self {
            Self::Any => true,
            Self::Site(label) => site == Some(label),
            Self::Endpoint(id) => id == endpoint,
        }
    }
}

impl std::str::FromStr for HydrationReader {
    type Err = SpaceError;

    /// No label is as long as an endpoint ID, so the two cannot be confused.
    fn from_str(s: &str) -> Result<Self> {
        if s == ANY {
            return Ok(Self::Any);
        }
        if s.len() > SITE_LABEL_BYTES_MAX {
            return IrohEndpointId::from_hex(s).map(Self::Endpoint);
        }
        SiteLabel::new(s).map(Self::Site)
    }
}

impl fmt::Display for HydrationReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any => f.write_str(ANY),
            Self::Site(label) => label.fmt(f),
            Self::Endpoint(id) => id.fmt(f),
        }
    }
}

/// Which sources a rule is for: `s3`, or what a [`HydrationReader`] can be. `*` includes S3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HydrationSource {
    /// The object store.
    S3,
    /// Members of the Space, and for [`HydrationReader::Any`] the object store too.
    Member(HydrationReader),
}

impl HydrationSource {
    /// Whether this selects `source`, which carries `site` if it is a member with a label.
    #[must_use]
    pub fn matches(&self, source: &ChunkSourceId, site: Option<&SiteLabel>) -> bool {
        match (self, source) {
            (Self::S3 | Self::Member(HydrationReader::Any), ChunkSourceId::S3) => true,
            (Self::Member(member), ChunkSourceId::Peer(endpoint)) => member.matches(endpoint, site),
            _ => false,
        }
    }
}

impl std::str::FromStr for HydrationSource {
    type Err = SpaceError;

    fn from_str(s: &str) -> Result<Self> {
        if s == S3 {
            return Ok(Self::S3);
        }
        s.parse().map(Self::Member)
    }
}

impl fmt::Display for HydrationSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::S3 => f.write_str(S3),
            Self::Member(member) => member.fmt(f),
        }
    }
}

/// One source of chunks. Peers sort by endpoint, and before S3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ChunkSourceId {
    /// Another host of the Space.
    Peer(IrohEndpointId),
    /// The object store.
    S3,
}

impl std::str::FromStr for ChunkSourceId {
    type Err = SpaceError;

    fn from_str(s: &str) -> Result<Self> {
        if s == S3 {
            return Ok(Self::S3);
        }
        IrohEndpointId::from_hex(s).map(Self::Peer)
    }
}

impl fmt::Display for ChunkSourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Peer(endpoint) => endpoint.fmt(f),
            Self::S3 => f.write_str(S3),
        }
    }
}

/// Read and write these types as the strings that they parse from.
macro_rules! serde_as_text {
    ($($name:ty),*) => {$(
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    )*};
}

serde_as_text!(HydrationReader, HydrationSource, ChunkSourceId);

/// How the members that `reader` selects use the sources that `source` selects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydrationRule {
    /// Who the rule is for.
    pub reader: HydrationReader,
    /// Which sources it is about.
    pub source: HydrationSource,
    /// What the reader does with them.
    pub strategy: HydrationStrategy,
    /// Concurrent attempts against each of these sources (`1..=64`, default `16`). Not allowed
    /// with `never`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
}

impl HydrationRule {
    fn validate(&self) -> Result<()> {
        let Some(limit) = self.max_concurrency else {
            return Ok(());
        };
        let refused = |reason: String| Err(SpaceError::Validation { reason });
        if self.strategy == HydrationStrategy::Never {
            return refused("a hydration rule with 'never' has no max_concurrency".into());
        }
        if !(1..=HYDRATION_SOURCE_CONCURRENCY_MAX).contains(&limit) {
            return refused(format!(
                "max_concurrency of a hydration rule must be in \
                 1..={HYDRATION_SOURCE_CONCURRENCY_MAX}"
            ));
        }
        Ok(())
    }
}

/// Operator overrides for the choice of chunk sources.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydrationPolicy {
    /// Label that a local `kleya space mount` signs into this host's grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_site: Option<SiteLabel>,
    /// Rules in the order in which they are tried. The first that matches applies.
    #[serde(default)]
    pub rules: Vec<HydrationRule>,
}

/// How one reader uses one source, after the rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceUse {
    /// Strategy of the first rule that matches, or `adaptive`.
    pub strategy: HydrationStrategy,
    /// Most attempts at the same time.
    pub max_concurrency: u32,
}

impl Default for SourceUse {
    fn default() -> Self {
        Self {
            strategy: HydrationStrategy::Adaptive,
            max_concurrency: HYDRATION_SOURCE_CONCURRENCY_DEFAULT,
        }
    }
}

/// The member whose daemon reads: its endpoint, and the label in its own grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderIdentity {
    /// Endpoint of this host.
    pub endpoint: IrohEndpointId,
    /// Label in the grant of this host.
    pub site: Option<SiteLabel>,
}

impl HydrationPolicy {
    /// Validate the number of rules and each of them.
    pub fn validate(&self) -> Result<()> {
        if self.rules.len() > HYDRATION_RULES_MAX {
            return Err(SpaceError::Validation {
                reason: format!("a hydration policy has at most {HYDRATION_RULES_MAX} rules"),
            });
        }
        self.rules.iter().try_for_each(HydrationRule::validate)
    }

    /// How `reader` uses `source`, whose verified grant carries `site`.
    #[must_use]
    pub fn use_of(
        &self,
        reader: &ReaderIdentity,
        source: &ChunkSourceId,
        site: Option<&SiteLabel>,
    ) -> SourceUse {
        assert!(site.is_none() || *source != ChunkSourceId::S3);
        let applies = |rule: &&HydrationRule| {
            rule.reader.matches(&reader.endpoint, reader.site.as_ref())
                && rule.source.matches(source, site)
        };
        let Some(rule) = self.rules.iter().find(applies) else {
            return SourceUse::default();
        };
        let limit = rule.max_concurrency;
        let limit = limit.unwrap_or(HYDRATION_SOURCE_CONCURRENCY_DEFAULT);
        SourceUse {
            strategy: rule.strategy,
            // Rules are validated when the configuration arrives; this keeps a source usable.
            max_concurrency: limit.clamp(1, HYDRATION_SOURCE_CONCURRENCY_MAX),
        }
    }
}

/// What `status` reports about one source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydrationSourceStatus {
    /// `s3` or the endpoint of a peer.
    pub source: ChunkSourceId,
    /// Label in the peer's grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<SiteLabel>,
    /// How this host uses the source.
    pub strategy: HydrationStrategy,
    /// Attempts that run now.
    pub inflight: u64,
    /// Attempts that delivered a verified chunk.
    pub hits: u64,
    /// Attempts that found that the source does not have the chunk.
    pub misses: u64,
    /// Attempts that failed or took too long.
    pub failures: u64,
    /// Hits of attempts that were started because an earlier one was slow.
    pub hedge_wins: u64,
    /// Median latency of the retained outcomes in milliseconds, if there are enough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_p50_ms: Option<u64>,
    /// 95th percentile of the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_p95_ms: Option<u64>,
}

/// What `status` reports about the local chunk cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheStatus {
    /// Bytes that the cached chunks take on disk.
    pub used_bytes: u64,
    /// `cache_max_gib` in bytes.
    pub limit_bytes: u64,
    /// Chunks evicted since the daemon started.
    pub evicted_chunks: u64,
    /// Chunks that were read but could not be stored since the daemon started.
    pub uncached_chunks: u64,
}

/// What `status` reports about reading chunks from other places.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HydrationStatus {
    /// Label in the grant of this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<SiteLabel>,
    /// Every connected peer, then S3. Empty while the Space is suspended.
    pub sources: Vec<HydrationSourceStatus>,
    /// Reads that failed while a source was excluded by `never`.
    pub policy_blocked_reads: u64,
    /// The local chunk cache.
    pub cache: CacheStatus,
}

#[cfg(test)]
mod tests;
